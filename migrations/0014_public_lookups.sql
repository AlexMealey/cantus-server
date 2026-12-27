-- Lookups have a switch of their own, so that turning them off keeps the address.
INSERT INTO settings SELECT 'lookup_enabled', 'true' FROM settings WHERE key = 'lookup_contact';
-- Only services that need no key are asked.
DELETE FROM settings WHERE key = 'lastfm_key';
