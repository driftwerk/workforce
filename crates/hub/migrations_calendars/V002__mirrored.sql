CREATE TABLE mirrored (
    calendar uuid NOT NULL REFERENCES calendars (id) ON DELETE CASCADE,
    key text NOT NULL,
    uid text,
    occurrence timestamptz,
    event jsonb NOT NULL,
    starts_at timestamptz NOT NULL,
    ends_at timestamptz NOT NULL,
    PRIMARY KEY (calendar, key)
);

CREATE INDEX mirrored_window ON mirrored (calendar, starts_at);

CREATE TABLE mirror_state (
    calendar uuid PRIMARY KEY REFERENCES calendars (id) ON DELETE CASCADE,
    synced_from timestamptz NOT NULL,
    synced_to timestamptz NOT NULL,
    synced_at timestamptz NOT NULL,
    fingerprint text NOT NULL
);
