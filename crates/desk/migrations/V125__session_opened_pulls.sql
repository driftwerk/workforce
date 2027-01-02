-- The pull requests a session opened, read from its tool calls as they end
-- (VEL-215): the clean-up never closes it over one still open, whatever its
-- summary names. Additive.
CREATE TABLE IF NOT EXISTS session_opened_pulls (
    session_id UUID   NOT NULL,
    owner      TEXT   NOT NULL,
    repo       TEXT   NOT NULL,
    number     BIGINT NOT NULL,
    PRIMARY KEY (session_id, owner, repo, number)
);
