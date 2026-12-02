//! Deterministic count/queue model with real Opus/Sinc processing. No device or
//! network is opened. Wall clock is synthetic; signal age is not acoustic delay.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, VecDeque},
    time::{Duration, Instant},
};
use tailsync_audio::{
    codec::{OpusEncoder, PlayoutDecoder},
    jitter::{JitterBuffer, JitterBufferConfig, Stats},
    pcm::playback_readable,
    wire::Packet,
    CHANNELS, FRAME, PCM_CAPACITY, RATE, SAMPLES,
};
const MS: u64 = 1_000_000;
const NEVER: u64 = u64::MAX / 4;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    Clean,
    Tail20,
    Tail40,
    Tail70,
    Loss1,
    Burst2,
    Burst3,
    Burst5,
    ReorderDuplicate,
    Stall25,
    Stall35,
    Stall100,
    TransportStall100,
    StartupBacklog,
    DeviceRecovery,
    Break1200,
    Break3500,
}
impl Scenario {
    pub const ALL: [Self; 17] = [
        Self::Clean,
        Self::Tail20,
        Self::Tail40,
        Self::Tail70,
        Self::Loss1,
        Self::Burst2,
        Self::Burst3,
        Self::Burst5,
        Self::ReorderDuplicate,
        Self::Stall25,
        Self::Stall35,
        Self::Stall100,
        Self::TransportStall100,
        Self::StartupBacklog,
        Self::DeviceRecovery,
        Self::Break1200,
        Self::Break3500,
    ];
    fn worker_blocked(self, ns: u64) -> bool {
        let ms = ns / MS;
        let stall = match self {
            Self::Stall25 => 25,
            Self::Stall35 => 35,
            Self::Stall100 => 100,
            _ => 0,
        };
        (ms >= 1000 && (500..500 + stall).contains(&(ms % 1000)))
            || (self == Self::StartupBacklog && ms < 400)
    }
    fn dropped(self, seq: u64, generated_ns: u64) -> bool {
        let n = match self {
            Self::Loss1 => 1,
            Self::Burst2 => 2,
            Self::Burst3 => 3,
            Self::Burst5 => 5,
            _ => 0,
        };
        (50..50 + n).contains(&(seq % 100))
            || (self == Self::Break1200 && (3000..4200).contains(&(generated_ns / MS)))
            || (self == Self::Break3500 && (3000..6500).contains(&(generated_ns / MS)))
    }
    fn delay_ns(self, seq: u64) -> u64 {
        let tail = if (50..53).contains(&(seq % 100)) {
            match self {
                Self::Tail20 => 20,
                Self::Tail40 => 40,
                Self::Tail70 => 70,
                _ => 0,
            }
        } else {
            0
        };
        (6 + seq * 17 % 5
            + tail
            + if self == Self::ReorderDuplicate && seq % 37 == 10 {
                25
            } else {
                0
            })
            * MS
    }
    fn recovering(self, ns: u64) -> bool {
        self == Self::DeviceRecovery && (3000..3080).contains(&(ns / MS))
    }
    fn epoch(self, ns: u64) -> u64 {
        u64::from(self == Self::DeviceRecovery && ns >= 3080 * MS)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    pub label: String,
    pub scenario: Scenario,
    pub seconds: u64,
    pub wait_ms: usize,
    pub jitter_capacity_frames: usize,
    pub pcm_target_ms: usize,
    pub prime_ms: Option<usize>,
    pub callback_device_frames: usize,
    pub device_rate: usize,
    pub callback_phase_us: u64,
    pub source_ppm: i32,
    pub device_ppm: i32,
    pub receive_before_tick: bool,
    pub send_buffer_bytes: usize,
    pub receive_buffer_bytes: usize,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            label: "baseline".into(),
            scenario: Scenario::Clean,
            seconds: 12,
            wait_ms: 30,
            jitter_capacity_frames: 8,
            pcm_target_ms: 20,
            prime_ms: Some(30),
            callback_device_frames: 480,
            device_rate: 48000,
            callback_phase_us: 0,
            source_ppm: 0,
            device_ppm: 0,
            receive_before_tick: true,
            send_buffer_bytes: 2400,
            receive_buffer_bytes: 9600,
        }
    }
}
#[derive(Default, Serialize)]
pub struct Counters {
    pub source_packets: u64,
    pub injected_missing: u64,
    pub send_oldest_evicted: u64,
    pub receive_oldest_evicted: u64,
    pub max_send_bytes: usize,
    pub max_receive_bytes: usize,
    pub max_jitter_frames: usize,
    pub max_pcm_frames: usize,
    pub native_underrun_callbacks: u64,
    pub native_missing_frames: u64,
    pub steady_underrun_callbacks: u64,
    pub startup_silence_callbacks: u64,
    pub first_consumption_ns: Option<u64>,
    pub first_source_age_ms: Option<f64>,
    pub pcm_capacity_violations: u64,
    pub stale_device_pcm_frames: u64,
    pub callback_generation_clears: u64,
    pub worker_device_resets: u64,
    pub decoder_bound_violations: u64,
    pub pcm_room_deferrals: u64,
    pub longest_missing_frames: usize,
    pub skipped_frames: u64,
    pub output_frames: u64,
}
#[derive(Serialize)]
pub struct ResultRow {
    pub config: Config,
    pub status: String,
    pub stop_reason: String,
    pub prime_frames: usize,
    pub max_callback_app_frames: usize,
    pub sinc_max_output_frames: usize,
    pub counters: Counters,
    pub jitter: Stats,
    pub source_frame_age_at_callback_ms: Option<Distribution>,
    pub pcm_mean_ms: f64,
    pub pcm_tail_slope_ms_per_second: Option<f64>,
    pub healthy_clean_in_declared_window: bool,
    pub traces: Vec<Trace>,
}
#[derive(Serialize)]
pub struct Distribution {
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}
#[derive(Serialize)]
pub struct Trace {
    pub second: u64,
    pub pcm_mean_ms: f64,
    pub jitter_frames: usize,
    pub native_underruns: u64,
}
#[derive(Clone)]
struct Span {
    frames: usize,
    source_ns: Option<u64>,
    epoch: u64,
}
fn distribution(mut a: Vec<f64>) -> Option<Distribution> {
    if a.is_empty() {
        return None;
    }
    a.sort_by(f64::total_cmp);
    let p = |q: f64| a[((a.len() - 1) as f64 * q).round() as usize];
    Some(Distribution {
        p50: p(0.5),
        p95: p(0.95),
        p99: p(0.99),
        max: *a.last().unwrap(),
    })
}
fn generation_ns(seq: u64, ppm: i32) -> u64 {
    (seq as f64 * 10_000_000. / (1. + ppm as f64 / 1e6)).round() as u64
}
fn callback_ns(index: u64, c: &Config) -> u64 {
    c.callback_phase_us * 1000
        + (index as f64 * c.callback_device_frames as f64
            / c.device_rate as f64
            / (1. + c.device_ppm as f64 / 1e6)
            * 1e9)
            .round() as u64
}
fn packet(seq: u64, payload: &[u8]) -> Packet {
    Packet {
        session: [1; 16],
        sequence: seq,
        timestamp: seq * FRAME as u64,
        payload: payload.to_vec(),
    }
}

pub fn simulate(c: Config) -> Result<ResultRow> {
    ensure!((2..=1800).contains(&c.seconds), "duration 2..1800 seconds");
    ensure!(c.wait_ms.is_multiple_of(10), "wait must be a 10ms multiple");
    ensure!(
        matches!(c.device_rate, 44100 | 48000 | 96000),
        "device rate unsupported by model"
    );
    ensure!(
        (16..=8192).contains(&c.callback_device_frames),
        "callback bounds"
    );
    ensure!(
        c.source_ppm.abs() <= 1000 && c.device_ppm.abs() <= 1000,
        "clock bounds"
    );
    const DATAGRAM_CHARGE: usize = 280 + 32; // representative payload + Bytes/Datagram object; declared assumption
    ensure!(
        c.send_buffer_bytes >= DATAGRAM_CHARGE && c.receive_buffer_bytes >= DATAGRAM_CHARGE,
        "transport capacity below one charged datagram"
    );
    let mut jitter = JitterBuffer::with_config(JitterBufferConfig::new(
        c.wait_ms / 10,
        c.jitter_capacity_frames,
    )?);
    let mut decoder = PlayoutDecoder::with_pcm_target_frames(c.pcm_target_ms * RATE / 1000)?;
    let max_output = decoder.max_output_samples() / CHANNELS;
    let max_callback = (c.callback_device_frames * RATE).div_ceil(c.device_rate);
    let prime = c
        .prime_ms
        .map(|ms| ms * RATE / 1000)
        .unwrap_or((c.pcm_target_ms * RATE / 1000).max(max_callback + FRAME));
    ensure!(
        prime <= PCM_CAPACITY / CHANNELS && max_callback <= PCM_CAPACITY / CHANNELS,
        "callback/prime cannot fit the 80ms app ring"
    );
    let payload = OpusEncoder::new()?.encode(&[0.; SAMPLES])?;
    let base = Instant::now();
    let end = c.seconds * 1_000_000_000;
    let mut counters = Counters::default();
    let mut spans: VecDeque<Span> = VecDeque::new();
    let mut pcm_frames = 0;
    let mut outgoing: VecDeque<u64> = VecDeque::new();
    let mut incoming: VecDeque<u64> = VecDeque::new();
    let mut flight: BinaryHeap<Reverse<(u64, u64)>> = BinaryHeap::new();
    let (mut seq, mut callback_index, mut tick) = (0, 0, 0);
    let mut next_send = NEVER;
    let mut primed = false;
    let (mut callback_epoch, mut worker_epoch) = (0, 0);
    let mut last_accepted = 0;
    let mut first_accepted = false;
    let mut ages = Vec::new();
    let mut missing_run = 0;
    let mut traces = Vec::new();
    let (mut sum_pcm, mut observations, mut second_sum, mut second_n) = (0., 0, 0., 0);
    let mut last_second = 0;
    let mut stop = "planned_stop".to_string();
    loop {
        let next_generation = generation_ns(seq, c.source_ppm);
        let next_callback = callback_ns(callback_index, &c);
        let next_arrival = flight.peek().map_or(NEVER, |Reverse((at, _))| *at);
        let now_ns = next_generation
            .min(next_callback)
            .min(tick)
            .min(next_send)
            .min(next_arrival);
        if now_ns >= end {
            break;
        }
        let now = base + Duration::from_nanos(now_ns);
        if now_ns == next_generation {
            counters.source_packets += 1;
            if c.scenario.dropped(seq, now_ns) {
                counters.injected_missing += 1;
            } else {
                while (outgoing.len() + 1) * DATAGRAM_CHARGE > c.send_buffer_bytes {
                    outgoing.pop_front();
                    counters.send_oldest_evicted += 1;
                }
                outgoing.push_back(seq);
                counters.max_send_bytes = counters
                    .max_send_bytes
                    .max(outgoing.len() * DATAGRAM_CHARGE);
                if next_send == NEVER {
                    next_send = now_ns;
                }
            }
            seq += 1;
        }
        if now_ns == next_send {
            if c.scenario == Scenario::TransportStall100
                && (500..600).contains(&(now_ns / MS % 1000))
            {
                next_send = (now_ns / MS / 1000 * 1000 + 600) * MS;
            } else if let Some(s) = outgoing.pop_front() {
                // Finite link service, explicit 2Mbit/s. This is not QUIC congestion simulation.
                let departure = now_ns + 1_120_000;
                flight.push(Reverse((departure + c.scenario.delay_ns(s), s)));
                if c.scenario == Scenario::ReorderDuplicate && s % 53 == 20 {
                    flight.push(Reverse((departure + c.scenario.delay_ns(s) + 3 * MS, s)));
                }
                next_send = if outgoing.is_empty() {
                    NEVER
                } else {
                    departure
                };
            } else {
                next_send = NEVER;
            }
        }
        while flight.peek().is_some_and(|Reverse((at, _))| *at <= now_ns) {
            let Reverse((_, s)) = flight.pop().unwrap();
            while (incoming.len() + 1) * DATAGRAM_CHARGE > c.receive_buffer_bytes {
                incoming.pop_front();
                counters.receive_oldest_evicted += 1;
            }
            incoming.push_back(s);
            counters.max_receive_bytes = counters
                .max_receive_bytes
                .max(incoming.len() * DATAGRAM_CHARGE);
        }
        let blocked = c.scenario.worker_blocked(now_ns);
        let mut receive = |jitter: &mut JitterBuffer| {
            while let Some(s) = incoming.pop_front() {
                if jitter.insert(packet(s, &payload), now) {
                    last_accepted = now_ns;
                    first_accepted = true;
                }
                counters.max_jitter_frames =
                    counters.max_jitter_frames.max(jitter.stats.queue_frames);
            }
        };
        if !blocked && (c.receive_before_tick || now_ns != tick) {
            receive(&mut jitter);
        }
        if now_ns == next_callback {
            callback_index += 1;
            if !c.scenario.recovering(now_ns) {
                let epoch = c.scenario.epoch(now_ns);
                if epoch != callback_epoch {
                    spans.clear();
                    pcm_frames = 0;
                    primed = false;
                    callback_epoch = epoch;
                    counters.callback_generation_clears += 1;
                }
                // Translate physical device frames to the fixed 48kHz app ring.
                let before =
                    ((callback_index - 1) as u128 * c.callback_device_frames as u128 * RATE as u128
                        / c.device_rate as u128) as usize;
                let after =
                    (callback_index as u128 * c.callback_device_frames as u128 * RATE as u128
                        / c.device_rate as u128) as usize;
                let requested = after - before;
                if let Some(samples) = playback_readable(
                    pcm_frames * CHANNELS,
                    requested * CHANNELS,
                    prime * CHANNELS,
                    &mut primed,
                ) {
                    let readable = samples / CHANNELS;
                    if counters.first_consumption_ns.is_none() {
                        counters.first_consumption_ns = Some(now_ns);
                    }
                    let mut remaining = readable;
                    while remaining > 0 {
                        let front = spans.front_mut().unwrap();
                        let count = remaining.min(front.frames);
                        if front.epoch != callback_epoch {
                            counters.stale_device_pcm_frames += count as u64;
                        }
                        if let Some(source) = front.source_ns {
                            let age = (now_ns.saturating_sub(source)) as f64 / 1e6;
                            counters.first_source_age_ms.get_or_insert(age);
                            if now_ns >= 2_000 * MS {
                                ages.push(age);
                            }
                        }
                        front.frames -= count;
                        remaining -= count;
                        if front.frames == 0 {
                            spans.pop_front();
                        }
                    }
                    pcm_frames -= readable;
                    counters.output_frames += readable as u64;
                    let missing = requested - readable;
                    if readable > 0 {
                        missing_run = 0;
                    }
                    if missing > 0 {
                        counters.native_underrun_callbacks += 1;
                        counters.native_missing_frames += missing as u64;
                        missing_run += missing;
                        counters.longest_missing_frames =
                            counters.longest_missing_frames.max(missing_run);
                        if now_ns >= 2_000 * MS {
                            counters.steady_underrun_callbacks += 1;
                        }
                    } else {
                        missing_run = 0;
                    }
                } else {
                    counters.startup_silence_callbacks += 1;
                }
            }
        }
        if now_ns == tick {
            tick += 5 * MS;
            if !blocked {
                let epoch = c.scenario.epoch(now_ns);
                if epoch != worker_epoch {
                    jitter.reset_for_device_change();
                    decoder =
                        PlayoutDecoder::with_pcm_target_frames(c.pcm_target_ms * RATE / 1000)?;
                    worker_epoch = epoch;
                    counters.worker_device_resets += 1;
                }
                if first_accepted && now_ns.saturating_sub(last_accepted) >= 3000 * MS {
                    stop = "network_interrupted".into();
                    break;
                }
                if !c.scenario.recovering(now_ns) {
                    for _ in 0..3 {
                        if PCM_CAPACITY / CHANNELS - pcm_frames < max_output {
                            counters.pcm_room_deferrals += 1;
                            break;
                        }
                        let Some(play) =
                            jitter.pop_with_playback_headroom(now, pcm_frames, max_callback)
                        else {
                            break;
                        };
                        let source = play
                            .packet
                            .as_ref()
                            .map(|p| generation_ns(p.sequence, c.source_ppm));
                        counters.skipped_frames += play.skipped_frames;
                        let output = decoder.render(play, pcm_frames, &mut jitter.stats)?;
                        let n = output.len() / CHANNELS;
                        if n > max_output {
                            counters.decoder_bound_violations += 1;
                        }
                        if pcm_frames + n > PCM_CAPACITY / CHANNELS {
                            counters.pcm_capacity_violations += 1;
                        } else {
                            spans.push_back(Span {
                                frames: n,
                                source_ns: source,
                                epoch: worker_epoch,
                            });
                            pcm_frames += n;
                        }
                        counters.max_pcm_frames = counters.max_pcm_frames.max(pcm_frames);
                    }
                }
            }
            if now_ns >= 2_000 * MS {
                let ms = pcm_frames as f64 * 1000. / RATE as f64;
                sum_pcm += ms;
                observations += 1;
                second_sum += ms;
                second_n += 1;
                let second = now_ns / 1_000_000_000;
                if second != last_second && second_n > 0 {
                    traces.push(Trace {
                        second,
                        pcm_mean_ms: second_sum / second_n as f64,
                        jitter_frames: jitter.stats.queue_frames,
                        native_underruns: counters.native_underrun_callbacks,
                    });
                    last_second = second;
                    second_sum = 0.;
                    second_n = 0;
                }
            }
        }
        if !blocked && !c.receive_before_tick && now_ns == tick.saturating_sub(5 * MS) {
            while let Some(s) = incoming.pop_front() {
                if jitter.insert(packet(s, &payload), now) {
                    last_accepted = now_ns;
                    first_accepted = true;
                }
                counters.max_jitter_frames =
                    counters.max_jitter_frames.max(jitter.stats.queue_frames);
            }
        }
    }
    let tail: Vec<_> = traces
        .iter()
        .filter(|t| t.second >= c.seconds / 2)
        .collect();
    let slope = if c.seconds >= 60 && tail.len() > 5 {
        let n = tail.len() as f64;
        let sx: f64 = tail.iter().map(|t| t.second as f64).sum();
        let sy: f64 = tail.iter().map(|t| t.pcm_mean_ms).sum();
        let sxy: f64 = tail.iter().map(|t| t.second as f64 * t.pcm_mean_ms).sum();
        let sxx: f64 = tail.iter().map(|t| (t.second as f64).powi(2)).sum();
        Some((n * sxy - sx * sy) / (n * sxx - sx * sx))
    } else {
        None
    };
    let healthy = c.scenario == Scenario::Clean
        && counters.steady_underrun_callbacks == 0
        && counters.pcm_capacity_violations == 0
        && counters.stale_device_pcm_frames == 0
        && jitter.stats.lost == 0
        && jitter.stats.scheduler_skipped == 0
        && jitter.stats.resyncs == 0
        && slope.is_none_or(|s| s.abs() <= 0.05);
    Ok(ResultRow {
        config: c,
        status: "simulated".into(),
        stop_reason: stop,
        prime_frames: prime,
        max_callback_app_frames: max_callback,
        sinc_max_output_frames: max_output,
        counters,
        jitter: jitter.stats,
        source_frame_age_at_callback_ms: distribution(ages),
        pcm_mean_ms: if observations > 0 {
            sum_pcm / observations as f64
        } else {
            0.
        },
        pcm_tail_slope_ms_per_second: slope,
        healthy_clean_in_declared_window: healthy,
        traces,
    })
}
