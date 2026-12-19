"""Release gate: exact content, token volume, latency, memory growth and concurrency.

Every response is compared with its source data. Run one build at a time on an
otherwise idle machine. The same script measures older builds through --api.
"""
import argparse
import asyncio
import json
import os
from pathlib import Path
import statistics
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "benchmarks/catalog2_fixture.py"


def pack(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def summary(samples):
    ordered = sorted(samples)
    return {"n": len(ordered), "p50_ms": round(statistics.median(ordered), 3),
            "p95_ms": round(ordered[int(.95 * (len(ordered) - 1))], 3), "max_ms": round(ordered[-1], 3)}


def children(pid):
    found = []
    try:
        for task in Path(f"/proc/{pid}/task").iterdir():
            found.extend(map(int, (task / "children").read_text().split()))
    except OSError:
        pass
    return found


def memory(pid):
    def rollup(target):
        values = {}
        for line in Path(f"/proc/{target}/smaps_rollup").read_text().splitlines():
            key, _, rest = line.partition(":")
            if key in ("Rss", "Pss", "Anonymous"):
                values[key] = int(rest.split()[0]) / 1024
        return values
    own = rollup(pid)
    workers = []
    for child in children(pid):
        try:
            if "worker" in Path(f"/proc/{child}/cmdline").read_bytes().decode(errors="replace"):
                workers.append(rollup(child)["Rss"])
        except (OSError, KeyError):
            pass
    return {"rss_mib": round(own["Rss"], 1), "anon_mib": round(own["Anonymous"], 1),
            "fds": len(list(Path(f"/proc/{pid}/fd").iterdir())),
            "threads": len(list(Path(f"/proc/{pid}/task").iterdir())),
            "worker_rss_mib": [round(x, 1) for x in workers]}


class Gateway:
    def __init__(self, process):
        self.process, self.sequence, self.waiting = process, 0, {}
        self.reader = asyncio.create_task(self.read())

    async def read(self):
        while line := await self.process.stdout.readline():
            message = json.loads(line)
            future = self.waiting.pop(message.get("id"), None)
            if future and not future.done():
                future.set_result(message)
        for future in self.waiting.values():
            if not future.done():
                future.set_exception(RuntimeError("gateway closed the connection"))

    async def send(self, message):
        self.process.stdin.write((pack(message) + "\n").encode())
        await self.process.stdin.drain()

    async def rpc(self, method, params=None):
        self.sequence += 1
        number = self.sequence
        future = self.waiting[number] = asyncio.get_running_loop().create_future()
        await self.send({"jsonrpc": "2.0", "id": number, "method": method,
                         **({} if params is None else {"params": params})})
        message = await asyncio.wait_for(future, 60)
        if "error" in message:
            raise RuntimeError(message["error"])
        return message["result"]

    async def text(self, tool, arguments):
        result = await self.rpc("tools/call", {"name": tool, "arguments": arguments})
        if result.get("isError"):
            raise RuntimeError(result["content"][0]["text"][:500])
        text = result["content"][0]["text"]
        assert len(text.encode()) <= 24_000, "response page exceeds its budget"
        return text


async def measure(args):
    import tiktoken
    encoding = tiktoken.get_encoding("o200k_base")
    count = lambda text: len(encoding.encode_ordinary(text))
    source = json.loads(args.catalog.read_text())["tools"]
    catalog = [dict(tool, name=(f"c{copy}" + tool["name"] if copy else tool["name"]))
               for copy in range(args.copies) for tool in source]
    api = args.api
    report = {"binary": str(args.binary), "tools": len(catalog)}
    with tempfile.TemporaryDirectory(prefix="readiness-") as directory:
        directory = Path(directory)
        expanded = directory / "catalog.json"
        expanded.write_text(pack({"tools": catalog}))
        config = directory / "gateway.toml"
        config.write_text(
            f'[servers.data]\ntransport="stdio"\ncommand="/usr/bin/python3"\n'
            f'args=[{json.dumps(str(FIXTURE))},{json.dumps(str(expanded))}]\n'
            '[sandbox]\ntimeout_secs=15\nexecution_mode="child_process"\nmax_heap_mb=64\nmax_concurrent=4\n'
            '[sandbox.pool]\nenabled=true\nmin_workers=1\nmax_workers=4\n')
        started = time.perf_counter()
        process = await asyncio.create_subprocess_exec(
            str(args.binary), "--config", str(config), "serve", stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL,
            limit=32 * 1024 * 1024, env={**os.environ, "RUST_LOG": "error"})
        try:
            gateway = Gateway(process)
            hello = await gateway.rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                                    "clientInfo": {"name": "readiness", "version": "1"}})
            await gateway.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
            listing = await gateway.rpc("tools/list")
            report["startup_ms"] = round((time.perf_counter() - started) * 1000, 1)
            report["context_tokens"] = {"through_gateway": count(hello.get("instructions", "")) + count(pack(listing)),
                                        "all_tools_directly": count(pack({"tools": catalog}))}
            assert json.loads(await gateway.text("search", {"query": ""}))["tools"] == len(catalog)
            report["memory_start"] = memory(process.pid)

            async def timed(samples, tool, arguments):
                begin = time.perf_counter_ns()
                text = await gateway.text(tool, arguments)
                samples.append((time.perf_counter_ns() - begin) / 1e6)
                return text

            # Every schema, repeated until the requested verified token volume is reached.
            lookups, tokens, passes, checked = [], 0, 0, 0
            while tokens < args.tokens:
                for tool in catalog:
                    category, name = tool["name"].split(".", 1)
                    text = await timed(lookups, "search", {"query": f"data/{category}/{name}"})
                    entry = json.loads(text)["tool"]
                    assert (entry["name"], entry["description"], entry["input_schema"]) == (
                        name, tool["description"], tool["inputSchema"]), tool["name"]
                    tokens += count(text)
                    checked += 1
                passes += 1
            report["exact_lookup"] = {**summary(lookups), "verified_tokens": tokens,
                                      "schemas_checked": checked, "passes": passes}
            report["memory_after_lookups"] = memory(process.pid)

            words = sorted({word.lower() for tool in catalog[:400] for word in tool["description"].split()
                            if len(word) > 4 and word.isalpha()})[:40]
            assert words
            keyword = []
            for word in words * 3:
                found = json.loads(await timed(keyword, "search", {"query": word}))
                expected = sum(word in ("data/" + t["name"].replace(".", "/", 1)).lower()
                               or word in t["description"].lower() for t in catalog)
                assert found["total"] == expected, (word, found["total"], expected)
            report["keyword_search"] = summary(keyword)

            cases = {"sum": ([-3.25, 5.5, 10], 12.25), "join": (["α", "日本語", "café"], "α|日本語|café"),
                     "count": ([None, False, "x"], 3), "identity": ({"id": "9007199254740993"},) * 2}
            names = {kind: next(t["name"] for t in catalog if f".{kind}_" in t["name"]) for kind in cases}

            async def execute(samples, kind):
                values, expected = cases[kind]
                code = (f"async () => await {api}.callTool('data',{json.dumps(names[kind])},"
                        f"{{values:{json.dumps(values, ensure_ascii=False)}}})")
                assert json.loads(await timed(samples, "execute", {"code": code})) == {"result": expected}

            kinds = list(cases)
            warm = []
            for index in range(200):
                await execute(warm, kinds[index % 4])
            report["execute"] = summary(warm)

            parallel, begin = [], time.perf_counter()
            for _ in range(50):
                await asyncio.gather(*(execute(parallel, kind) for kind in kinds))
            report["execute_4_parallel"] = {**summary(parallel),
                                            "calls_per_second": round(200 / (time.perf_counter() - begin), 1)}

            # A large result must reassemble exactly from its pages.
            rows = 12_000
            code = f"async () => Array.from({{length:{rows}}},(_,i)=>({{id:i,label:'測定-'+i,v:[i,-i/8,false,null]}}))"
            expected = [{"id": i, "label": f"測定-{i}", "v": [i, -i / 8, False, None]} for i in range(rows)]

            async def paged():
                page = json.loads(await gateway.text("execute", {"code": code}))
                received, pages = page["data"], 1
                while page["_next_offset"] is not None:
                    page = json.loads(await gateway.text(
                        "search", {"query": f"@result {page['_result_id']} {page['_next_offset']}"}))
                    received += page["data"]
                    pages += 1
                assert received == expected
                return pages

            begin = time.perf_counter()
            pages = await paged()
            report["paging"] = {"rows": rows, "pages": pages, "ms": round((time.perf_counter() - begin) * 1000, 1)}

            # Repeat a mixed workload. A leak shows as growth between equal rounds.
            rounds = []
            for number in range(args.rounds):
                for index in range(60):
                    await execute([], kinds[index % 4])
                    word = words[index % len(words)]
                    await gateway.text("search", {"query": word})
                for _ in range(3):
                    await paged()
                for tool in catalog[:200]:
                    await gateway.text("search", {"query": "data/" + tool["name"].replace(".", "/", 1)})
                rounds.append(memory(process.pid))
            report["soak"] = {"rounds": args.rounds, "first": rounds[0], "middle": rounds[len(rounds) // 2],
                              "last": rounds[-1], "rss_by_round": [entry["rss_mib"] for entry in rounds]}
            report["passed"] = True
        except Exception as error:
            report.update(passed=False, error=f"{type(error).__name__}: {error}"[:600])
        finally:
            if process.returncode is None:
                process.stdin.close()
                try:
                    await asyncio.wait_for(process.wait(), 10)
                except asyncio.TimeoutError:
                    process.kill()
                    await process.wait()
            report["exit_code"] = process.returncode
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--catalog", type=Path, default=ROOT / "benchmarks/catalog-2m.json")
    parser.add_argument("--copies", type=int, default=1, help="repeat the catalog under new tool names")
    parser.add_argument("--tokens", type=int, default=1_000_000, help="verified schema tokens to read")
    parser.add_argument("--rounds", type=int, default=20)
    parser.add_argument("--api", default="alewo", help="JavaScript API object name")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    report = asyncio.run(measure(args))
    text = json.dumps(report, indent=2, ensure_ascii=False)
    if args.output:
        args.output.write_text(text + "\n")
    print(text)
    raise SystemExit(0 if report["passed"] else 1)


if __name__ == "__main__":
    main()
