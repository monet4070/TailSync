//! Minimal safe Rust bindings to TailSync's statically linked, hardened libopus 1.6.1.
use std::{
    ffi::{c_int, CStr},
    fmt,
    ptr::NonNull,
};

pub mod ffi {
    use std::ffi::{c_char, c_int};

    #[repr(C)]
    pub struct OpusEncoder {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct OpusDecoder {
        _private: [u8; 0],
    }

    pub const OPUS_OK: c_int = 0;
    pub const OPUS_BAD_ARG: c_int = -1;
    pub const OPUS_BUFFER_TOO_SMALL: c_int = -2;
    pub const OPUS_INTERNAL_ERROR: c_int = -3;
    pub const OPUS_INVALID_PACKET: c_int = -4;
    pub const OPUS_UNIMPLEMENTED: c_int = -5;
    pub const OPUS_INVALID_STATE: c_int = -6;
    pub const OPUS_ALLOC_FAIL: c_int = -7;

    pub const OPUS_AUTO: c_int = -1000;
    pub const OPUS_BITRATE_MAX: c_int = -1;

    pub const OPUS_APPLICATION_VOIP: c_int = 2048;
    pub const OPUS_APPLICATION_AUDIO: c_int = 2049;
    pub const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;

    pub const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
    pub const OPUS_SET_VBR_REQUEST: c_int = 4006;
    pub const OPUS_SET_INBAND_FEC_REQUEST: c_int = 4012;
    pub const OPUS_SET_PACKET_LOSS_PERC_REQUEST: c_int = 4014;
    pub const OPUS_RESET_STATE: c_int = 4028;

    extern "C" {
        pub fn opus_get_version_string() -> *const c_char;
        pub fn opus_strerror(error: c_int) -> *const c_char;

        pub fn opus_encoder_create(
            fs: i32,
            channels: c_int,
            application: c_int,
            error: *mut c_int,
        ) -> *mut OpusEncoder;
        pub fn opus_encoder_destroy(st: *mut OpusEncoder);
        pub fn opus_encoder_ctl(st: *mut OpusEncoder, request: c_int, ...) -> c_int;
        pub fn opus_encode_float(
            st: *mut OpusEncoder,
            pcm: *const f32,
            frame_size: c_int,
            data: *mut u8,
            max_data_bytes: i32,
        ) -> i32;

        pub fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int)
            -> *mut OpusDecoder;
        pub fn opus_decoder_destroy(st: *mut OpusDecoder);
        pub fn opus_decoder_ctl(st: *mut OpusDecoder, request: c_int, ...) -> c_int;
        pub fn opus_decode_float(
            st: *mut OpusDecoder,
            data: *const u8,
            len: i32,
            pcm: *mut f32,
            frame_size: c_int,
            decode_fec: c_int,
        ) -> c_int;

        pub fn opus_packet_parse(
            data: *const u8,
            len: i32,
            out_toc: *mut u8,
            frames: *mut *const u8,
            size: *mut i16,
            payload_offset: *mut i32,
        ) -> c_int;
        pub fn opus_packet_get_nb_samples(packet: *const u8, len: i32, fs: i32) -> c_int;
        pub fn opus_packet_has_lbrr(packet: *const u8, len: i32) -> c_int;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error {
    code: c_int,
}

impl Error {
    pub fn code(self) -> c_int {
        self.code
    }
    fn from_code(code: c_int) -> Self {
        Self { code }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = unsafe {
            let ptr = ffi::opus_strerror(self.code);
            if ptr.is_null() {
                "unknown opus error"
            } else {
                CStr::from_ptr(ptr).to_str().unwrap_or("unknown opus error")
            }
        };
        write!(f, "libopus error ({}): {msg}", self.code)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub fn version() -> &'static str {
    unsafe {
        let ptr = ffi::opus_get_version_string();
        if ptr.is_null() {
            "libopus unknown"
        } else {
            CStr::from_ptr(ptr).to_str().unwrap_or("libopus unknown")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Application {
    Voip = ffi::OPUS_APPLICATION_VOIP,
    Audio = ffi::OPUS_APPLICATION_AUDIO,
    LowDelay = ffi::OPUS_APPLICATION_RESTRICTED_LOWDELAY,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Channels {
    Mono = 1,
    Stereo = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bitrate {
    Auto,
    Max,
    Bits(i32),
}

pub struct Encoder {
    raw: NonNull<ffi::OpusEncoder>,
    channels: usize,
}

// libopus encoder state holds no thread-local data; exclusive &mut access is Send-safe.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(sample_rate: u32, channels: Channels, application: Application) -> Result<Self> {
        let fs = i32::try_from(sample_rate).map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
        let mut err = 0;
        let ptr = unsafe {
            ffi::opus_encoder_create(fs, channels as c_int, application as c_int, &mut err)
        };
        if err != ffi::OPUS_OK {
            return Err(Error::from_code(err));
        }
        let raw = NonNull::new(ptr).ok_or_else(|| Error::from_code(ffi::OPUS_ALLOC_FAIL))?;
        Ok(Self {
            raw,
            channels: channels as usize,
        })
    }

    pub fn set_bitrate(&mut self, value: Bitrate) -> Result<()> {
        let raw_bits: c_int = match value {
            Bitrate::Auto => ffi::OPUS_AUTO,
            Bitrate::Max => ffi::OPUS_BITRATE_MAX,
            Bitrate::Bits(bits) => bits,
        };
        let rc = unsafe {
            ffi::opus_encoder_ctl(self.raw.as_ptr(), ffi::OPUS_SET_BITRATE_REQUEST, raw_bits)
        };
        check_ok(rc)
    }

    pub fn set_vbr(&mut self, enabled: bool) -> Result<()> {
        let flag: c_int = i32::from(enabled);
        let rc =
            unsafe { ffi::opus_encoder_ctl(self.raw.as_ptr(), ffi::OPUS_SET_VBR_REQUEST, flag) };
        check_ok(rc)
    }

    pub fn set_inband_fec(&mut self, enabled: bool) -> Result<()> {
        let flag: c_int = i32::from(enabled);
        let rc = unsafe {
            ffi::opus_encoder_ctl(self.raw.as_ptr(), ffi::OPUS_SET_INBAND_FEC_REQUEST, flag)
        };
        check_ok(rc)
    }

    pub fn set_packet_loss_perc(&mut self, percentage: i32) -> Result<()> {
        let rc = unsafe {
            ffi::opus_encoder_ctl(
                self.raw.as_ptr(),
                ffi::OPUS_SET_PACKET_LOSS_PERC_REQUEST,
                percentage as c_int,
            )
        };
        check_ok(rc)
    }

    pub fn encode_float(&mut self, input: &[f32], output: &mut [u8]) -> Result<usize> {
        if !input.len().is_multiple_of(self.channels) {
            return Err(Error::from_code(ffi::OPUS_BAD_ARG));
        }
        let frame_size = c_int::try_from(input.len() / self.channels)
            .map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
        let max_bytes =
            i32::try_from(output.len()).map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
        let rc = unsafe {
            ffi::opus_encode_float(
                self.raw.as_ptr(),
                input.as_ptr(),
                frame_size,
                output.as_mut_ptr(),
                max_bytes,
            )
        };
        if rc < 0 {
            Err(Error::from_code(rc))
        } else {
            Ok(rc as usize)
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { ffi::opus_encoder_destroy(self.raw.as_ptr()) };
    }
}

pub struct Decoder {
    raw: NonNull<ffi::OpusDecoder>,
    channels: usize,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(sample_rate: u32, channels: Channels) -> Result<Self> {
        let fs = i32::try_from(sample_rate).map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
        let mut err = 0;
        let ptr = unsafe { ffi::opus_decoder_create(fs, channels as c_int, &mut err) };
        if err != ffi::OPUS_OK {
            return Err(Error::from_code(err));
        }
        let raw = NonNull::new(ptr).ok_or_else(|| Error::from_code(ffi::OPUS_ALLOC_FAIL))?;
        Ok(Self {
            raw,
            channels: channels as usize,
        })
    }

    pub fn reset_state(&mut self) -> Result<()> {
        let rc = unsafe { ffi::opus_decoder_ctl(self.raw.as_ptr(), ffi::OPUS_RESET_STATE) };
        check_ok(rc)
    }

    pub fn decode_float(&mut self, input: &[u8], output: &mut [f32], fec: bool) -> Result<usize> {
        if !output.len().is_multiple_of(self.channels) {
            return Err(Error::from_code(ffi::OPUS_BAD_ARG));
        }
        let frame_size = c_int::try_from(output.len() / self.channels)
            .map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
        let (data_ptr, len) = if input.is_empty() {
            (std::ptr::null(), 0i32)
        } else {
            let len =
                i32::try_from(input.len()).map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
            (input.as_ptr(), len)
        };
        let rc = unsafe {
            ffi::opus_decode_float(
                self.raw.as_ptr(),
                data_ptr,
                len,
                output.as_mut_ptr(),
                frame_size,
                c_int::from(fec),
            )
        };
        if rc < 0 {
            Err(Error::from_code(rc))
        } else {
            Ok(rc as usize)
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { ffi::opus_decoder_destroy(self.raw.as_ptr()) };
    }
}

/// Validates Opus packet framing and returns the number of Opus frames (1..=48).
pub fn packet_parse_nb_frames(packet: &[u8]) -> Result<usize> {
    if packet.is_empty() {
        return Err(Error::from_code(ffi::OPUS_INVALID_PACKET));
    }
    let len = i32::try_from(packet.len()).map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
    let mut toc = 0u8;
    let mut frames = [std::ptr::null::<u8>(); 48];
    let mut sizes = [0i16; 48];
    let mut payload_offset = 0i32;
    let rc = unsafe {
        ffi::opus_packet_parse(
            packet.as_ptr(),
            len,
            &mut toc,
            frames.as_mut_ptr(),
            sizes.as_mut_ptr(),
            &mut payload_offset,
        )
    };
    if rc < 1 {
        Err(Error::from_code(if rc < 0 {
            rc
        } else {
            ffi::OPUS_INVALID_PACKET
        }))
    } else {
        Ok(rc as usize)
    }
}

pub fn packet_get_nb_samples(packet: &[u8], sample_rate: u32) -> Result<usize> {
    if packet.is_empty() {
        return Err(Error::from_code(ffi::OPUS_INVALID_PACKET));
    }
    let len = i32::try_from(packet.len()).map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
    let fs = i32::try_from(sample_rate).map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
    let rc = unsafe { ffi::opus_packet_get_nb_samples(packet.as_ptr(), len, fs) };
    if rc < 0 {
        Err(Error::from_code(rc))
    } else {
        Ok(rc as usize)
    }
}

/// Uses libopus 1.6.1's native `opus_packet_has_lbrr` to detect in-band FEC.
pub fn packet_has_lbrr(packet: &[u8]) -> Result<bool> {
    if packet.is_empty() {
        return Err(Error::from_code(ffi::OPUS_INVALID_PACKET));
    }
    let len = i32::try_from(packet.len()).map_err(|_| Error::from_code(ffi::OPUS_BAD_ARG))?;
    let rc = unsafe { ffi::opus_packet_has_lbrr(packet.as_ptr(), len) };
    match rc {
        0 => Ok(false),
        1 => Ok(true),
        err => Err(Error::from_code(err)),
    }
}

fn check_ok(rc: c_int) -> Result<()> {
    if rc == ffi::OPUS_OK {
        Ok(())
    } else {
        Err(Error::from_code(rc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_libopus_reports_exact_1_6_1_version() {
        assert_eq!(version(), "libopus 1.6.1");
    }
}
