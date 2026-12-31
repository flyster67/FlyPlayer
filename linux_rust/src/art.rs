//! Asynchronous album art downloader, resizer, ambient color extractor, and disk/memory LRU cache.

use image::imageops::FilterType;
use image::{GenericImageView, ImageFormat, RgbaImage};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::thread::JoinHandle;
use std::time::Duration;

const THUMB_SIZE: u32 = 46;
const COVER_SIZE: u32 = 216;
const MAX_MEMORY_ENTRIES: usize = 48;
const WORKER_THREADS: usize = 2;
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

struct CachedThumb {
    thumb_rgba: Vec<u8>,
    thumb_w: u32,
    thumb_h: u32,
    ambient_rgb: (u8, u8, u8),
}

struct ArtLruCache {
    entries: Vec<(String, CachedThumb)>,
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
        let res = ArtResult {
            url: item.0.clone(),
            thumb_rgba: item.1.thumb_rgba.clone(),
            thumb_w: item.1.thumb_w,
            thumb_h: item.1.thumb_h,
            cover_rgba: Vec::new(),
            cover_w: 0,
            cover_h: 0,
            ambient_rgb: item.1.ambient_rgb,
        };
        self.entries.push(item);
        Some(res)
    }

    fn insert(&mut self, url: String, res: &ArtResult) {
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == &url) {
            self.entries.remove(idx);
        } else if self.entries.len() >= self.cap {
            self.entries.remove(0);
        }
        self.entries.push((
            url,
            CachedThumb {
                thumb_rgba: res.thumb_rgba.clone(),
                thumb_w: res.thumb_w,
                thumb_h: res.thumb_h,
                ambient_rgb: res.ambient_rgb,
            },
        ));
    }

    fn remove(&mut self, url: &str) {
        self.entries.retain(|(k, _)| k != url);
    }
}

pub struct ArtManager {
    cache: Arc<Mutex<ArtLruCache>>,
    in_flight: Arc<Mutex<HashSet<(String, bool)>>>,
    invalidate_gen: Arc<AtomicU64>,
    url_gens: Arc<Mutex<HashMap<String, u64>>>,
    tx: Option<mpsc::Sender<(String, bool, u64)>>,
    on_art: Arc<dyn Fn(ArtResult) + Send + Sync>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
    spawn_once: Once,
    rx: Arc<Mutex<mpsc::Receiver<(String, bool, u64)>>>,
    cache_dir: PathBuf,
    agent: Arc<std::sync::OnceLock<ureq::Agent>>,
}

impl Drop for ArtManager {
    fn drop(&mut self) {
        self.tx.take();
        if let Ok(mut guard) = self.workers.lock() {
            for handle in guard.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

impl ArtManager {
    pub fn evict_except(&self, keep_url: Option<&str>) {
        self.cache
            .lock()
            .unwrap()
            .entries
            .retain(|(url, _)| Some(url.as_str()) == keep_url);
    }
    pub fn new(on_art: Arc<dyn Fn(ArtResult) + Send + Sync>) -> Self {
        Self::with_cache_dir(default_cache_dir(), on_art)
    }

    pub(crate) fn with_cache_dir(
        cache_dir: PathBuf,
        on_art: Arc<dyn Fn(ArtResult) + Send + Sync>,
    ) -> Self {
        let cache = Arc::new(Mutex::new(ArtLruCache::new(MAX_MEMORY_ENTRIES)));
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        let invalidate_gen = Arc::new(AtomicU64::new(0));
        let url_gens = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel::<(String, bool, u64)>();
        let rx = Arc::new(Mutex::new(rx));
        let agent: Arc<std::sync::OnceLock<ureq::Agent>> = Arc::new(std::sync::OnceLock::new());

        Self {
            cache,
            in_flight,
            invalidate_gen,
            url_gens,
            tx: Some(tx),
            on_art,
            workers: Arc::new(Mutex::new(Vec::new())),
            spawn_once: Once::new(),
            rx,
            cache_dir,
            agent,
        }
    }

    fn ensure_workers(&self) {
        self.spawn_once.call_once(|| {
            let mut spawned = Vec::with_capacity(WORKER_THREADS);
            for _ in 0..WORKER_THREADS {
                let rx_ref = Arc::clone(&self.rx);
                let cache_ref = Arc::clone(&self.cache);
                let in_flight_ref = Arc::clone(&self.in_flight);
                let url_gens_ref = Arc::clone(&self.url_gens);
                let on_art_ref = Arc::clone(&self.on_art);
                let cache_dir_ref = self.cache_dir.clone();
                let agent_ref = Arc::clone(&self.agent);

                if let Ok(handle) = std::thread::Builder::new()
                    .name("art-worker".into())
                    .stack_size(256 * 1024)
                    .spawn(move || loop {
                        let job = {
                            let Ok(guard) = rx_ref.lock() else { break };
                            guard.recv()
                        };
                        let Ok((url, include_cover, gen)) = job else { break;
                        };

                        let is_stale = |url: &str| {
                            url_gens_ref
                                .lock()
                                .ok()
                                .and_then(|g| g.get(url).copied())
                                .unwrap_or(0)
                                > gen
                        };

                        let result = if is_stale(&url) {
                            None
                        } else {
                            load_from_disk(&cache_dir_ref, &url, include_cover).or_else(|| {
                                let bytes =
                                    if let Some(local_path) = url.strip_prefix("local-art://") {
                                        crate::local_tags::extract_cover_bytes(Path::new(
                                            local_path,
                                        ))?
                                    } else {
                                        let agent = agent_ref.get_or_init(|| {
                                            ureq::AgentBuilder::new()
                                                .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
                                                .build()
                                        });
                                        download_bytes(agent, &url)?
                                    };
                                let decoded = process_image_bytes(&bytes).ok();
                                drop(bytes);
                                crate::types::trim_allocator();
                                if is_stale(&url) {
                                    return None;
                                }
                                let decoded = decoded?;
                                save_to_disk(&cache_dir_ref, &url, &decoded.thumb, &decoded.cover);
                                Some(result_from_images(
                                    &url,
                                    decoded.thumb,
                                    include_cover.then_some(decoded.cover),
                                ))
                            })
                        };

                        let stale = is_stale(&url);
                        if !stale {
                            if let Some(art) = &result {
                                if let Ok(mut guard) = cache_ref.lock() {
                                    guard.insert(url.clone(), art);
                                }
                            }
                            if let Ok(mut guard) = in_flight_ref.lock() {
                                guard.remove(&(url, include_cover));
                            }
                            if let Some(art) = result {
                                on_art_ref(art);
                            }
                        }
                    })
                {
                    spawned.push(handle);
                }
            }
            if let Ok(mut guard) = self.workers.lock() {
                *guard = spawned;
            }
        });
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
        self.enqueue(key, false);
    }

    pub fn request_cover(&self, url: &str) {
        self.enqueue(url, true);
    }

    pub fn invalidate(&self, url: &str) {
        let key = url.trim();
        if key.is_empty() {
            return;
        }
        let next_gen = self.invalidate_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut guard) = self.url_gens.lock() {
            guard.insert(key.to_string(), next_gen);
        }
        if let Ok(mut guard) = self.cache.lock() {
            guard.remove(key);
        }
        if let Ok(mut guard) = self.in_flight.lock() {
            let owned = key.to_string();
            guard.remove(&(owned.clone(), false));
            guard.remove(&(owned, true));
        }
        let (thumb_path, cover_path) = cache_paths(&self.cache_dir, key);
        for path in [thumb_path, cover_path] {
            if let Err(err) = fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("Failed to remove cached art {}: {err}", path.display());
                }
            }
        }
    }

    fn enqueue(&self, url: &str, include_cover: bool) {
        let key = url.trim();
        if key.is_empty() {
            return;
        }
        self.ensure_workers();
        let gen = self.invalidate_gen.load(Ordering::SeqCst);
        let job_key = (key.to_string(), include_cover);
        {
            let Ok(mut guard) = self.in_flight.lock() else {
                return;
            };
            if !guard.insert(job_key.clone()) {
                return;
            }
        }
        if let Some(tx) = &self.tx {
            if tx.send((job_key.0.clone(), job_key.1, gen)).is_err() {
                if let Ok(mut guard) = self.in_flight.lock() {
                    guard.remove(&job_key);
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
    thumb: RgbaImage,
    cover: RgbaImage,
}

fn process_image_bytes(bytes: &[u8]) -> Result<DecodedArt, String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("Image decode error: {e}"))?;
    let (w, h) = img.dimensions();
    let side = w.min(h);
    if side == 0 {
        return Err("Empty image dimensions".to_string());
    }
    let cropped = img.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    let rgba = cropped.to_rgba8();
    drop(img);
    let cover = image::imageops::resize(&rgba, COVER_SIZE, COVER_SIZE, FilterType::Triangle);
    let thumb = image::imageops::resize(&cover, THUMB_SIZE, THUMB_SIZE, FilterType::Triangle);
    Ok(DecodedArt { thumb, cover })
}

fn result_from_images(url: &str, thumb: RgbaImage, cover: Option<RgbaImage>) -> ArtResult {
    let ambient_rgb = extract_ambient_rgb(thumb.as_raw());
    let (cover_rgba, cover_w, cover_h) = cover
        .map(|cover| {
            let (w, h) = cover.dimensions();
            (cover.into_raw(), w, h)
        })
        .unwrap_or_default();

    ArtResult {
        url: url.to_string(),
        thumb_w: thumb.width(),
        thumb_h: thumb.height(),
        thumb_rgba: thumb.into_raw(),
        cover_rgba,
        cover_w,
        cover_h,
        ambient_rgb,
    }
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
    let mut bytes = Vec::new();
    if img
        .write_to(&mut std::io::Cursor::new(&mut bytes), ImageFormat::Png)
        .is_ok()
    {
        let _ = crate::fs_safe::atomic_write_bytes(path, &bytes);
    }
}

fn load_from_disk(dir: &Path, url: &str, include_cover: bool) -> Option<ArtResult> {
    let (thumb_path, cover_path) = cache_paths(dir, url);
    let (path, size) = if include_cover {
        (cover_path, COVER_SIZE)
    } else {
        (thumb_path, THUMB_SIZE)
    };
    let rgba = image::open(path).ok()?.into_rgba8();
    if rgba.dimensions() != (size, size) {
        return None;
    }

    let (thumb, cover) = if include_cover {
        (
            image::imageops::resize(&rgba, THUMB_SIZE, THUMB_SIZE, FilterType::Triangle),
            Some(rgba),
        )
    } else {
        (rgba, None)
    };
    Some(result_from_images(url, thumb, cover))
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
    use image::{DynamicImage, Rgba};
    use std::io::Cursor;

    #[test]
    fn png_atomic_write_replaces_complete_image_and_cleans_failed_rename() {
        let job = crate::fs_safe::TempJobDir::new("art-atomic").unwrap();
        let path = job.path().join("cover.png");
        let first = RgbaImage::from_pixel(8, 6, Rgba([25, 110, 235, 255]));
        write_png_atomic(&path, &first);
        let original = fs::read(&path).unwrap();
        #[cfg(unix)]
        let original_file = fs::File::open(&path).unwrap();
        assert_eq!(image::guess_format(&original).unwrap(), ImageFormat::Png);
        assert_eq!(
            image::load_from_memory(&original).unwrap().to_rgba8(),
            first
        );

        let replacement = RgbaImage::from_pixel(4, 3, Rgba([220, 40, 50, 255]));
        write_png_atomic(&path, &replacement);
        assert_eq!(image::open(&path).unwrap().to_rgba8(), replacement);
        #[cfg(unix)]
        assert_eq!(
            image::load(std::io::BufReader::new(original_file), ImageFormat::Png)
                .unwrap()
                .to_rgba8(),
            first
        );

        let directory = job.path().join("directory.png");
        fs::create_dir(&directory).unwrap();
        write_png_atomic(&directory, &first);
        assert!(directory.is_dir());
        let mut names: Vec<_> = fs::read_dir(job.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["cover.png", "directory.png"]);
    }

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
        let decoded = process_image_bytes(&png_bytes).expect("decode and resize");
        let art = result_from_images(url, decoded.thumb.clone(), Some(decoded.cover.clone()));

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
        let tmp_dir =
            std::env::temp_dir().join(format!("flyplayer_art_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        save_to_disk(&tmp_dir, url, &decoded.thumb, &decoded.cover);
        let (_, cover_path) = cache_paths(&tmp_dir, url);
        fs::remove_file(&cover_path).expect("remove cover for thumb-only cache hit");
        let reloaded_thumb = load_from_disk(&tmp_dir, url, false).expect("reload thumb from disk");
        write_png_atomic(&cover_path, &decoded.cover);
        let (thumb_path, _) = cache_paths(&tmp_dir, url);
        fs::remove_file(thumb_path).expect("remove thumb for cover-only cache hit");
        let reloaded_cover = load_from_disk(&tmp_dir, url, true).expect("reload cover from disk");
        let _ = fs::remove_dir_all(&tmp_dir);

        assert_eq!(reloaded_thumb.thumb_w, THUMB_SIZE);
        assert_eq!(reloaded_thumb.cover_w, 0);
        assert_eq!(reloaded_thumb.cover_h, 0);
        assert!(reloaded_thumb.cover_rgba.is_empty());
        assert_eq!(reloaded_cover.cover_w, COVER_SIZE);
        assert_eq!(reloaded_thumb.thumb_rgba, art.thumb_rgba);
        assert_eq!(reloaded_cover.cover_rgba, art.cover_rgba);
        assert_eq!(reloaded_thumb.ambient_rgb, art.ambient_rgb);
    }

    #[test]
    fn lru_cache_caps_at_48_and_returns_thumbnails_only() {
        let mut cache = ArtLruCache::new(MAX_MEMORY_ENTRIES);
        let thumb_rgba = vec![7; (THUMB_SIZE * THUMB_SIZE * 4) as usize];
        for i in 0..=MAX_MEMORY_ENTRIES {
            cache.insert(
                format!("url-{i}"),
                &ArtResult {
                    url: format!("url-{i}"),
                    thumb_rgba: thumb_rgba.clone(),
                    thumb_w: THUMB_SIZE,
                    thumb_h: THUMB_SIZE,
                    cover_rgba: vec![9; (COVER_SIZE * COVER_SIZE * 4) as usize],
                    cover_w: COVER_SIZE,
                    cover_h: COVER_SIZE,
                    ambient_rgb: (1, 2, 3),
                },
            );
        }

        assert_eq!(cache.entries.len(), MAX_MEMORY_ENTRIES);
        assert!(cache.get("url-0").is_none());
        let cached = cache.get("url-1").expect("entry remains cached");
        assert_eq!(cached.thumb_rgba, thumb_rgba);
        assert_eq!(cached.thumb_w, THUMB_SIZE);
        assert_eq!(cached.thumb_h, THUMB_SIZE);
        assert!(cached.cover_rgba.is_empty());
        assert_eq!((cached.cover_w, cached.cover_h), (0, 0));
        assert_eq!(cached.ambient_rgb, (1, 2, 3));
    }

    #[test]
    fn invalidate_evicts_memory_lru_and_disk_pngs() {
        let tmp_dir =
            std::env::temp_dir().join(format!("flyplayer_art_invalidate_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);

        let manager = ArtManager::with_cache_dir(tmp_dir.clone(), Arc::new(|_| {}));
        let url = "local-art:///tmp/song.mp3";
        let thumb = RgbaImage::new(THUMB_SIZE, THUMB_SIZE);
        let cover = RgbaImage::new(COVER_SIZE, COVER_SIZE);
        save_to_disk(&tmp_dir, url, &thumb, &cover);

        let art = ArtResult {
            url: url.to_string(),
            thumb_rgba: vec![1; (THUMB_SIZE * THUMB_SIZE * 4) as usize],
            thumb_w: THUMB_SIZE,
            thumb_h: THUMB_SIZE,
            cover_rgba: Vec::new(),
            cover_w: 0,
            cover_h: 0,
            ambient_rgb: (10, 20, 30),
        };
        if let Ok(mut guard) = manager.cache.lock() {
            guard.insert(url.to_string(), &art);
        }
        if let Ok(mut guard) = manager.in_flight.lock() {
            guard.insert((url.to_string(), false));
            guard.insert((url.to_string(), true));
        }

        let (thumb_path, cover_path) = cache_paths(&tmp_dir, url);
        assert!(thumb_path.exists());
        assert!(cover_path.exists());
        assert!(manager.get_cached(url).is_some());

        manager.invalidate(&format!("  {url}  "));

        assert!(manager.get_cached(url).is_none());
        assert!(!thumb_path.exists());
        assert!(!cover_path.exists());
        if let Ok(guard) = manager.in_flight.lock() {
            assert!(!guard.contains(&(url.to_string(), false)));
            assert!(!guard.contains(&(url.to_string(), true)));
        }

        // Calling invalidate again when files are already absent should be a no-op.
        manager.invalidate(url);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn worker_drops_stale_art_queued_before_invalidate() {
        let tmp_dir =
            std::env::temp_dir().join(format!("flyplayer_art_stale_gen_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);

        let delivered = Arc::new(Mutex::new(Vec::new()));
        let delivered_cb = Arc::clone(&delivered);
        let url = "https://example.com/stale.png";
        let thumb = RgbaImage::new(THUMB_SIZE, THUMB_SIZE);
        let cover = RgbaImage::new(COVER_SIZE, COVER_SIZE);
        save_to_disk(&tmp_dir, url, &thumb, &cover);

        let manager = ArtManager::with_cache_dir(
            tmp_dir.clone(),
            Arc::new(move |art| {
                delivered_cb.lock().unwrap().push(art.url);
            }),
        );
        // Send a pre-invalidate job directly with gen = 0, then invalidate before spawning workers.
        {
            let tx = manager.tx.as_ref().unwrap().clone();
            tx.send((url.to_string(), false, 0)).unwrap();
        }
        manager.invalidate(url);
        // Re-save disk image to prove the stale job is skipped via generation check (not missing file).
        save_to_disk(&tmp_dir, url, &thumb, &cover);
        manager.ensure_workers();
        drop(manager);

        assert!(delivered.lock().unwrap().is_empty());
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
