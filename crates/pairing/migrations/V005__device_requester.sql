-- Pairing — the client address a device request came from, hashed.
--
-- One anonymous client could fill the hub-wide pending cap and block every
-- new pairing until its codes expired. Device requests now carry the
-- blake3 hash of the address they were asked from, and each address may
-- hold only a few live pending requests. NULL for requests no per-address
-- cap applies to (an admin's, the hub's own, a loopback client's, and every
-- row that predates this column).
ALTER TABLE device_pairing_requests
    ADD COLUMN IF NOT EXISTS requester TEXT;

CREATE INDEX IF NOT EXISTS idx_device_requests_requester
    ON device_pairing_requests (requester, status);
