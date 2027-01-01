"""Fill web/tests/golden.json's expectations from the native squint command line.

usage: python3 native-expect.py <squint binary> <repo root> [--check]

Each case is run as `squint <input> --mode <mode> --out <file>`, once with the
default thread count and once with RAYON_NUM_THREADS=1; the two must agree. A
written file is recorded by length and sha256 (after the case's normalization),
a refusal by the message the command line printed. Cases marked `refused` are
limits of the browser page and are left as they are. With --check nothing is
written: the run fails if any recorded expectation differs from what this
command line writes now.
"""

import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

squint, root = sys.argv[1], Path(sys.argv[2])
check = "--check" in sys.argv[3:]
golden_path = root / "web/tests/golden.json"
golden = json.loads(golden_path.read_text())

PDF_ID = re.compile(rb"(/ID\s*\[\s*<)([0-9A-Fa-f]*)(>\s*<)([0-9A-Fa-f]*)(>)")


def normalize(data: bytes, how: str | None) -> bytes:
    if how == "pdf-id":
        return PDF_ID.sub(lambda m: m[1] + b"0" * len(m[2]) + m[3] + b"0" * len(m[4]) + m[5], data)
    assert how is None, how
    return data


def run(case: dict, threads: str | None) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "out"
        env = dict(os.environ)
        if threads:
            env["RAYON_NUM_THREADS"] = threads
        p = subprocess.run(
            [squint, str(root / case["input"]), "--mode", case["mode"], "--out", str(out)],
            capture_output=True, env=env, text=True,
        )
        if p.returncode == 0:
            data = out.read_bytes()
            return {"bytes": len(data), "sha256": hashlib.sha256(normalize(data, case.get("normalize"))).hexdigest()}
        assert p.returncode == 1, (case, p.returncode, p.stderr)
        return {"error": p.stderr.strip()}


stale = 0
for case in golden["cases"]:
    if "refused" in case:
        continue
    a, b = run(case, None), run(case, "1")
    assert a == b, f"native output depends on the thread count: {case} {a} {b}"
    if check and case.get("expect") != a:
        stale += 1
        print(f"differs: {case['input']} {case['mode']}: recorded {case.get('expect')}, now {a}", file=sys.stderr)
    case["expect"] = a
    print(case["input"], case["mode"], a)

if check:
    sys.exit(1 if stale else 0)
golden_path.write_text(json.dumps(golden, indent=2) + "\n")
