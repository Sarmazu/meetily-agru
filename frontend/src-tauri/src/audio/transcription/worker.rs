// audio/transcription/worker.rs
//
// Parallel transcription worker pool and chunk processing logic.

use super::engine::TranscriptionEngine;
use super::provider::TranscriptionError;
use crate::audio::AudioChunk;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Runtime};

// Sequence counter for transcript updates
static SEQUENCE_COUNTER: AtomicU64 = AtomicU64::new(0);

// Speech detection flag - reset per recording session
static SPEECH_DETECTED_EMITTED: AtomicBool = AtomicBool::new(false);

/// Reset the speech detected flag for a new recording session
pub fn reset_speech_detected_flag() {
    SPEECH_DETECTED_EMITTED.store(false, Ordering::SeqCst);
}

/// Returns true if the transcript text is non-trivial and should be emitted.
/// Filters empty/whitespace-only text; no confidence gating is applied.
fn should_emit_transcript(text: &str) -> bool {
    !text.trim().is_empty()
}

#[derive(Default)]
struct WorkerLogStats {
    queued: u64,
    completed: u64,
    emitted: u64,
    empty: u64,
    too_short: u64,
    failed: u64,
    model_not_loaded_failures: u64,
    engine_failures: u64,
    unsupported_language_failures: u64,
    speech_detected_emit_failures: u64,
    transcript_update_emit_failures: u64,
    max_queue_depth: u64,
    total_processing_duration: Duration,
    confidence_total: f64,
    confidence_count: u64,
}

enum WorkerFailureCategory {
    ModelNotLoaded,
    EngineFailed,
    UnsupportedLanguage,
    SpeechDetectedEmit,
    TranscriptUpdateEmit,
}

impl WorkerLogStats {
    fn record_failure(&mut self, category: WorkerFailureCategory) {
        self.failed += 1;
        match category {
            WorkerFailureCategory::ModelNotLoaded => self.model_not_loaded_failures += 1,
            WorkerFailureCategory::EngineFailed => self.engine_failures += 1,
            WorkerFailureCategory::UnsupportedLanguage => self.unsupported_language_failures += 1,
            WorkerFailureCategory::SpeechDetectedEmit => self.speech_detected_emit_failures += 1,
            WorkerFailureCategory::TranscriptUpdateEmit => {
                self.transcript_update_emit_failures += 1
            }
        }
    }

    fn snapshot_and_reset(&mut self) -> Self {
        std::mem::take(self)
    }
}

fn emit_worker_log_snapshot(stats: WorkerLogStats, final_summary: bool) {
    let confidence_average = if stats.confidence_count == 0 {
        0.0
    } else {
        stats.confidence_total / stats.confidence_count as f64
    };

    if final_summary {
        info!(
            "transcription worker final summary queued={} completed={} emitted={} empty={} too_short={} failed={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} max_queue_depth={} processing_ms={} confidence_average={:.2} confidence_count={}",
            stats.queued,
            stats.completed,
            stats.emitted,
            stats.empty,
            stats.too_short,
            stats.failed,
            stats.model_not_loaded_failures,
            stats.engine_failures,
            stats.unsupported_language_failures,
            stats.speech_detected_emit_failures,
            stats.transcript_update_emit_failures,
            stats.max_queue_depth,
            stats.total_processing_duration.as_millis(),
            confidence_average,
            stats.confidence_count
        );
        if stats.failed > 0 {
            warn!(
                "transcription worker final failures={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} queued={} completed={}",
                stats.failed,
                stats.model_not_loaded_failures,
                stats.engine_failures,
                stats.unsupported_language_failures,
                stats.speech_detected_emit_failures,
                stats.transcript_update_emit_failures,
                stats.queued,
                stats.completed
            );
        }
    } else if stats.failed > 0 {
        warn!(
            "transcription worker summary queued={} completed={} emitted={} empty={} too_short={} failed={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} max_queue_depth={} processing_ms={} confidence_average={:.2} confidence_count={}",
            stats.queued,
            stats.completed,
            stats.emitted,
            stats.empty,
            stats.too_short,
            stats.failed,
            stats.model_not_loaded_failures,
            stats.engine_failures,
            stats.unsupported_language_failures,
            stats.speech_detected_emit_failures,
            stats.transcript_update_emit_failures,
            stats.max_queue_depth,
            stats.total_processing_duration.as_millis(),
            confidence_average,
            stats.confidence_count
        );
    } else {
        debug!(
            "transcription worker summary queued={} completed={} emitted={} empty={} too_short={} failed={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} max_queue_depth={} processing_ms={} confidence_average={:.2} confidence_count={}",
            stats.queued,
            stats.completed,
            stats.emitted,
            stats.empty,
            stats.too_short,
            stats.failed,
            stats.model_not_loaded_failures,
            stats.engine_failures,
            stats.unsupported_language_failures,
            stats.speech_detected_emit_failures,
            stats.transcript_update_emit_failures,
            stats.max_queue_depth,
            stats.total_processing_duration.as_millis(),
            confidence_average,
            stats.confidence_count
        );
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TranscriptUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    pub text: String,
    pub timestamp: String, // Wall-clock time for reference (e.g., "14:30:05")
    pub source: String,
    pub sequence_id: u64,
    pub chunk_start_time: f64, // Legacy field, kept for compatibility
    pub is_partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    // NEW: Recording-relative timestamps for playback sync
    pub audio_start_time: f64, // Seconds from recording start (e.g., 125.3)
    pub audio_end_time: f64,   // Seconds from recording start (e.g., 128.6)
    pub duration: f64,         // Segment duration in seconds (e.g., 3.3)
}

// NOTE: get_transcript_history and get_recording_meeting_name functions
// have been moved to recording_commands.rs where they have access to RECORDING_MANAGER

/// Optimized parallel transcription task ensuring ZERO chunk loss
pub fn start_transcription_task<R: Runtime>(
    app: AppHandle<R>,
    transcription_receiver: tokio::sync::mpsc::UnboundedReceiver<AudioChunk>,
    transcription_engine: TranscriptionEngine,
    language: Option<String>,
    sink: crate::audio::recording_saver::RecordingSaver,
) -> tokio::task::JoinHandle<Result<(), String>> {
    tokio::spawn(async move {
        info!("Starting transcription worker task");

        const NUM_WORKERS: usize = 1;
        let (work_sender, work_receiver) = tokio::sync::mpsc::unbounded_channel::<AudioChunk>();
        let work_receiver = Arc::new(tokio::sync::Mutex::new(work_receiver));
        let chunks_queued = Arc::new(AtomicU64::new(0));
        let chunks_completed = Arc::new(AtomicU64::new(0));
        let mut worker_handles = Vec::new();

        for worker_id in 0..NUM_WORKERS {
            let engine_clone = match &transcription_engine {
                TranscriptionEngine::Whisper(e) => TranscriptionEngine::Whisper(e.clone()),
                TranscriptionEngine::Parakeet(e) => TranscriptionEngine::Parakeet(e.clone()),
                TranscriptionEngine::Provider(p) => TranscriptionEngine::Provider(p.clone()),
            };
            let app_clone = app.clone();
            let work_receiver_clone = work_receiver.clone();
            let chunks_completed_clone = chunks_completed.clone();
            let chunks_queued_clone = chunks_queued.clone();

            let language = language.clone();
            let sink = sink.clone();
            worker_handles.push(tokio::spawn(async move {
                let mut failure = None;
                let mut stats = WorkerLogStats::default();
                let mut last_summary = Instant::now();

                while let Some(chunk) = {
                    let mut receiver = work_receiver_clone.lock().await;
                    receiver.recv().await
                } {
                    stats.queued += 1;
                    let queued = chunks_queued_clone.load(Ordering::SeqCst);
                    let completed_before = chunks_completed_clone.load(Ordering::SeqCst);
                    stats.max_queue_depth = stats
                        .max_queue_depth
                        .max(queued.saturating_sub(completed_before));

                    let farewell_segment = chunk.live_transcript.clone();
                    let farewell_id = chunk.chunk_id;
                    let chunk_timestamp = chunk.timestamp;
                    let chunk_duration = chunk.data.len() as f64 / chunk.sample_rate as f64;
                    let processing_started = Instant::now();

                    if !engine_clone.is_model_loaded().await {
                        stats.record_failure(WorkerFailureCategory::ModelNotLoaded);
                        failure.get_or_insert_with(|| "Model unloaded before chunk processing".to_string());
                    } else {
                        match transcribe_chunk_with_provider(&engine_clone, chunk, &app_clone, language.clone()).await {
                            Ok((transcript, confidence_opt, is_partial)) => {
                                // Whisper fully decodes a closed VAD segment even when the UI marks it partial.
                                let decoded_segment = !is_partial
                                    || matches!(&engine_clone, TranscriptionEngine::Whisper(_));
                                if decoded_segment {
                                    if let Some(segment) = farewell_segment.as_ref() {
                                        crate::audio::recording_commands::farewell_observe(segment, farewell_id, &transcript);
                                    }
                                }
                                if let Some(confidence) = confidence_opt {
                                    stats.confidence_total += confidence as f64;
                                    stats.confidence_count += 1;
                                }

                                if should_emit_transcript(&transcript) {
                                    if SPEECH_DETECTED_EMITTED
                                        .compare_exchange(
                                            false,
                                            true,
                                            Ordering::SeqCst,
                                            Ordering::SeqCst,
                                        )
                                        .is_ok()
                                        && app_clone
                                            .emit(
                                                "speech-detected",
                                                serde_json::json!({
                                                    "message": "Speech activity detected"
                                                }),
                                            )
                                            .is_err()
                                    {
                                        stats.record_failure(WorkerFailureCategory::SpeechDetectedEmit);
                                    }

                                    let sequence_id =
                                        SEQUENCE_COUNTER.fetch_add(1, Ordering::SeqCst);
                                    let update = TranscriptUpdate {
                                        session_key: sink.session_key(),
                                        text: transcript,
                                        timestamp: format_current_timestamp(),
                                        source: "Audio".to_string(),
                                        sequence_id,
                                        chunk_start_time: chunk_timestamp,
                                        is_partial,
                                        confidence: if matches!(&engine_clone, TranscriptionEngine::Provider(_)) {
                                            confidence_opt
                                        } else {
                                            Some(confidence_opt.unwrap_or(0.85))
                                        },
                                        audio_start_time: chunk_timestamp,
                                        audio_end_time: chunk_timestamp + chunk_duration,
                                        duration: chunk_duration,
                                    };

                                    sink.add_transcript_segment(
                                        crate::audio::recording_saver::TranscriptSegment {
                                            id: format!("seg_{}", update.sequence_id),
                                            text: update.text.clone(),
                                            audio_start_time: update.audio_start_time,
                                            audio_end_time: update.audio_end_time,
                                            duration: update.duration,
                                            display_time: update.timestamp.clone(),
                                            confidence: update.confidence,
                                            sequence_id: update.sequence_id,
                                        },
                                    );
                                    if app_clone.emit("transcript-update", &update).is_ok() {
                                        stats.emitted += 1;
                                    } else {
                                        stats.record_failure(WorkerFailureCategory::TranscriptUpdateEmit);
                                    }
                                } else {
                                    stats.empty += 1;
                                }
                            }
                            Err(TranscriptionError::AudioTooShort { .. }) => {
                                stats.too_short += 1;
                            }
                            Err(TranscriptionError::ModelNotLoaded) => {
                                stats.record_failure(WorkerFailureCategory::ModelNotLoaded);
                                failure.get_or_insert_with(|| TranscriptionError::ModelNotLoaded.to_string());
                            }
                            Err(error @ TranscriptionError::EngineFailed(_)) => {
                                stats.record_failure(WorkerFailureCategory::EngineFailed);
                                failure.get_or_insert_with(|| error.to_string());
                                let _ =
                                    app_clone.emit("transcription-warning", error.to_string());
                            }
                            Err(error @ TranscriptionError::UnsupportedLanguage(_)) => {
                                stats.record_failure(WorkerFailureCategory::UnsupportedLanguage);
                                failure.get_or_insert_with(|| error.to_string());
                                let _ =
                                    app_clone.emit("transcription-warning", error.to_string());
                            }
                        }
                    }

                    stats.total_processing_duration += processing_started.elapsed();
                    stats.completed += 1;
                    let completed = chunks_completed_clone.fetch_add(1, Ordering::SeqCst) + 1;
                    let progress_percentage = if queued > 0 {
                        (completed as f64 / queued as f64 * 100.0) as u32
                    } else {
                        100
                    };
                    let _ = app_clone.emit("transcription-progress", serde_json::json!({
                        "worker_id": worker_id,
                        "chunks_completed": completed,
                        "chunks_queued": queued,
                        "progress_percentage": progress_percentage,
                        "message": format!("Worker {} processing... ({}/{})", worker_id, completed, queued)
                    }));

                    if last_summary.elapsed() >= Duration::from_secs(60) {
                        emit_worker_log_snapshot(stats.snapshot_and_reset(), false);
                        last_summary = Instant::now();
                    }
                }

                emit_worker_log_snapshot(stats.snapshot_and_reset(), true);
                failure.map_or(Ok(()), Err)
            }));
        }

        let mut failure = None;
        let mut receiver = transcription_receiver;
        while let Some(chunk) = receiver.recv().await {
            chunks_queued.fetch_add(1, Ordering::SeqCst);
            if work_sender.send(chunk).is_err() {
                failure.get_or_insert_with(|| {
                    "Failed to send transcription chunk to worker".to_string()
                });
                break;
            }
        }
        drop(work_sender);

        let total_chunks_queued = chunks_queued.load(Ordering::SeqCst);
        let _ = app.emit("transcription-queue-complete", serde_json::json!({
            "total_chunks": total_chunks_queued,
            "message": format!("{} chunks queued for processing - waiting for completion", total_chunks_queued)
        }));

        for handle in worker_handles {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    failure.get_or_insert(error);
                }
                Err(error) => {
                    failure.get_or_insert_with(|| {
                        format!("Transcription worker join failed: {}", error)
                    });
                }
            }
        }

        let final_queued = chunks_queued.load(Ordering::SeqCst);
        let final_completed = chunks_completed.load(Ordering::SeqCst);
        if final_queued != final_completed {
            failure.get_or_insert_with(|| "Transcription chunk count mismatch".to_string());
            error!(
                "Transcription chunk loss detected queued={} completed={}",
                final_queued, final_completed
            );
            let _ = app.emit(
                "transcript-chunk-loss-detected",
                serde_json::json!({
                    "chunks_queued": final_queued,
                    "chunks_completed": final_completed,
                    "chunks_lost": final_queued - final_completed,
                    "message": "Some transcript chunks may have been lost during shutdown"
                }),
            );
        }

        info!(
            "Transcription worker task completed queued={} completed={}",
            final_queued, final_completed
        );
        failure.map_or(Ok(()), Err)
    })
}

/// Transcribe audio chunk using the appropriate provider (Whisper, Parakeet, or trait-based)
/// Returns: (text, confidence Option, is_partial)
async fn transcribe_chunk_with_provider<R: Runtime>(
    engine: &TranscriptionEngine,
    chunk: AudioChunk,
    app: &AppHandle<R>,
    language: Option<String>,
) -> std::result::Result<(String, Option<f32>, bool), TranscriptionError> {
    let speech_samples = if chunk.sample_rate != 16000 {
        crate::audio::audio_processing::resample_audio(&chunk.data, chunk.sample_rate, 16000)
    } else {
        chunk.data
    };

    if speech_samples.is_empty() {
        return Err(TranscriptionError::AudioTooShort {
            samples: 0,
            minimum: 1600,
        });
    }

    match engine {
        TranscriptionEngine::Whisper(whisper_engine) => {
            match whisper_engine
                .transcribe_audio_with_confidence(speech_samples, language)
                .await
            {
                Ok((text, confidence, is_partial)) => {
                    Ok((text.trim().to_string(), Some(confidence), is_partial))
                }
                Err(error) => {
                    let transcription_error = TranscriptionError::EngineFailed(error.to_string());
                    let _ = app.emit(
                        "transcription-error",
                        &serde_json::json!({
                            "error": transcription_error.to_string(),
                            "userMessage": format!("Transcription failed: {}", transcription_error),
                            "actionable": false,
                            "phase": "active"
                        }),
                    );
                    Err(transcription_error)
                }
            }
        }
        TranscriptionEngine::Parakeet(parakeet_engine) => {
            match parakeet_engine.transcribe_audio(speech_samples).await {
                Ok(text) => Ok((text.trim().to_string(), None, false)),
                Err(error) => {
                    let transcription_error = TranscriptionError::EngineFailed(error.to_string());
                    let _ = app.emit(
                        "transcription-error",
                        &serde_json::json!({
                            "error": transcription_error.to_string(),
                            "userMessage": format!("Transcription failed: {}", transcription_error),
                            "actionable": false,
                            "phase": "active"
                        }),
                    );
                    Err(transcription_error)
                }
            }
        }
        TranscriptionEngine::Provider(provider) => {
            match provider.transcribe(speech_samples, language).await {
                Ok(result) => Ok((
                    result.text.trim().to_string(),
                    result.confidence,
                    result.is_partial,
                )),
                Err(error) => {
                    let _ = app.emit(
                        "transcription-error",
                        &serde_json::json!({
                            "error": error.to_string(),
                            "provider": "gigaam",
                            "userMessage": format!("Transcription failed: {}", error),
                            "actionable": false,
                            "phase": "active"
                        }),
                    );
                    Err(error)
                }
            }
        }
    }
}

/// Format current timestamp (wall-clock time)
fn format_current_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();

    let hours = (now.as_secs() / 3600) % 24;
    let minutes = (now.as_secs() / 60) % 60;
    let seconds = now.as_secs() % 60;

    format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
}

/// Format recording-relative time as [MM:SS]
#[allow(dead_code)]
fn format_recording_time(seconds: f64) -> String {
    let total_seconds = seconds.floor() as u64;
    let minutes = total_seconds / 60;
    let secs = total_seconds % 60;

    format!("[{:02}:{:02}]", minutes, secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logging_worker_diagnostics_are_bounded() {
        let mut stats = WorkerLogStats::default();
        for category in [
            WorkerFailureCategory::ModelNotLoaded,
            WorkerFailureCategory::EngineFailed,
            WorkerFailureCategory::UnsupportedLanguage,
            WorkerFailureCategory::SpeechDetectedEmit,
            WorkerFailureCategory::TranscriptUpdateEmit,
        ] {
            stats.record_failure(category);
        }
        let snapshot = stats.snapshot_and_reset();
        assert_eq!(snapshot.failed, 5);
        assert_eq!(snapshot.model_not_loaded_failures, 1);
        assert_eq!(snapshot.engine_failures, 1);
        assert_eq!(snapshot.unsupported_language_failures, 1);
        assert_eq!(snapshot.speech_detected_emit_failures, 1);
        assert_eq!(snapshot.transcript_update_emit_failures, 1);
        assert_eq!(stats.failed, 0);
        assert_eq!(stats.model_not_loaded_failures, 0);
        assert_eq!(stats.engine_failures, 0);
        assert_eq!(stats.unsupported_language_failures, 0);
        assert_eq!(stats.speech_detected_emit_failures, 0);
        assert_eq!(stats.transcript_update_emit_failures, 0);
    }

    #[test]
    fn keeps_short_acknowledgements() {
        assert!(should_emit_transcript("Yes"));
        assert!(should_emit_transcript("ok"));
    }

    #[test]
    fn drops_empty_and_whitespace_only() {
        assert!(!should_emit_transcript(""));
        assert!(!should_emit_transcript("   "));
    }
}

#[cfg(test)]
mod live_worker_tests {
    use super::super::provider::{TranscriptResult, TranscriptionProvider};
    use super::*;
    use crate::audio::recording_saver::RecordingSaver;
    use std::sync::Mutex;

    struct ControlledProvider {
        calls: Mutex<Vec<Option<String>>>,
        mode: u8,
        gate: tokio::sync::Notify,
        entered: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl TranscriptionProvider for ControlledProvider {
        async fn transcribe(
            &self,
            _: Vec<f32>,
            language: Option<String>,
        ) -> Result<TranscriptResult, TranscriptionError> {
            let index = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(language);
                calls.len()
            };
            if index == 1 && matches!(self.mode, 5 | 7) {
                self.entered.notify_one();
                self.gate.notified().await;
            }
            if index == 2 {
                match self.mode {
                    1 => {
                        return Err(TranscriptionError::EngineFailed(
                            "controlled failure".into(),
                        ))
                    }
                    2 => self.gate.notified().await,
                    3 => panic!("controlled worker panic"),
                    _ => {}
                }
            }
            Ok(TranscriptResult {
                text: if matches!(self.mode, 6 | 7 | 8) || (self.mode == 5 && index == 1) {
                    "До встречи!".into()
                } else if self.mode == 4 {
                    String::new()
                } else {
                    format!("synthetic segment {}", index)
                },
                confidence: None,
                is_partial: self.mode == 6,
            })
        }
        async fn is_model_loaded(&self) -> bool {
            true
        }
        async fn get_current_model(&self) -> Option<String> {
            Some("captured-model".into())
        }
        fn provider_name(&self) -> &'static str {
            "gigaam"
        }
    }
    fn app() -> AppHandle<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone()
    }
    fn chunk(id: u64) -> AudioChunk {
        AudioChunk {
            data: vec![0.1; 16000],
            sample_rate: 16000,
            timestamp: id as f64 * 2.0,
            chunk_id: id,
            source_span: None,
            live_transcript: None,
            device_type: crate::audio::recording_state::DeviceType::Microphone,
        }
    }
    fn provider(mode: u8) -> Arc<ControlledProvider> {
        Arc::new(ControlledProvider {
            mode,
            calls: Mutex::new(Vec::new()),
            gate: tokio::sync::Notify::new(),
            entered: tokio::sync::Notify::new(),
        })
    }
    fn saved(folder: &std::path::Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(folder.join("transcripts.json")).unwrap()).unwrap()
    }
    async fn run(
        mode: u8,
    ) -> (
        Result<(), String>,
        tempfile::TempDir,
        Arc<ControlledProvider>,
    ) {
        let folder = tempfile::tempdir().unwrap();
        let sink = RecordingSaver::test_folder(folder.path().into());
        let provider = provider(mode);
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let task = start_transcription_task(
            app(),
            receiver,
            TranscriptionEngine::Provider(provider.clone()),
            Some("ru".into()),
            sink,
        );
        sender.send(chunk(1)).unwrap();
        sender.send(chunk(2)).unwrap();
        drop(sender);
        (
            tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap(),
            folder,
            provider,
        )
    }
    fn package_worker(
        provider: Arc<ControlledProvider>,
        chunk: AudioChunk,
    ) -> (
        tokio::task::JoinHandle<Result<(), String>>,
        tempfile::TempDir,
    ) {
        let folder = tempfile::tempdir().unwrap();
        let sink = RecordingSaver::test_folder(folder.path().into());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let task = start_transcription_task(
            app(),
            receiver,
            TranscriptionEngine::Provider(provider),
            Some("ru".into()),
            sink,
        );
        sender.send(chunk).unwrap();
        drop(sender);
        (task, folder)
    }
    async fn package_join(task: tokio::task::JoinHandle<Result<(), String>>) {
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    async fn package_live_chunk(
        id: u64,
        fixture: &crate::audio::recording_commands::PackageSessionFixture,
    ) -> AudioChunk {
        // Ensure strict post-start floor eligibility; no capture or model involved.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let end = crate::audio::recording_session::monotonic_ms();
        let mut c = chunk(id);
        c.live_transcript = Some(crate::audio::farewell::LiveSegment {
            authority: fixture.authority(),
            start_sample: 0,
            end_sample: 1,
            sample_rate_hz: 16000,
            audio_end_time_ms: Some(end),
        });
        c
    }
    #[tokio::test]
    async fn autorec_package_regression_live_worker_final_and_partial_session_forwarding() {
        let _serial = crate::audio::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let fixture = crate::audio::recording_commands::PackageSessionFixture::new();
        let c = package_live_chunk(1, &fixture).await;
        let before = fixture.snapshot().sequence;
        let (task, _folder) = package_worker(provider(6), c);
        package_join(task).await;
        assert_eq!(fixture.snapshot().sequence, before);
        assert_eq!(fixture.snapshot().farewell, None);
        let c = package_live_chunk(2, &fixture).await;
        let end = c
            .live_transcript
            .as_ref()
            .unwrap()
            .audio_end_time_ms
            .unwrap();
        let (task, _folder) = package_worker(provider(8), c);
        package_join(task).await;
        let snapshot = fixture.snapshot();
        assert_eq!(snapshot.farewell, Some(true));
        let observation = snapshot.observation.unwrap();
        assert_eq!(observation["kind"], "farewell");
        assert_eq!(observation["payload"]["detected"], true);
        assert_eq!(observation["event_time_ms"], end.to_string());
    }
    #[tokio::test]
    async fn autorec_package_regression_live_workers_out_of_order_unique_results() {
        let _serial = crate::audio::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let fixture = crate::audio::recording_commands::PackageSessionFixture::new();
        let p = provider(5);
        let first = package_live_chunk(1, &fixture).await;
        let (slow, _one) = package_worker(p.clone(), first);
        tokio::time::timeout(std::time::Duration::from_secs(5), p.entered.notified())
            .await
            .unwrap();
        // Separate actual worker tasks force result2 before result1 without changing serial production policy.
        let second = package_live_chunk(2, &fixture).await;
        let (fast, _two) = package_worker(p.clone(), second);
        package_join(fast).await;
        assert_eq!(fixture.snapshot().farewell, None);
        assert_eq!(
            fixture.snapshot().observation.unwrap()["payload"]["segment_id"],
            "2"
        );
        p.gate.notify_one();
        package_join(slow).await;
        assert_eq!(fixture.snapshot().farewell, Some(true));
        assert_eq!(
            fixture.snapshot().observation.unwrap()["payload"]["segment_id"],
            "1"
        );
    }
    #[tokio::test]
    async fn autorec_package_regression_live_worker_continue_floor_blocks_queued_result() {
        let _serial = crate::audio::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let fixture = crate::audio::recording_commands::PackageSessionFixture::new();
        let p = provider(7);
        let c = package_live_chunk(1, &fixture).await;
        let (task, _folder) = package_worker(p.clone(), c);
        tokio::time::timeout(std::time::Duration::from_secs(5), p.entered.notified())
            .await
            .unwrap();
        fixture.continue_floor();
        p.gate.notify_one();
        package_join(task).await;
        let snapshot = fixture.snapshot();
        assert_eq!(snapshot.farewell, None);
        let observation = snapshot.observation.unwrap();
        assert_eq!(observation["payload"]["mapping"], "unknown");
        assert!(observation["payload"]["detected"].is_null());
        assert!(observation["payload"]["audio_end_time_ms"].is_null());
    }
    #[tokio::test]
    async fn queued_and_final_chunks_persist_before_success_with_captured_language() {
        let (result, folder, provider) = run(0).await;
        result.unwrap();
        let json = saved(folder.path());
        assert_eq!(json["segments"].as_array().unwrap().len(), 2);
        assert_eq!(json["segments"][1]["audio_start_time"], 4.0);
        assert_eq!(json["segments"][1]["audio_end_time"], 5.0);
        assert!(json["segments"][1].get("confidence").is_none());
        assert_eq!(
            *provider.calls.lock().unwrap(),
            vec![Some("ru".into()), Some("ru".into())]
        );
    }
    #[tokio::test]
    async fn inference_failure_preserves_successful_segment_and_returns_error() {
        let (result, folder, _) = run(1).await;
        assert!(result.unwrap_err().contains("controlled failure"));
        assert_eq!(
            saved(folder.path())["segments"].as_array().unwrap().len(),
            1
        );
    }
    #[tokio::test]
    async fn worker_join_failure_is_not_success_and_preserves_prior_segment() {
        let (result, folder, _) = run(3).await;
        assert!(result.unwrap_err().contains("join failed"));
        assert_eq!(
            saved(folder.path())["segments"].as_array().unwrap().len(),
            1
        );
    }
    #[tokio::test]
    async fn empty_success_is_filtered_without_fabricated_segment() {
        let (result, folder, _) = run(4).await;
        result.unwrap();
        assert!(!folder.path().join("transcripts.json").exists());
    }
    #[tokio::test]
    async fn pending_worker_retains_provider_and_sink_after_shortened_timeout() {
        let folder = tempfile::tempdir().unwrap();
        let sink = RecordingSaver::test_folder(folder.path().into());
        let provider = provider(2);
        let weak = Arc::downgrade(&provider);
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut task = start_transcription_task(
            app(),
            receiver,
            TranscriptionEngine::Provider(provider.clone()),
            Some("auto".into()),
            sink,
        );
        sender.send(chunk(1)).unwrap();
        sender.send(chunk(2)).unwrap();
        drop(sender);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut task)
                .await
                .is_err()
        );
        drop(provider);
        assert!(weak.upgrade().is_some());
        assert_eq!(
            saved(folder.path())["segments"].as_array().unwrap().len(),
            1
        );
        weak.upgrade().unwrap().gate.notify_one();
        task.await.unwrap().unwrap();
        assert_eq!(
            saved(folder.path())["segments"].as_array().unwrap().len(),
            2
        );
        assert!(weak.upgrade().is_none());
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[tokio::test]
    #[ignore = "requires pinned runtime and synthetic GIGAAM_TEST_WAV for real VAD flush"]
    async fn real_pipeline_flush_reaches_worker_and_existing_saver() {
        ort::init_from(std::env::var("GIGAAM_TEST_ORT_DLL").unwrap())
            .commit()
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let sink = RecordingSaver::test_folder(directory.path().into());
        let (input, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (sender, output) = tokio::sync::mpsc::unbounded_channel();
        let pipeline = crate::audio::pipeline::AudioPipeline::new(
            receiver,
            sender,
            crate::audio::recording_state::RecordingState::new(),
            30000,
            16000,
            "synthetic".into(),
            crate::audio::device_detection::InputDeviceKind::Wired,
            "synthetic".into(),
            crate::audio::device_detection::InputDeviceKind::Wired,
        )
        .unwrap();
        let worker = start_transcription_task(
            app(),
            output,
            TranscriptionEngine::Provider(provider(0)),
            Some("ru".into()),
            sink,
        );
        let pipeline_task = tokio::spawn(pipeline.run());
        let decoded = crate::audio::decoder::decode_audio_file(std::path::Path::new(
            &std::env::var("GIGAAM_TEST_WAV").unwrap(),
        ))
        .unwrap();
        for (index, samples) in decoded.to_whisper_format().chunks(9600).enumerate() {
            input
                .send(crate::audio::recording_state::PipelineInput::Audio(
                    AudioChunk {
                        data: samples.to_vec(),
                        sample_rate: 16000,
                        timestamp: index as f64 * 0.6,
                        chunk_id: index as u64,
                        source_span: None,
                        live_transcript: None,
                        device_type: crate::audio::recording_state::DeviceType::Microphone,
                    },
                ))
                .unwrap();
        }
        input
            .send(crate::audio::recording_state::PipelineInput::Audio(
                AudioChunk {
                    data: Vec::new(),
                    chunk_id: u64::MAX,
                    source_span: None,
                    live_transcript: None,
                    ..chunk(0)
                },
            ))
            .unwrap();
        drop(input);
        pipeline_task.await.unwrap().unwrap();
        worker.await.unwrap().unwrap();
        assert!(!saved(directory.path())["segments"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn confidence_roundtrip_preserves_absent_and_legacy_numeric_values() {
        let mut value = serde_json::json!({ "text":"synthetic", "timestamp":"00:00:00", "source":"Audio", "sequence_id":1,
            "chunk_start_time":0.0,"is_partial":false,"audio_start_time":0.0,"audio_end_time":1.0,"duration":1.0 });
        let update: TranscriptUpdate = serde_json::from_value(value.clone()).unwrap();
        assert!(update.confidence.is_none());
        assert!(serde_json::to_value(update)
            .unwrap()
            .get("confidence")
            .is_none());
        value["confidence"] = serde_json::json!(0.85);
        let update: TranscriptUpdate = serde_json::from_value(value).unwrap();
        assert_eq!(update.confidence, Some(0.85));
        assert_eq!(
            serde_json::to_value(update).unwrap()["confidence"],
            serde_json::json!(0.85f32)
        );
    }
}

#[cfg(all(test, target_os = "windows", target_arch = "x86_64"))]
mod live_model_tests {
    use super::*;
    use crate::audio::recording_saver::RecordingSaver;
    fn app() -> AppHandle<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone()
    }
    fn init_runtime() {
        ort::init_from(std::env::var("GIGAAM_TEST_ORT_DLL").unwrap())
            .with_execution_providers([ort::execution_providers::CPUExecutionProvider::default()
                .build()
                .error_on_failure()])
            .commit()
            .unwrap();
    }
    async fn verify(
        engine: TranscriptionEngine,
        fixture: &str,
        language: &str,
        missing_confidence: bool,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let mut sink = RecordingSaver::test_folder(directory.path().into());
        let decoded =
            crate::audio::decoder::decode_audio_file(std::path::Path::new(fixture)).unwrap();
        let samples = decoded.to_whisper_format();
        let duration = samples.len() as f64 / 16000.0;
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let task =
            start_transcription_task(app(), receiver, engine, Some(language.into()), sink.clone());
        sender
            .send(AudioChunk {
                data: samples,
                sample_rate: 16000,
                timestamp: 7.0,
                chunk_id: 0,
                source_span: None,
                live_transcript: None,
                device_type: crate::audio::recording_state::DeviceType::Microphone,
            })
            .unwrap();
        drop(sender);
        task.await.unwrap().unwrap();
        sink.stop_and_save(&app(), Some(duration)).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(
            &std::fs::read(directory.path().join("transcripts.json")).unwrap(),
        )
        .unwrap();
        let text = json["segments"][0]["text"].as_str().unwrap().to_lowercase();
        if missing_confidence {
            assert!(
                text.contains("сегодня") && text.contains("распознавание"),
                "synthetic fixture semantics: {text}"
            );
        } else {
            let normalized = text
                .chars()
                .map(|c| if c.is_alphanumeric() { c } else { ' ' })
                .collect::<String>();
            let normalized = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                normalized.contains("local transcription engine")
                    && normalized.contains("quick brown"),
                "synthetic fixture semantics: {normalized}"
            );
        }
        assert_eq!(json["segments"].as_array().unwrap().len(), 1);
        assert!(!json["segments"][0]["text"]
            .as_str()
            .unwrap()
            .trim()
            .is_empty());
        assert_eq!(json["segments"][0]["audio_start_time"], 7.0);
        assert!(
            (json["segments"][0]["audio_end_time"].as_f64().unwrap() - 7.0 - duration).abs()
                < 0.001
        );
        assert_eq!(
            json["segments"][0].get("confidence").is_none(),
            missing_confidence
        );
    }
    #[tokio::test]
    #[ignore = "requires pinned GIGAAM_TEST_ORT_DLL, GIGAAM_TEST_PROVIDER_ROOT and synthetic GIGAAM_TEST_WAV"]
    async fn model_backed_live_worker_save_all_four_models() {
        init_runtime();
        let manager = Arc::new(crate::gigaam_engine::downloads::DownloadManager::new(
            std::env::var("GIGAAM_TEST_PROVIDER_ROOT").unwrap().into(),
            crate::gigaam_engine::catalog::catalog().unwrap(),
        ));
        for model in ["v3_ctc", "v3_rnnt", "v3_e2e_ctc", "v3_e2e_rnnt"] {
            let selection = crate::gigaam_engine::provider::GigaamSelection::capture(
                "gigaam",
                model,
                Some("ru"),
            )
            .unwrap();
            let provider =
                crate::gigaam_engine::provider::GigaamProvider::open(manager.clone(), selection)
                    .await
                    .unwrap();
            verify(
                TranscriptionEngine::Provider(provider),
                &std::env::var("GIGAAM_TEST_WAV").unwrap(),
                "ru",
                true,
            )
            .await;
        }
    }
    #[tokio::test]
    #[ignore = "requires existing GIGAAM_TEST_* legacy weights and synthetic fixture"]
    async fn legacy_live_worker_save_whisper_parakeet() {
        init_runtime();
        let whisper = Arc::new(
            crate::whisper_engine::WhisperEngine::new_with_models_dir(Some(
                std::env::var("GIGAAM_TEST_WHISPER_MODELS_DIR")
                    .unwrap()
                    .into(),
            ))
            .unwrap(),
        );
        whisper.discover_models().await.unwrap();
        whisper
            .load_model(&std::env::var("GIGAAM_TEST_WHISPER_MODEL").unwrap())
            .await
            .unwrap();
        verify(
            TranscriptionEngine::Whisper(whisper),
            &std::env::var("GIGAAM_TEST_LEGACY_WAV").unwrap(),
            "en",
            false,
        )
        .await;
        let parakeet = Arc::new(
            crate::parakeet_engine::ParakeetEngine::new_with_models_dir(Some(
                std::env::var("GIGAAM_TEST_PARAKEET_MODELS_DIR")
                    .unwrap()
                    .into(),
            ))
            .unwrap(),
        );
        parakeet.discover_models().await.unwrap();
        parakeet
            .load_model(&std::env::var("GIGAAM_TEST_PARAKEET_MODEL").unwrap())
            .await
            .unwrap();
        verify(
            TranscriptionEngine::Parakeet(parakeet),
            &std::env::var("GIGAAM_TEST_LEGACY_WAV").unwrap(),
            "en",
            false,
        )
        .await;
    }
}
