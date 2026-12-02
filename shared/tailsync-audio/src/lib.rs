//! Isolated LAN audio subsystem. No clipboard, discovery, identity store or UI dependencies.
pub mod codec;
pub mod ipc;
pub mod jitter;
pub mod lan;
pub mod media;
pub mod pcm;
pub mod profile;
pub mod quality;
pub mod transport;
pub mod wire;
pub mod worker;

pub const RATE: usize = 48_000;
pub const CHANNELS: usize = 2;
pub const FRAME: usize = 480;
pub const SAMPLES: usize = FRAME * CHANNELS;
pub const MAX_DATAGRAM: usize = 1100;
pub const PCM_CAPACITY: usize = SAMPLES * 8;
pub mod incident;
