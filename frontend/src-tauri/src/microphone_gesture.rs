//! Opt-in microphone gesture. Observations never own recording or change system mute.
use crate::audio::{devices::AudioDevice, recording_session::{Snapshot, StartRoute, SessionRef}};
use serde::Serialize;
use std::sync::{Arc, Mutex, OnceLock, mpsc, atomic::{AtomicU64, Ordering}};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_store::StoreExt;

const STORE_KEY: &str = "microphone_gesture_enabled";
const STABLE_MS: u64 = 2000;
pub(crate) const GESTURE_MS: u64 = 1500;
pub(crate) const FRESH_MS: u64 = 500;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub enabled: bool,
    pub supported: bool,
    pub observing: bool,
    pub endpoint_generation: String,
    pub error: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Binding { pub endpoint_id: Option<String>, pub ambiguous: bool }
#[derive(Default)]
struct CaptureBinding { token: u64, active: Option<Binding> }
static CAPTURE: OnceLock<Mutex<CaptureBinding>> = OnceLock::new();
static CAPTURE_EPOCH: AtomicU64 = AtomicU64::new(0);
// Subscription restarts must never reuse observation authority in one runtime.
static ENDPOINT_GENERATION: AtomicU64 = AtomicU64::new(0);
pub(crate) fn next_endpoint_generation() -> u64 {
    ENDPOINT_GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}
fn capture() -> &'static Mutex<CaptureBinding> { CAPTURE.get_or_init(Default::default) }
/// Called only when a successfully created microphone stream becomes the manager's stream.
pub(crate) fn install_capture(binding: Binding) -> u64 {
    let mut current = capture().lock().unwrap();
    let token = CAPTURE_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    *current = CaptureBinding { token, active: Some(binding) }; token
}
pub(crate) fn invalidate_capture_for(token: u64) {
    let mut current = capture().lock().unwrap();
    if token == 0 || current.token != token { return; }
    if let Some(binding) = current.active.as_mut() {
        if binding.endpoint_id.take().is_some() { CAPTURE_EPOCH.fetch_add(1, Ordering::SeqCst); }
    }
}
pub(crate) fn release_capture(token: u64) {
    let mut current = capture().lock().unwrap();
    if current.token == token && current.active.is_some() { current.active = None; CAPTURE_EPOCH.fetch_add(1, Ordering::SeqCst); }
}

const UNINSTALLED_ERROR: u64 = u64::MAX;
/// Kept by the stream itself, not by its callbacks: implicit drop releases its lease.
#[derive(Default)]
pub(crate) struct CaptureLease { token: Arc<AtomicU64> }
impl CaptureLease {
    pub(crate) fn callback_token(&self) -> Arc<AtomicU64> { self.token.clone() }
    pub(crate) fn activate(&mut self, binding: Binding) {
        let token = install_capture(binding);
        if self.token.compare_exchange(0, token, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            // A callback failed during preparation/play, before installation. Do
            // not publish that stream as available even if its endpoint is active.
            invalidate_capture_for(token);
            self.token.store(token, Ordering::SeqCst);
        }
    }
    pub(crate) fn clear(&mut self) {
        let token = self.token.swap(0, Ordering::SeqCst);
        if token != 0 && token != UNINSTALLED_ERROR { release_capture(token); }
    }
}
impl Drop for CaptureLease { fn drop(&mut self) { self.clear(); } }
pub(crate) fn capture_callback_error(token: &AtomicU64) {
    let current = match token.compare_exchange(0, UNINSTALLED_ERROR, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => return, Err(token) => token,
    };
    if current != UNINSTALLED_ERROR { invalidate_capture_for(current); }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Attribution { External, Own, Unknown }
#[derive(Clone, Debug)]
pub(crate) struct MuteEvent {
    pub generation: u64, pub sequence: u64, pub time: u64,
    pub muted: Option<bool>, pub initial: bool, pub attribution: Attribution,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Gesture { pub mute_id: u64, pub unmute_id: u64 }
#[derive(Default)]
pub(crate) struct Policy {
    generation: u64, stable_since: u64, last_sequence: u64, last_time: Option<u64>,
    baseline: Option<bool>, muted_at: Option<(u64, u64)>,
}
impl Policy {
    pub(crate) fn reset(&mut self, generation: u64, now: u64) {
        *self = Self { generation, stable_since: now, ..Default::default() };
    }
    pub(crate) fn observe(&mut self, event: MuteEvent, now: u64, idle: bool) -> Option<Gesture> {
        if event.generation != self.generation { return None; }
        if event.sequence <= self.last_sequence || event.time > now || now - event.time > FRESH_MS
            || self.last_time.is_some_and(|last| event.time < last) {
            self.reset(self.generation, now); return None;
        }
        self.last_sequence = event.sequence; self.last_time = Some(event.time);
        if !idle || event.attribution != Attribution::External || event.muted.is_none() {
            self.baseline = None; self.muted_at = None; return None;
        }
        let muted = event.muted.unwrap();
        if event.initial {
            self.baseline = Some(muted); self.muted_at = None; return None;
        }
        if self.baseline == Some(muted) { return None; } // volume-only or duplicate callback
        let old = self.baseline.replace(muted);
        if event.time.saturating_sub(self.stable_since) < STABLE_MS {
            self.muted_at = None; return None;
        }
        if muted {
            self.muted_at = if old == Some(false) { Some((event.time, event.sequence)) } else { None };
            None
        } else {
            let candidate = self.muted_at.take();
            candidate.filter(|(at, _)| old == Some(true) && event.time - at <= GESTURE_MS)
                .map(|(_, mute_id)| Gesture { mute_id, unmute_id: event.sequence })
        }
    }
}

// The accepted starting observations are explicitly excluded for the resulting session.
// End-policy adapters must use this session-bound predicate, never replay these IDs.
#[derive(Clone)]
struct Exclusion { session: SessionRef, source: u64, gesture: Gesture }
static EXCLUDED: OnceLock<Mutex<Option<Exclusion>>> = OnceLock::new();
pub(crate) fn is_start_gesture_observation(session: &SessionRef, source: u64, id: u64) -> bool {
    EXCLUDED.get_or_init(Default::default).lock().unwrap().as_ref().is_some_and(|e|
        &e.session == session && e.source == source && (e.gesture.mute_id == id || e.gesture.unmute_id == id))
}

pub struct MicrophoneGesture { sender: mpsc::Sender<Request> }
enum Request { Get(mpsc::Sender<Status>), Set(bool, mpsc::Sender<Result<Status, String>>), Shutdown(mpsc::Sender<()>) }
#[tauri::command]
pub async fn get_microphone_gesture(state: tauri::State<'_, MicrophoneGesture>) -> Result<Status, String> {
    let sender = state.sender.clone();
    tauri::async_runtime::spawn_blocking(move || { let (tx, rx) = mpsc::channel();
        sender.send(Request::Get(tx)).map_err(|_| "Microphone gesture service stopped".to_string())?;
        rx.recv().map_err(|_| "Microphone gesture service stopped".to_string())
    }).await.map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn set_microphone_gesture(state: tauri::State<'_, MicrophoneGesture>, enabled: bool) -> Result<Status, String> {
    let sender = state.sender.clone();
    tauri::async_runtime::spawn_blocking(move || { let (tx, rx) = mpsc::channel();
        sender.send(Request::Set(enabled, tx)).map_err(|_| "Microphone gesture service stopped".to_string())?;
        rx.recv().map_err(|_| "Microphone gesture service stopped".to_string())?
    }).await.map_err(|e| e.to_string())?
}
pub fn setup(app: &AppHandle) {
    let (sender, receiver) = mpsc::channel(); app.manage(MicrophoneGesture { sender });
    let app = app.clone(); std::thread::spawn(move || run(app, receiver));
}
pub fn shutdown(app: &AppHandle) {
    if let Some(state) = app.try_state::<MicrophoneGesture>() { let (tx, rx) = mpsc::channel();
        if state.sender.send(Request::Shutdown(tx)).is_ok() { let _ = rx.recv_timeout(std::time::Duration::from_secs(2)); }
    }
}
fn load<R: Runtime>(store: &tauri_plugin_store::Store<R>) -> Result<bool, String> {
    store.get(STORE_KEY).map(serde_json::from_value).transpose().map(|v| v.unwrap_or(false)).map_err(|e| e.to_string())
}
fn persist<R: Runtime>(store: &tauri_plugin_store::Store<R>, enabled: bool) -> Result<(), String> {
    let old = store.get(STORE_KEY); store.set(STORE_KEY, enabled);
    if let Err(error) = store.save() {
        if let Some(old) = old { store.set(STORE_KEY, old); } else { store.delete(STORE_KEY); }
        return Err(format!("Could not save microphone gesture setting: {error}"));
    }
    Ok(())
}
fn authorize(expected: &Snapshot, current: &Snapshot, epoch: &AtomicU64, wanted: u64, capture_epoch: u64) -> Result<(), String> {
    if epoch.load(Ordering::SeqCst) != wanted || CAPTURE_EPOCH.load(Ordering::SeqCst) != capture_epoch
        || expected.runtime_id != current.runtime_id || expected.generation != current.generation || current.session.is_some() {
        return Err("Stale microphone gesture ignored".into());
    }
    Ok(())
}
#[async_trait::async_trait]
trait GestureTarget: Send + Sync {
    async fn start(&self, snapshot: Snapshot, microphone: Arc<AudioDevice>, epoch: Arc<AtomicU64>, wanted: u64, capture_epoch: u64) -> Result<SessionRef, String>;
    async fn notify(&self) -> Result<(), String>;
    async fn snapshot(&self) -> Snapshot;
}
#[async_trait::async_trait]
impl GestureTarget for crate::hotkeys::NativeCommands<tauri::Wry> {
    async fn start(&self, snapshot: Snapshot, microphone: Arc<AudioDevice>, epoch: Arc<AtomicU64>, wanted: u64, capture_epoch: u64) -> Result<SessionRef, String> {
        let authority_epoch = epoch.clone();
        #[cfg(windows)]
        let expected_device = microphone.clone();
        #[cfg(windows)]
        let app = self.0.clone();
        let capture_authority: crate::audio::recording_commands::CaptureAuthority = Arc::new(move || {
            if authority_epoch.load(Ordering::SeqCst) != wanted || CAPTURE_EPOCH.load(Ordering::SeqCst) != capture_epoch {
                return Err("Stale microphone gesture ignored before capture".into());
            }
            #[cfg(windows)]
            {
                let actual = resolve_idle(&app)?;
                if expected_device.endpoint_id.is_none() || actual.endpoint_id != expected_device.endpoint_id || actual.identity_ambiguous {
                    return Err("Microphone endpoint changed before gesture capture".into());
                }
            }
            Ok(())
        });
        let reservation_authority = capture_authority.clone();
        crate::audio::recording_commands::start_recording_native_checked_with_mic(self.0.clone(), None, StartRoute::Gesture, Some(microphone), move |current| {
            authorize(&snapshot, current, &epoch, wanted, capture_epoch)?;
            reservation_authority()
        }, Some(capture_authority)).await
    }
    async fn notify(&self) -> Result<(), String> { crate::hotkeys::CommandTarget::notify_started(self).await }
    async fn snapshot(&self) -> Snapshot { crate::audio::recording_commands::autorecord_snapshot_v1().await }
}
async fn dispatch(target: &impl GestureTarget, snapshot: Snapshot, microphone: Arc<AudioDevice>, epoch: Arc<AtomicU64>, wanted: u64, capture_epoch: u64, source: u64, gesture: Gesture) -> Result<(), String> {
    if snapshot.session.is_some() { return Ok(()); }
    authorize(&snapshot, &target.snapshot().await, &epoch, wanted, capture_epoch)?;
    let accepted_session = target.start(snapshot, microphone, epoch, wanted, capture_epoch).await?;
    *EXCLUDED.get_or_init(Default::default).lock().unwrap() = Some(Exclusion { session: accepted_session.clone(), source, gesture });
    let current = target.snapshot().await;
    if current.session.as_ref() != Some(&accepted_session) { return Ok(()); }

    target.notify().await
}

#[derive(Clone, Copy, Default)]
struct ResetSignals { now: u64, previous_tick: u64, device_dirty: bool, overflow: bool, session_changed: bool, binding_changed: bool }
fn pending_gesture_capture(snapshot: &Snapshot) -> bool { snapshot.phase == "starting" && snapshot.trigger == Some(StartRoute::Gesture) }
fn session_reset_required(previous: &Option<SessionRef>, snapshot: &Snapshot) -> bool {
    previous != &snapshot.session && !pending_gesture_capture(snapshot)
}
fn reset_required(s: ResetSignals) -> bool {
    s.now < s.previous_tick || s.now.saturating_sub(s.previous_tick) > FRESH_MS || s.device_dirty || s.overflow || s.session_changed || s.binding_changed
}
#[derive(Default)]
struct EvidenceDriver { policy: Policy, authority: u64, last_published: Option<bool> }
struct AcceptedEvidence { publish: bool, gesture: Option<Gesture>, authority: u64, invalidate_end:bool }
impl EvidenceDriver {
    fn reset(&mut self, generation: u64, now: u64, authority: u64) {
        self.policy.reset(generation, now); self.authority = authority; self.last_published = None;
    }
    fn process_end(&mut self,event:&MuteEvent,now:u64,idle:bool,epoch:&AtomicU64,invalidate:impl FnOnce())->Option<AcceptedEvidence>{
        let accepted=self.process(event,now,idle,epoch)?;
        if accepted.invalidate_end {invalidate();}
        Some(accepted)
    }
    fn process(&mut self, event: &MuteEvent, now: u64, idle: bool, epoch: &AtomicU64) -> Option<AcceptedEvidence> {
        // Authority belongs to the subscription/baseline, never to the time a
        // queued gesture happens to reach dispatch.
        if epoch.load(Ordering::SeqCst) != self.authority { self.policy.reset(self.policy.generation, now); return None; }
        let current_new=event.generation==self.policy.generation && event.sequence>self.policy.last_sequence;
        if !current_new {return None;}
        let valid = event.generation == self.policy.generation && event.sequence > self.policy.last_sequence
            && event.time <= now && now - event.time <= FRESH_MS
            && self.policy.last_time.is_none_or(|last| event.time >= last);
        let gesture = self.policy.observe(event.clone(), now, idle);
        if epoch.load(Ordering::SeqCst) != self.authority { return None; }
        if !valid {
            self.policy.last_sequence=event.sequence;
            return Some(AcceptedEvidence{publish:false,gesture:None,authority:self.authority,invalidate_end:true});
        }
        let publish = event.initial || event.muted.is_none() || event.muted != self.last_published;
        if publish { self.last_published = event.muted; }
        Some(AcceptedEvidence { publish, gesture, authority: self.authority,invalidate_end:false })
    }
}
fn mute_envelope(snapshot: &Snapshot, event: &MuteEvent, endpoint_id: Option<&str>, delivered: u64) -> serde_json::Value {
    let mut envelope = serde_json::to_value(snapshot).unwrap_or_default();
    envelope["kind"] = serde_json::json!("observation");
    envelope["payload"] = serde_json::json!({
        "kind":"mute", "runtime_id":snapshot.runtime_id, "session":snapshot.session,
        "source_id":format!("microphone:{}", event.generation), "source_sequence":event.sequence.to_string(),
        "observation_id":format!("microphone:{}:{}", event.generation, event.sequence),
        "event_time_ms":event.time.to_string(), "delivered_at_ms":delivered.to_string(),
        "endpoint_id":endpoint_id, "endpoint_generation":event.generation.to_string(),
        "payload":{"muted":event.muted,"edge":if event.initial {"initial"} else {"transition"},
        "attribution":match event.attribution { Attribution::External=>"external", Attribution::Own=>"self", Attribution::Unknown=>"unknown" },
        "availability":if event.muted.is_some() {"available"} else {"unknown"}},
    }); envelope
}
#[derive(Default)]
struct RetryFactory { next_attempt: u64 }
impl RetryFactory {
    fn recover<T>(&mut self, slot: &mut Option<T>, enabled: bool, now: u64, factory: impl FnOnce() -> Result<T, String>) -> Result<bool, String> {
        if !enabled || slot.is_some() || now < self.next_attempt { return Ok(false); }
        self.next_attempt = now.saturating_add(1000);
        *slot = Some(factory()?); Ok(true)
    }
}
struct ServiceStatus { status: Status, observation_error: Option<String>, operation_error: Option<String>, dispatch_error: Option<String> }
impl ServiceStatus {
    fn new(status: Status) -> Self { let operation_error = status.error.clone(); Self { status, operation_error, observation_error: None, dispatch_error: None } }
    fn snapshot(&self) -> Status { let mut next = self.status.clone(); next.error = self.operation_error.clone().or_else(|| self.observation_error.clone()).or_else(|| self.dispatch_error.clone()); next }
    fn observation(&mut self, observing: bool, generation: u64, error: Option<String>) { self.status.observing = observing; self.status.endpoint_generation = generation.to_string(); self.observation_error = error; }
    fn operation(&mut self, enabled: bool, result: &Result<(), String>) {
        self.operation_error = result.as_ref().err().cloned();
        if result.is_ok() { self.status.enabled = enabled; self.status.observing = false; self.dispatch_error = None; self.observation_error = None; }
    }
    fn dispatched(&mut self, result: Result<(), String>) { self.dispatch_error = result.err(); }
}

#[cfg(windows)]
mod windows_observer;
#[cfg(windows)]
fn resolve_idle(app: &AppHandle) -> Result<AudioDevice, String> {
    let store = app.store("recording_preferences.json").map_err(|e| e.to_string())?;
    let requested = store.get("preferences").and_then(|p| p.get("preferred_mic_device").and_then(|v| v.as_str()).map(str::to_owned));
    crate::audio::devices::platform::windows::resolve_input(requested.as_deref()).map_err(|_| "Microphone unavailable".into())
}
#[cfg(not(windows))]
fn run(app: AppHandle, receiver: mpsc::Receiver<Request>) {
    let mut status = Status { supported: false, endpoint_generation: "0".into(), ..Default::default() };
    match app.store("recording_preferences.json").map_err(|e| e.to_string()).and_then(|store| {
        let enabled = load(&store)?; if store.get(STORE_KEY).is_none() { persist(&store, false)?; } Ok(enabled)
    }) {
        Ok(enabled) => { status.enabled = enabled; if enabled { status.error = Some("Microphone gestures are available on Windows only".into()); } },
        Err(error) => status.error = Some(error),
    }
    while let Ok(request) = receiver.recv() { match request {
        Request::Get(reply) => { let _ = reply.send(status.clone()); },
        Request::Set(_, reply) => { status.error = Some("Microphone gestures are available on Windows only".into()); let _ = reply.send(Err(status.error.clone().unwrap())); },
        Request::Shutdown(reply) => { let _ = reply.send(()); break; }
    } }
}
#[cfg(windows)]
fn run(app: AppHandle, receiver: mpsc::Receiver<Request>) { windows_observer::run(app, receiver); }

#[cfg(test)]
mod tests {
    use super::*;
    fn event(sequence: u64, time: u64, muted: bool) -> MuteEvent {
        MuteEvent { generation: 1, sequence, time, muted: Some(muted), initial: false, attribution: Attribution::External }
    }
    fn ready() -> Policy {
        let mut policy = Policy::default(); policy.reset(1, 0);
        let mut baseline = event(1, 0, false); baseline.initial = true;
        assert_eq!(policy.observe(baseline, 0, true), None); policy
    }
    #[test] fn recreated_observers_get_newer_generation_and_reject_previous_source() {
        let old_generation = next_endpoint_generation();
        let mut old = Policy::default(); old.reset(old_generation, 0);
        let new_generation = next_endpoint_generation();
        let mut recreated = Policy::default(); recreated.reset(new_generation, 2000);
        assert!(new_generation > old_generation);
        let mut stale = event(1, 2100, false); stale.generation = old_generation; stale.initial = true;
        assert_eq!(recreated.observe(stale, 2100, true), None);
        assert!(recreated.baseline.is_none());
        assert_eq!(recreated.generation, new_generation);
    }
    #[test] fn baseline_stability_and_inclusive_1500ms_emit_exactly_once() {
        let mut policy = ready();
        assert_eq!(policy.observe(event(2, 2000, true), 2000, true), None);
        assert_eq!(policy.observe(event(3, 3500, false), 3500, true), Some(Gesture { mute_id: 2, unmute_id: 3 }));
        assert_eq!(policy.observe(event(4, 3501, false), 3501, true), None);
    }
    #[test] fn initial_muted_long_mute_and_early_unstable_edges_do_not_start() {
        let mut policy = ready();
        assert_eq!(policy.observe(event(2, 1999, true), 1999, true), None);
        assert_eq!(policy.observe(event(3, 2100, false), 2100, true), None);
        assert_eq!(policy.observe(event(4, 3000, true), 3000, true), None);
        assert_eq!(policy.observe(event(5, 4501, false), 4501, true), None);
        policy.reset(1, 5000);
        let mut initial = event(6, 5000, true); initial.initial = true;
        assert_eq!(policy.observe(initial, 5000, true), None);
        assert_eq!(policy.observe(event(7, 7500, false), 7500, true), None);
    }
    #[test] fn volume_only_own_unknown_and_busy_clear_sequence() {
        for attribution in [Attribution::Own, Attribution::Unknown] {
            let mut policy = ready();
            policy.observe(event(2, 2000, true), 2000, true);
            let mut own = event(3, 2050, false); own.attribution = attribution;
            assert_eq!(policy.observe(own, 2050, true), None);
            assert_eq!(policy.observe(event(4, 2100, false), 2100, true), None);
        }
        let mut policy = ready();
        assert_eq!(policy.observe(event(2, 2000, false), 2000, true), None);
        assert_eq!(policy.observe(event(3, 2100, false), 2100, true), None);
        policy.observe(event(4, 2200, true), 2200, false);
        assert_eq!(policy.observe(event(5, 2250, false), 2250, true), None);
        policy.observe(event(6, 2300, true), 2300, true);
        let mut unknown = event(7, 2350, false); unknown.muted = None;
        assert_eq!(policy.observe(unknown, 2350, true), None);
        assert_eq!(policy.observe(event(8, 2400, false), 2400, true), None);
    }
    #[test] fn reorder_stale_future_duplicate_and_reset_require_new_baseline() {
        for bad in [event(2, 1999, false), event(1, 2050, false), event(3, 2600, false), event(3, 2000, false)] {
            let mut policy = ready(); policy.observe(event(2, 2000, true), 2000, true);
            let now = if bad.time == 2600 { 2500 } else if bad.sequence == 3 { 2601 } else { 2050 };
            assert_eq!(policy.observe(bad, now, true), None);
            assert_eq!(policy.observe(event(4, 2700, false), 2700, true), None);
        }
        let mut policy = ready(); policy.observe(event(2, 2000, true), 2000, true);
        policy.reset(2, 2100); // device/fallback, gap, sleep, overflow, enable epoch
        assert_eq!(policy.observe(event(3, 2200, false), 2200, true), None);
        let mut fresh = event(4, 4300, false); fresh.generation = 2; fresh.initial = true;
        assert_eq!(policy.observe(fresh, 4300, true), None);
        let mut muted = event(5, 4400, true); muted.generation = 2;
        policy.observe(muted, 4400, true);
        let mut unmuted = event(6, 4500, false); unmuted.generation = 2;
        assert!(policy.observe(unmuted, 4500, true).is_some());
    }
    #[test] fn temporary_store_defaults_roundtrip_and_failed_save_preserve_other_settings() {
        let dir = tempfile::tempdir().unwrap(); let file = dir.path().join("recording_preferences.json");
        let build = || tauri::test::mock_builder().plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets())).unwrap();
        let app = build(); let store = app.store_builder(&file).disable_auto_save().build().unwrap();
        store.set("preferences", serde_json::json!({"synthetic": true}));
        store.set("hotkeys", serde_json::json!({"start": "Ctrl+R", "stop": null}));
        assert!(!load(&store).unwrap()); persist(&store, false).unwrap(); persist(&store, true).unwrap();
        let app2 = build(); let reopened = app2.store_builder(&file).disable_auto_save().build().unwrap(); assert!(load(&reopened).unwrap());
        let backup = dir.path().join("backup.json"); std::fs::rename(&file, &backup).unwrap(); std::fs::create_dir(&file).unwrap();
        assert!(persist(&store, false).is_err()); assert!(load(&store).unwrap());
        std::fs::remove_dir(&file).unwrap(); std::fs::rename(&backup, &file).unwrap();
        store.save().unwrap(); reopened.reload().unwrap(); assert!(load(&reopened).unwrap());
        persist(&store, false).unwrap(); reopened.reload().unwrap(); assert!(!load(&reopened).unwrap());
        assert_eq!(reopened.get("preferences"), Some(serde_json::json!({"synthetic": true})));
        assert_eq!(reopened.get("hotkeys"), Some(serde_json::json!({"start": "Ctrl+R", "stop": null})));
        store.set(STORE_KEY, "invalid"); assert!(load(&store).is_err());
    }

    #[test] fn autorec24_shared_driver_invalidates_new_unreliable_events_only(){
        for case in ["stale","future","duplicate","foreign"] {
            let epoch=AtomicU64::new(1);let mut driver=EvidenceDriver::default();driver.reset(1,0,1);
            driver.process(&event(1,100,false),100,false,&epoch);
            driver.process(&event(2,200,true),200,false,&epoch);
            let mut e=event(3,300,false);let mut now=300;
            match case {"stale"=>now=801,"future"=>e.time=301,"duplicate"=>e.sequence=2,"foreign"=>e.generation=2,_=>unreachable!()}
            let mut invalidated=false;
            driver.process_end(&e,now,false,&epoch,||invalidated=true);
            assert_eq!(invalidated,matches!(case,"stale"|"future"),"{case}");
        }
    }
    #[test] fn callback_queue_driver_never_adopts_invalidated_authority_and_uses_real_reset_signals() {
        for signal in [ResetSignals { now: 2100, previous_tick: 2099, device_dirty: true, ..Default::default() },
            ResetSignals { now: 2100, previous_tick: 2099, overflow: true, ..Default::default() },
            ResetSignals { now: 2700, previous_tick: 2100, ..Default::default() }] {
            let epoch = AtomicU64::new(7); let mut driver = EvidenceDriver::default(); driver.reset(1, 0, 7);
            let mut baseline = event(1, 0, false); baseline.initial = true;
            driver.process(&baseline, 0, true, &epoch).unwrap();
            let (tx, rx) = mpsc::sync_channel(4);
            tx.send(event(2, 2000, true)).unwrap(); tx.send(event(3, 2100, false)).unwrap();
            assert!(driver.process(&rx.recv().unwrap(), 2000, true, &epoch).unwrap().gesture.is_none());
            epoch.fetch_add(1, Ordering::SeqCst); // callback invalidates before queued unmute delivery
            assert!(driver.process(&rx.recv().unwrap(), 2100, true, &epoch).is_none());
            assert!(reset_required(signal));
            let authority = epoch.fetch_add(1, Ordering::SeqCst) + 1;
            driver.reset(2, signal.now, authority);
            assert!(driver.process(&event(4, signal.now, false), signal.now, true, &epoch).is_none());
        }
        let epoch = AtomicU64::new(7); let mut driver = EvidenceDriver::default(); driver.reset(1, 0, 7);
        let mut initial = event(1, 0, false); initial.initial = true;
        driver.process(&initial, 0, true, &epoch);
        driver.process(&event(2, 2000, true), 2000, true, &epoch);
        let accepted = driver.process(&event(3, 2100, false), 2100, true, &epoch).unwrap();
        assert!(accepted.gesture.is_some()); assert_eq!(accepted.authority, 7);
        epoch.fetch_add(1, Ordering::SeqCst); // invalidation in queue-to-dispatch handoff
        let idle = crate::audio::recording_session::Lifecycle::new().snapshot();
        assert!(authorize(&idle, &idle, &epoch, accepted.authority, CAPTURE_EPOCH.load(Ordering::SeqCst)).is_err());
    }
    #[tokio::test] async fn pending_gesture_survives_normal_starting_poll_until_capture_commit() {
        let epoch = Arc::new(AtomicU64::new(7));
        let mut lifecycle = crate::audio::recording_session::Lifecycle::new();
        let previous = lifecycle.snapshot().session;
        let reserved = lifecycle.reserve(StartRoute::Gesture).unwrap();
        let starting = lifecycle.snapshot();
        assert!(pending_gesture_capture(&starting));
        assert!(!reset_required(ResetSignals { now: 2100, previous_tick: 2090,
            session_changed: session_reset_required(&previous, &starting), ..Default::default() }));
        let authority_epoch = epoch.clone();
        let check: crate::audio::recording_commands::CaptureAuthority = Arc::new(move || {
            if authority_epoch.load(Ordering::SeqCst) == 7 { Ok(()) } else { Err("stale".into()) }
        });
        assert!(crate::audio::recording_commands::prepare_with_capture_authority(async { tokio::task::yield_now().await; }, Some(&check)).await.is_ok());
        for signal in [ResetSignals { device_dirty: true, ..Default::default() }, ResetSignals { overflow: true, ..Default::default() }] {
            assert!(reset_required(signal));
            epoch.fetch_add(1, Ordering::SeqCst);
            assert!(crate::audio::recording_commands::prepare_with_capture_authority(async {}, Some(&check)).await.is_err());
            epoch.store(7, Ordering::SeqCst);
        }
        epoch.fetch_add(1, Ordering::SeqCst); // explicit disable
        assert!(crate::audio::recording_commands::prepare_with_capture_authority(async {}, Some(&check)).await.is_err());
        lifecycle.confirm(&reserved);
        assert!(!pending_gesture_capture(&lifecycle.snapshot()));
        assert!(reset_required(ResetSignals { binding_changed: true, ..Default::default() }));
    }
    #[test] fn baseline_volume_only_and_edges_share_observation_builder() {
        let epoch = AtomicU64::new(1); let mut driver = EvidenceDriver::default(); driver.reset(1, 0, 1);
        let mut baseline = event(1, 0, false); baseline.initial = true;
        assert!(driver.process(&baseline, 0, true, &epoch).unwrap().publish);
        let snapshot = crate::audio::recording_session::Lifecycle::new().snapshot();
        let envelope = mute_envelope(&snapshot, &baseline, Some("synthetic"), 0);
        assert_eq!(envelope["payload"]["payload"]["edge"], "initial");
        assert!(!driver.process(&event(2, 2000, false), 2000, true, &epoch).unwrap().publish);
        let edge = event(3, 2100, true);
        assert!(driver.process(&edge, 2100, true, &epoch).unwrap().publish);
        assert_eq!(mute_envelope(&snapshot, &edge, Some("synthetic"), 2100)["payload"]["payload"]["edge"], "transition");
        assert!(!driver.process(&event(4, 2150, true), 2150, true, &epoch).unwrap().publish);
    }
    #[test] fn observer_factory_retries_failure_at_bounded_rate_and_preserves_opt_in() {
        let mut retry = RetryFactory::default(); let mut observer: Option<u8> = None;
        let mut state = ServiceStatus::new(Status { enabled: true, ..Default::default() });
        let failure = retry.recover(&mut observer, state.status.enabled, 0, || Err("factory failed".into()));
        state.observation(false, 0, failure.err());
        assert!(state.snapshot().enabled); assert!(state.snapshot().error.is_some());
        assert!(!retry.recover(&mut observer, true, 999, || panic!("unbounded retry")).unwrap());
        assert!(retry.recover(&mut observer, true, 1000, || Ok(1)).unwrap());
        state.observation(true, 1, None);
        assert!(state.snapshot().error.is_none()); assert!(state.snapshot().enabled); assert_eq!(observer, Some(1));
    }
    #[test] fn authoritative_status_preserves_dispatch_failure_until_success_without_local_divergence() {
        let mut state = ServiceStatus::new(Status { enabled: true, ..Default::default() });
        state.dispatched(Err("start failed".into())); state.observation(true, 3, None);
        assert_eq!(state.snapshot().error.as_deref(), Some("start failed"));
        state.observation(false, 3, Some("endpoint unavailable".into()));
        assert_eq!(state.snapshot().error.as_deref(), Some("endpoint unavailable"));
        state.dispatched(Ok(())); state.observation(true, 4, None);
        assert!(state.snapshot().error.is_none());
        state.operation(false, &Err("disk".into())); state.observation(true, 4, None);
        assert_eq!(state.snapshot().error.as_deref(), Some("disk")); assert!(state.snapshot().enabled);
        state.operation(false, &Ok(())); assert!(state.snapshot().error.is_none()); assert!(!state.snapshot().enabled);
    }
    static BINDING_TEST: Mutex<()> = Mutex::new(());
    #[test] fn committed_binding_invalidation_and_stale_release_cannot_clear_new_stream() {
        let _serial = BINDING_TEST.lock().unwrap();
        let first = install_capture(Binding { endpoint_id: Some("synthetic-a".into()), ambiguous: false });
        let second = install_capture(Binding { endpoint_id: Some("synthetic-b".into()), ambiguous: false });
        release_capture(first); assert_eq!(capture().lock().unwrap().active.as_ref().unwrap().endpoint_id.as_deref(), Some("synthetic-b"));
        invalidate_capture_for(first);
        assert_eq!(capture().lock().unwrap().active.as_ref().unwrap().endpoint_id.as_deref(), Some("synthetic-b"));
        invalidate_capture_for(0);
        assert_eq!(capture().lock().unwrap().active.as_ref().unwrap().endpoint_id.as_deref(), Some("synthetic-b"));
        invalidate_capture_for(second); assert!(capture().lock().unwrap().active.as_ref().unwrap().endpoint_id.is_none());
        release_capture(second); assert!(capture().lock().unwrap().active.is_none());
        let epoch = CAPTURE_EPOCH.load(Ordering::SeqCst);
        release_capture(second); assert_eq!(CAPTURE_EPOCH.load(Ordering::SeqCst), epoch);
        {
            let mut lease = CaptureLease::default();
            let callback = lease.callback_token();
            capture_callback_error(&callback); // detached preparation has no authority
            lease.activate(Binding { endpoint_id: Some("synthetic-c".into()), ambiguous: false });
            assert!(capture().lock().unwrap().active.as_ref().unwrap().endpoint_id.is_none());
        }
        assert!(capture().lock().unwrap().active.is_none());
        let old_callback;
        {
            let mut lease = CaptureLease::default(); old_callback = lease.callback_token();
            lease.activate(Binding { endpoint_id: Some("synthetic-d".into()), ambiguous: false });
        } // implicit stream drop
        assert!(capture().lock().unwrap().active.is_none());
        let mut replacement = CaptureLease::default();
        replacement.activate(Binding { endpoint_id: Some("synthetic-e".into()), ambiguous: false });
        capture_callback_error(&old_callback);
        assert_eq!(capture().lock().unwrap().active.as_ref().unwrap().endpoint_id.as_deref(), Some("synthetic-e"));
        replacement.clear();
    }
    struct FakeTarget {
        lifecycle: Mutex<crate::audio::recording_session::Lifecycle>, notifications: Mutex<usize>, invalidate: bool,
    }
    impl FakeTarget { fn new() -> Self { Self { lifecycle: Mutex::new(crate::audio::recording_session::Lifecycle::new()), notifications: Mutex::new(0), invalidate: false } } }
    #[async_trait::async_trait]
    impl GestureTarget for FakeTarget {
        async fn start(&self, snapshot: Snapshot, microphone: Arc<AudioDevice>, epoch: Arc<AtomicU64>, wanted: u64, capture_epoch: u64) -> Result<SessionRef, String> {
            assert_eq!(microphone.endpoint_id.as_deref(), Some("synthetic-pin"));
            if self.invalidate { epoch.fetch_add(1, Ordering::SeqCst); }
            let mut lifecycle = self.lifecycle.lock().unwrap(); authorize(&snapshot, &lifecycle.snapshot(), &epoch, wanted, capture_epoch)?;
            let session = lifecycle.reserve(StartRoute::Gesture).map_err(|_| "busy")?; lifecycle.confirm(&session); Ok(session)
        }
        async fn notify(&self) -> Result<(), String> { *self.notifications.lock().unwrap() += 1; Ok(()) }
        async fn snapshot(&self) -> Snapshot { self.lifecycle.lock().unwrap().snapshot() }
    }
    fn microphone() -> Arc<AudioDevice> {
        let mut d = AudioDevice::new("synthetic".into(), crate::audio::devices::DeviceType::Input); d.endpoint_id = Some("synthetic-pin".into()); Arc::new(d)
    }
    #[tokio::test] async fn production_dispatch_automatic_once_busy_stale_and_excludes_start_evidence() {
        let _serial = BINDING_TEST.lock().unwrap();
        let target = FakeTarget::new(); let epoch = Arc::new(AtomicU64::new(1)); let capture_epoch = CAPTURE_EPOCH.load(Ordering::SeqCst);
        let idle = target.snapshot().await; let gesture = Gesture { mute_id: 10, unmute_id: 11 };
        dispatch(&target, idle.clone(), microphone(), epoch.clone(), 1, capture_epoch, 7, gesture.clone()).await.unwrap();
        let active = target.snapshot().await;
        assert_eq!(active.origin, Some("automatic")); assert_eq!(active.trigger, Some(StartRoute::Gesture));
        let session = active.session.clone().unwrap();
        assert!(is_start_gesture_observation(&session, 7, 10)); assert!(is_start_gesture_observation(&session, 7, 11));
        assert!(!is_start_gesture_observation(&session, 8, 10)); assert!(!is_start_gesture_observation(&session, 7, 12));
        dispatch(&target, active.clone(), microphone(), epoch.clone(), 1, capture_epoch, 7, gesture.clone()).await.unwrap();
        assert!(dispatch(&target, idle.clone(), microphone(), epoch.clone(), 1, capture_epoch, 7, gesture.clone()).await.is_err());
        target.lifecycle.lock().unwrap().finish(&session);
        assert!(dispatch(&target, idle, microphone(), epoch, 1, capture_epoch, 7, gesture).await.is_err());
        assert_eq!(*target.notifications.lock().unwrap(), 1);
    }
    #[tokio::test] async fn dispatch_rechecks_enable_endpoint_and_runtime_after_await() {
        let _serial = BINDING_TEST.lock().unwrap();
        let mut target = FakeTarget::new(); let epoch = Arc::new(AtomicU64::new(1));
        let snapshot = target.snapshot().await; let capture_epoch = CAPTURE_EPOCH.load(Ordering::SeqCst);
        let gesture = Gesture { mute_id: 1, unmute_id: 2 };
        target.invalidate = true;
        assert!(dispatch(&target, snapshot.clone(), microphone(), epoch.clone(), 1, capture_epoch, 1, gesture.clone()).await.is_err());
        assert!(target.snapshot().await.session.is_none()); target.invalidate = false;
        let token = install_capture(Binding { endpoint_id: None, ambiguous: false });
        assert!(dispatch(&target, snapshot.clone(), microphone(), epoch.clone(), 2, capture_epoch, 1, gesture.clone()).await.is_err());
        release_capture(token);
        let other = FakeTarget::new().snapshot().await;
        assert!(dispatch(&target, other, microphone(), epoch, 2, CAPTURE_EPOCH.load(Ordering::SeqCst), 1, gesture).await.is_err());
        assert_eq!(*target.notifications.lock().unwrap(), 0);
    }
}
