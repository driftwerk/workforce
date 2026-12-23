CREATE TABLE dashboards_started (
    owner text PRIMARY KEY,
    at timestamptz NOT NULL
);

INSERT INTO dashboards_started (owner, at)
SELECT owner, min(created_at) FROM dashboards GROUP BY owner;
