-- Work channels and threads: a boss conversation that is the child of the
-- person's main one, beside it, with its own turns, inbox and transcript.
-- Its row is the conversation row; these columns say whose child it is,
-- the work it is for (none for a thread), the DM row of main's it hangs on,
-- and where it stands.
--
-- `work_items.held_by`: the conversation of the family that acts on an
-- item, NULL for its root. `charges`: the one conversation of a family
-- that acts on a crew session. Both are checked in the statement that
-- writes, so two conversations running at once never both act.
--
-- New columns, all NULL on the rows there; the inbox's kinds widened by one
-- as V008 widened them, checked on new rows only.
ALTER TABLE conversations ADD COLUMN IF NOT EXISTS parent UUID
    REFERENCES conversations (id) ON DELETE CASCADE;
ALTER TABLE conversations ADD COLUMN IF NOT EXISTS item UUID;
ALTER TABLE conversations ADD COLUMN IF NOT EXISTS channel_state TEXT
    CHECK (channel_state IN ('open', 'done', 'archived'));
ALTER TABLE conversations ADD COLUMN IF NOT EXISTS anchor TEXT;
ALTER TABLE conversations ADD COLUMN IF NOT EXISTS done_at TIMESTAMPTZ;
ALTER TABLE conversations ADD COLUMN IF NOT EXISTS archived_at TIMESTAMPTZ;
ALTER TABLE conversations DROP CONSTRAINT IF EXISTS conversations_child_check;
ALTER TABLE conversations ADD CONSTRAINT conversations_child_check CHECK (
    (parent IS NULL) = (channel_state IS NULL) AND (parent IS NULL) = (anchor IS NULL)
    AND (parent IS NOT NULL OR item IS NULL)) NOT VALID;
CREATE UNIQUE INDEX IF NOT EXISTS conversations_child_item
    ON conversations (parent, item) WHERE parent IS NOT NULL AND item IS NOT NULL;
CREATE INDEX IF NOT EXISTS conversations_children
    ON conversations (parent) WHERE parent IS NOT NULL;

ALTER TABLE work_items ADD COLUMN IF NOT EXISTS held_by UUID
    REFERENCES conversations (id) ON DELETE SET NULL;

CREATE TABLE IF NOT EXISTS charges (
    session      TEXT PRIMARY KEY,
    conversation UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    root         UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    since        TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS charges_conversation ON charges (conversation);
CREATE INDEX IF NOT EXISTS charges_root ON charges (root);

ALTER TABLE inbox DROP CONSTRAINT IF EXISTS inbox_kind_check;
ALTER TABLE inbox ADD CONSTRAINT inbox_kind_check CHECK (kind IN ('turn_end', 'asked', 'request',
    'failed', 'delivery', 'person_elsewhere', 'watch_end', 'limit', 'person', 'handed',
    'preference', 'due', 'quiet', 'carry_on', 'roundup', 'plan', 'channel')) NOT VALID;
