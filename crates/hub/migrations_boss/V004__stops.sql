-- The person's stop of all their bosses' conversations: it pauses each one
-- they have, and each one made while it lasts. The pause it takes the place
-- of is kept beneath it, and is back when it lifts.
CREATE TABLE IF NOT EXISTS stops (
    person TEXT PRIMARY KEY,
    at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE conversations
    ADD COLUMN IF NOT EXISTS beneath_why   TEXT,
    ADD COLUMN IF NOT EXISTS beneath_at    TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS beneath_until TIMESTAMPTZ;
