#!/usr/bin/env bash
# Fails unless <version> (a tag without the leading v) is the workspace
# version in Cargo.toml: the binary reports CARGO_PKG_VERSION, and the
# updater compares it with release versions, so they must agree.
#
# Nested workspaces (crates/docs-build) have lockfiles of their own that
# record the root workspace crates they use by path; `cargo --locked` fails
# there when those entries still carry the previous version, so every such
# entry must carry <version> too.
#
# Usage: check-release-version.sh <version>
#   CARGO_TOML overrides the path of the root Cargo.toml; NESTED_LOCKS (a
#   space-separated list, relative to its directory) the nested lockfiles.
set -euo pipefail
[ $# -eq 1 ] || { echo "usage: $0 <version>" >&2; exit 2; }
file="${CARGO_TOML:-$(cd "$(dirname "$0")/.." && pwd)/Cargo.toml}"
crate=$(awk '/^\[workspace.package\]/{w=1; next} /^\[/{w=0} w && /^version *=/{gsub(/.*= *"|".*/, ""); print; exit}' "$file")
if [ "$crate" != "$1" ]; then
    echo "tag version $1 does not match the workspace version $crate in $file" >&2
    exit 1
fi

# Path packages (no `source` line) of a lockfile, one "name version" a line.
path_packages() {
    awk '/^\[\[package\]\]/{if (n != "" && !src) print n, v; n=""; v=""; src=0; next}
         /^name = /{n=$3; gsub(/"/, "", n)}
         /^version = /{v=$3; gsub(/"/, "", v)}
         /^source = /{src=1}
         END{if (n != "" && !src) print n, v}' "$1"
}
root=$(dirname "$file")
members=$(path_packages "$root/Cargo.lock" | awk -v ver="$1" '$2 == ver {print $1}')
status=0
for lock in ${NESTED_LOCKS-crates/docs-build/Cargo.lock}; do
    stale=$(path_packages "$root/$lock" | awk -v ver="$1" -v m="$members" '
        BEGIN{split(m, a, "\n"); for (i in a) want[a[i]]=1}
        ($1 in want) && $2 != ver {print "  " $1 " " $2}')
    if [ -n "$stale" ]; then
        echo "$lock records workspace crates at another version than $1 (run cargo update -w in its directory):" >&2
        echo "$stale" >&2
        status=1
    fi
done
[ "$status" -eq 0 ] || exit 1
echo "version $1 matches Cargo.toml and the lockfiles"
