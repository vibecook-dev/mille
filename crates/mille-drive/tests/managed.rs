//! Managed mode keeps VibeField's repository lifecycle separate from the
//! legacy drive's open-or-create and peer catalog.
use std::fs;
use std::sync::{Arc, Barrier};

use mille_drive::{
    Blake3, Drive, DriveErrorCode, DriveOptions, FileEntry, GcOptions, PutHow, PutMode, VersionKey,
};

fn options() -> DriveOptions {
    DriveOptions::new("repository-01")
}

#[test]
fn attach_is_non_creating_and_never_sweeps_or_changes_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    assert!(Drive::open_existing(&root, options()).is_err());
    assert!(!root.exists());
    let drive = Drive::create(&root, options()).unwrap();
    assert!(Drive::create(&root, options()).is_err());
    assert_eq!(
        Drive::open_existing(&root, options()).err().unwrap().code(),
        DriveErrorCode::Busy
    );
    drop(drive);
    let meta = fs::read(root.join("drive.json")).unwrap();
    let snapshot = fs::read(root.join("drive.loro")).unwrap();
    let pending = root.join("staging/mdrive-pending");
    fs::write(&pending, b"pending").unwrap();
    assert!(Drive::open_existing(&root, DriveOptions::new("other")).is_err());
    drop(Drive::open_existing(&root, options()).unwrap());
    assert_eq!(fs::read(root.join("drive.json")).unwrap(), meta);
    assert_eq!(fs::read(root.join("drive.loro")).unwrap(), snapshot);
    assert_eq!(fs::read(pending).unwrap(), b"pending");
    for child in [
        "LOCK",
        "staging",
        "objects",
        "built",
        "drive.json",
        "drive.loro",
    ] {
        let path = root.join(child);
        let moved = dir.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        assert!(Drive::open_existing(&root, options()).is_err(), "{child}");
        assert!(!path.exists(), "{child}");
        fs::rename(moved, path).unwrap();
    }
    fs::write(root.join("drive.loro"), b"invalid").unwrap();
    assert!(Drive::open_existing(&root, options()).is_err());
    assert_eq!(fs::read(root.join("drive.loro")).unwrap(), b"invalid");
}

#[cfg(any(unix, windows))]
#[test]
fn a_managed_lock_cannot_have_another_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("drive");
    drop(Drive::create(&root, options()).unwrap());
    let alias = dir.path().join("alias");
    fs::hard_link(root.join("LOCK"), &alias).unwrap();
    assert_eq!(
        Drive::open_existing(&root, options()).err().unwrap().code(),
        DriveErrorCode::Mismatch
    );
    fs::remove_file(alias).unwrap();
    drop(Drive::open_existing(&root, options()).unwrap());
}

#[test]
fn strict_copy_checks_limits_lengths_hashes_and_detaches() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("asset");
    let root = dir.path().join("store");
    let mut opts = options();
    opts.max_object_bytes = 4;
    let drive = Drive::create(&root, opts).unwrap();
    let digest = Blake3::of(b"data");
    assert_eq!(drive.verified_object_path(&digest, 4).unwrap(), None);
    fs::write(&src, b"large").unwrap();
    assert_eq!(
        drive
            .put_verified_file(&src, None, None)
            .unwrap_err()
            .code(),
        DriveErrorCode::TooBig
    );
    fs::write(&src, b"data").unwrap();
    assert!(drive
        .put_verified_file(&src, Some(&Blake3::of(b"bad")), None)
        .is_err());
    assert!(drive.put_verified_file(&src, None, Some(3)).is_err());
    assert!(!drive.has(&digest));
    assert!(drive.put_file(&src, PutMode::Link, None).is_err());
    let put = drive
        .put_verified_file(&src, Some(&digest), Some(4))
        .unwrap();
    assert_eq!(put.how, PutHow::Copied);
    assert_eq!(put.object.blake3, digest);
    assert_eq!(
        drive.put_verified_file(&src, None, None).unwrap().how,
        PutHow::Existed
    );
    fs::write(&src, b"edit").unwrap();
    let path = drive.verified_object_path(&digest, 4).unwrap().unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"data");
    assert!(fs::metadata(&path).unwrap().permissions().readonly());
    assert!(drive.verified_object_path(&digest, 3).is_err());
    assert_eq!(fs::read_dir(root.join("staging")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(root.join("built")).unwrap().count(), 0);
}

#[test]
#[allow(clippy::permissions_set_readonly_false)]
fn damaged_hits_are_refused_without_overwriting_or_collecting_them() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::write(&src, b"data").unwrap();
    let drive = Drive::create(&dir.path().join("store"), options()).unwrap();
    let digest = drive.put_bytes(b"data").unwrap().object.blake3;
    let path = drive.object_path(&digest).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(false);
    fs::set_permissions(&path, perms.clone()).unwrap();
    assert!(drive.verified_object_path(&digest, 4).is_err());
    fs::write(&path, b"oops").unwrap();
    perms.set_readonly(true);
    fs::set_permissions(&path, perms).unwrap();
    assert_eq!(
        drive.verified_object_path(&digest, 4).unwrap_err().code(),
        DriveErrorCode::Mismatch
    );
    assert!(drive
        .put_verified_file(&src, Some(&digest), Some(4))
        .is_err());
    assert!(drive.put_bytes(b"data").is_err());
    assert!(drive.gc_unlinked(false).is_err());
    assert_eq!(fs::read(path).unwrap(), b"oops");
}

#[test]
fn concurrent_same_payload_has_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("input");
    fs::write(&src, b"abc").unwrap();
    let drive = Arc::new(Drive::create(&dir.path().join("store"), options()).unwrap());
    let barrier = Arc::new(Barrier::new(6));
    let jobs: Vec<_> = (0..6)
        .map(|_| {
            let (drive, src, barrier) = (drive.clone(), src.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                drive.put_verified_file(&src, None, Some(3)).unwrap().how
            })
        })
        .collect();
    let winners = jobs
        .into_iter()
        .map(|job| job.join().unwrap())
        .filter(|how| *how == PutHow::Copied)
        .count();
    assert_eq!(winners, 1);
    assert_eq!(
        fs::read_dir(drive.root().join("staging")).unwrap().count(),
        0
    );
}

#[test]
fn link_gc_requires_managed_empty_document_and_preserves_active_views() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let legacy = Drive::open(&dir.path().join("old"), options()).unwrap();
    assert!(legacy.gc_unlinked(false).is_err());
    let drive = Drive::create(&root, options()).unwrap();
    let live = drive.put_bytes(b"live").unwrap().object;
    let dead = drive.put_bytes(b"dead").unwrap().object;
    let view = dir.path().join("view");
    fs::hard_link(drive.object_path(&live.blake3).unwrap(), &view).unwrap();
    let plan = drive.gc_unlinked(true).unwrap();
    assert!(plan.dry_run);
    assert_eq!(plan.removed, vec![dead]);
    assert_eq!(plan.retained, 1);
    assert!(drive.has(&dead.blake3));
    let done = drive.gc_unlinked(false).unwrap();
    assert_eq!(done.removed, vec![dead]);
    assert_eq!(done.bytes_freed, 4);
    assert!(!drive.has(&dead.blake3));
    assert!(drive.has(&live.blake3));
    assert_eq!(fs::read(&view).unwrap(), b"live");
    drive
        .add_version(
            "demo",
            vec![FileEntry {
                path: "a".into(),
                blake3: live.blake3,
                bytes: live.bytes,
            }],
            false,
        )
        .unwrap();
    drop(drive);
    let drive = Drive::open_existing(&root, options()).unwrap();
    assert!(drive.gc_unlinked(true).is_err());
    assert!(drive.gc_unlinked(false).is_err());
    let keep = vec![VersionKey {
        item: "demo".into(),
        version: "0".repeat(64),
    }];
    assert!(drive
        .gc(&GcOptions {
            dry_run: false,
            keep
        })
        .is_err());
    assert!(drive.has(&live.blake3));
}

#[cfg(windows)]
#[test]
fn a_junction_cannot_redirect_a_put_lookup_or_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let drive = Drive::create(&root, options()).unwrap();
    let source = dir.path().join("source");
    fs::write(&source, b"abc").unwrap();
    let digest = Blake3::of(b"abc");
    let shard = format!(r"store\objects\{}", &digest.to_hex()[..2]);
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    // mklink /J needs neither Administrator rights nor Developer Mode.
    let junction = std::process::Command::new("cmd.exe")
        .current_dir(dir.path())
        .args(["/D", "/C", "mklink", "/J", &shard, "outside"])
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");
    assert_eq!(
        fs::canonicalize(dir.path().join(&shard)).unwrap(),
        fs::canonicalize(&outside).unwrap()
    );
    assert!(drive.verified_object_path(&digest, 3).is_err());
    assert!(drive.put_verified_file(&source, None, None).is_err());
    assert!(drive.gc_unlinked(false).is_err());
    assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn symbolic_links_never_redirect_a_put_lookup_or_sweep() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let drive = Drive::create(&root, options()).unwrap();
    let source = dir.path().join("source");
    let alias = dir.path().join("alias");
    fs::write(&source, b"abc").unwrap();
    symlink(&source, &alias).unwrap();
    assert!(drive.put_verified_file(&alias, None, None).is_err());
    let digest = Blake3::of(b"abc");
    let shard = root.join("objects").join(&digest.to_hex()[..2]);
    symlink(dir.path(), &shard).unwrap();
    assert!(drive.verified_object_path(&digest, 3).is_err());
    assert!(drive.put_verified_file(&source, None, None).is_err());
    assert!(drive.gc_unlinked(false).is_err());
    assert!(!dir.path().join(digest.to_hex()).exists());
    fs::remove_file(shard).unwrap();
    fs::remove_dir(root.join("objects")).unwrap();
    assert!(drive.verified_object_path(&digest, 3).is_err());
    assert!(drive.put_verified_file(&source, None, None).is_err());
    assert!(!root.join("objects").exists());
}

#[cfg(unix)]
#[test]
fn a_lock_on_a_disconnected_root_cannot_collect_a_new_drive_at_the_same_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("drive");
    let old = Drive::create(&root, options()).unwrap();
    fs::rename(&root, temp.path().join("gone")).unwrap();
    let new = Drive::create(&root, options()).unwrap();
    let object = new.put_bytes(b"new").unwrap().object;
    assert!(old.gc_unlinked(false).is_err());
    assert!(old
        .verified_object_path(&object.blake3, object.bytes)
        .is_err());
    assert!(old.put_bytes(b"other").is_err());
    assert!(new.has(&object.blake3));
}
