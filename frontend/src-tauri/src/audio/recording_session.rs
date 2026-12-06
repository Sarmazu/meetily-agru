//! Correlation metadata owned by recording_commands, independent of manager presence.
//! No capture state or second recording engine lives here.
use serde::{Serialize, Deserialize};
use std::time::Instant;
fn runtime_origin() -> Instant { *std::sync::OnceLock::get_or_init(&RUNTIME_ORIGIN, Instant::now) }
static RUNTIME_ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
pub(crate) fn monotonic_ms() -> u64 { runtime_origin().elapsed().as_millis() as u64 }
pub(crate) fn monotonic_us() -> u64 { runtime_origin().elapsed().as_micros() as u64 }

use crate::notifications::actions::{Action, ActionRegistry, Authority};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRef {
    pub session_id: String,
    pub generation: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedSession {
    pub runtime_id: String,
    pub session: SessionRef,
}
/// Never deserialized from a webview argument. Future native adapters choose a route.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StartRoute {
    OrdinaryUi,
    Tray,
    Hotkey,
    Gesture,
    Detector,
    Offer,
}
impl StartRoute {
    fn origin(self) -> &'static str {
        match self {
            Self::OrdinaryUi | Self::Tray => "manual",
            _ => "automatic",
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct Session {
    #[serde(flatten)]
    pub reference: SessionRef,
    pub origin: &'static str,
    pub trigger: StartRoute,
    pub capture_confirmed_at_ms: Option<String>,
}
#[derive(Clone, Debug)]
pub struct FinalizationPayload {
    pub session: SessionRef,
    pub operation_id: String,
    pub native_saved: bool,
    pub artifact_ref: String,
    pub transcript_ref: String,
    pub meeting_title: String,
    pub folder_path: Option<String>,
    pub transcripts: Vec<serde_json::Value>,
    pub cleanup: bool,
}
impl Serialize for FinalizationPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let value = if self.cleanup {
            serde_json::json!({"session":self.session,"operation_id":self.operation_id,
                "discard_intent_ref":self.session.session_id,"artifact_ref":self.artifact_ref,
                "indexeddb_recovery_ref":self.transcript_ref,"meeting_id":null})
        } else {
            serde_json::json!({"session":self.session,"operation_id":self.operation_id,"native_saved":self.native_saved,
                "artifact_ref":self.artifact_ref,"transcript_ref":self.transcript_ref,"meeting_title":self.meeting_title,
                "folder_path":self.folder_path,"transcripts":self.transcripts})
        };
        value.serialize(serializer)
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct PendingAck {
    pub kind: &'static str,
    pub payload: FinalizationPayload,
    pub required_layers: Vec<&'static str>,
    pub acknowledged_layers: Vec<&'static str>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Outcome {
    pub session: SessionRef,
    pub outcome: &'static str,
    pub operation_id: Option<String>,
    pub meeting_id: Option<String>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ack {
    pub version: u8,
    pub runtime_id: String,
    pub session: SessionRef,
    pub operation_id: String,
    pub layer: String,
    pub outcome: String,
    pub meeting_id: Option<String>,
    pub error_code: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub version: u8,
    pub runtime_id: String,
    pub sequence: String,
    pub event_time_ms: String,
    pub generation: String,
    pub session: Option<SessionRef>,
    pub phase: &'static str,
    pub pending_ack: Option<PendingAck>,
    pub last_outcome: Option<Outcome>,
    pub origin: Option<&'static str>,
    pub trigger: Option<StartRoute>,
    pub capture_confirmed_at_ms: Option<String>,
    pub terminal_intent: Option<serde_json::Value>,
    pub capabilities: serde_json::Value,
    pub endpoints: serde_json::Value,
    pub coverage: serde_json::Value,
    pub farewell: Option<bool>,
    pub observation: Option<serde_json::Value>,
    pub end_prompt: Option<serde_json::Value>,
}
#[derive(Clone, Debug)]
pub(crate) enum EndEffect {
    Prompt { continue_nonce:String, stop_nonce:String, tag:String },
    Stop { expected:ExpectedSession, attempt_id:String },
}
#[derive(Default)]
struct EndState {
    floor:u64, mute:Option<u64>, baseline:Option<bool>, generation:u64, sequence:u64, last_mute_time:Option<u64>,
    endpoint:Option<String>, attempt:Option<String>, prompt:Option<serde_json::Value>,
    stop_requested:bool, stop_dispatched:bool, speaking:[bool;2],
}
pub struct Lifecycle {
    runtime_id: String,
    end:EndState,
    endpoints: serde_json::Value,
    speech: super::speech_coverage::Accumulator,
    speech_observation: Option<serde_json::Value>,
    farewell: super::farewell::Evidence,
    started: Instant,
    generation: u64,
    sequence: u64,
    session: Option<Session>,
    phase: &'static str,
    pending_ack: Option<PendingAck>,
    last_outcome: Option<Outcome>,
    operation_id: Option<String>,
    notification_actions: ActionRegistry,
    notification_attempt: Option<String>,
    retired_notification_tags: Vec<String>,
    discard_persistence: bool,
    discard_revoked: bool,
    discard_writer_unproven: bool,
}
impl Lifecycle {
    pub fn new() -> Self {
        Self {
            runtime_id: uuid::Uuid::new_v4().to_string(),
            started: runtime_origin(),
            end:EndState::default(),
            endpoints: serde_json::json!({"microphone":null,"system":null}),
            speech: Default::default(), speech_observation:None, farewell:Default::default(),
            generation: 0,
            sequence: 0,
            session: None,
            phase: "idle",
            pending_ack: None,
            last_outcome: None,
            operation_id: None,
            notification_actions: ActionRegistry::default(),
            notification_attempt: None,
            retired_notification_tags: Vec::new(),
            discard_persistence: false,
            discard_revoked: false,
            discard_writer_unproven: false,
        }
    }
    fn advance(&mut self) {
        self.sequence = self
            .sequence
            .checked_add(1)
            .expect("session sequence exhausted");
    }
    pub fn reserve(&mut self, route: StartRoute) -> Result<SessionRef, SessionRef> {
        if let Some(session) = &self.session {
            return Err(session.reference.clone());
        }
        self.generation = self
            .generation
            .checked_add(1)
            .expect("session generation exhausted");
        let reference = SessionRef {
            session_id: uuid::Uuid::new_v4().to_string(),
            generation: self.generation.to_string(),
        };
        self.session = Some(Session {
            reference: reference.clone(),
            origin: route.origin(),
            trigger: route,
            capture_confirmed_at_ms: None,
        });
        self.end=EndState::default();self.end.floor=monotonic_ms();
        self.farewell=Default::default();self.farewell.reset(monotonic_ms());
        self.speech=Default::default();self.speech.reset(monotonic_ms());self.speech_observation=None;
        self.phase = "starting";
        self.discard_revoked = false;
        self.discard_writer_unproven = false;
        self.advance();
        Ok(reference)
    }
    pub fn matches(&self, reference: &SessionRef) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| &s.reference == reference)
    }
    pub fn validate(&self, expected: &ExpectedSession) -> Result<(), String> {
        if expected.runtime_id != self.runtime_id || !self.matches(&expected.session) {
            return Err("stale_session".into());
        }
        Ok(())
    }
    pub fn confirm(&mut self, reference: &SessionRef) {
        if self.matches(reference) {
            self.session.as_mut().unwrap().capture_confirmed_at_ms =
                Some(self.started.elapsed().as_millis().to_string());
            self.phase = "recording";
            self.advance();
        }
    }
    pub fn stopping(&mut self) -> bool {
        if matches!(self.phase, "discarding" | "cleanup_pending") { return false; }
        self.retired_notification_tags.extend(self.notification_actions.revoke_all());
        self.notification_attempt = None;
        if self.session.is_some() {
            self.operation_id.get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
            self.phase = "finalizing_save";
            self.advance();
        }
        true
    }
    pub fn retry(&mut self) {
        if self.session.is_some() {
            self.phase = if self.is_discard() { "cleanup_pending" } else { "retryable_save_failure" };
            self.advance();
        }
    }
    pub fn finish(&mut self, reference: &SessionRef) {
        if self.matches(reference) {
            self.retired_notification_tags.extend(self.notification_actions.revoke_all());
            self.notification_attempt = None;
            self.farewell.reset(monotonic_ms());
            self.speech.reset(monotonic_ms());self.speech_observation=None;
            self.session = None;
            self.pending_ack = None;
            self.operation_id = None;
            self.phase = "idle";
            self.advance();
        }
    }
    pub fn require_save(&mut self, folder_path: Option<String>, meeting_title: String, transcripts: Vec<serde_json::Value>) {
        let session = self.reference().expect("save requires session");
        if !self.stopping() { return; }
        let payload = FinalizationPayload {
            artifact_ref: session.session_id.clone(), transcript_ref: session.session_id.clone(),
            session, operation_id: self.operation_id.clone().unwrap(), native_saved: true,
            folder_path, meeting_title, transcripts, cleanup: false,
        };
        self.pending_ack = Some(PendingAck { kind: "save", payload, required_layers: vec!["meeting_db"], acknowledged_layers: vec![] });
        self.advance();
    }
    pub fn terminal(&mut self, reference: &SessionRef, outcome: &'static str) {
        if self.matches(reference) {
            self.last_outcome = Some(Outcome { session: reference.clone(), outcome, operation_id: self.operation_id.clone(), meeting_id: None });
            self.finish(reference);
        }
    }
    pub fn validate_ack(&self, ack: &Ack) -> Result<(), String> {
        if ack.version != 1 || ack.runtime_id != self.runtime_id { return Err("stale_session".into()); }
        if let Some(last) = &self.last_outcome {
            if last.outcome == "discarded" && last.session == ack.session && last.operation_id.as_deref() == Some(&ack.operation_id)
                && ack.layer == "indexeddb_recovery" && ack.outcome == "complete" && ack.meeting_id.is_none() { return Ok(()); }
        }
        if let Some(last) = &self.last_outcome {
            if last.outcome == "saved" && last.session == ack.session && last.operation_id.as_deref() == Some(&ack.operation_id)
                && ack.layer == "meeting_db" && ack.outcome == "complete" && last.meeting_id == ack.meeting_id { return Ok(()); }
        }
        if (if self.is_discard() { ack.layer != "indexeddb_recovery" } else { ack.layer != "meeting_db" }) || !matches!(ack.outcome.as_str(), "complete" | "retryable_failure") { return Err("invalid_ack".into()); }
        if !self.matches(&ack.session) { return Err("stale_session".into()); }
        if self.pending_ack.as_ref().map(|p| &p.payload.operation_id) != Some(&ack.operation_id) { return Err("stale_operation".into()); }
        Ok(())
    }
    /// Called only after repository proof has been checked by the command bridge.
    pub fn acknowledge(&mut self, ack: &Ack) -> Result<(), String> {
        self.validate_ack(ack)?;
        if !self.matches(&ack.session) { return Ok(()); } // matching completed retry
        if ack.outcome == "retryable_failure" { self.retry(); return Ok(()); }
        if self.is_discard() {
            return Err("cleanup_requires_durable_proofs".into());
        }
        if ack.meeting_id.as_deref().is_none_or(str::is_empty) { return Err("missing_meeting_id".into()); }
        self.last_outcome = Some(Outcome { session: ack.session.clone(), outcome: "saved", operation_id: Some(ack.operation_id.clone()), meeting_id: ack.meeting_id.clone() });
        self.finish(&ack.session);
        Ok(())
    }
    /// Issued only by native notification producers, under the lifecycle lock.
    /// Discard and Stop-save stay unavailable until their owning stories wire them.
    pub fn issue_start_prompt(&mut self) -> Result<(String, String, u64), String> {
        let (nonce, _, tag, deadline) = self.issue_start_prompt_with_discard(false)?;
        Ok((nonce, tag, deadline))
    }
    pub fn issue_start_prompt_with_discard(&mut self, persistence: bool) -> Result<(String, Option<String>, String, u64), String> {
        if self.phase != "recording" { return Err("not_recording".into()); }
        let session = self.session.as_ref().ok_or("not_recording")?;
        if session.origin != "automatic" { return Err("not_automatic".into()); }
        let capture: u64 = session.capture_confirmed_at_ms.as_ref().ok_or("capture_not_confirmed")?.parse().map_err(|_| "invalid_capture_clock")?;
        let deadline = capture.saturating_add(20_000);
        if self.started.elapsed().as_millis() >= deadline as u128 { return Err("prompt_expired".into()); }
        self.retired_notification_tags.extend(self.notification_actions.revoke_all());
        let attempt = uuid::Uuid::new_v4().to_string();
        let tag = uuid::Uuid::new_v4().simple().to_string()[..16].to_owned();
        let nonce = self.notification_actions.issue(Authority {
            runtime_id: self.runtime_id.clone(), session_id: session.reference.session_id.clone(),
            generation: session.reference.generation.clone(), attempt_id: attempt.clone(),
            deadline_ms: deadline, action: Action::Continue, tag: tag.clone(),
        });
        let discard = (persistence && !self.discard_revoked).then(|| self.notification_actions.issue(Authority {
            runtime_id: self.runtime_id.clone(), session_id: session.reference.session_id.clone(),
            generation: session.reference.generation.clone(), attempt_id: attempt.clone(),
            deadline_ms: deadline, action: Action::Discard, tag: tag.clone(),
        }));
        self.notification_attempt = Some(attempt);
        Ok((nonce, discard, tag, deadline))
    }
    pub fn activate_notification(&mut self, nonce: &str) -> Result<Option<String>, String> {
        self.activate_notification_at(nonce,monotonic_ms())
    }
    pub(crate) fn activate_notification_at(&mut self,nonce:&str,now:u64)->Result<Option<String>,String>{
        let session = match &self.session { Some(s) if self.phase == "recording" => s, _ => return Ok(None) };
        let authority = self.notification_actions.consume(nonce, now,
            &self.runtime_id, &session.reference.session_id, &session.reference.generation);
        let Some(authority) = authority else { return Ok(None); };
        if self.notification_attempt.as_deref() != Some(&authority.attempt_id) { return Ok(None); }
        match authority.action {
            Action::Continue => {
                self.discard_revoked = true;
                self.notification_actions.revoke_attempt(&authority.attempt_id);
                self.notification_attempt = None;
                self.reset_end(now);
                self.advance();
                Ok(Some(authority.tag))
            }
            Action::Discard => {
                if session.origin != "automatic" || self.discard_revoked { return Ok(None); }
                self.notification_actions.revoke_attempt(&authority.attempt_id);
                self.notification_attempt = None;
                self.operation_id = Some(uuid::Uuid::new_v4().to_string());
                self.phase = "discarding";
                self.advance();
                Ok(Some(authority.tag))
            }
            Action::StopSave => {
                if self.end.attempt.as_deref()!=Some(&authority.attempt_id) || self.end.prompt.is_none() || self.end_count(now)<2 { return Ok(None); }
                self.end.stop_requested=true;
                self.end.prompt=None;
                self.stopping();
                Ok(Some(authority.tag))
            },
        }
    }
    pub fn expire_notification_actions(&mut self) -> Vec<String> {
        let mut tags = std::mem::take(&mut self.retired_notification_tags);
        tags.extend(self.notification_actions.expire(self.started.elapsed().as_millis().min(u64::MAX as u128) as u64));
        tags.sort(); tags.dedup(); tags
    }
    pub fn mark_discard_writer_unproven(&mut self) { self.discard_writer_unproven = true; }
    pub fn discard_writer_unproven(&self) -> bool { self.discard_writer_unproven }
    pub fn set_discard_persistence(&mut self, ready: bool) { self.discard_persistence = ready; }
    pub fn is_discard(&self) -> bool { matches!(self.phase, "discarding" | "cleanup_pending") }
    pub fn operation(&self) -> Option<String> { self.operation_id.clone() }
    pub fn restore_cleanup(&mut self, reference: SessionRef, operation: String, acknowledged: Vec<&'static str>) -> Result<(), String> {
        if self.reference().as_ref().is_some_and(|s| s != &reference) { return Err("cleanup_session_conflict".into()); }
        if self.session.is_none() {
            self.generation = self.generation.max(reference.generation.parse().map_err(|_| "invalid_cleanup_generation")?);
            // Recovery work has no capture clock or actionable nonce.
            self.session = Some(Session { reference: reference.clone(), origin: "automatic", trigger: StartRoute::Detector, capture_confirmed_at_ms: None });
        }
        self.operation_id = Some(operation.clone());
        self.phase = "cleanup_pending";
        self.pending_ack = Some(PendingAck { kind: "cleanup", payload: FinalizationPayload {
            artifact_ref: reference.session_id.clone(), transcript_ref: reference.session_id.clone(),
            session: reference, operation_id: operation, native_saved: false, meeting_title: String::new(),
            folder_path: None, transcripts: vec![], cleanup: true,
        }, required_layers: vec!["native_artifacts", "meeting_db", "native_recovery", "indexeddb_recovery"], acknowledged_layers: acknowledged });
        self.advance();
        Ok(())
    }
    pub(crate) fn speech_authority(&self)->Option<super::speech_coverage::Authority>{
        self.reference().map(|session|super::speech_coverage::Authority{runtime:self.runtime_id.clone(),session})
    }
    pub(crate) fn speech_valid(&self,a:&super::speech_coverage::Authority)->bool{
        a.runtime==self.runtime_id && self.matches(&a.session) && matches!(self.phase,"starting"|"recording")
    }
    pub(crate) fn speech_reset(&mut self,a:&super::speech_coverage::Authority,reason:&str)->Option<Snapshot>{
        self.speech_reset_at(a,reason,monotonic_ms())
    }
    pub(crate) fn speech_reset_at(&mut self,a:&super::speech_coverage::Authority,reason:&str,now:u64)->Option<Snapshot>{
        if !self.speech_valid(a){return None;}
        self.reset_end(now);self.advance();
        self.speech_observation=Some(serde_json::json!({"kind":"reset","runtime_id":self.runtime_id,"source_id":"capture_coverage","source_sequence":self.sequence.to_string(),"observation_id":format!("coverage-{}",self.sequence),"session":a.session,"event_time_ms":now.to_string(),"delivered_at_ms":now.to_string(),"endpoint_id":null,"endpoint_generation":"0","payload":{"reset_reason":reason}}));
        Some(self.snapshot())
    }
    pub(crate) fn speech_binding(&mut self,source:&super::recording_state::DeviceType,generation:u64,endpoint_id:Option<String>)->Snapshot {
        self.speech.reset(monotonic_ms());
        self.endpoints[super::speech_coverage::name(source)]=serde_json::json!({"endpoint_id":endpoint_id,"endpoint_generation":generation.to_string(),"resolution":if endpoint_id.is_some(){"resolved"}else{"unavailable"},"stable_since_ms":monotonic_ms().to_string()});
        if let Some(a)=self.speech_authority(){if let Some(snapshot)=self.speech_reset(&a,"endpoint_changed"){return snapshot;}}
        self.advance();self.snapshot()
    }
    pub(crate) fn speech_observe(&mut self,a:&super::speech_coverage::Authority,source:&super::recording_state::DeviceType,generation:u64,sequence:u64,from:u64,to:u64,decision:super::speech_coverage::Decision)->Option<Snapshot>{
        self.speech_observe_at(a,source,generation,sequence,from,to,decision,monotonic_ms())
    }
    pub(crate) fn speech_observe_at(&mut self,a:&super::speech_coverage::Authority,source:&super::recording_state::DeviceType,generation:u64,sequence:u64,from:u64,to:u64,decision:super::speech_coverage::Decision,now:u64)->Option<Snapshot>{
        if !self.speech_valid(a){return None;}
        let before=self.speech.snapshot(now);
        if !self.speech.observe(source,generation,sequence,from,to,decision,now){
            if self.speech.snapshot(now)!=before {return self.speech_reset_at(a,"coverage_lost",now);}
            return None;
        }
        let i=super::speech_coverage::index(source);
        if decision==super::speech_coverage::Decision::Unknown {
            if matches!(source, super::recording_state::DeviceType::Microphone) {
                // The coverage accumulator already reset on Unknown. A microphone
                // frame can become ambiguous before its mute callback arrives.
                self.end.speaking[i] = false;
            } else {
                self.reset_end(now);
            }
        } else if decision==super::speech_coverage::Decision::Speech {
            if !self.end.speaking[i] {let speaking=self.end.speaking;self.reset_end(from);self.end.speaking=speaking;}
            self.end.speaking[i]=true;
        } else { self.end.speaking[i]=false; }
        self.advance();
        let coverage=super::speech_coverage::Interval{source:super::speech_coverage::name(source),endpoint_generation:generation.to_string(),from_ms:from.to_string(),to_ms:to.to_string(),availability:if decision==super::speech_coverage::Decision::Unknown{"unknown"}else{"available"},speech:decision};
        self.speech_observation=Some(serde_json::json!({"kind":"speech","runtime_id":self.runtime_id,"source_id":format!("capture_{}",super::speech_coverage::name(source)),"source_sequence":sequence.to_string(),"observation_id":format!("speech-{}-{}",generation,sequence),"session":a.session,"event_time_ms":to.to_string(),"delivered_at_ms":now.to_string(),"endpoint_id":null,"endpoint_generation":generation.to_string(),"payload":{"coverage":[coverage]}}));
        Some(self.snapshot())
    }
    pub(crate) fn farewell_observe(&mut self, segment:&super::farewell::LiveSegment,id:u64,text:&str)->Option<Snapshot>{
        if !self.speech_valid(&segment.authority) || self.phase!="recording" {return None;}
        let now=monotonic_ms();let detected=super::farewell::detected(text);
        if !self.farewell.observe(segment,id,detected,now){return None;}
        let end=self.farewell.eligible_time(segment,now);
        self.advance();
        self.speech_observation=Some(serde_json::json!({"kind":"farewell","runtime_id":self.runtime_id,"source_id":"live_asr","source_sequence":id.to_string(),"observation_id":format!("farewell-{}",id),"session":segment.authority.session,"event_time_ms":end.unwrap_or(now).to_string(),"delivered_at_ms":now.to_string(),"endpoint_id":null,"endpoint_generation":"0","payload":{"segment_id":id.to_string(),"start_sample":segment.start_sample.to_string(),"end_sample":segment.end_sample.to_string(),"sample_rate_hz":segment.sample_rate_hz,"mapping":if end.is_some(){"reliable"}else{"unknown"},"audio_end_time_ms":end.map(|v|v.to_string()),"detected":if end.is_some(){Some(detected)}else{None}}}));
        Some(self.snapshot())
    }
    /// Evidence accessor only; the end-policy owns attempts and terminal decisions.
    pub(crate) fn farewell_value(&self,a:&super::speech_coverage::Authority)->Option<bool>{
        if self.speech_valid(a) && self.phase=="recording" {self.farewell.value(monotonic_ms())}else{None}
    }
    pub(crate) fn speech_tick(&mut self,a:&super::speech_coverage::Authority)->Option<Snapshot>{
        if self.speech_valid(a) && self.speech.stale(monotonic_ms()) {self.speech_reset(a,"capture_gap")}else{None}
    }
    pub(crate) fn speech_silence(&self,a:&super::speech_coverage::Authority)->Option<bool>{
        if self.speech_valid(a){self.speech.value(monotonic_ms())}else{None}
    }
    #[cfg(test)]
    pub(crate) fn speech_silence_at(&self,now:u64)->Option<bool>{self.speech.value(now)}
    /// Narrow interface for the end-policy story; does not create an attempt or stop.
    pub(crate) fn reset_speech_floor(&mut self,a:&super::speech_coverage::Authority)->Option<Snapshot>{self.speech_reset(a,"continue")}
    pub(crate) fn observe_microphone(&mut self) -> Snapshot { self.advance(); self.snapshot() }
    pub(crate) fn set_microphone_binding(&mut self, binding: serde_json::Value) -> Snapshot {
        // During capture, the committed stream lease owns endpoint identity.
        if !matches!(self.phase,"starting"|"recording") {self.endpoints["microphone"] = binding;}
        self.advance(); self.snapshot()
    }
    fn reset_end(&mut self, now:u64) {
        self.speech.reset(now);self.farewell.reset(now);self.end.speaking=[false;2];
        self.end.floor=self.end.floor.max(now);self.end.mute=None;
        self.end.stop_requested=false;self.end.stop_dispatched=false;
        if let Some(prompt)=self.end.prompt.take() {if let Some(tag)=prompt["tag"].as_str(){self.retired_notification_tags.push(tag.to_owned());}}
        if let Some(attempt)=self.end.attempt.take() {
            self.notification_actions.revoke_attempt(&attempt);
            if self.notification_attempt.as_deref()==Some(&attempt){self.notification_attempt=None;}
        }
    }
    pub(crate) fn mute_reset(&mut self) {
        if matches!(self.phase, "starting" | "recording") { self.reset_end(monotonic_ms()); self.end.baseline=None;self.advance(); }
    }
    pub(crate) fn mute_observe(&mut self, endpoint:Option<&str>, event:&crate::microphone_gesture::MuteEvent) {
        self.mute_observe_at(endpoint,event,monotonic_ms());
    }
    fn mute_observe_at(&mut self,endpoint:Option<&str>,event:&crate::microphone_gesture::MuteEvent,now:u64) {
        if !matches!(self.phase, "starting" | "recording") { return; }
        if self.reference().as_ref().is_some_and(|s|crate::microphone_gesture::is_start_gesture_observation(s,event.generation,event.sequence)) {return;}
        let capture=self.endpoints["microphone"]["endpoint_id"].as_str();
        if endpoint.is_none() || endpoint!=capture {self.reset_end(now);self.end.baseline=None;return;}
        if event.generation<self.end.generation || (event.generation==self.end.generation && event.sequence<=self.end.sequence) {return;}
        if self.end.generation!=event.generation || self.end.endpoint.as_deref()!=endpoint {
            self.reset_end(now);self.end.baseline=None;self.end.generation=event.generation;self.end.last_mute_time=None;self.end.endpoint=endpoint.map(str::to_owned);
        }
        if self.end.last_mute_time.is_some_and(|last|event.time<last){return;}
        self.end.sequence=event.sequence;self.end.last_mute_time=Some(event.time);
        if event.time>now || now-event.time>crate::microphone_gesture::FRESH_MS || event.attribution!=crate::microphone_gesture::Attribution::External || event.muted.is_none() {
            self.reset_end(now);self.end.baseline=None;return;
        }
        let previous=self.end.baseline;self.end.baseline=event.muted;
        // WASAPI may establish the baseline while capture is still starting.
        // An edge observed before confirmation updates the baseline only, even
        // if its callback reaches the owner after confirmation.
        let confirmed_at = self.session.as_ref()
            .and_then(|session| session.capture_confirmed_at_ms.as_deref())
            .and_then(|time| time.parse::<u64>().ok());
        if event.initial || confirmed_at.is_none_or(|time| event.time <= time) {return;}
        if event.muted==Some(false) && previous!=Some(false) {self.reset_end(now);}
        else if previous==Some(false) && event.muted==Some(true) && event.time>self.end.floor {self.end.mute=Some(event.time);}
        self.advance();
    }
    fn end_count(&self,now:u64)->u8 {
        u8::from(self.farewell.value(now)==Some(true))+u8::from(self.speech.value(now)==Some(true))+
        // Allow a matching unmute to arrive within the normal callback freshness bound.
        u8::from(self.end.baseline == Some(true) && self.end.mute.is_some_and(|time| {
            time > self.end.floor && now.checked_sub(time).is_some_and(|age| {
                age > crate::microphone_gesture::GESTURE_MS + crate::microphone_gesture::FRESH_MS && age <= 60_000
            })
        }))
    }
    pub(crate) fn end_effect(&mut self)->Option<EndEffect>{ self.end_effect_at(monotonic_ms()) }
    pub(crate) fn end_effect_at(&mut self,now:u64)->Option<EndEffect>{
        if self.phase=="finalizing_save" && self.end.stop_requested && !self.end.stop_dispatched {
            self.end.stop_dispatched=true;
            return Some(EndEffect::Stop{expected:ExpectedSession{runtime_id:self.runtime_id.clone(),session:self.reference()?},attempt_id:self.end.attempt.clone()?});
        }
        if self.phase!="recording" {return None;}
        let count=self.end_count(now);
        if count<2 {
            if self.end.attempt.is_some(){self.reset_end(now);self.advance();}
            return None;
        }
        let session=self.session.as_ref()?.clone();
        if (count==3 && session.origin=="automatic") || self.end.stop_requested {
            if self.end.stop_dispatched {return None;}
            let attempt=self.end.attempt.get_or_insert_with(||uuid::Uuid::new_v4().to_string()).clone();
            self.end.stop_dispatched=true;
            return Some(EndEffect::Stop{expected:ExpectedSession{runtime_id:self.runtime_id.clone(),session:session.reference},attempt_id:attempt});
        }
        if self.end.attempt.is_some(){return None;}
        self.retired_notification_tags.extend(self.notification_actions.revoke_all());
        let attempt=uuid::Uuid::new_v4().to_string();let tag=uuid::Uuid::new_v4().simple().to_string()[..16].to_owned();
        let mut issue=|action|self.notification_actions.issue(Authority{runtime_id:self.runtime_id.clone(),session_id:session.reference.session_id.clone(),generation:session.reference.generation.clone(),attempt_id:attempt.clone(),deadline_ms:now.saturating_add(60_000),action,tag:tag.clone()});
        let continue_nonce=issue(Action::Continue);let stop_nonce=issue(Action::StopSave);
        self.notification_attempt=Some(attempt.clone());self.end.attempt=Some(attempt);
        self.end.prompt=Some(serde_json::json!({"continue_nonce":continue_nonce,"stop_nonce":stop_nonce,"tag":tag}));self.advance();
        Some(EndEffect::Prompt{continue_nonce,stop_nonce,tag})
    }
    pub(crate) fn claim_end_stop(&mut self,expected:&ExpectedSession,attempt:&str)->Result<(),String>{
        self.claim_end_stop_at(expected,attempt,monotonic_ms())
    }
    pub(crate) fn claim_end_stop_at(&mut self,expected:&ExpectedSession,attempt:&str,now:u64)->Result<(),String>{
        self.validate(expected)?;
        if self.phase=="finalizing_save" && self.end.stop_requested && self.end.attempt.as_deref()==Some(attempt){return Ok(());}
        let count=self.end_count(now);
        if self.phase!="recording" || self.end.attempt.as_deref()!=Some(attempt) ||
            !(count>=2 && (self.end.stop_requested || (count==3 && self.session.as_ref().is_some_and(|s|s.origin=="automatic")))) {return Err("stale_end_attempt".into());}
        self.end.prompt=None;self.stopping();Ok(())
    }
    #[cfg(test)]
    pub(crate) fn prepare_end_test(&mut self,automatic:bool)->EndEffect {
        // Feed production evidence paths with a supplied monotonic test clock.
        let session = self.session.as_mut().unwrap();
        if automatic { session.origin="automatic"; }
        session.capture_confirmed_at_ms = Some("1000".into());
        self.end.floor = 1_000;
        self.reset_end(1000);self.endpoints["microphone"]=serde_json::json!({"endpoint_id":"synthetic-mic"});
        let event=|sequence,time,muted,initial|crate::microphone_gesture::MuteEvent{generation:99,sequence,time,muted:Some(muted),initial,attribution:crate::microphone_gesture::Attribution::External};
        self.mute_observe_at(Some("synthetic-mic"),&event(1,1100,false,true),1100);
        self.mute_observe_at(Some("synthetic-mic"),&event(2,1200,true,false),1200);
        let a=self.speech_authority().unwrap();
        let segment=super::farewell::LiveSegment{authority:a.clone(),start_sample:0,end_sample:1600,sample_rate_hz:16000,audio_end_time_ms:Some(2000)};
        self.farewell.observe(&segment,91000,true,22000);
        if automatic { for source in [super::recording_state::DeviceType::Microphone,super::recording_state::DeviceType::System] {self.speech_observe_at(&a,&source,1,91000,2000,22000,super::speech_coverage::Decision::NoSpeech,22000);} }
        self.end_effect_at(22000).unwrap()
    }
    pub(crate) fn end_dispatch_failed(&mut self,expected:&ExpectedSession,attempt:&str){
        if self.validate(expected).is_ok() && self.end.attempt.as_deref()==Some(attempt){
            if self.phase=="recording" {
                self.end.stop_dispatched=false;
                if self.end.prompt.is_none() && !self.end.stop_requested {self.end.attempt=None;}
            } else if self.phase=="finalizing_save" && self.end.stop_requested && self.pending_ack.is_none(){self.end.stop_dispatched=false;}
        }
    }
    #[cfg(test)]
    pub(crate) fn end_test_effect(&mut self)->Option<EndEffect>{self.end_effect_at(22000)}
    pub fn reference(&self) -> Option<SessionRef> {
        self.session.as_ref().map(|s| s.reference.clone())
    }
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            end_prompt:self.end.prompt.clone(),
            endpoints: self.endpoints.clone(),
            coverage:self.speech.snapshot(monotonic_ms()),
            farewell:self.speech_authority().as_ref().and_then(|a|self.farewell_value(a)),
            observation:self.speech_observation.clone(),
            capabilities: serde_json::json!({"speech_coverage":{"available":self.speech.state(monotonic_ms())!="unknown","reason":if self.speech.state(monotonic_ms())!="unknown" {"verified_source_frames"} else {"source_evidence_unknown"}},"discard_persistence": {"available":self.discard_persistence,"reason":if self.discard_persistence {"ready"} else {"database_not_ready"}}}),
            terminal_intent: self.operation_id.as_ref().map(|operation| serde_json::json!({"kind":if self.is_discard() {"discard"} else {"save"},"operation_id":operation})),
            version: 1,
            runtime_id: self.runtime_id.clone(),
            sequence: self.sequence.to_string(),
            event_time_ms: self.started.elapsed().as_millis().to_string(),
            generation: self.generation.to_string(),
            session: self.reference(),
            phase: self.phase,
            pending_ack: self.pending_ack.clone(),
            last_outcome: self.last_outcome.clone(),
            origin: self.session.as_ref().map(|s| s.origin),
            trigger: self.session.as_ref().map(|s| s.trigger),
            capture_confirmed_at_ms: self
                .session
                .as_ref()
                .and_then(|s| s.capture_confirmed_at_ms.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, Mutex};
    #[test]
    fn notification_callbacks_are_single_use_and_cannot_touch_replacement() {
        let mut owner = Lifecycle::new();
        let first = owner.reserve(StartRoute::Hotkey).unwrap(); owner.confirm(&first);
        let (nonce, tag, _) = owner.issue_start_prompt().unwrap();
        assert_eq!(owner.activate_notification(&nonce).unwrap(), Some(tag));
        assert_eq!(owner.activate_notification(&nonce).unwrap(), None);
        let (old, _, _) = owner.issue_start_prompt().unwrap();
        owner.finish(&first);
        let next = owner.reserve(StartRoute::Detector).unwrap(); owner.confirm(&next);
        assert_eq!(owner.activate_notification(&old).unwrap(), None);
        assert!(owner.matches(&next));
        owner.stopping();
        assert!(owner.issue_start_prompt().is_err());
    }
    #[test]
    fn start_prompt_expires_at_capture_plus_twenty_seconds_and_manual_is_preserved() {
        let mut owner = Lifecycle::new();
        let reference = owner.reserve(StartRoute::OrdinaryUi).unwrap(); owner.confirm(&reference);
        assert_eq!(owner.issue_start_prompt(), Err("not_automatic".into()));
        owner.finish(&reference);
        let reference = owner.reserve(StartRoute::Hotkey).unwrap(); owner.confirm(&reference);
        let (nonce, tag, _) = owner.issue_start_prompt().unwrap();
        owner.started -= std::time::Duration::from_millis(20_000);
        assert_eq!(owner.expire_notification_actions(), vec![tag]);
        assert_eq!(owner.activate_notification(&nonce).unwrap(), None);
        assert_eq!(owner.issue_start_prompt(), Err("prompt_expired".into()));
        assert!(owner.matches(&reference)); assert_eq!(owner.snapshot().phase, "recording");
    }
    #[test]
    fn discard_first_terminal_wins_and_continue_revokes_both_buttons() {
        for save_first in [true, false] {
            let mut owner = Lifecycle::new();
            let reference = owner.reserve(StartRoute::Hotkey).unwrap(); owner.confirm(&reference);
            let (_, discard, _, _) = owner.issue_start_prompt_with_discard(true).unwrap();
            if save_first {
                assert!(owner.stopping());
                assert_eq!(owner.activate_notification(&discard.unwrap()).unwrap(), None);
                assert_eq!(owner.snapshot().phase, "finalizing_save");
            } else {
                assert!(owner.activate_notification(&discard.unwrap()).unwrap().is_some());
                let operation = owner.operation().unwrap();
                assert!(!owner.stopping());
                owner.require_save(None, "never saved".into(), vec![]);
                assert!(owner.snapshot().pending_ack.is_none());
                assert_eq!(owner.operation().unwrap(), operation);
                assert!(owner.reserve(StartRoute::OrdinaryUi).is_err());
            }
        }
        let mut owner = Lifecycle::new(); let reference = owner.reserve(StartRoute::Hotkey).unwrap(); owner.confirm(&reference);
        let (keep, discard, _, _) = owner.issue_start_prompt_with_discard(true).unwrap();
        owner.activate_notification(&keep).unwrap();
        assert_eq!(owner.activate_notification(&discard.unwrap()).unwrap(), None);
        assert_eq!(owner.snapshot().phase, "recording");
        let (_, revoked, _, _) = owner.issue_start_prompt_with_discard(true).unwrap();
        assert!(revoked.is_none());
        owner.finish(&reference);
        let reference = owner.reserve(StartRoute::Hotkey).unwrap(); owner.confirm(&reference);
        let (_, discard, _, deadline) = owner.issue_start_prompt_with_discard(true).unwrap();
        assert_eq!(owner.activate_notification_at(&discard.unwrap(), deadline).unwrap(), None);
    }
    #[test]
    fn discard_completed_ack_cannot_affect_next_session_and_replay_has_no_capture_authority() {
        let mut owner = Lifecycle::new();
        let reference = SessionRef { session_id: "cancelled".into(), generation: "42".into() };
        owner.restore_cleanup(reference.clone(), "operation".into(), vec!["native_artifacts"]).unwrap();
        let snapshot = owner.snapshot();
        assert_eq!(snapshot.capture_confirmed_at_ms, None);
        let payload = serde_json::to_value(snapshot.pending_ack.unwrap()).unwrap();
        assert_eq!(payload["kind"], "cleanup"); assert_eq!(payload["payload"]["discard_intent_ref"], "cancelled");
        assert!(payload["payload"].get("native_saved").is_none());
        assert!(owner.issue_start_prompt_with_discard(true).is_err());
        owner.terminal(&reference, "discarded");
        let next = owner.reserve(StartRoute::OrdinaryUi).unwrap();
        let ack = Ack { version: 1, runtime_id: owner.snapshot().runtime_id, session: reference,
            operation_id: "operation".into(), layer: "indexeddb_recovery".into(), outcome: "complete".into(), meeting_id: None, error_code: None };
        assert!(owner.validate_ack(&ack).is_ok()); assert!(owner.matches(&next));
    }
    fn pending() -> (Lifecycle, Ack) {
        let mut owner = Lifecycle::new();
        let session = owner.reserve(StartRoute::OrdinaryUi).unwrap();
        owner.confirm(&session);
        owner.stopping();
        owner.require_save(Some("synthetic-folder".into()), "synthetic".into(), vec![serde_json::json!({"id": "s1", "text": "synthetic", "timestamp": "00:01"})]);
        let snapshot = owner.snapshot();
        let ack = Ack { version: 1, runtime_id: snapshot.runtime_id, session,
            operation_id: snapshot.pending_ack.unwrap().payload.operation_id,
            layer: "meeting_db".into(), outcome: "complete".into(), meeting_id: Some("meeting-one".into()), error_code: None };
        (owner, ack)
    }
    #[test]
    fn native_completion_retains_full_pending_payload_until_correlated_ack() {
        let (mut owner, ack) = pending();
        assert!(owner.reserve(StartRoute::OrdinaryUi).is_err());
        let snapshot = owner.snapshot();
        assert_eq!(snapshot.phase, "finalizing_save");
        let pending = snapshot.pending_ack.unwrap();
        assert_eq!(pending.payload.transcripts[0]["text"], "synthetic");
        assert_eq!(pending.payload.folder_path.as_deref(), Some("synthetic-folder"));
        owner.acknowledge(&ack).unwrap();
        assert_eq!(owner.snapshot().phase, "idle");
        owner.acknowledge(&ack).unwrap();
        assert_eq!(owner.snapshot().last_outcome.unwrap().outcome, "saved");
    }
    #[test]
    fn stale_ack_and_failure_never_release_or_replace_pending_operation() {
        let (mut owner, mut ack) = pending();
        let operation = ack.operation_id.clone();
        ack.operation_id = "stale".into();
        assert_eq!(owner.acknowledge(&ack), Err("stale_operation".into()));
        ack.operation_id = operation.clone();
        ack.runtime_id = "stale".into();
        assert_eq!(owner.acknowledge(&ack), Err("stale_session".into()));
        ack.runtime_id = owner.snapshot().runtime_id;
        ack.outcome = "retryable_failure".into();
        ack.meeting_id = None;
        owner.acknowledge(&ack).unwrap();
        assert_eq!(owner.snapshot().phase, "retryable_save_failure");
        assert_eq!(owner.snapshot().pending_ack.unwrap().payload.operation_id, operation);
        assert!(owner.reserve(StartRoute::Tray).is_err());
    }
    #[test]
    fn empty_and_failed_terminal_release_without_saved_or_fake_ack() {
        for result in ["empty", "failed_terminal"] {
            let mut owner = Lifecycle::new();
            let reference = owner.reserve(StartRoute::Tray).unwrap();
            owner.stopping();
            owner.terminal(&reference, result);
            let snapshot = owner.snapshot();
            assert_eq!(snapshot.phase, "idle");
            assert!(snapshot.pending_ack.is_none());
            assert_eq!(snapshot.last_outcome.unwrap().outcome, result);
            assert!(owner.reserve(StartRoute::OrdinaryUi).is_ok());
        }
    }
    #[test]
    fn concurrent_reservation_has_one_winner_and_immutable_origin() {
        let owner = Arc::new(Mutex::new(Lifecycle::new()));
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let owner = owner.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    owner
                        .lock()
                        .unwrap()
                        .reserve(StartRoute::OrdinaryUi)
                        .is_ok()
                })
            })
            .collect();
        assert_eq!(
            handles
                .into_iter()
                .map(|h| usize::from(h.join().unwrap()))
                .sum::<usize>(),
            1
        );
        let mut owner = owner.lock().unwrap();
        assert!(owner.reserve(StartRoute::Detector).is_err());
        assert_eq!(owner.snapshot().origin, Some("manual"));
    }
    #[test]
    fn startup_rollback_releases_only_matching_reservation() {
        let mut owner = Lifecycle::new();
        let first = owner.reserve(StartRoute::OrdinaryUi).unwrap();
        owner.finish(&first);
        assert_eq!(owner.snapshot().phase, "idle");
        let next = owner.reserve(StartRoute::Hotkey).unwrap();
        owner.finish(&first);
        assert!(owner.matches(&next));
        assert_ne!(first.generation, next.generation);
    }
    #[test]
    fn stale_runtime_session_and_generation_cannot_stop_new_session() {
        let mut owner = Lifecycle::new();
        let first = owner.reserve(StartRoute::Tray).unwrap();
        let runtime = owner.snapshot().runtime_id;
        owner.finish(&first);
        let current = owner.reserve(StartRoute::OrdinaryUi).unwrap();
        for expected in [
            ExpectedSession {
                runtime_id: runtime.clone(),
                session: first,
            },
            ExpectedSession {
                runtime_id: "previous-runtime".into(),
                session: current.clone(),
            },
            ExpectedSession {
                runtime_id: runtime.clone(),
                session: SessionRef {
                    generation: "0".into(),
                    ..current.clone()
                },
            },
        ] {
            assert_eq!(owner.validate(&expected), Err("stale_session".into()));
        }
        assert!(owner.matches(&current));
        assert!(owner
            .validate(&ExpectedSession {
                runtime_id: runtime,
                session: current
            })
            .is_ok());
    }
    #[test]
    fn manager_taken_snapshot_and_retry_keep_identity_origin_and_order() {
        let mut owner = Lifecycle::new();
        let reference = owner.reserve(StartRoute::Detector).unwrap();
        owner.confirm(&reference);
        let recorded_sequence: u64 = owner.snapshot().sequence.parse().unwrap();
        owner.stopping(); // The manager can now be taken without changing lifecycle identity.
        let snapshot = owner.snapshot();
        assert_eq!(snapshot.phase, "finalizing_save");
        assert_eq!(snapshot.session, Some(reference.clone()));
        assert_eq!(snapshot.origin, Some("automatic"));
        assert!(snapshot.capture_confirmed_at_ms.is_some());
        assert!(snapshot.sequence.parse::<u64>().unwrap() > recorded_sequence);
        owner.retry();
        assert_eq!(owner.snapshot().phase, "retryable_save_failure");
        assert_eq!(owner.snapshot().session, Some(reference.clone()));
        assert!(owner.reserve(StartRoute::OrdinaryUi).is_err());
        owner.stopping();
        owner.finish(&reference);
        assert_eq!(owner.snapshot().phase, "idle");
    }
    #[test]
    fn wire_counters_are_strings_and_origin_is_trusted_route_derived() {
        for route in [
            StartRoute::OrdinaryUi,
            StartRoute::Tray,
            StartRoute::Hotkey,
            StartRoute::Gesture,
            StartRoute::Detector,
            StartRoute::Offer,
        ] {
            let mut owner = Lifecycle::new();
            owner.reserve(route).unwrap();
            let value = serde_json::to_value(owner.snapshot()).unwrap();
            for key in ["sequence", "event_time_ms", "generation"] {
                assert!(value[key].is_string());
            }
            assert!(value["session"]["generation"].is_string());
            assert_eq!(value["origin"], route.origin());
        }
    }
}

#[cfg(test)]
mod farewell_tests {
    use super::*;
    #[test]
    fn autorec23_session_generation_finalizing_and_reset_guards() {
        let mut owner=Lifecycle::new();let reference=owner.reserve(StartRoute::OrdinaryUi).unwrap();owner.confirm(&reference);
        let authority=owner.speech_authority().unwrap();
        let mut segment=super::super::farewell::LiveSegment {authority:authority.clone(),start_sample:0,end_sample:1600,sample_rate_hz:16000,audio_end_time_ms:None};
        let first=owner.farewell_observe(&segment,1,"До встречи").unwrap();
        assert_eq!(first.observation.as_ref().unwrap()["payload"]["mapping"],"unknown");
        assert_eq!(owner.farewell_value(&authority),None);
        assert!(owner.farewell_observe(&segment,1,"До встречи").is_none());
        segment.authority.session.generation="9999".into();assert!(owner.farewell_observe(&segment,2,"До встречи").is_none());
        segment.authority=authority.clone();owner.reset_speech_floor(&authority).unwrap();
        segment.audio_end_time_ms=Some(0);owner.farewell_observe(&segment,3,"До встречи").unwrap();assert_eq!(owner.farewell_value(&authority),None);
        owner.finish(&reference);assert!(owner.farewell_observe(&segment,4,"До встречи").is_none());
        let next=owner.reserve(StartRoute::OrdinaryUi).unwrap();owner.confirm(&next);
        assert!(owner.farewell_observe(&segment,5,"До встречи").is_none());
    }
}

#[cfg(test)]
mod end_policy_tests {
    use super::*;
    use super::super::{speech_coverage::{Decision,Authority},recording_state::DeviceType,farewell::LiveSegment};
    fn owner(route:StartRoute)->Lifecycle {
        let mut l=Lifecycle::new();let s=l.reserve(route).unwrap();l.confirm(&s);
        l.reset_end(1000);l
    }
    fn evidence(l:&mut Lifecycle,f:bool,s:bool,m:bool){
        let a=l.speech_authority().unwrap();
        if f {let segment=LiveSegment{authority:a,start_sample:0,end_sample:1600,sample_rate_hz:16000,audio_end_time_ms:Some(2000)};assert!(l.farewell.observe(&segment,1,true,22000));}
        if s {for source in [DeviceType::Microphone,DeviceType::System] {assert!(l.speech.observe(&source,1,1,2000,22000,Decision::NoSpeech,22000));}}
        if m {l.end.baseline=Some(true);l.end.mute=Some(2000);}
    }
    #[test]
    fn autorec24_start_cancel_survives_speech_and_mute_baseline_reset(){
        let mut l=Lifecycle::new();let session=l.reserve(StartRoute::Hotkey).unwrap();l.confirm(&session);
        let (_,cancel,_,_)=l.issue_start_prompt_with_discard(true).unwrap();
        let a=l.speech_authority().unwrap();
        let now=monotonic_ms();
        l.speech_observe_at(&a,&DeviceType::System,1,1,now,now+1,Decision::Speech,now+1);
        l.mute_reset();
        assert!(l.activate_notification(&cancel.unwrap()).unwrap().is_some());assert!(l.is_discard());
    }
    #[test]
    fn autorec24_all_eight_combinations_and_manual_protection(){
        for route in [StartRoute::OrdinaryUi,StartRoute::Hotkey,StartRoute::Gesture,StartRoute::Offer] {
            for mask in 0u8..8 {
                let mut l=owner(route);evidence(&mut l,mask&1!=0,mask&2!=0,mask&4!=0);
                let count=mask.count_ones();let effect=l.end_effect_at(22000);
                match effect {
                    None=>assert!(count<2),
                    Some(EndEffect::Prompt{..})=>assert!(count==2 || route==StartRoute::OrdinaryUi),
                    Some(EndEffect::Stop{..})=>assert!(count==3 && route!=StartRoute::OrdinaryUi),
                }
                assert!(l.end_effect_at(22000).is_none());assert_eq!(l.phase,"recording");
            }
        }
    }
    #[test]
    fn autorec24_continue_floor_rejects_queued_f_m_and_collects_new_s(){
        let mut l=owner(StartRoute::Hotkey);evidence(&mut l,true,true,false);
        assert!(matches!(l.end_effect_at(22000),Some(EndEffect::Prompt{..})));
        l.reset_end(22000);
        let a=l.speech_authority().unwrap();
        let old=LiveSegment{authority:a.clone(),start_sample:0,end_sample:1600,sample_rate_hz:16000,audio_end_time_ms:Some(2000)};
        l.farewell.observe(&old,2,true,22000);
        assert_eq!(l.farewell.value(22000),None);assert!(l.end_effect_at(22000).is_none());
        assert!(!l.speech.observe(&DeviceType::Microphone,1,2,2000,22000,Decision::NoSpeech,22000));
        assert!(l.end_effect_at(22000).is_none());
    }
    #[test]
    fn autorec24_speech_onset_resets_once_and_delayed_farewell_survives_segment(){
        let mut l=owner(StartRoute::Hotkey);let a=l.speech_authority().unwrap();
        l.speech_observe_at(&a,&DeviceType::System,1,1,2000,2030,Decision::Speech,2030);
        l.speech_observe_at(&a,&DeviceType::System,1,2,2030,2060,Decision::Speech,2060);
        let phrase=LiveSegment{authority:a,start_sample:0,end_sample:160,sample_rate_hz:16000,audio_end_time_ms:Some(2050)};
        l.farewell.observe(&phrase,1,true,2200);
        assert_eq!(l.farewell.value(2200),Some(true));assert_eq!(l.end.floor,2000);
    }
    #[test]
    fn autorec24_expiration_and_stale_attempt_cannot_stop_replacement(){
        let mut l=owner(StartRoute::Hotkey);evidence(&mut l,true,true,true);
        let Some(EndEffect::Stop{expected,attempt_id})=l.end_effect_at(22000) else {panic!("three signs must stop immediately")};
        l.reset_end(22001);assert!(l.claim_end_stop(&expected,&attempt_id).is_err());
        l.finish(&expected.session);let next=l.reserve(StartRoute::Hotkey).unwrap();l.confirm(&next);
        assert!(l.claim_end_stop(&expected,&attempt_id).is_err());assert!(l.matches(&next));
        let mut l=owner(StartRoute::Hotkey);evidence(&mut l,true,false,true);
        assert!(matches!(l.end_effect_at(62000),Some(EndEffect::Prompt{..})));
        assert!(l.end_effect_at(62001).is_none());assert!(l.end.attempt.is_none());
    }
    #[test]
    fn autorec24_failed_dispatch_can_retry_same_live_attempt(){
        let mut l=owner(StartRoute::Hotkey);evidence(&mut l,true,true,true);
        let Some(EndEffect::Stop{expected,attempt_id})=l.end_effect_at(22000) else {panic!("stop")};
        assert!(l.end_effect_at(22000).is_none());
        l.end_dispatch_failed(&expected,&attempt_id);
        let Some(EndEffect::Stop{expected,attempt_id})=l.end_effect_at(22000) else {panic!("retry stop")};
        l.claim_end_stop_at(&expected,&attempt_id,22000).unwrap();
        l.end_dispatch_failed(&expected,&attempt_id);assert_eq!(l.phase,"finalizing_save");
        let mut l=owner(StartRoute::OrdinaryUi);evidence(&mut l,true,false,true);
        let Some(EndEffect::Prompt{stop_nonce,..})=l.end_effect_at(22000) else {panic!("manual prompt")};
        l.activate_notification_at(&stop_nonce,22000).unwrap();
        let Some(EndEffect::Stop{expected,attempt_id})=l.end_effect_at(22000) else {panic!("manual explicit stop")};
        let mut stale=expected.clone();stale.session.generation="old".into();
        assert!(l.claim_end_stop_at(&stale,&attempt_id,22000).is_err());
        l.end_dispatch_failed(&expected,&attempt_id);
        assert!(matches!(l.end_effect_at(22000),Some(EndEffect::Stop{..})));
    }
    #[test]
    fn autorec24_explicit_stop_is_terminal_at_activation_and_survives_later_evidence(){
        let mut l=owner(StartRoute::OrdinaryUi);evidence(&mut l,true,false,true);
        let Some(EndEffect::Prompt{stop_nonce,..})=l.end_effect_at(22000) else {panic!("prompt")};
        l.activate_notification_at(&stop_nonce,22000).unwrap();assert_eq!(l.phase,"finalizing_save");
        let a=l.speech_authority().unwrap();assert!(l.speech_reset_at(&a,"speech",22001).is_none());
        let Some(EndEffect::Stop{expected,attempt_id})=l.end_effect_at(999999) else {panic!("accepted stop")};
        l.claim_end_stop_at(&expected,&attempt_id,999999).unwrap();
    }
    #[test]
    fn autorec24_rejected_auto_job_at_two_signs_gets_prompt_without_discarding_signs(){
        let mut l=owner(StartRoute::Hotkey);evidence(&mut l,true,true,true);
        let Some(EndEffect::Stop{expected,attempt_id})=l.end_effect_at(22000) else {panic!("stop")};
        assert!(l.claim_end_stop_at(&expected,&attempt_id,22251).is_err());
        l.end_dispatch_failed(&expected,&attempt_id);
        assert!(matches!(l.end_effect_at(22251),Some(EndEffect::Prompt{..})));
    }
    #[test]
    fn autorec24_full_reset_clears_speaking_but_onset_preserves_overlapping_peer(){
        let mut l=owner(StartRoute::Hotkey);let a=l.speech_authority().unwrap();
        l.speech_observe_at(&a,&DeviceType::Microphone,1,1,2000,2030,Decision::Speech,2030);
        l.speech_observe_at(&a,&DeviceType::System,2,1,2030,2060,Decision::Speech,2060);
        l.speech_observe_at(&a,&DeviceType::Microphone,1,2,2060,2090,Decision::Speech,2090);
        assert_eq!(l.end.floor,2030);
        l.speech_reset_at(&a,"continue",2100);assert_eq!(l.end.speaking,[false;2]);
        l.speech_observe_at(&a,&DeviceType::Microphone,1,3,2200,2230,Decision::Speech,2230);
        assert_eq!(l.end.floor,2200);
    }
    #[test]
    fn autorec24_unknown_never_counts_and_foreign_session_reset_is_noop(){
        let mut l=owner(StartRoute::OrdinaryUi);evidence(&mut l,true,false,false);
        assert!(l.end_effect_at(22000).is_none());
        let a=Authority{runtime:"foreign".into(),session:l.reference().unwrap()};
        assert!(l.speech_reset_at(&a,"capture_gap",22000).is_none());
        assert_eq!(l.farewell.value(22000),Some(true));
    }
}

#[cfg(test)]
mod end_mute_tests {
    use super::*;
    use crate::microphone_gesture::{MuteEvent,Attribution};
    fn event(sequence:u64,time:u64,muted:Option<bool>)->MuteEvent {MuteEvent{generation:7,sequence,time,muted,initial:false,attribution:Attribution::External}}
    fn owner()->Lifecycle {
        let mut l=Lifecycle::new();let s=l.reserve(StartRoute::Hotkey).unwrap();l.confirm(&s);l.end.floor=1000;l.reset_end(1000);
        l.session.as_mut().unwrap().capture_confirmed_at_ms = Some("1000".into());
        l.endpoints["microphone"]=serde_json::json!({"endpoint_id":"capture-mic"});l
    }
    fn feed(l:&mut Lifecycle,e:MuteEvent,now:u64){l.mute_observe_at(Some("capture-mic"),&e,now);}
    fn baseline(l:&mut Lifecycle){let mut e=event(1,1100,Some(false));e.initial=true;feed(l,e,1100);}
    fn pair_f(l:&mut Lifecycle,now:u64){let a=l.speech_authority().unwrap();let segment=super::super::farewell::LiveSegment{authority:a,start_sample:0,end_sample:1,sample_rate_hz:16000,audio_end_time_ms:Some(now-1)};l.farewell.observe(&segment,now,true,now);}
    #[test]
    fn autorec24_m_starting_baseline_counts_first_edge_after_confirmation() {
        let mut lifecycle = Lifecycle::new();
        let session = lifecycle.reserve(StartRoute::Hotkey).unwrap();
        lifecycle.end.floor = 1_000;
        lifecycle.endpoints["microphone"] = serde_json::json!({"endpoint_id":"capture-mic"});

        baseline(&mut lifecycle);
        lifecycle.confirm(&session);
        lifecycle.session.as_mut().unwrap().capture_confirmed_at_ms = Some("1200".into());
        feed(&mut lifecycle, event(2, 1_300, Some(true)), 1_310);

        pair_f(&mut lifecycle, 1_400);
        assert!(lifecycle.end_effect_at(3_300).is_none());
        assert!(matches!(lifecycle.end_effect_at(3_301), Some(EndEffect::Prompt { .. })));
    }

    #[test]
    fn autorec24_m_edges_before_confirmation_only_update_baseline() {
        for (event_time, delivered_after_confirmation) in [(1_150, false), (1_150, true), (1_200, true)] {
            let mut lifecycle = Lifecycle::new();
            let session = lifecycle.reserve(StartRoute::Hotkey).unwrap();
            lifecycle.end.floor = 1_000;
            lifecycle.endpoints["microphone"] = serde_json::json!({"endpoint_id":"capture-mic"});
            baseline(&mut lifecycle);
            let premature = event(2, event_time, Some(true));
            if !delivered_after_confirmation {
                feed(&mut lifecycle, premature.clone(), 1_160);
            }
            lifecycle.confirm(&session);
            lifecycle.session.as_mut().unwrap().capture_confirmed_at_ms = Some("1200".into());
            if delivered_after_confirmation {
                feed(&mut lifecycle, premature, 1_220);
            }

            pair_f(&mut lifecycle, 1_300);
            assert_eq!(lifecycle.end.baseline, Some(true));
            assert!(lifecycle.end_effect_at(1_300).is_none());
        }
    }

    #[test]
    fn autorec24_m_short_pulse_never_prompts_during_confirmed_silence() {
        use super::super::{recording_state::DeviceType, speech_coverage::Decision};

        let mut lifecycle = owner();
        baseline(&mut lifecycle);
        let authority = lifecycle.speech_authority().unwrap();
        for source in [DeviceType::Microphone, DeviceType::System] {
            lifecycle.speech_observe_at(
                &authority, &source, 1, 1, 2_000, 22_000, Decision::NoSpeech, 22_000,
            );
        }
        assert_eq!(lifecycle.speech_silence_at(22_000), Some(true));
        feed(&mut lifecycle, event(2, 22_010, Some(true)), 22_010);
        assert!(lifecycle.end_effect_at(22_100).is_none());
        feed(&mut lifecycle, event(3, 22_410, Some(false)), 22_410);
        assert!(lifecycle.end_effect_at(23_511).is_none());
        assert!(lifecycle.snapshot().end_prompt.is_none());
    }

    #[test]
    fn autorec24_m_boundary_unmute_can_arrive_at_freshness_limit() {
        let mut lifecycle = owner();
        baseline(&mut lifecycle);
        feed(&mut lifecycle, event(2, 1_200, Some(true)), 1_200);
        pair_f(&mut lifecycle, 2_500);
        assert!(lifecycle.end_effect_at(2_701).is_none());
        assert!(lifecycle.end_effect_at(3_200).is_none());
        feed(&mut lifecycle, event(3, 2_700, Some(false)), 3_200);
        pair_f(&mut lifecycle, 3_201);
        assert!(lifecycle.end_effect_at(3_201).is_none());
    }

    #[test] fn autorec24_m_initial_edges_duplicates_and_unmute(){
        let mut l=owner();let mut initial=event(1,1100,Some(true));initial.initial=true;feed(&mut l,initial,1100);pair_f(&mut l,1200);
        assert!(l.end_effect_at(1200).is_none());
        feed(&mut l,event(2,1200,Some(false)),1200);feed(&mut l,event(3,1300,Some(true)),1300);pair_f(&mut l,1400);
        assert!(matches!(l.end_effect_at(3400),Some(EndEffect::Prompt{..})));
        feed(&mut l,event(4,3450,Some(true)),3450);assert!(l.end_effect_at(3450).is_none());
        feed(&mut l,event(5,3500,Some(false)),3500);assert!(l.end_effect_at(3500).is_none());assert!(l.snapshot().end_prompt.is_none());
    }
    #[test] fn autorec24_m_untrusted_stale_future_and_endpoint_reset(){
        for case in ["own","unknown","unavailable","stale","future","foreign","generation"] {
            let mut l=owner();baseline(&mut l);feed(&mut l,event(2,1200,Some(true)),1200);pair_f(&mut l,1300);
            assert!(matches!(l.end_effect_at(3250),Some(EndEffect::Prompt{..})));
            let mut e=event(3,3300,Some(true));let mut now=3300;let mut endpoint=Some("capture-mic");
            match case {"own"=>e.attribution=Attribution::Own,"unknown"=>e.attribution=Attribution::Unknown,"unavailable"=>e.muted=None,"stale"=>now=3801,"future"=>e.time=3301,"foreign"=>endpoint=Some("foreign-mic"),"generation"=>{e.generation=8;e.initial=true;},_=>unreachable!()}
            l.mute_observe_at(endpoint,&e,now);assert!(l.snapshot().end_prompt.is_none(),"{case}");pair_f(&mut l,now+1);assert!(l.end_effect_at(now+1).is_none(),"{case}");
        }
    }
    #[test]
    fn microphone_uncertainty_before_mute_preserves_farewell_without_counting_as_silence() {
        use super::super::{recording_state::DeviceType, speech_coverage::Decision};

        let mut lifecycle = owner();
        baseline(&mut lifecycle);
        pair_f(&mut lifecycle, 1_200);
        let authority = lifecycle.speech_authority().unwrap();
        lifecycle.speech_observe_at(
            &authority, &DeviceType::Microphone, 1, 1, 1_300, 1_330, Decision::Unknown, 1_335,
        );
        assert_eq!(lifecycle.speech_silence_at(1_335), None);
        assert_eq!(lifecycle.farewell.value(1_335), Some(true));
        assert!(lifecycle.end_effect_at(1_335).is_none());
        feed(&mut lifecycle, event(2, 1_320, Some(true)), 1_340);
        assert!(lifecycle.end_effect_at(1_340).is_none());

        lifecycle.speech_observe_at(
            &authority, &DeviceType::Microphone, 1, 2, 1_330, 1_360, Decision::Speech, 1_365,
        );
        assert_eq!(lifecycle.farewell.value(1_365), None);
        assert!(lifecycle.end_effect_at(1_365).is_none());
    }

    #[test] fn autorec24_m_reordered_and_old_generation_cannot_rewrite_current_mute(){
        let mut l=owner();baseline(&mut l);feed(&mut l,event(3,1300,Some(true)),1300);pair_f(&mut l,1400);
        for mut e in [event(2,1200,Some(false)),event(3,1300,Some(false)),event(4,1400,Some(false))] {
            if e.sequence==4 {e.generation=6;}feed(&mut l,e,1400);
        }
        assert!(matches!(l.end_effect_at(3400),Some(EndEffect::Prompt{..})));
    }
}
