//! Runtime-only notification authority. The registry is owned and locked by the
//! recording lifecycle; OS callbacks never supply recording identity or paths.
use std::collections::HashMap;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action { Continue, Discard, StopSave }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authority {
    pub runtime_id: String,
    pub session_id: String,
    pub generation: String,
    pub attempt_id: String,
    pub deadline_ms: u64,
    pub action: Action,
    pub tag: String,
}
#[derive(Default)]
pub struct ActionRegistry { entries: HashMap<String, Authority> }
impl ActionRegistry {
    pub fn issue(&mut self, authority: Authority) -> String {
        let nonce = uuid::Uuid::new_v4().to_string();
        self.entries.insert(nonce.clone(), authority);
        nonce
    }
    pub fn consume(&mut self, nonce: &str, now_ms: u64, runtime: &str, session: &str, generation: &str) -> Option<Authority> {
        // Remove before checking: invalid/expired callbacks cannot be retried.
        let authority = self.entries.remove(nonce)?;
        (now_ms < authority.deadline_ms && authority.runtime_id == runtime
            && authority.session_id == session && authority.generation == generation).then_some(authority)
    }
    pub fn revoke_attempt(&mut self, attempt: &str) { self.entries.retain(|_, a| a.attempt_id != attempt); }
    pub fn revoke_all(&mut self) -> Vec<String> {
        let mut tags: Vec<_> = self.entries.drain().map(|(_, authority)| authority.tag).collect();
        tags.sort(); tags.dedup(); tags
    }
    pub fn expire(&mut self, now_ms: u64) -> Vec<String> {
        let mut tags = Vec::new();
        self.entries.retain(|_, a| { if now_ms >= a.deadline_ms { tags.push(a.tag.clone()); false } else { true } });
        tags.sort(); tags.dedup(); tags
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Activation { Action(String), OpenMeeting(String) }
/// Strict grammar shared by live COM/WinRT and startup forwarding. No URI,
/// command, path, whitespace or shell decoding is accepted.
pub fn parse_activation(value: &str) -> Result<Activation, &'static str> {
    if let Some(nonce) = value.strip_prefix("meetily:action:") {
        if uuid::Uuid::parse_str(nonce).is_ok() && nonce.len() == 36 {
            return Ok(Activation::Action(nonce.to_owned()));
        }
    }
    if let Some(id) = value.strip_prefix("meetily:open:") {
        if valid_meeting_id(id) { return Ok(Activation::OpenMeeting(id.to_owned())); }
    }
    Err("invalid_notification_activation")
}
pub fn valid_meeting_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
#[derive(Debug, PartialEq, Eq)]
pub enum StartupRequest {
    OpenApplication,
    ComServer,
    Activate(Activation),
}

pub fn parse_startup_arguments(args: &[String]) -> Result<StartupRequest, &'static str> {
    match args {
        [_executable, route] if route == "--notification-com-server" => Ok(StartupRequest::ComServer),
        [_executable, route, embedding] if route == "--notification-com-server" && embedding == "-Embedding" => Ok(StartupRequest::ComServer),
        [_executable, switch, value] if switch == "--notification-activation" => parse_activation(value).map(StartupRequest::Activate),
        _ if args.iter().skip(1).any(|s| s.starts_with("--notification") || s.starts_with("meetily:")) => Err("invalid_notification_arguments"),
        _ => Ok(StartupRequest::OpenApplication),
    }
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct NavigationRequest { pub request_id: String, pub meeting_id: String }
#[derive(Default)]
pub struct NavigationQueue { requests: std::collections::VecDeque<NavigationRequest> }
impl NavigationQueue {
    /// Only call after repository validation. Retained until explicit delivery ack.
    pub fn enqueue_validated(&mut self, meeting_id: String) -> Result<NavigationRequest, &'static str> {
        if !valid_meeting_id(&meeting_id) { return Err("invalid_meeting_id"); }
        if self.requests.len() >= 64 { return Err("notification_navigation_queue_full"); }
        let request = NavigationRequest { request_id: uuid::Uuid::new_v4().to_string(), meeting_id };
        self.requests.push_back(request.clone()); Ok(request)
    }
    pub fn pending(&self) -> Option<NavigationRequest> { self.requests.front().cloned() }
    pub fn acknowledge(&mut self, request_id: &str) -> bool {
        if self.requests.front().is_some_and(|r| r.request_id == request_id) { self.requests.pop_front(); true } else { false }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn authority() -> Authority { Authority {runtime_id:"r".into(),session_id:"s".into(),generation:"1".into(),attempt_id:"a".into(),deadline_ms:20000,action:Action::Continue,tag:"start".into()} }
    #[test]
    fn notification_launches_are_distinct_from_opening_the_application() {
        let parse = |args: &[&str]| {
            parse_startup_arguments(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(parse(&["app"]), Ok(StartupRequest::OpenApplication));
        assert_eq!(parse(&["app", "--notification-com-server", "-Embedding"]), Ok(StartupRequest::ComServer));
        assert_eq!(parse(&["app", "--notification-activation", "meetily:open:meeting"]), Ok(StartupRequest::Activate(Activation::OpenMeeting("meeting".into()))));
        assert!(matches!(
            parse(&["app", "--notification-activation", "meetily:action:00000000-0000-4000-8000-000000000001"]),
            Ok(StartupRequest::Activate(Activation::Action(_)))
        ));
    }
    #[test] fn nonce_is_single_use_and_deadline_is_exclusive() {
        let mut registry = ActionRegistry::default();
        let token = registry.issue(authority());
        assert!(registry.consume(&token,19999,"r","s","1").is_some());
        assert!(registry.consume(&token,19999,"r","s","1").is_none());
        let token = registry.issue(authority());
        assert!(registry.consume(&token,20000,"r","s","1").is_none());
        for (r,s,g) in [("old","s","1"),("r","new","1"),("r","s","2")] {
            let token = registry.issue(authority()); assert!(registry.consume(&token,0,r,s,g).is_none());
        }
    }
    #[test] fn revoke_and_expiry_are_targeted() {
        let mut r = ActionRegistry::default(); let a = r.issue(authority());
        let mut other = authority(); other.attempt_id = "b".into(); other.deadline_ms=30000; other.tag="other".into(); let b=r.issue(other);
        r.revoke_attempt("a"); assert!(r.consume(&a,0,"r","s","1").is_none());
        assert!(r.expire(20000).is_empty()); assert!(r.consume(&b,20000,"r","s","1").is_some());
    }
    #[test] fn strict_parser_rejects_commands_paths_and_extra_arguments() {
        assert_eq!(parse_activation("meetily:open:meeting_1-2"),Ok(Activation::OpenMeeting("meeting_1-2".into())));
        for value in ["meetily:open:../file","meetily:open:a%2Fb","meetily:open:a b","meetily:action:whatever","cmd.exe", "meetily:open:"] { assert!(parse_activation(value).is_err()); }
        assert!(parse_startup_arguments(&["app".into(),"--notification-activation".into(),"meetily:open:m".into(),"extra".into()]).is_err());
    }
    #[test] fn navigation_survives_listener_absence_remount_and_stale_ack() {
        let mut q=NavigationQueue::default(); let first=q.enqueue_validated("meeting1".into()).unwrap(); let second=q.enqueue_validated("meeting2".into()).unwrap();
        assert_eq!(q.pending(),Some(first.clone())); assert_eq!(q.pending(),Some(first.clone()));
        assert!(!q.acknowledge(&second.request_id)); assert!(q.acknowledge(&first.request_id)); assert_eq!(q.pending(),Some(second));
    }
}
