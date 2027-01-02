"""Check that web/Cargo.lock holds every crate it shares with core/Cargo.lock at
the same version, so the browser build runs the engine code the native build
runs. Crates only the browser build needs (wasm-bindgen and its family) may
be added; a shared crate at another version fails.

usage: python3 web/check-lock.py
"""

import sys
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parent.parent


def versions(lock: Path) -> dict[str, set[str]]:
    out: dict[str, set[str]] = {}
    for p in tomllib.loads(lock.read_text())["package"]:
        out.setdefault(p["name"], set()).add(p["version"])
    return out


core = versions(root / "core/Cargo.lock")
web = versions(root / "web/Cargo.lock")
bad = [f"{name}: core {sorted(core[name])}, web {sorted(web[name])}" for name in sorted(core.keys() & web.keys()) if core[name] != web[name]]
missing = sorted(core.keys() - web.keys() - {"squint-core"})
for line in bad:
    print(f"version differs: {line}", file=sys.stderr)
if bad:
    sys.exit(1)
print(f"{len(core.keys() & web.keys())} shared crates at the same versions; {len(missing)} core crates unused by the browser build")
