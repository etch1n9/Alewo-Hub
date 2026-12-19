"""Drive the installer through a real TTY, then verify both client configs and MCP."""
import base64
import errno
import hashlib
import html
import json
import http.client
import os
from pathlib import Path
import pty
import re
import selectors
import secrets
import signal
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.parse
import zipfile

from install_http import CLI, PLUGIN, PROTO, Session, free_port, gone, wait


class Terminal:
    def __init__(self, command, env):
        self.master, slave = pty.openpty()
        self.process = subprocess.Popen(command, env=env, stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)
        self.buffer = b""

    def answer(self, prompt, answer=None):
        needle = prompt.encode()
        end = time.monotonic() + 30
        with selectors.DefaultSelector() as selector:
            selector.register(self.master, selectors.EVENT_READ)
            while needle not in self.buffer:
                remaining = end - time.monotonic()
                if remaining <= 0 or not selector.select(remaining):
                    raise AssertionError(f"Prompt missing: {prompt!r}, transcript: {self.buffer[-3500:]!r}")
                try:
                    block = os.read(self.master, 16384)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    block = b""
                if not block:
                    raise AssertionError(f"Wizard exited before {prompt!r}: {self.buffer[-3500:]!r}")
                self.buffer += block
        _, _, self.buffer = self.buffer.partition(needle)
        if answer is not None:
            os.write(self.master, (answer + "\n").encode())

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            self.process.wait(timeout=8)
        if self.master is not None:
            os.close(self.master)
            self.master = None


def main():
    assert all(shutil.which(client) for client in ("claude", "codex")), "Install both clients for this regression."
    with tempfile.TemporaryDirectory(prefix="universal-wizard-") as stage:
        project = Path(stage)
        home = project / "operator"
        profile = project / "profile"
        claude = profile / ".claude"
        codex = profile / ".codex"
        claude.mkdir(parents=True)
        codex.mkdir()
        marker = project / "plugin-pids"
        env = {**os.environ, "HOME": str(profile), "CLAUDE_CONFIG_DIR": str(claude),
               "CODEX_HOME": str(codex), "OPENAI_API_KEY": "", "ALEWO_HUB_TOKEN": ""}
        archive = project / "file with spaces.zip"
        with zipfile.ZipFile(archive, "w") as package:
            package.writestr("alewo-hub.json", json.dumps(
                {"format": 1, "id": "wizard-test", "version": "1", "transport": "stdio",
                 "command": "server", "secrets": ["TEST_MARKER"]}))
            package.writestr("server", PLUGIN)
        claude_path = claude / ".claude.json"
        original = {"type": "http", "url": "http://127.0.0.1:1/mcp"}
        claude_path.write_text(json.dumps({"mcpServers": {"alewo-hub": original}}))
        codex_path = codex / "config.toml"
        saved_text = '# existing comment\n[mcp_servers.alewo-hub]\nurl = "http://127.0.0.1:1/mcp"\n'
        codex_path.write_text(saved_text)
        command = [str(CLI), "--home", str(home)]
        wizard = None
        try:
            with socket.socket() as occupied:
                occupied.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                try:
                    occupied.bind(("127.0.0.1", 7777))
                    occupied.listen()
                except OSError as error:
                    if error.errno != errno.EADDRINUSE:
                        raise
                wizard = Terminal(command, env)
                wizard.answer("Gateway lokal siap.")
                port = json.loads((home / "settings.json").read_text())["port"]
                assert port != 7777
            wizard.answer("1. Make Online")
            wizard.answer("2. Close")
            wizard.answer("Pilihan [2]:", "2")
            assert wizard.process.wait(timeout=10) == 0
            wizard.close()
            assert json.loads(claude_path.read_text())["mcpServers"] == {"alewo-hub": original}
            assert codex_path.read_text() == saved_text
            wizard = Terminal([*command, "manage"], env)
            wizard.answer("Pilihan [3]:", "2")
            wizard.answer("Pilihan [0]:", "3")
            wizard.answer("Claude Code dikonfigurasi sebagai alewo-hub-2.")
            wizard.answer("Codex dikonfigurasi sebagai alewo-hub-2.")
            wizard.answer("Pilihan [3]:", "1")
            wizard.answer("Pilihan [1]:", "")
            wizard.answer("Path file ZIP:", str(archive))
            wizard.answer("Pasang dan aktifkan plugin ini? [y/N]:", "y")
            wizard.answer("TEST_MARKER:", str(marker))
            wizard.answer("Installed wizard-test.")
            wizard.answer("Pilihan [3]:")

            token = (home / "client.token").read_text().strip()
            url = f"http://127.0.0.1:{port}/mcp"
            cc = json.loads(claude_path.read_text())["mcpServers"]
            cx = tomllib.loads(codex_path.read_text())["mcp_servers"]
            assert cc["alewo-hub"] == original and cx["alewo-hub"] == {"url": original["url"]}
            assert "# existing comment" in codex_path.read_text()
            assert cc["alewo-hub-2"]["headers"] == {"Authorization": "Bearer " + token}
            assert cx["alewo-hub-2"]["http_headers"] == {"Authorization": "Bearer " + token}
            assert all(path.stat().st_mode & 0o777 == 0o600 for path in (claude_path, codex_path))
            assert (profile / ".claude/skills/alewo-hub/SKILL.md").is_file()
            assert (profile / ".agents/skills/alewo-hub/SKILL.md").is_file()
            for client_url in (cc["alewo-hub-2"]["url"], cx["alewo-hub-2"]["url"]):
                assert client_url == url
                session = Session(client_url, token)
                wait(lambda: session.call("search", {"query": ""})["servers"] == 1, "package not published")
                result = session.call("execute", {"code": "async () => await alewo.callTool('wizard-test','math.sum',{a:19,b:23})"})
                assert result == {"sum": 42}, result
                session.close()
            gateway = int((home / "gateway.pid").read_text())

            # Re-entering client configuration must reuse the same two entries.
            os.write(wizard.master, b"2\n")
            wizard.answer("Pilihan [0]:", "3")
            wizard.answer("Claude Code dikonfigurasi sebagai alewo-hub-2.")
            wizard.answer("Codex dikonfigurasi sebagai alewo-hub-2.")
            wizard.answer("Pilihan [3]:", "3")
            assert wizard.process.wait(timeout=10) == 0
            wizard.close()

            original_config = (home / "alewo.toml").read_text() + "\n# user configuration\n"
            (home / "alewo.toml").write_text(original_config)
            registered = (home / "plugins" / "enabled" / "wizard-test").read_bytes()

            wizard = Terminal(command, env)
            wizard.answer("Instalasi Alewo-Hub terdeteksi.")
            wizard.answer("1. Reinstall/Repair")
            wizard.answer("2. Make Online")
            wizard.answer("3. Close")
            wizard.answer("Pilihan [3]:", "1")
            wizard.answer("Instalasi sehat.")
            assert int((home / "gateway.pid").read_text()) == gateway
            wizard.answer("Pilihan [3]:", "3")
            assert wizard.process.wait(timeout=10) == 0
            wizard.close()

            config = json.loads((home / "settings.json").read_text())
            binary = Path(config["binary"])
            worker = binary.with_name("alewo-hub-worker")
            worker.unlink()
            binary.unlink()
            binary.write_bytes(b"damaged")
            (home / "gateway.pid").unlink()
            (home / "settings.json").unlink()
            (home / "vscode-mcp.json").unlink()
            wizard = Terminal(command, env)
            wizard.answer("Instalasi Alewo-Hub terdeteksi.")
            wizard.answer("Pilihan [3]:", "1")
            wizard.answer("Checksum alewo-hub tidak cocok.")
            wizard.answer("alewo-hub-worker hilang.")
            wizard.answer("Gateway lokal siap.")
            wizard.answer("Pilihan [3]:", "3")
            assert wizard.process.wait(timeout=10) == 0
            wait(lambda: gone(gateway), "old gateway still active after repair")
            assert worker.is_file() and binary.stat().st_size > 1000
            assert len(list((home / "runtime").iterdir())) == 1
            assert token == (home / "client.token").read_text().strip()
            assert (home / "alewo.toml").read_text() == original_config
            assert (home / "plugins" / "enabled" / "wizard-test").read_bytes() == registered
            session = Session(url, token)
            wait(lambda: session.call("search", {"query": ""})["servers"] == 1, "repaired plugin catalog missing")
            assert session.call("execute", {"code": "async () => await alewo.callTool('wizard-test','math.sum',{a:19,b:23})"}) == {"sum": 42}
            session.close()
            tunnel_transport(home, port, token)
            subprocess.run([*command, "stop"], check=True, timeout=15, capture_output=True)
            print(json.dumps({"tty": True, "commands_required_after_launch": 0,
                              "existing_client_entries_preserved": True, "occupied_default_port_fallback": True, "claude": True,
                              "codex": True, "zip": True, "actual_result": {"sum": 42}}))
        finally:
            if wizard:
                wizard.close()
            if (home / "gateway.pid").exists():
                subprocess.run([*command, "stop"], check=False, timeout=15)


def tunnel_transport(home, port, token):
    # Use the exact Host and protocol headers the connector sends upstream.
    # The password hash is slow on purpose. An unoptimized build can need 15 seconds for it.
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    headers = {"Host": "alewo-hub-tunnel.localhost", "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": PROTO}

    def request(method, rpc=None, *, path="/mcp", form=None, auth=None):
        request_headers = dict(headers)
        if auth:
            request_headers["Authorization"] = "Bearer " + auth
        body = json.dumps(rpc) if rpc is not None else None
        if form is not None:
            body = urllib.parse.urlencode(form)
            request_headers["Content-Type"] = "application/x-www-form-urlencoded"
        connection.request(method, path, body, request_headers)
        with connection.getresponse() as reply:
            return reply.status, dict((key.lower(), value) for key, value in reply.getheaders()), reply.read()

    def post(method, params, identifier=None):
        data = {"jsonrpc": "2.0", "method": method, "params": params}
        if identifier is not None:
            data["id"] = identifier
        return request("POST", data)

    try:
        issuer = "https://tunnel-regression.example"
        (home / "oauth-origin").write_text(issuer + "\n")
        password = secrets.token_urlsafe(20)
        salt = secrets.token_bytes(16)

        def b64(value):
            return base64.urlsafe_b64encode(value).decode().rstrip("=")

        hashed = hashlib.scrypt(password.encode(), salt=salt, n=2**15, r=8, p=3,
                                maxmem=64 * 1024 * 1024, dklen=32)
        (home / "oauth-password.json").write_text(json.dumps({"salt": b64(salt), "hash": b64(hashed)}))
        status, response_headers, _ = request("GET", auth=token)
        assert status == 401 and "resource_metadata=" in response_headers["www-authenticate"]
        status, _, _ = request("POST", path="/_alewo/online-probe", auth=token)
        assert status == 404
        redirect = "http://127.0.0.1:31691/callback"
        status, _, data = request("POST", {"redirect_uris": [redirect]}, path="/register")
        assert status == 201
        client = json.loads(data)["client_id"]
        verifier = secrets.token_urlsafe(40)
        query = urllib.parse.urlencode({
            "response_type": "code", "client_id": client, "redirect_uri": redirect,
            "code_challenge_method": "S256", "code_challenge": b64(hashlib.sha256(verifier.encode()).digest()),
            "resource": issuer + "/mcp",
        })
        status, _, data = request("GET", path="/authorize?" + query)
        assert status == 200
        transaction = re.search(rb'name="transaction" value="([\w-]+)"', data)[1].decode()
        status, _, data = request("POST", path="/authorize", form={"transaction":transaction,"password":password})
        assert status == 200
        callback = html.unescape(re.search(rb'content="0;url=([^"]+)"', data)[1].decode())
        code = urllib.parse.parse_qs(urllib.parse.urlsplit(callback).query)["code"][0]
        status, _, data = request("POST", path="/token", form={
            "grant_type":"authorization_code","client_id":client,"redirect_uri":redirect,
            "code":code,"code_verifier":verifier,
        })
        assert status == 200
        headers["Authorization"] = "Bearer " + json.loads(data)["access_token"]
        assert request("GET")[0] == 405
        status, response_headers, data = post("initialize", {"protocolVersion": PROTO, "capabilities": {},
            "clientInfo": {"name": "tunnel-regression", "version": "1"}}, 1)
        assert status == 200 and response_headers["content-type"] == "application/json"
        assert json.loads(data)["result"]["serverInfo"]["name"] == "alewo-hub"
        headers["Mcp-Session-Id"] = response_headers["mcp-session-id"]
        assert post("notifications/initialized", {})[0] == 202
        status, response_headers, data = post("tools/list", {}, 2)
        assert status == 200 and response_headers["content-type"] == "application/json"
        assert {tool["name"] for tool in json.loads(data)["result"]["tools"]} == {"search", "execute"}
        status, _, data = post("tools/call", {"name": "execute",
            "arguments": {"code": "async () => await alewo.callTool('wizard-test','math.sum',{a:20,b:22})"}}, 3)
        assert status == 200 and json.loads(json.loads(data)["result"]["content"][0]["text"]) == {"sum": 42}
        gateway = int((home / "gateway.pid").read_text())
        os.kill(gateway, signal.SIGKILL)
        wait(lambda: gone(gateway), "old gateway still running")
        subprocess.run([str(CLI), "--home", str(home), "start"], check=True, timeout=15, capture_output=True)
        assert int((home / "gateway.pid").read_text()) != gateway
        connection.close()
        status, _, data = post("tools/list", {}, 4)
        assert status == 200 and {tool["name"] for tool in json.loads(data)["result"]["tools"]} == {"search", "execute"}
        assert (home / "oauth-sessions.json").stat().st_mode & 0o777 == 0o600
        assert request("DELETE")[0] in (200, 202, 204)
        assert post("tools/list", {}, 5)[0] == 404
        print(json.dumps({"stateful_tunnel_transport": "application/json", "auth": 401,
                          "tools": ["search", "execute"], "result": 42, "session_closed": True, "session_recovered": True}))
    finally:
        connection.close()


def local_only():
    with tempfile.TemporaryDirectory(prefix="universal-local-only-") as stage:
        root = Path(stage)
        home = root/"state"
        for subcommand in (("setup", "--mode", "online"), ("setup", "--public-url", "https://example.invalid/mcp"),
                           ("status", "--online"), ("plugin", "install", "--ssh", "example.invalid")):
            result = subprocess.run([str(CLI), "--home", str(home), *subcommand],
                                    capture_output=True, timeout=10)
            assert result.returncode == 2 and not home.exists(), subcommand
        token = root/"token"
        token.write_text("x"*32)
        from install_http import GATEWAY
        result = subprocess.run([str(GATEWAY), "http", "--listen", "0.0.0.0:0", "--auth-token-file", str(token)],
                                capture_output=True, text=True, timeout=10)
        assert result.returncode and "listener must be loopback" in result.stderr, result
        print(json.dumps({"initial_mode": "local", "remote_options_rejected": True, "non_loopback_bind_rejected": True}))


def migrate_previous_installation():
    with tempfile.TemporaryDirectory(prefix="universal-migration-") as stage:
        home = Path(stage)
        command = [str(CLI), "--home", stage]
        from install_http import GATEWAY
        port = free_port()
        subprocess.run([*command, "setup", "--port", port, "--binary", str(GATEWAY)],
                       capture_output=True, check=True, timeout=15)
        legacy_gateway = int((home/"gateway.pid").read_text())
        token = (home/"client.token").read_text().strip()
        public = "https://legacy.example.invalid/mcp"
        settings = home/"settings.json"
        config = json.loads(settings.read_text())
        config.update(public_url=public, caddy=sys.executable)
        settings.write_text(json.dumps(config))
        vscode = home/"vscode-mcp.json"
        template = json.loads(vscode.read_text())
        template["servers"]["alewo-hub"]["url"] = public
        vscode.write_text(json.dumps(template))
        previous_proxy_config = home/"Caddyfile"
        previous_proxy_config.write_text("# fixture for the previous managed process")
        proxy = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)",
                                  "run", str(previous_proxy_config)])
        (home/"proxy.pid").write_text(str(proxy.pid))
        try:
            subprocess.run([*command, "start"], check=True, timeout=28, capture_output=True)
            assert proxy.wait(timeout=8) < 0
            assert gone(legacy_gateway)
            assert not (home/"proxy.pid").exists()
            config = json.loads(settings.read_text())
            assert set(config) == {"port", "binary"} and config["port"] == int(port)
            url = f"http://127.0.0.1:{port}/mcp"
            assert json.loads(vscode.read_text())["servers"]["alewo-hub"]["url"] == url
            assert previous_proxy_config.is_file()
            session = Session(url, token)
            assert session.call("search", {"query": ""})["servers"] == 0
            session.close()
            print(json.dumps({"legacy_proxy_retired": True, "local_gateway_restarted": True,
                              "existing_config_file_kept": True, "same_client_token": True}))
        finally:
            if proxy.poll() is None:
                proxy.terminate()
                proxy.wait(timeout=5)
            subprocess.run([*command, "stop"], check=True, timeout=15, capture_output=True)


if __name__ == "__main__":
    main()
    local_only()
    migrate_previous_installation()
