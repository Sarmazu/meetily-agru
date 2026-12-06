// Retranscription module - allows re-processing stored audio with different settings

use super::common::{create_transcript_segments, split_segment_at_silence, write_transcripts_json};
use super::constants::AUDIO_EXTENSIONS;
use crate::audio::decoder::decode_audio_file;
use crate::audio::vad::get_speech_chunks_with_progress;
use crate::config::{DEFAULT_PARAKEET_MODEL, DEFAULT_WHISPER_MODEL};
use crate::gigaam_engine::provider::GigaamSelection;
use crate::parakeet_engine::ParakeetEngine;
use crate::state::AppState;
use crate::whisper_engine::WhisperEngine;
use anyhow::{anyhow, Result};
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, Runtime};

/// Global flag to track if retranscription is in progress
static RETRANSCRIPTION_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Global flag to signal cancellation
static RETRANSCRIPTION_CANCELLED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
tokio::task_local! {
    static RETRANSCRIPTION_TEST_CONTEXT: Arc<gigaam_retranscription_tests::WorkerContext>;
}

#[cfg(test)]
static RETRANSCRIPTION_TEST_LOCK: once_cell::sync::Lazy<Arc<tokio::sync::Mutex<()>>> =
    once_cell::sync::Lazy::new(|| Arc::new(tokio::sync::Mutex::new(())));

#[cfg(test)]
struct RetranscriptionTestFlags {
    _lock: tokio::sync::OwnedMutexGuard<()>,
    active: bool,
    cancelled: bool,
}
#[cfg(test)]
impl RetranscriptionTestFlags {
    async fn acquire() -> Self {
        let lock = RETRANSCRIPTION_TEST_LOCK.clone().lock_owned().await;
        Self {
            _lock: lock,
            active: RETRANSCRIPTION_IN_PROGRESS.swap(false, Ordering::SeqCst),
            cancelled: RETRANSCRIPTION_CANCELLED.swap(false, Ordering::SeqCst),
        }
    }
}
#[cfg(test)]
impl Drop for RetranscriptionTestFlags {
    fn drop(&mut self) {
        RETRANSCRIPTION_IN_PROGRESS.store(self.active, Ordering::SeqCst);
        RETRANSCRIPTION_CANCELLED.store(self.cancelled, Ordering::SeqCst);
    }
}

/// RAII guard for RETRANSCRIPTION_IN_PROGRESS flag
/// Ensures flag is cleared even if retranscription panics or returns early
struct RetranscriptionGuard;

impl RetranscriptionGuard {
    /// Create guard and set flag atomically
    fn acquire() -> Result<Self, String> {
        if RETRANSCRIPTION_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("Retranscription already in progress".to_string());
        }
        Ok(RetranscriptionGuard)
    }
}

impl Drop for RetranscriptionGuard {
    fn drop(&mut self) {
        RETRANSCRIPTION_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

/// VAD redemption time in milliseconds - bridges natural pauses in speech
/// Batch processing needs longer redemption (2000ms) than the live pipeline
/// (500ms) because the entire file is processed at once by VAD with no
/// latency requirement, and short redemption fragments speech at every
/// natural sentence/topic pause (500ms-2s)
const VAD_REDEMPTION_TIME_MS: u32 = 2000;

/// Progress update emitted during retranscription
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionProgress {
    pub meeting_id: String,
    pub stage: String, // "decoding", "transcribing", "saving"
    pub progress_percentage: u32,
    pub message: String,
}

/// Result of retranscription
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionResult {
    pub meeting_id: String,
    pub segments_count: usize,
    pub duration_seconds: f64,
    pub language: Option<String>,
}

/// Error during retranscription
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionError {
    pub meeting_id: String,
    pub error: String,
}

/// Check if retranscription is currently in progress
pub fn is_retranscription_in_progress() -> bool {
    RETRANSCRIPTION_IN_PROGRESS.load(Ordering::SeqCst)
}

/// Cancel ongoing retranscription
pub fn cancel_retranscription() {
    RETRANSCRIPTION_CANCELLED.store(true, Ordering::SeqCst);
}

/// Start retranscription of a meeting's audio
pub async fn start_retranscription<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
) -> Result<RetranscriptionResult> {
    let selection = super::common::capture_gigaam_selection(
        &app,
        provider.as_deref(),
        model.as_deref(),
        language.as_deref(),
    )
    .await?;
    start_retranscription_captured(
        app,
        meeting_id,
        meeting_folder_path,
        language,
        model,
        provider,
        selection,
    )
    .await
}

async fn start_retranscription_captured<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    selection: Option<GigaamSelection>,
) -> Result<RetranscriptionResult> {
    // Acquire guard - ensures flag is cleared even on panic/early return
    let _guard = RetranscriptionGuard::acquire().map_err(|e| anyhow!(e))?;

    // Reset cancellation flag
    RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);

    let use_parakeet = provider.as_deref() == Some("parakeet");
    let use_gigaam = selection.is_some();
    let result = run_retranscription(
        app.clone(),
        meeting_id.clone(),
        meeting_folder_path,
        language,
        model,
        provider,
        selection,
    )
    .await;

    // Unload the engine after the batch job (success, failure, or cancellation)
    if !use_gigaam {
        super::common::unload_engine_after_batch(use_parakeet).await;
    }

    // Guard will automatically clear flag on drop
    // No need for manual: RETRANSCRIPTION_IN_PROGRESS.store(false, Ordering::SeqCst);

    match &result {
        Ok(res) => {
            let _ = app.emit(
                "retranscription-complete",
                serde_json::json!({
                    "meeting_id": res.meeting_id,
                    "segments_count": res.segments_count,
                    "duration_seconds": res.duration_seconds,
                    "language": res.language
                }),
            );
        }
        Err(e) => {
            let _ = app.emit(
                "retranscription-error",
                RetranscriptionError {
                    meeting_id: meeting_id.clone(),
                    error: e.to_string(),
                },
            );
        }
    }

    result
}

/// Find audio file in meeting folder
/// Tries common names first, then scans for any file with an audio extension
fn find_audio_file(folder: &Path) -> Result<PathBuf> {
    let candidates = [
        "audio.mp4",
        "audio.m4a",
        "audio.wav",
        "audio.mp3",
        "audio.flac",
        "audio.ogg",
        "recording.mp4",
        "audio.mkv",
        "audio.webm",
        "audio.wma",
    ];

    for name in candidates {
        let path = folder.join(name);
        if path.exists() {
            return Ok(path);
        }
    }

    // Fallback: scan folder for any file with an audio extension
    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(ext) = path.extension() {
                let ext = ext.to_string_lossy().to_lowercase();
                if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
                    return Ok(path);
                }
            }
        }
    }

    Err(anyhow!("No audio file found in: {}", folder.display()))
}

/// Internal function to run retranscription
async fn run_retranscription<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    selection: Option<GigaamSelection>,
) -> Result<RetranscriptionResult> {
    let use_gigaam = selection.is_some();
    let folder_path = PathBuf::from(&meeting_folder_path);
    let audio_path = find_audio_file(&folder_path)?;

    // Determine which provider to use (default to whisper)
    let use_parakeet = provider.as_deref() == Some("parakeet");

    info!(
        "Starting retranscription for meeting {} with language {:?}, model {:?}, provider {:?}",
        meeting_id, language, model, provider
    );

    // Emit progress: decoding
    emit_progress(&app, &meeting_id, "decoding", 5, "Decoding audio file...");

    // Check for cancellation
    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(anyhow!("Retranscription cancelled"));
    }

    // Decode the audio file (CPU-intensive, run in blocking task)
    let path_for_decode = audio_path.clone();
    let decoded = tokio::task::spawn_blocking(move || decode_audio_file(&path_for_decode))
        .await
        .map_err(|e| anyhow!("Decode task panicked: {}", e))??;
    let duration_seconds = decoded.duration_seconds;

    info!(
        "Decoded audio: {:.2}s, {}Hz, {} channels",
        duration_seconds, decoded.sample_rate, decoded.channels
    );

    emit_progress(
        &app,
        &meeting_id,
        "decoding",
        15,
        "Converting audio format...",
    );

    // Check for cancellation
    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(anyhow!("Retranscription cancelled"));
    }

    // Convert to 16kHz mono format (CPU-intensive, run in blocking task)
    let audio_samples = tokio::task::spawn_blocking(move || decoded.to_whisper_format())
        .await
        .map_err(|e| anyhow!("Resample task panicked: {}", e))?;
    info!(
        "Converted to 16kHz mono format: {} samples",
        audio_samples.len()
    );

    emit_progress(&app, &meeting_id, "vad", 20, "Detecting speech segments...");

    // Check for cancellation
    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(anyhow!("Retranscription cancelled"));
    }

    // Use VAD to find natural speech boundaries (same approach as live transcription)
    // IMPORTANT: Run VAD in a blocking task to avoid blocking the async runtime
    // For large files (35+ minutes), VAD processing can take several minutes
    let app_for_vad = app.clone();
    let meeting_id_for_vad = meeting_id.clone();

    let speech_segments = tokio::task::spawn_blocking(move || {
        get_speech_chunks_with_progress(
            &audio_samples,
            VAD_REDEMPTION_TIME_MS,
            |vad_progress, segments_found| {
                // Map VAD progress (0-100) to overall progress (20-25)
                let overall_progress = 20 + (vad_progress as f32 * 0.05) as u32;
                emit_progress(
                    &app_for_vad,
                    &meeting_id_for_vad,
                    "vad",
                    overall_progress,
                    &format!(
                        "Detecting speech segments... {}% ({} found)",
                        vad_progress, segments_found
                    ),
                );

                // Return false to cancel if cancellation requested
                !RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst)
            },
        )
    })
    .await
    .map_err(|e| anyhow!("VAD task panicked: {}", e))?
    .map_err(|e| anyhow!("VAD processing failed: {}", e))?;

    let total_segments = speech_segments.len();
    info!(
        "VAD detected {} speech segments (redemption_time={}ms)",
        total_segments, VAD_REDEMPTION_TIME_MS
    );

    // Diagnostic: log segment duration distribution
    if !speech_segments.is_empty() {
        let durations_ms: Vec<f64> = speech_segments
            .iter()
            .map(|s| s.end_timestamp_ms - s.start_timestamp_ms)
            .collect();
        let total_speech_ms: f64 = durations_ms.iter().sum();
        let avg_duration = total_speech_ms / durations_ms.len() as f64;
        let min_duration = durations_ms.iter().cloned().fold(f64::INFINITY, f64::min);
        let max_duration = durations_ms
            .iter()
            .cloned()
            .fold(f64::NEG_INFINITY, f64::max);
        info!(
            "VAD segment stats: avg={:.0}ms, min={:.0}ms, max={:.0}ms, total_speech={:.1}s/{:.1}s ({:.0}%)",
            avg_duration, min_duration, max_duration,
            total_speech_ms / 1000.0, duration_seconds,
            (total_speech_ms / 1000.0 / duration_seconds) * 100.0
        );
        // Log first 10 segments for detailed inspection
        for (i, seg) in speech_segments.iter().take(10).enumerate() {
            let dur = seg.end_timestamp_ms - seg.start_timestamp_ms;
            debug!(
                "  Segment {}: {:.0}ms-{:.0}ms ({:.0}ms, {} samples)",
                i,
                seg.start_timestamp_ms,
                seg.end_timestamp_ms,
                dur,
                seg.samples.len()
            );
        }
        if total_segments > 10 {
            debug!("  ... and {} more segments", total_segments - 10);
        }
    }

    if total_segments == 0 {
        warn!("No speech detected in audio");
        return Err(anyhow!("No speech detected in audio file"));
    }

    emit_progress(
        &app,
        &meeting_id,
        "transcribing",
        25,
        "Loading transcription engine...",
    );

    // Initialize the appropriate engine once (not per-segment)
    let gigaam_provider: Option<
        Arc<dyn crate::audio::transcription::provider::TranscriptionProvider>,
    > = if let Some(selection) = selection {
        #[cfg(test)]
        let injected = RETRANSCRIPTION_TEST_CONTEXT
            .try_with(|context| {
                if let Some(opened) = &context.opened {
                    let _ = opened.send(selection.clone());
                }
                context.provider.lock().unwrap().take()
            })
            .ok()
            .flatten();
        #[cfg(not(test))]
        let injected: Option<
            Arc<dyn crate::audio::transcription::provider::TranscriptionProvider>,
        > = None;
        Some(match injected {
            Some(provider) => provider,
            None => super::common::open_gigaam_provider(&app, selection).await?,
        })
    } else {
        None
    };
    let whisper_engine = if !use_parakeet && !use_gigaam {
        Some(get_or_init_whisper(&app, model.as_deref()).await?)
    } else {
        None
    };
    let parakeet_engine = if use_parakeet {
        Some(get_or_init_parakeet(&app, model.as_deref()).await?)
    } else {
        None
    };

    // Split very long segments at silence boundaries for better transcription quality.
    // Hard cuts at arbitrary sample positions lose words at boundaries. Instead, scan
    // for the lowest-energy window near the target split point and cut there.
    const MAX_SEGMENT_SAMPLES: usize = 25 * 16000; // 25 seconds at 16kHz

    let mut processable_segments: Vec<crate::audio::vad::SpeechSegment> = Vec::new();
    for segment in &speech_segments {
        if segment.samples.len() > MAX_SEGMENT_SAMPLES {
            debug!(
                "Splitting large segment ({:.0}ms, {} samples) at silence boundaries",
                segment.end_timestamp_ms - segment.start_timestamp_ms,
                segment.samples.len()
            );

            let sub_segments = split_segment_at_silence(segment, MAX_SEGMENT_SAMPLES);
            debug!("Split into {} sub-segments", sub_segments.len());
            processable_segments.extend(sub_segments);
        } else {
            processable_segments.push(segment.clone());
        }
    }

    let processable_count = processable_segments.len();
    info!(
        "Processing {} segments (after splitting)",
        processable_count
    );

    // Process each speech segment with progress updates
    let mut all_transcripts: Vec<(String, f64, f64)> = Vec::new(); // (text, start_ms, end_ms)
    let mut total_confidence = 0.0f32;

    for (i, segment) in processable_segments.iter().enumerate() {
        // Check for cancellation before each segment
        if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
            return Err(anyhow!("Retranscription cancelled"));
        }

        // Calculate progress (25% to 80% range for transcription)
        let progress = 25 + ((i as f32 / processable_count as f32) * 55.0) as u32;
        let segment_duration_sec = (segment.end_timestamp_ms - segment.start_timestamp_ms) / 1000.0;
        emit_progress(
            &app,
            &meeting_id,
            "transcribing",
            progress,
            &format!(
                "Transcribing segment {} of {} ({:.1}s)...",
                i + 1,
                processable_count,
                segment_duration_sec
            ),
        );

        // Skip very short segments (< 100ms of audio = 1600 samples at 16kHz)
        if segment.samples.len() < 1600 {
            debug!(
                "Skipping short segment {} with {} samples",
                i,
                segment.samples.len()
            );
            continue;
        }

        // Transcribe this segment
        let (text, conf) = if let Some(engine) = &gigaam_provider {
            let text =
                super::common::transcribe_gigaam_audio(engine.as_ref(), segment.samples.clone())
                    .await
                    .map_err(|e| anyhow!("GigaAM transcription failed on segment {}: {}", i, e))?;
            (text, None)
        } else if use_parakeet {
            let engine = parakeet_engine.as_ref().unwrap();
            let text = engine
                .transcribe_audio(segment.samples.clone())
                .await
                .map_err(|e| anyhow!("Parakeet transcription failed on segment {}: {}", i, e))?;
            (text, Some(0.9f32))
        } else {
            let engine = whisper_engine.as_ref().unwrap();
            let (text, conf, _) = engine
                .transcribe_audio_with_confidence(segment.samples.clone(), language.clone())
                .await
                .map_err(|e| anyhow!("Whisper transcription failed on segment {}: {}", i, e))?;
            (text, Some(conf))
        };

        // Skip empty transcripts
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if let Some(conf) = conf {
                debug!(
                    "Segment {}/{}: {:.1}s, conf={:.2}, text='{}'",
                    i + 1,
                    processable_count,
                    segment_duration_sec,
                    conf,
                    if trimmed.len() > 80 {
                        let mut end = 80;
                        while !trimmed.is_char_boundary(end) {
                            end -= 1;
                        }
                        &trimmed[..end]
                    } else {
                        trimmed
                    }
                );
                total_confidence += conf;
            }
            all_transcripts.push((text, segment.start_timestamp_ms, segment.end_timestamp_ms));
        } else {
            debug!(
                "Segment {}/{}: {:.1}s — empty transcription",
                i + 1,
                processable_count,
                segment_duration_sec
            );
        }
    }

    if use_gigaam && all_transcripts.is_empty() {
        return Err(anyhow!("No speech transcribed from audio file"));
    }
    let transcribed_count = all_transcripts.len();
    let avg_confidence = if transcribed_count > 0 {
        total_confidence / transcribed_count as f32
    } else {
        0.0
    };

    if !use_gigaam {
        info!(
            "Transcription complete: {} segments transcribed out of {}, avg confidence: {:.2}",
            transcribed_count, processable_count, avg_confidence
        );
    }

    // Check for cancellation
    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(anyhow!("Retranscription cancelled"));
    }

    emit_progress(&app, &meeting_id, "saving", 80, "Saving transcripts...");

    // Create transcript segments with proper timestamps from VAD
    let segments = create_transcript_segments(&all_transcripts);

    // Save to database
    let app_state = app
        .try_state::<AppState>()
        .ok_or_else(|| anyhow!("App state not available"))?;

    // Wrap delete+insert+update in a transaction to prevent data loss
    let pool = app_state.db_manager.pool();
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| anyhow!("DB error: {}", e))?;
    let mut tx = sqlx::Connection::begin(&mut *conn)
        .await
        .map_err(|e| anyhow!("Failed to start transaction: {}", e))?;

    sqlx::query("DELETE FROM transcripts WHERE meeting_id = ?")
        .bind(&meeting_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| anyhow!("Failed to delete existing transcripts: {}", e))?;

    for segment in &segments {
        sqlx::query(
            "INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time, duration)
             VALUES (?, ?, ?, ?, ?, ?, ?)"
        )
        .bind(&segment.id)
        .bind(&meeting_id)
        .bind(&segment.text)
        .bind(&segment.timestamp)
        .bind(segment.audio_start_time)
        .bind(segment.audio_end_time)
        .bind(segment.duration)
        .execute(&mut *tx)
        .await
        .map_err(|e| anyhow!("Failed to insert transcript: {}", e))?;
    }

    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(anyhow!("Retranscription cancelled"));
    }
    tx.commit()
        .await
        .map_err(|e| anyhow!("Failed to commit transaction: {}", e))?;

    info!(
        "Updated {} transcripts for meeting {} in transaction",
        segments.len(),
        meeting_id
    );

    // Write updated transcripts.json and metadata.json to the meeting folder
    emit_progress(
        &app,
        &meeting_id,
        "saving",
        90,
        "Writing transcript files...",
    );

    if let Err(e) = write_transcripts_json(&folder_path, &segments) {
        warn!("Failed to write transcripts.json: {}", e);
    }

    // Find audio filename for metadata
    let audio_filename = audio_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.mp4")
        .to_string();

    if let Err(e) =
        write_retranscription_metadata(&folder_path, &meeting_id, duration_seconds, &audio_filename)
    {
        warn!("Failed to update metadata.json: {}", e);
    }

    emit_progress(
        &app,
        &meeting_id,
        "complete",
        100,
        "Retranscription complete",
    );

    Ok(RetranscriptionResult {
        meeting_id,
        segments_count: segments.len(),
        duration_seconds,
        language,
    })
}

/// Emit progress event
fn emit_progress<R: Runtime>(
    app: &AppHandle<R>,
    meeting_id: &str,
    stage: &str,
    progress: u32,
    message: &str,
) {
    let _ = app.emit(
        "retranscription-progress",
        RetranscriptionProgress {
            meeting_id: meeting_id.to_string(),
            stage: stage.to_string(),
            progress_percentage: progress,
            message: message.to_string(),
        },
    );
}

/// Get or initialize the Whisper engine, auto-loading the model if needed
/// If `requested_model` is provided, ensures that specific model is loaded
async fn get_or_init_whisper<R: Runtime>(
    app: &AppHandle<R>,
    requested_model: Option<&str>,
) -> Result<Arc<WhisperEngine>> {
    use crate::whisper_engine::commands::WHISPER_ENGINE;

    let engine = {
        let guard = WHISPER_ENGINE.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().cloned()
    };

    match engine {
        Some(e) => {
            // Determine which model to use
            let target_model = match requested_model {
                Some(model) => model.to_string(),
                None => get_configured_whisper_model(app).await?,
            };

            // Check if the correct model is already loaded
            let current_model = e.get_current_model().await;
            let needs_load = match &current_model {
                Some(loaded) => loaded != &target_model,
                None => true,
            };

            if needs_load {
                info!(
                    "Loading Whisper model '{}' (current: {:?})",
                    target_model, current_model
                );

                // Discover available models first (populates the internal cache)
                info!("Discovering available Whisper models...");
                if let Err(discover_err) = e.discover_models().await {
                    warn!(
                        "Error during model discovery (continuing anyway): {}",
                        discover_err
                    );
                }

                match e.load_model(&target_model).await {
                    Ok(_) => {
                        info!("Whisper model '{}' loaded successfully", target_model);
                        Ok(e)
                    }
                    Err(load_err) => {
                        error!(
                            "Failed to load Whisper model '{}': {}",
                            target_model, load_err
                        );
                        Err(anyhow!(
                            "Failed to load Whisper model '{}': {}",
                            target_model,
                            load_err
                        ))
                    }
                }
            } else {
                info!("Whisper model '{}' already loaded", target_model);
                Ok(e)
            }
        }
        None => Err(anyhow!("Whisper engine not initialized")),
    }
}

/// Get the configured Whisper model name from the database
async fn get_configured_whisper_model<R: Runtime>(app: &AppHandle<R>) -> Result<String> {
    debug!("Getting configured Whisper model from database...");

    let app_state = app.try_state::<AppState>().ok_or_else(|| {
        error!("App state not available");
        anyhow!("App state not available")
    })?;

    debug!("Querying transcript_settings table...");

    // Query the transcript settings from the database - get both provider and model
    let result: Option<(String, String)> =
        sqlx::query_as("SELECT provider, model FROM transcript_settings WHERE id = '1'")
            .fetch_optional(app_state.db_manager.pool())
            .await
            .map_err(|e| {
                error!("Failed to query transcript config: {}", e);
                anyhow!("Failed to query transcript config: {}", e)
            })?;

    match result {
        Some((provider, model)) => {
            info!(
                "Found transcript config: provider={}, model={}",
                provider, model
            );

            // Check if provider is Whisper-based
            if provider == "localWhisper" || provider == "whisper" {
                Ok(model)
            } else {
                error!(
                    "Retranscription requires Whisper provider, but configured provider is: {}",
                    provider
                );
                Err(anyhow!("Retranscription requires Whisper. Current provider '{}' does not support retranscription with language selection.", provider))
            }
        }
        None => {
            // Default to configured Whisper model if no config exists
            warn!(
                "No transcript config found, using default model '{}'",
                DEFAULT_WHISPER_MODEL
            );
            Ok(DEFAULT_WHISPER_MODEL.to_string())
        }
    }
}

/// Get or initialize the Parakeet engine, auto-loading the model if needed
async fn get_or_init_parakeet<R: Runtime>(
    app: &AppHandle<R>,
    requested_model: Option<&str>,
) -> Result<Arc<ParakeetEngine>> {
    use crate::parakeet_engine::commands::PARAKEET_ENGINE;

    let engine = {
        let guard = PARAKEET_ENGINE.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().cloned()
    };

    match engine {
        Some(e) => {
            // Determine which model to use
            let target_model = match requested_model {
                Some(model) => model.to_string(),
                None => get_configured_parakeet_model(app).await?,
            };

            // Check if the correct model is already loaded
            let current_model = e.get_current_model().await;
            let needs_load = match &current_model {
                Some(loaded) => loaded != &target_model,
                None => true,
            };

            if needs_load {
                info!(
                    "Loading Parakeet model '{}' (current: {:?})",
                    target_model, current_model
                );

                // Discover available models first
                info!("Discovering available Parakeet models...");
                if let Err(discover_err) = e.discover_models().await {
                    warn!(
                        "Error during Parakeet model discovery (continuing anyway): {}",
                        discover_err
                    );
                }

                match e.load_model(&target_model).await {
                    Ok(_) => {
                        info!("Parakeet model '{}' loaded successfully", target_model);
                        Ok(e)
                    }
                    Err(load_err) => {
                        error!(
                            "Failed to load Parakeet model '{}': {}",
                            target_model, load_err
                        );
                        Err(anyhow!(
                            "Failed to load Parakeet model '{}': {}",
                            target_model,
                            load_err
                        ))
                    }
                }
            } else {
                info!("Parakeet model '{}' already loaded", target_model);
                Ok(e)
            }
        }
        None => Err(anyhow!("Parakeet engine not initialized")),
    }
}

/// Get the configured Parakeet model name from the database
async fn get_configured_parakeet_model<R: Runtime>(app: &AppHandle<R>) -> Result<String> {
    debug!("Getting configured Parakeet model from database...");

    let app_state = app.try_state::<AppState>().ok_or_else(|| {
        error!("App state not available");
        anyhow!("App state not available")
    })?;

    // Query the transcript settings from the database
    let result: Option<(String, String)> =
        sqlx::query_as("SELECT provider, model FROM transcript_settings WHERE id = '1'")
            .fetch_optional(app_state.db_manager.pool())
            .await
            .map_err(|e| {
                error!("Failed to query transcript config: {}", e);
                anyhow!("Failed to query transcript config: {}", e)
            })?;

    match result {
        Some((provider, model)) => {
            info!(
                "Found transcript config: provider={}, model={}",
                provider, model
            );

            if provider == "parakeet" {
                Ok(model)
            } else {
                // Default to configured Parakeet model
                warn!("Configured provider is not Parakeet, using default model");
                Ok(DEFAULT_PARAKEET_MODEL.to_string())
            }
        }
        None => {
            // Default to configured Parakeet model if no config exists
            warn!("No transcript config found, using default Parakeet model");
            Ok(DEFAULT_PARAKEET_MODEL.to_string())
        }
    }
}

/// Write or update metadata.json for retranscription (preserves existing fields, adds retranscribed_at)
fn write_retranscription_metadata(
    folder: &Path,
    meeting_id: &str,
    duration_seconds: f64,
    audio_filename: &str,
) -> Result<()> {
    let metadata_path = folder.join("metadata.json");
    let temp_path = folder.join(".metadata.json.tmp");
    let now = chrono::Utc::now().to_rfc3339();

    // Try to read existing metadata and update it
    let json = if metadata_path.exists() {
        let existing = std::fs::read_to_string(&metadata_path)?;
        let mut value: serde_json::Value = serde_json::from_str(&existing)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "duration_seconds".to_string(),
                serde_json::json!(duration_seconds),
            );
            obj.insert("retranscribed_at".to_string(), serde_json::json!(now));
            obj.insert("status".to_string(), serde_json::json!("completed"));
            obj.insert(
                "transcript_file".to_string(),
                serde_json::json!("transcripts.json"),
            );
            obj.remove("detected_summary_language");
        }
        value
    } else {
        serde_json::json!({
            "version": "1.0",
            "meeting_id": meeting_id,
            "created_at": now,
            "completed_at": now,
            "retranscribed_at": now,
            "duration_seconds": duration_seconds,
            "audio_file": audio_filename,
            "transcript_file": "transcripts.json",
            "status": "completed",
            "source": "retranscription"
        })
    };

    let json_string = serde_json::to_string_pretty(&json)?;
    std::fs::write(&temp_path, &json_string)?;
    std::fs::rename(&temp_path, &metadata_path)?;

    info!("Wrote metadata.json to {}", metadata_path.display());
    Ok(())
}

// Tauri commands

/// Response when retranscription is started
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionStarted {
    pub meeting_id: String,
    pub message: String,
}

// Start retranscription (Beta gated using configContext.betaFeatures)
#[tauri::command]
pub async fn start_retranscription_command<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
) -> Result<RetranscriptionStarted, String> {
    let selection = super::common::capture_gigaam_selection(
        &app,
        provider.as_deref(),
        model.as_deref(),
        language.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())?;

    // Check if retranscription is already in progress (guard will be acquired in start_retranscription)
    if RETRANSCRIPTION_IN_PROGRESS.load(Ordering::SeqCst) {
        return Err("Retranscription already in progress".to_string());
    }

    // Clone values for the spawned task
    let meeting_id_clone = meeting_id.clone();

    // Spawn the retranscription in a background task
    let worker = async move {
        #[cfg(test)]
        if let Some(context) = RETRANSCRIPTION_TEST_CONTEXT.try_with(Arc::clone).ok() {
            if let Some((captured, resume)) = &context.capture_barrier {
                captured.notify_one();
                resume.notified().await;
            }
        }
        let result = start_retranscription_captured(
            app,
            meeting_id_clone,
            meeting_folder_path,
            language,
            model,
            provider,
            selection,
        )
        .await;

        // Errors are already emitted as events in start_retranscription
        // so we just log here for debugging
        if let Err(e) = result {
            error!("Retranscription failed: {}", e);
        }
    };
    #[cfg(test)]
    let worker = {
        let context = RETRANSCRIPTION_TEST_CONTEXT.try_with(Arc::clone).ok();
        async move {
            if let Some(context) = context {
                RETRANSCRIPTION_TEST_CONTEXT.scope(context, worker).await;
            } else {
                worker.await;
            }
        }
    };
    tauri::async_runtime::spawn(worker);

    Ok(RetranscriptionStarted {
        meeting_id,
        message: "Retranscription started".to_string(),
    })
}

#[tauri::command]
pub async fn cancel_retranscription_command() -> Result<(), String> {
    if !is_retranscription_in_progress() {
        return Err("No retranscription in progress".to_string());
    }
    cancel_retranscription();
    Ok(())
}

#[tauri::command]
pub async fn is_retranscription_in_progress_command() -> bool {
    is_retranscription_in_progress()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_transcript_segments_empty() {
        let transcripts: Vec<(String, f64, f64)> = vec![];
        let segments = create_transcript_segments(&transcripts);
        assert!(segments.is_empty());
    }

    #[test]
    fn test_create_transcript_segments_single() {
        let transcripts = vec![
            ("Hello world".to_string(), 0.0, 1500.0), // 0-1.5 seconds
        ];
        let segments = create_transcript_segments(&transcripts);

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "Hello world");
        assert_eq!(segments[0].audio_start_time, Some(0.0));
        assert_eq!(segments[0].audio_end_time, Some(1.5));
        assert_eq!(segments[0].duration, Some(1.5));
    }

    #[test]
    fn test_create_transcript_segments_multiple() {
        let transcripts = vec![
            ("First segment".to_string(), 0.0, 2000.0), // 0-2 seconds
            ("Second segment".to_string(), 3000.0, 5000.0), // 3-5 seconds
            ("Third segment".to_string(), 6500.0, 8000.0), // 6.5-8 seconds
        ];
        let segments = create_transcript_segments(&transcripts);

        assert_eq!(segments.len(), 3);

        // First segment
        assert_eq!(segments[0].text, "First segment");
        assert_eq!(segments[0].audio_start_time, Some(0.0));
        assert_eq!(segments[0].audio_end_time, Some(2.0));
        assert_eq!(segments[0].duration, Some(2.0));

        // Second segment
        assert_eq!(segments[1].text, "Second segment");
        assert_eq!(segments[1].audio_start_time, Some(3.0));
        assert_eq!(segments[1].audio_end_time, Some(5.0));
        assert_eq!(segments[1].duration, Some(2.0));

        // Third segment
        assert_eq!(segments[2].text, "Third segment");
        assert_eq!(segments[2].audio_start_time, Some(6.5));
        assert_eq!(segments[2].audio_end_time, Some(8.0));
        assert_eq!(segments[2].duration, Some(1.5));
    }

    #[test]
    fn test_create_transcript_segments_trims_whitespace() {
        let transcripts = vec![("  Hello with spaces  ".to_string(), 0.0, 1000.0)];
        let segments = create_transcript_segments(&transcripts);

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "Hello with spaces");
    }

    #[test]
    fn test_create_transcript_segments_generates_unique_ids() {
        let transcripts = vec![
            ("Segment one".to_string(), 0.0, 1000.0),
            ("Segment two".to_string(), 1000.0, 2000.0),
        ];
        let segments = create_transcript_segments(&transcripts);

        assert_eq!(segments.len(), 2);
        assert_ne!(segments[0].id, segments[1].id);
        assert!(segments[0].id.starts_with("transcript-"));
        assert!(segments[1].id.starts_with("transcript-"));
    }

    #[tokio::test]
    async fn test_cancellation_flag() {
        let _flags = RetranscriptionTestFlags::acquire().await;
        // Reset flag to known state
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
        RETRANSCRIPTION_IN_PROGRESS.store(false, Ordering::SeqCst);

        assert!(!is_retranscription_in_progress());

        // Test cancellation
        cancel_retranscription();
        assert!(RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst));

        // Reset for other tests
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn test_vad_redemption_time_constant() {
        // Batch processing uses 2000ms to bridge natural pauses in full-file VAD
        assert_eq!(VAD_REDEMPTION_TIME_MS, 2000);
    }

    #[test]
    fn test_find_audio_file_common_candidates() {
        let dir = tempfile::tempdir().unwrap();

        // No audio file → error
        assert!(find_audio_file(dir.path()).is_err());

        // Create audio.mp4 — should be found first
        std::fs::write(dir.path().join("audio.mp4"), b"fake").unwrap();
        let found = find_audio_file(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "audio.mp4");
    }

    #[test]
    fn test_find_audio_file_non_mp4_extensions() {
        let dir = tempfile::tempdir().unwrap();

        // Create audio.wav (imported as .wav, not .mp4)
        std::fs::write(dir.path().join("audio.wav"), b"fake").unwrap();
        let found = find_audio_file(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "audio.wav");
    }

    #[test]
    fn test_find_audio_file_fallback_scan() {
        let dir = tempfile::tempdir().unwrap();

        // Create a file with an audio extension but non-standard name
        std::fs::write(dir.path().join("my_recording.flac"), b"fake").unwrap();
        // Also add a non-audio file that should be ignored
        std::fs::write(dir.path().join("notes.txt"), b"text").unwrap();

        let found = find_audio_file(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "my_recording.flac");
    }

    #[test]
    fn test_find_audio_file_priority_order() {
        let dir = tempfile::tempdir().unwrap();

        // Create both audio.m4a and audio.mp4 — mp4 should win (listed first in candidates)
        std::fs::write(dir.path().join("audio.m4a"), b"fake").unwrap();
        std::fs::write(dir.path().join("audio.mp4"), b"fake").unwrap();
        let found = find_audio_file(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "audio.mp4");
    }

    #[test]
    fn test_find_audio_file_empty_folder() {
        let dir = tempfile::tempdir().unwrap();
        let result = find_audio_file(dir.path());
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("No audio file found"));
    }

    #[test]
    fn test_find_audio_file_nonexistent_folder() {
        let result = find_audio_file(Path::new("/nonexistent/path/12345"));
        assert!(result.is_err());
    }

    #[test]
    fn test_audio_extensions_constant() {
        // Verify all expected formats are covered
        assert!(AUDIO_EXTENSIONS.contains(&"mp4"));
        assert!(AUDIO_EXTENSIONS.contains(&"m4a"));
        assert!(AUDIO_EXTENSIONS.contains(&"wav"));
        assert!(AUDIO_EXTENSIONS.contains(&"mp3"));
        assert!(AUDIO_EXTENSIONS.contains(&"flac"));
        assert!(AUDIO_EXTENSIONS.contains(&"ogg"));
        assert!(AUDIO_EXTENSIONS.contains(&"aac"));
        // FFmpeg-backed formats
        assert!(AUDIO_EXTENSIONS.contains(&"mkv"));
        assert!(AUDIO_EXTENSIONS.contains(&"webm"));
        assert!(AUDIO_EXTENSIONS.contains(&"wma"));
        // Non-audio formats
        assert!(!AUDIO_EXTENSIONS.contains(&"txt"));
        assert!(!AUDIO_EXTENSIONS.contains(&"pdf"));
    }

    #[test]
    fn retranscription_metadata_replaces_stale_duration_without_losing_existing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let metadata_path = dir.path().join("metadata.json");
        std::fs::write(
            &metadata_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "meeting_id": "existing-meeting",
                "duration_seconds": 2523.2,
                "audio_file": "recording.m4a",
                "summary_language": "fr",
                "detected_summary_language": "en",
                "custom_field": "preserve me"
            }))
            .unwrap(),
        )
        .unwrap();

        write_retranscription_metadata(
            dir.path(),
            "ignored-for-existing-metadata",
            5046.4,
            "recording.m4a",
        )
        .unwrap();

        let metadata: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(metadata_path).unwrap()).unwrap();
        assert_eq!(metadata["duration_seconds"], 5046.4);
        assert_eq!(metadata["meeting_id"], "existing-meeting");
        assert_eq!(metadata["audio_file"], "recording.m4a");
        assert_eq!(metadata["summary_language"], "fr");
        assert_eq!(metadata["custom_field"], "preserve me");
        assert!(metadata.get("detected_summary_language").is_none());
    }
}

#[cfg(test)]
mod file_provider_guard_tests {
    use super::*;

    #[tokio::test]
    async fn gigaam_invalid_selection_rejects_before_background_operation() {
        let _flags = RetranscriptionTestFlags::acquire().await;
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock application")
            .handle()
            .clone();
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("nonexistent-synthetic-input.wav");
        let path = missing.to_str().unwrap();
        let active_before = RETRANSCRIPTION_IN_PROGRESS.load(Ordering::SeqCst);
        let cancelled_before = RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst);
        let result = start_retranscription_command(
            app,
            "synthetic-meeting".into(),
            path.into(),
            Some("ru".into()),
            Some("invalid-model".into()),
            Some("gigaam".into()),
        )
        .await;
        let error = result
            .err()
            .expect("GigaAM command must reject synchronously");
        assert!(error.contains("GigaAM"));
        assert_eq!(
            RETRANSCRIPTION_IN_PROGRESS.load(Ordering::SeqCst),
            active_before
        );
        assert_eq!(
            RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst),
            cancelled_before
        );
        assert!(!missing.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

#[cfg(test)]
mod gigaam_retranscription_tests {
    use super::*;
    use crate::database::{manager::DatabaseManager, repositories::setting::SettingsRepository};
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    fn init_test_runtime() {
        use sha2::Digest;
        let runtime = std::env::var("GIGAAM_TEST_ORT_DLL").expect("pinned test ORT DLL");
        assert_eq!(
            format!(
                "{:x}",
                sha2::Sha256::digest(std::fs::read(&runtime).unwrap())
            ),
            "579b636403983254346a5c1d80bd28f1519cd1e284cd204f8d4ff41f8d711559"
        );
        ort::init_from(runtime)
            .with_execution_providers([ort::execution_providers::CPUExecutionProvider::default()
                .build()
                .error_on_failure()])
            .commit()
            .unwrap();
    }

    pub(super) struct WorkerContext {
        pub(super) provider: std::sync::Mutex<
            Option<Arc<dyn crate::audio::transcription::provider::TranscriptionProvider>>,
        >,
        pub(super) capture_barrier: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
        pub(super) opened: Option<tokio::sync::mpsc::UnboundedSender<GigaamSelection>>,
    }

    async fn mock_app(root: &Path) -> AppHandle<tauri::test::MockRuntime> {
        let db = DatabaseManager::new(
            root.join("test.sqlite").to_str().unwrap(),
            root.join("absent.sqlite").to_str().unwrap(),
        )
        .await
        .unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        app.manage(AppState { db_manager: db });
        app.manage(crate::gigaam_engine::commands::GigaAMState::default());
        app.handle().clone()
    }

    async fn seed_meeting(
        app: &AppHandle<tauri::test::MockRuntime>,
        root: &Path,
        source: &Path,
    ) -> PathBuf {
        let folder = root.join(format!("meeting-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::copy(source, folder.join("audio.wav")).unwrap();
        std::fs::write(folder.join("transcripts.json"), b"old synthetic JSON").unwrap();
        std::fs::write(folder.join("summary.md"), b"preserved synthetic summary").unwrap();
        std::fs::write(folder.join("metadata.json"), br#"{"custom_field":"preserved","summary_language":"ru","detected_summary_language":"en","audio_file":"audio.wav"}"#).unwrap();
        let state = app.state::<AppState>();
        let pool = state.db_manager.pool();
        sqlx::query("DELETE FROM transcripts")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM summary_processes")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM meetings")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO meetings (id,title,created_at,updated_at,folder_path) VALUES ('synthetic-meeting','synthetic','now','now',?)")
            .bind(folder.to_str().unwrap()).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO transcripts (id,meeting_id,transcript,timestamp,audio_start_time,audio_end_time,duration) VALUES ('old','synthetic-meeting','old synthetic transcript','now',0,1,1)").execute(pool).await.unwrap();
        sqlx::query("INSERT INTO summary_processes (meeting_id,status,created_at,updated_at,result) VALUES ('synthetic-meeting','completed','now','now','preserved synthetic summary')").execute(pool).await.unwrap();
        folder
    }

    fn snapshot_files(folder: &Path) -> Vec<Vec<u8>> {
        [
            "transcripts.json",
            "metadata.json",
            "summary.md",
            "audio.wav",
        ]
        .iter()
        .map(|name| std::fs::read(folder.join(name)).unwrap())
        .collect()
    }

    async fn assert_preserved(
        app: &AppHandle<tauri::test::MockRuntime>,
        folder: &Path,
        source: &Path,
    ) {
        assert_eq!(
            std::fs::read(folder.join("audio.wav")).unwrap(),
            std::fs::read(source).unwrap()
        );
        assert_eq!(
            std::fs::read(folder.join("summary.md")).unwrap(),
            b"preserved synthetic summary"
        );
        let (summary,): (String,) = sqlx::query_as(
            "SELECT result FROM summary_processes WHERE meeting_id='synthetic-meeting'",
        )
        .fetch_one(app.state::<AppState>().db_manager.pool())
        .await
        .unwrap();
        assert_eq!(summary, "preserved synthetic summary");
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join("metadata.json")).unwrap()).unwrap();
        assert_eq!(metadata["custom_field"], "preserved");
        assert_eq!(metadata["summary_language"], "ru");
        assert_eq!(metadata["audio_file"], "audio.wav");
    }

    async fn assert_persisted(app: &AppHandle<tauri::test::MockRuntime>, folder: &Path) -> String {
        let rows: Vec<(String,f64,f64)> = sqlx::query_as("SELECT transcript,audio_start_time,audio_end_time FROM transcripts WHERE meeting_id='synthetic-meeting' ORDER BY audio_start_time")
            .fetch_all(app.state::<AppState>().db_manager.pool()).await.unwrap();
        assert!(!rows.is_empty());
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join("transcripts.json")).unwrap())
                .unwrap();
        let segments = json["segments"].as_array().unwrap();
        assert_eq!(rows.len(), segments.len());
        let decoded = decode_audio_file(&folder.join("audio.wav")).unwrap();
        let duration = decoded.duration_seconds;
        let pcm = decoded.to_whisper_format();
        let outer =
            get_speech_chunks_with_progress(&pcm, VAD_REDEMPTION_TIME_MS, |_, _| true).unwrap();
        let expected: Vec<_> = outer
            .iter()
            .flat_map(|segment| {
                if segment.samples.len() > 25 * 16000 {
                    split_segment_at_silence(segment, 25 * 16000)
                } else {
                    vec![segment.clone()]
                }
            })
            .filter(|segment| segment.samples.len() >= 1600)
            .collect();
        assert_eq!(rows.len(), expected.len());
        for ((row, segment), expected) in rows.iter().zip(segments).zip(expected) {
            assert_eq!(row.1, expected.start_timestamp_ms / 1000.);
            assert_eq!(row.2, expected.end_timestamp_ms / 1000.);
            assert!(row.2 <= duration + 0.1);
            assert!(!row.0.trim().is_empty());
            assert_ne!(row.0, "old synthetic transcript");
            assert!(row.1 >= 0. && row.2 > row.1);
            assert_eq!(segment["text"], row.0);
            assert_eq!(segment["audio_start_time"].as_f64(), Some(row.1));
            assert_eq!(segment["audio_end_time"].as_f64(), Some(row.2));
            assert!(segment.get("confidence").is_none());
        }
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join("metadata.json")).unwrap()).unwrap();
        assert!(metadata.get("detected_summary_language").is_none());
        rows.iter()
            .map(|row| row.0.to_lowercase())
            .collect::<Vec<_>>()
            .join(" ")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[tokio::test]
    #[ignore = "requires existing synthetic speech WAV; exercises actual command workers"]
    async fn command_worker_error_cancel_and_omitted_model_snapshot() {
        use crate::audio::transcription::provider::{
            TranscriptResult, TranscriptionError, TranscriptionProvider,
        };
        use std::sync::atomic::AtomicUsize;
        use tauri::Listener;
        use tokio::sync::Notify;
        struct ControlledProvider {
            entered: Arc<Notify>,
            release: Arc<Notify>,
            finished: Arc<AtomicBool>,
            dropped: Arc<AtomicBool>,
            fail: bool,
            empty: bool,
            calls: AtomicUsize,
            total: usize,
        }
        impl Drop for ControlledProvider {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        #[async_trait::async_trait]
        impl TranscriptionProvider for ControlledProvider {
            async fn transcribe(
                &self,
                _audio: Vec<f32>,
                _language: Option<String>,
            ) -> std::result::Result<TranscriptResult, TranscriptionError> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if call == self.total {
                    self.entered.notify_one();
                    self.release.notified().await;
                    self.finished.store(true, Ordering::SeqCst);
                    if self.fail {
                        return Err(TranscriptionError::EngineFailed(
                            "synthetic worker inference failure".into(),
                        ));
                    }
                }
                Ok(TranscriptResult {
                    text: if self.empty {
                        "   "
                    } else {
                        "Синтетический текст, проверка!"
                    }
                    .into(),
                    confidence: None,
                    is_partial: false,
                })
            }
            async fn is_model_loaded(&self) -> bool {
                true
            }
            async fn get_current_model(&self) -> Option<String> {
                Some("v3_ctc".into())
            }
            fn provider_name(&self) -> &'static str {
                "gigaam"
            }
        }
        let _flags = RetranscriptionTestFlags::acquire().await;
        init_test_runtime();
        let source = std::env::var("GIGAAM_TEST_WAV").unwrap();
        let pcm = decode_audio_file(Path::new(&source))
            .unwrap()
            .to_whisper_format();
        let vad =
            get_speech_chunks_with_progress(&pcm, VAD_REDEMPTION_TIME_MS, |_, _| true).unwrap();
        let total = vad
            .iter()
            .flat_map(|segment| {
                if segment.samples.len() > 25 * 16000 {
                    split_segment_at_silence(segment, 25 * 16000)
                } else {
                    vec![segment.clone()]
                }
            })
            .filter(|segment| segment.samples.len() >= 1600)
            .count();
        assert!(total > 0);
        for mode in [
            "failure",
            "cancel",
            "snapshot",
            "rollback",
            "empty",
            "save_cancel",
        ] {
            let root = tempfile::tempdir().unwrap();
            let app = mock_app(root.path()).await;
            let folder = seed_meeting(&app, root.path(), Path::new(&source)).await;
            let old_files = snapshot_files(&folder);
            if mode == "rollback" {
                sqlx::query("CREATE TRIGGER synthetic_insert_failure BEFORE INSERT ON transcripts BEGIN SELECT RAISE(FAIL, 'synthetic insert failure'); END")
                    .execute(app.state::<AppState>().db_manager.pool()).await.unwrap();
            }
            SettingsRepository::save_transcript_config(
                app.state::<AppState>().db_manager.pool(),
                "gigaam",
                "v3_ctc",
            )
            .await
            .unwrap();
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let finished = Arc::new(AtomicBool::new(false));
            let dropped = Arc::new(AtomicBool::new(false));
            let provider = Arc::new(ControlledProvider {
                entered: entered.clone(),
                release: release.clone(),
                finished: finished.clone(),
                dropped: dropped.clone(),
                fail: mode == "failure",
                empty: mode == "empty",
                calls: AtomicUsize::new(0),
                total,
            });
            let weak = Arc::downgrade(&provider);
            let captured = Arc::new(Notify::new());
            let resume = Arc::new(Notify::new());
            let (opened, mut selections) = tokio::sync::mpsc::unbounded_channel();
            let context = Arc::new(WorkerContext {
                provider: std::sync::Mutex::new(Some(provider)),
                capture_barrier: Some((captured.clone(), resume.clone())),
                opened: Some(opened),
            });
            let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
            let (saving, mut saving_events) = tokio::sync::mpsc::unbounded_channel();
            app.listen("retranscription-progress", move |event| {
                let value: serde_json::Value = serde_json::from_str(event.payload()).unwrap();
                if value["stage"] == "saving" {
                    let _ = saving.send(());
                }
            });
            let errors = events.clone();
            app.listen("retranscription-error", move |event| {
                let _ = errors.send((false, event.payload().to_owned()));
            });
            app.listen("retranscription-complete", move |event| {
                let _ = events.send((true, event.payload().to_owned()));
            });
            RETRANSCRIPTION_TEST_CONTEXT
                .scope(
                    context,
                    start_retranscription_command(
                        app.clone(),
                        "synthetic-meeting".into(),
                        folder.to_str().unwrap().to_owned(),
                        Some(if mode == "snapshot" { "auto" } else { "ru" }.into()),
                        None,
                        Some("gigaam".into()),
                    ),
                )
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(30), captured.notified())
                .await
                .unwrap();
            // This is after capture and command spawn, before the worker opens.
            SettingsRepository::save_transcript_config(
                app.state::<AppState>().db_manager.pool(),
                "gigaam",
                "v3_rnnt",
            )
            .await
            .unwrap();
            resume.notify_one();
            let selection =
                tokio::time::timeout(std::time::Duration::from_secs(30), selections.recv())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(selection.model(), "v3_ctc");
            assert_eq!(
                selection.language(),
                if mode == "snapshot" { "auto" } else { "ru" }
            );
            tokio::time::timeout(std::time::Duration::from_secs(30), entered.notified())
                .await
                .unwrap();
            assert!(!finished.load(Ordering::SeqCst));
            assert!(!dropped.load(Ordering::SeqCst));
            assert!(weak.upgrade().is_some());
            if mode == "cancel" {
                cancel_retranscription_command().await.unwrap();
                assert!(is_retranscription_in_progress());
                assert!(!dropped.load(Ordering::SeqCst));
            }
            let pool = app.state::<AppState>().db_manager.pool().clone();
            let mut held_connections = Vec::new();
            if mode == "save_cancel" {
                for _ in 0..pool.options().get_max_connections() {
                    held_connections.push(pool.acquire().await.unwrap());
                }
            }
            release.notify_one();
            if mode == "save_cancel" {
                tokio::time::timeout(std::time::Duration::from_secs(30), saving_events.recv())
                    .await
                    .unwrap()
                    .unwrap();
                cancel_retranscription_command().await.unwrap();
                assert!(is_retranscription_in_progress());
                drop(held_connections);
            }
            let (success, payload) =
                tokio::time::timeout(std::time::Duration::from_secs(30), received.recv())
                    .await
                    .unwrap()
                    .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while is_retranscription_in_progress() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(finished.load(Ordering::SeqCst));
            assert!(dropped.load(Ordering::SeqCst));
            assert!(weak.upgrade().is_none());
            assert_preserved(&app, &folder, Path::new(&source)).await;
            if mode == "snapshot" {
                assert!(success, "{payload}");
                let event: serde_json::Value = serde_json::from_str(&payload).unwrap();
                assert_eq!(event["language"], "auto");
                assert_persisted(&app, &folder).await;
            } else {
                assert!(!success, "{payload}");
                assert!(
                    payload.contains(match mode {
                        "cancel" | "save_cancel" => "cancelled",
                        "empty" => "No speech transcribed",
                        "rollback" => "synthetic insert failure",
                        _ => "synthetic worker inference failure",
                    }),
                    "{payload}"
                );
                let rows: Vec<(String,)> = sqlx::query_as("SELECT transcript FROM transcripts")
                    .fetch_all(app.state::<AppState>().db_manager.pool())
                    .await
                    .unwrap();
                assert_eq!(rows, vec![("old synthetic transcript".into(),)]);
                assert_eq!(snapshot_files(&folder), old_files);
            }
            assert!(received.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn invalid_command_inputs_preserve_flags_and_files() {
        let _flags = RetranscriptionTestFlags::acquire().await;
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        SettingsRepository::save_transcript_config(
            app.state::<AppState>().db_manager.pool(),
            "whisper",
            "other",
        )
        .await
        .unwrap();
        let folder = root.path().join("untouched");
        for (model, language) in [
            (Some("unknown"), "ru"),
            (Some("v3_ctc"), "en"),
            (None, "ru"),
        ] {
            let result = start_retranscription_command(
                app.clone(),
                "synthetic-meeting".into(),
                folder.to_str().unwrap().into(),
                Some(language.into()),
                model.map(str::to_owned),
                Some("gigaam".into()),
            )
            .await;
            assert!(result.is_err());
            assert!(!is_retranscription_in_progress());
            assert!(!RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst));
            assert!(!folder.exists());
        }
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[tokio::test]
    #[ignore = "requires pinned CPU DLL for actual VAD"]
    async fn no_speech_preserves_existing_meeting() {
        use tauri::Listener;
        let _flags = RetranscriptionTestFlags::acquire().await;
        init_test_runtime();
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let source = root.path().join("synthetic-silence.wav");
        // PCM16 mono 16 kHz WAV, one second of digital silence.
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&32036u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.resize(32044, 0);
        std::fs::write(&source, wav).unwrap();
        let folder = seed_meeting(&app, root.path(), &source).await;
        let old = snapshot_files(&folder);
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        app.listen("retranscription-error", move |event| {
            let _ = events.send(event.payload().to_owned());
        });
        let result = start_retranscription(
            app.clone(),
            "synthetic-meeting".into(),
            folder.to_str().unwrap().into(),
            Some("ru".into()),
            Some("v3_ctc".into()),
            Some("gigaam".into()),
        )
        .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("No speech detected"));
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap()
                .contains("No speech detected")
        );
        assert_eq!(snapshot_files(&folder), old);
        let (text,): (String,) = sqlx::query_as("SELECT transcript FROM transcripts")
            .fetch_one(app.state::<AppState>().db_manager.pool())
            .await
            .unwrap();
        assert_eq!(text, "old synthetic transcript");
        assert_preserved(&app, &folder, &source).await;
        assert!(!is_retranscription_in_progress());
    }

    #[tokio::test]
    async fn cancelled_retranscription_preserves_existing_meeting() {
        let _flags = RetranscriptionTestFlags::acquire().await;
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let source = root.path().join("synthetic.wav");
        std::fs::write(&source, b"not decoded after cancellation").unwrap();
        let folder = seed_meeting(&app, root.path(), &source).await;
        let old = snapshot_files(&folder);
        RETRANSCRIPTION_CANCELLED.store(true, Ordering::SeqCst);
        let result = run_retranscription(
            app.clone(),
            "synthetic-meeting".into(),
            folder.to_str().unwrap().to_owned(),
            Some("ru".into()),
            Some("v3_ctc".into()),
            Some("gigaam".into()),
            Some(GigaamSelection::capture("gigaam", "v3_ctc", Some("ru")).unwrap()),
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(snapshot_files(&folder), old);
        assert_preserved(&app, &folder, &source).await;
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[tokio::test]
    #[ignore = "requires task-scoped cached Whisper/Parakeet weights and English synthetic WAV"]
    async fn successful_legacy_retranscriptions_preserve_results_and_globals() {
        let _engines = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        use crate::{
            parakeet_engine::commands::PARAKEET_ENGINE, whisper_engine::commands::WHISPER_ENGINE,
        };
        struct RestoreEngines {
            whisper: Option<Arc<WhisperEngine>>,
            parakeet: Option<Arc<ParakeetEngine>>,
        }
        impl Drop for RestoreEngines {
            fn drop(&mut self) {
                *WHISPER_ENGINE
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = self.whisper.take();
                *PARAKEET_ENGINE
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = self.parakeet.take();
            }
        }
        let _flags = RetranscriptionTestFlags::acquire().await;
        init_test_runtime();
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let source = std::env::var("GIGAAM_TEST_LEGACY_WAV").unwrap();
        use sha2::Digest;
        assert_eq!(
            format!(
                "{:x}",
                sha2::Sha256::digest(std::fs::read(&source).unwrap())
            ),
            "1eb645414fb61898b1b0c2df5b5eb077948a6ee95b1bbff214e70ef09bef75f4"
        );
        let whisper = Arc::new(
            WhisperEngine::new_with_models_dir(Some(
                std::env::var("GIGAAM_TEST_WHISPER_MODELS_DIR")
                    .unwrap()
                    .into(),
            ))
            .unwrap(),
        );
        let parakeet = Arc::new(
            ParakeetEngine::new_with_models_dir(Some(
                std::env::var("GIGAAM_TEST_PARAKEET_MODELS_DIR")
                    .unwrap()
                    .into(),
            ))
            .unwrap(),
        );
        let _restore = RestoreEngines {
            whisper: WHISPER_ENGINE.lock().unwrap().replace(whisper),
            parakeet: PARAKEET_ENGINE.lock().unwrap().replace(parakeet),
        };
        for (provider, variable) in [
            (None, "GIGAAM_TEST_WHISPER_MODEL"),
            (Some("parakeet"), "GIGAAM_TEST_PARAKEET_MODEL"),
        ] {
            let folder = seed_meeting(&app, root.path(), Path::new(&source)).await;
            let result = start_retranscription(
                app.clone(),
                "synthetic-meeting".into(),
                folder.to_str().unwrap().to_owned(),
                Some("en".into()),
                Some(std::env::var(variable).unwrap()),
                provider.map(str::to_owned),
            )
            .await
            .unwrap();
            assert!(result.segments_count > 0);
            assert_preserved(&app, &folder, Path::new(&source)).await;
            let text = assert_persisted(&app, &folder).await;
            let normalized = text
                .chars()
                .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                normalized.contains("local transcription engine")
                    && normalized.contains("quick brown"),
                "{normalized}"
            );
        }
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[tokio::test]
    #[ignore = "requires pinned CPU DLL, four verified packages and synthetic WAV"]
    async fn model_backed_retranscription_all_four_models() {
        let _flags = RetranscriptionTestFlags::acquire().await;
        let runtime = std::env::var("GIGAAM_TEST_ORT_DLL").unwrap();
        use sha2::Digest;
        assert_eq!(
            format!(
                "{:x}",
                sha2::Sha256::digest(std::fs::read(&runtime).unwrap())
            ),
            "579b636403983254346a5c1d80bd28f1519cd1e284cd204f8d4ff41f8d711559"
        );
        ort::init_from(runtime)
            .with_execution_providers([ort::execution_providers::CPUExecutionProvider::default()
                .build()
                .error_on_failure()])
            .commit()
            .unwrap();
        let source = std::env::var("GIGAAM_TEST_WAV").unwrap();
        assert_eq!(
            format!(
                "{:x}",
                sha2::Sha256::digest(std::fs::read(&source).unwrap())
            ),
            "034a71efec3f2eb19b44093ba8f029a5d9e90db64ef4a2d14a5d4f08f8731659"
        );
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let manager = Arc::new(crate::gigaam_engine::downloads::DownloadManager::new(
            std::env::var("GIGAAM_TEST_PROVIDER_ROOT").unwrap().into(),
            crate::gigaam_engine::catalog::catalog().unwrap(),
        ));
        *app.state::<crate::gigaam_engine::commands::GigaAMState>()
            .0
            .lock()
            .await = Some(manager.clone());
        for id in ["v3_ctc", "v3_rnnt", "v3_e2e_ctc", "v3_e2e_rnnt"] {
            let folder = seed_meeting(&app, root.path(), Path::new(&source)).await;
            let language = match id {
                "v3_rnnt" => Some("auto"),
                "v3_e2e_ctc" => None,
                _ => Some("ru"),
            };
            let result = start_retranscription(
                app.clone(),
                "synthetic-meeting".into(),
                folder.to_str().unwrap().to_owned(),
                language.map(str::to_owned),
                Some(id.into()),
                Some("gigaam".into()),
            )
            .await
            .unwrap();
            assert_eq!(result.language.as_deref(), language);
            assert!(result.segments_count > 0);
            assert_preserved(&app, &folder, Path::new(&source)).await;
            let text = assert_persisted(&app, &folder).await;
            assert!(
                text.contains("сегодня") && text.contains("распознавание"),
                "synthetic fixture semantics"
            );
        }
        let folder = seed_meeting(&app, root.path(), Path::new(&source)).await;
        let old = snapshot_files(&folder);
        let broken = Arc::new(crate::gigaam_engine::downloads::DownloadManager::new(
            root.path().join("broken-packages"),
            crate::gigaam_engine::catalog::catalog().unwrap(),
        ));
        let corrupt_dir = broken.package_dir("v3_ctc").unwrap();
        std::fs::create_dir_all(&corrupt_dir).unwrap();
        let package = crate::gigaam_engine::catalog::catalog()
            .unwrap()
            .into_iter()
            .find(|package| package.name == "v3_ctc")
            .unwrap();
        let source_dir = manager.package_dir("v3_ctc").unwrap();
        for required in &package.files {
            if !required.path.ends_with(".onnx") {
                let name = Path::new(&required.path).file_name().unwrap();
                std::fs::copy(source_dir.join(name), corrupt_dir.join(name)).unwrap();
            }
        }
        let file = package
            .files
            .iter()
            .find(|file| file.path.ends_with(".onnx"))
            .unwrap();
        std::fs::write(
            corrupt_dir.join(Path::new(&file.path).file_name().unwrap()),
            b"synthetic corruption",
        )
        .unwrap();
        *app.state::<crate::gigaam_engine::commands::GigaAMState>()
            .0
            .lock()
            .await = Some(broken);
        let error = start_retranscription(
            app.clone(),
            "synthetic-meeting".into(),
            folder.to_str().unwrap().to_owned(),
            Some("ru".into()),
            Some("v3_ctc".into()),
            Some("gigaam".into()),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.to_lowercase().contains("size")
                || error.to_lowercase().contains("hash")
                || error.to_lowercase().contains("corrupt"),
            "{error}"
        );
        assert!(!error.to_lowercase().contains("missing"), "{error}");
        assert_eq!(snapshot_files(&folder), old);
        let (text,): (String,) = sqlx::query_as("SELECT transcript FROM transcripts")
            .fetch_one(app.state::<AppState>().db_manager.pool())
            .await
            .unwrap();
        assert_eq!(text, "old synthetic transcript");
    }
}
