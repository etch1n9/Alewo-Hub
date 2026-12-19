"""Compare the pinned upstream and local gateway using benign arithmetic workloads."""
import asyncio
import json
import os
from pathlib import Path
import statistics
import tempfile
import threading
import time
import tiktoken

ROOT = Path(__file__).resolve().parents[1]
os.environ["TIKTOKEN_CACHE_DIR"] = str(ROOT / "benchmarks/tokenizer-cache")
ENC = tiktoken.get_encoding("o200k_base")
FIXTURE = ROOT / "target/debug/alewo-test-server"

def serialize(obj):
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":"))

def tokens(obj):
    return len(ENC.encode_ordinary(serialize(obj)))

class Monitor:
    def __init__(self, pid):
        self.pid = pid
        self.peak = 0
        self.cpu = {}
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.run)
    def run(self):
        while not self.stop.is_set():
            pending = [self.pid]
            seen = set()
            rss = 0
            while pending:
                pid = pending.pop()
                if pid in seen:
                    continue
                seen.add(pid)
                try:
                    base = Path("/proc") / str(pid)
                    stat = (base / "stat").read_text().rsplit(")", 1)[1].split()
                    rss += int(stat[21]) * os.sysconf("SC_PAGE_SIZE")
                    self.cpu[(pid, stat[19])] = (int(stat[11])+int(stat[12]))/os.sysconf("SC_CLK_TCK")
                    for task in (base / "task").iterdir():
                        try:
                            pending.extend(map(int,(task/"children").read_text().split()))
                        except OSError:
                            pass
                except (OSError, IndexError, ValueError):
                    pass
            self.peak = max(self.peak, rss)
            self.stop.wait(.005)
    def start(self): self.thread.start()
    def finish(self):
        self.stop.set()
        self.thread.join()

async def measure(binary, config, label, pool):
    t0 = time.perf_counter()
    proc = await asyncio.create_subprocess_exec(str(binary), "--config",str(config),"serve",stdin=asyncio.subprocess.PIPE,stdout=asyncio.subprocess.PIPE,stderr=asyncio.subprocess.DEVNULL)
    mon = Monitor(proc.pid)
    mon.start()
    seq = 0
    raw = []
    async def send(msg):
        proc.stdin.write((serialize(msg)+"\n").encode())
        await proc.stdin.drain()
    async def rpc(method, params=None):
        nonlocal seq
        seq += 1
        req = {"jsonrpc":"2.0","id":seq,"method":method}
        if params is not None: req["params"]=params
        await send(req)
        while True:
            line = await asyncio.wait_for(proc.stdout.readline(),30)
            if not line: raise RuntimeError("closed")
            obj = json.loads(line)
            if obj.get("id") == seq:
                raw.append({"request":req,"response":obj})
                if "error" in obj: raise RuntimeError(obj["error"])
                return obj["result"]
    async def call(tool, code):
        result = await rpc("tools/call",{"name":tool,"arguments":{"code":code}})
        if result.get("isError"): raise RuntimeError(result)
        return json.loads(result["content"][0]["text"])
    try:
        init = await rpc("initialize",{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"benchmark","version":"1"}})
        await send({"jsonrpc":"2.0","method":"notifications/initialized"})
        catalog = await rpc("tools/list")
        start_ms = (time.perf_counter()-t0)*1000
        assert await call("search","async () => manifest.servers.map(s => s.name)") == ["data"]
        result = await call("execute","async () => await alewo.callTool('data','math.add',{a:19,b:23})")
        assert result["result"]==42
        results = {}
        for name, tool, code, expected in [
            ("search","search","async () => manifest.servers[0].categories",None),
            ("single","execute","async () => await alewo.callTool('data','math.add',{a:19,b:23})",42),
            ("chain10","execute","async () => { let n=0; for(let i=0;i<10;i++){ const r=await alewo.callTool('data','math.add',{a:n,b:1}); n=r.result; } return {result:n}; }",10)
        ]:
            latencies=[]; response_tokens=[]
            for _ in range(30):
                tick=time.perf_counter_ns()
                result=await call(tool,code)
                latencies.append((time.perf_counter_ns()-tick)/1e6)
                if expected is not None: assert result["result"]==expected,result
                response_tokens.append(len(ENC.encode_ordinary(raw[-1]["response"]["result"]["content"][0]["text"])))
            results[name]={"median_ms":statistics.median(latencies),"p95_ms":sorted(latencies)[28],"response_text_tokens_median":statistics.median(response_tokens)}
        return {"label":label,"pool":pool,"startup_ms":start_ms,"initial_instructions_tokens":len(ENC.encode_ordinary(init.get("instructions",""))),"tool_list_json_tokens":tokens(catalog),"peak_sampled_tree_rss_mib":mon.peak/1048576,"sampled_tree_cpu_seconds":sum(mon.cpu.values()),"workload":results}
    finally:
        mon.finish()
        proc.stdin.close()
        try: await asyncio.wait_for(proc.wait(),10)
        except asyncio.TimeoutError:
            proc.terminate()
            await proc.wait()
        (ROOT/"logs"/f"compare-{label}-{pool}.json").write_text(json.dumps(raw,indent=2))

async def main():
    result=[]
    with tempfile.TemporaryDirectory(dir=ROOT/".build-tmp",prefix="compare-") as d:
        config=Path(d)/"alewo.toml"
        for pool in (False,True):
            config.write_text(f'[servers.data]\ntransport="stdio"\ncommand={json.dumps(str(FIXTURE))}\n[sandbox]\ntimeout_secs=15\nexecution_mode="child_process"\nmax_concurrent=2\n[sandbox.pool]\nenabled={str(pool).lower()}\nmin_workers=1\nmax_workers=2\n')
            for label in ("upstream","current"):
                row=await measure(ROOT/"benchmarks/bin"/label/"alewo-hub",config,label,pool)
                result.append(row)
                print(json.dumps(row),flush=True)
    (ROOT/"logs/compare-summary.json").write_text(json.dumps(result,indent=2))
if __name__=="__main__": asyncio.run(main())
