#!/usr/bin/env bash
# check-neuralscale-assets.sh — compare the vendored pass/weight set against its manifest
# and against the fork it was taken from.
#
# Three questions, because they fail differently:
#
#   1. Does neuralscale/assets/ still match neuralscale/assets.manifest.json? A mismatch
#      means a local edit or a bad copy, and the payload would ship something unreviewed.
#   2. Has the fork changed any file we ship? A change there is not automatically an
#      upgrade — r4's fsr3 passes went 5/5/2 -> 7/6/3 bindings and need C changes to match,
#      so this reports rather than copies.
#   3. Has the fork dropped a file we still load, or added one we do not know about?
#      Dropped is the dangerous one: the layer opens these by relative path at runtime, so
#      a repack from the fork alone would produce a payload that loads and then fails to
#      find its shaders.
#
# Exit status is 0 when the vendored set is intact and nothing it needs has vanished from
# the fork, 1 otherwise. A change the fork made is reported but does not fail: adopting it
# is a decision, not a repair.
#
# Usage: tools/check-neuralscale-assets.sh [--quiet]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ASSETS="$ROOT/neuralscale/assets"
MANIFEST="$ROOT/neuralscale/assets.manifest.json"
NS_DIR="${NS_DIR:-$(dirname "$ROOT")/Winlator-NeuralScale}"
FORK="$NS_DIR/app/src/main/assets/fsr4"
QUIET=""
[ "${1:-}" = "--quiet" ] && QUIET=1

[ -d "$ASSETS" ]   || { echo "missing vendored assets: $ASSETS" >&2; exit 1; }
[ -f "$MANIFEST" ] || { echo "missing manifest: $MANIFEST" >&2; exit 1; }

python3 - "$ASSETS" "$MANIFEST" "$FORK" "$QUIET" <<'PY'
import hashlib, json, os, sys

assets, manifest_path, fork, quiet = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
say = (lambda *a: None) if quiet else print

def sha(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()

manifest = {e["path"]: e for e in json.load(open(manifest_path))}
on_disk = {}
for dirpath, _, names in os.walk(assets):
    for n in names:
        full = os.path.join(dirpath, n)
        on_disk[os.path.relpath(full, assets)] = full

problems = []

# 1. local integrity
missing_local = sorted(set(manifest) - set(on_disk))
extra_local   = sorted(set(on_disk) - set(manifest))
changed_local = []
for rel, ent in sorted(manifest.items()):
    if rel in on_disk:
        d = sha(on_disk[rel])
        if d != ent["sha256"]:
            changed_local.append((rel, ent["bytes"], os.path.getsize(on_disk[rel])))

say("1. vendored set vs its manifest")
say(f"   {len(manifest)} entries, {len(on_disk)} files on disk")
for rel in missing_local:
    problems.append(f"missing from the tree: {rel}")
    say(f"   MISSING  {rel}")
for rel in extra_local:
    problems.append(f"not in the manifest: {rel}")
    say(f"   UNLISTED {rel}")
for rel, want, got in changed_local:
    problems.append(f"edited since vendoring: {rel} ({want} -> {got} B)")
    say(f"   CHANGED  {rel}  {want} -> {got} B")
if not (missing_local or extra_local or changed_local):
    say("   intact")

# 2 and 3. the fork
say("")
if not os.path.isdir(fork):
    say(f"2. fork not present at {fork} — skipped")
    say("   set NS_DIR to compare against a checkout")
else:
    say(f"2. fork at {fork}")
    moved, gone, added = [], [], []
    for rel in sorted(manifest):
        fp = os.path.join(fork, rel)
        if not os.path.exists(fp):
            gone.append(rel)
        elif sha(fp) != manifest[rel]["sha256"]:
            moved.append(rel)
    # anything the fork carries that we do not ship, at the depth we vendor
    for dirpath, _, names in os.walk(fork):
        if os.path.relpath(dirpath, fork).split(os.sep)[0] == "adsp":
            continue
        for n in names:
            rel = os.path.relpath(os.path.join(dirpath, n), fork)
            if rel not in manifest:
                added.append(rel)

    say(f"   unchanged {len(manifest) - len(moved) - len(gone)}"
        f"  changed {len(moved)}  dropped {len(gone)}  new-in-fork {len(added)}")
    for rel in moved:
        say(f"   CHANGED  {rel}")
    for rel in gone:
        problems.append(f"the fork no longer has {rel}, which the layer loads by path")
        say(f"   DROPPED  {rel}   <-- the layer loads this by relative path")
    for rel in added:
        say(f"   NEW      {rel}   (not shipped)")

say("")
if problems:
    say(f"FAIL — {len(problems)} problem(s):")
    for p in problems:
        say(f"   {p}")
    sys.exit(1)
if os.path.isdir(fork):
    say("OK — the vendored set is intact and complete against the fork")
else:
    say("OK — the vendored set is intact (fork not compared)")
PY
