-- Durable tag-curation sessions (spec 2026-08-25-tag-session-resilience).
-- Three tables: one row per session, one row per proposed tag, one row per
-- (file, plugin) terminal outcome (the stream cursor). Cascade deletes keep
-- child tables consistent when a session is removed.

-- One durable tag-curation session (spec 2026-08-25-tag-session-resilience).
-- Owns the file set and selected methods; individual proposals live in
-- tag_session_proposals. Survives tab close, UI reload, and daemon restart.
CREATE TABLE tag_sessions (
    id            INTEGER PRIMARY KEY,          -- session id (surfaced on the wire)
    -- Ordered BLAKE3-hex file set captured at open time, as a JSON array of
    -- hex strings. The selection is a snapshot (like DetailTab.files); files
    -- unwatched later are soft-skipped at apply, exactly as today.
    file_hashes   TEXT    NOT NULL,
    -- Ordered plugin_ids the user selected to run, JSON array. Selection order
    -- is the dedup precedence (multi-tagger spec: earliest-selected wins).
    plugin_ids    TEXT    NOT NULL,
    -- Lifecycle: 'active' (curating) | 'applied' (fully applied, kept for undo)
    -- | 'stalled' (a selected method is gone, §12.5). Deleted rows just vanish.
    status        TEXT    NOT NULL DEFAULT 'active',
    -- Human label for the resume list; defaults to "tag: N files" at create.
    label         TEXT    NOT NULL,
    created_at    INTEGER NOT NULL,             -- unix seconds
    updated_at    INTEGER NOT NULL,             -- bumped on every mutation; drives GC + resume sort
    -- Which window/tab currently holds this session live, for the two-window
    -- guard (§12.3). NULL = no live holder. Advisory, not a hard lock.
    held_by       TEXT
);

CREATE INDEX idx_tag_sessions_status_updated
    ON tag_sessions (status, updated_at);

-- One proposed (or streamed-empty) tag for a file under one method in a
-- session. The durable form of the in-memory Proposal. veto flips on curation;
-- applied/inserted track what the apply wrote, so undo survives restart.
CREATE TABLE tag_session_proposals (
    session_id  INTEGER NOT NULL REFERENCES tag_sessions(id) ON DELETE CASCADE,
    file_hash   TEXT    NOT NULL,               -- BLAKE3 hex, member of the session's set
    plugin_id   TEXT    NOT NULL,               -- the method that proposed this tag
    tag         TEXT    NOT NULL,               -- canonical "namespace:subtag"
    vetoed      INTEGER NOT NULL DEFAULT 0,     -- 0 accepted (default) | 1 vetoed
    -- 0 = accepted-and-not-yet-written; 1 = this exact (file,tag) was inserted
    -- by an apply (part of the durable undo set). Only rows with applied=1 are
    -- replayed by unapply.
    applied     INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    -- Same (file, plugin, tag) proposed twice is one row; a re-run upserts.
    -- IMPORTANT: the upsert on re-run must preserve existing curation state.
    -- Use ON CONFLICT DO NOTHING to leave vetoed/applied intact on re-stream.
    PRIMARY KEY (session_id, file_hash, plugin_id, tag)
);

-- Cursor scan: "which (file, plugin) pairs are done for this session?" and
-- "give me the accepted proposals to apply for this plugin".
CREATE INDEX idx_tsp_session_plugin_file
    ON tag_session_proposals (session_id, plugin_id, file_hash);

-- Per (file, plugin) terminal outcome for a session's stream run — the resume
-- cursor. A pair present here has finished streaming and is skipped on resume;
-- a pair absent is (re-)streamed. Proposals themselves live in
-- tag_session_proposals; this records the fact of completion even when zero
-- tags (no-results) or an error resulted.
CREATE TABLE tag_session_stream_state (
    session_id INTEGER NOT NULL REFERENCES tag_sessions(id) ON DELETE CASCADE,
    file_hash  TEXT    NOT NULL,
    plugin_id  TEXT    NOT NULL,
    -- 'done' (proposals written, may be zero) | 'error' (file_error emitted).
    outcome    TEXT    NOT NULL,
    error_msg  TEXT,                            -- method message when outcome='error'
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (session_id, file_hash, plugin_id)
);
