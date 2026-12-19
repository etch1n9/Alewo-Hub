"""Expose and verify the existing loopback MCP endpoint on demand."""

from contextlib import nullcontext
from dataclasses import dataclass
import hashlib
import http.client
import json
import os
from pathlib import Path
import platform
import re
import shutil
import ssl
import stat
import subprocess
import tarfile
import tempfile
import time
import urllib.error
import urllib.request

from alewo_hub_control import service_environment
from alewo_hub_package import require
from alewo_hub_proxy import configured_proxy, run_bridge

ORIGIN_HOST = "alewo-hub-tunnel.localhost"
ORIGIN_URL = re.compile(r"http://127\.0\.0\.1:[0-9]{1,5}")
ARCHITECTURES = {"x86_64": "amd64", "aarch64": "arm64"}
NETWORK = re.compile(r"network is unreachable|i/o timeout|connection refused|no route to host|context deadline exceeded", re.IGNORECASE)
QUIC_DIAL_FAILURE = re.compile(r"failed to dial a quic connection|failed to dial to edge with quic", re.IGNORECASE)
HTTP2_ATTEMPT = re.compile(
    r"initial protocol http2|switching to fallback protocol http2|failed to dial (?:to edge with|a) http2",
    re.IGNORECASE,
)
EDGE_DIAL_FAILURE = re.compile(r"failed to dial (?:to edge|a http2)|dial tcp [^\s]+:7844", re.IGNORECASE)
SUBDOMAIN = r"[a-z0-9]+(?:-[a-z0-9]+)*"
TUNNEL_TO_DEFAULT_RELAY = "https://tor1.tunnel.to/connect"
TUNNEL_TO_WEST_RELAY = "https://sfo1.tunnel.to/connect"


@dataclass(frozen=True)
class Connector:
    name: str
    label: str
    repository: str
    version: str
    domain: str
    checksums: dict[str, str]
    archive_checksums: dict[str, str] | None = None

    @property
    def hostname(self):
        return SUBDOMAIN + r"\." + re.escape(self.domain)


CLOUDFLARED = Connector(
    "cloudflared", "utama", "cloudflare/cloudflared", "2026.12.1", "trycloudflare.com",
    {
        "amd64": "0b11d07d65a43a66da5f9a883a8defe8aa5da0d69b4cfcf461601cd32cbf7657",
        "arm64": "b577984c074b37547753266775915340caf31b43893d26f62093bec172b89ae9",
    },
)
CLOUDFLARED_DEB_CHECKSUMS = {
    "amd64": "cccb00ab64ad6363f43acad755f37a167dd4942e7fe51de6e9d35f2d1afa1be0",
    "arm64": "12eb7da7d26b901eb3034352b0d13a70368dabf85fdce53373d26e008d49dd05",
}
TUNNEL_TO = Connector(
    "tunnelto", "cadangan", "tunnel-to/tunnelto-client", "v0.1.7", "tunnel.to",
    {
        "amd64": "b31f7d73038cc28a5797f39a9dd1ac48db23c76200b6f3befc32fd0835dbb4a9",
        "arm64": "6db953e5d205a3bfa99dd402af355e50b9360c9f082b10b0c54d3a4a139801a6",
    },
    {
        "amd64": "4ae77b221a4de3d8d38a7f8d7ce22f797a6ebbab95e2dbd724ffbee4c4d2b83d",
        "arm64": "a602fbc1f252f934fa28de1e48ba6da7f008957584f3df1ee321748210b24c3f",
    },
)
CONNECTORS = (CLOUDFLARED, TUNNEL_TO)
LAST_ENDPOINT = "online-last-url"
ACCOUNT_TOKEN = "tunnelto-account.token"
ACCOUNT_TOKEN_FORMAT = re.compile(r"tt_live_[A-Za-z0-9._-]{1,512}")


class CloudDirectUnavailable(ValueError):
    """Cloudflared could not establish its direct connection."""


class CloudQuicUnavailable(CloudDirectUnavailable):
    """The automatic transport failed to connect via QUIC before trying HTTP/2."""


class TunnelAccountRequired(ValueError):
    """The provider declined the anonymous allocation."""


def tunnel_account_token(directory):
    try:
        descriptor = os.open(directory / ACCOUNT_TOKEN, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return None
    with os.fdopen(descriptor, "rb") as token_file:
        info = os.fstat(token_file.fileno())
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid()
                and stat.S_IMODE(info.st_mode) == 0o600,
                "File token akun konektor harus milik pengguna dan berizin 0600.")
        try:
            value = token_file.read(1024).decode("ascii").strip()
        except UnicodeDecodeError as error:
            raise ValueError("Format token akun konektor tidak valid.") from error
        require(info.st_size < 1024 and ACCOUNT_TOKEN_FORMAT.fullmatch(value),
                "Format token akun konektor tidak valid.")
        return value


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def release_url(provider, asset):
    return f"https://github.com/{provider.repository}/releases/download/{provider.version}/{asset}"


def download_release_file(request, destination):
    with urllib.request.urlopen(request, timeout=15) as response, destination.open("wb") as stream:
        remaining = 128 * 1024 * 1024
        while block := response.read(1024 * 1024):
            remaining -= len(block)
            require(remaining >= 0, "Unduhan konektor melebihi batas ukuran.")
            stream.write(block)


def release_asset_request(provider, asset):
    base = f"https://api.github.com/repos/{provider.repository}/releases"
    headers = {"User-Agent": "Alewo-Hub", "X-GitHub-Api-Version": "2022-11-28"}
    metadata = urllib.request.Request(
        f"{base}/tags/{provider.version}", headers={**headers, "Accept": "application/vnd.github+json"})
    with urllib.request.urlopen(metadata, timeout=8) as response:
        release = json.loads(response.read(2 * 1024 * 1024))
    require(isinstance(release, dict) and isinstance(release.get("assets"), list),
            "Metadata rilis konektor tidak valid.")
    asset_id = next((item.get("id") for item in release["assets"]
                     if isinstance(item, dict) and item.get("name") == asset), None)
    require(type(asset_id) is int and asset_id > 0, "Aset biner rilis tidak ditemukan.")
    return urllib.request.Request(
        f"{base}/assets/{asset_id}", headers={**headers, "Accept": "application/octet-stream"})


def extract_cloudflared_deb(asset, arch, binary):
    unpacker = shutil.which("dpkg-deb")
    require(unpacker, "Ekstraktor dpkg-deb tidak tersedia.")
    archive = binary.with_name("release.deb")
    download_release_file(release_url(CLOUDFLARED, asset + ".deb"), archive)
    require(digest(archive) == CLOUDFLARED_DEB_CHECKSUMS[arch], "Checksum paket Debian tidak cocok.")
    unpacked = archive.with_name("deb-files")
    subprocess.run([unpacker, "-x", str(archive), str(unpacked)],
                   check=True, timeout=20, capture_output=True)
    candidate = unpacked / "usr/bin/cloudflared"
    require(candidate.is_file() and not candidate.is_symlink(),
            "Paket Debian tidak berisi biner yang diharapkan.")
    candidate.replace(binary)


def download_cloudflared(arch, binary):
    asset = f"cloudflared-linux-{arch}"
    attempts = (
        ("unduhan biner resmi", lambda: download_release_file(release_url(CLOUDFLARED, asset), binary)),
        ("API aset rilis", lambda: download_release_file(release_asset_request(CLOUDFLARED, asset), binary)),
        ("paket Debian resmi", lambda: extract_cloudflared_deb(asset, arch, binary)),
    )
    errors = []
    for label, download in attempts:
        binary.unlink(missing_ok=True)
        print(f"Mencoba pemasangan konektor utama lewat {label}…", flush=True)
        try:
            download()
            require(digest(binary) == CLOUDFLARED.checksums[arch], "Checksum biner tidak cocok.")
            return
        except (OSError, ValueError, http.client.HTTPException, subprocess.SubprocessError) as error:
            errors.append(f"{label}: {error}")
            print(f"Jalur {label} gagal.", flush=True)
    raise ValueError("Semua jalur pemasangan konektor utama gagal. " + " | ".join(errors))


def connector(directory, provider):
    installed = shutil.which(provider.name)
    if installed:
        return Path(installed).resolve()
    arch = ARCHITECTURES.get(platform.machine())
    require(platform.system() == "Linux" and arch in provider.checksums,
            f"Binary konektor {provider.label} perlu tersedia di PATH untuk arsitektur ini.")
    checksum = provider.checksums[arch]
    destination = directory / provider.name
    if destination.is_file() and digest(destination) == checksum:
        destination.chmod(0o700)
        return destination

    print(f"Mengunduh konektor {provider.label}…", flush=True)
    with tempfile.TemporaryDirectory(dir=directory) as temporary:
        binary = Path(temporary) / provider.name
        if provider is CLOUDFLARED:
            download_cloudflared(arch, binary)
        else:
            archive = Path(temporary) / "release.tar.gz"
            asset = f"{provider.name}-linux-{arch}.tar.gz"
            download_release_file(release_url(provider, asset), archive)
            require(digest(archive) == provider.archive_checksums[arch], "Checksum arsip konektor tidak cocok.")
            with tarfile.open(archive, "r:gz") as package, binary.open("wb") as destination_stream:
                member = package.getmember(provider.name)
                require(member.isfile(), "Arsip konektor tidak berisi binary yang diharapkan.")
                with package.extractfile(member) as executable:
                    shutil.copyfileobj(executable, destination_stream)
            require(digest(binary) == checksum, "Checksum binary konektor tidak cocok.")
        binary.chmod(0o700)
        binary.replace(destination)
    return destination


def read_record(path):
    try:
        record = json.loads(path.read_text())
        if (isinstance(record, dict)
                and isinstance(record.get("binary"), str)
                and Path(record["binary"]).is_absolute()
                and isinstance(record.get("origin"), str)
                and ORIGIN_URL.fullmatch(record["origin"])):
            return record
    except (OSError, ValueError):
        pass
    return None


def details(home):
    record = read_record(home / "online.json")
    if record and isinstance(record.get("url"), str):
        for provider in CONNECTORS:
            if (record.get("provider", provider.name) == provider.name
                    and re.fullmatch(r"https://" + provider.hostname + r"/mcp", record["url"])):
                return {**record, "provider": provider.name}
    return None


def last_endpoint(home):
    try:
        url = (home / LAST_ENDPOINT).read_text().strip()
    except FileNotFoundError:
        return None
    if any(re.fullmatch(r"https://" + provider.hostname + r"/mcp", url) for provider in CONNECTORS):
        return url
    return None


def process_args(directory, record):
    if record.get("provider") == TUNNEL_TO.name:
        return ("expose", record["origin"], "--host-header", ORIGIN_HOST)
    return (str(directory / "empty.yml"), "--url", record["origin"], ORIGIN_HOST)


def stop(operator, home):
    directory = home / "tunnel"
    pid_file = directory / "connector.pid"
    pending = directory / "connector.json"
    active = details(home)
    if active:
        operator.replace_private(home / LAST_ENDPOINT, active["url"] + "\n")
    for record in (read_record(pending), active):
        if record and operator.managed_pid(pid_file, record["binary"], process_args(directory, record)):
            operator.terminate_pid(pid_file, record["binary"], process_args(directory, record))
            break
    else:
        # Older releases could leave a PID during startup without a connector record.
        for binary in (shutil.which(CLOUDFLARED.name), directory / CLOUDFLARED.name):
            args = (str(directory / "empty.yml"), ORIGIN_HOST)
            if binary and operator.managed_pid(pid_file, binary, args):
                operator.terminate_pid(pid_file, binary, args)
                break
    (home / "online.json").unlink(missing_ok=True)
    (home / "oauth-origin").unlink(missing_ok=True)
    pending.unlink(missing_ok=True)
    pid_file.unlink(missing_ok=True)


def output_excerpt(path, limit=65536):
    try:
        with path.open("rb") as stream:
            return stream.read(limit).decode("utf-8", errors="replace")
    except FileNotFoundError:
        return ""


def tunnel_to_region():
    """Use the west relay if the default relay presents an invalid certificate."""
    try:
        with urllib.request.urlopen(TUNNEL_TO_DEFAULT_RELAY, timeout=3):
            return ()
    except urllib.error.HTTPError as error:
        error.close()
        return ()
    except urllib.error.URLError as error:
        if not isinstance(error.reason, ssl.SSLCertVerificationError):
            return ()

    try:
        with urllib.request.urlopen(TUNNEL_TO_WEST_RELAY, timeout=3):
            pass
    except urllib.error.HTTPError as error:
        with error:
            if error.code != 426:  # This endpoint expects a WebSocket upgrade.
                raise ValueError("Relay cadangan belum siap menerima koneksi.") from error
    except OSError as error:
        raise ValueError("Sertifikat relay default tidak valid dan relay cadangan tidak lolos pemeriksaan.") from error

    print("Sertifikat relay default tidak valid. Memilih region cadangan yang lolos TLS.", flush=True)
    return ("--region", "us-west")


def direct_edge_error(output, message, protocol):
    if protocol is None and QUIC_DIAL_FAILURE.search(output) and not HTTP2_ATTEMPT.search(output):
        return CloudQuicUnavailable(message)
    return CloudDirectUnavailable(message)


def start_connector(operator, home, config, directory, origin, provider, *, previous_url,
                    protocol=None, proxy=None):
    binary = connector(directory, provider)
    log = directory / f"connector-{provider.label}.log"
    startup = directory / f"connector-{provider.label}-startup.log"
    log.unlink(missing_ok=True)
    pid_file = directory / "connector.pid"
    pending = directory / "connector.json"
    record = {"provider": provider.name, "binary": str(binary), "origin": origin}
    target = r"https://" + provider.hostname
    if provider is CLOUDFLARED:
        config_file = directory / "empty.yml"
        operator.replace_private(config_file, "{}\n")
        command = [str(binary), "tunnel", "--config", str(config_file), "--no-autoupdate",
                   "--metrics", "127.0.0.1:0", "--http-host-header", ORIGIN_HOST,
                   "--url", origin, "--logfile", str(log)]
        if protocol is not None:
            command.extend(("--protocol", protocol))
        announcement = re.compile(r"\|[ \t]+(" + target + r")[ \t]+\|")
    else:
        # Check TLS before allocating an anonymous lease against an unusable relay.
        command = [str(binary), "expose", origin, "--host-header", ORIGIN_HOST, *tunnel_to_region()]
        log = startup
        announcement = re.compile(r"^[ \t]*(" + target + r")[ \t\r]*$", re.MULTILINE)

    # Retain outbound proxy settings while keeping account and origin settings private.
    env = service_environment()
    for key in ("no_proxy", "NO_PROXY"):
        env[key] = ",".join(value for value in (env.get(key), "127.0.0.1", "localhost") if value)
    env.update(HOME=str(directory), XDG_CONFIG_HOME=str(directory), NO_COLOR="1", TERM="dumb")
    if provider is TUNNEL_TO:
        if token := tunnel_account_token(directory):
            env["TUNNELTO_TOKEN"] = token

    operator.replace_private(pending, json.dumps(record) + "\n")
    proc = None
    verified = False
    announced_origin = None
    try:
        with startup.open("wb") as output:
            bridge = run_bridge(proxy, env, output) if proxy else nullcontext(([], ()))
            with bridge as (flags, lifetime):
                proc = subprocess.Popen(command + flags, stdin=subprocess.DEVNULL, stdout=output, stderr=output,
                                        start_new_session=True, cwd=directory, env=env, pass_fds=lifetime)
        operator.replace_private(pid_file, f"{proc.pid}\n")
        deadline = time.monotonic() + 75
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                error = output_excerpt(startup)
                if startup != log:
                    error += output_excerpt(log)
                if provider is TUNNEL_TO:
                    detail = error.casefold()
                    if "anonymous accounts are limited to one active tunnel" in detail:
                        raise TunnelAccountRequired("Kuota tunnel anonim Tunnel.to sedang terpakai.")
                    if "x509: certificate" in detail or "certificate has expired" in detail:
                        raise ValueError(f"Sertifikat relay gagal diverifikasi. Rincian di {startup}.")
                if provider is CLOUDFLARED and proxy is None:
                    if NETWORK.search(error) and "failed to request quick tunnel" in error.casefold():
                        raise CloudDirectUnavailable(f"API Quick Tunnel tidak dapat dijangkau (TCP 443). Rincian di {startup}.")
                    edge_failed = QUIC_DIAL_FAILURE.search(error) or (
                        NETWORK.search(error) and EDGE_DIAL_FAILURE.search(error))
                    if "Registered tunnel connection" not in error and edge_failed:
                        raise direct_edge_error(error, f"Tidak dapat terhubung ke edge. Rincian di {startup}.", protocol)
                if NETWORK.search(error):
                    raise ValueError(f"Jaringan tunnel tidak dapat dijangkau. Rincian di {startup}.")
                raise ValueError(f"Konektor berhenti dengan kode {proc.returncode}. Rincian di {startup}.")
            output = output_excerpt(log)
            match = announcement.search(output)
            registered = provider is not CLOUDFLARED or "Registered tunnel connection" in output
            if match and registered:
                url = match[1] + "/mcp"
                require(url != previous_url, "Penyedia mengembalikan endpoint publik lama.")
                if announced_origin != match[1]:
                    announced_origin = match[1]
                    operator.replace_private(home / "oauth-origin", announced_origin + "\n")
                if operator.probe(home, config, url, public=True) and proc.poll() is None:
                    operator.replace_private(home / LAST_ENDPOINT, url + "\n")
                    operator.replace_private(home / "online.json", json.dumps(
                        {**record, "url": url}, indent=2) + "\n")
                    verified = True
                    return url
            time.sleep(1)
        message = f"Endpoint publik belum lolos verifikasi. Rincian di {log}."
        if provider is CLOUDFLARED and proxy is None:
            output = output_excerpt(log)
            if "Registered tunnel connection" not in output:
                raise direct_edge_error(output, message, protocol)
        raise ValueError(message)
    finally:
        if not verified:
            if proc is not None and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=6)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
            (home / "oauth-origin").unlink(missing_ok=True)
            pid_file.unlink(missing_ok=True)
            pending.unlink(missing_ok=True)


def make_online(operator, home, config, *, rotate=False, request_tunnel_account=None):
    require(config.get("online_oauth") and (home / "oauth-password.json").is_file(),
            "Siapkan otorisasi password sebelum Make Online.")
    operator.start(home, config)
    origin = operator.endpoint(config).removesuffix("/mcp")
    directory = home / "tunnel"
    directory.mkdir(mode=0o700, exist_ok=True)
    record = details(home)
    if not rotate and record and record["origin"] == origin and operator.managed_pid(
            directory / "connector.pid", record["binary"], process_args(directory, record)):
        if operator.probe(home, config, record["url"], public=True):
            return record["url"]
        print("Endpoint yang sebelumnya aktif gagal diverifikasi. Meminta endpoint baru.", flush=True)

    stop(operator, home)
    previous_url = last_endpoint(home)
    errors = []

    def launch(provider, **options):
        return start_connector(operator, home, config, directory, origin, provider,
                               previous_url=previous_url, **options)

    def launch_primary():
        try:
            try:
                return launch(CLOUDFLARED)
            except CloudQuicUnavailable:
                print("QUIC tidak dapat terhubung. Mencoba HTTP/2 langsung…", flush=True)
                return launch(CLOUDFLARED, protocol="http2")
        except CloudDirectUnavailable:
            proxy = configured_proxy()
            if not proxy:
                raise
            print("Mencoba konektor utama melalui proxy sistem…", flush=True)
            return launch(CLOUDFLARED, proxy=proxy)

    for provider in CONNECTORS:
        print(f"Membuka dan memverifikasi tunnel melalui konektor {provider.label}…", flush=True)
        try:
            try:
                return launch_primary() if provider is CLOUDFLARED else launch(provider)
            except TunnelAccountRequired:
                if (request_tunnel_account is None or tunnel_account_token(directory) is not None
                        or not request_tunnel_account(directory)):
                    raise
                return launch(provider)
        except Exception as error:
            errors.append(f"Konektor {provider.label}: {error}")
            if provider is CLOUDFLARED:
                print(f"Konektor utama gagal ({error}). Beralih ke konektor cadangan.", flush=True)
    action = "Pembuatan endpoint publik baru" if rotate else "Make Online"
    raise ValueError(f"{action} gagal. Gateway lokal tetap tersedia. " + " | ".join(errors))
