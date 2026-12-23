-- What the person did in a boss's Slack thread that the boss hasn't been
-- given yet: each message, edit and delete from when the hub hears of it
-- until it is in the boss's inbox, so a restart loses none of them. Given
-- oldest first by Slack's time, by whichever replica holds a conversation's
-- one live claim; a claim its replica never finished lapses.
--
-- `done` holds the person's words with secrets replaced and identifiers
-- masked, as the inbox keeps them, and Slack's description of each file
-- (its name and where Slack keeps it); `fetched` names those already kept
-- in the artifact store. Neither holds a file's content.
--
-- A new table: no lock on anything that exists.
CREATE TABLE IF NOT EXISTS slack_line (
    id              BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    conversation    UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    key             TEXT NOT NULL,
    said_at         TIMESTAMPTZ NOT NULL,
    workspace       TEXT NOT NULL,
    channel         TEXT NOT NULL,
    thread          TEXT NOT NULL,
    done            JSONB NOT NULL,
    missed          JSONB,
    fetched         JSONB,
    tries           INT NOT NULL DEFAULT 0,
    fetches         INT NOT NULL DEFAULT 0,
    taken_in_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    unfetched_since TIMESTAMPTZ,
    holder          UUID,
    held_until      TIMESTAMPTZ,
    UNIQUE (conversation, key),
    CHECK ((holder IS NULL) = (held_until IS NULL))
);

CREATE INDEX IF NOT EXISTS slack_line_order
    ON slack_line (conversation, said_at, id);
