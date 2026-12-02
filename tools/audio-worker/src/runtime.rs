//! Keep the media orchestration future off the executor threads that drive
//! Iroh/QUIC discovery, connectivity and protocol work.
pub fn build() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    fn media_progresses_while_transport_task_is_busy(runtime: tokio::runtime::Runtime) -> bool {
        let (release_tx, release_rx) = mpsc::channel();
        let (progress_tx, progress_rx) = mpsc::channel();
        // Release a deliberately blocking transport task only after the media
        // future progresses, or after a bounded watchdog timeout. This checks
        // executor isolation, not a wall-clock audio performance threshold.
        let watchdog = std::thread::spawn(move || {
            let progress = progress_rx.recv_timeout(Duration::from_secs(1)).is_ok();
            let _ = release_tx.send(());
            progress
        });
        runtime.block_on(async {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                let _ = started_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
            });
            started_rx.await.unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
            let _ = progress_tx.send(());
            task.await.unwrap();
        });
        watchdog.join().unwrap()
    }

    #[test]
    fn media_timer_isolated_from_busy_transport_executor() {
        assert!(!media_progresses_while_transport_task_is_busy(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        ));
        assert!(media_progresses_while_transport_task_is_busy(
            super::build().unwrap()
        ));
    }
}
