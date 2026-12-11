#!/usr/bin/env bash
# Fails unless <version> (a tag without the leading v) is the workspace
# version in Cargo.toml: the binary reports CARGO_PKG_VERSION, and the
# updater compares it with release versions, so they must agree.
#
# The root Cargo.lock and the nested workspaces' lockfiles (crates/docs-build)
# record the workspace crates by path; `cargo --locked` fails when those
# entries still carry the previous version, so every such entry must carry
# <version> too.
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

# Workspace crates that inherit the workspace version: the directories that
# [workspace] members globs name, minus exclude, whose Cargo.toml says
# `version.workspace = true`. Membership never depends on a lockfile, so
# lockfiles that all kept the previous version are still caught.
root=$(dirname "$file")
ws_array() {
    awk -v key="$1" '/^\[workspace\]/{w=1; next} /^\[/{w=0}
        w && $0 ~ "^"key" *=" {a=1}
        a {line=line $0; if ($0 ~ /\]/) {a=0; print line; exit}}' "$file" \
        | sed -e 's/^[^[]*\[//' -e 's/\].*//' | tr ',' '\n' | tr -d ' "' | sed '/^$/d'
}
members=$(
    cd "$root"
    excluded=$(ws_array exclude)
    for glob in $(ws_array members); do
        for dir in $glob; do
            [ -f "$dir/Cargo.toml" ] || continue
            printf '%s\n' "$excluded" | grep -qxF "$dir" && continue
            grep -qE '^version(\.workspace *= *true| *= *\{ *workspace *= *true *\})' "$dir/Cargo.toml" || continue
            awk '/^\[package\]/{p=1; next} /^\[/{p=0} p && /^name *=/{gsub(/.*= *"|".*/, ""); print; exit}' "$dir/Cargo.toml"
        done
    done
)

# Path packages (no `source` line) of a lockfile, one "name version" a line.
path_packages() {
    awk '/^\[\[package\]\]/{if (n != "" && !src) print n, v; n=""; v=""; src=0; next}
         /^name = /{n=$3; gsub(/"/, "", n)}
         /^version = /{v=$3; gsub(/"/, "", v)}
         /^source = /{src=1}
         END{if (n != "" && !src) print n, v}' "$1"
}
status=0
for lock in Cargo.lock ${NESTED_LOCKS-crates/docs-build/Cargo.lock}; do
    [ -f "$root/$lock" ] || continue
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
