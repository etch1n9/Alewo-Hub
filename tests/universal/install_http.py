"""Integration regression for the operator workflow and lazy plugin lifecycle."""
import concurrent.futures
import json
import os
import signal
import shutil
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
GATEWAY = ROOT / "target/debug/alewo-hub"
CLI = ROOT / "scripts/alewo-hub"
PROTO = "2025-11-25"

PLUGIN = r"""#!/usr/bin/python3
import json, os, signal, subprocess, sys, time
timer = subprocess.Popen(["/usr/bin/sleep", "300"])
with open(os.environ["TEST_MARKER"],"a") as out:
    print(os.getpid(),timer.pid,file=out)
def stop(signum, frame):
    if timer.poll() is None:
        timer.terminate()
    timer.wait()
    sys.exit(0)
signal.signal(signal.SIGTERM, stop)
try:
    for line in sys.stdin:
        msg = json.loads(line)
        if "id" not in msg:
            continue
        method = msg["method"]
        if method == "initialize":
            result = {"protocolVersion": msg["params"]["protocolVersion"],"capabilities":{"tools":{}},
                      "serverInfo":{"name":"zip-fixture","version":"1"}}
        elif method == "tools/list":
            result = {"tools":[{"name":"math.sum","description":"Sum local integers","inputSchema":{
                "type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"]}}]}
        elif method == "tools/call":
            a = msg["params"]["arguments"]
            if a.get("pause"):
                time.sleep(4)
            result = {"content":[{"type":"text","text":json.dumps({"sum":a["a"]+a["b"]})}],
                      "structuredContent":{"sum":a["a"]+a["b"]}}
        else:
            result = {}
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":result}),flush=True)
finally:
    if timer.poll() is None:
        timer.terminate()
    timer.wait()
"""


def wait(predicate, desc, timeout=12):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(.1)
    raise AssertionError(desc)


def gone(pid):
    try:
        state = Path(f"/proc/{pid}/stat").read_text().rsplit(")",1)[1].split()[0]
        return state == "Z"
    except (FileNotFoundError, ProcessLookupError):
        return True


class Session:
    def __init__(self, url, token):
        self.url, self.token = url, token
        self.next_id = 2
        response = self.post("initialize", {"protocolVersion": PROTO,"capabilities":{},
                             "clientInfo":{"name":"install-http-test","version":"1"}}, 1)
        with response:
            self.session_id = response.headers["Mcp-Session-Id"]
            assert self.payload(response)["result"]["protocolVersion"]
        self.post("notifications/initialized", {}, None).close()

    def post(self, method, params, id):
        headers = {"Content-Type":"application/json","Accept":"application/json, text/event-stream",
                   "Authorization":"Bearer "+self.token,"MCP-Protocol-Version":PROTO}
        if hasattr(self, "session_id"):
            headers["Mcp-Session-Id"] = self.session_id
        payload = {"jsonrpc":"2.0","method":method,"params":params}
        if id is not None:
            payload["id"] = id
        return urllib.request.urlopen(urllib.request.Request(self.url, json.dumps(payload).encode(),
                                      headers=headers), timeout=15)

    def close(self):
        request = urllib.request.Request(self.url, method="DELETE", headers={
            "Authorization": "Bearer " + self.token,
            "Mcp-Session-Id": self.session_id,
            "MCP-Protocol-Version": PROTO,
        })
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                assert response.status in (200, 202, 204), response.status
        except urllib.error.HTTPError as error:
            if error.code != 404:
                raise

    @staticmethod
    def payload(response):
        for line in response:
            if line.startswith(b"data:") and line[5:].strip():
                obj=json.loads(line[5:])
                if "result" in obj or "error" in obj:
                    return obj
        raise AssertionError("missing MCP response")

    def call(self, tool, args):
        request_id = self.next_id
        self.next_id += 1
        with self.post("tools/call", {"name":tool,"arguments":args}, request_id) as response:
            result=self.payload(response)["result"]
            assert not result.get("isError"), result
            return json.loads(result["content"][0]["text"])


def test():
    with tempfile.TemporaryDirectory(prefix="universal-installed-") as directory:
        root = Path(directory)
        home = root/"state"
        marker = root/"pids"
        env = {**os.environ, "TEST_MARKER":str(marker)}
        with socket.socket() as sock:
            sock.bind(("127.0.0.1",0))
            port = str(sock.getsockname()[1])
        cli=[str(CLI),"--home",str(home)]
        cmds=[*cli,"setup","--mode","local","--port",port,"--binary",str(GATEWAY)]
        try:
            subprocess.run(cmds, env=env, check=True, timeout=20)
        except subprocess.SubprocessError:
            print((home/"gateway.log").read_text())
            raise
        gateway_pid=int((home/"gateway.pid").read_text())
        try:
            url=f"http://127.0.0.1:{port}/mcp"
            token=(home/"client.token").read_text().strip()
            authorized = {"Authorization": f"Bearer {token}"}
            for additional,status in (({},401), ({**authorized, "Origin": "https://example.invalid"},403),
                                      ({**authorized, "Host": "example.invalid"},403)):
                try:
                    urllib.request.urlopen(urllib.request.Request(url,b'{}',headers={
                        "Content-Type":"application/json","Accept":"application/json, text/event-stream",
                        **additional}), timeout=5)
                    raise AssertionError("invalid request accepted")
                except urllib.error.HTTPError as err:
                    assert err.code == status, err.code
            first, second=Session(url,token),Session(url,token)
            with first.post("tools/list",{},3) as response:
                tools = first.payload(response)["result"]["tools"]
                assert {tool["name"] for tool in tools} == {"search","execute"}
            assert first.call("search",{"query":""})["servers"] == 0
            archive=root/"example.zip"
            with zipfile.ZipFile(archive,"w",zipfile.ZIP_DEFLATED) as zipped:
                zipped.writestr("example/alewo-hub.json",json.dumps({
                    "format":1,"id":"example","version":"1.0","transport":"stdio",
                    "command":"server.py","secrets":["TEST_MARKER"],
                }))
                zipped.writestr("example/server.py",PLUGIN)
            commands=[*cli,"plugin","install",str(archive),"--idle-secs","2"]
            subprocess.run([*commands,"--inspect"],env=env,check=True,timeout=10)
            assert not marker.exists()
            mismatch = subprocess.run([*commands,"--yes","--expect-sha256","0"*64],
                                      env=env,capture_output=True,timeout=10)
            assert mismatch.returncode == 1 and not marker.exists()
            subprocess.run([*commands,"--yes"],env=env,check=True,timeout=25)
            def instances():
                return [tuple(map(int,line.split())) for line in marker.read_text().splitlines()]
            assert len(instances()) == 1, instances()
            wait(lambda: all(gone(pid) for pid in instances()[0]),"catalog probe process survived")
            wait(lambda: first.call("search",{"query":""})["servers"] == 1,"catalog not published")
            assert first.call("search",{"query":"example/math/sum"})["tool"]["name"] == "sum"
            assert len(instances()) == 1, "search started plugin"
            code="async () => await alewo.callTool('example','math.sum',{a:19,b:23,pause:true})"
            with concurrent.futures.ThreadPoolExecutor(2) as executor:
                left=executor.submit(first.call,"execute",{"code":code})
                right=executor.submit(second.call,"execute",{"code":code.replace(",pause:true","")})
                wait(lambda: len(instances()) >= 2,"tool call did not start plugin")
                time.sleep(2.5)
                assert len(instances()) == 2 and not gone(instances()[1][0]), instances()
                results = (left.result(), right.result())
                assert results == ({"sum":42}, {"sum":42}), results
            wait(lambda: all(gone(pid) for pid in instances()[1]),"idle process or child survived")
            assert first.call("search",{"query":""})["tools"] == 1 and len(instances()) == 2
            assert second.call("execute",{"code":code.replace(",pause:true","")}) == {"sum":42}
            assert len(instances()) == 3
            # A package can be revoked while an HTTP request still holds its old generation.
            with concurrent.futures.ThreadPoolExecutor(1) as executor:
                active = executor.submit(second.call,"execute",{"code":code})
                time.sleep(.5)
                subprocess.run([*cli,"plugin","disable","example"],check=True,timeout=5)
                wait(lambda: first.call("search",{"query":""})["servers"] == 0,"revoked backend still published")
                assert active.result() == {"sum":42}
            wait(lambda: all(gone(pid) for pid in instances()[2]),"revoked process or child survived")
            assert int((home/"gateway.pid").read_text()) == gateway_pid
            subprocess.run([*cli,"plugin","uninstall","example"],check=True,timeout=5)
            assert not list((home/"plugins/packages").iterdir()), "uninstalled package retained"
            subprocess.run([*cli,"stop"],check=True,timeout=15)
            wait(lambda: gone(gateway_pid),"managed CLI did not stop the gateway")
            print(json.dumps({"catalog_probe":instances()[0],"first_call_shared":instances()[1],
                              "restarted":instances()[2],"http_mcp":True,"zip":True,"hot_reload":True}))
        except Exception:
            print((home/"gateway.log").read_text())
            raise
        finally:
            if not gone(gateway_pid):
                os.kill(gateway_pid,signal.SIGTERM)
                wait(lambda: gone(gateway_pid),"gateway did not stop")


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        return str(sock.getsockname()[1])


def client_test():
    with tempfile.TemporaryDirectory(prefix="universal-clients-") as sandbox:
        root = Path(sandbox)
        home = root/"gateway"
        profile = root/"client"
        (profile/".codex").mkdir(parents=True)
        env = {**os.environ, "HOME":str(profile), "CODEX_HOME":str(profile/".codex"),
               "CLAUDE_CONFIG_DIR":str(profile/".claude")}
        port = free_port()
        cli = [str(CLI), "--home", str(home)]
        subprocess.run([*cli,"setup","--port",port,"--binary",str(GATEWAY),"--skills","claude","codex"],
                       env=env,check=True,timeout=15)
        gateway_pid = int((home/"gateway.pid").read_text())
        try:
            url = f"http://127.0.0.1:{port}/mcp"
            token = (home/"client.token").read_text().strip()
            env["ALEWO_HUB_TOKEN"] = token
            assert json.loads((home/"vscode-mcp.json").read_text())["servers"]["alewo-hub"]["url"] == url
            assert (profile/".agents/skills/alewo-hub/SKILL.md").is_file()
            assert (profile/".claude/skills/alewo-hub/SKILL.md").is_file()
            claude, codex = shutil.which("claude"), shutil.which("codex")
            if claude:
                subprocess.run([claude,"mcp","add","--transport","http","--scope","user","alewo-hub",
                                url,"--header","Authorization: Bearer "+token],
                               env=env,check=True,stdout=subprocess.DEVNULL,timeout=15)
                checked = subprocess.run([claude,"mcp","list"],env=env,check=True,capture_output=True,timeout=20)
                assert b"alewo-hub" in checked.stdout and b"Connected" in checked.stdout, checked.stdout
            if codex:
                subprocess.run([codex,"mcp","add","alewo-hub","--url",url,"--bearer-token-env-var","ALEWO_HUB_TOKEN"],
                               env=env,check=True,stdout=subprocess.DEVNULL,timeout=15)
                checked = subprocess.run([codex,"mcp","get","alewo-hub","--json"],env=env,check=True,capture_output=True,timeout=15)
                registered = json.loads(checked.stdout)["transport"]
                assert registered["url"] == url and registered["bearer_token_env_var"] == "ALEWO_HUB_TOKEN"
            print(json.dumps({"loopback":True,"claude_connected":bool(claude),
                              "codex_registered":bool(codex),"vscode_config":True}))
        finally:
            subprocess.run([*cli,"stop"],env=env,check=True,timeout=15)
            wait(lambda: gone(gateway_pid),"gateway did not stop")


if __name__ == "__main__":
    test()
    client_test()
