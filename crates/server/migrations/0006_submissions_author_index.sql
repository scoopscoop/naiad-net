-- 0006_submissions_author_index.sql — applied by rusqlite_migration to_latest (store.rs)
-- The moderation UI's accounts view aggregates submission activity per
-- author (list_accounts_with_stats' non-correlated, materialized derived
-- table doing `GROUP BY author`): EXPLAIN QUERY PLAN confirms this index
-- lets that aggregation use it directly, eliminating the TEMP B-TREE it
-- otherwise builds for the GROUP BY.
--
-- The submissions feed's own author filter (list_submissions'
-- `(?2 IS NULL OR s.author = ?2)` predicate) does NOT benefit — that
-- OR-NULL form is non-sargable, so SQLite can't use this (or any) index for
-- it. Don't re-justify this index on the feed filter's behalf later.

CREATE INDEX idx_submissions_author ON submissions(author);
