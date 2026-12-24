-- Each session turn's end kept once, whatever bosses hear of it (DW-1180):
-- its whole reply, the facts read from it as it was written, and the card
-- the light model makes of it off the person's path. Notices point to it.
-- A conversation's role marks the standing child that watches the sessions
-- no channel holds. Additive: every row there reads as before.
CREATE TABLE IF NOT EXISTS turn_digests (
    id           UUID PRIMARY KEY,
    session      UUID NOT NULL,
    ended_at     TIMESTAMPTZ NOT NULL,
    outcome      TEXT NOT NULL CHECK (outcome IN ('finished', 'asked', 'failed', 'stopped')),
    reply        TEXT NOT NULL,
    reply_chars  INTEGER NOT NULL,
    facts        JSONB NOT NULL,
    digest       JSONB,
    state        TEXT NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'digesting', 'ready', 'plain')),
    claimed_at   TIMESTAMPTZ,
    attempts     INTEGER NOT NULL DEFAULT 0,
    recorded_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (session, ended_at)
);
CREATE INDEX IF NOT EXISTS turn_digests_due ON turn_digests (recorded_at)
    WHERE state IN ('pending', 'digesting');
CREATE INDEX IF NOT EXISTS turn_digests_latest ON turn_digests (session, ended_at DESC);

ALTER TABLE inbox ADD COLUMN IF NOT EXISTS digest UUID
    REFERENCES turn_digests (id) ON DELETE SET NULL;
CREATE INDEX IF NOT EXISTS inbox_digest ON inbox (digest) WHERE digest IS NOT NULL;

ALTER TABLE conversations ADD COLUMN IF NOT EXISTS role TEXT CHECK (role IN ('watch'));
CREATE UNIQUE INDEX IF NOT EXISTS conversations_watch
    ON conversations (parent) WHERE role = 'watch';

-- Each main conversation made before this release is owed `cards:v1`: the
-- one line saying its sessions' turns now reach it as cards, its context
-- given afresh with it.
INSERT INTO owed (conversation, what)
SELECT id, 'cards:v1' FROM conversations
WHERE parent IS NULL AND strpos(scope, '#left-') = 0
ON CONFLICT DO NOTHING;
