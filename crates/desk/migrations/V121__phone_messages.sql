-- What became of each message a person sent an agent from a phone (DW-1253),
-- so the phone is told it whichever copy of the hub ran its turn, and one
-- taken back before its turn is never answered. Never what it said.
-- Additive: a new table.
CREATE TABLE desk_phone_messages (
    phone   UUID        NOT NULL REFERENCES desk_phones (id) ON DELETE CASCADE,
    agent   TEXT        NOT NULL CHECK (agent <> ''),
    -- As the phone named it.
    id      UUID        NOT NULL,
    -- 'waiting' | 'answering' | 'answered' | 'unanswered' | 'failed' | 'stopped'
    state   TEXT        NOT NULL,
    -- Whether the agent's conversation holds it.
    kept    BOOLEAN     NOT NULL DEFAULT FALSE,
    -- The conversation's messages that answer it.
    replies TEXT[]      NOT NULL DEFAULT '{}',
    said_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- When it came to `state`.
    at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (phone, agent, id)
);
CREATE INDEX desk_phone_messages_said ON desk_phone_messages (phone, said_at);
