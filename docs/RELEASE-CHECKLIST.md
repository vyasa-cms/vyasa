# Release Checklist

1. Every change since the last release has a CHANGELOG.md entry under Unreleased
2. cargo fmt/clippy/test green
3. admin lint/typecheck/test/build green
4. cargo audit clean
5. CHANGELOG.md updated
6. Version bumped in workspace Cargo.toml, `Cargo.lock`, `admin/package.json` and `admin/openapi.json`, and in the nested workspace lockfile: `(cd crates/docs-build && cargo update -w)`, then `cargo metadata --locked` there (`scripts/check-release-version.sh <version>` checks the lockfiles; the release workflow runs it on the tag). `crates/docs-build` keeps its own `version`: it is `publish = false` and does not follow the release version
7. Docker image builds + smoke test passes
8. Migration tested against copy of production data
9. Setu manifest updated in the same release: in setucp/manifests, `vyasa/manifest.toml` gets the new version, the download URLs, the sha256 from the release's `.sha256` files and the exec paths (Setu only offers versions listed in that manifest)
