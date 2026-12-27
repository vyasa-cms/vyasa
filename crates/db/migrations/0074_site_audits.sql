-- Site audits and what they found. An audit reads content and writes only
-- these two tables; a finding is a note about a page, never a change to it.
CREATE TABLE site_audits (
    id          BIGINT      PRIMARY KEY,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by  BIGINT      REFERENCES users (id) ON DELETE SET NULL,
    status      TEXT        NOT NULL DEFAULT 'running'
        CHECK (status IN ('running', 'done', 'failed', 'cancelled')),
    -- When a worker took the run up; NULL while it waits in the queue.
    started_at  TIMESTAMPTZ,
    finished_at TIMESTAMPTZ,
    pages       INTEGER     NOT NULL DEFAULT 0,
    skipped     INTEGER     NOT NULL DEFAULT 0,
    -- Why the run failed, or what a finished one left out.
    error       TEXT
);

-- One audit runs at a time.
CREATE UNIQUE INDEX site_audits_one_running ON site_audits ((true))
    WHERE status = 'running';

CREATE TABLE site_audit_findings (
    id            BIGINT PRIMARY KEY,
    audit_id      BIGINT NOT NULL REFERENCES site_audits (id) ON DELETE CASCADE,
    kind          TEXT   NOT NULL,
    -- NULL for a finding on the theme.
    post_id       BIGINT REFERENCES posts (id) ON DELETE CASCADE,
    other_post_id BIGINT REFERENCES posts (id) ON DELETE CASCADE,
    block         JSONB  NOT NULL,
    detail        JSONB  NOT NULL,
    -- Fingerprint of the page as the audit read it.
    read_hash     TEXT,
    -- A repair for the finding, once there is one.
    repair        JSONB
);

CREATE INDEX site_audit_findings_audit ON site_audit_findings (audit_id, id);
CREATE INDEX site_audit_findings_post ON site_audit_findings (post_id);
CREATE INDEX site_audit_findings_other ON site_audit_findings (other_post_id);
