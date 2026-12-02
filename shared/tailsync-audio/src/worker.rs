//! Private bounded JSON IPC. Keys stay in the worker; descriptors contain only
//! public certificates or ephemeral Iroh endpoint IDs.
use crate::{
    media::{MediaPath, MediaPeer},
    quality::QualityReport,
};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Send,
    Receive,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Probe,
    Audio,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Input {
    Prepare {
        path: MediaPath,
        role: Role,
    },
    SelectOutput {
        uid: String,
    },
    Authorize {
        session: [u8; 16],
        remote: MediaPeer,
        purpose: Purpose,
        profile: crate::profile::PlaybackProfile,
        initial_volume: f32,
        #[serde(default)]
        fast_start: bool,
    },
    Start {
        session: [u8; 16],
    },
    Volume {
        value: f32,
    },
    KeepAlive,
    Stop,
}
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Output {
    OutputSelected,
    Prepared {
        endpoint: MediaPeer,
        #[serde(default)]
        protocol: u16,
        #[serde(default)]
        profile_version: u8,
    },
    Configured,
    Measured {
        report: QualityReport,
        transport: String,
        #[serde(default)]
        setup: Option<crate::media::ConnectionSetup>,
    },
    Active {
        profile: crate::profile::PlaybackProfile,
    },
    Stats {
        stats: crate::jitter::Stats,
        #[serde(default)]
        health: Option<crate::incident::Health>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route_events: Option<Box<crate::incident::RouteTrace>>,
    },
    Stopped {
        reason: String,
        #[serde(default)]
        setup: Option<crate::media::ConnectionSetup>,
        #[serde(default, skip_serializing_if = "crate::incident::RouteTrace::is_empty")]
        route_events: crate::incident::RouteTrace,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::incident::{RouteEvent, RouteKind, RouteTrace, RouteTransition};

    #[derive(Deserialize)]
    #[serde(tag = "event", rename_all = "snake_case")]
    enum OldOutput {
        Stopped { reason: String },
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    enum Protocol4Transition {
        Paused,
        Resumed,
        TimedOut,
    }

    #[derive(Deserialize)]
    struct Protocol4RouteEvent {
        transition: Protocol4Transition,
    }

    #[derive(Deserialize)]
    #[serde(tag = "event", rename_all = "snake_case")]
    enum Protocol4Output {
        Stats {
            route_events: Vec<Protocol4RouteEvent>,
        },
    }

    #[test]
    fn route_stats_remain_readable_by_a_protocol_4_host_with_typed_events() {
        let mut trace = RouteTrace::default();
        for transition in [
            RouteTransition::Paused,
            RouteTransition::Resumed,
            RouteTransition::TimedOut,
        ] {
            trace.push(RouteEvent {
                elapsed_ms: 1000,
                transition,
                expected: RouteKind::IrohDirect,
                observed: RouteKind::IrohRelay,
                matches_expected: transition == RouteTransition::Resumed,
                paused_ms: 100,
            });
        }
        let payload = serde_json::to_vec(&Output::Stats {
            stats: crate::jitter::Stats::default(),
            health: None,
            route_events: Some(Box::new(trace)),
        })
        .unwrap();
        let Protocol4Output::Stats { route_events } = serde_json::from_slice(&payload).unwrap();
        assert_eq!(
            route_events
                .into_iter()
                .map(|event| event.transition)
                .collect::<Vec<_>>(),
            [
                Protocol4Transition::Paused,
                Protocol4Transition::Resumed,
                Protocol4Transition::TimedOut,
            ]
        );
    }

    #[test]
    fn route_evidence_keeps_terminal_ipc_compatible_in_both_directions() {
        let old = serde_json::json!({"event":"stopped","reason":"legacy"});
        let Output::Stopped { route_events, .. } = serde_json::from_value(old).unwrap() else {
            panic!("expected stopped");
        };
        assert!(route_events.is_empty());

        let mut route_events = RouteTrace::default();
        route_events.push(RouteEvent {
            elapsed_ms: 1500,
            transition: RouteTransition::TimedOut,
            expected: RouteKind::IrohDirect,
            observed: RouteKind::IrohPending,
            matches_expected: false,
            paused_ms: 1000,
        });
        let current = serde_json::to_value(Output::Stopped {
            reason: "audio media path changed".into(),
            setup: None,
            route_events,
        })
        .unwrap();
        let OldOutput::Stopped { reason } = serde_json::from_value(current).unwrap();
        assert_eq!(reason, "audio media path changed");
    }
}
