-- 0063_newsroom_feeds: feeds the site watches, and the links they suggest.
--
-- `newsroom_feed_sources` is one row per feed: any RSS, Atom or JSON feed, an arXiv API query,
-- or the releases feed of a GitHub repository. The poll state lives in the row, so several
-- instances share one schedule: a poll claims the row (`claimed_at`, `next_poll_at`) before it
-- opens a connection.
--
-- `newsroom_feed_suggestions` is what the feeds found. A suggestion is never shown to visitors
-- and never turns into content by itself: it waits as `suggested` until a person promotes or
-- dismisses it. The unique hash of the canonical address keeps one link to one row, whichever
-- feed and however often it comes back; a dismissed link therefore stays dismissed.
--
-- New tables only: safe on a live database.

CREATE TABLE newsroom_feed_sources (
    id             BIGINT      PRIMARY KEY,
    kind           TEXT        NOT NULL CHECK (kind IN ('feed', 'arxiv', 'github_releases')),
    name           TEXT        NOT NULL CHECK (char_length(name) BETWEEN 1 AND 120),
    url            TEXT        NOT NULL UNIQUE CHECK (char_length(url) BETWEEN 1 AND 2048),
    enabled        BOOLEAN     NOT NULL DEFAULT TRUE,
    poll_minutes   INTEGER     NOT NULL DEFAULT 60 CHECK (poll_minutes BETWEEN 15 AND 1440),
    -- Validators of the last full answer, sent back as If-None-Match / If-Modified-Since.
    etag           TEXT        CHECK (char_length(etag) <= 1024),
    last_modified  TEXT        CHECK (char_length(last_modified) <= 128),
    next_poll_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    claimed_at     TIMESTAMPTZ,
    finished_at    TIMESTAMPTZ,
    -- Failures in a row; each one doubles the wait before the next poll, up to a day.
    failures       INTEGER     NOT NULL DEFAULT 0 CHECK (failures >= 0),
    last_error     TEXT        CHECK (char_length(last_error) <= 500),
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX newsroom_feed_sources_due ON newsroom_feed_sources (next_poll_at) WHERE enabled;

CREATE TABLE newsroom_feed_suggestions (
    id                  BIGINT      PRIMARY KEY,
    -- The feed that brought the link first; the suggestion outlives the feed.
    source_id           BIGINT      REFERENCES newsroom_feed_sources (id) ON DELETE SET NULL,
    canonical_url       TEXT        NOT NULL CHECK (char_length(canonical_url) BETWEEN 1 AND 2048),
    canonical_url_hash  TEXT        NOT NULL UNIQUE CHECK (canonical_url_hash ~ '^[0-9a-f]{64}$'),
    -- Plain text, cleaned before it is stored; still untrusted: escape it on output.
    title               TEXT        NOT NULL CHECK (char_length(title) BETWEEN 1 AND 300),
    summary             TEXT        NOT NULL DEFAULT '' CHECK (char_length(summary) <= 1000),
    author              TEXT        NOT NULL DEFAULT '' CHECK (char_length(author) <= 200),
    published_at        TIMESTAMPTZ,
    status              TEXT        NOT NULL DEFAULT 'suggested'
                        CHECK (status IN ('suggested', 'promoted', 'dismissed')),
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    decided_by          BIGINT      REFERENCES users (id) ON DELETE SET NULL,
    decided_at          TIMESTAMPTZ,
    CHECK ((status = 'suggested') = (decided_at IS NULL))
);

CREATE INDEX newsroom_feed_suggestions_queue
    ON newsroom_feed_suggestions (status, created_at DESC, id DESC);
CREATE INDEX newsroom_feed_suggestions_source ON newsroom_feed_suggestions (source_id);
CREATE INDEX newsroom_feed_suggestions_decided_by
    ON newsroom_feed_suggestions (decided_by) WHERE decided_by IS NOT NULL;
