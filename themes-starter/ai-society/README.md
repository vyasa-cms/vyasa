# ai-society

A dark, reading-first theme for a community site: a daily brief shown as a
timeline, staff articles, house rules and events, and a newsletter signup.
It makes no third-party requests; the fonts are bundled.

## Content it expects

- Menus with the slugs `main` (header) and `footer` (above the footer). A new
  site's `main` menu already has a Home item.
- Posts in the category `brief` for the timeline and `article` for the list.
  An empty category leaves its section out.
- A page at `/events`.
- The site logo, if any, is set in site settings; the package carries none.

The newsletter signup uses double opt-in and needs outgoing mail configured
and the site URL set. New posts are emailed only when newsletter emails are
also turned on (`newsletter_enabled`, off by default).

The search page shows the search box after the results.

## Fonts

Ubuntu and Ubuntu Sans (Ubuntu Font Licence 1.0) and Literata (SIL OFL 1.1).
The licence texts are at the top of `assets/theme.css`. Ubuntu and Ubuntu Sans
are the complete upstream files, unmodified (about 2 MB together). Literata is
the latin subset only; other characters in it use the system fonts.
