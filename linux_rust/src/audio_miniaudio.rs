//! Singleton miniaudio owner. EOF delivery only sets an atomic flag on the audio
//! thread; call `take_eof` from the application's control thread to consume it.
//! Stop or advance playback from that thread after EOF to stop the silent device.
//! Control methods require exclusive access, while PCM writes can use `&self`.

#[cfg(not(windows))]
use std::ffi::CString;
use std::os::raw::c_void;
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
    use super::c_void;

    extern "C" {
        pub fn fp_ma_init() -> i32;
        pub fn fp_ma_uninit();
        pub fn fp_ma_start() -> i32;
        pub fn fp_ma_stop() -> i32;
        pub fn fp_ma_set_volume(volume: f32);
        pub fn fp_ma_set_eq(coeffs: *const crate::eq::BiquadCoeffs, preamp_gain: f32) -> i32;
        pub fn fp_ma_clear_eq();
        pub fn fp_ma_eq_is_allocated() -> i32;
        pub fn fp_ma_test_volume_ramp(
            start: f32,
            target: f32,
            output: *mut f32,
            frames: u32,
        ) -> i32;
        pub fn fp_ma_set_eof_callback(
            callback: Option<extern "C" fn(*mut c_void)>,
            userdata: *mut c_void,
        );
        #[cfg(not(windows))]
        pub fn fp_ma_open_decoder(path: *const std::os::raw::c_char) -> *mut c_void;
        #[cfg(windows)]
        pub fn fp_ma_open_decoder(path: *const u16) -> *mut c_void;
        pub fn fp_ma_close_decoder(decoder: *mut c_void);
        pub fn fp_ma_load_file(decoder: *mut c_void) -> i32;
        pub fn fp_ma_probe_duration(decoder: *mut c_void) -> f64;
        pub fn fp_ma_decode_prefix(decoder: *mut c_void, samples: *mut f32, frames: u32) -> u32;
        pub fn fp_ma_prepare_prefix(samples: *const f32, frames: u32) -> i32;
        pub fn fp_ma_cancel_prefix();
        pub fn fp_ma_transitioned() -> i32;
        pub fn fp_ma_adopt_prefix(decoder: *mut c_void) -> i32;
        pub fn fp_ma_unload_file();
        pub fn fp_ma_seek_seconds(seconds: f64) -> i32;
        pub fn fp_ma_get_position() -> f64;
        pub fn fp_ma_pcm_reset();
        pub fn fp_ma_pcm_push(samples: *const f32, sample_count: u32) -> u32;
        pub fn fp_ma_pcm_mark_eof();
        pub fn fp_ma_pcm_buffered_frames() -> u32;
        pub fn fp_ma_pcm_played_frames() -> u64;
        pub fn fp_ma_is_eof() -> i32;
        pub fn fp_ma_is_playing() -> i32;
        pub fn fp_ma_device_lost() -> i32;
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

#[cfg(any(windows, test))]
fn wide_file_path(path: &str) -> Result<Vec<u16>, String> {
    if path.contains('\0') {
        return Err("Audio file path contains a NUL byte".into());
    }
    Ok(path.encode_utf16().chain(Some(0)).collect())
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

/// A private file decoder. No audio device or singleton state is involved.
pub struct Decoder(*mut c_void);

// Unique ownership moves from the preparation worker to the control thread.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn open(path: &str) -> Result<Self, String> {
        #[cfg(not(windows))]
        let path = CString::new(path).map_err(|_| "Audio file path contains a NUL byte")?;
        #[cfg(windows)]
        let path = wide_file_path(path)?;
        let decoder = unsafe { ffi::fp_ma_open_decoder(path.as_ptr()) };
        if decoder.is_null() {
            return Err("miniaudio could not open the audio file".into());
        }
        Ok(Self(decoder))
    }

    pub fn duration(&mut self) -> f64 {
        unsafe { ffi::fp_ma_probe_duration(self.0) }
    }

    pub fn read_prefix(&mut self, samples: &mut [f32]) -> usize {
        let frames = (samples.len() / CHANNELS as usize) as u32;
        unsafe {
            ffi::fp_ma_decode_prefix(self.0, samples.as_mut_ptr(), frames) as usize
                * CHANNELS as usize
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { ffi::fp_ma_close_decoder(self.0) }
    }
}

/// Owns the process-wide C shim. A second live owner is rejected so one handle
/// cannot reset or destroy another handle's decoder, ring, or callback storage.
pub struct AudioEngine {
    eof_pending: Box<AtomicBool>,
    volume: AtomicU32,
}

impl AudioEngine {
    #[cfg(test)]
    pub(crate) fn headless() -> Self {
        assert!(!ENGINE_IN_USE.swap(true, Ordering::AcqRel));
        Self {
            eof_pending: Box::new(AtomicBool::new(false)),
            volume: AtomicU32::new(1.0_f32.to_bits()),
        }
    }

    pub fn with_volume(volume: f32) -> Result<Self, String> {
        ENGINE_IN_USE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "A miniaudio engine is already active".to_string())?;

        let engine = Self {
            eof_pending: Box::new(AtomicBool::new(false)),
            volume: AtomicU32::new(clamp_volume(volume).to_bits()),
        };
        engine.initialize_device()?;
        Ok(engine)
    }

    pub fn initialize_device(&self) -> Result<(), String> {
        unsafe { ffi::fp_ma_set_volume(self.volume()) };
        check_status(unsafe { ffi::fp_ma_init() }, "initialization")
            .map_err(|e| format!("{e}. Check the audio output and press Play to retry."))?;
        unsafe {
            ffi::fp_ma_set_volume(self.volume());
            ffi::fp_ma_set_eof_callback(
                Some(eof_trampoline),
                (&*self.eof_pending as *const AtomicBool)
                    .cast_mut()
                    .cast(),
            );
        }
        Ok(())
    }

    pub fn device_lost(&self) -> bool {
        unsafe { ffi::fp_ma_device_lost() != 0 }
    }

    pub fn release_device(&mut self) {
        unsafe { ffi::fp_ma_uninit() };
        self.eof_pending.store(false, Ordering::Release);
    }

    pub fn start(&mut self) -> Result<(), String> {
        // A pause can stop the device between callback EOF and the next tick.
        // Resume will deliver that EOF instead of starting an exhausted decoder.
        if self.eof_pending.load(Ordering::Acquire) {
            return Ok(());
        }
        check_status(unsafe { ffi::fp_ma_start() }, "start").map_err(|e| {
            self.release_device();
            format!("{e}. Check the audio output and press Play to retry.")
        })
    }

    /// Pauses the device without discarding the file cursor or buffered PCM.
    pub fn stop(&mut self) -> Result<(), String> {
        check_status(unsafe { ffi::fp_ma_stop() }, "stop")
    }

    /// Loads a local path without starting playback. Interior NULs are rejected.
    pub fn load_file(&mut self, path: &str) -> Result<(), String> {
        let decoder = Decoder::open(path)?;
        check_status(unsafe { ffi::fp_ma_load_file(decoder.0) }, "file load")?;
        std::mem::forget(decoder); // The device now owns this decoder.
        self.eof_pending.store(false, Ordering::Release);
        Ok(())
    }

    pub fn prepare_prefix(&mut self, samples: &[f32]) -> bool {
        let frames = (samples.len() / CHANNELS as usize) as u32;
        unsafe { ffi::fp_ma_prepare_prefix(samples.as_ptr(), frames) != 0 }
    }

    pub fn cancel_prefix(&mut self) {
        unsafe { ffi::fp_ma_cancel_prefix() };
    }

    pub fn transitioned(&self) -> bool {
        unsafe { ffi::fp_ma_transitioned() != 0 }
    }

    pub fn adopt_prefix(&mut self, decoder: Option<Decoder>) -> bool {
        let handle = decoder.as_ref().map_or(ptr::null_mut(), |d| d.0);
        if unsafe { ffi::fp_ma_adopt_prefix(handle) } == 0 {
            return false;
        }
        std::mem::forget(decoder);
        true
    }

    pub fn unload_file(&mut self) {
        unsafe { ffi::fp_ma_unload_file() };
        self.eof_pending.store(false, Ordering::Release);
    }

    pub fn seek_seconds(&mut self, seconds: f64, resume: bool) -> Result<(), String> {
        let seconds = checked_seek_seconds(seconds)?;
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

    /// Media position; PCM underrun silence does not advance it.
    pub fn position(&self) -> f64 {
        unsafe { ffi::fp_ma_get_position() }
    }

    pub fn set_volume(&mut self, volume: f32) {
        let volume = clamp_volume(volume);
        unsafe { ffi::fp_ma_set_volume(volume) };
        self.volume.store(volume.to_bits(), Ordering::Release);
    }

    pub fn set_eq(&mut self, config: &crate::eq::EqConfig) {
        if let Some((coeffs, preamp)) = crate::eq::compute_eq_biquads(config, SAMPLE_RATE as f64) {
            if unsafe { ffi::fp_ma_set_eq(coeffs.as_ptr(), preamp) } != 0 {
                unsafe { ffi::fp_ma_clear_eq() };
            }
        } else {
            unsafe { ffi::fp_ma_clear_eq() };
        }
    }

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

    #[allow(dead_code)]
    pub fn is_playing(&self) -> bool {
        unsafe { ffi::fp_ma_is_playing() != 0 }
    }

    pub fn mode(&self) -> i32 {
        unsafe { ffi::fp_ma_mode() }
    }

    /// Keep EOF pending while paused. Seeking/loading/resetting clears it.
    pub fn take_eof(&self, paused: bool) -> bool {
        !paused && self.eof_pending.swap(false, Ordering::AcqRel)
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
    fn null_backend_cannot_mask_missing_audio_output() {
        extern "C" {
            fn ma_get_backend_from_name(name: *const std::ffi::c_char, backend: *mut u32) -> i32;
            fn ma_is_backend_enabled(backend: u32) -> u32;
        }
        let mut backend = 0;
        unsafe {
            assert_eq!(ma_get_backend_from_name(c"Null".as_ptr(), &mut backend), 0);
            assert_eq!(ma_is_backend_enabled(backend), 0);
        }
    }

    static CALLBACK_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn callback_eq_shelf_rms_and_live_update() {
        extern "C" {
            fn fp_ma_test_eq(decoder: *mut c_void, samples: *mut f32, frames: u32) -> i32;
        }
        let _guard = CALLBACK_TEST.lock().unwrap();
        let mut backend = AudioEngine::headless();
        backend.set_volume(1.0);
        backend.release_device();
        let frames = SAMPLE_RATE as usize;
        let mix: Vec<f32> = (0..frames)
            .flat_map(|frame| {
                let phase = std::f64::consts::TAU * frame as f64 / frames as f64;
                let low = 0.2 * (60.0 * phase).sin() as f32;
                let high = 0.2 * (14000.0 * phase).sin() as f32;
                [low + high, low - high]
            })
            .collect();
        // IEEE-float stereo WAV with the same samples as the PCM ring.
        let path = std::env::temp_dir().join(format!("fp-eq-{}.wav", std::process::id()));
        let mut wav = b"RIFF....WAVEfmt \x10\0\0\0\x03\0\x02\0".to_vec();
        let size = (mix.len() * 4) as u32;
        wav[4..8].copy_from_slice(&(36 + size).to_le_bytes());
        wav.extend(SAMPLE_RATE.to_le_bytes());
        wav.extend((SAMPLE_RATE * 8).to_le_bytes());
        wav.extend(b"\x08\0\x20\0data");
        wav.extend(size.to_le_bytes());
        wav.extend(mix.iter().flat_map(|sample| sample.to_le_bytes()));
        std::fs::write(&path, wav).unwrap();
        let render = || {
            let decoder = Decoder::open(path.to_str().unwrap()).unwrap();
            let mut native = vec![0.0; mix.len()];
            let mut output = mix.clone();
            unsafe {
                assert_eq!(fp_ma_test_eq(decoder.0, native.as_mut_ptr(), frames as u32), 0);
                assert_eq!(fp_ma_test_eq(ptr::null_mut(), output.as_mut_ptr(), frames as u32), 0);
            }
            // Include the very first frame after the discontinuity.
            assert_eq!(native.iter().zip(&output).position(|(a, b)| a != b), None);
            output
        };
        let tone_rms = |samples: &[f32], polarity: f64| {
            let power: f64 = samples[frames..]
                .chunks_exact(2)
                .map(|pair| ((pair[0] as f64 + polarity * pair[1] as f64) * 0.5).powi(2))
                .sum();
            (power / (frames / 2) as f64).sqrt()
        };
        assert_eq!(render(), mix);
        for boost in [12.0, -12.0] {
            let config = crate::eq::EqConfig {
                enabled: true,
                bands: [boost, 0.0, 0.0, 0.0, -boost],
                ..Default::default()
            };
            backend.set_eq(&config);
            let output = render();
            let gain_db =
                |polarity| 20.0 * (tone_rms(&output, polarity) / tone_rms(&mix, polarity)).log10();
            let low = gain_db(1.0);
            let high = gain_db(-1.0);
            let preamp_db = f64::from(config.preamp_db());
            let shift = low - high;
            println!("60 Hz {low:.3} dB, 14 kHz {high:.3} dB, ratio shift {shift:.3} dB");
            assert!((shift - f64::from(boost)).abs() < 0.1, "{shift} dB");
            assert!(((low + high) / 2.0 - preamp_db).abs() < 0.1);
        }
        backend.set_eq(&crate::eq::EqConfig::default());
        assert_eq!(render(), mix);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn measured_callback_transition_has_zero_silent_frames() {
        let _guard = CALLBACK_TEST.lock().unwrap();
        extern "C" {
            fn fp_ma_test_render(
                output: *mut f32,
                split: u32,
                first_frames: u32,
                cancel: i32,
            ) -> i32;
        }
        assert!(!ENGINE_IN_USE.swap(true, Ordering::AcqRel));
        for (start, target) in [(0.0, 1.0), (1.0, 0.0), (0.2, 0.8), (0.8, 0.2)] {
            let mut output = vec![0.0; 600 * 2];
            assert_eq!(
                unsafe { ffi::fp_ma_test_volume_ramp(start, target, output.as_mut_ptr(), 600) },
                0
            );
            let mut previous = start;
            for (frame, samples) in output.chunks_exact(2).enumerate() {
                assert_eq!(samples[0], samples[1]);
                assert!((samples[0] - previous).abs() <= (target - start).abs() / 576.0 + 1e-6);
                if target > start {
                    assert!(samples[0] >= previous);
                } else {
                    assert!(samples[0] <= previous);
                }
                if frame >= 575 {
                    assert_eq!(samples[0], target);
                }
                previous = samples[0];
            }
        }
        let mut config = crate::eq::EqConfig::default();
        assert_eq!(unsafe { ffi::fp_ma_eq_is_allocated() }, 0);
        config.enabled = true;
        config.bands = crate::eq::EqPreset::Rock.bands();
        let (coeffs, preamp) = crate::eq::compute_eq_biquads(&config, SAMPLE_RATE as f64).unwrap();
        assert_eq!(unsafe { ffi::fp_ma_set_eq(coeffs.as_ptr(), preamp) }, 0);
        assert_eq!(unsafe { ffi::fp_ma_eq_is_allocated() }, 1);
        assert_eq!(unsafe { ffi::fp_ma_set_eq(coeffs.as_ptr(), preamp) }, 0);
        unsafe { ffi::fp_ma_clear_eq() };
        assert_eq!(unsafe { ffi::fp_ma_eq_is_allocated() }, 0);
        assert_eq!(unsafe { ffi::fp_ma_set_eq(coeffs.as_ptr(), preamp) }, 0);
        unsafe { ffi::fp_ma_uninit() };
        assert_eq!(unsafe { ffi::fp_ma_eq_is_allocated() }, 0);
        let mut backend = AudioEngine {
            eof_pending: Box::new(AtomicBool::new(true)),
            volume: AtomicU32::new(1.0_f32.to_bits()),
        };
        assert!(!backend.take_eof(true));
        backend.start().expect("resume defers to pending EOF");
        assert!(backend.take_eof(false));
        assert!(!backend.take_eof(false));
        for split in 1..8 {
            for first in 1..8 {
                for cancel in [false, true] {
                    let mut output = [f32::NAN; 16];
                    let switched = unsafe {
                        fp_ma_test_render(output.as_mut_ptr(), split, first, cancel as i32)
                    };
                    assert_eq!(switched, i32::from(!cancel));
                    let (tail, prefix) = output.split_at(first as usize * 2);
                    assert!(tail.iter().all(|&x| x == 0.5));
                    let expected = if cancel { 0.0 } else { -0.5 };
                    assert!(prefix.iter().all(|&x| x == expected));
                }
            }
        }
        // An unsolicited callback after pause must leave the ring untouched.
        let mut output = [f32::NAN; 16];
        assert_eq!(unsafe { fp_ma_test_render(output.as_mut_ptr(), 4, 8, 2) }, 0);
        assert_eq!(output, [0.0; 16]);
        #[cfg(target_os = "linux")]
        {
            extern "C" {
                fn fp_ma_test_disconnect() -> i32;
            }
            assert_eq!(unsafe { fp_ma_test_disconnect() }, 1);
            assert!(backend.device_lost());
            backend.release_device();
            assert!(!backend.device_lost());
        }
        drop(backend);
        crate::audio_engine::tests::light_sleep_native_wake();
    }

    #[test]
    fn windows_audio_paths_preserve_unicode_and_terminate_once() {
        for ext in ["mp3", "flac", "wav"] {
            let path = format!(r"C:\שירים\楽曲 🎧.{ext}");
            let mut wide = wide_file_path(&path).unwrap();
            assert_eq!(wide.pop(), Some(0));
            assert_eq!(String::from_utf16(&wide).unwrap(), path);
        }
        assert!(wide_file_path("file\0.wav").is_err());
    }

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
