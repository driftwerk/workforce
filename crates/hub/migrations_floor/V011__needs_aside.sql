-- The needs each person set aside on the floor, as they were then: one is
-- back by itself once its revision is another. `why` is 'not_needed' (they
-- said so) or 'answered' (they answered it elsewhere).
CREATE TABLE floor.needs_aside (
    owner    TEXT NOT NULL,
    need     TEXT NOT NULL,
    revision TEXT NOT NULL,
    why      TEXT NOT NULL,
    at       TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (owner, need)
);
