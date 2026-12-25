-- The answer-engine assistant: a task kind of its own, and what a run wrote
-- with the blocks each part comes from, for the person who reviews it.
-- Runs after the import migrations of 0.5.0 (0071 and 0072).
ALTER TABLE content_proposals DROP CONSTRAINT content_proposals_task_kind_check;
ALTER TABLE content_proposals ADD CONSTRAINT content_proposals_task_kind_check
    CHECK (task_kind IN ('writing', 'seo', 'aeo', 'audit', 'docs_sync', 'analytics'));

ALTER TABLE assistant_requests DROP CONSTRAINT assistant_requests_task_kind_check;
ALTER TABLE assistant_requests ADD CONSTRAINT assistant_requests_task_kind_check
    CHECK (task_kind IN ('writing', 'seo', 'aeo'));

ALTER TABLE assistant_requests ADD COLUMN result JSONB;
