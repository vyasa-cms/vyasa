# Audience analytics

Vyasa counts visits on its own server. There is no tracking script, no cookie and no stored IP address, and only
aggregates exist: day counters and a count of unique visitors.

## What is counted

A `GET` that leaves with an HTML `200` on a public path (not `/admin`, `/api`, `/preview`, `/metrics`) moves:

| Counter | Meaning |
|---|---|
| views | per day, path and referring host (a different site only) |
| visitors | unique visitors per day |
| bots | requests whose user agent announces a crawler or tool (or has none); not part of the views |
| device, browser | class (`desktop`, `mobile`, `tablet`) and family from the user agent, as counters only |
| `utm_source`, `utm_medium`, `utm_campaign` | the values of the query string, lower-cased, at most 60 characters |
| entry pages | views with no same-site referrer |
| 404s | the missing path and the referring host |
| searches | internal `/search?s=` terms |
| outbound | clicks through `/go/<name>` |
| conversions | a form or newsletter signup, and `/go/` links marked as one |

## Limits and retention

- Days are UTC days, for every counter and report, whatever the database's time zone.
- One (day, dimension) holds at most 500 distinct keys; the rest are counted under `(other)`. The views counter holds
  at most 500 referring hosts and 20,000 (path, referring host) rows a day; past either, a new one is counted under
  `(other)`.
- A request counts one value per `utm_*` dimension.
- Conversions are keyed by a defined form's slug, `contact` or `newsletter`.
- A search term, `utm_*` value or missing path that may name a person (it holds an `@`, or nine or more digits in a
  row such as a phone or account number) is counted as `(redacted)`, not as typed. The whole value is checked,
  through up to three layers of percent-encoding, before it is cut to length.
- The referring host is stored as the request sent it (the host only, never the path or query of the referring page).
- Visitor hashes are deleted when their UTC day ends (at startup and every ten minutes); day counters and the views
  counter are kept 400 days, then deleted.
- The writes of a view, an outbound click and a conversion run after the response. At most 256 wait to be written;
  past that one is not counted, so a burst of traffic cannot take the database connections pages are rendered with.

## What is never counted

- Requests with `X-Vyasa-Internal: 1` (link checks, staging QA, internal tools).
- Requests with `DNT: 1` or `Sec-GPC: 1`.
- Anyone holding a session cookie (a signed-in author or admin).

## Unique visitors without an identifier

A visitor is `sha256(day secret, client address, user agent, host)`. The day secret is random, lives in the process's
memory for one UTC day and is never written anywhere. The day's hashes are kept only to count each visitor once, and
they are deleted once the day ends (a purge runs at startup and every ten minutes). No identifier outlives its day.
A restart in the middle of a day starts a new secret, so a visitor can then count twice that day; never across days.
Each server process has its own secret, so with several processes behind one site a visitor counts once per process
they reach. The address is read only to make the hash (an IPv6 address by its /64) and is not stored.

There are no raw request logs of visits: the counters are the only record, so there is nothing to expire.

## Outbound links

`/go/<name>` redirects to the target in the `audience_links` table (managed on the Audience page, or
`PUT /api/v1/analytics/links/{name}`) and counts the click. A name is 1 to 64 characters of `a-z`, `0-9`, `-`, `_`;
a target is an absolute `http` or `https` URL, stored in its encoded form (`https://example.com/café` becomes
`https://example.com/caf%C3%A9`). A link marked `conversion` also counts as a conversion.

## Text for a privacy page

> We count visits on our server. No cookies, no tracking scripts, no IP addresses or user agents stored. Search terms typed into our search box and addresses that were not found are kept as text, without any link to a person; one that looks like an email address or a phone number is not kept.

## Not yet

Country (needs a GeoIP database file) and Search Console import.
