-- Nav-rail saved searches (#282). Local UI preference, never synced to a repo.
-- sort_pos orders the list; gaps allowed so reorder rewrites only moved rows.
CREATE TABLE saved_searches (
    id       INTEGER PRIMARY KEY,
    name     TEXT    NOT NULL,
    query    TEXT    NOT NULL,
    sort_pos INTEGER NOT NULL
);
CREATE INDEX idx_saved_searches_pos ON saved_searches(sort_pos);
