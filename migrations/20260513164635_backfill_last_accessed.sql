-- Backfill lastAccessedOn for rows that never had it.
--
-- Before this fix, newly uploaded files were inserted with lastAccessedOn = NULL,
-- and get_expired_files treated NULL as "expired". With MAX_UNACCESSED_TIME > 0
-- that meant freshly uploaded (but not yet downloaded) files were purged within a
-- minute. add_file now stamps a timestamp; existing NULL rows are dated to "now"
-- so they get a fair chance to be read before any expiry policy applies.
UPDATE files SET lastAccessedOn = strftime('%s', 'now') WHERE lastAccessedOn IS NULL;