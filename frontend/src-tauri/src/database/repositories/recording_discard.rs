//! Durable cleanup coordination in the existing application database.
use sqlx::{SqlitePool, Row};
use crate::audio::recording_session::SessionRef;
use crate::audio::recording_discard::Inventory;

#[derive(Clone, Debug)]
pub struct DiscardIntent {
    pub session: SessionRef,
    pub operation_id: String,
    pub inventory: Inventory,
    pub writers_stopped: bool,
    pub native_artifacts: bool,
    pub meeting_db: bool,
    pub native_recovery: bool,
    pub indexeddb_recovery: bool,
}
pub struct RecordingDiscardRepository;
impl RecordingDiscardRepository {
    pub async fn ready(pool: &SqlitePool) -> Result<(), String> {
        // Check the migrated write path without retaining a probe row. A schema
        // SELECT alone would advertise a working button for a read-only DB.
        let mut transaction = pool.begin().await.map_err(|e| e.to_string())?;
        sqlx::query("UPDATE recording_discard_intents SET session_key=session_key WHERE 0").execute(&mut *transaction).await.map_err(|e| e.to_string())?;
        transaction.rollback().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn insert(pool: &SqlitePool, intent: &DiscardIntent) -> Result<(), String> {
        sqlx::query("INSERT INTO recording_discard_intents(session_key,generation,operation_id,inventory) VALUES(?,?,?,?)")
            .bind(&intent.session.session_id).bind(&intent.session.generation).bind(&intent.operation_id)
            .bind(serde_json::to_string(&intent.inventory).map_err(|e| e.to_string())?)
            .execute(pool).await.map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn pending(pool: &SqlitePool) -> Result<Vec<DiscardIntent>, String> {
        let rows = sqlx::query("SELECT * FROM recording_discard_intents WHERE completed = 0 ORDER BY rowid").fetch_all(pool).await.map_err(|e| e.to_string())?;
        rows.into_iter().map(|r| Ok(DiscardIntent {
            session: SessionRef { session_id: r.get("session_key"), generation: r.get("generation") },
            operation_id: r.get("operation_id"), inventory: serde_json::from_str(r.get("inventory")).map_err(|e| e.to_string())?,
            writers_stopped: r.get("writers_stopped"), native_artifacts: r.get("native_artifacts"),
            meeting_db: r.get("meeting_db"), native_recovery: r.get("native_recovery"), indexeddb_recovery: r.get("indexeddb_recovery"),
        })).collect()
    }
    pub async fn tombstones(pool: &SqlitePool) -> Result<Vec<String>, String> {
        sqlx::query_scalar("SELECT session_key FROM recording_discard_intents").fetch_all(pool).await.map_err(|e| e.to_string())
    }
    pub async fn proof(pool: &SqlitePool, operation: &str, layer: &str) -> Result<(), String> {
        let sql = match layer {
            "writers_stopped" => "UPDATE recording_discard_intents SET writers_stopped=1 WHERE operation_id=?",
            "native_artifacts" => "UPDATE recording_discard_intents SET native_artifacts=1 WHERE operation_id=?",
            "meeting_db" => "UPDATE recording_discard_intents SET meeting_db=1 WHERE operation_id=?",
            "native_recovery" => "UPDATE recording_discard_intents SET native_recovery=1 WHERE operation_id=?",
            "indexeddb_recovery" => "UPDATE recording_discard_intents SET indexeddb_recovery=1 WHERE operation_id=?",
            _ => return Err("invalid_cleanup_layer".into()),
        };
        if sqlx::query(sql).bind(operation).execute(pool).await.map_err(|e| e.to_string())?.rows_affected() != 1 { return Err("missing_discard_intent".into()); }
        Ok(())
    }
    pub async fn complete(pool: &SqlitePool, operation: &str) -> Result<bool, String> {
        // Keep only identity after all layer proofs; no audio/text/path retained.
        Ok(sqlx::query("UPDATE recording_discard_intents SET completed=1,inventory='{}' WHERE operation_id=? AND writers_stopped=1 AND native_artifacts=1 AND meeting_db=1 AND native_recovery=1 AND indexeddb_recovery=1")
            .bind(operation).execute(pool).await.map_err(|e| e.to_string())?.rows_affected() == 1)
    }
    pub async fn delete_meeting(pool: &SqlitePool, session: &str) -> Result<(), String> {
        let meeting: Option<String> = sqlx::query_scalar("SELECT id FROM meetings WHERE session_key=?").bind(session).fetch_optional(pool).await.map_err(|e| e.to_string())?;
        if let Some(id) = meeting {
            super::meeting::MeetingsRepository::delete_meeting(pool, &id).await.map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::repositories::transcript::TranscriptsRepository;
    #[tokio::test]
    async fn discard_durable_restart_proofs_and_tombstone_fence_late_save() {
        let root = tempfile::tempdir().unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(root.path().join("synthetic.sqlite")).create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(options.clone()).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let old = TranscriptsRepository::save_transcript(&pool, "synthetic", &[], None, Some("cancelled")).await.unwrap();
        let neighbor = TranscriptsRepository::save_transcript(&pool, "neighbor", &[], None, Some("neighbor")).await.unwrap();
        let legacy = TranscriptsRepository::save_transcript(&pool, "legacy", &[], None, None).await.unwrap();
        let intent = DiscardIntent { session: SessionRef { session_id: "cancelled".into(), generation: "7".into() },
            operation_id: "operation".into(), inventory: Inventory { folder: root.path().join("synthetic") },
            writers_stopped: false, native_artifacts: false, meeting_db: false, native_recovery: false, indexeddb_recovery: false };
        RecordingDiscardRepository::insert(&pool, &intent).await.unwrap();
        assert!(TranscriptsRepository::save_transcript(&pool, "late", &[], None, Some("cancelled")).await.is_err());
        for layer in ["writers_stopped", "native_artifacts", "meeting_db", "native_recovery", "indexeddb_recovery"] {
            assert!(!RecordingDiscardRepository::complete(&pool, "operation").await.unwrap());
            if layer == "meeting_db" {
                RecordingDiscardRepository::delete_meeting(&pool, "cancelled").await.unwrap();
                RecordingDiscardRepository::delete_meeting(&pool, "cancelled").await.unwrap();
            }
            RecordingDiscardRepository::proof(&pool, "operation", layer).await.unwrap();
            // Reopen a connection after each durable boundary, as on restart.
            let reopened = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(options.clone()).await.unwrap();
            let replay = RecordingDiscardRepository::pending(&reopened).await.unwrap();
            assert_eq!(replay[0].operation_id, "operation");
            assert_eq!(replay[0].session, intent.session);
            reopened.close().await;
        }
        assert!(RecordingDiscardRepository::complete(&pool, "operation").await.unwrap());
        assert!(RecordingDiscardRepository::pending(&pool).await.unwrap().is_empty());
        assert!(TranscriptsRepository::save_transcript(&pool, "late after completion", &[], None, Some("cancelled")).await.is_err());
        assert!(!TranscriptsRepository::meeting_matches_session(&pool, &old, "cancelled").await.unwrap());
        assert!(TranscriptsRepository::meeting_matches_session(&pool, &neighbor, "neighbor").await.unwrap());
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM meetings WHERE id=?").bind(legacy).fetch_one(&pool).await.unwrap(), 1);
    }
}
