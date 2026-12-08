-- The pull request each session a boss started to fix or merge one works
-- on, and which boss started it (DW-834): the session's work is done once
-- that pull request merges or is closed. A review session's is its
-- `pr_review_sessions` link. Additive.
CREATE TABLE IF NOT EXISTS session_pulls (
    session_id UUID   PRIMARY KEY,
    boss       TEXT   NOT NULL,
    owner      TEXT   NOT NULL,
    repo       TEXT   NOT NULL,
    number     BIGINT NOT NULL
);
