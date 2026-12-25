-- One thing a person asked the content assistant to do to a post: queued,
-- run by a job, and ending in a proposal (`content_proposals`), in a
-- reason for changing nothing, or in a failure the person can read.
CREATE TABLE assistant_requests (
    id          BIGINT      PRIMARY KEY,
    post_id     BIGINT      NOT NULL REFERENCES posts (id) ON DELETE CASCADE,
    task_kind   TEXT        NOT NULL CHECK (task_kind IN ('writing', 'seo')),
    -- What was asked, as the task reads it.
    input       JSONB       NOT NULL,
    -- Fingerprint of the post the person was looking at.
    read_hash   TEXT        NOT NULL,
    status      TEXT        NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'running', 'done', 'failed')),
    proposal_id BIGINT      REFERENCES content_proposals (id) ON DELETE SET NULL,
    -- Why nothing was proposed, or why the run failed.
    note        TEXT,
    created_by  BIGINT      REFERENCES users (id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- When a job took it; tells a run in progress from an abandoned one.
    started_at  TIMESTAMPTZ,
    finished_at TIMESTAMPTZ
);

CREATE INDEX assistant_requests_post ON assistant_requests (post_id, id DESC);

-- One request of a task at a time on a post: each one is a paid run.
CREATE UNIQUE INDEX assistant_requests_in_flight ON assistant_requests (post_id, task_kind)
    WHERE status IN ('queued', 'running');
