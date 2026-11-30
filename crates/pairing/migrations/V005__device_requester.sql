-- Pairing — who asked for a device request, as an opaque key.
--
-- One anonymous client could fill the hub-wide pending cap and block every
-- new pairing until its codes expired. Device requests now carry a key the
-- hub derives from the client address under its own secret (never the
-- address), and each key may hold only a few live pending requests. The key
-- is cleared once a request is approved, turned down or expires. NULL for
-- requests no per-address cap applies to (an admin's, the hub's own, a
-- loopback client's, and every row that predates this column).
ALTER TABLE device_pairing_requests
    ADD COLUMN IF NOT EXISTS requester TEXT;

CREATE INDEX IF NOT EXISTS idx_device_requests_requester
    ON device_pairing_requests (requester, status);
