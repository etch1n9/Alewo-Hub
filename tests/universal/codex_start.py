"""Connecting Codex must tolerate a slow start and report a real failure clearly."""
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
import alewo_hub_wizard as wizard

FAKE = """\
#!/usr/bin/env python3
import json, sys, time
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    if message["method"] == "initialize":
        time.sleep({delay})
        if {crash}:
            sys.exit(3)
    result = {{"status": "ok"}} if message["method"] == "config/batchWrite" else {{"layers": []}}
    print(json.dumps({{"id": message["id"], "result": result}}), flush=True)
"""
DEFINITION = {"url": "http://127.0.0.1:7777/mcp", "http_headers": {"Authorization": "Bearer test"}}


class CodexStartTest(unittest.TestCase):
    def connect(self, *, delay=0, crash=False):
        home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        binary = home / "codex"
        binary.write_text(textwrap.dedent(FAKE).format(delay=delay, crash=crash))
        binary.chmod(0o700)
        return wizard.codex_write(str(binary), home / "config.toml", DEFINITION)

    def test_start_may_take_longer_than_an_ordinary_reply(self):
        with patch.object(wizard, "CODEX_REPLY_SECS", .5):
            self.assertEqual(self.connect(delay=1), "alewo-hub")

    def test_default_covers_a_cold_start_of_more_than_a_minute(self):
        self.assertGreaterEqual(wizard.CODEX_START_SECS, 120)

    def test_timeout_names_the_stage_and_limit(self):
        with patch.object(wizard, "CODEX_START_SECS", .3):
            with self.assertRaisesRegex(ValueError, "initialize dalam 0.3 detik"):
                self.connect(delay=2)

    def test_crash_is_not_reported_as_a_timeout(self):
        with self.assertRaisesRegex(ValueError, "berhenti pada tahap initialize"):
            self.connect(crash=True)


if __name__ == "__main__":
    unittest.main()
