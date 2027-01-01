-- How much text each phone has had spoken today (UTC), against its daily
-- limit, whichever copy of the hub it asked.
-- Additive: a new table.
CREATE TABLE phone_speech (
    phone UUID   PRIMARY KEY REFERENCES desk_phones (id) ON DELETE CASCADE,
    day   DATE   NOT NULL,
    bytes BIGINT NOT NULL CHECK (bytes >= 0)
);
