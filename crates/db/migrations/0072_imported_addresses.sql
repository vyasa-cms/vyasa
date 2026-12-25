-- The addresses the old site served an imported entry at, so that the import
-- cleanup can point links at the entry's new address. Kept apart from the
-- entry's source, which the editor may delete while other entries still
-- link to it.
CREATE TABLE imported_addresses (
    address TEXT   PRIMARY KEY,
    post_id BIGINT NOT NULL REFERENCES posts (id) ON DELETE CASCADE
);
CREATE INDEX imported_addresses_post_idx ON imported_addresses (post_id);
