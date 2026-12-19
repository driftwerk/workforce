-- What an agent did on its own is read a page at a time, newest first, by
-- actor and action. The audit log is never pruned, so the actor index alone
-- would sort every one of an agent's rows on each page. Additive: an index
-- only.
CREATE INDEX IF NOT EXISTS idx_audit_actor_action ON audit_log(actor, action, id);
