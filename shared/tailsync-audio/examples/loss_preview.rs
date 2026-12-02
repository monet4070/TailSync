//! Offline quality fixture: PCM16 stereo/48k WAV -> identical encoded packets
//! with a deterministic loss mask, decoded with raw Opus PLC and bounded PLC.
//! No native capture, network, pairing or user data stores.
use anyhow::{bail, ensure, Result};
use std::{fs, path::Path};
use tailsync_audio::{
    codec::{OpusDecoder, OpusEncoder},
    FRAME, RATE, SAMPLES,
};
use tailsync_opus::{Channels, Decoder};
fn read_wav(path: &Path) -> Result<Vec<f32>> {
    let b = fs::read(path)?;
    ensure!(
        b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WAVE",
        "expected WAV"
    );
    let mut at = 12;
    let mut format = false;
    while at + 8 <= b.len() {
        let len = u32::from_le_bytes(b[at + 4..at + 8].try_into()?) as usize;
        let start = at + 8;
        let end = start
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("WAV length"))?;
        ensure!(end <= b.len(), "truncated WAV");
        if &b[at..at + 4] == b"fmt " {
            ensure!(
                len >= 16
                    && u16::from_le_bytes(b[start..start + 2].try_into()?) == 1
                    && u16::from_le_bytes(b[start + 2..start + 4].try_into()?) == 2
                    && u32::from_le_bytes(b[start + 4..start + 8].try_into()?) == RATE as u32
                    && u16::from_le_bytes(b[start + 14..start + 16].try_into()?) == 16,
                "expected PCM16 stereo 48k"
            );
            format = true;
        }
        if &b[at..at + 4] == b"data" {
            ensure!(format && len.is_multiple_of(4), "WAV format or alignment");
            return Ok(b[start..end]
                .chunks_exact(2)
                .map(|v| i16::from_le_bytes(v.try_into().unwrap()) as f32 / 32768.)
                .collect());
        }
        at = end + (len & 1);
    }
    bail!("WAV data missing")
}
fn write_wav(path: &Path, pcm: &[f32]) -> Result<()> {
    let bytes = (pcm.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + bytes as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(bytes + 36).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&(RATE as u32).to_le_bytes());
    b.extend_from_slice(&((RATE * 4) as u32).to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&bytes.to_le_bytes());
    for v in pcm {
        b.extend_from_slice(&((v.clamp(-1., 1.) * 32767.) as i16).to_le_bytes());
    }
    fs::write(path, b)?;
    Ok(())
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(
        args.len() == 3,
        "usage: loss_preview input.wav output-directory"
    );
    let input = read_wav(Path::new(&args[1]))?;
    let out = Path::new(&args[2]);
    fs::create_dir_all(out)?;
    let frames = input.len().div_ceil(SAMPLES);
    let mut padded = input;
    padded.resize(frames * SAMPLES, 0.);
    let rms: Vec<_> = padded
        .chunks_exact(SAMPLES)
        .map(|p| p.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>() / SAMPLES as f64)
        .collect();
    let mut lost = vec![false; frames];
    let mut random = 0x7ed321a1u32;
    for item in &mut lost {
        random ^= random << 13;
        random ^= random >> 17;
        random ^= random << 5;
        *item = random % 100 < 3;
    }
    let mut burst_end = 0;
    let mut bursts = 0;
    for i in 8..frames.saturating_sub(10) {
        if i > burst_end + 30
            && rms[i - 3..i].iter().copied().fold(0., f64::max) > 0.0001
            && rms[i..i + 6].iter().all(|e| *e < 0.00002)
        {
            lost[i - 3..i + 5].fill(true);
            burst_end = i + 5;
            bursts += 1;
        }
    }
    ensure!(
        bursts > 0,
        "fixture needs voiced endings followed by pauses"
    );
    let mut encoder = OpusEncoder::new()?;
    let mut raw = Decoder::new(RATE as u32, Channels::Stereo)?;
    let mut fixed = OpusDecoder::new()?;
    let mut clean = OpusDecoder::new()?;
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut reference = Vec::new();
    let mut before_tail = 0.;
    let mut after_tail = 0.;
    let mut consecutive = 0;
    for (i, pcm) in padded.chunks_exact(SAMPLES).enumerate() {
        let encoded = encoder.encode(pcm)?;
        reference.extend_from_slice(&clean.decode(&encoded)?);
        let packet = if lost[i] { &[][..] } else { &encoded };
        let mut a = [0.; SAMPLES];
        raw.decode_float(packet, &mut a, false)?;
        let b = fixed.decode(packet)?;
        consecutive = if lost[i] { consecutive + 1 } else { 0 };
        if consecutive > 4 {
            before_tail += a.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
            after_tail += b.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
        }
        before.extend_from_slice(&a);
        after.extend_from_slice(&b);
    }
    write_wav(&out.join("reference.wav"), &reference)?;
    write_wav(&out.join("before.wav"), &before)?;
    write_wav(&out.join("after.wav"), &after)?;
    let report = serde_json::json!({"frame_ms":10,"frames":frames,"duration_seconds":frames as f64*FRAME as f64/RATE as f64,"lost_frames":lost.iter().filter(|v|**v).count(),"tail_bursts_80ms":bursts,"seed":"0x7ed321a1","energy_after_four_consecutive_losses_before":before_tail,"energy_after_four_consecutive_losses_after":after_tail,"loss_mask":lost});
    fs::write(out.join("report.json"), serde_json::to_vec_pretty(&report)?)?;
    println!("frames={frames}, 80ms tail bursts={bursts}, late concealment energy {before_tail:.6} -> {after_tail:.6}");
    Ok(())
}
