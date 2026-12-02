//! Replay receiver metadata through the real jitter buffer. Input is JSONL,
//! uncompressed, with rx/tick events from the opt-in worker diagnostics.
//! No PCM, networking, clocks shared across devices or native audio are needed.
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{
    io::BufRead,
    time::{Duration, Instant},
};
use tailsync_audio::{
    jitter::{JitterBuffer, JitterBufferConfig},
    wire::Packet,
    FRAME,
};

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("receiver JSONL required"))?;
    let recorded_headroom = std::env::args()
        .nth(2)
        .is_some_and(|arg| arg == "--recorded-headroom");
    let mut events = Vec::new();
    for line in std::io::BufReader::new(std::fs::File::open(path)?).lines() {
        let event: Value = serde_json::from_str(&line?)?;
        if matches!(event["event"].as_str(), Some("rx" | "tick")) {
            ensure!(event["us"].as_u64().is_some(), "missing timestamp");
            events.push(event);
        }
    }
    ensure!(!events.is_empty(), "no receiver events");
    let base = Instant::now();
    let mut results = Vec::new();
    for frames in [2, 3, 6, 8] {
        let mut jitter =
            JitterBuffer::with_config(JitterBufferConfig::new(frames, 8.max(frames + 5))?);
        let mut first_play = None;
        let mut skipped_plays = Vec::new();
        for event in &events {
            let now = base + Duration::from_micros(event["us"].as_u64().unwrap());
            match event["event"].as_str() {
                Some("rx") => {
                    let sequence = event["seq"]
                        .as_u64()
                        .ok_or_else(|| anyhow::anyhow!("missing sequence"))?;
                    jitter.insert(
                        Packet {
                            session: [1; 16],
                            sequence,
                            timestamp: sequence * FRAME as u64,
                            payload: vec![1],
                        },
                        now,
                    );
                }
                Some("tick") => {
                    for _ in 0..3 {
                        let pcm_frames = if recorded_headroom {
                            event["pcm_samples"].as_u64().unwrap_or(0) as usize / 2
                        } else {
                            0
                        };
                        let Some(playout) = jitter.pop_with_playback_headroom(now, pcm_frames, 0)
                        else {
                            break;
                        };
                        if first_play.is_none() {
                            first_play = Some(
                                json!({"us":event["us"],"sequence":playout.packet.as_ref().map(|p|p.sequence)}),
                            );
                        }
                        if playout.skipped_frames > 0 && skipped_plays.len() < 16 {
                            skipped_plays.push(json!({"us":event["us"],"skipped":playout.skipped_frames,"pcm_frames":pcm_frames}));
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
        results.push(json!({"startup_ms":frames*10,"stats":jitter.stats,"first_play":first_play,"skipped_plays":skipped_plays}));
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "kind":"recorded_receiver_arrival_replay_not_audio_or_network_measurement",
            "note":"Uses diagnostic observation times; does not reproduce native output, actual executor work or subjective audibility. Default replay may differ near deadlines by logging overhead.",
            "events":events.len(),"results":results,
            "recorded_headroom":recorded_headroom,
            "headroom_note":"Recorded PCM headroom is a decision fixture, not a closed-loop native simulation. Altering jitter output would also alter real PCM occupancy."
        }))?
    );
    Ok(())
}
