-- A sign-in to a connection under way (DW-862): every hub instance answers
-- where it is and may cancel it, whichever started it. `ended` is NULL while
-- it is waited on and, once set, never changes. Nothing here is a secret:
-- what the sign-in itself keeps is sealed in the hub's sign-in state. A new
-- table: additive.
CREATE TABLE IF NOT EXISTS connection_flows (
    id        TEXT        PRIMARY KEY,
    person    TEXT        NOT NULL,
    connector TEXT        NOT NULL,
    level     TEXT        NOT NULL,   -- all | agent
    agent     TEXT        NOT NULL DEFAULT '',
    instance  TEXT,
    name      TEXT,
    again     BOOLEAN     NOT NULL,
    ended     JSONB,
    until     TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS connection_flows_until ON connection_flows (until);
