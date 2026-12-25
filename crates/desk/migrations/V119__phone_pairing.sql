-- Pairing a phone over the link, between whichever copies of the hub have
-- the person's screen and the connection to the relay (DW-1073).
-- Additive: new columns.
ALTER TABLE desk_phone_pairings
    -- The relay lets a phone in by it.
    ADD COLUMN ready_at     TIMESTAMPTZ,
    -- Why the relay doesn't.
    ADD COLUMN refused      TEXT,
    -- The phone that claimed it, as it introduced itself, and the words both
    -- screens show.
    ADD COLUMN name         TEXT,
    ADD COLUMN link_key     BYTEA CHECK (octet_length(link_key) = 32),
    ADD COLUMN approval_key BYTEA CHECK (octet_length(approval_key) = 65),
    ADD COLUMN words        TEXT,
    -- The person's yes, and whether the phone may run things.
    ADD COLUMN allowed_at   TIMESTAMPTZ,
    ADD COLUMN may_run      BOOLEAN,
    ADD COLUMN phone        UUID,
    -- Why it ended, for the person to know what to do.
    ADD COLUMN why_ended    TEXT,
    ADD CHECK (allowed_at IS NULL OR (claimed_at IS NOT NULL AND may_run IS NOT NULL)),
    ADD CHECK (phone IS NULL OR allowed_at IS NOT NULL),
    ADD CHECK (why_ended IS NULL OR ended_at IS NOT NULL);

-- When a phone's pass was sent to it. One without it never had it, and is
-- of no use once the connection it was paired on is gone.
ALTER TABLE desk_phones ADD COLUMN given_at TIMESTAMPTZ;
UPDATE desk_phones SET given_at = paired_at;

ALTER TABLE desk_phone_link
    ADD COLUMN connected BOOLEAN NOT NULL DEFAULT false,
    -- Why it last ended, until it is connected again.
    ADD COLUMN problem   TEXT;
