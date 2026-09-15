-- #301: enforce "one path, one present content" over data written before the
-- fix, where overwriting an indexed file left both the old and the replacement
-- content present at the same path (uniqueness is `(file_id, path)`, so the
-- replacement's row was inserted alongside rather than superseding).
--
-- The most recently seen row at each path is the current content; every other
-- present row there is history. History is marked missing, NEVER deleted: the
-- content rows and all their tags stay in the library exactly as they would
-- after a re-scan of a file that vanished (maxim #7). A later re-scan that
-- finds those bytes at some path makes them present again.
--
-- Ties on last_seen fall back to the highest id — the later insert, which for
-- an overwrite is the replacement.
UPDATE file_locations
SET present = 0
WHERE present = 1
  AND id NOT IN (
      SELECT id FROM (
          SELECT id,
                 ROW_NUMBER() OVER (
                     PARTITION BY path
                     ORDER BY last_seen DESC, id DESC
                 ) AS rn
          FROM file_locations
          WHERE present = 1
      )
      WHERE rn = 1
  );
