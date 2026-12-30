-- Requests to a media provider that cost money and aren't known to have
-- ended. `print` is a digest of who asked what, and names no one.
CREATE SCHEMA IF NOT EXISTS media;
CREATE TABLE IF NOT EXISTS media.paid_requests (
    print   TEXT        PRIMARY KEY,
    mark    UUID        NOT NULL,
    sent_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS paid_requests_sent_at
    ON media.paid_requests (sent_at);
