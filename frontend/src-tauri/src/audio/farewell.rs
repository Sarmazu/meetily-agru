//! Additional end evidence only; never changes recording ownership or transcript text.
use super::speech_coverage::Authority;
#[derive(Clone, Debug)]
pub(crate) struct LiveSegment {
    pub authority: Authority,
    pub start_sample: u64,
    pub end_sample: u64,
    pub sample_rate_hz: u32,
    /// Set only by a proven source-sample/runtime clock mapping, never ASR delivery.
    pub audio_end_time_ms: Option<u64>,
}
pub(crate) fn detected(text: &str) -> bool {
    let words: Vec<String> = text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty()).map(str::to_lowercase).collect();
    ["на этом закончим", "всем спасибо до встречи", "всего доброго", "до свидания", "до встречи", "хорошего дня"]
        .iter().any(|phrase| {
            let phrase: Vec<_> = phrase.split_whitespace().collect();
            words.windows(phrase.len()).any(|window| window.iter().map(String::as_str).eq(phrase.iter().copied()))
        })
}
pub(crate) fn valid_time(segment: &LiveSegment, floor: u64, now: u64) -> Option<u64> {
    let end = segment.audio_end_time_ms?;
    if segment.start_sample >= segment.end_sample || segment.sample_rate_hz == 0
        || end <= floor || end > now || now - end > 60_000 { return None; }
    // Runtime cannot contain more segment audio than has elapsed before its end.
    let duration = (segment.end_sample - segment.start_sample) as u128 * 1000 / segment.sample_rate_hz as u128;
    if duration > end as u128 { return None; }
    Some(end)
}
#[derive(Default)]
pub(crate) struct Evidence {
    floor: u64,
    seen_segments: std::collections::VecDeque<u64>,
    audio_end: Option<u64>,
}
impl Evidence {
    pub(crate) fn reset(&mut self, floor: u64) { self.floor = floor; self.audio_end = None; }
    pub(crate) fn observe(&mut self, segment: &LiveSegment, id: u64, detected: bool, now: u64) -> bool {
        if self.seen_segments.contains(&id) { return false; }
        if self.seen_segments.len() == 4096 { self.seen_segments.pop_front(); }
        self.seen_segments.push_back(id);
        if detected {
            if let Some(end) = valid_time(segment, self.floor, now) {
                if self.audio_end.map_or(true, |old| end > old) { self.audio_end = Some(end); }
            }
        }
        true
    }
    pub(crate) fn eligible_time(&self, segment: &LiveSegment, now: u64) -> Option<u64> { valid_time(segment, self.floor, now) }
    pub(crate) fn value(&self, now: u64) -> Option<bool> {
        self.audio_end.filter(|end| *end > self.floor && *end <= now && now - end <= 60_000).map(|_| true)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn segment(end: Option<u64>) -> LiveSegment {
        LiveSegment { authority: Authority {runtime:"test".into(), session: super::super::recording_session::SessionRef {session_id:"test".into(),generation:"1".into()}}, start_sample:0,end_sample:1600,sample_rate_hz:16000,audio_end_time_ms:end }
    }
    #[test] fn autorec23_out_of_order_final_results_and_floor_share_eligibility() {
        let mut evidence=Evidence::default();
        let newer=segment(Some(1200)); let older=segment(Some(1100));
        assert!(evidence.observe(&newer,2,false,1300));
        assert!(evidence.observe(&older,1,true,1300));
        assert_eq!(evidence.value(1300),Some(true));
        assert!(!evidence.observe(&older,1,true,1300));
        evidence.reset(1150);
        assert_eq!(evidence.eligible_time(&older,1300),None);
        assert_eq!(evidence.value(1300),None);
    }
    #[test] fn autorec23_words_and_punctuation() {
        for text in ["НА ЭТОМ закончим!", "всем спасибо,  до встречи", "Всего доброго.", "До свидания!", "до\nвстречи", "Хорошего дня"] {assert!(detected(text));}
        for text in ["пока", "недо встречи", "хорошего днями", "закончим"] {assert!(!detected(text));}
    }
    #[test] fn autorec23_audio_time_not_delivery() {
        let s=segment(Some(1000)); let mut e=Evidence::default();
        assert!(e.observe(&s,1,true,61_000)); assert_eq!(e.value(61_000),Some(true));
        assert_eq!(e.value(61_001),None);
        assert!(!e.observe(&s,1,true,61_001));
        e.reset(1000); assert_eq!(e.value(1000),None);
        assert_eq!(valid_time(&s,1000,1001),None);
    }
    #[test] fn autorec23_unknown_invalid_future() {
        assert_eq!(valid_time(&segment(None),0,1000),None);
        assert_eq!(valid_time(&segment(Some(1001)),0,1000),None);
        let mut s=segment(Some(1000));s.sample_rate_hz=0;assert_eq!(valid_time(&s,0,1000),None);
        s.sample_rate_hz=16000;s.end_sample=0;assert_eq!(valid_time(&s,0,1000),None);
    }
}

/// Source clock span survives only sample-preserving DSP. Unsupported resampling
/// and buffering deliberately discard it rather than guessing latency.
#[derive(Clone, Debug)]
pub(crate) struct SampleSpan { pub from_us:u64, pub samples:usize, pub rate:u32 }
impl SampleSpan {
    pub(crate) fn delayed(mut self,delay:u64,seen:u64)->Option<Self> {
        if seen<delay || self.rate!=48000 {return None;}
        self.from_us=self.from_us.checked_sub(delay*1_000_000/48000)?;Some(self)
    }
}
#[derive(Default)]
pub(crate) struct SpanQueue { spans: std::collections::VecDeque<(usize,Option<SampleSpan>)> }
impl SpanQueue {
    pub(crate) fn push(&mut self,count:usize,span:Option<SampleSpan>){self.spans.push_back((count,span));}
    pub(crate) fn take(&mut self,count:usize)->Option<u64>{
        let mut remaining=count;let mut start:Option<u64>=None;let mut consumed=0usize;let mut reliable=true;
        while remaining>0 {
            let Some((len,span))=self.spans.pop_front() else {return None;};
            let take=len.min(remaining);
            if let Some(span)=span.as_ref(){
                if span.rate!=48000 {reliable=false;}
                if let Some(origin)=start {if (origin+consumed as u64*1_000_000/48000).abs_diff(span.from_us)>1 {reliable=false;}}
                else {start=Some(span.from_us);}
            }else{reliable=false;}
            if len>take {self.spans.push_front((len-take,span.map(|mut s|{s.from_us+=take as u64*1_000_000/48000;s.samples-=take;s})));}
            remaining-=take;consumed+=take;
        }
        if reliable {start}else{None}
    }
    pub(crate) fn clear(&mut self){self.spans.clear();}
}
#[derive(Default)]
pub(crate) struct MixedClock {
    windows:std::collections::VecDeque<(u64,u64,Option<u64>,bool)>, next:u64,
    source_ends:[Option<u64>;2],
}
impl MixedClock {
    /// Every real contribution needs a clock; zero padding never supplies one.
    pub(crate) fn push_mix(&mut self,count:usize,mic_count:usize,mic_time:Option<u64>,sys_count:usize,sys_time:Option<u64>){
        // Prove continuity for each real source independently. Two sources do
        // not share a capture origin, and their latest contributor may change.
        let mut reliable=true;
        for (i,(n,from)) in [(mic_count,mic_time),(sys_count,sys_time)].into_iter().enumerate() {
            if n==0 {continue;}
            if let Some(from)=from {
                if self.source_ends[i].is_some_and(|expected|expected.abs_diff(from)>1){reliable=false;}
                self.source_ends[i]=Some(from+n as u64*1_000_000/48000);
            }else{reliable=false;self.source_ends[i]=None;}
        }
        let paired=mic_count.min(sys_count);
        if !reliable || mic_count.max(sys_count)!=count || paired%3!=0 {
            self.push_window(count,None,true);
        } else {
            if paired>0 {self.push_window(paired,Some(mic_time.unwrap().max(sys_time.unwrap())),true);}
            let tail=count-paired;
            if tail>0 {
                let origin=if mic_count==count {mic_time}else{sys_time};
                self.push_window(tail,origin.map(|t|t+paired as u64*1_000_000/48000),true);
            }
        }
    }

    pub(crate) fn push(&mut self,samples:usize,from:Option<u64>){self.push_window(samples,from,false);}
    fn push_window(&mut self,samples:usize,from:Option<u64>,source_validated:bool){
        // Production mixer uses 48 kHz; VAD resampling produces exactly 1/3
        // samples for these fixed windows. Never infer fractional boundaries.
        let count=(samples/3) as u64;
        let from=if samples%3==0 {from}else{None};
        self.windows.push_back((self.next,self.next+count,from,source_validated));self.next+=count;
        while self.windows.len()>4096 {self.windows.pop_front();}
    }
    pub(crate) fn end(&self,start:u64,end:u64)->Option<u64>{
        if start>=end{return None;}
        let mut cursor=start;let mut expected=None;let mut previous_validated=false;let mut latest_end=0;
        for &(a,b,from,source_validated) in &self.windows {
            if b<=cursor {continue;}
            if a>cursor {return None;}
            let origin=from?;let current=origin+(cursor-a)*1_000_000/16000;
            if !(previous_validated && source_validated) && expected.is_some_and(|v:u64|v.abs_diff(current)>1){return None;}
            cursor=end.min(b);let endpoint=origin+(cursor-a)*1_000_000/16000;
            latest_end=latest_end.max(endpoint);expected=Some(endpoint);previous_validated=source_validated;
            if cursor==end {return Some(latest_end/1000);}
        }
        None
    }
}

#[cfg(test)]
mod mapping_tests {
    use super::*;
    #[test]
    fn autorec23_production_span_queues_to_final_transcript() {
        let mut mic=SpanQueue::default();let mut sys=SpanQueue::default();let mut mixed=MixedClock::default();
        // Fake capture stamps; callback packet boundaries differ, audio spans do not.
        for queue in [&mut mic,&mut sys] {
            queue.push(14400,Some(SampleSpan{from_us:1_000_000,samples:14400,rate:48000}));
            queue.push(14400,Some(SampleSpan{from_us:1_300_000,samples:14400,rate:48000}));
        }
        let a=mic.take(28800).unwrap();let b=sys.take(28800).unwrap();
        mixed.push(28800,Some(a.max(b)));
        assert_eq!(mixed.end(1600,8000),Some(1500));
        let mut evidence=Evidence::default();
        let segment=LiveSegment {authority:Authority{runtime:"fake".into(),session:super::super::recording_session::SessionRef{session_id:"synthetic".into(),generation:"1".into()}},start_sample:1600,end_sample:8000,sample_rate_hz:16000,audio_end_time_ms:mixed.end(1600,8000)};
        assert!(evidence.observe(&segment,1,detected("ВСЕМ СПАСИБО, до встречи!"),61_500));
        assert_eq!(evidence.value(61_500),Some(true));assert_eq!(evidence.value(61_501),None);
        assert!(!evidence.observe(&segment,1,true,61_501));
    }
    #[test]
    fn autorec23_padding_gap_and_unproven_dsp_stay_unknown() {
        let mut mixed=MixedClock::default();mixed.push(28800,None);
        assert_eq!(mixed.end(0,9600),None);
        let mut queue=SpanQueue::default();queue.push(100,None);
        assert_eq!(queue.take(100),None);
        queue.push(480,Some(SampleSpan{from_us:1_000_000,samples:480,rate:48000}));
        queue.push(480,Some(SampleSpan{from_us:1_020_000,samples:480,rate:48000}));
        assert_eq!(queue.take(960),None);
        mixed.push(28800,Some(2_000_000));
        assert_eq!(mixed.end(9500,10000),None);
    }
}

#[cfg(test)]
mod autorec_package_regression {
    use super::*;
    #[test]
    fn autorec_package_regression_bounded_dedup_out_of_order_and_floor() {
        let mut evidence=Evidence::default();
        let segment=LiveSegment{authority:Authority{runtime:"synthetic".into(),session:super::super::recording_session::SessionRef{session_id:"synthetic".into(),generation:"1".into()}},start_sample:0,end_sample:1,sample_rate_hz:16000,audio_end_time_ms:Some(1000)};
        for id in 2..4098 {assert!(evidence.observe(&segment,id,false,1100));}
        assert_eq!(evidence.seen_segments.len(),4096);
        assert!(evidence.observe(&segment,1,true,1100));assert_eq!(evidence.value(1100),Some(true));
        assert!(!evidence.observe(&segment,1,true,1100));
        evidence.reset(1000);assert_eq!(evidence.eligible_time(&segment,1100),None);
        // Eviction bounds memory; an evicted ID still cannot revive audio before the floor.
        assert!(evidence.observe(&segment,2,true,1100));assert_eq!(evidence.value(1100),None);
    }
}
