"""Short remarks about installed plugins, shown next to matching search results.

A plugin's own descriptions come first. A remark is for what they leave out, and
it is sent only with the tool it concerns, to local and remote clients alike.
"""
import json
from pathlib import Path
import re
import tomllib

from alewo_hub_package import require

MAX_CHARS = 240
# Remarks reach remote clients, so nothing private belongs in them.
PRIVATE = re.compile(
    r"/(?:home|Users|root)/|[A-Za-z]:\\|\b(?:ghp_|gho_|github_pat_|sk-|AKIA|xox[bp]-|eyJ)[A-Za-z0-9_-]{6,}"
    r"|(?i:\b(?:password|passwd|secret|token|api[_-]?key)\b\s*[:=]\s*\S+)|://[^/\s:@]+:[^/\s@]+@|-----BEGIN")


def location(home, ident):
    require(re.fullmatch(r"[A-Za-z0-9_-]{1,64}", ident), "invalid plugin ID")
    return home / "plugins/notes" / f"{ident}.json"


def load(home, ident):
    try:
        document = json.loads(location(home, ident).read_text())
    except FileNotFoundError:
        return {"tools": {}}
    require(isinstance(document, dict) and isinstance(document.setdefault("tools", {}), dict),
            f"notes of {ident} are damaged; remove {location(home, ident)}")
    return document


def installed(home, ident):
    """Return the version, description and tools of an installed plugin. Tools are None for a remote one."""
    path = home / "plugins/installed" / f"{ident}.toml"
    require(location(home, ident) and path.is_file(), f"{ident} is not installed")
    document = tomllib.loads(path.read_text())
    server = document["servers"][ident]
    cache, tools = server.get("catalog_cache"), None
    if cache and Path(cache).is_file():
        tools = {}
        for entry in json.loads(Path(cache).read_text())["servers"][0]["categories"].values():
            prefix = "" if entry["name"] == "general" else entry["name"] + "."
            tools.update({prefix + tool["name"]: tool for tool in entry["tools"]})
    return document.get("plugin", {}).get("version", ""), server.get("description", ""), tools


def write(operator, home, ident, document):
    path = location(home, ident)
    if not document.get("about") and not document["tools"]:
        path.unlink(missing_ok=True)
        return
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    operator.replace_private(path, json.dumps(document, indent=2, ensure_ascii=False) + "\n")


def change(operator, home, ident, target, text):
    """Set or, with empty text, remove the remark for one tool or for the plugin itself."""
    version, _, tools = installed(home, ident)
    require(target == "about" or tools is None or target in tools, f"{ident} has no tool named {target}")
    text = " ".join(text.split())
    require(len(text) <= MAX_CHARS and text.isprintable(), f"use at most {MAX_CHARS} printable characters")
    require(not PRIVATE.search(text), "a note must not contain credentials or paths of this device")
    document = load(home, ident)
    if target == "about":
        document["about"] = text
        if not text:
            del document["about"]
    elif text:
        document["tools"][target] = text
    else:
        document["tools"].pop(target, None)
    write(operator, home, ident, {**document, "version": version})


def after_update(operator, home, ident):
    """Drop remarks about tools that no longer exist. The rest stay, marked for review by their version."""
    document = load(home, ident)
    _, _, tools = installed(home, ident)
    if tools is not None:
        document["tools"] = {name: text for name, text in document["tools"].items() if name in tools}
    if location(home, ident).is_file():
        write(operator, home, ident, document)


def review(home, ident):
    """What search can already tell about a plugin, and what is missing."""
    version, description, tools = installed(home, ident)
    document = load(home, ident)
    missing = []
    for name, tool in (tools or {}).items():
        if len((tool.get("description") or "").strip()) < 10 and name not in document["tools"]:
            missing.append(f"{name}: no description")
    if not document.get("about") and not description:
        missing.insert(0, "about: the plugin does not say what it is for")
    outdated = bool(document["tools"] or document.get("about")) and document.get("version") != version
    return {"plugin": ident, "version": version, "about": document.get("about") or description,
            "tools": len(tools) if tools is not None else "remote", "notes": document["tools"],
            "missing": missing, "complete": not missing and not outdated,
            **({"outdated": f"written for version {document.get('version')}; check them and save them again"}
               if outdated else {})}
