-- Passes requested by GitHub pushes (DW-774): how many were made, and how many
-- of those a completed pass has served.

ALTER TABLE knowledge_pass_slot
    ADD COLUMN IF NOT EXISTS requests        BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS requests_served BIGINT NOT NULL DEFAULT 0;
