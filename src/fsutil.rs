//! Atomic file writes, directory permissions, and inter-process advisory locking.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// Ensure `path` exists as a directory and best-effort apply `mode`.
pub fn ensure_dir(path: &Path, mode: u32) -> io::Result<PathBuf> {
    fs::create_dir_all(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    Ok(path.to_path_buf())
}

/// Write `data` atomically via temp file in same directory + `sync_all` + `rename` + parent dir `fsync`.
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_dir(parent, 0o700)?;

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".{name}."))
        .suffix(".tmp")
        .tempfile_in(parent)?;

    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.write_all(data)?;
    tmp.as_file().flush()?;
    tmp.as_file().sync_all()?;

    let _file = tmp.persist(path).map_err(|e| e.error)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));

    // Best-effort fsync on parent directory to persist rename.
    if let Ok(dir_file) = File::open(parent) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

/// Exclusive advisory `flock` guard. Automatically releases on drop.
pub struct FileLock {
    file: File,
}

impl FileLock {
    pub fn acquire(lock_path: &Path) -> io::Result<Self> {
        let parent = lock_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        ensure_dir(parent, 0o700)?;

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(lock_path)?;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));

        // SAFETY: `file` owns a valid open file descriptor for the duration of the lock.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // SAFETY: `self.file` holds a valid fd locked by `FileLock::acquire`.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Acquire multiple advisory file locks in deterministic sorted canonical path order.
pub fn acquire_locks<I, P>(lock_paths: I) -> io::Result<Vec<FileLock>>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut unique: BTreeSet<PathBuf> = BTreeSet::new();
    for p in lock_paths {
        let path = p.as_ref();
        let canonical = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => fs::canonicalize(parent)
                .unwrap_or_else(|_| parent.to_path_buf())
                .join(name),
            _ => path.to_path_buf(),
        };
        unique.insert(canonical);
    }

    let mut guards = Vec::with_capacity(unique.len());
    for lp in unique {
        guards.push(FileLock::acquire(&lp)?);
    }
    Ok(guards)
}
