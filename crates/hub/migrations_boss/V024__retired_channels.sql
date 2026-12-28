-- Work channels retired (DW-1231 §3.5): each channel and plain thread of a
-- main conversation is kept, read-only, as a thread of its DM. `retired_at`
-- says when, and `retired_item` keeps the work it was for once `item` lets
-- it go, so a helper can take that work up later under the same parent.
-- New columns, NULL on every row there: nothing reads as retired until the
-- hub retires it. What a conversation acts on is found by `held_by`, as
-- the sweep asks of every retired child.
ALTER TABLE conversations ADD COLUMN IF NOT EXISTS retired_at TIMESTAMPTZ;
ALTER TABLE conversations ADD COLUMN IF NOT EXISTS retired_item UUID;
CREATE INDEX IF NOT EXISTS work_items_held ON work_items (held_by) WHERE held_by IS NOT NULL;
