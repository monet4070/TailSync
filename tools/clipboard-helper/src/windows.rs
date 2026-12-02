use crate::format_model::{
    enumeration_outcome, resolve_name, EnumOutcome, FormatDiagnostic, FormatMetadata,
};
use std::io::{Read, Write};
use tailsync_protocol::{
    bitmap, native_archive::*, native_clipboard::*, native_policy, PackedImage,
};
use windows_sys::Win32::{
    Foundation::*,
    System::{DataExchange::*, Memory::*},
    UI::WindowsAndMessaging::*,
};
const TEXT: u32 = 13;
const DIB: u32 = 8;
const DIBV5: u32 = 17;
const FILES: u32 = 15;
const SOURCE_FORMAT: &str = "org.tailsync.clipboard-source";
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn registered(s: &str) -> Result<u32, String> {
    let n = unsafe { RegisterClipboardFormatW(wide(s).as_ptr()) };
    if n == 0 {
        Err("Format registration failed".into())
    } else {
        Ok(n)
    }
}
struct Clipboard {
    window: HWND,
}
impl Clipboard {
    fn open() -> Result<Self, String> {
        unsafe {
            let window = CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                wide("TailSync clipboard helper").as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if window.is_null() {
                return Err("Clipboard owner unavailable".into());
            }
            for _ in 0..25 {
                if OpenClipboard(window) != 0 {
                    return Ok(Self { window });
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            DestroyWindow(window);
            Err("Clipboard busy".into())
        }
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
            DestroyWindow(self.window);
        }
    }
}
struct Buffer(HGLOBAL);
impl Buffer {
    fn new(bytes: &[u8]) -> Result<Self, String> {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if h.is_null() {
                return Err("Clipboard allocation failed".into());
            }
            let p = GlobalLock(h);
            if p.is_null() {
                GlobalFree(h);
                return Err("Clipboard allocation lock failed".into());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
            GlobalUnlock(h);
            Ok(Self(h))
        }
    }
}
impl Drop for Buffer {
    fn drop(&mut self) {
        unsafe {
            GlobalFree(self.0);
        }
    }
}
fn read_format(id: u32) -> Result<Vec<u8>, FormatState> {
    unsafe {
        let h = GetClipboardData(id);
        if h.is_null() {
            return Err(FormatState::Failed);
        }
        let len = GlobalSize(h as HGLOBAL);
        if len == 0 {
            return Err(FormatState::Failed);
        }
        if len > NATIVE_LIMIT {
            return Err(FormatState::TooLarge);
        }
        let pointer = GlobalLock(h as HGLOBAL);
        if pointer.is_null() {
            return Err(FormatState::Failed);
        }
        let bytes = std::slice::from_raw_parts(pointer as *const u8, len).to_vec();
        GlobalUnlock(h as HGLOBAL);
        Ok(bytes)
    }
}
fn png_from_packed(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let image = PackedImage::try_from(bytes).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .map_err(|e| e.to_string())?
            .write_image_data(image.rgba)
            .map_err(|e| e.to_string())?;
    }
    Ok(out)
}
fn packed_from_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    tailsync_protocol::composite::png_rgba_size(bytes).map_err(|e| e.to_string())?;
    let mut decoder = png::Decoder::new_with_limits(
        std::io::Cursor::new(bytes),
        png::Limits {
            bytes: 64 * 1024 * 1024,
        },
    );
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    if reader.info().animation_control.is_some() {
        return Err("Animated clipboard PNG unsupported".into());
    }
    let size = reader
        .output_buffer_size()
        .filter(|n| *n <= 32 * 1024 * 1024)
        .ok_or("PNG size exceeds limit")?;
    let mut decoded = vec![0; size];
    let info = reader.next_frame(&mut decoded).map_err(|e| e.to_string())?;
    reader.finish().map_err(|e| e.to_string())?;
    let stride = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        _ => return Err("PNG color unsupported".into()),
    };
    let mut rgba = vec![];
    for p in decoded[..info.buffer_size()].chunks_exact(stride) {
        match stride {
            4 => rgba.extend_from_slice(p),
            3 => rgba.extend_from_slice(&[p[0], p[1], p[2], 255]),
            2 => rgba.extend_from_slice(&[p[0], p[0], p[0], p[1]]),
            _ => rgba.extend_from_slice(&[p[0], p[0], p[0], 255]),
        }
    }
    tailsync_protocol::pack_rgba_image(info.width, info.height, &rgba).map_err(|e| e.to_string())
}
fn registered_name(id: u32) -> Option<String> {
    let mut buffer = [0u16; 512];
    let length = unsafe { GetClipboardFormatNameW(id, buffer.as_mut_ptr(), buffer.len() as i32) };
    if length <= 0 {
        return None;
    }
    let length = (length as usize).min(buffer.len());
    let name = String::from_utf16_lossy(&buffer[..length]);
    if name.is_empty() || name.chars().any(|ch| (ch as u32) < 0x20 || ch == '\u{7f}') {
        None
    } else {
        Some(name)
    }
}

/// Presence or fixed DWORD only. Any read failure is reported as an invalid
/// value, never as permission.
fn control_payload(id: u32) -> Result<Option<Vec<u8>>, String> {
    if unsafe { IsClipboardFormatAvailable(id) } == 0 {
        return Ok(None);
    }
    match read_format(id) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(_) => Ok(Some(Vec::new())),
    }
}

fn privacy_decision() -> Result<native_policy::WindowsPrivacy, String> {
    let exclude = registered(native_policy::WINDOWS_EXCLUDE_MONITOR)?;
    if unsafe { IsClipboardFormatAvailable(exclude) } != 0 {
        return Ok(native_policy::WindowsPrivacy::Suppress);
    }
    let history = control_payload(registered(native_policy::WINDOWS_CAN_INCLUDE_HISTORY)?)?;
    let cloud = control_payload(registered(native_policy::WINDOWS_CAN_UPLOAD_CLOUD)?)?;
    Ok(native_policy::windows_privacy_decision(
        false,
        history.as_deref(),
        cloud.as_deref(),
    ))
}

fn metadata_only_archive(before: i64, after: i64, state: SnapshotState) -> NativeArchive {
    NativeArchive {
        platform: 2,
        enumeration_complete: false,
        original: NativeSnapshot {
            before,
            after,
            items: 0,
            state,
            formats: vec![],
        },
        derived: vec![],
    }
}

fn snapshot_state_after_open(before: i64, after: i64, is_empty: bool) -> SnapshotState {
    if before < 0 || after < 0 {
        SnapshotState::Failed
    } else if before != after {
        SnapshotState::Unstable
    } else if is_empty {
        SnapshotState::Empty
    } else {
        SnapshotState::Stable
    }
}

fn publish_revision_matches(expected: i64, before: i64) -> bool {
    before >= 0 && (expected == -1 || expected == before)
}

fn archive_from_parts(
    before: i64,
    after: i64,
    formats: Vec<NativeFormat>,
    mut derived: Vec<DerivedFormat>,
) -> NativeArchive {
    let state = snapshot_state_after_open(before, after, formats.is_empty());
    if state != SnapshotState::Stable {
        derived.clear();
    }
    NativeArchive {
        platform: 2,
        enumeration_complete: false,
        original: NativeSnapshot {
            before,
            after,
            items: if formats.is_empty() { 0 } else { 1 },
            state,
            formats,
        },
        derived,
    }
}

/// CNA1 platform 2 read. Originals stay originals; the PNG produced from a DIB
/// is an explicit converter-derived representation and is never placed in
/// `original`.
fn read_archive() -> Result<NativeArchive, String> {
    let clipboard = match Clipboard::open() {
        Ok(clipboard) => clipboard,
        Err(_) => return Ok(metadata_only_archive(0, 0, SnapshotState::Busy)),
    };
    let before = unsafe { GetClipboardSequenceNumber() } as i64;
    if let Ok(lazy_fmt) = registered(tailsync_protocol::lazy::LAZY_OFFER_CONTROL_FORMAT) {
        if unsafe { IsClipboardFormatAvailable(lazy_fmt) } != 0 {
            let after = unsafe { GetClipboardSequenceNumber() } as i64;
            drop(clipboard);
            let state = if after == before {
                SnapshotState::Suppressed
            } else {
                SnapshotState::Unstable
            };
            return Ok(metadata_only_archive(before, after, state));
        }
    }
    match native_policy::windows_read_plan(privacy_decision()?) {
        native_policy::WindowsReadPlan::ReadBody => {}
        native_policy::WindowsReadPlan::Suppress => {
            let after = unsafe { GetClipboardSequenceNumber() } as i64;
            drop(clipboard);
            let state = if after == before {
                SnapshotState::Suppressed
            } else {
                SnapshotState::Unstable
            };
            return Ok(metadata_only_archive(before, after, state));
        }
        native_policy::WindowsReadPlan::Failed => {
            let after = unsafe { GetClipboardSequenceNumber() } as i64;
            drop(clipboard);
            return Ok(metadata_only_archive(before, after, SnapshotState::Failed));
        }
    }

    let known = [
        (TEXT, "CF_UNICODETEXT"),
        (registered("PNG")?, "PNG"),
        (DIBV5, "CF_DIBV5"),
        (DIB, "CF_DIB"),
        (FILES, "CF_HDROP"),
        (registered("HTML Format")?, "HTML Format"),
        (registered("Rich Text Format")?, "Rich Text Format"),
        (registered(SOURCE_FORMAT)?, SOURCE_FORMAT),
    ];
    let mut formats: Vec<NativeFormat> = vec![];
    let mut used = 32usize;
    for (id, name) in known {
        if unsafe { IsClipboardFormatAvailable(id) } == 0 {
            continue;
        }
        if name == "CF_DIB"
            && formats.iter().any(|f| {
                f.name == "CF_DIBV5"
                    && f.state == FormatState::Captured
                    && bitmap::decode_dib(&f.bytes).is_ok()
            })
        {
            continue;
        }
        let (state, bytes) = match read_format(id) {
            Ok(mut bytes) => {
                if name == "CF_UNICODETEXT" {
                    if let Some(n) = bytes.chunks_exact(2).position(|pair| pair == [0, 0]) {
                        bytes.truncate((n + 1) * 2);
                    }
                } else if matches!(name, "HTML Format" | "Rich Text Format") {
                    while bytes.last() == Some(&0) {
                        bytes.pop();
                    }
                }
                if used.saturating_add(bytes.len() + name.len() + 12) > NATIVE_LIMIT {
                    (FormatState::TooLarge, vec![])
                } else {
                    used += bytes.len() + name.len() + 12;
                    (FormatState::Captured, bytes)
                }
            }
            Err(state) => (state, vec![]),
        };
        formats.push(NativeFormat {
            item: 0,
            name: name.into(),
            state,
            bytes,
        });
    }
    let after = unsafe { GetClipboardSequenceNumber() } as i64;
    drop(clipboard);

    let mut derived = vec![];
    if before == after && !formats.is_empty() && !formats.iter().any(|f| f.name == "PNG") {
        if let Some(dib) = formats
            .iter()
            .find(|f| f.name == "CF_DIBV5" && f.state == FormatState::Captured)
            .or_else(|| {
                formats
                    .iter()
                    .find(|f| f.name == "CF_DIB" && f.state == FormatState::Captured)
            })
        {
            let png = bitmap::decode_dib(&dib.bytes)
                .map_err(|e| e.to_string())
                .and_then(|packed| png_from_packed(&packed));
            if let Ok(png) = png {
                let overhead =
                    12 + "PNG".len() + dib.name.len() + CONVERTER_WINDOWS_DIB_TO_PNG.len();
                if used.saturating_add(overhead).saturating_add(png.len()) <= NATIVE_LIMIT {
                    derived.push(DerivedFormat {
                        item: 0,
                        name: "PNG".into(),
                        source_name: dib.name.clone(),
                        converter: CONVERTER_WINDOWS_DIB_TO_PNG.into(),
                        bytes: png,
                    });
                }
            }
        }
    }
    Ok(archive_from_parts(before, after, formats, derived))
}

/// Metadata-only diagnostic. It never calls GetClipboardData, GlobalSize or a
/// payload probe, and it does not allocate storage proportional to body bytes.
fn dump_formats() -> Result<Vec<u8>, String> {
    let clipboard = match Clipboard::open() {
        Ok(clipboard) => clipboard,
        Err(_) => {
            return Ok(FormatDiagnostic::collect(0, 0, false, Vec::new())
                .render()
                .into_bytes())
        }
    };
    let before = unsafe { GetClipboardSequenceNumber() } as i64;
    let mut ids = vec![];
    let mut previous = 0u32;
    let mut complete = true;
    loop {
        unsafe { windows_sys::Win32::Foundation::SetLastError(0) };
        let id = unsafe { EnumClipboardFormats(previous) };
        let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        if id == 0 {
            if matches!(enumeration_outcome(id, error), EnumOutcome::Error) {
                complete = false;
            }
            break;
        }
        ids.push(id);
        previous = id;
        if ids.len() > crate::format_model::FORMAT_DIAGNOSTIC_LIMIT {
            break;
        }
    }
    let after = unsafe { GetClipboardSequenceNumber() } as i64;
    drop(clipboard);
    let entries = ids.into_iter().map(|id| {
        let (name, name_kind, capture_class) = resolve_name(id, registered_name);
        FormatMetadata::observed(id, name, name_kind, capture_class)
    });
    Ok(FormatDiagnostic::collect(before, after, complete, entries)
        .render()
        .into_bytes())
}
fn snapshot() -> Result<NativeSnapshot, String> {
    let clipboard = match Clipboard::open() {
        Ok(c) => c,
        Err(_) => {
            return Ok(NativeSnapshot {
                before: 0,
                after: 0,
                items: 0,
                state: SnapshotState::Busy,
                formats: vec![],
            })
        }
    };
    let before = unsafe { GetClipboardSequenceNumber() } as i64;
    if let Ok(lazy_fmt) = registered(tailsync_protocol::lazy::LAZY_OFFER_CONTROL_FORMAT) {
        if unsafe { IsClipboardFormatAvailable(lazy_fmt) } != 0 {
            let after = unsafe { GetClipboardSequenceNumber() } as i64;
            return Ok(NativeSnapshot {
                before,
                after,
                items: 0,
                state: if before == after {
                    SnapshotState::Suppressed
                } else {
                    SnapshotState::Unstable
                },
                formats: vec![],
            });
        }
    }
    let known = [
        (TEXT, "CF_UNICODETEXT"),
        (registered("PNG")?, "PNG"),
        (DIBV5, "CF_DIBV5"),
        (DIB, "CF_DIB"),
        (FILES, "CF_HDROP"),
        (registered("HTML Format")?, "HTML Format"),
        (registered("Rich Text Format")?, "Rich Text Format"),
        (
            registered("org.tailsync.clipboard-source")?,
            "org.tailsync.clipboard-source",
        ),
    ];
    let mut formats: Vec<NativeFormat> = vec![];
    let mut used = 32usize;
    for (id, name) in known {
        if unsafe { IsClipboardFormatAvailable(id) } == 0 {
            continue;
        }
        if name == "CF_DIB"
            && formats.iter().any(|f| {
                f.name == "CF_DIBV5"
                    && f.state == FormatState::Captured
                    && bitmap::decode_dib(&f.bytes).is_ok()
            })
        {
            continue;
        }
        let (state, bytes) = match read_format(id) {
            Ok(mut b) => {
                if name == "CF_UNICODETEXT" {
                    if let Some(n) = b.chunks_exact(2).position(|p| p == [0, 0]) {
                        b.truncate((n + 1) * 2);
                    }
                } else if matches!(name, "HTML Format" | "Rich Text Format") {
                    while b.last() == Some(&0) {
                        b.pop();
                    }
                }
                if used.saturating_add(b.len() + name.len() + 12) > NATIVE_LIMIT {
                    (FormatState::TooLarge, vec![])
                } else {
                    used += b.len() + name.len() + 12;
                    (FormatState::Captured, b)
                }
            }
            Err(s) => (s, vec![]),
        };
        formats.push(NativeFormat {
            item: 0,
            name: name.into(),
            state,
            bytes,
        });
    }
    let after = unsafe { GetClipboardSequenceNumber() } as i64;
    drop(clipboard); // Conversion must not hold the system clipboard open.
    if !formats.iter().any(|f| f.name == "PNG") {
        if let Some(dib) = formats
            .iter()
            .find(|f| f.name == "CF_DIBV5")
            .or_else(|| formats.iter().find(|f| f.name == "CF_DIB"))
        {
            let png = if dib.state == FormatState::Captured {
                bitmap::decode_dib(&dib.bytes)
                    .map_err(|e| e.to_string())
                    .and_then(|b| png_from_packed(&b))
            } else {
                Err("Bitmap read failed".into())
            };
            let (state, bytes) = match png {
                Ok(b) if used + b.len() + 64 <= NATIVE_LIMIT => (FormatState::Captured, b),
                Ok(_) => (FormatState::TooLarge, vec![]),
                Err(_) => (FormatState::Failed, vec![]),
            };
            formats.push(NativeFormat {
                item: 0,
                name: "PNG".into(),
                state,
                bytes,
            });
        }
    }
    let state = snapshot_state_after_open(before, after, formats.is_empty());
    Ok(NativeSnapshot {
        before,
        after,
        items: if formats.is_empty() { 0 } else { 1 },
        state,
        formats,
    })
}
fn publish(input: &[u8]) -> Result<PublishReceipt, String> {
    if input.len() < 24 {
        return Err("Invalid clipboard input".into());
    }
    let token: [u8; 16] = input[..16].try_into().map_err(|_| "Invalid token")?;
    let expected = i64::from_be_bytes(input[16..24].try_into().map_err(|_| "Invalid revision")?);
    let snapshot = NativeSnapshot::decode(&input[24..]).map_err(|e| e.to_string())?;
    if snapshot.state != SnapshotState::Stable || snapshot.items != 1 || snapshot.formats.is_empty()
    {
        return Err("Unsupported clipboard shape".into());
    }
    let mut prepared = vec![];
    for f in &snapshot.formats {
        if f.state != FormatState::Captured || f.item != 0 {
            return Err("Incomplete publish input".into());
        }
        let id = match f.name.as_str() {
            "CF_UNICODETEXT" => TEXT,
            "HTML Format" => registered("HTML Format")?,
            "Rich Text Format" => registered("Rich Text Format")?,
            "PNG" => registered("PNG")?,
            "CF_DIB" => DIB,
            "CF_DIBV5" => DIBV5,
            _ => return Err("Unsupported publish format".into()),
        };
        if matches!(id, DIB | DIBV5) {
            bitmap::decode_dib(&f.bytes).map_err(|e| e.to_string())?;
        }
        if id == TEXT
            && (f.bytes.len() % 2 != 0
                || !f.bytes.ends_with(&[0, 0])
                || f.bytes.len() > 2 * 1024 * 1024 + 2)
        {
            return Err("Invalid Unicode text".into());
        }
        let mut bytes = f.bytes.clone();
        if matches!(f.name.as_str(), "HTML Format" | "Rich Text Format") && bytes.last() != Some(&0)
        {
            bytes.push(0);
        }
        prepared.push((id, Buffer::new(&bytes)?));
        // R5-07: publishing PNG plus CF_DIBV5 and deliberately **not** CF_DIB is the
        // documented-correct behaviour, not a gap. Microsoft's Clipboard Formats page
        // lists CF_DIBV5 -> CF_DIB under "Synthesized Clipboard Formats" and states:
        // "If the system provides an automatic type conversion for a particular
        // clipboard format, there is no advantage to placing the conversion format(s)
        // on the clipboard." It also says that when copying bitmaps it is best to
        // place "the CF_DIB or CF_DIBV5 format" — either satisfies consumers, because
        // the system renders the other on request.
        // https://learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats
        //
        // Consequence for the acceptance review's H-10: the *absence* of CF_DIB is not
        // evidence that a target application cannot paste, so it cannot be used to
        // explain a paste failure. Adding a compatibility DIB needs an observed
        // failure in a named target application (still UNKNOWN; plan APP-07 / R7).
        if f.name == "PNG" && !snapshot.formats.iter().any(|f| f.name == "CF_DIBV5") {
            let packed = packed_from_png(&f.bytes)?;
            let dib = bitmap::encode_dib_v5(
                PackedImage::try_from(packed.as_slice()).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            prepared.push((DIBV5, Buffer::new(&dib)?));
        }
    }
    prepared.push((
        registered("org.tailsync.clipboard-source")?,
        Buffer::new(&token)?,
    ));
    let clipboard = match Clipboard::open() {
        Ok(c) => c,
        Err(_) => {
            return Ok(PublishReceipt {
                state: PublishState::Failed,
                revision: 0,
                token,
            })
        }
    };
    let before = unsafe { GetClipboardSequenceNumber() } as i64;
    if !publish_revision_matches(expected, before) {
        return Ok(PublishReceipt {
            state: PublishState::Superseded,
            revision: before,
            token,
        });
    }
    if unsafe { EmptyClipboard() } == 0 {
        return Ok(PublishReceipt {
            state: PublishState::Failed,
            revision: before,
            token,
        });
    }
    let mut state = PublishState::Published;
    for (id, buffer) in prepared {
        if unsafe { SetClipboardData(id, buffer.0 as HANDLE) }.is_null() {
            state = PublishState::Partial;
            break;
        }
        std::mem::forget(buffer);
    }
    // CloseClipboard finalizes the write and Windows may synthesize formats or
    // advance the sequence again when the short-lived owner is destroyed.
    // The receipt must identify the state a separate monitor can actually read.
    drop(clipboard);
    let revision = unsafe { GetClipboardSequenceNumber() } as i64;
    if revision == 0 {
        state = PublishState::Partial;
    }
    Ok(PublishReceipt {
        state,
        revision,
        token,
    })
}
pub fn run() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let out = match args.as_slice() {
        // Startup probes must advertise the wire protocol without opening or
        // reading the clipboard.
        [s] if s == "--self-check" => b"CWH1 protocol=3 analyze=1 lazy-register=1\n".to_vec(),
        [s] if s == "--dump-formats" => dump_formats()?,
        [s] if s == "--read-archive" => read_archive()?.encode().map_err(|e| e.to_string())?,
        [s] if s == "--lazy-serve" => {
            run_lazy_serve()?;
            return Ok(());
        }
        [s] if s == "--read-snapshot" => snapshot()?.encode().map_err(|e| e.to_string())?,
        [s] if s == "--write-snapshot" => {
            let mut input = vec![];
            std::io::stdin()
                .take(NATIVE_LIMIT as u64 + 25)
                .read_to_end(&mut input)
                .map_err(|e| e.to_string())?;
            if input.len() > NATIVE_LIMIT + 24 {
                return Err("Clipboard input exceeds limit".into());
            }
            publish(&input)?.encode()
        }
        _ => return Err("Invalid helper command".into()),
    };
    std::io::stdout().write_all(&out).map_err(|e| e.to_string())
}

#[repr(C)]
struct DropFilesHeader {
    p_files: u32,
    pt: [i32; 2],
    f_nc: i32,
    f_wide: i32,
}

fn build_dropfiles_bytes(newline_paths_utf8: &[u8]) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(newline_paths_utf8).map_err(|_| "Invalid UTF-8 file paths")?;
    let paths: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    if paths.is_empty() {
        return Err("Empty lazy file path list".into());
    }
    let mut wide_paths: Vec<u16> = Vec::new();
    for path in paths {
        wide_paths.extend(path.encode_utf16());
        wide_paths.push(0);
    }
    wide_paths.push(0);
    let header_size = std::mem::size_of::<DropFilesHeader>();
    let mut out = Vec::with_capacity(header_size + wide_paths.len() * 2);
    let header = DropFilesHeader {
        p_files: header_size as u32,
        pt: [0, 0],
        f_nc: 0,
        f_wide: 1,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(&header as *const DropFilesHeader as *const u8, header_size)
    };
    out.extend_from_slice(header_bytes);
    for unit in wide_paths {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(out)
}

fn win32_format_id(name: &str) -> Result<u32, String> {
    match name {
        "CF_UNICODETEXT" => Ok(TEXT),
        "CF_DIB" => Ok(DIB),
        "CF_DIBV5" => Ok(DIBV5),
        "CF_HDROP" => Ok(FILES),
        other => registered(other),
    }
}

const WM_LAZY_COMMAND: u32 = WM_APP + 1;
const WM_LAZY_SHUTDOWN: u32 = WM_APP + 2;
/// Strictly greater than the daemon's 15s end-to-end lazy fetch deadline so the
/// daemon always fails and responds first, while bounding helper waits if the
/// daemon crashes or hangs.
const LAZY_HELPER_PROVIDE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(18);

#[derive(Default)]
struct ProvideWaitState {
    in_flight: std::collections::HashSet<u64>,
    results: std::collections::HashMap<u64, (bool, Vec<u8>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingWinRegState {
    Queued,
    Preparing,
    Writing,
}

type ActiveLazyOffer = (u64, tailsync_protocol::MessageId, Vec<(u32, String)>);

struct LazyWinState {
    next_req_id: std::sync::atomic::AtomicU64,
    pending_cmds:
        std::sync::Mutex<std::collections::VecDeque<tailsync_protocol::lazy::LazyHelperCommand>>,
    pending_regs: std::sync::Mutex<
        std::collections::HashMap<u64, (tailsync_protocol::MessageId, PendingWinRegState)>,
    >,
    provide_state: std::sync::Mutex<ProvideWaitState>,
    result_cv: std::sync::Condvar,
    closed: std::sync::atomic::AtomicBool,
    stdout_lock: std::sync::Mutex<()>,
    active_offer: std::sync::Mutex<Option<ActiveLazyOffer>>,
}

static LAZY_WIN_STATE: std::sync::OnceLock<std::sync::Arc<LazyWinState>> =
    std::sync::OnceLock::new();

impl LazyWinState {
    fn new() -> Self {
        Self {
            next_req_id: std::sync::atomic::AtomicU64::new(1),
            pending_cmds: std::sync::Mutex::new(std::collections::VecDeque::new()),
            pending_regs: std::sync::Mutex::new(std::collections::HashMap::new()),
            provide_state: std::sync::Mutex::new(ProvideWaitState::default()),
            result_cv: std::sync::Condvar::new(),
            closed: std::sync::atomic::AtomicBool::new(false),
            stdout_lock: std::sync::Mutex::new(()),
            active_offer: std::sync::Mutex::new(None),
        }
    }

    fn register_queued(&self, registration_id: u64, offer_id: tailsync_protocol::MessageId) {
        self.pending_regs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(registration_id, (offer_id, PendingWinRegState::Queued));
    }

    fn begin_register_execution(&self, registration_id: u64) -> bool {
        let mut regs = self.pending_regs.lock().unwrap_or_else(|p| p.into_inner());
        match regs.get_mut(&registration_id) {
            Some((_, state)) if *state == PendingWinRegState::Queued => {
                *state = PendingWinRegState::Preparing;
                true
            }
            _ => false,
        }
    }

    fn should_abort_before_write(&self, registration_id: u64) -> bool {
        let regs = self.pending_regs.lock().unwrap_or_else(|p| p.into_inner());
        self.closed.load(std::sync::atomic::Ordering::Acquire)
            || !matches!(
                regs.get(&registration_id),
                Some((_, PendingWinRegState::Preparing))
            )
    }

    fn begin_native_register_write(&self, registration_id: u64) -> bool {
        let mut regs = self.pending_regs.lock().unwrap_or_else(|p| p.into_inner());
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        match regs.get_mut(&registration_id) {
            Some((_, state)) if *state == PendingWinRegState::Preparing => {
                *state = PendingWinRegState::Writing;
                true
            }
            _ => false,
        }
    }

    fn finish_register_execution(&self, registration_id: u64) -> bool {
        self.pending_regs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&registration_id)
            .is_some()
    }

    fn close_registration_input(&self) {
        let _regs = self.pending_regs.lock().unwrap_or_else(|p| p.into_inner());
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        self.result_cv.notify_all();
    }

    fn take_cancellable_registration(
        &self,
        registration_id: u64,
        offer_id: tailsync_protocol::MessageId,
    ) -> bool {
        let mut regs = self.pending_regs.lock().unwrap_or_else(|p| p.into_inner());
        if regs
            .get(&registration_id)
            .is_some_and(|(stored_offer, state)| {
                *stored_offer == offer_id && *state != PendingWinRegState::Writing
            })
        {
            regs.remove(&registration_id);
            true
        } else {
            false
        }
    }

    fn cancel_pending_register(
        &self,
        registration_id: u64,
        offer_id: tailsync_protocol::MessageId,
    ) {
        if self.take_cancellable_registration(registration_id, offer_id) {
            self.pending_cmds
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|cmd| {
                    !matches!(
                        cmd,
                        tailsync_protocol::lazy::LazyHelperCommand::Register {
                            registration_id: id,
                            ..
                        } if *id == registration_id
                    )
                });
            self.write_event(&tailsync_protocol::lazy::LazyHelperEvent::Registered {
                registration_id,
                offer_id,
                status: tailsync_protocol::lazy::LazyRegisterStatus::Failed,
                revision: 0,
            });
        }
    }

    fn write_event(&self, event: &tailsync_protocol::lazy::LazyHelperEvent) {
        let Ok(bytes) = event.encode() else {
            return;
        };
        let _guard = self.stdout_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = std::io::stdout();
        let _ = out.write_all(&bytes);
        let _ = out.flush();
    }

    fn enqueue_command(&self, cmd: tailsync_protocol::lazy::LazyHelperCommand) {
        self.pending_cmds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_back(cmd);
    }

    fn pop_command(&self) -> Option<tailsync_protocol::lazy::LazyHelperCommand> {
        self.pending_cmds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
    }

    fn deliver_provide_result(&self, req_id: u64, ok: bool, body: Vec<u8>) -> bool {
        let mut guard = self.provide_state.lock().unwrap_or_else(|p| p.into_inner());
        if !guard.in_flight.contains(&req_id) {
            return false;
        }
        guard.results.insert(req_id, (ok, body));
        drop(guard);
        self.result_cv.notify_all();
        true
    }

    fn clear_active_offer_if_matching(
        &self,
        registration_id: u64,
        target: tailsync_protocol::MessageId,
    ) {
        let zero = tailsync_protocol::MessageId([0; 16]);
        let mut active = self.active_offer.lock().unwrap_or_else(|p| p.into_inner());
        let wildcard = registration_id == 0 && target == zero;
        if wildcard
            || active
                .as_ref()
                .is_some_and(|(reg, id, _)| *reg == registration_id && *id == target)
        {
            *active = None;
        }
    }

    fn request_provide(
        &self,
        registration_id: u64,
        offer_id: tailsync_protocol::MessageId,
        format: String,
    ) -> (u64, Option<Vec<u8>>) {
        let req_id = self
            .next_req_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut guard = self.provide_state.lock().unwrap_or_else(|p| p.into_inner());
            guard.in_flight.insert(req_id);
        }
        self.write_event(&tailsync_protocol::lazy::LazyHelperEvent::Provide {
            req_id,
            registration_id,
            offer_id,
            item_index: 0,
            format,
        });
        let deadline = std::time::Instant::now() + LAZY_HELPER_PROVIDE_TIMEOUT;
        let mut guard = self.provide_state.lock().unwrap_or_else(|p| p.into_inner());
        let outcome = loop {
            if let Some((ok, body)) = guard.results.remove(&req_id) {
                break ok.then_some(body);
            }
            if self.closed.load(std::sync::atomic::Ordering::Acquire) {
                break None;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break None;
            }
            let (next_guard, wait) = self
                .result_cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|p| p.into_inner());
            guard = next_guard;
            if wait.timed_out() {
                break guard
                    .results
                    .remove(&req_id)
                    .and_then(|(ok, body)| ok.then_some(body));
            }
        };
        guard.in_flight.remove(&req_id);
        guard.results.remove(&req_id);
        (req_id, outcome)
    }
}

unsafe fn handle_lazy_register_command(
    hwnd: HWND,
    state: &LazyWinState,
    registration_id: u64,
    offer_id: tailsync_protocol::MessageId,
    token: [u8; 16],
    expected_revision: i64,
    formats: Vec<String>,
) {
    use tailsync_protocol::lazy::{LazyHelperEvent, LazyRegisterStatus, LAZY_OFFER_CONTROL_FORMAT};
    if !state.begin_register_execution(registration_id) {
        return;
    }
    let complete = |status, revision| {
        if state.finish_register_execution(registration_id) {
            state.write_event(&LazyHelperEvent::Registered {
                registration_id,
                offer_id,
                status,
                revision,
            });
        }
    };

    let controls = [
        ("org.tailsync.clipboard-source", token.as_slice()),
        (LAZY_OFFER_CONTROL_FORMAT, offer_id.0.as_slice()),
        ("ExcludeClipboardContentFromMonitorProcessing", &[1]),
    ]
    .into_iter()
    .map(|(name, bytes)| Ok((registered(name)?, Buffer::new(bytes)?)))
    .collect::<Result<Vec<_>, String>>();
    let formats = formats
        .into_iter()
        .map(|name| Ok((win32_format_id(&name)?, name)))
        .collect::<Result<Vec<_>, String>>();
    let (Ok(controls), Ok(formats)) = (controls, formats) else {
        complete(LazyRegisterStatus::Failed, 0);
        return;
    };
    if formats
        .iter()
        .any(|(id, _)| controls.iter().any(|(control, _)| id == control))
    {
        complete(LazyRegisterStatus::Failed, 0);
        return;
    }

    let mut opened = false;
    for _ in 0..25 {
        if state.should_abort_before_write(registration_id) {
            complete(LazyRegisterStatus::Failed, 0);
            return;
        }
        if OpenClipboard(hwnd) != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !opened {
        complete(LazyRegisterStatus::Failed, 0);
        return;
    }
    let before = GetClipboardSequenceNumber() as i64;
    if !publish_revision_matches(expected_revision, before) {
        CloseClipboard();
        complete(LazyRegisterStatus::Superseded, before);
        return;
    }
    if !state.begin_native_register_write(registration_id) {
        CloseClipboard();
        complete(LazyRegisterStatus::Failed, 0);
        return;
    }
    let emptied = EmptyClipboard() != 0;
    let mut published = emptied
        && controls.into_iter().all(|(id, buf)| {
            if SetClipboardData(id, buf.0 as HANDLE).is_null() {
                false
            } else {
                std::mem::forget(buf);
                true
            }
        })
        && formats.iter().all(|(id, _)| {
            SetLastError(0);
            SetClipboardData(*id, std::ptr::null_mut());
            GetLastError() == 0 && IsClipboardFormatAvailable(*id) != 0
        });
    if published {
        *state.active_offer.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((registration_id, offer_id, formats));
    } else if emptied {
        // EmptyClipboard already cleared any previous owner; do not keep stale state.
        *state.active_offer.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
    published &= CloseClipboard() != 0;
    let revision = GetClipboardSequenceNumber() as i64;
    if !published || revision == 0 || GetClipboardOwner() != hwnd {
        state.clear_active_offer_if_matching(registration_id, offer_id);
        complete(LazyRegisterStatus::Uncertain, revision);
    } else {
        complete(LazyRegisterStatus::Ok, revision);
    }
}

unsafe extern "system" fn lazy_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use tailsync_protocol::lazy::{LazyHelperCommand, LazyHelperEvent};
    let Some(state) = LAZY_WIN_STATE.get() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        WM_LAZY_COMMAND => {
            while let Some(cmd) = state.pop_command() {
                match cmd {
                    LazyHelperCommand::Register {
                        registration_id,
                        offer_id,
                        token,
                        expected_revision,
                        formats,
                        ..
                    } => {
                        handle_lazy_register_command(
                            hwnd,
                            state,
                            registration_id,
                            offer_id,
                            token,
                            expected_revision,
                            formats,
                        );
                    }
                    LazyHelperCommand::Clear {
                        registration_id,
                        offer_id,
                    } => {
                        state.clear_active_offer_if_matching(registration_id, offer_id);
                    }
                    LazyHelperCommand::Shutdown => {
                        PostQuitMessage(0);
                        return 0;
                    }
                    LazyHelperCommand::ProvideResult { .. }
                    | LazyHelperCommand::CancelRegister { .. } => {}
                }
            }
            0
        }
        WM_RENDERFORMAT => {
            let fmt_id = wparam as u32;
            let active = state
                .active_offer
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            if let Some((registration_id, offer_id, formats)) = active {
                if let Some((_, name)) = formats.into_iter().find(|(id, _)| *id == fmt_id) {
                    let (req_id, maybe_body) =
                        state.request_provide(registration_id, offer_id, name.clone());
                    let mut wrote = false;
                    if let Some(mut body) = maybe_body {
                        let bytes = if fmt_id == FILES {
                            build_dropfiles_bytes(&body).ok()
                        } else {
                            if matches!(name.as_str(), "HTML Format" | "Rich Text Format")
                                && body.last() != Some(&0)
                            {
                                body.push(0);
                            }
                            Some(body)
                        };
                        if let Some(bytes) = bytes {
                            if let Ok(buf) = Buffer::new(&bytes) {
                                if !SetClipboardData(fmt_id, buf.0 as HANDLE).is_null() {
                                    std::mem::forget(buf);
                                    wrote = true;
                                }
                            }
                        }
                    }
                    state.write_event(&LazyHelperEvent::Provided {
                        req_id,
                        registration_id,
                        offer_id,
                        ok: wrote,
                    });
                }
            }
            0
        }
        WM_DESTROYCLIPBOARD => {
            let prev = state
                .active_offer
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some((registration_id, offer_id, _)) = prev {
                state.write_event(&LazyHelperEvent::Finished {
                    registration_id,
                    offer_id,
                });
            }
            0
        }
        WM_RENDERALLFORMATS => {
            // Never stall process exit pulling remote payloads over the network.
            *state.active_offer.lock().unwrap_or_else(|p| p.into_inner()) = None;
            0
        }
        WM_LAZY_SHUTDOWN => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn run_lazy_serve() -> Result<(), String> {
    use tailsync_protocol::lazy::{
        LazyHelperCommand, LazyHelperEvent, LazyRegisterStatus, LAZY_HELPER_LEGACY_REGISTER_KIND,
        LAZY_HELPER_MAX_FRAME_BODY, LAZY_HELPER_REGISTER_KIND,
    };
    let state = std::sync::Arc::new(LazyWinState::new());
    let _ = LAZY_WIN_STATE.set(state.clone());

    let class_name = wide("TailSyncLazyClipboardWindow");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(lazy_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: std::ptr::null_mut(),
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: std::ptr::null_mut(),
    };
    let mut class_registered = false;
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_CLASS_ALREADY_EXISTS {
            return Err(format!(
                "Could not register lazy clipboard window class (win32 error {err})"
            ));
        }
    } else {
        class_registered = true;
    }
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            wide("TailSync Lazy Clipboard").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        let err = unsafe { GetLastError() };
        if class_registered {
            unsafe {
                UnregisterClassW(class_name.as_ptr(), std::ptr::null_mut());
            }
        }
        return Err(format!(
            "Could not create lazy clipboard message window (win32 error {err})"
        ));
    }
    let hwnd_raw = hwnd as usize;
    let reader_state = state.clone();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut header = [0u8; 5];
        while stdin.read_exact(&mut header).is_ok() {
            let kind = header[0];
            let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
            if len > LAZY_HELPER_MAX_FRAME_BODY + 64 {
                break;
            }
            let mut body = vec![0u8; len];
            if stdin.read_exact(&mut body).is_err() {
                break;
            }
            let legacy_register = kind == LAZY_HELPER_LEGACY_REGISTER_KIND;
            let command_kind = if legacy_register {
                LAZY_HELPER_REGISTER_KIND
            } else {
                kind
            };
            let Ok(cmd) = LazyHelperCommand::decode_body(command_kind, &body) else {
                break;
            };
            match cmd {
                LazyHelperCommand::ProvideResult { req_id, ok, body } => {
                    reader_state.deliver_provide_result(req_id, ok, body);
                }
                LazyHelperCommand::CancelRegister {
                    registration_id,
                    offer_id,
                } => {
                    reader_state.cancel_pending_register(registration_id, offer_id);
                }
                LazyHelperCommand::Register {
                    registration_id,
                    offer_id,
                    ..
                } => {
                    if legacy_register {
                        reader_state.write_event(&LazyHelperEvent::Registered {
                            registration_id,
                            offer_id,
                            status: LazyRegisterStatus::Failed,
                            revision: 0,
                        });
                        continue;
                    }
                    reader_state.register_queued(registration_id, offer_id);
                    reader_state.enqueue_command(cmd);
                    unsafe {
                        PostMessageW(hwnd_raw as HWND, WM_LAZY_COMMAND, 0, 0);
                    }
                }
                LazyHelperCommand::Clear { .. } => {
                    reader_state.enqueue_command(cmd);
                    unsafe {
                        PostMessageW(hwnd_raw as HWND, WM_LAZY_COMMAND, 0, 0);
                    }
                }
                LazyHelperCommand::Shutdown => {
                    reader_state.close_registration_input();
                    unsafe {
                        PostMessageW(hwnd_raw as HWND, WM_LAZY_SHUTDOWN, 0, 0);
                    }
                    return;
                }
            }
        }
        reader_state.close_registration_input();
        unsafe {
            PostMessageW(hwnd_raw as HWND, WM_LAZY_SHUTDOWN, 0, 0);
        }
    });

    let mut msg = std::mem::MaybeUninit::<MSG>::zeroed();
    unsafe {
        while GetMessageW(msg.as_mut_ptr(), std::ptr::null_mut(), 0, 0) > 0 {
            let m = msg.assume_init();
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        DestroyWindow(hwnd);
        if class_registered {
            UnregisterClassW(class_name.as_ptr(), std::ptr::null_mut());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailsync_protocol::lazy::LazyHelperCommand;
    use tailsync_protocol::MessageId;

    #[test]
    fn lazy_win_state_preserves_fifo_commands_and_targets_clear() {
        let state = LazyWinState::new();
        let a = MessageId([0xaa; 16]);
        state.enqueue_command(LazyHelperCommand::Register {
            registration_id: 1,
            offer_id: a,
            token: [1; 16],
            expected_revision: 1,
            item_count: 1,
            formats: vec!["CF_UNICODETEXT".into()],
        });
        state.enqueue_command(LazyHelperCommand::Register {
            registration_id: 2,
            offer_id: a,
            token: [2; 16],
            expected_revision: 2,
            item_count: 1,
            formats: vec!["CF_UNICODETEXT".into()],
        });
        state.enqueue_command(LazyHelperCommand::Clear {
            registration_id: 1,
            offer_id: a,
        });

        assert!(matches!(
            state.pop_command(),
            Some(LazyHelperCommand::Register {
                registration_id: 1,
                offer_id,
                ..
            }) if offer_id == a
        ));
        assert!(matches!(
            state.pop_command(),
            Some(LazyHelperCommand::Register {
                registration_id: 2,
                offer_id,
                ..
            }) if offer_id == a
        ));
        assert!(matches!(
            state.pop_command(),
            Some(LazyHelperCommand::Clear {
                registration_id: 1,
                offer_id,
            }) if offer_id == a
        ));

        // Same offer_id with newer registration_id=2 MUST NOT be cleared by stale Clear(1, a).
        *state.active_offer.lock().unwrap() = Some((2, a, vec![(TEXT, "CF_UNICODETEXT".into())]));
        state.clear_active_offer_if_matching(1, a);
        assert_eq!(state.active_offer.lock().unwrap().as_ref().unwrap().0, 2);
        state.clear_active_offer_if_matching(2, a);
        assert!(state.active_offer.lock().unwrap().is_none());
    }

    #[test]
    fn lazy_win_state_drops_unclaimed_late_provide_results() {
        let state = LazyWinState::new();
        assert!(!state.deliver_provide_result(42, true, b"late".to_vec()));
        assert!(state.provide_state.lock().unwrap().results.is_empty());

        state.provide_state.lock().unwrap().in_flight.insert(42);
        assert!(state.deliver_provide_result(42, true, b"ontime".to_vec()));
        assert_eq!(state.provide_state.lock().unwrap().results.len(), 1);
    }

    #[test]
    fn publish_revision_matches_allows_post_boot_zero_and_preserves_cas() {
        // Unconditional history restore (expected == -1) must succeed at sequence 0 after reboot.
        assert!(publish_revision_matches(-1, 0));
        assert!(publish_revision_matches(-1, 7));
        // Conditional remote sync at sequence 0 must succeed while still at 0,
        // and supersede if a local copy advances the sequence to 1.
        assert!(publish_revision_matches(0, 0));
        assert!(!publish_revision_matches(0, 1));
        // Normal CAS checks remain strict.
        assert!(publish_revision_matches(7, 7));
        assert!(!publish_revision_matches(7, 8));
        assert!(!publish_revision_matches(-1, -1));
    }

    #[test]
    fn archive_from_parts_treats_post_boot_zero_empty_as_empty_not_failed() {
        let empty = archive_from_parts(0, 0, vec![], vec![]);
        assert_eq!(empty.original.state, SnapshotState::Empty);
        assert_eq!(empty.original.before, 0);
        assert_eq!(empty.original.after, 0);
        assert_eq!(empty.original.items, 0);

        let unstable = archive_from_parts(0, 1, vec![], vec![]);
        assert_eq!(unstable.original.state, SnapshotState::Unstable);

        let failed = archive_from_parts(-1, 0, vec![], vec![]);
        assert_eq!(failed.original.state, SnapshotState::Failed);

        let stable = archive_from_parts(
            0,
            0,
            vec![NativeFormat {
                item: 0,
                name: "CF_UNICODETEXT".into(),
                state: FormatState::Captured,
                bytes: vec![b'a', 0, 0, 0],
            }],
            vec![],
        );
        assert_eq!(stable.original.state, SnapshotState::Stable);
        assert_eq!(stable.original.items, 1);
    }
}
