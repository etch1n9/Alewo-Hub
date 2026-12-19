"""Provide a Go toolchain for plugins that are built from Go source."""

import hashlib
import json
from pathlib import PurePosixPath
import platform
import re
import shutil
import tarfile
import urllib.request


def download_verified(url, sha256, content):
    with urllib.request.urlopen(url, timeout=25) as response, content.open("xb") as stream:
        remaining = 256 * 1024 * 1024
        while block := response.read(1024 * 1024):
            remaining -= len(block)
            if remaining < 0:
                raise ValueError("Go download exceeds 256 MiB")
            stream.write(block)
    with content.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != sha256:
            raise ValueError("Go release checksum does not match")


def provision_go(go_mod, directory):
    """Fetch a compatible official Go release without a system installation."""
    version = re.search(r"(?m)^go\s+(1\.\d+(?:\.\d+)?)\s*$", go_mod.read_text())
    minimum = tuple(map(int, version[1].split("."))) if version else (1, 0)
    arch = {"x86_64": "amd64", "aarch64": "arm64"}.get(platform.machine())
    if platform.system() != "Linux" or arch is None:
        raise ValueError("automatic Go setup supports Linux amd64 and arm64; a local Go installation is required")
    with urllib.request.urlopen("https://go.dev/dl/?mode=json", timeout=12) as response:
        releases = json.loads(response.read(1024 * 1024))
    matching = []
    for release in releases:
        tag = release.get("version", "")
        if not release.get("stable") or not re.fullmatch(r"go1\.\d+(?:\.\d+)?", tag):
            continue
        selected = tuple(map(int, tag[2:].split(".")))
        if selected < minimum:
            continue
        filename = f"{tag}.linux-{arch}.tar.gz"
        checksum = next((row.get("sha256") for row in release.get("files", ())
                         if row.get("filename") == filename), None)
        if checksum and re.fullmatch(r"[0-9a-f]{64}", checksum):
            matching.append((selected, filename, checksum))
    if not matching:
        raise ValueError("no compatible stable Go release was available")
    _, filename, checksum = max(matching)
    archive_path = directory / "go.tar.gz"
    download_verified("https://go.dev/dl/" + filename, checksum, archive_path)
    expanded = 0
    with tarfile.open(archive_path, "r:gz") as archive:
        for member in archive:
            name = PurePosixPath(member.name)
            if (name.is_absolute() or not name.parts or name.parts[0] != "go"
                    or ".." in name.parts or not (member.isdir() or member.isfile())):
                raise ValueError("unexpected entry in official Go archive")
            path = directory.joinpath(*name.parts)
            if member.isdir():
                path.mkdir(parents=True, exist_ok=True)
            else:
                expanded += member.size
                if expanded > 512 * 1024 * 1024:
                    raise ValueError("expanded Go distribution exceeds 512 MiB")
                path.parent.mkdir(parents=True, exist_ok=True)
                with archive.extractfile(member) as source, path.open("xb") as target:
                    shutil.copyfileobj(source, target)
                path.chmod(0o700 if member.mode & 0o111 else 0o600)
    return directory / "go/bin/go"
