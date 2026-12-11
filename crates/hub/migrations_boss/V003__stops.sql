-- The person's stop of all their bosses' conversations: it pauses each one
-- they have, and each one made while it lasts.
CREATE TABLE IF NOT EXISTS stops (
    person TEXT PRIMARY KEY,
    at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
