//! Source audio evidence only. This module never owns capture or terminal actions.
use super::{recording_session::SessionRef, recording_state::DeviceType, vad::ContinuousVadProcessor};
use serde::Serialize;
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicU64, Ordering}};

pub(crate) const FRESH_MS: u64 = 250;
pub(crate) fn index(source: &DeviceType) -> usize { if *source == DeviceType::Microphone { 0 } else { 1 } }
pub(crate) fn name(source: &DeviceType) -> &'static str { if index(source)==0 { "microphone" } else { "system" } }
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all="snake_case")]
pub(crate) enum Decision { Speech, NoSpeech, Unknown }
pub(crate) fn classify(probability: Option<f32>) -> Decision {
    match probability { Some(p) if p.is_finite() && (0.0..=1.0).contains(&p) => {
        if p < 0.35 { Decision::NoSpeech } else if p > 0.50 { Decision::Speech } else { Decision::Unknown }
    }, _=>Decision::Unknown }
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Interval {
    pub source: &'static str,
    pub endpoint_generation: String,
    pub from_ms: String,
    pub to_ms: String,
    pub availability: &'static str,
    pub speech: Decision,
}
#[derive(Default)]
pub(crate) struct Accumulator {
    floor: u64, runs: [Option<(u64,u64)>;2], last_sequence: [u64;2],
    generations: [u64;2], latest: [Option<Interval>;2], last_speech:Option<u64>,
}
impl Accumulator {
    pub(crate) fn reset(&mut self, floor: u64) { self.floor=floor;self.runs=[None;2];self.latest=[None,None];self.last_speech=None; }
    pub(crate) fn observe(&mut self, source: &DeviceType, generation: u64, sequence: u64, from: u64, to: u64, decision: Decision, now: u64) -> bool {
        let i=index(source);
        // Reject duplicates/reordering without allowing old evidence to affect a new run.
        if generation < self.generations[i] || (generation==self.generations[i] && sequence<=self.last_sequence[i]) {return false;}
        if generation!=self.generations[i] {if self.generations[i]!=0 {self.reset(self.floor.max(from));} self.generations[i]=generation;self.last_sequence[i]=0;}
        self.last_sequence[i]=sequence;
        if from>=to || to>now || now-to>FRESH_MS {
            self.reset(now);return false;
        }
        // After a reset, normally buffered frames can precede the new floor.
        // Discard the old portion without advancing the floor to callback time.
        if to <= self.floor { return false; }
        let from = from.max(self.floor);
        self.latest[i]=Some(Interval{source:name(source),endpoint_generation:generation.to_string(),from_ms:from.to_string(),to_ms:to.to_string(),availability:if decision==Decision::Unknown {"unknown"} else {"available"},speech:decision});
        if decision==Decision::Speech {self.last_speech=Some(to);}
        if decision==Decision::Unknown {self.last_speech=None;}
        if decision!=Decision::NoSpeech {
            self.runs=[None;2];self.floor=to;
        } else {
            let start=match self.runs[i] {Some((start,end)) if end==from=>start,_=>from};
            // A gap on either source invalidates the joint run, including the peer.
            if self.runs[i].is_some_and(|(_,end)|end!=from) {self.runs=[None;2];self.floor=from;}
            self.runs[i]=Some((start,to));
        }
        true
    }
    pub(crate) fn state(&self, now: u64) -> &'static str {
        if self.last_speech.is_some_and(|t|now.saturating_sub(t)<=FRESH_MS) {return "false";}
        let [Some((a,b)),Some((c,d))]=self.runs else {return "unknown";};
        if now.saturating_sub(b)>FRESH_MS || now.saturating_sub(d)>FRESH_MS {return "unknown";}
        if b.min(d).saturating_sub(a.max(c))>=20_000 {"true"} else {"false"}
    }
    pub(crate) fn value(&self, now:u64)->Option<bool> {match self.state(now) {"true"=>Some(true),"false"=>Some(false),_=>None}}
    pub(crate) fn snapshot(&self, now:u64)->serde_json::Value {
        serde_json::json!({"sources":self.latest,"silence":self.value(now),"evidence_floor_ms":self.floor.to_string()})
    }
    pub(crate) fn stale(&mut self, now:u64)->bool {
        if self.runs.iter().flatten().any(|(_,end)|now.saturating_sub(*end)>FRESH_MS) {self.reset(now);true} else {false}
    }
}
#[derive(Clone, Debug)]
pub(crate) struct Authority { pub runtime: String, pub session: SessionRef }
#[derive(Clone)]
struct Binding { generation:u64, endpoint_id:Option<String> }
static BINDINGS: OnceLock<Mutex<[Option<Binding>;2]>>=OnceLock::new();
static GENERATION_SEQUENCE: AtomicU64=AtomicU64::new(0);
static GENERATION: AtomicU64=AtomicU64::new(0);
fn bindings()->&'static Mutex<[Option<Binding>;2]> {BINDINGS.get_or_init(||Mutex::new([None,None]))}
/// Each committed stream owns an independent lease; old callbacks cannot revoke replacements.
pub(crate) struct SourceLease { source:DeviceType, token:Arc<AtomicU64> }
impl SourceLease {
    pub(crate) fn new(source:DeviceType)->Self{Self{source,token:Arc::new(AtomicU64::new(0))}}
    pub(crate) fn token(&self)->Arc<AtomicU64>{self.token.clone()}
    pub(crate) fn clear(&self){invalidate(&self.source,&self.token);}
    pub(crate) fn activate(&mut self,endpoint_id:Option<String>) {self.activate_with(endpoint_id,||{});}
    fn activate_with(&mut self,endpoint_id:Option<String>,after_claim:impl FnOnce()) {
        let generation=GENERATION.fetch_add(1,Ordering::SeqCst)+1;
        let mut b=bindings().lock().unwrap();
        if self.token.compare_exchange(0,generation,Ordering::SeqCst,Ordering::SeqCst).is_err(){return;}
        after_claim();
        b[index(&self.source)]=Some(Binding{generation,endpoint_id:endpoint_id.clone()});
        self.token.store(generation,Ordering::SeqCst);
        super::recording_commands::speech_binding(&self.source,generation,endpoint_id);
    }
}
impl Drop for SourceLease {fn drop(&mut self){invalidate(&self.source,&self.token);}}
pub(crate) fn invalidate(source:&DeviceType,token:&AtomicU64) {
    let mut b=bindings().lock().unwrap();
    let generation=token.swap(u64::MAX,Ordering::SeqCst);
    if generation==0 || generation==u64::MAX{return;}
    let i=index(source);
    if b[i].as_ref().is_some_and(|b|b.generation==generation) {
        b[i]=None;super::recording_commands::speech_binding(source,generation,None);
    }
}
fn resolved(source:&DeviceType,generation:u64)->bool {
    bindings().lock().unwrap()[index(source)].as_ref().is_some_and(|b|b.generation==generation && b.endpoint_id.is_some())
}
pub(crate) struct PendingSource(Arc<std::sync::atomic::AtomicUsize>);
impl PendingSource {
    pub(crate) fn acquire(count:&Arc<std::sync::atomic::AtomicUsize>)->Option<Self> {
        count.fetch_update(Ordering::SeqCst,Ordering::SeqCst,|n|if n<64 {Some(n+1)}else{None}).ok()?;
        Some(Self(count.clone()))
    }
}
impl Drop for PendingSource {fn drop(&mut self){self.0.fetch_sub(1,Ordering::SeqCst);}}
pub(crate) struct SourceFrame {
    pub permit:Option<PendingSource>,
    pub source:DeviceType,pub generation:u64,pub authority:Option<Authority>,
    pub from_us:Option<u64>,pub sample_rate:u32,pub samples:Vec<f32>,
}
impl SourceFrame {
    fn end_us(&self) -> Option<u64> {
        let duration = self.samples.len() as u64 * 1_000_000 / u64::from(self.sample_rate.max(1));
        self.from_us?.checked_add(duration)
    }

    fn end_ms(&self) -> Option<u64> { self.end_us().map(|end| end.div_ceil(1_000)) }
}
/// CPAL timestamps identify the first sample; callback time is only the bridge
/// between QPC and runtime monotonic time, never an inferred sample endpoint.
pub(crate) struct SampleClock<T=cpal::StreamInstant> { anchor:Option<(T,u64,Option<u64>)>, next_sample:u64, rate:u32 }
impl<T> Default for SampleClock<T> { fn default()->Self {Self{anchor:None,next_sample:0,rate:0}} }
impl SampleClock {
    pub(crate) fn map(&mut self, info:&cpal::InputCallbackInfo, count:usize, rate:u32, now_us:u64, system_loopback:bool)->Option<u64> {
        let stamp=info.timestamp();
        self.map_input(info.capture_reliable(), info.capture_frame_position(), stamp.capture, stamp.callback, count, rate, now_us, system_loopback,
            |later,earlier|later.duration_since(earlier).map(|d|d.as_micros() as u64))
    }
}
impl<T:Copy> SampleClock<T> {
    // Timestamp-input boundary also used by synthetic tests; delivery is only a bridge.
    fn map_input(&mut self,reliable:bool,position:Option<u64>,capture:T,callback:T,count:usize,rate:u32,now_us:u64,system_loopback:bool,
        elapsed_us:impl Fn(&T,&T)->Option<u64>)->Option<u64> {
        if !reliable || count==0 || rate==0 {self.anchor=None;return None;}
        let capture_us = match elapsed_us(&callback, &capture) {
            Some(age) if age <= FRESH_MS * 1_000 => now_us.checked_sub(age),
            None if system_loopback && position.is_some() => elapsed_us(&capture, &callback)
                .filter(|lead| *lead <= MAX_LOOPBACK_LEAD_MS * 1_000)
                .and_then(|lead| now_us.checked_add(lead)),
            _ => None,
        };
        let Some(capture_us) = capture_us else { self.anchor = None; return None; };
        if self.anchor.is_none() || self.rate!=rate {self.anchor=Some((capture,capture_us,position));self.next_sample=0;self.rate=rate;}
        let (anchor,origin,first_position)=self.anchor?;
        let Some(elapsed)=elapsed_us(&capture,&anchor) else {self.anchor=None;return None;};
        let expected=self.next_sample*1_000_000/u64::from(rate);
        // Use the device frame counter for continuity when WASAPI supplies it.
        // QPC still anchors the stream and checks that the runtime bridge is fresh.
        let continuous=match (first_position,position) {
            (Some(first),Some(current))=>current.checked_sub(first)==Some(self.next_sample),
            (None,None)=>elapsed.abs_diff(expected)<=1,
            _=>false,
        };
        if !continuous || (origin+elapsed).abs_diff(capture_us)>5000 {
            self.anchor=None;return None;
        }
        let from=origin+expected;self.next_sample+=count as u64;Some(from)
    }
}
trait FrameVad: Send { fn decide(&mut self,samples:&[f32])->Decision; fn reset(&mut self) {} }
impl FrameVad for ContinuousVadProcessor {
    fn reset(&mut self){self.reset_observation();}
    fn decide(&mut self,samples:&[f32])->Decision {
        match self.process_audio(samples) {Ok(_)=>classify(self.last_frame_probability()),Err(_)=>Decision::Unknown}
    }
}
struct Observer { generation:u64,rate:u32,origin:u64,consumed:u64,expected:u64,buffer:Vec<f32>,vad:Box<dyn FrameVad>,sequence:u64 }
impl Observer {
    fn feed(&mut self,samples:Vec<f32>)->Vec<(u64,u64,Decision)> {
        self.buffer.extend(samples);
        let count=self.rate as usize*30/1000;
        let mut frames=Vec::new();
        if count==0{return frames;}
        while self.buffer.len()>=count {
            let samples:Vec<f32>=self.buffer.drain(..count).collect();
            let from=(self.origin+self.consumed*1_000_000/u64::from(self.rate))/1000;
            self.consumed+=count as u64;
            let to=(self.origin+self.consumed*1_000_000/u64::from(self.rate))/1000;
            frames.push((from,to,self.vad.decide(&samples)));
        }
        frames
    }
}
trait ObserverContext {
    fn now(&self)->u64;
    fn valid(&self,a:&Authority)->bool;
    fn resolved(&self,source:&DeviceType,generation:u64)->bool;
    fn vad(&mut self,rate:u32)->Option<Box<dyn FrameVad>>;
    fn reset(&mut self,a:Option<&Authority>,reason:&str);
    fn observe(&mut self,a:&Authority,source:&DeviceType,generation:u64,sequence:u64,from:u64,to:u64,decision:Decision);
}
struct NativeObserverContext;
impl ObserverContext for NativeObserverContext {
    fn now(&self)->u64 {super::recording_session::monotonic_ms()}
    fn valid(&self,a:&Authority)->bool {super::recording_commands::speech_authority_valid(a)}
    fn resolved(&self,s:&DeviceType,g:u64)->bool {resolved(s,g)}
    fn vad(&mut self,r:u32)->Option<Box<dyn FrameVad>> {ContinuousVadProcessor::new(r,500).ok().map(|v|Box::new(v) as Box<dyn FrameVad>)}
    fn reset(&mut self,a:Option<&Authority>,r:&str) {super::recording_commands::speech_reset(a,r);}
    fn observe(&mut self,a:&Authority,s:&DeviceType,g:u64,q:u64,f:u64,t:u64,d:Decision) {super::recording_commands::speech_observe(a,s,g,q,f,t,d);}
}
const MAX_PACKET_LEAD_MS: u64 = 20;
const MAX_LOOPBACK_LEAD_MS: u64 = 100;

#[derive(Default)]
pub(crate) struct Observers {
    sources: [Option<Observer>; 2],
    // Frames keep the permits they already acquired at ingress.
    pending: [std::collections::VecDeque<SourceFrame>; 2],
}
impl Observers {
    pub(crate) fn reset(&mut self){
        for queue in &mut self.pending { queue.clear(); }
        for s in self.sources.iter_mut().flatten(){s.vad.reset();s.buffer.clear();s.expected=u64::MAX;}
    }

    pub(crate) fn process(&mut self, frame: SourceFrame) {
        self.enqueue(frame, &mut NativeObserverContext);
    }

    pub(crate) fn drain(&mut self) {
        self.drain_with(&mut NativeObserverContext);
    }

    fn enqueue(&mut self, frame: SourceFrame, context: &mut impl ObserverContext) {
        self.pending[index(&frame.source)].push_back(frame);
        self.drain_with(context);
    }

    fn drain_with(&mut self, context: &mut impl ObserverContext) {
        for index in 0..self.pending.len() {
            while let Some(frame) = self.pending[index].front() {
                let now = context.now();
                let end = frame.end_ms();
                let max_lead = match frame.source {
                    DeviceType::System => MAX_LOOPBACK_LEAD_MS,
                    DeviceType::Microphone => MAX_PACKET_LEAD_MS,
                };
                if end.is_some_and(|end| end > now && end - now <= max_lead) {
                    break;
                }
                let frame = self.pending[index].pop_front().unwrap();
                self.process_with(frame, context);
            }
        }
    }

    fn process_with(&mut self,frame:SourceFrame,context:&mut impl ObserverContext) {
        let now=context.now();let i=index(&frame.source);
        let valid=frame.authority.as_ref().is_some_and(|a|context.valid(a));
        if !valid {return;}
        let Some(from)=frame.from_us.filter(|_|context.resolved(&frame.source,frame.generation)) else {
            context.reset(frame.authority.as_ref(),"clock_discontinuity");self.sources[i]=None;return;
        };
        if frame.sample_rate%100!=0 {context.reset(frame.authority.as_ref(),"coverage_lost");self.sources[i]=None;return;}
        let Some(to) = frame.end_us() else {
            context.reset(frame.authority.as_ref(), "capture_gap");
            self.sources[i] = None;
            return;
        };
        if to/1000>now || now.saturating_sub(to/1000)>FRESH_MS {
            context.reset(frame.authority.as_ref(),"capture_gap");self.sources[i]=None;return;
        }
        let needs_reset=self.sources[i].as_ref().is_some_and(|s|s.generation!=frame.generation || s.rate!=frame.sample_rate || s.expected.abs_diff(from)>1);
        if needs_reset {
            if let Some(s)=self.sources[i].as_mut().filter(|s|s.rate==frame.sample_rate){
                s.vad.reset();s.buffer.clear();s.origin=from;s.consumed=0;s.expected=from;s.generation=frame.generation;
            }else{self.sources[i]=None;}
            context.reset(frame.authority.as_ref(),"capture_gap");
        }
        if self.sources[i].is_none() {
            let Some(vad)=context.vad(frame.sample_rate) else {context.reset(frame.authority.as_ref(),"coverage_lost");return;};
            self.sources[i]=Some(Observer{generation:frame.generation,rate:frame.sample_rate,origin:from,consumed:0,expected:from,buffer:Vec::new(),vad,sequence:0});
        }
        let s=self.sources[i].as_mut().unwrap();s.expected=to;
        for (from,to,decision) in s.feed(frame.samples) {
            s.sequence=GENERATION_SEQUENCE.fetch_add(1,Ordering::SeqCst)+1;
            context.observe(frame.authority.as_ref().unwrap(),&frame.source,s.generation,s.sequence,from,to,decision);
        }
    }
}

/// Synthetic harness retains the production frame buffer and accumulator adapter;
/// only the model and monotonic delivery clock are supplied by the test.
#[cfg(test)]
pub(crate) struct SyntheticSource { observer:Observer, source:DeviceType, sequence:u64 }
#[cfg(test)]
impl SyntheticSource {
    pub(crate) fn silent(source:DeviceType,origin_us:u64)->Self {
        struct Silence;
        impl FrameVad for Silence {fn decide(&mut self,_:&[f32])->Decision{classify(Some(0.1))}}
        Self{source,sequence:0,observer:Observer{generation:1,rate:48_000,origin:origin_us,consumed:0,expected:origin_us,buffer:Vec::new(),vad:Box::new(Silence),sequence:0}}
    }
    pub(crate) fn feed(&mut self,samples:Vec<f32>,now:u64,accumulator:&mut Accumulator)->Option<u64> {
        let mut last=None;
        for (from,to,decision) in self.observer.feed(samples) {
            self.sequence+=1;
            assert!(accumulator.observe(&self.source,1,self.sequence,from,to,decision,now));
            last=Some(to);
        }
        last
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    struct FakeVad(VecDeque<Option<f32>>);
    impl FrameVad for FakeVad {fn decide(&mut self,_:&[f32])->Decision{classify(self.0.pop_front().unwrap_or(Some(0.0)))}}
    fn observer(rate:u32,probabilities:Vec<Option<f32>>)->Observer {
        Observer{generation:1,rate,origin:0,consumed:0,expected:0,buffer:Vec::new(),vad:Box::new(FakeVad(probabilities.into())),sequence:0}
    }
    fn pair(a:&mut Accumulator,sequence:u64,from:u64,to:u64,now:u64) {
        assert!(a.observe(&DeviceType::Microphone,1,sequence,from,to,Decision::NoSpeech,now));
        assert!(a.observe(&DeviceType::System,2,sequence,from,to,Decision::NoSpeech,now));
    }
    #[test] fn autorec22_threshold_is_exact_coverage_intersection() {
        let mut a=Accumulator::default();pair(&mut a,1,0,19_999,19_999);assert_eq!(a.state(19_999),"false");
        pair(&mut a,2,19_999,20_000,20_000);assert_eq!(a.state(20_000),"true");
    }
    #[test] fn autorec22_delivery_time_cannot_extend_silence() {
        let mut a=Accumulator::default();pair(&mut a,1,0,19_900,20_000);
        assert_eq!(a.state(20_100),"false");assert_eq!(a.state(20_151),"unknown");
    }
    #[test] fn autorec22_overlap_not_sum_of_sources() {
        let mut a=Accumulator::default();
        a.observe(&DeviceType::Microphone,1,1,0,20_000,Decision::NoSpeech,20_000);
        a.observe(&DeviceType::System,2,1,100,20_000,Decision::NoSpeech,20_000);
        assert_eq!(a.state(20_000),"false");
    }
    #[test] fn autorec22_counterparty_speech_resets_immediately_even_if_mic_silent() {
        let mut a=Accumulator::default();pair(&mut a,1,0,20_000,20_000);assert_eq!(a.state(20_000),"true");
        assert!(a.observe(&DeviceType::System,2,2,20_000,20_030,Decision::Speech,20_030));
        assert_eq!(a.state(20_030),"false");
        pair(&mut a,3,20_030,20_060,20_060);assert_eq!(a.state(20_060),"false");
    }
    #[test] fn autorec22_onset_and_ambiguous_probability_never_prove_no_speech() {
        assert_eq!(classify(Some(0.51)),Decision::Speech);
        for p in [Some(0.35),Some(0.50),None,Some(f32::NAN),Some(-0.1),Some(1.1)] {assert_eq!(classify(p),Decision::Unknown);}
        let mut source=observer(48_000,vec![Some(0.8),Some(0.7),Some(0.4)]);
        let frames=source.feed(vec![0.0;4320]);
        assert_eq!(frames.iter().map(|f|f.2).collect::<Vec<_>>(),vec![Decision::Speech,Decision::Speech,Decision::Unknown]);
    }
    #[test] fn autorec22_opposite_sources_do_not_cancel_in_adapter() {
        let mut mic=observer(48_000,vec![Some(0.9)]);let mut sys=observer(48_000,vec![Some(0.9)]);
        assert_eq!(mic.feed(vec![0.5;1440])[0].2,Decision::Speech);
        assert_eq!(sys.feed(vec![-0.5;1440])[0].2,Decision::Speech);
    }
    #[test] fn autorec22_partial_frame_is_buffered_without_padding_evidence() {
        let mut source=observer(48_000,vec![Some(0.1)]);
        assert!(source.feed(vec![0.0;1000]).is_empty());
        assert_eq!(source.feed(vec![0.0;440]),vec![(0,30,Decision::NoSpeech)]);
        assert_eq!(source.consumed,1440);
    }
    #[test] fn autorec22_source_sample_clock_survives_callback_chunking_and_resampling_rate() {
        for rate in [16_000,44_100,48_000] {
            let mut source=observer(rate,vec![]);let frame=rate as usize*30/1000;
            assert!(source.feed(vec![0.0;frame-1]).is_empty());
            assert_eq!(source.feed(vec![0.0;frame+1]),vec![(0,30,Decision::NoSpeech),(30,60,Decision::NoSpeech)]);
        }
    }
    #[test] fn autorec22_unknown_or_vad_error_cannot_extend_available_coverage() {
        let mut a=Accumulator::default();pair(&mut a,1,0,20_000,20_000);
        a.observe(&DeviceType::Microphone,1,2,20_000,20_030,Decision::Unknown,20_030);
        assert_eq!(a.state(20_030),"unknown");
        let mut source=observer(48_000,vec![None]);assert_eq!(source.feed(vec![0.0;1440])[0].2,Decision::Unknown);
    }
    #[test] fn autorec22_gap_sleep_pause_and_continue_require_new_twenty_seconds() {
        for _reason in ["capture_gap","sleep_resume","continue","clock_discontinuity","coverage_lost"] {
            let mut a=Accumulator::default();pair(&mut a,1,0,20_000,20_000);a.reset(20_100);
            assert_eq!(a.state(20_100),"unknown");
            pair(&mut a,2,20_100,40_099,40_099);assert_eq!(a.state(40_099),"false");
            pair(&mut a,3,40_099,40_100,40_100);assert_eq!(a.state(40_100),"true");
        }
    }
    #[test]
    fn frames_already_in_flight_do_not_move_the_reset_floor_forward() {
        let mut a = Accumulator::default();
        a.reset(1_000);
        assert!(!a.observe(&DeviceType::Microphone, 1, 1, 950, 980, Decision::NoSpeech, 1_020));
        assert!(a.observe(&DeviceType::Microphone, 1, 2, 980, 1_010, Decision::NoSpeech, 1_050));
        assert!(a.observe(&DeviceType::System, 1, 1, 990, 1_020, Decision::NoSpeech, 1_050));
        assert_eq!(a.floor, 1_000);
        assert!(a.observe(&DeviceType::Microphone, 1, 3, 1_010, 21_000, Decision::NoSpeech, 21_040));
        assert!(a.observe(&DeviceType::System, 1, 2, 1_020, 21_000, Decision::NoSpeech, 21_040));
        assert_eq!(a.state(21_040), "true");
    }
    #[test] fn autorec22_missing_source_and_stale_timeout_are_unknown() {
        let mut a=Accumulator::default();a.observe(&DeviceType::Microphone,1,1,0,20_000,Decision::NoSpeech,20_000);
        assert_eq!(a.state(20_000),"unknown");assert!(a.stale(20_251));assert_eq!(a.state(20_251),"unknown");
    }
    #[test] fn autorec22_gap_on_one_source_resets_joint_coverage() {
        let mut a=Accumulator::default();pair(&mut a,1,0,20_000,20_000);
        a.observe(&DeviceType::Microphone,1,2,20_001,20_030,Decision::NoSpeech,20_030);
        assert_eq!(a.state(20_030),"unknown");
    }
    #[test] fn autorec22_repeated_reordered_future_and_late_intervals_cannot_extend_s() {
        let mut a=Accumulator::default();pair(&mut a,2,0,19_999,19_999);
        assert!(!a.observe(&DeviceType::Microphone,1,2,19_999,20_100,Decision::NoSpeech,20_100));
        assert!(!a.observe(&DeviceType::Microphone,1,1,19_999,20_100,Decision::NoSpeech,20_100));
        assert_eq!(a.state(20_000),"false");
        assert!(!a.observe(&DeviceType::Microphone,1,3,19_999,20_100,Decision::NoSpeech,20_000));assert_eq!(a.state(20_000),"unknown");
        assert!(!a.observe(&DeviceType::System,2,3,20_000,20_030,Decision::NoSpeech,21_000));
    }
    #[test] fn autorec22_endpoint_generation_change_cannot_reuse_peer_coverage() {
        let mut a=Accumulator::default();pair(&mut a,1,0,20_000,20_000);
        a.observe(&DeviceType::Microphone,3,2,20_000,20_030,Decision::NoSpeech,20_030);assert_eq!(a.state(20_030),"unknown");
        assert!(!a.observe(&DeviceType::Microphone,1,99,20_030,40_030,Decision::NoSpeech,40_030));
    }
    #[test] fn autorec22_runtime_and_session_isolation_preserve_lifecycle() {
        use super::super::recording_session::{Lifecycle,StartRoute};
        let mut owner=Lifecycle::new();let first=owner.reserve(StartRoute::OrdinaryUi).unwrap();owner.confirm(&first);
        let old=owner.speech_authority().unwrap();owner.finish(&first);
        let second=owner.reserve(StartRoute::Hotkey).unwrap();owner.confirm(&second);
        let before=owner.snapshot();assert!(!owner.speech_valid(&old));assert!(owner.speech_reset(&old,"capture_gap").is_none());
        let mut current=owner.speech_authority().unwrap();current.runtime="old-runtime".into();assert!(!owner.speech_valid(&current));
        let after=owner.snapshot();assert_eq!(before.sequence,after.sequence);assert_eq!(after.phase,"recording");assert_eq!(after.session,Some(second));
    }
}

#[cfg(test)]
mod autorec_package_regression {
    use super::*;
    use super::super::recording_session::{Lifecycle,Snapshot,StartRoute};
    fn mapped(clock:&mut SampleClock<u64>,reliable:bool,capture:u64,callback:u64,now:u64)->Option<u64>{
        clock.map_input(reliable,None,capture,callback,1440,48000,now,false,|later,earlier|later.checked_sub(*earlier))
    }
    #[test]
    fn loopback_accepts_bounded_render_lead_only_with_a_trusted_frame_position() {
        let mut clock = SampleClock::<u64>::default();
        assert_eq!(clock.map_input(true, Some(0), 1_080_000, 1_000_000,
            480, 48_000, 2_000_000, true, |a, b| a.checked_sub(*b)), Some(2_080_000));
        assert_eq!(clock.map_input(true, Some(480), 1_090_000, 1_010_000,
            480, 48_000, 2_010_000, true, |a, b| a.checked_sub(*b)), Some(2_090_000));
        for (position, lead, loopback) in [(None, 80_000, true), (Some(0), 80_000, false), (Some(0), 101_000, true)] {
            assert_eq!(clock.map_input(true, position, 1_000_000 + lead, 1_000_000,
                480, 48_000, 2_000_000, loopback, |a, b| a.checked_sub(*b)), None);
        }
    }

    #[test]
    fn wasapi_frame_position_accepts_qpc_jitter_and_rejects_frame_gaps() {
        let mut clock = SampleClock::<u64>::default();
        let mut packet = |reliable, position, qpc_us| {
            clock.map_input(reliable, Some(position), qpc_us, qpc_us + 2_000,
                480, 48_000, qpc_us + 102_000, false, |later, earlier| later.checked_sub(*earlier))
        };
        assert_eq!(packet(true, 2_000, 1_000_000), Some(1_100_000));
        assert_eq!(packet(true, 2_480, 1_010_500), Some(1_110_000));
        assert_eq!(packet(true, 2_960, 1_019_900), Some(1_120_000));
        assert_eq!(packet(true, 3_441, 1_030_000), None);
        assert_eq!(packet(true, 3_921, 1_040_000), Some(1_140_000));
        assert_eq!(packet(false, 4_401, 1_050_000), None);
    }

    #[test]
    fn autorec_package_regression_sample_clock_boundary_and_reanchor() {
        let mut clock=SampleClock::<u64>::default();
        assert_eq!(mapped(&mut clock,true,1_000_000,1_002_000,2_002_000),Some(2_000_000));
        assert_eq!(mapped(&mut clock,true,1_030_000,1_032_000,2_032_000),Some(2_030_000));
        assert_eq!(mapped(&mut clock,true,1_060_000,1_062_000,2_068_000),None); // bridge drift
        assert_eq!(mapped(&mut clock,true,1_090_000,1_092_000,2_092_000),Some(2_090_000));
        assert_eq!(mapped(&mut clock,true,1_080_000,1_082_000,2_082_000),None); // capture regression clears anchor
        assert_eq!(mapped(&mut clock,true,1_120_000,1_122_000,2_122_000),Some(2_120_000));
        assert_eq!(mapped(&mut clock,false,1_150_000,1_152_000,2_152_000),None);
        assert_eq!(mapped(&mut clock,true,1_180_000,1_430_001,2_430_001),None); // stale capture
        assert_eq!(mapped(&mut clock,true,1_200_000,1_199_999,2_200_000),None); // callback before capture
        assert_eq!(mapped(&mut clock,true,1_210_000,1_212_000,1),None); // runtime underflow
        assert_eq!(mapped(&mut clock,true,1_240_000,1_242_000,2_242_000),Some(2_240_000));
        assert_eq!(mapped(&mut clock,true,1_271_000,1_273_000,2_273_000),None); // dropped samples
        assert_eq!(clock.map_input(true,None,1_300_000,1_300_000,480,16000,2_300_000,false,|a,b|a.checked_sub(*b)),Some(2_300_000));
        assert_eq!(clock.map_input(true,None,1,1,0,48000,1,false,|a,b|a.checked_sub(*b)),None);
        assert_eq!(clock.map_input(true,None,1,1,1,0,1,false,|a,b|a.checked_sub(*b)),None);
    }
    struct Silence;
    impl FrameVad for Silence {fn decide(&mut self,_:&[f32])->Decision{Decision::NoSpeech}}
    struct Context {now:u64,owner:Lifecycle,resolved:[bool;2],published:Vec<Snapshot>}
    impl Context {
        fn new()->Self {let mut owner=Lifecycle::new();let reference=owner.reserve(StartRoute::OrdinaryUi).unwrap();owner.confirm(&reference);let a=owner.speech_authority().unwrap();owner.speech_reset_at(&a,"synthetic_origin",1000);Self{now:1000,owner,resolved:[true;2],published:vec![]}}
        fn authority(&self)->Authority {self.owner.speech_authority().unwrap()}
        fn state(&self)->Option<bool> {self.owner.speech_silence_at(self.now)}
    }
    impl ObserverContext for Context {
        fn now(&self)->u64{self.now}
        fn valid(&self,a:&Authority)->bool{self.owner.speech_valid(a)}
        fn resolved(&self,s:&DeviceType,g:u64)->bool{self.resolved[index(s)] && g==index(s) as u64+1}
        fn vad(&mut self,_:u32)->Option<Box<dyn FrameVad>>{Some(Box::new(Silence))}
        fn reset(&mut self,a:Option<&Authority>,r:&str){if let Some(snapshot)=a.and_then(|a|self.owner.speech_reset_at(a,r,self.now)){self.published.push(snapshot);}}
        fn observe(&mut self,a:&Authority,s:&DeviceType,g:u64,q:u64,f:u64,t:u64,d:Decision){if let Some(snapshot)=self.owner.speech_observe_at(a,s,g,q,f,t,d,self.now){self.published.push(snapshot);}}
    }
    fn frame(source:DeviceType,from:Option<u64>,a:Authority)->SourceFrame {
        let generation=index(&source) as u64+1;
        SourceFrame{permit:None,source,generation,authority:Some(a),from_us:from,sample_rate:48000,samples:vec![0.0;1440]}
    }
    #[test]
    fn wasapi_loopback_defers_valid_lead_without_publishing_future_coverage() {
        let mut observers = Observers::default();
        let mut context = Context::new();
        context.now = 1_020;
        observers.enqueue(frame(DeviceType::System, Some(1_000_000), context.authority()), &mut context);
        assert!(context.published.is_empty());
        assert_eq!(observers.pending[1].len(), 1);

        context.now = 1_029;
        observers.drain_with(&mut context);
        assert!(context.published.is_empty());
        context.now = 1_030;
        observers.drain_with(&mut context);
        assert_eq!(context.published.last().unwrap().observation.as_ref().unwrap()["kind"], "speech");

        observers.enqueue(frame(DeviceType::System, Some(1_101_000), context.authority()), &mut context);
        assert!(observers.pending[1].is_empty());
        assert_eq!(context.published.last().unwrap().observation.as_ref().unwrap()["kind"], "reset");
    }

    fn trace()->(Observers,Context) {
        let mut observers=Observers::default();let mut context=Context::new();
        let mut clocks=[SampleClock::<u64>::default(),SampleClock::<u64>::default()];
        for n in 0..670 {
            let capture=1_000_000+n*30_000;context.now=(capture+30_000)/1000;
            for source in [DeviceType::Microphone,DeviceType::System] {
                let from=mapped(&mut clocks[index(&source)],true,capture,capture+30_000,capture+30_000);
                observers.process_with(frame(source,from,context.authority()),&mut context);
            }
            if n==665 {assert_eq!(context.state(),Some(false));}
        }
        assert_eq!(context.state(),Some(true));assert_eq!(context.owner.snapshot().phase,"recording");
        (observers,context)
    }
    #[test]
    fn autorec_package_regression_sample_clock_process_lifecycle_intersection() {trace();}
    #[test]
    fn autorec_package_regression_process_resets_invalid_capture_and_rejects_foreign_authority() {
        for failure in ["unreliable","endpoint","generation","stale","future"] {
            let (mut observers,mut c)=trace();let from=c.now*1000;c.now+=30;
            let mut f=frame(DeviceType::Microphone,Some(from),c.authority());
            match failure {
                "unreliable"=>{let mut clock=SampleClock::<u64>::default();f.from_us=mapped(&mut clock,false,from,from+30_000,from+30_000);},
                "endpoint"=>c.resolved[0]=false,
                "generation"=>f.generation=99,
                "stale"=>f.from_us=Some(from-300_000),
                "future"=>f.from_us=Some(from+1000),_=>unreachable!(),
            }
            observers.process_with(f,&mut c);
            assert_eq!(c.state(),None,"{failure}");
            assert_eq!(c.published.last().unwrap().observation.as_ref().unwrap()["kind"],"reset");
            assert_eq!(c.owner.snapshot().phase,"recording");
        }
        for field in ["runtime","session","generation"] {
            let (mut observers,mut c)=trace();let before=c.owner.snapshot().sequence;
            let mut a=c.authority();match field {"runtime"=>a.runtime="foreign".into(),"session"=>a.session.session_id="foreign".into(),_=>a.session.generation="999".into()}
            let f=frame(DeviceType::System,Some(c.now*1000),a);observers.process_with(f,&mut c);
            assert_eq!(c.owner.snapshot().sequence,before);assert_eq!(c.state(),Some(true));
        }
    }
    #[test]
    fn autorec_package_regression_rejected_interval_publishes_reset() {
        let (_,mut c)=trace();let a=c.authority();
        let snapshot=c.owner.speech_observe_at(&a,&DeviceType::Microphone,1,u64::MAX,c.now,c.now+1,Decision::NoSpeech,c.now).expect("future input changed accumulator: reset must be published");
        assert_eq!(snapshot.observation.unwrap()["kind"],"reset");assert_eq!(c.state(),None);
    }
    #[tokio::test]
    async fn autorec_package_regression_binding_activation_invalidation_serialized() {
        let _serial=super::super::common::LEGACY_TEST_ENGINE_LOCK.lock().await;
        let fixture=super::super::recording_commands::PackageSessionFixture::new();
        struct RestoreBindings([Option<Binding>;2]);
        impl Drop for RestoreBindings {fn drop(&mut self){*bindings().lock().unwrap()=self.0.clone();}}
        let _restore=RestoreBindings(bindings().lock().unwrap().clone());
        let source=DeviceType::System;
        let mut lease=SourceLease::new(source.clone());let token=lease.token();
        let entered=Arc::new(std::sync::Barrier::new(2));let attempted=Arc::new(std::sync::Barrier::new(2));
        std::thread::scope(|scope| {
            let a=entered.clone();let b=attempted.clone();
            let invalidator=scope.spawn(move|| {a.wait();assert!(bindings().try_lock().is_err());b.wait();invalidate(&DeviceType::System,&token);});
            lease.activate_with(Some("synthetic-endpoint".into()),||{entered.wait();attempted.wait();});
            invalidator.join().unwrap();
        });
        assert!(!resolved(&source,lease.token.load(Ordering::SeqCst)));
        assert!(bindings().lock().unwrap()[1].is_none());
        assert_eq!(fixture.snapshot().endpoints["system"]["resolution"],"unavailable");
        // Invalidated before activation cannot resurrect a registry entry either.
        let mut dead=SourceLease::new(source);dead.clear();dead.activate(Some("synthetic-dead".into()));
        assert!(bindings().lock().unwrap()[1].is_none());
        assert_eq!(fixture.snapshot().endpoints["system"]["resolution"],"unavailable");
    }
}
