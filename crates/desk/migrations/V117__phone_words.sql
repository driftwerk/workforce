-- Which phone the person's words came from (DW-1074), so what they may have
-- done with them is judged by what that phone may do when they are used.
-- Additive: with no phone, everything is as it was.
ALTER TABLE line_messages
    ADD COLUMN via UUID,
    -- Its session would do more with it than read it (run a command, open a
    -- file), so it goes in only while its phone may run things.
    ADD COLUMN acts BOOLEAN NOT NULL DEFAULT false;
CREATE INDEX line_phones ON line_messages (via)
    WHERE via IS NOT NULL AND delivery IN ('queued', 'held');
ALTER TABLE picture_events ADD COLUMN via UUID;
-- The phone the person last closed it from: an answer of theirs stands as
-- their word only while that phone may run things.
ALTER TABLE boss_open_items ADD COLUMN closed_via UUID;
