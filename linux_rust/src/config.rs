//! INI configuration loading, saving and polling.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const DEFAULT_DISCORD_CLIENT_ID: &str = "1578586205388284147";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundMode {
    Transparent = 0,
    Wallpaper = 1,
    Color = 2,
}

impl Default for BackgroundMode {
    fn default() -> Self {
        BackgroundMode::Transparent
    }
}

impl BackgroundMode {
    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "transparent" | "desktop" => BackgroundMode::Transparent,
            "wallpaper" | "image" => BackgroundMode::Wallpaper,
            "color" | "solid" => BackgroundMode::Color,
            _ => BackgroundMode::Transparent,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            BackgroundMode::Transparent => "transparent",
            BackgroundMode::Wallpaper => "wallpaper",
            BackgroundMode::Color => "color",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontScale {
    Compact = 0,
    Normal = 1,
    Large = 2,
}

impl Default for FontScale {
    fn default() -> Self {
        Self::Normal
    }
}

impl FontScale {
    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "compact" => Self::Compact,
            "large" => Self::Large,
            _ => Self::Normal,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Normal => "normal",
            Self::Large => "large",
        }
    }

    #[allow(dead_code)]
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Compact,
            2 => Self::Large,
            _ => Self::Normal,
        }
    }

    #[allow(dead_code)]
    pub fn factor(&self) -> f32 {
        match self {
            Self::Compact => 0.90,
            Self::Normal => 1.0,
            Self::Large => 1.12,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiDensity {
    Compact = 0,
    Normal = 1,
}

impl Default for UiDensity {
    fn default() -> Self {
        Self::Compact
    }
}

impl UiDensity {
    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "normal" => Self::Normal,
            _ => Self::Compact,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Normal => "normal",
        }
    }

    #[allow(dead_code)]
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Normal,
            _ => Self::Compact,
        }
    }

    #[allow(dead_code)]
    pub fn is_compact(&self) -> bool {
        *self == Self::Compact
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlassThemePreset {
    pub name: &'static str,
    pub accent_hex: &'static str,
    pub bg_hex: &'static str,
    pub card_hex: &'static str,
    pub border_hex: &'static str,
}

pub const GLASS_THEME_PRESETS: [GlassThemePreset; 6] = [
    GlassThemePreset {
        name: "Ice",
        accent_hex: "#38BDF8",
        bg_hex: "#0E111A",
        card_hex: "#161B28",
        border_hex: "#FFFFFF",
    },
    GlassThemePreset {
        name: "Violet",
        accent_hex: "#A78BFA",
        bg_hex: "#120F1F",
        card_hex: "#1C1730",
        border_hex: "#EDE9FE",
    },
    GlassThemePreset {
        name: "Emerald",
        accent_hex: "#34D399",
        bg_hex: "#0B1715",
        card_hex: "#122622",
        border_hex: "#D1FAE5",
    },
    GlassThemePreset {
        name: "Amber",
        accent_hex: "#FBBF24",
        bg_hex: "#19130B",
        card_hex: "#261D11",
        border_hex: "#FEF3C7",
    },
    GlassThemePreset {
        name: "Rose",
        accent_hex: "#FB7185",
        bg_hex: "#1B0F15",
        card_hex: "#2A1620",
        border_hex: "#FFE4E6",
    },
    GlassThemePreset {
        name: "Crimson",
        accent_hex: "#EF4444",
        bg_hex: "#1A0C0E",
        card_hex: "#291316",
        border_hex: "#FEE2E2",
    },
];

#[derive(Debug, Clone, PartialEq)]
pub struct AppConfig {
    pub opacity: f32,
    pub background_mode: BackgroundMode,
    pub wallpaper_path: String,
    pub bg_hex: String,
    pub card_hex: String,
    pub border_hex: String,
    pub accent_hex: String,
    pub font_family: String,
    pub font_scale: FontScale,
    pub ui_density: UiDensity,
    pub start_on_home: bool,
    pub launch_on_startup: bool,
    pub minimize_to_tray: bool,
    pub display_name: String,
    pub frosted_grain: f32,
    pub startup_prefetch_count: usize,
    pub tiktok_dir: String,
    pub tiktok_fallback_api: String,
    pub discord_rpc: bool,
    pub discord_rpc_show_song: bool,
    pub discord_client_id: String,
    pub discord_rpc_icon_key: String,
    pub local_folders: Vec<String>,
    pub slider_center_out: bool,
    pub loudness_norm: bool,
    pub auto_sleep: bool,
    pub eq_enabled: bool,
    pub eq_preset: String,
    pub eq_bands: [f32; 5],
    pub eq_bass_boost: bool,
    pub eq_bass_boost_amount: i32,
    pub volume: Option<i32>,
    pub radio_autoplay: bool,
    pub jam_relay_url: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        let ice = GLASS_THEME_PRESETS[0];
        Self {
            opacity: 0.72,
            background_mode: BackgroundMode::Transparent,
            wallpaper_path: String::new(),
            bg_hex: ice.bg_hex.into(),
            card_hex: ice.card_hex.into(),
            border_hex: ice.border_hex.into(),
            accent_hex: ice.accent_hex.into(),
            font_family: String::new(),
            font_scale: FontScale::default(),
            ui_density: UiDensity::default(),
            start_on_home: true,
            launch_on_startup: false,
            minimize_to_tray: false,
            display_name: String::new(),
            frosted_grain: 0.04,
            startup_prefetch_count: 3,
            tiktok_dir: String::new(),
            tiktok_fallback_api: "https://www.tikwm.com/api/".into(),
            discord_rpc: true,
            discord_rpc_show_song: true,
            discord_client_id: DEFAULT_DISCORD_CLIENT_ID.into(),
            discord_rpc_icon_key: "flyplayer_icon".into(),
            local_folders: Vec::new(),
            slider_center_out: false,
            loudness_norm: false,
            auto_sleep: true,
            eq_enabled: false,
            eq_preset: "Flat".into(),
            eq_bands: [0.0; 5],
            eq_bass_boost: false,
            eq_bass_boost_amount: 0,
            volume: None,
            radio_autoplay: false,
            jam_relay_url: String::new(),
        }
    }
}

impl AppConfig {
    pub fn eq_config(&self) -> crate::eq::EqConfig {
        crate::eq::EqConfig {
            enabled: self.eq_enabled,
            preset: self.eq_preset.clone(),
            bands: self.eq_bands,
            bass_boost: self.eq_bass_boost,
            bass_boost_amount: self.eq_bass_boost_amount,
        }
    }
    pub fn load_or_create(path: &Path) -> io::Result<AppConfig> {
        #[cfg(windows)]
        let legacy = Some(env::current_exe()?.with_file_name("config.config"));
        #[cfg(unix)]
        let legacy: Option<PathBuf> = None;
        Self::load_or_migrate(path, legacy.as_deref())
    }

    fn load_or_migrate(path: &Path, legacy: Option<&Path>) -> io::Result<AppConfig> {
        match load_from(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            result => return result,
        }
        let bytes = match legacy.map(fs::read).transpose() {
            Ok(Some(data)) => data,
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => Self::default().to_ini().into_bytes(),
        };
        let config = parse_config(&bytes)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Another process may have populated the user file since the initial read.
        use std::io::Write;
        match fs::File::create_new(path) {
            Ok(mut file) => file.write_all(&bytes)?,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return load_from(path),
            Err(err) => return Err(err),
        }
        Ok(config)
    }

    fn to_ini(&self) -> String {
        let mut config = self.clone();
        config.clamp();

        format!(
            "# FlyPlayer Configuration\n\
             # Window glass background opacity (0.0 = fully transparent, 1.0 = opaque)\n\
             opacity = {}\n\
             \n\
             # Background mode: transparent (desktop shows through), wallpaper (image at\n\
             # wallpaper_path), or color (solid bg_hex). Aliases: desktop, image, solid.\n\
             background_mode = {}\n\
             # Wallpaper image path (used when background_mode = wallpaper)\n\
             wallpaper_path = {}\n\
             \n\
             # Theme & glass surface palette (editable for future wallpaper or theme presets)\n\
             bg_hex = {}\n\
             card_hex = {}\n\
             border_hex = {}\n\
             accent_hex = {}\n\
             frosted_grain = {}\n\
             startup_prefetch_count = {}\n\
             \n\
             # Font family (empty = default), scale (compact, normal, large) and density (compact, normal)\n\
             font_family = {}\n\
             font_scale = {}\n\
             ui_density = {}\n\
             start_on_home = {}\n\
             # Hide to the system tray (opt-in)\n\
             minimize_to_tray = {}\n\
             # Launch FlyPlayer automatically on login\n\
             launch_on_startup = {}\n\
             # Home greeting name (empty = OS username)\n\
             display_name = {}\n\
             \n\
             # TikTok download directory (empty = $XDG_DATA_HOME/flyplayer/tiktok)\n\
             tiktok_dir = {}\n\
             # Fallback resolver API used when yt-dlp fails\n\
             tiktok_fallback_api = {}\n\
             \n\
             # Discord Rich Presence (FlyPlayer's built-in App ID by default; custom override optional)\n\
             discord_rpc = {}\n\
             discord_rpc_show_song = {}\n\
             discord_client_id = {}\n\
             discord_rpc_icon_key = {}\n\
             \n\
             # Local music folders (pipe-separated; local_folder kept for single-folder compat)\n\
             local_folder = {}\n\
             local_folders = {}\n\
             \n\
             # FluidSlider fill style: false = classic left-to-right, true = center-out\n\
             slider_center_out = {}\n\
             \n\
             # Normalize loudness across tracks\n\
             loudness_norm = {}\n\
             # Continue with radio when the queue ends\n\
             radio_autoplay = {}\n\
             # Jam relay URL (optional)\n\
             jam_relay_url = {}\n\
             auto_sleep = {}\n\
             eq_enabled = {}\n\
             eq_preset = {}\n\
             eq_bands = {}\n\
             eq_bass_boost = {}\n\
             eq_bass_boost_amount = {}\n{}",
            config.opacity,
            config.background_mode.as_str(),
            config.wallpaper_path,
            config.bg_hex,
            config.card_hex,
            config.border_hex,
            config.accent_hex,
            config.frosted_grain,
            config.startup_prefetch_count,
            config.font_family,
            config.font_scale.as_str(),
            config.ui_density.as_str(),
            config.start_on_home,
            config.minimize_to_tray,
            config.launch_on_startup,
            config.display_name,
            config.tiktok_dir,
            config.tiktok_fallback_api,
            config.discord_rpc,
            config.discord_rpc_show_song,
            config.discord_client_id,
            config.discord_rpc_icon_key,
            config.local_folders.first().map(String::as_str).unwrap_or(""),
            config.local_folders.join("|"),
            config.slider_center_out,
            config.loudness_norm,
            config.radio_autoplay,
            config.jam_relay_url,
            config.auto_sleep,
            config.eq_enabled,
            config.eq_preset,
            config.eq_bands.map(|gain| gain.to_string()).join(","),
            config.eq_bass_boost,
            config.eq_bass_boost_amount,
            config.volume.map(|volume| format!("volume = {volume}\n")).unwrap_or_default(),
        )
    }

    /// Never overwrite a config that failed to load, even via a later settings change.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        match load_from(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("config.{}.tmp", std::process::id()));
        fs::write(&tmp, self.to_ini())?;
        fs::rename(&tmp, path)
    }

    pub fn clamp(&mut self) {
        self.eq_bands = self.eq_bands.map(crate::eq::clamp_db);
        self.eq_bass_boost_amount = self.eq_bass_boost_amount.clamp(0, 100);
        self.eq_preset = crate::eq::EqPreset::from_name(&self.eq_preset)
            .name()
            .into();
        self.volume = self.volume.map(|volume| volume.clamp(0, 100));
        let ice = GLASS_THEME_PRESETS[0];
        self.bg_hex = normalize_hex_color(&self.bg_hex, ice.bg_hex);
        self.card_hex = normalize_hex_color(&self.card_hex, ice.card_hex);
        self.border_hex = normalize_hex_color(&self.border_hex, ice.border_hex);
        self.accent_hex = normalize_hex_color(&self.accent_hex, ice.accent_hex);
        self.font_family = self.font_family.trim().to_string();
        self.display_name = self.display_name.trim().replace(['\r', '\n'], " ");
        self.jam_relay_url = self.jam_relay_url.trim().replace(['\r', '\n'], "");
        self.opacity = if self.opacity.is_finite() {
            self.opacity.clamp(0.0, 1.0)
        } else {
            AppConfig::default().opacity
        };
        self.frosted_grain = if self.frosted_grain.is_finite() {
            self.frosted_grain.clamp(0.0, 0.25)
        } else {
            AppConfig::default().frosted_grain
        };
        self.startup_prefetch_count = self.startup_prefetch_count.min(10);
        let client_id = self.discord_client_id.trim();
        self.discord_client_id = if client_id.is_empty() {
            DEFAULT_DISCORD_CLIENT_ID.into()
        } else {
            client_id.into()
        };
        if self.discord_rpc_icon_key.trim().is_empty() {
            self.discord_rpc_icon_key = AppConfig::default().discord_rpc_icon_key;
        }
        let mut deduped = Vec::with_capacity(self.local_folders.len());
        for folder in &self.local_folders {
            let trimmed = folder.trim();
            if !trimmed.is_empty() && !deduped.iter().any(|existing| existing == trimmed) {
                deduped.push(trimmed.to_string());
            }
        }
        self.local_folders = deduped;
    }

    pub fn resolved_local_folders(&self) -> Vec<PathBuf> {
        if self.local_folders.is_empty() {
            vec![crate::local::default_music_dir()]
        } else {
            self.local_folders.iter().map(PathBuf::from).collect()
        }
    }

    pub fn primary_local_dir(&self) -> PathBuf {
        self.resolved_local_folders()
            .into_iter()
            .next()
            .unwrap_or_else(crate::local::default_music_dir)
    }

    pub fn all_scan_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = self.resolved_local_folders();
        let tiktok = self.resolved_tiktok_dir();
        if !dirs.iter().any(|d| d == &tiktok) {
            dirs.push(tiktok);
        }
        dirs
    }

    /// Returns the configured TikTok directory or the platform data default.
    #[allow(dead_code)]
    pub fn resolved_tiktok_dir(&self) -> PathBuf {
        if !self.tiktok_dir.is_empty() {
            return PathBuf::from(&self.tiktok_dir);
        }
        #[cfg(windows)]
        let base = env::var_os("LOCALAPPDATA")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        #[cfg(unix)]
        let base = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from(".local/share"));
        base.join("flyplayer/tiktok")
    }
}

pub fn resolve_welcome_name(configured: &str) -> Option<String> {
    resolve_welcome_name_with(configured, |key| env::var(key).ok())
}

fn resolve_welcome_name_with(
    configured: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let configured = configured.trim();
    if !configured.is_empty() {
        return Some(configured.into());
    }
    #[cfg(windows)]
    let keys = ["USERNAME"];
    #[cfg(unix)]
    let keys = ["USER", "LOGNAME"];
    keys.into_iter().find_map(|key| {
        let value = lookup(key)?;
        let name = value.trim();
        (!name.is_empty()).then(|| name.into())
    })
}

pub fn format_welcome_greeting(hour: u32, name: Option<&str>) -> String {
    let greeting = match hour {
        0..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    };
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("{greeting}, {name}"),
        None => greeting.into(),
    }
}

pub fn is_valid_hex_color(input: &str) -> bool {
    let input = input.trim();
    let digits = input.strip_prefix('#').unwrap_or(input);
    digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn normalize_hex_color(input: &str, fallback: &str) -> String {
    if !is_valid_hex_color(input) {
        return fallback.to_string();
    }
    let digits = input.trim().trim_start_matches('#');
    format!("#{}", digits.to_ascii_uppercase())
}

/// Parses `#RRGGBB` (the `#` is optional). Invalid input falls back to black.
pub fn parse_hex_rgb(hex: &str) -> (u8, u8, u8) {
    let hex = hex.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.is_ascii() {
        return (0, 0, 0);
    }
    match u32::from_str_radix(hex, 16) {
        Ok(value) => (
            ((value >> 16) & 0xFF) as u8,
            ((value >> 8) & 0xFF) as u8,
            (value & 0xFF) as u8,
        ),
        Err(_) => (0, 0, 0),
    }
}

/// Clamps a volume scalar into the `0.0..=1.0` range, including mute.
pub fn clamp_volume_scalar(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// Converts a volume scalar to mpv's integer percentage.
pub fn volume_to_mpv(scalar: f32) -> i32 {
    (clamp_volume_scalar(scalar) * 100.0).round() as i32
}

/// Converts mpv's integer percentage to a clamped volume scalar.
pub fn mpv_to_volume(vol: i32) -> f32 {
    clamp_volume_scalar(vol as f32 / 100.0)
}

/// Loads the persisted volume scalar, falling back to `1.0`.
pub fn load_volume() -> f32 {
    load_volume_from(&volume_config_path())
}

/// Saves the volume scalar atomically.
pub fn save_volume(scalar: f32) -> io::Result<()> {
    save_volume_to(&volume_config_path(), scalar)
}

pub fn load_volume_from(path: &Path) -> f32 {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .map(clamp_volume_scalar)
        .unwrap_or(1.0)
}

pub fn save_volume_to(path: &Path, scalar: f32) -> io::Result<()> {
    let scalar = clamp_volume_scalar(scalar);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, format!("{scalar}\n"))?;
    fs::rename(&tmp, path)
}

fn volume_config_path() -> PathBuf {
    user_config_dir().join("volume")
}

pub fn user_config_dir() -> PathBuf {
    #[cfg(windows)]
    let base = env::var_os("APPDATA")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(unix)]
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env::home_dir()
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".config"))
        })
        // Fail closed if neither the environment nor the account provides a home.
        .unwrap_or_else(|| PathBuf::from("/dev/null"));
    base.join("flyplayer")
}

pub fn find_config_path() -> PathBuf {
    user_config_dir().join("config.config")
}

fn load_from(path: &Path) -> io::Result<AppConfig> {
    parse_config(&fs::read(path)?)
}

fn parse_config(bytes: &[u8]) -> io::Result<AppConfig> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid config text encoding");
    let utf16;
    let text = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        if bytes.len() % 2 != 0 {
            return Err(invalid());
        }
        let decode = if bytes[0] == 0xff {
            u16::from_le_bytes
        } else {
            u16::from_be_bytes
        };
        let words = bytes[2..]
            .chunks_exact(2)
            .map(|pair| decode([pair[0], pair[1]]));
        utf16 = char::decode_utf16(words)
            .collect::<Result<String, _>>()
            .map_err(|_| invalid())?;
        utf16.as_str()
    } else {
        std::str::from_utf8(bytes)
            .map_err(|_| invalid())?
            .trim_start_matches('\u{feff}')
    };
    if text.contains('\0') {
        return Err(invalid());
    }
    let mut config = AppConfig::default();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "opacity" => {
                if let Ok(v) = value.parse() {
                    config.opacity = v;
                }
            }
            "background_mode" => {
                config.background_mode = BackgroundMode::from_str_lossy(value);
            }
            "wallpaper_path" => config.wallpaper_path = value.into(),
            "bg_hex" => config.bg_hex = value.into(),
            "card_hex" => config.card_hex = value.into(),
            "border_hex" => config.border_hex = value.into(),
            "accent_hex" => config.accent_hex = value.into(),
            "font_family" => config.font_family = value.into(),
            "font_scale" => config.font_scale = FontScale::from_str_lossy(value),
            "ui_density" => config.ui_density = UiDensity::from_str_lossy(value),
            "start_on_home" => {
                if let Ok(v) = value.parse() {
                    config.start_on_home = v;
                }
            }
            "minimize_to_tray" => config.minimize_to_tray = value.parse().unwrap_or(false),
            "launch_on_startup" => {
                if let Ok(v) = value.parse() {
                    config.launch_on_startup = v;
                }
            }
            "display_name" => config.display_name = value.into(),
            "frosted_grain" => {
                if let Ok(v) = value.parse() {
                    config.frosted_grain = v;
                }
            }
            "startup_prefetch_count" => {
                if let Ok(v) = value.parse() {
                    config.startup_prefetch_count = v;
                }
            }
            "tiktok_dir" => config.tiktok_dir = value.into(),
            "tiktok_fallback_api" => config.tiktok_fallback_api = value.into(),
            "discord_rpc" => {
                if let Ok(v) = value.parse() {
                    config.discord_rpc = v;
                }
            }
            "discord_rpc_show_song" => {
                if let Ok(v) = value.parse() {
                    config.discord_rpc_show_song = v;
                }
            }
            "discord_client_id" => config.discord_client_id = value.into(),
            "discord_rpc_icon_key" => config.discord_rpc_icon_key = value.into(),
            "local_folder" => {
                if !config.local_folders.iter().any(|f| f == value) {
                    config.local_folders.push(value.into());
                }
            }
            "local_folders" => {
                for part in value.split('|').map(str::trim).filter(|p| !p.is_empty()) {
                    if !config.local_folders.iter().any(|f| f == part) {
                        config.local_folders.push(part.into());
                    }
                }
            }
            "slider_center_out" => {
                if let Ok(v) = value.parse() {
                    config.slider_center_out = v;
                }
            }
            "loudness_norm" => {
                if let Ok(v) = value.parse() {
                    config.loudness_norm = v;
                }
            }
            "radio_autoplay" => {
                if let Ok(v) = value.parse() {
                    config.radio_autoplay = v;
                }
            }
            "jam_relay_url" => config.jam_relay_url = value.into(),
            "auto_sleep" => config.auto_sleep = value.parse().unwrap_or(config.auto_sleep),
            "eq_enabled" => config.eq_enabled = value.parse().unwrap_or(config.eq_enabled),
            "eq_preset" => config.eq_preset = value.into(),
            "eq_bands" => {
                if let Ok(values) = value
                    .split(',')
                    .map(|part| part.trim().parse::<f32>())
                    .collect::<Result<Vec<_>, _>>()
                {
                    if let Ok(bands) = values.try_into() {
                        config.eq_bands = bands;
                    }
                }
            }
            "eq_bass_boost" => config.eq_bass_boost = value.parse().unwrap_or(config.eq_bass_boost),
            "eq_bass_boost_amount" => {
                config.eq_bass_boost_amount = value.parse().unwrap_or(config.eq_bass_boost_amount)
            }
            "volume" => config.volume = value.parse::<i32>().ok(),
            _ => {}
        }
    }

    config.clamp();
    Ok(config)
}

pub struct ConfigWatcher {
    pub path: PathBuf,
    last_mtime: Option<SystemTime>,
}

impl ConfigWatcher {
    pub fn new(path: PathBuf) -> Self {
        let last_mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        Self { path, last_mtime }
    }

    /// Records the current file mtime so a just-saved config is not reloaded.
    pub fn mark_synced(&mut self) {
        self.last_mtime = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
    }

    /// Returns the new config only when the file changed since the previous poll.
    pub fn poll_changed(&mut self) -> io::Result<Option<AppConfig>> {
        let mtime = fs::metadata(&self.path)?.modified()?;
        if self.last_mtime == Some(mtime) {
            return Ok(None);
        }
        let config = load_from(&self.path)?;
        self.last_mtime = Some(mtime);
        Ok(Some(config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_sleep_eq_and_optional_volume_roundtrip() {
        let dir = temp_dir("sleep-eq");
        let path = dir.join("config.config");
        let config = AppConfig {
            auto_sleep: false,
            eq_enabled: true,
            eq_preset: "Custom".into(),
            eq_bands: [-12.0, -2.5, 0.0, 4.5, 12.0],
            eq_bass_boost: true,
            eq_bass_boost_amount: 67,
            volume: Some(0),
            ..Default::default()
        };
        config.save(&path).unwrap();
        let reloaded = AppConfig::load_or_create(&path).unwrap();
        assert_eq!(reloaded, config);
        assert_eq!(reloaded.eq_config().bass_boost_amount, 67);
        fs::write(
            &path,
            "eq_bands = NaN,-99,99,inf,1\neq_bass_boost_amount = 999\nvolume = 125\n",
        )
        .unwrap();
        let clamped = AppConfig::load_or_create(&path).unwrap();
        assert_eq!(clamped.eq_bands, [0.0, -12.0, 12.0, 0.0, 1.0]);
        assert_eq!(clamped.eq_bass_boost_amount, 100);
        assert_eq!(clamped.volume, Some(100));
        assert!(clamped.auto_sleep);
        fs::write(&path, "eq_bands = 1,2,3\nvolume = invalid\n").unwrap();
        assert_eq!(AppConfig::load_or_create(&path).unwrap().eq_bands, [0.0; 5]);
        fs::remove_dir_all(dir).unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("flyplayer-config-{name}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_missing_configs_get_defaults_and_unreadable_files_survive_saves() {
        let dir = temp_dir("invalid");
        let path = dir.join("config.config");
        AppConfig::load_or_migrate(&path, None).unwrap();
        assert!(fs::read_to_string(&path)
            .unwrap()
            .starts_with("# FlyPlayer"));
        for bytes in [
            &[0x80][..],
            &[0xff, 0xfe, 0],
            &[0xfe, 0xff, 0xd8, 0],
            b"x\0y",
        ] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(
                AppConfig::load_or_migrate(&path, None).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(AppConfig::default().save(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(AppConfig::load_or_migrate(&path, None).is_err());
        assert!(path.is_dir());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bom_configs_migrate_once_without_replacing_user_settings() {
        let dir = temp_dir("migrate");
        let user = dir.join("user/config.config");
        let install = dir.join("config.config");
        let text = "\u{feff}display_name = Zoë 🎧\r\n";
        for bytes in [
            text.as_bytes().to_vec(),
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        ] {
            fs::write(&install, &bytes).unwrap();
            let config = AppConfig::load_or_migrate(&user, Some(&install)).unwrap();
            assert_eq!(config.display_name, "Zoë 🎧");
            assert_eq!(fs::read(&user).unwrap(), bytes);
            fs::write(&install, "display_name = Another").unwrap();
            assert_eq!(
                AppConfig::load_or_migrate(&user, Some(&install))
                    .unwrap()
                    .display_name,
                "Zoë 🎧"
            );
            fs::remove_file(&user).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn config_and_library_share_xdg_and_never_use_cwd_config() {
        const CHECK: &str = "FLYPLAYER_CONFIG_TEST_DIR";
        if let Some(expected) = env::var_os(CHECK) {
            let base = PathBuf::from(expected).join("flyplayer");
            let path = find_config_path();
            assert_eq!(path, base.join("config.config"));
            assert_eq!(volume_config_path(), base.join("volume"));
            assert_eq!(crate::stats::default_stats_path(), base.join("stats.json"));
            assert_eq!(
                crate::cache::default_session_path(),
                base.join("session.json")
            );
            AppConfig::load_or_create(&path).unwrap();
            crate::storage::Storage::new_default()
                .create_playlist("Mix")
                .unwrap();
            assert!(base.join("playlists.json").exists());
            assert!(path.exists());
            assert!(!Path::new("config.config").exists());
            return;
        }
        let dir = temp_dir("xdg");
        for (xdg, base) in [
            (dir.join("xdg"), dir.join("xdg")),
            ("relative".into(), dir.join(".config")),
        ] {
            let output = std::process::Command::new(env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .current_dir(&dir)
                .env(CHECK, base)
                .env("HOME", &dir)
                .env("XDG_CONFIG_HOME", xdg)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn v160_config_keys_defaults_and_backward_compat() {
        let dir = temp_dir("v160-defaults");
        let path = dir.join("config.config");
        for text in ["", "opacity = 0.4\nslider_center_out = true\n"] {
            fs::write(&path, text).unwrap();
            let config = load_from(&path).unwrap();
            assert!(!config.loudness_norm);
            assert!(!config.radio_autoplay);
            assert!(config.jam_relay_url.is_empty());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn v160_config_keys_roundtrip_and_clamp() {
        let dir = temp_dir("v160-roundtrip");
        let path = dir.join("config.config");
        let mut config = AppConfig {
            loudness_norm: true,
            radio_autoplay: true,
            jam_relay_url: "  https://relay.\r\nexample  ".into(),
            ..AppConfig::default()
        };
        config.save(&path).unwrap();
        let loaded = load_from(&path).unwrap();
        assert!(loaded.loudness_norm);
        assert!(loaded.radio_autoplay);
        assert_eq!(loaded.jam_relay_url, "https://relay.example");

        config.jam_relay_url = " \t\r\n ".into();
        config.clamp();
        assert!(config.jam_relay_url.is_empty());
        config.save(&path).unwrap();
        assert_eq!(load_from(&path).unwrap(), config);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn welcome_name_prefers_trimmed_override() {
        assert_eq!(
            resolve_welcome_name("  Ada Lee  ").as_deref(),
            Some("Ada Lee")
        );
    }

    #[test]
    fn welcome_name_whitespace_uses_os_precedence() {
        let primary = if cfg!(windows) { "USERNAME" } else { "USER" };
        let name = resolve_welcome_name_with(" \t", |key| Some(format!(" {key} ")));
        assert_eq!(name.as_deref(), Some(primary));
        let name = resolve_welcome_name_with("", |key| {
            Some(if key == primary { "  " } else { key }.into())
        });
        assert_eq!(
            name.as_deref(),
            if cfg!(windows) { None } else { Some("LOGNAME") }
        );
    }

    #[test]
    fn welcome_name_missing_or_blank_returns_none() {
        let foreign = if cfg!(windows) { "USER" } else { "USERNAME" };
        let name = resolve_welcome_name_with("", |key| (key == foreign).then(|| "Ada".into()));
        assert_eq!(name, None);
        assert_eq!(resolve_welcome_name_with("", |_| Some(" \t".into())), None);
    }

    #[test]
    fn welcome_greeting_formats_time_and_optional_name() {
        assert_eq!(
            format_welcome_greeting(11, Some(" Ada ")),
            "Good morning, Ada"
        );
        assert_eq!(format_welcome_greeting(12, None), "Good afternoon");
        assert_eq!(format_welcome_greeting(17, Some(" ")), "Good afternoon");
        assert_eq!(
            format_welcome_greeting(18, Some("Ada")),
            "Good evening, Ada"
        );
    }

    #[test]
    fn display_name_roundtrip() {
        let dir = temp_dir("display-name");
        let path = dir.join("config.config");
        let mut config = AppConfig::default();
        assert!(config.display_name.is_empty());
        for name in ["Zoë Lee", ""] {
            config.display_name = format!("  {name}  ");
            config.save(&path).unwrap();
            assert!(fs::read_to_string(&path)
                .unwrap()
                .contains(&format!("display_name = {name}\n")));
            assert_eq!(load_from(&path).unwrap().display_name, name);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn font_scale_and_density_choices() {
        for (index, name, factor) in [(0, "compact", 0.90), (1, "normal", 1.0), (2, "large", 1.12)]
        {
            let scale = FontScale::from_index(index);
            assert_eq!(scale.as_str(), name);
            assert_eq!(scale.factor(), factor);
            assert_eq!(FontScale::from_str_lossy(name), scale);
        }
        for (index, name) in [(0, "compact"), (1, "normal")] {
            let density = UiDensity::from_index(index);
            assert_eq!(density.as_str(), name);
            assert_eq!(density.is_compact(), index == 0);
            assert_eq!(UiDensity::from_str_lossy(name), density);
        }
        assert_eq!(FontScale::from_index(-1), FontScale::Normal);
        assert_eq!(UiDensity::from_index(2), UiDensity::Compact);
        assert_eq!(FontScale::from_str_lossy("unknown"), FontScale::Normal);
        assert_eq!(UiDensity::from_str_lossy("unknown"), UiDensity::Compact);
    }

    #[test]
    fn appearance_keys_and_legacy_defaults() {
        let dir = temp_dir("appearance");
        let path = dir.join("config.config");
        fs::write(&path, "opacity = 0.4\nlocal_folder = /music\n").unwrap();
        let legacy = load_from(&path).unwrap();
        assert_eq!(legacy.opacity, 0.4);
        assert_eq!(legacy.local_folders, ["/music"]);
        assert_eq!(legacy.font_family, "");
        assert_eq!(legacy.font_scale, FontScale::Normal);
        assert_eq!(legacy.ui_density, UiDensity::Compact);
        assert!(legacy.start_on_home);
        assert_eq!(legacy.accent_hex, "#38BDF8");

        fs::write(
            &path,
            "font_family = Noto Sans  \nfont_scale = LARGE\nui_density = Normal\n\
             start_on_home = false\naccent_hex = a0b1c2\n",
        )
        .unwrap();
        let config = load_from(&path).unwrap();
        assert_eq!(config.font_family, "Noto Sans");
        assert_eq!(config.font_scale, FontScale::Large);
        assert_eq!(config.ui_density, UiDensity::Normal);
        assert!(!config.start_on_home);
        assert_eq!(config.accent_hex, "#A0B1C2");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn accent_validation_and_normalization() {
        for input in ["#aAbBcC", "aabbcc", "  #AABBCC  "] {
            assert!(is_valid_hex_color(input));
            assert_eq!(normalize_hex_color(input, "fallback"), "#AABBCC");
        }
        for input in [
            "", "#abc", "##123456", "1234567", "+12345", "#GGGGGG", "é1234",
        ] {
            assert!(!is_valid_hex_color(input));
            assert_eq!(normalize_hex_color(input, "fallback"), "fallback");
        }
        let mut config = AppConfig {
            accent_hex: "invalid".into(),
            font_family: "  Noto Sans  ".into(),
            ..AppConfig::default()
        };
        config.clamp();
        assert_eq!(config.accent_hex, "#38BDF8");
        assert_eq!(config.font_family, "Noto Sans");
    }

    #[test]
    fn glass_theme_presets_have_canonical_colors() {
        assert_eq!(
            GLASS_THEME_PRESETS.map(|preset| preset.name),
            ["Ice", "Violet", "Emerald", "Amber", "Rose", "Crimson"]
        );
        for preset in GLASS_THEME_PRESETS {
            for color in [
                preset.accent_hex,
                preset.bg_hex,
                preset.card_hex,
                preset.border_hex,
            ] {
                assert_eq!(normalize_hex_color(color, ""), color);
            }
        }
    }

    #[test]
    fn parsing_hex_colors() {
        assert_eq!(parse_hex_rgb("#0E111A"), (14, 17, 26));
        assert_eq!(parse_hex_rgb("38BDF8"), (56, 189, 248));
        assert_eq!(parse_hex_rgb("#FFFFFF"), (255, 255, 255));
        assert_eq!(parse_hex_rgb("bogus"), (0, 0, 0));
        assert_eq!(parse_hex_rgb("#GGGGGG"), (0, 0, 0));
    }

    #[test]
    fn clamping_values() {
        let dir = temp_dir("clamp");
        let path = dir.join("config.config");

        fs::write(
            &path,
            "opacity = -0.5\nfrosted_grain = -1\nstartup_prefetch_count = 99\n",
        )
        .unwrap();
        let config = load_from(&path).unwrap();
        assert_eq!(config.opacity, 0.0);
        assert_eq!(config.frosted_grain, 0.0);
        assert_eq!(config.startup_prefetch_count, 10);

        fs::write(
            &path,
            "opacity = 1.7\nfrosted_grain = 0.9\nstartup_prefetch_count = 11\n",
        )
        .unwrap();
        let config = load_from(&path).unwrap();
        assert_eq!(config.opacity, 1.0);
        assert_eq!(config.frosted_grain, 0.25);
        assert_eq!(config.startup_prefetch_count, 10);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("config.config");
        let config = AppConfig {
            opacity: 0.42,
            bg_hex: "#112233".into(),
            card_hex: "#445566".into(),
            border_hex: "#778899".into(),
            accent_hex: "#AABBCC".into(),
            frosted_grain: 0.2,
            startup_prefetch_count: 7,
            ..AppConfig::default()
        };

        config.save(&path).unwrap();
        let loaded = load_from(&path).unwrap();

        assert!((loaded.opacity - 0.42).abs() < 1e-6);
        assert_eq!(loaded.bg_hex, "#112233");
        assert_eq!(loaded.card_hex, "#445566");
        assert_eq!(loaded.border_hex, "#778899");
        assert_eq!(loaded.accent_hex, "#AABBCC");
        assert_eq!(loaded.frosted_grain, 0.2);
        assert_eq!(loaded.startup_prefetch_count, 7);
        assert!(fs::read_to_string(&path)
            .unwrap()
            .starts_with("# FlyPlayer"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn config_watcher_suppresses_self_reload_after_save() {
        let dir = temp_dir("watcher-save");
        let path = dir.join("config.config");
        let config = AppConfig {
            opacity: 0.5,
            ..AppConfig::default()
        };

        let mut watcher = ConfigWatcher::new(path.clone());
        config.save(&path).unwrap();
        watcher.mark_synced();

        assert!(
            watcher.poll_changed().unwrap().is_none(),
            "saving from settings must not trigger a self-reload"
        );

        // Allow Windows' coarse mtime clock to advance before the external edit.
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(&path, "opacity = 0.25\n").unwrap();
        let mut reloaded = None;
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            if let Some(config) = watcher.poll_changed().unwrap() {
                reloaded = Some(config);
                break;
            }
        }
        assert_eq!(reloaded.map(|c| c.opacity), Some(0.25));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn background_mode_parsing() {
        assert_eq!(BackgroundMode::default(), BackgroundMode::Transparent);
        assert_eq!(
            BackgroundMode::from_str_lossy("transparent"),
            BackgroundMode::Transparent
        );
        assert_eq!(
            BackgroundMode::from_str_lossy("desktop"),
            BackgroundMode::Transparent
        );
        assert_eq!(
            BackgroundMode::from_str_lossy("wallpaper"),
            BackgroundMode::Wallpaper
        );
        assert_eq!(
            BackgroundMode::from_str_lossy("image"),
            BackgroundMode::Wallpaper
        );
        assert_eq!(
            BackgroundMode::from_str_lossy("color"),
            BackgroundMode::Color
        );
        assert_eq!(
            BackgroundMode::from_str_lossy("solid"),
            BackgroundMode::Color
        );
        assert_eq!(
            BackgroundMode::from_str_lossy("unknown"),
            BackgroundMode::Transparent
        );
        assert_eq!(BackgroundMode::Transparent.as_str(), "transparent");
        assert_eq!(BackgroundMode::Wallpaper.as_str(), "wallpaper");
        assert_eq!(BackgroundMode::Color.as_str(), "color");
    }

    #[test]
    fn wallpaper_path_roundtrip() {
        let dir = temp_dir("wallpaper");
        let path = dir.join("config.config");
        let config = AppConfig {
            background_mode: BackgroundMode::Wallpaper,
            wallpaper_path: "/home/user/Pictures/bg image.png".into(),
            ..AppConfig::default()
        };

        config.save(&path).unwrap();
        let loaded = load_from(&path).unwrap();

        assert_eq!(loaded.background_mode, BackgroundMode::Wallpaper);
        assert_eq!(loaded.wallpaper_path, "/home/user/Pictures/bg image.png");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolved_tiktok_dir_uses_override_or_xdg_default() {
        let custom = AppConfig {
            tiktok_dir: "/custom/tiktok".into(),
            ..AppConfig::default()
        };
        assert_eq!(
            custom.resolved_tiktok_dir(),
            PathBuf::from("/custom/tiktok")
        );

        let default = AppConfig::default().resolved_tiktok_dir();
        assert!(default.ends_with("flyplayer/tiktok"));
    }

    #[test]
    #[cfg(windows)]
    fn windows_paths_use_app_data() {
        let roaming = env::var_os("APPDATA")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("flyplayer");
        let local = env::var_os("LOCALAPPDATA")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("flyplayer");
        assert_eq!(find_config_path(), roaming.join("config.config"));
        assert_eq!(volume_config_path(), roaming.join("volume"));
        assert_eq!(
            AppConfig::default().resolved_tiktok_dir(),
            local.join("tiktok")
        );
    }

    #[test]
    fn volume_clamping() {
        assert_eq!(clamp_volume_scalar(0.0), 0.0);
        assert_eq!(clamp_volume_scalar(1.5), 1.0);
        assert_eq!(clamp_volume_scalar(f32::NAN), 1.0);
        assert_eq!(volume_to_mpv(0.5), 50);
        assert_eq!(mpv_to_volume(150), 1.0);
    }

    #[test]
    fn volume_missing_and_malformed_fallback() {
        let dir = temp_dir("volume-fallback");
        let path = dir.join("volume");

        assert_eq!(load_volume_from(&path), 1.0);

        fs::write(&path, "not-a-number\n").unwrap();
        assert_eq!(load_volume_from(&path), 1.0);

        fs::write(&path, "NaN\n").unwrap();
        assert_eq!(load_volume_from(&path), 1.0);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn volume_atomic_roundtrip() {
        let dir = temp_dir("volume-roundtrip");
        let path = dir.join("volume");

        save_volume_to(&path, 0.42).unwrap();
        assert_eq!(load_volume_from(&path), 0.42);
        assert!(!dir.join("volume.tmp").exists());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn appconfig_save_roundtrip_edited_settings() {
        let dir = temp_dir("config-edited");
        let path = dir.join("config.config");
        let config = AppConfig {
            opacity: 0.33,
            background_mode: BackgroundMode::Color,
            wallpaper_path: "/tmp/bg.png".into(),
            bg_hex: "#010203".into(),
            card_hex: "#040506".into(),
            border_hex: "#070809".into(),
            accent_hex: "#0A0B0C".into(),
            font_family: "Noto Sans".into(),
            font_scale: FontScale::Compact,
            ui_density: UiDensity::Normal,
            start_on_home: false,
            frosted_grain: 0.15,
            startup_prefetch_count: 8,
            tiktok_dir: "/tmp/flyplayer-tiktok".into(),
            tiktok_fallback_api: "https://fallback.example/api/".into(),
            discord_rpc: false,
            discord_rpc_show_song: false,
            discord_client_id: "1234567890".into(),
            discord_rpc_icon_key: "custom_icon".into(),
            ..AppConfig::default()
        };

        config.save(&path).unwrap();
        assert_eq!(load_from(&path).unwrap(), config);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn discord_rpc_defaults() {
        let config = AppConfig::default();
        assert!(config.discord_rpc);
        assert!(config.discord_rpc_show_song);
        assert_eq!(config.discord_client_id, DEFAULT_DISCORD_CLIENT_ID);
        assert_eq!(config.discord_rpc_icon_key, "flyplayer_icon");
    }

    #[test]
    fn discord_rpc_settings_roundtrip_and_icon_clamp() {
        let dir = temp_dir("discord-rpc");
        let path = dir.join("config.config");
        let config = AppConfig {
            discord_rpc: false,
            discord_rpc_show_song: false,
            discord_client_id: "9876543210".into(),
            discord_rpc_icon_key: "custom_icon".into(),
            ..AppConfig::default()
        };

        config.save(&path).unwrap();
        let loaded = load_from(&path).unwrap();
        assert!(!loaded.discord_rpc);
        assert!(!loaded.discord_rpc_show_song);
        assert_eq!(loaded.discord_client_id, "9876543210");
        assert_eq!(loaded.discord_rpc_icon_key, "custom_icon");

        let mut clamped = AppConfig::default();
        clamped.discord_rpc_icon_key = "   ".into();
        clamped.clamp();
        assert_eq!(clamped.discord_rpc_icon_key, "flyplayer_icon");

        for (client_id, expected) in [
            ("", DEFAULT_DISCORD_CLIENT_ID),
            (" \t\r\n ", DEFAULT_DISCORD_CLIENT_ID),
            ("9876543210", "9876543210"),
            (" \t9876543210\n ", "9876543210"),
        ] {
            clamped.discord_client_id = client_id.into();
            clamped.clamp();
            assert_eq!(clamped.discord_client_id, expected);
        }

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opacity_clamping() {
        let dir = temp_dir("opacity");
        let path = dir.join("config.config");

        fs::write(&path, "opacity = 2.5\n").unwrap();
        assert_eq!(load_from(&path).unwrap().opacity, 1.0);

        fs::write(&path, "opacity = -1.0\n").unwrap();
        assert_eq!(load_from(&path).unwrap().opacity, 0.0);

        fs::write(&path, "opacity = NaN\n").unwrap();
        assert_eq!(
            load_from(&path).unwrap().opacity,
            AppConfig::default().opacity
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn glass_scalar_clamping_preserves_limits_and_finite_values() {
        for (value, opacity, grain) in [
            (-1.0, 0.0, 0.0),
            (0.0, 0.0, 0.0),
            (0.17, 0.17, 0.17),
            (0.25, 0.25, 0.25),
            (1.0, 1.0, 0.25),
            (2.0, 1.0, 0.25),
            (f32::NAN, 0.72, 0.04),
            (f32::INFINITY, 0.72, 0.04),
            (f32::NEG_INFINITY, 0.72, 0.04),
        ] {
            let mut config = AppConfig {
                opacity: value,
                frosted_grain: value,
                ..AppConfig::default()
            };
            config.clamp();
            assert_eq!(config.opacity, opacity);
            assert_eq!(config.frosted_grain, grain);
        }
    }

    #[test]
    fn local_folders_and_slider_style_roundtrip_and_legacy_compat() {
        let dir = temp_dir("local-folders");
        let path = dir.join("config.config");

        fs::write(&path, "local_folder = /music/one\n").unwrap();
        let legacy = load_from(&path).unwrap();
        assert_eq!(legacy.local_folders, vec!["/music/one"]);
        assert!(!legacy.slider_center_out);

        let cfg = AppConfig {
            local_folders: vec![
                "/music/one".into(),
                "/music/two".into(),
                "/music/one".into(),
            ],
            slider_center_out: true,
            ..AppConfig::default()
        };
        cfg.save(&path).unwrap();
        let reloaded = load_from(&path).unwrap();
        assert_eq!(reloaded.local_folders, vec!["/music/one", "/music/two"]);
        assert!(reloaded.slider_center_out);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clamp_normalizes_all_theme_hex_colors() {
        let mut cfg = AppConfig {
            bg_hex: "invalid".into(),
            card_hex: "#zzz".into(),
            border_hex: "".into(),
            accent_hex: "aabbcc".into(),
            ..AppConfig::default()
        };
        cfg.clamp();
        let ice = GLASS_THEME_PRESETS[0];
        assert_eq!(cfg.bg_hex, ice.bg_hex);
        assert_eq!(cfg.card_hex, ice.card_hex);
        assert_eq!(cfg.border_hex, ice.border_hex);
        assert_eq!(cfg.accent_hex, "#AABBCC");
    }

    #[test]
    #[cfg(unix)]
    fn volume_config_path_ignores_empty_xdg_config_home() {
        const CHECK_ENV: &str = "FLYPLAYER_TEST_CHECK_VOLUME_PATH";
        if let Some(expected) = env::var_os(CHECK_ENV) {
            assert_eq!(volume_config_path(), PathBuf::from(expected));
            return;
        }
        let output = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHECK_ENV, "/tmp/fly-home/.config/flyplayer/volume")
            .env("XDG_CONFIG_HOME", "")
            .env("HOME", "/tmp/fly-home")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn minimize_to_tray_defaults_parses_and_roundtrips() {
        let dir = temp_dir("minimize-to-tray");
        let path = dir.join("config.config");
        assert!(!AppConfig::default().minimize_to_tray);
        fs::write(&path, "opacity = 0.5\n").unwrap();
        assert!(!load_from(&path).unwrap().minimize_to_tray);
        for enabled in [true, false] {
            fs::write(&path, format!("minimize_to_tray = {enabled}\n")).unwrap();
            let config = load_from(&path).unwrap();
            assert_eq!(config.minimize_to_tray, enabled);
            config.save(&path).unwrap();
            assert_eq!(load_from(&path).unwrap().minimize_to_tray, enabled);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn launch_on_startup_defaults_false_and_roundtrips() {
        let dir = temp_dir("launch-on-startup");
        let path = dir.join("config.config");

        fs::write(&path, "opacity = 0.5\n").unwrap();
        assert!(!load_from(&path).unwrap().launch_on_startup);

        for enabled in [true, false] {
            let cfg = AppConfig {
                launch_on_startup: enabled,
                ..AppConfig::default()
            };
            cfg.save(&path).unwrap();
            assert_eq!(load_from(&path).unwrap().launch_on_startup, enabled);
        }

        fs::remove_dir_all(dir).unwrap();
    }
}
