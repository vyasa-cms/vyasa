# Forms

Defined forms collect sign-ups, enquiries and the like. A form has its own fields, an optional address that is
told about each entry, and a success message. Build one under **Forms** in the admin and put it on a page with the
form block.

## Fields

`text`, `email`, `textarea`, `number`, `select` (with choices) and `checkbox` (stored as yes or no). A form
that asks for a promise adds a `consent` field: a checkbox the sender must tick, which can link your privacy
page (an address starting with `/` or `https://`). The entry stores the answer and, as `<key>_consent_at`, the
time it was given, so no field key may end in `_consent_at`.

## Hold entries until the sender confirms (double opt-in)

Turn on **Hold each entry until its sender confirms by email**. The form then needs a required `email`
field, and your site address must be set (Settings). What happens:

1. The sender submits. The entry is stored as *held*: it is left out of the inbox, the CSV and the unread counts.
2. A confirmation mail goes to the sender through the mail queue. It says when the entry was sent. Its
   link opens a page that shows the entry's time, page and answers and a button, so a mail scanner that fetches
   the link changes nothing; the click confirms the entry.
3. Confirming makes the entry count, and mails the form's notification address once, naming only the form, the
   number of confirmed entries and a link to the admin. Names, addresses and answers stay in the admin.
4. Every mail to the sender carries a link that deletes the entry.
5. A held entry that is not confirmed within seven days is removed by the hourly job. A second submission from
   the same address is held next to the first; each has its own mail and its own links.
6. One address gets at most three form confirmation mails an hour; registration mails are counted apart. Past
   it the sender sees the usual "Check your inbox" answer, and nothing is stored or sent: the entries already
   held and the links in their mails stay valid.

The owner can list the held entries with `GET /api/v1/forms/{id}/submissions?held=true` (also on
`submissions.csv`).

The address check on every form and on newsletter sign-up refuses lists and angle brackets
(`a@x.co,b@y.co`, `Name <a@x.co>`), so one sign-up cannot address several recipients.

## Example: an early-access form

Fields: `name` and `email` (required), `company` (required), `role` (a select: Data engineer, Platform engineer,
Analyst, Other; required), `use_case` (long text), `wants_contact` (a checkbox, "Talk to the team") and
`consent` (a consent field, required, with `/privacy` as its link), with **Hold each entry until its sender
confirms by email** on. The CSV (`GET /api/v1/forms/{id}/submissions.csv`) has one column per field and, for the
consent field, a second column with the time it was given. Only confirmed entries are in it.
