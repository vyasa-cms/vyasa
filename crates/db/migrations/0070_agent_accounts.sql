-- 0070_agent_accounts: accounts that are software, what each may spend in a
-- day, its runs, and the log of what it changed.

ALTER TABLE users ADD COLUMN account_kind TEXT NOT NULL DEFAULT 'person'
    CONSTRAINT users_account_kind_check CHECK (account_kind IN ('person', 'agent'));
-- Software is never an administrator, so no query that picks or counts
-- administrators has to look at the account kind.
ALTER TABLE users ADD CONSTRAINT users_agent_not_admin
    CHECK (account_kind <> 'agent' OR role <> 'admin');

CREATE TABLE agent_accounts (
    user_id             BIGINT           PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    -- Without a person responsible, the agent does nothing.
    responsible_user_id BIGINT           REFERENCES users (id) ON DELETE SET NULL,
    enabled             BOOLEAN          NOT NULL DEFAULT false,
    -- USD per UTC day. 0 means no model calls.
    daily_cap_usd       DOUBLE PRECISION NOT NULL DEFAULT 0 CHECK (daily_cap_usd >= 0),
    job                 TEXT             NOT NULL DEFAULT '',
    -- The model named on its public profile.
    model               TEXT             NOT NULL DEFAULT '',
    created_at          TIMESTAMPTZ      NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ      NOT NULL DEFAULT now()
);

-- No foreign keys below: a log outlives the account and the item.
ALTER TABLE ai_logs ADD COLUMN agent_user_id BIGINT;
ALTER TABLE ai_logs ADD COLUMN run_id BIGINT;
-- True while a row holds the most a call may cost and the bill is not in.
ALTER TABLE ai_logs ADD COLUMN held BOOLEAN NOT NULL DEFAULT false;
-- The prices a hold was made at, so a price edit cannot move its bill.
ALTER TABLE ai_logs ADD COLUMN held_input_price DOUBLE PRECISION;
ALTER TABLE ai_logs ADD COLUMN held_output_price DOUBLE PRECISION;
CREATE INDEX ai_logs_agent_idx ON ai_logs (created_at, agent_user_id)
    WHERE agent_user_id IS NOT NULL;

CREATE TABLE agent_runs (
    id            BIGINT      PRIMARY KEY,
    agent_user_id BIGINT      NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE agent_actions (
    id            BIGINT      PRIMARY KEY,
    agent_user_id BIGINT      NOT NULL,
    run_id        BIGINT      NOT NULL,
    tool          TEXT        NOT NULL,
    call_key      TEXT        NOT NULL,
    item_kind     TEXT        NOT NULL,
    item_id       BIGINT      NOT NULL,
    -- SQL NULL when the action created the item.
    before        JSONB,
    after_hash    TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    undone_at     TIMESTAMPTZ,
    undone_by     BIGINT,
    UNIQUE (run_id, call_key)
);

CREATE INDEX agent_actions_agent_idx ON agent_actions (agent_user_id, created_at DESC);
CREATE INDEX agent_actions_item_idx ON agent_actions (item_kind, item_id, created_at DESC);

-- Kept on the comment, so the label outlives the account.
ALTER TABLE comments ADD COLUMN author_is_agent BOOLEAN NOT NULL DEFAULT false;
CREATE FUNCTION comments_mark_agent() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM users WHERE id = NEW.author_user_id AND account_kind = 'agent') THEN
        NEW.author_is_agent := true;
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER comments_mark_agent BEFORE INSERT OR UPDATE OF author_user_id ON comments
    FOR EACH ROW EXECUTE FUNCTION comments_mark_agent();
