-- How a conversation boss honours the person's update settings (DW-871).
--
-- `update_settings`: the person's own settings for a conversation whose
-- boss's config isn't theirs, only the keys they set, by their
-- `[oversight.updates]` names, laid over the boss's.
--
-- `held`: what the hub held for the next roundup, or kept for when the
-- person asks, in place of telling them. One row per id, so a retried or
-- raced hold is one; a row leaves through a roundup (`roundup`) or is
-- settled when its card was answered meanwhile. A folded row goes with its
-- roundup when that is pruned.
--
-- `roundups`: each roundup slot of a conversation, made once however many
-- replicas sweep (`UNIQUE (conversation, slot)`), with its notice in the
-- same transaction. A slot the boss didn't tell in time is claimed by one
-- replica (`posting`, `claimed_at`) and posted plainly; a claim whose
-- replica never finished lapses.
--
-- New tables, and the inbox's kinds widened by one: no lock held for long.
ALTER TABLE inbox DROP CONSTRAINT IF EXISTS inbox_kind_check;
ALTER TABLE inbox ADD CONSTRAINT inbox_kind_check CHECK (kind IN ('turn_end', 'asked', 'request',
    'failed', 'delivery', 'person_elsewhere', 'watch_end', 'limit', 'person', 'handed',
    'preference', 'due', 'quiet', 'carry_on', 'roundup'));

CREATE TABLE IF NOT EXISTS update_settings (
    conversation UUID PRIMARY KEY REFERENCES conversations (id) ON DELETE CASCADE,
    settings     JSONB NOT NULL CHECK (jsonb_typeof(settings) = 'object'),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by   TEXT NOT NULL CHECK (updated_by IN ('desk', 'chat'))
);

CREATE TABLE IF NOT EXISTS roundups (
    id           UUID PRIMARY KEY,
    conversation UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    slot         TEXT NOT NULL,
    state        TEXT NOT NULL CHECK (state IN ('due', 'posting', 'told', 'skipped')),
    due_at       TIMESTAMPTZ NOT NULL,
    claimed_at   TIMESTAMPTZ,
    told_at      TIMESTAMPTZ,
    row_id       TEXT,
    by_boss      BOOLEAN NOT NULL DEFAULT false,
    UNIQUE (conversation, slot),
    CHECK (state <> 'posting' OR claimed_at IS NOT NULL),
    CHECK ((state = 'told') = (told_at IS NOT NULL))
);

CREATE INDEX IF NOT EXISTS roundups_due ON roundups (due_at) WHERE state IN ('due', 'posting');
CREATE INDEX IF NOT EXISTS roundups_last ON roundups (conversation, due_at DESC);
CREATE INDEX IF NOT EXISTS roundups_done ON roundups (due_at) WHERE state IN ('told', 'skipped');

CREATE TABLE IF NOT EXISTS held (
    id           UUID PRIMARY KEY,
    conversation UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    kind         TEXT NOT NULL CHECK (kind IN ('problem', 'finished', 'progress', 'routine',
                     'needs_you', 'stopped', 'decision')),
    keeping      TEXT NOT NULL CHECK (keeping IN ('hold', 'keep')),
    about        TEXT,
    text         TEXT NOT NULL,
    card         JSONB,
    at           TIMESTAMPTZ NOT NULL,
    roundup      UUID REFERENCES roundups (id) ON DELETE CASCADE,
    settled_at   TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS held_open ON held (conversation, at)
    WHERE roundup IS NULL AND settled_at IS NULL;
CREATE INDEX IF NOT EXISTS held_about ON held (conversation, about)
    WHERE roundup IS NULL AND settled_at IS NULL;
CREATE INDEX IF NOT EXISTS held_settled ON held (settled_at) WHERE settled_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS held_roundup ON held (roundup) WHERE roundup IS NOT NULL;
