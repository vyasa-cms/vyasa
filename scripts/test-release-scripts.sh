#!/usr/bin/env bash
# Tests for scripts/package-release.sh, release-notes.sh, check-release-version.sh and check-importer.sh.
set -euo pipefail
ROOT="$(git rev-parse --show-toplevel)"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

# --- package-release.sh ---------------------------------------------------
printf '#!/bin/sh\necho vyasa\n' > "$T/vyasa-bin"
mkdir -p "$T/admin-dist/assets"
echo '<html></html>' > "$T/admin-dist/index.html"
echo 'x' > "$T/admin-dist/assets/app.js"
archive=$("$ROOT/scripts/package-release.sh" 1.2.3 x86_64-unknown-linux-gnu "$T/vyasa-bin" "$T/admin-dist" "$T/out")
[ "$archive" = "$T/out/vyasa-1.2.3-x86_64-unknown-linux-gnu.tar.gz" ] || fail "archive path: $archive"
( cd "$T/out" && sha256sum -c vyasa-1.2.3-x86_64-unknown-linux-gnu.tar.gz.sha256 >/dev/null ) || fail "checksum"
tar -xzf "$archive" -C "$T"
R="$T/vyasa-1.2.3-x86_64-unknown-linux-gnu"
[ -x "$R/vyasa" ] || fail "binary missing or not executable"
[ -f "$R/admin/dist/index.html" ] || fail "admin/dist/index.html missing (server reads admin/dist)"
[ -f "$R/admin/dist/assets/app.js" ] || fail "admin assets missing"
for f in README.md LICENSE-MIT LICENSE-APACHE CHANGELOG.md docs/DEPLOYMENT.md; do
    [ -f "$R/$f" ] || fail "$f missing"
done
echo "package-release: ok"

# --- release-notes.sh -----------------------------------------------------
cat > "$T/CHANGELOG.md" <<'MD'
# Changelog

## [Unreleased]

## [0.2.0] - 2026-11-01

## [0.1.0] - 2026-10-10

First public release.

- One thing.

## [0.0.9] - 2026-09-01

Old.
MD
out=$(CHANGELOG_FILE="$T/CHANGELOG.md" "$ROOT/scripts/release-notes.sh" 0.1.0)
expected=$'First public release.\n\n- One thing.'
[ "$out" = "$expected" ] || fail "notes body: [$out]"
if CHANGELOG_FILE="$T/CHANGELOG.md" "$ROOT/scripts/release-notes.sh" 9.9.9 >/dev/null 2>&1; then fail "missing version accepted"; fi
if CHANGELOG_FILE="$T/CHANGELOG.md" "$ROOT/scripts/release-notes.sh" 0.2.0 >/dev/null 2>&1; then fail "empty section accepted"; fi
echo "release-notes: ok"

# --- check-release-version.sh ---------------------------------------------
cat > "$T/Cargo.toml" <<'TOML'
[workspace]
members = ["crates/*"]
exclude = ["crates/nested"]

[workspace.package]
version = "0.1.0-rc.1"
TOML
# Members are the crates that inherit the workspace version; the excluded
# nested workspace is not one.
mkdir -p "$T/crates/core" "$T/crates/nested"
printf '[package]\nname = "vyasa-core"\nversion.workspace = true\n' > "$T/crates/core/Cargo.toml"
printf '[package]\nname = "vyasa-docs-build"\nversion.workspace = true\n' > "$T/crates/nested/Cargo.toml"
printf '' > "$T/Cargo.lock"
CARGO_TOML="$T/Cargo.toml" NESTED_LOCKS= "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null || fail "matching version refused"
if CARGO_TOML="$T/Cargo.toml" NESTED_LOCKS= "$ROOT/scripts/check-release-version.sh" 0.1.0 >/dev/null 2>&1; then fail "mismatched version accepted"; fi
# A nested workspace's lockfile must record the root crates at the version.
cat > "$T/Cargo.lock" <<'LOCK'
[[package]]
name = "vyasa-core"
version = "0.1.0-rc.1"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
LOCK
mkdir -p "$T/nested"
cat > "$T/nested/Cargo.lock" <<'LOCK'
[[package]]
name = "ctutils"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "vyasa-core"
version = "0.1.0-rc.1"

[[package]]
name = "vyasa-docs-build"
version = "0.0.1"
LOCK
CARGO_TOML="$T/Cargo.toml" NESTED_LOCKS=nested/Cargo.lock "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null || fail "current nested lockfile refused"
sed -i '/name = "vyasa-core"/{n;s/0.1.0-rc.1/0.0.9/}' "$T/nested/Cargo.lock"
if CARGO_TOML="$T/Cargo.toml" NESTED_LOCKS=nested/Cargo.lock "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1; then fail "stale nested lockfile accepted"; fi
# The root lockfile alone stale is refused, and so are both stale at once
# (membership comes from Cargo.toml, not from the lockfiles).
sed -i '/name = "vyasa-core"/{n;s/0.0.9/0.1.0-rc.1/}' "$T/nested/Cargo.lock"
sed -i '/name = "vyasa-core"/{n;s/0.1.0-rc.1/0.0.9/}' "$T/Cargo.lock"
if CARGO_TOML="$T/Cargo.toml" NESTED_LOCKS=nested/Cargo.lock "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1; then fail "stale root lockfile accepted"; fi
sed -i '/name = "vyasa-core"/{n;s/0.1.0-rc.1/0.0.9/}' "$T/nested/Cargo.lock"
if CARGO_TOML="$T/Cargo.toml" NESTED_LOCKS=nested/Cargo.lock "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1; then fail "both lockfiles stale accepted"; fi
# TOML read as TOML: a comment inside the members array, an indented
# `version.workspace` and a relative CARGO_TOML still find the stale member.
cat > "$T/Cargo.toml" <<'TOML'
[workspace]
members = [
    # Workspace crates
    "crates/*",
]
exclude = ["crates/nested"]

[workspace.package]
version = "0.1.0-rc.1"
TOML
printf '[package]\nname = "vyasa-core"\n  version.workspace = true\n' > "$T/crates/core/Cargo.toml"
if CARGO_TOML="$T/Cargo.toml" NESTED_LOCKS= "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1; then fail "commented members array or indented version.workspace skipped a member"; fi
if (cd "$(dirname "$T")" && CARGO_TOML="$(basename "$T")/Cargo.toml" NESTED_LOCKS= "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1); then fail "relative CARGO_TOML skipped the members"; fi
sed -i '/name = "vyasa-core"/{n;s/0.0.9/0.1.0-rc.1/}' "$T/Cargo.lock"
(cd "$(dirname "$T")" && CARGO_TOML="$(basename "$T")/Cargo.toml" NESTED_LOCKS= "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null) || fail "relative CARGO_TOML refused a current lockfile"
# A member manifest that is not valid TOML fails the check instead of being skipped.
printf '[package\n' > "$T/crates/core/Cargo.toml"
if CARGO_TOML="$T/Cargo.toml" NESTED_LOCKS= "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1; then fail "unreadable member manifest accepted"; fi
printf '[package]\nname = "vyasa-core"\nversion.workspace = true\n' > "$T/crates/core/Cargo.toml"
# A checkout path with glob characters is literal: the member is still found.
B="$T/release[224]"; mkdir -p "$B/crates/core"
cp "$T/Cargo.toml" "$B/Cargo.toml"; cp "$T/crates/core/Cargo.toml" "$B/crates/core/"
printf '[[package]]\nname = "vyasa-core"\nversion = "0.0.9"\n' > "$B/Cargo.lock"
if CARGO_TOML="$B/Cargo.toml" NESTED_LOCKS= "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1; then fail "glob characters in the checkout path hid a member"; fi
# A members directory that cannot be listed, or no member at all, fails the check.
if [ "$(id -u)" != 0 ]; then
    chmod 000 "$B/crates"
    if CARGO_TOML="$B/Cargo.toml" NESTED_LOCKS= "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1; then chmod 755 "$B/crates"; fail "unreadable members directory accepted"; fi
    chmod 755 "$B/crates"
fi
rm -r "$B/crates/core"
if CARGO_TOML="$B/Cargo.toml" NESTED_LOCKS= "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1; then fail "a workspace with no member accepted"; fi
# A nested lockfile behind a directory that cannot be searched fails the
# check instead of being taken as absent.
if [ "$(id -u)" != 0 ]; then
    chmod 000 "$T/nested"
    if CARGO_TOML="$T/Cargo.toml" NESTED_LOCKS=nested/Cargo.lock "$ROOT/scripts/check-release-version.sh" 0.1.0-rc.1 >/dev/null 2>&1; then chmod 755 "$T/nested"; fail "unreadable nested lockfile accepted"; fi
    chmod 755 "$T/nested"
fi
echo "check-release-version: ok"

# --- check-importer.sh ----------------------------------------------------
# Fake binaries: one with the importer (help lists --database-url, the dry
# run fails on the connection), one built without it.
cat > "$T/vyasa-with" <<'SH'
#!/bin/sh
case "$*" in
  *--help*) echo "Usage: vyasa import wp [OPTIONS] --database-url <DATABASE_URL>" ;;
  *) echo "vyasa import wp: database error: wp source connect: connection refused" >&2; exit 1 ;;
esac
SH
cat > "$T/vyasa-without" <<'SH'
#!/bin/sh
case "$*" in
  *--help*) echo "Usage: vyasa import wp [OPTIONS] --database-url <DATABASE_URL>" ;;
  *) echo 'vyasa: built without the `importer` feature' >&2; exit 1 ;;
esac
SH
# Fails before the command runs (as a bad configuration does): no proof
# that the importer is there.
cat > "$T/vyasa-config-error" <<'SH'
#!/bin/sh
case "$*" in
  *--help*) echo "Usage: vyasa import wp [OPTIONS] --database-url <DATABASE_URL>" ;;
  *) echo "vyasa: configuration error: VYASA_SECRET_KEY is not set" >&2; exit 1 ;;
esac
SH
chmod +x "$T/vyasa-with" "$T/vyasa-without" "$T/vyasa-config-error"
"$ROOT/scripts/check-importer.sh" "$T/vyasa-with" >/dev/null || fail "build with the importer refused"
if "$ROOT/scripts/check-importer.sh" "$T/vyasa-without" >/dev/null 2>&1; then fail "build without the importer accepted"; fi
if "$ROOT/scripts/check-importer.sh" "$T/vyasa-config-error" >/dev/null 2>&1; then fail "a configuration error accepted"; fi
echo "check-importer: ok"
