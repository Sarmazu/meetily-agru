-- Retained session tombstones fence every future save, including crash recovery.
CREATE TABLE recording_discard_intents (
    session_key TEXT PRIMARY KEY NOT NULL,
    generation TEXT NOT NULL,
    operation_id TEXT NOT NULL UNIQUE,
    inventory TEXT NOT NULL,
    writers_stopped INTEGER NOT NULL DEFAULT 0,
    native_artifacts INTEGER NOT NULL DEFAULT 0,
    meeting_db INTEGER NOT NULL DEFAULT 0,
    native_recovery INTEGER NOT NULL DEFAULT 0,
    indexeddb_recovery INTEGER NOT NULL DEFAULT 0,
    completed INTEGER NOT NULL DEFAULT 0
);
CREATE TRIGGER recording_discard_save_fence BEFORE INSERT ON meetings
WHEN NEW.session_key IS NOT NULL AND EXISTS (
    SELECT 1 FROM recording_discard_intents WHERE session_key = NEW.session_key
)
BEGIN SELECT RAISE(ABORT, 'recording_discarded'); END;
CREATE TRIGGER recording_discard_update_fence BEFORE UPDATE OF session_key ON meetings
WHEN NEW.session_key IS NOT NULL AND EXISTS (
    SELECT 1 FROM recording_discard_intents WHERE session_key = NEW.session_key
)
BEGIN SELECT RAISE(ABORT, 'recording_discarded'); END;
