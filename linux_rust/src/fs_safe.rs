use serde::{de::DeserializeOwned, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(windows)]
    let _ = dir;
    Ok(())
}

pub(crate) fn reserve_temp(path: &Path) -> io::Result<(PathBuf, File)> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing file name"))?;
    loop {
        let mut temp_name = std::ffi::OsString::from(".");
        temp_name.push(name);
        temp_name.push(format!(
            ".{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp = path.with_file_name(temp_name);
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let (tmp, mut file) = reserve_temp(path)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn atomic_write_json<T: Serialize>(
    path: &Path,
    value: &T,
    pretty: bool,
    trim_after: bool,
) -> io::Result<()> {
    let bytes = if pretty {
        serde_json::to_vec_pretty(value)
    } else {
        serde_json::to_vec(value)
    }
    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let result = atomic_write_bytes(path, &bytes);
    drop(bytes);
    if trim_after {
        crate::types::trim_allocator();
    }
    result
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoadOutcome<T> {
    Loaded(T),
    Missing,
    Corrupt(String),
}

pub fn read_strict(path: &Path) -> LoadOutcome<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => LoadOutcome::Loaded(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => LoadOutcome::Missing,
        Err(err) => LoadOutcome::Corrupt(err.to_string()),
    }
}

pub fn load_json_strict_with<T>(
    path: &Path,
    parse: impl FnOnce(&[u8]) -> Result<T, String>,
) -> LoadOutcome<T> {
    match read_strict(path) {
        LoadOutcome::Loaded(bytes) => match parse(&bytes) {
            Ok(value) => LoadOutcome::Loaded(value),
            Err(err) => LoadOutcome::Corrupt(err),
        },
        LoadOutcome::Missing => LoadOutcome::Missing,
        LoadOutcome::Corrupt(err) => LoadOutcome::Corrupt(err),
    }
}

pub fn load_json_strict<T: DeserializeOwned>(path: &Path) -> LoadOutcome<T> {
    load_json_strict_with(path, |bytes| {
        serde_json::from_slice(bytes).map_err(|err| err.to_string())
    })
}

pub struct TempJobDir {
    path: PathBuf,
}

impl TempJobDir {
    pub fn new(prefix: &str) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        loop {
            let path = std::env::temp_dir().join(format!(
                "flyplayer-{prefix}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempJobDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn publish_no_clobber(src: &Path, dst: &Path) -> io::Result<PathBuf> {
    let dir = dst
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stem = dst
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing UTF-8 file stem"))?;
    let ext = dst.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    match crate::local::move_unique(src, dir, stem, ext) {
        Ok(path) => return Ok(path),
        Err(err) => {
            #[cfg(unix)]
            let cross_device = err.raw_os_error() == Some(libc::EXDEV);
            #[cfg(windows)]
            let cross_device = err.raw_os_error() == Some(17);
            #[cfg(not(any(unix, windows)))]
            let cross_device = false;
            if !cross_device {
                return Err(err);
            }
        }
    }
    let (tmp, mut file) = reserve_temp(dst)?;
    let result = (|| {
        io::copy(&mut File::open(src)?, &mut file)?;
        file.sync_all()
    })();
    drop(file);
    let result = result.and_then(|()| {
        let published = crate::local::move_unique(&tmp, dir, stem, ext)?;
        fs::remove_file(src)?;
        Ok(published)
    });
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn download_to_file_verified(
    reader: &mut dyn io::Read,
    dst: &Path,
    expected_len: Option<u64>,
    max_bytes: Option<u64>,
    cancel: Option<&AtomicBool>,
) -> io::Result<u64> {
    download_to_file_verified_until(reader, dst, expected_len, max_bytes, &mut || {
        cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
    })
}

pub fn download_to_file_verified_until(
    reader: &mut dyn io::Read,
    dst: &Path,
    expected_len: Option<u64>,
    max_bytes: Option<u64>,
    is_canceled: &mut dyn FnMut() -> bool,
) -> io::Result<u64> {
    if let Some(parent) = dst.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut file = File::create(dst)?;
    let result = (|| {
        let mut buffer = [0; 16 * 1024];
        let mut received = 0;
        loop {
            if is_canceled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Download cancelled",
                ));
            }
            let count = match reader.read(&mut buffer) {
                Ok(count) => count,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            if count == 0 {
                break;
            }
            received += count as u64;
            if max_bytes.is_some_and(|max| received > max) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Download exceeded size limit",
                ));
            }
            file.write_all(&buffer[..count])?;
        }
        if received == 0 || expected_len.is_some_and(|expected| expected != received) {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Incomplete download",
            ));
        }
        file.sync_all()?;
        Ok(received)
    })();
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(dst);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn strict_json_distinguishes_missing_corrupt_and_loaded() {
        let job = TempJobDir::new("strict-json").unwrap();
        let path = job.path().join("data.json");
        assert_eq!(load_json_strict::<Vec<u32>>(&path), LoadOutcome::Missing);
        fs::write(&path, b"invalid JSON").unwrap();
        assert!(matches!(
            load_json_strict::<Vec<u32>>(&path),
            LoadOutcome::Corrupt(_)
        ));
        assert!(matches!(
            load_json_strict::<Vec<u32>>(job.path()),
            LoadOutcome::Corrupt(_)
        ));
        fs::write(&path, b"[1,2,3]").unwrap();
        assert_eq!(
            load_json_strict(&path),
            LoadOutcome::Loaded(vec![1_u32, 2, 3])
        );
        assert_eq!(
            load_json_strict_with::<()>(&path, |_| Err("rejected".into())),
            LoadOutcome::Corrupt("rejected".into())
        );
    }

    #[test]
    fn atomic_write_overwrites_and_creates_parents() {
        let job = TempJobDir::new("atomic-write").unwrap();
        let path = job.path().join("nested/data");
        atomic_write_bytes(&path, b"old").unwrap();
        atomic_write_bytes(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn atomic_write_failed_rename_preserves_target_and_cleans_temp() {
        let job = TempJobDir::new("atomic-failure").unwrap();
        let target = job.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("original"), b"keep").unwrap();
        assert!(atomic_write_bytes(&target, b"replace").is_err());
        assert_eq!(fs::read(target.join("original")).unwrap(), b"keep");
        let entries: Vec<_> = fs::read_dir(job.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries, vec![target]);
    }

    #[test]
    fn atomic_json_supports_both_formats() {
        let job = TempJobDir::new("atomic-json").unwrap();
        let path = job.path().join("data.json");
        for pretty in [false, true] {
            atomic_write_json(&path, &vec![1, 2], pretty, true).unwrap();
            assert_eq!(load_json_strict(&path), LoadOutcome::Loaded(vec![1, 2]));
            assert_eq!(fs::read(&path).unwrap().contains(&b'\n'), pretty);
        }
    }

    #[test]
    fn temp_job_dirs_are_private_unique_and_removed_recursively() {
        let first = TempJobDir::new("job-test").unwrap();
        let second = TempJobDir::new("job-test").unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(first.path().parent(), Some(std::env::temp_dir().as_path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(first.path()).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let path = first.path().to_path_buf();
        fs::create_dir(path.join("nested")).unwrap();
        fs::write(path.join("nested/download.part"), b"partial").unwrap();
        drop(first);
        assert!(!path.exists());
        assert!(second.path().is_dir());
    }

    #[test]
    fn publish_preserves_existing_files_and_adds_suffixes() {
        let job = TempJobDir::new("publish").unwrap();
        let dst = job.path().join("Song.mp3");
        let src = job.path().join("download.part");
        fs::write(&dst, b"original").unwrap();
        for suffix in [2, 3] {
            fs::write(&src, format!("version {suffix}")).unwrap();
            let published = publish_no_clobber(&src, &dst).unwrap();
            assert_eq!(published, job.path().join(format!("Song ({suffix}).mp3")));
            assert_eq!(
                fs::read(published).unwrap(),
                format!("version {suffix}").as_bytes()
            );
            assert!(!src.exists());
        }
        assert_eq!(fs::read(&dst).unwrap(), b"original");
    }

    #[test]
    fn download_rejects_empty_truncated_and_oversized_streams() {
        let job = TempJobDir::new("download-invalid").unwrap();
        let dst = job.path().join("download.part");
        for (bytes, expected, max, kind, message) in [
            (
                &b""[..],
                None,
                None,
                io::ErrorKind::UnexpectedEof,
                "Incomplete download",
            ),
            (
                &b"short"[..],
                Some(10),
                None,
                io::ErrorKind::UnexpectedEof,
                "Incomplete download",
            ),
            (
                &b"oversized"[..],
                None,
                Some(3),
                io::ErrorKind::InvalidData,
                "Download exceeded size limit",
            ),
        ] {
            let err = download_to_file_verified(&mut Cursor::new(bytes), &dst, expected, max, None)
                .unwrap_err();
            assert_eq!(err.kind(), kind);
            assert_eq!(err.to_string(), message);
            assert!(!dst.exists());
        }
    }

    #[test]
    fn download_honors_cancellation_and_cleans_up() {
        let job = TempJobDir::new("download-cancel").unwrap();
        let dst = job.path().join("download.part");
        let cancel = AtomicBool::new(true);
        let mut reader = Cursor::new(b"bytes");
        let err =
            download_to_file_verified(&mut reader, &dst, None, None, Some(&cancel)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(err.to_string(), "Download cancelled");
        assert_eq!(reader.position(), 0);
        assert!(!dst.exists());
    }

    #[test]
    fn download_retries_interrupted_reads() {
        struct InterruptedReader {
            interrupted: bool,
            bytes: Cursor<&'static [u8]>,
        }
        impl io::Read for InterruptedReader {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                io::Read::read(&mut self.bytes, buffer)
            }
        }
        let job = TempJobDir::new("download-interrupted").unwrap();
        let dst = job.path().join("download.part");
        let mut reader = InterruptedReader {
            interrupted: false,
            bytes: Cursor::new(b"complete"),
        };
        assert_eq!(
            download_to_file_verified(&mut reader, &dst, Some(8), Some(8), None).unwrap(),
            8
        );
        assert_eq!(fs::read(dst).unwrap(), b"complete");
    }

    #[test]
    fn download_cleans_up_on_reader_error() {
        struct FailingReader;
        impl io::Read for FailingReader {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("read failed"))
            }
        }
        let job = TempJobDir::new("download-error").unwrap();
        let dst = job.path().join("download.part");
        assert!(download_to_file_verified(&mut FailingReader, &dst, None, None, None).is_err());
        assert!(!dst.exists());
    }

    #[test]
    fn download_succeeds_with_exact_length_and_multiple_buffers() {
        let job = TempJobDir::new("download-ok").unwrap();
        let dst = job.path().join("nested/download.part");
        let bytes = vec![42; 40_000];
        let received = download_to_file_verified(
            &mut Cursor::new(&bytes),
            &dst,
            Some(40_000),
            Some(40_000),
            Some(&AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(received, 40_000);
        assert_eq!(fs::read(dst).unwrap(), bytes);
    }
}
