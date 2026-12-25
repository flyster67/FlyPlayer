//! Singleton miniaudio owner. EOF delivery only sets an atomic flag on the audio
//! thread; call `take_eof()` from the application's control thread to consume it.
//! Stop or advance playback from that thread after EOF to stop the silent device.
//! Control methods require exclusive access, while PCM writes can use `&self`.

use std::ffi::CString;
use std::os::raw::{c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
pub const PCM_RING_FRAMES: u32 = 65_536;
pub const PCM_REBUFFER_FRAMES: u32 = 12_288;
pub const PCM_REBUFFER_BYTES: usize =
    PCM_REBUFFER_FRAMES as usize * CHANNELS as usize * std::mem::size_of::<f32>();
const _: () = assert!(PCM_REBUFFER_BYTES < PCM_RING_SAMPLES as usize * std::mem::size_of::<f32>());
pub const PCM_RING_SAMPLES: u32 = PCM_RING_FRAMES * CHANNELS;
#[allow(dead_code)]
pub const FP_MA_MODE_NONE: i32 = 0;
pub const FP_MA_MODE_FILE: i32 = 1;
pub const FP_MA_MODE_PCM: i32 = 2;

#[allow(dead_code)]
mod ffi {
    use super::{c_char, c_void};

    extern "C" {
        pub fn fp_ma_init() -> i32;
        pub fn fp_ma_uninit();
        pub fn fp_ma_start() -> i32;
        pub fn fp_ma_stop() -> i32;
        pub fn fp_ma_set_volume(volume: f32);
        pub fn fp_ma_set_eof_callback(
            callback: Option<extern "C" fn(*mut c_void)>,
            userdata: *mut c_void,
        );
        pub fn fp_ma_load_file(path: *const c_char) -> i32;
        pub fn fp_ma_unload_file();
        pub fn fp_ma_seek_seconds(seconds: f64) -> i32;
        pub fn fp_ma_get_duration() -> f64;
        pub fn fp_ma_get_position() -> f64;
        pub fn fp_ma_pcm_reset();
        pub fn fp_ma_pcm_push(samples: *const f32, sample_count: u32) -> u32;
        pub fn fp_ma_pcm_mark_eof();
        pub fn fp_ma_pcm_buffered_frames() -> u32;
        pub fn fp_ma_pcm_played_frames() -> u64;
        pub fn fp_ma_is_eof() -> i32;
        pub fn fp_ma_is_playing() -> i32;
        pub fn fp_ma_mode() -> i32;
    }
}

static ENGINE_IN_USE: AtomicBool = AtomicBool::new(false);

extern "C" fn eof_trampoline(userdata: *mut c_void) {
    if !userdata.is_null() {
        // The Box has a stable address and Drop joins the audio thread before freeing it.
        let pending = unsafe { &*userdata.cast::<AtomicBool>() };
        pending.store(true, Ordering::Release);
    }
}

fn clamp_volume(volume: f32) -> f32 {
    if volume.is_nan() {
        0.0
    } else {
        volume.clamp(0.0, 1.0)
    }
}

fn pcm_write_sample_count(sample_count: usize) -> Result<u32, String> {
    if sample_count % CHANNELS as usize != 0 {
        return Err("PCM samples must contain complete stereo frames".into());
    }
    // A single write cannot use more than the ring's capacity. This also makes
    // the usize-to-u32 conversion safe, even for very large input slices.
    Ok(sample_count.min(PCM_RING_SAMPLES as usize) as u32)
}

fn checked_seek_seconds(seconds: f64) -> Result<f64, String> {
    if !seconds.is_finite() || seconds >= u64::MAX as f64 / SAMPLE_RATE as f64 {
        return Err("Seek position must be finite and fit in a PCM frame count".into());
    }
    Ok(seconds.max(0.0))
}

fn check_status(status: i32, operation: &str) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("miniaudio {operation} failed ({status})"))
    }
}

/// Owns the process-wide C shim. A second live owner is rejected so one handle
/// cannot reset or destroy another handle's decoder, ring, or callback storage.
pub struct AudioEngine {
    eof_pending: Box<AtomicBool>,
    volume: AtomicU32,
}

impl AudioEngine {
    pub fn new() -> Result<Self, String> {
        ENGINE_IN_USE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "A miniaudio engine is already active".to_string())?;

        let status = unsafe { ffi::fp_ma_init() };
        if let Err(error) = check_status(status, "initialization") {
            ENGINE_IN_USE.store(false, Ordering::Release);
            return Err(error);
        }

        let engine = Self {
            eof_pending: Box::new(AtomicBool::new(false)),
            volume: AtomicU32::new(1.0_f32.to_bits()),
        };
        unsafe {
            ffi::fp_ma_set_volume(1.0);
            ffi::fp_ma_set_eof_callback(
                Some(eof_trampoline),
                (&*engine.eof_pending as *const AtomicBool)
                    .cast_mut()
                    .cast(),
            );
        }
        Ok(engine)
    }

    pub fn start(&mut self) -> Result<(), String> {
        check_status(unsafe { ffi::fp_ma_start() }, "start")
    }

    /// Pauses the device without discarding the file cursor or buffered PCM.
    pub fn stop(&mut self) -> Result<(), String> {
        check_status(unsafe { ffi::fp_ma_stop() }, "stop")
    }

    /// Loads a local path without starting playback. Interior NULs are rejected.
    pub fn load_file(&mut self, path: &str) -> Result<(), String> {
        if path.is_empty() {
            return Err("Audio file path is empty".into());
        }
        let path =
            CString::new(path).map_err(|_| "Audio file path contains a NUL byte".to_string())?;
        let status = unsafe { ffi::fp_ma_load_file(path.as_ptr()) };
        self.eof_pending.store(false, Ordering::Release);
        check_status(status, "file load")
    }

    pub fn unload_file(&mut self) {
        unsafe { ffi::fp_ma_unload_file() };
        self.eof_pending.store(false, Ordering::Release);
    }

    pub fn seek_seconds(&mut self, seconds: f64) -> Result<(), String> {
        let seconds = checked_seek_seconds(seconds)?;
        let resume = self.is_playing();
        self.stop()?;
        let result = check_status(unsafe { ffi::fp_ma_seek_seconds(seconds) }, "seek");
        if result.is_ok() {
            // Clear the old event while stopped so an EOF at the new cursor
            // cannot race with this store. Restart can immediately publish EOF.
            self.eof_pending.store(false, Ordering::Release);
        }
        let restart = if resume { self.start() } else { Ok(()) };
        result.and(restart)
    }

    pub fn duration(&self) -> f64 {
        unsafe { ffi::fp_ma_get_duration() }
    }

    /// Media position; PCM underrun silence does not advance it.
    pub fn position(&self) -> f64 {
        unsafe { ffi::fp_ma_get_position() }
    }

    pub fn set_volume(&mut self, volume: f32) {
        let volume = clamp_volume(volume);
        unsafe { ffi::fp_ma_set_volume(volume) };
        self.volume.store(volume.to_bits(), Ordering::Release);
    }

    #[allow(dead_code)]
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Acquire))
    }

    /// Stops playback, drops the decoder, and starts an empty PCM stream.
    pub fn pcm_reset(&mut self) {
        unsafe { ffi::fp_ma_pcm_reset() };
        self.eof_pending.store(false, Ordering::Release);
    }

    /// Pushes interleaved stereo f32 samples, returning samples accepted. Retry
    /// the remaining slice when space is available; this never waits for space.
    /// The C shim serializes producers. Writes after `pcm_mark_eof()` return zero.
    pub fn pcm_push(&self, samples: &[f32]) -> Result<usize, String> {
        let count = pcm_write_sample_count(samples.len())?;
        Ok(unsafe { ffi::fp_ma_pcm_push(samples.as_ptr(), count) } as usize)
    }

    pub fn pcm_mark_eof(&mut self) {
        unsafe { ffi::fp_ma_pcm_mark_eof() };
    }

    #[allow(dead_code)]
    pub fn pcm_buffered_frames(&self) -> u32 {
        unsafe { ffi::fp_ma_pcm_buffered_frames() }
    }

    #[allow(dead_code)]
    pub fn pcm_played_frames(&self) -> u64 {
        unsafe { ffi::fp_ma_pcm_played_frames() }
    }

    #[allow(dead_code)]
    pub fn is_eof(&self) -> bool {
        unsafe { ffi::fp_ma_is_eof() != 0 }
    }

    pub fn is_playing(&self) -> bool {
        unsafe { ffi::fp_ma_is_playing() != 0 }
    }

    pub fn mode(&self) -> i32 {
        unsafe { ffi::fp_ma_mode() }
    }

    /// Consumes the EOF notification once. Seeking/loading/resetting clears it.
    pub fn take_eof(&self) -> bool {
        self.eof_pending.swap(false, Ordering::AcqRel)
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        unsafe {
            ffi::fp_ma_stop();
            ffi::fp_ma_set_eof_callback(None, ptr::null_mut());
            ffi::fp_ma_uninit();
        }
        ENGINE_IN_USE.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_rebuffer_threshold() {
        assert_eq!(PCM_REBUFFER_FRAMES, 12_288);
        assert_eq!(PCM_REBUFFER_BYTES, 96 * 1024);
    }

    #[test]
    fn pcm_ring_capacity_and_write_limits() {
        assert_eq!(PCM_RING_FRAMES, 65_536);
        assert_eq!(PCM_RING_SAMPLES, 131_072);
        assert_eq!(
            PCM_RING_SAMPLES as usize * std::mem::size_of::<f32>(),
            512 * 1024
        );
        assert_eq!(pcm_write_sample_count(0), Ok(0));
        assert_eq!(pcm_write_sample_count(2), Ok(2));
        assert_eq!(pcm_write_sample_count(131_072), Ok(131_072));
        assert_eq!(pcm_write_sample_count(131_074), Ok(131_072));
        assert_eq!(pcm_write_sample_count(usize::MAX - 1), Ok(131_072));
        assert!(pcm_write_sample_count(1).is_err());
        assert!(pcm_write_sample_count(131_073).is_err());
    }

    #[test]
    fn frame_math_preserves_stereo_and_seek_bounds() {
        let samples = pcm_write_sample_count(960).unwrap();
        assert_eq!(samples / CHANNELS, 480);
        assert_eq!((samples / CHANNELS) as f64 / SAMPLE_RATE as f64, 0.01);
        assert_eq!(checked_seek_seconds(-5.0), Ok(0.0));
        assert_eq!(checked_seek_seconds(1.25), Ok(1.25));
        for seconds in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            u64::MAX as f64 / SAMPLE_RATE as f64,
        ] {
            assert!(checked_seek_seconds(seconds).is_err());
        }
    }

    #[test]
    fn volume_clamps_including_non_finite_inputs() {
        for (input, expected) in [
            (-1.0, 0.0),
            (0.0, 0.0),
            (0.42, 0.42),
            (1.0, 1.0),
            (2.0, 1.0),
            (f32::NAN, 0.0),
            (f32::NEG_INFINITY, 0.0),
            (f32::INFINITY, 1.0),
        ] {
            assert_eq!(clamp_volume(input), expected);
        }
    }

    #[test]
    fn mode_constants_match_the_c_abi() {
        assert_eq!(
            [FP_MA_MODE_NONE, FP_MA_MODE_FILE, FP_MA_MODE_PCM],
            [0, 1, 2]
        );
    }

    #[test]
    fn eof_trampoline_only_publishes_an_atomic_notification() {
        let pending = AtomicBool::new(false);
        eof_trampoline(ptr::null_mut());
        eof_trampoline((&pending as *const AtomicBool).cast_mut().cast());
        assert!(pending.swap(false, Ordering::AcqRel));
        assert!(!pending.swap(false, Ordering::AcqRel));
    }
}
