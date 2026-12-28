-- Docs sync and what it found. A run reads content and writes only these
-- three tables; a finding is a note about a link, never a change to it.
CREATE TABLE docs_syncs (
    id          BIGINT      PRIMARY KEY,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by  BIGINT      REFERENCES users (id) ON DELETE SET NULL,
    status      TEXT        NOT NULL DEFAULT 'running'
        CHECK (status IN ('running', 'done', 'failed', 'cancelled')),
    -- When a worker took the run up; NULL while it waits in the queue.
    started_at  TIMESTAMPTZ,
    finished_at TIMESTAMPTZ,
    -- Docs versions found changed, and entries read for links into them.
    changes     INTEGER     NOT NULL DEFAULT 0,
    entries     INTEGER     NOT NULL DEFAULT 0,
    -- Why the run failed, or what a finished one left out.
    error       TEXT
);

-- One docs sync runs at a time.
CREATE UNIQUE INDEX docs_syncs_one_running ON docs_syncs ((true))
    WHERE status = 'running';

CREATE TABLE docs_sync_findings (
    id           BIGINT PRIMARY KEY,
    sync_id      BIGINT NOT NULL REFERENCES docs_syncs (id) ON DELETE CASCADE,
    kind         TEXT   NOT NULL CHECK (kind IN ('moved_link', 'gone_link')),
    -- A finding is in an entry or in a menu item.
    post_id      BIGINT REFERENCES posts (id) ON DELETE CASCADE,
    menu_item_id BIGINT REFERENCES menu_items (id) ON DELETE CASCADE,
    block        JSONB  NOT NULL,
    href         TEXT   NOT NULL,
    link_text    TEXT   NOT NULL,
    -- The new address of a moved page.
    target       TEXT,
    -- Fingerprint of the entry as the run read it.
    read_hash    TEXT,
    -- A person has to see to it, for example a button whose page is gone.
    flag         BOOLEAN NOT NULL DEFAULT false
);

CREATE INDEX docs_sync_findings_sync ON docs_sync_findings (sync_id, id);
CREATE INDEX docs_sync_findings_post ON docs_sync_findings (post_id);
CREATE INDEX docs_sync_findings_menu_item ON docs_sync_findings (menu_item_id);

-- The docs versions as the last good run saw them, by address. Neither the
-- docs plugin nor a removed channel keeps what it served before.
CREATE TABLE docs_sync_versions (
    base     TEXT        PRIMARY KEY,
    version  JSONB       NOT NULL,
    taken_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
