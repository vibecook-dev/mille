//! Identity of managed directories and files comes from open handles. In
//! particular, two same-sized NTFS files can have identical timestamps, and
//! different links to one file can cache different directory-entry metadata.

use std::fs::{File, OpenOptions};
#[cfg(target_os = "linux")]
use std::io;
use std::path::Path;
use std::time::SystemTime;

use crate::error::{io_err, DriveError, Result};
use crate::layout::{check_entry, check_type, Layout};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Identity {
    device: u64,
    index: u64,
    #[cfg(target_os = "linux")]
    mount: Option<u64>,
}

#[cfg(target_os = "linux")]
fn mount(file: &File) -> io::Result<u64> {
    use linux_raw_sys::general::{statx, STATX_MNT_ID};
    use std::os::fd::AsRawFd;

    // A bind mount can share st_dev and even point back at the very same
    // inode. Query the mount of this open descriptor, including under musl.
    let mut out = std::mem::MaybeUninit::<statx>::zeroed();
    // SAFETY: the descriptor lives through statx; the pathname is an empty
    // C string and the kernel receives a complete, writable statx buffer.
    if unsafe {
        libc::syscall(
            libc::SYS_statx,
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            STATX_MNT_ID,
            out.as_mut_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statx succeeded. Inspect the field only if marked available.
    let value = unsafe { out.assume_init() };
    if value.stx_mask & STATX_MNT_ID == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(value.stx_mnt_id)
}

impl Identity {
    pub(crate) fn of(file: &File, path: &Path) -> Result<Self> {
        #[cfg(unix)]
        let (device, index) = {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata().map_err(io_err(path))?;
            (meta.dev(), meta.ino())
        };
        #[cfg(windows)]
        let (device, index) = {
            let info = crate::layout::file_info(file).map_err(io_err(path))?;
            (
                u64::from(info.dwVolumeSerialNumber),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            )
        };
        #[cfg(not(any(unix, windows)))]
        let (device, index) = (0, 0);
        if index == 0 {
            return Err(DriveError::mismatch("missing file identity").with_path(path));
        }
        Ok(Self {
            device,
            index,
            #[cfg(target_os = "linux")]
            // Legacy drives and external sources need only dev/ino. Every
            // managed path must also pass same_volume, even on kernels
            // where statx is unavailable or blocked by a sandbox.
            mount: mount(file).ok(),
        })
    }

    pub(crate) fn directory(path: &Path) -> Result<Self> {
        Self::of(&open_entry(path, true, false)?, path)
    }

    pub(crate) fn same_volume(self, other: Self, path: &Path) -> Result<()> {
        #[cfg(target_os = "linux")]
        if self.mount.is_none() || self.mount != other.mount {
            return Err(DriveError::mismatch("missing or mismatched drive mount").with_path(path));
        }
        if self.device != other.device {
            return Err(DriveError::mismatch("drive volume changed").with_path(path));
        }
        Ok(())
    }
}

/// The parent is either checked by the managed namespace or supplied by a
/// source owner. Do not follow a substituted leaf, including a reparse point.
pub(crate) fn open_entry(path: &Path, directory: bool, read: bool) -> Result<File> {
    check_entry(path, directory)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = read;
        let flags = if directory { libc::O_DIRECTORY } else { 0 };
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | flags);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        if !read {
            // A metadata-only handle can coexist with the exclusive LOCK.
            options.access_mode(0);
        }
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    }
    let file = options.open(path).map_err(io_err(path))?;
    let meta = file.metadata().map_err(io_err(path))?;
    check_type(path, &meta, directory)?;
    Ok(file)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) identity: Identity,
    pub(crate) bytes: u64,
    pub(crate) readonly: bool,
    modified: SystemTime,
}

impl Stamp {
    pub(crate) fn of(file: &File, path: &Path) -> Result<Self> {
        let meta = file.metadata().map_err(io_err(path))?;
        check_type(path, &meta, false)?;
        Ok(Self {
            identity: Identity::of(file, path)?,
            bytes: meta.len(),
            readonly: meta.permissions().readonly(),
            modified: meta.modified().map_err(io_err(path))?,
        })
    }

    pub(crate) fn at(path: &Path) -> Result<Self> {
        Self::of(&open_entry(path, false, false)?, path)
    }

    pub(crate) fn confirm(self, held: &File, path: &Path) -> Result<()> {
        if Self::of(held, path)? != self || Self::at(path)? != self {
            return Err(DriveError::mismatch("file changed during use").with_path(path));
        }
        Ok(())
    }
}

/// Replacing the objects or staging folder need not change the drive LOCK.
/// Capture their identities while the owner is attaching, then fence both
/// detached replacement directories and a different filesystem below root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Namespace {
    root: Identity,
    lock: Identity,
    objects: Identity,
    staging: Identity,
    built: Identity,
}

impl Namespace {
    pub(crate) fn capture(layout: &Layout) -> Result<Self> {
        let root = Identity::directory(&layout.root)?;
        let directory = |path: &Path| {
            let id = Identity::directory(path)?;
            root.same_volume(id, path)?;
            Ok(id)
        };
        let lock = Stamp::at(&layout.lock)?.identity;
        root.same_volume(lock, &layout.lock)?;
        Ok(Self {
            root,
            lock,
            objects: directory(&layout.objects)?,
            staging: directory(&layout.staging)?,
            built: directory(&layout.built)?,
        })
    }

    pub(crate) fn check(self, layout: &Layout) -> Result<()> {
        if Self::capture(layout)? != self {
            return Err(DriveError::mismatch("drive directory replaced").with_path(&layout.root));
        }
        Ok(())
    }

    pub(crate) fn check_volume(self, id: Identity, path: &Path) -> Result<()> {
        self.root.same_volume(id, path)
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn managed_volume_requires_a_known_matching_mount_even_on_the_same_device() {
    let path = Path::new("objects");
    let root = Identity {
        device: 1,
        index: 7,
        mount: Some(11),
    };
    let nested = Identity {
        mount: Some(12),
        ..root
    };
    let unknown = Identity {
        mount: None,
        ..root
    };
    root.same_volume(root, path).unwrap();
    assert!(root.same_volume(nested, path).is_err());
    assert!(root.same_volume(unknown, path).is_err());
    assert!(unknown.same_volume(unknown, path).is_err());
}
