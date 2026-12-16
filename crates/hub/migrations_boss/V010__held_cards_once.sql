-- One open held card per thing that needs the person (DW-871): a card put
-- again, on any replica, while one of it waits is the one waiting; once it
-- leaves through a roundup or is settled, the next is a new row.
CREATE UNIQUE INDEX IF NOT EXISTS held_card_once ON held (conversation, about)
    WHERE kind = 'needs_you' AND about IS NOT NULL AND roundup IS NULL AND settled_at IS NULL;
