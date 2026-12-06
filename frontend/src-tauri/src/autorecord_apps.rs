use serde::Serialize;

#[derive(Serialize)]
pub struct Application {
    name: String,
    path: String,
    source: &'static str,
}

#[derive(Serialize)]
pub struct Catalog {
    apps: Vec<Application>,
    partial: bool,
}

#[tauri::command]
pub async fn list_autorecord_apps() -> Result<Catalog, String> {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(discover)
            .await
            .map_err(|_| "Application discovery failed".to_string())?
    }
    #[cfg(not(windows))]
    Err("Application discovery is available on Windows".into())
}

#[cfg(windows)]
fn discover() -> Result<Catalog, String> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::new().with_exe(UpdateKind::OnlyIfNotSet),
    );
    let own = std::env::current_exe().ok();
    let mut apps: Vec<_> = system.processes().values().filter_map(|process| {
        let path = process.exe()?;
        if own.as_deref() == Some(path) || !path.is_absolute() {
            return None;
        }
        Some(Application {
            name: process.name().to_string_lossy().into_owned(),
            path: path.to_str()?.to_owned(),
            source: "running",
        })
    }).collect();

    use ::windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let mut partial = !initialized;
    if initialized {
        for root in ["APPDATA", "PROGRAMDATA"].into_iter().filter_map(std::env::var_os) {
            let root = std::path::PathBuf::from(root).join("Microsoft/Windows/Start Menu/Programs");
            shortcuts(&root, 8, &mut apps, &mut partial);
        }
        unsafe { CoUninitialize() };
    }
    apps.sort_by_cached_key(|app| (app.path.to_lowercase(), app.source));
    apps.dedup_by(|a, b| a.source == b.source && a.path.eq_ignore_ascii_case(&b.path));
    apps.sort_by_cached_key(|app| app.name.to_lowercase());
    Ok(Catalog { apps, partial })
}

#[cfg(windows)]
fn shortcuts(
    dir: &std::path::Path,
    depth: usize,
    apps: &mut Vec<Application>,
    partial: &mut bool,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            *partial |= error.kind() != std::io::ErrorKind::NotFound;
            return;
        }
    };
    for entry in entries {
        let (entry, kind) = match entry.and_then(|entry| Ok((entry.file_type()?, entry))) {
            Ok((kind, entry)) => (entry, kind),
            Err(_) => {
                *partial = true;
                continue;
            }
        };
        let path = entry.path();
        if kind.is_dir() && depth > 0 {
            shortcuts(&path, depth - 1, apps, partial);
        } else if kind.is_file() && has_extension(&path, "lnk") {
            if let (Some(name), Some(path)) = (
                path.file_stem().and_then(|name| name.to_str()),
                shortcut_executable(&path),
            ) {
                apps.push(Application {
                    name: name.into(),
                    path,
                    source: "start-menu",
                });
            }
        }
    }
}

#[cfg(windows)]
fn has_extension(path: &std::path::Path, extension: &str) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case(extension))
}

#[cfg(windows)]
fn shortcut_executable(path: &std::path::Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::{Interface, PCWSTR},
        Win32::{
            System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ},
            UI::Shell::{IShellLinkW, ShellLink},
        },
    };

    let filename: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut target = vec![0u16; 32768];
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let file: IPersistFile = link.cast().ok()?;
        file.Load(PCWSTR(filename.as_ptr()), STGM_READ).ok()?;
        link.GetPath(&mut target, std::ptr::null_mut(), 0).ok()?;
    }
    let end = target.iter().position(|unit| *unit == 0)?;
    let file = String::from_utf16(&target[..end]).ok()?;
    let path = std::path::Path::new(&file);
    (path.is_absolute() && has_extension(path, "exe") && path.is_file()).then_some(file)
}

#[cfg(windows)]
mod zoom_offer {
    use crate::audio::{recording_commands, recording_session::StartRoute};
    use crate::notifications::{types::*, windows};
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, Instant};
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    use tauri::{AppHandle, Runtime};
    use ::windows::Win32::Foundation::HWND;
    use ::windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId, IsWindowVisible,
    };

    const MEETING_CLASS: &str = "ConfMultiTabContentWndClass";
    const ABSENCE_SAMPLES: u8 = 3;
    const TTL: Duration = Duration::from_secs(30);

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Instance {
        pid: u32,
        started: u64,
    }

    struct Offer {
        tag: String,
        window: isize,
        instance: Instance,
        path: String,
        generation: String,
        deadline: Instant,
        accept: String,
        skip: String,
    }

    #[derive(Default)]
    struct State {
        shown: HashMap<String, (Instance, u8)>,
        pending: Option<Offer>,
    }

    static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

    fn owner(window: HWND) -> Option<u32> {
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        (thread != 0 && pid != 0).then_some(pid)
    }

    fn meeting_window(window: HWND, pid: u32) -> bool {
        if owner(window) != Some(pid) || !unsafe { IsWindowVisible(window) }.as_bool() {
            return false;
        }
        let mut name = [0u16; 128];
        let count = unsafe { GetClassNameW(window, &mut name) } as usize;
        count > 0 && count < name.len()
            && String::from_utf16_lossy(&name[..count]) == MEETING_CLASS
            && owner(window) == Some(pid)
    }

    fn instances(ids: &[Pid]) -> System {
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(ids),
            true,
            ProcessRefreshKind::new().with_exe(UpdateKind::OnlyIfNotSet),
        );
        system
    }

    fn matches(system: &System, instance: Instance, path: &str) -> bool {
        system.process(Pid::from_u32(instance.pid)).is_some_and(|process| {
            process.start_time() == instance.started
                && process.exe().and_then(|exe| exe.to_str())
                    .is_some_and(|exe| exe.eq_ignore_ascii_case(path))
        })
    }

    pub(super) fn poll(path: Option<String>) -> Result<(), String> {
        let mut state = STATE.lock().unwrap();
        let path = path.filter(|path| {
            std::path::Path::new(path).file_name().and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("Zoom.exe"))
        });
        if state.pending.as_ref().is_some_and(|pending| {
            path.as_ref() != Some(&pending.path) || Instant::now() >= pending.deadline
        }) {
            if let Some(offer) = state.pending.take() {
                let _ = windows::remove(&offer.tag);
            }
        }
        let Some(path) = path else { return Ok(()); };
        let key = path.to_ascii_lowercase();
        if let Some((previous, absent)) = state.shown.get_mut(&key) {
            let mut system = System::new();
            system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::new());
            let still_running = system.process(Pid::from_u32(previous.pid))
                .is_some_and(|process| process.start_time() == previous.started);
            *absent = if still_running || system.processes().is_empty() { 0 } else { *absent + 1 };
            if *absent < ABSENCE_SAMPLES {
                return Ok(());
            }
            state.shown.remove(&key);
            if let Some(offer) = state.pending.take() {
                let _ = windows::remove(&offer.tag);
            }
        }
        let snapshot = recording_commands::recording_snapshot();
        if snapshot.phase != "idle" || state.pending.is_some() {
            return Ok(());
        }
        let window = unsafe { GetForegroundWindow() };
        let Some(pid) = owner(window) else { return Ok(()); };
        if !meeting_window(window, pid) {
            return Ok(());
        }
        let system = instances(&[Pid::from_u32(pid)]);
        let Some(process) = system.process(Pid::from_u32(pid)) else { return Ok(()); };
        let instance = Instance { pid, started: process.start_time() };
        if !matches(&system, instance, &path) {
            return Ok(());
        }

        let offer = Offer {
            tag: format!("zo-{}", &uuid::Uuid::new_v4().simple().to_string()[..13]),
            window: window.0 as isize,
            instance,
            path,
            generation: snapshot.generation,
            deadline: Instant::now() + TTL,
            accept: uuid::Uuid::new_v4().to_string(),
            skip: uuid::Uuid::new_v4().to_string(),
        };
        let mut toast = Notification::new(
            "Zoom meeting",
            "A Zoom meeting window is open. Start recording?",
            NotificationType::MeetingReminder(0),
        ).with_timeout(NotificationTimeout::Seconds(TTL.as_secs())).with_sound(false);
        toast.id = Some(offer.tag.clone());
        for (nonce, title) in [(&offer.accept, "Record"), (&offer.skip, "Skip")] {
            toast.actions.push(NotificationAction {
                id: format!("meetily:action:{nonce}"),
                title: title.into(),
                action_type: NotificationActionType::Button,
            });
        }
        windows::show(toast)?;
        state.shown.insert(key, (instance, 0));
        state.pending = Some(offer);
        Ok(())
    }

    pub(crate) async fn activate<R: Runtime>(
        app: &AppHandle<R>,
        nonce: &str,
    ) -> Result<bool, String> {
        let offer = {
            let mut state = STATE.lock().unwrap();
            if !state.pending.as_ref().is_some_and(|offer| offer.accept == nonce || offer.skip == nonce) {
                return Ok(false);
            }
            state.pending.take().unwrap()
        };
        let _ = windows::remove(&offer.tag);
        if offer.skip == nonce || Instant::now() >= offer.deadline {
            return Ok(true);
        }
        if !meeting_window(HWND(offer.window as *mut _), offer.instance.pid)
            || !matches(&instances(&[Pid::from_u32(offer.instance.pid)]), offer.instance, &offer.path)
        {
            return Ok(true);
        }
        recording_commands::start_recording_native_checked(
            app.clone(), None, StartRoute::Offer, move |snapshot| {
                if snapshot.phase == "idle" && snapshot.generation == offer.generation {
                    Ok(())
                } else {
                    Err("The recording state changed after the Zoom offer.".into())
                }
            },
        ).await?;
        <crate::hotkeys::NativeCommands<R> as crate::hotkeys::CommandTarget>::notify_started(
            &crate::hotkeys::NativeCommands(app.clone()),
        ).await?;
        Ok(true)
    }
}

#[cfg(windows)]
pub(crate) use zoom_offer::activate as activate_zoom_offer;

#[tauri::command]
pub async fn poll_zoom_recording_offer(path: Option<String>) -> Result<(), String> {
    #[cfg(windows)]
    return tauri::async_runtime::spawn_blocking(move || zoom_offer::poll(path))
        .await
        .map_err(|_| "Zoom offer observation failed".to_string())?;
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}
