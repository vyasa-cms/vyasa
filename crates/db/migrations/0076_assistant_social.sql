-- The social assistant: a task kind of its own. Its drafts stay in the
-- request's result, so content_proposals does not change.
-- Runs after the answer-engine (0074) and accessibility (0075) migrations,
-- which redefine the same constraint, so the list here carries their kinds too.
ALTER TABLE assistant_requests DROP CONSTRAINT assistant_requests_task_kind_check;
ALTER TABLE assistant_requests ADD CONSTRAINT assistant_requests_task_kind_check
    CHECK (task_kind IN ('writing', 'seo', 'aeo', 'access', 'social'));
