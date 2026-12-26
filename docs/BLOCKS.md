# Block wire format

The contract between the editor and the server. Every post's `content` is a
`BlockDocument`:

```json
{ "schema_version": 1, "blocks": [ { "kind": "…", "attrs": { … }, "children": [ … ] } ] }
```

`kind` picks the block type, `attrs` carries its properties, `children` holds
nested blocks for container kinds (omitted in responses when empty). The
server validates this shape in `crates/core/src/block/validate.rs` and
renders it in `crates/themes/src/renderer/blocks.rs`; the admin's copy is
`admin/src/components/editor/blocks.ts`. Those three files must agree on the
attribute names below — they once did not, and lists rendered empty while
buttons could not be saved.

Unknown attribute keys are preserved by the validator and ignored by the
renderer, so a plugin or a future editor can carry extra data without a
schema bump. Changing the meaning of a listed attribute needs one.

## Inline rich text

Fields marked *inline* hold an HTML string limited to the tags in
`vyasa_core::block::INLINE_TAGS`:

```
a b i em strong code br s del ins u mark sub sup
```

`a` keeps `href` and `title` only. The renderer sanitises with ammonia using
exactly this list, the WordPress importer filters to it, and the canvas
editor offers exactly the marks that map onto it (`b`→`strong`, `i`→`em`,
`del`→`s`, `ins`→`u`). Validation rejects `<script`, `<iframe`, `<style`,
`javascript:` and `onerror=` early; sanitisation at render is the security
boundary.

## Kinds

Required attributes are marked **(required)**; the validator rejects a block
without them.

### Text

| kind | attrs | children |
|---|---|---|
| `paragraph` | `text` inline | — |
| `heading` | `level` **(required)** 2–6 (the post title is the page's H1), `text` **(required)** inline | — |
| `list` | `ordered` bool (default false) | one child per item, each with `text` inline. A `list` child is a nested list and renders inside the item before it. |
| `quote` | `text` inline, `citation` inline (visible attribution), `cite` URL (the HTML `cite` attribute) | — |
| `code` | `code` **(required)** plain text, `language` identifier or null | — |
| `table` | `rows` **(required)** `string[][]` of inline cells, `header` `string[]` of inline cells (omit for no header row), `caption` inline, `layout` `true` (only without a header row) | — |

### Media

Media blocks need either `url` (absolute `http(s)://` or root-relative `/…`,
which is how the library serves files: `/api/v1/media/{id}/raw`) or a numeric
`mediaId`. The renderer turns `mediaId` into that same library path.

| kind | attrs | children |
|---|---|---|
| `image` | `url`/`mediaId`, `alt`, `caption` inline, `decorative` `true` (only without `alt`) | — |
| `gallery` | `caption` inline | `image` blocks only |
| `video` | `url`/`mediaId`, `caption` inline | — |
| `audio` | `url`/`mediaId`, `caption` inline | — |
| `file` | `url`/`mediaId`, `caption` inline — the link text; falls back to the file name, then "Download" | — |
| `cover` | `url`/`mediaId`, `text` inline (overlay) | any |
| `media_text` | `url`/`mediaId`, `alt`, `text` inline, `decorative` `true` (only without `alt`) | any |

An image without `alt` and a table without `header` are usually unfinished
work, and the accessibility checks report them. Two marks say that the author
meant it: `decorative: true` for a picture that adds nothing to the text, and
`layout: true` for a table that only arranges content. A mark is `true` or left
out, and a block with the mark and the field it speaks for is refused. A
`layout` table is rendered with `role="presentation"`, so a screen reader reads
its cells as plain text. A decorative image keeps its empty `alt`.

### Layout

| kind | attrs | children |
|---|---|---|
| `group`, `row`, `columns`, `grid` | `caption` inline; `group` also `role`: `faq` | any |
| `buttons` | — | `button` blocks only, also inside a `timed` block |
| `button` | `label` **(required)** inline, `href` **(required)** http(s), root-relative, `#anchor` or `mailto:` | — |
| `details` | `summary` inline | any |
| `separator` | — | — |
| `page_break` | — | — |

A `group` with the role `faq` holds an entry's questions: each `details` in
it is one, its `summary` the question and its children the answer. They go
into the page's structured data, together with the questions of any FAQ
section, as a single `FAQPage`. A `details` outside such a group is only
something to unfold, unless the entry's schema type is "FAQ", which makes
every `details` a question.

### Special

| kind | attrs | children |
|---|---|---|
| `footnotes` | — | one child per note, each with `text` inline |
| `embed` | `url` **(required)** | — |
| `html` | `html` **(required)** — sanitised at render with a wider allowlist (no scripts, styles or handlers) | — |

### Structure (phase 72)

| kind | attrs | children | notes |
|---|---|---|---|
| `toc` | `depth` 2..6 (default 3) | — | Renders the document's headings as a list of anchors; nothing when there are none. |
| `callout` | `tone` note\|tip\|warning\|danger, `title` (inline HTML) | blocks | A tinted aside with a left rule in the tone's colour. |
| `timed` | `from`, `until` (RFC 3339) | blocks | Rendered only inside the window; nothing at all outside it. A cached page, a CDN's copy and the site search follow the window too. |

## Legacy shapes

An earlier admin build wrote `items`/`style` on lists, `images` on galleries,
`text`/`url` on buttons, `fileName` on files and `has_header` on tables.
`normalizeBlocks` in the admin rewrites those on load; nothing on the server
reads them. No production content was written in those shapes, so there is
no migration.

## Editors

Both admin editors read and write this format directly — the canvas
(`admin/src/components/editor/canvas/`) through a ProseMirror document it
serialises on every change, the classic form editor through per-kind fields.
Kinds the canvas does not model natively travel through it untouched.

## Plugin blocks (0.3)

A block whose `kind` is `namespace/name` is a plugin's. It may have
`children`, which the plugin places in the slots of its own markup
(`[[vy-child-N]]`), and an `attrs.markdown` string that the Markdown mirror
and `llms.txt` use in place of the children. Editors draw a form for its
attributes from the plugin's `attrs-schema`, and a block the plugin declares
a `container` for is edited as panes. See [plugin-api.md](plugin-api.md).
