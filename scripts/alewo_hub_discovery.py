"""Discover standard MCP launch configurations and conventional source packages."""

import json
import re
import shlex
import shutil
import sys
import tomllib
import urllib.parse
from pathlib import Path

ENV_NAME = r"[A-Za-z_][A-Za-z0-9_]*"
ENV_REFERENCE = re.compile(r"\$\{(?:env:)?(" + ENV_NAME + r")\}")


class ServerChoice(ValueError):
    def __init__(self, names):
        self.names = tuple(sorted(names))
        super().__init__("select an MCP server with --server: " + ", ".join(self.names))


class LaunchRequired(ValueError):
    pass


def checked(condition, reason):
    if not condition:
        raise ValueError(reason)


def read_metadata(path, decode=json.loads):
    checked(path.stat().st_size <= 4 * 1024 * 1024, "project metadata exceeds 4 MiB")
    document = decode(path.read_text(encoding="utf-8"))
    checked(isinstance(document, dict), "project metadata must be an object")
    return document


def archive_path(root, value):
    path = (root / value).resolve()
    checked(path.is_relative_to(root.resolve()), "launch path must stay inside the ZIP")
    return path


def local_ref(value, root):
    return value.replace("${workspaceFolder}", str(root)).replace("${__dirname}", str(root))


def get_endpoint(url):
    checked(isinstance(url, str), "MCP endpoint URL is missing")
    parsed = urllib.parse.urlsplit(url)
    checked(parsed.scheme in ("http", "https") and parsed.hostname and parsed.username is None
            and parsed.password is None and not parsed.fragment and not re.search(r"\s|\$\{", url),
            "MCP endpoint must be an HTTP(S) URL without embedded credentials")
    return parsed


def launch_config(ident, entry, root, args):
    checked(isinstance(entry, dict), "MCP server configuration must be an object")
    transport = entry.get("type", "stdio" if "command" in entry else "http")
    streamable = transport in ("http", "streamable-http")
    checked(transport == "stdio" or streamable, "this MCP transport is unsupported; use stdio or Streamable HTTP")
    field = "headers" if streamable else "env"
    variables = entry.get(field, {})
    checked(isinstance(variables, dict), f"MCP {field} must be an object")
    names = r"[A-Za-z0-9!#$%&'*+.^_`|~-]+" if streamable else ENV_NAME
    pairs = {}
    for key, value in variables.items():
        checked(re.fullmatch(names, key) and isinstance(value, str)
                and len(value) <= 4096 and not any(char in value for char in "\x00\r\n"), f"invalid MCP {field} entry")
        value = local_ref(value, root)
        checked("${" not in ENV_REFERENCE.sub("", value),
                f"MCP {field} uses a client-specific variable; supply a launch configuration with environment references")
        pairs[key] = value
    references = sorted({name for value in pairs.values() for name in ENV_REFERENCE.findall(value)})
    spec = {"id": ident, "version": "source-" + args.digest[:12], "build": None,
            "references": references, "args": [], "secrets": [], field: pairs}
    if streamable:
        checked(not any(key in entry for key in ("command", "args", "env")), "ambiguous MCP transport")
        url = entry.get("url")
        get_endpoint(url)
        spec.update(url=url, command=None)
        return spec

    checked(not any(key in entry for key in ("url", "headers", "envFile")), "unsupported or ambiguous stdio configuration")
    cwd_value = entry.get("cwd", ".")
    command = entry.get("command")
    arguments = entry.get("args", [])
    checked(isinstance(command, str) and command and isinstance(cwd_value, str)
            and isinstance(arguments, list) and all(isinstance(value, str) for value in arguments),
            "invalid MCP command, working directory or arguments")
    cwd = archive_path(root, local_ref(cwd_value, root))
    checked(cwd.is_dir(), "MCP working directory does not exist inside the ZIP")
    command = local_ref(command, root)
    arguments = [local_ref(value, root) for value in arguments]
    checked(not any("${" in value or "\0" in value for value in [command, *arguments]),
            "MCP launch command requires client-specific variables")
    bundled = (cwd / command).resolve()
    if bundled.is_relative_to(root.resolve()) and bundled.is_file():
        executable = str(bundled)
    else:
        checked("/" not in command or (Path(command).is_absolute() and not bundled.is_relative_to(root.resolve())),
                f"MCP executable path is missing: {command}")
        executable = shutil.which(command)
        checked(executable, f"runtime '{command}' is required to launch this MCP")
        spec["host_command"] = True
    spec.update(command=executable, args=arguments, cwd=cwd)
    return spec


def project_config(root, args):
    supplied = getattr(args, "launch", None)
    if supplied:
        words = shlex.split(supplied)
        checked(words, "MCP launch command is empty")
        command, *arguments = words
        return launch_config(args.id or getattr(args, "archive_name", "mcp"),
                             {"command": command, "args": arguments}, root, args)
    configurations = [root / name for name in (".mcp.json", ".vscode/mcp.json", "mcp.json")]
    path = next((path for path in configurations if path.is_file()), None)
    if path is None:
        if getattr(args, "server", None):
            return readme_config(root, args)
        return None
    doc = read_metadata(path)
    servers = doc.get("mcpServers", doc.get("servers"))
    return choose_config(servers, root, args)


def readme_config(root, args):
    readme = next((path for path in (root / "README.md", root / "readme.md") if path.is_file()), None)
    if readme is None or readme.stat().st_size > 1024 * 1024:
        return None
    blocks = re.finditer(r"^ {0,3}```json[ \t]*\r?\n(.*?)^ {0,3}```[ \t]*$", readme.read_text(errors="replace"),
                         flags=re.MULTILINE | re.DOTALL)
    entries = {}
    ambiguous = set()
    for block in blocks:
        try:
            doc = json.loads(block[1])
        except json.JSONDecodeError:
            continue
        servers = doc.get("mcpServers", doc.get("servers")) if isinstance(doc, dict) else None
        if not isinstance(servers, dict):
            continue
        for name, launch in servers.items():
            if name in entries and entries[name] != launch:
                ambiguous.add(name)
            entries[name] = launch
    if ambiguous:
        raise LaunchRequired("README contains alternative commands for the same server; use the publisher's launch command")
    if not entries:
        return None
    return choose_config(entries, root, args)


def choose_config(servers, root, args):
    checked(isinstance(servers, dict) and servers, "MCP config needs at least one server")
    selected = getattr(args, "server", None)
    if selected is None:
        if len(servers) != 1:
            raise ServerChoice(servers)
        selected = next(iter(servers))
    checked(selected in servers, "selected MCP server is missing from the archive")
    return launch_config(selected, servers[selected], root, args)


def package_id(name):
    return re.sub(r"[^A-Za-z0-9_-]+", "-", name).strip("-")[:64] or "mcp"


def node_source(root, args):
    doc = read_metadata(root / "package.json")
    name = doc.get("name")
    bins = doc.get("bin")
    if isinstance(bins, dict) and len(bins) == 1:
        name, bins = next(iter(bins.items()))
    if not isinstance(name, str) or not isinstance(bins, str):
        return None
    script = archive_path(root, bins)
    checked(script.suffix in (".js", ".mjs", ".cjs"), "npm entry point is not a Node.js script")
    node, npm = shutil.which("node"), shutil.which("npm")
    checked(node and npm, "this source archive requires Node.js and npm")
    steps = []
    if any(doc.get(key) for key in ("dependencies", "optionalDependencies", "devDependencies")):
        steps.append([npm, "ci" if (root / "package-lock.json").is_file() else "install",
                      "--no-audit", "--no-fund", "--no-progress"])
    if not script.is_file() and isinstance(doc.get("scripts"), dict) and "build" in doc["scripts"]:
        steps.append([npm, "run", "build"])
    return {"id": package_id(name), "version": "source-" + args.digest[:12], "command": node,
            "script": script, "args": [str(script)], "build": None, "prepare": steps}


def python_source(root, args):
    source = root / "pyproject.toml"
    project = read_metadata(source, tomllib.loads).get("project", {})
    scripts = project.get("scripts") if isinstance(project, dict) else None
    if not isinstance(scripts, dict) or len(scripts) != 1:
        return None
    name = next(iter(scripts))
    checked(re.fullmatch(r"[A-Za-z0-9_.-]+", name) and name not in (".", "..", "python", "pip"),
            "invalid Python entry point")
    # Keep the virtual environment isolated from both global Python and the ZIP source tree.
    venv = args.storage / "python"
    return {"id": package_id(name), "version": "source-" + args.digest[:12],
            "command": str(venv / "bin" / name), "runtime_root": venv, "args": [], "build": None,
            "prepare": [[sys.executable, "-m", "venv", str(venv)],
                        [str(venv / "bin/python"), "-m", "pip", "--disable-pip-version-check",
                         "install", "--no-cache-dir", str(root)]]}


def bare_source(root, args):
    candidates = []
    for directory in (root, root / "bin"):
        for path in directory.glob("*"):
            if path.is_file() and re.search(r"(?:^|[-_])mcp(?:$|[-_.])", path.name.lower()):
                if path.suffix in (".py", ".js", ".cjs", ".mjs", ""):
                    candidates.append(path)
    if len(candidates) != 1:
        raise LaunchRequired("entry point is missing or ambiguous; paste the publisher's stdio launch command")
    entry = candidates[0]
    suffix = entry.suffix
    runtime = {".py": sys.executable, ".js": "node", ".mjs": "node", ".cjs": "node"}.get(suffix)
    command = runtime or str(entry)
    arguments = [str(entry)] if runtime else []
    return launch_config(package_id(entry.stem), {"command": command, "args": arguments}, root, args)
