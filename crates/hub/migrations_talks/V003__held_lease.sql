-- A talk is claimed only by a hub that holds it to the other hub's limits
-- (DW-1252). A replica from before that, still running during an update or
-- back after a rollback, claims with the same statement and would send with
-- all the person's powers there. So a claim says in the row that it holds
-- them: `held_lease`, set with `lease_until` and to the same time. One that
-- doesn't is skipped, so the older replica finds nothing due, and the talk
-- waits for a newer one. The mark goes when its lease ends, whoever ends it,
-- so it never stands for a later claim to the same time. Additive: one
-- column, one function and its trigger.
ALTER TABLE talks.talks ADD COLUMN IF NOT EXISTS held_lease TIMESTAMPTZ;

CREATE OR REPLACE FUNCTION talks.skip_unheld_claim() RETURNS trigger AS $$
BEGIN
    IF NEW.lease_until IS NULL THEN
        NEW.held_lease := NULL;
        RETURN NEW;
    END IF;
    RETURN NULL;
END
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS talks_skip_unheld_claim ON talks.talks;
CREATE TRIGGER talks_skip_unheld_claim
    BEFORE UPDATE ON talks.talks
    FOR EACH ROW
    WHEN ((NEW.lease_until IS NULL AND NEW.held_lease IS NOT NULL)
        OR (NEW.lease_until IS NOT NULL
            AND NEW.lease_until IS DISTINCT FROM OLD.lease_until
            AND NEW.held_lease IS DISTINCT FROM NEW.lease_until))
    EXECUTE FUNCTION talks.skip_unheld_claim();
