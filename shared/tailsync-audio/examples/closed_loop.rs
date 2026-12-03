//! Usage: cargo run --release -p tailsync-audio --example closed_loop -- [--matrix] [--seconds N]
#[path = "support/closed_loop.rs"]
mod model;
use anyhow::{ensure, Result};
use model::{Config, Scenario};
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let seconds = args
        .iter()
        .position(|a| a == "--seconds")
        .map(|i| {
            args.get(i + 1)
                .ok_or_else(|| anyhow::anyhow!("missing seconds"))?
                .parse::<u64>()
                .map_err(anyhow::Error::from)
        })
        .transpose()?
        .unwrap_or(12);
    let mut configs = Vec::new();
    let mut excluded = Vec::new();
    if let Some(index) = args.iter().position(|a| a == "--config") {
        ensure!(
            !args.iter().any(|a| a == "--matrix"),
            "choose --config or --matrix"
        );
        let path = args
            .get(index + 1)
            .ok_or_else(|| anyhow::anyhow!("missing config path"))?;
        configs = serde_json::from_slice(&std::fs::read(path)?)?;
    } else if args.iter().any(|a| a == "--matrix") {
        for scenario in [
            Scenario::Clean,
            Scenario::Tail20,
            Scenario::Tail40,
            Scenario::Tail70,
            Scenario::Loss1,
            Scenario::Stall35,
        ] {
            for wait_ms in [10, 20, 30, 40, 60, 80, 100] {
                for capacity in [8, 12, 16] {
                    if capacity <= wait_ms / 10 {
                        excluded.push(serde_json::json!({"wait_ms":wait_ms,"capacity":capacity,"reason":"capacity must exceed startup frames"}));
                        continue;
                    }
                    configs.push(Config {
                        label: "independent_wait_capacity".into(),
                        scenario,
                        seconds,
                        wait_ms,
                        jitter_capacity_frames: capacity,
                        ..Config::default()
                    });
                }
            }
        }
        for (label, wait, capacity, target) in [
            ("baseline", 30, 8, 20),
            ("latency_candidate", 20, 8, 20),
            ("continuity_40", 40, 16, 40),
            ("continuity_60", 60, 16, 40),
            ("continuity_80", 80, 16, 40),
        ] {
            for callback in [256, 480, 512, 960, 2048] {
                for rate in [44100, 48000] {
                    for phase in [0, 2500, 4900] {
                        configs.push(Config {
                            label: format!("callback_{label}"),
                            seconds,
                            wait_ms: wait,
                            jitter_capacity_frames: capacity,
                            pcm_target_ms: target,
                            prime_ms: if label == "baseline" { Some(30) } else { None },
                            callback_device_frames: callback,
                            device_rate: rate,
                            callback_phase_us: phase,
                            receive_before_tick: phase != 2500,
                            ..Config::default()
                        });
                    }
                }
            }
        }
        for (label, wait, target) in [
            ("latency_candidate", 20, 20),
            ("continuity_40", 40, 40),
            ("continuity_80", 80, 40),
        ] {
            for ppm in [-300, -100, 0, 100, 300] {
                configs.push(Config {
                    label: format!("clock_{label}"),
                    seconds: 180,
                    wait_ms: wait,
                    jitter_capacity_frames: 16,
                    pcm_target_ms: target,
                    prime_ms: None,
                    source_ppm: ppm,
                    device_ppm: -ppm,
                    ..Config::default()
                });
            }
            for scenario in Scenario::ALL {
                if scenario == Scenario::Clean {
                    continue;
                }
                configs.push(Config {
                    label: format!("fault_{label}"),
                    scenario,
                    seconds: seconds.max(9),
                    wait_ms: wait,
                    jitter_capacity_frames: 16,
                    pcm_target_ms: target,
                    prime_ms: None,
                    ..Config::default()
                });
            }
        }
        for (label, wait, target) in [
            ("latency_candidate", 20, 20),
            ("continuity_40", 40, 40),
            ("continuity_80", 80, 40),
        ] {
            for callback in [960, 2048] {
                for rate in [44100, 48000] {
                    configs.push(Config {
                        label: format!("long_callback_{label}"),
                        seconds: 600,
                        wait_ms: wait,
                        jitter_capacity_frames: 16,
                        pcm_target_ms: target,
                        prime_ms: None,
                        callback_device_frames: callback,
                        device_rate: rate,
                        ..Config::default()
                    });
                }
            }
        }
        for (label, wait, target) in [("latency_candidate", 20, 20), ("continuity_80", 80, 40)] {
            for ppm in [-300, -100, 100, 300] {
                for source_only in [true, false] {
                    configs.push(Config {
                        label: format!("independent_clock_{label}"),
                        seconds: 180,
                        wait_ms: wait,
                        jitter_capacity_frames: 16,
                        pcm_target_ms: target,
                        prime_ms: None,
                        source_ppm: if source_only { ppm } else { 0 },
                        device_ppm: if source_only { 0 } else { ppm },
                        ..Config::default()
                    });
                }
            }
        }
        for callback in [1024, 1440, 1920] {
            for target in [20, 40] {
                configs.push(Config {
                    label: "long_callback_boundary".into(),
                    seconds: 180,
                    wait_ms: 20,
                    jitter_capacity_frames: 16,
                    pcm_target_ms: target,
                    prime_ms: None,
                    callback_device_frames: callback,
                    ..Config::default()
                });
            }
        }
        for send in [624, 2400] {
            for receive in [624, 9600] {
                for scenario in [Scenario::Stall100, Scenario::TransportStall100] {
                    configs.push(Config {
                        label: "transport_capacity_boundary".into(),
                        scenario,
                        seconds,
                        send_buffer_bytes: send,
                        receive_buffer_bytes: receive,
                        ..Config::default()
                    });
                }
            }
        }
    } else {
        configs.push(Config {
            seconds,
            ..Config::default()
        });
    }
    ensure!(!configs.is_empty(), "no configs");
    let mut rows = Vec::new();
    let n = configs.len();
    for (i, config) in configs.into_iter().enumerate() {
        rows.push(model::simulate(config)?);
        if i % 25 == 0 {
            eprintln!("closed-loop cases {}/{n}", i + 1);
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(
            &serde_json::json!({"schema":1,"kind":"offline_closed_loop_not_acoustic_measurement","assumptions":{"app_pcm_rate":48000,"channels":2,"ring_frames":3840,"worker_tick_ms":5,"max_drain":3,"datagram_charge_bytes":312,"link_bits_per_second":2000000,"transport":"bounded oldest-eviction queues; no QUIC congestion controller/OS scheduling","processing":"real production Opus/Sinc; real callback accounting; no physical driver/ADC/DAC latency","age":"chosen source-frame generation to callback consumption, approximate span labels; excludes acoustic alignment and PLC"},"cases":rows,"excluded_invalid_bounds":excluded})
        )?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_callback_has_a_long_window_failure_that_short_startup_hides() -> Result<()> {
        let short = model::simulate(Config {
            seconds: 12,
            wait_ms: 20,
            pcm_target_ms: 20,
            prime_ms: None,
            callback_device_frames: 2048,
            ..Config::default()
        })?;
        let long = model::simulate(Config {
            seconds: 120,
            wait_ms: 20,
            pcm_target_ms: 20,
            prime_ms: None,
            callback_device_frames: 2048,
            ..Config::default()
        })?;
        assert_eq!(short.counters.steady_underrun_callbacks, 0);
        assert!(long.counters.steady_underrun_callbacks > 0);
        assert!(!long.healthy_clean_in_declared_window);
        Ok(())
    }
    #[test]
    fn actual_pipeline_and_callback_cannot_invent_capacity_or_old_device_pcm() -> Result<()> {
        let clean = model::simulate(Config {
            seconds: 4,
            ..Config::default()
        })?;
        assert_eq!(clean.counters.pcm_capacity_violations, 0);
        assert_eq!(clean.counters.decoder_bound_violations, 0);
        assert!(clean.healthy_clean_in_declared_window);
        let recovery = model::simulate(Config {
            seconds: 6,
            scenario: Scenario::DeviceRecovery,
            ..Config::default()
        })?;
        assert_eq!(recovery.counters.stale_device_pcm_frames, 0);
        assert_eq!(recovery.counters.worker_device_resets, 1);
        assert_eq!(recovery.counters.callback_generation_clears, 1);
        Ok(())
    }
    #[test]
    fn independent_wait_and_capacity_do_not_recover_genuinely_missing_frames() -> Result<()> {
        let loss = model::simulate(Config {
            seconds: 4,
            scenario: Scenario::Loss1,
            wait_ms: 80,
            jitter_capacity_frames: 16,
            ..Config::default()
        })?;
        assert_eq!(loss.counters.injected_missing, 4);
        assert_eq!(loss.jitter.lost, 4);
        let short = model::simulate(Config {
            seconds: 4,
            scenario: Scenario::Tail40,
            wait_ms: 20,
            jitter_capacity_frames: 16,
            ..Config::default()
        })?;
        let long = model::simulate(Config {
            seconds: 4,
            scenario: Scenario::Tail40,
            wait_ms: 60,
            jitter_capacity_frames: 16,
            ..Config::default()
        })?;
        assert!(short.jitter.lost > long.jitter.lost);
        assert_eq!(long.jitter.lost, 0);
        Ok(())
    }
    #[test]
    fn physical_rate_uses_48k_ring_units_and_invalid_gate_is_rejected() -> Result<()> {
        let row = model::simulate(Config {
            seconds: 4,
            device_rate: 44100,
            callback_device_frames: 441,
            ..Config::default()
        })?;
        assert_eq!(row.max_callback_app_frames, 480);
        assert_eq!(row.counters.pcm_capacity_violations, 0);
        assert!(model::simulate(Config {
            prime_ms: Some(90),
            ..Config::default()
        })
        .is_err());
        Ok(())
    }
}
