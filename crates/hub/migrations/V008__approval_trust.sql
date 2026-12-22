-- What a person trusts an agent with for the day ("Don't ask again today"):
-- its calls of one tool on one connection ('' for the default one) run
-- without asking them until `until`, the next local midnight when granted.
CREATE TABLE IF NOT EXISTS approval_trust (
    person      TEXT NOT NULL,
    agent       TEXT NOT NULL,
    tool        TEXT NOT NULL,
    connection  TEXT NOT NULL,
    until       TIMESTAMPTZ NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (person, agent, tool, connection)
);
CREATE INDEX IF NOT EXISTS approval_trust_until ON approval_trust (until);
