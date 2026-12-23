-- The accessibility assistant: a task kind of its own.
ALTER TABLE content_proposals DROP CONSTRAINT content_proposals_task_kind_check;
ALTER TABLE content_proposals ADD CONSTRAINT content_proposals_task_kind_check
    CHECK (task_kind IN ('writing', 'seo', 'aeo', 'access', 'audit', 'docs_sync', 'analytics'));

ALTER TABLE assistant_requests DROP CONSTRAINT assistant_requests_task_kind_check;
ALTER TABLE assistant_requests ADD CONSTRAINT assistant_requests_task_kind_check
    CHECK (task_kind IN ('writing', 'seo', 'aeo', 'access'));
