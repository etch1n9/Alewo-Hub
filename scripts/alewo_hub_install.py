"""Install and repair the local gateway without changing the plugin registry."""

import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import tempfile
import tomllib

from alewo_hub_package import require

BINARIES = ("alewo-hub", "alewo-hub-worker")
RECEIPT = "installation.json"
DEFAULT_CONFIG = """[sandbox]
execution_mode = "child_process"
max_concurrent = 4
# Time and calls for one script, including slow work such as loading web pages.
timeout_secs = 60
max_tool_calls = 200

# Reuse warm workers during activity and keep none while idle.
[sandbox.pool]
enabled = true
min_workers = 0
max_workers = 4
max_idle_secs = 30
"""

# Defaults written by earlier versions. Repair replaces them; an edited file is kept.
PREVIOUS_DEFAULTS = (
    '[sandbox]\nexecution_mode = "child_process"\n',
    DEFAULT_CONFIG.replace("""# Time and calls for one script, including slow work such as loading web pages.
timeout_secs = 60
max_tool_calls = 200
""", ""),
)


def installed(home):
    return any((home / item).exists() for item in (RECEIPT, "settings.json"))


def read_settings(home):
    for item in ("settings.json", RECEIPT):
        try:
            output = json.loads((home / item).read_text())
            if (type(output["port"]) is int and 1 <= output["port"] <= 65535
                    and Path(output["binary"]).is_absolute()):
                return output
        except (OSError, ValueError, KeyError, TypeError):
            continue
    return None


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def managed_releases(home):
    runtime = home / "runtime"
    if runtime.is_dir():
        for path in runtime.iterdir():
            if path.is_dir() and not path.is_symlink() and re.fullmatch(r"[a-f0-9]{64}", path.name):
                yield path


def runtime_issues(home, config):
    if not config or not config.get("managed"):
        return ["Runtime terkelola belum tersedia."]
    binary = Path(config["binary"])
    if binary.name != BINARIES[0] or binary.parent not in managed_releases(home):
        return ["Folder runtime terkelola hilang."]
    expected = config.get("checksums")
    if not isinstance(expected, dict):
        expected = {}
    issues = []
    fingerprints = []
    for name in BINARIES:
        item = binary.with_name(name)
        try:
            fingerprint = digest(item)
        except FileNotFoundError:
            issues.append(f"{name} hilang.")
        except OSError:
            issues.append(f"{name} tidak dapat dibaca.")
        else:
            fingerprints.append(fingerprint)
            if name in expected and fingerprint != expected[name]:
                issues.append(f"Checksum {name} tidak cocok.")
    if not issues and hashlib.sha256("".join(fingerprints).encode()).hexdigest() != binary.parent.name:
        return ["Checksum pasangan gateway dan worker tidak cocok."]
    return issues


def install_or_repair(operator, home, source, fallback_port, *, preferred=None):
    runtime = home / "runtime"
    if runtime.is_dir():
        for staging in runtime.glob(".stage-*"):
            if re.fullmatch(r"\.stage-[a-z0-9_]{8}", staging.name) and staging.is_dir() and not staging.is_symlink():
                shutil.rmtree(staging)
    previous = read_settings(home)
    faults = runtime_issues(home, previous)
    if previous and not previous.get("session_recovery"):
        faults.append("Runtime perlu diperbarui untuk pemulihan sesi online.")
    if previous and preferred is not None and not faults:
        runtime_binary = Path(previous["binary"])
        current = previous.get("checksums") or {}
        if any(digest(preferred.with_name(name)) != (
                current.get(name) or digest(runtime_binary.with_name(name))) for name in BINARIES):
            faults.append("Versi runtime dari paket installer perlu dipasang.")
    checked = not faults
    config = dict(previous or {"port": fallback_port})
    logs = faults[:] if previous else []
    rollback = {}

    def update(name, content):
        path = home / name
        try:
            previous_content = path.read_bytes()
        except FileNotFoundError:
            previous_content = None
        if previous_content != content.encode():
            rollback[path] = previous_content
            operator.replace_private(path, content)
            logs.append(f"{name} dipulihkan.")

    try:
        original_token = (home / "client.token").read_text().strip()
    except (OSError, UnicodeError):
        original_token = ""
    token_missing = not re.fullmatch(r"[A-Za-z0-9._-]{32,256}", original_token)
    try:
        settings = (home / "alewo.toml").read_text()
        tomllib.loads(settings)
        repair_config = settings in PREVIOUS_DEFAULTS
    except (OSError, ValueError):
        repair_config = True
    old_pid = None
    if previous:
        old_pid = operator.gateway_pid(home, previous)
    if old_pid and checked and (token_missing or repair_config or not operator.ready(home, previous)):
        operator.stop_gateway(home, previous)
        old_pid = None

    try:
        if not checked:
            # The source is selected only when one or both installed binaries need replacing.
            runtime = home / "runtime"
            runtime.mkdir(mode=0o700, exist_ok=True)
            with tempfile.TemporaryDirectory(dir=runtime, prefix=".stage-") as temporary:
                stage = Path(temporary) / "release"
                stage.mkdir(mode=0o700)
                fingerprints = []
                origin = source()
                for name in BINARIES:
                    original = origin.with_name(name)
                    destination = stage / name
                    shutil.copyfile(original, destination)
                    destination.chmod(0o700)
                    fingerprint = digest(destination)
                    require(fingerprint == digest(original), f"Binary {name} berubah saat disalin.")
                    fingerprints.append(fingerprint)
                subprocess.run([stage / BINARIES[0], "--version"], check=True, timeout=10, capture_output=True)
                stamp = hashlib.sha256("".join(fingerprints).encode()).hexdigest()
                target = runtime / stamp
                if old_pid:
                    operator.stop_gateway(home, previous)
                    old_pid = None
                if target.exists():
                    require(target in managed_releases(home), "Folder runtime bukan milik installer.")
                    damaged = Path(temporary) / "damaged"
                    target.rename(damaged)
                    try:
                        stage.rename(target)
                    except OSError:
                        damaged.rename(target)
                        raise
                else:
                    stage.rename(target)
                config.update(binary=str(target / BINARIES[0]), managed=True, online_oauth=True, session_recovery=True,
                              checksums=dict(zip(BINARIES, fingerprints)))
            logs.append("Gateway dan worker dipasang serta diverifikasi.")
        else:
            for name in BINARIES:
                binary = Path(config["binary"]).with_name(name)
                if not os.access(binary, os.X_OK):
                    binary.chmod(0o700)
                    logs.append(f"Izin eksekusi {name} dipulihkan.")

        if token_missing:
            update("client.token", secrets.token_urlsafe(32) + "\n")
            if previous:
                logs.append("Token lama hilang atau rusak. Sambungkan ulang klien dengan token baru.")
        if repair_config:
            path = home / "alewo.toml"
            if (path.exists() and path.read_text(errors="replace") not in PREVIOUS_DEFAULTS
                    and not (home / "alewo.toml.recovery").exists()):
                recovery = home / "alewo.toml.recovery"
                fd = os.open(recovery, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                with os.fdopen(fd, "wb") as stream:
                    stream.write(path.read_bytes())
                logs.append("Konfigurasi yang rusak disimpan di alewo.toml.recovery.")
            update("alewo.toml", DEFAULT_CONFIG)
        try:
            template = json.loads((home / "vscode-mcp.json").read_text())
            expected = operator.vscode_mcp(operator.endpoint(config))
            if template in ({"mcpServers": expected["servers"]},
                            {"mcpServers": {"univer" + "sal": expected["servers"]["alewo-hub"]}}):
                update("vscode-mcp.json", json.dumps(expected, indent=2) + "\n")
            else:
                require(isinstance(template.get("servers"), dict), "Format konfigurasi VS Code tidak valid.")
        except (OSError, ValueError, AttributeError):
            update("vscode-mcp.json", json.dumps(operator.vscode_mcp(operator.endpoint(config)), indent=2) + "\n")
        operator.start(home, config)
        require(operator.ready(home, config), "Gateway lokal tidak merespons setelah pemasangan.")
        document = json.dumps(config, indent=2) + "\n"
        update(RECEIPT, document)
        update("settings.json", document)
    except Exception:
        if not old_pid and config.get("binary"):
            pid = operator.gateway_pid(home, config)
            if pid:
                operator.stop_gateway(home, config)
        for path, saved in rollback.items():
            if saved is None:
                path.unlink(missing_ok=True)
            else:
                operator.replace_private(path, saved)
        if not old_pid and previous and Path(previous["binary"]).is_file() and not token_missing and not repair_config:
            operator.start(home, previous)
        raise

    for runtime in managed_releases(home):
        if runtime != Path(config["binary"]).parent:
            shutil.rmtree(runtime)
    for message in logs:
        print(message)
    if previous and not logs:
        print("Instalasi sehat. Gateway, worker, dan konfigurasi sudah lengkap.")
    return config
