"""Run the 16-bit files of the difftest-png decode corpus through a squint build and judge each output
with the suite's reference decoder (lens 3): does the output hold the input's 16-bit pixels exactly?"""
import json, os, struct, subprocess, sys, zlib
from concurrent.futures import ThreadPoolExecutor
DT, SQ, WORK = sys.argv[1], sys.argv[2], sys.argv[3]
CONFIGS = {"lossless": ["--mode", "fast", "--png-quality", "-1"], "fast": ["--mode", "fast"], "quality": ["--mode", "quality"]}
sys.path.insert(0, DT)
import pam

def chunk(kind, body):
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

rows = {}
with open(f"{DT}/decode/manifest.tsv") as f:
    head = f.readline().rstrip("\n").split("\t")
    for line in f:
        r = dict(zip(head, line.rstrip("\n").split("\t")))
        rows[r["id"]] = r
os.makedirs(f"{WORK}/pad", exist_ok=True)
jobs = []
for rid, r in rows.items():
    data = open(f"{DT}/decode/{r['file']}", "rb").read()
    if len(data) < 33 or data[12:16] != b"IHDR" or data[24] != 16:
        continue
    n, = struct.unpack(">I", data[8:12]); end = 8 + 12 + n
    if n != 13 or end > len(data) or zlib.crc32(data[12:end - 4]) != struct.unpack(">I", data[end - 4:end])[0]:
        continue
    open(f"{WORK}/pad/{r['file']}", "wb").write(data[:end] + chunk(b"tEXt", b"pad\x00" + b"x" * 4096) + data[end:])
    jobs += [(rid, r["file"], c) for c in CONFIGS]

def one(job):
    rid, fname, cfg = job
    os.makedirs(f"{WORK}/out-{cfg}", exist_ok=True)
    dst = f"{WORK}/out-{cfg}/{rid}.png"
    r = subprocess.run([SQ, f"{WORK}/pad/{fname}", *CONFIGS[cfg], "--out", dst], capture_output=True, text=True, timeout=60)
    res = dict(id=rid, cfg=cfg, rc=r.returncode, written=os.path.exists(dst), line=(r.stdout + r.stderr).strip()[-160:])
    if not res["written"]:
        return res
    res["depth"] = open(dst, "rb").read()[24]
    p = f"{WORK}/{cfg}-{rid}.pam"
    j = subprocess.run([sys.executable, "pnglens.py", "--lens", "3", dst, p], cwd=DT, capture_output=True, text=True, timeout=120)
    res["ref_rc"] = j.returncode
    if j.returncode == 0 and os.path.exists(p):
        want = {x.split("=", 1)[1] for x in rows[rid]["images"].split("|") if "=" in x}
        res["match"] = pam.digest(pam.rgba16(pam.parse(open(p, "rb").read()))) in want if want else None
    return res

with ThreadPoolExecutor(4) as ex:
    res = list(ex.map(one, jobs))
json.dump(res, open(f"{WORK}/results16.json", "w"))
print("16-bit files", len(jobs) // 3)
for c in CONFIGS:
    rs = [r for r in res if r["cfg"] == c]
    w = [r for r in rs if r["written"]]
    print(c, "written", len(w), "of", len(rs), "| exact 16-bit pixels", sum(r.get("match") is True for r in w),
          "| changed", sum(r.get("match") is False for r in w), "| no expected image", sum(r.get("match") is None for r in w),
          "| output depth 16:", sum(r["depth"] == 16 for r in w), "depth 8:", sum(r["depth"] == 8 for r in w),
          "| crashes", sum(r["rc"] not in (0, 1) for r in rs))
bad = [r for r in res if r.get("match") is False or r["rc"] not in (0, 1)]
for r in bad[:12]:
    print("BAD", r["id"], r["cfg"], r["rc"], r.get("depth"), r["line"][-100:])
