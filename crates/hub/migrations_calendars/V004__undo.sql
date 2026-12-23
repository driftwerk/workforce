-- Changes a person made on the screen: what was asked, where it stands, and
-- what takes it back once it is made. A change is its calendar's owner's,
-- and goes with the calendar.
CREATE TABLE undo (
    id uuid PRIMARY KEY,
    calendar uuid NOT NULL REFERENCES calendars (id) ON DELETE CASCADE,
    call jsonb NOT NULL,
    state text NOT NULL CHECK (state IN ('asking', 'done', 'refused', 'failed', 'undone')),
    inverse jsonb,
    said text,
    created_at timestamptz NOT NULL,
    done_at timestamptz,
    undone_at timestamptz
);

CREATE INDEX undo_calendar ON undo (calendar);
CREATE INDEX undo_asking ON undo (created_at) WHERE state = 'asking';
CREATE INDEX undo_created ON undo (created_at);
