//! One `Drive` per root: an exclusive lock on `<root>/LOCK`, held for the
//! drive's life and released by the OS when the process ends, however it ends.
//!
//! Unix takes `flock(LOCK_EX | LOCK_NB)`, which conflicts between two opens
//! even inside one process. Windows opens the file with no sharing at all, so a
//! second open fails with a sharing violation. Neither needs a newer toolchain
//! than this workspace's `rust-version` (std's `File::try_lock` is newer).

use std::fs::{File, OpenOptions};
use std::path::Path;

use crate::error::{DriveError, DriveErrorCode, Result};

#[derive(Debug)]
pub(crate) struct DriveLock {
    _file: File,
}

fn busy(path: &Path) -> DriveError {
    DriveError::new(
        DriveErrorCode::Busy,
        format!("{} is open in another Drive", path.display()),
    )
    .with_path(path)
}

impl DriveLock {
    pub(crate) fn acquire(path: &Path) -> Result<Self> {
        Self::open(path, true)
    }

    pub(crate) fn existing(path: &Path) -> Result<Self> {
        Self::open(path, false)
    }

    /// A mounted path may be reused after a detach. A lock on the old
    /// inode grants no rights to a different repository at the same path.
    pub(crate) fn check_held(&self, path: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let held = self
                ._file
                .metadata()
                .map_err(|err| DriveError::io(err, path))?;
            let current = crate::layout::check_entry(path, false)?;
            if (held.dev(), held.ino()) != (current.dev(), current.ino()) || held.nlink() != 1 {
                return Err(DriveError::mismatch("drive lock changed").with_path(path));
            }
        }
        #[cfg(windows)]
        {
            use crate::error::io_err;
            use crate::layout::file_info;
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
            };

            // A metadata-only open doesn't conflict with our exclusive
            // read/write handle. Compare both handles: sharing restrictions
            // alone don't prove the parent still resolves to the same volume.
            let current = OpenOptions::new()
                .access_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .map_err(io_err(path))?;
            let held = file_info(&self._file).map_err(io_err(path))?;
            let current = file_info(&current).map_err(io_err(path))?;
            if held.nNumberOfLinks != 1
                || current.nNumberOfLinks != 1
                || current.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || held.dwVolumeSerialNumber != current.dwVolumeSerialNumber
                || held.nFileIndexHigh != current.nFileIndexHigh
                || held.nFileIndexLow != current.nFileIndexLow
            {
                return Err(DriveError::mismatch("drive lock changed").with_path(path));
            }
        }
        #[cfg(not(any(unix, windows)))]
        self._file
            .metadata()
            .map_err(|err| DriveError::io(err, path))?;
        Ok(())
    }

    #[cfg(unix)]
    fn open(path: &Path, create: bool) -> Result<Self> {
        use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .create(create)
            .truncate(false)
            .open(path)
            .map_err(|err| DriveError::io(err, path))?;
        // SAFETY: `flock` reads only the descriptor, which `file` owns and
        // keeps open for as long as the lock is held.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(busy(path));
            }
            return Err(DriveError::io(err, path));
        }
        Ok(Self { _file: file })
    }

    #[cfg(windows)]
    fn open(path: &Path, create: bool) -> Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;

        // ERROR_SHARING_VIOLATION (32) / ERROR_LOCK_VIOLATION (33).
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .share_mode(0)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => Ok(Self { _file: file }),
            Err(err) if matches!(err.raw_os_error(), Some(32 | 33)) => Err(busy(path)),
            Err(err) => Err(DriveError::io(err, path)),
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn open(path: &Path, create: bool) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(path)
            .map_err(|err| DriveError::io(err, path))?;
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(unix, windows))]
    #[test]
    fn a_held_lock_cannot_authorize_a_different_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("LOCK");
        let lock = DriveLock::acquire(&path).unwrap();
        let other = dir.path().join("other");
        std::fs::write(&other, b"").unwrap();
        lock.check_held(&path).unwrap();
        assert_eq!(
            lock.check_held(&other).unwrap_err().code(),
            DriveErrorCode::Mismatch
        );
    }

    #[test]
    fn a_second_lock_on_one_root_is_ebusy_until_the_first_drops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("LOCK");
        let first = DriveLock::acquire(&path).unwrap();
        let second = DriveLock::acquire(&path).unwrap_err();
        assert_eq!(second.code(), DriveErrorCode::Busy);
        drop(first);
        DriveLock::acquire(&path).unwrap();
    }
}
