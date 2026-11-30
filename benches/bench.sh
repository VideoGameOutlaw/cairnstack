#!/bin/sh
# Compare cairn with system git on a generated repository. Usage: benches/bench.sh
# [files] [commits]. Prints a Markdown table of the best of five runs, in ms.
set -eu
FILES=${1:-2000}
COMMITS=${2:-300}
ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
CAIRN=${CAIRN:-target/release/cairn}
CAIRN=$(cd "$(dirname "$CAIRN")" && pwd)/cairn
GIT=$(git --exec-path)/git
export HOME="$ROOT" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=a GIT_AUTHOR_EMAIL=a@x GIT_COMMITTER_NAME=a GIT_COMMITTER_EMAIL=a@x
python3 - "$ROOT" "$FILES" "$COMMITS" <<'P'
import os, random, subprocess, sys
root, files, commits = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
random.seed(7)
w = os.path.join(root, "r")
os.makedirs(w)
subprocess.run(["git", "init", "-q", "-b", "main", w], check=True)
words = ["alpha", "beta", "gamma", "delta", "loop", "value", "index", "result", "buffer", "state"]
def line(): return " ".join(random.choice(words) for _ in range(8)) + "\n"
names = [f"d{i%40:02}/s{i%7}/file{i:05}.txt" for i in range(files)]
stream = []
text = {}
for n in names:
    text[n] = [line() for _ in range(random.randint(10, 80))]
def emit(c, changed):
    out = [f"commit refs/heads/main\ncommitter a <a@x> {1700000000+c*60} +0000\ndata 8\ncommit {c%10}\n"]
    for n in changed:
        b = "".join(text[n])
        out.append(f"M 100644 inline {n}\ndata {len(b)}\n{b}\n")
    return "".join(out)
stream.append(emit(0, names))
for c in range(1, commits):
    ch = random.sample(names, 8)
    for n in ch:
        t = text[n]
        for _ in range(3):
            t[random.randrange(len(t))] = line()
    stream.append(emit(c, ch))
subprocess.run(["git", "-C", w, "fast-import", "--quiet"], input="".join(stream).encode(), check=True)
subprocess.run(["git", "-C", w, "reset", "-q", "--hard"], check=True)
P
cd "$ROOT/r"
"$GIT" gc -q
python3 - "$ROOT" "$GIT" "$CAIRN" <<'P'
import os, shutil, subprocess, sys, time
root, git, cairn = sys.argv[1:4]
repo = os.path.join(root, "r")
def run(args, cwd): subprocess.run(args, cwd=cwd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
def best(make, prep=None, n=5):
    t = []
    for _ in range(n):
        cwd = prep() if prep else repo
        a = make(cwd)
        s = time.perf_counter(); run(a, cwd); t.append(time.perf_counter() - s)
    return min(t) * 1000
def fresh():
    d = os.path.join(root, "copy")
    shutil.rmtree(d, ignore_errors=True); shutil.copytree(repo, d, symlinks=True); return d
def added():
    d = fresh()
    for i in range(500): open(os.path.join(d, f"new{i}.txt"), "w").write(f"{i}\n" * 40)
    return d
def outdir():
    shutil.rmtree(os.path.join(root, "out"), ignore_errors=True); return root
cases = [
    ("status (clean)", lambda p: lambda c: [p, "status"], None),
    ("log --format=%H", lambda p: lambda c: [p, "log", "--format=%H"], None),
    ("log -p -50", lambda p: lambda c: [p, "log", "-p", "-50"], None),
    ("log --format=%H -- d01", lambda p: lambda c: [p, "log", "--format=%H", "--", "d01"], None),
    ("diff HEAD~100 HEAD", lambda p: lambda c: [p, "diff", "HEAD~100", "HEAD"], None),
    ("blame file00001.txt", lambda p: lambda c: [p, "blame", "d01/s1/file00001.txt"], None),
    ("grep -c alpha", lambda p: lambda c: [p, "grep", "-c", "alpha"], None),
    ("add 500 new files", lambda p: lambda c: [p, "-c", "core.fsync=none", "add", "."], added),
    ("repack -a -d", lambda p: lambda c: [p, "repack", "-q", "-a", "-d", "-f"], fresh),
    ("clone (local, protocol)", lambda p: lambda c: [p, "clone", "-q", "--no-local", "r", "out"], outdir),
]
print("| Operation | git (ms) | cairn (ms) | ratio |\n|---|---:|---:|---:|")
for name, f, prep in cases:
    g, c = best(f(git), prep), best(f(cairn), prep)
    print(f"| {name} | {g:.0f} | {c:.0f} | {c/g:.1f}x |", flush=True)
def size(p):
    d = fresh(); run([p, "repack", "-q", "-a", "-d", "-f"], d)
    q = os.path.join(d, ".git/objects/pack")
    return sum(os.path.getsize(os.path.join(q, f)) for f in os.listdir(q) if f.endswith(".pack"))
print(f"\nPack size: git {size(git)} bytes, cairn {size(cairn)} bytes.")
P
