//! All COM interfaces live and are released on this MTA worker, callbacks enqueue only.
use super::*;
use std::sync::atomic::AtomicBool;
use windows::{core::{implement, GUID, PCWSTR}, Win32::{Foundation::PROPERTYKEY,
    Media::Audio::{IMMDevice, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
        MMDeviceEnumerator, AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, DEVICE_STATE_ACTIVE,
        EDataFlow, ERole, eCapture, eConsole,
        Endpoints::{IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl}},
    System::Com::{CoInitializeEx, CoUninitialize, CoCreateInstance, COINIT_MULTITHREADED, CLSCTX_ALL}}};

// Reserved context for any future Meetily mute operation. This feature never calls SetMute.
const OWN_CONTEXT: GUID = GUID::from_u128(0xb50b28b2_7bcb_4bb3_9b42_6841f0d6af70);
static SOURCE_SEQUENCE: AtomicU64 = AtomicU64::new(1);
#[implement(IAudioEndpointVolumeCallback)]
struct VolumeCallback {
    tx: mpsc::SyncSender<MuteEvent>, overflow: Arc<AtomicBool>, epoch: Arc<AtomicU64>, generation: u64,
}
impl IAudioEndpointVolumeCallback_Impl for VolumeCallback_Impl {
    fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        let event = if let Some(data) = unsafe { data.as_ref() } {
            MuteEvent { generation: self.generation, sequence: SOURCE_SEQUENCE.fetch_add(1, Ordering::SeqCst),
                time: crate::audio::recording_session::monotonic_ms(), muted: Some(data.bMuted.as_bool()), initial: false,
                attribution: if data.guidEventContext == OWN_CONTEXT { Attribution::Own } else { Attribution::External } }
        } else {
            MuteEvent { generation: self.generation, sequence: SOURCE_SEQUENCE.fetch_add(1, Ordering::SeqCst),
                time: crate::audio::recording_session::monotonic_ms(), muted: None, initial: false, attribution: Attribution::Unknown }
        };
        if self.tx.try_send(event).is_err() { self.overflow.store(true, Ordering::SeqCst); self.epoch.fetch_add(1, Ordering::SeqCst); }
        Ok(())
    }
}
#[implement(IMMNotificationClient)]
struct DeviceCallback { dirty: Arc<AtomicBool>, epoch: Arc<AtomicU64> }
impl DeviceCallback { fn mark(&self) { self.dirty.store(true, Ordering::SeqCst); self.epoch.fetch_add(1, Ordering::SeqCst); } }
impl IMMNotificationClient_Impl for DeviceCallback_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> { self.mark(); Ok(()) }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> { self.mark(); Ok(()) }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> { self.mark(); Ok(()) }
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> windows::core::Result<()> {
        if flow == eCapture && role == eConsole { self.mark(); } Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> { Ok(()) }
}
struct Com;
impl Com { fn new() -> Result<Self, String> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }.map_err(|_| "Could not initialize microphone observer COM".to_string())?; Ok(Self)
} }
impl Drop for Com { fn drop(&mut self) { unsafe { CoUninitialize() } } }
struct Subscription { volume: IAudioEndpointVolume, callback: IAudioEndpointVolumeCallback, device: IMMDevice }
impl Drop for Subscription { fn drop(&mut self) { let _ = unsafe { self.volume.UnregisterControlChangeNotify(&self.callback) }; } }
struct Observer {
    // Declared first so volume callback is unregistered before enumerator/COM disappear.
    subscription: Option<Subscription>, enumerator: IMMDeviceEnumerator, device_callback: IMMNotificationClient,
    dirty: Arc<AtomicBool>, overflow: Arc<AtomicBool>, receiver: mpsc::Receiver<MuteEvent>, sender: mpsc::SyncSender<MuteEvent>,
    binding: Option<Binding>, selected: Option<Arc<AudioDevice>>, capture_epoch: u64,
    generation: u64, epoch: Arc<AtomicU64>, evidence: EvidenceDriver, last_attempt: u64,
}
impl Drop for Observer { fn drop(&mut self) {
    self.epoch.fetch_add(1, Ordering::SeqCst);
    self.subscription.take();
    let _ = unsafe { self.enumerator.UnregisterEndpointNotificationCallback(&self.device_callback) };
} }
impl Observer {
    fn new(epoch: Arc<AtomicU64>) -> Result<Self, String> {
        let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|_| "Could not create microphone observer".to_string())?;
        let dirty = Arc::new(AtomicBool::new(false));
        let device_callback: IMMNotificationClient = DeviceCallback { dirty: dirty.clone(), epoch: epoch.clone() }.into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&device_callback) }.map_err(|_| "Could not register microphone device notifications".to_string())?;
        let (sender, receiver) = mpsc::sync_channel(64);
        Ok(Self { subscription: None, enumerator, device_callback, dirty,
            overflow: Arc::new(AtomicBool::new(false)), receiver, sender,
            binding: None, selected: None, capture_epoch: 0, generation: 0, epoch, evidence: EvidenceDriver::default(), last_attempt: 0 })
    }
    fn reset(&mut self, now: u64) {
        crate::audio::recording_commands::end_mute_reset();
        let authority = self.epoch.fetch_add(1, Ordering::SeqCst) + 1; self.generation = next_endpoint_generation();
        self.subscription.take();
        while self.receiver.try_recv().is_ok() {}
        self.evidence.reset(self.generation, now, authority);
    }
    fn process_event(&mut self, app: &AppHandle, event: MuteEvent, now: u64, idle: bool) -> Option<(Snapshot, Gesture, u64)> {
        let accepted = self.evidence.process_end(&event, now, idle, &self.epoch,crate::audio::recording_commands::end_mute_reset)?;
        if accepted.invalidate_end {return None;}
        let endpoint = self.binding.as_ref().and_then(|binding| binding.endpoint_id.as_deref());
        crate::audio::recording_commands::end_mute_observe(endpoint,&event);
        if !accepted.publish { return None; }
        let snapshot = crate::audio::recording_commands::gesture_observation_snapshot();
        let _ = app.emit("autorecord_event_v1", mute_envelope(&snapshot, &event, endpoint, now));
        accepted.gesture.map(|gesture| (snapshot, gesture, accepted.authority))
    }
    fn reconcile(&mut self, app: &AppHandle, snapshot: &Snapshot, now: u64, force: bool) -> Result<(), String> {
        // Recording uses the committed stream, never a newly selected default/preference.
        let active = snapshot.session.is_some();
        let (binding, selected) = if active {
            let binding = capture().lock().unwrap().active.clone();
            if binding.is_none() && pending_gesture_capture(snapshot) {
                // The accepted Gesture owns this pin while its engine prepares.
                // Device callbacks still invalidate its epoch; reservation alone does not.
                (self.binding.clone(), self.selected.clone())
            } else { (binding, None) }
        } else {
            let selected = resolve_idle(app).ok().map(Arc::new);
            (selected.as_ref().map(|d| Binding { endpoint_id: d.endpoint_id.clone(), ambiguous: d.identity_ambiguous }), selected)
        };
        let capture_epoch = CAPTURE_EPOCH.load(Ordering::SeqCst);
        let invalid = self.subscription.as_ref().is_some_and(|s| unsafe { s.device.GetState() }.map(|v| v != DEVICE_STATE_ACTIVE).unwrap_or(true));
        let binding_changed = binding != self.binding || capture_epoch != self.capture_epoch;
        if reset_required(ResetSignals { now, previous_tick: now, device_dirty: force || invalid, binding_changed, ..Default::default() })
            || (self.subscription.is_none() && now.saturating_sub(self.last_attempt) >= 1000) {
            self.last_attempt = now;
            self.reset(now); self.binding = binding; self.selected = selected; self.capture_epoch = capture_epoch;
            let requested = if app.store("recording_preferences.json").ok().and_then(|store| store.get("preferences"))
                .and_then(|p| p.get("preferred_mic_device").and_then(|v| v.as_str()).map(str::to_owned)).is_some() { "explicit" } else { "system_default" };
            let resolved = self.binding.as_ref().is_some_and(|b| b.endpoint_id.is_some() && !b.ambiguous);
            let binding_snapshot = crate::audio::recording_commands::gesture_binding_snapshot(serde_json::json!({
                "endpoint_id": self.binding.as_ref().filter(|b| !b.ambiguous).and_then(|b| b.endpoint_id.as_ref()),
                "endpoint_generation": self.generation.to_string(), "requested": requested,
                "role": if requested == "system_default" { Some("eConsole") } else { None },
                "resolution": if self.binding.as_ref().is_some_and(|b| b.ambiguous) { "ambiguous" } else if resolved { "resolved" } else { "unavailable" },
                "stable_since_ms": if resolved { Some(now.to_string()) } else { None },
            }));
            let _ = app.emit("autorecord_event_v1", binding_snapshot);
            let Some(binding) = self.binding.as_ref().filter(|b| !b.ambiguous) else { return Err("Microphone identity unavailable or ambiguous".into()); };
            let Some(id) = binding.endpoint_id.as_ref() else { return Err("Microphone identity unavailable".into()); };
            let wide: Vec<_> = id.encode_utf16().chain(Some(0)).collect();
            let device = unsafe { self.enumerator.GetDevice(PCWSTR(wide.as_ptr())) }.map_err(|_| "Microphone endpoint unavailable".to_string())?;
            if unsafe { device.GetState() }.map_err(|_| "Microphone endpoint state unavailable".to_string())? != DEVICE_STATE_ACTIVE { return Err("Microphone endpoint inactive".into()); }
            let volume: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|_| "System microphone mute observation unavailable".to_string())?;
            let callback: IAudioEndpointVolumeCallback = VolumeCallback { tx: self.sender.clone(), overflow: self.overflow.clone(), epoch: self.epoch.clone(), generation: self.generation }.into();
            unsafe { volume.RegisterControlChangeNotify(&callback) }.map_err(|_| "Could not register system microphone mute callback".to_string())?;
            // RAII owns registration before any fallible snapshot operation.
            self.subscription = Some(Subscription { volume, callback, device });
            let muted = match unsafe { self.subscription.as_ref().unwrap().volume.GetMute() } {
                Ok(muted) => muted.as_bool(),
                Err(_) => { self.subscription.take(); return Err("Could not read microphone mute baseline".into()); }
            };
            while self.receiver.try_recv().is_ok() {}
            let baseline_time = crate::audio::recording_session::monotonic_ms();
            self.evidence.policy.stable_since = baseline_time;
            self.process_event(app, MuteEvent { generation: self.generation, sequence: SOURCE_SEQUENCE.fetch_add(1, Ordering::SeqCst), time: baseline_time, muted: Some(muted), initial: true, attribution: Attribution::External }, baseline_time, !active);
        } else { self.selected = selected; }
        if self.subscription.is_none() { return Err("System microphone mute observation unavailable".into()); }
        Ok(())
    }
}


fn update_status(app: &AppHandle, shared: &Mutex<ServiceStatus>, change: impl FnOnce(&mut ServiceStatus)) -> Status {
    let (next, changed) = { let mut current = shared.lock().unwrap(); let before = serde_json::to_value(current.snapshot()).ok();
        change(&mut current); let next = current.snapshot(); let changed = before != serde_json::to_value(&next).ok(); (next, changed) };
    if changed { let _ = app.emit("microphone-gesture-status", &next); } next
}
fn create_observer(com: &mut Option<Com>, epoch: &Arc<AtomicU64>) -> Result<Observer, String> {
    if com.is_none() { *com = Some(Com::new()?); }
    Observer::new(epoch.clone())
}
pub(super) fn run(app: AppHandle, receiver: mpsc::Receiver<Request>) {
    let mut initial = Status { supported: true, endpoint_generation: "0".into(), ..Default::default() };
    let store = app.store("recording_preferences.json").map_err(|e| e.to_string());
    match &store {
        Ok(store) => match load(store).and_then(|enabled| { if store.get(STORE_KEY).is_none() { persist(store, false)?; } Ok(enabled) }) {
            Ok(enabled) => initial.enabled = enabled, Err(error) => initial.error = Some(error),
        }, Err(error) => initial.error = Some(error.clone()),
    }
    let shared = Arc::new(Mutex::new(ServiceStatus::new(initial)));
    let epoch = Arc::new(AtomicU64::new(0));
    let mut com = None;
    let mut observer: Option<Observer> = None;
    let mut retry = RetryFactory::default();
    let mut last_tick = crate::audio::recording_session::monotonic_ms();
    let mut last_session = None;
    let mut shutdown_reply = None;
    loop {
        let mut get_reply = None;
        match receiver.try_recv() {
            Ok(Request::Shutdown(reply)) => { shutdown_reply = Some(reply); break; },
            Err(mpsc::TryRecvError::Disconnected) => break,
            // Get/Reload runs the same bounded recovery before replying.
            Ok(Request::Get(reply)) => { get_reply = Some(reply); },
            Ok(Request::Set(enabled, reply)) => {
                let staged = if enabled && observer.is_none() { create_observer(&mut com, &epoch).map(Some) } else { Ok(None) };
                let result = staged.and_then(|staged| {
                    persist(store.as_ref().map_err(Clone::clone)?, enabled)?;
                    epoch.fetch_add(1, Ordering::SeqCst);
                    if !enabled { observer = None; } else if let Some(staged) = staged { observer = Some(staged); }
                    if let Some(observer) = observer.as_mut() { observer.binding = None; observer.reset(crate::audio::recording_session::monotonic_ms()); }
                    Ok(())
                });
                let status = update_status(&app, &shared, |state| state.operation(enabled, &result));
                let _ = reply.send(result.map(|_| status));
            }, Err(mpsc::TryRecvError::Empty) => (),
        }
        let now = crate::audio::recording_session::monotonic_ms();
        let enabled = shared.lock().unwrap().status.enabled;
        let active_snapshot=tauri::async_runtime::block_on(crate::audio::recording_commands::autorecord_snapshot_v1());
        let observe=enabled || active_snapshot.session.is_some();
        if !observe { observer=None; }
        match retry.recover(&mut observer, observe, now, || create_observer(&mut com, &epoch)) {
            Err(error) => { update_status(&app, &shared, |state| state.observation(false, 0, Some(error))); },
            Ok(true) => { update_status(&app, &shared, |state| state.observation(false, 0, None)); },
            Ok(false) => (),
        }
        if let Some(observer) = observer.as_mut() {
            let snapshot = tauri::async_runtime::block_on(crate::audio::recording_commands::autorecord_snapshot_v1());
            let signals = ResetSignals { now, previous_tick: last_tick,
                device_dirty: observer.dirty.swap(false, Ordering::SeqCst), overflow: observer.overflow.swap(false, Ordering::SeqCst),
                session_changed: session_reset_required(&last_session, &snapshot), binding_changed: false };
            last_tick = now; last_session = snapshot.session.clone();
            let result = observer.reconcile(&app, &snapshot, now, reset_required(signals));
            let observing = result.is_ok();
            update_status(&app, &shared, |state| state.observation(observing, observer.generation, result.err()));
            if observing {
                for _ in 0..64 {
                    let Ok(event) = observer.receiver.try_recv() else { break; };
                    let delivery = crate::audio::recording_session::monotonic_ms();
                    if let Some((snapshot, gesture, expected_epoch)) = observer.process_event(&app, event, delivery, enabled && snapshot.session.is_none()) {
                        let Some(device) = observer.selected.clone() else { continue; };
                        let app = app.clone(); let epoch = epoch.clone(); let shared = shared.clone();
                        let capture_epoch = observer.capture_epoch; let source = observer.generation;
                        tauri::async_runtime::spawn(async move {
                            let result = dispatch(&crate::hotkeys::NativeCommands(app.clone()), snapshot, device, epoch, expected_epoch, capture_epoch, source, gesture).await;
                            update_status(&app, &shared, |state| state.dispatched(result));
                        });
                    }
                }
            }
        }
        tauri::async_runtime::block_on(crate::audio::recording_commands::dispatch_end_policy(&app));
        if let Some(reply) = get_reply { let _ = reply.send(shared.lock().unwrap().snapshot()); }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    epoch.fetch_add(1, Ordering::SeqCst); drop(observer); drop(com);
    if let Some(reply) = shutdown_reply { let _ = reply.send(()); }
}
