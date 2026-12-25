-- Numbered past 0070, which another open branch holds.
-- The HTML an imported entry was converted from, and what the converter
-- could not place, kept until the editor has finished cleaning the entry up.
CREATE TABLE imported_sources (
    post_id     BIGINT      PRIMARY KEY REFERENCES posts (id) ON DELETE CASCADE,
    html        TEXT        NOT NULL,
    -- The conversion's warnings, a JSON array of strings.
    warnings    JSONB       NOT NULL,
    imported_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
