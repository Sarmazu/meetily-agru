ALTER TABLE meetings ADD COLUMN session_key TEXT;
CREATE UNIQUE INDEX meetings_session_key_unique ON meetings(session_key);
