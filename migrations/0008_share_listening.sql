-- Whether others see what this person listens to, and can listen along. What
-- they listen to is only kept in memory.
ALTER TABLE users ADD COLUMN share_listening INTEGER NOT NULL DEFAULT 1 CHECK (share_listening IN (0, 1));
