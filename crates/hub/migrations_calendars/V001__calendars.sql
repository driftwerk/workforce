CREATE TABLE calendars (
    id uuid PRIMARY KEY,
    owner text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('desk', 'google', 'ics', 'mac', 'caldav')),
    account text NOT NULL DEFAULT '',
    remote text NOT NULL DEFAULT '',
    name text NOT NULL,
    colour smallint NOT NULL CHECK (colour BETWEEN 1 AND 8),
    shown boolean NOT NULL DEFAULT true,
    writable boolean NOT NULL,
    agent text NOT NULL,
    every_secs integer,
    position integer NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE UNIQUE INDEX calendars_source ON calendars (owner, kind, account, remote) WHERE kind <> 'desk';
CREATE INDEX calendars_owner ON calendars (owner, position);

CREATE TABLE events (
    id uuid PRIMARY KEY,
    calendar uuid NOT NULL REFERENCES calendars (id) ON DELETE CASCADE,
    series uuid REFERENCES events (id) ON DELETE CASCADE,
    occurrence timestamptz,
    title text NOT NULL,
    notes text NOT NULL DEFAULT '',
    location text NOT NULL DEFAULT '',
    starts_at timestamptz,
    ends_at timestamptz,
    start_date date,
    end_date date,
    zone text,
    busy boolean NOT NULL DEFAULT true,
    rrule text,
    skipped timestamptz[] NOT NULL DEFAULT '{}',
    revision integer NOT NULL DEFAULT 1,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    CHECK ((starts_at IS NOT NULL AND ends_at > starts_at AND start_date IS NULL AND end_date IS NULL)
        OR (start_date IS NOT NULL AND end_date > start_date AND starts_at IS NULL AND ends_at IS NULL)),
    CHECK ((series IS NULL) = (occurrence IS NULL))
);

CREATE INDEX events_calendar ON events (calendar, starts_at, start_date) WHERE series IS NULL;
CREATE UNIQUE INDEX events_changed ON events (series, occurrence) WHERE series IS NOT NULL;

CREATE TABLE ics_snapshots (
    calendar uuid PRIMARY KEY REFERENCES calendars (id) ON DELETE CASCADE,
    events jsonb,
    fingerprint text,
    error text,
    failures integer NOT NULL DEFAULT 0,
    etag text,
    modified text,
    fetched_at timestamptz,
    next_at timestamptz NOT NULL,
    lease_until timestamptz
);

CREATE INDEX ics_snapshots_due ON ics_snapshots (next_at);

CREATE TABLE views (
    id uuid PRIMARY KEY,
    owner text NOT NULL,
    name text NOT NULL,
    calendars uuid[] NOT NULL,
    position integer NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE UNIQUE INDEX views_name ON views (owner, lower(name));
