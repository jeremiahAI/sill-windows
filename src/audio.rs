// Copyright 2026 Noah Saffer. Apache-2.0.
// Changed: Rust translation of Audio.swift / AudioPacketizer.swift, with a bounded media handoff.
use crate::{
    audio_encoder::{BITRATE, CHANNELS, EldEncoder, RATE},
    wire::{Message, kind},
};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

pub const CODECS: &[&str] = &["aac-eld"];
pub fn supported(offered: Option<&[String]>) -> bool {
    offered.is_some_and(|v| v.iter().any(|s| CODECS.contains(&s.as_str())))
}
pub fn should_send(enabled: bool, streaming: bool, listeners: bool, shutdown: bool) -> bool {
    enabled && streaming && listeners && !shutdown
}
pub fn format(encoder: &EldEncoder, epoch: u16, app: Option<&str>) -> Result<Message> {
    let mut value = serde_json::json!({"codec":CODECS[0], "sampleRate":RATE, "channels":CHANNELS,
        "framesPerPacket":encoder.frames, "primingFrames":encoder.priming, "bitrate":BITRATE,
        "epoch":epoch, "cookie":STANDARD.encode(&encoder.cookie), "source":if app.is_some() {"app"} else {"desktop"}});
    if let Some(app) = app {
        value["app"] = crate::pairing::safe_text(app, 64).into();
    }
    let mut payload = vec![1];
    payload.extend(serde_json::to_vec(&value)?);
    ensure!(payload.len() <= 4096, "audio format exceeds client limit");
    Ok(Message::new(kind::AUDIO, payload))
}
pub fn packet(
    epoch: u16,
    seq: u32,
    segment: bool,
    timestamp: f64,
    bytes: &[u8],
) -> Result<Message> {
    ensure!(
        !bytes.is_empty() && bytes.len() + 11 <= 16384,
        "invalid audio packet size"
    );
    let mut payload = vec![2];
    payload.extend(epoch.to_be_bytes());
    payload.extend(seq.to_be_bytes());
    payload.extend([u8::from(segment), 1]);
    payload.extend((bytes.len() as u16).to_be_bytes());
    payload.extend(bytes);
    Ok(Message {
        video: None,
        kind: kind::AUDIO,
        timestamp,
        keyframe: false,
        payload,
    })
}
pub fn s16(x: f32) -> i16 {
    if x.is_nan() {
        0
    } else {
        (x.clamp(-1., 1.) * 32768.).round().clamp(-32768., 32767.) as i16
    }
}

/// WASAPI timestamp-error recovery must advance across a burst drained at the same wall instant.
#[derive(Default)]
pub struct CaptureTimes {
    expected: Option<f64>,
}
impl CaptureTimes {
    pub fn next(
        &mut self,
        frames: u32,
        rate: u32,
        stamp: Option<f64>,
        now: f64,
        discontinuity: bool,
    ) -> f64 {
        let duration = frames as f64 / rate as f64;
        let time = stamp
            .filter(|t| t.is_finite() && *t > 0. && (now - t).abs() <= 1.)
            .unwrap_or_else(|| {
                self.expected
                    .filter(|t| !discontinuity && (now - t).abs() <= 0.100)
                    .unwrap_or(now - duration)
            });
        self.expected = Some(time + duration);
        time
    }
}

const QUEUE_CAP: usize = 32;
const QUEUE_AGE: Duration = Duration::from_millis(250);
/// Bounded burst handoff. Each packet carries its format until the writer confirms that epoch.
/// Expiration measures time in this queue, independent of capture latency and wall-clock steps.
#[derive(Default)]
pub struct Sink {
    state: Mutex<SinkState>,
    pub notify: Arc<Notify>,
}
#[derive(Default)]
struct SinkState {
    pending: VecDeque<(u16, Message, Message, Instant)>,
}
impl Sink {
    pub fn push(&self, epoch: u16, format: &Message, packet: Message) -> bool {
        let mut s = self.state.lock().unwrap();
        while s.pending.front().is_some_and(|p| p.3.elapsed() > QUEUE_AGE)
            || s.pending.len() >= QUEUE_CAP
        {
            s.pending.pop_front();
        }
        s.pending
            .push_back((epoch, format.clone(), packet, Instant::now()));
        drop(s);
        self.notify.notify_one();
        true
    }
    pub fn pop(&self, sent_epoch: Option<u16>) -> Option<Vec<Message>> {
        let mut s = self.state.lock().unwrap();
        while s.pending.front().is_some_and(|p| p.3.elapsed() > QUEUE_AGE) {
            s.pending.pop_front();
        }
        let (epoch, format, packet, _) = s.pending.pop_front()?;
        let mut messages = vec![];
        if sent_epoch != Some(epoch) {
            messages.push(format);
        }
        messages.push(packet);
        Some(messages)
    }
    pub fn clear(&self) {
        *self.state.lock().unwrap() = SinkState::default();
    }
}

pub struct Block {
    pub samples: Vec<i16>,
    pub time: f64,
    pub segment: bool,
}
pub struct Packetizer {
    frames: usize,
    priming: usize,
    fifo: VecDeque<f32>,
    anchors: VecDeque<(i64, f64)>,
    total: i64,
    blocks: i64,
    expected: Option<f64>,
}
impl Packetizer {
    pub fn packet_size(frames: usize) -> usize {
        if frames > 0 && frames.is_multiple_of(512) {
            512
        } else {
            480
        }
    }
    pub fn new(frames: usize, priming: usize) -> Self {
        Self {
            frames,
            priming,
            fifo: VecDeque::new(),
            anchors: VecDeque::new(),
            total: 0,
            blocks: 0,
            expected: None,
        }
    }
    pub fn reset(&mut self) {
        self.expected = None;
    }
    pub fn push(&mut self, samples: &[f32], time: f64) -> Vec<Block> {
        let frames = samples.len() / CHANNELS;
        if frames == 0 || !time.is_finite() {
            return vec![];
        }
        let tolerance = 0.25 * frames as f64 / RATE as f64;
        if self.expected.is_none_or(|e| (time - e).abs() > tolerance) {
            self.fifo.clear();
            self.anchors.clear();
            self.total = 0;
            self.blocks = 0;
        }
        self.anchors.push_back((self.total, time));
        self.fifo
            .extend(samples[..frames * CHANNELS].iter().copied());
        self.total += frames as i64;
        self.expected = Some(time + frames as f64 / RATE as f64);
        let mut out = vec![];
        while self.fifo.len() >= self.frames * CHANNELS {
            let first = self.blocks * self.frames as i64 - self.priming as i64;
            let anchor = self
                .anchors
                .iter()
                .rev()
                .find(|a| a.0 <= first)
                .unwrap_or(&self.anchors[0]);
            out.push(Block {
                samples: self.fifo.drain(..self.frames * CHANNELS).map(s16).collect(),
                time: anchor.1 + (first - anchor.0) as f64 / RATE as f64,
                segment: self.blocks == 0,
            });
            self.blocks += 1;
        }
        let next = self.blocks * self.frames as i64 - self.priming as i64;
        while self.anchors.len() >= 2 && self.anchors[1].0 <= next {
            self.anchors.pop_front();
        }
        out
    }
}

/// Streaming, band-limited stereo resampler. A 32-tap windowed sinc retains fractional phase
/// across capture buffers; the output stamp describes the sampled instant, excluding lookahead.
/// Gaps discard history and partial output. No synthesized samples or tail flush across a gap.
pub struct Resampler {
    rate: u32,
    fifo: VecDeque<[f32; 2]>,
    base: i64,
    total: i64,
    output: u64,
    anchors: VecDeque<(i64, f64)>,
    expected: Option<f64>,
}
impl Resampler {
    pub fn new(rate: u32) -> Result<Self> {
        ensure!(
            (8000..=384000).contains(&rate),
            "unsupported capture rate {rate}"
        );
        Ok(Self {
            rate,
            fifo: VecDeque::new(),
            base: 0,
            total: 0,
            output: 0,
            anchors: VecDeque::new(),
            expected: None,
        })
    }
    pub fn reset(&mut self) {
        self.expected = None;
    }
    pub fn push(&mut self, stereo: &[f32], time: f64) -> (Vec<f32>, f64, bool) {
        let frames = stereo.len() / 2;
        if frames == 0 || !time.is_finite() {
            return (vec![], time, false);
        }
        let reset = self
            .expected
            .is_none_or(|e| (time - e).abs() > 0.25 * frames as f64 / self.rate as f64);
        self.expected = Some(time + frames as f64 / self.rate as f64);
        if self.rate == RATE {
            return (stereo.to_vec(), time, reset);
        }
        if reset {
            self.fifo.clear();
            self.anchors.clear();
            self.base = 0;
            self.total = 0;
            self.output = 0;
        }
        self.anchors.push_back((self.total, time));
        self.fifo
            .extend(stereo.chunks_exact(2).map(|c| [c[0], c[1]]));
        self.total += frames as i64;
        let pos0 = self.output as f64 * self.rate as f64 / RATE as f64;
        let anchor = self
            .anchors
            .iter()
            .rev()
            .find(|a| a.0 as f64 <= pos0)
            .unwrap_or(&self.anchors[0]);
        let first_time = anchor.1 + (pos0 - anchor.0 as f64) / self.rate as f64;
        let cutoff = (RATE as f64 / self.rate as f64).min(1.);
        let mut out = vec![];
        loop {
            let pos = self.output as f64 * self.rate as f64 / RATE as f64;
            let center = pos.floor() as i64;
            if center + 16 >= self.total {
                break;
            }
            let mut value = [0.; 2];
            let mut norm = 0.;
            for index in center - 15..=center + 16 {
                let d = pos - index as f64;
                let x = std::f64::consts::PI * d * cutoff;
                let sinc = if x.abs() < 1e-10 { 1. } else { x.sin() / x };
                let weight = cutoff * sinc * (0.5 + 0.5 * (std::f64::consts::PI * d / 16.).cos());
                // Extend the first input sample only for the filter's left boundary.
                let sample = self.fifo[(index.max(0) - self.base) as usize];
                for ch in 0..2 {
                    value[ch] += sample[ch] as f64 * weight;
                }
                norm += weight;
            }
            out.extend(value.map(|v| (v / norm) as f32));
            self.output += 1;
        }
        let keep = (self.output as f64 * self.rate as f64 / RATE as f64).floor() as i64 - 16;
        while self.base < keep {
            self.fifo.pop_front();
            self.base += 1;
        }
        while self.anchors.len() >= 2 && self.anchors[1].0 <= self.base {
            self.anchors.pop_front();
        }
        (out, first_time, reset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kotlin_wire_layout_and_standard_base64() {
        let enc = EldEncoder::new(480).unwrap();
        let msg = format(&enc, 65535, Some("Browser")).unwrap();
        assert_eq!(msg.kind, 43);
        assert_eq!(msg.payload[0], 1);
        let json: serde_json::Value = serde_json::from_slice(&msg.payload[1..]).unwrap();
        assert_eq!(json["cookie"], "+OZQAA==");
        assert_eq!(json["primingFrames"], 240);
        assert_eq!(
            STANDARD.decode(json["cookie"].as_str().unwrap()).unwrap(),
            enc.cookie
        );
        let p = packet(0x1234, 0xfedcba98, true, 1234.5, &[0xab, 0xcd]).unwrap();
        assert_eq!(
            p.payload,
            [
                2, 0x12, 0x34, 0xfe, 0xdc, 0xba, 0x98, 1, 1, 0, 2, 0xab, 0xcd
            ]
        );
        assert_eq!(&p.header().unwrap()[1..9], &1234.5f64.to_be_bytes());
        assert!(!p.keyframe);
        assert!(packet(0, 0, false, 0., &vec![0; 16374]).is_err());
    }
    #[test]
    fn sink_accepts_bursts_and_only_omits_confirmed_formats() {
        let s = Sink::default();
        let f = Message::new(43, vec![1]);
        let p = Message::new(43, vec![2]);
        assert!(s.push(1, &f, p.clone()));
        assert!(s.push(1, &f, p.clone()));
        assert_eq!(s.pop(None).unwrap(), vec![f.clone(), p.clone()]);
        // A popped but policy-dropped format has not been written: resend it.
        assert_eq!(s.pop(None).unwrap(), vec![f.clone(), p.clone()]);
        assert!(s.push(1, &f, p.clone()));
        assert_eq!(s.pop(Some(1)).unwrap(), vec![p.clone()]);
        s.clear();
        assert!(s.pop(Some(1)).is_none());
        assert!(s.push(2, &f, p.clone()));
        assert_eq!(s.pop(Some(1)).unwrap(), vec![f, p]);
    }
    #[test]
    fn sink_evicts_oldest_on_overflow_and_keeps_order() {
        let s = Sink::default();
        let f = Message::new(43, vec![1]);
        for seq in 0..QUEUE_CAP as u32 + 4 {
            assert!(s.push(1, &f, packet(1, seq, false, 1., &[1]).unwrap()));
        }
        assert_eq!(s.state.lock().unwrap().pending.len(), QUEUE_CAP);
        for seq in 4..QUEUE_CAP as u32 + 4 {
            let got = s.pop(Some(1)).unwrap();
            assert_eq!(got, vec![packet(1, seq, false, 1., &[1]).unwrap()]);
        }
        assert!(s.pop(None).is_none());
    }
    #[test]
    fn sink_expiration_uses_queue_age_and_skips_to_fresh_packets() {
        let s = Sink::default();
        let f = Message::new(43, vec![1]);
        let p = packet(1, 0, false, -3600., &[1]).unwrap();
        s.push(1, &f, p.clone());
        s.state.lock().unwrap().pending.front_mut().unwrap().3 =
            Instant::now() - Duration::from_secs(1);
        // Pop skips expired entries rather than losing the notification for the fresh tail.
        s.state
            .lock()
            .unwrap()
            .pending
            .push_back((1, f.clone(), p.clone(), Instant::now()));
        assert_eq!(s.pop(None).unwrap(), vec![f.clone(), p.clone()]);
        s.push(1, &f, p.clone());
        s.state.lock().unwrap().pending.front_mut().unwrap().3 =
            Instant::now() - Duration::from_secs(1);
        s.push(1, &f, p.clone());
        assert_eq!(s.state.lock().unwrap().pending.len(), 1);
        assert_eq!(s.pop(None).unwrap(), vec![f, p]);
    }
    #[test]
    fn send_policy_and_capabilities() {
        for enabled in [false, true] {
            for streaming in [false, true] {
                for listeners in [false, true] {
                    for shutdown in [false, true] {
                        assert_eq!(
                            should_send(enabled, streaming, listeners, shutdown),
                            enabled && streaming && listeners && !shutdown
                        );
                    }
                }
            }
        }
        assert!(!supported(None));
        assert!(!supported(Some(&["aac-lc".into()])));
        assert!(supported(Some(&["unknown".into(), "aac-eld".into()])));
    }
    #[test]
    fn conversion_clips_and_handles_nonfinite_samples() {
        assert_eq!(
            [-2., -1., -0.5, 0., 0.5, 1., 2., f32::NAN, f32::INFINITY].map(s16),
            [-32768, -32768, -16384, 0, 16384, 32767, 32767, 0, 32767]
        );
    }
    #[test]
    fn packetizer_anchors_priming_gaps_and_silence() {
        let mut p = Packetizer::new(480, 240);
        assert!(p.push(&vec![1.; 400], 10.).is_empty());
        let b = p.push(&vec![0.; 560], 10. + 200. / 48000.);
        assert_eq!(b.len(), 1);
        assert!(b[0].segment);
        assert!((b[0].time - 9.995).abs() < 1e-9);
        assert!(p.push(&vec![1.; 100], 10.010).is_empty());
        let b = p.push(&vec![0.; 960], 11.);
        assert!(b[0].segment);
        assert_eq!(b[0].samples, vec![0; 960]);
        assert!((b[0].time - 10.995).abs() < 1e-9);
        let b = p.push(&vec![0.; 960], 11.010);
        assert!(!b[0].segment);
        assert_eq!(Packetizer::packet_size(1024), 512);
        assert_eq!(Packetizer::packet_size(480), 480);
    }
    #[test]
    fn resampler_chunk_independence_rate_energy_and_gap() {
        for rate in [44100, 48000, 96000] {
            let input: Vec<f32> = (0..rate / 5)
                .flat_map(|i| {
                    let v = (i as f64 * 1000. * std::f64::consts::TAU / rate as f64).sin() as f32;
                    [v, v]
                })
                .collect();
            let (whole, _, _) = Resampler::new(rate).unwrap().push(&input, 10.);
            let mut r = Resampler::new(rate).unwrap();
            let mut pieces = vec![];
            for (i, chunk) in input.chunks(274).enumerate() {
                let (p, stamp, _) = r.push(chunk, 10. + i as f64 * 137. / rate as f64);
                assert!((stamp - (10. + pieces.len() as f64 / 2. / 48000.)).abs() < 1e-8);
                pieces.extend(p);
            }
            assert_eq!(whole, pieces);
            assert!((whole.len() as i32 / 2 - 9600).abs() <= 96);
            let crossings = whole
                .chunks_exact(2)
                .map(|c| c[0])
                .collect::<Vec<_>>()
                .windows(2)
                .filter(|w| w[0] <= 0. && w[1] > 0.)
                .count();
            let frequency = crossings as f64 * 48000. / (whole.len() / 2) as f64;
            assert!((frequency - 1000.).abs() < 6.);
            let energy = whole.iter().map(|v| v * v).sum::<f32>() / whole.len() as f32;
            assert!((energy - 0.5).abs() < 0.02);
            let (silence, t, reset) = r.push(&vec![0.; 1024], 20.);
            assert_eq!(t, 20.);
            assert!(reset);
            assert!(silence.iter().all(|v| *v == 0.));
        }
    }
    #[test]
    fn resampler_tracks_capture_clock_skew_and_bounds_anchor_history() {
        for rate in [44100, 96000] {
            let mut r = Resampler::new(rate).unwrap();
            let frames = rate / 100;
            let chunk = vec![0.; frames as usize * 2];
            let mut output = 0;
            for i in 0..200 {
                let time = 10. + i as f64 * frames as f64 / rate as f64 * 1.0001;
                let (samples, stamp, reset) = r.push(&chunk, time);
                assert_eq!(reset, i == 0);
                let expected = 10. + output as f64 / RATE as f64 * 1.0001;
                assert!(
                    (stamp - expected).abs() < 0.000002,
                    "{rate}: {stamp} vs {expected}"
                );
                output += samples.len() / 2;
                assert!(r.anchors.len() <= 3);
            }
        }
    }
    #[test]
    fn resampler_reset_discards_packetizer_partial_even_inside_its_tolerance() {
        let mut r = Resampler::new(96000).unwrap();
        let mut p = Packetizer::new(480, 240);
        let (samples, time, reset) = r.push(&vec![0.; 3840], 10.);
        assert!(reset);
        p.reset();
        assert!(p.push(&samples, time)[0].segment);
        let (samples, time, reset) = r.push(&vec![0.; 1920], 10.01749);
        assert!(reset);
        assert!(
            (time - p.expected.unwrap()).abs() < 0.25 * (samples.len() / 2) as f64 / RATE as f64
        );
        p.reset(); // Same propagation as Pipeline::take, before even an empty output is skipped.
        assert!(p.push(&samples, time).is_empty());
        let (samples, time, reset) = r.push(&vec![0.; 1920], 10.02749);
        assert!(!reset);
        let blocks = p.push(&samples, time);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].segment);
        assert!((blocks[0].time - 10.01249).abs() < 1e-9);
        r.reset();
        let (samples, _, reset) = r.push(&[0.; 8], 20.);
        assert!(samples.is_empty());
        assert!(reset);
        let mut passthrough = Resampler::new(RATE).unwrap();
        assert!(passthrough.push(&[0.; 960], 10.).2);
        assert!(!passthrough.push(&[0.; 960], 10.010).2);
        passthrough.reset();
        assert!(passthrough.push(&[0.; 960], 10.020).2);
    }
    #[test]
    fn capture_timestamp_errors_advance_bursts_and_reanchor_after_discontinuities() {
        let mut t = CaptureTimes::default();
        assert_eq!(t.next(480, RATE, None, 10., false), 9.990);
        assert!((t.next(480, RATE, None, 10., false) - 10.).abs() < 1e-9);
        assert!((t.next(480, RATE, Some(0.), 10., false) - 10.010).abs() < 1e-9);
        assert!((t.next(480, RATE, Some(f64::NAN), 10., false) - 10.020).abs() < 1e-9);
        assert_eq!(t.next(480, RATE, None, 10., true), 9.990);
        assert_eq!(t.next(480, RATE, Some(19.5), 20., false), 19.5);
        assert_eq!(t.next(480, RATE, None, 30., false), 29.990);
    }
}

#[derive(Clone, Copy, Debug)]
pub enum PcmSample {
    Float32,
    S16,
    S24,
    S32,
}
impl PcmSample {
    pub fn bytes(self) -> usize {
        match self {
            Self::Float32 | Self::S32 => 4,
            Self::S16 => 2,
            Self::S24 => 3,
        }
    }
    fn read(self, b: &[u8]) -> f32 {
        let value = match self {
            Self::Float32 => f32::from_le_bytes(b[..4].try_into().unwrap()),
            Self::S16 => i16::from_le_bytes(b[..2].try_into().unwrap()) as f32 / 32768.,
            Self::S24 => ((i32::from_le_bytes([b[0], b[1], b[2], 0]) << 8) >> 8) as f32 / 8388608.,
            Self::S32 => i32::from_le_bytes(b[..4].try_into().unwrap()) as f32 / 2147483648.,
        };
        if value.is_finite() { value } else { 0. }
    }
}
/// Same channel rule as Swift PCMLayout.stereo: duplicate mono, take the first two of multichannel.
pub fn stereo(bytes: &[u8], sample: PcmSample, channels: usize, align: usize) -> Result<Vec<f32>> {
    ensure!(
        channels > 0
            && channels <= 32
            && align >= sample.bytes() * channels
            && bytes.len().is_multiple_of(align),
        "invalid PCM layout"
    );
    let mut output = Vec::with_capacity(bytes.len() / align * 2);
    for frame in bytes.chunks_exact(align) {
        let l = sample.read(frame);
        let r = if channels == 1 {
            l
        } else {
            sample.read(&frame[sample.bytes()..])
        };
        output.extend([l, r]);
    }
    Ok(output)
}

#[cfg(test)]
mod pcm_tests {
    use super::*;
    #[test]
    fn native_pcm_layouts_mono_stereo_multichannel() {
        let mono = [-32768i16, 0, 16384]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>();
        assert_eq!(
            stereo(&mono, PcmSample::S16, 1, 2).unwrap(),
            [-1., -1., 0., 0., 0.5, 0.5]
        );
        assert_eq!(
            stereo(&[0, 0, 128, 0, 0, 64], PcmSample::S24, 2, 6).unwrap(),
            [-1., 0.5]
        );
        let pcm = [i32::MIN, 1073741824, 1234]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>();
        assert_eq!(stereo(&pcm, PcmSample::S32, 3, 12).unwrap(), [-1., 0.5]);
        let float = [f32::NAN, 0.25]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>();
        assert_eq!(
            stereo(&float, PcmSample::Float32, 2, 8).unwrap(),
            [0., 0.25]
        );
        assert!(stereo(&[0], PcmSample::S16, 1, 2).is_err());
        assert!(stereo(&[], PcmSample::S16, 0, 0).is_err());
    }
}
