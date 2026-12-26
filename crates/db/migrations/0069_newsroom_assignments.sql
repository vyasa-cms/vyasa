-- 0069_newsroom_assignments: posts on their way from a topic to a person's release.
--
-- `newsroom_assignments` is one row per post. `doc` is the whole assignment as the newsroom
-- crate wrote it; the other columns repeat parts of it for lists, counts and the checks below.
-- Both are always written together. The checks repeat the two rules that matter most, so that
-- no code path can store a release without a person, or of a text nobody checked.
--
-- `newsroom_runs` is one row per agent, assignment, step and round. Its primary key is what
-- stops a repeated queue job from starting a second draft.
--
-- New tables only: safe on a live database.

CREATE TABLE newsroom_assignments (
    id              BIGINT      PRIMARY KEY,
    topic           TEXT        NOT NULL CHECK (char_length(topic) BETWEEN 1 AND 500),
    state           TEXT        NOT NULL CHECK (state IN
                        ('assigned', 'drafted', 'checked', 'proposed', 'released', 'stopped')),
    stop_reason     TEXT        CHECK (char_length(stop_reason) BETWEEN 1 AND 40),
    round           INTEGER     NOT NULL CHECK (round >= 1),
    -- Hash of the current draft, of the text that passed the fact-check, of the released text.
    draft_hash      TEXT        CHECK (draft_hash ~ '^[0-9a-f]{64}$'),
    checked_hash    TEXT        CHECK (checked_hash ~ '^[0-9a-f]{64}$'),
    released_hash   TEXT        CHECK (released_hash ~ '^[0-9a-f]{64}$'),
    -- The person who released it. No foreign key: the record outlives the account.
    released_by     BIGINT,
    released_at     TIMESTAMPTZ,
    -- Millionths of a US dollar.
    spent_micros    BIGINT      NOT NULL DEFAULT 0 CHECK (spent_micros >= 0),
    doc             JSONB       NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((state = 'stopped') = (stop_reason IS NOT NULL)),
    CHECK (state NOT IN ('checked', 'proposed', 'released')
           OR (draft_hash IS NOT NULL AND checked_hash IS NOT DISTINCT FROM draft_hash)),
    CHECK ((state = 'released') = (released_at IS NOT NULL)),
    CHECK ((state = 'released') = (released_by IS NOT NULL)),
    CHECK (state <> 'released' OR released_hash IS NOT DISTINCT FROM draft_hash)
);

CREATE INDEX newsroom_assignments_list ON newsroom_assignments (state, updated_at DESC, id DESC);
CREATE INDEX newsroom_assignments_released
    ON newsroom_assignments (released_at) WHERE released_at IS NOT NULL;

CREATE TABLE newsroom_runs (
    assignment_id    BIGINT      NOT NULL REFERENCES newsroom_assignments (id) ON DELETE CASCADE,
    step             TEXT        NOT NULL CHECK (step IN ('draft', 'fact-check', 'edit', 'propose')),
    round            INTEGER     NOT NULL CHECK (round >= 1),
    status           TEXT        NOT NULL DEFAULT 'running'
                     CHECK (status IN ('running', 'done', 'failed')),
    -- Starts of this run. Only a failed run may start again.
    attempts         INTEGER     NOT NULL DEFAULT 1 CHECK (attempts >= 1),
    -- Set aside for this start, in millionths of a US dollar.
    reserved_micros  BIGINT      NOT NULL CHECK (reserved_micros >= 0),
    started_at       TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    finished_at      TIMESTAMPTZ,
    PRIMARY KEY (assignment_id, step, round),
    CHECK ((status = 'running') = (finished_at IS NULL))
);
