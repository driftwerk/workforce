-- Never queue behind a long read of the archive in production: fail fast,
-- in this migration's own transaction only, and let the next boot apply it.
SET LOCAL lock_timeout = '5s';
-- Where an archived message came from, as `app:mode` (`iphone:voice`): the
-- app it was sent from and whether it was spoken or typed. Additive, so a
-- replica on the previous binary keeps writing rows without it.
ALTER TABLE session_archive ADD COLUMN IF NOT EXISTS origin TEXT;
