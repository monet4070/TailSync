//! Bounded, cancellation-safe JSON lines used by both sides of the private worker pipe.
use anyhow::{ensure, Result};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
pub struct JsonLines<R> {
    reader: BufReader<R>,
    pending: Vec<u8>,
}
impl<R: AsyncRead + Unpin> JsonLines<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            pending: Vec::new(),
        }
    }
    pub async fn read<T: DeserializeOwned>(&mut self) -> Result<T> {
        let limit = 8193usize.saturating_sub(self.pending.len());
        ensure!(limit > 0, "oversized audio IPC");
        let n = (&mut self.reader)
            .take(limit as u64)
            .read_until(b'\n', &mut self.pending)
            .await?;
        ensure!(
            n > 0 && self.pending.len() <= 8192 && self.pending.last() == Some(&b'\n'),
            "audio IPC closed, truncated or oversized"
        );
        let data = std::mem::take(&mut self.pending);
        Ok(serde_json::from_slice(&data)?)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    #[tokio::test]
    async fn fragmented_line_survives_select_cancellation() {
        let (mut tx, rx) = tokio::io::duplex(16384);
        let mut reader = JsonLines::new(rx);
        tx.write_all(b"{\"command\":").await.unwrap();
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(5),
            reader.read::<crate::worker::Input>()
        )
        .await
        .is_err());
        tx.write_all(b"\"keep_alive\"}\n").await.unwrap();
        assert!(matches!(
            reader.read().await.unwrap(),
            crate::worker::Input::KeepAlive
        ));
    }
    #[tokio::test]
    async fn rejects_oversized_and_truncated_lines() {
        let (mut tx, rx) = tokio::io::duplex(16384);
        let mut reader = JsonLines::new(rx);
        tx.write_all(&vec![b' '; 8193]).await.unwrap();
        assert!(reader.read::<serde_json::Value>().await.is_err());
        let (mut tx, rx) = tokio::io::duplex(16);
        let mut reader = JsonLines::new(rx);
        tx.write_all(b"{}").await.unwrap();
        drop(tx);
        assert!(reader.read::<serde_json::Value>().await.is_err());
    }
}
