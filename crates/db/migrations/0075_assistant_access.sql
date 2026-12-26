-- The accessibility assistant: a task kind of its own.
-- Runs after the answer-engine migration (0074), so both task kinds stay allowed.
-- 'social' is listed for databases that applied the social migration first.
ALTER TABLE content_proposals DROP CONSTRAINT content_proposals_task_kind_check;
ALTER TABLE content_proposals ADD CONSTRAINT content_proposals_task_kind_check
    CHECK (task_kind IN ('writing', 'seo', 'aeo', 'access', 'audit', 'docs_sync', 'analytics'));

ALTER TABLE assistant_requests DROP CONSTRAINT assistant_requests_task_kind_check;
ALTER TABLE assistant_requests ADD CONSTRAINT assistant_requests_task_kind_check
    CHECK (task_kind IN ('writing', 'seo', 'aeo', 'access', 'social'));
