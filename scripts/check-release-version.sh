#!/usr/bin/env bash
# Fails unless <version> (a tag without the leading v) is the workspace
# version in Cargo.toml: the binary reports CARGO_PKG_VERSION, and the
# updater compares it with release versions, so they must agree.
#
# The root Cargo.lock and the nested workspaces' lockfiles (crates/docs-build)
# record the workspace crates by path; `cargo --locked` fails when those
# entries still carry the previous version, so every such entry must carry
# <version> too. The workspace crates are the directories that [workspace]
# members names (minus exclude) whose [package] version is inherited from the
# workspace; membership never depends on a lockfile. Every file is read as
# TOML (Python's tomllib), and a manifest that cannot be read fails the check.
#
# Usage: check-release-version.sh <version>
#   CARGO_TOML overrides the path of the root Cargo.toml; NESTED_LOCKS (a
#   space-separated list, relative to its directory) the nested lockfiles.
set -euo pipefail
[ $# -eq 1 ] || { echo "usage: $0 <version>" >&2; exit 2; }
file="${CARGO_TOML:-$(cd "$(dirname "$0")/.." && pwd)/Cargo.toml}"
file="$(cd "$(dirname "$file")" && pwd)/$(basename "$file")"
exec python3 -I - "$1" "$file" "${NESTED_LOCKS-crates/docs-build/Cargo.lock}" <<'PY'
import glob, itertools, os, sys, tomllib

want, manifest, nested = sys.argv[1], sys.argv[2], sys.argv[3].split()
root = os.path.dirname(manifest)

def load(path):
    try:
        with open(path, "rb") as f:
            return tomllib.load(f)
    except (OSError, tomllib.TOMLDecodeError) as e:
        sys.exit(f"cannot read {path}: {e}")

top = load(manifest)
version = top.get("workspace", {}).get("package", {}).get("version")
if version != want:
    sys.exit(f"tag version {want} does not match the workspace version {version} in {manifest}")

def magic(part):
    return any(c in part for c in "*?[")

ws = top.get("workspace", {})
excluded = {os.path.normpath(os.path.join(root, p)) for p in ws.get("exclude", [])}
members = set()
for pattern in ws.get("members", []):
    # The checkout path is literal (glob.escape); only the pattern expands.
    # glob swallows errors, so the pattern's fixed leading directory is listed
    # first: a directory it cannot read fails the check.
    parts = pattern.split("/")
    fixed = os.path.join(root, *itertools.takewhile(lambda p: not magic(p), parts))
    if any(magic(p) for p in parts):
        try:
            os.listdir(fixed)
        except OSError as e:
            sys.exit(f"cannot list {fixed} for members pattern {pattern!r}: {e}")
    for d in sorted(glob.glob(os.path.join(glob.escape(root), pattern))):
        d = os.path.normpath(d)
        if d in excluded:
            continue
        cargo = os.path.join(d, "Cargo.toml")
        try:
            os.stat(cargo)
        except FileNotFoundError:
            continue
        except OSError as e:
            sys.exit(f"cannot read {cargo}: {e}")
        package = load(cargo).get("package", {})
        if package.get("version") == {"workspace": True}:
            members.add(package["name"])
if ws.get("members") and not members:
    sys.exit(f"no workspace crate inherits the workspace version under {manifest}'s members")

status = 0
for lock in ["Cargo.lock", *nested]:
    path = os.path.join(root, lock)
    try:
        os.stat(path)
    except FileNotFoundError:
        continue
    except OSError as e:
        sys.exit(f"cannot read {path}: {e}")
    stale = [
        f"  {p['name']} {p.get('version')}"
        for p in load(path).get("package", [])
        if "source" not in p and p.get("name") in members and p.get("version") != want
    ]
    if stale:
        print(f"{lock} records workspace crates at another version than {want} "
              "(run cargo update -w in its directory):", file=sys.stderr)
        print("\n".join(stale), file=sys.stderr)
        status = 1
if status:
    sys.exit(1)
print(f"version {want} matches Cargo.toml and the lockfiles")
PY
