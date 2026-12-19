"""Read-only paged catalog registration/revocation on the same local MCP process."""
import asyncio,json,subprocess,tempfile
from pathlib import Path
ROOT=Path(__file__).resolve().parents[2]
BIN=ROOT/"target/debug/alewo-hub"
SOURCE=ROOT/"benchmarks/catalog-2m.json"
FIX=ROOT/"benchmarks/paged_fixture.py"
source=json.loads(SOURCE.read_text())["tools"]
async def main():
    with tempfile.TemporaryDirectory(dir=ROOT/".build-tmp",prefix="paged-lifecycle-") as d:
        config=Path(d)/"alewo.toml";config.write_text("")
        plugin=Path(d)/"paged.toml"
        plugin.write_text(f'[servers.paged]\ntransport="stdio"\npaged_catalog=true\ncommand="/usr/bin/python3"\nargs=[{json.dumps(str(FIX))},{json.dumps(str(SOURCE))},"1","10"]\n')
        def cli(*args):
            subprocess.run([str(BIN),"--config",str(config),"plugin",*args],check=True,capture_output=True,timeout=15)
        cli("install",str(plugin))
        proc=await asyncio.create_subprocess_exec(str(BIN),"--config",str(config),"serve",stdin=asyncio.subprocess.PIPE,stdout=asyncio.subprocess.PIPE,stderr=asyncio.subprocess.DEVNULL)
        seq=0
        async def send(msg):
            proc.stdin.write((json.dumps(msg)+"\n").encode());await proc.stdin.drain()
        async def rpc(method,params=None):
            nonlocal seq
            seq+=1;msg={"jsonrpc":"2.0","id":seq,"method":method}
            if params is not None:msg["params"]=params
            await send(msg)
            while True:
                raw=await asyncio.wait_for(proc.stdout.readline(),20)
                if not raw:raise RuntimeError("gateway disconnected")
                r=json.loads(raw)
                if r.get("id")==seq:return r
        async def query(q):
            r=await rpc("tools/call",{"name":"search","arguments":{"query":q}})
            if "error" in r:raise RuntimeError(r)
            assert not r["result"].get("isError"),r
            return json.loads(r["result"]["content"][0]["text"])
        async def wait_names(want):
            for _ in range(15):
                if (await query("@catalog"))["paged_catalogs"]==want:return
                await asyncio.sleep(.5)
            raise AssertionError("catalog registration not updated")
        try:
            r=await rpc("initialize",{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"paged-lifecycle","version":"1"}})
            assert "result" in r
            await send({"jsonrpc":"2.0","method":"notifications/initialized"})
            await wait_names([])
            cli("enable","paged")
            await wait_names(["paged"])
            q='@catalog {"server":"paged"}'
            out=await query(q)
            assert out["tools"]==[dict(t,name="s00000_"+t["name"]) for t in source[:10]]
            assert out["nextCursor"]=="10"
            cli("disable","paged")
            await wait_names([])
            r=await rpc("tools/call",{"name":"search","arguments":{"query":q}})
            assert "error" in r or r["result"].get("isError"),r
            cli("uninstall","paged")
            print(json.dumps({"catalog_record_count":10,"exact":True,"revocation":True,"gateway_pid":proc.pid}),flush=True)
        finally:
            proc.stdin.close()
            try:await asyncio.wait_for(proc.wait(),10)
            except asyncio.TimeoutError:proc.terminate();await proc.wait()
if __name__=="__main__":asyncio.run(main())
