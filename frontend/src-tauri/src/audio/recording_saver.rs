use anyhow::Result;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::mpsc;
use tokio::sync::Mutex as AsyncMutex;

use super::audio_processing::create_meeting_folder;
use super::incremental_saver::IncrementalAudioSaver;
use super::recording_state::AudioChunk;

/// Structured transcript segment for JSON export
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub id: String,
    pub text: String,
    pub audio_start_time: f64, // Seconds from recording start
    pub audio_end_time: f64,   // Seconds from recording start
    pub duration: f64,         // Segment duration in seconds
    pub display_time: String,  // Formatted time for display like "[02:15]"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    pub sequence_id: u64,
}

/// Meeting metadata structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingMetadata {
    pub version: String,
    pub meeting_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    pub meeting_name: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    pub duration_seconds: Option<f64>,
    pub devices: DeviceInfo,
    pub audio_file: String,
    pub transcript_file: String,
    pub sample_rate: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_language: Option<String>,
    pub status: String, // "recording", "completed", "error"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub microphone: Option<String>,
    pub system_audio: Option<String>,
}

/// New recording saver using incremental saving strategy
#[derive(Clone)]
pub struct RecordingSaver {
    incremental_saver: Option<Arc<AsyncMutex<IncrementalAudioSaver>>>,
    meeting_folder: Option<PathBuf>,
    meeting_name: Option<String>,
    metadata: Option<MeetingMetadata>,
    session_key: Option<String>,
    transcript_segments: Arc<Mutex<Vec<TranscriptSegment>>>,
    is_saving: Arc<Mutex<bool>>,
    transcription_failed: Arc<Mutex<Option<String>>>,
    finalized_audio_path: Option<PathBuf>,
    accumulation_task: Arc<AsyncMutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl RecordingSaver {
    pub fn new() -> Self {
        Self {
            incremental_saver: None,
            meeting_folder: None,
            meeting_name: None,
            metadata: None,
            session_key: None,
            transcript_segments: Arc::new(Mutex::new(Vec::new())),
            is_saving: Arc::new(Mutex::new(false)),
            transcription_failed: Arc::new(Mutex::new(None)),
            finalized_audio_path: None,
            accumulation_task: Arc::new(AsyncMutex::new(None)),
        }
    }

    pub(crate) fn mark_transcription_failed(&self, error: String) {
        *self.transcription_failed.lock().unwrap() = Some(error);
    }

    pub(crate) fn transcription_failure(&self) -> Option<String> {
        self.transcription_failed.lock().unwrap().clone()
    }

    pub(crate) fn set_transcription_identity(
        &mut self,
        provider: String,
        model: String,
        language: Option<String>,
    ) {
        if let Some(metadata) = self.metadata.as_mut() {
            metadata.transcription_provider = Some(provider);
            metadata.transcription_model = Some(model);
            metadata.transcription_language = language;
            if let Some(folder) = &self.meeting_folder {
                let metadata = metadata.clone();
                if let Err(e) = self.write_metadata(folder, &metadata) {
                    warn!("Failed to update transcription identity metadata: {}", e);
                }
            }
        }
    }

    /// Set the meeting name for this recording session
    pub fn set_meeting_name(&mut self, name: Option<String>) {
        self.meeting_name = name;
    }

    /// Set device information in metadata
    pub fn set_device_info(&mut self, mic_name: Option<String>, sys_name: Option<String>) {
        if let Some(ref mut metadata) = self.metadata {
            metadata.devices.microphone = mic_name;
            metadata.devices.system_audio = sys_name;

            // Write updated metadata to disk if folder exists
            if let Some(folder) = &self.meeting_folder {
                let metadata_clone = metadata.clone();
                if let Err(_) = self.write_metadata(folder, &metadata_clone) {
                    warn!("Failed to update metadata with device info");
                }
            }
        }
    }

    /// Add or update a structured transcript segment (upserts based on sequence_id)
    /// Also saves incrementally to disk
    pub fn add_transcript_segment(&self, segment: TranscriptSegment) {
        if let Ok(mut segments) = self.transcript_segments.lock() {
            // Check if segment with same sequence_id exists (update it)
            if let Some(existing) = segments
                .iter_mut()
                .find(|s| s.sequence_id == segment.sequence_id)
            {
                *existing = segment.clone();
                info!(
                    "Updated transcript segment {} (seq: {}) - total segments: {}",
                    segment.id,
                    segment.sequence_id,
                    segments.len()
                );
            } else {
                // New segment, add it
                segments.push(segment.clone());
                info!(
                    "Added new transcript segment {} (seq: {}) - total segments: {}",
                    segment.id,
                    segment.sequence_id,
                    segments.len()
                );
            }
        } else {
            error!(
                "Failed to lock transcript segments for adding segment {}",
                segment.id
            );
        }

        // NEW: Save incrementally to disk
        if let Some(folder) = &self.meeting_folder {
            if let Err(_) = self.write_transcripts_json(folder) {
                warn!("Failed to write incremental transcript update");
            }
        }
    }

    /// Legacy method for backward compatibility - converts text to basic segment
    pub fn add_transcript_chunk(&self, text: String) {
        let segment = TranscriptSegment {
            id: format!("seg_{}", chrono::Utc::now().timestamp_millis()),
            text,
            audio_start_time: 0.0,
            audio_end_time: 0.0,
            duration: 0.0,
            display_time: "[00:00]".to_string(),
            confidence: Some(1.0),
            sequence_id: 0,
        };
        self.add_transcript_segment(segment);
    }

    pub(crate) fn session_key(&self) -> Option<String> { self.session_key.clone() }
    pub(crate) fn set_session_key(&mut self, key: String) { self.session_key = Some(key); }
    /// Must succeed before opening capture streams; old import/retranscription
    /// savers may still initialize lazily without a session identity.
    pub(crate) fn prepare_recovery(&mut self, auto_save: bool) -> Result<()> {
        let name = self.meeting_name.clone().ok_or_else(|| anyhow::anyhow!("Missing meeting name"))?;
        self.initialize_meeting_folder(&name, auto_save)
    }

    /// Start accumulation with optional incremental saving
    ///
    /// # Arguments
    /// * `auto_save` - If true, creates checkpoints and enables saving. If false, audio chunks are discarded.
    pub fn start_accumulation(
        &mut self,
        auto_save: bool,
        mut receiver: mpsc::UnboundedReceiver<AudioChunk>,
    ) {
        if auto_save {
            info!("Initializing incremental audio saver for recording (auto-save ENABLED)");
        } else {
            info!(
                "Starting recording without audio saving (auto-save DISABLED - transcripts only)"
            );
        }

        // Initialize meeting folder and incremental saver ONLY if auto_save is enabled
        if self.meeting_folder.is_none() && auto_save {
            if let Some(name) = self.meeting_name.clone() {
                match self.initialize_meeting_folder(&name, true) {
                    Ok(()) => info!("Successfully initialized meeting folder with checkpoints"),
                    Err(_) => {
                        error!("Failed to initialize recording storage");
                        // Continue anyway - will use fallback flat structure
                    }
                }
            }
        } else if self.meeting_folder.is_none() {
            // When auto_save is false, still create meeting folder for transcripts/metadata
            // but skip .checkpoints directory
            if let Some(name) = self.meeting_name.clone() {
                match self.initialize_meeting_folder(&name, false) {
                    Ok(()) => info!("Successfully initialized meeting folder (transcripts only)"),
                    Err(_) => {
                        error!("Failed to initialize recording storage");
                    }
                }
            }
        }

        // Start accumulation task
        let is_saving_clone = self.is_saving.clone();
        let incremental_saver_arc = self.incremental_saver.clone();
        let save_audio = auto_save;

        *self.is_saving.lock().unwrap() = true;
        let task = tokio::spawn(async move {
            info!(
                "Recording saver accumulation task started (save_audio: {})",
                save_audio
            );

            while let Some(chunk) = receiver.recv().await {
                // Check if we should continue
                let should_continue = if let Ok(is_saving) = is_saving_clone.lock() {
                    *is_saving
                } else {
                    false
                };

                if !should_continue {
                    break;
                }

                // Only process audio chunks if auto_save is enabled
                if save_audio {
                    // Add chunk to incremental saver
                    if let Some(saver_arc) = &incremental_saver_arc {
                        let mut saver_guard = saver_arc.lock().await;
                        if saver_guard.add_chunk(chunk).is_err() {
                            error!("Failed to add chunk to incremental saver");
                        }
                    } else {
                        error!("Incremental saver not available while accumulating");
                    }
                } else {
                    // auto_save is false: discard audio chunk (no-op)
                    // Transcription already happened in the pipeline before this point
                }
            }

            info!("Recording saver accumulation task ended");
        });

        // Only the manager starts accumulation; clones share the join proof.
        *self.accumulation_task.try_lock().expect("accumulation start is exclusive") = Some(task);
    }

    pub(crate) async fn join_accumulation(&self, timeout: std::time::Duration) -> Result<(), String> {
        let mut slot = self.accumulation_task.lock().await;
        if let Some(mut task) = slot.take() {
            match tokio::time::timeout(timeout, &mut task).await {
                Ok(Ok(())) => {},
                Ok(Err(_)) => return Err("accumulation_writer_failed".into()),
                Err(_) => { *slot = Some(task); return Err("accumulation_writer_pending".into()); }
            }
        }
        Ok(())
    }

    /// Initialize meeting folder structure and metadata
    ///
    /// # Arguments
    /// * `meeting_name` - Name of the meeting
    /// * `create_checkpoints` - Whether to create .checkpoints/ directory and IncrementalAudioSaver
    fn initialize_meeting_folder(
        &mut self,
        meeting_name: &str,
        create_checkpoints: bool,
    ) -> Result<()> {
        // Load preferences to get base recordings folder
        let base_folder = super::recording_preferences::get_default_recordings_folder();

        // Create meeting folder structure (with or without .checkpoints/ subdirectory)
        let meeting_folder = create_meeting_folder(&base_folder, meeting_name, create_checkpoints)?;

        // Only initialize incremental saver if checkpoints are needed (auto_save is true)
        if create_checkpoints {
            let incremental_saver = IncrementalAudioSaver::new(meeting_folder.clone(), 48000)?;
            self.incremental_saver = Some(Arc::new(AsyncMutex::new(incremental_saver)));
            info!("Incremental audio saver initialized");
        } else {
            info!("⚠️  Skipped incremental audio saver (auto-save disabled)");
        }

        // Create initial metadata
        let metadata = MeetingMetadata {
            version: "1.0".to_string(),
            meeting_id: None, // Will be set by backend
            session_key: self.session_key.clone(),
            meeting_name: Some(meeting_name.to_string()),
            created_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
            duration_seconds: None,
            devices: DeviceInfo {
                microphone: None, // Could be enhanced to store actual device names
                system_audio: None,
            },
            audio_file: if create_checkpoints {
                "audio.mp4".to_string()
            } else {
                "".to_string()
            },
            transcript_file: "transcripts.json".to_string(),
            sample_rate: 48000,
            transcription_provider: None,
            transcription_model: None,
            transcription_language: None,
            status: "recording".to_string(),
        };

        // Write initial metadata.json
        self.write_metadata(&meeting_folder, &metadata)?;

        self.meeting_folder = Some(meeting_folder);
        self.metadata = Some(metadata);

        Ok(())
    }

    /// Write metadata.json to disk (atomic write with temp file)
    fn write_metadata(&self, folder: &PathBuf, metadata: &MeetingMetadata) -> Result<()> {
        let metadata_path = folder.join("metadata.json");
        let temp_path = folder.join(".metadata.json.tmp");

        let json_string = serde_json::to_string_pretty(metadata)?;
        std::fs::write(&temp_path, json_string)?;
        std::fs::rename(&temp_path, &metadata_path)?; // Atomic

        Ok(())
    }

    /// Write transcripts.json to disk (atomic write with temp file and validation)
    fn write_transcripts_json(&self, folder: &PathBuf) -> Result<()> {
        // Clone segments to avoid holding lock during I/O
        let segments_clone = if let Ok(segments) = self.transcript_segments.lock() {
            segments.clone()
        } else {
            error!("Failed to lock transcript segments for writing");
            return Err(anyhow::anyhow!("Failed to lock transcript segments"));
        };

        info!(
            "Writing {} transcript segments to JSON",
            segments_clone.len()
        );

        let transcript_path = folder.join("transcripts.json");
        let temp_path = folder.join(".transcripts.json.tmp");

        // Create JSON structure
        let json = serde_json::json!({
            "version": "1.0",
            "segments": segments_clone,
            "last_updated": chrono::Utc::now().to_rfc3339(),
            "total_segments": segments_clone.len()
        });

        // Serialize to pretty JSON string
        let json_string = serde_json::to_string_pretty(&json).map_err(|e| {
            error!("Failed to serialize transcripts to JSON: {}", e);
            anyhow::anyhow!("JSON serialization failed: {}", e)
        })?;

        // Write to temp file with error handling
        std::fs::write(&temp_path, &json_string)
            .map_err(|e| {
                error!("Failed to write transcript temp file");
                anyhow::anyhow!("Failed to write temp file: {}", e)
            })?;

        // Verify temp file was written correctly
        if !temp_path.exists() {
            error!("Temp transcript file does not exist after write");
            return Err(anyhow::anyhow!("Temp file verification failed"));
        }

        // Atomic rename
        std::fs::rename(&temp_path, &transcript_path)
            .map_err(|e| {
                error!("Failed to replace transcript file");
                anyhow::anyhow!("Failed to rename transcript file: {}", e)
            })?;

        info!("✅ Successfully wrote transcripts.json with {} segments", segments_clone.len());
        Ok(())
    }

    // in frontend/src-tauri/src/audio/recording_saver.rs
    pub fn get_stats(&self) -> (usize, u32) {
        if let Some(ref saver) = self.incremental_saver {
            if let Ok(guard) = saver.try_lock() {
                (guard.get_checkpoint_count() as usize, 48000)
            } else {
                (0, 48000)
            }
        } else {
            (0, 48000)
        }
    }

    pub(crate) async fn is_empty_audio_recording(&self) -> bool {
        if self.finalized_audio_path.is_some() {
            return false;
        }
        match &self.incremental_saver {
            Some(saver) => !saver.lock().await.has_audio_data(),
            None => false, // auto-save disabled is not an empty capture failure
        }
    }

    /// Stop and save using incremental saving approach
    ///
    /// # Arguments
    /// * `app` - Tauri app handle for emitting events
    /// * `recording_duration` - Actual recording duration in seconds (from RecordingState)
    pub async fn stop_and_save<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        recording_duration: Option<f64>,
    ) -> Result<Option<String>, String> {
        info!("Stopping recording saver");

        self.join_accumulation(std::time::Duration::from_secs(30)).await?;
        *self.is_saving.lock().unwrap() = false;

        // Check if incremental saver exists (indicates auto_save was enabled)
        let should_save_audio = self.incremental_saver.is_some();

        if !should_save_audio {
            info!("⚠️  No audio saver initialized (auto-save was disabled) - skipping audio finalization");
            info!("✅ Transcripts and metadata already saved incrementally");
        }

        // Finalize incremental saver (merge checkpoints into final audio.mp4)
        let final_audio_path = if let Some(path) = &self.finalized_audio_path {
            path.clone()
        } else if let Some(saver_arc) = &self.incremental_saver {
            let mut saver = saver_arc.lock().await;
            match saver.finalize().await {
                Ok(path) => {
                    info!("Successfully finalized audio");
                self.finalized_audio_path = Some(path.clone());
                    path
                }
                Err(e) => {
                    error!("Failed to finalize incremental saver");
                    return Err(format!("Failed to finalize audio: {}", e));
                }
            }
        } else {
            info!("Audio auto-save disabled; finalizing transcripts and metadata");
            PathBuf::new()
        };

        // Save final transcripts.json with validation
        if let Some(folder) = &self.meeting_folder {
            if let Err(e) = self.write_transcripts_json(folder) {
                error!("Failed to write final transcripts");
                return Err(format!("Failed to save transcripts: {}", e));
            }

            // Verify transcripts were written correctly
            let transcript_path = folder.join("transcripts.json");
            if !transcript_path.exists() {
                error!("Transcript file was not created");
                return Err("Transcript file verification failed".to_string());
            }
            info!("Transcripts saved and verified");
        }

        // Update metadata to completed status with actual recording duration
        if let (Some(folder), Some(mut metadata)) = (&self.meeting_folder, self.metadata.clone()) {
            metadata.status = if self.transcription_failure().is_some() {
                "error"
            } else {
                "completed"
            }
            .to_string();
            metadata.completed_at = Some(chrono::Utc::now().to_rfc3339());

            // Use actual recording duration from RecordingState (more accurate than transcript segments)
            // Falls back to last transcript segment if duration not provided
            metadata.duration_seconds = recording_duration.or_else(|| {
                if let Ok(segments) = self.transcript_segments.lock() {
                    segments.last().map(|seg| seg.audio_end_time)
                } else {
                    None
                }
            });

            if let Err(e) = self.write_metadata(folder, &metadata) {
                error!("Failed to update metadata to completed");
                return Err(format!("Failed to update metadata: {}", e));
            }

            info!(
                "✅ Metadata updated with duration: {:?}s",
                metadata.duration_seconds
            );
        }

        // Emit save event with audio and transcript paths
        let save_event = serde_json::json!({
            "audio_file": final_audio_path.to_string_lossy(),
            "transcript_file": self.meeting_folder.as_ref()
                .map(|f| f.join("transcripts.json").to_string_lossy().to_string()),
            "meeting_name": self.meeting_name,
            "meeting_folder": self.meeting_folder.as_ref()
                .map(|f| f.to_string_lossy().to_string())
        });

        if let Err(e) = app.emit("recording-saved", &save_event) {
            warn!("Failed to emit recording-saved event: {}", e);
        }

        // Clean up transcript segments
        if let Ok(mut segments) = self.transcript_segments.lock() {
            segments.clear();
        }

        Ok(should_save_audio.then(|| final_audio_path.to_string_lossy().to_string()))
    }

    #[cfg(test)]
    pub(crate) fn test_folder(folder: PathBuf) -> Self {
        let mut saver = Self::new();
        saver.meeting_folder = Some(folder);
        saver.metadata = Some(MeetingMetadata {
            version: "1.0".into(),
            meeting_id: None,
            session_key: None,
            meeting_name: Some("synthetic".into()),
            created_at: "synthetic".into(),
            completed_at: None,
            duration_seconds: None,
            devices: DeviceInfo {
                microphone: None,
                system_audio: None,
            },
            audio_file: String::new(),
            transcript_file: "transcripts.json".into(),
            sample_rate: 16000,
            transcription_provider: None,
            transcription_model: None,
            transcription_language: None,
            status: "recording".into(),
        });
        saver
    }

    /// Get the meeting folder path (for passing to backend)
    pub fn get_meeting_folder(&self) -> Option<&PathBuf> {
        self.meeting_folder.as_ref()
    }

    /// Get accumulated transcript segments (for reload sync)
    pub fn get_transcript_segments(&self) -> Vec<TranscriptSegment> {
        if let Ok(segments) = self.transcript_segments.lock() {
            segments.clone()
        } else {
            Vec::new()
        }
    }

    /// Get meeting name (for reload sync)
    pub fn get_meeting_name(&self) -> Option<String> {
        self.meeting_name.clone()
    }
}

impl Default for RecordingSaver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod live_saver_tests {
    use super::*;
    #[tokio::test]
    async fn transcription_identity_is_written_before_finalization() {
        let root = tempfile::tempdir().unwrap();
        let mut saver = RecordingSaver::test_folder(root.path().into());
        saver.set_transcription_identity("gigaam".into(), "v3_ctc".into(), Some("ru".into()));
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(metadata["status"], "recording");
        assert_eq!(metadata["transcription_model"], "v3_ctc");
        assert_eq!(metadata["transcription_language"], "ru");
    }

    #[tokio::test]
    #[ignore = "requires existing FFmpeg for synthetic audio finalization"]
    async fn audio_finalization_is_reused_after_transcript_write_failure() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().to_path_buf();
        std::fs::create_dir(folder.join(".checkpoints")).unwrap();
        let mut audio = IncrementalAudioSaver::new(folder.clone(), 16000).unwrap();
        audio
            .add_chunk(AudioChunk {
                data: (0..16000).map(|i| (i as f32 * 0.1).sin() * 0.1).collect(),
                sample_rate: 16000,
                timestamp: 0.0,
                chunk_id: 0,
            source_span: None,
            live_transcript: None,
                device_type: super::super::recording_state::DeviceType::Microphone,
            })
            .unwrap();
        let mut saver = RecordingSaver::test_folder(folder.clone());
        saver.incremental_saver = Some(Arc::new(AsyncMutex::new(audio)));
        saver.mark_transcription_failed("synthetic recognition failure".into());
        std::fs::create_dir(folder.join(".transcripts.json.tmp")).unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        assert!(saver
            .stop_and_save(app.handle(), Some(1.0))
            .await
            .unwrap_err()
            .contains("transcripts"));
        assert!(!folder.join(".checkpoints").exists());
        let audio = std::fs::read(folder.join("audio.mp4")).unwrap();
        assert!(!audio.is_empty());
        std::fs::remove_dir(folder.join(".transcripts.json.tmp")).unwrap();
        saver.stop_and_save(app.handle(), Some(1.0)).await.unwrap();
        assert_eq!(std::fs::read(folder.join("audio.mp4")).unwrap(), audio);
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join("metadata.json")).unwrap()).unwrap();
        assert_eq!(metadata["status"], "error");
    }

    #[tokio::test]
    async fn snapshot_and_failure_survive_cloned_sink_and_save_retry() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("not-created-yet");
        let mut saver = RecordingSaver::test_folder(folder.clone());
        saver.set_transcription_identity("gigaam".into(), "v3_ctc".into(), Some("ru".into()));
        let sink = saver.clone();
        sink.mark_transcription_failed("controlled inference failure".into());
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        assert!(saver.stop_and_save(app.handle(), Some(3.0)).await.is_err());
        assert_eq!(
            saver.transcription_failure().as_deref(),
            Some("controlled inference failure")
        );
        std::fs::create_dir(&folder).unwrap();
        saver.stop_and_save(app.handle(), Some(3.0)).await.unwrap();
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join("metadata.json")).unwrap()).unwrap();
        assert_eq!(metadata["status"], "error");
        assert_eq!(metadata["transcription_provider"], "gigaam");
        assert_eq!(metadata["transcription_model"], "v3_ctc");
        assert_eq!(metadata["transcription_language"], "ru");
        assert_eq!(metadata["duration_seconds"], 3.0);
    }
}
