//! Publish received files without overwriting an existing destination.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
fn publish_once(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{HRESULT, PCWSTR};
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};
    let wide = |p: &Path| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let src = wide(src);
    let dst = wide(dst);
    // Without REPLACE_EXISTING or COPY_ALLOWED this is an atomic no-clobber move
    // on the destination filesystem, including Windows volumes without hard links.
    unsafe { MoveFileExW(PCWSTR(src.as_ptr()), PCWSTR(dst.as_ptr()), MOVE_FILE_FLAGS(0)) }
        .map_err(|err| match err.code() {
            code if code == HRESULT::from_win32(80) => io::Error::from_raw_os_error(80),
            code if code == HRESULT::from_win32(183) => io::Error::from_raw_os_error(183),
            code if code == HRESULT::from_win32(5) => io::Error::from_raw_os_error(5),
            _ => io::Error::other(err),
        })
}

#[cfg(not(windows))]
fn publish_once(src: &Path, dst: &Path) -> io::Result<()> {
    fs::hard_link(src, dst)?;
    let _ = fs::remove_file(src);
    Ok(())
}

/// Commit an already written temporary file to an unused name in its own directory.
/// The caller owns cleanup of the temporary file on failure.
pub fn publish_unique(temp: &Path, dir: &Path, name: &str) -> io::Result<PathBuf> {
    let path = Path::new(name);
    if path.file_name() != Some(path.as_os_str()) || name.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a leaf file name"));
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let extension = path.extension().and_then(|s| s.to_str());
    let absolute = fs::canonicalize(dir)?;
    let temp = absolute.join(temp.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    for n in 0..=999 {
        let candidate = if n == 0 {
            name.to_string()
        } else if let Some(ext) = extension {
            format!("{stem} ({n}).{ext}")
        } else {
            format!("{stem} ({n})")
        };
        let dst = absolute.join(&candidate);
        match publish_once(&temp, &dst) {
            Ok(()) => return Ok(dir.join(candidate)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied
                && fs::symlink_metadata(&dst).is_ok() => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no unused file name found"))
}

/// Stage a copy completely before publishing it. Never truncate somebody else's file.
pub fn write_unique(
    dir: &Path,
    name: &str,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let (temp, mut file) = loop {
        let path = dir.join(format!(".uulite-part-save-{}-{}.tmp", std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => break (path, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
    }
    let cleanup = RemoveOnDrop(temp);
    let result = write(&mut file).and_then(|_| file.flush()).and_then(|_| file.sync_all());
    drop(file);
    result?;
    publish_unique(&cleanup.0, dir, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn colliding_writers_get_distinct_complete_names() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("uulite-save-test-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&dir)?;
        fs::write(dir.join("照片.png"), b"original")?;
        fs::create_dir(dir.join("照片 (1).png"))?;
        let (a, b) = std::thread::scope(|scope| -> io::Result<_> {
            let a = scope.spawn(|| write_unique(&dir, "照片.png", |f| f.write_all(b"new A")));
            let b = scope.spawn(|| write_unique(&dir, "照片.png", |f| f.write_all(b"new B")));
            Ok((a.join().unwrap()?, b.join().unwrap()?))
        })?;
        assert_ne!(a, b);
        assert_eq!(fs::read(a)?, b"new A");
        assert_eq!(fs::read(b)?, b"new B");
        assert_eq!(fs::read(dir.join("照片.png"))?, b"original");
        let interrupted = write_unique(&dir, "partial.bin", |out| {
            out.write_all(b"not complete")?;
            Err(io::Error::new(io::ErrorKind::Interrupted, "simulated IO failure"))
        });
        assert!(interrupted.is_err());
        assert!(!dir.join("partial.bin").exists());
        assert_eq!(fs::read_dir(&dir)?.count(), 4);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
