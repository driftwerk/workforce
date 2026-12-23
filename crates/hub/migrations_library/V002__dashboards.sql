CREATE TABLE dashboards (
    id uuid PRIMARY KEY,
    owner text NOT NULL,
    name text NOT NULL,
    layout jsonb NOT NULL,
    theme text NOT NULL DEFAULT 'desk',
    revision integer NOT NULL,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE UNIQUE INDEX dashboards_name ON dashboards (owner, lower(name));

CREATE TABLE placements (
    dashboard uuid NOT NULL REFERENCES dashboards (id) ON DELETE CASCADE,
    area text NOT NULL,
    hub text NOT NULL,
    item uuid NOT NULL,
    follow text NOT NULL DEFAULT 'published',
    PRIMARY KEY (dashboard, area)
);

CREATE INDEX placements_item ON placements (hub, item);
