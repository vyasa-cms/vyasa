-- 0059_docs_bundles: versioned docs served from prebuilt bundles (docs bundles stage 2a).
--
-- `docs_bundles` records each bundle the site holds (a `vyasa-docs-bundle/2` tar.zst, by its
-- `bundle_id`, the sha256 of its manifest). `docs_channels` is one row per served version of a
-- product: the address slug, its label and order in the version switcher, and the bundle it
-- serves. `docs_channels_version` is a counter every write to `docs_channels` bumps, by anyone,
-- so each instance reloads its in-memory channel map on its next request after an activation
-- or rollback (the same pattern as `options_version`; LISTEN/NOTIFY does not cross a
-- transaction pooler).
--
-- New tables only: safe on a live database.

CREATE TABLE docs_bundles (
    bundle_id      TEXT        PRIMARY KEY CHECK (bundle_id ~ '^[0-9a-f]{64}$'),
    product        TEXT        NOT NULL CHECK (product ~ '^[a-z0-9][a-z0-9-]{0,63}$'),
    version        TEXT        NOT NULL CHECK (length(version) BETWEEN 1 AND 64),
    source_commit  TEXT        NOT NULL DEFAULT '',
    page_count     BIGINT      NOT NULL CHECK (page_count >= 0),
    bytes          BIGINT      NOT NULL CHECK (bytes >= 0),
    -- uploaded -> verified -> checked -> active; refused and failed are terminal.
    state          TEXT        NOT NULL DEFAULT 'uploaded'
                   CHECK (state IN ('uploaded', 'verified', 'refused', 'checked', 'failed', 'active')),
    imported_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    checked_at     TIMESTAMPTZ
);

CREATE INDEX docs_bundles_product ON docs_bundles (product, imported_at DESC);

CREATE TABLE docs_channels (
    product          TEXT    NOT NULL CHECK (product ~ '^[a-z0-9][a-z0-9-]{0,63}$'),
    -- The address segment: `/docs/<product>/<slug>/`. Never starts with `_` (reserved routes).
    slug             TEXT    NOT NULL CHECK (slug ~ '^[a-z0-9][a-z0-9.-]{0,63}$'),
    label            TEXT    NOT NULL CHECK (length(label) BETWEEN 1 AND 64),
    position         INTEGER NOT NULL DEFAULT 0,
    -- The channel `/docs/<product>` redirects to, and older versions point their canonical at.
    latest           BOOLEAN NOT NULL DEFAULT FALSE,
    active_bundle    TEXT    REFERENCES docs_bundles (bundle_id) ON DELETE RESTRICT,
    previous_bundle  TEXT    REFERENCES docs_bundles (bundle_id) ON DELETE SET NULL,
    -- A frozen channel keeps serving its bundle but takes no new activation.
    frozen           BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (product, slug)
);

-- At most one latest channel per product.
CREATE UNIQUE INDEX docs_channels_one_latest ON docs_channels (product) WHERE latest;

CREATE TABLE docs_channels_version (
    id      BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    version BIGINT  NOT NULL
);

INSERT INTO docs_channels_version (id, version) VALUES (TRUE, 0);

CREATE FUNCTION docs_channels_bump_version() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE docs_channels_version SET version = version + 1;
    RETURN NULL;
END
$$;

-- Per statement, so a write of many rows bumps it once.
CREATE TRIGGER docs_channels_bump_version
    AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON docs_channels
    FOR EACH STATEMENT EXECUTE FUNCTION docs_channels_bump_version();
