"""Install MCP ZIPs without project-specific adapters through the operator API."""
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
from threading import Thread
import unittest
import zipfile

from install_http import CLI, GATEWAY, PLUGIN, Session, free_port, wait
from bundle_zip import NODE

STDIO = PLUGIN.replace('with open(os.environ["TEST_MARKER"],"a") as out:',
                       'with open(os.environ.get("TEST_MARKER", "pids"),"a") as out:')


class RemoteMcp(BaseHTTPRequestHandler):
    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "id" not in req:
            self.send_response(202)
            self.end_headers()
            return
        method = req["method"]
        if method == "initialize":
            result = {"protocolVersion": req["params"]["protocolVersion"],
                      "capabilities": {"tools": {}}, "serverInfo": {"name": "remote-fixture", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": [{"name": "math.sum", "inputSchema": {"type": "object"}}]}
        elif method == "tools/call":
            a = req["params"]["arguments"]
            result = {"content": [], "structuredContent": {"sum": a["a"] + a["b"]}}
        else:
            result = {}
        data = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_):
        pass


@contextmanager
def local_remote():
    with ThreadingHTTPServer(("127.0.0.1", 0), RemoteMcp) as server:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}/mcp"
        finally:
            server.shutdown()
            worker.join()


class ImportTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="alewo-generic-zip-")
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.home = self.root / "state"
        self.port = free_port()
        self.command = [str(CLI), "--home", str(self.home)]
        subprocess.run([*self.command, "setup", "--port", self.port, "--binary", str(GATEWAY)],
                       check=True, timeout=25, capture_output=True)
        self.addCleanup(subprocess.run, [*self.command, "stop"], check=True, timeout=15)
        self.session = Session(f"http://127.0.0.1:{self.port}/mcp", (self.home / "client.token").read_text().strip())
        self.addCleanup(self.session.close)

    def archive(self, name, files):
        source = self.root / f"{name}.zip"
        with zipfile.ZipFile(source, "w") as output:
            for filename, content in files.items():
                output.writestr(name + "/" + filename, content)
        return source

    def operator(self, source, *options, env=None, check=True):
        return subprocess.run([*self.command, "plugin", "install", str(source), *options],
                              env=env, check=check, timeout=180, capture_output=True, text=True)

    def install(self, source, ident, *options, env=None):
        digest = hashlib.sha256(source.read_bytes()).hexdigest()
        try:
            self.operator(source, *options, "--yes", "--expect-sha256", digest, env=env)
        except subprocess.CalledProcessError as error:
            self.fail(error.stdout + error.stderr)
        self.assertEqual(hashlib.sha256(source.read_bytes()).hexdigest(), digest)
        self.addCleanup(subprocess.run, [*self.command, "plugin", "uninstall", ident],
                        check=True, timeout=15, capture_output=True)
        code = f"async () => await alewo.callTool('{ident}','math.sum',{{a:19,b:23}})"
        wait(lambda: self.session.call("search", {"query": ""})["servers"] == 1, f"missing {ident} catalog")
        self.assertEqual(self.session.call("execute", {"code": code}), {"sum": 42})

    def test_config_and_selection(self):
        spec = {"type": "stdio", "command": "python3", "args": ["mcp.py"],
                "cwd": "${workspaceFolder}/service",
                "env": {"TEST_MARKER": "${env:FIXTURE_PATH}"}}
        source = self.archive("custom-archive", {"service/mcp.py": STDIO,
                              ".vscode/mcp.json": json.dumps({"servers": {"other": spec, "chosen": spec}})})
        rejected = self.operator(source, "--inspect", check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("chosen, other", rejected.stderr)
        marker = self.root / "execution"
        env = {**os.environ, "FIXTURE_PATH": str(marker)}
        inspected = self.operator(source, "--inspect", "--server", "chosen", env=env)
        self.assertIn("FIXTURE_PATH", inspected.stdout)
        self.assertNotIn(str(marker), inspected.stdout)
        self.assertFalse(marker.exists())
        self.install(source, "chosen", "--server", "chosen", env=env)
        self.assertTrue(marker.exists())

    def test_node_source(self):
        source = self.archive("node-repo", {"package.json": json.dumps({
            "name": "@org/sum-server", "bin": {"npm-fixture": "dist/server.cjs"},
            "scripts": {"build": "mkdir -p dist && cp source.cjs dist/server.cjs"}
        }), "source.cjs": NODE})
        self.install(source, "npm-fixture")

    def test_readme_config(self):
        config = {"mcpServers": {"documented-mcp": {"command": "python3", "args": ["src/server.py"]}}}
        fence = chr(96) * 3
        readme = f"# MCP server\n\n{fence}json\n{json.dumps(config)}\n{fence}\n"
        source = self.archive("documented", {"README.md": readme, "src/server.py": STDIO})
        self.install(source, "documented-mcp")

    def test_remote_config(self):
        with local_remote() as url:
            remote = {"type": "http", "url": url}
            config = {"mcpServers": {"remote-test": remote}}
            remote["headers"] = {"Authorization": "Bearer ${FIXTURE_TOKEN}"}
            protected = self.archive("remote-protected", {".mcp.json": json.dumps(config)})
            env = {**os.environ, "FIXTURE_TOKEN": "local-integration"}
            rejected = self.operator(protected, "--yes", env=env, check=False)
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn("requires HTTPS", rejected.stderr)
            self.assertNotIn(env["FIXTURE_TOKEN"], rejected.stdout + rejected.stderr)
            del remote["headers"]
            source = self.archive("remote-connector", {".mcp.json": json.dumps(config)})
            self.install(source, "remote-test")

    def test_no_entry_uses_publisher_command(self):
        source = self.archive("plain-source", {"src/server.py": STDIO})
        inspect = self.operator(source, "--inspect", check=False)
        self.assertIn("paste the publisher's stdio launch command", inspect.stderr)
        self.install(source, "plain-source", "--launch", "python3 src/server.py")


if __name__ == "__main__":
    unittest.main(verbosity=2)
