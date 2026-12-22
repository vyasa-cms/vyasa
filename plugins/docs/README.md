# vyasa-docs

Documentation sites for [Vyasa](https://github.com/vyasa-cms/vyasa). Point it
at a folder of Markdown in a GitHub repository and it keeps a **Docs**
section of your site in step with it: a sidebar that follows the folder
structure, a table of contents, previous and next links, breadcrumbs,
versions, search scoped to the docs, and a few documentation blocks (tabs,
steps, code groups, a parameters table, a file tree, callouts).

The pages are ordinary Vyasa entries of the `doc` content type, served at
`/docs/<path>`. They are read-only in the editor ("Synced from vyasa-docs.
Edit it at the source.", with an **Edit source** link) until someone presses
**Detach**; after that the importer never touches that page again.

## Install

From the marketplace (Admin, Plugins, Browse), or upload the `.vyplugin`
(see Building below). Enable it, then fill in the settings. Vyasa 0.3 or
newer is required (`min_host_api = 2`).

The plugin asks for these capabilities, and nothing else: `log:write`,
`kv:read`/`kv:write` (its own state), `entries:sync` and `db:publish:posts`
(to write and publish the pages), `net:fetch:api.github.com` and
`net:fetch:raw.githubusercontent.com` (to read the repository),
`tasks:extended` (a sync can run for up to a minute) and `assets:script`
(the small script for tabs, copy buttons and the contents highlight; pages
read correctly without it). The script is served on every page but only
touches the docs page body (the `docs-main` and `docs-content` sections):
code blocks and tables elsewhere are left as the theme draws them. A theme
that wants Copy buttons on other code blocks, such as blog posts, puts a
`data-docs-copy` attribute on their container. The scope follows the section ids of the
default `doc` layout: a site that renames `docs-main` or `docs-content` in
the layout editor adds `data-docs-copy` to keep the Copy buttons.

## Settings

| Setting | Meaning |
|---|---|
| Repository | `https://github.com/owner/name` |
| Branch | Default `main` |
| Folder | Default `docs`; leave empty to use the repository root. With Sections set and no Older versions, an empty Folder means no main tree: only the sections are imported |
| Token | A fine-grained token with Contents: read, for a private repository or a higher rate limit. Write-only: it is never shown again |
| Webhook secret | The key shared with the GitHub webhook (below). Write-only |
| Check every (minutes) | 5 to 1440, default 60. The webhook makes changes appear at once; polling is the safety net |
| Latest version | The label of the version served at `/docs`; empty for unversioned docs |
| Latest label | How the version switcher names it, default `Latest` |
| Older versions | One `label = folder` per line, for example `v1 = docs-v1` |
| Sections | One `slug = Title \| folder [@ ref] [\| repository]` per line, for example `sql = SQL reference \| reference/sql`. With a repository, for example `cli = Command line \| docs \| https://github.com/owner/cli`, the section is read from there instead of the main repository |
| Docs title | The breadcrumb root, default `Docs` |
| Search placeholder | Default `Search the docs` |

## Webhook

In the GitHub repository open Settings, Webhooks, Add webhook:

- Payload URL: `https://<your-site>/api/v1/plugin/vyasa-docs/webhook`
- Content type: `application/json`
- Secret: the same value as the plugin's **Webhook secret**
- Events: "Just the push event"

A section with its own repository needs the same webhook, with the same
secret, in that repository; without it, its changes arrive with the next
check. If a repository is renamed on GitHub, update its address in the
settings: pushes are matched by the address set there.

A delivery without a valid signature is answered `401` and does nothing. A
push to the configured branch queues a sync that runs within the minute;
other branches and other events are acknowledged without work.

## The Markdown dialect

Pages are CommonMark with tables, strikethrough, task lists and GitHub
alerts (`> [!NOTE]`, `[!TIP]`, `[!IMPORTANT]`, `[!WARNING]`, `[!CAUTION]`).
The first `# Heading` is the page title.

**Front matter** is a small subset of YAML between `---` fences, one
`key: value` per line (no nesting, no multi-line values): `title`,
`description` (the excerpt), `position` (also `order`, `sidebar_position`,
`weight`), `version`, `hide` (also `hidden`, `hide_from_nav`), `slug`,
`section` (also `group`: a sidebar heading above the page), `updated`
(also `last_updated`, `lastmod`). Unknown keys are ignored; a line that
cannot be read becomes a warning in the sync report.

**Order.** A folder is a node and its `index.md` (or `README.md`) is its
page. In a folder, names listed in `_meta.json` come first:

```json
{"pages": ["install", "configure"], "title": "Guides"}
```

or, as an ordered object with titles:

```json
{"install": "Install", "configure": {"title": "Configure", "hidden": true}}
```

then pages with a `position` (or a numeric file prefix such as `02-`), then
the rest by name.

**Components** are recognised at the start of a line, outside code fences:

```md
<Callout type="warning" title="Careful">This drops the table.</Callout>

<Tabs items={["npm", "pnpm"]}>
<Tab>

    npm install

</Tab>
<Tab>

    pnpm add

</Tab>
</Tabs>

<Steps>
<Step>

Install it.

</Step>
<Step>

Run it.

</Step>
</Steps>

<Params>
<Param name="timeout" type="number" default="30">Seconds to wait.</Param>
<Param name="url" type="string" required>Where to connect.</Param>
</Params>
```

A fence with `tree` as its info string becomes a file tree (two spaces per
level, a trailing `/` marks a folder, ` # note` adds a comment); consecutive
fences with the same `group="name"` become one code group with a tab each
(`title="..."` names the tab, else the language is used). A fence's language
is its info string up to the first comma or space, lowercased (```` ```rust,ignore ````
is Rust); a language made of anything but letters, digits, `-`, `+`, `#` and
`_` is shown as plain text.

## Versions

Two ways to keep old documentation online:

1. **A folder per version.** Set *Latest version* to `v3`, keep the current
   docs in `docs/`, and list `v2 = docs-v2` and `v1 = docs-v1` under *Older
   versions*. `/docs/guides/install` is the latest page and
   `/docs/v2/guides/install` the old one; an old page shows a banner linking
   to its counterpart and names that counterpart as its canonical address.
2. **A `version:` key in front matter.** A page with `version: v2` moves
   under that version's entry, keeping its relative path.

3. **A version from another branch or tag.** Add `@ ref` to a line under
   *Older versions*: `next = docs @ main` serves the `docs` folder of the
   `main` branch at `/docs/next/`, while `/docs` keeps following the
   plugin's branch (for example a release branch or tag). Pushes to that
   branch or tag reach the webhook like pushes to the main one, and each
   page's *Edit source* link points at its own ref. Up to 4 distinct refs.

Releasing v4 means setting *Latest version* to `v4` and adding `v3 =
docs-v3`; the next sync moves the pages.

## Sections

A section is a separate folder served under `/docs/<slug>/` with its own
sidebar, a breadcrumb that starts at the section title, and a search box
limited to it (`doc-section:<slug>`). Sections are single-version. Removing a
line trashes the section's pages on the next sync. If a repository's commit or
file list cannot be read, the sync stops before changing anything on the site;
a failure later while loading a page stops the run part way and the next run
carries on.

## Limits

512 KiB per page, nesting up to 8 levels, 12 versions. **Maximum docs pages**
(default 5000, from 100 up to 5000) bounds the documents one sync reads over
the main tree, every version and every section together; a sync that finds
more stops before it changes anything and names the setting. The sync status
(and `GET /api/v1/plugin/vyasa-docs/status`: `documents`, `max_pages`,
`near_limit`) warns from 80% of it. 5000 is the most a docs sidebar shows (the
host's tree limit, Vyasa 0.4.7), and also the most the importer was measured
to sync with a safe memory margin: one run peaks at about 12 MiB of the
guest's 64 MiB at 5,000 documents and about 24 MiB at 10,000. Images are
shown from public repositories only (their address is the raw file at the
commit). Footnotes and math are left as literal text.

## Troubleshooting

The Plugins page shows the `sync` task's last status and error.

- **Pages the site refused**: the site would not store a page as converted
  (the reason follows its path). It is imported as plain text, a generated
  section page without its overview, or left out with its child pages; the
  rest of the sync goes on. Fix the page and it imports as it is next sync.
- **404**: the repository, branch or folder is wrong, or the token cannot
  see the repository.
- **403**: GitHub's rate limit. Add a token (it raises the limit).
- **401**: the token is wrong or expired.
- A sync that cannot finish in one minute pauses and continues on the next
  run; nothing is lost.

## Building

```bash
./build.sh           # builds docs-component.wasm and records the source hash
./build.sh --check   # fails when the committed component is not built from these sources
VYASA_SIGNING_KEY=<author secret> ./package.sh   # packs and prints the sha-256
```

The marketplace package is always built from source by `package.sh`; the
committed component is a test fixture.

## Licence

MIT OR Apache-2.0.
