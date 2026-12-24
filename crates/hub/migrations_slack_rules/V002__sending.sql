CREATE TABLE IF NOT EXISTS slackrules.sending (
    person      TEXT        NOT NULL,
    team        TEXT        NOT NULL,
    target      TEXT        NOT NULL,
    voice       TEXT        NOT NULL CHECK (voice IN ('person', 'agent')),
    target_name TEXT        NOT NULL,
    rule        TEXT        NOT NULL CHECK (rule IN ('send', 'never')),
    updated_at  TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (person, team, target, voice)
);

CREATE TABLE IF NOT EXISTS slackrules.drafts (
    id          UUID        PRIMARY KEY,
    person      TEXT        NOT NULL,
    agent       TEXT        NOT NULL,
    voice       TEXT        NOT NULL CHECK (voice IN ('person', 'agent')),
    team        TEXT        NOT NULL,
    workspace   TEXT        NOT NULL,
    bot         TEXT,
    boss        UUID,
    channel     TEXT,
    target      TEXT        NOT NULL,
    target_name TEXT        NOT NULL,
    direct      BOOLEAN     NOT NULL,
    thread_ts   TEXT,
    quote       UUID,
    text        TEXT        NOT NULL,
    state       TEXT        NOT NULL CHECK (state IN ('held', 'sending', 'sent', 'discarded', 'unsure')),
    why         TEXT,
    sent_ts     TEXT,
    permalink   TEXT,
    created_at  TIMESTAMPTZ NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS drafts_by_person ON slackrules.drafts (person, created_at);
