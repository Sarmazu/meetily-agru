//! Windows-only transport behind the existing SystemNotificationHandler.
//! No identity/registry/shortcut writes occur at runtime.
use super::types::{Notification, NotificationActionType};
use std::{ffi::c_void, sync::{Arc, LazyLock, Mutex, mpsc}, thread};
use tauri::{AppHandle, Runtime};
use windows::{core::{implement, Interface, IInspectable, IUnknown, Ref, GUID, HSTRING, PCWSTR, BOOL},
    Data::Xml::Dom::XmlDocument, Foundation::TypedEventHandler,
    UI::Notifications::{ToastActivatedEventArgs, ToastNotification, ToastNotificationManager},
    Win32::{Foundation::{CLASS_E_NOAGGREGATION, E_POINTER}, System::{Com::{CoRegisterClassObject, CoRevokeClassObject, IClassFactory, IClassFactory_Impl, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE}, WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED}},
    UI::Notifications::{INotificationActivationCallback, INotificationActivationCallback_Impl, NOTIFICATION_USER_INPUT_DATA}}};
const APP: &str = "com.meetily.ai";
const GROUP: &str = "autorecord";
// Product-specific identity. Never borrow the synthetic probe CLSID.
pub const ACTIVATOR: GUID = GUID::from_u128(0x710d84a8_3814_4d69_9eb0_3c349d931a14);
type Callback = Arc<dyn Fn(&str) + Send + Sync>;
#[implement(INotificationActivationCallback)]
struct Activator { callback: Callback }
impl INotificationActivationCallback_Impl for Activator_Impl {
    fn Activate(&self, app: &PCWSTR, args: &PCWSTR, _: *const NOTIFICATION_USER_INPUT_DATA, _: u32) -> windows::core::Result<()> {
        if unsafe { app.to_string()? } == APP { (self.callback)(&unsafe { args.to_string()? }); }
        Ok(())
    }
}
#[implement(IClassFactory)]
struct Factory { callback: Callback }
impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<'_, IUnknown>, iid: *const GUID, output: *mut *mut c_void) -> windows::core::Result<()> {
        if iid.is_null() || output.is_null() { return Err(E_POINTER.into()); }
        unsafe { *output = std::ptr::null_mut(); }
        if !outer.is_null() { return Err(CLASS_E_NOAGGREGATION.into()); }
        let activator: INotificationActivationCallback = Activator { callback: self.callback.clone() }.into();
        unsafe { activator.query(iid, output).ok() }
    }
    fn LockServer(&self, _: BOOL) -> windows::core::Result<()> { Ok(()) }
}
enum Command { Permission(mpsc::SyncSender<Result<bool, String>>), Show(Notification, mpsc::SyncSender<Result<(), String>>), Remove(String, mpsc::SyncSender<Result<(), String>>), Shutdown }
struct Worker { sender: mpsc::Sender<Command>, join: thread::JoinHandle<()> }
static WORKER: LazyLock<Mutex<Option<Worker>>> = LazyLock::new(|| Mutex::new(None));
struct ToastGuard { toast: ToastNotification, token: i64 }
impl Drop for ToastGuard { fn drop(&mut self) { let _ = self.toast.RemoveActivated(self.token); } }
struct Apartment;
impl Drop for Apartment { fn drop(&mut self) { unsafe { RoUninitialize(); } } }
struct Registration(u32);
impl Drop for Registration { fn drop(&mut self) { let _ = unsafe { CoRevokeClassObject(self.0) }; } }

pub fn initialize<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    let mut worker = WORKER.lock().unwrap();
    if worker.is_some() { return Ok(()); }
    let (sender, receiver) = mpsc::channel();
    let (ready, initialized) = mpsc::sync_channel(1);
    let callback: Callback = Arc::new(move |value| {
        if let Err(error) = super::activation::receive(&app, value) { log::warn!("Notification activation rejected: {}", error); }
    });
    let join = thread::Builder::new().name("windows-notifications".into()).spawn(move || {
        let initialized_runtime = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        if let Err(error) = initialized_runtime { let _ = ready.send(Err(error.to_string())); return; }
        let _apartment = Apartment;
        let factory: IClassFactory = Factory { callback: callback.clone() }.into();
        let cookie = match unsafe { CoRegisterClassObject(&ACTIVATOR, &factory, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE) } {
            Ok(cookie) => cookie, Err(error) => { let _ = ready.send(Err(error.to_string())); return; }
        };
        let _registration = Registration(cookie);
        let mut toasts: Vec<ToastGuard> = Vec::new();
        let mut removals = std::collections::HashMap::<String, (u32, std::time::Instant)>::new();
        let _ = ready.send(Ok(()));
        loop {
            match receiver.recv_timeout(std::time::Duration::from_millis(250)) {
                Ok(Command::Permission(result)) => {
                    let permission = ToastNotificationManager::CreateToastNotifierWithId(&APP.into())
                        .and_then(|notifier| notifier.Setting())
                        .map(|setting| setting == windows::UI::Notifications::NotificationSetting::Enabled)
                        .map_err(|error| error.to_string());
                    let _ = result.send(permission);
                }
                Ok(Command::Show(notification, result)) => { let _ = result.send(submit(notification, callback.clone(), &mut toasts)); }
                Ok(Command::Remove(tag, result)) => {
                    let removed = remove_native(&tag).map_err(|e| e.to_string());
                    if removed.is_err() {
                        if removals.len() < 128 { removals.entry(tag).or_insert((0, std::time::Instant::now())); }
                        else { log::warn!("Targeted notification removal retry capacity exhausted"); }
                    }
                    let _ = result.send(removed);
                }
                Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
            for tag in crate::audio::recording_commands::expire_notification_actions() {
                if removals.len() < 128 { removals.entry(tag).or_insert((0, std::time::Instant::now())); }
                else { log::warn!("Targeted notification removal retry capacity exhausted"); }
            }
            removals.retain(|tag, (attempts, next)| {
                if std::time::Instant::now() < *next { return true; }
                if remove_native(tag).is_ok() { return false; }
                if *attempts == 0 { log::warn!("Targeted notification removal failed; retry retained"); }
                *attempts = attempts.saturating_add(1);
                if *attempts >= 5 {
                    log::warn!("Targeted notification removal failed after five retries; authority remains revoked");
                    return false;
                }
                *next = std::time::Instant::now() + std::time::Duration::from_secs(1u64 << (*attempts).min(5));
                true
            });
        }
        // Release handlers before apartment/COM factory cleanup.
        toasts.clear();
    }).map_err(|e| e.to_string())?;
    match initialized.recv().map_err(|e| e.to_string())? {
        Ok(()) => { *worker = Some(Worker { sender, join }); Ok(()) }
        Err(error) => { let _ = join.join(); Err(error) }
    }
}
pub fn shutdown() {
    let worker = WORKER.lock().unwrap().take();
    if let Some(worker) = worker { let _ = worker.sender.send(Command::Shutdown); let _ = worker.join.join(); }
}
fn request(command: impl FnOnce(mpsc::SyncSender<Result<(), String>>) -> Command) -> Result<(), String> {
    let sender = WORKER.lock().unwrap().as_ref().ok_or("windows_notifications_not_initialized")?.sender.clone();
    let (reply, result) = mpsc::sync_channel(1);
    sender.send(command(reply)).map_err(|e| e.to_string())?;
    result.recv().map_err(|e| e.to_string())?
}
pub fn request_permission() -> Result<bool, String> {
    let sender = WORKER.lock().unwrap().as_ref().ok_or("windows_notifications_not_initialized")?.sender.clone();
    let (reply, result) = mpsc::sync_channel(1);
    sender.send(Command::Permission(reply)).map_err(|e| e.to_string())?;
    result.recv().map_err(|e| e.to_string())?
}
pub fn show(notification: Notification) -> Result<(), String> { request(|reply| Command::Show(notification, reply)) }
pub fn remove(tag: &str) -> Result<(), String> { request(|reply| Command::Remove(tag.to_owned(), reply)) }
fn remove_native(tag: &str) -> windows::core::Result<()> {
    ToastNotificationManager::History()?.RemoveGroupedTagWithId(&tag.into(), &GROUP.into(), &APP.into())
}
fn escape(value: &str) -> String { value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;") }
fn submit(notification: Notification, callback: Callback, toasts: &mut Vec<ToastGuard>) -> Result<(), String> {
    let result = (|| -> windows::core::Result<()> {
        let mut actions = String::new();
        for action in &notification.actions {
            if !matches!(action.action_type, NotificationActionType::Button) || super::actions::parse_activation(&action.id).is_err() {
                return Err(windows::core::Error::from_hresult(windows::core::HRESULT(0x80070057u32 as i32)));
            }
            actions.push_str(&format!("<action content=\"{}\" arguments=\"{}\" activationType=\"foreground\"/>", escape(&action.title), escape(&action.id)));
        }
        let xml = XmlDocument::new()?;
        xml.LoadXml(&HSTRING::from(format!("<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual><actions>{}</actions>{}</toast>", escape(&notification.title), escape(&notification.body), actions, if notification.sound { "" } else { "<audio silent=\"true\"/>" })))?;
        let toast = ToastNotification::CreateToastNotification(&xml)?;
        let tag = notification.id.unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..16].to_owned());
        toast.SetTag(&tag.into())?; toast.SetGroup(&GROUP.into())?;
        let token = toast.Activated(&TypedEventHandler::new(move |_, args: Ref<'_, IInspectable>| {
            if let Some(args) = args.as_ref() { let args: ToastActivatedEventArgs = args.cast()?; callback(&args.Arguments()?.to_string()); }
            Ok(())
        }))?;
        let guard = ToastGuard { toast, token };
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&APP.into())?;
        notifier.Show(&guard.toast)?;
        // Bounded callbacks; history activation remains available through COM.
        if toasts.len() >= 64 { toasts.remove(0); }
        toasts.push(guard);
        Ok(())
    })();
    result.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn escaping_cannot_inject_toast_xml() {
        assert_eq!(escape("<&\"'>"), "&lt;&amp;&quot;&apos;&gt;");
    }
    #[test]
    fn uninitialized_transport_reports_failure_instead_of_submission() {
        // Never initializes WinRT, starts capture or registers an identity.
        assert!(show(Notification::test_notification()).is_err());
    }
}
