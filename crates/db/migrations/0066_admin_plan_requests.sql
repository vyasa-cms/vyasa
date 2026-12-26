-- 0066_admin_plan_requests: the row of a plan is made when somebody asks, so
-- a request has one id from the first click to its result, and a second
-- delivery of its job finds that it has run. Until a plan is ready its
-- steps, preview, fingerprints and rights are empty.
ALTER TABLE admin_plans
    DROP CONSTRAINT admin_plans_status_check,
    ADD CONSTRAINT admin_plans_status_check CHECK (status IN (
        -- Waiting for its job, and being worked on.
        'queued', 'asking',
        -- Ended without a plan.
        'question', 'refused', 'nothing', 'failed',
        -- A plan.
        'ready', 'running', 'done', 'stopped', 'discarded', 'expired'
    )),
    -- A question about the request and the readings it offers.
    ADD COLUMN answer JSONB;
