//! Deterministic offline experiment using the production jitter buffer and the
//! worker's 5ms tick / three-frame drain. No audio, devices, network or user data.
//! The age metric ends at jitter output: it is NOT acoustic end-to-end latency.
use anyhow::{ensure, Result};
use serde_json::json;
use std::time::{Duration, Instant};
use tailsync_audio::{
    jitter::{JitterBuffer, JitterBufferConfig},
    wire::Packet,
    FRAME,
};

const FRAMES: u64 = 12_000;
const DURATION_MS: u64 = FRAMES * 10;

#[derive(Clone, Copy)]
enum Scenario {
    Clean,
    Tail20,
    Tail40,
    Tail70,
    Loss,
    Scheduler,
}
impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Self::Clean => "clean_0_to_4ms_variation",
            Self::Tail20 => "three_packet_tail_plus_20ms_every_second",
            Self::Tail40 => "three_packet_tail_plus_40ms_every_second",
            Self::Tail70 => "three_packet_tail_plus_70ms_every_second",
            Self::Loss => "one_percent_actual_loss",
            Self::Scheduler => "worker_stall_35ms_every_second",
        }
    }
    fn dropped(self, seq: u64) -> bool {
        matches!(self, Self::Loss) && seq % 100 == 50
    }
    fn arrival_ms(self, seq: u64) -> u64 {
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
        seq * 10 + 6 + seq * 17 % 5 + tail
    }
    fn stalled(self, time_ms: u64) -> bool {
        matches!(self, Self::Scheduler)
            && (1000..DURATION_MS - 1000).contains(&time_ms)
            && (500..535).contains(&(time_ms % 1000))
    }
}

fn percentile(values: &mut [f64], percentile: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    values[((values.len() as f64 * percentile).ceil() as usize).saturating_sub(1)]
}

fn simulate(scenario: Scenario, startup_frames: usize) -> Result<serde_json::Value> {
    let capacity_frames = 8.max(startup_frames + 5);
    let mut jitter =
        JitterBuffer::with_config(JitterBufferConfig::new(startup_frames, capacity_frames)?);
    let base = Instant::now();
    let mut arrivals: Vec<_> = (0..FRAMES)
        .filter(|seq| !scenario.dropped(*seq))
        .map(|seq| (scenario.arrival_ms(seq), seq))
        .collect();
    arrivals.sort_unstable();
    let mut arrived = 0;
    let mut consumed = 0;
    let mut ages = Vec::new();
    let mut max_queue = 0;
    let mut missing = 0;
    let mut max_missing_run = 0;
    let mut missing_run = 0;
    let mut previous_stall = false;
    for time_ms in 0..DURATION_MS + 1000 {
        if scenario.stalled(time_ms) {
            previous_stall = true;
            continue;
        }
        let now = base + Duration::from_millis(time_ms);
        // During worker starvation datagrams also wait. On recovery this model
        // drains arrivals before playout (optimistic ordering, not Tokio fairness).
        while arrived < arrivals.len() && arrivals[arrived].0 <= time_ms {
            let (_, sequence) = arrivals[arrived];
            jitter.insert(
                Packet {
                    session: [1; 16],
                    sequence,
                    timestamp: sequence * FRAME as u64,
                    payload: vec![1],
                },
                now,
            );
            arrived += 1;
            max_queue = max_queue.max(jitter.stats.queue_frames);
        }
        if time_ms % 5 == 0 || previous_stall {
            previous_stall = false;
            for _ in 0..3 {
                if consumed >= FRAMES {
                    break;
                }
                let Some(playout) = jitter.pop(now) else {
                    break;
                };
                consumed += playout.skipped_frames + 1;
                if let Some(packet) = playout.packet {
                    ages.push((time_ms - packet.sequence * 10) as f64);
                    missing_run = 0;
                } else {
                    missing += 1;
                    missing_run += 1;
                    max_missing_run = max_missing_run.max(missing_run);
                }
            }
        }
        if consumed >= FRAMES {
            break;
        }
    }
    ensure!(consumed == FRAMES, "incomplete simulation");
    ensure!(jitter.stats.resyncs == 0, "unmodelled resync in sweep");
    let p50 = percentile(&mut ages, 0.50);
    let p95 = percentile(&mut ages, 0.95);
    let p99 = percentile(&mut ages, 0.99);
    Ok(json!({
        "scenario": scenario.name(),
        "startup_ms": startup_frames * 10,
        "capacity_frames": capacity_frames,
        "source_frames": FRAMES,
        "injected_network_drops": FRAMES - arrivals.len() as u64,
        "missing_at_playout": missing,
        "missing_percent": missing as f64 / FRAMES as f64 * 100.,
        "max_consecutive_missing_ms": max_missing_run * 10,
        "scheduler_skipped": jitter.stats.scheduler_skipped,
        "rejected_old_arrivals": jitter.stats.late - jitter.stats.scheduler_skipped,
        "max_queue_frames": max_queue,
        "resyncs": jitter.stats.resyncs,
        "generated_to_jitter_output_ms_delivered_only": {"p50":p50,"p95":p95,"p99":p99},
    }))
}

fn main() -> Result<()> {
    let mut results = Vec::new();
    for scenario in [
        Scenario::Clean,
        Scenario::Tail20,
        Scenario::Tail40,
        Scenario::Tail70,
        Scenario::Loss,
        Scenario::Scheduler,
    ] {
        for startup_frames in [1, 2, 3, 4, 6, 8, 10, 12] {
            results.push(simulate(scenario, startup_frames)?);
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "kind":"synthetic_jitter_buffer_sweep_not_live_network_or_acoustic_latency",
            "duration_seconds_per_case": DURATION_MS / 1000,
            "tick_ms":5,
            "max_drain_frames_per_tick":3,
            "base_one_way_delay_ms":6,
            "limitations":[
                "Same synthetic arrivals per profile; no campus network capture.",
                "No capture, codec, resampler, PCM ring, native callbacks, hardware or Bluetooth.",
                "Ages use one synthetic clock and only delivered packets; read missing/skips alongside them.",
                "Worker recovery drains arrivals before playout; native underruns are not modelled.",
                "Queue bounds grow with startup; this is not an isolated startup-only comparison."
            ],
            "results": results,
        }))?
    );
    Ok(())
}
