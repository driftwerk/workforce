-- The ids the person's app gave their messages and answers on Desk's lines
-- (DW-1276), each with a digest of what it asked: one sent again under its id
-- is the message already kept, on whichever copy of the hub it comes to, and
-- one taken back stays so.
CREATE TABLE line_sent (
    id UUID PRIMARY KEY,
    request TEXT NOT NULL,
    at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- `offered`: it is one of the answers its question offers. `asked_turn`: the
-- turn that ended on the question it answers; it goes in only while that is
-- what its session asks.
ALTER TABLE line_messages
    ADD COLUMN offered BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN asked_turn UUID;
