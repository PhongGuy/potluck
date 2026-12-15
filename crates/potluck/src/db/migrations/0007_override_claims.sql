-- Potluck schema version 7: the push that holds an armed override, so a second push started
-- meanwhile is scanned instead of skipping the check.

ALTER TABLE overrides ADD COLUMN claimed_at TEXT;
