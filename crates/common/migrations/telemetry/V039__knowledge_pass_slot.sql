-- When the hub-wide code indexing pass last completed, shared by the
-- replicas (DW-1004). Before this, each hub slept a full interval from its
-- own boot, so frequent restarts put indexing off for ever.
--
-- One row. The leader claims the slot when a pass is due: the claim sets
-- `not_before` to the end of a lease it renews while the pass runs, so no
-- other replica starts one meanwhile, and a pass whose hub died is claimed
-- again once the lease runs out. A completed pass sets `last_completed_at`;
-- a failed one only puts `not_before` off, so it is retried later, not at
-- once. No row: no pass has completed, and the first claim makes it.
--
-- V039: after V038. Refinery refuses a lower version found after a higher
-- one was applied.

CREATE TABLE IF NOT EXISTS knowledge_pass_slot (
    only_one          INTEGER PRIMARY KEY CHECK (only_one = 1),
    last_completed_at TIMESTAMPTZ,
    not_before        TIMESTAMPTZ NOT NULL,
    claimed_by        TEXT,
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
