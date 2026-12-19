"""Alewo Native plugin SDK: one dependency-free file, copied into each plugin.

The result is an ordinary MCP server over stdio, so it also works in other MCP
clients. The SDK adds what makes a plugin fast and small to use through
Alewo-Hub: declared outputs, selectable fields, cursors, bounded results,
concurrent calls, and actions that are safe to repeat.

    plugin = Plugin("weather", "1.0.0")

    @plugin.tool("report.list", "List recent reports.", input=LIST_INPUT,
                 output=list_output({"city": {"type": "string"}}))
    def reports(args, call):
        return select(rows, args)

    plugin.run()
"""
from collections import deque
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import math
import os
from pathlib import Path
import signal
import sqlite3
import sys
import threading
import time

PROTOCOLS = ("2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05")
MAX_RESULT_BYTES = 4 * 1024 * 1024
MAX_REQUEST_BYTES = 16 * 1024 * 1024
DEFAULT_LIMIT, MAX_LIMIT = 50, 1000

# Inputs shared by every tool that returns rows.
LIST_INPUT = {
    "fields": {"type": "array", "items": {"type": "string"}, "maxItems": 64,
               "description": "Columns to return. Omit for all."},
    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT,
              "description": f"Most rows to return (default {DEFAULT_LIMIT})."},
    "cursor": {"type": "string", "maxLength": 64, "description": "next_cursor of the previous result."},
}
REQUEST_ID = {"type": "string", "minLength": 8, "maxLength": 128,
              "description": "Unique ID for this action. Repeat it to retry safely."}


class ToolError(Exception):
    """A failure the caller can act on. The message must not contain secrets."""

    def __init__(self, message, code="failed", hint=None):
        super().__init__(message)
        self.code, self.hint = code, hint


def list_output(columns):
    """Output schema for `select` and `Feed.since`. No column is required because
    the caller may choose fewer."""
    return {
        "items": {"type": "array", "items": {"type": "object", "properties": columns}},
        "next_cursor": {"type": ["string", "null"]},
        "dropped": {"type": "integer", "description": "Rows that expired before they were read."},
    }


def _columns(rows, args):
    fields = args.get("fields")
    if not fields:
        return rows
    if rows:
        known = set().union(*rows)
        unknown = [field for field in fields if field not in known]
        if unknown:
            raise ToolError("unknown fields: " + ", ".join(unknown), "invalid_fields",
                            "available: " + ", ".join(sorted(known)))
    return [{key: row[key] for key in fields if key in row} for row in rows]


def _position(cursor):
    if not cursor:
        return 0
    if not cursor.isascii() or not cursor.isdecimal():
        raise ToolError("cursor is not valid", "invalid_cursor")
    return int(cursor)


def select(rows, args):
    """Return one page of a list or other sequence, with only the chosen columns."""
    start = _position(args.get("cursor"))
    end = start + args.get("limit", DEFAULT_LIMIT)
    page = list(rows[start:end])
    return {"items": _columns(page, args), "next_cursor": str(end) if end < len(rows) else None}


class Feed:
    """Recent events for "what changed since my last call". Memory is bounded."""

    def __init__(self, capacity=10_000):
        self._rows, self._next, self._changed = deque(maxlen=capacity), 1, threading.Condition()

    def append(self, row):
        with self._changed:
            self._rows.append((self._next, row))
            self._next += 1
            self._changed.notify_all()

    def since(self, args, wait=0.0):
        """Rows after `cursor`. With `wait`, block up to that many seconds for the first one."""
        cursor = _position(args.get("cursor"))
        limit = args.get("limit", DEFAULT_LIMIT)
        with self._changed:
            # A cursor from before a restart points past the newest row.
            if cursor >= self._next:
                cursor = 0
            if wait > 0:
                self._changed.wait_for(lambda: self._next - 1 > cursor, timeout=wait)
            oldest = self._rows[0][0] if self._rows else self._next
            first = max(cursor + 1, oldest)
            offset = first - oldest
            rows = [self._rows[index] for index in range(offset, min(offset + limit, len(self._rows)))]
        last = rows[-1][0] if rows else first - 1
        return {"items": _columns([row for _, row in rows], args), "next_cursor": str(last),
                "dropped": first - cursor - 1 if cursor else 0}


class _Ledger:
    """Record every action before it runs, so a retry never performs it twice."""

    def __init__(self, path):
        self._lock = threading.Lock()
        self._db = sqlite3.connect(path, check_same_thread=False, isolation_level=None)
        self._db.execute("PRAGMA journal_mode=WAL")
        self._db.execute("PRAGMA synchronous=FULL")
        self._db.execute("CREATE TABLE IF NOT EXISTS actions (id TEXT PRIMARY KEY, digest TEXT NOT NULL,"
                         " created REAL NOT NULL, result TEXT)")
        self._db.execute("DELETE FROM actions WHERE created < ?", (time.time() - 30 * 86400,))
        os.chmod(path, 0o600)

    def run(self, tool, args, action):
        request = args["request_id"]
        digest = hashlib.sha256(json.dumps([tool, args], sort_keys=True).encode()).hexdigest()
        with self._lock:
            row = self._db.execute("SELECT digest, result FROM actions WHERE id = ?", (request,)).fetchone()
            if row is None:
                self._db.execute("INSERT INTO actions VALUES (?, ?, ?, NULL)", (request, digest, time.time()))
        if row is not None:
            if row[0] != digest:
                raise ToolError("request_id was already used for a different action", "request_id_reused")
            if row[1] is None:
                raise ToolError("this action was started earlier and its outcome is unknown", "outcome_unknown",
                                "read the current state before sending a new request_id")
            return json.loads(row[1])
        try:
            result = action()
        except ToolError:
            # The tool reports that nothing was done, so the same ID may be retried.
            with self._lock:
                self._db.execute("DELETE FROM actions WHERE id = ?", (request,))
            raise
        with self._lock:
            self._db.execute("UPDATE actions SET result = ? WHERE id = ?", (json.dumps(result), request))
        return result


_TYPES = {"string": str, "boolean": bool, "array": list, "object": dict, "null": type(None)}


def _is_type(value, name):
    if name == "integer":
        return isinstance(value, int) and not isinstance(value, bool)
    if name == "number":
        return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)
    return isinstance(value, _TYPES[name])


def validate(value, schema, path="arguments"):
    """Check a value against the JSON Schema keywords that plugins normally use."""
    def fail(reason):
        raise ToolError(f"{path} {reason}", "invalid_arguments")

    kinds = schema.get("type")
    if kinds is not None:
        kinds = [kinds] if isinstance(kinds, str) else kinds
        if not any(_is_type(value, kind) for kind in kinds):
            fail("must be " + " or ".join(kinds))
    if "enum" in schema and value not in schema["enum"]:
        fail("must be one of " + ", ".join(map(str, schema["enum"])))
    if _is_type(value, "number"):
        if value < schema.get("minimum", value):
            fail(f"must be at least {schema['minimum']}")
        if value > schema.get("maximum", value):
            fail(f"must be at most {schema['maximum']}")
        if "exclusiveMinimum" in schema and value <= schema["exclusiveMinimum"]:
            fail(f"must be greater than {schema['exclusiveMinimum']}")
    if isinstance(value, str):
        if not schema.get("minLength", 0) <= len(value) <= schema.get("maxLength", len(value)):
            fail("has an invalid length")
    if isinstance(value, list):
        if not schema.get("minItems", 0) <= len(value) <= schema.get("maxItems", len(value)):
            fail("has an invalid number of items")
        if "items" in schema:
            for index, item in enumerate(value):
                validate(item, schema["items"], f"{path}[{index}]")
    if isinstance(value, dict):
        properties = schema.get("properties", {})
        for key in schema.get("required", ()):
            if key not in value:
                fail(f"needs '{key}'")
        for key, item in value.items():
            if key in properties:
                validate(item, properties[key], f"{path}.{key}")
            elif schema.get("additionalProperties") is False:
                fail(f"has an unknown property '{key}'")


class Call:
    """Passed to each tool. Long work should stop when `cancelled` is set."""

    def __init__(self, timeout):
        self.cancelled = threading.Event()
        self.deadline = time.monotonic() + timeout

    def check(self):
        if self.cancelled.is_set():
            raise ToolError("the call was cancelled", "cancelled")
        if time.monotonic() > self.deadline:
            raise ToolError("the call took too long", "timeout")


class Plugin:
    def __init__(self, name, version, instructions="", state_dir=".", workers=8):
        self.name, self.version, self.instructions = name, version, instructions
        self._state, self._workers = Path(state_dir), workers
        self._tools, self._calls = {}, {}
        self._output, self._calls_lock = threading.Lock(), threading.Lock()
        self._ledger, self._ledger_lock = None, threading.Lock()
        self._cleanup = []

    def tool(self, name, description, input=None, output=None, required=(), action=False,
             timeout=30):
        """Register a tool named `category.verb`.

        `output` lists the properties of the returned object. Set `action=True` for
        anything that changes state: the caller must send a `request_id`, and a
        repeated ID returns the first result instead of acting again.
        """
        if "." not in name or name in self._tools:
            raise ValueError(f"tool name must be unique and look like category.verb: {name}")
        if not output:
            raise ValueError(f"declare the output of {name}")
        properties, needed = dict(input or {}), list(required)
        if action:
            properties["request_id"] = REQUEST_ID
            needed.append("request_id")
        schema = {"type": "object", "properties": properties, "additionalProperties": False}
        if needed:
            schema["required"] = needed
        declaration = {
            "name": name, "description": description, "inputSchema": schema,
            "outputSchema": {"type": "object", "properties": output},
            "annotations": {"readOnlyHint": not action, "destructiveHint": action,
                            "idempotentHint": True, "openWorldHint": True},
        }

        def register(function):
            self._tools[name] = (declaration, function, action, timeout)
            return function
        return register

    def on_exit(self, function):
        """Run when the gateway stops the plugin, for example to close a connection."""
        self._cleanup.append(function)
        return function

    def _actions(self):
        with self._ledger_lock:
            if self._ledger is None:
                self._state.mkdir(parents=True, exist_ok=True)
                self._ledger = _Ledger(self._state / "actions.sqlite3")
            return self._ledger

    def _invoke(self, name, args, call):
        declaration, function, action, _ = self._tools[name]
        validate(args, declaration["inputSchema"])
        call.check()
        if action:
            result = self._actions().run(name, args, lambda: function(args, call))
        else:
            result = function(args, call)
        if not isinstance(result, dict):
            raise TypeError(f"{name} must return an object")
        return result

    def _call(self, identifier, params, call):
        try:
            result = self._invoke(params["name"], params.get("arguments") or {}, call)
            text = json.dumps(result, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
            if len(text.encode()) > MAX_RESULT_BYTES:
                raise ToolError("the result is too large", "result_too_large", "use fields, limit or cursor")
            reply = {"content": [{"type": "text", "text": text}], "structuredContent": result}
        except ToolError as error:
            detail = {"error": str(error), "code": error.code}
            if error.hint:
                detail["hint"] = error.hint
            reply = {"content": [{"type": "text", "text": json.dumps(detail, ensure_ascii=False)}], "isError": True}
        except Exception as error:
            # Details stay in the log: an exception text may contain paths or credentials.
            print(f"{params.get('name')}: {type(error).__name__}: {error}", file=sys.stderr, flush=True)
            reply = {"content": [{"type": "text", "text": json.dumps(
                {"error": "internal plugin error", "code": "internal"})}], "isError": True}
        finally:
            with self._calls_lock:
                self._calls.pop(json.dumps(identifier), None)
        if not call.cancelled.is_set():
            self._send({"jsonrpc": "2.0", "id": identifier, "result": reply})

    def _send(self, message):
        data = json.dumps(message, ensure_ascii=False, separators=(",", ":")).encode() + b"\n"
        with self._output:
            try:
                self._stdout.write(data)
                self._stdout.flush()
            except (BrokenPipeError, ValueError):
                pass  # The gateway has closed the connection.

    def _handle(self, message, pool):
        identifier, method = message.get("id"), message.get("method")
        params = message.get("params") or {}
        if not isinstance(params, dict) or not isinstance(method, str):
            if identifier is not None:
                self._send({"jsonrpc": "2.0", "id": identifier,
                            "error": {"code": -32600, "message": "invalid request"}})
            return
        if identifier is None:
            if method == "notifications/cancelled":
                with self._calls_lock:
                    call = self._calls.get(json.dumps(params.get("requestId")))
                if call:
                    call.cancelled.set()
            return
        if method == "initialize":
            asked = params.get("protocolVersion")
            result = {"protocolVersion": asked if asked in PROTOCOLS else PROTOCOLS[0],
                      "capabilities": {"tools": {}},
                      "serverInfo": {"name": self.name, "version": self.version}}
            if self.instructions:
                result["instructions"] = self.instructions
        elif method == "ping":
            result = {}
        elif method == "tools/list":
            result = {"tools": [tool[0] for tool in self._tools.values()]}
        elif method == "tools/call" and isinstance(params.get("name"), str) and params["name"] in self._tools:
            call = Call(self._tools[params["name"]][3])
            with self._calls_lock:
                self._calls[json.dumps(identifier)] = call
            pool.submit(self._call, identifier, params, call)
            return
        else:
            known = method == "tools/call"
            self._send({"jsonrpc": "2.0", "id": identifier, "error": {
                "code": -32602 if known else -32601, "message": "unknown tool" if known else "unknown method"}})
            return
        self._send({"jsonrpc": "2.0", "id": identifier, "result": result})

    def run(self):
        # Only protocol messages may reach stdout; a stray print would break the connection.
        self._stdout, sys.stdout = sys.stdout.buffer, sys.stderr
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
        pool = ThreadPoolExecutor(self._workers)
        try:
            while line := sys.stdin.buffer.readline(MAX_REQUEST_BYTES + 1):
                if len(line) > MAX_REQUEST_BYTES:
                    break
                try:
                    message = json.loads(line)
                    if not isinstance(message, dict):
                        raise ValueError
                except (ValueError, RecursionError):
                    self._send({"jsonrpc": "2.0", "id": None,
                                "error": {"code": -32700, "message": "invalid JSON"}})
                    continue
                self._handle(message, pool)
        finally:
            with self._calls_lock:
                for call in self._calls.values():
                    call.cancelled.set()
            pool.shutdown(wait=False, cancel_futures=True)
            for function in self._cleanup:
                try:
                    function()
                except Exception as error:
                    print(f"cleanup: {type(error).__name__}", file=sys.stderr)
            sys.stderr.flush()
            # A tool that ignores cancellation must not keep the process alive.
            os._exit(0)
