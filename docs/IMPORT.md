# Importing content

Vyasa imports content from two sources with the `vyasa import` command: a WordPress database (`vyasa import wp`)
and a Vyasa JSON archive (`vyasa import json`). Both run against the site's own database, so set the usual
`VYASA_DATABASE_URL` (and the rest of the site's configuration) first. The site needs a confirmed administrator
account before an import: content whose author cannot be matched goes to the first one.

Every release build (binaries and the Docker image) carries both commands. A build from source needs the
`importer` feature: `cargo build --release -p vyasa-api --features importer`.

## From WordPress

```sh
vyasa import wp --database-url postgres://reader@localhost/wp_copy --dry-run
vyasa import wp --database-url postgres://reader@localhost/wp_copy \
    --media-url https://old.example.com/wp-content/uploads
```

### The source: a Postgres copy of the WordPress database

`--database-url` takes a **Postgres** database that holds a copy of the WordPress tables, not the WordPress MySQL
server. Make the copy with [pgloader](https://pgloader.io) and its default settings, which lower-case the column
names (`ID` becomes `id`) and turn WordPress's zero dates into NULL:

```sh
psql postgresql://reader@localhost/wp_copy -c "ALTER ROLE reader SET timezone = 'UTC'"
pgloader mysql://wp_user:secret@old-host/wordpress postgresql://reader@localhost/wp_copy
```

Load the copy with the session time zone set to UTC, as the first line does for the role that loads it. pgloader
writes WordPress's dates into time-zone-aware columns using the loading session's time zone; on a server that is not
on UTC every date would move by the server's offset, and the importer cannot tell.

The importer expects the standard table prefix `wp_` (`wp_posts`, `wp_users`, …). A site with another prefix
needs its tables renamed in the copy first. The importer only reads: it sets every session on the source to
read-only.

### What is imported

| WordPress | Vyasa |
|---|---|
| Users | Accounts with the Author role, matched by email address. An address that already has a confirmed account here is that account; an unconfirmed account with the same address is not used, and its posts go to the administrator. |
| Posts and pages (not revisions, attachments, trash or auto-drafts) | Posts and pages. Published ones keep WordPress's publication date (`post_date_gmt`); every other status becomes a draft. Content is converted to blocks (see [How content is converted](#how-content-is-converted)); anything the converter cannot place is reported as a warning. A post with no slug gets `wp-<id>`. |
| Categories and tags | Categories and tags, attached to the posts that carried them. A category or tag whose slug already exists here is not created again: the posts get the existing one, and the summary counts it as matched by slug (on every run, as such a term carries no pointer to WordPress, so the number is not "new this run"). |
| Approved comments | Approved comments with their dates and threads (a reply stays under its parent). Pending, spam and trashed comments, pingbacks and trackbacks are left out, and so are comments on a post that is not imported (the summary counts those). |
| Media (with `--media-url`) | Media items, fetched from `--media-url` joined with each attachment's `_wp_attached_file` path. |

Not imported: menus, widgets, plugin data, custom post types, post meta, featured images, page hierarchy, category
hierarchy (every imported category is top-level) and WordPress settings.

### Imported authors sign in through a password reset

An imported account gets a random password that nobody is shown. Its owner signs in by asking for a password reset
on the sign-in page, so mail delivery must work before you tell authors about the move.

### Media

`--media-url` is the https address of the old site's uploads folder. Plain http is refused before anything is
imported, and so is a redirect from https to http. Four files are fetched at a time, and at most four fetched files
are held in memory while they wait to be stored. A file over the media upload limit (10 MB) is skipped with a
warning. A file whose exact bytes are already in the media library (from an earlier run) is not stored again and is
counted as skipped. Without `--media-url` no media is fetched.

### How content is converted

- Text and inline markup (links, bold, italics and so on) become paragraphs. In classic-editor content, which has
  no `<!-- wp:` comments, a blank line starts a new paragraph and a single newline becomes a line break.
- Headings, lists, quotes, code, separators, images, galleries, videos, audio, embeds, buttons and tables become the
  matching blocks. An image inside a paragraph splits it.
- A picture that links to another page, and a table with merged cells or with images or lists in its cells, stay as
  HTML blocks, each with a warning. A link to the picture's own file is left out.
- A list or quote that the matching block cannot hold in order (for example, text after a nested list) also stays
  as HTML, with a warning.
- A gallery's captions are kept on its image blocks, but the gallery block does not show them (a warning says so).
- Shortcodes stay in the text as written. Scripts and styles are dropped with a warning.
- Links written inside a video or audio player (a download or a transcript) are kept after it.
- Pictures, players and embeds need an `http(s)` address or a path from the site root (`//host` becomes
  `https://host`). Others, such as `data:` or relative ones, are left out with a warning.
- Elements nested more than 128 deep are read as their text. A post the editor would not save again (for example,
  text containing `javascript:`) is imported and reported with a warning.

### The original HTML is kept

Each imported post and page keeps the HTML it was converted from, with the converter's warnings for it.
The two are saved together with the entry: if the source cannot be saved, neither is the entry, and the next run
tries it again.
`GET /api/v1/posts/{id}/import-source` reads them and `DELETE /api/v1/posts/{id}/import-source` removes them once the
entry has been cleaned up; whoever may edit the entry may do both. The HTML is the old site's markup as it was,
scripts included, so show it as text, never as a page. It is kept until it is removed or the entry is deleted for
good, and it is in database backups like the rest of the content. A dry run keeps nothing, and posts imported by an
earlier release have none.

### Cleaning up an imported post

Off by default; turn it on with `VYASA_CMS_IMPORT_CLEANUP=true`. `POST /api/v1/posts/{id}/import-cleanup` asks the
site's text model what in an imported entry needs repair: a bold line that is really a heading, a typed list, loose
code and old shortcodes it knows. Vyasa makes those repairs itself, so the model does not rewrite the text. It also
points links at the old site to the imported entry (only addresses the import recorded; none is guessed, and a
link to an entry that is not published stays and is reported), writes a
missing excerpt, and fills empty `alt` texts from the media library, the caption or the file name. An excerpt or
`alt` with a number, name or address the post does not have is dropped and reported.

The result is one proposal under **Proposals**; the entry changes only when you accept it. The answer also lists
what is left for you to check. A run sends the entry's blocks, the old HTML (cut at 60,000 characters) and the
import warnings to the model provider you configured, and is billed by that provider.

### Dry runs, warnings and re-runs

`--dry-run` reads the source and prints how many users, posts, terms, comments and media items would be imported,
and writes nothing. A real run prints the same summary, then one line per warning (a block the converter could not
place, a user that could not be created, a file that failed to download); check those items by hand.

Running the import again is safe: everything imported carries a pointer to its WordPress id, and a media file is
recognised by its bytes, so items already there are skipped and counted, and only new ones are added. Each run with
`--media-url` downloads every file again to compare it. A post imported earlier is not updated, even if it
changed in WordPress.

## From a Vyasa archive

```sh
vyasa export --format json --out site.json         # on the old site
vyasa import json site.json [--options]            # on the new one
```

`vyasa import json` reads an archive written by `vyasa export --format json` and adds its roles, users, terms,
posts, comments and menus. `--options` also applies the archive's site options. As with WordPress, items already
imported are skipped on a second run.
