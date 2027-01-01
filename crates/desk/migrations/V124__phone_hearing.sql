-- How long each phone has been heard by OpenAI today (UTC), against its daily
-- limit, whichever copy of the hub it asked (DW-1372). Never what it said.
-- Additive: a new table.
CREATE TABLE phone_hearing (
    phone UUID   PRIMARY KEY REFERENCES desk_phones (id) ON DELETE CASCADE,
    day   DATE   NOT NULL,
    ms    BIGINT NOT NULL CHECK (ms >= 0)
);
