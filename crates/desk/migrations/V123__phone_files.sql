-- The files a person's phone gives an agent of theirs, which come in pieces
-- and are kept here until each is whole (DW-1217): any copy of the hub may be
-- given the next piece. Additive: new tables.
CREATE TABLE desk_phone_files (
    phone   UUID        NOT NULL REFERENCES desk_phones (id) ON DELETE CASCADE,
    agent   TEXT        NOT NULL CHECK (agent <> ''),
    -- As the phone named it.
    id      UUID        NOT NULL,
    name    TEXT        NOT NULL,
    size    BIGINT      NOT NULL CHECK (size > 0),
    -- How much of it came.
    had     BIGINT      NOT NULL DEFAULT 0 CHECK (had BETWEEN 0 AND size),
    -- Whole, as Desk shows it: its bytes are in the agent's store then.
    staged  JSONB,
    -- Who puts it together now that all of it is here, and when they last
    -- said so.
    staging UUID,
    staging_at TIMESTAMPTZ,
    -- The phone's message that carries it.
    message UUID,
    -- Marked just before its agent is handed it, which has it from then on.
    given   BOOLEAN     NOT NULL DEFAULT FALSE,
    -- The attempt that marked it, which alone may take the mark off: none
    -- once another found it marked.
    giving  UUID        CHECK (given OR giving IS NULL),
    at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (phone, agent, id)
);

CREATE TABLE desk_phone_file_pieces (
    phone  UUID   NOT NULL,
    agent  TEXT   NOT NULL,
    file   UUID   NOT NULL,
    -- Where in the file it begins.
    at     BIGINT NOT NULL,
    bytes  BYTEA  NOT NULL,
    PRIMARY KEY (phone, agent, file, at),
    FOREIGN KEY (phone, agent, file) REFERENCES desk_phone_files (phone, agent, id) ON DELETE CASCADE
);

-- Those let go of that are still in their agents' stores.
CREATE TABLE desk_phone_files_gone (
    agent    TEXT        NOT NULL,
    artifact TEXT        NOT NULL,
    at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (agent, artifact)
);
