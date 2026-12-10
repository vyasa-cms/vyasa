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
pgloader mysql://wp_user:secret@old-host/wordpress postgresql://reader@localhost/wp_copy
```

The importer expects the standard table prefix `wp_` (`wp_posts`, `wp_users`, …). A site with another prefix
needs its tables renamed in the copy first. The importer only reads: it sets every session on the source to
read-only.

### What is imported

| WordPress | Vyasa |
|---|---|
| Users | Accounts with the Author role, matched by email address. An address that already has a confirmed account here is that account; an unconfirmed account with the same address is not used, and its posts go to the administrator. |
| Posts and pages (not revisions, attachments, trash or auto-drafts) | Posts and pages. Published ones keep WordPress's publication date (`post_date_gmt`); every other status becomes a draft. Content is converted to blocks; anything the converter cannot place is reported as a warning. A post with no slug gets `wp-<id>`. |
| Categories and tags | Categories and tags, attached to the posts that carried them. |
| Approved comments | Approved comments with their dates and threads (a reply stays under its parent). Pending, spam and trashed comments are left out. |
| Media (with `--media-url`) | Media items, fetched from `--media-url` joined with each attachment's `_wp_attached_file` path. |

Not imported: menus, widgets, plugin data, custom post types, post meta, featured images, page hierarchy and
WordPress settings.

### Imported authors sign in through a password reset

An imported account gets a random password that nobody is shown. Its owner signs in by asking for a password reset
on the sign-in page, so mail delivery must work before you tell authors about the move.

### Media

`--media-url` is the https address of the old site's uploads folder. Plain http is refused before anything is
imported. Four files are fetched at a time, and a file over the media upload limit (10 MB) is skipped with a
warning. Without `--media-url` no media is fetched.

### Dry runs, warnings and re-runs

`--dry-run` reads the source and prints how many users, posts, terms, comments and media items would be imported,
and writes nothing. A real run prints the same summary, then one line per warning (a block the converter could not
place, a user that could not be created, a file that failed to download); check those items by hand.

Running the import again is safe: everything imported carries a pointer to its WordPress id, so items already
there are skipped and counted, and only new ones are added. A post imported earlier is not updated, even if it
changed in WordPress.

## From a Vyasa archive

```sh
vyasa export --format json --out site.json         # on the old site
vyasa import json site.json [--options]            # on the new one
```

`vyasa import json` reads an archive written by `vyasa export --format json` and adds its roles, users, terms,
posts, comments and menus. `--options` also applies the archive's site options. As with WordPress, items already
imported are skipped on a second run.
