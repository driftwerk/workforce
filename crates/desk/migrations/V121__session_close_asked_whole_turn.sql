-- A close a cleanup asked for waits for the session's whole turn to end,
-- not just its tool call. Additive.
ALTER TABLE session_close_asked
    ADD COLUMN IF NOT EXISTS whole_turn BOOLEAN NOT NULL DEFAULT false;
