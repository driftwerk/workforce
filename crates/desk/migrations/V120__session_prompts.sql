-- Who gave each prompt Desk put into a session (DW-1131), so its
-- conversation never shows anyone else's words as the person's: the
-- prompt's digest, never its text.
CREATE TABLE session_prompts (
    id UUID PRIMARY KEY,        -- its line message's, when it was one
    session UUID NOT NULL,
    at TIMESTAMPTZ NOT NULL,
    digest BYTEA NOT NULL,
    giver TEXT NOT NULL,        -- 'person' | 'agent' | 'session' | 'desk'
    -- How many words of Desk's stand before and after the giver's own.
    lead INTEGER NOT NULL,
    tail INTEGER NOT NULL,
    -- When the session was first seen to have it.
    heard_at TIMESTAMPTZ
);
CREATE INDEX session_prompts_session ON session_prompts (session, at);
-- Whose words a line message sent in the person's name holds, when they
-- aren't the person's.
ALTER TABLE line_messages ADD COLUMN words TEXT;
-- Whether who gave its prompts was kept from its start: not for a session
-- from before this.
ALTER TABLE sessions ADD COLUMN prompts_kept BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE sessions ALTER COLUMN prompts_kept SET DEFAULT TRUE;
