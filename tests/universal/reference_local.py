"""Real filesystem MCP package round trip over an authenticated loopback gateway."""
import argparse
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import statistics
import tempfile
import time
import urllib.error
import zipfile

from install_http import CLI, GATEWAY, Session, free_port, gone, wait

PACKAGE = Path("@modelcontextprotocol/server-filesystem")


def record(**data):
    print(json.dumps(data, ensure_ascii=False), flush=True)


def pack(path, modules, directory, marker):
    version = json.loads((modules / PACKAGE / "package.json").read_text())["version"]
    launcher = (
        "#!/usr/bin/python3\n"
        "import os\n"
        f"with open({str(marker)!r}, 'a') as f: print(os.getpid(), file=f)\n"
        f"os.execv({shutil.which('node')!r}, ['node', 'node_modules/{PACKAGE}/dist/index.js', {str(directory)!r}])\n"
    )
    declaration = {"format": 1, "id": "filesystem", "version": version,
                   "transport": "stdio", "command": "launch.py"}
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
        archive.writestr("alewo-hub.json", json.dumps(declaration))
        archive.writestr("launch.py", launcher)
        for entry in sorted(modules.rglob("*")):
            if entry.is_file() and not entry.is_symlink():
                archive.write(entry, Path("node_modules") / entry.relative_to(modules))
    return version


def command(handler, arguments):
    return f"async () => await alewo.callTool('filesystem', {json.dumps(handler)}, {json.dumps(arguments)})"


def collect(session, result):
    if "_result_id" not in result:
        return result, 1
    identifier = result["_result_id"]
    cursor = result["_next_offset"]
    parts = [result["data"]]
    seen = set()
    assert result["_encoding"] == "utf8_json_text", result.keys()
    while cursor is not None:
        assert cursor not in seen, cursor
        seen.add(cursor)
        result = session.call("search", {"query": f"@result {identifier} {cursor}"})
        assert "error" not in result and result["_result_id"] == identifier, result.keys()
        parts.append(result["data"])
        cursor = result["_next_offset"]
    return json.loads("".join(parts)), len(parts)


def sample(pid):
    root = Path(f"/proc/{pid}")
    memory = {row.split()[0].rstrip(":"): int(row.split()[1])
              for row in (root / "smaps_rollup").read_text().splitlines()
              if row.startswith(("Rss:", "Pss:", "Anonymous:"))}
    return {**memory, "fds": len(list((root / "fd").iterdir()))}


def exercise_locally(new_session, directory, pids, gateway, seconds):
    start = time.monotonic()
    deadline = start + seconds
    plugin = pids()[-1]
    chunk = 'MCP é 🌱 "data" / 日本語\t\n'
    base = chunk * 2400

    def client(worker):
        session = new_session()
        path = directory / f"soak {worker}.json"
        latencies, byte_count, pages = [], 0, 0
        while time.monotonic() < deadline:
            tick = time.monotonic()
            nonce = f"{worker}:{len(latencies)}:"
            payload = (nonce + base).encode()
            write = (
                "async () => await alewo.callTool('filesystem','write_file',"
                f"{{path:{json.dumps(str(path))},content:{json.dumps(nonce)}+"
                f"{json.dumps(chunk)}.repeat(2400)}})"
            )
            written = session.call("execute", {"code": write})
            assert not isinstance(written, dict) or "error" not in written, written
            value, page_count = collect(session, session.call("execute", {"code": command("read_text_file", {"path": str(path)})}))
            assert value["content"].encode() == payload and path.read_bytes() == payload
            byte_count += len(payload)
            pages += page_count
            latencies.append((time.monotonic() - tick) * 1000)
        return byte_count, pages, latencies

    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as workers:
        tasks = [workers.submit(client, index) for index in range(4)]
        while True:
            done, pending = concurrent.futures.wait(tasks, timeout=12,
                                                   return_when=concurrent.futures.FIRST_EXCEPTION)
            assert pids()[-1] == plugin, pids()
            record(phase="soak_sample", seconds=round(time.monotonic()-start, 1),
                   gateway=sample(gateway), plugin=sample(plugin), pid=gateway)
            for task in done:
                if task.exception():
                    raise task.exception()
            if not pending:
                break
    data = [task.result() for task in tasks]
    latencies = sorted(dt for _, _, times in data for dt in times)
    assert latencies
    record(phase="soak_complete", seconds=round(time.monotonic()-start, 1),
           verified_bytes=sum(item[0] for item in data), pages=sum(item[1] for item in data),
           read_write_pairs=len(latencies), median_ms=round(statistics.median(latencies), 2),
           p95_ms=round(latencies[int(.95*(len(latencies)-1))], 2), gateway=gateway, plugin=plugin)


def main(modules, soak_seconds, bulk_tokens, crash_plugin):
    with tempfile.TemporaryDirectory(prefix="universal-reference-") as temporary:
        root = Path(temporary)
        home, files, client = root / "gateway", root / "files", root / "client"
        files.mkdir()
        (client / ".codex").mkdir(parents=True)
        marker = root / "plugin-pids"
        archive = root / "filesystem.zip"
        version = pack(archive, modules, files, marker)
        digest = hashlib.file_digest(archive.open("rb"), "sha256").hexdigest()
        record(phase="package", package=str(PACKAGE), version=version, sha256=digest)
        env = {**os.environ, "HOME": str(client), "CODEX_HOME": str(client / ".codex"),
               "CLAUDE_CONFIG_DIR": str(client / ".claude")}
        port = free_port()
        local = f"http://127.0.0.1:{port}/mcp"
        cli = [str(CLI), "--home", str(home)]

        def operator(*args):
            subprocess.run([*cli, *map(str, args)], env=env, check=True, timeout=40)

        operator("setup", "--port", port, "--binary", GATEWAY)
        try:
            token = (home / "client.token").read_text().strip()

            def local_client():
                return Session(local, token)

            session = local_client()
            gateway_before = int((home / "gateway.pid").read_text())
            assert session.call("search", {"query": ""})["servers"] == 0
            operator("plugin", "install", archive, "--yes", "--expect-sha256", digest, "--idle-secs", 12)
            wait(lambda: session.call("search", {"query": ""})["servers"] == 1, "catalog not published")
            pids = lambda: list(map(int, marker.read_text().splitlines()))
            assert len(pids()) == 1 and gone(pids()[0]), pids()
            dst = files / "MCP data.json"
            chunk = 'café 🌱 日本語 / "quotes"\t\n'
            data = chunk * 8000
            js = (
                "async () => await alewo.callTool('filesystem','write_file',"
                f"{{path:{json.dumps(str(dst))},content:{json.dumps(chunk)}.repeat(8000)}})"
            )
            wrote = session.call("execute", {"code": js})
            assert not isinstance(wrote, dict) or "error" not in wrote, wrote
            expected = data.encode()
            file_hash = hashlib.sha256(expected).hexdigest()
            assert dst.read_bytes() == expected
            readers = command("read_text_file", {"path": str(dst)})
            with concurrent.futures.ThreadPoolExecutor(max_workers=2) as executor:
                def read_loopback():
                    client = local_client()
                    try:
                        reply, pages = collect(client, client.call("execute", {"code": readers}))
                        assert reply["content"].encode() == expected and pages > 1
                        return pages
                    finally:
                        client.close()
                results = list(executor.map(lambda _: read_loopback(), range(2)))
            record(phase="roundtrip", transport="loopback", bytes=len(expected), pages=results,
                   sha256=file_hash, gateway=gateway_before, plugin=pids()[-1])

            if soak_seconds:
                exercise_locally(local_client, files, pids, gateway_before, soak_seconds)
            if bulk_tokens:
                sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "benchmarks"))
                from reference_bulk_local import run
                run(local_client, files, gateway_before, pids()[-1], bulk_tokens,
                    sample, collect, command, record)
            if soak_seconds or bulk_tokens:
                session.close()
                try:
                    session.call("search", {"query": ""})
                except urllib.error.HTTPError as error:
                    assert error.code == 404, error.code
                else:
                    raise AssertionError("closed control session unexpectedly survived")
                session = local_client()
                record(phase="control_session_renewed", gateway=gateway_before)

            if crash_plugin:
                crashed = pids()[-1]
                supervisor = int(Path(f"/proc/{crashed}/stat").read_text().rsplit(")", 1)[1].split()[1])
                os.kill(crashed, signal.SIGKILL)
                wait(lambda: gone(crashed) and gone(supervisor), "crashed plugin survived")
                contents, _ = collect(session, session.call("execute", {"code": readers}))
                assert contents["content"].encode() == expected
                assert len(pids()) == 3 and pids()[-1] != crashed
                record(phase="crash_recovered", stopped_plugin=crashed, new_plugin=pids()[-1],
                       sha256=file_hash, gateway=gateway_before)

            first = pids()[-1]
            launches = len(pids())
            started = time.monotonic()
            wait(lambda: gone(first), "filesystem server survived idle deadline", timeout=18)
            assert len(pids()) == launches and dst.read_bytes() == expected
            assert session.call("search", {"query": ""})["servers"] == 1 and len(pids()) == launches
            record(phase="idle", plugin=first, seconds_after_reads=round(time.monotonic()-started, 2))

            operator("stop")
            assert wait(lambda: gone(gateway_before), "old gateway still alive")
            operator("start")
            gateway_after = int((home / "gateway.pid").read_text())
            assert gateway_before != gateway_after
            restored = local_client()
            try:
                session.call("search", {"query": ""})
            except urllib.error.HTTPError as error:
                assert error.code == 404, error.code
            else:
                raise AssertionError("stale session accepted after gateway restart")
            result, pages = collect(restored, restored.call("execute", {"code": readers}))
            assert result["content"].encode() == expected and dst.read_bytes() == expected
            assert len(pids()) == launches + 1 and not gone(pids()[-1]), pids()
            record(phase="restart", previous_gateway=gateway_before, gateway=gateway_after,
                   plugin=pids()[-1], bytes=len(expected), pages=pages, sha256=file_hash)
            operator("plugin", "disable", "filesystem")
            wait(lambda: restored.call("search", {"query": ""})["servers"] == 0, "revoked catalog retained")
            wait(lambda: all(map(gone, pids())), "disabled plugin still alive")
            operator("plugin", "uninstall", "filesystem")
            assert not list((home / "plugins/packages").iterdir()) and dst.read_bytes() == expected
            record(phase="complete", real_package=True, restart_verified=True, installed_packages=0)
        except Exception:
            print((home / "gateway.log").read_text()[-6000:])
            raise
        finally:
            operator("stop")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("node_modules", type=Path)
    parser.add_argument("--soak-seconds", type=int, default=0)
    parser.add_argument("--bulk-tokens", type=int, default=0)
    parser.add_argument("--crash-plugin", action="store_true")
    args = parser.parse_args()
    main(args.node_modules.resolve(), args.soak_seconds, args.bulk_tokens, args.crash_plugin)
