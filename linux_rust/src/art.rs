//! Asynchronous album art downloader, resizer, ambient color extractor, and disk/memory LRU cache.

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat, RgbaImage};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Read};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const THUMB_SIZE: u32 = 46;
const COVER_SIZE: u32 = 216;
const MAX_MEMORY_ENTRIES: usize = 100;
const WORKER_THREADS: usize = 3;
const REQUEST_TIMEOUT_SECS: u64 = 5;
const MAX_DOWNLOAD_BYTES: u64 = 15 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ArtResult {
    pub url: String,
    pub thumb_rgba: Vec<u8>,
    pub thumb_w: u32,
    pub thumb_h: u32,
    pub cover_rgba: Vec<u8>,
    pub cover_w: u32,
    pub cover_h: u32,
    pub ambient_rgb: (u8, u8, u8),
}

struct ArtLruCache {
    entries: Vec<(String, ArtResult)>,
    cap: usize,
}

impl ArtLruCache {
    fn new(cap: usize) -> Self {
        Self {
            entries: Vec::new(),
            cap,
        }
    }

    fn get(&mut self, url: &str) -> Option<ArtResult> {
        let idx = self.entries.iter().position(|(k, _)| k == url)?;
        let item = self.entries.remove(idx);
        let res = item.1.clone();
        self.entries.push(item);
        Some(res)
    }

    fn insert(&mut self, url: String, res: ArtResult) {
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == &url) {
            self.entries.remove(idx);
        } else if self.entries.len() >= self.cap {
            self.entries.remove(0);
        }
        self.entries.push((url, res));
    }
}

pub struct ArtManager {
    cache: Arc<Mutex<ArtLruCache>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    tx: Option<mpsc::Sender<String>>,
    on_art: Arc<dyn Fn(ArtResult) + Send + Sync>,
    workers: Vec<JoinHandle<()>>,
}

impl Drop for ArtManager {
    fn drop(&mut self) {
        self.tx.take();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

impl ArtManager {
    pub fn new(on_art: Arc<dyn Fn(ArtResult) + Send + Sync>) -> Self {
        Self::with_cache_dir(default_cache_dir(), on_art)
    }

    pub(crate) fn with_cache_dir(
        cache_dir: PathBuf,
        on_art: Arc<dyn Fn(ArtResult) + Send + Sync>,
    ) -> Self {
        let cache = Arc::new(Mutex::new(ArtLruCache::new(MAX_MEMORY_ENTRIES)));
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        let (tx, rx) = mpsc::channel::<String>();
        let rx = Arc::new(Mutex::new(rx));

        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .build();

        let mut workers = Vec::with_capacity(WORKER_THREADS);
        for _ in 0..WORKER_THREADS {
            let rx_ref = Arc::clone(&rx);
            let cache_ref = Arc::clone(&cache);
            let in_flight_ref = Arc::clone(&in_flight);
            let on_art_ref = Arc::clone(&on_art);
            let cache_dir_ref = cache_dir.clone();
            let agent_ref = agent.clone();

            workers.push(thread::spawn(move || loop {
                let job = {
                    let Ok(guard) = rx_ref.lock() else { break };
                    guard.recv()
                };
                let Ok(url) = job else { break };

                let result = load_from_disk(&cache_dir_ref, &url).or_else(|| {
                    let bytes = download_bytes(&agent_ref, &url)?;
                    let decoded = process_image_bytes(&url, &bytes).ok()?;
                    save_to_disk(&cache_dir_ref, &url, &decoded.thumb, &decoded.cover);
                    Some(decoded.result)
                });

                if let Ok(mut guard) = in_flight_ref.lock() {
                    guard.remove(&url);
                }

                if let Some(art) = result {
                    if let Ok(mut guard) = cache_ref.lock() {
                        guard.insert(url, art.clone());
                    }
                    on_art_ref(art);
                }
            }));
        }

        Self {
            cache,
            in_flight,
            tx: Some(tx),
            on_art,
            workers,
        }
    }

    pub fn get_cached(&self, url: &str) -> Option<ArtResult> {
        let key = url.trim();
        if key.is_empty() {
            return None;
        }
        self.cache.lock().ok()?.get(key)
    }

    pub fn request(&self, url: &str) {
        let key = url.trim();
        if key.is_empty() {
            return;
        }
        if let Some(cached) = self.get_cached(key) {
            (self.on_art)(cached);
            return;
        }
        {
            let Ok(mut guard) = self.in_flight.lock() else {
                return;
            };
            if !guard.insert(key.to_string()) {
                return;
            }
        }
        if let Some(tx) = &self.tx {
            if tx.send(key.to_string()).is_err() {
                if let Ok(mut guard) = self.in_flight.lock() {
                    guard.remove(key);
                }
            }
        }
    }
}

fn default_cache_dir() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(unix)]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from(".cache"));
    base.join("flyplayer").join("art")
}

fn is_mp4_url(url: &str) -> bool {
    url.split('?')
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase()
        .ends_with(".mp4")
}

fn download_bytes(agent: &ureq::Agent, url: &str) -> Option<Vec<u8>> {
    if is_mp4_url(url) || (!url.starts_with("http://") && !url.starts_with("https://")) {
        return None;
    }
    let resp = agent.get(url).call().ok()?;
    let mut buf = Vec::new();
    resp.into_reader()
        .take(MAX_DOWNLOAD_BYTES)
        .read_to_end(&mut buf)
        .ok()?;
    Some(buf)
}

struct DecodedArt {
    result: ArtResult,
    thumb: RgbaImage,
    cover: RgbaImage,
}

fn process_image_bytes(url: &str, bytes: &[u8]) -> Result<DecodedArt, String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("Image decode error: {e}"))?;
    let (w, h) = img.dimensions();
    let side = w.min(h);
    if side == 0 {
        return Err("Empty image dimensions".to_string());
    }
    let cropped = img.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    let rgba = cropped.to_rgba8();
    let cover = image::imageops::resize(&rgba, COVER_SIZE, COVER_SIZE, FilterType::Triangle);
    let thumb = image::imageops::resize(&cover, THUMB_SIZE, THUMB_SIZE, FilterType::Triangle);
    let ambient_rgb = extract_ambient_rgb(thumb.as_raw());

    let result = ArtResult {
        url: url.to_string(),
        thumb_rgba: thumb.as_raw().clone(),
        thumb_w: thumb.width(),
        thumb_h: thumb.height(),
        cover_rgba: cover.as_raw().clone(),
        cover_w: cover.width(),
        cover_h: cover.height(),
        ambient_rgb,
    };
    Ok(DecodedArt {
        result,
        thumb,
        cover,
    })
}

fn url_hash(url: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in url.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn cache_paths(dir: &Path, url: &str) -> (PathBuf, PathBuf) {
    let key = url_hash(url);
    (
        dir.join(format!("{key:016x}_thumb.png")),
        dir.join(format!("{key:016x}_cover.png")),
    )
}

fn save_to_disk(dir: &Path, url: &str, thumb: &RgbaImage, cover: &RgbaImage) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let (thumb_path, cover_path) = cache_paths(dir, url);
    write_png_atomic(&thumb_path, thumb);
    write_png_atomic(&cover_path, cover);
}

fn write_png_atomic(path: &Path, img: &RgbaImage) {
    let Some(parent) = path.parent() else { return };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let tmp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
    let Ok(file) = File::create(&tmp) else { return };
    let mut writer = BufWriter::new(file);
    if DynamicImage::ImageRgba8(img.clone())
        .write_to(&mut writer, ImageFormat::Png)
        .is_ok()
    {
        drop(writer);
        let _ = fs::rename(&tmp, path);
    } else {
        drop(writer);
        let _ = fs::remove_file(&tmp);
    }
}

fn load_from_disk(dir: &Path, url: &str) -> Option<ArtResult> {
    let (thumb_path, cover_path) = cache_paths(dir, url);
    let thumb_bytes = fs::read(&thumb_path).ok()?;
    let cover_bytes = fs::read(&cover_path).ok()?;
    let thumb = image::load_from_memory_with_format(&thumb_bytes, ImageFormat::Png)
        .ok()?
        .to_rgba8();
    let cover = image::load_from_memory_with_format(&cover_bytes, ImageFormat::Png)
        .ok()?
        .to_rgba8();

    if thumb.dimensions() != (THUMB_SIZE, THUMB_SIZE)
        || cover.dimensions() != (COVER_SIZE, COVER_SIZE)
    {
        return None;
    }

    let ambient_rgb = extract_ambient_rgb(thumb.as_raw());
    Some(ArtResult {
        url: url.to_string(),
        thumb_w: thumb.width(),
        thumb_h: thumb.height(),
        thumb_rgba: thumb.into_raw(),
        cover_w: cover.width(),
        cover_h: cover.height(),
        cover_rgba: cover.into_raw(),
        ambient_rgb,
    })
}

pub(crate) fn extract_ambient_rgb(rgba: &[u8]) -> (u8, u8, u8) {
    const HUE_BINS: usize = 24;
    let mut bin_weights = [0.0f32; HUE_BINS];
    let mut bin_rgb = [(0.0f32, 0.0f32, 0.0f32); HUE_BINS];
    let mut gray_sum = 0.0f32;
    let mut gray_count = 0.0f32;

    for px in rgba.as_chunks::<4>().0 {
        if px[3] < 128 {
            continue;
        }
        let r = px[0] as f32 / 255.0;
        let g = px[1] as f32 / 255.0;
        let b = px[2] as f32 / 255.0;
        let (h, s, v) = rgb_to_hsv(r, g, b);

        gray_sum += (r + g + b) / 3.0;
        gray_count += 1.0;

        if v < 0.12 || s < 0.14 {
            continue;
        }

        let bin = ((h / 360.0) * HUE_BINS as f32).floor() as usize % HUE_BINS;
        let weight = s * s * (0.4 + 0.6 * v) * (1.0 - (v - 0.55).abs() * 0.5);
        bin_weights[bin] += weight;
        bin_rgb[bin].0 += r * weight;
        bin_rgb[bin].1 += g * weight;
        bin_rgb[bin].2 += b * weight;
    }

    let best_bin = bin_weights
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(i, _)| i)
        .unwrap_or(0);

    let best_w = bin_weights[best_bin];
    if best_w <= 0.0 {
        let avg = if gray_count > 0.0 {
            gray_sum / gray_count
        } else {
            0.25
        };
        let c = (avg.clamp(0.18, 0.42) * 255.0).round() as u8;
        return (c, c, c);
    }

    let r = bin_rgb[best_bin].0 / best_w;
    let g = bin_rgb[best_bin].1 / best_w;
    let b = bin_rgb[best_bin].2 / best_w;
    let (h, s, v) = rgb_to_hsv(r, g, b);
    let (sr, sg, sb) = hsv_to_rgb(h, s.clamp(0.30, 0.72), v.clamp(0.38, 0.66));

    (
        (sr * 255.0).round() as u8,
        (sg * 255.0).round() as u8,
        (sb * 255.0).round() as u8,
    )
}

fn rgb_to_hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let s = if max > 0.0 { delta / max } else { 0.0 };
    let h = if delta <= 1e-6 {
        0.0
    } else if (max - r).abs() < 1e-6 {
        60.0 * (((g - b) / delta).rem_euclid(6.0))
    } else if (max - g).abs() < 1e-6 {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };
    (h, s, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let c = v * s;
    let x = c * (1.0 - (((h / 60.0) % 2.0) - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match (h / 60.0).floor() as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r1 + m, g1 + m, b1 + m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;
    use std::io::Cursor;

    #[test]
    fn resizes_and_roundtrips_png_with_dominant_ambient_rgb() {
        // Generate an off-square 320x180 image dominated by vibrant blue with a gray border.
        let mut raw = RgbaImage::new(320, 180);
        for y in 0..180 {
            for x in 0..320 {
                let px = if !(40..280).contains(&x) {
                    Rgba([30, 30, 32, 255])
                } else {
                    Rgba([25, 110, 235, 255])
                };
                raw.put_pixel(x, y, px);
            }
        }

        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(raw)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode test PNG");

        let url = "https://example.com/test_cover.png";
        let decoded = process_image_bytes(url, &png_bytes).expect("decode and resize");
        let art = decoded.result;

        assert_eq!(art.thumb_w, THUMB_SIZE);
        assert_eq!(art.thumb_h, THUMB_SIZE);
        assert_eq!(art.thumb_rgba.len(), (THUMB_SIZE * THUMB_SIZE * 4) as usize);
        assert_eq!(art.cover_w, COVER_SIZE);
        assert_eq!(art.cover_h, COVER_SIZE);
        assert_eq!(art.cover_rgba.len(), (COVER_SIZE * COVER_SIZE * 4) as usize);

        let (ar, ag, ab) = art.ambient_rgb;
        assert!(
            ab > ag && ag > ar,
            "expected blue-dominant ambient RGB, got ({ar}, {ag}, {ab})"
        );
        assert!(
            (90..=180).contains(&ab),
            "expected subtle ambient brightness, got {ab}"
        );

        // Verify disk PNG roundtrip preserves dimensions and ambient RGB.
        let tmp_dir = std::env::temp_dir().join(format!("flyplayer_art_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        save_to_disk(&tmp_dir, url, &decoded.thumb, &decoded.cover);
        let reloaded = load_from_disk(&tmp_dir, url).expect("reload PNGs from disk");
        let _ = fs::remove_dir_all(&tmp_dir);

        assert_eq!(reloaded.thumb_w, THUMB_SIZE);
        assert_eq!(reloaded.cover_w, COVER_SIZE);
        assert_eq!(reloaded.thumb_rgba, art.thumb_rgba);
        assert_eq!(reloaded.cover_rgba, art.cover_rgba);
        assert_eq!(reloaded.ambient_rgb, art.ambient_rgb);
    }
}
