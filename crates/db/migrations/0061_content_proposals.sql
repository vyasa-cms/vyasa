-- A proposed change to a post (pages are posts), a term or an option,
-- waiting for a person: the theme assistant's proposals (0031)
-- generalised. Nothing here changes content; accepting one writes it, as
-- the person who accepted, only while the target still matches
-- `proposal_base`. Rows are kept after the decision.
CREATE TABLE content_proposals (
    id            BIGINT      PRIMARY KEY,
    target_kind   TEXT        NOT NULL CHECK (target_kind IN ('post', 'term', 'option')),
    target_id     BIGINT,
    target_key    TEXT,
    task_kind     TEXT        NOT NULL
        CHECK (task_kind IN ('writing', 'seo', 'audit', 'docs_sync', 'analytics')),
    summary       TEXT        NOT NULL,
    proposal      JSONB       NOT NULL,
    -- Fingerprint of the target as the proposal read it.
    proposal_base TEXT        NOT NULL,
    status        TEXT        NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'accepted', 'rejected')),
    reject_reason TEXT,
    created_by    BIGINT      REFERENCES users (id) ON DELETE SET NULL,
    decided_by    BIGINT      REFERENCES users (id) ON DELETE SET NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    decided_at    TIMESTAMPTZ,
    CHECK ((target_kind = 'option') = (target_key IS NOT NULL)),
    CHECK ((target_kind = 'option') = (target_id IS NULL))
);

CREATE INDEX content_proposals_status ON content_proposals (status, id DESC);
