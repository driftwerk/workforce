CREATE TABLE action_log (
  id uuid PRIMARY KEY,
  owner text NOT NULL,
  app uuid NOT NULL REFERENCES entries ON DELETE CASCADE,
  version integer NOT NULL,
  action text NOT NULL,
  agent text NOT NULL,
  call jsonb NOT NULL,
  undo jsonb NOT NULL DEFAULT '[]',
  done_at timestamptz NOT NULL,
  undone_at timestamptz
);
CREATE INDEX action_log_done_at ON action_log (done_at);
