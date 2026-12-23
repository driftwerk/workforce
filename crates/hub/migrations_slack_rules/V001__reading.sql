CREATE SCHEMA IF NOT EXISTS slackrules;

CREATE TABLE IF NOT EXISTS slackrules.reading (
    person     TEXT        NOT NULL,
    team       TEXT        NOT NULL,
    dms        BOOLEAN     NOT NULL DEFAULT false,
    mentions   BOOLEAN     NOT NULL DEFAULT false,
    channels   JSONB       NOT NULL DEFAULT '[]'::jsonb,
    updated_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (person, team)
);

CREATE TABLE IF NOT EXISTS slackrules.rests (
    team   TEXT        NOT NULL,
    method TEXT        NOT NULL,
    until  TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (team, method)
);

CREATE TABLE IF NOT EXISTS slackrules.quotes (
    id           UUID        PRIMARY KEY,
    person       TEXT        NOT NULL,
    team         TEXT        NOT NULL,
    channel      TEXT        NOT NULL,
    ts           TEXT        NOT NULL,
    channel_name TEXT,
    author       TEXT        NOT NULL,
    body         TEXT        NOT NULL,
    permalink    TEXT        NOT NULL,
    direct       BOOLEAN     NOT NULL,
    mentions_me  BOOLEAN     NOT NULL,
    replies      INTEGER     NOT NULL DEFAULT 0,
    kept_at      TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS quotes_by_person ON slackrules.quotes (person, team, kept_at);
