# Docs bundles

A docs bundle is one product's docs at one version, built once in CI from a git ref and served by Vyasa as-is. The
builder is `crates/docs-build` (`vyasa-docs-build`); the format is `vyasa-docs-bundle/2`. The design note is
vyasa-internal `specs/2026-11-30-docs-bundles-design.md`.

## Building

```bash
cargo run --manifest-path crates/docs-build/Cargo.toml -- \
  --product engine --title "Acme Engine" \
  --repo ../acme-engine --repo-url https://github.com/example/acme-engine \
  --folder docs --ref v0.3.0 --version 0.3 --latest 0.3 --latest-label "0.3 (latest)" \
  --out out [--link-products platform,sarathi]
```

The builder reads the docs folder from git at the ref, never the working tree. It runs the docs plugin's own
importer (`vyasa_docs::sync`), so paths, slugs, order and link rewriting are the same as the plugin's, and renders
each page with Vyasa's block renderer. It writes `out/<product>/<version-slug>/`, packs it into
`out/<product>-<version-slug>.tar.zst`, and rewrites `out/<product>/versions.json` from the versions in `out`.

The same ref gives the same bytes: entries sorted, keys sorted, no wall-clock time (a page's `last_updated` comes
from git), tar entries with mode 0644, mtime 0 and uid/gid 0.

## Layout

```text
engine/0-3/
├── manifest.json         format, bundle_id, product, title, version, version_slug, label (the plain version), url,
│                         source {repo, folder,
│                         ref, commit}, tool, renderer, page_count, total_bytes, pages[], files[], warnings[]
├── pages/<path>.html     the page body as the block renderer writes it (no theme layout), through the HTML policy
├── pages/<path>.json     path, url, parent, slug, title, excerpt, order, hidden, noindex, content (blocks), toc,
│                         breadcrumbs, pager {prev, next}, edit_url, source, last_updated
├── pages/<path>.md       the Markdown source at the commit (generated pages have none)
├── nav.json              the whole sidebar tree
├── nav/index.json        the scopes: scope, title, url, prefix, file, html
├── nav/<scope>.json      one scope's tree: a visible top-level page and what it holds
├── nav/<scope>.html      the same tree as nested lists of links; each link ends in data-p="<path>">
├── search/docs.jsonl     one search document per page, sorted by id: id, url, title, headings, body
├── assets/<sha256>.<ext> images the pages show from their own repository, served at <version url>/_assets/
└── redirects.json        old path -> page path inside this version
```

The root page is `pages/_root.*`; a page path never starts with `_`.

- **manifest.json.** `pages` lists every page in the importer's order (each parent before its children) with the
  sha256 of its `.json`. `files` lists every other file with its sha256 and size. `bundle_id` is the sha256 of the
  manifest written with `bundle_id` empty; an importer checks the id and every file and refuses a bundle that does
  not match.
- **HTML policy.** Every `pages/*.html` and `nav/*.html` is written through `vyasa_themes::sanitize_docs_html` (the
  plugin HTML policy, except that the renderer's heading anchors `id="vy-h-N"` are kept for the page's toc) and
  checked to be a fixed point of it. A site's verify job refuses a bundle holding a file the policy would change.
  Links carry `rel="noopener noreferrer"`; in `nav/*.html` it comes before `data-p`.
- **Search.** The bundle holds the documents, not an index: Tantivy segment files carry random ids, so an index is
  not byte-deterministic, and a bundle-held index would tie old bundles to one Tantivy version. Vyasa builds the
  index when it unpacks a bundle.
- **Assets.** The importer points a relative image at `raw.githubusercontent.com` at the commit; the builder reads
  that blob from git instead, stores it under its sha256 and points the image at `<version url>/_assets/<file>`, so
  a bundle never loads images from GitHub. Images from other hosts are left as written.
- **Redirects.** From a page's frontmatter `redirect_from`: one path, a flow list `[a, b]` or a block list. A path is
  below the version root; a leading `/` or the version's own base is stripped.
- **Versions.** `versions.json` sits beside the version folders, outside the bundle. A bundle is immutable and does
  not know about later versions; the site builds the version switcher from its own channel table.

## Checks that fail the build

- Duplicate page paths, or a path starting with `_`.
- A link into this version that is not one of its pages; a link to `/docs/<product>/` for a product other than its
  own and those in `--link-products`.
- A block with a time window (`timed`) or a plugin block: its HTML would depend on the build's clock or a plugin.
- An image linked from the repository that is not in it at the commit.
- A `redirect_from` that is a page, starts with `_`, or is claimed by two pages.
- A search corpus whose document count is not the page count.
- Over 2 GB, 200,000 files or 1,500 sidebar links.

Constructs the importer degrades (unknown components and the like) are listed in `manifest.json` `warnings`.

## Importing

A site takes a bundle from its release URL; CI holds no credential for a live site. The operator lists the release
prefixes the site may fetch from:

```sh
export VYASA_DOCS_RELEASE_PREFIXES=https://github.com/<org>/<repo>/releases/download/
vyasa docs import https://github.com/<org>/<repo>/releases/download/v0.3.0/engine-0-3.docs.tar.zst --sha256 <hex>
```

The URL must be a plain path below one of the prefixes (no query, fragment, escape or dot segment) and resolve to a
public address; each redirect hop is checked again. The archive (at most 512 MiB) must hash to `--sha256`, and its
`<product>/<version>/manifest.json` must match its own id and folder. The archive is stored in the media storage as
`docs-bundles/<bundle_id>.tar.zst` and recorded in state `uploaded`; importing a bundle the site already holds changes
nothing. With no prefix configured every import is refused.

The `export` configures that `vyasa docs import` process only. The running server reads its own prefixes at start:
set `VYASA_DOCS_RELEASE_PREFIXES` in the server's environment (the systemd unit or container env), or
`docs_release_prefixes = ["https://github.com/<org>/<repo>/releases/download/"]` in its config file, and restart it.
A server with no prefix answers the HTTP import below with `400`.

The same import over HTTP, for a deploy step (staging, PR previews) that holds an API key:

```sh
curl -X POST https://<site>/api/v1/docs/bundles -H "Authorization: Bearer <key>" \
  -H 'content-type: application/json' -d '{"url": "<release asset URL>", "sha256": "<hex>"}'
```

It takes the `publish_docs` capability (the design's `docs:publish`): administrators hold it, no other built-in role
does, and a key carries it only when created with it by an account that holds it. A custom role holding it cannot be
the role self-registered accounts get. The answer is `201` with the bundle (`bundle_id`, `product`, `version`,
`version_slug`, `page_count`, `state`, `new`) for a new import, `200` when the site already held it, `400` for a
refused URL, hash or manifest, `413` past the size limit, `502` when the release host fails, and `404` while
`docs_bundles` is off.

## Serving (behind `docs_bundles`)

With `docs_bundles = true` (`VYASA_DOCS_BUNDLES=true`) Vyasa serves `/docs/<product>/<slug>/…` from the bundle the
channel `<product>/<slug>` points at, unpacked under `docs_cache_dir` as `<bundle_id>/`. A path with no channel, an
inactive one, or a bundle not unpacked yet falls through to the site's own handler (a node that lacks an active
bundle fetches `docs-bundles/<bundle_id>.tar.zst` from the media storage and unpacks it in the background). A fetch
or unpack that fails is tried again after a minute; a refused archive (one that breaks a limit or does not match its
manifest) after an hour, so an object replaced in storage under the same id is picked up without a restart.

An unpack writes into a hidden folder and renames it to `<bundle_id>/` once every file checked out, so a half-written
bundle is never served. Serving does not wait for the files to reach the disk: on Linux the rename is recorded with
the boot id (`<bundle_id>.boot`, beside the folder), and a background `syncfs` then writes the folder back and leaves
the marker `<bundle_id>.unpacked`. Within one boot the page cache holds every byte; after a power loss or an OS crash
(a new boot id) a folder with neither the marker nor this boot's record is not served, and the boot sweep removes it,
so it is unpacked again from storage. Without a boot id (other systems) every file is synced before the rename.
The sweep touches only what an unpack makes (folders named by a bundle id and their `.unpacked` / `.boot` files) and
runs before any unpack starts, but `docs_cache_dir` is the docs cache's own folder: do not point it at a folder that
holds anything else. `vyasa docs activate --archive` returns only once the unpacked folder is on disk and marked.

The API puts a checked bundle live (see [Activate and roll back](#activate-and-roll-back)); an operator can serve a
bundle without the check with

```sh
vyasa docs activate engine/0-3 <bundle_id> --archive engine-0-3.tar.zst --latest
```

which unpacks the archive with every check (its id must be `<bundle_id>`), stores it in the media storage, where the
other nodes fetch it (unless storage holds the same bytes already: a rewrite would truncate the object while a node
may be fetching it), and activates it. Without `--archive` the bundle must already be unpacked on this node and its
archive already in storage; every file of the folder is checked against the manifest again (regular files only, the
listed set, sizes and sha256), so a folder extracted or changed by hand is refused, and the archive in storage gets
every check of an unpack for that id (nothing written), so another bundle's or a truncated archive is refused before
anything is recorded.

The slug must be the bundle's `version_slug` (its pages link there). The first activation creates the channel (label
from the manifest, position 0); `--label`, `--position` and `--latest` change an existing one. The bundle record,
the channel change and the activation are one transaction: a failed activation changes nothing. The channel's
previous bundle is kept as last-good; a frozen channel refuses a new bundle. Activating the bundle a channel already
serves says so, and names the settings that changed, if any. The check is skipped, the sanitizer is not: every
`.html` file under `pages/` and `nav/` must be unchanged by the site's HTML policy, as in verify, or nothing is
recorded or served. A bundle the site holds as `uploaded` (an import whose verify did not finish) becomes `verified`
once its HTML passes here; `refused` and `failed` bundles are never served.

A page is drawn in the active theme's `page-docs.html` (a built-in a theme may override): the theme's header and
footer, the bundle's body in `regions.content`, and beside it, built at serve time:

| Region | What |
| --- | --- |
| `docsnav` | the page's scope (`nav/<scope>.html`; the scope list on the version root), the page marked `is-current`, its ancestors `is-open` |
| `docs_switcher` | every served version of the product, each linking the same page when its bundle has it, else its root |
| `docs_banner` | on a version that is not the latest: a note linking the latest version's page (the canonical points there too when it exists) |
| `breadcrumbs`, `toc`, `pager`, `docs_edit` | from the page's `.json`: the trail and the page heading, "On this page" (h2, h3), previous/next, "Edit this page" |

The markup and classes are the docs plugin's, so a theme styled for its pages styles these. Rendered pages go through
the render cache, keyed on the theme version, the bundle, the page, the channels' version and which of the product's
active bundles this node has unpacked (a page drawn while one is cold is replaced once it arrives); each has a strong
ETag and answers `If-None-Match` with `304`.

While the database does not answer, docs pages stay up: a request waits at most 250 ms for the channels (then none
for a second after a failed read) and serves from the channel map and the theme it holds, without reading the
database before the render cache. A page served once is answered from the cache; one that is not gets half a second
to render, else the error page.

### Search

`/docs/<product>/<slug>/_search?q=` searches that version: the title weighs most, then the headings, then the body.
Each bundle gets a Tantivy index of its own, built from `search/docs.jsonl` once it is unpacked (on boot, the latest
channels first, one at a time) into `docs_cache_dir/.search/v<schema>/<bundle_id>/` and opened read-only. A Vyasa with
a new index schema finds no folder for it and builds one from the same corpus; no index is ever built while a query
waits. A page whose metadata says `"noindex": true` is served but not in the index, so no search of this site offers
it; it still has its line in the corpus. A document whose `url` is not a path on this site is left out too. A corpus
whose document count is not the bundle's page count is refused, and the version's search answers `503` until the node
restarts; so does a version whose index is still being built (`Retry-After: 10`).

- HTML by default: the active theme's page with a search form (it works without JS), the results and the version's
  sidebar, `noindex`.
- JSON with `?format=json` or `Accept: application/json`: `{format: "vyasa-docs-search/1", product, version, commit,
  query, results: [{version, path, url, title, snippet, score}]}`. `snippet` is escaped HTML with `<mark>` around
  the matched words.
- `?all=1` searches every active version of the product, best results first; `limit` is 1 to 25 (default 10).
- `q` is at most 256 bytes (`400` above). The route is in the site's `global` rate-limit bucket, as `/search` is.

### Preview

`/docs/_preview/<bundle_id>/…` shows a bundle before any channel serves it, so it can be read and checked first. Only
a bundle whose HTML passed verify is shown (`verified`, `checked`, `failed` or `active`); an `uploaded` or `refused`
one answers `404`. The page is drawn as on its channel, with three differences: the bundle is the only version (no
switcher, banner or canonical to another version), its links to `/docs/<product>/<slug>/…` point below the preview,
and `_search` is not served. Every answer is `Cache-Control: private, no-store` and `X-Robots-Tag: noindex`. A
bundle not unpacked on this node answers `503` (`Retry-After: 10`) while it unpacks.

It opens to a session or API key holding `publish_docs`, or to a preview token for that bundle:

```sh
curl -X POST https://<site>/api/v1/docs/bundles/<bundle_id>/preview-token -H "Authorization: Bearer <key>"
# {"token": "…", "expires_at": 1765100000, "url": "/docs/_preview/<bundle_id>?token=…"}
```

A token opens one bundle's preview for an hour and nothing else. Given as `?token=`, it is also set as the cookie
`vy_docs_preview` with the bundle's preview path, so the links of the first page stay open; a crawler can keep the
cookie or add `?token=` to each request. A `?token=` that does not open the bundle answers `403` even to a signed-in
publisher, so a checker never passes on a token that does not work. Minting takes `publish_docs`; a bundle that is
not previewable answers `404`.

A token is signed with the site's private key. When `VYASA_SECRET_KEY` is unset, each process makes a random key at
start, so a token minted on one node fails on another and after a restart: a site with several nodes, or a check
that may reach another node, sets `VYASA_SECRET_KEY`. Minting a token, an import and a check that decides are
recorded in the audit log (`docs.preview_token`, `docs.import`, `docs.check`).

### Check

A `verified` bundle is checked before the API lets a channel serve it. The check reads the bundle from this node's
cache, as the preview serves it: every page in the manifest opens, every link into its own version resolves (`href`
and `src` in page and sidebar HTML, the URLs in the page metadata; to a page, a redirect to a page, an asset or
`_search`), and its search index answers the probe query. Links to other versions, products or sites are skipped, and
fragments are not checked.

```sh
curl -X POST "https://<site>/api/v1/docs/bundles/<bundle_id>/check" -H "Authorization: Bearer <key>"
# {"bundle_id": "…", "state": "checked", "ran": true, "pages": 412, "links": 9120, "problems": [], "problem_count": 0}
```

Nothing found moves the bundle to `checked`; any problem moves it to `failed` (the first 20 problems are returned and
logged), and a failed bundle is never served or checked again: fix the docs and import a new bundle. Before the
crawl, the page count and total size must be within 10% of the bundle the channel of its version serves now; a bundle
outside that answers `409` and stays `verified`, so it can be checked again with `?force=true` once the change is
meant. A bundle that is not `verified` answers `409` (`checked` or `active` answers `200` with `"ran": false`). It
takes `publish_docs`. The check runs in the request, so a large bundle takes a few seconds.

### Activate and roll back

A checked bundle goes live on the channel of its own version (`<product>/<version_slug>`; its pages link there):

```sh
curl -X POST "https://<site>/api/v1/docs/bundles/<bundle_id>/activate" -H "Authorization: Bearer <key>" \
  -H "Content-Type: application/json" -d '{"latest": true}'
# {"bundle_id": "…", "product": "engine", "slug": "0-3", "activated": true, "probed_pages": 21}
```

The body is optional (`label`, `position`, `latest`, as for `vyasa docs activate`); the first activation creates the
channel. Only a `checked` bundle, or an `active` one (the roll-forward after a rollback), is served: any other state
answers `409`, as do a frozen channel and a bundle still being unpacked on this node (it is unpacked first, so a
channel never points at a bundle the node cannot serve). `"activated": false` means the channel already served it.
The bundle the channel served becomes its previous bundle, the last-good one.

Right after a switch the route probes the live channel on this node, as a visitor reaches it: the version root, up to
20 other pages (evenly spaced over the sorted page list, the same ones on a rerun) and one search for the first word
of the search corpus (its first document's title, else its headings, else its body; `noindex` pages and off-site
documents are passed over). Each must be routed to the new bundle and answer `200` (a page's body is not read,
whatever its size), the search with a search result holding at least one hit; an empty one is enough when the bundle
offers the search nothing (every page is `noindex` or its document off-site). When the probe fails, the channel goes
back to the bundle it served before (recorded as `docs.rollback` with the problems), `vyasa_docs_probe_failures_total`
counts it (alert `VyasaDocsProbeFailed`), and the route answers `409` with the problems found. The switch back happens
only while the channel still serves the probed bundle and no channel was written since the probe began (the channels'
counter, checked under the channel's lock), so it never undoes a later activation or rollback; a first activation has
no bundle to go back to and keeps serving, with the same `409` and alert. The switch back can also fail: the previous
bundle is not cached on this node and its unpack fails or is already running, the channel was frozen meanwhile, or the
database or disk errs. Then the failed bundle **stays active**, the route answers `409` saying "not switched back from
<bundle>: <reason>", no `docs.rollback` is recorded, and the alert still fires. A later activation can also land
between the probe's last read and the switch back: the switch back is then refused (it never moves a bundle it did not
probe), the failure is still counted, and the later bundle stays active. So before a manual rollback (below), read the
active bundle at `GET /api/v1/docs/status` and roll back only if it is still the bundle that failed and the channel is
not frozen: when a later bundle is active, the failed one is its previous bundle, and a rollback would put the failed
bundle back. A frozen channel refuses rollback and activation alike (`409`); it stays on the failed bundle until it is
unfrozen (there is no API for that yet: the `frozen` column of `docs_channels`). After a failed first activation there
is nothing to roll back to (`409`): activate another checked bundle for the channel, or fix the bundle and import and
activate a new one. A probe during which any channel changed (the channels' counter moved: another activation or
rollback, even two that restore the same pair, or a later activation that already replaced the bundle) is not judged:
`409`, nothing switched back, no alert. A settings-only call (the channel already serves the bundle, its label,
position or latest mark change) is recorded as `docs.activate` with the settings changed and purges the edge, without
a probe. Other nodes are watched through `GET /api/v1/docs/status`. `vyasa docs activate` is the operator's forced
path and runs no probe.

```sh
curl -X POST "https://<site>/api/v1/docs/channels/engine/0-3/rollback" -H "Authorization: Bearer <key>"
# {"product": "engine", "slug": "0-3", "active_bundle": "<last-good>", "previous_bundle": "<the one rolled away from>"}
vyasa docs rollback engine/0-3
```

A rollback swaps the channel's active and previous bundles in one transaction, so a second rollback is the
roll-forward. A channel with no previous bundle, or a frozen one, answers `409`. Both routes take `publish_docs`, are
recorded in the audit log (`docs.activate`, `docs.rollback`), and purge the whole edge cache when the channel
changed (`vyasa docs activate` and `vyasa docs rollback` too): every version's switcher links the others, and not
every CDN plan purges by prefix. The render cache follows the channels by itself.

### Status

`GET /api/v1/docs/status` (public, `no-store`) lists every channel with its active bundle, the bundle's commit and
page count, and this node's view of it: `unpacked`, `unpacking`, and `search` (`ready`, `building`, `missing` or
`failed`). A docs monitor tells a cold node (`unpacking: true`) from a broken one this way. Without `docs_bundles` it
answers `{"enabled": false, "channels": []}`.
