-- Client-side push ledger (#292): which (repo service, file, tag) rows this
-- client has already submitted, so a re-push skips them and the tag chip can
-- say "already on ptr". The repo is idempotent for mappings anyway (#180) —
-- this table exists so we do not re-sign and re-send work that changes nothing,
-- and so the UI has something true to show.
--
-- `op` records the LAST operation submitted for the row. This cut only ever
-- writes 'add'; a future retract (#292 follow-up) updates the row in place
-- rather than needing a schema change. Reads that mean "is this live upstream"
-- must therefore always filter `op = 'add'`.
CREATE TABLE pushed_mappings (
    service_id INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    file_id    INTEGER NOT NULL REFERENCES files(id)    ON DELETE CASCADE,
    tag_id     INTEGER NOT NULL REFERENCES tags(id),
    op         TEXT    NOT NULL DEFAULT 'add',   -- 'add' | 'remove'
    pushed_at  INTEGER NOT NULL,                 -- unix seconds
    PRIMARY KEY (service_id, file_id, tag_id)
);

-- The chip read is keyed on the file alone ("which repos carry this file's
-- tags"); the PK's leading service_id cannot serve it.
CREATE INDEX idx_pushed_mappings_file ON pushed_mappings(file_id);
