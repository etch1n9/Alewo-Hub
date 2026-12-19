"""Alewo Native plugins from creation to update, and the operator commands around them."""
import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]
CLI = ROOT / "scripts/alewo-hub"
GATEWAY = Path(os.environ.get("ALEWO_TEST_GATEWAY", ROOT / "target/debug/alewo-hub"))
sys.path.insert(0, str(ROOT / "scripts"))
from alewo_hub_native import create, native_issues
from alewo_hub_package import config_text, describe
import alewo_hub_sdk as sdk
from alewo_hub_skill import content, is_managed
from install_http import free_port, gone, wait


class SdkTest(unittest.TestCase):
    def test_pages_and_fields(self):
        rows = [{"id": number, "name": str(number)} for number in range(5)]
        first = sdk.select(rows, {"limit": 2, "fields": ["id"]})
        self.assertEqual(first, {"items": [{"id": 0}, {"id": 1}], "next_cursor": "2"})
        self.assertEqual(sdk.select(rows, {"limit": 3, "cursor": "2"})["next_cursor"], None)
        for arguments, code in (({"fields": ["nope"]}, "invalid_fields"), ({"cursor": "-1"}, "invalid_cursor"),
                                ({"cursor": "²"}, "invalid_cursor")):
            with self.assertRaises(sdk.ToolError) as caught:
                sdk.select(rows, arguments)
            self.assertEqual(caught.exception.code, code)

    def test_feed_returns_every_change_once_and_reports_loss(self):
        feed = sdk.Feed(capacity=3)
        self.assertEqual(feed.since({}), {"items": [], "next_cursor": "0", "dropped": 0})
        for number in range(1, 3):
            feed.append({"n": number})
        page = feed.since({"limit": 1})
        self.assertEqual((page["items"], page["next_cursor"]), ([{"n": 1}], "1"))
        page = feed.since({"cursor": page["next_cursor"]})
        self.assertEqual((page["items"], page["next_cursor"]), ([{"n": 2}], "2"))
        self.assertEqual(feed.since({"cursor": "2"})["items"], [])
        for number in range(3, 9):
            feed.append({"n": number})
        page = feed.since({"cursor": "2"})
        self.assertEqual(([row["n"] for row in page["items"]], page["dropped"]), ([6, 7, 8], 3))
        # After a restart the old cursor is ahead of the new feed.
        fresh = sdk.Feed()
        fresh.append({"n": 1})
        self.assertEqual(fresh.since({"cursor": "500"})["items"], [{"n": 1}])

    def test_feed_wait_ends_on_the_first_event(self):
        feed = sdk.Feed()
        threading.Timer(.1, feed.append, [{"n": 1}]).start()
        started = time.monotonic()
        self.assertEqual(feed.since({}, wait=5)["items"], [{"n": 1}])
        self.assertLess(time.monotonic() - started, 3)

    def test_arguments_are_checked(self):
        schema = {"type": "object", "additionalProperties": False, "required": ["n"], "properties": {
            "n": {"type": "integer", "minimum": 1, "maximum": 5}, "tags": {
                "type": "array", "maxItems": 2, "items": {"enum": ["a", "b"]}}}}
        sdk.validate({"n": 5, "tags": ["a"]}, schema)
        for value in ({}, {"n": 0}, {"n": 6}, {"n": True}, {"n": 1.5}, {"n": 1, "x": 1}, {"n": 1, "tags": ["c"]},
                      {"n": 1, "tags": ["a"] * 3}, []):
            with self.assertRaises(sdk.ToolError, msg=value):
                sdk.validate(value, schema)
        with self.assertRaises(sdk.ToolError):
            sdk.validate(float("nan"), {"type": "number"})

    def test_an_action_runs_once_even_after_a_crash(self):
        with tempfile.TemporaryDirectory() as directory:
            path, done = Path(directory) / "actions.sqlite3", []
            ledger = sdk._Ledger(path)
            arguments = {"request_id": "request-1", "amount": 1}

            def act():
                done.append(1)
                return {"count": len(done)}
            self.assertEqual(ledger.run("pay", arguments, act), {"count": 1})
            self.assertEqual(sdk._Ledger(path).run("pay", arguments, act), {"count": 1})
            self.assertEqual(len(done), 1)
            with self.assertRaises(sdk.ToolError) as caught:
                ledger.run("pay", {**arguments, "amount": 2}, act)
            self.assertEqual(caught.exception.code, "request_id_reused")

            def crash():
                raise RuntimeError("connection lost")
            second = {"request_id": "request-2"}
            with self.assertRaises(RuntimeError):
                ledger.run("pay", second, crash)
            with self.assertRaises(sdk.ToolError) as caught:
                ledger.run("pay", second, act)
            self.assertEqual((caught.exception.code, len(done)), ("outcome_unknown", 1))

            def refuse():
                raise sdk.ToolError("not enough funds")
            third = {"request_id": "request-3"}
            with self.assertRaises(sdk.ToolError):
                ledger.run("pay", third, refuse)
            self.assertEqual(ledger.run("pay", third, act), {"count": 2})
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)

    def test_rules_cover_unsafe_actions(self):
        tool = {"name": "order.send", "description": "Send one order.",
                "inputSchema": {"type": "object", "additionalProperties": False, "properties": {}},
                "outputSchema": {"type": "object", "properties": {"ticket": {"type": "integer"}}},
                "annotations": {"readOnlyHint": False}}
        self.assertIn("request_id", native_issues([tool])[0])
        tool["inputSchema"]["required"] = ["request_id"]
        self.assertEqual(native_issues([tool]), [])


class ProtocolTest(unittest.TestCase):
    def test_malformed_messages_do_not_stop_the_plugin(self):
        with tempfile.TemporaryDirectory() as directory:
            project = create(Path(directory) / "demo", "demo", "Answer malformed messages.")
            process = subprocess.Popen([str(project / "server.py")], cwd=project, stdin=subprocess.PIPE,
                                       stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
            lines = [b"not json", b"[]", b"[" * 100_000, b'{"id":1}', b'{"id":2,"method":["x"]}',
                     b'{"id":3,"method":"tools/call","params":[1]}',
                     b'{"id":4,"method":"tools/call","params":{"name":["item.list"]}}',
                     b'{"id":5,"method":"tools/call","params":{"name":"item.list","arguments":"text"}}',
                     b'{"method":"notifications/cancelled","params":{"requestId":{"a":1}}}',
                     b'{"method":"notifications/unknown"}', b'{"id":6,"method":"ping"}']
            output, _ = process.communicate(b"\n".join(lines) + b"\n", timeout=20)
            replies = {reply["id"]: reply for reply in map(json.loads, output.splitlines()) if reply["id"]}
            self.assertEqual((replies[6]["result"], process.returncode), ({}, 0))
            self.assertTrue(all("error" in replies[number] for number in (1, 2, 3, 4)))


class DescriptionTest(unittest.TestCase):
    def test_author_text_becomes_one_harmless_line(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.assertEqual(describe(root, {}), "")
            (root / "Cargo.toml").write_text('[workspace.package]\ndescription = "From Cargo"\n')
            self.assertEqual(describe(root, {}), "From Cargo")
            (root / "package.json").write_text(json.dumps({"description": "Reads\n ${NAME}\x07 pages " + "x " * 300}))
            text = describe(root, {})
            self.assertTrue(text.startswith("Reads $ {NAME} pages") and len(text) <= 200 and text.isprintable(), text)
            for broken in ("{", "[]", '{"description": 5}', "[" * 100_000):
                (root / "package.json").write_text(broken)
                self.assertEqual(describe(root, {}), "From Cargo")
            configuration = tomllib.loads(config_text("demo", "/bin/x", [], description='Say "hi" \\ 日本'))
            self.assertEqual(configuration["servers"]["demo"]["description"], 'Say "hi" \\ 日本')


class SupervisorTest(unittest.TestCase):
    """A plugin that ignores every polite request, and its child, must not outlive the supervisor."""

    STUBBORN = """#!/usr/bin/env python3
import os, signal, subprocess, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
child = subprocess.Popen(["sleep", "300"], preexec_fn=lambda: signal.signal(signal.SIGTERM, signal.SIG_IGN))
print(os.getpid(), child.pid, flush=True)
while True:
    time.sleep(1)
"""

    def run_stubborn(self, end):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            plugin = root / "plugin"
            plugin.write_text(self.STUBBORN)
            plugin.chmod(0o700)
            (root / "secrets.json").write_text("{}")
            (root / "runtime.lock").touch()
            supervisor = subprocess.Popen(
                [sys.executable, str(ROOT / "scripts/alewo_hub_package.py"), "--supervise",
                 str(root / "secrets.json"), directory, str(plugin)],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            processes = [int(number) for number in supervisor.stdout.readline().split()]
            self.assertEqual(len(processes), 2)
            end(supervisor)
            wait(lambda: all(gone(pid) for pid in processes), "the plugin outlived its supervisor")
            # Nothing may keep the stream open or the package locked.
            self.assertEqual(supervisor.stdout.read(), b"")
            supervisor.stdout.close()
            supervisor.wait(5)

            def unlocked():
                with (root / "runtime.lock").open("rb") as lock:
                    try:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        return True
                    except BlockingIOError:
                        return False
            wait(unlocked, "the package stayed locked")

    def test_supervisor_is_killed(self):
        self.run_stubborn(lambda supervisor: (supervisor.kill(), supervisor.stdin.close()))

    def test_gateway_closes_the_connection(self):
        self.run_stubborn(lambda supervisor: supervisor.stdin.close())

    def test_supervisor_is_killed_while_stopping(self):
        def end(supervisor):
            supervisor.stdin.close()
            time.sleep(.2)
            supervisor.kill()
        self.run_stubborn(end)


class DefaultsTest(unittest.TestCase):
    def test_only_untouched_defaults_are_replaced(self):
        from alewo_hub_install import DEFAULT_CONFIG, PREVIOUS_DEFAULTS

        self.assertNotIn(DEFAULT_CONFIG, PREVIOUS_DEFAULTS)
        self.assertTrue(all("timeout_secs" not in text for text in PREVIOUS_DEFAULTS))
        self.assertNotIn(PREVIOUS_DEFAULTS[1] + "# mine\n", PREVIOUS_DEFAULTS)


class SkillTest(unittest.TestCase):
    def test_own_files_are_recognized_and_others_are_not(self):
        for client in ("claude", "codex"):
            text = content(client, "/opt/alewo-hub --home /home/me")
            self.assertTrue(is_managed(text))
            self.assertNotIn("{launcher}", text)
            self.assertIn("async () => {", text)
            self.assertEqual("$ARGUMENTS" in text, client == "claude")
        self.assertFalse(is_managed("---\nname: alewo-hub\n---\nMy own notes"))


class LifecycleTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.area = Path(cls.enterClassContext(tempfile.TemporaryDirectory(prefix="alewo-native-test-")))
        cls.home = cls.area / "home"
        cls.env = {**os.environ, "PRIVATE_SHELL_VALUE": "must-not-leak", "HOME": str(cls.area)}
        cls.project = create(cls.area / "notes", "notes", "Keep short notes for the lifecycle test.")
        cls.addClassCleanup(lambda: cls.cli("stop", check=False))
        cls.cli("setup", "--port", str(free_port()), "--binary", str(GATEWAY))

    @classmethod
    def cli(cls, *arguments, check=True):
        result = subprocess.run([str(CLI), "--home", str(cls.home), *arguments], env=cls.env,
                                capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
        if check and result.returncode:
            raise AssertionError(f"{arguments}: {result.stdout[-1500:]}{result.stderr[-1500:]}")
        return result

    def run_code(self, code):
        return json.loads(self.cli("run", code).stdout)

    def eventually(self, expected, code):
        deadline = time.monotonic() + 20
        while True:
            result = self.cli("run", code, check=False)
            value = json.loads(result.stdout) if result.returncode == 0 else None
            if value == expected:
                return
            self.assertLess(time.monotonic(), deadline, result.stdout + result.stderr)
            time.sleep(.3)

    def release(self, version, change=lambda source: source):
        declaration = self.project / "alewo-hub.json"
        document = json.loads(declaration.read_text())
        declaration.write_text(json.dumps({**document, "version": version}))
        server = self.project / "server.py"
        original = server.read_text()
        server.write_text(change(original))
        try:
            target = self.area / f"notes-{version}.zip"
            shutil.make_archive(str(target.with_suffix("")), "zip", self.area, "notes")
            return target
        finally:
            server.write_text(original)

    def test_lifecycle(self):
        packed = self.area / "notes.zip"
        self.cli("plugin", "pack", str(self.project), "-o", str(packed))
        plan = json.loads(self.cli("plugin", "install", str(packed), "--inspect").stdout)
        self.assertEqual((plan["id"], plan["native"], plan["secrets"]), ("notes", True, []))
        self.assertNotEqual(self.cli("plugin", "install", str(packed), "--yes", "--expect-sha256", "0" * 64,
                                     check=False).returncode, 0)
        self.cli("plugin", "install", str(packed), "--yes", "--expect-sha256", plan["archive_sha256"])
        listing = "async () => (await alewo.callTool('notes','item.list',{fields:['id'],limit:2})).items"
        self.eventually([{"id": 1}, {"id": 2}], listing)
        found = json.loads(self.cli("tools", "show me all items").stdout)["matches"][0]
        self.assertEqual(found["path"], "notes/item.list")
        self.assertIn("default 50", found["args"]["limit?"])
        self.assertIn("items: {id: integer, name: string}[]", found["returns"])
        self.assertEqual(json.loads(self.cli("tools").stdout)["plugins"], [
            {"id": "notes", "tools": 3, "about": "Keep short notes for the lifecycle test."}])

        # The same request acts once; its change appears once in the feed.
        rename = "alewo.callTool('notes','item.rename',{id:1,name:'first',request_id:'request-0001'})"
        self.assertEqual(self.run_code(f"async () => [await {rename}, await {rename}]"),
                         [{"id": 1, "name": "first"}] * 2)
        self.assertEqual(self.run_code("async () => (await alewo.callTool('notes','item.changes',{})).items.length"), 1)
        reused = self.cli("run", f"async () => await {rename.replace('first', 'other')}", check=False)
        self.assertIn("request_id_reused", reused.stdout + reused.stderr)

        # A large value is printed whole although the gateway pages it.
        self.assertEqual(len(self.run_code("async () => Array.from({length:9000},(_,i)=>({i}))")), 9000)

        environment = Path(f"/proc/{(self.home / 'gateway.pid').read_text().strip()}/environ").read_bytes()
        self.assertNotIn(b"must-not-leak", environment)
        self.assertEqual((self.home / "gateway.log").stat().st_mode & 0o777, 0o600)
        checks = {row["check"]: row["status"] for row in json.loads(self.cli("doctor").stdout)}
        self.assertEqual((checks["gateway"], checks["sandbox"], checks["private files"]), ("ok",) * 3)

        # A remark reaches search without restarting the plugin or the gateway.
        def noted(tool, words="rename item"):
            hits = json.loads(self.cli("tools", words).stdout)["matches"]
            return next(hit for hit in hits if hit["path"] == f"notes/{tool}").get("note")

        def wait_note(tool, text):
            deadline = time.monotonic() + 15
            while noted(tool) != text:
                self.assertLess(time.monotonic(), deadline, f"note is {noted(tool)!r}")
                time.sleep(.3)
        self.assertTrue(json.loads(self.cli("plugin", "notes", "notes").stdout)["complete"])
        gateway = (self.home / "gateway.pid").read_text()
        remark = "Names longer than 80 characters are refused."
        self.cli("plugin", "note", "notes", "item.rename", remark)
        wait_note("item.rename", remark)
        self.assertIsNone(noted("item.list", "list items"))
        # The running plugin keeps its state, so its feed still holds the earlier change.
        self.assertEqual(self.run_code("async () => (await alewo.callTool('notes','item.changes',{})).items.length"), 1)
        for tool, text in (("item.missing", "x"), ("item.list", "x" * 241), ("item.list", "see /home/me/notes")):
            self.assertNotEqual(self.cli("plugin", "note", "notes", tool, text, check=False).returncode, 0, text)
        # Damaged notes are ignored; the plugin itself keeps working.
        saved = self.home / "plugins/notes/notes.json"
        content = saved.read_text()
        saved.write_text("{")
        wait_note("item.rename", None)
        self.assertEqual(self.run_code(listing), [{"id": 1}, {"id": 2}])
        saved.write_text(content)
        wait_note("item.rename", remark)
        self.assertEqual((self.home / "gateway.pid").read_text(), gateway)

        # An update replaces the plugin; a broken one leaves the working version in place.
        better = self.release("0.2.0", lambda source: source.replace('f"item-{number}"', 'f"note-{number}"'))
        name = "async () => (await alewo.callTool('notes','item.list',{limit:1})).items[0].name"
        # The installed version keeps answering while the new one is still starting.
        slow = self.release("0.2.0", lambda source: source.replace(
            'f"item-{number}"', 'f"note-{number}"').replace("#!/usr/bin/env python3", "#!/usr/bin/env python3\nimport time; time.sleep(4)"))
        with subprocess.Popen([str(CLI), "--home", str(self.home), "plugin", "update", str(slow), "--yes"],
                              env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as updating:
            answers = []
            while updating.poll() is None:
                result = self.cli("run", name, check=False)
                if updating.poll() is None:
                    answers.append(result.stdout.strip())
            self.assertEqual(updating.returncode, 0)
        self.assertGreaterEqual(answers.count('"first"'), 3, answers)
        self.eventually("note-1", name)
        self.assertNotEqual(self.cli("plugin", "install", str(better), "--yes", check=False).returncode, 0)
        self.cli("plugin", "update", str(better), "--yes")
        # Remarks survive an update and ask for a new look.
        review = json.loads(self.cli("plugin", "notes", "notes").stdout)
        self.assertEqual((review["notes"], review["complete"]), ({"item.rename": remark}, False))
        self.assertIn("0.1.0", review["outdated"])
        self.cli("plugin", "note", "notes", "item.rename", remark)
        self.assertTrue(json.loads(self.cli("plugin", "notes", "notes").stdout)["complete"])
        self.eventually("note-1", name)
        for broken in (self.release("0.3.0", lambda source: "import sys\nsys.exit(1)\n"),
                       self.release("0.4.0", lambda source: source.replace("input=LIST_INPUT", "input={}"))):
            failed = self.cli("plugin", "update", str(broken), "--yes", check=False)
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("previous version of notes stays installed", failed.stderr)
            self.eventually("note-1", name)
        # Files go away with the next plugin command after the running process has stopped.
        self.cli("plugin", "uninstall", "notes")
        deadline = time.monotonic() + 20
        while list((self.home / "plugins/packages").iterdir()):
            self.assertLess(time.monotonic(), deadline, "package files were not removed")
            time.sleep(.3)
            self.cli("plugin", "list")
        self.assertFalse(saved.exists())

        # A long installation holds the lock. Looking and closing access still work.
        with (self.home / "operator.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            started = time.monotonic()
            self.assertIn("running", self.cli("status").stdout)
            self.cli("plugin", "list")
            self.cli("offline")
            self.assertLess(time.monotonic() - started, 8)
            busy = self.cli("plugin", "enable", "notes", check=False)
            self.assertIn("operasi lain masih berjalan", busy.stderr)

        # These need a terminal and must not change anything without one.
        for command in ("password", "online"):
            self.assertNotEqual(self.cli(command, check=False).returncode, 0)
        self.assertFalse((self.home / "oauth-password.json").exists())


if __name__ == "__main__":
    unittest.main()
