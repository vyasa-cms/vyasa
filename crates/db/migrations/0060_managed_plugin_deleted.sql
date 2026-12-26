-- 0060_managed_plugin_deleted: record explicitly when the owning plugin
-- itself trashed a managed entry, separate from `source_hash` (which may
-- legitimately be empty) and cleared on non-plugin status transitions.
ALTER TABLE managed_entries
    ADD COLUMN plugin_deleted BOOLEAN NOT NULL DEFAULT FALSE;
