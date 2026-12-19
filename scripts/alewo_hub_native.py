"""Create, check and pack Alewo Native plugins."""
import json
import os
from pathlib import Path
import queue
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import zipfile

from alewo_hub_package import extract, native_launch, read_declaration, require

LIST_FIELDS = {"fields", "limit", "cursor"}
SECRET_FILE = re.compile(r"(^|/)(\.env(\..+)?|id_[a-z0-9]+|.+\.(pem|key|p12|pfx|kdbx)|credentials(\.json)?|secrets?\.(json|toml|ya?ml|txt))$", re.I)
SKIPPED = {"__pycache__", ".git", ".venv", "venv", "node_modules", "dist", "state"}

SERVER = '''#!/usr/bin/env python3
"""{description}"""
from alewo_plugin import LIST_INPUT, Feed, Plugin, ToolError, list_output, select

plugin = Plugin("{ident}", "{version}", state_dir="state")

# Replace this example with a connection that stays open between calls.
ITEMS = [{{"id": number, "name": f"item-{{number}}"}} for number in range(1, 121)]
CHANGES = Feed()


@plugin.tool("item.list", "List items. Choose fields to keep the result small.", input=LIST_INPUT,
             output=list_output({{"id": {{"type": "integer"}}, "name": {{"type": "string"}}}}))
def list_items(args, call):
    return select(ITEMS, args)


@plugin.tool("item.changes", "Return only what changed after `cursor`.", input=LIST_INPUT,
             output=list_output({{"id": {{"type": "integer"}}, "name": {{"type": "string"}}}}))
def changes(args, call):
    return CHANGES.since(args)


@plugin.tool("item.rename", "Rename one item.", action=True, required=["id", "name"],
             input={{"id": {{"type": "integer", "minimum": 1}},
                    "name": {{"type": "string", "minLength": 1, "maxLength": 80}}}},
             output={{"id": {{"type": "integer"}}, "name": {{"type": "string"}}}})
def rename(args, call):
    item = next((item for item in ITEMS if item["id"] == args["id"]), None)
    if item is None:
        raise ToolError("item not found", "not_found")
    item["name"] = args["name"]
    CHANGES.append(dict(item))
    return dict(item)


if __name__ == "__main__":
    plugin.run()
'''

README = '''# {ident}

{description}

An Alewo Native plugin: an ordinary MCP server over stdio with declared
outputs, selectable fields, cursors, and actions that are safe to repeat.

Check it with `alewo-hub plugin check <this folder>` and build the ZIP with `alewo-hub plugin pack <this folder>`.
'''


def create(directory, ident, description):
    require(re.fullmatch(r"[A-Za-z0-9_-]{1,64}", ident), "invalid plugin ID")
    description = " ".join(description.split())
    require(10 <= len(description) <= 300 and '"""' not in description and "\\" not in description,
            "describe the plugin in 10 to 300 characters")
    directory = directory.expanduser().resolve()
    require(not directory.exists() or (directory.is_dir() and not any(directory.iterdir())),
            f"{directory} already contains files")
    directory.mkdir(parents=True, exist_ok=True)
    version = "0.1.0"
    values = {"ident": ident, "description": description, "version": version}
    declaration = {"format": 2, "profile": "native", "id": ident, "version": version, "description": description,
                   "transport": "stdio", "command": "server.py", "args": [], "secrets": [],
                   "examples": [{"tool": "item.list", "arguments": {"fields": ["id"], "limit": 20}},
                                {"tool": "item.changes", "arguments": {}}]}
    (directory / "alewo-hub.json").write_text(json.dumps(declaration, indent=2, ensure_ascii=False) + "\n")
    server = directory / "server.py"
    server.write_text(SERVER.format(**values))
    server.chmod(0o755)
    shutil.copyfile(Path(__file__).with_name("alewo_hub_sdk.py"), directory / "alewo_plugin.py")
    (directory / "README.md").write_text(README.format(**values))
    (directory / ".gitignore").write_text("__pycache__/\nstate/\ndist/\n.venv/\n.env\n")
    return directory


class Probe:
    """A minimal MCP client that also notices anything that is not protocol output."""

    def __init__(self, command, cwd, env):
        self.errors = tempfile.TemporaryFile()
        self.process = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=self.errors, start_new_session=True)
        self.noise, self._waiting, self._number, self._lock = [], {}, 0, threading.Lock()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.process.stdout:
            try:
                message = json.loads(line)
                waiter = self._waiting.pop(message.get("id"), None)
            except (ValueError, AttributeError):
                self.noise.append(line[:200].decode(errors="replace"))
                continue
            if waiter is not None:
                waiter.put(message)
        for waiter in list(self._waiting.values()):
            waiter.put(None)

    def send(self, message):
        data = json.dumps({"jsonrpc": "2.0", **message}).encode() + b"\n"
        with self._lock:
            self.process.stdin.write(data)
            self.process.stdin.flush()

    def request(self, method, params=None, timeout=30):
        with self._lock:
            self._number += 1
            number = self._number
        waiter = self._waiting[number] = queue.Queue()
        try:
            self.send({"id": number, "method": method, **({} if params is None else {"params": params})})
            reply = waiter.get(timeout=timeout)
        except queue.Empty:
            raise ValueError(f"no reply to {method} within {timeout} seconds") from None
        except OSError:
            reply = None
        if reply is None:
            raise ValueError(f"the plugin stopped during {method}: {self.log()}")
        return reply

    def start(self):
        reply = self.request("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                            "clientInfo": {"name": "alewo-hub-check", "version": "1"}})
        require("result" in reply, "initialize was rejected")
        self.send({"method": "notifications/initialized"})
        tools, cursor = [], None
        for _ in range(1000):
            page = self.request("tools/list", {"cursor": cursor} if cursor else {})
            require("result" in page, "tools/list was rejected")
            tools += page["result"]["tools"]
            cursor = page["result"].get("nextCursor")
            if not cursor:
                return tools
        raise ValueError("tools/list never ends")

    def call(self, tool, arguments):
        return self.request("tools/call", {"name": tool, "arguments": arguments})

    def log(self):
        self.errors.seek(0)
        return self.errors.read()[-600:].decode(errors="replace").strip() or "no error output"

    def memory(self):
        for line in Path(f"/proc/{self.process.pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) / 1024
        return 0.0

    def close(self):
        """Close stdin and return how long the plugin needed to stop, or None if it had to be killed."""
        started = time.monotonic()
        try:
            self.process.stdin.close()
        except OSError:
            pass
        try:
            self.process.wait(5)
            return time.monotonic() - started
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            return None
        finally:
            self.errors.close()


def native_issues(tools):
    """Rules every tool of a native plugin must follow."""
    issues, names = [], set()
    require(tools, "the plugin has no tools")
    for tool in tools:
        name = tool.get("name", "")

        def issue(text):
            issues.append(f"{name or 'unnamed tool'}: {text}")
        if not re.fullmatch(r"[a-z][a-z0-9_]*\.[a-z][a-z0-9_]*", name):
            issue("name must look like category.verb in lowercase")
        if name in names:
            issue("duplicate name")
        names.add(name)
        if not 10 <= len(tool.get("description") or "") <= 600:
            issue("description must have 10 to 600 characters")
        schema, output = tool.get("inputSchema") or {}, tool.get("outputSchema") or {}
        properties, results = schema.get("properties") or {}, output.get("properties") or {}
        if schema.get("type") != "object" or schema.get("additionalProperties") is not False:
            issue("input must be an object with additionalProperties false")
        if output.get("type") != "object" or not results:
            issue("declare the output properties")
        if (results.get("items") or {}).get("type") == "array" and not LIST_FIELDS <= properties.keys():
            issue("a tool that returns items needs fields, limit and cursor")
        notes = tool.get("annotations") or {}
        if not isinstance(notes.get("readOnlyHint"), bool):
            issue("state whether the tool is read-only")
        elif not notes["readOnlyHint"] and "request_id" not in (schema.get("required") or ()):
            issue("an action must require request_id so a retry cannot repeat it")
    return issues


def measure(probe, tools, examples):
    """Run the read-only examples and return (problems, warnings, measurements)."""
    problems, warnings, rows = [], [], []
    readable = {tool["name"]: tool for tool in tools if (tool.get("annotations") or {}).get("readOnlyHint") is True}
    for example in examples:
        name, arguments = example["tool"], example.get("arguments", {})
        if name not in readable:
            problems.append(f"example {name}: only read-only tools can be examples")
            continue
        samples = []
        for _ in range(20):
            started = time.perf_counter()
            reply = probe.call(name, arguments).get("result") or {}
            samples.append((time.perf_counter() - started) * 1000)
            if reply.get("isError") or not isinstance(reply.get("structuredContent"), dict):
                problems.append(f"example {name}: expected structured data, got {json.dumps(reply)[:300]}")
                break
        else:
            size = len(json.dumps(reply["structuredContent"], ensure_ascii=False).encode())
            undeclared = reply["structuredContent"].keys() - readable[name]["outputSchema"]["properties"].keys()
            if undeclared:
                problems.append(f"example {name}: undeclared output {', '.join(sorted(undeclared))}")
            samples.sort()
            rows.append({"tool": name, "p50_ms": round(statistics.median(samples), 2),
                         "p95_ms": round(samples[18], 2), "result_bytes": size})
            if size > 24_000:
                warnings.append(f"example {name}: {size} bytes; a smaller default saves tokens")
            if samples[18] > 1000:
                warnings.append(f"example {name}: slow ({samples[18]:.0f} ms)")
    return problems, warnings, rows


def stress(probe, tools, rows, examples):
    """Invalid input, parallel calls and memory growth."""
    problems = []
    for tool in tools:
        reply = probe.call(tool["name"], {"unexpected_argument": 1})
        if "error" not in reply and not (reply.get("result") or {}).get("isError"):
            problems.append(f"{tool['name']}: accepted an unknown argument")
    if "error" not in probe.call("missing.tool", {}):
        problems.append("an unknown tool must be a protocol error")
    usable = [example for example in examples if any(row["tool"] == example["tool"] for row in rows)]
    if usable:
        failures = []

        def worker(count):
            try:
                for index in range(count):
                    example = usable[index % len(usable)]
                    reply = probe.call(example["tool"], example.get("arguments", {}))
                    if "error" in reply or reply["result"].get("isError"):
                        failures.append(example["tool"])
            except ValueError as error:
                failures.append(str(error))

        def burst(count):
            threads = [threading.Thread(target=worker, args=(count,)) for _ in range(8)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join()
        burst(25)
        before = probe.memory()
        burst(50)
        growth = probe.memory() - before
        if failures:
            problems.append(f"{len(failures)} parallel calls failed: {failures[0]}")
        if growth > 16:
            problems.append(f"memory grew by {growth:.0f} MiB during 400 repeated calls")
    if probe.noise:
        problems.append(f"stdout must contain only protocol messages, found: {probe.noise[0]!r}")
    return problems


def check(path, *, quiet=False):
    """Check a plugin folder or ZIP. This runs the plugin's read-only examples."""
    path = path.expanduser().resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="alewo-native-") as temporary:
        temporary = Path(temporary)
        if path.is_file():
            (temporary / "content").mkdir()
            source = extract(path, temporary / "content")
        else:
            # A copy keeps check data such as the action ledger out of the project.
            source = temporary / "content"
            shutil.copytree(path, source, ignore=lambda _, names: SKIPPED & set(names))
        declaration = read_declaration(source)
        require(declaration and declaration.get("profile") == "native",
                "alewo-hub.json must declare format 2 and profile native")
        spec = native_launch(source, declaration, temporary)
        for step in spec["prepare"]:
            subprocess.run(step, cwd=source, check=True, timeout=600, stdout=sys.stderr)
        env = {key: os.environ[key] for key in ("PATH", "HOME", "LANG", "TMPDIR") if key in os.environ}
        missing = [key for key in spec["secrets"] if key not in os.environ]
        require(not missing, "set these variables for the check: " + ", ".join(missing))
        env.update(spec["env"], **{key: os.environ[key] for key in spec["secrets"]})
        started = time.monotonic()
        probe = Probe([spec["command"], *spec["args"]], source, env)
        problems, warnings, rows, tools = [], [], [], []
        try:
            tools = probe.start()
            ready = time.monotonic() - started
            problems += native_issues(tools)
            examples = declaration.get("examples", [])
            if not examples:
                warnings.append("add read-only examples so speed and result size can be measured")
            if not problems:
                found, warnings_found, rows = measure(probe, tools, examples)
                problems += found + stress(probe, tools, rows, examples)
                warnings += warnings_found
        finally:
            stopped = probe.close()
        if stopped is None or stopped > 3:
            problems.append("the plugin must stop within 3 seconds after stdin closes")
    report = {"id": declaration["id"], "version": declaration["version"], "tools": len(tools),
              "start_ms": round(ready * 1000), "examples": rows, "warnings": warnings, "problems": problems,
              "passed": not problems}
    if not quiet:
        print(json.dumps(report, indent=2, ensure_ascii=False))
    return report


def pack(directory, output=None):
    """Check a plugin folder and write its ZIP."""
    directory = directory.expanduser().resolve(strict=True)
    require(directory.is_dir(), "pack needs a plugin folder")
    files = sorted(path for path in directory.rglob("*") if path.is_file()
                   and not SKIPPED & set(path.relative_to(directory).parts) and path.name != ".gitignore"
                   and path.suffix not in (".pyc", ".sqlite3"))
    for path in files:
        name = path.relative_to(directory).as_posix()
        require(not path.is_symlink(), f"{name} is a symbolic link")
        require(not SECRET_FILE.search(name), f"{name} looks like a credential; remove it before packing")
    report = check(directory)
    require(report["passed"], "fix the problems above before packing")
    output = (output or directory / "dist" / f"{report['id']}-{report['version']}.zip").expanduser().resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(output, "w", zipfile.ZIP_DEFLATED) as archive:
        for path in files:
            # Fixed times make equal sources produce equal archives.
            entry = zipfile.ZipInfo(f"{report['id']}/{path.relative_to(directory).as_posix()}", (2020, 1, 1, 0, 0, 0))
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.external_attr = (0o100755 if path.stat().st_mode & 0o111 else 0o100644) << 16
            archive.writestr(entry, path.read_bytes())
    return output
