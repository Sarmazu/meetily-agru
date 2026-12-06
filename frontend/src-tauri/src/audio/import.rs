// Audio file import module - allows importing external audio files as new meetings

use crate::api::TranscriptSegment;
use crate::audio::decoder::{decode_audio_file, decode_audio_file_with_progress};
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
use tauri_plugin_dialog::DialogExt;
use uuid::Uuid;

use super::audio_processing::create_meeting_folder;
use super::common::{create_transcript_segments, split_segment_at_silence, write_transcripts_json};
use super::constants::AUDIO_EXTENSIONS;
use super::recording_preferences::get_default_recordings_folder;

/// Global flag to track if import is in progress
static IMPORT_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Global flag to signal cancellation
static IMPORT_CANCELLED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
tokio::task_local! {
    static IMPORT_TEST_CONTEXT: Arc<gigaam_import_tests::WorkerContext>;
}

#[cfg(test)]
static IMPORT_TEST_LOCK: once_cell::sync::Lazy<Arc<tokio::sync::Mutex<()>>> =
    once_cell::sync::Lazy::new(|| Arc::new(tokio::sync::Mutex::new(())));

#[cfg(test)]
struct ImportTestFlags {
    _lock: tokio::sync::OwnedMutexGuard<()>,
    active: bool,
    cancelled: bool,
}
#[cfg(test)]
impl ImportTestFlags {
    async fn acquire() -> Self {
        let lock = IMPORT_TEST_LOCK.clone().lock_owned().await;
        Self {
            _lock: lock,
            active: IMPORT_IN_PROGRESS.swap(false, Ordering::SeqCst),
            cancelled: IMPORT_CANCELLED.swap(false, Ordering::SeqCst),
        }
    }
}
#[cfg(test)]
impl Drop for ImportTestFlags {
    fn drop(&mut self) {
        IMPORT_IN_PROGRESS.store(self.active, Ordering::SeqCst);
        IMPORT_CANCELLED.store(self.cancelled, Ordering::SeqCst);
    }
}

/// RAII guard for IMPORT_IN_PROGRESS flag
/// Ensures flag is cleared even if import panics or returns early
struct ImportGuard;

impl ImportGuard {
    /// Create guard and set flag atomically
    fn acquire() -> Result<Self, String> {
        if IMPORT_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("Import already in progress".to_string());
        }
        Ok(ImportGuard)
    }
}

impl Drop for ImportGuard {
    fn drop(&mut self) {
        IMPORT_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

/// VAD redemption time in milliseconds - bridges natural pauses in speech
/// Batch processing needs longer redemption (2000ms) than the live pipeline
/// (500ms) because the entire file is processed at once by VAD with no
/// latency requirement, and short redemption fragments speech at every
/// natural sentence/topic pause (500ms-2s)
const VAD_REDEMPTION_TIME_MS: u32 = 2000;

/// Maximum file size: 20GB (prevents OOM and excessive processing time)
const MAX_FILE_SIZE_BYTES: u64 = 20 * 1024 * 1024 * 1024; // 20GB

/// Information about a selected audio file
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioFileInfo {
    pub path: String,
    pub filename: String,
    pub duration_seconds: f64,
    pub size_bytes: u64,
    pub format: String,
}

/// Progress update emitted during import
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportProgress {
    pub stage: String, // "copying", "decoding", "vad", "transcribing", "saving"
    pub progress_percentage: u32,
    pub message: String,
}

/// Result of import
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportResult {
    pub meeting_id: String,
    pub title: String,
    pub segments_count: usize,
    pub duration_seconds: f64,
}

/// Error during import
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportError {
    pub error: String,
}

/// Warning emitted during import (non-fatal)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportWarning {
    pub warning: String,
    pub details: Option<String>,
}

/// Response when import is started
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportStarted {
    pub message: String,
}

/// Check if import is currently in progress
pub fn is_import_in_progress() -> bool {
    IMPORT_IN_PROGRESS.load(Ordering::SeqCst)
}

/// Cancel ongoing import
pub fn cancel_import() {
    IMPORT_CANCELLED.store(true, Ordering::SeqCst);
}

/// Validate an audio file and return its info using metadata-only approach
/// Falls back to full decode if metadata is unavailable
pub fn validate_audio_file(path: &Path) -> Result<AudioFileInfo> {
    // Check file exists
    if !path.exists() {
        return Err(anyhow!("File does not exist: {}", path.display()));
    }

    // Check extension
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();

    if !AUDIO_EXTENSIONS.contains(&extension.as_str()) {
        return Err(anyhow!(
            "Unsupported format: .{}. Supported: {}",
            extension,
            AUDIO_EXTENSIONS.join(", ")
        ));
    }

    // Get file size
    let metadata = std::fs::metadata(path).map_err(|e| anyhow!("Cannot read file: {}", e))?;
    let size_bytes = metadata.len();

    // Check file size limit
    if size_bytes > MAX_FILE_SIZE_BYTES {
        return Err(anyhow!(
            "File too large: {:.2}GB. Maximum supported size is {}GB",
            size_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            MAX_FILE_SIZE_BYTES / (1024 * 1024 * 1024)
        ));
    }

    // Get filename without extension for title
    let filename = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported Audio")
        .to_string();

    // Try fast metadata-only validation first
    let duration_seconds = match extract_duration_from_metadata(path) {
        Ok(duration) => {
            debug!("Got duration from metadata: {:.2}s (fast path)", duration);
            duration
        }
        Err(e) => {
            // Fallback to full decode if metadata unavailable
            warn!(
                "Metadata extraction failed: {}, falling back to full decode",
                e
            );
            let decoded = decode_audio_file(path)?;
            decoded.duration_seconds
        }
    };

    Ok(AudioFileInfo {
        path: path.to_string_lossy().to_string(),
        filename,
        duration_seconds,
        size_bytes,
        format: extension.to_uppercase(),
    })
}

/// Extract duration from audio file metadata without full decode
/// Returns error if metadata is unavailable, triggering fallback to full decode
fn extract_duration_from_metadata(path: &Path) -> Result<f64> {
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    // Open the file
    let file =
        std::fs::File::open(path).map_err(|e| anyhow!("Failed to open audio file: {}", e))?;

    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    // Set up format hint based on file extension
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    // Probe the file format (lightweight operation)
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| anyhow!("Failed to probe audio format: {}", e))?;

    let format = probed.format;

    // Find the first audio track
    use symphonia::core::codecs::CODEC_TYPE_NULL;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("No audio track found in file"))?;

    // Extract duration from metadata
    let sample_rate = track
        .codec_params
        .sample_rate
        .ok_or_else(|| anyhow!("Unknown sample rate"))?;

    let n_frames = track
        .codec_params
        .n_frames
        .ok_or_else(|| anyhow!("Frame count not available in metadata"))?;

    let duration_seconds = n_frames as f64 / sample_rate as f64;

    debug!(
        "Extracted metadata: {}Hz, {} frames, {:.2}s",
        sample_rate, n_frames, duration_seconds
    );

    Ok(duration_seconds)
}

/// Start import of an audio file
pub async fn start_import<R: Runtime>(
    app: AppHandle<R>,
    source_path: String,
    title: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
) -> Result<ImportResult> {
    let selection = super::common::capture_gigaam_selection(
        &app,
        provider.as_deref(),
        model.as_deref(),
        language.as_deref(),
    )
    .await?;
    start_import_captured(
        app,
        source_path,
        title,
        language,
        model,
        provider,
        selection,
    )
    .await
}

async fn start_import_captured<R: Runtime>(
    app: AppHandle<R>,
    source_path: String,
    title: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    selection: Option<GigaamSelection>,
) -> Result<ImportResult> {
    // Acquire guard - ensures flag is cleared even on panic/early return
    let _guard = ImportGuard::acquire().map_err(|e| anyhow!(e))?;

    // Reset cancellation flag
    IMPORT_CANCELLED.store(false, Ordering::SeqCst);

    let use_parakeet = provider.as_deref() == Some("parakeet");
    let use_gigaam = selection.is_some();
    let result = run_import(
        app.clone(),
        source_path,
        title,
        language,
        model,
        provider,
        selection,
        None,
    )
    .await;

    // Unload the engine after the batch job (success, failure, or cancellation)
    if !use_gigaam {
        super::common::unload_engine_after_batch(use_parakeet).await;
    }

    // Guard will automatically clear flag on drop
    // No need for manual: IMPORT_IN_PROGRESS.store(false, Ordering::SeqCst);

    match &result {
        Ok(res) => {
            let _ = app.emit(
                "import-complete",
                serde_json::json!({
                    "meeting_id": res.meeting_id,
                    "title": res.title,
                    "segments_count": res.segments_count,
                    "duration_seconds": res.duration_seconds
                }),
            );
        }
        Err(e) => {
            let _ = app.emit(
                "import-error",
                ImportError {
                    error: e.to_string(),
                },
            );
        }
    }

    result
}

/// Internal function to run import
async fn run_import<R: Runtime>(
    app: AppHandle<R>,
    source_path: String,
    title: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    selection: Option<GigaamSelection>,
    output_root: Option<PathBuf>,
) -> Result<ImportResult> {
    let source = PathBuf::from(&source_path);

    // Validate source file
    if !source.exists() {
        return Err(anyhow!("Source file not found: {}", source.display()));
    }

    info!(
        "Starting import for '{}' from {} with language {:?}, model {:?}, provider {:?}",
        title, source_path, language, model, provider
    );

    // Determine which provider to use (default to whisper)
    let use_parakeet = provider.as_deref() == Some("parakeet");

    emit_progress(&app, "copying", 5, "Creating meeting folder...");

    // Check for cancellation
    if IMPORT_CANCELLED.load(Ordering::SeqCst) {
        return Err(anyhow!("Import cancelled"));
    }

    // Create meeting folder
    #[cfg(test)]
    let output_root = output_root.or_else(|| {
        IMPORT_TEST_CONTEXT
            .try_with(|context| context.root.clone())
            .ok()
    });
    let base_folder = output_root.unwrap_or_else(get_default_recordings_folder);
    let meeting_folder = create_meeting_folder(&base_folder, &title, false)?;

    // Copy audio file to meeting folder
    emit_progress(&app, "copying", 10, "Copying audio file...");

    let dest_filename = format!(
        "audio.{}",
        source.extension().and_then(|e| e.to_str()).unwrap_or("mp4")
    );
    let dest_path = meeting_folder.join(&dest_filename);

    let src = source.clone();
    let dst = dest_path.clone();
    tokio::task::spawn_blocking(move || std::fs::copy(&src, &dst))
        .await
        .map_err(|e| anyhow!("Copy task join error: {}", e))?
        .map_err(|e| anyhow!("Failed to copy audio file: {}", e))?;

    info!("Copied audio to: {}", dest_path.display());

    // Check for cancellation
    if IMPORT_CANCELLED.load(Ordering::SeqCst) {
        // Cleanup: remove the meeting folder
        let _ = std::fs::remove_dir_all(&meeting_folder);
        return Err(anyhow!("Import cancelled"));
    }

    emit_progress(&app, "decoding", 15, "Decoding audio file...");

    // Decode the audio file with progress updates
    let app_for_decode = app.clone();
    let decode_progress = Box::new(move |progress: u32, msg: &str| {
        // Map decode progress: 15% + (progress * 0.05) to go from 15% to 20%
        let overall_progress = 15 + ((progress as f32 * 0.05) as u32);
        emit_progress(&app_for_decode, "decoding", overall_progress, msg);
    });

    let path_for_decode = dest_path.clone();
    let decoded = tokio::task::spawn_blocking(move || {
        decode_audio_file_with_progress(&path_for_decode, Some(decode_progress))
    })
    .await
    .map_err(|e| anyhow!("Decode task join error: {}", e))??;
    let duration_seconds = decoded.duration_seconds;

    info!(
        "Decoded audio: {:.2}s, {}Hz, {} channels",
        duration_seconds, decoded.sample_rate, decoded.channels
    );

    emit_progress(&app, "resampling", 20, "Converting audio format...");

    // Check for cancellation
    if IMPORT_CANCELLED.load(Ordering::SeqCst) {
        let _ = std::fs::remove_dir_all(&meeting_folder);
        return Err(anyhow!("Import cancelled"));
    }

    // Convert to 16kHz mono format with progress updates
    let app_for_resample = app.clone();
    let resample_progress = Box::new(move |progress: u32, msg: &str| {
        // Map resample progress: 20% + (progress * 0.05) to go from 20% to 25%
        let overall_progress = 20 + ((progress as f32 * 0.05) as u32);
        emit_progress(&app_for_resample, "resampling", overall_progress, msg);
    });

    let audio_samples = tokio::task::spawn_blocking(move || {
        decoded.to_whisper_format_with_progress(Some(resample_progress))
    })
    .await
    .map_err(|e| anyhow!("Resample task join error: {}", e))?;
    info!(
        "Converted to 16kHz mono format: {} samples",
        audio_samples.len()
    );

    emit_progress(&app, "vad", 25, "Detecting speech segments...");

    // Check for cancellation
    if IMPORT_CANCELLED.load(Ordering::SeqCst) {
        let _ = std::fs::remove_dir_all(&meeting_folder);
        return Err(anyhow!("Import cancelled"));
    }

    // Use VAD to find speech segments
    let app_for_vad = app.clone();

    let speech_segments = tokio::task::spawn_blocking(move || {
        get_speech_chunks_with_progress(
            &audio_samples,
            VAD_REDEMPTION_TIME_MS,
            |vad_progress, segments_found| {
                let overall_progress = 25 + (vad_progress as f32 * 0.05) as u32;
                emit_progress(
                    &app_for_vad,
                    "vad",
                    overall_progress,
                    &format!(
                        "Detecting speech segments... {}% ({} found)",
                        vad_progress, segments_found
                    ),
                );
                !IMPORT_CANCELLED.load(Ordering::SeqCst)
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

        // Emit warning to frontend
        let _ = app.emit(
            "import-warning",
            ImportWarning {
                warning: "No speech detected in audio file".to_string(),
                details: Some(
                    "The file was imported successfully, but VAD did not detect any speech. \
                     The meeting was created but contains no transcripts."
                        .to_string(),
                ),
            },
        );
        // Still create the meeting, just with no transcripts
    }

    // Check for cancellation
    if IMPORT_CANCELLED.load(Ordering::SeqCst) {
        let _ = std::fs::remove_dir_all(&meeting_folder);
        return Err(anyhow!("Import cancelled"));
    }

    emit_progress(&app, "transcribing", 30, "Loading transcription engine...");

    // Initialize the appropriate engine
    let use_gigaam = selection.is_some();
    let gigaam_provider: Option<
        Arc<dyn crate::audio::transcription::provider::TranscriptionProvider>,
    > = if let Some(selection) = selection.filter(|_| total_segments > 0) {
        #[cfg(test)]
        let injected = IMPORT_TEST_CONTEXT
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
    let whisper_engine = if !use_parakeet && !use_gigaam && total_segments > 0 {
        Some(get_or_init_whisper(&app, model.as_deref()).await?)
    } else {
        None
    };
    let parakeet_engine = if use_parakeet && total_segments > 0 {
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

    // Process each speech segment
    let mut all_transcripts: Vec<(String, f64, f64)> = Vec::new();
    let mut total_confidence = 0.0f32;

    for (i, segment) in processable_segments.iter().enumerate() {
        if IMPORT_CANCELLED.load(Ordering::SeqCst) {
            let _ = std::fs::remove_dir_all(&meeting_folder);
            return Err(anyhow!("Import cancelled"));
        }

        let progress = 30 + ((i as f32 / processable_count.max(1) as f32) * 50.0) as u32;
        let segment_duration_sec = (segment.end_timestamp_ms - segment.start_timestamp_ms) / 1000.0;
        emit_progress(
            &app,
            "transcribing",
            progress,
            &format!(
                "Transcribing segment {} of {} ({:.1}s)...",
                i + 1,
                processable_count,
                segment_duration_sec
            ),
        );

        // Skip very short segments
        if segment.samples.len() < 1600 {
            debug!(
                "Skipping short segment {} with {} samples",
                i,
                segment.samples.len()
            );
            continue;
        }

        // Transcribe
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
    if IMPORT_CANCELLED.load(Ordering::SeqCst) {
        let _ = std::fs::remove_dir_all(&meeting_folder);
        return Err(anyhow!("Import cancelled"));
    }

    emit_progress(&app, "saving", 85, "Creating meeting...");

    // Create transcript segments
    let segments = create_transcript_segments(&all_transcripts);

    // Save to database
    let app_state = app
        .try_state::<AppState>()
        .ok_or_else(|| anyhow!("App state not available"))?;

    let meeting_id = create_meeting_with_transcripts(
        app_state.db_manager.pool(),
        &title,
        &segments,
        meeting_folder.to_string_lossy().to_string(),
    )
    .await?;

    // Write transcripts.json and metadata.json to the meeting folder
    emit_progress(&app, "saving", 90, "Writing transcript files...");

    if let Err(e) = write_transcripts_json(&meeting_folder, &segments) {
        warn!("Failed to write transcripts.json: {}", e);
    }

    if let Err(e) = write_import_metadata(
        &meeting_folder,
        &meeting_id,
        &title,
        duration_seconds,
        &dest_filename,
        "import",
    ) {
        warn!("Failed to write metadata.json: {}", e);
    }

    emit_progress(&app, "complete", 100, "Import complete");

    Ok(ImportResult {
        meeting_id,
        title,
        segments_count: segments.len(),
        duration_seconds,
    })
}

/// Emit progress event
fn emit_progress<R: Runtime>(app: &AppHandle<R>, stage: &str, progress: u32, message: &str) {
    let _ = app.emit(
        "import-progress",
        ImportProgress {
            stage: stage.to_string(),
            progress_percentage: progress,
            message: message.to_string(),
        },
    );
}

/// Create a new meeting with transcripts in the database
async fn create_meeting_with_transcripts(
    pool: &sqlx::SqlitePool,
    title: &str,
    segments: &[TranscriptSegment],
    folder_path: String,
) -> Result<String> {
    let meeting_id = format!("meeting-{}", Uuid::new_v4());
    let now = chrono::Utc::now();

    // Start transaction
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| anyhow!("DB error: {}", e))?;
    let mut tx = sqlx::Connection::begin(&mut *conn)
        .await
        .map_err(|e| anyhow!("Failed to start transaction: {}", e))?;

    // Insert meeting
    sqlx::query(
        "INSERT INTO meetings (id, title, created_at, updated_at, folder_path)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&meeting_id)
    .bind(title)
    .bind(now)
    .bind(now)
    .bind(&folder_path)
    .execute(&mut *tx)
    .await
    .map_err(|e| anyhow!("Failed to create meeting: {}", e))?;

    // Insert transcripts
    for segment in segments {
        sqlx::query(
            "INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time, duration)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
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

    tx.commit()
        .await
        .map_err(|e| anyhow!("Failed to commit transaction: {}", e))?;

    info!(
        "Created meeting '{}' with {} transcripts",
        meeting_id,
        segments.len()
    );

    Ok(meeting_id)
}

/// Get or initialize the Whisper engine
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
            let target_model = match requested_model {
                Some(model) => model.to_string(),
                None => get_configured_model(app, "whisper").await?,
            };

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

                if let Err(e) = e.discover_models().await {
                    warn!("Model discovery error (continuing): {}", e);
                }

                e.load_model(&target_model)
                    .await
                    .map_err(|e| anyhow!("Failed to load model '{}': {}", target_model, e))?;
            }

            Ok(e)
        }
        None => Err(anyhow!("Whisper engine not initialized")),
    }
}

/// Get or initialize the Parakeet engine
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
            let target_model = match requested_model {
                Some(model) => model.to_string(),
                None => get_configured_model(app, "parakeet").await?,
            };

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

                if let Err(e) = e.discover_models().await {
                    warn!("Model discovery error (continuing): {}", e);
                }

                e.load_model(&target_model)
                    .await
                    .map_err(|e| anyhow!("Failed to load model '{}': {}", target_model, e))?;
            }

            Ok(e)
        }
        None => Err(anyhow!("Parakeet engine not initialized")),
    }
}

/// Get the configured model from database
async fn get_configured_model<R: Runtime>(
    app: &AppHandle<R>,
    provider_type: &str,
) -> Result<String> {
    let app_state = app
        .try_state::<AppState>()
        .ok_or_else(|| anyhow!("App state not available"))?;

    let result: Option<(String, String)> =
        sqlx::query_as("SELECT provider, model FROM transcript_settings WHERE id = '1'")
            .fetch_optional(app_state.db_manager.pool())
            .await
            .map_err(|e| anyhow!("Failed to query config: {}", e))?;

    match result {
        Some((provider, model)) => {
            if (provider_type == "whisper" && (provider == "localWhisper" || provider == "whisper"))
                || (provider_type == "parakeet" && provider == "parakeet")
            {
                Ok(model)
            } else {
                // Return default model for the requested type
                Ok(if provider_type == "parakeet" {
                    DEFAULT_PARAKEET_MODEL.to_string()
                } else {
                    DEFAULT_WHISPER_MODEL.to_string()
                })
            }
        }
        None => Ok(if provider_type == "parakeet" {
            DEFAULT_PARAKEET_MODEL.to_string()
        } else {
            DEFAULT_WHISPER_MODEL.to_string()
        }),
    }
}

/// Write metadata.json to a meeting folder (atomic write with temp file)
fn write_import_metadata(
    folder: &Path,
    meeting_id: &str,
    title: &str,
    duration_seconds: f64,
    audio_filename: &str,
    source: &str,
) -> Result<()> {
    let metadata_path = folder.join("metadata.json");
    let temp_path = folder.join(".metadata.json.tmp");
    let now = chrono::Utc::now().to_rfc3339();

    let json = serde_json::json!({
        "version": "1.0",
        "meeting_id": meeting_id,
        "meeting_name": title,
        "created_at": now,
        "completed_at": now,
        "duration_seconds": duration_seconds,
        "audio_file": audio_filename,
        "transcript_file": "transcripts.json",
        "status": "completed",
        "source": source
    });

    let json_string = serde_json::to_string_pretty(&json)?;
    std::fs::write(&temp_path, &json_string)?;
    std::fs::rename(&temp_path, &metadata_path)?;

    info!("Wrote metadata.json to {}", metadata_path.display());
    Ok(())
}

// ============================================================================
// Tauri Commands
// ============================================================================

/// Select an audio file and validate it
#[tauri::command]
pub async fn select_and_validate_audio_command<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Option<AudioFileInfo>, String> {
    info!("Opening file dialog for audio import");

    // Use spawn_blocking to avoid blocking async runtime
    let app_clone = app.clone();
    let file_path = tokio::task::spawn_blocking(move || {
        app_clone
            .dialog()
            .file()
            .add_filter(
                "Audio Files",
                &AUDIO_EXTENSIONS.iter().map(|s| *s).collect::<Vec<_>>(),
            )
            .blocking_pick_file()
    })
    .await
    .map_err(|e| format!("File dialog task failed: {}", e))?;

    match file_path {
        Some(path) => {
            let path_str = path.to_string();
            info!("User selected: {}", path_str);

            match validate_audio_file(Path::new(&path_str)) {
                Ok(info) => Ok(Some(info)),
                Err(e) => {
                    error!("Validation failed: {}", e);
                    Err(e.to_string())
                }
            }
        }
        None => {
            info!("User cancelled file selection");
            Ok(None)
        }
    }
}

/// Validate an audio file from a given path (for drag-drop)
#[tauri::command]
pub async fn validate_audio_file_command(path: String) -> Result<AudioFileInfo, String> {
    info!("Validating audio file: {}", path);
    validate_audio_file(Path::new(&path)).map_err(|e| e.to_string())
}

/// Start importing an audio file (Beta gated using configContext.betaFeatures)
#[tauri::command]
pub async fn start_import_audio_command<R: Runtime>(
    app: AppHandle<R>,
    source_path: String,
    title: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
) -> Result<ImportStarted, String> {
    let selection = super::common::capture_gigaam_selection(
        &app,
        provider.as_deref(),
        model.as_deref(),
        language.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())?;
    // Check if import is already in progress (guard will be acquired in start_import)
    if IMPORT_IN_PROGRESS.load(Ordering::SeqCst) {
        return Err("Import already in progress".to_string());
    }

    // Spawn import in background
    let worker = async move {
        #[cfg(test)]
        if let Some(context) = IMPORT_TEST_CONTEXT.try_with(Arc::clone).ok() {
            if let Some((captured, resume)) = &context.capture_barrier {
                captured.notify_one();
                resume.notified().await;
            }
        }
        let result = start_import_captured(
            app,
            source_path,
            title,
            language,
            model,
            provider,
            selection,
        )
        .await;

        if let Err(e) = result {
            error!("Import failed: {}", e);
        }
    };
    #[cfg(test)]
    let worker = {
        let context = IMPORT_TEST_CONTEXT.try_with(Arc::clone).ok();
        async move {
            if let Some(context) = context {
                IMPORT_TEST_CONTEXT.scope(context, worker).await;
            } else {
                worker.await;
            }
        }
    };
    tauri::async_runtime::spawn(worker);

    Ok(ImportStarted {
        message: "Import started".to_string(),
    })
}

/// Cancel ongoing import
#[tauri::command]
pub async fn cancel_import_command() -> Result<(), String> {
    if !is_import_in_progress() {
        return Err("No import in progress".to_string());
    }
    cancel_import();
    Ok(())
}

/// Check if import is in progress
#[tauri::command]
pub async fn is_import_in_progress_command() -> bool {
    is_import_in_progress()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_audio_extensions() {
        assert!(AUDIO_EXTENSIONS.contains(&"mp4"));
        assert!(AUDIO_EXTENSIONS.contains(&"wav"));
        assert!(AUDIO_EXTENSIONS.contains(&"mp3"));
        assert!(!AUDIO_EXTENSIONS.contains(&"txt"));
    }

    #[test]
    fn test_create_transcript_segments_empty() {
        let transcripts: Vec<(String, f64, f64)> = vec![];
        let segments = create_transcript_segments(&transcripts);
        assert!(segments.is_empty());
    }

    #[test]
    fn test_create_transcript_segments_single() {
        let transcripts = vec![("Hello world".to_string(), 0.0, 1500.0)];
        let segments = create_transcript_segments(&transcripts);

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "Hello world");
        assert_eq!(segments[0].audio_start_time, Some(0.0));
        assert_eq!(segments[0].audio_end_time, Some(1.5));
    }

    #[tokio::test]
    async fn test_cancellation_flag() {
        let _flags = ImportTestFlags::acquire().await;
        IMPORT_CANCELLED.store(false, Ordering::SeqCst);
        IMPORT_IN_PROGRESS.store(false, Ordering::SeqCst);

        assert!(!is_import_in_progress());

        cancel_import();
        assert!(IMPORT_CANCELLED.load(Ordering::SeqCst));

        // Reset
        IMPORT_CANCELLED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn test_extract_duration_from_metadata_wav() {
        // Test with sample WAV file if available
        let test_path = Path::new("../../backend/whisper.cpp/samples/jfk.wav");
        if test_path.exists() {
            let result = extract_duration_from_metadata(test_path);
            // Should succeed and return a reasonable duration
            assert!(result.is_ok());
            let duration = result.unwrap();
            assert!(
                duration > 0.0 && duration < 60.0,
                "Duration {} seems unreasonable",
                duration
            );
        }
    }

    #[test]
    fn test_extract_duration_from_metadata_mp3() {
        // Test with sample MP3 file if available
        let test_path = Path::new("../../backend/whisper.cpp/samples/jfk.mp3");
        if test_path.exists() {
            let result = extract_duration_from_metadata(test_path);
            // MP3 files may not have n_frames metadata, so fallback is expected
            // We just verify it doesn't panic
            let _ = result;
        }
    }

    #[test]
    fn test_validate_audio_file_with_metadata() {
        // Test validation with actual audio file
        let test_path = Path::new("../../backend/whisper.cpp/samples/jfk.wav");
        if test_path.exists() {
            let result = validate_audio_file(test_path);
            assert!(result.is_ok());
            let info = result.unwrap();
            assert_eq!(info.format, "WAV");
            assert!(info.duration_seconds > 0.0);
            assert!(info.size_bytes > 0);
        }
    }

    #[test]
    fn test_validate_audio_file_nonexistent() {
        let result = validate_audio_file(Path::new("/nonexistent/file.mp4"));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("does not exist"));
    }

    #[test]
    fn test_validate_audio_file_wrong_extension() {
        // Create a temporary file with wrong extension
        let temp_dir = std::env::temp_dir();
        let temp_file = temp_dir.join("test_audio.txt");
        let _ = std::fs::write(&temp_file, b"dummy content");

        let result = validate_audio_file(&temp_file);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Unsupported format"));

        // Cleanup
        let _ = std::fs::remove_file(temp_file);
    }

    #[test]
    fn test_split_segment_at_silence_short_segment() {
        // Segment shorter than max — returned as-is
        let segment = crate::audio::vad::SpeechSegment {
            start_sample: 0, end_sample: 0,
            samples: vec![0.1; 16000], // 1 second
            start_timestamp_ms: 0.0,
            end_timestamp_ms: 1000.0,
            confidence: 0.9,
        };
        let result = split_segment_at_silence(&segment, 25 * 16000);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].samples.len(), 16000);
    }

    #[test]
    fn test_split_segment_at_silence_splits_long_segment() {
        // 60-second segment of low-level noise with a silent gap at ~25s
        let mut samples = vec![0.01f32; 60 * 16000];
        // Insert silence at 25 seconds (sample 400000)
        for i in (25 * 16000)..(25 * 16000 + 3200) {
            samples[i] = 0.0;
        }
        let segment = crate::audio::vad::SpeechSegment {
            start_sample: 0, end_sample: 0,
            samples,
            start_timestamp_ms: 0.0,
            end_timestamp_ms: 60_000.0,
            confidence: 0.9,
        };

        let result = split_segment_at_silence(&segment, 25 * 16000);
        assert!(
            result.len() >= 2,
            "Should split into at least 2 segments, got {}",
            result.len()
        );

        // All sub-segments should have samples
        for (i, seg) in result.iter().enumerate() {
            assert!(!seg.samples.is_empty(), "Segment {} is empty", i);
            assert!(
                seg.start_timestamp_ms < seg.end_timestamp_ms,
                "Segment {} has invalid timestamps: {} >= {}",
                i,
                seg.start_timestamp_ms,
                seg.end_timestamp_ms
            );
        }
    }

    #[test]
    fn test_split_segment_at_silence_no_silence_uses_overlap() {
        // Continuous speech (constant energy) — should still split with overlap
        let segment = crate::audio::vad::SpeechSegment {
            start_sample: 0, end_sample: 0,
            samples: vec![0.5f32; 60 * 16000], // 60 seconds of "speech"
            start_timestamp_ms: 0.0,
            end_timestamp_ms: 60_000.0,
            confidence: 0.9,
        };

        let result = split_segment_at_silence(&segment, 25 * 16000);
        assert!(result.len() >= 2);

        // Total samples should exceed input due to overlap
        let total_samples: usize = result.iter().map(|s| s.samples.len()).sum();
        assert!(
            total_samples >= 60 * 16000,
            "Overlap should not lose samples"
        );
    }

    #[test]
    fn test_write_transcripts_json() {
        let dir = tempfile::tempdir().unwrap();
        let segments = vec![
            TranscriptSegment {
                id: "t-1".to_string(),
                text: "Hello world".to_string(),
                timestamp: "2024-01-01T00:00:00Z".to_string(),
                audio_start_time: Some(0.0),
                audio_end_time: Some(1.5),
                duration: Some(1.5),
            },
            TranscriptSegment {
                id: "t-2".to_string(),
                text: "Second segment".to_string(),
                timestamp: "2024-01-01T00:00:01Z".to_string(),
                audio_start_time: Some(2.0),
                audio_end_time: Some(3.5),
                duration: Some(1.5),
            },
        ];

        let result = write_transcripts_json(dir.path(), &segments);
        assert!(
            result.is_ok(),
            "write_transcripts_json failed: {:?}",
            result
        );

        // Verify file exists and is valid JSON
        let path = dir.path().join("transcripts.json");
        assert!(path.exists());

        let content = std::fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["total_segments"], 2);
        assert_eq!(parsed["version"], "1.0");
        assert_eq!(parsed["segments"][0]["text"], "Hello world");
        assert_eq!(parsed["segments"][1]["text"], "Second segment");
        assert_eq!(parsed["segments"][0]["sequence_id"], 0);
        assert_eq!(parsed["segments"][1]["sequence_id"], 1);

        // Verify temp file was cleaned up
        assert!(!dir.path().join(".transcripts.json.tmp").exists());
    }

    #[test]
    fn test_write_import_metadata() {
        let dir = tempfile::tempdir().unwrap();

        let result = write_import_metadata(
            dir.path(),
            "meeting-123",
            "Test Meeting",
            1800.0,
            "audio.mp4",
            "import",
        );
        assert!(result.is_ok(), "write_import_metadata failed: {:?}", result);

        let path = dir.path().join("metadata.json");
        assert!(path.exists());

        let content = std::fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["version"], "1.0");
        assert_eq!(parsed["meeting_id"], "meeting-123");
        assert_eq!(parsed["meeting_name"], "Test Meeting");
        assert_eq!(parsed["duration_seconds"], 1800.0);
        assert_eq!(parsed["audio_file"], "audio.mp4");
        assert_eq!(parsed["status"], "completed");
        assert_eq!(parsed["source"], "import");
    }

    /// Integration test that decodes a real audio file and runs VAD.
    /// Run with: TEST_AUDIO_PATH=/path/to/audio.mp4 cargo test -- --ignored --nocapture
    #[test]
    #[ignore]
    fn test_import_pipeline_decode_vad() {
        let audio_path = std::env::var("TEST_AUDIO_PATH")
            .expect("Set TEST_AUDIO_PATH to run this integration test");

        let path = Path::new(&audio_path);
        assert!(path.exists(), "Audio file not found: {}", audio_path);

        // Step 1: Decode
        println!("Decoding {}...", audio_path);
        let decoded =
            crate::audio::decoder::decode_audio_file(path).expect("Failed to decode audio file");
        println!(
            "Decoded: {:.2}s, {}Hz, {} channels, {} samples",
            decoded.duration_seconds,
            decoded.sample_rate,
            decoded.channels,
            decoded.samples.len()
        );

        // Step 2: Resample to 16kHz mono
        println!("Resampling to 16kHz mono...");
        let samples = decoded.to_whisper_format();
        println!(
            "Resampled: {} samples ({:.2}s at 16kHz)",
            samples.len(),
            samples.len() as f64 / 16000.0
        );

        // Step 3: Run VAD with both redemption times and compare
        for redemption_ms in [400u32, 2000] {
            println!("\n--- VAD with redemption_time={}ms ---", redemption_ms);
            let segments = crate::audio::vad::get_speech_chunks_with_progress(
                &samples,
                redemption_ms,
                |progress, count| {
                    if progress % 20 == 0 {
                        println!("  VAD progress: {}% ({} segments)", progress, count);
                    }
                    true
                },
            )
            .expect("VAD failed");

            let total_segments = segments.len();
            println!("Found {} segments", total_segments);

            if !segments.is_empty() {
                let durations: Vec<f64> = segments
                    .iter()
                    .map(|s| s.end_timestamp_ms - s.start_timestamp_ms)
                    .collect();
                let total_speech: f64 = durations.iter().sum();
                let avg = total_speech / durations.len() as f64;
                let min = durations.iter().cloned().fold(f64::INFINITY, f64::min);
                let max = durations.iter().cloned().fold(f64::NEG_INFINITY, f64::max);

                println!(
                    "Stats: avg={:.0}ms, min={:.0}ms, max={:.0}ms, total_speech={:.1}s/{:.1}s ({:.0}%)",
                    avg, min, max,
                    total_speech / 1000.0,
                    decoded.duration_seconds,
                    (total_speech / 1000.0 / decoded.duration_seconds) * 100.0
                );

                // Segments over 25s that would be split
                let oversized = durations.iter().filter(|d| **d > 25_000.0).count();
                println!("Segments >25s (would be split): {}", oversized);

                // Basic sanity checks
                assert!(total_speech > 0.0, "No speech detected");
                for (i, seg) in segments.iter().enumerate() {
                    assert!(!seg.samples.is_empty(), "Segment {} has no samples", i);
                    assert!(
                        seg.end_timestamp_ms > seg.start_timestamp_ms,
                        "Segment {} has invalid timestamps",
                        i
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod file_provider_guard_tests {
    use super::*;

    #[tokio::test]
    async fn gigaam_command_rejects_invalid_selection_before_background_operation() {
        let _flags = ImportTestFlags::acquire().await;
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock application")
            .handle()
            .clone();
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("nonexistent-synthetic-input.wav");
        let path = missing.to_str().unwrap();
        let active_before = IMPORT_IN_PROGRESS.load(Ordering::SeqCst);
        let cancelled_before = IMPORT_CANCELLED.load(Ordering::SeqCst);
        let result = start_import_audio_command(
            app,
            path.into(),
            "synthetic-title".into(),
            Some("ru".into()),
            Some("unknown_model".into()),
            Some("gigaam".into()),
        )
        .await;
        let error = result
            .err()
            .expect("GigaAM command must reject synchronously");
        assert!(error.contains("GigaAM"));
        assert!(error.contains("model ID"));
        assert_eq!(IMPORT_IN_PROGRESS.load(Ordering::SeqCst), active_before);
        assert_eq!(IMPORT_CANCELLED.load(Ordering::SeqCst), cancelled_before);
        assert!(!missing.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

#[cfg(test)]
mod gigaam_import_tests {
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
        pub(super) root: PathBuf,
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

    #[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
    #[tokio::test]
    async fn unsupported_platform_rejects_before_spawn_or_audio_inspection() {
        let _flags = ImportTestFlags::acquire().await;
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let error = start_import_audio_command(
            app.handle().clone(),
            "absent-silence.wav".into(),
            "synthetic".into(),
            Some("ru".into()),
            Some("v3_ctc".into()),
            Some("gigaam".into()),
        )
        .await
        .unwrap_err();
        assert!(error.contains("requires Windows x64"));
        assert!(!is_import_in_progress());
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[tokio::test]
    async fn capture_explicit_model_never_needs_settings_and_rejects_invalid_input() {
        let _flags = ImportTestFlags::acquire().await;
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        for id in ["v3_ctc", "v3_rnnt", "v3_e2e_ctc", "v3_e2e_rnnt"] {
            let selection = super::super::common::capture_gigaam_selection(
                app.handle(),
                Some("gigaam"),
                Some(id),
                Some("ru"),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(selection.model(), id);
            assert_eq!(selection.language(), "ru");
        }
        assert!(super::super::common::capture_gigaam_selection(
            app.handle(),
            Some("gigaam"),
            None,
            None
        )
        .await
        .is_err());
        for (model, language) in [("unknown", "ru"), ("v3_ctc", "en")] {
            assert!(start_import(
                app.handle().clone(),
                "absent.wav".into(),
                "synthetic".into(),
                Some(language.into()),
                Some(model.into()),
                Some("gigaam".into())
            )
            .await
            .is_err());
        }
        assert!(super::super::common::capture_gigaam_selection(
            app.handle(),
            None,
            None,
            Some("en")
        )
        .await
        .unwrap()
        .is_none());
        assert!(super::super::common::capture_gigaam_selection(
            app.handle(),
            Some("parakeet"),
            None,
            None
        )
        .await
        .unwrap()
        .is_none());
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[tokio::test]
    async fn captured_selection_survives_settings_change_and_requires_matching_setting() {
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let state = app.state::<AppState>();
        let pool = state.db_manager.pool();
        SettingsRepository::save_transcript_config(pool, "gigaam", "v3_ctc")
            .await
            .unwrap();
        let selected =
            super::super::common::capture_gigaam_selection(&app, Some("gigaam"), None, Some("ru"))
                .await
                .unwrap()
                .unwrap();
        SettingsRepository::save_transcript_config(pool, "parakeet", "other")
            .await
            .unwrap();
        assert_eq!(selected.model(), "v3_ctc");
        assert_eq!(selected.language(), "ru");
        assert!(
            super::super::common::capture_gigaam_selection(&app, Some("gigaam"), None, None)
                .await
                .is_err()
        );
        let explicit = super::super::common::capture_gigaam_selection(
            &app,
            Some("gigaam"),
            Some("v3_rnnt"),
            None,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(explicit.model(), "v3_rnnt");
    }

    #[tokio::test]
    async fn real_persistence_preserves_outer_timestamps_punctuation_and_no_confidence() {
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let segments =
            create_transcript_segments(&[("Синтетический текст, проверка!".into(), 1250., 29000.)]);
        let state = app.state::<AppState>();
        let id = create_meeting_with_transcripts(
            state.db_manager.pool(),
            "synthetic",
            &segments,
            root.path().to_string_lossy().into(),
        )
        .await
        .unwrap();
        write_transcripts_json(root.path(), &segments).unwrap();
        write_import_metadata(root.path(), &id, "synthetic", 30., "audio.wav", "import").unwrap();
        let row: (String, f64, f64) = sqlx::query_as("SELECT transcript, audio_start_time, audio_end_time FROM transcripts WHERE meeting_id = ?").bind(id).fetch_one(state.db_manager.pool()).await.unwrap();
        assert_eq!(row, (segments[0].text.clone(), 1.25, 29.));
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("transcripts.json")).unwrap())
                .unwrap();
        assert_eq!(json["segments"][0]["text"], segments[0].text);
        assert!(json["segments"][0].get("confidence").is_none());
        assert_eq!(json["total_segments"], 1);
    }

    #[tokio::test]
    async fn gigaam_inference_failure_is_not_empty_success() {
        use crate::audio::transcription::provider::{
            TranscriptResult, TranscriptionError, TranscriptionProvider,
        };
        struct FailingProvider;
        #[async_trait::async_trait]
        impl TranscriptionProvider for FailingProvider {
            async fn transcribe(
                &self,
                _audio: Vec<f32>,
                _language: Option<String>,
            ) -> std::result::Result<TranscriptResult, TranscriptionError> {
                Err(TranscriptionError::EngineFailed(
                    "synthetic inference failure".into(),
                ))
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
        let error = super::super::common::transcribe_gigaam_audio(&FailingProvider, vec![0.; 1600])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("synthetic inference failure"));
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
                    text: "Синтетический текст, проверка!".into(),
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
        let _flags = ImportTestFlags::acquire().await;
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
        for mode in ["failure", "cancel", "snapshot"] {
            let root = tempfile::tempdir().unwrap();
            let app = mock_app(root.path()).await;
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
                calls: AtomicUsize::new(0),
                total,
            });
            let weak = Arc::downgrade(&provider);
            let captured = Arc::new(Notify::new());
            let resume = Arc::new(Notify::new());
            let (opened, mut selections) = tokio::sync::mpsc::unbounded_channel();
            let context = Arc::new(WorkerContext {
                root: root.path().join("output"),
                provider: std::sync::Mutex::new(Some(provider)),
                capture_barrier: Some((captured.clone(), resume.clone())),
                opened: Some(opened),
            });
            let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
            let errors = events.clone();
            app.listen("import-error", move |event| {
                let _ = errors.send((false, event.payload().to_owned()));
            });
            app.listen("import-complete", move |event| {
                let _ = events.send((true, event.payload().to_owned()));
            });
            IMPORT_TEST_CONTEXT
                .scope(
                    context,
                    start_import_audio_command(
                        app.clone(),
                        source.clone(),
                        "synthetic-worker".into(),
                        Some("ru".into()),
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
            assert_eq!(selection.language(), "ru");
            tokio::time::timeout(std::time::Duration::from_secs(30), entered.notified())
                .await
                .unwrap();
            assert!(!finished.load(Ordering::SeqCst));
            assert!(!dropped.load(Ordering::SeqCst));
            assert!(weak.upgrade().is_some());
            if mode == "cancel" {
                cancel_import_command().await.unwrap();
                assert!(is_import_in_progress());
                assert!(!dropped.load(Ordering::SeqCst));
            }
            release.notify_one();
            let (success, payload) =
                tokio::time::timeout(std::time::Duration::from_secs(30), received.recv())
                    .await
                    .unwrap()
                    .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while is_import_in_progress() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(finished.load(Ordering::SeqCst));
            assert!(dropped.load(Ordering::SeqCst));
            assert!(weak.upgrade().is_none());
            let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM meetings")
                .fetch_one(app.state::<AppState>().db_manager.pool())
                .await
                .unwrap();
            if mode == "snapshot" {
                assert!(success, "{payload}");
                assert_eq!(count, 1);
                let (text,): (String,) = sqlx::query_as("SELECT transcript FROM transcripts")
                    .fetch_one(app.state::<AppState>().db_manager.pool())
                    .await
                    .unwrap();
                assert_eq!(text, "Синтетический текст, проверка!");
            } else {
                assert!(!success, "{payload}");
                assert!(payload.contains(if mode == "cancel" {
                    "cancelled"
                } else {
                    "synthetic worker inference failure"
                }));
                assert_eq!(count, 0);
                if mode == "cancel" {
                    assert_eq!(
                        std::fs::read_dir(root.path().join("output"))
                            .unwrap()
                            .count(),
                        0
                    );
                }
            }
            assert!(received.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn cancelled_import_creates_no_meeting_or_output() {
        let _flags = ImportTestFlags::acquire().await;
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let source = root.path().join("synthetic.wav");
        std::fs::write(&source, b"not decoded after cancellation").unwrap();
        IMPORT_CANCELLED.store(true, Ordering::SeqCst);
        let result = run_import(
            app.clone(),
            source.to_string_lossy().into(),
            "synthetic".into(),
            Some("ru".into()),
            Some("v3_ctc".into()),
            Some("gigaam".into()),
            Some(GigaamSelection::capture("gigaam", "v3_ctc", Some("ru")).unwrap()),
            Some(root.path().join("output")),
        )
        .await;
        IMPORT_CANCELLED.store(false, Ordering::SeqCst);
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(!root.path().join("output").exists());
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM meetings")
            .fetch_one(app.state::<AppState>().db_manager.pool())
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[tokio::test]
    #[ignore = "requires task-scoped cached Whisper/Parakeet weights and English synthetic WAV"]
    async fn successful_legacy_imports_preserve_results_and_globals() {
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
        let _flags = ImportTestFlags::acquire().await;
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
            let result = run_import(
                app.clone(),
                source.clone(),
                format!("synthetic-{}", provider.unwrap_or("whisper")),
                Some("en".into()),
                Some(std::env::var(variable).unwrap()),
                provider.map(str::to_owned),
                None,
                Some(root.path().join("output")),
            )
            .await
            .unwrap();
            assert!(result.segments_count > 0);
            let state = app.state::<AppState>();
            let rows: Vec<(String, f64, f64)> = sqlx::query_as("SELECT transcript, audio_start_time, audio_end_time FROM transcripts WHERE meeting_id = ? ORDER BY audio_start_time").bind(&result.meeting_id).fetch_all(state.db_manager.pool()).await.unwrap();
            let normalized = rows
                .iter()
                .map(|row| {
                    row.0
                        .to_lowercase()
                        .chars()
                        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                normalized.contains("local transcription engine")
                    && normalized.contains("quick brown"),
                "{normalized}"
            );
            let (folder,): (String,) =
                sqlx::query_as("SELECT folder_path FROM meetings WHERE id = ?")
                    .bind(&result.meeting_id)
                    .fetch_one(state.db_manager.pool())
                    .await
                    .unwrap();
            let json: serde_json::Value = serde_json::from_slice(
                &std::fs::read(Path::new(&folder).join("transcripts.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(rows.len(), result.segments_count);
            assert_eq!(json["segments"].as_array().unwrap().len(), rows.len());
            for (row, segment) in rows.iter().zip(json["segments"].as_array().unwrap()) {
                assert!(!row.0.trim().is_empty());
                assert!(row.1 >= 0. && row.2 > row.1 && row.2 <= result.duration_seconds + 0.1);
                assert_eq!(segment["text"], row.0);
                assert_eq!(segment["audio_start_time"].as_f64(), Some(row.1));
                assert_eq!(segment["audio_end_time"].as_f64(), Some(row.2));
            }
        }
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[tokio::test]
    #[ignore = "requires pinned CPU DLL, four verified packages and synthetic WAV"]
    async fn model_backed_import_all_four_models() {
        let _engines = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _flags = ImportTestFlags::acquire().await;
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
        IMPORT_CANCELLED.store(false, Ordering::SeqCst);
        for id in ["v3_ctc", "v3_rnnt", "v3_e2e_ctc", "v3_e2e_rnnt"] {
            let selection = super::super::common::capture_gigaam_selection(
                &app,
                Some("gigaam"),
                Some(id),
                Some("ru"),
            )
            .await
            .unwrap();
            SettingsRepository::save_transcript_config(
                app.state::<AppState>().db_manager.pool(),
                "whisper",
                "wrong",
            )
            .await
            .unwrap();
            let result = run_import(
                app.clone(),
                source.clone(),
                format!("synthetic-{id}"),
                Some("ru".into()),
                Some(id.into()),
                Some("gigaam".into()),
                selection,
                Some(root.path().join("recordings")),
            )
            .await
            .unwrap();
            assert!(result.segments_count > 0);
            let state = app.state::<AppState>();
            let (folder,): (String,) =
                sqlx::query_as("SELECT folder_path FROM meetings WHERE id = ?")
                    .bind(&result.meeting_id)
                    .fetch_one(state.db_manager.pool())
                    .await
                    .unwrap();
            let rows: Vec<(String, f64, f64)> = sqlx::query_as("SELECT transcript, audio_start_time, audio_end_time FROM transcripts WHERE meeting_id = ? ORDER BY audio_start_time").bind(&result.meeting_id).fetch_all(state.db_manager.pool()).await.unwrap();
            assert_eq!(rows.len(), result.segments_count);
            let text = rows
                .iter()
                .map(|row| row.0.to_lowercase())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(text.contains("сегодня") && text.contains("распознавание"));
            for row in &rows {
                assert!(row.1 >= 0. && row.2 > row.1 && row.2 <= result.duration_seconds + 0.1);
            }
            let json: serde_json::Value = serde_json::from_slice(
                &std::fs::read(Path::new(&folder).join("transcripts.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(json["total_segments"].as_u64(), Some(rows.len() as u64));
            for segment in json["segments"].as_array().unwrap() {
                assert!(segment.get("confidence").is_none());
            }
        }
        // A missing/corrupt package must fail through the real import route,
        // without creating a database success or invoking a legacy engine.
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
        let model_file = package
            .files
            .iter()
            .find(|file| file.path.ends_with(".onnx"))
            .unwrap();
        let model_filename = Path::new(&model_file.path).file_name().unwrap();
        std::fs::write(
            corrupt_dir.join(model_filename),
            b"synthetic corrupt ONNX sentinel",
        )
        .unwrap();
        *app.state::<crate::gigaam_engine::commands::GigaAMState>()
            .0
            .lock()
            .await = Some(broken);
        let selection = GigaamSelection::capture("gigaam", "v3_ctc", Some("ru")).unwrap();
        let error = run_import(
            app.clone(),
            source.clone(),
            "synthetic-broken".into(),
            Some("ru".into()),
            Some("v3_ctc".into()),
            Some("gigaam".into()),
            Some(selection),
            Some(root.path().join("failures")),
        )
        .await
        .unwrap_err();
        assert!(!error.to_string().contains("Whisper"));
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM meetings")
            .fetch_one(app.state::<AppState>().db_manager.pool())
            .await
            .unwrap();
        assert_eq!(count, 4);
        // Both legacy routes retain their existing engine initialization errors.
        for (provider, expected) in [
            (None, "Whisper engine not initialized"),
            (Some("parakeet"), "Parakeet engine not initialized"),
        ] {
            let error = run_import(
                app.clone(),
                source.clone(),
                "synthetic-legacy".into(),
                None,
                Some("synthetic-missing-model".into()),
                provider.map(str::to_owned),
                None,
                Some(root.path().join("legacy")),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        let silence = root.path().join("synthetic-silence.wav");
        let mut wav = Vec::new();
        let data_len = 16000u32 * 2;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0);
        std::fs::write(&silence, wav).unwrap();
        let selection = GigaamSelection::capture("gigaam", "v3_ctc", Some("ru")).unwrap();
        let result = run_import(
            app.clone(),
            silence.to_string_lossy().into(),
            "synthetic-silence".into(),
            Some("ru".into()),
            Some("v3_ctc".into()),
            Some("gigaam".into()),
            Some(selection),
            Some(root.path().join("silence-output")),
        )
        .await
        .unwrap();
        assert_eq!(result.segments_count, 0);
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM transcripts WHERE meeting_id = ?")
                .bind(result.meeting_id)
                .fetch_one(app.state::<AppState>().db_manager.pool())
                .await
                .unwrap();
        assert_eq!(count, 0);
    }
}
