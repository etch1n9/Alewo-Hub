"""`up` connects the installed clients once and replaces a gateway that cannot go online."""
import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
import alewo_hub_control as control
import alewo_hub_skill as skill
import alewo_hub_wizard as wizard

URL = "http://127.0.0.1:7777/mcp"
HEADERS = {"Authorization": "Bearer secret"}


class ServerUpTest(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        (self.home / "settings.json").write_text("{}")
        (self.home / "client.token").write_text("secret\n")
        self.enterContext(patch.dict(os.environ, CLAUDE_CONFIG_DIR=str(self.home), CODEX_HOME=str(self.home)))
        self.calls = []

    def operator(self, pid=None):
        record = lambda name: lambda *_: self.calls.append(name)
        return SimpleNamespace(state=lambda _: {"online_oauth": True}, localize_config=record("localize"),
                               gateway_pid=lambda *_: pid, stop_gateway=record("stop"), start=record("start"),
                               endpoint=lambda _: URL)

    def save(self, client, *_):
        self.calls.append(client)
        if client == "claude":
            (self.home / ".claude.json").write_text(json.dumps({"mcpServers": {"alewo-hub": {"url": URL, "headers": HEADERS}}}))
        else:
            (self.home / "config.toml").write_text(
                f'[mcp_servers.alewo-hub]\nurl = "{URL}"\nhttp_headers = {{ Authorization = "Bearer secret" }}\n')

    def up(self, *, pid=None, save=None):
        output = io.StringIO()
        with patch.object(control.shutil, "which", lambda name: name), \
                patch.object(wizard, "configure_client", save or self.save), \
                patch.object(control, "online", lambda *_: self.calls.append("online")), \
                contextlib.redirect_stdout(output):
            control.up(self.operator(pid), self.home)
        return output.getvalue()

    def test_clients_are_configured_only_once(self):
        self.up()
        self.assertEqual(self.calls, ["localize", "start", "claude", "codex", "online"])
        self.calls.clear()
        self.up()
        self.assertEqual(self.calls, ["localize", "start", "online"])

    def test_a_gateway_without_public_access_is_replaced(self):
        self.up(pid=os.getpid())
        self.assertEqual(self.calls[:3], ["localize", "stop", "start"])

    def test_a_client_failure_is_reported_after_going_online(self):
        with self.assertRaisesRegex(ValueError, "could not be connected"):
            self.up(save=lambda *_: None)
        self.assertIn("online", self.calls)

    def test_the_token_is_never_printed(self):
        self.assertNotIn("secret", self.up())

    def test_the_chat_command_starts_everything(self):
        for client in ("claude", "codex"):
            text = skill.content(client, "/opt/alewo-hub")
            self.assertIn("| `start` | `CLI up`", text)
            self.assertIn("outside it", text)

    def test_a_changed_token_is_noticed(self):
        self.save("claude")
        self.save("codex")
        for client in ("claude", "codex"):
            self.assertTrue(wizard.client_connected(client, URL, "secret"))
            self.assertFalse(wizard.client_connected(client, URL, "other"))


if __name__ == "__main__":
    unittest.main()
