-- Per-file notes. One note per (file, key); rewrite replaces the body.
-- An explicit integer id is required as the FTS5 external-content rowid.
CREATE TABLE file_notes (
    id         INTEGER PRIMARY KEY,
    file_id    INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    key        TEXT    NOT NULL,               -- note name: 'ocr', 'description', ...
    body       TEXT    NOT NULL,               -- plain UTF-8
    origin_id  INTEGER REFERENCES origins(id), -- producing plugin's origin; NULL for manual
    updated_at INTEGER NOT NULL,
    UNIQUE (file_id, key)                       -- one note per (file, key)
);

CREATE INDEX idx_file_notes_file ON file_notes (file_id);   -- panel: all notes for a file

-- FTS5 external-content index over note bodies. Naiad's FIRST FTS5 table.
CREATE VIRTUAL TABLE file_notes_fts USING fts5(
    body,
    content       = 'file_notes',
    content_rowid = 'id',
    tokenize      = 'porter unicode61 remove_diacritics 2'
);

-- External-content sync triggers (the FTS5 external-content contract).
CREATE TRIGGER file_notes_ai AFTER INSERT ON file_notes BEGIN
    INSERT INTO file_notes_fts (rowid, body) VALUES (new.id, new.body);
END;
CREATE TRIGGER file_notes_ad AFTER DELETE ON file_notes BEGIN
    INSERT INTO file_notes_fts (file_notes_fts, rowid, body)
        VALUES ('delete', old.id, old.body);
END;
CREATE TRIGGER file_notes_au AFTER UPDATE OF body ON file_notes BEGIN
    INSERT INTO file_notes_fts (file_notes_fts, rowid, body)
        VALUES ('delete', old.id, old.body);
    INSERT INTO file_notes_fts (rowid, body) VALUES (new.id, new.body);
END;
