CREATE SCHEMA IF NOT EXISTS skill_bank;

CREATE TABLE IF NOT EXISTS skill_bank.grants (
    person     TEXT        NOT NULL,
    skill      TEXT        NOT NULL,
    contract   TEXT        NOT NULL,
    accounts   JSONB       NOT NULL,
    granted_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (person, skill)
);

CREATE INDEX IF NOT EXISTS grants_by_skill ON skill_bank.grants (skill);

CREATE TABLE IF NOT EXISTS skill_bank.reads (
    person     TEXT        NOT NULL,
    skill      TEXT        NOT NULL,
    connection TEXT        NOT NULL,
    account    TEXT        NOT NULL,
    tool       TEXT        NOT NULL,
    read_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS reads_by_grant ON skill_bank.reads (person, skill, read_at DESC);
