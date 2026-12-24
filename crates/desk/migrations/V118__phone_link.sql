-- The hub's connection to the relay its phones come through (DW-1073).
-- Additive: new tables and an index.

-- Which copy of the hub holds the connection, until when.
CREATE TABLE desk_phone_link (
    one        BOOLEAN     PRIMARY KEY DEFAULT true CHECK (one),
    holder     UUID,
    held_until TIMESTAMPTZ,
    -- Before it no copy dials, as the relay asked, unless a phone changed.
    next_try   TIMESTAMPTZ,
    CHECK (num_nonnulls(holder, held_until) IN (0, 2))
);
INSERT INTO desk_phone_link DEFAULT VALUES;

-- Phones erased with their person, whose passes the relay still has to
-- forget: their bare ids, until it has.
CREATE TABLE desk_phone_passes_over (
    phone UUID PRIMARY KEY
);

CREATE INDEX desk_phones_pass ON desk_phones (id) WHERE pass_hash IS NOT NULL;
