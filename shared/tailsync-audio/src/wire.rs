use crate::{FRAME, MAX_DATAGRAM};
use anyhow::{ensure, Result};
pub const HEADER: usize = 40;
pub const FEEDBACK_LEN: usize = 32;

/// Compact receiver-to-sender media quality feedback datagram (`TSF1`).
/// Sent periodically over the same authenticated QUIC DATAGRAM channel so the
/// sender can adapt Opus bitrate and LBRR FEC hint without breaking legacy peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedbackPacket {
    pub session: [u8; 16],
    pub report_seq: u16,
    pub loss_permille: u16,
    pub late_permille: u16,
    pub target_ms: u16,
    pub fec_recovered_delta: u16,
    pub flags: u16,
}

impl FeedbackPacket {
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<()> {
        ensure!(self.session != [0; 16], "zero audio session");
        ensure!(
            self.loss_permille <= 1000 && self.late_permille <= 1000,
            "invalid feedback ratio"
        );
        out.clear();
        out.reserve(FEEDBACK_LEN);
        out.extend_from_slice(b"TSF1");
        out.extend_from_slice(&self.session);
        out.extend_from_slice(&self.report_seq.to_be_bytes());
        out.extend_from_slice(&self.loss_permille.to_be_bytes());
        out.extend_from_slice(&self.late_permille.to_be_bytes());
        out.extend_from_slice(&self.target_ms.to_be_bytes());
        out.extend_from_slice(&self.fec_recovered_delta.to_be_bytes());
        out.extend_from_slice(&self.flags.to_be_bytes());
        debug_assert_eq!(out.len(), FEEDBACK_LEN);
        Ok(())
    }

    pub fn decode(data: &[u8], session: [u8; 16]) -> Result<Self> {
        ensure!(
            data.len() == FEEDBACK_LEN && &data[..4] == b"TSF1",
            "audio feedback header"
        );
        ensure!(
            session != [0; 16] && data[4..20] == session,
            "stale audio feedback session"
        );
        let report_seq = u16::from_be_bytes(data[20..22].try_into()?);
        let loss_permille = u16::from_be_bytes(data[22..24].try_into()?);
        let late_permille = u16::from_be_bytes(data[24..26].try_into()?);
        let target_ms = u16::from_be_bytes(data[26..28].try_into()?);
        let fec_recovered_delta = u16::from_be_bytes(data[28..30].try_into()?);
        let flags = u16::from_be_bytes(data[30..32].try_into()?);
        ensure!(
            loss_permille <= 1000 && late_permille <= 1000,
            "invalid audio feedback ratio"
        );
        Ok(Self {
            session,
            report_seq,
            loss_permille,
            late_permille,
            target_ms,
            fec_recovered_delta,
            flags,
        })
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub session: [u8; 16],
    pub sequence: u64,
    pub timestamp: u64,
    pub payload: Vec<u8>,
}
impl Packet {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(HEADER + self.payload.len());
        Self::encode_frame_into(self.session, self.sequence, &self.payload, &mut out)?;
        ensure!(
            self.sequence.checked_mul(FRAME as u64) == Some(self.timestamp),
            "audio timeline"
        );
        Ok(out)
    }
    /// Allocation-free wire serialization into a caller-owned buffer.
    pub fn encode_frame_into(
        session: [u8; 16],
        sequence: u64,
        payload: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        ensure!(session != [0; 16], "zero audio session");
        ensure!(
            !payload.is_empty() && payload.len() <= MAX_DATAGRAM - HEADER,
            "audio payload size"
        );
        let timestamp = sequence
            .checked_mul(FRAME as u64)
            .ok_or_else(|| anyhow::anyhow!("audio timeline"))?;
        out.clear();
        out.reserve(HEADER + payload.len());
        out.extend_from_slice(b"TSA1");
        out.extend_from_slice(&session);
        out.extend_from_slice(&sequence.to_be_bytes());
        out.extend_from_slice(&timestamp.to_be_bytes());
        out.extend_from_slice(&(FRAME as u16).to_be_bytes());
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
        Ok(())
    }
    pub fn decode(data: &[u8], session: [u8; 16]) -> Result<Self> {
        ensure!(
            (HEADER + 1..=MAX_DATAGRAM).contains(&data.len()) && &data[..4] == b"TSA1",
            "audio datagram header"
        );
        ensure!(
            session != [0; 16] && data[4..20] == session,
            "stale audio session"
        );
        let sequence = u64::from_be_bytes(data[20..28].try_into()?);
        let timestamp = u64::from_be_bytes(data[28..36].try_into()?);
        ensure!(
            sequence.checked_mul(FRAME as u64) == Some(timestamp),
            "audio timestamp"
        );
        ensure!(
            u16::from_be_bytes(data[36..38].try_into()?) == FRAME as u16,
            "audio frame size"
        );
        ensure!(
            u16::from_be_bytes(data[38..40].try_into()?) as usize == data.len() - HEADER,
            "audio length"
        );
        Ok(Self {
            session,
            sequence,
            timestamp,
            payload: data[HEADER..].to_vec(),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_every_truncation_and_stale_session() {
        let p = Packet {
            session: [1; 16],
            sequence: 3,
            timestamp: 1440,
            payload: vec![1, 2, 3],
        };
        let b = p.encode().unwrap();
        assert_eq!(Packet::decode(&b, [1; 16]).unwrap(), p);
        for n in 0..b.len() {
            assert!(Packet::decode(&b[..n], [1; 16]).is_err());
        }
        assert!(Packet::decode(&b, [2; 16]).is_err());
        for index in [0, 20, 28, 36, 38] {
            let mut bad = b.clone();
            bad[index] ^= 1;
            assert!(Packet::decode(&bad, [1; 16]).is_err());
        }
    }
    #[test]
    fn feedback_packet_roundtrips_and_rejects_corruption_or_wrong_session() {
        let fb = FeedbackPacket {
            session: [9; 16],
            report_seq: 42,
            loss_permille: 35,
            late_permille: 12,
            target_ms: 60,
            fec_recovered_delta: 4,
            flags: 0,
        };
        let mut buf = Vec::with_capacity(FEEDBACK_LEN);
        fb.encode_into(&mut buf).unwrap();
        assert_eq!(buf.len(), FEEDBACK_LEN);
        assert_eq!(FeedbackPacket::decode(&buf, [9; 16]).unwrap(), fb);
        assert!(FeedbackPacket::decode(&buf, [8; 16]).is_err());
        assert!(FeedbackPacket::decode(&buf[..FEEDBACK_LEN - 1], [9; 16]).is_err());
        let mut bad_ratio = fb;
        bad_ratio.loss_permille = 1001;
        assert!(bad_ratio.encode_into(&mut buf).is_err());
    }
}
