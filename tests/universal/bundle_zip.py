"""Import standard MCP Bundles through the live gateway."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import zipfile

from install_http import CLI, GATEWAY, PLUGIN, Session, free_port, wait

NODE = """
const readline = require("node:readline");
readline.createInterface({input: process.stdin}).on("line", (line) => {
    const {id, method, params} = JSON.parse(line);
    if (id === undefined) return;
    const result = {
        initialize: {protocolVersion: params?.protocolVersion,
            serverInfo: {name: "bundle-fixture", version: "1.0"}, capabilities: {tools: {}}},
        "tools/list": {tools: [{name: "math.sum",
            inputSchema: {type: "object", properties: {a: {type: "number"}, b: {type: "number"}}}}]},
        "tools/call": {content: [], structuredContent: {sum: params?.arguments?.a + params?.arguments?.b}}
    }[method] ?? {};
    console.log(JSON.stringify({jsonrpc: "2.0", id, result}));
});
"""


def bundles(project):
    home = project / "state"
    command = [str(CLI), "--home", str(home)]
    port = free_port()
    subprocess.run([*command, "setup", "--port", port, "--binary", str(GATEWAY)], check=True, timeout=25)
    try:
        session = Session(f"http://127.0.0.1:{port}/mcp", (home / "client.token").read_text().strip())
        cases = [("binary", "binary-launcher", PLUGIN), ("python", "server.py", PLUGIN)]
        if shutil.which("node"):
            cases.append(("node", "server.cjs", NODE))
        for number, (kind, entry, source) in enumerate(cases, 1):
            ident = f"bundle-{kind}"
            archive = project / f"{ident}.mcpb"
            runtime = {"binary": "${__dirname}/" + entry, "node": "node", "python": "python3"}[kind]
            args = [] if kind == "binary" else ["${__dirname}/" + entry]
            config = {"command": runtime, "args": args}
            manifest = {"manifest_version": "0.4", "name": ident, "version": "1.0.0",
                        "server": {"type": kind, "entry_point": entry, "mcp_config": config}}
            if kind != "node":
                config["env"] = {"TEST_MARKER": "${user_config.marker}"}
                manifest["user_config"] = {"marker": {"type": "string", "required": True}}
            with zipfile.ZipFile(archive, "w") as out:
                out.writestr("manifest.json", json.dumps(manifest))
                out.writestr(entry, source)
            archive_sha256 = hashlib.sha256(archive.read_bytes()).hexdigest()
            subprocess.run([*command, "plugin", "install", str(archive), "--yes",
                            "--expect-sha256", archive_sha256],
                           env={**os.environ, "TEST_MARKER": str(project / "bundle-pids")},
                           check=True, timeout=35)
            wait(lambda: session.call("search", {"query": ""})["servers"] == number,
                 f"{ident} missing from the catalog")
            code = f"async () => await alewo.callTool('{ident}','math.sum',{{a:19,b:23}})"
            assert session.call("execute", {"code": code}) == {"sum": 42}
            assert hashlib.sha256(archive.read_bytes()).hexdigest() == archive_sha256
            print(f"MCP Bundle {kind}: tool result 42, archive unchanged", flush=True)
        session.close()
    finally:
        subprocess.run([*command, "stop"], check=True, timeout=15)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="alewo-bundle-test-") as temporary:
        project = Path(temporary)
        bundles(project)
