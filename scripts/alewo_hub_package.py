"""Install a reviewed MCP package using the existing Alewo-Hub registry."""
import fcntl
import getpass
import hashlib
import json
import os
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import zipfile
from pathlib import Path, PurePosixPath

MAX_ARCHIVE = 256 * 1024 * 1024
MAX_EXPANDED = 512 * 1024 * 1024
PACKAGE_FIELDS = {"format", "id", "version", "transport", "command", "args", "secrets"}
# Format 2 adds the fields of an Alewo Native plugin.
NATIVE_FIELDS = PACKAGE_FIELDS | {"profile", "description", "requirements", "desktop", "idle_secs", "examples"}
DESKTOP_VARIABLES = ("DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS")
DEFAULT_IDLE = 3600


def require(condition, message):
    if not condition:
        raise ValueError(message)


def extract(source, directory):
    require(source.is_file() and source.stat().st_size <= MAX_ARCHIVE, "expected a ZIP file up to 256 MiB")
    with zipfile.ZipFile(source) as archive:
        entries = archive.infolist()
        require(len(entries) <= 20000, "ZIP contains too many entries")
        require(sum(item.file_size for item in entries) <= MAX_EXPANDED, "expanded ZIP exceeds 512 MiB")
        for item in entries:
            rel = PurePosixPath(item.filename)
            require(rel.parts and not rel.is_absolute() and ".." not in rel.parts
                    and "\\" not in item.filename and ":" not in item.filename, "invalid ZIP path")
            # A complete clone may include its private checkout metadata.
            if ".git" in rel.parts:
                continue
            mode = item.external_attr >> 16
            require(stat.S_IFMT(mode) in (0, stat.S_IFREG, stat.S_IFDIR), "ZIP contains a special entry")
            target = directory.joinpath(*rel.parts)
            if item.is_dir():
                target.mkdir(parents=True, exist_ok=True)
            else:
                target.parent.mkdir(parents=True, exist_ok=True)
                with archive.open(item) as src, target.open("xb") as dst:
                    shutil.copyfileobj(src, dst)
                target.chmod(0o700 if mode & 0o111 else 0o600)
    children = list(directory.iterdir())
    return children[0] if len(children) == 1 and children[0].is_dir() else directory


def executable_bundle(root, args):
    """Read a standard MCP Bundle with its entry point and dependencies in the archive."""
    manifest = root / "manifest.json"
    require(manifest.is_file() and manifest.stat().st_size <= 65536,
            "ZIP must contain an MCP project or package")
    doc = json.loads(manifest.read_text())
    require(isinstance(doc, dict) and doc.get("manifest_version") in ("0.1", "0.2", "0.3", "0.4"),
            "invalid MCP bundle manifest")
    server = doc.get("server")
    require(isinstance(server, dict), "invalid MCP bundle server")
    kind = server.get("type")
    require(kind in ("binary", "node", "python"), "unsupported MCP bundle server type")
    config = server.get("mcp_config") or {}
    require(isinstance(config, dict), "invalid MCP bundle launch configuration")
    entry = server.get("entry_point")
    require(isinstance(entry, str) and not Path(entry).is_absolute(), "invalid MCP bundle entry point")
    executable = (root / entry).resolve()
    require(executable.is_relative_to(root.resolve()) and executable.is_file(),
            "MCP bundle entry point must exist inside the ZIP")
    require(config.get("type", "stdio") == "stdio", "MCP bundles must use stdio")
    default_runtime = {"binary": entry, "node": "node", "python": "python3"}[kind]
    command = config.get("command", default_runtime)
    require(isinstance(command, str), "invalid MCP bundle command")
    arguments = config.get("args", [] if kind == "binary" else [entry])
    require(isinstance(arguments, list) and all(isinstance(v, str) for v in arguments),
            "invalid MCP bundle arguments")
    arguments = [v.replace("${__dirname}", str(root)) for v in arguments]
    require(not any("${" in v for v in arguments), "MCP bundle arguments require user configuration")
    if kind == "binary":
        command_path = (root / command.replace("${__dirname}", str(root))).resolve()
        require(command_path == executable, "MCP bundle must launch its declared entry point")
    else:
        choices = ("node",) if kind == "node" else ("python", "python3")
        require(command in choices, "MCP bundle must use its declared runtime")
        runtime = shutil.which(command) or (sys.executable if kind == "python" else None)
        require(runtime, f"MCP bundle requires {default_runtime}")
        flags = 1 if kind == "python" and arguments[:1] == ["-u"] else 0
        require(len(arguments) > flags and (root / arguments[flags]).resolve() == executable,
                "MCP bundle must run its declared script")
        arguments[flags] = str(executable)
    variables = config.get("env", {})
    require(isinstance(variables, dict), "invalid MCP bundle environment")
    user_config = doc.get("user_config", {})
    require(isinstance(user_config, dict), "invalid MCP bundle user configuration")
    environment = {}
    secrets = []
    for key, value in variables.items():
        require(re.fullmatch(r"[A-Z_][A-Z0-9_]*", key) and isinstance(value, str)
                and "\0" not in value and len(value) <= 4096, "invalid MCP bundle variable")
        reference = re.fullmatch(r"\$\{user_config\.([A-Za-z0-9_-]+)\}", value)
        if reference:
            option = user_config.get(reference[1])
            require(isinstance(option, dict) and option.get("type") == "string",
                    "MCP bundle requires unsupported configuration")
            secrets.append(key)
        else:
            value = value.replace("${__dirname}", str(root))
            require("${" not in value, "MCP bundle variable requires unsupported configuration")
            environment[key] = value
    name = doc.get("name")
    require(isinstance(name, str), "MCP bundle name is missing")
    spec = {"id": args.id or name, "version": doc.get("version"), "command": str(executable),
            "args": arguments, "secrets": secrets, "env": environment, "build": None}
    if kind != "binary":
        spec["command"] = runtime
        spec["script"] = executable
    return spec


def read_declaration(root):
    """Read alewo-hub.json, or return None for an archive without one."""
    declaration = root / "alewo-hub.json"
    if not declaration.exists():
        declaration = root / ("universal" + "-mcp.json")
    if not declaration.is_file():
        return None
    require(declaration.stat().st_size <= 65536, "manifest too large")
    spec = json.loads(declaration.read_text())
    require(isinstance(spec, dict) and type(spec.get("format")) is int and spec["format"] in (1, 2)
            and spec.get("transport") == "stdio", "package requires format 1 or 2 and stdio transport")
    require(spec.keys() <= (PACKAGE_FIELDS if spec["format"] == 1 else NATIVE_FIELDS), "invalid package fields")
    command = spec.get("command")
    require(isinstance(command, str), "command must be a package-relative path")
    executable = (root / command).resolve()
    require(not Path(command).is_absolute() and executable.is_relative_to(root.resolve())
            and executable.is_file(), "command must exist inside the package")
    if spec["format"] == 2:
        require(spec.get("profile") == "native", "format 2 requires profile native")
        require(isinstance(spec.get("description"), str) and 10 <= len(spec["description"]) <= 300,
                "describe the plugin in 10 to 300 characters")
        require(type(spec.get("desktop", False)) is bool, "desktop must be true or false")
        require(type(spec.get("idle_secs", 1)) is int and 1 <= spec.get("idle_secs", 1) <= 86400,
                "idle_secs must be 1-86400")
        examples = spec.get("examples", [])
        require(isinstance(examples, list) and len(examples) <= 32 and all(
            isinstance(item, dict) and item.keys() <= {"tool", "arguments"} and isinstance(item.get("tool"), str)
            and isinstance(item.get("arguments", {}), dict) for item in examples), "invalid examples")
    return spec


def native_launch(root, declaration, storage):
    """Turn a format 2 declaration into a launch plan."""
    executable = (root / declaration["command"]).resolve()
    plan = {**{key: declaration.get(key, []) for key in ("args", "secrets")}, "id": declaration["id"],
            "version": declaration["version"], "description": declaration["description"], "command": str(executable), "build": None, "prepare": [],
            "env": {}, "native": True, "idle_secs": declaration.get("idle_secs")}
    if requirements := declaration.get("requirements"):
        require(isinstance(requirements, str), "requirements must name a file in the package")
        listed = (root / requirements).resolve()
        require(listed.is_relative_to(root.resolve()) and listed.is_file(), "requirements file is missing")
        for line in listed.read_text().splitlines():
            line = line.split("#")[0].strip()
            require(not line or re.fullmatch(r"[A-Za-z0-9._-]+(\[[A-Za-z0-9,._-]+\])?==[A-Za-z0-9.+!_-]+", line),
                    f"pin every requirement as name==version: {line}")
        venv = storage / "python"
        plan.update(script=executable, command=str(venv / "bin/python"), args=[str(executable), *plan["args"]],
                    prepare=[[sys.executable, "-m", "venv", str(venv)],
                             [str(venv / "bin/python"), "-m", "pip", "--disable-pip-version-check", "install",
                              "--no-cache-dir", "--only-binary", ":all:", "-r", str(listed)]])
    else:
        executable.chmod(0o700)
    if declaration.get("desktop"):
        plan["env"] = {key: os.environ[key] for key in DESKTOP_VARIABLES if key in os.environ}
    return plan


def get_plan(root, args):
    from alewo_hub_discovery import bare_source, node_source, project_config, python_source, readme_config

    explicit = getattr(args, "launch", None) or getattr(args, "server", None)
    if explicit:
        spec = project_config(root, args)
        require(spec is not None, "archive contains no MCP configuration for --server")
    elif (spec := read_declaration(root)) is not None:
        if spec["format"] == 2:
            spec = native_launch(root, spec, args.storage)
        else:
            spec.update(command=str((root / spec["command"]).resolve()), build=None)
    elif (configured := project_config(root, args)) is not None:
        spec = configured
    elif (root / "go.mod").is_file():
        if args.go_entry:
            entry = (root / args.go_entry).resolve()
        else:
            from alewo_hub_discovery import LaunchRequired

            candidates = [p for p in [root, *sorted((root / "cmd").glob("*"))] if p.is_dir()
                          and any(re.search(r"(?m)^package\s+main\s*$", f.read_text(errors="replace"))
                                  for f in p.glob("*.go") if not f.name.endswith("_test.go"))]
            if len(candidates) != 1:
                raise LaunchRequired("Go archive has no unique entry point; use --go-entry or the publisher's launch command")
            entry = candidates[0]
        require(entry.is_dir() and entry.is_relative_to(root), "Go entry outside source tree")
        go = shutil.which("go")
        package = "." if entry == root else "./" + entry.relative_to(root).as_posix()
        output = root / "alewo-hub-server"
        spec = {"id": args.id or (getattr(args, "archive_name", entry.name) if entry == root else entry.name),
                "version": "source-" + args.digest[:12], "command": str(output),
                "build": [go or "go", "build", "-o", str(output), package], "provision_go": go is None}
    elif (manifest := root / "manifest.json").is_file() and manifest.stat().st_size <= 65536 and (
            isinstance(document := json.loads(manifest.read_text()), dict) and "manifest_version" in document):
        spec = executable_bundle(root, args)
    else:
        spec = node_source(root, args) if (root / "package.json").is_file() else None
        if spec is None and (root / "pyproject.toml").is_file():
            spec = python_source(root, args)
        if spec is None:
            spec = readme_config(root, args) or bare_source(root, args)
    spec["id"] = args.id or spec.get("id")
    require(isinstance(spec["id"], str) and re.fullmatch(r"[A-Za-z0-9_-]{1,64}", spec["id"]), "invalid plugin ID")
    require(isinstance(spec.get("version"), str)
            and re.fullmatch(r"[A-Za-z0-9.+-]{1,128}", spec["version"]), "invalid plugin version")
    for key in ("args", "secrets"):
        spec.setdefault(key, [])
        require(isinstance(spec[key], list) and len(spec[key]) <= 128
                and all(isinstance(x, str) and "\0" not in x and len(x) <= 4096 for x in spec[key]),
                f"invalid {key}")
    require(all(re.fullmatch(r"[A-Z_][A-Z0-9_]*", key) for key in spec["secrets"]),
            "secret names must be uppercase environment variables")
    return spec


def write_private(path, contents):
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as out:
        out.write(contents)


def clean_description(text):
    """One safe line for a configuration file. `${NAME}` would be replaced by a variable of the gateway."""
    if not isinstance(text, str):
        return ""
    text = " ".join("".join(char if char.isprintable() else " " for char in text).replace("${", "$ {").split())
    return text if len(text) <= 200 else text[:199].rsplit(" ", 1)[0] + "…"


def describe(root, spec):
    """Find the author's one-line description of the project."""
    import tomllib

    if spec.get("description"):
        return clean_description(spec["description"])
    readers = (("manifest.json", json.loads, (("description",),)), ("package.json", json.loads, (("description",),)),
               ("pyproject.toml", tomllib.loads, (("project", "description"), ("tool", "poetry", "description"))),
               ("Cargo.toml", tomllib.loads, (("package", "description"), ("workspace", "package", "description"))))
    for name, parse, places in readers:
        path = root / name
        if not path.is_file() or path.is_symlink() or path.stat().st_size > 1024 * 1024:
            continue
        try:
            document = parse(path.read_text())
        except (ValueError, UnicodeError, RecursionError):
            continue
        for place in places:
            value = document
            for key in place:
                value = value.get(key) if isinstance(value, dict) else None
            if text := clean_description(value):
                return text
    return ""


def config_text(plugin, command, cmd_args, cache=None, idle=3600, description=""):
    q = json.dumps
    rows = [f'[servers.{plugin}]', 'transport = "stdio"', f'command = {q(command)}',
            f'args = {q(cmd_args, ensure_ascii=False)}']
    if description:
        rows.append(f"description = {q(description, ensure_ascii=False)}")
    if cache is not None:
        rows += [f"catalog_cache = {q(str(cache), ensure_ascii=False)}", f"idle_timeout_secs = {idle}"]
    return "\n".join(rows) + "\n"


def remote_config(plugin, url, headers, description=""):
    q = json.dumps
    values = ", ".join(f"{q(key)} = {q(value)}" for key, value in headers.items())
    about = f"description = {q(description, ensure_ascii=False)}\n" if description else ""
    return f'[servers.{plugin}]\ntransport = "sse"\nurl = {q(url)}\nheaders = {{ {values} }}\n{about}'


def resolve_references(spec):
    from alewo_hub_discovery import ENV_REFERENCE

    credentials = {}
    for key in sorted(set(spec["secrets"]) | set(spec.get("references", ()))):
        value = os.environ.get(key) or (getpass.getpass(f"{key}: ") if sys.stdin.isatty() else "")
        require(bool(value), f"missing configuration value {key}")
        credentials[key] = value
    return credentials


def prepare_runtime(spec, root, storage, inherited):
    env = {k: os.environ[k] for k in (
        "PATH", "HOME", "LANG", "TMPDIR", "GOCACHE", "GOMODCACHE", "GOPATH",
        "CARGO_HOME", "RUSTUP_HOME", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY",
        "http_proxy", "https_proxy", "no_proxy",
    ) if k in os.environ}
    steps = spec.get("prepare", ())
    if steps:
        with tempfile.TemporaryDirectory(dir=storage) as directory:
            env["npm_config_cache"] = directory
            for step in steps:
                subprocess.run(step, cwd=root, env=env, check=True, timeout=300, pass_fds=inherited)
    if spec.get("provision_go"):
        from alewo_hub_go import provision_go
        with tempfile.TemporaryDirectory(dir=storage) as toolchain:
            directory = Path(toolchain)
            go = provision_go(root / "go.mod", directory)
            env.update(GOTOOLCHAIN="local", GOROOT=str(go.parent.parent),
                       GOCACHE=str(directory / "build-cache"), GOMODCACHE=str(directory / "module-cache"))
            subprocess.run([str(go), *spec["build"][1:]], cwd=root, env=env,
                           check=True, timeout=300, pass_fds=inherited)
    elif spec["build"]:
        subprocess.run(spec["build"], cwd=root, env=env, check=True,
                       timeout=1800, pass_fds=inherited)


def install(source, args, home, gateway):
    source = source.resolve(strict=True)
    require(source.is_file() and source.stat().st_size <= MAX_ARCHIVE, "expected a ZIP file up to 256 MiB")
    packages = home / "plugins/packages"
    packages.mkdir(mode=0o700, parents=True, exist_ok=True)
    # The live installation remains at the same paths used to validate it.
    storage = Path(tempfile.mkdtemp(prefix="package-", dir=packages))
    registered = False
    published = False
    runtime_lock = None
    try:
        runtime_lock = (storage / "runtime.lock").open("xb")
        fcntl.flock(runtime_lock, fcntl.LOCK_SH)
        inherited = (runtime_lock.fileno(),)
        content = storage / "content"
        content.mkdir(mode=0o700)
        reviewed = storage / "archive.zip"
        digest = hashlib.sha256()
        size = 0
        with source.open("rb") as src, reviewed.open("xb") as dst:
            while block := src.read(65536):
                size += len(block)
                require(size <= MAX_ARCHIVE, "ZIP exceeds 256 MiB")
                digest.update(block)
                dst.write(block)
        args.digest = digest.hexdigest()
        if args.expect_sha256:
            require(args.digest == args.expect_sha256.lower(), "ZIP differs from reviewed checksum")
        try:
            root = extract(reviewed, content)
        except zipfile.BadZipFile as error:
            raise ValueError(f"invalid ZIP: {error}") from error
        reviewed.unlink()
        from alewo_hub_discovery import ENV_REFERENCE, get_endpoint, package_id

        args.storage = storage
        args.archive_name = ("mcp-" + args.digest[:12] if args.archive_stdin else package_id(source.stem))
        spec = get_plan(root, args)
        ident = spec["id"]
        remote = spec.get("url")
        launch = [spec["command"], *spec["args"]]
        if remote:
            endpoint = get_endpoint(remote)
            launch = [endpoint._replace(query="").geturl()]
        print(json.dumps({"id": ident, "version": spec["version"], "archive_sha256": args.digest,
                          "build": spec["build"], "prepare": spec.get("prepare", []), "launch": launch,
                          "secrets": sorted(set(spec["secrets"]) | set(spec.get("references", ()))),
                          "provision_go": spec.get("provision_go", False), "native": spec.get("native", False),
                          "desktop": sorted(spec.get("env", {})) if spec.get("native") else []},
                         ensure_ascii=False), flush=True)
        if args.inspect:
            return
        if not args.yes:
            require(sys.stdin.isatty(), "review with --inspect, then use --yes to approve execution")
            require(input("Build and start this package for discovery? [y/N] ").strip().lower() == "y",
                    "installation cancelled")
        registry_cmd = [str(gateway), "--config", str(home / "alewo.toml"), "plugin"]
        listed = subprocess.run([*registry_cmd, "list"], capture_output=True, text=True, check=True, timeout=10)
        registered_before = any(row.split("\t", 1)[0] == ident for row in listed.stdout.splitlines())
        replace = getattr(args, "replace", False)
        require(registered_before == replace,
                f"{ident} is not installed; use plugin install" if replace else "plugin ID already registered")
        credentials = resolve_references(spec)
        description = describe(root, spec)
        if remote:
            headers = {key: ENV_REFERENCE.sub(lambda match: credentials[match[1]], value)
                       for key, value in spec.get("headers", {}).items()}
            require(get_endpoint(remote).scheme == "https" or not any(
                key.casefold() in ("authorization", "proxy-authorization", "cookie", "x-api-key")
                for key in headers), "sending credentials to a remote MCP server requires HTTPS")
            require(all(not re.search(r"[\x00\r\n]|\$\{", value) for value in headers.values())
                    and "${" not in remote, "invalid HTTP credential value")
            plain = remote_config(ident, remote, headers, description)
        else:
            executable = Path(spec["command"])
            if spec["build"] or spec.get("prepare"):
                prepare_runtime(spec, root, storage, inherited)
            entry = spec.get("script", executable)
            if not spec.get("host_command"):
                runtime_root = spec.get("runtime_root", root).resolve()
                require(entry.resolve().is_relative_to(runtime_root) and entry.is_file(),
                        "package entry point missing")
                if "script" not in spec:
                    executable.chmod(0o700)
            secrets = dict(spec.get("env", {}))
            if spec.get("references"):
                secrets = {key: ENV_REFERENCE.sub(lambda match: credentials[match[1]], value)
                           for key, value in secrets.items()}
            secrets.update({key: credentials[key] for key in spec["secrets"]})
            write_private(storage / "secrets.json", json.dumps(secrets))
            # A stable launcher copied into the package owns the process group.
            supervisor = storage / "process.py"
            shutil.copyfile(Path(__file__), supervisor)
            launcher_args = [str(supervisor), "--supervise", str(storage / "secrets.json"),
                             str(spec.get("cwd", root)), str(executable), *spec["args"]]
            plain = config_text(ident, sys.executable, launcher_args, description=description)
            if spec.get("native"):
                from alewo_hub_native import Probe, native_issues

                probe_env = {key: os.environ[key] for key in ("PATH", "HOME", "LANG", "TMPDIR") if key in os.environ}
                client = Probe([sys.executable, *launcher_args], storage, probe_env)
                try:
                    issues = native_issues(client.start())
                finally:
                    client.close()
                require(not issues, "not a valid native plugin: " + "; ".join(issues[:5]))
        write_private(storage / "package.id", ident + "\n")
        probe = storage / "probe.toml"
        write_private(probe, plain)
        output = subprocess.run([str(gateway), "--config", str(probe), "manifest", "--json", "--layer", "2"],
                                capture_output=True, timeout=190, pass_fds=inherited)
        require(output.returncode == 0, "MCP discovery failed; check the launch command, runtime and credentials")
        catalog = json.loads(output.stdout)
        if isinstance(catalog, list):
            catalog = {"servers": catalog}
        require(isinstance(catalog, dict) and len(catalog.get("servers", [])) == 1
                and catalog["servers"][0].get("name") == ident, "unexpected discovery catalog")
        if not remote:
            cache = storage / "catalog.json"
            compact = json.dumps(catalog, ensure_ascii=False, separators=(",", ":"))
            require(len(compact.encode()) <= 24 * 1024 * 1024, "catalog exceeds gateway budget")
            write_private(cache, compact)
            plain = config_text(ident, sys.executable, launcher_args, cache,
                                args.idle_secs or spec.get("idle_secs") or DEFAULT_IDLE, description)
        probe.unlink()
        manifest = storage / "plugin.toml"
        write_private(manifest, "[plugin]\nversion = " + json.dumps(spec["version"]) + "\n" + plain)
        # A replaced plugin stays in service until the new one has been built and started once.
        previous = None
        if replace:
            previous = storage / "previous.toml"
            write_private(previous, (home / "plugins/installed" / f"{ident}.toml").read_text())
            was_enabled = (home / "plugins/enabled" / ident).is_file()
            subprocess.run([*registry_cmd, "uninstall", ident], check=True, timeout=10, pass_fds=inherited)
        try:
            subprocess.run([*registry_cmd, "install", str(manifest)], check=True, timeout=10, pass_fds=inherited)
            registered = True
            subprocess.run([*registry_cmd, "enable", ident], check=True, timeout=10, pass_fds=inherited)
            published = True
        except BaseException:
            if previous is not None:
                if registered:
                    subprocess.run([*registry_cmd, "uninstall", ident], check=True, timeout=10)
                    registered = False
                subprocess.run([*registry_cmd, "install", str(previous)], check=True, timeout=10)
                if was_enabled:
                    subprocess.run([*registry_cmd, "enable", ident], check=True, timeout=10)
            raise
        if remote:
            print(f"Installed {ident}. Alewo-Hub connects to the remote MCP endpoint.")
        else:
            print(f"Installed {ident}. The catalog is ready and the plugin starts on its first call.")
    finally:
        if runtime_lock is not None:
            runtime_lock.close()
        if not published:
            if registered:
                subprocess.run([*registry_cmd, "uninstall", ident], check=True, timeout=10)
            shutil.rmtree(storage)


def managed_staging(parent, prefix):
    for path in parent.glob(f"{prefix}*"):
        if re.fullmatch(re.escape(prefix) + r"[a-z0-9_]{8}", path.name) and not path.is_symlink() and path.is_dir():
            yield path


def refresh_supervisor(path):
    """Give an installed plugin the current supervisor. A running one changes at its next start."""
    current = Path(__file__).read_bytes()
    if not path.is_file() or path.read_bytes() == current:
        return
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as staged:
        staged.write(current)
    Path(staged.name).replace(path)


def purge_unregistered(home):
    # The caller holds the operator lock, so a staged upload here has no active writer.
    for prefix in ("alewo-hub-upload-", "universal" + "-upload-"):
        for upload in managed_staging(home, prefix):
            shutil.rmtree(upload)
    registry = home / "plugins"
    for note in (registry / "notes").glob("*.json"):
        if not (registry / "installed" / f"{note.stem}.toml").is_file():
            note.unlink()
    for package in managed_staging(registry / "packages", "package-"):
        identity = package / "package.id"
        manifest = package / "plugin.toml"
        if identity.is_file() and manifest.is_file():
            ident = identity.read_text().strip()
            if re.fullmatch(r"[A-Za-z0-9_-]{1,64}", ident):
                content = manifest.read_bytes()
                registrations = (registry / "installed" / f"{ident}.toml", registry / "enabled" / ident)
                if any(path.is_file() and path.read_bytes() == content for path in registrations):
                    refresh_supervisor(package / "process.py")
                    continue
        try:
            lock = (package / "runtime.lock").open("rb")
        except FileNotFoundError:
            # Package creation can be interrupted before the runtime lock exists.
            shutil.rmtree(package)
            continue
        with lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                continue
            # Hold the lock while removing the package so a stale routing generation
            # cannot start the old executable while its files are being removed.
            shutil.rmtree(package)


def supervise(secret_file, cwd, executable, args):
    with Path(secret_file).with_name("runtime.lock").open("rb") as lock:
        fcntl.flock(lock, fcntl.LOCK_SH)
        return run_plugin(secret_file, cwd, executable, args)


def stop_group(group, grace=0.5):
    """Ask a process group to stop, then make sure that it has."""
    for sig, pause in ((signal.SIGTERM, grace), (signal.SIGKILL, 0)):
        try:
            os.killpg(group, sig)
        except (ProcessLookupError, PermissionError):
            return
        time.sleep(pause)


def guard(group):
    """Stop the plugin even if this supervisor is killed before it can do so.

    A forked process waits on a pipe that closes with the supervisor. Writing to
    the pipe first means that the plugin has already been stopped.
    """
    watch, alive = os.pipe()
    pid = os.fork()
    if pid:
        os.close(watch)
        return pid, alive
    try:
        os.setsid()
        os.close(alive)
        # Holding the plugin's streams would hide from the gateway that it has ended.
        quiet = os.open(os.devnull, os.O_RDWR)
        for stream in (0, 1, 2):
            os.dup2(quiet, stream)
        if not os.read(watch, 1):
            stop_group(group)
    finally:
        os._exit(0)


def run_plugin(secret_file, cwd, executable, args):
    env = {**os.environ, **json.loads(Path(secret_file).read_text())}
    child = subprocess.Popen([executable, *args], cwd=cwd, env=env,
                             stdin=subprocess.PIPE, start_new_session=True)
    guardian, alive = guard(child.pid)
    stop = threading.Event()

    def forward():
        try:
            while data := os.read(sys.stdin.fileno(), 65536):
                child.stdin.write(data)
                child.stdin.flush()
        except (BrokenPipeError, OSError):
            pass
        finally:
            try:
                child.stdin.close()
            except OSError:
                pass
            stop.set()

    def signal_group(sig):
        try:
            os.killpg(child.pid, sig)
        except ProcessLookupError:
            pass

    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    threading.Thread(target=forward, daemon=True).start()
    while child.poll() is None and not stop.wait(0.1):
        pass
    signal_group(signal.SIGTERM)
    try:
        code = child.wait(timeout=0.5)
    except subprocess.TimeoutExpired:
        signal_group(signal.SIGKILL)
        code = child.wait()
    signal_group(signal.SIGKILL)
    os.write(alive, b"x")
    os.waitpid(guardian, 0)
    return code if code >= 0 else 128 - code


if __name__ == "__main__" and sys.argv[1:2] == ["--supervise"]:
    sys.exit(supervise(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5:]))
