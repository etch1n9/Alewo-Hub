"""Operator commands: use the gateway, diagnose it, and control public access."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.request

import alewo_hub_notes as notes
from alewo_hub_package import install, purge_unregistered, require

# The gateway and the tunnel receive only what they need. Shell variables often hold credentials.
SERVICE_VARIABLES = {
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LANGUAGE", "TZ", "TMPDIR", "TEMP", "TMP",
    "SSL_CERT_FILE", "SSL_CERT_DIR", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
    "http_proxy", "https_proxy", "all_proxy", "no_proxy", "RUST_LOG", "RUST_BACKTRACE",
}


def service_environment(home=None):
    """Environment for a background service, plus the ${NAME} references in its configuration."""
    names = set(SERVICE_VARIABLES)
    if home is not None:
        enabled = home / "plugins/enabled"
        for path in (home / "alewo.toml", *(enabled.iterdir() if enabled.is_dir() else ())):
            try:
                names.update(re.findall(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}", path.read_text()))
            except (OSError, UnicodeError):
                pass
    return {key: value for key, value in os.environ.items()
            if key in names or key.startswith(("LC_", "ALEWO_"))}


class Gateway:
    """One MCP session with the local gateway."""

    def __init__(self, operator, home):
        self.url = operator.endpoint(operator.state(home))
        self._rpc = operator.rpc
        self._token = (home / "client.token").read_text().strip()
        self._http = urllib.request.build_opener(urllib.request.ProxyHandler({}), operator.NoRedirect())
        self._session, self._number = None, 0

    def __enter__(self):
        try:
            self._send("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                      "clientInfo": {"name": "alewo-hub-cli", "version": "1"}})
            self._send("notifications/initialized", notify=True)
        except urllib.error.URLError as error:
            raise ValueError("the gateway is not running; use start") from error
        return self

    def __exit__(self, *_):
        if self._session:
            try:
                self._open(method="DELETE").close()
            except OSError:
                pass

    def _open(self, data=None, method="POST"):
        headers = {"Authorization": "Bearer " + self._token, "Content-Type": "application/json",
                   "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-11-25"}
        if self._session:
            headers["Mcp-Session-Id"] = self._session
        return self._http.open(urllib.request.Request(self.url, data=data, headers=headers, method=method),
                               timeout=180)

    def _send(self, method, params=None, notify=False):
        self._number += 1
        message = {"jsonrpc": "2.0", "method": method, **({} if params is None else {"params": params})}
        if not notify:
            message["id"] = self._number
        with self._open(json.dumps(message).encode()) as reply:
            self._session = reply.headers.get("Mcp-Session-Id") or self._session
            return None if notify else self._rpc(reply, self._number)

    def call(self, tool, arguments):
        result = self._send("tools/call", {"name": tool, "arguments": arguments})
        text = result["content"][0]["text"]
        require(not result.get("isError"), text)
        return json.loads(text)


def tools(operator, home, query):
    with Gateway(operator, home) as gateway:
        print(json.dumps(gateway.call("search", {"query": query}), indent=2, ensure_ascii=False))


def run(operator, home, code):
    with Gateway(operator, home) as gateway:
        page = gateway.call("execute", {"code": code})
        # Large results arrive in pages; print them as the one value they are.
        if isinstance(page, dict) and "_result_id" in page:
            whole = [] if page["_encoding"] == "json_array_items" else ""
            while True:
                whole += page["data"]
                if page["_next_offset"] is None:
                    break
                page = gateway.call("search", {"query": f"@result {page['_result_id']} {page['_next_offset']}"})
            page = json.loads(whole) if isinstance(whole, str) else whole
        print(json.dumps(page, indent=2, ensure_ascii=False))


def update(operator, home, gateway, args):
    """Replace a plugin. The installed version keeps working until the new one is ready."""
    from contextlib import redirect_stdout
    from io import StringIO

    output = StringIO()
    with redirect_stdout(output):
        install(args.archive, argparse_copy(args, inspect=True), home, gateway)
    plan = json.loads(output.getvalue())
    ident = plan["id"]
    require((home / "plugins/installed" / f"{ident}.toml").is_file(),
            f"{ident} is not installed; use plugin install")
    if args.inspect:
        print(json.dumps(plan, ensure_ascii=False))
        return
    require(args.yes or (sys.stdin.isatty() and input(
        f"Replace {ident} with version {plan['version']}? [y/N] ").strip().lower() == "y"), "update cancelled")
    try:
        install(args.archive, argparse_copy(args, yes=True, inspect=False, replace=True,
                                            expect_sha256=plan["archive_sha256"]), home, gateway)
    except BaseException:
        print(f"The previous version of {ident} stays installed.", file=sys.stderr)
        raise
    purge_unregistered(home)
    notes.after_update(operator, home, ident)


def argparse_copy(args, **changes):
    from argparse import Namespace

    return Namespace(**{**vars(args), **changes})


def restart(operator, home):
    config = operator.state(home)
    if operator.gateway_pid(home, config):
        operator.stop_gateway(home, config)
    operator.start(home, config)


def online(operator, home):
    from alewo_hub_tunnel import make_online
    from alewo_hub_wizard import prepare_online_password, prepare_tunnel_account, print_remote_connection

    config = operator.state(home)
    require(config.get("session_recovery"), "run the installer and choose Reinstall/Repair first")
    if not (home / "oauth-password.json").is_file():
        require(sys.stdin.isatty(), "open a terminal to set the online password")
        prepare_online_password(operator, home)
    print_remote_connection(make_online(
        operator, home, config,
        request_tunnel_account=(lambda directory: prepare_tunnel_account(operator, directory))
        if sys.stdin.isatty() else None))


def up(operator, home):
    """Start everything: the gateway, the clients on this device, and public access."""
    from alewo_hub_wizard import CLIENT_NAMES, client_connected, configure_client

    require((home / "settings.json").is_file(), "not installed yet; run ./scripts/alewo-hub once")
    config = operator.state(home)
    operator.localize_config(home, config)
    running = operator.gateway_pid(home, config)
    if running and config.get("online_oauth"):
        arguments = Path(f"/proc/{running}/cmdline").read_bytes().split(b"\0")
        if b"--oauth-home" not in arguments:
            print("The running gateway was started without public access. Restarting it…", flush=True)
            operator.stop_gateway(home, config)
    operator.start(home, config)
    url = operator.endpoint(config)
    print(f"Local MCP      {url}", flush=True)

    token = (home / "client.token").read_text().strip()
    failed = False
    for client in ("claude", "codex"):
        if not shutil.which(client):
            print(f"{CLIENT_NAMES[client]:<14} not installed, skipped")
            continue
        try:
            if not client_connected(client, url, token):
                configure_client(client, url, token)
                require(client_connected(client, url, token), "the connection was not saved")
            print(f"{CLIENT_NAMES[client]:<14} connected", flush=True)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            failed = True
            print(f"{CLIENT_NAMES[client]:<14} {error}", flush=True)
    online(operator, home)
    require(not failed, "a client could not be connected; see above")


def offline(operator, home):
    from alewo_hub_tunnel import stop

    stop(operator, home)
    print("Public access is closed. The local gateway keeps running.")


def revoke(operator, home):
    """Sign out every remote client. They need the password to connect again."""
    running = operator.gateway_pid(home, operator.state(home))
    if running:
        operator.stop_gateway(home, operator.state(home))
    (home / "oauth-sessions.json").unlink(missing_ok=True)
    if running:
        operator.start(home, operator.state(home))
    print("All remote clients are signed out.")


def password(operator, home):
    from alewo_hub_wizard import prepare_online_password

    require(sys.stdin.isatty(), "open a terminal to change the online password")
    path = home / "oauth-password.json"
    previous = path.read_bytes() if path.is_file() else None
    path.unlink(missing_ok=True)
    try:
        prepare_online_password(operator, home)
    except BaseException:
        if previous is not None and not path.exists():
            operator.replace_private(path, previous)
        raise
    revoke(operator, home)


def logs(home, lines):
    path = home / "gateway.log"
    require(path.is_file(), "there is no gateway log yet")
    with path.open("rb") as stream:
        stream.seek(max(0, path.stat().st_size - 256 * 1024))
        tail = stream.read().decode(errors="replace").splitlines()[-lines:]
    print(re.sub(r"\x1b\[[0-9;]*m", "", "\n".join(tail)) or "The log is empty.")


def doctor(operator, home):
    """Read-only health report. Returns whether everything required works."""
    checks = []

    def add(name, good, detail="", *, required=True):
        checks.append({"check": name, "status": "ok" if good else "problem" if required else "note",
                       **({"detail": detail} if detail else {})})

    config = operator.state(home)
    binary = Path(config["binary"])
    add("gateway binaries", all(os.access(binary.with_name(name), os.X_OK)
                                for name in ("alewo-hub", "alewo-hub-worker")), str(binary.parent))
    try:
        tomllib.loads((home / "alewo.toml").read_text())
        add("configuration", True)
    except (OSError, ValueError) as error:
        add("configuration", False, str(error))
    open_files = [path.name for path in home.iterdir() if path.is_file() and path.name != "operator.lock"
                  and path.stat().st_mode & 0o077]
    add("private files", not home.stat().st_mode & 0o077, f"{home} must be readable only by you")
    if open_files:
        add("file modes", False, "readable by others: " + ", ".join(sorted(open_files)), required=False)
    pid = operator.gateway_pid(home, config)
    running = bool(pid) and operator.ready(home, config)
    add("gateway", running, operator.endpoint(config) if running else "not responding; use start")
    if running:
        rss = next((int(line.split()[1]) // 1024 for line in Path(f"/proc/{pid}/status").read_text().splitlines()
                    if line.startswith("VmRSS:")), 0)
        add("memory", rss < 1024, f"{rss} MiB")
        try:
            started = time.perf_counter()
            with Gateway(operator, home) as gateway:
                value = gateway.call("execute", {"code": "async () => 6 * 7"})
                counts = gateway.call("search", {"query": ""})
            add("sandbox", value == 42, f"{(time.perf_counter() - started) * 1000:.0f} ms")
            add("plugins", True, f"{counts['servers']} active, {counts['tools']} tools")
        except (OSError, ValueError, KeyError) as error:
            add("sandbox", False, str(error)[:300])
    listed = home / "plugins/installed"
    if listed.is_dir():
        for path in sorted(listed.glob("*.toml")):
            server = next(iter(tomllib.loads(path.read_text()).get("servers", {}).values()), {})
            cache = server.get("catalog_cache")
            if cache and not Path(cache).is_file():
                add(f"plugin {path.stem}", False, "package files are missing; install it again")
                continue
            try:
                found = notes.review(home, path.stem)
            except (OSError, ValueError, KeyError) as error:
                add(f"notes {path.stem}", False, str(error)[:300], required=False)
                continue
            if not found["complete"]:
                add(f"notes {path.stem}", False, "; ".join(
                    found["missing"][:3] + ([found["outdated"]] if "outdated" in found else [])), required=False)
    from alewo_hub_tunnel import details
    active = details(home)
    if active:
        add("public access", operator.probe(home, config, active["url"], public=True), active["url"])
    else:
        add("public access", True, "off")
    for client in ("claude", "codex"):
        add(client, bool(shutil.which(client)), "" if shutil.which(client) else "not installed", required=False)
    print(json.dumps(checks, indent=2, ensure_ascii=False))
    return all(entry["status"] != "problem" for entry in checks)
