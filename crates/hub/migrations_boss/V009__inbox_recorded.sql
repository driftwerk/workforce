-- What each session did since a conversation's last roundup is read by when
-- it was recorded (DW-871).
CREATE INDEX IF NOT EXISTS inbox_recorded ON inbox (conversation, recorded_at);
