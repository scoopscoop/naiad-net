-- Interned, normalized URL text.  One row per distinct normalized URL; shared
-- across files (an artist's tweet linked from two posts interns once).  Mirrors
-- the tags/origins interning idiom.
CREATE TABLE urls (
    id  INTEGER PRIMARY KEY,
    url TEXT NOT NULL UNIQUE          -- normalized form (scheme+host lowercased, fragment stripped)
);

-- File <-> URL association, with a per-association origin.
-- origin_id is INSERT-only inert metadata, exactly like mappings.origin_id:
-- it must NEVER appear in an index, a trigger column list, or an
-- ON CONFLICT DO UPDATE SET (the #151 / ADR-0034 perf invariant).
CREATE TABLE file_urls (
    file_id    INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    url_id     INTEGER NOT NULL REFERENCES urls(id),
    origin_id  INTEGER REFERENCES origins(id),   -- nullable; stamped on INSERT only
    created_at INTEGER NOT NULL,
    PRIMARY KEY (file_id, url_id)
);

-- Reverse lookup: "which files carry this URL".  Deliberately does NOT mention
-- origin_id (the guard test forbids any index whose SQL contains 'origin_id').
CREATE INDEX idx_file_urls_url ON file_urls (url_id);
