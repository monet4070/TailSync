//! Drain one snapshot of the capture ring, feeding complete resampler blocks.
//! A full ring plus a partial block from the preceding tick is valid input.
//! Never wait for a concurrently running callback to leave the ring empty.
use rtrb::Consumer;
use std::collections::VecDeque;

#[cfg(test)]
pub fn next_frame(
    consumer: &mut Consumer<f32>,
    partial: &mut VecDeque<f32>,
    remaining: &mut usize,
    frame_samples: usize,
) -> Option<Vec<f32>> {
    let mut out = Vec::with_capacity(frame_samples);
    next_frame_into(consumer, partial, remaining, frame_samples, &mut out).then_some(out)
}

/// Bulk-reads from the lock-free capture ring into `out` without per-frame heap
/// allocations once `out` has capacity >= `frame_samples`.
pub fn next_frame_into(
    consumer: &mut Consumer<f32>,
    partial: &mut VecDeque<f32>,
    remaining: &mut usize,
    frame_samples: usize,
    out: &mut Vec<f32>,
) -> bool {
    if partial.len() < frame_samples && *remaining > 0 {
        let needed = (frame_samples - partial.len()).min(*remaining);
        let available = consumer.slots().min(needed);
        if available > 0 {
            if let Ok(chunk) = consumer.read_chunk(available) {
                let (first, second) = chunk.as_slices();
                partial.extend(first.iter().copied());
                partial.extend(second.iter().copied());
                let read = first.len() + second.len();
                chunk.commit_all();
                *remaining -= read;
            }
        }
    }
    if partial.len() < frame_samples {
        return false;
    }
    out.clear();
    out.extend(partial.drain(..frame_samples));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtrb::RingBuffer;
    use tailsync_audio::{PCM_CAPACITY, SAMPLES};

    #[test]
    fn full_callback_burst_and_previous_partial_are_processed_without_overflow() {
        // CoreAudio callback sizes need not be a multiple of the 10ms
        // resampler block. Check the supported rate extremes as well as 44.1k.
        for frame_samples in [160, 882, SAMPLES, 3840] {
            let (mut producer, mut consumer) = RingBuffer::new(PCM_CAPACITY);
            let mut partial: VecDeque<_> = (0..frame_samples - 2).map(|i| i as f32).collect();
            for i in frame_samples - 2..frame_samples - 2 + PCM_CAPACITY {
                producer.push(i as f32).unwrap();
            }
            let mut remaining = consumer.slots();
            let mut output = Vec::new();
            while let Some(frame) =
                next_frame(&mut consumer, &mut partial, &mut remaining, frame_samples)
            {
                assert_eq!(frame.len(), frame_samples);
                output.extend(frame);
            }
            assert_eq!(remaining, 0);
            assert!(partial.len() < frame_samples);
            output.extend(partial);
            assert_eq!(
                output,
                (0..frame_samples - 2 + PCM_CAPACITY)
                    .map(|i| i as f32)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn refilling_callback_cannot_extend_a_tick_or_starve_control_heartbeats() {
        let (mut producer, mut consumer) = RingBuffer::new(PCM_CAPACITY);
        for _ in 0..PCM_CAPACITY {
            producer.push(0.25).unwrap();
        }
        let mut partial = VecDeque::new();
        let mut remaining = consumer.slots();
        let mut frames = 0;
        while let Some(frame) = next_frame(&mut consumer, &mut partial, &mut remaining, SAMPLES) {
            frames += 1;
            assert!(frame.iter().all(|v| *v == 0.25));
            // Model the native callback refilling every slot we just consumed.
            for _ in 0..SAMPLES {
                producer.push(0.25).unwrap();
            }
            assert!(frames <= PCM_CAPACITY / SAMPLES);
        }
        assert_eq!(frames, PCM_CAPACITY / SAMPLES);
        assert_eq!(consumer.slots(), PCM_CAPACITY);
        assert!(partial.is_empty());
    }
}
