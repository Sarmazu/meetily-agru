// audio/recording_commands.rs
//
// Slim Tauri command layer for recording functionality.
// Delegates to transcription and recording modules for actual implementation.

use anyhow::Result;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::task::JoinHandle;

use super::device_monitor::{DeviceEvent, DeviceMonitorType};
use super::{
    recording_manager::RecordingStartError,
    device_from_id,
    DeviceType,
    default_input_device,   // Get default microphone
    default_output_device,  // Get default system audio
    RecordingManager,
};
#[cfg(target_os = "linux")]
use super::capture::pulse_enumerator::PulseListError;
#[cfg(target_os = "linux")]
use super::devices::AudioDevice;
#[cfg(target_os = "linux")]
use super::stream::LinuxStreamKind;
#[cfg(target_os = "linux")]
use super::devices::discovery::linux_device_query;

// Import transcription modules
use super::transcription::{self, reset_speech_detected_flag};

// Re-export TranscriptUpdate for backward compatibility
pub use super::transcription::TranscriptUpdate;

// ============================================================================
// GLOBAL STATE
// ============================================================================

// The lifecycle metadata and reservation outlive manager.take() during Stop.
static SESSION: std::sync::LazyLock<Mutex<super::recording_session::Lifecycle>> =
    std::sync::LazyLock::new(|| Mutex::new(super::recording_session::Lifecycle::new()));

#[cfg(test)]
static SAVED_NOTIFICATION_OBSERVER: Mutex<Option<Arc<dyn Fn(crate::notifications::types::Notification) + Send + Sync>>> = Mutex::new(None);

struct StartReservation(Option<super::recording_session::SessionRef>);
impl StartReservation {
    fn new(route: super::recording_session::StartRoute) -> Result<Self, String> {
        // Existing manually seeded test/legacy managers also occupy the slot.
        if IS_RECORDING.load(Ordering::SeqCst) {
            return Err("Recording already in progress".into());
        }
        Self::new_checked(route, |_| Ok(()))
    }
    fn new_checked(route: super::recording_session::StartRoute, check: impl FnOnce(&super::recording_session::Snapshot) -> Result<(), String>) -> Result<Self, String> {
        let mut lifecycle = SESSION.lock().unwrap();
        if IS_RECORDING.load(Ordering::SeqCst) { return Err("Recording already in progress".into()); }
        check(&lifecycle.snapshot())?;
        lifecycle.reserve(route)
            .map(|r| Self(Some(r)))
            .map_err(|_| "Recording already in progress".into())
    }
    fn confirm(&mut self) {
        if let Some(reference) = self.0.take() {
            SESSION.lock().unwrap().confirm(&reference);
        }
    }
}
impl Drop for StartReservation {
    fn drop(&mut self) {
        if let Some(reference) = &self.0 {
            SESSION.lock().unwrap().finish(reference);
        }
    }
}

type SpeechEmitter = Box<dyn Fn(super::recording_session::Snapshot)+Send+Sync>;
static SPEECH_EMITTER: std::sync::LazyLock<Mutex<Option<SpeechEmitter>>> = std::sync::LazyLock::new(||Mutex::new(None));
fn install_speech_emitter<R:Runtime>(app:&AppHandle<R>){
    let app=app.clone();*SPEECH_EMITTER.lock().unwrap()=Some(Box::new(move |snapshot|{
        let mut envelope=serde_json::to_value(&snapshot).unwrap_or_default();
        if let Some(observation)=snapshot.observation {
            envelope["kind"]=serde_json::json!("observation");envelope["payload"]=observation;
        }
        let _=app.emit("autorecord_event_v1",envelope);
    }));
}
fn emit_speech(snapshot:Option<super::recording_session::Snapshot>){
    if let Some(snapshot)=snapshot {if let Some(emit)=SPEECH_EMITTER.lock().unwrap().as_ref(){emit(snapshot);}}
}
pub(crate) fn speech_authority()->Option<super::speech_coverage::Authority>{SESSION.lock().unwrap().speech_authority()}
pub(crate) fn speech_authority_valid(a:&super::speech_coverage::Authority)->bool{SESSION.lock().unwrap().speech_valid(a)}
pub(crate) fn speech_reset(a:Option<&super::speech_coverage::Authority>,reason:&str){
    let snapshot=a.and_then(|a|SESSION.lock().unwrap().speech_reset(a,reason));emit_speech(snapshot);
}
pub(crate) fn speech_binding(source:&super::recording_state::DeviceType,generation:u64,endpoint_id:Option<String>){
    let snapshot=SESSION.lock().unwrap().speech_binding(source,generation,endpoint_id);emit_speech(Some(snapshot));
}
pub(crate) fn speech_observe(a:&super::speech_coverage::Authority,source:&super::recording_state::DeviceType,generation:u64,sequence:u64,from:u64,to:u64,decision:super::speech_coverage::Decision){
    let snapshot=SESSION.lock().unwrap().speech_observe(a,source,generation,sequence,from,to,decision);emit_speech(snapshot);
}
pub(crate) fn speech_tick(a:Option<&super::speech_coverage::Authority>){
    let snapshot=a.and_then(|a|SESSION.lock().unwrap().speech_tick(a));emit_speech(snapshot);
}

/// Atomic notification authority boundary; callbacks never obtain recording ownership.
pub fn activate_notification_action(nonce: &str) -> Result<Option<String>, String> {
    SESSION.lock().unwrap().activate_notification(nonce)
}
pub fn issue_start_notification_action() -> Result<(String, String, u64), String> {
    SESSION.lock().unwrap().issue_start_prompt()
}
pub fn expire_notification_actions() -> Vec<String> {
    SESSION.lock().unwrap().expire_notification_actions()
}

#[tauri::command]
pub async fn autorecord_end_action_v1<R:Runtime>(app:AppHandle<R>,nonce:String)->Result<(),String>{
    crate::notifications::activation::receive(&app,&format!("meetily:action:{nonce}"))
}
pub(crate) fn end_mute_observe(endpoint:Option<&str>,event:&crate::microphone_gesture::MuteEvent){
    SESSION.lock().unwrap().mute_observe(endpoint,event);
}
pub(crate) fn end_mute_reset(){SESSION.lock().unwrap().mute_reset();}
pub(crate) async fn dispatch_end_policy<R:Runtime>(app:&AppHandle<R>){let _=dispatch_end_policy_with_clock(app,None).await;}
async fn dispatch_end_policy_with_clock<R:Runtime>(app:&AppHandle<R>,clock:Option<u64>)->Option<tauri::async_runtime::JoinHandle<()>>{
    let effect={let mut l=SESSION.lock().unwrap();match clock {Some(now)=>l.end_effect_at(now),None=>l.end_effect()}};
    let retired=expire_notification_actions();
    if !retired.is_empty(){tauri::async_runtime::spawn(async move {
        for tag in retired {
            #[cfg(windows)]
            let _=crate::notifications::windows::remove(&tag);
            #[cfg(not(windows))]
            let _=tag;
        }
    });}
    match effect {
        Some(super::recording_session::EndEffect::Prompt{continue_nonce,stop_nonce,tag})=>{
            let snapshot=SESSION.lock().unwrap().snapshot();let _=app.emit("autorecord_event_v1",snapshot);
            let app=app.clone();
            return Some(tauri::async_runtime::spawn(async move {
            if let Some(state)=app.try_state::<crate::notifications::commands::NotificationManagerState<R>>() {
                let manager=state.read().await;
                if let Some(manager)=manager.as_ref(){
                    let current=SESSION.lock().unwrap().snapshot().end_prompt.as_ref().is_some_and(|p|p["tag"].as_str()==Some(&tag));
                    if current {
                        let _=manager.submit_notification(crate::notifications::types::Notification::end_suggestion_actions(&continue_nonce,&stop_nonce,&tag)).await;
                        let still_current=SESSION.lock().unwrap().snapshot().end_prompt.as_ref().is_some_and(|p|p["tag"].as_str()==Some(&tag));
                        if !still_current {
                            #[cfg(windows)]
                            let _=crate::notifications::windows::remove(&tag);
                        }
                    }
                }
            }
            }));
        },
        Some(super::recording_session::EndEffect::Stop{expected,attempt_id})=>{
            let app=app.clone();
            return Some(tauri::async_runtime::spawn(async move {
                let path=match app.path().app_data_dir(){Ok(p)=>p.join(format!("recording-{}.wav",expected.session.session_id)),Err(error)=>{
                    log::warn!("End recording save path unavailable: {}",error);
                    SESSION.lock().unwrap().end_dispatch_failed(&expected,&attempt_id);return;
                }};
                let checked=expected.clone();let failed_expected=expected.clone();let failed_attempt=attempt_id.clone();
                let result=stop_recording_expected_checked(app.clone(),RecordingArgs{save_path:path.to_string_lossy().into_owned()},std::time::Duration::from_secs(600),Some(expected),move||{let mut l=SESSION.lock().unwrap();match clock{Some(now)=>l.claim_end_stop_at(&checked,&attempt_id,now),None=>l.claim_end_stop(&checked,&attempt_id)}}).await;
                if result.is_ok(){let _=app.emit("recording-stop-complete",true);}
                else {SESSION.lock().unwrap().end_dispatch_failed(&failed_expected,&failed_attempt);}
            }));
        },None=>(),
    }
    None
}

pub(crate) fn gesture_observation_snapshot() -> super::recording_session::Snapshot {
    SESSION.lock().unwrap().observe_microphone()
}
pub(crate) fn gesture_binding_snapshot(binding: serde_json::Value) -> super::recording_session::Snapshot {
    SESSION.lock().unwrap().set_microphone_binding(binding)
}

#[tauri::command]
pub async fn autorecord_snapshot_v1() -> super::recording_session::Snapshot {
    recording_snapshot()
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn recording_snapshot() -> super::recording_session::Snapshot {
    SESSION.lock().unwrap().snapshot()
}

#[tauri::command]
pub async fn autorecord_ack_v1<R: Runtime>(app: AppHandle<R>, ack: super::recording_session::Ack) -> Result<(), String> {
    if ack.layer == "indexeddb_recovery" {
        let _guard = DISCARD_COORDINATOR.lock().await;
        SESSION.lock().unwrap().validate_ack(&ack)?;
        // Repeated completed cleanup ack is harmless even after a new Start.
        if SESSION.lock().unwrap().snapshot().last_outcome.as_ref().is_some_and(|o|
            o.outcome == "discarded" && o.session == ack.session && o.operation_id.as_deref() == Some(&ack.operation_id)) { return Ok(()); }
        if ack.meeting_id.is_some() { return Err("invalid_cleanup_meeting_id".into()); }
        if ack.outcome == "retryable_failure" {
            SESSION.lock().unwrap().retry();
        } else {
            let state = app.try_state::<crate::state::AppState>().ok_or("database_not_ready")?;
            use crate::database::repositories::recording_discard::RecordingDiscardRepository as Repo;
            Repo::proof(state.db_manager.pool(), &ack.operation_id, "indexeddb_recovery").await?;
            // A frontend ack cannot substitute for missing native/DB proofs.
            if Repo::complete(state.db_manager.pool(), &ack.operation_id).await? {
                SESSION.lock().unwrap().terminal(&ack.session, "discarded");
            } else {
                let intents = Repo::pending(state.db_manager.pool()).await?;
                if let Some(intent) = intents.iter().find(|i| i.operation_id == ack.operation_id) { restore_discard(intent)?; }
            }
        }
        let _ = app.emit("autorecord_event_v1", SESSION.lock().unwrap().snapshot());
        return Ok(());
    }
    SESSION.lock().unwrap().validate_ack(&ack)?;
    if ack.outcome == "complete" {
        let meeting_id = ack.meeting_id.as_deref().ok_or("missing_meeting_id")?;
        let state = app.try_state::<crate::state::AppState>().ok_or("database_not_ready")?;
        if !crate::database::repositories::transcript::TranscriptsRepository::meeting_matches_session(
            state.db_manager.pool(), meeting_id, &ack.session.session_id
        ).await.map_err(|e| e.to_string())? { return Err("unconfirmed_meeting_commit".into()); }
    }
    let newly_saved = {
        let mut lifecycle = SESSION.lock().unwrap();
        let newly_saved = lifecycle.reference().as_ref() == Some(&ack.session);
        lifecycle.acknowledge(&ack)?;
        newly_saved
    };
    if newly_saved && ack.outcome == "complete" {
        if let Some(meeting_id) = &ack.meeting_id {
            let notification = crate::notifications::types::Notification::meeting_saved(meeting_id);
            #[cfg(test)]
            if let Some(observer) = SAVED_NOTIFICATION_OBSERVER.lock().unwrap().as_ref() { observer(notification.clone()); }
            if let Some(manager_state) = app.try_state::<crate::notifications::commands::NotificationManagerState<R>>() {
                let manager = manager_state.read().await;
                if let Some(manager) = manager.as_ref() {
                    if let crate::notifications::types::NotificationSubmission::Failed { .. } =
                        manager.submit_notification(notification).await {
                        // Submission errors may contain OS/path details; do not log
                        // meeting identifiers, text or raw transport diagnostics.
                        warn!("Saved notification submission failed (recording remains saved)");
                    }
                }
            }
        }
    }
    let _ = app.emit("autorecord_event_v1", SESSION.lock().unwrap().snapshot());
    Ok(())
}

// One coordinator serializes replay, retry, and cleanup acknowledgements. Capture
// and terminal authority remain in SESSION; this is not a second recorder.
pub(crate) static DISCARD_COORDINATOR: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static DISCARD_RECONCILED: AtomicBool = AtomicBool::new(false);

pub async fn issue_start_notification_actions<R: Runtime>(app: &AppHandle<R>) -> Result<(String, Option<String>, String, u64), String> {
    let persistence = if let Some(state) = app.try_state::<crate::state::AppState>() {
        crate::database::repositories::recording_discard::RecordingDiscardRepository::ready(state.db_manager.pool()).await.is_ok()
    } else { false };
    let mut lifecycle = SESSION.lock().unwrap();
    lifecycle.set_discard_persistence(persistence);
    lifecycle.issue_start_prompt_with_discard(persistence)
}

/// Replays durable cleanup before any caller can enumerate normal recovery or
/// reserve Start. Database absence is an error, never an empty intent list.
#[tauri::command]
pub async fn autorecord_reconcile_cleanup_v1<R: Runtime>(app: AppHandle<R>) -> Result<super::recording_session::Snapshot, String> {
    let _guard = DISCARD_COORDINATOR.lock().await;
    let state = app.try_state::<crate::state::AppState>().ok_or("database_not_ready")?;
    let pool = state.db_manager.pool();
    SESSION.lock().unwrap().set_discard_persistence(true);
    loop {
        let intents = crate::database::repositories::recording_discard::RecordingDiscardRepository::pending(pool).await?;
        let Some(intent) = intents.first() else { break; };
        let previous = SESSION.lock().unwrap().operation();
        restore_discard(intent)?;
        // Retry explicitly after a failed attempt. A remounted frontend still gets
        // the retained complete payload and can retry IndexedDB independently.
        if !DISCARD_RECONCILED.load(Ordering::SeqCst) || previous.as_deref() != Some(intent.operation_id.as_str()) {
            if let Err(error) = execute_discard(&app, pool).await {
                log::warn!("Recording cleanup remains pending: {}", error);
            }
        }
        let remaining = crate::database::repositories::recording_discard::RecordingDiscardRepository::pending(pool).await?;
        if remaining.iter().any(|item| item.operation_id == intent.operation_id) { break; }
        // A completed head may never expose idle while another intent remains.
    }
    DISCARD_RECONCILED.store(true, Ordering::SeqCst);
    Ok(SESSION.lock().unwrap().snapshot())
}
fn restore_discard(intent: &crate::database::repositories::recording_discard::DiscardIntent) -> Result<(), String> {
    let mut acknowledged = vec![];
    if intent.native_artifacts { acknowledged.push("native_artifacts"); }
    if intent.meeting_db { acknowledged.push("meeting_db"); }
    if intent.native_recovery { acknowledged.push("native_recovery"); }
    if intent.indexeddb_recovery { acknowledged.push("indexeddb_recovery"); }
    SESSION.lock().unwrap().restore_cleanup(intent.session.clone(), intent.operation_id.clone(), acknowledged)
}

/// Native activation has already claimed the terminal intent under SESSION.
/// No paths or session authority are accepted from the notification activation.
pub async fn dispatch_discard<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let _guard = DISCARD_COORDINATOR.lock().await;
    let state = app.try_state::<crate::state::AppState>().ok_or("database_not_ready")?;
    let result = execute_discard(app, state.db_manager.pool()).await;
    if result.is_err() { SESSION.lock().unwrap().retry(); }
    let _ = app.emit("autorecord_event_v1", SESSION.lock().unwrap().snapshot());
    result
}
#[tauri::command]
pub async fn autorecord_retry_cleanup_v1<R: Runtime>(app: AppHandle<R>, expected: super::recording_session::SessionRef, operation_id: String) -> Result<(), String> {
    let _guard = DISCARD_COORDINATOR.lock().await;
    {
        let lifecycle = SESSION.lock().unwrap();
        if !lifecycle.is_discard() || !lifecycle.matches(&expected) || lifecycle.operation().as_deref() != Some(&operation_id) { return Err("stale_operation".into()); }
    }
    let state = app.try_state::<crate::state::AppState>().ok_or("database_not_ready")?;
    let result = execute_discard(&app, state.db_manager.pool()).await;
    let _ = app.emit("autorecord_event_v1", SESSION.lock().unwrap().snapshot());
    result
}
#[tauri::command]
pub async fn autorecord_discarded_sessions_v1<R: Runtime>(app: AppHandle<R>) -> Result<Vec<String>, String> {
    // This also establishes the boot ordering before normal frontend recovery.
    autorecord_reconcile_cleanup_v1(app.clone()).await?;
    let state = app.try_state::<crate::state::AppState>().ok_or("database_not_ready")?;
    crate::database::repositories::recording_discard::RecordingDiscardRepository::tombstones(state.db_manager.pool()).await
}
async fn execute_discard<R: Runtime>(app: &AppHandle<R>, pool: &sqlx::SqlitePool) -> Result<(), String> {
    execute_discard_with_timeout(app, pool, std::time::Duration::from_secs(30)).await
}
async fn execute_discard_with_timeout<R: Runtime>(app: &AppHandle<R>, pool: &sqlx::SqlitePool, drain_timeout: std::time::Duration) -> Result<(), String> {
    use crate::database::repositories::recording_discard::{RecordingDiscardRepository as Repo, DiscardIntent};
    let (reference, operation) = {
        let lifecycle = SESSION.lock().unwrap();
        if !lifecycle.is_discard() { return Ok(()); }
        (lifecycle.reference().ok_or("missing_discard_session")?, lifecycle.operation().ok_or("missing_discard_operation")?)
    };
    let mut pending = Repo::pending(pool).await?;
    if !pending.iter().any(|i| i.operation_id == operation) {
        let folder = RECORDING_MANAGER.lock().unwrap().as_ref().and_then(|m| m.get_meeting_folder()).ok_or("missing_cleanup_inventory")?;
        let inventory = super::recording_discard::Inventory::capture(folder, &reference.session_id)?;
        let intent = DiscardIntent { session: reference.clone(), operation_id: operation.clone(), inventory,
            writers_stopped: false, native_artifacts: false, meeting_db: false, native_recovery: false, indexeddb_recovery: false };
        // The durable commit precedes stopping/deletion. A failed commit keeps
        // capture inventory, terminal identity and the occupied slot for retry.
        Repo::insert(pool, &intent).await?;
        pending.push(intent);
    }
    let mut intent = pending.into_iter().find(|i| i.operation_id == operation).ok_or("missing_discard_intent")?;
    restore_discard(&intent)?;
    if !intent.writers_stopped {
        if SESSION.lock().unwrap().discard_writer_unproven() { return Err("transcription_writer_unproven_until_restart".into()); }
        let _engine = super::common::acquire_engine_lifecycle_lock().await;
        let _stopping = StoppingGuard::new()?;
        let manager = RECORDING_MANAGER.lock().unwrap().take();
        if let Some(mut manager) = manager {
            if let Err(error) = manager.stop_for_discard(drain_timeout).await {
                *RECORDING_MANAGER.lock().unwrap() = Some(manager);
                return Err(error);
            }
            *RECORDING_MANAGER.lock().unwrap() = Some(manager);
        }
        let worker = TRANSCRIPTION_TASK.lock().unwrap().take();
        if let Some(mut worker) = worker {
            match tokio::time::timeout(drain_timeout, &mut worker).await {
                Ok(Ok(_)) => {}, // Normal return joins every child, including transcription errors.
                Ok(Err(_)) => {
                    // Outer cancellation/panic can detach children. No handle on
                    // retry is not a drain proof; only a new process can clear it.
                    SESSION.lock().unwrap().mark_discard_writer_unproven();
                    return Err("transcription_writer_unproven_until_restart".into());
                }
                Err(_) => { *TRANSCRIPTION_TASK.lock().unwrap() = Some(worker); return Err("transcription_writer_pending".into()); }
            }
        }
        // A restart has no live writers from the previous process. If a manager
        // exists, both pipeline/accumulation and transcription joined above.
        Repo::proof(pool, &operation, "writers_stopped").await?;
        intent.writers_stopped = true;
    }
    IS_RECORDING.store(false, Ordering::SeqCst);
    RECORDING_MANAGER.lock().unwrap().take();
    RECORDING_ENGINE.lock().unwrap().take();
    if !intent.native_artifacts {
        intent.inventory.remove_payload(&reference.session_id)?;
        Repo::proof(pool, &operation, "native_artifacts").await?;
        intent.native_artifacts = true;
    }
    if !intent.meeting_db {
        Repo::delete_meeting(pool, &reference.session_id).await?;
        Repo::proof(pool, &operation, "meeting_db").await?;
        intent.meeting_db = true;
    }
    if !intent.native_recovery {
        intent.inventory.remove_recovery(&reference.session_id)?;
        Repo::proof(pool, &operation, "native_recovery").await?;
        intent.native_recovery = true;
    }
    restore_discard(&intent)?;
    if Repo::complete(pool, &operation).await? {
        SESSION.lock().unwrap().terminal(&reference, "discarded");
    }
    if !cfg!(test) { crate::tray::update_tray_menu(app); }
    Ok(())
}

// Simple recording state tracking
static RECORDING_ENGINE: Mutex<Option<transcription::TranscriptionEngine>> = Mutex::new(None);

static IS_RECORDING: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
static START_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(target_os = "linux")]
static START_CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// True for the whole `stop_recording` tail (manager taken -> `recording-stopped`
/// emitted). `IS_RECORDING` must stay true through the tail — the frontend polls
/// it to keep the stop UI up — so the mic-disconnect fallback checks this flag
/// too, otherwise a fallback queued before Stop retries against a taken manager
/// and surfaces a spurious "Microphone fallback failed" toast.
static IS_RECORDING_STOPPING: AtomicBool = AtomicBool::new(false);

/// Recording is live and not being torn down — the only state in which the
/// mic-disconnect fallback should run or report.
fn recording_live() -> bool {
    IS_RECORDING.load(Ordering::SeqCst) && !IS_RECORDING_STOPPING.load(Ordering::SeqCst)
}

/// Recording is live AND the global manager is still the session `s` belongs to.
/// Used by the mic-disconnect fallback to refuse acting on a *later* recording
/// after a Stop/Start swapped the manager out from under an in-flight task.
///
/// NOTE: this locks `RECORDING_MANAGER`. Never call it while already holding
/// that lock (e.g. inside a `RECORDING_MANAGER.lock()` scope) — the std Mutex
/// is non-reentrant and it would self-deadlock. All current callers invoke it
/// outside any held lock; keep it that way.
fn session_live(s: &Arc<super::RecordingState>) -> bool {
    recording_live()
        && s.is_recording()
        && RECORDING_MANAGER
            .lock()
            .unwrap()
            .as_ref()
            .map_or(false, |m| Arc::ptr_eq(m.get_state(), s))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopOutcome {
    Stopped,
    AlreadyStopping,
    NotActive,
}

// Only the admitted owner clears the flag, including on error or task cancellation.
#[derive(Debug)]
struct StoppingGuard<'a>(&'a AtomicBool);
impl StoppingGuard<'static> {
    fn new() -> Result<Self, String> {
        IS_RECORDING_STOPPING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| "Recording stop already in progress".to_string())?;
        Ok(Self(&IS_RECORDING_STOPPING))
    }
}

impl Drop for StoppingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

// Called under the manager lock: session validation and ownership must precede removal.
fn take_for_stop<'a, T>(
    manager: &mut Option<T>,
    stopping: &'a AtomicBool,
    active: bool,
    matches_session: impl FnOnce(&T) -> bool,
) -> Result<Result<(T, StoppingGuard<'a>), StopOutcome>, String> {
    if manager.as_ref().is_some_and(|m| !matches_session(m)) {
        return Ok(Err(StopOutcome::NotActive));
    }
    if stopping.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return Ok(Err(StopOutcome::AlreadyStopping));
    }
    let guard = StoppingGuard(stopping);
    if !active {
        return Ok(Err(StopOutcome::NotActive));
    }
    let manager = manager.take().ok_or("Active recording has no recording manager")?;
    Ok(Ok((manager, guard)))
}

// Retry/panic keeps identity reserved; a completed native tail releases only its own ref.
// A successful native save keeps the reservation until a proven DB acknowledgement.
struct SessionStop {
    reference: Option<super::recording_session::SessionRef>,
    terminal: bool,
}
impl Drop for SessionStop {
    fn drop(&mut self) {
        let mut lifecycle = SESSION.lock().unwrap();
        if let Some(reference) = &self.reference {
            if self.terminal {
                lifecycle.terminal(reference, "failed_terminal");
            } else if lifecycle.matches(reference) {
                lifecycle.retry();
            }
        }
    }
}

/// Shared start-path finalize. Both start commands MUST call this so a new
/// start path can't silently ship with a per-session flag left unreset (e.g.
/// the mic-recovery budget already exhausted).
fn finalize_recording_start() {
    info!("🔍 Setting IS_RECORDING to true and resetting SPEECH_DETECTED_EMITTED");
    IS_RECORDING.store(true, Ordering::SeqCst);
    MIC_FALLBACK_FAILED_ATTEMPTS.store(0, Ordering::SeqCst); // fresh mic-recovery budget per session
    reset_speech_detected_flag(); // reset speech-detected emit latch for the new session
}

// Global recording manager and transcription task to keep them alive during recording
static RECORDING_MANAGER: Mutex<Option<RecordingManager>> = Mutex::new(None);
static TRANSCRIPTION_TASK: Mutex<Option<JoinHandle<Result<(), String>>>> = Mutex::new(None);

// Listener ID for proper cleanup - prevents microphone from staying active after recording stops

const TRANSCRIPTION_RUNTIME_START_ERROR_CODE: &str = "TRANSCRIPTION_RUNTIME_INITIALIZATION_FAILED";
const TRANSCRIPTION_RUNTIME_USER_MESSAGE: &str = "Speech recognition could not initialize. Restart Meetily. If the problem continues, repair or reinstall the app.";

// ============================================================================
// PUBLIC TYPES
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct RecordingArgs {
    pub save_path: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct TranscriptionStatus {
    pub chunks_in_queue: usize,
    pub is_processing: bool,
    pub last_activity_ms: u64,
}

fn map_recording_start_error<R: Runtime>(app: &AppHandle<R>, error: RecordingStartError) -> String {
    crate::tray::update_tray_menu(app);

    match error {
        RecordingStartError::TranscriptionRuntime(source) => {
            error!("Failed to initialize speech recognition: {source:#}");
            let error = RecordingStartError::TranscriptionRuntime(source);
            if let Err(emit_error) = app.emit(
                "transcription-error",
                serde_json::json!({
                    "error": error.to_string(),
                    "userMessage": TRANSCRIPTION_RUNTIME_USER_MESSAGE,
                    "actionable": false,
                    "phase": "startup"
                }),
            ) {
                error!("Failed to emit transcription runtime startup error: {emit_error}");
            }
            TRANSCRIPTION_RUNTIME_START_ERROR_CODE.to_string()
        }
        RecordingStartError::Other(error) => format!("Failed to start recording: {error}"),
    }
}

// ============================================================================
// DEVICE RESOLUTION
// ============================================================================

/// Resolve the microphone to record with: requested device (if it actually
/// enumerates) → system default → none (system-audio-only recording).
///
/// The device picker has no "no microphone" option: choosing "Default
/// Microphone" sends `None`, so `None` here means "use the system default",
/// NOT "record without a mic". A specifically-requested mic that isn't in
/// cpal's current enumeration (a stale saved device, or a Continuity
/// "iPhone Microphone" that isn't available right now) is downgraded to the
/// system default — the same `default_input_device()` helper the
/// mid-recording disconnect path uses — so start never hard-fails with
/// "Device not found".
///
/// Emits at most one event per call:
/// - `mic-device-switched` — a specific mic was requested but unavailable,
///   and we fell back to the default (reuses the existing frontend listener).
/// - `mic-unavailable` — no usable mic at all; recording proceeds with
///   system audio only. If system audio is also unavailable, start_streams'
///   own guard reports it.
/// Resolving `None` to the default is the user's actual choice, so it's silent.
///
/// ponytail: sync pre-flight substitution (matches Pro), not catch-and-retry —
/// stream.rs keeps its hard-fail as the last line of defense. cpal calls
/// block briefly either way.
fn explicit_microphone_fallback(requested: Option<&str>, actual: &super::AudioDevice) -> bool {
    requested.is_some_and(|name| actual.identity_ambiguous || name.trim_end_matches(" (input)") != actual.name)
}

fn resolve_mic_or_default<R: Runtime>(
    app: &AppHandle<R>,
    requested_name: Option<&str>,
) -> Option<Arc<super::AudioDevice>> {
    #[cfg(windows)]
    {
        return match super::devices::platform::windows::resolve_input(requested_name) {
            Ok(device) => {
                if explicit_microphone_fallback(requested_name, &device) {
                    warn!("Requested microphone unavailable or ambiguous; using resolved default microphone");
                    let _ = app.emit("mic-device-switched", serde_json::json!({"device_name":device.name}));
                }
                Some(Arc::new(device))
            },
            Err(_) => { let _ = app.emit("mic-unavailable", serde_json::json!({})); None }
        };
    }
    #[cfg(not(windows))]
    {
    let requested_specific = requested_name.is_some();

    match choose_microphone(requested_name, microphone_enumerated, default_input_device) {
        MicChoice::Requested(device) => {
            info!("✅ Using requested microphone: '{}'", device.name);
            Some(Arc::new(device))
        }
        MicChoice::Default(device) => {
            info!("✅ Using default microphone: '{}'", device.name);
            if requested_specific && !cfg!(target_os = "linux") {
                // Tell the user their selected mic wasn't available and which
                // mic is actually recording. Reuses the mic-device-switched
                // listener the disconnect path wires up.
                let _ = app.emit(
                    "mic-device-switched",
                    serde_json::json!({ "device_name": device.name, "device_label": device.label.clone().unwrap_or_else(|| super::devices::device_label(&device.name)) }),
                );
            }
            Some(Arc::new(device))
        }
        MicChoice::Unavailable(e) => {
            warn!("❌ No microphone available: {} — recording system audio only", e);
            let _ = app.emit("mic-unavailable", serde_json::json!({}));
            None
        }
    }
    }
}

enum MicChoice {
    Requested(super::AudioDevice),
    Default(super::AudioDevice),
    Unavailable(anyhow::Error),
}

/// Pure decision core of `resolve_mic_or_default`. The requested value is the
/// exact device ID the picker sent (or the saved preference), never a
/// "<name> (input)" form.
fn choose_microphone(
    requested_id: Option<&str>,
    is_enumerated: impl FnOnce(&super::AudioDevice) -> bool,
    default_device: impl FnOnce() -> Result<super::AudioDevice>,
) -> MicChoice {
    if let Some(id) = requested_id {
        match device_from_id(id, DeviceType::Input) {
            Ok(device) => {
                if is_enumerated(&device) {
                    return MicChoice::Requested(device);
                }
                warn!(
                    "⚠️ Requested mic '{}' not enumerated — falling back to system default",
                    device.name
                );
            }
            Err(e) => {
                warn!(
                    "⚠️ Requested mic '{}' not available: {} — falling back to system default",
                    id, e
                );
            }
        }
    }

    match default_device() {
        Ok(device) => MicChoice::Default(device),
        Err(e) => MicChoice::Unavailable(e),
    }
}

fn microphone_enumerated(device: &super::AudioDevice) -> bool {
    use cpal::traits::{DeviceTrait, HostTrait};

    let cpal_has = || {
        #[cfg(target_os = "linux")]
        let _guard = super::devices::platform::linux::ALSA_GLOBAL_LOCK
            .lock().unwrap_or_else(|e| e.into_inner());
        cpal::default_host()
            .input_devices()
            .map(|mut it| it.any(|d| d.name().map(|n| n == device.name).unwrap_or(false)))
            .unwrap_or(false)
    };

    #[cfg(target_os = "linux")]
    {
        match super::capture::list_pulse_sources() {
            Ok(sources) => sources.iter().any(|s| s.source_name == device.name),
            // Unknown inventory is not evidence the selected mic disappeared; native open validates the ID.
            Err(e) if e.is::<PulseListError>() => true,
            Err(_) => cpal_has(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        cpal_has()
    }
}

/// System-audio analog of `resolve_mic_or_default`: `Some(id)` -> that exact
/// device; `None` ("Default System Audio" in the UI) -> default output. Returns
/// `None` only when no output device exists — system audio is optional,
/// mic-only recording proceeds.
///
/// ponytail: no cpal enumeration check (unlike the mic helper) — Linux system
/// devices are Pulse/ALSA monitor *inputs* tagged Output, so output_devices()
/// would false-negative them. stream.rs still hard-fails on a missing device.
fn resolve_system_for_start<R: Runtime>(app: &AppHandle<R>, requested: Option<&str>) -> Option<Arc<super::AudioDevice>> {
    #[cfg(not(target_os = "linux"))]
    { let _ = app; resolve_system_or_default(requested) }
    #[cfg(target_os = "linux")]
    {
        if let Some(id) = requested {
            if super::capture::find_sink_by_name(id).is_ok() {
                return Some(Arc::new(super::AudioDevice::new(id.into(), DeviceType::Output)));
            }
        }
        match default_output_device() {
            Ok(device) => {
                // Success is announced only after the capture worker is ready.
                Some(Arc::new(device))
            }
            Err(e) => {
                let _ = app.emit("linux-audio-notice", serde_json::json!({"error": true, "message": e.to_string()}));
                None
            }
        }
    }
}

#[cfg(target_os = "linux")]
async fn resolve_linux_devices_for_start<R: Runtime>(
    app: &AppHandle<R>, mic: Option<&str>, system: Option<&str>,
) -> Result<(Option<Arc<AudioDevice>>, Option<Arc<AudioDevice>>), String> {
    let (app, mic, system) = (app.clone(), mic.map(str::to_owned), system.map(str::to_owned));
    linux_device_query(move || Ok((
        resolve_mic_or_default(&app, mic.as_deref()),
        resolve_system_for_start(&app, system.as_deref()),
    ))).await.map_err(|e| e.to_string())
}

#[cfg(target_os = "linux")]
async fn linux_default_device(microphone: bool) -> Result<AudioDevice> {
    linux_device_query(move || if microphone { default_input_device() } else { default_output_device() }).await
}

fn resolve_system_or_default(requested_id: Option<&str>) -> Option<Arc<super::AudioDevice>> {
    choose_system(requested_id, default_output_device).map(Arc::new)
}

fn choose_system(
    requested_id: Option<&str>,
    default_device: impl FnOnce() -> Result<super::AudioDevice>,
) -> Option<super::AudioDevice> {
    if let Some(id) = requested_id {
        match device_from_id(id, DeviceType::Output) {
            Ok(device) => {
                info!("✅ Using requested system audio: '{}'", device.name);
                return Some(device);
            }
            Err(e) => warn!(
                "⚠️ Requested system audio '{}' not available: {} — falling back to system default",
                id, e
            ),
        }
    }

    match default_device() {
        Ok(device) => {
            info!("✅ Using default system audio: '{}'", device.name);
            Some(device)
        }
        Err(e) => {
            warn!(
                "⚠️ No system audio available: {} — recording will continue with microphone only",
                e
            );
            None
        }
    }
}

/// Wake idle audio hardware before checking microphone callbacks, and finish
/// validation before creating any recording resources.
#[cfg(target_os = "macos")]
async fn prepare_audio_for_recording(
    system_device: Option<&super::AudioDevice>,
) -> Result<(), String> {
    use cpal::traits::{DeviceTrait, HostTrait};

    let wake_name = system_device.map(|s| s.name.clone()).or_else(|| {
        cpal::default_host()
            .default_output_device()
            .and_then(|d| d.name().ok())
    });
    if let Some(name) = wake_name {
        if let Err(e) = super::recording_manager::wake_audio_connection(&name).await {
            warn!("[AUDIO_WAKE] Wake failed: {} — proceeding anyway", e);
        }
    }

    if let Err(e) = super::devices::verify_microphone_access().await {
        error!("Microphone access verification failed: {}", e);
        return Err(format!("Microphone access required: {}", e));
    }
    Ok(())
}

// ============================================================================
// RECORDING COMMANDS
// ============================================================================

/// Start recording with default devices
pub async fn start_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    start_recording_with_meeting_name(app, None).await
}

/// Start recording with default devices and optional meeting name
pub async fn start_recording_with_meeting_name<R: Runtime>(
    app: AppHandle<R>,
    meeting_name: Option<String>,
) -> Result<(), String> {
    start_recording_with_meeting_name_native(
        app,
        meeting_name,
        super::recording_session::StartRoute::OrdinaryUi,
    )
    .await
}

/// Trusted native route only. This function is deliberately not a Tauri command.
pub(crate) async fn start_recording_with_meeting_name_native<R: Runtime>(
    app: AppHandle<R>,
    meeting_name: Option<String>,
    route: super::recording_session::StartRoute,
) -> Result<(), String> {
    start_recording_native_checked(app, meeting_name, route, |_| Ok(())).await
}

pub(crate) async fn start_recording_native_checked<R: Runtime>(
    app: AppHandle<R>, meeting_name: Option<String>, route: super::recording_session::StartRoute,
    check: impl FnOnce(&super::recording_session::Snapshot) -> Result<(), String> + Send,
) -> Result<(), String> {
    start_recording_native_checked_with_mic(app, meeting_name, route, None, check, None).await.map(|_| ())
}

pub(crate) type CaptureAuthority = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;
pub(crate) async fn prepare_with_capture_authority<F: std::future::Future>(preparation: F, authority: Option<&CaptureAuthority>) -> Result<F::Output, String> {
    let prepared = preparation.await;
    if let Some(check) = authority { check()?; }
    Ok(prepared)
}

pub(crate) async fn start_recording_native_checked_with_mic<R: Runtime>(
    app: AppHandle<R>, meeting_name: Option<String>, route: super::recording_session::StartRoute,
    pinned_microphone: Option<Arc<super::AudioDevice>>,
    check: impl FnOnce(&super::recording_session::Snapshot) -> Result<(), String> + Send,
    capture_authority: Option<CaptureAuthority>,
) -> Result<super::recording_session::SessionRef, String> {
    info!(
        "Starting recording with default devices; meeting_name_configured={}",
        meeting_name.is_some()
    );

    #[cfg(target_os = "linux")]
    let start_generation = START_GENERATION.load(Ordering::SeqCst);
    autorecord_reconcile_cleanup_v1(app.clone()).await?;
    install_speech_emitter(&app);
    let mut reservation = StartReservation::new_checked(route, check)?;
    let engine_lifecycle_guard = super::common::acquire_engine_lifecycle_lock().await;
    #[cfg(target_os = "linux")]
    if START_GENERATION.load(Ordering::SeqCst) != start_generation { return Err("Recording startup cancelled".into()); }

    // Check if already recording
    let current_recording_state = IS_RECORDING.load(Ordering::SeqCst);
    info!("🔍 IS_RECORDING state check: {}", current_recording_state);
    if current_recording_state || IS_RECORDING_STOPPING.load(Ordering::SeqCst) {
        return Err("Recording already in progress".to_string());
    }

    if let Err(error) = crate::ensure_onnx_runtime_available() {
        return Err(map_recording_start_error(
            &app,
            RecordingStartError::TranscriptionRuntime(error),
        ));
    }

    // Validate that transcription models are available before starting recording
    info!("🔍 Validating transcription model availability before starting recording...");
    let prepared = prepare_with_capture_authority(transcription::engine::prepare_live_engine(&app), capture_authority.as_ref()).await?;
    if let Err(validation_error) = &prepared {
        error!("Model validation failed: {}", validation_error);

        // Emit error event for frontend - actionable: false to show toast instead of modal
        // (download progress is already shown in top-right toast)
        let _ = app.emit(
            "transcription-error",
            serde_json::json!({
                "error": validation_error,
                "userMessage": format!("Recording cannot start: {}", validation_error),
                "actionable": false,
                "phase": "startup"
            }),
        );

        return Err(validation_error.clone());
    }
    let (engine, language) = prepared?;
    info!("✅ Transcription model validation passed");

    // Notify frontend that startup has begun (surfaces STARTING state)
    app.emit(
        "recording-starting",
        serde_json::json!({
            "message": "Recording initialization started"
        }),
    )
    .map_err(|e| e.to_string())?;

    // Load recording preferences to get auto_save AND device preferences
    let (auto_save, preferred_mic_name, preferred_system_name) =
        match super::recording_preferences::load_recording_preferences(&app).await {
            Ok(prefs) => {
                info!("Loaded recording preferences; auto_save={}",
                      prefs.auto_save);
                let (mic, system) = prefs.start_device_selection(
                    prefs.preferred_mic_device.clone(),
                    prefs.preferred_system_device.clone(),
                    cfg!(target_os = "linux"),
                )?;
                (prefs.auto_save, mic, system)
            }
            Err(e) => {
                return Err(format!("Failed to load recording preferences: {}", e));
            }
        };

    #[cfg(target_os = "linux")]
    let (microphone_device, system_device) = resolve_linux_devices_for_start(&app, preferred_mic_name.as_deref(), preferred_system_name.as_deref()).await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let microphone_device = pinned_microphone.or_else(|| resolve_mic_or_default(&app, preferred_mic_name.as_deref()));

    #[cfg(not(target_os = "linux"))]
    let system_device = resolve_system_for_start(&app, preferred_system_name.as_deref());

    #[cfg(target_os = "macos")]
    prepare_audio_for_recording(system_device.as_deref()).await?;

    #[cfg(target_os = "macos")]
    let microphone_device = resolve_mic_or_default(&app, preferred_mic_name.as_deref());

    // Async-first approach - no more blocking operations!
    info!("🚀 Starting async recording initialization");

    // Create new recording manager only after startup validation succeeds
    let mut manager = RecordingManager::new();

    // Always ensure a meeting name is set so incremental saver initializes
    let effective_meeting_name = meeting_name.clone().unwrap_or_else(|| {
        // Example: Meeting 2025-10-03_08-25-23
        let now = chrono::Local::now();
        format!("Meeting {}", now.format("%Y-%m-%d_%H-%M-%S"))
    });
    manager.set_meeting_name(Some(effective_meeting_name));
    manager.set_session_key(reservation.0.as_ref().unwrap().session_id.clone());

    #[cfg(target_os = "linux")]
    {
        let cancel = Arc::new(AtomicBool::new(START_GENERATION.load(Ordering::SeqCst) != start_generation));
        *START_CANCEL.lock().unwrap() = Some(cancel.clone());
        *manager.get_state().capture_cancel.lock().unwrap() = cancel;
    }
    // Set up error callback
    let app_for_error = app.clone();
    manager.set_error_callback(move |error| {
        let _ = app_for_error.emit("recording-error", error.user_message());
        #[cfg(target_os = "linux")]
        let _ = app_for_error.emit("linux-audio-notice", serde_json::json!({"error": true, "message": error.user_message()}));
    });

    // Start recording with resolved devices (replaces start_recording_with_defaults_and_auto_save call)
    if let Some(check) = &capture_authority { check()?; }
    let transcription_receiver = manager
        .start_recording_authorized(microphone_device, system_device, auto_save, capture_authority)
        .await
        .map_err(|error| map_recording_start_error(&app, error))?;

    #[cfg(target_os = "linux")]
    if START_GENERATION.load(Ordering::SeqCst) != start_generation {
        manager.cleanup_without_save().await;
        return Err("Recording startup cancelled".into());
    }
    #[cfg(target_os = "linux")]
    if let (Some(requested), Some(active)) = (preferred_system_name.as_deref(), manager.get_state().get_system_device()) {
        if requested != active.name {
            let _ = app.emit("linux-audio-notice", serde_json::json!({"error": false, "message": format!("System audio switched to {} for this meeting.", super::devices::device_label(&active.name))}));
        }
    }
    #[cfg(target_os = "linux")]
    if let (Some(requested), Some(active)) = (preferred_mic_name.as_deref(), manager.get_state().get_microphone_device()) {
        if requested != active.name {
            let _ = app.emit("mic-device-switched", serde_json::json!({"device_name": active.name, "device_label": super::devices::device_label(&active.name)}));
        }
    }
    // Take the device event receiver BEFORE storing manager globally.
    // A background task will process device events (hot-swap) without frontend polling.
    let device_event_receiver = manager.take_device_event_receiver();
    let session = manager.get_state().clone();

    let provider = match &engine {
        transcription::TranscriptionEngine::Provider(_) => "gigaam",
        transcription::TranscriptionEngine::Parakeet(_) => "parakeet",
        transcription::TranscriptionEngine::Whisper(_) => "localWhisper",
    };
    manager.set_transcription_identity(
        provider.to_string(),
        engine.get_current_model().await.unwrap_or_default(),
        language.clone(),
    );
    let sink = manager.transcript_sink();
    *RECORDING_ENGINE.lock().unwrap() = Some(engine.clone());

    // Store the manager globally to keep it alive
    {
        let mut global_manager = RECORDING_MANAGER.lock().unwrap();
        *global_manager = Some(manager);
    }

    // Spawn background device event processor (mic-disconnect fallback).
    if let Some(receiver) = device_event_receiver {
        spawn_device_event_processor(app.clone(), receiver, session, (preferred_mic_name.is_none(), preferred_system_name.is_none()));
    }

    // Flip recording live + reset per-session flags (speech-detected latch,
    // mic-recovery budget). Shared with the other start path — see helper.
    finalize_recording_start();
    let accepted_session = reservation.0.as_ref().unwrap().clone();
    reservation.confirm();

    // Start optimized parallel transcription task and store handle
    let task_handle = transcription::start_transcription_task(
        app.clone(),
        transcription_receiver,
        engine,
        language,
        sink,
    );
    {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        *global_task = Some(task_handle);
    }
    drop(engine_lifecycle_guard);

    // Emit success event
    app.emit(
        "recording-started",
        serde_json::json!({
            "message": "Recording started successfully with parallel processing",
            "session": SESSION.lock().unwrap().reference(),
            "devices": ["Default Microphone", "Default System Audio"],
            "workers": 3
        }),
    )
    .map_err(|e| e.to_string())?;

    // Update tray menu to reflect recording state
    if !cfg!(test) {
        crate::tray::update_tray_menu(&app);
    }

    info!("✅ Recording started successfully with async-first approach");

    Ok(accepted_session)
}

/// Start recording with specific devices
pub async fn start_recording_with_devices<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
) -> Result<(), String> {
    start_recording_with_devices_and_meeting(app, mic_device_name, system_device_name, None).await
}

/// Start recording with specific devices and optional meeting name
pub async fn start_recording_with_devices_and_meeting<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
    meeting_name: Option<String>,
) -> Result<(), String> {
    start_recording_with_devices_native(
        app,
        mic_device_name,
        system_device_name,
        meeting_name,
        super::recording_session::StartRoute::OrdinaryUi,
    )
    .await
}

/// Native producers choose origin via a trusted route, never webview arguments.
pub(crate) async fn start_recording_with_devices_native<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
    meeting_name: Option<String>,
    route: super::recording_session::StartRoute,
) -> Result<(), String> {
    info!(
        "Starting recording with specific devices; microphone_configured={}, system_audio_configured={}, meeting_name_configured={}",
        mic_device_name.is_some(),
        system_device_name.is_some(),
        meeting_name.is_some()
    );

    #[cfg(target_os = "linux")]
    let start_generation = START_GENERATION.load(Ordering::SeqCst);
    autorecord_reconcile_cleanup_v1(app.clone()).await?;
    install_speech_emitter(&app);
    let mut reservation = StartReservation::new(route)?;
    let engine_lifecycle_guard = super::common::acquire_engine_lifecycle_lock().await;
    #[cfg(target_os = "linux")]
    if START_GENERATION.load(Ordering::SeqCst) != start_generation { return Err("Recording startup cancelled".into()); }

    // Check if already recording
    let current_recording_state = IS_RECORDING.load(Ordering::SeqCst);
    info!("🔍 IS_RECORDING state check: {}", current_recording_state);
    if current_recording_state || IS_RECORDING_STOPPING.load(Ordering::SeqCst) {
        return Err("Recording already in progress".to_string());
    }

    if let Err(error) = crate::ensure_onnx_runtime_available() {
        return Err(map_recording_start_error(
            &app,
            RecordingStartError::TranscriptionRuntime(error),
        ));
    }

    // Validate that transcription models are available before starting recording
    info!("🔍 Validating transcription model availability before starting recording...");
    let prepared = transcription::engine::prepare_live_engine(&app).await;
    if let Err(validation_error) = &prepared {
        error!("Model validation failed: {}", validation_error);

        // Emit error event for frontend - actionable: false to show toast instead of modal
        // (download progress is already shown in top-right toast)
        let _ = app.emit(
            "transcription-error",
            serde_json::json!({
                "error": validation_error,
                "userMessage": format!("Recording cannot start: {}", validation_error),
                "actionable": false,
                "phase": "startup"
            }),
        );

        return Err(validation_error.clone());
    }
    let (engine, language) = prepared?;
    info!("✅ Transcription model validation passed");

    // Notify frontend that startup has begun (surfaces STARTING state)
    app.emit(
        "recording-starting",
        serde_json::json!({
            "message": "Recording initialization started"
        }),
    )
    .map_err(|e| e.to_string())?;

    let prefs = super::recording_preferences::load_recording_preferences(&app).await
        .map_err(|e| format!("Failed to load recording preferences: {}", e))?;
    let (mic_device_name, system_device_name) = super::recording_preferences::resolve_start_devices(&prefs, mic_device_name, system_device_name).await?;
    let auto_save = prefs.auto_save;

    #[cfg(target_os = "linux")]
    let (mic_device, system_device) = resolve_linux_devices_for_start(&app, mic_device_name.as_deref(), system_device_name.as_deref()).await?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let mic_device = resolve_mic_or_default(&app, mic_device_name.as_deref());

    #[cfg(not(target_os = "linux"))]
    let system_device = resolve_system_for_start(&app, system_device_name.as_deref());

    #[cfg(target_os = "macos")]
    prepare_audio_for_recording(system_device.as_deref()).await?;

    #[cfg(target_os = "macos")]
    let mic_device = resolve_mic_or_default(&app, mic_device_name.as_deref());

    // Async-first approach for custom devices - no more blocking operations!
    info!("🚀 Starting async recording initialization with custom devices");

    // Create new recording manager
    let mut manager = RecordingManager::new();

    // Always ensure a meeting name is set so incremental saver initializes
    let effective_meeting_name = meeting_name.clone().unwrap_or_else(|| {
        let now = chrono::Local::now();
        format!("Meeting {}", now.format("%Y-%m-%d_%H-%M-%S"))
    });
    manager.set_meeting_name(Some(effective_meeting_name));
    manager.set_session_key(reservation.0.as_ref().unwrap().session_id.clone());

    #[cfg(target_os = "linux")]
    {
        let cancel = Arc::new(AtomicBool::new(START_GENERATION.load(Ordering::SeqCst) != start_generation));
        *START_CANCEL.lock().unwrap() = Some(cancel.clone());
        *manager.get_state().capture_cancel.lock().unwrap() = cancel;
    }
    // Set up error callback
    let app_for_error = app.clone();
    manager.set_error_callback(move |error| {
        let _ = app_for_error.emit("recording-error", error.user_message());
        #[cfg(target_os = "linux")]
        let _ = app_for_error.emit("linux-audio-notice", serde_json::json!({"error": true, "message": error.user_message()}));
    });

    // Start recording with specified devices and auto_save setting
    let transcription_receiver = manager
        .start_recording(mic_device, system_device, auto_save)
        .await
        .map_err(|error| map_recording_start_error(&app, error))?;

    #[cfg(target_os = "linux")]
    if START_GENERATION.load(Ordering::SeqCst) != start_generation {
        manager.cleanup_without_save().await;
        return Err("Recording startup cancelled".into());
    }
    #[cfg(target_os = "linux")]
    if let (Some(requested), Some(active)) = (system_device_name.as_deref(), manager.get_state().get_system_device()) {
        if requested != active.name {
            let _ = app.emit("linux-audio-notice", serde_json::json!({"error": false, "message": format!("System audio switched to {} for this meeting.", super::devices::device_label(&active.name))}));
        }
    }
    #[cfg(target_os = "linux")]
    if let (Some(requested), Some(active)) = (mic_device_name.as_deref(), manager.get_state().get_microphone_device()) {
        if requested != active.name {
            let _ = app.emit("mic-device-switched", serde_json::json!({"device_name": active.name, "device_label": super::devices::device_label(&active.name)}));
        }
    }
    // Take the device event receiver BEFORE storing manager globally.
    // A background task will process device events (hot-swap) without frontend polling.
    let device_event_receiver = manager.take_device_event_receiver();
    let session = manager.get_state().clone();

    let provider = match &engine {
        transcription::TranscriptionEngine::Provider(_) => "gigaam",
        transcription::TranscriptionEngine::Parakeet(_) => "parakeet",
        transcription::TranscriptionEngine::Whisper(_) => "localWhisper",
    };
    manager.set_transcription_identity(
        provider.to_string(),
        engine.get_current_model().await.unwrap_or_default(),
        language.clone(),
    );
    let sink = manager.transcript_sink();
    *RECORDING_ENGINE.lock().unwrap() = Some(engine.clone());

    // Store the manager globally to keep it alive
    {
        let mut global_manager = RECORDING_MANAGER.lock().unwrap();
        *global_manager = Some(manager);
    }

    // Spawn background device event processor (mic-disconnect fallback).
    if let Some(receiver) = device_event_receiver {
        spawn_device_event_processor(app.clone(), receiver, session, (mic_device_name.is_none(), system_device_name.is_none()));
    }

    // Flip recording live + reset per-session flags (speech-detected latch,
    // mic-recovery budget). Shared with the other start path — see helper.
    finalize_recording_start();
    reservation.confirm();

    // Start optimized parallel transcription task and store handle
    let task_handle = transcription::start_transcription_task(
        app.clone(),
        transcription_receiver,
        engine,
        language,
        sink,
    );
    {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        *global_task = Some(task_handle);
    }
    drop(engine_lifecycle_guard);

    // Emit success event
    app.emit(
        "recording-started",
        serde_json::json!({
            "message": "Recording started with custom devices and parallel processing",
            "session": SESSION.lock().unwrap().reference(),
            "devices": [
                mic_device_name.unwrap_or_else(|| "Default Microphone".to_string()),
                system_device_name.unwrap_or_else(|| "Default System Audio".to_string())
            ],
            "workers": 3
        }),
    )
    .map_err(|e| e.to_string())?;

    // Update tray menu to reflect recording state
    if !cfg!(test) {
        crate::tray::update_tray_menu(&app);
    }

    info!("✅ Recording started with custom devices using async-first approach");

    Ok(())
}

fn emit_pending_stop_error<R: Runtime>(app: &AppHandle<R>, error: &str) {
    let provider = RECORDING_ENGINE
        .lock()
        .unwrap()
        .as_ref()
        .map(|engine| match engine {
            transcription::TranscriptionEngine::Provider(_) => "gigaam",
            transcription::TranscriptionEngine::Parakeet(_) => "parakeet",
            transcription::TranscriptionEngine::Whisper(_) => "localWhisper",
        });
    let _ = app.emit(
        "transcription-error",
        serde_json::json!({
            "error": error, "userMessage": error, "provider": provider,
            "phase": "shutdown", "actionable": false,
        }),
    );
}

/// Stop recording with optimized graceful shutdown ensuring NO transcript chunks are lost
pub async fn stop_recording<R: Runtime>(
    app: AppHandle<R>,
    args: RecordingArgs,
) -> Result<StopOutcome, String> {
    stop_recording_for_session(app, args, None).await
}

#[cfg(test)]
async fn stop_recording_with_timeout<R: Runtime>(
    app: AppHandle<R>, args: RecordingArgs, drain_timeout: std::time::Duration,
) -> Result<(), String> {
    stop_recording_expected(app, args, drain_timeout, None).await
}

/// Native callers use a session reference to avoid stopping a later recording.
pub async fn stop_recording_expected<R: Runtime>(
    app: AppHandle<R>,
    args: RecordingArgs,
    drain_timeout: std::time::Duration,
    expected: Option<super::recording_session::ExpectedSession>,
) -> Result<(), String> {
    stop_recording_expected_checked(app, args, drain_timeout, expected, || Ok(())).await
}

pub(crate) async fn stop_recording_expected_checked<R: Runtime>(
    app: AppHandle<R>, args: RecordingArgs, drain_timeout: std::time::Duration,
    expected: Option<super::recording_session::ExpectedSession>,
    check: impl FnOnce() -> Result<(), String> + Send,
) -> Result<(), String> {
    match stop_recording_inner(app, args, drain_timeout, None, expected, check).await? {
        StopOutcome::Stopped => Ok(()),
        StopOutcome::AlreadyStopping => Err("Recording stop already in progress".into()),
        StopOutcome::NotActive => Err("No recording is currently active".into()),
    }
}


async fn stop_recording_for_session<R: Runtime>(
    app: AppHandle<R>,
    _args: RecordingArgs,
    expected_session: Option<&Arc<super::RecordingState>>,
) -> Result<StopOutcome, String> {
    stop_recording_inner(
        app, _args, std::time::Duration::from_secs(600), expected_session, None, || Ok(()),
    ).await
}

async fn stop_recording_inner<R: Runtime>(
    app: AppHandle<R>,
    _args: RecordingArgs,
    drain_timeout: std::time::Duration,
    expected_session: Option<&Arc<super::RecordingState>>,
    expected: Option<super::recording_session::ExpectedSession>,
    check: impl FnOnce() -> Result<(), String> + Send,
) -> Result<StopOutcome, String> {
    // A Linux Stop can cancel capture startup while Start holds the engine lock.
    #[cfg(target_os = "linux")]
    if expected_session.is_none() && expected.is_none() && !IS_RECORDING.load(Ordering::SeqCst) {
        START_GENERATION.fetch_add(1, Ordering::SeqCst);
        if let Some(cancel) = START_CANCEL.lock().unwrap().as_ref() {
            cancel.store(true, Ordering::SeqCst);
        }
    }
    // Return promptly while another Stop owns the finalize tail.
    if IS_RECORDING_STOPPING.load(Ordering::SeqCst) {
        return Ok(StopOutcome::AlreadyStopping);
    }
    let engine_lifecycle_guard = super::common::acquire_engine_lifecycle_lock().await;
    if IS_RECORDING_STOPPING.load(Ordering::SeqCst) {
        return Ok(StopOutcome::AlreadyStopping);
    }
    check()?;
    let (manager_for_cleanup, _stopping_guard, stop_reference) = {
        let mut lifecycle = SESSION.lock().unwrap();
        if let Some(expected) = &expected {
            lifecycle.validate(expected)?;
        }
        if lifecycle.is_discard() {
            return Err("Recording discard is in progress".into());
        }
        let mut manager_slot = RECORDING_MANAGER.lock().unwrap();
        let admission = take_for_stop(
            &mut manager_slot,
            &IS_RECORDING_STOPPING,
            IS_RECORDING.load(Ordering::SeqCst),
            |m| expected_session.map_or(true, |s| Arc::ptr_eq(m.get_state(), s)),
        )?;
        // Manual idle Stop still cancels pending Linux startup; stale automatic Stop must not.
        #[cfg(target_os = "linux")]
        if admission.is_ok() || (expected_session.is_none() && matches!(&admission, Err(StopOutcome::NotActive))) {
            START_GENERATION.fetch_add(1, Ordering::SeqCst);
            if let Some(cancel) = START_CANCEL.lock().unwrap().as_ref() {
                cancel.store(true, Ordering::SeqCst);
            }
        }
        match admission {
            Ok((manager, guard)) => {
                if !lifecycle.stopping() {
                    *manager_slot = Some(manager);
                    return Ok(StopOutcome::AlreadyStopping);
                }
                #[cfg(target_os = "linux")]
                manager.request_capture_finish();
                (Some(manager), guard, lifecycle.reference())
            },
            Err(outcome) => return Ok(outcome),
        }
    };

    // Reservation blocks Start during the tail; don't hold the engine lock while unloading.
    drop(engine_lifecycle_guard);
    let mut session_stop = SessionStop {
        reference: stop_reference,
        terminal: false,
    };

    // Emit shutdown progress to frontend
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "stopping_audio",
            "message": "Stopping audio capture...",
            "progress": 20
        }),
    );

    let stop_result = if let Some(mut manager) = manager_for_cleanup {
        // Use FORCE FLUSH to immediately process all accumulated audio - eliminates 30s delay!
        info!("🚀 Using FORCE FLUSH to eliminate pipeline accumulation delays");
        let result = manager.stop_streams_and_force_flush().await;
        // Store manager back for later cleanup
        let manager_for_cleanup = Some(manager);
        (result, manager_for_cleanup)
    } else {
        warn!("No recording manager found to stop");
        (Ok(()), None)
    };

    let (stop_result, manager_for_cleanup) = stop_result;

    match stop_result {
        Ok(_) => {
            info!("✅ Audio streams stopped successfully - no more chunks will be created");
        }
        Err(e) => {
            error!("❌ Failed to stop audio streams: {}", e);
            #[cfg(target_os = "linux")]
            let _ = app.emit("linux-audio-notice", serde_json::json!({"error": true,
                "message": format!("Some queued audio could not be preserved: {}. Saving the available recording.", e)}));
            #[cfg(not(target_os = "linux"))]
            {
                if let Some(manager) = manager_for_cleanup.as_ref() {
                    manager
                        .transcript_sink()
                        .mark_transcription_failed(e.to_string());
                }
                *RECORDING_MANAGER.lock().unwrap() = manager_for_cleanup;
                let error = format!("Failed to stop audio streams: {}", e);
                emit_pending_stop_error(&app, &error);
                return Err(error); // _stopping_guard clears on return
            }
        }
    }

    // Step 2: Signal transcription workers to finish processing ALL queued chunks
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "processing_transcripts",
            "message": "Processing remaining transcript chunks...",
            "progress": 40
        }),
    );

    // Wait for transcription task with enhanced progress monitoring (NO TIMEOUT - we must process all chunks)
    let transcription_task = {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        global_task.take()
    };

    let mut drain_failure = manager_for_cleanup
        .as_ref()
        .and_then(|manager| manager.transcript_sink().transcription_failure());
    if let Some(mut task_handle) = transcription_task {
        info!("⏳ Waiting for ALL transcription chunks to be processed (no timeout - preserving every chunk)");

        // Enhanced progress monitoring during shutdown
        let progress_app = app.clone();
        let progress_task = tokio::spawn(async move {
            let last_update = std::time::Instant::now();

            loop {
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

                // Emit periodic progress updates during shutdown
                let elapsed = last_update.elapsed().as_secs();
                let _ = progress_app.emit(
                    "recording-shutdown-progress",
                    serde_json::json!({
                        "stage": "processing_transcripts",
                        "message": format!("Processing transcripts... ({}s elapsed)", elapsed),
                        "progress": 40,
                        "detailed": true,
                        "elapsed_seconds": elapsed
                    }),
                );
            }
        });

        // Wait up to 10 minutes for transcription completion to prevent indefinite hangs
        match tokio::time::timeout(
            drain_timeout, // production: 10 minutes; boundary tests use a shortened wait
            &mut task_handle,
        )
        .await
        {
            Ok(Ok(Ok(()))) => {
                info!("✅ ALL transcription chunks processed successfully - no data lost");
            }
            Ok(Ok(Err(e))) => drain_failure = Some(e),
            Ok(Err(e)) => drain_failure = Some(format!("Transcription task join failed: {}", e)),
            Err(_) => {
                progress_task.abort();
                // Keep operation, provider lease, saver and JoinHandle available for a retry.
                *TRANSCRIPTION_TASK.lock().unwrap() = Some(task_handle);
                *RECORDING_MANAGER.lock().unwrap() = manager_for_cleanup;
                let error = "Transcription drain timed out; recording is still pending. Retry Stop to finish saving.".to_string();
                emit_pending_stop_error(&app, &error);
                return Err(error);
            }
        }

        // Stop progress monitoring
        progress_task.abort();
    } else {
        info!("ℹ️ No transcription task found to wait for");
    }

    // Step 3: Now safely unload Whisper model after ALL chunks are processed
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "unloading_model",
            "message": "Unloading speech recognition model...",
            "progress": 70
        }),
    );

    info!("🧠 All transcript chunks processed. Now safely unloading transcription model...");

    // Determine which provider was used and unload the appropriate model (with timeout)
    let operation_engine = RECORDING_ENGINE.lock().unwrap().clone();
    let config = operation_engine.as_ref().map(|engine| match engine {
        transcription::TranscriptionEngine::Parakeet(_) => "parakeet".to_string(),
        transcription::TranscriptionEngine::Whisper(_) => "localWhisper".to_string(),
        transcription::TranscriptionEngine::Provider(_) => "gigaam".to_string(),
    });

    match config.as_deref() {
        Some("gigaam") => {}
        Some("parakeet") => {
            info!("🦜 Unloading Parakeet model...");
            let engine_clone = {
                let engine_guard = crate::parakeet_engine::commands::PARAKEET_ENGINE
                    .lock()
                    .unwrap();
                engine_guard.as_ref().cloned()
            };

            if let Some(engine) = engine_clone {
                let current_model = engine
                    .get_current_model()
                    .await
                    .unwrap_or_else(|| "unknown".to_string());
                info!("Current Parakeet model before unload: '{}'", current_model);

                if engine.unload_model().await {
                    info!(
                        "✅ Parakeet model '{}' unloaded successfully",
                        current_model
                    );
                } else {
                    warn!("⚠️ Failed to unload Parakeet model '{}'", current_model);
                }
            } else {
                warn!("⚠️ No Parakeet engine found to unload model");
            }
        }
        _ => {
            // Default to Whisper
            info!("🎤 Unloading Whisper model...");
            let engine_clone = {
                let engine_guard = crate::whisper_engine::commands::WHISPER_ENGINE
                    .lock()
                    .unwrap();
                engine_guard.as_ref().cloned()
            };

            if let Some(engine) = engine_clone {
                let current_model = engine
                    .get_current_model()
                    .await
                    .unwrap_or_else(|| "unknown".to_string());
                info!("Current Whisper model before unload: '{}'", current_model);

                if engine.unload_model().await {
                    info!("✅ Whisper model '{}' unloaded successfully", current_model);
                } else {
                    warn!("⚠️ Failed to unload Whisper model '{}'", current_model);
                }
            } else {
                warn!("⚠️ No Whisper engine found to unload model");
            }
        }
    }

    // Step 3.5: Track meeting ended analytics with privacy-safe metadata
    // Extract all data from manager BEFORE any async operations to avoid Send issues
    let analytics_data = if cfg!(test) {
        None
    } else if let Some(ref manager) = manager_for_cleanup {
        let state = manager.get_state();
        let stats = state.get_stats();

        Some((
            manager.get_recording_duration(),
            manager.get_active_recording_duration().unwrap_or(0.0),
            manager.get_total_pause_duration(),
            manager.get_transcript_segments().len() as u64,
            state.has_fatal_error(),
            state.get_microphone_device().map(|d| d.name.clone()),
            state.get_system_device().map(|d| d.name.clone()),
            stats.chunks_processed,
        ))
    } else {
        None
    };

    // Now perform async analytics tracking without holding manager reference
    if let Some((
        total_duration,
        active_duration,
        pause_duration,
        transcript_segments_count,
        had_fatal_error,
        mic_device_name,
        sys_device_name,
        chunks_processed,
    )) = analytics_data
    {
        info!("📊 Collecting analytics for meeting end");

        // Helper function to classify device type from device name (privacy-safe)
        fn classify_device_type(device_name: &str) -> &'static str {
            let name_lower = device_name.to_lowercase();
            // Check for Bluetooth keywords
            if name_lower.contains("bluetooth")
                || name_lower.contains("airpods")
                || name_lower.contains("beats")
                || name_lower.contains("headphones")
                || name_lower.contains("bt ")
                || name_lower.contains("wireless")
            {
                "Bluetooth"
            } else {
                "Wired"
            }
        }

        // Get transcription model info (already loaded above for model unload)
        let transcription_config = if let Some(engine) = operation_engine.as_ref() {
            Some((
                config.clone().unwrap_or_default(),
                engine.get_current_model().await.unwrap_or_default(),
            ))
        } else {
            None
        };

        let (transcription_provider, transcription_model) =
            transcription_config.unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string()));

        // Get summary model info from API
        let summary_config =
            match crate::api::api::api_get_model_config(app.clone(), app.clone().state(), None)
                .await
            {
                Ok(Some(config)) => Some((config.provider, config.model)),
                _ => None,
            };

        let (summary_provider, summary_model) =
            summary_config.unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string()));

        // Classify device types (privacy-safe)
        let microphone_device_type = mic_device_name
            .as_ref()
            .map(|name| classify_device_type(name))
            .unwrap_or("Unknown");

        let system_audio_device_type = sys_device_name
            .as_ref()
            .map(|name| classify_device_type(name))
            .unwrap_or("Unknown");

        // Track meeting ended event with privacy-safe data
        match crate::analytics::commands::track_meeting_ended(
            transcription_provider.clone(),
            transcription_model.clone(),
            summary_provider.clone(),
            summary_model.clone(),
            total_duration,
            active_duration,
            pause_duration,
            microphone_device_type.to_string(),
            system_audio_device_type.to_string(),
            chunks_processed,
            transcript_segments_count,
            had_fatal_error,
        )
        .await
        {
            Ok(_) => info!("✅ Analytics tracked successfully for meeting end"),
            Err(e) => warn!("⚠️ Failed to track analytics: {}", e),
        }
    }

    // Step 4: Finalize recording state and cleanup resources safely
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "finalizing",
            "message": "Finalizing recording and cleaning up resources...",
            "progress": 90
        }),
    );

    // Perform final cleanup with the manager if available
    let mut finalized_manager = None;
    let (meeting_folder, meeting_name) = if let Some(mut manager) = manager_for_cleanup {
        info!("🧹 Performing final cleanup and saving recording data");

        // Extract meeting info BEFORE async operations
        let meeting_folder = manager.get_meeting_folder();
        let meeting_name = manager.get_meeting_name();

        if drain_failure.is_some() {
            manager
                .transcript_sink()
                .mark_transcription_failed(drain_failure.clone().unwrap());
        }
        // Finalization owns the writer until FFmpeg and file writes actually finish.
        // Cancelling this future on a timer could orphan a child writing the same folder.
        if let Err(e) = manager.save_recording_only(&app).await {
            if manager.transcript_sink().is_empty_audio_recording().await {
                if let Some(reference) = &session_stop.reference { SESSION.lock().unwrap().terminal(reference, "empty"); }
                session_stop.terminal = true;
                IS_RECORDING.store(false, Ordering::SeqCst);
                RECORDING_ENGINE.lock().unwrap().take();
                if !cfg!(test) {
                    crate::tray::update_tray_menu(&app);
                }
                let message = "No audio data was received. Recording stopped without saving audio. Any existing partial files have been kept.";
                let _ = app.emit(
                    "transcription-error",
                    serde_json::json!({
                        "error": e.to_string(), "userMessage": message, "phase": "shutdown",
                        "actionable": false, "provider": config,
                        "folder_path": meeting_folder, "meeting_name": meeting_name
                    }),
                );
                return Err(message.into());
            }
            *RECORDING_MANAGER.lock().unwrap() = Some(manager);
            let error = format!("Recording save failed: {}", e);
            emit_pending_stop_error(&app, &error);
            return Err(error);
        }

        finalized_manager = Some(manager);
        (meeting_folder, meeting_name)
    } else {
        info!("ℹ️ No recording manager available for cleanup");
        (None, None)
    };

    if let Some(error) = drain_failure {
        IS_RECORDING.store(false, Ordering::SeqCst);
        RECORDING_ENGINE.lock().unwrap().take();
        session_stop.terminal = true;
        if !cfg!(test) {
            crate::tray::update_tray_menu(&app);
        }
        let _ = app.emit("transcription-error", serde_json::json!({"error": error, "userMessage": format!("Transcription failed. Available partial transcripts and recording metadata were saved locally, but the meeting was not added to the database. Audio is available only if audio saving was enabled. {}", error), "phase": "shutdown", "actionable": false, "provider": config, "folder_path": meeting_folder, "meeting_name": meeting_name}));
        return Err(format!(
            "Recording audio and available transcripts saved, but transcription failed: {}",
            error
        ));
    }

    // Step 4.5: Prepare metadata for frontend (NO database save)
    // NOTE: We do NOT save to database here. The frontend will save after all transcripts are displayed.
    // This ensures the user sees all transcripts streaming in before the database save happens.
    let (folder_path_str, meeting_name_str) = match (&meeting_folder, &meeting_name) {
        (Some(path), Some(name)) => (Some(path.to_string_lossy().to_string()), Some(name.clone())),
        _ => (None, None),
    };

    if session_stop.reference.is_some() {
        let payload = (|| -> Result<Vec<serde_json::Value>, String> {
            let folder = meeting_folder.as_ref().ok_or("Missing session recovery folder")?;
            let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(folder.join("transcripts.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            let segments = saved.as_array().or_else(|| saved.get("segments").and_then(|v| v.as_array())).ok_or("Invalid recovery transcripts")?;
            let transcripts = segments.iter().map(|segment| {
                let mut value = segment.clone();
                value["timestamp"] = segment.get("display_time").cloned().unwrap_or(serde_json::json!("00:00"));
                value
            }).collect();
            Ok(transcripts)
        })();
        let transcripts = match payload {
            Ok(transcripts) => transcripts,
            Err(error) => {
                // Keep the stopped writer owner and Stop retry eligibility until
                // the durable payload can be read. No new capture is permitted.
                *RECORDING_MANAGER.lock().unwrap() = finalized_manager.take();
                emit_pending_stop_error(&app, &error);
                return Err(error);
            }
        };
        // The frontend may react immediately to finalization_required. Publish
        // native completion only after payload preparation has succeeded.
        IS_RECORDING.store(false, Ordering::SeqCst);
        SESSION.lock().unwrap().require_save(folder_path_str.clone(), meeting_name_str.clone().unwrap_or_else(|| "New Meeting".into()), transcripts);
        let _ = app.emit("autorecord_event_v1", SESSION.lock().unwrap().snapshot());
        // Drop must not change finalizing_save into retryable failure after success.
        session_stop.reference = None;
    }

    // Set recording flag to false
    info!("🔍 Setting IS_RECORDING to false");
    IS_RECORDING.store(false, Ordering::SeqCst);
    // IS_RECORDING_STOPPING is cleared by _stopping_guard on scope exit.

    RECORDING_ENGINE.lock().unwrap().take();

    info!(
        "Preparing recording metadata for frontend save; folder_available={}, meeting_name_available={}",
        folder_path_str.is_some(),
        meeting_name_str.is_some()
    );

    // Database save removed - frontend will handle this after receiving all transcripts
    info!("ℹ️ Skipping database save in Rust - frontend will save after all transcripts received");

    // Step 5: Complete shutdown
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "complete",
            "message": "Recording stopped successfully",
            "progress": 100
        }),
    );

    // Emit final stop event with folder_path and meeting_name for frontend to save
    app.emit(
        "recording-stopped",
        serde_json::json!({
            "message": "Recording stopped - frontend will save after all transcripts received",
            "folder_path": folder_path_str,
            "meeting_name": meeting_name_str
        }),
    )
    .map_err(|e| e.to_string())?;

    // Update tray menu to reflect stopped state
    if !cfg!(test) {
        crate::tray::update_tray_menu(&app);
    }

    info!("🎉 Recording stopped successfully with ZERO transcript chunks lost");
    Ok(StopOutcome::Stopped)
}

/// Check if recording is active
pub async fn is_recording() -> bool {
    IS_RECORDING.load(Ordering::SeqCst)
}

/// Get recording statistics
pub async fn get_transcription_status() -> TranscriptionStatus {
    TranscriptionStatus {
        chunks_in_queue: 0,
        is_processing: IS_RECORDING.load(Ordering::SeqCst),
        last_activity_ms: 0,
    }
}

/// Pause the current recording
#[tauri::command]
pub async fn pause_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    info!("Pausing recording");

    // Check if currently recording
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }

    // Access the recording manager and pause it
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        manager.pause_recording().map_err(|e| e.to_string())?;

        // Emit pause event to frontend
        app.emit(
            "recording-paused",
            serde_json::json!({
                "message": "Recording paused"
            }),
        )
        .map_err(|e| e.to_string())?;

        // Update tray menu to reflect paused state
        if !cfg!(test) {
            crate::tray::update_tray_menu(&app);
        }

        info!("Recording paused successfully");
        Ok(())
    } else {
        Err("No recording manager found".to_string())
    }
}

/// Resume the current recording
#[tauri::command]
pub async fn resume_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    info!("Resuming recording");

    // Check if currently recording
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }

    // Access the recording manager and resume it
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        manager.resume_recording().map_err(|e| e.to_string())?;

        // Emit resume event to frontend
        app.emit(
            "recording-resumed",
            serde_json::json!({
                "message": "Recording resumed"
            }),
        )
        .map_err(|e| e.to_string())?;

        // Update tray menu to reflect resumed state
        if !cfg!(test) {
            crate::tray::update_tray_menu(&app);
        }

        info!("Recording resumed successfully");
        Ok(())
    } else {
        Err("No recording manager found".to_string())
    }
}

/// Check if recording is currently paused
#[tauri::command]
pub async fn is_recording_paused() -> bool {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        manager.is_paused()
    } else {
        false
    }
}

/// Get detailed recording state
#[tauri::command]
pub async fn get_recording_state() -> serde_json::Value {
    let session = SESSION.lock().unwrap().snapshot();
    let is_recording = IS_RECORDING.load(Ordering::SeqCst);
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        serde_json::json!({
            "session_metadata": session,
            "is_recording": is_recording,
            "is_paused": manager.is_paused(),
            "is_active": manager.is_active(),
            "recording_duration": manager.get_recording_duration(),
            "active_duration": manager.get_active_recording_duration(),
            "total_pause_duration": manager.get_total_pause_duration(),
            "current_pause_duration": manager.get_current_pause_duration()
        })
    } else {
        serde_json::json!({
            "session_metadata": session,
            "is_recording": is_recording,
            "is_paused": false,
            "is_active": false,
            "recording_duration": null,
            "active_duration": null,
            "total_pause_duration": 0.0,
            "current_pause_duration": null
        })
    }
}

/// Get the meeting folder path for the current recording
/// Returns the path if a meeting name was set and folder structure initialized
#[tauri::command]
pub async fn get_meeting_folder_path() -> Result<Option<String>, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager
            .get_meeting_folder()
            .map(|p| p.to_string_lossy().to_string()))
    } else {
        Ok(None)
    }
}

/// Get accumulated transcript segments from current recording session
/// Used for syncing frontend state after page reload during active recording
#[tauri::command]
pub async fn get_transcript_history(
) -> Result<Vec<crate::audio::recording_saver::TranscriptSegment>, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_transcript_segments())
    } else {
        Ok(Vec::new()) // No recording active, return empty
    }
}

/// Get meeting name from current recording session
/// Used for syncing frontend state after page reload during active recording
#[tauri::command]
pub async fn get_recording_meeting_name() -> Result<Option<String>, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_meeting_name())
    } else {
        Ok(None)
    }
}

// ============================================================================
// DEVICE MONITORING COMMANDS (AirPods/Bluetooth disconnect/reconnect support)
// ============================================================================

/// Get information about the active audio output device
/// Used to warn users about Bluetooth playback issues
#[tauri::command]
pub async fn get_active_audio_output() -> Result<super::playback_monitor::AudioOutputInfo, String> {
    super::playback_monitor::get_active_audio_output()
        .await
        .map_err(|e| format!("Failed to get audio output info: {}", e))
}

// ============================================================================
// MIC HOT-SWAP (disconnect recovery)
// ============================================================================

// Guard against concurrent mic hot-swap tasks. Only used by the disconnect
// fallback path (trigger_mic_fallback_to_default) — the "chase the new
// default" auto-swap has been removed.
static MIC_SWAP_IN_PROGRESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

// Bounded retry budget for the disconnect fallback (P1 #2). Counts COMPLETED
// failed attempts; MIC_SWAP_IN_PROGRESS still prevents overlapping swaps.
static MIC_FALLBACK_FAILED_ATTEMPTS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);
const MAX_MIC_FALLBACK_ATTEMPTS: u32 = 3;

/// Perform mic hot-swap using phased locking — never holds RECORDING_MANAGER during I/O
/// except the brief mic-stream stop in Phase 1.
/// If CPAL hangs during stream creation, only this task blocks; stop flow stays unblocked.
async fn perform_mic_hot_swap_task<R: Runtime>(
    new_device_name: String,
    expected_device_name: &str,
    session: &Arc<super::RecordingState>,
    app: AppHandle<R>,
) -> Result<bool, String> {
    info!("[HOT_SWAP] Starting mic hot-swap to '{}'", new_device_name);

    match do_mic_swap(&new_device_name, expected_device_name, session).await {
        Ok(false) => Ok(false),
        Ok(true) => {
            info!("[HOT_SWAP] Mic switched to '{}'", new_device_name);
            let _ = app.emit("mic-device-switched", serde_json::json!({
                "device_name": new_device_name,
                "device_label": super::devices::device_label(&new_device_name),
            }));
            Ok(true)
        }
        Err(e) => {
            if !session_live(session) {
                return Err(e);
            }
            warn!("[HOT_SWAP] First attempt failed: {} — retrying in 500ms", e);
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

            match do_mic_swap(&new_device_name, expected_device_name, session).await {
                Ok(false) => Ok(false),
                Ok(true) => {
                    info!("[HOT_SWAP] Mic switched to '{}' on retry", new_device_name);
                    let _ = app.emit("mic-device-switched", serde_json::json!({
                        "device_name": new_device_name,
                        "device_label": super::devices::device_label(&new_device_name),
                    }));
                    Ok(true)
                }
                Err(e) => {
                    error!("[HOT_SWAP] Mic swap failed after retry: {}", e);
                    if session_live(session) {
                        let _ = app.emit("mic-swap-failed", serde_json::json!({
                            "error": e,
                            "device_name": new_device_name,
                            "device_label": super::devices::device_label(&new_device_name),
                        }));
                    }
                    Err(e)
                }
            }
        }
    }
}

/// Phased mic swap — lock is never held during async I/O.
async fn do_mic_swap(device_name: &str, expected_device_name: &str, session: &Arc<super::RecordingState>) -> Result<bool, String> {
    // Phase 1: Lock briefly — verify identity, take old stream OUT (no teardown under lock)
    let old_mic = {
        let mut guard = RECORDING_MANAGER.lock().unwrap();
        let manager = guard
            .as_mut()
            .ok_or_else(|| "Recording manager not available".to_string())?;
        if !manager.is_recording() {
            return Err("Recording stopped — aborting mic hot-swap".to_string());
        }
        if !Arc::ptr_eq(manager.get_state(), session) {
            return Err("Session changed before hot-swap — aborting".to_string());
        }
        #[cfg(target_os = "linux")]
        if manager.get_state().get_microphone_device().as_ref().map(|d| d.name.as_str()) != Some(expected_device_name) {
            return Ok(false);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = expected_device_name;
        manager.take_mic_stream_for_swap()
    }; // lock released

    // Tear down the dead mic OUTSIDE the lock — cpal stop()/drop on a
    // disconnected BT device can stall on the CoreAudio HAL lock; doing it
    // under RECORDING_MANAGER would freeze stop_recording (deep-review #2).
    // Non-fatal: the replacement stream is created next regardless, so a
    // teardown error/stall on the already-dead device must not abort the swap.
    if let Some(s) = old_mic {
        if let Err(e) = s.stop().await {
            warn!("[HOT_SWAP] Failed to stop old mic stream (proceeding): {}", e);
        }
    }

    // Phase 2: Async I/O WITHOUT lock — may be slow, that's OK
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    // Build the AudioDevice directly from the name — the caller
    // (trigger_mic_fallback_to_default) already resolved it via
    // default_input_device(). Skipping list_audio_devices() here avoids a
    // full cpal enumeration on the exact BT-transition hot path where it's
    // known to hang 100+ s (see H2 in PR-175 review). The real device
    // validation happens inside AudioStream::create → get_device_and_config
    // which does a targeted host.input_devices() lookup by name.
    let device_arc = std::sync::Arc::new(super::AudioDevice::new(
        device_name.to_string(),
        super::DeviceType::Input,
    ));

    info!(
        "[HOT_SWAP] Creating new mic stream for '{}' (lock released)",
        device_name
    );
    let new_stream = super::stream::AudioStream::create(
        device_arc.clone(),
        session.clone(),
        super::recording_state::DeviceType::Microphone,
        None,
    )
    .await
    .map_err(|e| format!("Failed to create mic stream: {}", e))?;

    // Resolve the current default output OUTSIDE the lock — a CoreAudio stall here
    // must not block stop_recording (which needs RECORDING_MANAGER). (P1 #1)
    #[cfg(not(target_os = "linux"))]
    let system_name = default_output_device().ok().map(|d| d.name);

    #[cfg(target_os = "linux")]
    {
        let mut stream = Some(new_stream);
        {
            let mut guard = RECORDING_MANAGER.lock().unwrap();
            if let Some(manager) = guard.as_mut() {
                if recording_live() && Arc::ptr_eq(manager.get_state(), session) {
                    manager.set_mic_stream_after_swap(stream.take().unwrap(), device_arc, None);
                }
            }
        }
        if let Some(stale) = stream {
            let _ = stale.stop().await;
            return Err("Recording stopped during microphone recovery".into());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
    // Phase 3: Lock briefly — install ONLY if still the same session
    {
        let mut guard = RECORDING_MANAGER.lock().unwrap();
        match guard.as_mut() {
            Some(manager) if Arc::ptr_eq(manager.get_state(), session) => {
                manager.set_mic_stream_after_swap(new_stream, device_arc, system_name);
                info!("[HOT_SWAP] Mic hot-swap to '{}' completed", device_name);
            }
            Some(_) => {
                return Err(
                    "Session changed during hot-swap — discarding stale mic stream".to_string(),
                );
            }
            None => {
                return Err("Recording manager gone during hot-swap".to_string());
            }
        }
    } // lock released
    }

    Ok(true)
}

/// Background processor for device monitor events during a recording session.
///
/// The ONLY mid-recording mic switch that is allowed is the fallback from a
/// dead device to the system default, triggered by the device monitor's
/// DeviceDisconnected event. Any other device event is explicitly ignored —
/// recording stays on whatever device was picked at start time until the
/// meeting ends.
///
/// Rationale: auto-swapping to a freshly-connected BT device during recording
/// triggers a reliable hang inside cpal's stream creation on macOS. Locking
/// the device at start eliminates that hang and also makes the recording
/// session predictable.
///
/// The task stops automatically when the receiver is dropped (recording
/// ends / monitor stops).
fn spawn_device_event_processor<R: Runtime>(
    app: AppHandle<R>,
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<DeviceEvent>,
    session: Arc<super::RecordingState>,
    follow_defaults: (bool, bool),
) {
    tokio::spawn(async move {
        #[cfg(not(target_os = "linux"))]
        let _ = follow_defaults;
        #[cfg(target_os = "linux")]
        let mut default_attempts = [(String::new(), 0u8), (String::new(), 0u8)];
        #[cfg(target_os = "linux")]
        let mut audio_loss_since = None;
        #[cfg(target_os = "linux")]
        let mut recovery_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(2),
        );
        #[cfg(target_os = "linux")]
        recovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        info!("[DEVICE_EVENTS] Background event processor started");

        loop {
            let event = tokio::select! {
                event = receiver.recv() => { let Some(event) = event else { break; }; event },
                _ = async {
                    #[cfg(target_os = "linux")]
                    recovery_tick.tick().await;
                    #[cfg(not(target_os = "linux"))]
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                } => {
                    #[cfg(target_os = "linux")]
                    {
                        let all_ended = {
                            let guard = RECORDING_MANAGER.lock().unwrap();
                            guard.as_ref().is_some_and(|m| recording_live() && Arc::ptr_eq(m.get_state(), &session) && !m.has_working_streams())
                        };
                        linux_audio_loss_expired(&mut audio_loss_since, all_ended, tokio::time::Instant::now());
                        for (index, follow) in [follow_defaults.0, follow_defaults.1].into_iter().enumerate() {
                            if follow {
                                follow_linux_default(&app, &session, index == 0, &mut default_attempts[index]).await;
                            } else {
                                repair_linux_stream(&app, &session, index == 0, &mut default_attempts[index], None).await;
                            }
                        }
                        let all_ended = {
                            let guard = RECORDING_MANAGER.lock().unwrap();
                            guard.as_ref().is_some_and(|m| recording_live() && Arc::ptr_eq(m.get_state(), &session) && !m.has_working_streams())
                        };
                        if linux_audio_loss_expired(&mut audio_loss_since, all_ended, tokio::time::Instant::now())
                            && !MIC_SWAP_IN_PROGRESS.load(Ordering::SeqCst)
                        {
                            let _ = app.emit("linux-audio-notice", serde_json::json!({"error": true, "message": "Audio capture is unavailable. Stopping and saving this recording."}));
                            let result = stop_recording_for_session(app.clone(), RecordingArgs { save_path: String::new() }, Some(&session)).await;
                            let result = result.and_then(|outcome| {
                                if outcome == StopOutcome::Stopped { app.emit("recording-stop-complete", true).map_err(|e| e.to_string()) } else { Ok(()) }
                            });
                            if let Err(e) = result {
                                error!("Automatic recording shutdown failed: {}", e);
                                let _ = app.emit("linux-audio-notice", serde_json::json!({"error": true, "message": format!("Could not finish saving the recording: {}", e)}));
                            }
                            break;
                        }
                    }
                    continue;
                }
            };
            // Skip if recording has stopped
            if !session_live(&session) {
                info!(
                    "[DEVICE_EVENTS] Recording stopped — ignoring event: {:?}",
                    event
                );
                continue;
            }

            match event {
                DeviceEvent::DeviceDisconnected {
                    ref device_name,
                    ref device_type,
                } => {
                    info!(
                        "[DEVICE_EVENTS] Device disconnected: '{}' ({:?})",
                        device_name, device_type
                    );
                    // The only automatic mid-recording mic change allowed:
                    // when the active microphone dies, fall back to the
                    // system default input. Triggered after the device
                    // monitor's polling threshold fires.
                    #[cfg(target_os = "linux")]
                    {
                        let microphone = matches!(device_type, DeviceMonitorType::Microphone);
                        let index = if microphone { 0 } else { 1 };
                        repair_linux_stream(&app, &session, microphone, &mut default_attempts[index], Some(device_name)).await;
                    }
                    #[cfg(not(target_os = "linux"))]
                    if matches!(device_type, DeviceMonitorType::Microphone) {
                        let name = device_name.clone();
                        let app_clone = app.clone();
                        let session = session.clone();
                        tokio::spawn(async move {
                            trigger_mic_fallback_to_default(app_clone, name, session).await;
                        });
                    }
                }
                DeviceEvent::DeviceReconnected {
                    ref device_name,
                    ref device_type,
                } => {
                    // Per product decision: once we have fallen back to the
                    // built-in mic we stay there for the rest of the meeting.
                    // This is intentional — just log and do nothing.
                    info!("[DEVICE_EVENTS] Device reconnected: '{}' ({:?}) — staying on current mic (fallback is sticky)", device_name, device_type);
                }
                DeviceEvent::DeviceListChanged => {
                    debug!("[DEVICE_EVENTS] Device list changed");
                }
            }
        }
        info!("[DEVICE_EVENTS] Background event processor stopped (channel closed)");
    });
}

#[cfg(target_os = "linux")]
fn linux_audio_loss_expired(
    since: &mut Option<tokio::time::Instant>,
    all_ended: bool,
    now: tokio::time::Instant,
) -> bool {
    if !all_ended {
        *since = None;
        return false;
    }
    now.duration_since(*since.get_or_insert(now)) >= std::time::Duration::from_secs(10)
}

#[cfg(target_os = "linux")]
async fn swap_linux_stream<R: Runtime>(
    app: &AppHandle<R>,
    session: &Arc<super::RecordingState>,
    device: Arc<AudioDevice>,
    microphone: bool,
    follow_default: bool,
) -> Result<(), String> {
    if !session_live(session) { return Err("Recording stopped".into()); }
    let role = if microphone { super::recording_state::DeviceType::Microphone } else { super::recording_state::DeviceType::System };
    let stream = super::stream::AudioStream::prepare_linux(device.clone(), session.clone(), role).await.map_err(|e| e.to_string())?;
    if follow_default {
        let latest = linux_default_device(microphone).await;
        if latest.map_or(true, |d| d.name != device.name) {
            let _ = stream.stop().await;
            return Err("The default audio device changed during preparation".into());
        }
    }
    if !session_live(session) || stream.has_ended() {
        let _ = stream.stop().await;
        return Err("Audio replacement is no longer available".into());
    }
    loop {
        let finished = {
            let guard = RECORDING_MANAGER.lock().unwrap();
            match guard.as_ref() {
                Some(manager) if recording_live() && Arc::ptr_eq(manager.get_state(), session) => Some(manager.finish_role(microphone)),
                _ => None,
            }
        };
        match finished {
            Some(true) => break,
            Some(false) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            None => { let _ = stream.stop().await; return Err("Recording stopped".into()); }
        }
    }
    if stream.has_ended() { let _ = stream.stop().await; return Err("Audio replacement ended during preparation".into()); }
    // Retirement commits this successor; follow any newer default on the next cycle.
    let mut prepared = Some(stream);
    let old = {
        let mut guard = RECORDING_MANAGER.lock().unwrap();
        match guard.as_mut() {
            Some(manager) if recording_live() && Arc::ptr_eq(manager.get_state(), session) => {
                let old = if microphone { manager.take_mic_stream_for_swap() } else { manager.take_system_stream_for_swap() };
                prepared.as_ref().unwrap().set_delivery(true);
                if microphone { manager.set_mic_stream_after_swap(prepared.take().unwrap(), device.clone(), None); }
                else { manager.set_system_stream_after_swap(prepared.take().unwrap(), device.clone()); }
                old
            }
            _ => None,
        }
    };
    if let Some(stream) = prepared { let _ = stream.stop().await; return Err("Recording stopped".into()); }
    if let Some(old) = old {
        if let Err(e) = old.stop().await {
            if session_live(session) {
                let _ = app.emit("linux-audio-notice", serde_json::json!({"error": true,
                    "message": format!("Some audio from the previous device could not be preserved: {}", e)}));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
async fn follow_linux_default<R: Runtime>(app: &AppHandle<R>, session: &Arc<super::RecordingState>, microphone: bool, attempts: &mut (String, u8)) {
    if !session_live(session) { return; }
    let target = linux_default_device(microphone).await;
    if !session_live(session) { return; }
    let Ok(target) = target else { return; };
    let active = if microphone { session.get_microphone_device() } else { session.get_system_device() };
    let working = {
        let guard = RECORDING_MANAGER.lock().unwrap();
        guard.as_ref().is_some_and(|m| Arc::ptr_eq(m.get_state(), session) && m.has_working_stream(microphone))
    };
    if working && active.as_ref().is_some_and(|d| d.name == target.name) {
        *attempts = (String::new(), 0);
        return;
    }
    if attempts.0 != target.name { *attempts = (target.name.clone(), 0); }
    if working && attempts.1 >= 3 { return; }
    attempts.1 = attempts.1.saturating_add(1);
    let device = Arc::new(target);
    match swap_linux_stream(app, session, device.clone(), microphone, true).await {
        Ok(()) => {
            *attempts = (String::new(), 0);
            if session_live(session) {
                let role = if microphone { "Microphone" } else { "System audio" };
                let _ = app.emit("linux-audio-notice", serde_json::json!({"error": false, "message": format!("{} switched to {} to follow your system default.", role, super::devices::device_label(&device.name))}));
            }
        }
        Err(e) if attempts.1 == 1 && session_live(session) => {
            let _ = app.emit("linux-audio-notice", serde_json::json!({"error": true, "message": format!("Could not follow the default audio device: {}", e)}));
        }
        Err(_) => {}
    }
}

#[cfg(target_os = "linux")]
fn linux_mic_uses_legacy_recovery(kind: Option<LinuxStreamKind>, failed_attempts: u32) -> bool {
    kind == Some(LinuxStreamKind::Cpal) || (kind.is_none() && failed_attempts > 0)
}

#[cfg(target_os = "linux")]
async fn attempt_linux_recovery<
    F: std::future::Future<Output = Result<(), String>>,
    I: std::future::Future<Output = Result<bool, String>>,
    D: std::future::Future<Output = Result<AudioDevice, String>>,
>(
    working: bool,
    recheck_availability: bool,
    active: Arc<AudioDevice>,
    attempts: &mut (String, u8),
    inspect: impl FnOnce(&AudioDevice) -> I,
    default_device: impl FnOnce() -> D,
    replace: impl FnOnce(Arc<AudioDevice>) -> F,
) -> Result<Option<Arc<AudioDevice>>, String> {
    // A live native worker can outlast its unavailable microphone port.
    if working && !recheck_availability { return Ok(None); }
    let present = match inspect(&active).await {
        Ok(present) => present,
        Err(e) => {
            warn!("Could not inspect native audio devices for recovery: {}", e);
            return Ok(None);
        }
    };
    if working && present { return Ok(None); }
    let target = if present {
        Ok(active.clone())
    } else {
        default_device().await.and_then(|device| {
            if device.name == active.name { Err("No replacement default audio device is available".into()) }
            else { Ok(Arc::new(device)) }
        })
    };
    let key = target.as_ref().map_or(active.name.as_str(), |device| device.name.as_str());
    if attempts.0 != key { *attempts = (key.to_string(), 0); }
    // Failed native capture stays retryable; this counter only throttles notices.
    attempts.1 = attempts.1.saturating_add(1);
    let device = target?;
    replace(device.clone()).await?;
    *attempts = (String::new(), 0);
    Ok(Some(device))
}

#[cfg(target_os = "linux")]
async fn repair_linux_stream<R: Runtime>(
    app: &AppHandle<R>,
    session: &Arc<super::RecordingState>,
    microphone: bool,
    attempts: &mut (String, u8),
    expected_device: Option<&str>,
) {
    let (device, kind, working) = {
        let guard = RECORDING_MANAGER.lock().unwrap();
        let Some(manager) = guard.as_ref() else { return; };
        if !recording_live() || !Arc::ptr_eq(manager.get_state(), session) { return; }
        let active = if microphone { session.get_microphone_device() } else { session.get_system_device() };
        let Some(device) = active else { return; };
        if expected_device.is_some_and(|expected| expected != device.name) { return; }
        (device, manager.linux_stream_kind(microphone), manager.has_working_stream(microphone))
    };
    if microphone && linux_mic_uses_legacy_recovery(kind, MIC_FALLBACK_FAILED_ATTEMPTS.load(Ordering::SeqCst)) {
        // Keep the existing CPAL event/retry policy, including empty slots after a failed swap.
        if expected_device.is_some() || (!working && linux_device_query(super::capture::list_pulse_sources).await
            .is_ok_and(|sources| !sources.iter().any(|source| source.source_name == device.name)))
        {
            trigger_mic_fallback_to_default(app.clone(), device.name.clone(), session.clone()).await;
        }
        return;
    }
    if kind != Some(LinuxStreamKind::Pulse) { return; }
    let previous_name = device.name.clone();
    let result = attempt_linux_recovery(working, microphone && expected_device.is_some(), device, attempts,
        |device| {
            let name = device.name.clone();
            async move {
                linux_device_query(move || {
                    if microphone {
                        super::capture::list_pulse_sources().map(|sources| sources.iter().any(|s| s.source_name == name))
                    } else {
                        super::capture::list_pulse_sinks().map(|sinks| sinks.iter().any(|s| s.name == name))
                    }
                }).await.map_err(|e| e.to_string())
            }
        },
        || async { linux_default_device(microphone).await.map_err(|e| e.to_string()) },
        |device| async move { swap_linux_stream(app, session, device, microphone, false).await },
    ).await;
    if !session_live(session) { return; }
    let role = if microphone { "Microphone" } else { "System audio" };
    match result {
        Ok(Some(device)) if device.name != previous_name => {
            let _ = app.emit("linux-audio-notice", serde_json::json!({"error": false,
                "message": format!("{} switched to {} for this meeting.", role, super::devices::device_label(&device.name))}));
        }
        Err(e) if attempts.1 == 1 => {
            let _ = app.emit("linux-audio-notice", serde_json::json!({"error": true,
                "message": format!("{} is unavailable: {}", role, e)}));
        }
        _ => {}
    }
}

/// Disconnect fallback: swap the active mic to the system default input
/// device. Triggered from the background device event processor after the
/// device monitor's polling threshold (3 × 2s) fires `DeviceDisconnected`
/// for the active microphone.
///
/// `disconnected_name` is the device that just died. We keep it to detect
/// the edge case where macOS hasn't yet updated the system default input
/// away from the dead device — we wait and retry in that case rather than
/// swapping back to the same broken device.
///
/// This function takes the MIC_SWAP_IN_PROGRESS guard itself; the caller
/// must NOT already hold it. If a swap is somehow already running this
/// returns immediately.
async fn trigger_mic_fallback_to_default<R: Runtime>(
    app: AppHandle<R>,
    disconnected_name: String,
    session: Arc<super::RecordingState>,
) {
    if !session_live(&session) {
        info!(
            "[MIC_FALLBACK] Not recording — skipping fallback for '{}'",
            disconnected_name
        );
        return;
    }

    #[cfg(target_os = "linux")]
    if session.get_microphone_device().as_ref().map(|d| d.name.as_str()) != Some(disconnected_name.as_str()) {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        let working = {
            let guard = RECORDING_MANAGER.lock().unwrap();
            guard.as_ref().is_some_and(|m| Arc::ptr_eq(m.get_state(), &session) && m.has_working_stream(true))
        };
        // Preserve the legacy CPAL inventory check on Linux.
        if working {
            match linux_device_query(super::capture::list_pulse_sources).await {
                Ok(sources) if sources.iter().any(|s| s.source_name == disconnected_name) => return,
                Err(e) if e.is::<PulseListError>() => return,
                _ => {}
            }
        }
        if !session_live(&session) || session.get_microphone_device().as_ref().map(|d| d.name.as_str()) != Some(disconnected_name.as_str()) {
            return;
        }
    }

    if MIC_FALLBACK_FAILED_ATTEMPTS.load(Ordering::SeqCst) >= MAX_MIC_FALLBACK_ATTEMPTS {
        warn!(
            "[MIC_FALLBACK] {} failed attempts reached — giving up on '{}' (terminal event already announced)",
            MAX_MIC_FALLBACK_ATTEMPTS, disconnected_name
        );
        return;
    }

    if MIC_SWAP_IN_PROGRESS
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        info!(
            "[MIC_FALLBACK] Swap already in progress — skipping fallback for '{}'",
            disconnected_name
        );
        return;
    }

    // Guard that clears MIC_SWAP_IN_PROGRESS on any return path below so a
    // panic or early return can't leave the flag stuck.
    struct SwapGuard;
    impl Drop for SwapGuard {
        fn drop(&mut self) {
            MIC_SWAP_IN_PROGRESS.store(false, Ordering::SeqCst);
        }
    }
    let _guard = SwapGuard;

    info!(
        "[MIC_FALLBACK] Starting fallback from disconnected device '{}'",
        disconnected_name
    );

    // Let macOS finish swapping the system default input away from the dead
    // device. 150ms is enough in practice for the built-in mic to become the
    // default when an explicitly-selected BT device disconnects.
    tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

    // A Stop-A/Start-B during the sleep swapped our session out. Bail silently —
    // emitting or spending the recovery budget here would fire against B with
    // A's device. Covers the default_input_device() error branch below.
    if !session_live(&session) {
        info!(
            "[MIC_FALLBACK] Session no longer live after wait — aborting fallback for '{}'",
            disconnected_name
        );
        return;
    }

    // Query the current system default input. If it still reports the
    // disconnected device, back off once more and re-query — this handles
    // the edge case where the OS hasn't propagated the change yet.
    #[cfg(target_os = "linux")]
    let fallback = linux_default_device(true).await;
    #[cfg(not(target_os = "linux"))]
    let fallback = default_input_device();
    #[cfg(target_os = "linux")]
    if !session_live(&session) { return; }
    let fallback_name = match fallback {
        Ok(dev) => dev.name,
        Err(e) => {
            error!("[MIC_FALLBACK] Failed to query default input device: {}", e);
            let _ = app.emit(
                "mic-swap-failed",
                serde_json::json!({
                    "error": format!("Failed to query default input: {}", e),
                    "device_name": disconnected_name,
                    "device_label": super::devices::device_label(&disconnected_name),
                }),
            );
            let n = MIC_FALLBACK_FAILED_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
            if n == MAX_MIC_FALLBACK_ATTEMPTS {
                let _ = app.emit(
                    "mic-recovery-exhausted",
                    serde_json::json!({ "device_name": disconnected_name, "device_label": super::devices::device_label(&disconnected_name) }),
                );
            }
            return;
        }
    };

    let fallback_name = if fallback_name == disconnected_name {
        warn!(
            "[MIC_FALLBACK] Default input still reports disconnected device '{}' — retrying after 300ms",
            disconnected_name
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
        if !session_live(&session) {
            info!("[MIC_FALLBACK] Session no longer live after retry wait — aborting fallback for '{}'", disconnected_name);
            return;
        }
        #[cfg(target_os = "linux")]
        let fallback = linux_default_device(true).await;
        #[cfg(not(target_os = "linux"))]
        let fallback = default_input_device();
        #[cfg(target_os = "linux")]
        if !session_live(&session) { return; }
        match fallback {
            Ok(dev) if dev.name != disconnected_name => dev.name,
            Ok(dev) => {
                error!(
                    "[MIC_FALLBACK] Default input still '{}' after retry — aborting fallback",
                    dev.name
                );
                let _ = app.emit(
                    "mic-swap-failed",
                    serde_json::json!({
                        "error": "System default input still reports disconnected device after retry",
                        "device_name": disconnected_name,
                        "device_label": super::devices::device_label(&disconnected_name),
                    }),
                );
                let n = MIC_FALLBACK_FAILED_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                if n == MAX_MIC_FALLBACK_ATTEMPTS {
                    let _ = app.emit(
                        "mic-recovery-exhausted",
                        serde_json::json!({ "device_name": disconnected_name, "device_label": super::devices::device_label(&disconnected_name) }),
                    );
                }
                return;
            }
            Err(e) => {
                error!(
                    "[MIC_FALLBACK] Failed to re-query default input device: {}",
                    e
                );
                let _ = app.emit(
                    "mic-swap-failed",
                    serde_json::json!({
                        "error": format!("Failed to re-query default input: {}", e),
                        "device_name": disconnected_name,
                        "device_label": super::devices::device_label(&disconnected_name),
                    }),
                );
                let n = MIC_FALLBACK_FAILED_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                if n == MAX_MIC_FALLBACK_ATTEMPTS {
                    let _ = app.emit(
                        "mic-recovery-exhausted",
                        serde_json::json!({ "device_name": disconnected_name, "device_label": super::devices::device_label(&disconnected_name) }),
                    );
                }
                return;
            }
        }
    } else {
        fallback_name
    };

    info!(
        "[MIC_FALLBACK] Falling back '{}' → '{}'",
        disconnected_name, fallback_name
    );

    // macOS Core Audio pre-wake for the hot-swap path — before we call the
    // rebuild path (which internally calls `AudioDeviceStart` on the new
    // mic), play 150ms of digital silence through the current system
    // output device to force the Core Audio hardware unit out of its idle
    // power state. Without this, `AudioDeviceStart` can return `noErr` but
    // the IO proc will not fire for 10-30 seconds until some other audio
    // nudges the hardware awake — the "backend idle until you play YouTube"
    // symptom from earlier testing.
    //
    // `wake_audio_connection_for_swap` has a built-in fallback: if the
    // current system device name doesn't enumerate (e.g. the BT output just
    // disappeared), it plays through `default_output_device()` instead,
    // which on macOS will now be the built-in speakers — exactly the
    // hardware unit we want to wake for the fallback mic.
    //
    // Non-fatal: on error we log and proceed to the swap anyway. A failed
    // wake is strictly better than no wake.
    #[cfg(target_os = "macos")]
    {
        // Read from the captured session directly (no manager lock) — this
        // stays correct even if the global manager has since been swapped by
        // a Stop/Start of a different session.
        let sys_device_name = session.get_system_device().map(|d| d.name.clone());
        if let Some(name) = sys_device_name {
            match super::recording_manager::wake_audio_connection_for_swap(&name).await {
                Ok(()) => info!("[MIC_FALLBACK] Pre-swap audio wake completed"),
                Err(e) => warn!(
                    "[MIC_FALLBACK] Pre-swap audio wake failed: {} — proceeding anyway",
                    e
                ),
            }
        } else {
            log::debug!("[MIC_FALLBACK] No system device recorded — skipping pre-swap wake");
        }
    }

    // Stop may have started during the sleeps above — bail before touching
    // the (possibly already taken) manager.
    if !session_live(&session) {
        info!(
            "[MIC_FALLBACK] Recording stopping — aborting fallback for '{}'",
            disconnected_name
        );
        return;
    }

    // perform_mic_hot_swap_task performs its own retry-once logic on failure
    // and emits the mic-device-switched / mic-swap-failed events, so we can
    // just delegate here. It does NOT touch MIC_SWAP_IN_PROGRESS internally.
    match perform_mic_hot_swap_task(fallback_name.clone(), &disconnected_name, &session, app.clone()).await {
        Ok(false) => {},
        Ok(true) => {
            info!(
                "[MIC_FALLBACK] Fallback complete: now recording via '{}'",
                fallback_name
            );
            MIC_FALLBACK_FAILED_ATTEMPTS.store(0, Ordering::SeqCst);
        }
        Err(e) => {
            error!("[MIC_FALLBACK] Fallback swap failed: {}", e);
            if !session_live(&session) {
                return;
            }
            let n = MIC_FALLBACK_FAILED_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
            if n == MAX_MIC_FALLBACK_ATTEMPTS {
                let _ = app.emit(
                    "mic-recovery-exhausted",
                    serde_json::json!({ "device_name": disconnected_name, "device_label": super::devices::device_label(&disconnected_name) }),
                );
            }
        }
    }
}

#[cfg(test)]
mod device_resolution_tests {
    use super::*;
    use crate::audio::AudioDevice;
    use anyhow::anyhow;

    fn input(name: &str) -> AudioDevice {
        AudioDevice::new(name.to_string(), DeviceType::Input)
    }

    fn output(name: &str) -> AudioDevice {
        AudioDevice::new(name.to_string(), DeviceType::Output)
    }

    const IDS: [&str; 4] = [
        "alsa_input.usb-1.analog-stereo",
        "Microphone (Realtek High Definition Audio)",
        "MacBook Pro Microphone",
        "Speakers (USB Audio)",
    ];

    #[test]
    fn selected_available_mic_wins_over_the_default() {
        for id in IDS {
            let choice = choose_microphone(
                Some(id),
                |d| d.name == id,
                || Ok(input("some.other.default")),
            );
            match choice {
                MicChoice::Requested(d) => {
                    assert_eq!(d.name, id);
                    assert_eq!(d.device_type, DeviceType::Input);
                }
                _ => panic!("'{id}' should resolve to itself"),
            }
        }
    }

    #[test]
    fn missing_selected_mic_falls_back_to_the_default() {
        let choice = choose_microphone(Some("gone"), |_| false, || Ok(input("def")));
        match choice {
            MicChoice::Default(d) => assert_eq!(d.name, "def"),
            _ => panic!("expected default fallback"),
        }
    }

    #[test]
    fn no_request_follows_the_default_without_enumerating() {
        let choice = choose_microphone(
            None,
            |_| panic!("must not enumerate"),
            || Ok(input("def")),
        );
        assert!(matches!(choice, MicChoice::Default(d) if d.name == "def"));
    }

    #[test]
    fn unavailable_default_is_reported_as_unavailable_not_replaced() {
        let choice = choose_microphone(None, |_| true, || Err(anyhow!("excluded")));
        assert!(matches!(choice, MicChoice::Unavailable(_)));
    }

    #[test]
    fn selected_system_output_wins_over_the_default() {
        for id in IDS {
            let device = choose_system(Some(id), || Ok(output("some.other.default")))
                .expect("a requested output resolves");
            assert_eq!(device.name, id);
            assert_eq!(device.device_type, DeviceType::Output);
        }
    }

    #[test]
    fn no_request_follows_the_default_output() {
        let device = choose_system(None, || Ok(output("def"))).expect("default output");
        assert_eq!(device.name, "def");
        assert!(choose_system(None, || Err(anyhow!("none"))).is_none());
    }

    #[test]
    fn empty_requested_id_follows_the_default() {
        let device = choose_system(Some("  "), || Ok(output("def"))).expect("default output");
        assert_eq!(device.name, "def");
    }
}

#[cfg(test)]
mod stop_admission_tests {
    use super::*;

    #[test]
    fn only_one_stop_takes_the_manager_and_loser_keeps_owner_flag() {
        let stopping = AtomicBool::new(false);
        let mut manager = Some(42);
        let (value, owner) = take_for_stop(&mut manager, &stopping, true, |_| true).unwrap().unwrap();
        assert_eq!(value, 42);
        assert!(matches!(take_for_stop(&mut manager, &stopping, true, |_| true).unwrap(), Err(StopOutcome::AlreadyStopping)));
        assert!(stopping.load(Ordering::SeqCst));
        drop(owner);
        assert!(!stopping.load(Ordering::SeqCst));
    }

    #[test]
    fn racing_stops_have_one_owner_until_both_attempt_admission() {
        let stopping = AtomicBool::new(false);
        let manager = Mutex::new(Some(42));
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2).map(|_| scope.spawn(|| {
                barrier.wait();
                let result = take_for_stop(&mut manager.lock().unwrap(), &stopping, true, |_| true).unwrap();
                barrier.wait();
                match result {
                    Ok((42, _guard)) => true,
                    Err(StopOutcome::AlreadyStopping) => false,
                    other => panic!("Unexpected admission: {:?}", other),
                }
            })).collect();
            let owners = handles.into_iter().map(|h| h.join().unwrap()).filter(|owned| *owned).count();
            assert_eq!(owners, 1);
        });
        assert!(!stopping.load(Ordering::SeqCst));
        assert!(manager.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn aborting_owner_releases_the_stop_claim() {
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = stopping.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut manager = Some(42);
            let (_manager, _guard) = take_for_stop(&mut manager, &worker_stopping, true, |_| true).unwrap().unwrap();
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready_rx.await.unwrap();
        assert!(stopping.load(Ordering::SeqCst));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!stopping.load(Ordering::SeqCst));
    }

    #[test]
    fn stop_outcomes_match_the_ipc_contract() {
        for (outcome, wire) in [
            (StopOutcome::Stopped, "stopped"),
            (StopOutcome::AlreadyStopping, "already_stopping"),
            (StopOutcome::NotActive, "not_active"),
        ] {
            assert_eq!(serde_json::to_value(outcome).unwrap(), wire);
        }
    }

    #[test]
    fn stale_and_idle_stops_leave_resources_untouched() {
        let stopping = AtomicBool::new(false);
        let mut manager = Some(42);
        assert!(matches!(take_for_stop(&mut manager, &stopping, true, |_| false).unwrap(), Err(StopOutcome::NotActive)));
        assert_eq!(manager, Some(42));
        assert!(!stopping.load(Ordering::SeqCst));
        assert!(matches!(take_for_stop(&mut manager, &stopping, false, |_| true).unwrap(), Err(StopOutcome::NotActive)));
        assert_eq!(manager, Some(42));
    }

    #[test]
    fn missing_active_manager_is_an_error_and_releases_claim() {
        let stopping = AtomicBool::new(false);
        let mut manager: Option<i32> = None;
        assert!(take_for_stop(&mut manager, &stopping, true, |_| true).is_err());
        assert!(!stopping.load(Ordering::SeqCst));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_audio_loss_tests {
    use super::linux_audio_loss_expired;
    use tokio::time::{Duration, Instant};

    #[test]
    fn total_loss_gets_ten_seconds_and_any_healthy_role_resets_it() {
        let start = Instant::now();
        let mut since = None;
        assert!(!linux_audio_loss_expired(&mut since, true, start));
        assert!(!linux_audio_loss_expired(&mut since, true, start + Duration::from_secs(9)));
        assert!(linux_audio_loss_expired(&mut since, true, start + Duration::from_secs(10)));
        assert!(!linux_audio_loss_expired(&mut since, false, start + Duration::from_secs(11)));
        assert_eq!(since, None);
        assert!(!linux_audio_loss_expired(&mut since, true, start + Duration::from_secs(12)));
        assert!(!linux_audio_loss_expired(&mut since, true, start + Duration::from_secs(21)));
        assert!(linux_audio_loss_expired(&mut since, true, start + Duration::from_secs(22)));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_recovery_tests {
    use super::*;
    use std::future::ready;
    use super::super::stream::linux_clock_tests::test_stream;

    fn input(name: &str) -> Arc<AudioDevice> {
        Arc::new(AudioDevice::new(name.into(), DeviceType::Input))
    }

    #[tokio::test]
    async fn live_native_source_missing_after_disconnect_uses_default() {
        let mut attempts = (String::new(), 0);
        let replaced = std::cell::Cell::new(false);
        let result = attempt_linux_recovery(true, true, input("missing"), &mut attempts,
            |device| { assert_eq!(device.name, "missing"); ready(Ok(false)) },
            || ready(Ok(AudioDevice::new("replacement".into(), DeviceType::Input))),
            |device| {
                assert_eq!(device.name, "replacement");
                replaced.set(true);
                ready(Ok(()))
            },
        ).await.unwrap();
        assert_eq!(result.expect("a live worker cannot establish source availability").name, "replacement");
        assert!(replaced.get());
        assert_eq!(attempts, (String::new(), 0));
    }

    #[tokio::test]
    async fn live_native_source_reappeared_after_disconnect_is_not_reopened() {
        let mut attempts = ("previous".into(), 2);
        let inspected = std::cell::Cell::new(false);
        let result = attempt_linux_recovery(true, true, input("active"), &mut attempts,
            |_| { inspected.set(true); ready(Ok(true)) },
            || -> std::future::Ready<Result<AudioDevice, String>> { panic!("a present source must remain pinned") },
            |_| -> std::future::Ready<Result<(), String>> { panic!("a live present source must not restart") },
        ).await.unwrap();
        assert!(inspected.get());
        assert!(result.is_none());
        assert_eq!(attempts, ("previous".into(), 2));
    }

    #[tokio::test]
    async fn healthy_native_capture_does_not_inspect_or_replace() {
        let mut attempts = (String::new(), 0);
        let result = attempt_linux_recovery(true, false, input("active"), &mut attempts,
            |_| -> std::future::Ready<Result<bool, String>> { panic!("healthy capture must not enumerate") },
            || -> std::future::Ready<Result<AudioDevice, String>> { panic!("healthy capture must not query the default") },
            |_| std::future::ready(Err("healthy capture must not be replaced".into())),
        ).await.unwrap();
        assert!(result.is_none());
        assert_eq!(attempts, (String::new(), 0));
    }

    #[tokio::test]
    async fn unknown_inventory_does_not_select_a_default_or_replace() {
        for working in [false, true] {
            let mut attempts = ("previous".into(), 2);
            let inspected = std::cell::Cell::new(false);
            let result = attempt_linux_recovery(working, true, input("active"), &mut attempts,
                |_| { inspected.set(true); ready(Err("enumeration unavailable".into())) },
                || -> std::future::Ready<Result<AudioDevice, String>> { panic!("unknown inventory is not confirmed absence") },
                |_| -> std::future::Ready<Result<(), String>> { panic!("unknown inventory must not replace capture") },
            ).await.unwrap();
            assert!(inspected.get());
            assert!(result.is_none());
            assert_eq!(attempts, ("previous".into(), 2));
        }
    }

    #[tokio::test]
    async fn native_recovery_attempts_a_fourth_replacement_and_resets_on_success() {
        for working in [false, true] {
            let replacements = std::cell::Cell::new(0);
            let mut attempts = (String::new(), 0);
            for attempt in 1..=4 {
                let result = attempt_linux_recovery(working, true, input("missing"), &mut attempts,
                    |_| ready(Ok(false)),
                    || ready(Ok(AudioDevice::new("replacement".into(), DeviceType::Input))),
                    |device| {
                        assert_eq!(device.name, "replacement");
                        replacements.set(replacements.get() + 1);
                        std::future::ready(if attempt < 4 { Err("not ready".into()) } else { Ok(()) })
                    },
                ).await;
                assert_eq!(replacements.get(), attempt);
                if attempt < 4 {
                    assert!(result.is_err());
                    assert_eq!(attempts, ("replacement".into(), attempt));
                } else {
                    assert_eq!(result.unwrap().unwrap().name, "replacement");
                    assert_eq!(attempts, (String::new(), 0));
                }
            }
        }
    }

    #[tokio::test]
    async fn present_native_device_is_reopened_without_querying_the_default() {
        let mut attempts = ("active".into(), 3);
        let result = attempt_linux_recovery(false, false, input("active"), &mut attempts,
            |device| { assert_eq!(device.name, "active"); ready(Ok(true)) },
            || -> std::future::Ready<Result<AudioDevice, String>> { panic!("explicit present device must remain pinned") },
            |device| {
                assert_eq!(device.name, "active");
                std::future::ready(Ok(()))
            },
        ).await.unwrap().unwrap();
        assert_eq!(result.name, "active");
        assert_eq!(attempts, (String::new(), 0));
    }

    #[tokio::test]
    async fn unresolved_default_is_retryable_without_replacing_capture() {
        for working in [false, true] {
            let mut attempts = (String::new(), 0);
            for default in [Err("no default".into()), Ok((*input("missing")).clone())] {
                assert!(attempt_linux_recovery(working, true, input("missing"), &mut attempts,
                    |_| ready(Ok(false)), || ready(default),
                    |_| -> std::future::Ready<Result<(), String>> { panic!("an unresolved default must not replace capture") },
                ).await.is_err());
            }
            assert_eq!(attempts, ("missing".into(), 2));
        }
    }

    #[test]
    fn backend_routing_preserves_empty_slot_legacy_retries() {
        use super::super::stream::LinuxStreamKind;
        for failures in [0, 1, MAX_MIC_FALLBACK_ATTEMPTS] {
            assert!(!linux_mic_uses_legacy_recovery(Some(LinuxStreamKind::Pulse), failures));
            assert!(linux_mic_uses_legacy_recovery(Some(LinuxStreamKind::Cpal), failures));
            assert_eq!(linux_mic_uses_legacy_recovery(None, failures), failures > 0);
        }
    }

    #[tokio::test]
    async fn stale_disconnect_cannot_take_a_replacement_microphone() {
        struct Reset {
            manager: Option<RecordingManager>,
            worker: tokio::task::AbortHandle,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                *RECORDING_MANAGER.lock().unwrap() = self.manager.take();
                self.worker.abort();
            }
        }
        let mut manager = super::super::RecordingManager::new();
        let session = manager.get_state().clone();
        session.start_recording().unwrap();
        let device = Arc::new(AudioDevice::new("replacement".into(), DeviceType::Input));
        let worker = tokio::spawn(std::future::pending());
        let abort = worker.abort_handle();
        let stream = test_stream("replacement", Arc::new(AtomicBool::new(false)), worker);
        manager.set_mic_stream_after_swap(stream, device, None);
        let previous = RECORDING_MANAGER.lock().unwrap().replace(manager);
        let _reset = Reset { manager: previous, worker: abort };
        let result = tokio::time::timeout(std::time::Duration::from_millis(100),
            do_mic_swap("default", "disconnected", &session)).await.unwrap().unwrap();
        assert!(!result);
        let guard = RECORDING_MANAGER.lock().unwrap();
        assert_eq!(guard.as_ref().unwrap().active_stream_count(), 1);
        assert_eq!(session.get_microphone_device().unwrap().name, "replacement");
    }
}

#[cfg(test)]
mod live_command_tests {
    #[test]
    fn gesture_explicit_fallback_retains_actual_device_notification_decision() {
        let mut actual = super::super::devices::AudioDevice::new("Default mic".into(), super::super::devices::DeviceType::Input);
        assert!(super::explicit_microphone_fallback(Some("Missing (input)"), &actual));
        assert!(!super::explicit_microphone_fallback(None, &actual));
        assert!(!super::explicit_microphone_fallback(Some("Default mic (input)"), &actual));
        actual.identity_ambiguous = true;
        assert!(super::explicit_microphone_fallback(Some("Default mic (input)"), &actual));
    }
    #[tokio::test]
    async fn gesture_preparation_rechecks_authority_before_capture_without_capture() {
        let epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let guard_epoch = epoch.clone();
        let check: super::CaptureAuthority = std::sync::Arc::new(move || {
            if guard_epoch.load(std::sync::atomic::Ordering::SeqCst) == 1 { Ok(()) } else { Err("stale gesture".into()) }
        });
        let mut lifecycle = super::super::recording_session::Lifecycle::new();
        let reserved = lifecycle.reserve(super::super::recording_session::StartRoute::Gesture).unwrap();
        let result = super::prepare_with_capture_authority(async {
            tokio::task::yield_now().await;
            epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            "synthetic prepared engine"
        }, Some(&check)).await;
        assert!(result.is_err());
        lifecycle.finish(&reserved);
        assert!(lifecycle.snapshot().session.is_none());
        assert_eq!(super::prepare_with_capture_authority(async { "manual/hotkey" }, None).await.unwrap(), "manual/hotkey");
    }

    use super::*;
    use crate::audio::recording_saver::RecordingSaver;
    use crate::audio::transcription::provider::{
        TranscriptResult, TranscriptionError, TranscriptionProvider,
    };
    use crate::audio::transcription::TranscriptionEngine;
    use crate::database::{manager::DatabaseManager, repositories::setting::SettingsRepository};
    use tauri::Listener;

    // Restore the existing command globals even when a test assertion unwinds.
    struct Restore {
        manager: Option<RecordingManager>,
        task: Option<JoinHandle<Result<(), String>>>,
        engine: Option<TranscriptionEngine>,
        active: bool,
        stopping: bool,
        language: String,
        lifecycle: Option<super::super::recording_session::Lifecycle>,
    }
    impl Restore {
        fn capture() -> Self {
            Self {
                manager: RECORDING_MANAGER.lock().unwrap().take(),
                task: TRANSCRIPTION_TASK.lock().unwrap().take(),
                engine: RECORDING_ENGINE.lock().unwrap().take(),
                active: IS_RECORDING.swap(false, Ordering::SeqCst),
                stopping: IS_RECORDING_STOPPING.swap(false, Ordering::SeqCst),
                language: crate::LANGUAGE_PREFERENCE.lock().unwrap().clone(),
                lifecycle: Some(std::mem::replace(
                    &mut *SESSION.lock().unwrap(),
                    super::super::recording_session::Lifecycle::new(),
                )),
            }
        }
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(task) = TRANSCRIPTION_TASK.lock().unwrap().take() {
                task.abort();
            }
            *RECORDING_MANAGER.lock().unwrap() = self.manager.take();
            *TRANSCRIPTION_TASK.lock().unwrap() = self.task.take();
            *RECORDING_ENGINE.lock().unwrap() = self.engine.take();
            *SESSION.lock().unwrap() = self.lifecycle.take().unwrap();
            IS_RECORDING.store(self.active, Ordering::SeqCst);
            IS_RECORDING_STOPPING.store(self.stopping, Ordering::SeqCst);
            *crate::LANGUAGE_PREFERENCE.lock().unwrap() = self.language.clone();
        }
    }
    struct Controlled {
        mode: u8,
        count: std::sync::atomic::AtomicUsize,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl TranscriptionProvider for Controlled {
        async fn transcribe(
            &self,
            _: Vec<f32>,
            language: Option<String>,
        ) -> Result<TranscriptResult, TranscriptionError> {
            assert_eq!(language.as_deref(), Some("ru"));
            let index = self.count.fetch_add(1, Ordering::SeqCst);
            if index == 1 {
                self.entered.notify_one();
                match self.mode {
                    1 => {
                        return Err(TranscriptionError::EngineFailed(
                            "controlled command failure".into(),
                        ))
                    }
                    2 => self.release.notified().await,
                    3 => panic!("controlled command worker panic"),
                    _ => {}
                }
            }
            Ok(TranscriptResult {
                text: format!("synthetic segment {index}"),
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
    async fn mock_app(root: &std::path::Path) -> AppHandle<tauri::test::MockRuntime> {
        let db = DatabaseManager::new(
            root.join("test.sqlite").to_str().unwrap(),
            root.join("absent.sqlite").to_str().unwrap(),
        )
        .await
        .unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        app.manage(crate::state::AppState { db_manager: db });
        app.handle().clone()
    }
    fn seed(
        folder: &std::path::Path,
        mode: u8,
        app: AppHandle<tauri::test::MockRuntime>,
    ) -> Arc<Controlled> {
        let mut saver = RecordingSaver::test_folder(folder.into());
        saver.set_transcription_identity("gigaam".into(), "v3_ctc".into(), Some("ru".into()));
        let manager = RecordingManager::with_test_saver(saver.clone());
        manager.get_state().start_recording().unwrap();
        let provider = Arc::new(Controlled {
            mode,
            count: std::sync::atomic::AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let engine = TranscriptionEngine::Provider(provider.clone());
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let worker = transcription::start_transcription_task(
            app,
            receiver,
            engine.clone(),
            Some("ru".into()),
            saver,
        );
        for id in [1, 2] {
            sender
                .send(crate::audio::AudioChunk {
                    data: vec![0.1; 16000],
                    sample_rate: 16000,
                    timestamp: id as f64,
                    chunk_id: id,
            source_span: None,
            live_transcript: None,
                    device_type: super::super::recording_state::DeviceType::Microphone,
                })
                .unwrap();
        }
        drop(sender);
        *RECORDING_MANAGER.lock().unwrap() = Some(manager);
        *TRANSCRIPTION_TASK.lock().unwrap() = Some(worker);
        *RECORDING_ENGINE.lock().unwrap() = Some(engine);
        let mut lifecycle = SESSION.lock().unwrap();
        let reference = lifecycle
            .reserve(super::super::recording_session::StartRoute::OrdinaryUi)
            .unwrap();
        lifecycle.confirm(&reference);
        IS_RECORDING.store(true, Ordering::SeqCst);
        provider
    }
    fn args() -> RecordingArgs {
        RecordingArgs {
            save_path: String::new(),
        }
    }
    fn json(folder: &std::path::Path, name: &str) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(folder.join(name)).unwrap()).unwrap()
    }

    fn discard_seed(root: &std::path::Path) -> (super::super::recording_session::SessionRef, String) {
        let mut lifecycle = SESSION.lock().unwrap();
        let reference = lifecycle.reserve(super::super::recording_session::StartRoute::Hotkey).unwrap();
        lifecycle.confirm(&reference);
        let (_, discard, _, _) = lifecycle.issue_start_prompt_with_discard(true).unwrap();
        assert!(lifecycle.activate_notification(&discard.unwrap()).unwrap().is_some());
        let operation = lifecycle.operation().unwrap();
        drop(lifecycle);
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("metadata.json"), serde_json::to_vec(&serde_json::json!({"session_key":reference.session_id})).unwrap()).unwrap();
        std::fs::write(root.join("transcripts.json"), b"synthetic").unwrap();
        *RECORDING_MANAGER.lock().unwrap() = Some(RecordingManager::with_test_saver(RecordingSaver::test_folder(root.into())));
        IS_RECORDING.store(true, Ordering::SeqCst);
        (reference, operation)
    }
    #[tokio::test]
    async fn discard_command_commit_failure_never_stops_or_deletes_and_retry_keeps_operation() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap(); let app = mock_app(root.path()).await;
        let folder = root.path().join("cancelled");
        let (reference, operation) = discard_seed(&folder);
        let state = app.state::<crate::state::AppState>(); let pool = state.db_manager.pool();
        sqlx::query("CREATE TRIGGER synthetic_intent_failure BEFORE INSERT ON recording_discard_intents BEGIN SELECT RAISE(ABORT, 'synthetic'); END").execute(pool).await.unwrap();
        assert!(dispatch_discard(&app).await.is_err());
        assert!(folder.join("transcripts.json").exists());
        assert!(IS_RECORDING.load(Ordering::SeqCst));
        assert!(RECORDING_MANAGER.lock().unwrap().is_some());
        assert!(!SESSION.lock().unwrap().stopping());
        assert_eq!(SESSION.lock().unwrap().operation().as_deref(), Some(operation.as_str()));
        assert!(StartReservation::new(super::super::recording_session::StartRoute::OrdinaryUi).is_err());
        sqlx::query("DROP TRIGGER synthetic_intent_failure").execute(pool).await.unwrap();
        autorecord_retry_cleanup_v1(app.clone(), reference.clone(), operation.clone()).await.unwrap();
        assert!(!folder.exists());
        let snapshot = autorecord_snapshot_v1().await;
        assert_eq!(snapshot.phase, "cleanup_pending");
        let pending = snapshot.pending_ack.unwrap(); assert_eq!(pending.kind, "cleanup");
        assert_eq!(pending.payload.operation_id, operation);
        let ack = super::super::recording_session::Ack { version: 1, runtime_id: snapshot.runtime_id, session: reference,
            operation_id: operation, layer: "indexeddb_recovery".into(), outcome: "complete".into(), meeting_id: None, error_code: None };
        autorecord_ack_v1(app.clone(), ack).await.unwrap();
        let done = autorecord_snapshot_v1().await;
        assert_eq!(done.phase, "idle"); assert_eq!(done.last_outcome.unwrap().outcome, "discarded");
        assert!(StartReservation::new(super::super::recording_session::StartRoute::OrdinaryUi).is_ok());
    }
    #[tokio::test]
    async fn discard_command_worker_timeout_keeps_inventory_and_retry_waits_for_join() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap(); let app = mock_app(root.path()).await;
        let folder = root.path().join("cancelled");
        let (_, operation) = discard_seed(&folder);
        let gate = Arc::new(tokio::sync::Notify::new()); let writer_gate = gate.clone();
        let late = folder.join("transcripts.json");
        *TRANSCRIPTION_TASK.lock().unwrap() = Some(tokio::spawn(async move {
            writer_gate.notified().await; std::fs::write(late, b"synthetic late writer").unwrap(); Ok(())
        }));
        let state = app.state::<crate::state::AppState>(); let pool = state.db_manager.pool();
        assert_eq!(execute_discard_with_timeout(&app, pool, std::time::Duration::from_millis(5)).await.unwrap_err(), "transcription_writer_pending");
        assert!(TRANSCRIPTION_TASK.lock().unwrap().is_some()); assert!(folder.join("metadata.json").exists());
        assert!(folder.join("transcripts.json").exists());
        gate.notify_one();
        execute_discard_with_timeout(&app, pool, std::time::Duration::from_secs(1)).await.unwrap();
        assert!(!folder.exists());
        assert_eq!(autorecord_snapshot_v1().await.pending_ack.unwrap().payload.operation_id, operation);
    }
    #[tokio::test]
    async fn discard_command_pipeline_timeout_preserves_writer_owner_for_retry() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let folder = root.path().join("cancelled");
        discard_seed(&folder);
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let late = folder.join("transcripts.json");
        let task = tokio::spawn(async move {
            gate.notified().await;
            std::fs::write(late, b"synthetic pipeline writer")?;
            Ok(())
        });
        RECORDING_MANAGER.lock().unwrap().as_mut().unwrap().set_discard_test_task(task);
        let state = app.state::<crate::state::AppState>();
        assert_eq!(execute_discard_with_timeout(&app, state.db_manager.pool(), std::time::Duration::from_millis(5)).await.unwrap_err(), "recording_stop_pending");
        assert!(RECORDING_MANAGER.lock().unwrap().is_some());
        assert!(folder.join("metadata.json").exists());
        assert!(folder.join("transcripts.json").exists());
        release.notify_one();
        execute_discard_with_timeout(&app, state.db_manager.pool(), std::time::Duration::from_secs(1)).await.unwrap();
        assert!(!folder.exists());
    }
    #[tokio::test]
    async fn discard_reconcile_does_not_expose_idle_before_the_next_pending_intent() {
        use crate::database::repositories::recording_discard::{RecordingDiscardRepository as Repo, DiscardIntent};
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let state = app.state::<crate::state::AppState>();
        let pool = state.db_manager.pool();
        for (index, name) in ["ready-A", "pending-B"].into_iter().enumerate() {
            let intent = DiscardIntent {
                session: super::super::recording_session::SessionRef { session_id: name.into(), generation: (index+1).to_string() },
                operation_id: name.into(),
                inventory: super::super::recording_discard::Inventory { folder: root.path().join(name) },
                writers_stopped: false, native_artifacts: false, meeting_db: false, native_recovery: false, indexeddb_recovery: false,
            };
            Repo::insert(pool, &intent).await.unwrap();
            for layer in ["writers_stopped", "native_artifacts", "meeting_db", "native_recovery"] {
                Repo::proof(pool, name, layer).await.unwrap();
            }
            if index == 0 { Repo::proof(pool, name, "indexeddb_recovery").await.unwrap(); }
        }
        let snapshot = autorecord_reconcile_cleanup_v1(app.clone()).await.unwrap();
        assert_eq!(snapshot.phase, "cleanup_pending");
        assert_eq!(snapshot.session.unwrap().session_id, "pending-B");
        assert_eq!(Repo::pending(pool).await.unwrap().len(), 1);
        assert!(StartReservation::new(super::super::recording_session::StartRoute::OrdinaryUi).is_err());
    }
    #[tokio::test]
    async fn discard_native_audio_recovery_waits_and_rejects_before_any_writer() {
        use crate::database::repositories::recording_discard::{RecordingDiscardRepository as Repo, DiscardIntent};
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let folder = root.path().join("cancelled");
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        let metadata = br#"{"session_key":"cancelled"}"#;
        std::fs::write(folder.join("metadata.json"), metadata).unwrap();
        let checkpoint = folder.join(".checkpoints/audio_chunk_000.mp4");
        std::fs::write(&checkpoint, b"synthetic checkpoint; never invoke FFmpeg").unwrap();
        let state = app.state::<crate::state::AppState>();
        Repo::insert(state.db_manager.pool(), &DiscardIntent {
            session: super::super::recording_session::SessionRef { session_id: "cancelled".into(), generation: "1".into() },
            operation_id: "cancelled".into(),
            inventory: super::super::recording_discard::Inventory::capture(folder.clone(), "cancelled").unwrap(),
            writers_stopped: false, native_artifacts: false, meeting_db: false, native_recovery: false, indexeddb_recovery: false,
        }).await.unwrap();
        let guard = DISCARD_COORDINATOR.lock().await;
        let future = super::super::incremental_saver::recover_audio_from_checkpoints(app.clone(), folder.to_string_lossy().into_owned(), 48000);
        tokio::pin!(future);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(5), &mut future).await.is_err());
        drop(guard);
        assert_eq!(future.await.err().as_deref(), Some("recording_discarded"));
        assert_eq!(std::fs::read(folder.join("metadata.json")).unwrap(), metadata);
        assert_eq!(std::fs::read(checkpoint).unwrap(), b"synthetic checkpoint; never invoke FFmpeg");
        assert!(!folder.join("audio.mp4").exists());
    }
    #[tokio::test]
    async fn discard_command_outer_panic_or_cancel_never_turns_missing_handle_into_writer_proof() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        for cancel in [false, true] {
            *SESSION.lock().unwrap() = super::super::recording_session::Lifecycle::new();
            DISCARD_RECONCILED.store(false, Ordering::SeqCst);
            let root = tempfile::tempdir().unwrap(); let app = mock_app(root.path()).await;
            let folder = root.path().join("cancelled");
            let (_, operation) = discard_seed(&folder);
            let entered = Arc::new(tokio::sync::Notify::new()); let outer_entered = entered.clone();
            let release = Arc::new(tokio::sync::Notify::new()); let child_release = release.clone();
            let done = Arc::new(tokio::sync::Notify::new()); let child_done = done.clone();
            let late = folder.join("transcripts.json");
            let task = tokio::spawn(async move {
                // Model an outer task failing after spawning a file-writing child.
                tokio::spawn(async move {
                    child_release.notified().await;
                    std::fs::write(late, b"detached synthetic writer").unwrap();
                    child_done.notify_one();
                });
                outer_entered.notify_one();
                if cancel { std::future::pending::<()>().await; }
                panic!("synthetic outer dispatcher failure");
                #[allow(unreachable_code)] Ok(())
            });
            entered.notified().await;
            if cancel { task.abort(); }
            *TRANSCRIPTION_TASK.lock().unwrap() = Some(task);
            let state = app.state::<crate::state::AppState>(); let pool = state.db_manager.pool();
            for _ in 0..2 {
                assert_eq!(execute_discard_with_timeout(&app, pool, std::time::Duration::from_secs(1)).await.unwrap_err(), "transcription_writer_unproven_until_restart");
                assert!(folder.join("metadata.json").exists()); assert!(folder.join("transcripts.json").exists());
                assert_eq!(sqlx::query_scalar::<_, i64>("SELECT writers_stopped FROM recording_discard_intents WHERE operation_id=?").bind(&operation).fetch_one(pool).await.unwrap(), 0);
            }
            release.notify_one(); done.notified().await;
            assert_eq!(std::fs::read(folder.join("transcripts.json")).unwrap(), b"detached synthetic writer");
            assert!(execute_discard(&app, pool).await.is_err());
            assert!(folder.join("metadata.json").exists());
            // A real restart removes all old process workers. Simulate it only
            // after the synthetic detached writer has actually exited.
            *SESSION.lock().unwrap() = super::super::recording_session::Lifecycle::new();
            RECORDING_MANAGER.lock().unwrap().take(); IS_RECORDING.store(false, Ordering::SeqCst);
            let replay = autorecord_reconcile_cleanup_v1(app.clone()).await.unwrap();
            assert_eq!(replay.pending_ack.unwrap().payload.operation_id, operation);
            assert!(!folder.exists());
        }
    }

    #[tokio::test]
    async fn discard_command_restart_after_each_native_cleanup_proof_is_idempotent() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        for layer in ["writers_stopped", "native_artifacts", "meeting_db", "native_recovery"] {
            *SESSION.lock().unwrap() = super::super::recording_session::Lifecycle::new();
            DISCARD_RECONCILED.store(false, Ordering::SeqCst);
            let root = tempfile::tempdir().unwrap(); let app = mock_app(root.path()).await;
            let folder = root.path().join("cancelled");
            let (reference, operation) = discard_seed(&folder);
            let state = app.state::<crate::state::AppState>(); let pool = state.db_manager.pool();
            let statement = format!("CREATE TRIGGER synthetic_proof_failure BEFORE UPDATE OF {layer} ON recording_discard_intents BEGIN SELECT RAISE(ABORT, 'synthetic'); END");
            sqlx::query(&statement).execute(pool).await.unwrap();
            assert!(dispatch_discard(&app).await.is_err());
            sqlx::query("DROP TRIGGER synthetic_proof_failure").execute(pool).await.unwrap();
            // Simulate the new process: no surviving capture/writers or clocks.
            *SESSION.lock().unwrap() = super::super::recording_session::Lifecycle::new();
            RECORDING_MANAGER.lock().unwrap().take(); IS_RECORDING.store(false, Ordering::SeqCst);
            let snapshot = autorecord_reconcile_cleanup_v1(app.clone()).await.unwrap();
            assert_eq!(snapshot.phase, "cleanup_pending"); assert_eq!(snapshot.capture_confirmed_at_ms, None);
            assert_eq!(snapshot.session, Some(reference));
            assert_eq!(snapshot.pending_ack.unwrap().payload.operation_id, operation);
            assert!(!folder.exists());
        }
    }

    #[tokio::test]
    async fn actual_ack_requires_matching_committed_meeting_before_releasing_session() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        let submitted = Arc::new(Mutex::new(Vec::<crate::notifications::types::Notification>::new()));
        let captured = submitted.clone();
        *SAVED_NOTIFICATION_OBSERVER.lock().unwrap() = Some(Arc::new(move |notification| captured.lock().unwrap().push(notification)));
        struct ClearObserver;
        impl Drop for ClearObserver { fn drop(&mut self) { *SAVED_NOTIFICATION_OBSERVER.lock().unwrap() = None; } }
        let _clear = ClearObserver;
        let snapshot = {
            let mut lifecycle = SESSION.lock().unwrap();
            let reference = lifecycle.reserve(super::super::recording_session::StartRoute::OrdinaryUi).unwrap();
            lifecycle.confirm(&reference);
            lifecycle.stopping();
            lifecycle.require_save(None, "Synthetic ack proof".into(), vec![]);
            lifecycle.snapshot()
        };
        let reference = snapshot.session.clone().unwrap();
        let operation_id = snapshot.pending_ack.as_ref().unwrap().payload.operation_id.clone();
        let ack = |meeting_id: String| super::super::recording_session::Ack {
            version: 1, runtime_id: snapshot.runtime_id.clone(), session: reference.clone(),
            operation_id: operation_id.clone(), layer: "meeting_db".into(), outcome: "complete".into(),
            meeting_id: Some(meeting_id), error_code: None,
        };
        let state = app.state::<crate::state::AppState>();
        let unrelated = crate::database::repositories::transcript::TranscriptsRepository::save_transcript(
            state.db_manager.pool(), "Other synthetic meeting", &[], None, Some("other-session")
        ).await.unwrap();
        for meeting_id in ["nonexistent-meeting".to_string(), unrelated] {
            assert_eq!(autorecord_ack_v1(app.clone(), ack(meeting_id)).await.unwrap_err(), "unconfirmed_meeting_commit");
            assert_eq!(autorecord_snapshot_v1().await.phase, "finalizing_save");
            assert!(StartReservation::new(super::super::recording_session::StartRoute::OrdinaryUi).is_err());
        }
        let committed = crate::database::repositories::transcript::TranscriptsRepository::save_transcript(
            state.db_manager.pool(), "Synthetic ack proof", &[], None, Some(&reference.session_id)
        ).await.unwrap();
        assert!(submitted.lock().unwrap().is_empty());
        autorecord_ack_v1(app.clone(), ack(committed.clone())).await.unwrap();
        autorecord_ack_v1(app.clone(), ack(committed.clone())).await.unwrap();
        let notifications = submitted.lock().unwrap();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].body, "Recording saved");
        assert_eq!(notifications[0].actions.len(), 1);
        assert_eq!(notifications[0].actions[0].id, format!("meetily:open:{}", committed));
        drop(notifications);
        assert_eq!(autorecord_snapshot_v1().await.phase, "idle");
        assert!(StartReservation::new(super::super::recording_session::StartRoute::OrdinaryUi).is_ok());
    }

    #[tokio::test]
    async fn actual_stop_timeout_retains_operation_rejects_both_starts_and_retry_saves_final_segment(
    ) {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("meeting");
        std::fs::create_dir(&folder).unwrap();
        let app = mock_app(root.path()).await;
        let errors = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let copy = errors.clone();
        app.listen("transcription-error", move |event| {
            copy.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });
        let stopped = Arc::new(AtomicBool::new(false));
        let copy = stopped.clone();
        app.listen("recording-stopped", move |_| {
            copy.store(true, Ordering::SeqCst);
        });
        let provider = seed(&folder, 2, app.clone());
        let before_stop = autorecord_snapshot_v1().await;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            provider.entered.notified(),
        )
        .await
        .unwrap();
        let guard = StoppingGuard::new().unwrap();
        assert!(stop_recording_with_timeout(
            app.clone(),
            args(),
            std::time::Duration::from_millis(10)
        )
        .await
        .unwrap_err()
        .contains("already in progress"));
        assert!(RECORDING_MANAGER.lock().unwrap().is_some());
        drop(guard);
        let error =
            stop_recording_with_timeout(app.clone(), args(), std::time::Duration::from_millis(10))
                .await
                .unwrap_err();
        assert!(error.contains("timed out"));
        let pending = autorecord_snapshot_v1().await;
        assert_eq!(pending.session, before_stop.session);
        assert_eq!(pending.origin, before_stop.origin);
        assert_eq!(pending.phase, "retryable_save_failure");
        assert!(is_recording().await);
        let pending_session = RECORDING_MANAGER
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .get_state()
            .clone();
        assert!(!pending_session.is_recording());
        assert!(
            !session_live(&pending_session),
            "pending drain must not reopen capture through mic fallback"
        );
        assert!(RECORDING_MANAGER.lock().unwrap().is_some());
        assert!(TRANSCRIPTION_TASK.lock().unwrap().is_some());
        assert!(RECORDING_ENGINE.lock().unwrap().is_some());
        assert!(!stopped.load(Ordering::SeqCst));
        assert_eq!(
            json(&folder, "transcripts.json")["segments"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(errors
            .lock()
            .unwrap()
            .iter()
            .any(|event| event["provider"] == "gigaam" && event["phase"] == "shutdown"));
        assert!(start_recording_with_meeting_name(app.clone(), None)
            .await
            .unwrap_err()
            .contains("already in progress"));
        assert!(
            start_recording_with_devices_and_meeting(app.clone(), None, None, None)
                .await
                .unwrap_err()
                .contains("already in progress")
        );
        SettingsRepository::save_transcript_config(
            app.state::<crate::state::AppState>().db_manager.pool(),
            "localWhisper",
            "tiny",
        )
        .await
        .unwrap();
        *crate::LANGUAGE_PREFERENCE.lock().unwrap() = "en".into();
        provider.release.notify_one();
        stop_recording_with_timeout(app.clone(), args(), std::time::Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!is_recording().await);
        assert!(stopped.load(Ordering::SeqCst));
        let json = json(&folder, "transcripts.json");
        assert_eq!(json["segments"].as_array().unwrap().len(), 2);
        assert!(json["segments"][1].get("confidence").is_none());
        let metadata = self::json(&folder, "metadata.json");
        assert_eq!(metadata["transcription_model"], "v3_ctc");
        assert_eq!(metadata["transcription_language"], "ru");
    }

    #[tokio::test]
    async fn actual_stop_inference_and_join_errors_save_partial_without_completed() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        for mode in [1, 3] {
            let root = tempfile::tempdir().unwrap();
            let folder = root.path().join("meeting");
            std::fs::create_dir(&folder).unwrap();
            let app = mock_app(root.path()).await;
            let stopped = Arc::new(AtomicBool::new(false));
            let copy = stopped.clone();
            app.listen("recording-stopped", move |_| {
                copy.store(true, Ordering::SeqCst);
            });
            let errors = Arc::new(Mutex::new(Vec::new()));
            let error_events = errors.clone();
            app.listen("transcription-error", move |event| {
                error_events
                    .lock()
                    .unwrap()
                    .push(serde_json::from_str::<serde_json::Value>(event.payload()).unwrap());
            });
            seed(&folder, mode, app.clone());
            let error = stop_recording_with_timeout(app, args(), std::time::Duration::from_secs(5))
                .await
                .unwrap_err();
            assert!(error.contains("transcription failed"));
            let events = errors.lock().unwrap();
            let shutdown = events
                .iter()
                .find(|event| event["phase"] == "shutdown")
                .unwrap();
            assert!(shutdown["userMessage"]
                .as_str()
                .unwrap()
                .contains("saved locally"));
            assert!(shutdown["folder_path"].as_str().is_some());
            assert!(!is_recording().await);
            assert!(!stopped.load(Ordering::SeqCst));
            assert_eq!(json(&folder, "metadata.json")["status"], "error");
            assert_eq!(
                json(&folder, "transcripts.json")["segments"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn actual_stop_save_failure_retry_preserves_failed_transcription_outcome() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("meeting");
        std::fs::create_dir(&folder).unwrap();
        let app = mock_app(root.path()).await;
        let provider = seed(&folder, 1, app.clone());
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            provider.entered.notified(),
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(stop_recording_with_timeout(
            app.clone(),
            args(),
            std::time::Duration::from_secs(5)
        )
        .await
        .unwrap_err()
        .contains("save failed"));
        assert!(is_recording().await);
        assert!(RECORDING_MANAGER.lock().unwrap().is_some());
        assert!(RECORDING_ENGINE.lock().unwrap().is_some());
        std::fs::create_dir(&folder).unwrap();
        assert!(
            stop_recording_with_timeout(app, args(), std::time::Duration::from_secs(5))
                .await
                .unwrap_err()
                .contains("controlled command failure")
        );
        assert!(!is_recording().await);
        assert_eq!(json(&folder, "metadata.json")["status"], "error");
        assert_eq!(
            json(&folder, "transcripts.json")["segments"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn autorec24_end_stop_uses_full_native_save_and_database_ack() {
        use super::super::recording_session::{EndEffect,Ack};
        let _serial=super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore=Restore::capture();
        for automatic in [true,false] {
            let root=tempfile::tempdir().unwrap();let folder=root.path().join("meeting");std::fs::create_dir(&folder).unwrap();
            let app=mock_app(root.path()).await;seed(&folder,0,app.clone());
            let effect=SESSION.lock().unwrap().prepare_end_test(automatic);
            let effect=match effect {
                EndEffect::Prompt{stop_nonce,..}=>{
                    assert!(!automatic);assert!(SESSION.lock().unwrap().activate_notification_at(&stop_nonce,22000).unwrap().is_some());
                    assert!(IS_RECORDING.load(Ordering::SeqCst));SESSION.lock().unwrap().end_test_effect().unwrap()
                },effect=>effect,
            };
            let EndEffect::Stop{expected,attempt_id}=effect else {panic!("expected end stop")};
            SESSION.lock().unwrap().end_dispatch_failed(&expected,&attempt_id);
            let task=dispatch_end_policy_with_clock(&app,Some(22000)).await.expect("shared dispatcher schedules Stop");
            task.await.unwrap();
            assert!(!IS_RECORDING.load(Ordering::SeqCst));
            let snapshot=autorecord_snapshot_v1().await;assert_eq!(snapshot.phase,"finalizing_save");
            assert!(snapshot.last_outcome.as_ref().is_none_or(|o|Some(&o.session)!=snapshot.session.as_ref() || o.outcome!="saved"));
            let pending=snapshot.pending_ack.unwrap();assert!(pending.payload.native_saved);
            assert_eq!(json(&folder,"transcripts.json")["segments"].as_array().unwrap().len(),2);
            let reference=snapshot.session.unwrap();
            let state=app.state::<crate::state::AppState>();
            let committed=crate::database::repositories::transcript::TranscriptsRepository::save_transcript(state.db_manager.pool(),"Synthetic end save",&[],None,Some(&reference.session_id)).await.unwrap();
            autorecord_ack_v1(app.clone(),Ack{version:1,runtime_id:snapshot.runtime_id,session:reference,operation_id:pending.payload.operation_id,layer:"meeting_db".into(),outcome:"complete".into(),meeting_id:Some(committed),error_code:None}).await.unwrap();
            assert_eq!(autorecord_snapshot_v1().await.last_outcome.unwrap().outcome,"saved");
        }
    }
    #[tokio::test]
    async fn autorec24_continue_activation_prevents_shared_dispatch_without_touching_capture(){
        use super::super::recording_session::EndEffect;
        let _serial=super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;let _restore=Restore::capture();
        let root=tempfile::tempdir().unwrap();let folder=root.path().join("meeting");std::fs::create_dir(&folder).unwrap();
        let app=mock_app(root.path()).await;seed(&folder,0,app.clone());
        let EndEffect::Prompt{continue_nonce,..}=SESSION.lock().unwrap().prepare_end_test(false) else {panic!("prompt")};
        assert!(SESSION.lock().unwrap().activate_notification_at(&continue_nonce,22000).unwrap().is_some());
        assert!(dispatch_end_policy_with_clock(&app,Some(22000)).await.is_none());
        assert!(IS_RECORDING.load(Ordering::SeqCst));assert!(RECORDING_MANAGER.lock().unwrap().is_some());
        stop_recording_with_timeout(app,args(),std::time::Duration::from_secs(5)).await.unwrap();
    }
    #[tokio::test]
    async fn autorec24_reset_and_replacement_reject_delayed_stop_before_capture() {
        use super::super::recording_session::{EndEffect,StartRoute};
        let _serial=super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;let _restore=Restore::capture();
        let root=tempfile::tempdir().unwrap();let folder=root.path().join("meeting");std::fs::create_dir(&folder).unwrap();
        let app=mock_app(root.path()).await;seed(&folder,0,app.clone());
        let EndEffect::Stop{expected,attempt_id}=SESSION.lock().unwrap().prepare_end_test(true) else {panic!("end stop")};
        SESSION.lock().unwrap().end_dispatch_failed(&expected,&attempt_id);
        let engine=super::super::common::acquire_engine_lifecycle_lock().await;
        let task=dispatch_end_policy_with_clock(&app,Some(22000)).await.unwrap();
        let a=SESSION.lock().unwrap().speech_authority().unwrap();SESSION.lock().unwrap().speech_reset_at(&a,"continue",22001);
        drop(engine);task.await.unwrap();
        assert!(IS_RECORDING.load(Ordering::SeqCst));assert!(RECORDING_MANAGER.lock().unwrap().is_some());
        {let mut l=SESSION.lock().unwrap();l.finish(&expected.session);let next=l.reserve(StartRoute::OrdinaryUi).unwrap();l.confirm(&next);}
        let checked=expected.clone();
        assert!(stop_recording_expected_checked(app.clone(),args(),std::time::Duration::from_secs(5),Some(expected),move||SESSION.lock().unwrap().claim_end_stop_at(&checked,&attempt_id,22001)).await.is_err());
        assert!(IS_RECORDING.load(Ordering::SeqCst));assert!(RECORDING_MANAGER.lock().unwrap().is_some());
        stop_recording_with_timeout(app,args(),std::time::Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn hotkey_checked_stop_rejects_rebound_epoch_before_touching_capture() {
        use crate::hotkeys::{CommandTarget, NativeCommands};
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap(); let folder = root.path().join("meeting");
        std::fs::create_dir(&folder).unwrap(); let app = mock_app(root.path()).await;
        seed(&folder, 0, app.clone());
        let before = autorecord_snapshot_v1().await;
        let expected = super::super::recording_session::ExpectedSession { runtime_id: before.runtime_id.clone(), session: before.session.clone().unwrap() };
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(2));
        let target = NativeCommands(app.clone());
        assert!(target.stop(expected.clone(), epoch.clone(), 1).await.is_err());
        assert_eq!(autorecord_snapshot_v1().await.session, before.session);
        assert!(IS_RECORDING.load(Ordering::SeqCst));
        target.stop(expected, epoch, 2).await.unwrap();
        assert!(!IS_RECORDING.load(Ordering::SeqCst));
        assert!(autorecord_snapshot_v1().await.pending_ack.is_some());
    }

    #[tokio::test]
    async fn stale_expected_stop_keeps_current_manager_untouched() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("meeting");
        std::fs::create_dir(&folder).unwrap();
        let app = mock_app(root.path()).await;
        seed(&folder, 0, app.clone());
        let state = RECORDING_MANAGER
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .get_state()
            .clone();
        let snapshot = autorecord_snapshot_v1().await;
        let mut reference = snapshot.session.unwrap();
        reference.generation = "0".into();
        let error = stop_recording_expected(
            app.clone(),
            args(),
            std::time::Duration::from_secs(5),
            Some(super::super::recording_session::ExpectedSession {
                runtime_id: snapshot.runtime_id,
                session: reference,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "stale_session");
        assert!(Arc::ptr_eq(
            RECORDING_MANAGER
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .get_state(),
            &state
        ));
        assert!(state.is_recording());
        stop_recording_with_timeout(app, args(), std::time::Duration::from_secs(5))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn actual_starts_reject_invalid_gigaam_config_before_capture() {
        let _serial = super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let _restore = Restore::capture();
        let root = tempfile::tempdir().unwrap();
        let app = mock_app(root.path()).await;
        SettingsRepository::save_transcript_config(
            app.state::<crate::state::AppState>().db_manager.pool(),
            "gigaam",
            "invalid-model",
        )
        .await
        .unwrap();
        let first = start_recording_with_meeting_name(app.clone(), None)
            .await
            .unwrap_err();
        let second = start_recording_with_devices_and_meeting(app, None, None, None)
            .await
            .unwrap_err();
        assert!(first.contains("Unsupported GigaAM model ID"), "{first}");
        assert!(second.contains("Unsupported GigaAM model ID"), "{second}");
        assert_eq!(autorecord_snapshot_v1().await.phase, "idle");
        assert!(autorecord_snapshot_v1().await.session.is_none());
        assert!(!is_recording().await);
        assert!(RECORDING_MANAGER.lock().unwrap().is_none());
        assert!(TRANSCRIPTION_TASK.lock().unwrap().is_none());
    }
}

pub(crate) fn farewell_observe(segment:&super::farewell::LiveSegment,id:u64,text:&str){
    let snapshot=SESSION.lock().unwrap().farewell_observe(segment,id,text);emit_speech(snapshot);
}

// Synthetic package tests share the existing legacy serialization lock before using this guard.
#[cfg(test)]
pub(crate) struct PackageSessionFixture(Option<super::recording_session::Lifecycle>);
#[cfg(test)]
impl PackageSessionFixture {
    pub(crate) fn new()->Self {
        let mut owner=super::recording_session::Lifecycle::new();
        let reference=owner.reserve(super::recording_session::StartRoute::OrdinaryUi).unwrap();owner.confirm(&reference);
        Self(Some(std::mem::replace(&mut *SESSION.lock().unwrap(),owner)))
    }
    pub(crate) fn authority(&self)->super::speech_coverage::Authority{SESSION.lock().unwrap().speech_authority().unwrap()}
    pub(crate) fn snapshot(&self)->super::recording_session::Snapshot{SESSION.lock().unwrap().snapshot()}
    pub(crate) fn continue_floor(&self){let a=self.authority();SESSION.lock().unwrap().reset_speech_floor(&a);}
}
#[cfg(test)]
impl Drop for PackageSessionFixture {fn drop(&mut self){*SESSION.lock().unwrap()=self.0.take().unwrap();}}
