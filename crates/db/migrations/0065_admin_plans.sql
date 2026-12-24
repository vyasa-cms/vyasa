-- 0063_admin_plans: plans of changes an administrator asked for in plain
-- words, looked at, and then accepted or put aside. The server runs only
-- what is stored here, never what a browser sends back.
CREATE TABLE admin_plans (
    id           BIGINT      PRIMARY KEY,
    -- Only this user can see or accept the plan.
    owner_id     BIGINT      NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The request as it was typed. Free text, so the row is deleted after
    -- 30 days.
    request      TEXT        NOT NULL,
    -- The steps as they were asked for.
    steps        JSONB       NOT NULL,
    -- What the user was shown.
    preview      JSONB       NOT NULL,
    -- The state of every named item when it was shown.
    fingerprints JSONB       NOT NULL,
    -- What the owner was allowed to do when it was shown.
    rights       JSONB       NOT NULL,
    status       TEXT        NOT NULL DEFAULT 'ready'
        CHECK (status IN ('ready', 'running', 'done', 'stopped', 'discarded', 'expired')),
    -- Why a plan stopped.
    reason       TEXT,
    -- What happened to each item.
    results      JSONB       NOT NULL DEFAULT '[]',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at   TIMESTAMPTZ NOT NULL,
    -- When the run last wrote its progress. A run that falls silent is
    -- marked as stopped and never continued.
    progress_at  TIMESTAMPTZ
);

CREATE INDEX admin_plans_owner_idx ON admin_plans (owner_id, created_at DESC);
CREATE INDEX admin_plans_created_idx ON admin_plans (created_at);
