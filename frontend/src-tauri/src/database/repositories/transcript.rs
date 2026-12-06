use crate::api::{TranscriptSearchResult, TranscriptSegment};
use chrono::Utc;
use sqlx::{Connection, Error as SqlxError, SqlitePool};
use log::{error, info};
use uuid::Uuid;

pub struct TranscriptsRepository;

impl TranscriptsRepository {
    /// Saves a new meeting and its associated transcript segments.
    /// This function uses a transaction to ensure that either both the meeting
    /// and all its transcripts are saved, or none of them are.
    pub async fn save_transcript(
        pool: &SqlitePool,
        meeting_title: &str,
        transcripts: &[TranscriptSegment],
        folder_path: Option<String>,
        session_key: Option<&str>,
    ) -> Result<String, SqlxError> {
        let meeting_id = format!("meeting-{}", Uuid::new_v4());

        let mut conn = pool.acquire().await?;
        let mut transaction = conn.begin().await?;

        let now = Utc::now();

        // The migration's BEFORE INSERT guard checks the retained discard
        // tombstone inside this same writer transaction, before conflict handling.
        // A queued pre-discard save either commits first and is deleted by cleanup,
        // or is rejected here after intent commit; nullable legacy keys are exempt.
        // 1. Create the new meeting
        let result = sqlx::query(
            "INSERT INTO meetings (id, title, created_at, updated_at, folder_path, session_key) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(session_key) DO NOTHING",
        )
        .bind(&meeting_id)
        .bind(meeting_title)
        .bind(now)
        .bind(now)
        .bind(&folder_path)
        .bind(session_key)
        .execute(&mut *transaction)
        .await;

        if result?.rows_affected() == 0 {
            // INSERT is the first statement: SQLite serializes writers before any
            // lookup, avoiding deferred read-to-write upgrades on concurrent retries.
            let existing: String = sqlx::query_scalar("SELECT id FROM meetings WHERE session_key = ?")
                .bind(session_key).fetch_one(&mut *transaction).await?;
            transaction.commit().await?;
            return Ok(existing);
        }

        info!("Successfully created meeting with id: {}", meeting_id);

        // 2. Save each transcript segment with audio timing fields
        for segment in transcripts {
            let transcript_id = format!("transcript-{}", Uuid::new_v4());
            let result = sqlx::query(
                "INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time, duration)
                 VALUES (?, ?, ?, ?, ?, ?, ?)"
            )
            .bind(&transcript_id)
            .bind(&meeting_id)
            .bind(&segment.text)
            .bind(&segment.timestamp)
            .bind(segment.audio_start_time)
            .bind(segment.audio_end_time)
            .bind(segment.duration)
            .execute(&mut *transaction)
            .await;

            if let Err(e) = result {
                error!("Failed to save transcript segment for meeting {}", meeting_id);
                transaction.rollback().await?;
                return Err(e);
            }
        }

        info!(
            "Successfully saved {} transcript segments for meeting {}",
            transcripts.len(),
            meeting_id
        );

        // Commit the transaction
        transaction.commit().await?;

        Ok(meeting_id)
    }

    /// Repository commit proof for the native correlated acknowledgement.
    pub async fn meeting_matches_session(pool: &SqlitePool, meeting_id: &str, session_key: &str) -> Result<bool, SqlxError> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM meetings WHERE id = ? AND session_key = ?)")
            .bind(meeting_id).bind(session_key).fetch_one(pool).await
    }

    /// Searches for a query string within the transcripts.
    /// It returns a list of matching transcripts with context.
    pub async fn search_transcripts(
        pool: &SqlitePool,
        query: &str,
    ) -> Result<Vec<TranscriptSearchResult>, SqlxError> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }

        let search_query = format!("%{}%", query.to_lowercase());

        let rows = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT m.id, m.title, t.transcript, t.timestamp
             FROM meetings m
             JOIN transcripts t ON m.id = t.meeting_id
             WHERE LOWER(t.transcript) LIKE ?",
        )
        .bind(&search_query)
        .fetch_all(pool)
        .await?;

        let results = rows
            .into_iter()
            .map(|(id, title, transcript, timestamp)| {
                let match_context = Self::get_match_context(&transcript, query);
                TranscriptSearchResult {
                    id,
                    title,
                    match_context,
                    timestamp,
                }
            })
            .collect();

        Ok(results)
    }

    /// Helper function to extract a snippet of text around the first match of a query.
    fn get_match_context(transcript: &str, query: &str) -> String {
        let transcript_lower = transcript.to_lowercase();
        let query_lower = query.to_lowercase();

        match transcript_lower.find(&query_lower) {
            Some(match_index) => {
                let start_index = match_index.saturating_sub(100);
                let end_index = (match_index + query.len() + 100).min(transcript.len());

                let mut context = String::new();
                if start_index > 0 {
                    context.push_str("...");
                }
                context.push_str(&transcript[start_index..end_index]);
                if end_index < transcript.len() {
                    context.push_str("...");
                }
                context
            }
            None => transcript.chars().take(200).collect(), // Fallback to the start of the transcript
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    async fn database() -> (tempfile::TempDir, SqlitePool) {
        let directory = tempfile::tempdir().unwrap();
        let options = SqliteConnectOptions::new()
            .filename(directory.path().join("synthetic.sqlite"))
            .create_if_missing(true)
            .busy_timeout(std::time::Duration::from_secs(10));
        let pool = SqlitePoolOptions::new().max_connections(4).connect_with(options).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        (directory, pool)
    }
    fn segments() -> Vec<TranscriptSegment> {
        vec![TranscriptSegment { id: "synthetic-segment".into(), text: "Synthetic transcript".into(), timestamp: "00:01".into(), audio_start_time: Some(1.0), audio_end_time: Some(2.0), duration: Some(1.0) }]
    }
    #[tokio::test]
    async fn concurrent_and_post_commit_crash_retry_return_one_meeting_and_segments() {
        let (_directory, pool) = database().await;
        let segments = segments();
        let (first, second) = tokio::join!(
            TranscriptsRepository::save_transcript(&pool, "synthetic", &segments, None, Some("session-one")),
            TranscriptsRepository::save_transcript(&pool, "retry", &segments, None, Some("session-one"))
        );
        let first = first.unwrap();
        assert_eq!(second.unwrap(), first);
        // Simulate loss of the returned result/ack after commit, then retry.
        assert_eq!(TranscriptsRepository::save_transcript(&pool, "crash retry", &[], None, Some("session-one")).await.unwrap(), first);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM meetings").fetch_one(&pool).await.unwrap(), 1);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM transcripts").fetch_one(&pool).await.unwrap(), 1);
        assert!(TranscriptsRepository::meeting_matches_session(&pool, &first, "session-one").await.unwrap());
        assert!(!TranscriptsRepository::meeting_matches_session(&pool, &first, "other-session").await.unwrap());
    }
    #[tokio::test]
    async fn nullable_key_keeps_legacy_saves_independent_and_migration_preserves_rows() {
        let (_directory, pool) = database().await;
        let one = TranscriptsRepository::save_transcript(&pool, "legacy", &segments(), None, None).await.unwrap();
        let two = TranscriptsRepository::save_transcript(&pool, "legacy", &segments(), None, None).await.unwrap();
        assert_ne!(one, two);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM meetings WHERE session_key IS NULL").fetch_one(&pool).await.unwrap(), 2);
    }
    #[tokio::test]
    async fn segment_failure_rolls_back_the_meeting_and_key() {
        let (_directory, pool) = database().await;
        sqlx::query("CREATE TRIGGER synthetic_failure BEFORE INSERT ON transcripts BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END").execute(&pool).await.unwrap();
        assert!(TranscriptsRepository::save_transcript(&pool, "synthetic", &segments(), None, Some("retryable-session")).await.is_err());
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM meetings").fetch_one(&pool).await.unwrap(), 0);
        sqlx::query("DROP TRIGGER synthetic_failure").execute(&pool).await.unwrap();
        assert!(TranscriptsRepository::save_transcript(&pool, "retry", &segments(), None, Some("retryable-session")).await.is_ok());
    }
}
