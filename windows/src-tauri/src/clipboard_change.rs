#[cfg(target_os = "macos")]
pub struct ClipboardChangeDetector {
    last_change_count: isize,
}

#[cfg(target_os = "macos")]
impl ClipboardChangeDetector {
    pub fn new() -> Self {
        use objc2_app_kit::NSPasteboard;

        Self {
            last_change_count: NSPasteboard::generalPasteboard().changeCount(),
        }
    }

    pub fn poll_interval_ms(&self) -> u64 {
        50
    }

    pub fn idle_poll_interval_ms(&self) -> u64 {
        250
    }

    pub fn observed_revision(&self) -> Option<i64> {
        let current = objc2_app_kit::NSPasteboard::generalPasteboard().changeCount();
        (current != self.last_change_count).then_some(current as i64)
    }
    pub fn acknowledge(&mut self, revision: i64) {
        self.last_change_count = revision as isize;
    }

    pub fn reports_native_change_events(&self) -> bool {
        true
    }
}

#[cfg(target_os = "windows")]
pub struct ClipboardChangeDetector {
    last_sequence_number: u32,
}

#[cfg(target_os = "windows")]
struct WriteReceipt {
    sequence: u32,
    hash: String,
}

#[cfg(target_os = "windows")]
static WRITE_RECEIPT: std::sync::OnceLock<std::sync::Mutex<Option<WriteReceipt>>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
fn write_receipt() -> &'static std::sync::Mutex<Option<WriteReceipt>> {
    WRITE_RECEIPT.get_or_init(|| std::sync::Mutex::new(None))
}

#[cfg(target_os = "windows")]
fn clipboard_sequence() -> u32 {
    unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

#[cfg(target_os = "windows")]
pub fn lazy_marker_at_revision(revision: i64) -> Option<bool> {
    use windows_sys::Win32::System::DataExchange::{
        IsClipboardFormatAvailable, RegisterClipboardFormatW,
    };

    static FORMAT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let format = if let Some(&format) = FORMAT.get() {
        format
    } else {
        let name: Vec<u16> = tailsync_core::protocol::lazy::LAZY_OFFER_CONTROL_FORMAT
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let format = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
        if format == 0 {
            return None;
        }
        let _ = FORMAT.set(format);
        format
    };
    let marked = unsafe { IsClipboardFormatAvailable(format) } != 0;
    marker_for_observation(revision, clipboard_sequence(), marked)
}

#[cfg(any(target_os = "windows", test))]
fn marker_for_observation(revision: i64, after: u32, marked: bool) -> Option<bool> {
    (after != 0 && i64::from(after) == revision).then_some(marked)
}

/// Record the OS clipboard sequence produced by a programmatic text write.
#[cfg(target_os = "windows")]
pub fn record_text_write_receipt(hash: &str) {
    let sequence = clipboard_sequence();
    if sequence == 0 {
        return;
    }
    *write_receipt()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(WriteReceipt {
        sequence,
        hash: hash.to_string(),
    });
}

/// Consume a receipt only while the clipboard sequence still identifies the
/// write that produced it. A later user write, even with identical bytes,
/// therefore cannot be suppressed as an echo.
#[cfg(target_os = "windows")]
pub fn consume_text_write_receipt(hash: &str) -> bool {
    let sequence = clipboard_sequence();
    let mut receipt = write_receipt()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let matches = receipt
        .as_ref()
        .is_some_and(|value| value.sequence == sequence && value.hash == hash);
    let stale = receipt
        .as_ref()
        .is_some_and(|value| value.sequence != sequence);
    if matches || stale {
        receipt.take();
    }
    matches
}

#[cfg(not(target_os = "windows"))]
pub fn record_text_write_receipt(_hash: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn consume_text_write_receipt(_hash: &str) -> bool {
    false
}

#[cfg(target_os = "windows")]
pub fn record_image_write_receipt(hash: &str) {
    record_text_write_receipt(hash);
}

#[cfg(target_os = "windows")]
pub fn consume_image_write_receipt(hash: &str) -> bool {
    consume_text_write_receipt(hash)
}

#[cfg(not(target_os = "windows"))]
pub fn record_image_write_receipt(_hash: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn consume_image_write_receipt(_hash: &str) -> bool {
    false
}

#[cfg(target_os = "windows")]
impl ClipboardChangeDetector {
    pub fn new() -> Self {
        Self {
            last_sequence_number: unsafe {
                windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber()
            },
        }
    }

    pub fn poll_interval_ms(&self) -> u64 {
        50
    }

    pub fn idle_poll_interval_ms(&self) -> u64 {
        250
    }

    pub fn observed_revision(&self) -> Option<i64> {
        let current = clipboard_sequence();
        (current != 0 && current != self.last_sequence_number).then_some(current as i64)
    }
    pub fn acknowledge(&mut self, revision: i64) {
        self.last_sequence_number = revision as u32;
    }

    pub fn reports_native_change_events(&self) -> bool {
        true
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub struct ClipboardChangeDetector;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl ClipboardChangeDetector {
    pub fn new() -> Self {
        Self
    }

    pub fn poll_interval_ms(&self) -> u64 {
        200
    }

    pub fn idle_poll_interval_ms(&self) -> u64 {
        200
    }

    pub fn observed_revision(&self) -> Option<i64> {
        None
    }
    pub fn acknowledge(&mut self, _: i64) {}

    pub fn changed(&mut self) -> bool {
        true
    }

    pub fn reports_native_change_events(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::marker_for_observation;

    #[test]
    fn stable_lazy_marker_is_authoritative_even_after_render_changes_sequence() {
        assert_eq!(marker_for_observation(42, 42, true), Some(true));
        assert_eq!(marker_for_observation(43, 43, true), Some(true));
    }

    #[test]
    fn only_a_stable_unmarked_observation_can_be_read() {
        assert_eq!(marker_for_observation(43, 43, false), Some(false));
        assert_eq!(marker_for_observation(42, 43, false), None);
        assert_eq!(marker_for_observation(42, 43, true), None);
        assert_eq!(marker_for_observation(42, 0, false), None);
    }
}
