CREATE TABLE entries (
    id uuid PRIMARY KEY,
    owner text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('feed', 'widget', 'app')),
    name text NOT NULL,
    description text NOT NULL DEFAULT '',
    shared boolean NOT NULL DEFAULT false,
    agent text NOT NULL,
    head integer NOT NULL,
    published integer,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    deleted_at timestamptz
);

CREATE UNIQUE INDEX entries_name ON entries (owner, kind, lower(name)) WHERE deleted_at IS NULL;
CREATE INDEX entries_owner ON entries (owner, updated_at DESC) WHERE deleted_at IS NULL;

CREATE TABLE versions (
    entry uuid NOT NULL REFERENCES entries (id) ON DELETE CASCADE,
    version integer NOT NULL,
    spec jsonb NOT NULL,
    note text NOT NULL DEFAULT '',
    agent text NOT NULL,
    made_at timestamptz NOT NULL,
    PRIMARY KEY (entry, version)
);

CREATE TABLE feed_snapshots (
    feed uuid PRIMARY KEY REFERENCES entries (id) ON DELETE CASCADE,
    version integer NOT NULL,
    frame jsonb,
    fingerprint text,
    error text,
    failures integer NOT NULL DEFAULT 0,
    sealed_scopes text[] NOT NULL DEFAULT '{}',
    fetched_at timestamptz,
    next_at timestamptz NOT NULL,
    lease_until timestamptz
);

CREATE INDEX feed_snapshots_due ON feed_snapshots (next_at);

CREATE TABLE feed_watches (
    feed uuid NOT NULL REFERENCES entries (id) ON DELETE CASCADE,
    person text NOT NULL,
    until timestamptz NOT NULL,
    PRIMARY KEY (feed, person)
);

CREATE INDEX feed_watches_until ON feed_watches (until);
