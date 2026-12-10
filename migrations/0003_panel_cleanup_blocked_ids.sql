-- Panel cleanup: track messages that could not be finished with.
--
-- The cleanup watermark (#43) only advanced after a run in which
-- every target was deleted, so a single pinned or undeletable bot
-- message stalled it and every later cleanup rescanned the whole
-- history back to the watermark. Blocked messages are now recorded
-- by ID in this column (a JSON array); the watermark advances past
-- them and each cleanup rechecks just those messages until they are
-- deleted or gone.
ALTER TABLE attendance_panels
    ADD COLUMN cleanup_blocked_ids TEXT NOT NULL DEFAULT '[]';
