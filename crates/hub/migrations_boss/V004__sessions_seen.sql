-- The sessions known to run, stamped by whoever runs them: each replica its
-- own Desk's, the Mac each machine's from its relay takes. Each holder's
-- stamp holds until its own next stamp leaves the session out, or until
-- `holds_until`; any replica reads them.
CREATE TABLE IF NOT EXISTS sessions_seen (
    session     UUID        NOT NULL,
    holder      TEXT        NOT NULL,
    holds_until TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (session, holder)
);

CREATE INDEX IF NOT EXISTS sessions_seen_holds_until ON sessions_seen (holds_until);
