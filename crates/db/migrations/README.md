# Migrations

Applied in filename order by the embedded `sqlx` migrator. Names follow
`NNNN_description.sql`.

## A new file needs a rebuild of `vyasa-db`

`sqlx::migrate!` embeds these at **compile time**. A file that did not
exist when `vyasa-db` was last built is not one of that build's
dependencies, so cargo sees nothing to redo and the new migration is
silently absent from the binary — including from `cargo test`, where it
shows up as a constraint or column that "should" exist and does not.

After adding a file:

```bash
touch crates/db/src/migrate.rs   # or: cargo clean -p vyasa-db
```

## The gap at 0014

There is no `0014_*.sql` (nor later gaps such as `0058` and `0064`). Those
numbers were consumed during development and never landed; the earliest gap runs
0013 → 0015.

**Do not fill a gap in.** `sqlx` (`0.9.1`) records applied migrations by version
number and checks that every already-applied version is still present; it does
not reject an unapplied migration whose version is lower than one already
applied. Instead, `sqlx` applies that lower-numbered migration afterwards on an
already-migrated database (after `0015`..`0065`), whereas a fresh database runs
it in version order (between `0013` and `0015`). Filling a gap would therefore
run its SQL out of order on existing databases — including production. Leave
gaps alone and take the number after the highest existing migration (`0065` →
`0066`).
