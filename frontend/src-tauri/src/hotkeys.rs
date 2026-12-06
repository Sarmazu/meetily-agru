//! Explicit Windows shortcuts. The owning thread is the only caller of OS registration APIs.
use serde::{Deserialize, Serialize};
use std::sync::{mpsc, Mutex};
use tauri::{AppHandle, Manager, Runtime, Emitter};
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use crate::audio::recording_session::{Snapshot, ExpectedSession, StartRoute};
use tauri_plugin_store::StoreExt;

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Bindings { pub start: Option<String>, pub stop: Option<String> }
#[derive(Clone, Default, Serialize)]
pub struct Status { pub bindings: Bindings, pub error: Option<String>, pub supported: bool, pub registered: bool }
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key { modifiers: u32, code: u32 }
fn parse(value: &str) -> Result<Key, String> {
    let parts: Vec<_> = value.split('+').map(str::trim).collect();
    let mut modifiers = 0;
    if parts.len() < 2 { return Err("Use a modifier and a key, for example Ctrl+Alt+R".into()); }
    for part in &parts[..parts.len()-1] {
        let flag = match part.to_ascii_lowercase().as_str() {
            "ctrl" => 2, "alt" => 1, "shift" => 4, "win" => 8,
            _ => return Err(format!("Unknown modifier: {part}")),
        };
        if modifiers & flag != 0 { return Err("Repeated modifier".into()); }
        modifiers |= flag;
    }
    let name = parts[parts.len()-1].to_ascii_uppercase();
    let code = if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() {
        name.as_bytes()[0] as u32
    } else if let Some(number) = name.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
        if !(1..=24).contains(&number) { return Err("Function key must be F1–F24".into()); }
        0x70 + number - 1
    } else { return Err("Use A–Z, 0–9 or F1–F24".into()); };
    Ok(Key { modifiers, code })
}
fn validated(bindings: &Bindings) -> Result<[Option<Key>; 2], String> {
    let keys = [bindings.start.as_deref().map(parse).transpose()?, bindings.stop.as_deref().map(parse).transpose()?];
    if keys[0].is_some() && keys[0] == keys[1] { return Err("Start and Stop must use different shortcuts".into()); }
    Ok(keys)
}
fn authorize_start(expected: &crate::audio::recording_session::Snapshot, current: &crate::audio::recording_session::Snapshot, expected_epoch: u64, epoch: u64) -> Result<(), String> {
    if epoch != expected_epoch || current.runtime_id != expected.runtime_id || current.sequence != expected.sequence || current.session.is_some() {
        return Err("Stale Start shortcut ignored".into());
    }
    Ok(())
}
trait Registrar { fn register(&mut self, id: i32, key: &Key) -> Result<(), String>; fn unregister(&mut self, id: i32); }
#[derive(Default)]
struct Registry { active: Vec<(i32, Key)>, next_id: i32 }
impl Registry {
    // Old bindings stay registered until all additions and durable persistence succeed.
    fn replace(&mut self, os: &mut impl Registrar, bindings: &Bindings, persist: impl FnOnce() -> Result<(), String>) -> Result<Vec<i32>, String> {
        let keys = validated(bindings)?;
        let mut next = Vec::new();
        let mut added = Vec::new();
        let mut actions = Vec::new();
        for key in keys.iter().flatten() {
            let id = if let Some((id, _)) = self.active.iter().find(|(_, old)| old == key) { *id } else {
                // IDs are never reused, so queued WM_HOTKEY messages cannot become new commands.
                self.next_id += 1;
                if self.next_id > 0xbfff { for id in added { os.unregister(id); } return Err("Shortcut ID limit reached; restart Meetily".into()); }
                if let Err(error) = os.register(self.next_id, key) {
                    self.next_id -= 1; // This failed registration never owned an ID or queued a message.
                    for id in added { os.unregister(id); }
                    return Err(error);
                }
                added.push(self.next_id);
                self.next_id
            };
            actions.push(id);
            next.push((id, key.clone()));
        }
        if let Err(error) = persist() { for id in added { os.unregister(id); } return Err(error); }
        for (id, _) in &self.active { if !next.iter().any(|(new, _)| new == id) { os.unregister(*id); } }
        self.active = next;
        Ok(actions)
    }
    fn clear(&mut self, os: &mut impl Registrar) { for (id, _) in self.active.drain(..) { os.unregister(id); } }
}

enum Request { Get(mpsc::Sender<Status>), Set(Bindings, mpsc::Sender<Result<Status, String>>), Shutdown(mpsc::Sender<()>) }
pub struct Hotkeys { sender: mpsc::Sender<Request> }
#[tauri::command]
pub async fn get_recording_hotkeys(state: tauri::State<'_, Hotkeys>) -> Result<Status, String> {
    let sender = state.sender.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (tx, rx) = mpsc::channel();
        sender.send(Request::Get(tx)).map_err(|_| "Shortcut service stopped".to_string())?;
        rx.recv().map_err(|_| "Shortcut service stopped".to_string())
    }).await.map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn set_recording_hotkeys(state: tauri::State<'_, Hotkeys>, bindings: Bindings) -> Result<Status, String> {
    validated(&bindings)?;
    let sender = state.sender.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (tx, rx) = mpsc::channel();
        sender.send(Request::Set(bindings, tx)).map_err(|_| "Shortcut service stopped".to_string())?;
        rx.recv().map_err(|_| "Shortcut service stopped".to_string())?
    }).await.map_err(|e| e.to_string())?
}
pub fn shutdown(app: &AppHandle) { if let Some(state) = app.try_state::<Hotkeys>() { let (tx, rx) = mpsc::channel(); if state.sender.send(Request::Shutdown(tx)).is_ok() { let _ = rx.recv_timeout(std::time::Duration::from_secs(2)); } } }
pub fn setup(app: &AppHandle) {
    let (sender, receiver) = mpsc::channel();
    let status = std::sync::Arc::new(Mutex::new(Status { supported: cfg!(windows), ..Default::default() }));
    app.manage(Hotkeys { sender });
    let app = app.clone();
    std::thread::spawn(move || run(app, receiver, status));
}
fn load_bindings<R: Runtime>(store: &tauri_plugin_store::Store<R>) -> Result<Bindings, String> {
    store.get("hotkeys").map(serde_json::from_value::<Bindings>).transpose().map(|b| b.unwrap_or_default()).map_err(|e| e.to_string())
}
fn persist<R: Runtime>(app: &AppHandle<R>, bindings: &Bindings) -> Result<(), String> {
    let store = app.store("recording_preferences.json").map_err(|e| e.to_string())?;
    persist_store(&store, bindings)
}
fn persist_store<R: Runtime>(store: &tauri_plugin_store::Store<R>, bindings: &Bindings) -> Result<(), String> {
    let old = store.get("hotkeys");
    store.set("hotkeys", serde_json::to_value(bindings).map_err(|e| e.to_string())?);
    if let Err(error) = store.save() {
        if let Some(old) = old { store.set("hotkeys", old); } else { store.delete("hotkeys"); }
        return Err(format!("Could not save shortcuts: {error}"));
    }
    Ok(())
}
#[cfg(not(windows))]
fn run(_app: AppHandle, receiver: mpsc::Receiver<Request>, status: std::sync::Arc<Mutex<Status>>) {
    while let Ok(request) = receiver.recv() { match request { Request::Get(reply) => { let _ = reply.send(status.lock().unwrap().clone()); }, Request::Set(_, reply) => { let _ = reply.send(Err("Global recording shortcuts are available on Windows only".into())); }, Request::Shutdown(reply) => { let _ = reply.send(()); break; } } }
}
#[cfg(windows)]
fn run(app: AppHandle, receiver: mpsc::Receiver<Request>, status: std::sync::Arc<Mutex<Status>>) {
    use windows::Win32::UI::{Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT}, WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY}};
    struct Windows;
    impl Registrar for Windows {
        fn register(&mut self, id: i32, key: &Key) -> Result<(), String> {
            unsafe { RegisterHotKey(None, id, HOT_KEY_MODIFIERS(key.modifiers) | MOD_NOREPEAT, key.code) }
                .map_err(|e| format!("Shortcut is unavailable or reserved by Windows: {e}"))
        }
        fn unregister(&mut self, id: i32) { let _ = unsafe { UnregisterHotKey(None, id) }; }
    }
    let mut os = Windows;
    let mut registry = Registry::default();
    let mut action_ids = [None, None];
    let epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let loaded = app.store("recording_preferences.json").map_err(|e| e.to_string()).and_then(|store| {
        load_bindings(&store)
    });
    match loaded {
        Ok(bindings) => {
            status.lock().unwrap().bindings = bindings.clone();
            match registry.replace(&mut os, &bindings, || Ok(())) {
                Ok(ids) => { let mut ids = ids.into_iter(); action_ids = [bindings.start.as_ref().and_then(|_| ids.next()), bindings.stop.as_ref().and_then(|_| ids.next())]; status.lock().unwrap().registered = true; }
                Err(error) => status.lock().unwrap().error = Some(error),
            }
        }
        Err(error) => status.lock().unwrap().error = Some(error),
    }
    let mut shutdown_reply = None;
    loop {
        match receiver.try_recv() {
            Ok(Request::Shutdown(reply)) => { shutdown_reply = Some(reply); break; }
            Err(mpsc::TryRecvError::Disconnected) => break,
            Ok(Request::Get(reply)) => { let _ = reply.send(status.lock().unwrap().clone()); }
            Ok(Request::Set(bindings, reply)) => {
                let result = registry.replace(&mut os, &bindings, || persist(&app, &bindings));
                let result = result.map(|ids| {
                    update_mapping(&mut action_ids, ids, &bindings, &epoch, || {
                        let mut stale = MSG::default();
                        while unsafe { PeekMessageW(&mut stale, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE) }.as_bool() {}
                    });
                    let mut current = status.lock().unwrap();
                    *current = Status { bindings, error: None, supported: true, registered: true }; current.clone()
                });
                if let Err(error) = &result { status.lock().unwrap().error = Some(error.clone()); }
                let _ = app.emit("recording-hotkeys-status", status.lock().unwrap().clone());
                let _ = reply.send(result);
            }
            Err(mpsc::TryRecvError::Empty) => (),
        }
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE) }.as_bool() {
            let id = message.wParam.0 as i32;
            let action = action_ids.iter().position(|active| *active == Some(id));
            if let Some(action) = action {
                let snapshot = tauri::async_runtime::block_on(crate::audio::recording_commands::autorecord_snapshot_v1());
                let app = app.clone(); let epoch = epoch.clone(); let status = status.clone();
                let generation = epoch.load(std::sync::atomic::Ordering::SeqCst);
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = dispatch(&NativeCommands(app.clone()), action, snapshot, epoch, generation).await {
                        log::warn!("Recording shortcut: {error}");
                        let next = { let mut current = status.lock().unwrap(); current.error = Some(error); current.clone() };
                        let _ = app.emit("recording-hotkeys-status", next);
                    }
                });
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    registry.clear(&mut os);
    if let Some(reply) = shutdown_reply { let _ = reply.send(()); }
}

fn update_mapping(mapping: &mut [Option<i32>; 2], ids: Vec<i32>, bindings: &Bindings, epoch: &AtomicU64, drain: impl FnOnce()) {
    epoch.fetch_add(1, Ordering::SeqCst);
    drain(); // Includes messages for retained IDs during a Start/Stop swap.
    let mut ids = ids.into_iter();
    *mapping = [bindings.start.as_ref().and_then(|_| ids.next()), bindings.stop.as_ref().and_then(|_| ids.next())];
}
fn authorize_epoch(generation: u64, epoch: &AtomicU64) -> Result<(), String> {
    if epoch.load(Ordering::SeqCst) != generation { Err("Stale shortcut ignored".into()) } else { Ok(()) }
}
#[async_trait::async_trait]
pub(crate) trait CommandTarget: Send + Sync {
    async fn start(&self, route: StartRoute, snapshot: Snapshot, epoch: Arc<AtomicU64>, generation: u64) -> Result<(), String>;
    async fn notify_started(&self) -> Result<(), String>;
    async fn stop(&self, expected: ExpectedSession, epoch: Arc<AtomicU64>, generation: u64) -> Result<(), String>;
    fn completed(&self);
}
pub(crate) struct NativeCommands<R: Runtime>(pub(crate) AppHandle<R>);
#[async_trait::async_trait]
impl<R: Runtime> CommandTarget for NativeCommands<R> {
    async fn start(&self, route: StartRoute, snapshot: Snapshot, epoch: Arc<AtomicU64>, generation: u64) -> Result<(), String> {
        crate::audio::recording_commands::start_recording_native_checked(self.0.clone(), None, route, move |current| {
            authorize_start(&snapshot, current, generation, epoch.load(Ordering::SeqCst))
        }).await
    }
    async fn notify_started(&self) -> Result<(), String> {
        let state = self.0.try_state::<crate::notifications::commands::NotificationManagerState<R>>().ok_or("Notification service is not ready")?;
        let manager = state.read().await;
        let manager = manager.as_ref().ok_or("Notification service is not ready")?;
        manager.show_recording_started(None).await.map_err(|e| e.to_string())
    }
    async fn stop(&self, expected: ExpectedSession, epoch: Arc<AtomicU64>, generation: u64) -> Result<(), String> {
        let path = self.0.path().app_data_dir().map_err(|e| e.to_string())?.join(format!("recording-{}.wav", expected.session.session_id));
        crate::audio::recording_commands::stop_recording_expected_checked(self.0.clone(), crate::audio::recording_commands::RecordingArgs { save_path: path.to_string_lossy().into_owned() }, std::time::Duration::from_secs(600), Some(expected), move || authorize_epoch(generation, &epoch)).await
    }
    fn completed(&self) { let _ = self.0.emit("recording-stop-complete", true); }
}
async fn dispatch(target: &impl CommandTarget, action: usize, snapshot: Snapshot, epoch: Arc<AtomicU64>, generation: u64) -> Result<(), String> {
    authorize_epoch(generation, &epoch)?;
    match action {
        0 => {
            if snapshot.session.is_some() { return Ok(()); }
            target.start(StartRoute::Hotkey, snapshot, epoch, generation).await?;
            target.notify_started().await
        }
        1 => {
            let Some(session) = snapshot.session else { return Ok(()); };
            target.stop(ExpectedSession { runtime_id: snapshot.runtime_id, session }, epoch, generation).await?;
            target.completed();
            Ok(())
        }
        _ => Err("Unknown recording shortcut action".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)] struct Fake { active: Vec<i32>, conflict: bool }
    impl Registrar for Fake {
        fn register(&mut self, id:i32, _: &Key)->Result<(),String> { if self.conflict { Err("occupied".into()) } else { self.active.push(id); Ok(()) } }
        fn unregister(&mut self,id:i32) { self.active.retain(|v| *v!=id); }
    }
    fn binding(key:&str)->Bindings { Bindings { start:Some(key.into()), stop:None } }
    #[test] fn defaults_and_validation() {
        assert_eq!(validated(&Bindings::default()).unwrap(), [None,None]);
        assert!(validated(&Bindings { start:Some("Alt+Ctrl+R".into()), stop:Some("Ctrl+Alt+r".into()) }).is_err());
        for key in ["R", "Ctrl+Ctrl+R", "Ctrl+F25", "Ctrl+", "Ctrl+Space"] { assert!(parse(key).is_err(), "{key}"); }
    }
    #[test] fn conflict_and_failed_store_preserve_previous_registration() {
        let mut registry=Registry::default(); let mut os=Fake::default();
        let ids=registry.replace(&mut os,&binding("Ctrl+R"),||Ok(())).unwrap();
        os.conflict=true;
        assert!(registry.replace(&mut os,&binding("Ctrl+S"),||Ok(())).is_err());
        assert_eq!(os.active,ids);
        os.conflict=false;
        assert!(registry.replace(&mut os,&binding("Ctrl+S"),||Err("disk".into())).is_err());
        assert_eq!(os.active,ids);
        registry.replace(&mut os,&Bindings::default(),||Ok(())).unwrap(); assert!(os.active.is_empty());
    }
    #[test] fn swapped_bindings_reuse_registration_and_removed_ids_are_never_reused() {
        let mut registry=Registry::default(); let mut os=Fake::default();
        let bindings=Bindings { start:Some("Ctrl+R".into()), stop:Some("Ctrl+S".into()) };
        let ids=registry.replace(&mut os,&bindings,||Ok(())).unwrap();
        let swapped=Bindings { start:bindings.stop, stop:bindings.start };
        assert_eq!(registry.replace(&mut os,&swapped,||Ok(())).unwrap(), vec![ids[1],ids[0]]);
        registry.replace(&mut os,&Bindings::default(),||Ok(())).unwrap();
        let fresh=registry.replace(&mut os,&binding("Ctrl+R"),||Ok(())).unwrap(); assert!(fresh[0]>ids[1]);
        registry.clear(&mut os); assert!(os.active.is_empty());
    }
    #[test] fn dispatch_fences_repeated_busy_and_stale_start_and_uses_automatic_origin() {
        use crate::audio::recording_session::{Lifecycle, StartRoute};
        let mut lifecycle = Lifecycle::new();
        let idle = lifecycle.snapshot();
        assert!(authorize_start(&idle, &lifecycle.snapshot(), 1, 1).is_ok());
        assert!(authorize_start(&idle, &lifecycle.snapshot(), 1, 2).is_err());
        let session = lifecycle.reserve(StartRoute::Hotkey).unwrap();
        assert!(authorize_start(&idle, &lifecycle.snapshot(), 1, 1).is_err());
        assert_eq!(lifecycle.snapshot().origin, Some("automatic"));
        assert!(lifecycle.reserve(StartRoute::Hotkey).is_err());
        lifecycle.finish(&session);
        assert!(authorize_start(&idle, &lifecycle.snapshot(), 1, 1).is_err());
        let another_runtime = Lifecycle::new().snapshot();
        assert!(authorize_start(&another_runtime, &lifecycle.snapshot(), 1, 1).is_err());
    }
    #[test] fn startup_conflict_keeps_loaded_bindings_available_for_repair_without_registration() {
        let persisted = binding("Ctrl+R");
        let mut registry = Registry::default(); let mut os = Fake { conflict:true, ..Default::default() };
        let result = registry.replace(&mut os, &persisted, || Ok(()));
        let status = Status { bindings: persisted.clone(), error: result.err(), supported: true, registered: false };
        assert_eq!(status.bindings, persisted); assert!(status.error.is_some()); assert!(os.active.is_empty());
        os.conflict = false;
        assert!(registry.replace(&mut os, &status.bindings, || Ok(())).is_ok());
    }

    #[test]
    fn mapping_swap_drains_queued_events_and_invalidates_inflight_callbacks() {
        let mut mapping = [Some(1), Some(2)];
        let epoch = AtomicU64::new(7);
        let mut queue = vec![1, 2, 1];
        let bindings = Bindings { start: Some("Ctrl+S".into()), stop: Some("Ctrl+R".into()) };
        update_mapping(&mut mapping, vec![2, 1], &bindings, &epoch, || queue.clear());
        assert!(queue.is_empty()); assert_eq!(mapping, [Some(2), Some(1)]);
        assert!(authorize_epoch(7, &epoch).is_err());
        update_mapping(&mut mapping, vec![], &Bindings::default(), &epoch, || queue.clear());
        assert_eq!(mapping, [None, None]);
        assert!(authorize_epoch(8, &epoch).is_err());
    }
    #[test]
    fn real_store_roundtrip_clear_and_failed_save_restore_memory_and_disk() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("preferences.json");
        let build = || tauri::test::mock_builder().plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets())).unwrap();
        let app = build();
        let store = app.store_builder(&file).disable_auto_save().build().unwrap();
        assert_eq!(load_bindings(&store).unwrap(), Bindings::default());
        store.set("preferences", serde_json::json!({"synthetic": true}));
        let previous = Bindings { start: Some("Ctrl+R".into()), stop: Some("Ctrl+S".into()) };
        persist_store(&store, &previous).unwrap();
        let app2 = build();
        let reopened = app2.store_builder(&file).disable_auto_save().build().unwrap();
        assert_eq!(load_bindings(&reopened).unwrap(), previous);
        let backup = root.path().join("saved.json");
        std::fs::rename(&file, &backup).unwrap();
        std::fs::create_dir(&file).unwrap(); // Deterministic write failure, only this fixture.
        let mut registry = Registry::default(); let mut os = Fake::default();
        let ids = registry.replace(&mut os, &previous, || Ok(())).unwrap();
        let rejected = binding("Ctrl+X");
        assert!(registry.replace(&mut os, &rejected, || persist_store(&store, &rejected)).is_err());
        assert_eq!(os.active, ids);
        assert_eq!(load_bindings(&store).unwrap(), previous);
        std::fs::remove_dir(&file).unwrap(); std::fs::rename(&backup, &file).unwrap();
        store.save().unwrap(); // A subsequent unrelated save cannot persist rejected hotkeys.
        reopened.reload().unwrap(); assert_eq!(load_bindings(&reopened).unwrap(), previous);
        persist_store(&store, &Bindings::default()).unwrap();
        reopened.reload().unwrap(); assert_eq!(load_bindings(&reopened).unwrap(), Bindings::default());
        assert_eq!(reopened.get("preferences"), Some(serde_json::json!({"synthetic": true})));
    }
    struct FakeCommands {
        lifecycle: Mutex<crate::audio::recording_session::Lifecycle>,
        notifications: Mutex<usize>, saves: Mutex<usize>, completions: Mutex<usize>,
        delayed_rebind: bool,
    }
    impl FakeCommands { fn new() -> Self { Self { lifecycle: Mutex::new(crate::audio::recording_session::Lifecycle::new()), notifications: Mutex::new(0), saves: Mutex::new(0), completions: Mutex::new(0), delayed_rebind: false } } }
    #[async_trait::async_trait]
    impl CommandTarget for FakeCommands {
        async fn start(&self, route: StartRoute, snapshot: Snapshot, epoch: Arc<AtomicU64>, generation: u64) -> Result<(), String> {
            let mut owner = self.lifecycle.lock().unwrap();
            authorize_start(&snapshot, &owner.snapshot(), generation, epoch.load(Ordering::SeqCst))?;
            let reference = owner.reserve(route).map_err(|_| "busy".to_string())?; owner.confirm(&reference); Ok(())
        }
        async fn notify_started(&self) -> Result<(), String> {
            let mut owner = self.lifecycle.lock().unwrap();
            let (continue_token, cancel, _, _) = owner.issue_start_prompt_with_discard(true)?;
            assert!(!continue_token.is_empty()); assert!(cancel.is_some());
            *self.notifications.lock().unwrap() += 1; Ok(())
        }
        async fn stop(&self, expected: ExpectedSession, epoch: Arc<AtomicU64>, generation: u64) -> Result<(), String> {
            if self.delayed_rebind { epoch.fetch_add(1, Ordering::SeqCst); }
            authorize_epoch(generation, &epoch)?;
            let mut owner = self.lifecycle.lock().unwrap(); owner.validate(&expected)?;
            assert!(owner.stopping()); owner.finish(&expected.session);
            *self.saves.lock().unwrap() += 1; Ok(())
        }
        fn completed(&self) { *self.completions.lock().unwrap() += 1; }
    }
    #[tokio::test]
    async fn dispatcher_start_is_automatic_notifies_once_and_busy_repeat_is_noop() {
        let target = FakeCommands::new(); let epoch = Arc::new(AtomicU64::new(0));
        let idle = target.lifecycle.lock().unwrap().snapshot();
        dispatch(&target, 0, idle.clone(), epoch.clone(), 0).await.unwrap();
        let active = target.lifecycle.lock().unwrap().snapshot();
        assert_eq!(active.origin, Some("automatic")); assert_eq!(active.trigger, Some(StartRoute::Hotkey));
        assert_eq!(*target.notifications.lock().unwrap(), 1);
        dispatch(&target, 0, active.clone(), epoch.clone(), 0).await.unwrap();
        assert!(dispatch(&target, 0, idle, epoch, 0).await.is_err());
        assert_eq!(target.lifecycle.lock().unwrap().snapshot().session, active.session);
        assert_eq!(*target.notifications.lock().unwrap(), 1);
    }
    #[tokio::test]
    async fn dispatcher_stop_saves_both_origins_idle_noop_and_stale_epoch_or_identity_reject() {
        for route in [StartRoute::OrdinaryUi, StartRoute::Hotkey] {
            let mut target = FakeCommands::new(); let epoch = Arc::new(AtomicU64::new(0));
            let idle = target.lifecycle.lock().unwrap().snapshot();
            dispatch(&target, 1, idle, epoch.clone(), 0).await.unwrap();
            assert_eq!(*target.completions.lock().unwrap(), 0);
            let session = target.lifecycle.lock().unwrap().reserve(route).unwrap();
            target.lifecycle.lock().unwrap().confirm(&session);
            let active = target.lifecycle.lock().unwrap().snapshot();
            target.delayed_rebind = true;
            assert!(dispatch(&target, 1, active.clone(), epoch.clone(), 0).await.is_err());
            assert_eq!(*target.saves.lock().unwrap(), 0); assert_eq!(*target.completions.lock().unwrap(), 0);
            target.delayed_rebind = false;
            dispatch(&target, 1, active.clone(), epoch.clone(), 1).await.unwrap();
            assert_eq!(*target.saves.lock().unwrap(), 1); assert_eq!(*target.completions.lock().unwrap(), 1);
            target.lifecycle.lock().unwrap().reserve(route).unwrap();
            assert!(dispatch(&target, 1, active, epoch, 1).await.is_err());
            assert_eq!(*target.saves.lock().unwrap(), 1);
        }
    }

}
