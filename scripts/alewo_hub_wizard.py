"""Keyboard-driven installation and management of Alewo-Hub."""

import argparse
import base64
import contextlib
import errno
import fcntl
import getpass
import hashlib
import io
import json
import os
import secrets
import selectors
import shutil
import socket
import subprocess
import sys
import time
import tomllib
from pathlib import Path

import alewo_hub_install
import alewo_hub_tunnel

from alewo_hub_discovery import LaunchRequired, ServerChoice
from alewo_hub_package import purge_unregistered, require


CLIENT_NAMES = {"claude": "Claude Code", "codex": "Codex"}


def choose(title, options, default):
    print(f"\n{title}")
    for number, label in options.items():
        print(f"  {number}. {label}")
    while True:
        answer = input(f"Pilihan [{default}]: ").strip() or default
        if answer in options:
            return answer
        print("Pilih salah satu angka yang tampil.")


def approve(prompt):
    return input(f"{prompt} [y/N]: ").strip().casefold() in ("y", "ya")


@contextlib.contextmanager
def operator_lock(home):
    home.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (home / "operator.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def available_gateway(operator, *, build=True):
    candidates = [operator.ROOT / "alewo-hub", operator.ROOT / "target/release/alewo-hub",
                  operator.ROOT / "target/debug/alewo-hub"]
    installed = shutil.which("alewo-hub")
    if build and installed:
        candidates.append(Path(installed))
    for candidate in candidates:
        if not (os.access(candidate, os.X_OK) and os.access(candidate.with_name("alewo-hub-worker"), os.X_OK)):
            continue
        help_result = subprocess.run([candidate, "http", "--help"], capture_output=True, timeout=10)
        if help_result.returncode == 0 and b"restart-safe browser authorization" in help_result.stdout:
            return candidate.resolve()
    if not build:
        return None

    cargo = shutil.which("cargo") or Path.home() / ".cargo/bin/cargo"
    require(os.access(cargo, os.X_OK), "Rust/Cargo perlu tersedia untuk build pertama dari source.")
    require((operator.ROOT / "Cargo.toml").is_file(), "Buka installer dari folder project Alewo-Hub.")
    print("Menyiapkan gateway dan worker. Build pertama bisa berlangsung beberapa menit.")
    subprocess.run([str(cargo), "build", "--locked", "--release", "-p", "alewo-hub", "-p",
                    "alewo-sandbox-worker"], cwd=operator.ROOT, env=build_environment(os.environ), check=True)
    return operator.choose_gateway(None)


def build_environment(environment):
    """Keep the folders of the person who builds out of the binary. Rust records them for its error messages."""
    encoded = environment.get("CARGO_ENCODED_RUSTFLAGS")
    flags = encoded.split("\x1f") if encoded else environment.get("RUSTFLAGS", "").split()
    flags.append(f"--remap-path-prefix={Path.home()}=/build")
    return {**environment, "CARGO_ENCODED_RUSTFLAGS": "\x1f".join(flags)}


def private_config(path):
    if path.exists():
        entry = path.stat()
        require(entry.st_uid == os.getuid() and path.is_file(), "Konfigurasi klien harus dimiliki akun ini.")
        if entry.st_mode & 0o077:
            path.chmod(0o600)


def pick_server(entries, matches):
    number = 1
    while True:
        name = "alewo-hub" if number == 1 else f"alewo-hub-{number}"
        if name not in entries:
            return name, False
        if matches(entries[name]):
            return name, True
        number += 1


# A cold Codex start can take more than a minute on a busy or slower machine.
CODEX_START_SECS = 180
CODEX_REPLY_SECS = 30


def codex_write(binary, config_path, definition):
    # Native Codex edit keeps comments, unrelated servers and the rest of config.toml.
    with subprocess.Popen([binary, "app-server", "--listen", "stdio://"],
                          cwd=Path.home(), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as process:
        buffer = b""
        with selectors.DefaultSelector() as selector:
            selector.register(process.stdout, selectors.EVENT_READ)

            def send(message):
                process.stdin.write(json.dumps(message).encode() + b"\n")
                process.stdin.flush()

            def call(identifier, method, params, limit=CODEX_REPLY_SECS):
                nonlocal buffer
                send({"id": identifier, "method": method, "params": params})
                until = time.monotonic() + limit
                while time.monotonic() < until:
                    while b"\n" in buffer:
                        line, buffer = buffer.split(b"\n", 1)
                        message = json.loads(line)
                        if message.get("id") == identifier:
                            require("result" in message, "Codex tidak menerima perubahan konfigurasi. Buka ulang wizard setelah memeriksa versi atau perubahan config.")
                            return message["result"]
                    if not selector.select(max(0, until - time.monotonic())):
                        break
                    chunk = os.read(process.stdout.fileno(), 65536)
                    if not chunk:
                        raise ValueError(f"Codex berhenti pada tahap {method}. Jalankan `codex --version` untuk memeriksanya.")
                    buffer += chunk
                raise ValueError(f"Codex tidak merespons tahap {method} dalam {limit} detik.")

            try:
                print("Menunggu Codex siap. Ini bisa memakan waktu lebih dari satu menit…", flush=True)
                call(1, "initialize", {"clientInfo": {"name": "alewo_hub_installer", "version": "1"}},
                     CODEX_START_SECS)
                send({"method": "initialized", "params": {}})
                layers = call(2, "config/read", {"includeLayers": True}).get("layers") or []
                user_layer = next((layer for layer in layers
                                   if layer.get("name", {}).get("type") == "user"
                                   and Path(layer["name"]["file"]).resolve() == config_path), {})
                entries = user_layer.get("config", {}).get("mcp_servers") or {}

                def matches(entry):
                    return (entry.get("url") == definition["url"]
                            and entry.get("http_headers") == definition["http_headers"]
                            and entry.get("enabled", True) and not entry.get("bearer_token_env_var"))

                name, already_connected = pick_server(entries, matches)
                if already_connected:
                    return name
                response = call(3, "config/batchWrite", {
                    "filePath": str(config_path),
                    "edits": [{"keyPath": f"mcp_servers.{name}", "mergeStrategy": "replace",
                               "value": definition}],
                    **({"expectedVersion": user_layer["version"]} if "version" in user_layer else {}),
                })
                require(response.get("status") == "ok" and not response.get("overriddenMetadata"),
                        "Codex menolak konfigurasi karena pengaturan yang sedang berlaku.")
                return name
            finally:
                if process.poll() is None:
                    process.terminate()


def configure_client(client, url, token):
    binary = shutil.which(client)
    require(binary, f"{CLIENT_NAMES[client]} perlu terpasang di perangkat ini.")
    authorization = f"Bearer {token}"
    if client == "claude":
        config = Path(os.environ.get("CLAUDE_CONFIG_DIR") or Path.home()).expanduser() / ".claude.json"
        private_config(config)
        entries = (json.loads(config.read_text()).get("mcpServers") or {}) if config.exists() else {}
        definition = {"type": "http", "url": url, "headers": {"Authorization": authorization}}

        def matches(entry):
            return (entry.get("type") == "http" and entry.get("url") == url
                    and entry.get("headers") == definition["headers"])

        name, already_connected = pick_server(entries, matches)
        if not already_connected:
            result = subprocess.run([binary, "mcp", "add-json", "--scope", "user", name, json.dumps(definition)],
                                    cwd=Path.home(), capture_output=True, timeout=20)
            require(result.returncode == 0, "Claude Code tidak menyimpan koneksi. Periksa konfigurasi MCP pengguna.")
    else:
        directory = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex").expanduser().resolve()
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        config = directory / "config.toml"
        private_config(config)
        name = codex_write(binary, config, {"url": url, "http_headers": {"Authorization": authorization}})
    private_config(config)
    return name


def client_connected(client, url, token):
    """Whether the client's own configuration already holds this gateway and token."""
    authorization = f"Bearer {token}"
    try:
        if client == "claude":
            config = Path(os.environ.get("CLAUDE_CONFIG_DIR") or Path.home()).expanduser() / ".claude.json"
            entries = json.loads(config.read_text()).get("mcpServers") or {}
            return any(entry.get("url") == url and (entry.get("headers") or {}).get("Authorization") == authorization
                       for entry in entries.values())
        config = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex").expanduser() / "config.toml"
        entries = tomllib.loads(config.read_text()).get("mcp_servers") or {}
        return any(entry.get("url") == url and entry.get("enabled", True)
                   and (entry.get("http_headers") or {}).get("Authorization") == authorization
                   for entry in entries.values())
    except (FileNotFoundError, ValueError):
        return False


def connect_clients(operator, home, url, token):
    options = {"1": "Claude Code", "2": "Codex", "3": "Claude Code dan Codex", "0": "Lewati"}
    selection = choose("Sambungkan klien pada perangkat ini", options, "0")
    clients = {"1": ("claude",), "2": ("codex",), "3": ("claude", "codex"), "0": ()}[selection]
    if not clients:
        return
    for client in clients:
        try:
            name = configure_client(client, url, token)
            print(f"{CLIENT_NAMES[client]} dikonfigurasi sebagai {name}. Buka sesi klien baru untuk memakainya.")
            operator.install_skills(home, [client])
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            print(f"{CLIENT_NAMES[client]}: {error}")


def local_port(default_port):
    with socket.socket() as probe:
        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            probe.bind(("127.0.0.1", default_port))
        except OSError as error:
            if error.errno != errno.EADDRINUSE:
                raise
            probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def logo():
    color = sys.stdout.isatty() and "NO_COLOR" not in os.environ and os.environ.get("TERM") != "dumb"
    accent, reset = ("\033[1;36m", "\033[0m") if color else ("", "")
    if sys.stdout.encoding and "utf" in sys.stdout.encoding.lower():
        mark = ("  ╱╲", " ╱▰▰╲", "╱╱  ╲╲")
    else:
        mark = ("  /\\", " /==\\", "//  \\\\")
    print(f"\n{accent}{mark[0]}\n{mark[1]}   Alewo-Hub{reset}\n{accent}{mark[2]}{reset}   Installer\n")


def apply_installation(operator, home):
    previous = alewo_hub_install.read_settings(home)
    if previous:
        operator.localize_config(home, previous)
    print("Memeriksa gateway dan worker lokal…", flush=True)
    preferred = available_gateway(operator, build=False)
    port = previous["port"] if previous else local_port(operator.DEFAULT_PORT)
    config = alewo_hub_install.install_or_repair(
        operator, home, lambda: preferred or available_gateway(operator), port, preferred=preferred)
    operator.print_config(home, config, show_commands=False)
    print("Gateway lokal siap.")
    return config


def plugin_menu(operator, home, gateway):
    selection = choose("Plugin MCP", {"1": "Pasang arsip ZIP", "2": "Daftar plugin",
                       "3": "Aktifkan", "4": "Nonaktifkan", "5": "Uninstall", "0": "Kembali"}, "1")
    if selection == "0":
        return
    if selection == "1":
        location = input("Path file ZIP: ").strip()
        require(location, "Pilih file ZIP terlebih dahulu.")
        source = Path(location).expanduser()
        args = argparse.Namespace(archive=source, archive_stdin=False, inspect=True, yes=False,
                                  expect_sha256=None, id=None, go_entry=None, idle_secs=None)
        while True:
            preview = io.StringIO()
            try:
                with operator_lock(home), contextlib.redirect_stdout(preview):
                    purge_unregistered(home)
                    operator.archive_input(args, home, gateway)
                break
            except ServerChoice as choice:
                options = {str(index): name for index, name in enumerate(choice.names, 1)}
                options["0"] = "Kembali"
                selected = choose("Pilih server dari konfigurasi MCP", options, "0")
                if selected == "0":
                    return
                args.server = options[selected]
            except LaunchRequired:
                print("Alewo-Hub belum menemukan cara menjalankan server dari ZIP ini.")
                args.launch = input("Perintah stdio dari dokumentasi plugin (Enter untuk kembali): ").strip()
                if not args.launch:
                    return
        plan = json.loads(preview.getvalue())
        print(f"Paket {plan['id']} versi {plan['version']}")
        print(f"SHA-256 {plan['archive_sha256']}")
        if plan["provision_go"]:
            print("Siapkan toolchain Go resmi di folder sementara.")
        for step in plan["prepare"]:
            print(f"Siapkan dependensi {step}")
        if plan["build"]:
            print(f"Build {plan['build']}")
        print(f"Launcher {plan['launch']}")
        print("Format Alewo Native" if plan["native"] else "Format MCP konvensional")
        if plan["desktop"]:
            print("Plugin ini dapat mengendalikan tampilan desktop.")
        if plan["secrets"]:
            print("Kredensial yang diperlukan " + ", ".join(plan["secrets"]))
        if not approve("Pasang dan aktifkan plugin ini?"):
            print("Instalasi dibatalkan.")
            return
        args.inspect, args.yes, args.expect_sha256 = False, True, plan["archive_sha256"]
        with operator_lock(home):
            purge_unregistered(home)
            operator.archive_input(args, home, gateway)
        return

    action = {"2": "list", "3": "enable", "4": "disable", "5": "uninstall"}[selection]
    command = [str(gateway), "--config", str(home / "alewo.toml"), "plugin", action]
    if action != "list":
        name = input("ID plugin: ").strip()
        require(name, "Masukkan ID plugin.")
        if action == "uninstall" and not approve(f"Uninstall plugin {name}?"):
            return
        command.append(name)
    with operator_lock(home):
        purge_unregistered(home)
        subprocess.run(command, check=True, timeout=10)
        if action == "uninstall":
            purge_unregistered(home)


def print_remote_connection(url):
    print(f"Online MCP     {url}")
    print("Tambahkan URL HTTPS ini sebagai konektor pada perangkat klien.")
    print("Pilih Authorize dan masukkan password Alewo-Hub di browser.")



def prepare_online_password(operator, home):
    path = home / "oauth-password.json"
    if path.is_file():
        return
    print("Buat password untuk membuka Alewo-Hub dari perangkat lain.")
    while True:
        password = getpass.getpass("Password online: ")
        if len(password) < 12 or len(password.encode()) > 256:
            print("Gunakan minimal 12 karakter dan maksimal 256 byte.")
            continue
        if password != getpass.getpass("Ulangi password online: "):
            print("Kedua password harus sama.")
            continue
        salt = secrets.token_bytes(16)
        fingerprint = hashlib.scrypt(password.encode(), salt=salt, n=2**15, r=8, p=3,
                                     maxmem=64 * 1024 * 1024, dklen=32)
        record = {"salt": base64.urlsafe_b64encode(salt).decode().rstrip("="),
                  "hash": base64.urlsafe_b64encode(fingerprint).decode().rstrip("=")}
        operator.replace_private(path, json.dumps(record) + "\n")
        return


def prepare_tunnel_account(operator, directory):
    print("Tunnel.to menolak alokasi anonim. Token akun gratis bisa dipasang sekali untuk fallback otomatis.")
    if not approve("Hubungkan akun Tunnel.to?"):
        return False
    print("Masuk ke https://tunnel.to, buka Tokens, lalu buat token CLI.")
    while True:
        token = getpass.getpass("Token akun Tunnel.to (Enter untuk batal): ").strip()
        if not token:
            return False
        if alewo_hub_tunnel.ACCOUNT_TOKEN_FORMAT.fullmatch(token):
            operator.replace_private(directory / alewo_hub_tunnel.ACCOUNT_TOKEN, token + "\n")
            return True
        print("Masukkan token CLI Tunnel.to yang valid.")


def run(operator, home):
    require(os.isatty(0), "Buka installer dalam terminal interaktif, atau gunakan --help untuk automasi.")
    errors = (OSError, ValueError, KeyError, subprocess.SubprocessError)
    logo()
    try:
        with operator_lock(home):
            existed = alewo_hub_install.installed(home)
            if not existed:
                apply_installation(operator, home)
        if existed:
            print("Instalasi Alewo-Hub terdeteksi.")
            config = alewo_hub_install.read_settings(home)
            if config:
                operator.print_config(home, config, show_commands=False)

        options = ({"1": "Reinstall/Repair", "2": "Make Online", "3": "Close"}
                   if existed else {"1": "Make Online", "2": "Close"})
        while True:
            selection = choose("Alewo-Hub", options, str(len(options)))
            label = options[selection]
            if label == "Close":
                return 0
            try:
                repair = label == "Reinstall/Repair"
                with operator_lock(home):
                    if repair:
                        # The wizard creates this password only after Make Online is chosen.
                        online_requested = ((home / "oauth-password.json").is_file()
                                            or alewo_hub_tunnel.details(home) is not None)
                        config = apply_installation(operator, home)
                        if not online_requested:
                            continue
                        print("Meminta endpoint publik baru…", flush=True)
                    else:
                        config = operator.state(home)
                    require(config.get("session_recovery"), "Pilih Reinstall/Repair untuk memperbarui pemulihan sesi online.")
                    prepare_online_password(operator, home)
                    url = alewo_hub_tunnel.make_online(
                        operator, home, config, rotate=repair,
                        request_tunnel_account=lambda directory: prepare_tunnel_account(operator, directory))
                print_remote_connection(url)
            except errors as error:
                print(f"Alewo-Hub: {error}")
    except (EOFError, KeyboardInterrupt):
        print()
        return 0


def manage(operator, home):
    require(os.isatty(0), "Buka pengelola dari terminal interaktif.")
    config = operator.state(home)
    try:
        while True:
            selection = choose("Alewo-Hub", {"1": "Plugin MCP", "2": "Sambungkan klien", "3": "Close"}, "3")
            if selection == "3":
                return 0
            try:
                if selection == "1":
                    plugin_menu(operator, home, Path(config["binary"]))
                else:
                    require(operator.ready(home, config), "Gateway lokal sedang tidak berjalan.")
                    connect_clients(operator, home, operator.endpoint(config), (home / "client.token").read_text().strip())
            except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
                print(f"Alewo-Hub: {error}")
    except (EOFError, KeyboardInterrupt):
        print()
        return 0
