-- When the person last approved a plan, or its boss did on their words
-- (designs/dw-983-plan-starts-on-machines.md): a plan made before its
-- boss's conversation began runs once approved since. Null on every plan
-- there is: those keep today's meaning.
ALTER TABLE plans ADD COLUMN IF NOT EXISTS approved_at TIMESTAMPTZ;
