-- 0056_options_version: a counter every write to `options` bumps, by anyone (another instance, a SQL
-- console, a restore that fires triggers). The option read cache compares it once per request and empties
-- itself when it moved, so a cached read never outlives a committed write it has not seen
-- (crates/db/src/repo/options.rs).

CREATE TABLE options_version (
    id      BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    version BIGINT  NOT NULL
);

INSERT INTO options_version (id, version) VALUES (TRUE, 0);

CREATE FUNCTION options_bump_version() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE options_version SET version = version + 1;
    RETURN NULL;
END
$$;

-- Per statement, so a write of many rows bumps it once.
CREATE TRIGGER options_bump_version
    AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON options
    FOR EACH STATEMENT EXECUTE FUNCTION options_bump_version();
