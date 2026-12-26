-- The ids the person's app gave their messages and answers on Desk's lines
-- (DW-1215): one sent again under its id is the message already kept, on
-- whichever copy of the hub it comes to, and one taken back stays so.
CREATE TABLE line_sent (
    id UUID PRIMARY KEY,
    at TIMESTAMPTZ NOT NULL DEFAULT now()
);
