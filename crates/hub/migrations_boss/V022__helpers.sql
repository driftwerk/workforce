-- Desk's helpers (DW-1231): a child of a main conversation for one of the
-- person's asks, main itself at work on that request beside it. Its row is
-- a child's row whose item is the ask and whose role says it helps. The
-- role's check widened by one as V014 widened the inbox's kinds, checked
-- on new rows only: every row there reads as before.
ALTER TABLE conversations DROP CONSTRAINT IF EXISTS conversations_role_check;
ALTER TABLE conversations ADD CONSTRAINT conversations_role_check
    CHECK (role IN ('watch', 'helper')) NOT VALID;
