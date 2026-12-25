//! Cross-platform launch-on-startup registration (XDG autostart on Linux, HKCU Run key on Windows).

use std::io;

#[cfg(any(target_os = "linux", test))]
fn autostart_desktop_path_from(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;

    let base = xdg_config_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            home.filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("autostart/flyplayer.desktop"))
}

#[cfg(any(target_os = "linux", test))]
fn escape_xdg_exec_arg(path: &str) -> String {
    let cleaned: String = path
        .chars()
        .filter(|&c| c != '\0' && c != '\r' && c != '\n')
        .collect();
    let needs_quotes = cleaned.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                ' ' | '\t'
                    | '\n'
                    | '"'
                    | '\''
                    | '\\'
                    | '>'
                    | '<'
                    | '~'
                    | '|'
                    | '&'
                    | ';'
                    | '$'
                    | '*'
                    | '?'
                    | '#'
                    | '('
                    | ')'
                    | '`'
            )
    });

    if !needs_quotes {
        let mut out = String::with_capacity(cleaned.len());
        for ch in cleaned.chars() {
            if ch == '%' {
                out.push_str("%%");
            } else {
                out.push(ch);
            }
        }
        return out;
    }

    // Apply XDG field-code escaping (`%` -> `%%`), Exec double-quote escaping,
    // and Desktop Entry string-level backslash escaping together so parsers
    // unescape back to the exact original path:
    //   `\` -> `\\` (Exec) -> `\\\\` (Desktop Entry)
    //   `"` -> `\"` (Exec) -> `\\"`  (Desktop Entry)
    //   `$` -> `\$` (Exec) -> `\\$`  (Desktop Entry)
    //   `` ` `` -> `` \` `` (Exec) -> `` \\` `` (Desktop Entry)
    let mut out = String::with_capacity(cleaned.len() + 2);
    out.push('"');
    for ch in cleaned.chars() {
        match ch {
            '%' => out.push_str("%%"),
            '\\' => out.push_str("\\\\\\\\"),
            '"' => out.push_str("\\\\\""),
            '$' => out.push_str("\\\\$"),
            '`' => out.push_str("\\\\`"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(any(target_os = "linux", test))]
fn build_desktop_entry(exe_path: &str) -> String {
    let exec = escape_xdg_exec_arg(exe_path);
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=FlyPlayer\n\
         Exec={exec}\n\
         Icon=flyplayer\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(any(target_os = "linux", test))]
fn desktop_entry_is_enabled(contents: &str) -> bool {
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let mut in_desktop_entry = false;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key == "Hidden" && value.eq_ignore_ascii_case("true") {
            return false;
        }
        if key.eq_ignore_ascii_case("X-GNOME-Autostart-enabled")
            && value.eq_ignore_ascii_case("false")
        {
            return false;
        }
    }
    true
}

#[cfg(any(target_os = "linux", test))]
fn desktop_entry_exec_value(contents: &str) -> Option<&str> {
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let mut in_desktop_entry = false;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "Exec" {
            return Some(value.trim());
        }
    }
    None
}

#[cfg(any(windows, test))]
fn format_windows_run_value(exe_path: &str) -> String {
    let mut out = String::with_capacity(exe_path.len() + 2);
    out.push('"');
    if let Some(unc_rest) = exe_path.strip_prefix(r"\\?\UNC\") {
        out.push_str(r"\\");
        for ch in unc_rest.chars() {
            if ch != '"' && ch != '\0' {
                out.push(ch);
            }
        }
    } else {
        let stripped = exe_path.strip_prefix(r"\\?\").unwrap_or(exe_path);
        for ch in stripped.chars() {
            if ch != '"' && ch != '\0' {
                out.push(ch);
            }
        }
    }
    out.push('"');
    out
}

#[cfg(any(windows, test))]
fn to_utf16_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::env;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn desktop_path() -> Option<PathBuf> {
        let xdg = env::var_os("XDG_CONFIG_HOME");
        let home = env::var_os("HOME");
        autostart_desktop_path_from(xdg.as_deref(), home.as_deref())
    }

    fn current_exe_str() -> io::Result<String> {
        let exe = env::current_exe()?;
        let s = exe.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "executable path is not valid UTF-8",
            )
        })?;
        if s.contains(['\0', '\r', '\n']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "executable path contains invalid control characters",
            ));
        }
        Ok(s.to_owned())
    }

    fn write_desktop_entry_atomic(path: &Path, contents: &str) -> io::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};

        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(
            ".flyplayer.desktop.{}.{seq}.tmp",
            std::process::id()
        ));
        if let Err(err) = fs::write(&tmp, contents) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }

    fn remove_desktop_entry(path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub(super) fn is_enabled_at(path: &Path) -> bool {
        fs::read_to_string(path)
            .map(|contents| desktop_entry_is_enabled(&contents))
            .unwrap_or(false)
    }

    pub(super) fn set_enabled_at(path: &Path, enabled: bool, exe_path: &str) -> io::Result<()> {
        if enabled {
            write_desktop_entry_atomic(path, &build_desktop_entry(exe_path))
        } else {
            remove_desktop_entry(path)
        }
    }

    pub(super) fn sync_if_enabled_at(
        path: &Path,
        enabled: bool,
        get_exe: impl FnOnce() -> io::Result<String>,
    ) {
        if !enabled {
            return;
        }
        let Ok(contents) = fs::read_to_string(path) else {
            return;
        };
        if !desktop_entry_is_enabled(&contents) {
            return;
        }
        let Ok(exe) = get_exe() else {
            return;
        };
        let expected = escape_xdg_exec_arg(&exe);
        if desktop_entry_exec_value(&contents) == Some(expected.as_str()) {
            return;
        }
        let _ = write_desktop_entry_atomic(path, &build_desktop_entry(&exe));
    }

    pub fn is_enabled() -> bool {
        desktop_path().is_some_and(|path| is_enabled_at(&path))
    }

    pub fn set_enabled(enabled: bool) -> io::Result<()> {
        let path = desktop_path().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "could not resolve XDG autostart directory",
            )
        })?;
        if enabled {
            let exe = current_exe_str()?;
            set_enabled_at(&path, true, &exe)
        } else {
            remove_desktop_entry(&path)
        }
    }

    pub fn sync_if_enabled(enabled: bool) {
        if !enabled {
            return;
        }
        let Some(path) = desktop_path() else {
            return;
        };
        sync_if_enabled_at(&path, true, current_exe_str);
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::env;
    use std::ffi::c_void;
    use std::ptr;

    type HKEY = *mut c_void;

    // Windows SDK: #define HKEY_CURRENT_USER ((HKEY)(ULONG_PTR)((LONG)0x80000001))
    // Sign-extending the signed 32-bit value yields 0xFFFF_FFFF_8000_0001 on Win64.
    const HKEY_CURRENT_USER: HKEY = 0x8000_0001_u32 as i32 as isize as HKEY;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_OPTION_NON_VOLATILE: u32 = 0x0000_0000;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_MORE_DATA: i32 = 234;

    const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "FlyPlayer";

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: HKEY,
            sub_key: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            sam_desired: u32,
            security_attributes: *const c_void,
            result: *mut HKEY,
            disposition: *mut u32,
        ) -> i32;

        fn RegOpenKeyExW(
            hkey: HKEY,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut HKEY,
        ) -> i32;

        fn RegSetValueExW(
            hkey: HKEY,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            cb_data: u32,
        ) -> i32;

        fn RegQueryValueExW(
            hkey: HKEY,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;

        fn RegDeleteValueW(hkey: HKEY, value_name: *const u16) -> i32;

        fn RegCloseKey(hkey: HKEY) -> i32;
    }

    struct RegKey(HKEY);

    impl Drop for RegKey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn read_run_value() -> Option<String> {
        let subkey = to_utf16_nul(RUN_SUBKEY);
        let value_name = to_utf16_nul(VALUE_NAME);
        let mut hkey: HKEY = ptr::null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let key = RegKey(hkey);

        let mut reg_type: u32 = 0;
        let mut byte_len: u32 = 0;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                value_name.as_ptr(),
                ptr::null_mut(),
                &mut reg_type,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS
            || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ)
            || byte_len == 0
        {
            return None;
        }

        let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
        for _ in 0..3 {
            let mut actual_len = (buf.len() * 2) as u32;
            let status = unsafe {
                RegQueryValueExW(
                    key.0,
                    value_name.as_ptr(),
                    ptr::null_mut(),
                    &mut reg_type,
                    buf.as_mut_ptr().cast::<u8>(),
                    &mut actual_len,
                )
            };
            if status == ERROR_MORE_DATA {
                buf.resize((actual_len as usize).div_ceil(2), 0);
                continue;
            }
            if status != ERROR_SUCCESS || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ) {
                return None;
            }
            let valid_units = (actual_len as usize / 2).min(buf.len());
            let slice = &buf[..valid_units];
            let end = slice.iter().position(|&u| u == 0).unwrap_or(slice.len());
            let decoded = String::from_utf16_lossy(&slice[..end]);
            let trimmed = decoded.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        None
    }

    pub fn is_enabled() -> bool {
        read_run_value().is_some()
    }

    pub fn set_enabled(enabled: bool) -> io::Result<()> {
        let subkey = to_utf16_nul(RUN_SUBKEY);
        let value_name = to_utf16_nul(VALUE_NAME);

        if !enabled {
            let mut hkey: HKEY = ptr::null_mut();
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &mut hkey,
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            if status != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(status));
            }
            let key = RegKey(hkey);
            let status = unsafe { RegDeleteValueW(key.0, value_name.as_ptr()) };
            if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            return Err(io::Error::from_raw_os_error(status));
        }

        let exe = env::current_exe()?;
        let exe_str = exe.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "executable path is not valid UTF-8",
            )
        })?;
        let formatted = format_windows_run_value(exe_str);
        let wide = to_utf16_nul(&formatted);
        let cb_data = u32::try_from(wide.len() * 2).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "registry value too large")
        })?;

        let mut hkey: HKEY = ptr::null_mut();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                ptr::null_mut(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status));
        }
        let key = RegKey(hkey);

        let status = unsafe {
            RegSetValueExW(
                key.0,
                value_name.as_ptr(),
                0,
                REG_SZ,
                wide.as_ptr().cast::<u8>(),
                cb_data,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status));
        }
        Ok(())
    }

    pub fn sync_if_enabled(enabled: bool) {
        if !enabled {
            return;
        }
        let Some(existing) = read_run_value() else {
            return;
        };
        let Ok(exe) = env::current_exe() else {
            return;
        };
        let Some(exe_str) = exe.to_str() else {
            return;
        };
        let expected = format_windows_run_value(exe_str);
        if existing != expected {
            let _ = set_enabled(true);
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    use super::*;

    pub fn is_enabled() -> bool {
        false
    }

    pub fn set_enabled(_enabled: bool) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Launch on startup is not supported on this platform",
        ))
    }

    pub fn sync_if_enabled(_enabled: bool) {}
}

pub fn is_enabled() -> bool {
    platform::is_enabled()
}

pub fn set_enabled(enabled: bool) -> io::Result<()> {
    platform::set_enabled(enabled)
}

pub fn sync_if_enabled(enabled: bool) {
    platform::sync_if_enabled(enabled);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    #[cfg(target_os = "linux")]
    fn temp_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "flyplayer-autostart-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn xdg_path_resolution_prefers_non_empty_xdg_config_home() {
        assert_eq!(
            autostart_desktop_path_from(
                Some(OsStr::new("/custom/cfg")),
                Some(OsStr::new("/home/alice")),
            ),
            Some(PathBuf::from("/custom/cfg/autostart/flyplayer.desktop"))
        );
        assert_eq!(
            autostart_desktop_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/alice"))),
            Some(PathBuf::from("/home/alice/.config/autostart/flyplayer.desktop"))
        );
        assert_eq!(
            autostart_desktop_path_from(None, Some(OsStr::new("/home/alice"))),
            Some(PathBuf::from("/home/alice/.config/autostart/flyplayer.desktop"))
        );
        assert_eq!(
            autostart_desktop_path_from(
                Some(OsStr::new("relative/cfg")),
                Some(OsStr::new("/home/alice")),
            ),
            Some(PathBuf::from("/home/alice/.config/autostart/flyplayer.desktop"))
        );
        assert_eq!(
            autostart_desktop_path_from(Some(OsStr::new("")), Some(OsStr::new(""))),
            None
        );
    }

    #[test]
    fn xdg_exec_arg_escaping_handles_plain_percent_spaces_and_reserved_chars() {
        assert_eq!(escape_xdg_exec_arg("/usr/bin/flyplayer"), "/usr/bin/flyplayer");
        assert_eq!(
            escape_xdg_exec_arg("/opt/100%/flyplayer"),
            "/opt/100%%/flyplayer"
        );
        assert_eq!(
            escape_xdg_exec_arg("/opt/My Apps/flyplayer"),
            "\"/opt/My Apps/flyplayer\""
        );
        assert_eq!(
            escape_xdg_exec_arg("/opt/a\"b\\c$d`e%f/flyplayer"),
            "\"/opt/a\\\\\"b\\\\\\\\c\\\\$d\\\\`e%%f/flyplayer\""
        );
        assert_eq!(
            escape_xdg_exec_arg("/opt/bad\0path\r\n/flyplayer"),
            "/opt/badpath/flyplayer"
        );
    }

    #[test]
    fn desktop_entry_enabled_and_exec_parsing() {
        let enabled = build_desktop_entry("/opt/My Apps/flyplayer");
        assert!(desktop_entry_is_enabled(&enabled));
        assert_eq!(
            desktop_entry_exec_value(&enabled),
            Some("\"/opt/My Apps/flyplayer\"")
        );

        let hidden = "[Desktop Entry]\nType=Application\nHidden=TRUE\n";
        assert!(!desktop_entry_is_enabled(hidden));

        let gnome_disabled =
            "[Desktop Entry]\nType=Application\nX-GNOME-Autostart-enabled = False\n";
        assert!(!desktop_entry_is_enabled(gnome_disabled));

        let other_section =
            "[Desktop Entry]\nType=Application\nX-GNOME-Autostart-enabled=true\n[Other]\nHidden=true\n";
        assert!(desktop_entry_is_enabled(other_section));
    }

    #[test]
    fn windows_run_value_and_utf16_nul_helpers() {
        assert_eq!(
            format_windows_run_value(r"C:\Program Files\FlyPlayer\flyplayer.exe"),
            r#""C:\Program Files\FlyPlayer\flyplayer.exe""#
        );
        assert_eq!(
            format_windows_run_value(r"\\?\C:\Apps\FlyPlayer\flyplayer.exe"),
            r#""C:\Apps\FlyPlayer\flyplayer.exe""#
        );
        assert_eq!(
            format_windows_run_value(r"\\?\UNC\server\share\flyplayer.exe"),
            r#""\\server\share\flyplayer.exe""#
        );
        assert_eq!(
            format_windows_run_value("C:\\Bad\"Path\0\\flyplayer.exe"),
            r#""C:\BadPath\flyplayer.exe""#
        );

        assert_eq!(to_utf16_nul("Hi"), vec![b'H' as u16, b'i' as u16, 0]);
        assert_eq!(to_utf16_nul(""), vec![0]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_entry_roundtrip_and_sync_behavior() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("autostart/flyplayer.desktop");
        let exe_v1 = "/opt/My Apps/v1$app/flyplayer";
        let exe_v2 = "/opt/My Apps/v2%app/flyplayer";

        assert!(!platform::is_enabled_at(&path));

        // Enable writes atomic .desktop entry with properly escaped Exec=.
        platform::set_enabled_at(&path, true, exe_v1).unwrap();
        assert!(platform::is_enabled_at(&path));
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("Name=FlyPlayer\n"));
        assert!(content.contains("Icon=flyplayer\n"));
        assert!(content.contains("Terminal=false\n"));
        assert!(content.contains("X-GNOME-Autostart-enabled=true\n"));
        assert_eq!(
            desktop_entry_exec_value(&content),
            Some(escape_xdg_exec_arg(exe_v1).as_str())
        );

        // sync_if_enabled(false) must not modify or invoke exe lookup.
        platform::sync_if_enabled_at(&path, false, || panic!("should not query exe"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);

        // sync_if_enabled(true) heals a stale Exec= path.
        platform::sync_if_enabled_at(&path, true, || Ok(exe_v2.to_owned()));
        let healed = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            desktop_entry_exec_value(&healed),
            Some(escape_xdg_exec_arg(exe_v2).as_str())
        );

        // sync_if_enabled(true) preserves an externally disabled entry.
        let disabled = healed.replace(
            "X-GNOME-Autostart-enabled=true",
            "X-GNOME-Autostart-enabled=false",
        );
        std::fs::write(&path, &disabled).unwrap();
        assert!(!platform::is_enabled_at(&path));
        platform::sync_if_enabled_at(&path, true, || panic!("should not query disabled entry"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), disabled);

        // Disable removes file and is idempotent when already absent.
        platform::set_enabled_at(&path, false, exe_v2).unwrap();
        assert!(!path.exists());
        assert!(!platform::is_enabled_at(&path));
        platform::set_enabled_at(&path, false, exe_v2).unwrap();

        // sync_if_enabled(true) does NOT recreate an externally deleted file.
        platform::sync_if_enabled_at(&path, true, || panic!("should not recreate missing entry"));
        assert!(!path.exists());

        std::fs::remove_dir_all(dir).unwrap();
    }
}
