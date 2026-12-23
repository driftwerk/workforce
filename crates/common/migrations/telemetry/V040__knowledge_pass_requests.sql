-- Passes asked for by GitHub pushes, coalesced across the replicas (DW-774).
--
-- A push adds one to `requests`. A claim reads the count and the pass it
-- starts, once completed, serves every request up to it: a burst takes one
-- pass, a push during a pass takes one more, and a failed or interrupted
-- pass serves none. Counts rather than times, so the replicas' clocks and
-- pushes in the same instant cannot lose one.

ALTER TABLE knowledge_pass_slot
    ADD COLUMN IF NOT EXISTS requests        BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS requests_served BIGINT NOT NULL DEFAULT 0;
