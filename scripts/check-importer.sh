#!/usr/bin/env bash
# Proves a built Vyasa carries the WordPress importer (cargo feature
# `importer`): `vyasa import wp --help` works, and a dry run against a
# database that is not there fails inside the importer, on the connection
# ("vyasa import wp: ... wp source connect"), a message only a build with
# the importer prints. Any other failure (no importer, a configuration
# error before the command runs) fails the check.
#
# Usage: check-importer.sh <command that runs vyasa...>
#   check-importer.sh target/release/vyasa
#   check-importer.sh docker run --rm --network none vyasa:ci
set -euo pipefail
[ "$#" -gt 0 ] || { echo "usage: check-importer.sh <vyasa command...>" >&2; exit 2; }

# Nothing listens on port 1, so the importer fails at connect time.
url="postgres://vyasa@127.0.0.1:1/none"

help=$("$@" import wp --help 2>&1) || { echo "check-importer: 'import wp --help' failed:" >&2; echo "$help" >&2; exit 1; }
case "$help" in
    *--database-url*) ;;
    *) echo "check-importer: 'import wp --help' does not list --database-url:" >&2; echo "$help" >&2; exit 1 ;;
esac

# The configuration needs a database URL before any command runs.
if [ "$1" = docker ]; then
    shift 2  # "docker run"
    run=(docker run -e "VYASA_DATABASE_URL=$url" "$@")
else
    run=(env "VYASA_DATABASE_URL=$url" "$@")
fi
if out=$("${run[@]}" import wp --dry-run --database-url "$url" 2>&1); then
    echo "check-importer: a dry run against $url succeeded; expected a connection error" >&2
    exit 1
fi
case "$out" in
    *"built without the \`importer\` feature"*)
        echo "check-importer: this build has no WordPress importer (build with --features vyasa-api/importer)" >&2
        exit 1 ;;
    *"vyasa import wp:"*"wp source connect"*) ;;
    *)
        echo "check-importer: the dry run did not fail in the importer's connect step:" >&2
        echo "$out" >&2
        exit 1 ;;
esac
echo "check-importer: ok (import wp present)"
