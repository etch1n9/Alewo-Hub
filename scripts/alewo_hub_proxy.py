"""Use the configured HTTP proxy for Quick Tunnel provisioning and edge TCP."""

import base64
from contextlib import ExitStack, contextmanager, suppress
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import select
import socket
from socketserver import BaseRequestHandler, ThreadingTCPServer
import subprocess
import sys
from threading import Thread
import urllib.error
import urllib.parse
import urllib.request

QUICK_API = "https://api.trycloudflare.com/tunnel"
EDGES = ("region1.v2.argotunnel.com:7844", "region2.v2.argotunnel.com:7844")
MAX_RESPONSE = 1024 * 1024


def configured_proxy():
    proxy = urllib.request.getproxies().get("https", "")
    parts = urllib.parse.urlsplit(proxy)
    return proxy if (parts.scheme == "http" and parts.hostname
                     and not urllib.request.proxy_bypass("api.trycloudflare.com")) else None


@contextmanager
def run_bridge(proxy, env, startup_log):
    """Let the connector hold the bridge open for the connector's lifetime."""
    with ExitStack() as stack:
        read_fd, write_fd = os.pipe()
        lifetime = stack.enter_context(os.fdopen(write_fd, "wb"))
        with os.fdopen(read_fd, "rb") as read_end:
            process = subprocess.Popen(
                [sys.executable, str(Path(__file__).resolve()), str(read_end.fileno())],
                env={**env, "ALEWO_HUB_OUTBOUND_PROXY": proxy},
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=startup_log,
                pass_fds=(read_end.fileno(),), start_new_session=True,
            )
        stdout = stack.enter_context(process.stdout)
        if not select.select([stdout], [], [], 5)[0]:
            raise ValueError("Proxy konektor tidak siap.")
        try:
            flags = json.loads(stdout.read1(8192))
        except ValueError as error:
            raise ValueError("Proxy konektor gagal dijalankan.") from error
        yield flags, (lifetime.fileno(),)


class ProvisionHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        if (self.path != self.server.registration_path
                or self.headers.get("Content-Length", "0") != "0"
                or self.headers.get("Transfer-Encoding")):
            self.send_error(404)
            return
        request = urllib.request.Request(
            QUICK_API, data=b"",
            headers={"Content-Type": "application/json",
                     "User-Agent": self.headers.get("User-Agent", "cloudflared")},
        )
        try:
            response = self.server.http.open(request, timeout=10)
        except urllib.error.HTTPError as error:
            response = error
        except OSError:
            self.send_error(502)
            return
        with response:
            data = response.read(MAX_RESPONSE + 1)
            if len(data) > MAX_RESPONSE:
                self.send_error(502)
                return
            self.send_response(response.status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class EdgeServer(ThreadingTCPServer):
    daemon_threads = True


class EdgeHandler(BaseRequestHandler):
    def handle(self):
        proxy = self.server.proxy
        destination = self.server.destination
        with suppress(OSError), socket.create_connection((proxy.hostname, proxy.port or 80), timeout=6) as upstream:
            request = f"CONNECT {destination} HTTP/1.1\r\nHost: {destination}\r\n"
            if proxy.username is not None:
                user = urllib.parse.unquote(proxy.username)
                password = urllib.parse.unquote(proxy.password or "")
                credentials = base64.b64encode(f"{user}:{password}".encode()).decode()
                request += f"Proxy-Authorization: Basic {credentials}\r\n"
            upstream.sendall((request + "\r\n").encode("ascii"))
            response = bytearray()
            while b"\r\n\r\n" not in response and len(response) < 8192:
                data = upstream.recv(8192 - len(response))
                if not data:
                    return
                response.extend(data)
            headers, separator, extra = response.partition(b"\r\n\r\n")
            if not separator or headers.split(b"\r\n", 1)[0].split()[1:2] != [b"200"]:
                return
            if extra:
                self.request.sendall(extra)
            self.forward(upstream)

    def forward(self, upstream):
        self.request.settimeout(20)
        upstream.settimeout(20)
        peers = {self.request: upstream, upstream: self.request}
        while peers:
            readable, _, _ = select.select(list(peers), [], [], 20)
            for source in readable:
                data = source.recv(65536)
                target = peers[source]
                if data:
                    target.sendall(data)
                else:
                    del peers[source]
                    with suppress(OSError):
                        target.shutdown(socket.SHUT_WR)


def main():
    proxy = os.environ.pop("ALEWO_HUB_OUTBOUND_PROXY")
    with os.fdopen(int(sys.argv[1]), "rb") as lifetime, ExitStack() as stack:
        api = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), ProvisionHandler))
        prefix = "/" + secrets.token_urlsafe(24)
        api.registration_path = prefix + "/tunnel"
        api.http = urllib.request.build_opener(
            urllib.request.ProxyHandler({"https": proxy}), NoRedirect())
        addresses = []
        servers = [api]
        for edge in EDGES:
            server = stack.enter_context(EdgeServer(("127.0.0.1", 0), EdgeHandler))
            server.proxy = urllib.parse.urlsplit(proxy)
            server.destination = edge
            addresses.extend(("--edge", f"127.0.0.1:{server.server_address[1]}"))
            servers.append(server)
        for server in servers:
            Thread(target=server.serve_forever, daemon=True).start()
        print(json.dumps(["--quick-service", f"http://127.0.0.1:{api.server_address[1]}{prefix}",
                          "--protocol", "http2", *addresses]), flush=True)
        lifetime.read(1)


if __name__ == "__main__":
    main()
