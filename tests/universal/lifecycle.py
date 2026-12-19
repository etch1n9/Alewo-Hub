"""End-to-end MCP protocol test using the upstream arithmetic and echo fixture.
No application-specific plugin is part of the framework.
"""
import asyncio
import json
from pathlib import Path
import subprocess
import tempfile
import os
import time
import statistics

ROOT = Path(__file__).resolve().parents[2]
BIN = ROOT / "target/debug/alewo-hub"
FIXTURE = ROOT / "target/debug/alewo-test-server"

async def main():
    with tempfile.TemporaryDirectory(prefix="lifecycle-", dir=ROOT / ".build-tmp") as d:
        base = Path(d)
        config = base / "alewo.toml"
        config.write_text('[sandbox]\ntimeout_secs=15\nexecution_mode="child_process"\n')
        plugin = base / "data.toml"
        plugin.write_text(f'[servers.data]\ntransport="stdio"\ncommand={json.dumps(str(FIXTURE))}\ntimeout_secs=10\n')
        def cli(*args):
            p = subprocess.run([str(BIN), "--config", str(config), "plugin", *args], capture_output=True, text=True, check=True, timeout=15)
            print("$", "plugin", *args, "\n", p.stdout, flush=True)
        other = base / "other.toml"
        other.write_text(plugin.read_text().replace("servers.data", "servers.other"))
        cli("install", str(plugin))
        cli("install", str(other))
        with (ROOT / "logs/lifecycle-gateway.log").open("w") as log:
            proc = await asyncio.create_subprocess_exec(str(BIN), "--config", str(config), "serve", stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=log)
            seq = 0
            async def send(message):
                proc.stdin.write((json.dumps(message)+"\n").encode())
                await proc.stdin.drain()
            async def rpc(method, params=None):
                nonlocal seq
                seq += 1
                current = seq
                msg = {"jsonrpc":"2.0","id":current,"method":method}
                if params is not None: msg["params"] = params
                await send(msg)
                while True:
                    raw = await asyncio.wait_for(proc.stdout.readline(), 25)
                    if not raw: raise RuntimeError("gateway disconnected")
                    reply = json.loads(raw)
                    if reply.get("id") == current:
                        print(json.dumps(reply, ensure_ascii=False), flush=True)
                        if "error" in reply: raise RuntimeError(reply["error"])
                        return reply["result"]
            async def call(name, code):
                result = await rpc("tools/call", {"name":name,"arguments":{"code":code}})
                return json.loads(result["content"][0]["text"])
            async def names():
                return await call("search","async () => manifest.servers.map(s => s.name)")
            async def wait_for_names(expected):
                for _ in range(15):
                    if await names() == expected: return
                    await asyncio.sleep(1)
                raise AssertionError(f"manifest did not become {expected}")
            def plugin_pids():
                result = set()
                for entry in Path("/proc").iterdir():
                    if not entry.name.isdigit():
                        continue
                    try:
                        stat = (entry / "stat").read_text().rsplit(")", 1)[1].split()
                        if int(stat[1]) == proc.pid and os.path.samefile(entry / "exe", FIXTURE):
                            result.add(int(entry.name))
                    except (OSError, ValueError, IndexError):
                        pass
                return result
            try:
                await rpc("initialize", {"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"lifecycle-test","version":"1.0"}})
                await send({"jsonrpc":"2.0","method":"notifications/initialized"})
                tools = await rpc("tools/list")
                assert {t["name"] for t in tools["tools"]} == {"search","execute"}
                assert await names() == []
                cli("enable","data")
                await wait_for_names(["data"])
                result = await call("execute", "async () => await alewo.callTool('data','math.add',{a:17,b:25})")
                assert result.get("result") == 42, result
                result = await call("execute", "async () => { const first = await alewo.callTool('data','math.add',{a:2,b:3}); return await alewo.callTool('data','math.add',{a:first.result,b:7}); }")
                assert result.get("result") == 12, result
                durations = []
                for _ in range(30):
                    t0 = time.perf_counter_ns()
                    sample = await call("execute", "async () => await alewo.callTool('data','math.add',{a:19,b:23})")
                    assert sample.get("result") == 42
                    durations.append((time.perf_counter_ns()-t0)/1e6)
                print("Code Mode arithmetic round-trip ms:",json.dumps({"n":len(durations),"median":statistics.median(durations),"min":min(durations),"max":max(durations)}),flush=True)
                before = plugin_pids()
                assert len(before) == 1, before
                cli("enable", "other")
                await wait_for_names(["data", "other"])
                after = plugin_pids()
                assert before < after and len(after) == 2, (before, after)
                print("Plugin process IDs before/after adding another:", sorted(before), sorted(after), flush=True)
                cli("disable", "other")
                await wait_for_names(["data"])
                assert before <= plugin_pids()
                cli("uninstall", "other")
                cli("disable","data")
                await wait_for_names([])
                updated = plugin.read_text().replace("timeout_secs=10", "timeout_secs=11")
                plugin.write_text(updated)
                cli("update", str(plugin))
                cli("enable","data")
                await wait_for_names(["data"])
                cli("uninstall","data")
                await wait_for_names([])
                cli("list")
                print("Lifecycle assertions passed; same gateway process throughout:",proc.pid,flush=True)
            finally:
                if proc.returncode is None:
                    proc.stdin.close()
                    try: await asyncio.wait_for(proc.wait(),10)
                    except asyncio.TimeoutError:
                        proc.terminate()
                        await proc.wait()

if __name__ == "__main__":
    asyncio.run(main())
