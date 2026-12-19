"""Regression checks for public endpoint rotation in the interactive installer."""
import hashlib
import http.client
import io
import json
import runpy
import urllib.error
import urllib.request
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
import alewo_hub_dns as dns
import alewo_hub_tunnel as tunnel
import alewo_hub_wizard as wizard


class OnlineRotationTest(unittest.TestCase):
    old_url = "https://previous.tunnel.to/mcp"
    new_url = "https://replacement.tunnel.to/mcp"
    local = "http://127.0.0.1:7777/mcp"

    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.operator = Mock()
        self.operator.endpoint.return_value = self.local
        self.operator.managed_pid.return_value = 123
        self.operator.replace_private.side_effect = lambda path, text: path.write_text(text)
        self.config = {"online_oauth": True, "session_recovery": True}

    def install_online_state(self):
        (self.home / "oauth-password.json").write_text("{}")
        (self.home / "online.json").write_text(json.dumps({
            "provider": "tunnelto",
            "binary": "/bin/tunnelto",
            "origin": self.local.removesuffix("/mcp"),
            "url": self.old_url,
        }))

    def test_make_online_reuses_a_healthy_tunnel(self):
        self.install_online_state()
        with patch.object(tunnel, "start_connector") as start:
            self.assertEqual(tunnel.make_online(self.operator, self.home, self.config), self.old_url)
        start.assert_not_called()
        self.operator.terminate_pid.assert_not_called()

    def test_repair_rotates_even_when_the_old_tunnel_is_healthy(self):
        self.install_online_state()
        with patch.object(tunnel, "start_connector", side_effect=[OSError("primary offline"), self.new_url]) as start:
            self.assertEqual(tunnel.make_online(self.operator, self.home, self.config, rotate=True), self.new_url)
        self.operator.terminate_pid.assert_called_once()
        self.operator.probe.assert_not_called()
        self.assertEqual([call.args[-1] for call in start.call_args_list], [tunnel.CLOUDFLARED, tunnel.TUNNEL_TO])
        self.assertTrue(all(call.kwargs["previous_url"] == self.old_url for call in start.call_args_list))

    def test_rotating_provider_must_announce_a_different_verified_url(self):
        directory = self.home / "tunnel"
        directory.mkdir()

        def announce(url):
            process = Mock(pid=123)
            process.poll.return_value = None

            def launch(command, *, stdout, **kwargs):
                stdout.write((url.removesuffix("/mcp") + "\n").encode())
                stdout.flush()
                return process

            return process, launch

        old_process, old_launch = announce(self.old_url)
        new_process, new_launch = announce(self.new_url)
        with patch.object(tunnel, "connector", return_value=Path("/bin/tunnelto")), \
                patch.object(tunnel, "tunnel_to_region", return_value=()):
            with patch.object(tunnel.subprocess, "Popen", side_effect=old_launch):
                with self.assertRaisesRegex(ValueError, "endpoint publik lama"):
                    tunnel.start_connector(self.operator, self.home, self.config, directory,
                                           self.local.removesuffix("/mcp"), tunnel.TUNNEL_TO, previous_url=self.old_url)
            self.operator.probe.assert_not_called()
            old_process.terminate.assert_called_once()
            self.assertFalse((self.home / "online.json").exists())
            self.assertFalse((self.home / "oauth-origin").exists())
            with patch.object(tunnel.subprocess, "Popen", side_effect=new_launch):
                url = tunnel.start_connector(self.operator, self.home, self.config, directory,
                                             self.local.removesuffix("/mcp"), tunnel.TUNNEL_TO, previous_url=self.old_url)
            self.assertEqual(url, self.new_url)
            self.operator.probe.assert_called_once_with(self.home, self.config, self.new_url, public=True)
            self.assertEqual(tunnel.details(self.home)["url"], self.new_url)
            self.assertEqual(tunnel.last_endpoint(self.home), self.new_url)
            new_process.terminate.assert_not_called()

    def test_cloudflared_install_tries_next_source_when_a_candidate_is_invalid(self):
        binary = self.home / "cloudflared"
        expected = b"verified release candidate"
        checksum = hashlib.sha256(expected).hexdigest()
        api_request = urllib.request.Request("https://api.github.com/test-asset")
        attempts = []

        def download(request, candidate):
            self.assertFalse(candidate.exists())
            if request is api_request:
                attempts.append("api")
                candidate.write_bytes(b"partial")
                raise http.client.IncompleteRead(b"partial")
            attempts.append("binary")
            candidate.write_bytes(b"wrong checksum")

        def extract(asset, arch, candidate):
            self.assertFalse(candidate.exists())
            attempts.append("deb")
            candidate.write_bytes(expected)

        with patch.dict(tunnel.CLOUDFLARED.checksums, {"amd64": checksum}), \
                patch.object(tunnel, "release_asset_request", return_value=api_request), \
                patch.object(tunnel, "download_release_file", side_effect=download), \
                patch.object(tunnel, "extract_cloudflared_deb", side_effect=extract):
            tunnel.download_cloudflared("amd64", binary)
        self.assertEqual(attempts, ["binary", "api", "deb"])
        self.assertEqual(binary.read_bytes(), expected)

    def test_new_name_is_never_looked_up_locally_before_it_exists(self):
        host = "fresh.example.test"
        answers = [{"Status": 3}, {"Status": 0, "Answer": [{"type": 5, "data": "alias."},
                                                         {"type": 1, "data": "192.0.2.7"}]}]
        opener = Mock()
        opener.open.side_effect = lambda *args, **kwargs: io.BytesIO(json.dumps(answers.pop(0)).encode())
        with patch.object(dns.urllib.request, "build_opener", return_value=opener), \
                patch.object(dns.socket, "create_connection") as connection:
            with self.assertRaises(dns.NotPublished):
                dns.connect((host, 443), 3)
            connection.assert_not_called()
            dns.connect((host, 443), 3)
            connection.assert_called_once_with(("192.0.2.7", 443), 3)
            # Without any reachable resolver the system's own one is the only option.
            opener.open.side_effect = OSError("blocked")
            dns.connect(("other.example.test", 443), 3)
            self.assertEqual(connection.call_args.args[0], ("other.example.test", 443))

    def test_public_probe_retries_only_proxy_connect_errors(self):
        path = Path(__file__).resolve().parents[2] / "scripts" / "alewo-hub"
        handler = runpy.run_path(str(path))["PublicProxyHTTPS"]()
        request = urllib.request.Request(self.new_url, data=b"{}")
        transient = urllib.error.URLError(OSError("Tunnel connection failed: 502 Bad Gateway"))
        timeout = TimeoutError("origin response timed out")
        with patch.object(urllib.request.HTTPSHandler, "https_open",
                          side_effect=[transient, object()]) as connect:
            handler.https_open(request)
            self.assertEqual(connect.call_count, 2)
        with patch.object(urllib.request.HTTPSHandler, "https_open", side_effect=timeout) as connect:
            with self.assertRaises(TimeoutError):
                handler.https_open(request)
            self.assertEqual(connect.call_count, 1)

    def test_unreachable_old_primary_allows_a_fresh_primary_tunnel(self):
        self.install_online_state()
        active = self.home / "online.json"
        old = json.loads(active.read_text())
        old.update(provider="cloudflared", binary="/bin/cloudflared", url="https://previous.trycloudflare.com/mcp")
        active.write_text(json.dumps(old))
        self.operator.probe.return_value = False
        with patch.object(tunnel, "start_connector", return_value=self.new_url) as start:
            self.assertEqual(tunnel.make_online(self.operator, self.home, self.config), self.new_url)
        start.assert_called_once()
        self.assertEqual(start.call_args.args[-1], tunnel.CLOUDFLARED)
        self.assertEqual(start.call_args.kwargs["previous_url"], old["url"])

    def test_primary_works_in_auto_mode_without_looking_for_a_proxy(self):
        self.install_online_state()
        with patch.object(tunnel, "configured_proxy") as proxy, \
                patch.object(tunnel, "start_connector", return_value=self.new_url) as start:
            self.assertEqual(tunnel.make_online(self.operator, self.home, self.config, rotate=True), self.new_url)
        start.assert_called_once()
        self.assertEqual(start.call_args.args[-1], tunnel.CLOUDFLARED)
        self.assertNotIn("protocol", start.call_args.kwargs)
        self.assertNotIn("proxy", start.call_args.kwargs)
        proxy.assert_not_called()

    def test_quic_failure_tries_native_http2_before_looking_for_a_proxy(self):
        self.install_online_state()
        with patch.object(tunnel, "configured_proxy") as proxy, \
                patch.object(tunnel, "start_connector", side_effect=[
                    tunnel.CloudQuicUnavailable("QUIC failed"), self.new_url]) as start:
            self.assertEqual(tunnel.make_online(self.operator, self.home, self.config, rotate=True), self.new_url)
        self.assertEqual(start.call_count, 2)
        self.assertEqual([call.args[-1] for call in start.call_args_list], [tunnel.CLOUDFLARED] * 2)
        self.assertEqual([call.kwargs.get("protocol") for call in start.call_args_list], [None, "http2"])
        proxy.assert_not_called()

    def test_path_without_proxy_falls_back_after_both_native_transports_fail(self):
        self.install_online_state()
        with patch.object(tunnel, "configured_proxy", return_value=None) as proxy, \
                patch.object(tunnel, "start_connector", side_effect=[
                    tunnel.CloudQuicUnavailable("QUIC failed"),
                    tunnel.CloudDirectUnavailable("TCP edge unreachable"),
                    self.new_url]) as start:
            self.assertEqual(tunnel.make_online(self.operator, self.home, self.config, rotate=True), self.new_url)
        self.assertEqual([call.args[-1] for call in start.call_args_list],
                         [tunnel.CLOUDFLARED, tunnel.CLOUDFLARED, tunnel.TUNNEL_TO])
        self.assertTrue(all("proxy" not in call.kwargs for call in start.call_args_list))
        proxy.assert_called_once()

    def test_native_http2_is_not_repeated_if_cloudflared_already_tried_it(self):
        output = 'ERR Failed to dial a quic connection'
        self.assertIsInstance(tunnel.direct_edge_error(output, "failed", None), tunnel.CloudQuicUnavailable)
        for details, protocol in (
            (output + '\nINF Switching to fallback protocol http2 connIndex=0', None),
            (output, "http2"),
        ):
            self.assertIs(type(tunnel.direct_edge_error(details, "failed", protocol)), tunnel.CloudDirectUnavailable)

    def test_primary_retries_with_configured_proxy_before_using_fallback(self):
        self.install_online_state()
        proxy = "http://127.0.0.1:3128"
        for proxy_recovers in (True, False):
            with self.subTest(proxy_recovers=proxy_recovers):
                attempts = [tunnel.CloudDirectUnavailable("direct route unavailable")]
                if not proxy_recovers:
                    attempts.append(OSError("proxy unavailable"))
                attempts.append(self.new_url)
                with patch.object(tunnel, "configured_proxy", return_value=proxy), \
                        patch.object(tunnel, "start_connector", side_effect=attempts) as start:
                    result = tunnel.make_online(self.operator, self.home, self.config, rotate=True)
                self.assertEqual(result, self.new_url)
                self.assertEqual(start.call_args_list[0].args[-1], tunnel.CLOUDFLARED)
                self.assertEqual(start.call_args_list[1].args[-1], tunnel.CLOUDFLARED)
                self.assertEqual(start.call_args_list[1].kwargs["proxy"], proxy)
                self.assertTrue(all("protocol" not in call.kwargs for call in start.call_args_list))
                if proxy_recovers:
                    self.assertEqual(start.call_count, 2)
                else:
                    self.assertEqual(start.call_count, 3)
                    self.assertEqual(start.call_args_list[2].args[-1], tunnel.TUNNEL_TO)

    def test_quota_prompts_once_and_retries_only_the_fallback(self):
        self.install_online_state()
        account_token = "tt_live_test_account"

        def connect(directory):
            credential = directory / tunnel.ACCOUNT_TOKEN
            credential.write_text(account_token + "\n")
            credential.chmod(0o600)
            return True

        account = Mock(side_effect=connect)
        with patch.object(tunnel, "start_connector", side_effect=[
                OSError("primary offline"), tunnel.TunnelAccountRequired("quota"), self.new_url]) as start:
            result = tunnel.make_online(self.operator, self.home, self.config,
                                        rotate=True, request_tunnel_account=account)
        self.assertEqual(result, self.new_url)
        self.assertEqual([call.args[-1] for call in start.call_args_list],
                         [tunnel.CLOUDFLARED, tunnel.TUNNEL_TO, tunnel.TUNNEL_TO])
        account.assert_called_once_with(self.home / "tunnel")
        self.assertEqual(tunnel.tunnel_account_token(self.home / "tunnel"), account_token)

    def test_saved_account_goes_only_to_the_fallback_environment(self):
        directory = self.home / "tunnel"
        directory.mkdir()
        token = "tt_live_test_account"
        credential = directory / tunnel.ACCOUNT_TOKEN
        credential.write_text(token + "\n")
        credential.chmod(0o600)

        def spawn(command, *, env, **kwargs):
            self.assertEqual(env.get("TUNNELTO_TOKEN"), token if command[1] == "expose" else None)
            self.assertFalse(any(token in item for item in command))
            raise OSError("capture launch arguments")

        with patch.object(tunnel, "connector", return_value=Path("/bin/dummy")), \
                patch.object(tunnel, "tunnel_to_region", return_value=()), \
                patch.object(tunnel.subprocess, "Popen", side_effect=spawn) as popen:
            for provider in tunnel.CONNECTORS:
                with self.assertRaisesRegex(OSError, "capture launch"):
                    tunnel.start_connector(self.operator, self.home, self.config, directory,
                                           self.local.removesuffix("/mcp"), provider, previous_url=None)
        self.assertEqual(popen.call_count, 2)

    def test_token_with_public_permissions_is_rejected(self):
        directory = self.home / "tunnel"
        directory.mkdir()
        credential = directory / tunnel.ACCOUNT_TOKEN
        credential.write_text("tt_live_test_account\n")
        credential.chmod(0o644)
        with self.assertRaisesRegex(ValueError, "0600"):
            tunnel.tunnel_account_token(directory)

    def test_wizard_repair_rotates_only_after_make_online_was_requested(self):
        for opted_in in (False, True):
            with self.subTest(opted_in=opted_in):
                if opted_in:
                    (self.home / "oauth-password.json").write_text("{}")
                with patch.object(wizard.os, "isatty", return_value=True), \
                        patch.object(wizard.alewo_hub_install, "installed", return_value=True), \
                        patch.object(wizard.alewo_hub_install, "read_settings", return_value=self.config), \
                        patch.object(wizard, "choose", side_effect=("1", "3")), \
                        patch.object(wizard, "apply_installation", return_value=self.config), \
                        patch.object(wizard, "print_remote_connection") as display, \
                        patch.object(tunnel, "make_online", return_value=self.new_url) as online:
                    self.assertEqual(wizard.run(self.operator, self.home), 0)
                if opted_in:
                    online.assert_called_once()
                    self.assertEqual(online.call_args.args, (self.operator, self.home, self.config))
                    self.assertTrue(online.call_args.kwargs["rotate"])
                    self.assertTrue(callable(online.call_args.kwargs["request_tunnel_account"]))
                    display.assert_called_once_with(self.new_url)
                else:
                    online.assert_not_called()
                    display.assert_not_called()


if __name__ == "__main__":
    unittest.main()
