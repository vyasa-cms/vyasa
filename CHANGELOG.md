# Changelog

All notable changes are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
follows [semantic versioning](https://semver.org) as described in
[docs/VERSIONING.md](docs/VERSIONING.md).

## [Unreleased]

### Added
- The writing and search repair assistants have their entries in the admin, shown where `VYASA_CMS_ASSISTANT=true`. In the editor, the "Suggested edits" panel asks for an edit of the selected blocks, or writes or continues at the cursor; "Suggest repairs" sits with the search preview, and the post list asks for repairs of up to 20 posts at once. Each request ends in a proposal to review.
- Import cleanup (API only, off by default; turn it on with `VYASA_CMS_IMPORT_CLEANUP=true`): `POST /api/v1/posts/{id}/import-cleanup` repairs an imported entry (fake headings, typed lists, loose code, old shortcodes, links to the old site, a missing excerpt and `alt` texts) and puts the result in one proposal to review. The text model says what to repair and Vyasa makes the change; the entry is written only when the proposal is accepted. See [docs/IMPORT.md](docs/IMPORT.md).
- The WordPress importer keeps the original HTML of each post and page it imports, with what the converter could not place, so an imported entry can be checked against it. Read it with `GET /api/v1/posts/{id}/import-source` and remove it with `DELETE` on the same address when the cleanup is done; whoever may edit the entry may do both.
- Ask this site (off by default; Settings > Assistants): people who can edit posts can ask `POST /api/v1/ask` a question and get an answer from the site's public pages, with links to them. Answers have a daily cap (`ask_site_day_cap_usd`, $1 unless set) next to the monthly one, and a limit per address; past a cap the reply holds search results. The question goes to the AI provider the site chose and is not stored. See docs/AI-MODELS.md.
- Content freshness (API only, off by default; turn it on with `VYASA_CMS_FRESHNESS=true`): `POST /api/v1/posts/{id}/freshness` compares a post with the facts sheet (the `facts_sheet` option) and puts the corrections in one proposal to review, each citing its source and the day it was checked. Values no entry covers are listed to check by hand. No model and no network.
- `POST /api/v1/social-cards/draft` draws the active theme's social card from a title and an optional subtitle and returns the PNG. It refuses text the card would cut, answers 429 while another draft is being drawn, and publishes nothing.
- Writing assistant (API only, off by default; turn it on with `VYASA_CMS_ASSISTANT=true`): ask for a draft, rewrite, shorten, expand, continue or fix of some blocks of a post. The answer is a proposal to review; the post is not written. An edit that drops a link, media, form, pattern or code block, adds a form, pattern, plugin or code block, or adds an address nobody wrote, is refused. A post has one request running at a time.
- Answer-engine assistant (behind the same `VYASA_CMS_ASSISTANT` flag; button in the SEO panel, "AI answer engines"): it writes the parts of an entry that answer engines quote and that are missing: a direct answer at the top, questions with answers, and the line for `llms.txt`. Every text names the blocks it comes from, and the panel shows them beside it. The answer is one proposal, accepted or rejected as a whole. When the entry does not answer its own title, you get the reason and no proposal. Entries in languages written without spaces are not supported yet.
- Accessibility assistant (behind the same `VYASA_CMS_ASSISTANT` flag; card "Accessibility" beside the editor): the card lists the skipped heading levels, vague links, tables without a header row and images without alt text of the saved entry. **Propose fixes** answers each one with a repair or with the reason why there is none, old and new side by side. The repairs are one proposal; the entry changes only when you accept it. No link address changes, and an image nothing on the page speaks of gets no invented alt text: where a vision model is set up, a button describes it into the open entry for you to check and save.
- `ai-eval replay DIR` replays recorded writing, SEO, answer-engine, audit, docs sync and analytics briefs offline.
- An entry can have its own text for `llms.txt` (SEO panel, "AI answer engines"). It replaces the excerpt there and nowhere else; without one the excerpt is used as before.
- A group block with the role `faq` marks its Details blocks as the entry's questions and answers.
- A picture can be marked as decorative and a table as a layout table, in the editor and in the blocks API. A screen reader then skips the picture and reads the table as plain text, and the accessibility checks stop asking for alt text or a header row. A picture with alt text, or a table with a header row, cannot have the mark.
- Plain-language admin (API only, off by default; turn it on with `VYASA_CMS_ASSISTANT=true`): ask for a change in your own words with `POST /api/v1/admin-plans`, for example "pin the sports day post". The answer is a preview of what would change, a question, or a refusal. It finds only what you may see, and nothing changes before you accept the preview; a change that cannot be undone needs a second confirmation. An API key cannot ask or accept, and one person can ask 10 times in 10 minutes (migration 0066).
- Search repair assistant (API only, behind the same `VYASA_CMS_ASSISTANT` flag): ask it to repair a post's search title, search description and internal links. The answer is a proposal to review. It keeps the words of the post as they are (the proposal can change image `alt` texts and heading levels), links only to posts a signed-out reader can open (checked again when you accept), and refuses a title or description that is too long or already used.
- `ai-eval replay DIR` also replays recorded answer-engine briefs.
- `ai-eval import FILE` scores the import-cleanup set with no model: the guard breaches and missed repairs of a brief left as imported.
- `ai-eval freshness FILE` runs a set of freshness briefs through the site's own rules, with no model, and reports the outdated values found, the guard breaches and the unsourced values listed.
- `ai-eval --task seo` runs the SEO briefs through the code the site runs, and reports guard
  breaches and the clean briefs apart.

### Changed
- A page has at most one `FAQPage` in its structured data. The entry's questions and the questions of the FAQ sections on the page go into it together; before, each FAQ section wrote its own next to the entry's.
- Import cleanup asks for an excerpt of at most 160 characters (was 300).
- The minimum supported Rust version is 1.98 (was 1.97): wasmtime 52, which runs plugins, needs it. The pinned toolchain stays 1.99.
- Updated dependencies: wasmtime and wasmtime-wasi 52, tokio 1.55, zip 9.10, zstd 0.14.6, the admin's npm packages and the Cloudflare deploy's wrangler.
- Search: the words of HTML blocks are now searchable (an entry is indexed again when it is next saved).

### Fixed
- Docs "On this page" table of contents: headings containing inline formatting (emphasis, strong text, strikethrough, or links), HTML entities, or inline code no longer show raw tags or double-escaped entities; inline formatting tags are stripped, entities are decoded once, only paired `<code>…</code>` spans render as code, and unpaired `<code>` or other tags stay plain text.
- WordPress and HTML import: content the converter used to lose or change is kept (headings and rules inside lists and tables, stray text in nested lists, links on pictures that point to another host, a player's fallback links); what no block can hold stays as an HTML block. A picture in kept HTML whose address the site cannot show loses that address, and the import warns about it.
- How-to structured data: the steps inside a Timed block are included while its window is open and left out once it has closed, as on the page.

## [0.4.10] - 2026-12-25

### Security
- The site address test (setup, and the site address in the settings) checks every redirect like the server's other guarded requests. In every release up to 0.4.9, a public address could redirect it, so that the server sent a GET request to an `http` or `https` address on its own network. Only somebody with the setup token or the right to change options can start the test, and it reports only whether the address reaches the site.
- `ammonia` 4.2.7 (RUSTSEC-2026-0716: the address in a MathML `<set href>` was not checked as a URL). Vyasa's own rules allow neither `<math>` nor `<set>`, so its pages were not affected.
- `wasmtime` 51.0.2 in the plugin runtime (RUSTSEC-2026-0692, RUSTSEC-2026-0693). The first is in the Winch compiler, which Vyasa does not build; the second could make the host panic when WebAssembly garbage collection runs on another thread.
- Admin build: `semver` 6.3.2 and 7.8.6 or later (GHSA-rfgr-cjwv-66j6, slow matching of a crafted version range). Only the tools that build the admin use it.

### Added
- Theme `themes-starter/community`: a dark, reading-first theme for a community site (daily brief timeline, staff articles, house rules, events, newsletter signup) with its fonts bundled and no third-party requests. It is not installed automatically.
- Watched feeds: the server can poll RSS, Atom and JSON feeds, arXiv API queries and the releases feeds of GitHub repositories, and stores new links in a suggestion queue (migration 0063). A suggestion is never shown to visitors and never becomes content by itself. Requests go through the guard for public addresses, are conditional, and are limited to 2 MB and 15 seconds; arXiv queries are paced as arXiv asks. There is no screen for feeds or suggestions yet, so without a row in `newsroom_feed_sources` nothing is polled.
- Proposals: a suggested change to a post, page, term or setting is stored for review and written only when a person accepts it. New admin page **Proposals** and `/api/v1/proposals` routes (migration 0061). An accept is refused when the target changed after the proposal was made; a rejection keeps the proposal and its reason. Nothing creates proposals on its own yet.
- `ai-eval replay DIR` replays recorded writing, SEO, audit, docs sync and analytics briefs offline.
- Docs plugin 0.1.20: a section can name its own GitHub repository (`slug = Title | folder | https://github.com/owner/name`); its pages, images and edit links come from there, and pushes to it start a sync.

### Changed
- Admin: the core of plain-language admin is in the tree: a closed list of 15 site changes (status, schedule, pin, categories and tags, comments), the check of a plan against the rights of the user, and a preview that names every item that changes. It writes nothing, and no route or page uses it yet.
- Admin: a checked plan can be stored and carried out (migration 0065). Nothing changes before its owner accepts it. The accept checks the rights, every named item and open editors again, and then makes the changes one by one through the same calls as a change by hand, with an audit entry for each; before each one it reads the owner's session and rights again, and whether somebody else has changed or opened the item; the first failure stops the run and the result names what was changed, what failed and what was not tried. A run also stops when a change cannot be written to the audit log. A planned publish time is the moment the preview showed, also when the site's time zone changes afterwards. A plan can be accepted for one hour and is deleted after 30 days. No route or page uses it yet.
- Search: `/api/v1/search`, the docs search and the Markdown mirror of an entry share their rules with a new internal module that searches and reads only what a visitor who is not signed in can open (posts, pages and docs in one list). Search answers are unchanged, and no route is added.
- AI: the core of "Ask this site" is in the tree: it answers a question only from the site's public pages, and names the pages it read. No route or block uses it yet.
- The page composer follows the `ai_harness` option (Settings > AI "Agent harness"), as Theme Studio does: with `sarathi` it runs on Sarathi, calling the registry's primary text model with native tool use, and must `look` at the rendered page after its last edit before it may finish. A site that already set the option to `sarathi` for Theme Studio switches its page composer too. The default, `vyasa`, is unchanged, and so is the response.
- AI: the core of the stale-facts finder is in the tree: it compares a post with a sheet of current versions, prices, dates and names, and proposes an edit or a line to check. It uses rules only, and no route or page uses it yet.
- Forms that ask for confirmation: each held entry keeps its own confirmation link, so a second entry from the same address no longer replaces the first. The mail says when the entry was sent, and the page behind its link shows the entry's answers before it is confirmed or deleted. Form confirmation mails have their own limit of three an hour per address, apart from registration mails.

### Fixed
- Privacy tools: exporting a person's data now includes their newsletter subscription, and erasing them now deletes it. Both queried a table that does not exist and ignored the error, so the export left the subscription out and erasure reported 0 and kept the address. If you erased someone who had subscribed, run the erasure for that address again.
- Timed blocks: the Markdown mirror of an entry, `llms-full.txt` and an excerpt or description taken from the entry's text now follow the block's window, as the page does. The site search no longer finds a closed block's words, and finds an opened block's; text sent to AI features leaves closed blocks out. No page, mirror or `llms-full.txt` is cached, by the server or by a CDN (`edge_cache_seconds`), past the next time such a block opens or closes.
- Footnotes: an entry whose footnotes block holds notes can be saved; it was refused as a block that takes no children. A button group accepts timed blocks that hold buttons, and still refuses anything else in them.
- Docs search: a document whose address is not on this site no longer takes the place of a result. The check after a switch reports an answer that is not a search result as a problem, and a page whose HTML file is missing is reported instead of being indexed.
- Search index: after a failed write that could not be undone (the disk went away), the next write opens the index again instead of failing until a restart.
- The demo site's banner in the admin is readable: its text was white on pale yellow.
- Content types: deleting a field, or changing what search may show of a type, no longer times out (504) when the type has many entries or the disk is busy. The search index is written once per 200 entries instead of once per entry, which also makes a rebuild faster.
- Search index: an entry marked `seo_noindex` no longer makes the index look behind, which rebuilt it at every start and showed it as behind in site health.
- Plugins: `delete-entry` marks the managed entry explicitly as plugin-deleted (separate from `source_hash`, and cleared on any Admin status change; migration 0060), and `put-entry`/`delete-entry` serialize per `(plugin, key)` with a transaction-scoped advisory lock. A key the plugin deleted and later puts again with the same hash (including an empty hash) comes back out of the trash, while an entry an author trashed (or restored and re-trashed) in Admin stays in the trash until its source changes.
- Search and derived excerpts: `blocks_to_text` now strips inline HTML tags (`<code>`, `<em>`, links) and decodes entities from block text rather than leaving raw tags in fallback excerpts, and `search.html` renders `post.excerpt` consistently with `index.html` and `archive.html` instead of double-escaping it when a hit falls back to the excerpt (for example a title-only match).
- Edge cache invalidation: post lifecycle events now also purge live pages whose layout holds a `latest-posts` or `collection` listing block (including inside nested containers) instead of leaving composed listing pages such as `/blog` stale until their edge TTL expires, while paginated `?page=` responses of the home index and composed entry pages omit `s-maxage` so their later pages are not held at the edge (paginated archive pages keep it).
- Docs plugin 0.1.20: a push that arrives while a sync runs is imported by the next run instead of being forgotten when the sync ends, and GitHub's etag is kept only beside the commit it was given for, so an unimported commit can no longer be answered "not modified".
- `/llms.txt` and `/llms-full.txt` list up to 5,000 entries in total, over every public type (pages, then posts, then custom types), instead of the newest 500. A list that is cut short says so and points at `/sitemap.xml`, without calling the sitemap complete.
- Adding a category or tag to many entries at once no longer replaces an entry's list of terms: a failed read cannot empty it any more, and a term that somebody else adds at the same moment stays. An entry or a term that does not exist is reported as not found.
- In-body `image` and `gallery` blocks now build `srcset` from the image's stored derivatives up to 1,280 px wide instead of emitting a fixed 320w/768w/1280w list, so narrow uploads and unresized formats do not advertise nonexistent `variant=medium` or `variant=large` candidates.

## [0.4.9] - 2026-12-11

### Security
- WordPress importer: an imported account now gets a random 256-bit password from the operating system's generator. Builds made from source with the `importer` feature before this release gave imported accounts guessable passwords: if you imported a WordPress site with one, reset the passwords of the imported accounts (or ask their owners to use the password reset).
- WordPress importer: `--media-url` must be https, also through redirects (an https address that redirects to http is refused); a fetched file over the media upload limit is refused instead of being read into memory whole, and at most four fetched files wait in memory to be stored.
- The Docker image's base images (rust, node, debian) are pinned by digest; Dependabot moves the digests after a 7-day cooldown.
- serde_json 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659) in the host, the docs plugin, the plugin SDK template and the examples.
- Security checks in CI: an OSV scan of every lockfile fails on a high, critical or unscored finding; every advisory exception has a reason and an expiry date (`osv-scanner.toml`); CodeQL analyses the TypeScript and JavaScript; GitHub Actions are pinned by commit SHA; a draft pull request runs no CI job and stays red. `rustix` is updated to 1.1.6.
- deploy/cloudflare: wrangler 4.172.1 (lockfile only), which brings ws 8.23.1 (GHSA-37g9-w4hg-h9qr, memory exhaustion through unbounded pong replies; the OSV gate fails on ws 8.21.0).
- lettre 0.11.26 (RUSTSEC-2026-0665, RUSTSEC-2026-0666, RUSTSEC-2026-0667, RUSTSEC-2026-0668, RUSTSEC-2026-0669) for the mail jobs: SMTP command and header injection through line breaks, a path traversal in the file transport, a quadratic line-ending conversion and predictable MIME boundaries on wasm32.

### Added
- Release binaries and the Docker image carry `vyasa import wp` (WordPress) and `vyasa import json` (Vyasa archive); both were left out of release builds before. The WordPress importer reads a Postgres copy of the WordPress database (pgloader's defaults): it keeps publication and comment dates, attaches categories and tags, keeps reply threads and fetches attachments by their upload path. A second run stores no file twice, a category or tag whose slug already exists is reused, and pingbacks, trackbacks and comments on posts that are not imported are left out (the summary counts the last). New docs page: [Importing content](docs/IMPORT.md).
- Forms can hold each entry until its sender confirms by email (double opt-in). A held entry stays out of the
  inbox, the CSV and the unread counts. The confirmation mail's links (`/form/confirm`, `/form/delete`) open a page
  with a button, so a mail scanner that fetches them changes nothing; one confirms the entry and one deletes it. One
  address gets at most three confirmation mails an hour (the registration budget); past it the form answers as
  usual and sends nothing. The owner is mailed only after the click, with the form's name, the count of confirmed
  entries and an admin link, never the answers. A `consent` field kind (required, stored with its time under
  `<key>_consent_at`, optional privacy link), `?held=true` on the submissions listing, and a forms docs page. Every
  form's email fields now refuse lists and angle brackets, newsletter sign-up included.
- `POST /form` answers JSON to a request that sends `Accept: application/json`: `{ok, message, field_errors}` with 200, 422 for a wrong or missing answer (`field_errors` maps the input's `name` to its problem, so a script can show it beside the field), 413, 429 (the form rate limit, with `Retry-After`), 500 or 503 (newsletter not set up). A site theme's script can then send a form in place. Without that header the confirmation page is the no-JavaScript fallback, unchanged but for two texts: a defined form whose submission cannot be stored now says "Something went wrong on our side" instead of showing the database error, and a defined form's refusal of a wrong or missing answer no longer starts with `validation failed:` (the page reads "Topic is required — go back and try again.").
- `vyasa-docs-build` (`crates/docs-build`, its own workspace): builds a versioned docs bundle (format `vyasa-docs-bundle/2`) from a docs folder at a git ref with the docs plugin's importer and Vyasa's block renderer: pages, navigation, a search corpus, assets, redirects and a manifest, as a reproducible `.tar.zst`. The build fails on broken links, clock- or plugin-dependent blocks, missing images and the size limits. Format reference: `docs/DOCS-BUNDLES.md`; a reusable CI action is in `.github/actions/docs-bundle`.
- Docs bundles, read path (`docs_bundles = true` / `VYASA_DOCS_BUNDLES=true`, default off): `/docs/<product>/<slug>/…` is served from a prebuilt `vyasa-docs-bundle/2` unpacked in the docs cache (`docs_cache_dir`), by the channel that points at it in `docs_channels`; a product or version with no active channel falls through to the site as before. `vyasa docs activate <product>/<slug> <bundle_id> [--archive <file.tar.zst>] [--label] [--position] [--latest]` points a channel at a bundle, creating the channel on first use; a frozen channel refuses. With `--archive` the bundle is unpacked with every check and its archive stored in the media storage, where every node fetches it; without it the bundle must already be unpacked on the node and its archive already in storage, or the command fails before the channel is created. A bundled page is drawn in the active theme's new built-in `page-docs.html` (overridable) with the sidebar of its section, a version switcher and older-version banner built from the channels (canonical to the latest version's page), breadcrumbs, contents, pager and edit link, through the render cache with a strong ETag and `304`. `/docs/<product>/<slug>/_search?q=` searches a version (or every version with `all=1`) over a Tantivy index each node builds from the bundle's `search/docs.jsonl` after the unpack, as a themed page or as JSON (`format=json`); `GET /api/v1/docs/status` shows per channel the active bundle, commit, page count and whether this node has it unpacked, is unpacking it and has its search index. Import, verify and rollback follow in the write path.
- Docs bundles, import: `vyasa docs import <url> --sha256 <hex>` fetches a `vyasa-docs-bundle/2` from a release URL below a `VYASA_DOCS_RELEASE_PREFIXES` prefix (`docs_release_prefixes`, `https://<host>/<path>/`, default none, so imports are refused), through the guarded client with every redirect checked and the body capped at 512 MiB; checks its sha256 and its manifest, stores it as `docs-bundles/<bundle_id>.tar.zst` in the media storage and records it as `uploaded`. A bundle already held is left as it is.
- Docs bundles, import over HTTP: `POST /api/v1/docs/bundles` (`{url, sha256}`), the same import for a deploy step's API key, behind the new `publish_docs` capability (administrators only by default; never on the self-registration role); `201` new, `200` already held, `404` while `docs_bundles` is off.

### Changed
- Theme Studio on the Sarathi harness (`ai_harness = sarathi`) runs a model ladder by default: the cheapest registered text model priced below the default model runs first, and the default model runs from the unchanged draft only when that result fails the site's rules or changes nothing without saying the site already does it. An escalated request is billed for both runs. Settings > AI "Try a cheaper model first" (option `ai_ladder`) turns it off. A chain with one model, or no cheaper priced one, runs as before.
- Sarathi runs on an Anthropic model use the prompt cache, and Theme Studio checks its own draft before it finishes.
- Plugin runtime: `wasmtime` and `wasmtime-wasi` 50.0.4 -> 51.0.1 together (they share a major). No host code change; the plugin tests pass on it. `serde` 1.0.229, which was yanked, -> 1.0.230.
- Public pages link what they load from the site so it can be cached: a theme's bundled fonts and pictures as
  `/theme-assets/<path>?v=<hash>` (in the page, the theme stylesheet and the shared stylesheet), the components script as
  `/theme-assets/components.js?v=<hash>` and the custom stylesheet as `/custom.css?v=<hash>` (a hash of the served,
  namespaced rules, so a release that changes the namespacing gives a new URL). Each answers
  `Cache-Control: public, max-age=31536000, immutable` for its current hash and keeps the short policy for a plain URL or
  an old hash. Themes need no change: the URLs are rewritten on the finished page.
- A site with no custom CSS no longer links `/custom.css`, a render-blocking request for an empty file on every page.
- A plugin's stylesheet is linked only on pages that show one of its blocks or sections. A plugin whose page-HTML,
  content or comment filter has changed what it was given since it was loaded, or that declares no block or section,
  keeps it on every page. Plugin scripts are unchanged.
- The `latest-posts` block loads its first picture at once (`loading="eager" fetchpriority="high"`), with `width` and
  `height` when the media library knows them, and a `srcset` with `sizes` for a 366 px card. The `srcset` names only
  the renditions the upload has, with their real widths, up to 768 px (a phone never gets more than the single 768 px
  picture it got before). Listing cards (`p.image`) give templates the same `srcset` and `sizes`.
- `/api/v1/media/{id}/raw?variant=<name>` that has to serve the original (the rendition is not made yet, failed, or
  does not exist for that upload) answers `Cache-Control: public, max-age=300`, not `immutable`, so the original is not
  kept under the rendition's URL for a year.
- Changing a bundled file of the active theme (the studio's file routes) relinks every page with the file's new
  version and a new theme stylesheet URL; the stylesheet a page links is always served (a page rendered before the
  change, or kept by an edge cache, gets the current stylesheet under `public, max-age=60`).
- Rate limiting: requests carrying `Authorization: Bearer vy_...` on `/api/v1/` (outside `/api/v1/plugin/`) and `/api/graphql` get a separate `api-key` bucket (600/min per address) so automation does not exhaust the 60/min `write` bucket; strict path rules (`auth`, `form`), non-API routes, `Access::Public` REST endpoints, and `/api/graphql` requests whose key does not resolve keep their ordinary per-address limits.

### Fixed
- Docs: the sidebar tree of a hierarchical type reads navigation rows only, and requests that miss the tree cache together wait for one build. A 1,300-page docs site held about 60 MiB per build and rebuilt once per concurrent request after the cache expired; in a 300-URL crawl at concurrency 8 resident memory drops from 758 MiB to about 375 MiB. A tree built while it is invalidated is not cached, and the trees are dropped before any page is purged.
- The sitemap lists a custom type's archive at the address that serves it, the type's URL base (`/docs` for a `doc` type whose base is `docs`), not its slug (`/doc`, which answered 404). A hierarchical type's archive, which redirects to its first page, and an archive whose address a page holds are left out. The archive page's canonical address and pagination links use the base too.
- Media: uploading the same SVG twice returns the library's copy instead of storing a second one. The duplicate check compared the bytes as sent, but an SVG is stored sanitised, so the two never matched.
- Render cache: publishing a post now drops the cached single pages too, not only archives and search. A page that lists posts through a latest-posts or collection block (a `/blog` page) kept its cached copy without the new post for up to the cache's 5-minute TTL; a scheduled post was missing from such a list after it went out.
- Render cache: a post event now drops the cached home page, its later pages and home searches. The site stores each page under its key plus the request's origin and plugin epoch, so the exact-key purge of the home page matched nothing, and `/?page=2` and `/?s=` were keyed outside the theme's namespace; all three stayed until the TTL.
- Themes: a packaged theme whose templates include or extend one another now passes the install check. Templates that include or extend themselves, directly or indirectly, or nest very deeply are refused with a message.
- Themes: a theme that overrides `base.html` and keeps the built-in `components.js` script tag no longer needs a signature for that tag. Any other script still does.
- AI usage rows (`ai_logs.cost_usd`, the usage page and the month cap) price Anthropic prompt-cache reads at a tenth of the input price and cache writes at 1.25 times it, instead of the full input price. Other providers' cached input stays at the full input price (their discounts differ by model). A structured reply the server could not use is recorded with what the provider billed for it on registry models too.

## [0.4.8] - 2026-12-04

### Security
- Admin: `dompurify` 3.4.17 -> 3.5.1 (GHSA-hrxw-jjj6-2g2j, high; GHSA-qm7q-q8h9-jg8q, moderate; via `monaco-editor`; lockfile override only).
- Plugin runtime: `wasmtime` 50.0.3 -> 50.0.4 with its `cranelift` 0.137.4 and `wiggle` crates (RUSTSEC-2026-0633 to RUSTSEC-2026-0648; patch release in the 50.x line, no API change).
- Admin build tooling: `cross-spawn` 7.1.0 -> 7.1.2 (GHSA-w3gc-668g-rf8f, high; via `eslint`; lockfile override only).
- Dependencies: `pin-project-lite` 0.2.19 and `sha2` 0.11.3 replace yanked releases.

### Added
- Docs plugin 0.1.19: a "Maximum docs pages" setting (default 5,000, from 100 to 5,000) replaces the fixed 5,000-document cap of a sync. The refusal names the setting, and the sync status line in the plugin settings warns from 80% of the limit; `GET /api/v1/plugin/vyasa-docs/status` adds `documents`, `max_pages` and `near_limit`. The ceiling is both the host's docs sidebar limit (5,000 tree nodes) and the largest measured sync inside a quarter of the guest's 64 MiB (5,000 documents peak at about 12 MiB per run; 10,000 at about 24 MiB, past that margin).

### Fixed
- Plugins: `put-entry`'s `seo-json` is the entry's whole set of plugin SEO keys. On an update, a key it leaves out (`canonical-path`, `noindex`, `title`, `description`) is removed from the entry, so a docs version that is released stops being `noindex` (it stayed out of search, the sitemap and the llms files for good) and a page that stops pointing elsewhere loses its old canonical. Other meta is kept.
- Docs plugin 0.1.19: releasing a docs version (taking it out of "Unreleased versions") rewrites its pages and its generated root without `noindex`. The flag was not part of a page's hash, so an unchanged page kept it.
- `llms.txt` and `llms-full.txt` leave out entries marked `noindex` (`seo_noindex`), as the site's own search already did, so a hidden docs page, a page of an unreleased docs version or a near-empty group page is no longer offered to models. They also leave out an entry whose canonical is another page (an older docs version), by the sitemap's rule, so `llms-full.txt` no longer carries every older version's text beside the latest.
- Docs plugin 0.1.19: the generated product page of `product/version` sections (`/docs/engine`, which only holds the versions and is kept out of the sidebar) is marked `noindex`, and so is a generated page of an unreleased version, as that version's pages already were. Version and section roots stay indexed. The first sync after the upgrade plans the same commit again and writes only those pages, not every page.
- Creating an entry of a hierarchical type (a docs page) no longer reads the whole live tree of the type: the depth check walks only the parent's ancestors and the default position reads only the siblings' top position (both on the existing `posts_parent_position_idx`). A sync creating pages in a 2,600-entry tree read the whole tree once per page.
- Site options are read from a cache instead of the database on every lookup (the most frequent query on a public page): a request's first option read costs one query, the rest none. The cache is checked against a counter that a trigger on the `options` table bumps on every write, by any instance or tool (migration `0056_options_version`), so a request sees every option write committed before its first option read; a request that sees a lower counter than the cache (a database restored to an earlier point) reads the database. A restore with triggers disabled needs the instances restarted, or any option saved. It does not rely on the cross-instance events, which a transaction pooler does not deliver. Jobs and other work outside a request read the database as before.
- Saving a hierarchical entry (a docs page) with the slug, parent and position it already has no longer reads and checks the type's whole tree; a docs sync re-puts every page that way.
- `db.statement_timeout_secs` (`VYASA_DB__STATEMENT_TIMEOUT_SECS`, default 30, `0` = off): PostgreSQL cancels a statement on a pooled connection after that long, so a runaway query frees its connection instead of holding one of the pool's few. Vyasa sends it as the `statement_timeout` startup parameter. A pooler that refuses it (PgBouncer, so Neon's pooled URL) gets a warning and a pool without it; set `ALTER ROLE <role> SET statement_timeout = '30s'` there. Migrations open a connection of their own with the limit off (no `SET` on a pooled session).
- Saving a plugin's settings, a plugin trap, or the admin re-reading a plugin's settings form no longer compiles the plugin again: the host keeps each plugin's compiled component (by the sha-256 of its artifact) and the reload only links it. Every compile of the docs plugin left about 10 MiB with the allocator, so a site grew with each save or trap until a 512 MiB limit killed it (12 cores, 30 settings saves: 108 -> 247 MiB anonymous before, 102 -> 128 MiB now). An upgrade still compiles its new bytes.
- The container image sets `MALLOC_ARENA_MAX=2`: glibc keeps up to eight malloc arenas per core and memory freed in one stays with it (80 MiB instead of 108 MiB at start with the docs plugin; 124 MiB instead of 237 MiB after 20 plugin reloads, before the fix above). For a systemd unit, set `Environment=MALLOC_ARENA_MAX=2`.

## [0.4.7] - 2026-11-30

### Security
- `curve25519-dalek` 5.0.0 -> 5.1.0 (RUSTSEC-2026-0620: wrong results from the AVX-512 backend; lockfile only).

### Added
- Themes: entry templates get the entry's headings as `toc` (each with `level`, `anchor` and `text`, with the same `#vy-h-N` anchors the content's headings carry), so a theme can draw an "on this page" list outside the content. It is empty on pages that render no entry.
- `ai-eval` (developer tool, `crates/ai-eval`, not published): runs both agent harnesses on a Theme Studio brief set with an offline renderer, and records each run's cost, steps and proposal under spend caps. A dry run unless `--live`.
- The Sarathi harness can run a model without native tool calls, one JSON step at a time, and reports each call's prompt-cache write and read.
- The `ai_harness` option (`vyasa`, the default, or `sarathi`) picks the agent harness a site's AI surfaces run on, read per request, so both run side by side without a restart. On Sarathi the registry's primary model is called with native tool use; usage rows, budget caps, the step list and the proposal stay as on Vyasa's own loop. In Theme Studio a Sarathi run must state its criteria with a `plan` tool and render the page with `look` after its last edit before it may finish; a finish without that is sent back to the model, and after three refusals the run ends as out of steps: the author is told the run stopped, and the model's unchecked claim is not shown as the answer.
- `csp_cloudflare_web_analytics` (`VYASA_CSP_CLOUDFLARE_WEB_ANALYTICS=true`, default off): adds `https://static.cloudflareinsights.com` to the Content-Security-Policy `script-src`, so the beacon of Cloudflare's automatic Web Analytics setup is not blocked. It covers the edge-injected tag only; the manual snippet reports to `cloudflareinsights.com`, which `default-src 'self'` still blocks. `script-src` stays `'self'` unless it is set.

### Fixed
- Plugins: each host import has its own time bound: reads 5 s, writes 10 s, outbound requests, mail and model calls 30 s (model calls outside a render used to wait for the provider's own timeout), each capped to end half a second before the call's wall ceiling. An import past it returns `host-call-timeout: <import> took longer than N s` (or `N ms`) to the plugin, an error it can handle with that half second, instead of the call running on into its wall ceiling and trapping; with less than that left an import is not started and returns `host-call-timeout` at once. A write cut off at the bound may or may not have been applied, as the message says.
- Plugins: `put-entry` has no time bound of its own: its create path is several statements, and a cut between them left a page with no managed row, which the retry duplicated at `<slug>-2`. A slow one runs until it returns, and the call's wall ceiling then stops the call.
- Plugins: time a call spends waiting in host imports is not charged to the plugin's own time budget, also when the import lowers its reply into the plugin (a string or list result) or grows its memory; `call-budget-ms` answers the same budget. Only the wall ceiling (8 s past the budget, a minute for extended tasks) bounds the waiting.
- Plugin sections: a blank render is the section's last good copy, so a later failure of the same section shows nothing rather than older HTML.
- Plugin tasks: an extended task (the docs sync) never runs twice at once. Its claim made it due again a minute later even while the previous run was still waiting in a slow host call, which outlives the run's deadline because the deadline is checked only when the plugin's code runs again. Runs piled up, each holding a database connection, until every call into the plugin waited on the pool and trapped. A skipped run is logged.
- Plugins: a trap's reason starts with its kind (`interrupt`, `all fuel consumed`), so the 500 characters the plugins page keeps no longer cut it off behind the backtrace.
- Plugins: a plugin keeps its scheduled tasks when an upgrade, an enable or a settings save cannot read its schedule (a slow or failed `register-schedule` call). The tasks used to be dropped and their rows deleted, so the docs sync stopped until the next restart. A claimed task that has no declaration is now logged as a warning, not at debug level.
- Hierarchical types: an entry whose parent is in the trash (an orphan) and the entries under it keep their URLs when a write recomputes paths, such as a move or a rename elsewhere in the tree. 0.4.6 let such writes through, but rebuilt the orphan subtree's paths as if it were at the root.
- Docs plugin 0.1.18: a sync run ends well inside the host's one-minute limit when the database is slow. The run kept a fixed 12-second reserve, so on a busy site one slow page write could end past the limit; the host then trapped the run as the write returned (`cabi_realloc` under `put_entry`), and three such runs in ten minutes turned the plugin off (live, 2026-11-29). A run now starts a request, write or delete only while there is room for two more as slow as the slowest it has seen. This holds for the simpler form written after a refused page too: it starts only with that room; otherwise the page is left due (`sync/simpler-due`) and the next run writes the simpler form first, without offering the refused full form again, so a slow refusal cannot stop every run at the same page.
- Docs plugin 0.1.18: one sync run at a time. A run takes a lease in the plugin's store (`sync/lease`, three minutes) and gives it back when it ends; a run that finds another's lease does nothing. Before host 0.4.7 the host started the task every minute even while the last run was still in a host call, and the runs piled up on the database. A run that outlived its lease gives it back only if it is still its own, and a lease further ahead than three minutes (a clock stepped back) counts as lapsed.
- Docs plugin 0.1.18: a GitHub push webhook reads only the pushed ref and commit. It parsed the whole body into a JSON tree, which for a push of thousands of files (a body of megabytes) took several times its size in the plugin's 64 MiB; a 1 MB push now holds under 64 KiB.
- Docs plugin 0.1.18: tests hold the plugin's memory to a share of the guest's 64 MiB: every scheduled run of a 3,000-page sync (three versions of 1,000 pages) under 16 MiB, and every docs section on a 3,000-page tree under 8 MiB. Measured: 8.1 MiB and 2.0 MiB at most.
- Docs plugin 0.1.17: a request to GitHub that fails at the connection (the host's `request failed: ...` or `read failed: ...`, such as a kept-alive connection GitHub closed) is sent once more before the sync run fails. One dropped connection used to fail the whole run.
- Docs plugin 0.1.17: a docs section renders a large site well inside the host's 2-second limit for a page render. The plugin built a JSON tree of the whole published tree (every version, every page and its fields) for each section of each page, about six times per page view; on a 2,600-page site a render ran past the limit three times in ten minutes and the host switched the plugin off. The payload is now read once into typed values that skip what no section uses, only the page's own version (and the top level) is indexed, and the contents list no longer asks the host for the tree. The plugin keeps its function names, so a trap's backtrace is readable.
- AI usage is recorded: every model call's row in the usage log was refused by the database (a stray backslash in the insert), so the AI usage page stayed empty, its recent-calls list failed, and neither the monthly AI budget nor the daily image-generation limit ever saw any spend. A failed usage write is now logged as an error.
- `GET /api/v1/redirects` pages: `limit` (1 to 500, default 500) and `offset`, with the total in the `x-total-count` header. It returned the newest 500 and nothing else, so a site with more redirects could not list its older ones.
- Plugins: deleting a managed page that is already in the trash spends no write quota and adds no audit row. A docs sync that resumes its prune after a stop deletes the same pages again, and each repeat counted as a write.
- Plugin sections: a section whose plugin replies with nothing (for example a table of contents on a page without headings) renders as nothing. It used to leave an `unresolved plugin section` comment in the page, the same marker as a broken section, so a page looked broken in its source when it was not. A section whose render fails is now logged with the plugin's reason.
- Plugins: a page render that runs out of time or fuel (a plugin section, a filter point or a plugin block, all on the 2-second ordinary limit) no longer counts toward switching the plugin off. Three slow renders in ten minutes, easy on a busy site, disabled the plugin for every page, so a site could lose a plugin's sidebar and search for no fault of the plugin. The plugin is evicted and shown as degraded with the reason; a trap that means broken code still switches it off.
- Plugins: a plugin a trap switched off keeps `errored` and the trap's cause on the plugins page. A failed action's `degraded` report, written a moment later, used to overwrite both, so the page said "degraded" for a plugin that was no longer running. A `degraded` mark now never replaces `errored` or `disabled`.
- Plugin quotas: a plugin enabled, disabled or reinstalled at the same moment as one of its calls could keep its grants cached without its name, so its `VYASA_PLUGIN_QUOTAS` override stopped applying until the next change or a restart. The name and the grants are now cached and dropped together.
- Claude models that refuse a forced tool call (`claude-sonnet-5-5`, `claude-opus-5-5`, the Fable and Mythos 5.1 and 5.2 models) work on Vyasa's own agent loop and assistants: they are asked to call the result tool instead of being made to, where every request used to be answered with a 400.
- OpenAI's reasoning models (`gpt-5` and the `o` series) can be used on Vyasa's own agent loop and assistants: requests to OpenAI send `max_completion_tokens`, not `max_tokens`, which those models refuse. Other OpenAI-compatible servers are sent `max_tokens` as before.
- Docs plugin 0.1.16: a fenced code block's language is the part of its info string before the first comma or space, lowercased: ```` ```rust,ignore ```` is Rust code. Vyasa 0.4.6 validates code languages, and refused every page with such a fence (`invalid code language "rust,ignore"`), which stopped the whole sync. A language the host would refuse anyway (for example `{.rust}`) is plain text.
- Docs plugin 0.1.16: a page the site refuses no longer stops the sync. It is imported as plain text (its Markdown in one code block), a generated section page without its overview, or, if the site refuses that too, left out with its child pages; the sync goes on and finishes. The status line on the settings page lists each such page with the reason (the first five, then a count), the public status counts them as `refused_pages`, and a page leaves the list once it imports as it is. Storage faults and quota pauses stop a run as before.
- Docs plugin 0.1.16: a page the site refused outright is not read or offered again by later runs of the same sync (a new commit, new settings or "Sync now" try it again), and the pages under a refused section are listed without being read, so a large import with refused pages still finishes. A page imported as plain text is listed before it is written, so a run paused by the write quota right after it still names it. The list is kept under the key-value store's 64 KiB (at most 100 pages; the status line says "or more" past that; a page in its plain-text form that did not fit is listed again once the list has room), and a run that pauses before it reaches the pages keeps the last list. Code fences with line-highlight syntax such as ```` ```js{1,3} ```` keep their language. A page imported before 0.1.16 keeps its code language until its source changes.
- Docs plugin 0.1.17: a page in its plain-text form that a full problems list left out is listed by the same run once the list has room, even when that room is made after the run passed the page; it no longer waits for the next commit, settings change or "Sync now".
- Docs plugin 0.1.17: "Sync now" tries each page imported in its plain-text form (or a section imported as a list of its pages) once more, so a page the site accepts after a host upgrade is imported in full. Before, the plain-text form read as unchanged and was kept.
- Docs plugin 0.1.17: a sync no longer outlasts the host's deadline after the docs folder changes. Trashing the pages of the old folder (up to 500 a run) checked only the number of writes, never the clock, so on a busy site the run was interrupted at the one-minute limit with nothing saved; the next run started over, and three such interruptions in ten minutes turned the plugin off. Each delete and each page write now waits for the next run once the run's time is up, and the place in the list of pages to trash is saved when the run stops and every 50 deletes.
- Docs plugin 0.1.17: a docs section with nothing to show (the contents of a page without headings, the version banner on the latest version, any docs section on a page that is not a doc) replies empty instead of returning the request. The host still writes an `unresolved plugin section` comment for an empty reply, as for an unchanged one; a host that renders an empty reply as nothing (a separate host change) will leave no comment.
- The sitemap leaves out an entry that is marked noindex or whose canonical (by the rule the page head uses) points at a different address, so a docs plugin's older versions and `next` are no longer advertised to crawlers.
- A plugin section whose render fails (a trap or a timeout) serves its last good HTML for that post and settings instead of an empty hole. The copy is kept per plugin, kind, post, studio-preview flag and settings, bounded to 8 MiB, and dropped when the plugin's sections are.

## [0.4.6] - 2026-11-27

### Changed
- The declared minimum supported Rust version is 1.97 (was 1.85, which no longer built: the plugin host's wasmtime needs 1.97); the pinned toolchain stays 1.99. CI checks that the workspace builds on 1.97.

### Fixed
- Hierarchical types: one entry whose parent is in the trash (or gone) no longer stops every write to its type. The tree check refused any change while such an orphan existed anywhere, so a docs sync that had trashed a group before moving its pages failed every run with `entry … has a parent (…) that is not in this type` and imported nothing. An orphan now counts as a root, as the tree view already showed it; a write that would create one (a move to a missing parent, a restore under a trashed parent) is still refused, and an entry whose parent and slug do not change keeps its stored path.
- Plugin quotas: writes, fetches, fetched bytes and model calls are counted per call budget too, like reads. A page render or hook that ran while the plugin's extended task was going got the task's larger limits and spent the same counters; it now keeps the ordinary limits on its own counters, and the task keeps its whole budget.
- Plugin quotas: an over-quota `fetch`, `fetch-with` or `ai-complete` returns `quota-exceeded`, as reads and writes do, instead of `capability-denied` (or `byte quota exceeded` for the fetched-bytes quota), so a task pauses instead of treating it as a missing grant. The audit row says which budget ran out. While an extended task runs, a plugin can make 20 model calls a minute on the ordinary budget and 20 on the task's (`task_ai_calls` lowers the task's share).
- Plugin quotas: fetched bytes keep the plugin's `VYASA_PLUGIN_QUOTAS` override when the plugin is enabled, disabled or reinstalled while a fetch is downloading. The override is matched by the plugin's name, which that change dropped from the cache, so the bytes were checked against the default limit.
- Docs plugin 0.1.15: a site with a main tree and three sections of about 680 documents each (2,672 in all) never imported one: the importer refused more than 2,000 documents in one sync before any write, every minute, with `pages: 0`. The cap is 5,000 documents now (over the main tree and every section together); each run is still limited by its request and write budgets.
- Docs plugin 0.1.15: a site made only of sections (Folder empty, no older versions) no longer lists the whole repository root as a main tree beside them, which imported every section's documents a second time.
- Docs plugin 0.1.15: an import that takes several runs no longer uses up GitHub's 60 calls an hour on a site without a token. Each run asked for every branch and tag head in full, and listed again every folder of more than about 600 documents (its listing, over 64 KiB, was refused by the key-value store). Now each head is fetched once and later runs ask with its etag (a 304 is free), and a listing keeps only its documents, split across values below 64 KiB, so later runs of the same commit list nothing and the import is not stopped part way by `GitHub rate limit or permission problem (403)`.
- A docs sidebar's `context.tree` holds up to 5,000 nodes, not 2,000, to match the docs plugin's 5,000-page import: on a site with several docs versions (about 2,700 pages) the sidebar left out the pages past the 2,000th.
- A plugin that errored or was disabled no longer costs a full `plugins` query per section, block or filter on every page: the host remembers the refusal for a minute (enable, disable and install clear it at once) and logs it once a minute, where it used to fail each render with nothing in the log.

## [0.4.5] - 2026-11-26

### Fixed
- Docs plugin 0.1.14: its script no longer reaches outside the docs page body. It added a Copy button (and `position: relative`) to every `<pre>` on the site and wrapped every table under `<main>` in a scrolling box with status pills, so a theme's own code panels on non-docs pages (a home page's `pre.code`) showed a second Copy control and the theme's room for it. The copy buttons and table wrapping now apply only inside the `docs-main` and `docs-content` sections, or inside an element a theme marks with `data-docs-copy` (to keep them on, say, blog posts), and the `.docs-copy` rule is scoped there too (with no added specificity, so theme overrides still apply).
- Docs plugin 0.1.14: a page whose name is one long token (`functions/tuple-sketch-summary-integer`) no longer makes a phone scroll sideways: the previous/next links shrink and break the name anywhere, and stack on narrow screens; the page title, breadcrumbs and sidebar links break long names the same way.
- Docs plugin 0.1.13: a sync the host throttles pauses and carries on, instead of starting over. A key-value read refused for the per-minute quota used to look like a missing key, so a busy minute made the importer forget its scan cache and its progress, fetch every page again and never finish (on a site of three docs versions it stayed at `pages: 0`). Refused reads and writes now stop the run where it is (`paused at the host's per-minute quota`), the task skips a minute whose own bookkeeping it cannot read, and the status keeps its page count.
- Plugin quotas: a call over its per-minute quota returns `quota-exceeded`, apart from `capability-denied` for a missing grant. An extended task (a scheduled sync) counts its reads apart from the plugin's page renders, against 3,000 a minute, so renders can no longer spend a sync's budget. A read refused for the quota writes one audit row a minute per plugin, not one per call. Every host read (`get-option`, `get-post`, `query-posts`, `kv-get`, `kv-list`) counts on its own call's budget. Plugins that matched `capability-denied` to detect throttling should match `quota-exceeded` instead.

### Added
- `VYASA_PLUGIN_QUOTAS` (`plugin_quotas`): the operator raises or lowers a plugin's per-minute limits by name, e.g. `vyasa-docs:task_reads=20000,reads=1200;*:writes=200` (`reads`, `fetches`, `bytes`, `writes`, `ai_calls`; `task_` for the extended-task budget; `*` for every plugin). A malformed value stops the server at start.

## [0.4.4] - 2026-11-24

### Fixed
- Docs plugin 0.1.12: the sidebar, pager and breadcrumbs no longer scan the whole page tree for every node (a quadratic walk). On a site with several docs versions (about 3,000 pages) a section render ran past the plugin's time limit and the repeated traps disabled the plugin. The tree is indexed once per render.
- A plugin's settings form shows what the plugin declares now, not what it declared when it loaded: the docs plugin's "Last sync" line was frozen at server start. `GET /api/v1/plugins/{id}/form` asks the plugin again; the admin uses it on open, after a save and every minute. Re-reading the form never counts against the plugin: a time or fuel trap there drops the cached instance, keeps the form from load and records no strike.

### Added
- Social cards: a theme can declare a `[social_card]` layout (background PNG, font, title and label boxes, post types), and with the new `social_cards` setting on (Settings → Advanced, shown when the active theme has a valid layout) an entry of those types with no image of its own gets a generated 1200×630 PNG as its `og:image`, with `og:image:width`, `og:image:height` and `og:image:alt`. Cards are served from `/_card/{id}-{key}.png`; the key changes with the title, label, theme version and the theme's card files, so a stale URL redirects to the current one. At most two cards render at once; rendered cards are cached in memory (`VYASA_SOCIAL_CARD_CACHE_BYTES`, 32 MiB by default) and purged at the edge when their entry changes. Drafts, password-protected entries and non-public post types get no card. `GET /api/v1/social-cards` reports whether the active theme can draw them, and names any post type in the layout the site does not have (a notice: cards stay on); activating such a theme names them too. The starter docs theme has a layout for docs pages.
- The plugin detail view shows the plugin's status and its scheduled tasks (interval, last run, last error), and says that a turned-off plugin's settings come back when it is on.
- Archive templates can draw blog cards: each entry in `posts` carries `image` (the featured media's URL, width, height and alt, or none), `sticky`, `iso_date` and its `terms`; `featured` lists the pinned entries and `categories` lists the categories with an entry count and archive URL.
- Entry pages of flat post types get `newer`, `older` (the neighbouring published entries of the same type and language) and `related` (up to three entries sharing the most terms, newest first). Publishing or changing an entry drops the cached pages of its neighbours and related entries only, not every page.

## [0.4.3] - 2026-11-22

### Fixed
- Search finds text in tables, code blocks and quotes, not only paragraphs and headings: a config key in a reference table or an error class in a code block now matches (docs QA-W-4). The AI assist text is unchanged. An existing index keeps its old bodies until it is rebuilt: run `vyasa search reindex` (or `POST /api/v1/search/reindex`, or Site health → Rebuild index) after upgrading.
- A plugin refresh keeps the plugin's scheduled tasks declared until the new declarations replace them, and a task that was claimed but has no declaration is skipped instead of run on the ordinary budget.
- A plugin call that runs past its time or fuel limit (an epoch-deadline or fuel trap) no longer disables the plugin for good on the first occurrence: it is marked degraded and stays enabled, and the third such trap within ten minutes disables it as before. A busy server (a deploy publishing pages while a sync runs) could trap a healthy plugin once and take its pages down until an administrator re-enabled it. Any trap now records its reason on the Plugins page; before, a disabled plugin showed no cause. A settings save (or a restart) that a plugin refuses now leaves it degraded and serving on its previous settings, not errored: an errored plugin refuses every later call, so the next settings save could not heal it, and the docs import of a staging deploy left vyasa-docs off until an administrator re-enabled it.

- A page (About, Subscribe, a docs page) is no longer described as an article: it gets `og:type website`, a `WebPage` JSON-LD block and no `article:*` dates.
- `article:modified_time` and `dateModified` are never earlier than the publication time (a scheduled post is saved before it goes out).
- Each menu `<nav>` has an accessible name: the block's `label` setting, else the menu's slug.

### Added
- `GET /llms-full.txt`: every readable entry's Markdown in one file (the same set as `llms.txt`, each body inline), so a model reads the whole site in one fetch. `llms-full` is now a reserved type slug.
- A theme's `font_faces` entries take optional `weight`, `style` and `display`, printed as `font-weight`, `font-style` and `font-display` in the `@font-face` rule. Two files of one family (400 and 700, roman and italic) are no longer reported as a duplicate.

### Added

- A theme may bundle `assets/manifest/site.webmanifest`; it is served as `application/manifest+json` under `/theme-assets/manifest/` and linked from every page head.

### Fixed

- A page description taken from an excerpt or `seo_description` never carries markup (a hand-written excerpt with inline HTML left a half tag in `<meta name="description">`).
- Newest and Oldest order by publication time, so the `latest-posts` block lists the most recently published entry first; a draft sorts by its creation time.
- `put-entry`: an entry whose `source-hash` is unchanged but whose stored status is `draft` while `published` is asked (or the reverse) now has its status repaired (`updated`) instead of answering `unchanged`; `scheduled`, `private` and `trash` entries are left alone. A root left in draft by an earlier sync kept the docs tree empty.

### Security
- Dependencies: lettre 0.11.24 (SMTP STARTTLS, dot-stuffing and header-handling advisories) and wasmtime / wasmtime-wasi 50.0.3 (plugin host advisories).

## [0.4.2] - 2026-11-13

### Fixed
- An upgrade clears a plugin's errored status, and a per-minute quota refusal while applying its settings leaves the plugin degraded instead of errored (#115).
- A docs entry has one canonical address: a trailing slash or a dotted version segment (`/docs/app/0.2/`) answers with a 301 to the stored address (#117).
- `ammonia` 4.2.5 and `quinn-udp` 0.5.16, for RUSTSEC-2026-0533 and RUSTSEC-2026-0538 (#118).
- Docs plugin 0.1.6: re-applying unchanged settings (every site deploy) no longer writes the settings key, and a refused write with settings already stored no longer fails `init`. A deploy right after a sync used to hit the per-minute write quota and leave the plugin errored.
- Docs plugin 0.1.5: a site of over 600 pages synced never finished, because the importer read one key-value entry per page and the host allows 600 reads a minute even in an extended task. The scan cache is now a few packed entries (about ten reads a run) and is saved however a run ends, so a cut-short run resumes.

### Added
- The contact path of `POST /form` keeps every other posted field (`company`, `role`, a `wants_contact` checkbox ...) in the submission, at most 20 fields of 1000 characters, and Admin submissions lists them; `GET /api/v1/audience/submissions` returns them as `data` (#119).
- Docs plugin 0.1.4: a section slug may be `product/version` (`app/2.0`), served at `/docs/app/2.0/` with its own sidebar and search scope; a hidden `product` root is generated when no section of that name exists.

## [0.4.1] - 2026-11-10

### Fixed

- The release workflow builds the macOS arm64 binary on `macos-15`; GitHub
  retired the `macos-14` runner image, so the 0.4.0 binaries and GitHub
  release were never published. 0.4.1 has the same code as 0.4.0.

## [0.4.0] - 2026-11-10

### Added

- A theme can place the "Made with Vyasa" credit itself: `"credit": "theme"` in
  `layout.json` plus `{{ vyasa.credit_html | safe }}` in its footer template.
  The engine then skips its own line (no duplicate) but still adds it if the
  rendered page has none. See docs/THEMES.md.
- Media storage is configurable from the admin: Settings → Delivery →
  Media storage takes an S3-compatible bucket (R2, S3, MinIO), tests the
  connection, and switches new uploads to it without a restart. The keys
  are sealed with `VYASA_SECRET_KEY`; `VYASA_STORAGE__*` in the
  environment still wins and makes the page read-only. Files uploaded
  before a switch keep serving from where they are; "Move existing
  files" copies them across as a resumable background job. New routes:
  `GET`/`PUT /api/v1/media/storage`, `POST /api/v1/media/storage/test`,
  `POST /api/v1/media/storage/migrate`.
- The Cloudflare package passes the R2 keys only when both secrets are
  set, so a site can start on the container's disk and move to R2 from
  the admin.
- vyasa-docs: a version can be read from another branch or tag
  (`next = docs @ main`), so the unreleased docs can be served at
  `/docs/next/` beside the latest release. The webhook accepts pushes to
  those refs.
- `discourage_indexing` site option (Settings > Advanced) for staging sites:
  `robots.txt` answers `Disallow: /` and every response carries
  `X-Robots-Tag: noindex, nofollow`. Off by default.
- SVG uploads (logos, icons) in the media library. Each file is rewritten through an allow-list sanitiser before it is stored: scripts, `foreignObject`, styles, images, animation, event handlers and every reference that leaves the file are removed, and a file with a DOCTYPE or a root other than `<svg>` is refused. `.svgz` stays refused. SVGs are served with `Content-Security-Policy: default-src 'none'; sandbox` and `nosniff`.
- `color_scheme` site option (`system`, `light`, `dark`; Settings > Advanced): the scheme first-time visitors see. `light`/`dark` set `data-theme` on `<html>`; a visitor's own toggle still wins, and `system` (default) follows the device.
- Built-in colour-scheme toggle: every page links `/theme-assets/theme-toggle.js` in `<head>`. It applies the visitor's stored choice before first paint (no flash), and any element with `data-vy-theme-toggle` switches light/dark and remembers it (`localStorage` key `vy-theme`). Works under `script-src 'self'`; themes only add the button.

## [0.3.5] - 2026-10-24

### Changed

- Search runs on tantivy 0.27; existing indexes are read as they are.
- Feeds are parsed with feed-rs 3.
- `docs/theme-token-schema.json` is JSON Schema 2020-12 (`$defs`, plain
  `$ref`) instead of draft-07, from schemars 1.

### Security

- zod 4.6.7 in the admin build tooling (memory exhaustion on oversized
  input; build-time only).

## [0.3.4] - 2026-10-22

### Added

- The `latest-posts` section takes `"paginate": true`: on a page that lists
  posts, `?page=2` shows the next `count` and the list links to newer and
  older pages. A blog index page is no longer stuck at 20 posts.

### Fixed

- A post card with no author shows only its date, without a leading ` · `.
- Logs carry colour codes only when a terminal reads them; under systemd
  they arrived as `ESC[32m` noise in the journal and in log viewers.
- Docs plugin 0.1.3: after an upgrade that changes how pages are imported,
  the next sync rewrites them even when the repository has no new commit.
  0.1.2's changes reached existing sites only with the next push.

### Security

- dompurify 3.4.17 in the admin build (GHSA-cg2g-xh64-v4q7,
  GHSA-mrv2-3pqr-j5jr); tokio 1.54.1 and ctutils 0.4.5
  (RUSTSEC-2026-0385, RUSTSEC-2026-0386).

## [0.3.3] - 2026-10-21

### Fixed

- Site search leaves out entries marked `noindex`, as search engines do.
- Indexed text is the words a reader sees: inline markup (`<code>`, links,
  `&amp;`) no longer shows in search snippets.
- Docs plugin 0.1.2: a hidden folder hides everything in it, and hidden pages
  are marked `noindex`, so they stay out of the sidebar, the pager and
  search while keeping their addresses. The next sync rewrites every page.

## [0.3.2] - 2026-10-21

### Fixed

- A plugin installed or enabled on a running site has its scheduled tasks at
  once. Before, they were only recorded at the next restart, so the Docs
  plugin installed from the marketplace never synced until then. Disabling a
  plugin drops its tasks.
- Docs plugin 0.1.1: documentation reads well on a phone. The layout keeps a
  single gutter whatever the theme's section padding, wide tables and code
  scroll inside their box, long inline code wraps, an empty version banner
  leaves no gap, and the order is search, pages, contents, then the page.
  Each page shows its title as a heading, and the page drawer is labelled
  "Pages".

### Security

- rustls-webpki 0.103.16 and webpki-roots / webpki-root-certs 1.0.10
  (RUSTSEC-2026-0381, RUSTSEC-2026-0382, RUSTSEC-2026-0383); vite 8.3.4 in
  the admin build (launch-editor advisories).

## [0.3.1] - 2026-10-20

### Security

- A new marketplace signing key is compiled in as the live key; the two
  earlier keys stay trusted, so every package they signed still installs.
  Packages signed only with the new key (the first is the Docs plugin's
  listing) need 0.3.1 or later.
- wasmtime 49.0.4 (RUSTSEC-2026-0378, RUSTSEC-2026-0379).

## [0.3.0] - 2026-10-19

Documentation sites. Entries of a content type can now form a tree with
nested addresses, each post type can have its own page layout, search can be
scoped to a type or a term, and plugins gain what a content-syncing plugin
needs. The first such plugin, `vyasa-docs`, turns a folder of Markdown in a
GitHub repository into a documentation site with a sidebar, contents, pager,
versions and search.

### Added

- Hierarchical content types: entries can have a parent and an order
  (`parent_id`, `position`), nest to eight levels, and live at
  `/<base>/<path/to/entry>`. A tree view with drag and drop in the admin;
  `GET`/`PUT /api/v1/post-types/{type}/tree`; `parent`, `children` and
  `postTree` in GraphQL. Plugins declare `hierarchical` and a URL `base`;
  administrators tick "Hierarchical" on a content type.
- A layout tree per post type: `layout.json` may carry `types.<slug>`, and a
  plugin can supply a default tree for its own type.
- Search scopes: `type` and `term` on `GET /api/v1/search`, the GraphQL
  `search` field and `/search`.
- Plugin host: `fetch-with` (request headers, any status), managed entries
  (`put-entry`, `list-managed`, `delete-entry`; read-only in the editor until
  detached), `now-ms`, `call-budget-ms`, the capabilities `entries:sync` and
  `tasks:extended`, a one-minute budget for tasks that declare it, `secret`
  settings fields, extra forwarded request headers for plugin routes, fields
  declared by plugin post types, section `context`, child slots for plugin
  blocks, schema-driven block forms in the editor.
- `min_host_api` is now enforced: Vyasa 0.3 provides host API 2.
- The `vyasa-docs` plugin (`plugins/docs/`): documentation sites imported
  from a GitHub repository. See [docs/DOCS-SITES.md](docs/DOCS-SITES.md).
- Nested entries carry `BreadcrumbList` structured data.

### Changed

- Plugin HTML is sanitised with a wider allowlist (`id` prefixed `pl-`,
  `role`, `aria-*`, `data-*`, `nav`, `details`, `button` that never submits,
  a GET `form` to this site). Links may keep the `rel` values `prev`,
  `next`, `nofollow`, `ugc`, `sponsored` and `external`; `noopener
  noreferrer` is always added.
- The full-text index gains a field. On the first start of 0.3 the index is
  rebuilt automatically; search answers from the database for those seconds.
- Publishing an entry of a hierarchical type refreshes every cached page of
  that type, so sidebars stay current.

### Migrations

- `0053_hierarchy.sql` and `0054_managed_entries.sql`; forward-only. Back up
  before upgrading.

### Security

- ammonia 4.2.4 (RUSTSEC-2026-0373) and zip 9 (RUSTSEC-2026-0367, -0368,
  -0369). zip 8 remains only in the build script of `utoipa-swagger-ui`,
  which does not use the affected extraction code.

## [0.2.1] - 2026-10-15

### Added

- Every theme's footer now ends with a small "Made with Vyasa" link
  (`<p class="vy-credit">`). It is on by default and is switched off with
  the new `footer_credit` option, or under Settings > Advanced > "Show
  'Made with Vyasa' in the footer".

## [0.2.0] - 2026-10-08

Vyasa runs well on container platforms. Cloudflare Containers, Fly.io,
Railway, Render and Kubernetes get a working site from the official image
and environment variables alone; see "Container platforms" in
[docs/DEPLOYMENT.md](docs/DEPLOYMENT.md#container-platforms).

### Added

- `PORT` is honoured when `VYASA_BIND_ADDR` is unset, and `DATABASE_URL`
  when `VYASA_DATABASE_URL` is unset; Vyasa's own names always win.
- `VYASA_ADMIN_EMAIL` and `VYASA_ADMIN_PASSWORD` create the first
  administrator at boot when the users table is empty, exactly as
  `vyasa admin create` does, and mark setup done. Users already present
  or only one variable set is a warning; a weak password stops the boot.
- `GET /healthz` (liveness) and `GET /readyz` (readiness: database
  reachable, no migration pending) outside `/api/v1`, unauthenticated.
- `run_dir` / `VYASA_RUN_DIR` (default `.run`) for the setup token; the
  image sets `/tmp/vyasa-run`, so it runs with a
  read-only root filesystem and a tmpfs on `/tmp`. `scripts/smoke-readonly.sh`
  boots the image that way in CI, with media in object storage.
- `deploy/cloudflare`, `deploy/fly`, `deploy/kubernetes`, `deploy/railway`
  and `deploy/render`: one page and config per platform. Cloudflare and
  Fly were run live before this release, Kubernetes on a kind cluster;
  Railway and Render are templates following the same contract.
- `vyasa update apply` had its first real run, 0.1.0 → 0.2.0.

### Changed

- The image no longer declares `VOLUME`s for media and the index; mount
  volumes there yourself (the compose file does) or use object storage.
  The setup token inside the container is at `/tmp/vyasa-run/setup-token`.
- The docs now say what the code has done since 0.1.0: `serve` applies
  pending migrations at boot under the migrator's lock.

## [0.1.0] - 2026-10-05

The first public release: an AI-native content management system in one
server binary plus PostgreSQL. Content is stored as structured blocks,
themes are data compiled to CSS with sandboxed templates, plugins are
WebAssembly components that can only do what they declare, and every
install browses the official marketplace and update channel out of the
box. Linux (x86_64, arm64) and macOS (arm64) archives, a multi-arch
container image, and the quick start in the README.

Since the second release candidate:

- `curl -fsSL https://vyasa.site/install.sh | sh` installs the release
  for your platform (checksum verified) into `~/vyasa` and puts `vyasa`
  on your `PATH`; the one source is `install.sh` in this repository.
- The website moved to its own repository, [vyasa-cms/website](https://github.com/vyasa-cms/website); it still builds its docs from `docs/` here.
- Testing a site address (`/setup/verify-url` and the setup wizard's site
  step) only fetches public addresses, through the same guard as link
  checks and plugin fetches. A loopback or private address is reported as
  local and untested (`local`, `site_url_local`) instead of unreachable.
- Dependencies moved to their current majors: sqlx 0.9, wasmtime 49,
  zip 8, ed25519-dalek 3 and html5ever 0.40; the admin builds with vite 8,
  vitest 5 and TypeScript 6.
- The official marketplace (marketplace.vyasa.site) and update channel
  (updates.vyasa.site) are built in, trusted through keys compiled into
  the binary. The `registry_url`, `registry_trusted_keys`,
  `update_channel_url` and `update_trusted_keys` options and the setup
  wizard's updates step are gone; operators can mirror or switch either
  source off in `vyasa.toml`. **Upgrade note:** stored values of those
  options are deleted (migration 52).
- A theme carrying script must be signed to be uploaded by hand.
  `vyasa theme pack` builds and signs one. `plugin_trusted_keys` is now
  `package_trusted_keys` (the old name still works).
- Marketplace plugins are checked against the author key in their
  listing, so sites no longer need each author's key.

## [0.1.0-rc.2] - 2026-10-03

Second release candidate.

- Demo mode (`VYASA_DEMO__ENABLED`) for running a public sandbox, and a
  ready-made demo stack in `deploy/demo/`.
- The project website and documentation in `website/`.
- Upload endpoints describe their file field in the API reference.
- The release smoke test pulls every image it needs.

## [0.1.0-rc.1] - 2026-10-02

First release candidate of the first public release: Linux and macOS
archives, a container image and the quick start, for testing before 0.1.0.

