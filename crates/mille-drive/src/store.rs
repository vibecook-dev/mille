//! The object store: files named by their blake3 under `objects/`, written
//! once, read-only after, verified on the way in (DR-L2, DR-L3, DR-L5).
//!
//! Every way in — a local put by hard link or by copy, a pulled file admitted
//! from a transport — stages the bytes under a temporary name, hashes what was
//! staged, and only then publishes it under its digest. Publishing is a rename
//! taken under one gate, after checking the name is free: the first writer of
//! an object wins and every later one learns `Existed` (DR-L5). The gate is
//! process-wide for this root, and the root's LOCK keeps other processes out.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::digest::{Blake3, IO_CHUNK};
use crate::error::{io_err, DriveError, DriveErrorCode, Result};
use crate::identity::{open_entry, Identity, Namespace, Stamp};
use crate::layout::{
    check_entry, remove_file_force, set_readonly, sync_directory, temp_name, Layout,
};

/// How `put_file` brings a file in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutMode {
    /// A hard link: the object shares the source's inode, and no bytes are
    /// copied. Fails across volumes.
    Link,
    /// A copy, hashed as it is written.
    Copy,
    /// A hard link when the volume allows one, else a copy. The outcome says
    /// which happened.
    LinkOrCopy,
}

/// What `put_file` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PutHow {
    Linked,
    Copied,
    /// The drive already held the object; nothing was written.
    Existed,
}

/// An object's name and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectRef {
    pub blake3: Blake3,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PutOutcome {
    pub object: ObjectRef,
    pub how: PutHow,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GcReport {
    pub dry_run: bool,
    /// Objects removed, or that a dry run would remove, in digest order.
    pub removed: Vec<ObjectRef>,
    /// Objects kept.
    pub retained: usize,
    pub bytes_freed: u64,
}

pub(crate) struct ObjectStore {
    layout: Layout,
    max_object_bytes: u64,
    publish_gate: Mutex<()>,
    namespace: Option<Namespace>,
}

/// A hard link's result: done, or refused by the volume (the caller may copy).
enum LinkAttempt {
    Done(PutOutcome),
    Refused(io::Error),
}

fn too_big(path: &Path, bytes: u64, max: u64) -> DriveError {
    let shown = path.display();
    let message = format!("{shown} is {bytes} bytes, over the drive's {max}-byte object limit");
    DriveError::new(DriveErrorCode::TooBig, message).with_path(path)
}

fn check_expect(expect: Option<&Blake3>, actual: &Blake3, path: &Path) -> Result<()> {
    match expect {
        Some(expect) if expect != actual => {
            let shown = path.display();
            let message = format!("{shown} hashes to {actual}, not the expected {expect}");
            Err(DriveError::mismatch(message).with_path(path))
        }
        _ => Ok(()),
    }
}

/// One read, retried on `EINTR`; `None` at the end of the file.
fn read_chunk(input: &mut File, buf: &mut [u8], path: &Path) -> Result<Option<usize>> {
    loop {
        match input.read(buf) {
            Ok(0) => return Ok(None),
            Ok(n) => return Ok(Some(n)),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(DriveError::io(err, path)),
        }
    }
}

/// The digest and length of `path`, refusing past `limit` bytes.
fn hash_file(path: &Path, limit: u64) -> Result<(Blake3, u64)> {
    let mut input = File::open(path).map_err(io_err(path))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; IO_CHUNK];
    let mut total = 0u64;
    while let Some(n) = read_chunk(&mut input, &mut buf, path)? {
        total += n as u64;
        if total > limit {
            return Err(too_big(path, total, limit));
        }
        hasher.update(&buf[..n]);
    }
    Ok((Blake3::from_hasher(&hasher), total))
}

/// Copy `src` to a new file `dst`, hashing what is written, refusing past
/// `limit` bytes. `dst` is flushed to disk before this returns.
fn copy_hashing(src: &Path, dst: &Path, limit: u64) -> Result<(Blake3, u64)> {
    let mut input = File::open(src).map_err(io_err(src))?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut output = options.open(dst).map_err(io_err(dst))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; IO_CHUNK];
    let mut total = 0u64;
    while let Some(n) = read_chunk(&mut input, &mut buf, src)? {
        total += n as u64;
        if total > limit {
            return Err(too_big(src, total, limit));
        }
        hasher.update(&buf[..n]);
        output.write_all(&buf[..n]).map_err(io_err(dst))?;
    }
    output.sync_all().map_err(io_err(dst))?;
    Ok((Blake3::from_hasher(&hasher), total))
}

/// Open a regular file without following the final component. The caller
/// owns and fences the parent directories. Check the opened handle too.
fn checked_file(path: &Path) -> Result<File> {
    let before = Stamp::at(path)?;
    let file = open_entry(path, false, true)?;
    if Stamp::of(&file, path)? != before {
        return Err(DriveError::mismatch("file changed while opening").with_path(path));
    }
    Ok(file)
}

/// Stream and check an exact declared length without growing a staging
/// file past it. The last read detects a growing source.
fn checked_stream(
    input: &mut File,
    path: &Path,
    bytes: u64,
    mut into: impl Write,
    dst: &Path,
) -> Result<Blake3> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; IO_CHUNK];
    let mut remain = bytes;
    while let Some(n) = read_chunk(input, &mut buf, path)? {
        remain = remain
            .checked_sub(n as u64)
            .ok_or_else(|| DriveError::mismatch("file grew").with_path(path))?;
        hasher.update(&buf[..n]);
        into.write_all(&buf[..n]).map_err(io_err(dst))?;
    }
    if remain != 0 {
        return Err(DriveError::mismatch("file shortened").with_path(path));
    }
    Ok(Blake3::from_hasher(&hasher))
}

/// Only positive proof of exactly one link permits collection. A drive
/// object can have an external release link in a completely different tree.
#[cfg(unix)]
fn single_link(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink() == 1)
}

#[cfg(windows)]
fn single_link(file: &File) -> io::Result<bool> {
    Ok(crate::layout::file_info(file)?.nNumberOfLinks == 1)
}

#[cfg(not(any(unix, windows)))]
fn single_link(_file: &File) -> io::Result<bool> {
    Ok(false)
}

#[cfg(not(windows))]
fn collection_handle(path: &Path, _dry_run: bool) -> Result<File> {
    checked_file(path)
}

#[cfg(windows)]
fn collection_handle(path: &Path, dry_run: bool) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    };
    if dry_run {
        return checked_file(path);
    }
    // Deny other writes and renames through the link-count check and
    // deletion. Use the already checked handle for disposition.
    OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(io_err(path))
}

#[cfg(windows)]
fn remove_single(file: &File, path: &Path, _shard: Identity) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfoEx, SetFileInformationByHandle, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        FILE_DISPOSITION_INFO_EX,
    };
    // A path-based chmod-and-retry could clear read-only protection on
    // a new release link. Refuse on filesystems lacking this operation.
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    // SAFETY: file holds a live handle with DELETE access. The structure
    // is fully initialized and matches the disposition information class.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(DriveError::io(io::Error::last_os_error(), path));
    }
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // stat fields differ between Darwin and Linux
fn remove_single(file: &File, path: &Path, shard: Identity) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let parent = path.parent().expect("object shard");
    let dir = open_entry(parent, true, false)?;
    let name = std::ffi::CString::new(path.file_name().expect("object name").as_bytes())
        .map_err(|_| DriveError::invalid("invalid object name"))?;
    if Identity::of(&dir, parent)? != shard {
        return Err(DriveError::mismatch("object shard changed").with_path(parent));
    }
    let mut out = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: live descriptor, single digest component and writable stat.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            out.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(DriveError::io(io::Error::last_os_error(), path));
    }
    // SAFETY: fstatat initialized the structure.
    let current = unsafe { out.assume_init() };
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata().map_err(io_err(path))?;
    if current.st_dev as u64 != held.dev()
        || current.st_ino as u64 != held.ino()
        || current.st_nlink != 1
        || held.nlink() != 1
    {
        return Err(DriveError::mismatch("object changed before unlink").with_path(path));
    }
    // SAFETY: same pinned directory and digest. Host excludes other writers.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(DriveError::io(io::Error::last_os_error(), path));
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn remove_single(_file: &File, path: &Path, _shard: Identity) -> Result<()> {
    Err(DriveError::invalid("unsupported managed collector").with_path(path))
}

impl ObjectStore {
    pub(crate) fn new(layout: Layout, max_object_bytes: u64) -> Self {
        Self {
            layout,
            max_object_bytes,
            publish_gate: Mutex::new(()),
            namespace: None,
        }
    }

    pub(crate) fn pin(&mut self, namespace: Namespace) {
        self.namespace = Some(namespace);
    }

    pub(crate) fn check_namespace(&self) -> Result<()> {
        if let Some(pinned) = self.namespace {
            pinned.check(&self.layout)?;
        }
        Ok(())
    }

    fn check_volume(&self, id: Identity, path: &Path) -> Result<()> {
        if let Some(pinned) = self.namespace {
            pinned.check_volume(id, path)?;
        }
        Ok(())
    }

    fn shard(&self, path: &Path) -> Result<Identity> {
        let id = Identity::directory(path)?;
        self.check_volume(id, path)?;
        Ok(id)
    }

    pub(crate) fn temp_path(&self, kind: &str) -> PathBuf {
        self.layout.staging.join(temp_name(kind))
    }

    pub(crate) fn object_path(&self, digest: &Blake3) -> PathBuf {
        self.layout.object_path(digest)
    }

    pub(crate) fn has(&self, digest: &Blake3) -> bool {
        if self.namespace.is_some() {
            let path = self.object_path(digest);
            return self.shard(path.parent().expect("object shard")).is_ok()
                && Stamp::at(&path)
                    .is_ok_and(|stamp| self.check_volume(stamp.identity, &path).is_ok());
        }
        match fs::symlink_metadata(self.object_path(digest)) {
            Ok(meta) => meta.is_file(),
            Err(_) => false,
        }
    }

    /// Only absence of a shard or its object counts as a miss. The
    /// repository itself must still be present even on a miss.
    pub(crate) fn verified_object_path(
        &self,
        digest: &Blake3,
        bytes: u64,
    ) -> Result<Option<PathBuf>> {
        let _gate = self.publish_gate.lock();
        self.lookup(digest, bytes)
    }

    fn lookup(&self, digest: &Blake3, bytes: u64) -> Result<Option<PathBuf>> {
        let path = self.object_path(digest);
        if bytes > self.max_object_bytes {
            return Err(too_big(&path, bytes, self.max_object_bytes));
        }
        self.check_namespace()?;
        check_entry(&self.layout.root, true)?;
        check_entry(&self.layout.objects, true)?;
        let shard = path.parent().expect("object shard");
        let shard_id = match self.shard(shard) {
            Ok(id) => id,
            Err(err) if err.code() == DriveErrorCode::NotFound => {
                self.check_namespace()?;
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        if let Err(err) = check_entry(&path, false) {
            if err.code() != DriveErrorCode::NotFound {
                return Err(err);
            }
            self.check_namespace()?;
            if self.shard(shard)? != shard_id {
                return Err(DriveError::mismatch("object shard changed").with_path(shard));
            }
            return Ok(None);
        }
        let mut file = checked_file(&path)?;
        self.verify_handle(&mut file, &path, digest, bytes)?;
        self.check_namespace()?;
        if self.shard(shard)? != shard_id {
            return Err(DriveError::mismatch("object shard changed").with_path(shard));
        }
        Ok(Some(path))
    }

    fn verify_handle(
        &self,
        file: &mut File,
        path: &Path,
        digest: &Blake3,
        bytes: u64,
    ) -> Result<Stamp> {
        let before = Stamp::of(file, path)?;
        self.check_volume(before.identity, path)?;
        if bytes > self.max_object_bytes {
            return Err(too_big(path, bytes, self.max_object_bytes));
        }
        if before.bytes != bytes || !before.readonly {
            return Err(
                DriveError::mismatch("object size differs or object is writable").with_path(path),
            );
        }
        let actual = checked_stream(file, path, bytes, io::sink(), path)?;
        check_expect(Some(digest), &actual, path)?;
        before.confirm(file, path)?;
        Ok(before)
    }

    /// Detach once into a new private inode, with no source links. Publish
    /// without overwriting an existing name, even after a competing put.
    pub(crate) fn put_verified_file(
        &self,
        src: &Path,
        expect: Option<&Blake3>,
        expected_bytes: Option<u64>,
    ) -> Result<PutOutcome> {
        let mut file = checked_file(src)?;
        let before = Stamp::of(&file, src)?;
        let bytes = before.bytes;
        if bytes > self.max_object_bytes {
            return Err(too_big(src, bytes, self.max_object_bytes));
        }
        if expected_bytes.is_some_and(|n| n != bytes) {
            return Err(DriveError::mismatch("source size differs from manifest").with_path(src));
        }
        self.stage_verified(bytes, |output, tmp| {
            let actual = checked_stream(&mut file, src, bytes, output, tmp)?;
            check_expect(expect, &actual, src)?;
            before.confirm(&file, src)?;
            Ok(actual)
        })
    }

    pub(crate) fn put_verified_bytes(&self, data: &[u8]) -> Result<PutOutcome> {
        let bytes = data.len() as u64;
        if bytes > self.max_object_bytes {
            return Err(too_big(&self.layout.staging, bytes, self.max_object_bytes));
        }
        let digest = Blake3::of(data);
        if self.verified_object_path(&digest, bytes)?.is_some() {
            return Ok(PutOutcome {
                object: ObjectRef {
                    blake3: digest,
                    bytes,
                },
                how: PutHow::Existed,
            });
        }
        self.stage_verified(bytes, |output, tmp| {
            output.write_all(data).map_err(io_err(tmp))?;
            Ok(digest)
        })
    }

    fn stage_verified(
        &self,
        bytes: u64,
        write: impl FnOnce(&mut File, &Path) -> Result<Blake3>,
    ) -> Result<PutOutcome> {
        check_entry(&self.layout.root, true)?;
        check_entry(&self.layout.staging, true)?;
        self.check_namespace()?;
        let tmp = self.temp_path("checked");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(io_err(&tmp))?;
        let staged = Identity::of(&file, &tmp)?;
        self.check_volume(staged, &tmp)?;
        let result = (|| {
            let digest = write(&mut file, &tmp)?;
            file.sync_all().map_err(io_err(&tmp))?;
            drop(file);
            // NTFS can apply the last write timestamp when the final
            // writer closes. Compare the original handle ID across close.
            let stamp = Stamp::at(&tmp)?;
            if stamp.identity != staged || stamp.bytes != bytes {
                return Err(DriveError::mismatch("staged object replaced").with_path(&tmp));
            }
            let object = ObjectRef {
                blake3: digest,
                bytes,
            };
            let _gate = self.publish_gate.lock();
            if self.lookup(&digest, bytes)?.is_some() {
                return Ok(PutOutcome {
                    object,
                    how: PutHow::Existed,
                });
            }
            let path = self.object_path(&digest);
            let shard = path.parent().expect("object shard");
            match fs::create_dir(shard) {
                Ok(()) => sync_directory(&self.layout.objects)?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    check_entry(shard, true)?;
                }
                Err(e) => return Err(DriveError::io(e, shard)),
            }
            self.check_namespace()?;
            self.shard(shard)?;
            if stamp != Stamp::at(&tmp)? {
                return Err(DriveError::mismatch("staged object changed").with_path(&tmp));
            }
            // Only the drive's own temporary is linked. Hard-link creation
            // is atomic and cannot clobber a conflicting destination.
            #[cfg(not(windows))]
            set_readonly(&tmp).map_err(io_err(&tmp))?;
            fs::hard_link(&tmp, &path).map_err(io_err(&path))?;
            fs::remove_file(&tmp).map_err(io_err(&tmp))?;
            // Windows disallows unlinking a read-only file. Apply the bit
            // under the gate immediately after removing the staging name.
            #[cfg(windows)]
            set_readonly(&path).map_err(io_err(&path))?;
            sync_directory(shard)?;
            sync_directory(&self.layout.staging)?;
            if self.lookup(&digest, bytes)?.is_none() {
                return Err(DriveError::mismatch("published object disappeared").with_path(&path));
            }
            Ok(PutOutcome {
                object,
                how: PutHow::Copied,
            })
        })();
        if !matches!(&result, Ok(outcome) if outcome.how == PutHow::Copied) {
            // Never clean up by name on a replacement drive or unlink a
            // replacement staging entry belonging to another operation.
            self.check_namespace()?;
            match Stamp::at(&tmp) {
                Ok(now) if now.identity == staged => {
                    remove_file_force(&tmp).map_err(io_err(&tmp))?
                }
                Ok(_) => return Err(DriveError::mismatch("staging entry replaced").with_path(&tmp)),
                Err(err) if err.code() == DriveErrorCode::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        result
    }

    /// Bring `src` in as an object. `expect` refuses it (`EMISMATCH`, and no
    /// object is left) unless it hashes to that digest.
    pub(crate) fn put_file(
        &self,
        src: &Path,
        mode: PutMode,
        expect: Option<&Blake3>,
    ) -> Result<PutOutcome> {
        let before = Stamp::at(src)?;
        if before.bytes > self.max_object_bytes {
            return Err(too_big(src, before.bytes, self.max_object_bytes));
        }
        match mode {
            PutMode::Copy => self.put_by_copy(src, expect),
            PutMode::Link => match self.put_by_link(src, &before, expect)? {
                LinkAttempt::Done(outcome) => Ok(outcome),
                LinkAttempt::Refused(err) => Err(DriveError::io(err, src)),
            },
            PutMode::LinkOrCopy => match self.put_by_link(src, &before, expect)? {
                LinkAttempt::Done(outcome) => Ok(outcome),
                LinkAttempt::Refused(err) if err.kind() == io::ErrorKind::NotFound => {
                    Err(DriveError::io(err, src))
                }
                // Another volume (EXDEV), the link ceiling (EMLINK), a file
                // system without hard links: copy instead.
                LinkAttempt::Refused(_) => self.put_by_copy(src, expect),
            },
        }
    }

    /// Hash `src` where it is, then link it in. Hashing in place means an
    /// object the drive already holds costs no link at all. The handle stamp
    /// before hashing is compared with the linked file's. Windows also
    /// rehashes because timestamps can lag across directory entries, so
    /// a source swapped for another file in between is refused rather than
    /// published under a stale name. A write into the shared inode itself, in
    /// place and at any time, is what `verify` exists to find.
    fn put_by_link(
        &self,
        src: &Path,
        before: &Stamp,
        expect: Option<&Blake3>,
    ) -> Result<LinkAttempt> {
        let (digest, bytes) = hash_file(src, self.max_object_bytes)?;
        check_expect(expect, &digest, src)?;
        let object = ObjectRef {
            blake3: digest,
            bytes,
        };
        if self.has(&digest) {
            let how = PutHow::Existed;
            return Ok(LinkAttempt::Done(PutOutcome { object, how }));
        }
        let tmp = self.temp_path("put");
        if let Err(err) = fs::hard_link(src, &tmp) {
            return Ok(LinkAttempt::Refused(err));
        }
        let unchanged = Stamp::at(&tmp).is_ok_and(|after| &after == before && after.bytes == bytes);
        let unchanged = unchanged && (cfg!(unix) || self.hashes_to(&tmp, &digest));
        if !unchanged {
            let _ = remove_file_force(&tmp);
            let message = format!("{} changed while it was being put", src.display());
            return Err(DriveError::mismatch(message).with_path(src));
        }
        let how = if self.publish(&tmp, &digest)? {
            PutHow::Linked
        } else {
            PutHow::Existed
        };
        Ok(LinkAttempt::Done(PutOutcome { object, how }))
    }

    /// Whether the file at `path` hashes to `digest`, within the size limit.
    fn hashes_to(&self, path: &Path, digest: &Blake3) -> bool {
        let hashed = hash_file(path, self.max_object_bytes);
        hashed.is_ok_and(|(actual, _)| actual == *digest)
    }

    fn put_by_copy(&self, src: &Path, expect: Option<&Blake3>) -> Result<PutOutcome> {
        let tmp = self.temp_path("put");
        let copied = copy_hashing(src, &tmp, self.max_object_bytes);
        let (digest, bytes) = match copied {
            Ok(done) => done,
            Err(err) => {
                let _ = remove_file_force(&tmp);
                return Err(err);
            }
        };
        if let Err(err) = check_expect(expect, &digest, src) {
            let _ = remove_file_force(&tmp);
            return Err(err);
        }
        let how = if self.publish(&tmp, &digest)? {
            PutHow::Copied
        } else {
            PutHow::Existed
        };
        let object = ObjectRef {
            blake3: digest,
            bytes,
        };
        Ok(PutOutcome { object, how })
    }

    /// Bring `data` in as an object.
    pub(crate) fn put_bytes(&self, data: &[u8]) -> Result<PutOutcome> {
        let bytes = data.len() as u64;
        let max = self.max_object_bytes;
        if bytes > max {
            let message = format!("{bytes} bytes is over the drive's {max}-byte object limit");
            return Err(DriveError::new(DriveErrorCode::TooBig, message));
        }
        let digest = Blake3::of(data);
        let object = ObjectRef {
            blake3: digest,
            bytes,
        };
        if self.has(&digest) {
            let how = PutHow::Existed;
            return Ok(PutOutcome { object, how });
        }
        let tmp = self.temp_path("bytes");
        if let Err(err) = write_new(&tmp, data) {
            let _ = remove_file_force(&tmp);
            return Err(DriveError::io(err, &tmp));
        }
        let how = if self.publish(&tmp, &digest)? {
            PutHow::Copied
        } else {
            PutHow::Existed
        };
        Ok(PutOutcome { object, how })
    }

    /// Admit a file a transport landed at `staged` as the object `expected`.
    /// The file is consumed either way: moved in (or copied, from another
    /// volume) before it is hashed, so no other name can change it after the
    /// check. A digest or size that is not the expected one is `EMISMATCH`,
    /// and nothing is kept.
    pub(crate) fn admit(
        &self,
        expected: &Blake3,
        expected_bytes: Option<u64>,
        staged: &Path,
    ) -> Result<PutOutcome> {
        check_entry(staged, false)?;
        let tmp = self.temp_path("admit");
        if fs::rename(staged, &tmp).is_err() {
            let copied = fs::copy(staged, &tmp);
            let _ = remove_file_force(staged);
            if let Err(err) = copied {
                let _ = remove_file_force(&tmp);
                return Err(DriveError::io(err, staged));
            }
        }
        let (digest, bytes) = match hash_file(&tmp, self.max_object_bytes) {
            Ok(done) => done,
            Err(err) => {
                let _ = remove_file_force(&tmp);
                return Err(err);
            }
        };
        let wrong_size = expected_bytes.is_some_and(|want| want != bytes);
        if digest != *expected || wrong_size {
            let _ = remove_file_force(&tmp);
            let message =
                format!("a pulled copy of {expected} hashed to {digest} ({bytes} bytes), refused");
            return Err(DriveError::mismatch(message).with_path(staged));
        }
        let how = if self.publish(&tmp, &digest)? {
            PutHow::Copied
        } else {
            PutHow::Existed
        };
        let object = ObjectRef {
            blake3: digest,
            bytes,
        };
        Ok(PutOutcome { object, how })
    }

    /// Publish a staged temporary under `digest`. `true` when this call
    /// published it, `false` when the object already existed (the temporary
    /// is removed either way).
    fn publish(&self, tmp: &Path, digest: &Blake3) -> Result<bool> {
        let target = self.object_path(digest);
        let _gate = self.publish_gate.lock();
        if fs::symlink_metadata(&target).is_ok() {
            let _ = remove_file_force(tmp);
            return Ok(false);
        }
        if let Some(parent) = target.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                let _ = remove_file_force(tmp);
                return Err(DriveError::io(err, parent));
            }
        }
        if let Err(err) = fs::rename(tmp, &target) {
            let _ = remove_file_force(tmp);
            return Err(DriveError::io(err, &target));
        }
        // Best effort: an object that cannot be made read-only is still the
        // right bytes, and `verify` is the scrub either way.
        let _ = set_readonly(&target);
        Ok(true)
    }

    /// Re-hash a held object: `false` when its bytes no longer match its name.
    pub(crate) fn verify(&self, digest: &Blake3) -> Result<bool> {
        let path = self.object_path(digest);
        if self.namespace.is_some() {
            self.shard(path.parent().expect("object shard"))?;
            let mut file = checked_file(&path)?;
            let before = Stamp::of(&file, &path)?;
            self.check_volume(before.identity, &path)?;
            if before.bytes > self.max_object_bytes {
                return Err(too_big(&path, before.bytes, self.max_object_bytes));
            }
            let actual = checked_stream(&mut file, &path, before.bytes, io::sink(), &path)?;
            before.confirm(&file, &path)?;
            self.check_namespace()?;
            return Ok(before.readonly && actual == *digest);
        }
        let (actual, _) = Blake3::of_file(&path).map_err(io_err(&path))?;
        Ok(actual == *digest)
    }

    /// Complete the managed inventory before any deletion. Unknown entries
    /// could be a damaged publication, a pending migration or another format.
    /// Legacy drives still leave unrelated names alone.
    fn list(&self) -> Result<Vec<(ObjectRef, PathBuf)>> {
        let mut out = Vec::new();
        let managed = self.namespace.is_some();
        let objects = &self.layout.objects;
        check_entry(objects, true)?;
        for entry in fs::read_dir(objects).map_err(io_err(objects))? {
            let shard = entry.map_err(io_err(objects))?;
            let shard_path = shard.path();
            let shard_name = shard.file_name().to_string_lossy().into_owned();
            if shard_name.len() != 2
                || !shard_name
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                if managed {
                    return Err(DriveError::mismatch("unknown object shard").with_path(shard_path));
                }
                continue;
            }
            let id = self.shard(&shard_path)?;
            for entry in fs::read_dir(&shard_path).map_err(io_err(&shard_path))? {
                let file = entry.map_err(io_err(&shard_path))?;
                let path = file.path();
                let name = file.file_name().to_string_lossy().into_owned();
                let digest = match name.parse::<Blake3>() {
                    Ok(digest) if name.starts_with(&shard_name) => digest,
                    _ if !managed => continue,
                    _ => {
                        return Err(
                            DriveError::mismatch("unknown or misplaced object").with_path(path)
                        )
                    }
                };
                let meta = check_entry(&path, false)?;
                out.push((
                    ObjectRef {
                        blake3: digest,
                        bytes: meta.len(),
                    },
                    path,
                ));
            }
            if id != self.shard(&shard_path)? {
                return Err(
                    DriveError::mismatch("object shard replaced during scan").with_path(shard_path)
                );
            }
        }
        out.sort_by_key(|a| a.0.blake3);
        Ok(out)
    }

    /// Hold the namespace and object publication barrier while proving
    /// every retained and unretained payload. A broken retained object
    /// invalidates the entire plan, even if another entry has a single link.
    pub(crate) fn gc_managed(
        &self,
        retain: &BTreeMap<Blake3, u64>,
        dry_run: bool,
        check_owner: impl Fn() -> Result<()>,
    ) -> Result<GcReport> {
        let _gate = self.publish_gate.lock();
        self.check_namespace()?;
        check_owner()?;
        let inventory = self.list()?;
        let mut report = GcReport {
            dry_run,
            ..GcReport::default()
        };
        let mut candidates = Vec::new();
        let mut verified = 0;
        for (object, path) in &inventory {
            let parent = path.parent().expect("object shard");
            let shard = self.shard(parent)?;
            let mut file = checked_file(path)?;
            let stamp = self.verify_handle(&mut file, path, &object.blake3, object.bytes)?;
            if let Some(expected) = retain.get(&object.blake3) {
                if object.bytes != *expected {
                    return Err(
                        DriveError::mismatch("retained object size changed").with_path(path)
                    );
                }
                verified += 1;
                report.retained += 1;
            } else if !single_link(&file).map_err(io_err(path))? {
                report.retained += 1;
            } else {
                candidates.push((*object, path, shard, stamp));
            }
        }
        if verified != retain.len() {
            return Err(DriveError::mismatch("missing retained object"));
        }
        self.check_namespace()?;
        if inventory != self.list()? {
            return Err(DriveError::mismatch("inventory changed during collection"));
        }
        check_owner()?;
        let mut changed = BTreeSet::new();
        for (object, path, shard, stamp) in candidates {
            self.check_namespace()?;
            let parent = path.parent().expect("object shard");
            if self.shard(parent)? != shard {
                return Err(
                    DriveError::mismatch("object shard replaced before collection")
                        .with_path(parent),
                );
            }
            let file = collection_handle(path, dry_run)?;
            stamp.confirm(&file, path)?;
            if !single_link(&file).map_err(io_err(path))? {
                report.retained += 1;
                continue;
            }
            if !dry_run {
                remove_single(&file, path, shard)?;
                changed.insert(parent.to_owned());
            }
            report.bytes_freed = report
                .bytes_freed
                .checked_add(object.bytes)
                .ok_or_else(|| DriveError::invalid("object byte count overflow"))?;
            report.removed.push(object);
        }
        for shard in changed {
            sync_directory(&shard)?;
        }
        Ok(report)
    }

    /// Remove every object `retained` does not name. A dry run removes
    /// nothing and reports what it would. Kept objects are made read-only
    /// again, which repairs an attribute a Windows unlink of a sibling link
    /// cleared.
    pub(crate) fn gc(&self, retained: &BTreeSet<Blake3>, dry_run: bool) -> Result<GcReport> {
        let _gate = self.publish_gate.lock();
        let mut report = GcReport {
            dry_run,
            ..GcReport::default()
        };
        for (object, path) in self.list()? {
            if retained.contains(&object.blake3) {
                report.retained += 1;
                if !dry_run {
                    let _ = set_readonly(&path);
                }
                continue;
            }
            if !dry_run {
                remove_file_force(&path).map_err(io_err(&path))?;
            }
            report.bytes_freed += object.bytes;
            report.removed.push(object);
        }
        Ok(report)
    }
}

/// Write `data` to a new file and flush it to disk.
fn write_new(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use super::*;

    fn store(max: u64) -> (tempfile::TempDir, ObjectStore) {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(&dir.path().join("drive"), None);
        fs::create_dir_all(&layout.objects).unwrap();
        fs::create_dir_all(&layout.staging).unwrap();
        (dir, ObjectStore::new(layout, max))
    }

    fn source(dir: &tempfile::TempDir, name: &str, data: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, data).unwrap();
        path
    }

    fn staging_is_empty(store: &ObjectStore) -> bool {
        let mut entries = fs::read_dir(&store.layout.staging).unwrap();
        entries.next().is_none()
    }

    #[test]
    fn a_copy_is_held_read_only_under_its_digest() {
        let (dir, store) = store(1 << 20);
        let src = source(&dir, "a.txt", b"alpha");
        let outcome = store.put_file(&src, PutMode::Copy, None).unwrap();
        assert_eq!(outcome.how, PutHow::Copied);
        assert_eq!(outcome.object.blake3, Blake3::of(b"alpha"));
        assert_eq!(outcome.object.bytes, 5);
        let held = store.object_path(&outcome.object.blake3);
        assert_eq!(fs::read(&held).unwrap(), b"alpha");
        assert!(fs::metadata(&held).unwrap().permissions().readonly());
        assert!(store.has(&outcome.object.blake3));
        assert!(staging_is_empty(&store));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_shares_the_source_inode() {
        use std::os::unix::fs::MetadataExt;

        let (dir, store) = store(1 << 20);
        let src = source(&dir, "b.txt", b"bravo");
        let outcome = store.put_file(&src, PutMode::Link, None).unwrap();
        assert_eq!(outcome.how, PutHow::Linked);
        let held_path = store.object_path(&outcome.object.blake3);
        let held = fs::metadata(held_path).unwrap();
        let original = fs::metadata(&src).unwrap();
        assert_eq!(held.ino(), original.ino());
        assert_eq!(held.nlink(), 2);
        assert!(staging_is_empty(&store));
    }

    #[test]
    fn a_second_put_of_the_same_bytes_existed() {
        let (dir, store) = store(1 << 20);
        let one = source(&dir, "one", b"same");
        let two = source(&dir, "two", b"same");
        store.put_file(&one, PutMode::LinkOrCopy, None).unwrap();
        let again = store.put_file(&two, PutMode::Copy, None).unwrap();
        assert_eq!(again.how, PutHow::Existed);
        let linked = store.put_file(&two, PutMode::Link, None).unwrap();
        assert_eq!(linked.how, PutHow::Existed);
        let bytes = store.put_bytes(b"same").unwrap();
        assert_eq!(bytes.how, PutHow::Existed);
        assert!(staging_is_empty(&store));
    }

    #[test]
    fn a_put_that_misses_its_expected_digest_leaves_nothing() {
        let (dir, store) = store(1 << 20);
        let src = source(&dir, "c", b"charlie");
        let wrong = Blake3::of(b"not charlie");
        for mode in [PutMode::Copy, PutMode::Link, PutMode::LinkOrCopy] {
            let err = store.put_file(&src, mode, Some(&wrong)).unwrap_err();
            assert_eq!(err.code(), DriveErrorCode::Mismatch, "{mode:?}");
        }
        assert!(!store.has(&Blake3::of(b"charlie")));
        assert!(staging_is_empty(&store));
    }

    #[test]
    fn an_object_over_the_limit_is_etoobig() {
        let (dir, store) = store(4);
        let src = source(&dir, "big", b"too big");
        let err = store.put_file(&src, PutMode::Copy, None).unwrap_err();
        assert_eq!(err.code(), DriveErrorCode::TooBig);
        let err = store.put_bytes(b"12345").unwrap_err();
        assert_eq!(err.code(), DriveErrorCode::TooBig);
        assert!(staging_is_empty(&store));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_not_put() {
        let (dir, store) = store(1 << 20);
        let target = source(&dir, "real", b"r");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(target, &link).unwrap();
        let mode = PutMode::LinkOrCopy;
        let err = store.put_file(&link, mode, None).unwrap_err();
        assert_eq!(err.code(), DriveErrorCode::Invalid);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn another_file_of_the_same_length_and_time_is_not_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let one = source(&dir, "one", b"same size");
        let two = source(&dir, "two", b"SAME SIZE");
        let time = fs::metadata(&one).unwrap().modified().unwrap();
        let file = OpenOptions::new().write(true).open(&two).unwrap();
        file.set_modified(time).unwrap();
        drop(file);

        let a = Stamp::at(&one).unwrap();
        let b = Stamp::at(&two).unwrap();
        assert_eq!(a.bytes, b.bytes);
        assert_eq!(
            fs::metadata(&one).unwrap().modified().unwrap(),
            fs::metadata(&two).unwrap().modified().unwrap()
        );
        assert_ne!(a.identity, b.identity);
        assert_eq!(a, Stamp::at(&one).unwrap());
        assert!(a.confirm(&File::open(&one).unwrap(), &two).is_err());
    }

    #[test]
    fn admit_refuses_a_corrupted_copy_and_consumes_it() {
        let (dir, store) = store(1 << 20);
        let expected = Blake3::of(b"delta");
        let staged = source(&dir, "landed", b"delta, but damaged");
        let err = store.admit(&expected, None, &staged).unwrap_err();
        assert_eq!(err.code(), DriveErrorCode::Mismatch);
        assert!(!staged.exists());
        assert!(!store.has(&expected));
        assert!(staging_is_empty(&store));

        let staged = source(&dir, "landed", b"delta");
        let wrong_size = store.admit(&expected, Some(99), &staged).unwrap_err();
        assert_eq!(wrong_size.code(), DriveErrorCode::Mismatch);

        let staged = source(&dir, "landed", b"delta");
        let admitted = store.admit(&expected, Some(5), &staged).unwrap();
        assert_eq!(admitted.object.blake3, expected);
        assert!(store.has(&expected));
        assert!(!staged.exists());
    }

    #[test]
    #[allow(clippy::permissions_set_readonly_false)]
    fn verify_detects_a_tampered_object() {
        let (dir, store) = store(1 << 20);
        let src = source(&dir, "e", b"echo");
        let put = store.put_file(&src, PutMode::Copy, None).unwrap();
        let digest = put.object.blake3;
        assert!(store.verify(&digest).unwrap());
        let held = store.object_path(&digest);
        let mut perms = fs::metadata(&held).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&held, perms).unwrap();
        fs::write(&held, b"tampered").unwrap();
        assert!(!store.verify(&digest).unwrap());
        let missing = store.verify(&Blake3::of(b"never")).unwrap_err();
        assert_eq!(missing.code(), DriveErrorCode::NotFound);
    }

    #[test]
    fn gc_keeps_what_is_retained_and_a_dry_run_removes_nothing() {
        let (_dir, store) = store(1 << 20);
        let keep = store.put_bytes(b"keep").unwrap().object;
        let gone = store.put_bytes(b"gone").unwrap().object;
        let retained: BTreeSet<Blake3> = [keep.blake3].into_iter().collect();

        let dry = store.gc(&retained, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.removed, vec![gone]);
        assert_eq!(dry.retained, 1);
        assert!(store.has(&gone.blake3));

        let real = store.gc(&retained, false).unwrap();
        assert_eq!(real.removed, vec![gone]);
        assert_eq!(real.bytes_freed, 4);
        assert!(!store.has(&gone.blake3));
        assert!(store.has(&keep.blake3));
    }

    #[test]
    fn two_writers_of_one_object_publish_it_once() {
        let (dir, store) = store(1 << 20);
        let store = Arc::new(store);
        let data = vec![7u8; 256 * 1024];
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for i in 0..8 {
            let src = source(&dir, &format!("w{i}"), &data);
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                store.put_file(&src, PutMode::Copy, None).unwrap().how
            }));
        }
        let hows: Vec<PutHow> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let copied = hows.iter().filter(|how| **how == PutHow::Copied).count();
        let existed = hows.iter().filter(|how| **how == PutHow::Existed).count();
        assert_eq!((copied, existed), (1, 7), "{hows:?}");
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(staging_is_empty(&store));
    }

    #[test]
    fn a_replacement_between_inventory_and_unlink_is_not_the_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let drive = crate::Drive::create(&root, crate::DriveOptions::new("gc-race")).unwrap();
        let object = drive.put_bytes(b"original").unwrap().object;
        let path = drive.object_path(&object.blake3).unwrap();
        let moved = dir.path().join("old");
        let checks = std::cell::Cell::new(0);
        let collected = drive.store.gc_managed(&BTreeMap::new(), false, || {
            checks.set(checks.get() + 1);
            if checks.get() == 2 {
                fs::rename(&path, &moved).unwrap();
                fs::write(&path, b"original").unwrap();
                set_readonly(&path).unwrap();
            }
            Ok(())
        });
        assert_eq!(collected.unwrap_err().code(), DriveErrorCode::Mismatch);
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read(moved).unwrap(), b"original");
    }
}
