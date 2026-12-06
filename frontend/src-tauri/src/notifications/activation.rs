//! One activation route for live callbacks, startup, and single-instance forwarding.
use super::actions::{Activation, NavigationQueue, NavigationRequest, StartupRequest, parse_activation, parse_startup_arguments};
use std::sync::{LazyLock, Mutex};
use tauri::{AppHandle, Emitter, Manager, Runtime};
static NAVIGATION: LazyLock<Mutex<NavigationQueue>> = LazyLock::new(|| Mutex::new(NavigationQueue::default()));
static ERROR: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
static ACTIVATIONS: LazyLock<Mutex<Vec<Activation>>> = LazyLock::new(|| Mutex::new(Vec::new()));

pub fn receive_arguments<R: Runtime>(app: &AppHandle<R>, args: &[String]) -> Result<bool, String> {
    match parse_startup_arguments(args).map_err(str::to_owned)? {
        StartupRequest::OpenApplication => Ok(true),
        StartupRequest::ComServer => Ok(false),
        StartupRequest::Activate(activation) => {
            queue(app, activation)?;
            Ok(false)
        }
    }
}
pub fn receive<R: Runtime>(app: &AppHandle<R>, value: &str) -> Result<(), String> {
    queue(app, parse_activation(value).map_err(str::to_owned)?)
}
fn queue<R: Runtime>(app: &AppHandle<R>, activation: Activation) -> Result<(), String> {
    {
        let mut pending = ACTIVATIONS.lock().unwrap();
        if pending.len() >= 64 { return Err("notification_activation_queue_full".into()); }
        pending.push(activation);
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move { drain(&app).await; });
    Ok(())
}
/// DB may be unavailable during startup/first-launch. Keep pending input until
/// the existing app-level UI bridge is ready and asks for pending navigation.
async fn drain<R: Runtime>(app: &AppHandle<R>) {
    if app.try_state::<crate::state::AppState>().is_none() { return; }
    let pending = std::mem::take(&mut *ACTIVATIONS.lock().unwrap());
    for activation in pending {
        if let Err(reason) = dispatch(app, activation).await {
            log::warn!("Notification activation rejected: {}", reason);
            *ERROR.lock().unwrap() = Some(reason);
            let _ = app.emit("notification-navigation-ready", ());
        }
    }
}
async fn dispatch<R: Runtime>(app: &AppHandle<R>, activation: Activation) -> Result<(), String> {
    match activation {
        Activation::Action(nonce) => {
            #[cfg(windows)]
            if crate::autorecord_apps::activate_zoom_offer(app, &nonce).await? { return Ok(()); }
            if let Some(tag) = crate::audio::recording_commands::activate_notification_action(&nonce)? {
                // Acceptance and first-terminal reservation happened atomically.
                // Continue leaves the phase recording, Discard owns cleanup.
                let cleanup = crate::audio::recording_commands::dispatch_discard(app).await;
                #[cfg(windows)]
                super::windows::remove(&tag).map_err(|e| e.to_string())?;
                #[cfg(not(windows))]
                let _ = tag;
                cleanup?;
                crate::audio::recording_commands::dispatch_end_policy(app).await;
            }
        }
        Activation::OpenMeeting(meeting_id) => {
            let state = app.try_state::<crate::state::AppState>().ok_or("database_not_ready")?;
            validate_persisted_meeting(state.db_manager.pool(), &meeting_id).await?;
            let request = NAVIGATION.lock().unwrap().enqueue_validated(meeting_id).map_err(str::to_owned)?;
            crate::tray::focus_main_window(app);
            let _ = app.emit("notification-navigation-ready", request);
        }
    }
    Ok(())
}
async fn validate_persisted_meeting(pool: &sqlx::SqlitePool, meeting_id: &str) -> Result<(), String> {
    match crate::database::repositories::meeting::MeetingsRepository::get_meeting(pool, meeting_id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) | Err(sqlx::Error::RowNotFound) => Err("This saved meeting is no longer available.".into()),
        Err(_) => Err("The saved meeting could not be opened. Please try again.".into()),
    }
}
#[tauri::command]
pub async fn pending_notification_navigation<R: Runtime>(app: AppHandle<R>) -> Result<Option<NavigationRequest>, String> {
    drain(&app).await;
    if !ACTIVATIONS.lock().unwrap().is_empty() && app.try_state::<crate::state::AppState>().is_none() { return Err("database_not_ready".into()); }
    // Revalidate at delivery: an otherwise valid activation may wait through UI
    // absence while the user deletes the meeting from another existing view.
    loop {
        let request = NAVIGATION.lock().unwrap().pending();
        let Some(request) = request else { break; };
        let state = app.try_state::<crate::state::AppState>().ok_or("database_not_ready")?;
        if let Err(error) = validate_persisted_meeting(state.db_manager.pool(), &request.meeting_id).await {
            if error == "This saved meeting is no longer available." {
                NAVIGATION.lock().unwrap().acknowledge(&request.request_id);
            }
            return Err(error);
        }
        if NAVIGATION.lock().unwrap().pending().as_ref() == Some(&request) { return Ok(Some(request)); }
    }
    // A consumed error must not hide a ready validated request indefinitely.
    if let Some(error) = ERROR.lock().unwrap().take() { return Err(error); }
    Ok(None)
}
#[tauri::command]
pub fn acknowledge_notification_navigation(request_id: String) -> bool {
    NAVIGATION.lock().unwrap().acknowledge(&request_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn missing_repository_row_never_enqueues_navigation() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE meetings (id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, folder_path TEXT)").execute(&pool).await.unwrap();
        assert_eq!(validate_persisted_meeting(&pool, "missing-meeting").await, Err("This saved meeting is no longer available.".into()));
        assert!(NAVIGATION.lock().unwrap().pending().is_none());
    }
}
