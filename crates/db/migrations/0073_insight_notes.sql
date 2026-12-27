-- 0073_insight_notes: the weekly note on the site's own traffic. One per week
-- ending, and no second run while one is running.

CREATE TABLE insight_notes (
    id         BIGINT PRIMARY KEY,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    week_end   DATE NOT NULL UNIQUE,
    status     TEXT NOT NULL DEFAULT 'running'
               CHECK (status IN ('running', 'done', 'failed')),
    findings   JSONB,
    text       TEXT,
    not_done   TEXT
);

CREATE UNIQUE INDEX insight_notes_one_running ON insight_notes (status)
    WHERE status = 'running';
