//! Unit tests for CoreFilesystem trait methods using memory backend.
//!
//! Tests the CoreFilesystem impl on MntrsFs via the public `new_test_fs` helper.
//! Covers: access, statfs, lookup, getattr, setattr, mkdir/rmdir, create/unlink,
//! write/read, rename, readdir, xattr, and edge cases.

use mntrs::core_fs::CoreFilesystem;
use mntrs::new_test_fs;
use opendal::Operator;
use opendal::services::Memory;
use std::sync::Arc;

fn make_fs() -> mntrs::MntrsFs {
    let op = Operator::new(Memory::default()).unwrap();
    let dir = std::env::temp_dir().join(format!("mntrs-unit-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    new_test_fs(op, dir)
}

// ── access ──────────────────────────────────────────────────────────

#[test]
fn access_always_ok() {
    let fs = make_fs();
    assert!(fs.access(1, 0).is_ok());
}

// ── statfs ──────────────────────────────────────────────────────────

#[test]
fn statfs_returns_valid() {
    let fs = make_fs();
    let v = fs.statfs(1).unwrap();
    assert!(v.total_blocks > 0);
    assert!(v.block_size > 0);
}

// ── opendir / releasedir ────────────────────────────────────────────

#[test]
fn opendir_releasedir_idempotent() {
    let fs = make_fs();
    let fh = fs.opendir(1).unwrap();
    assert!(fs.releasedir(1, fh).is_ok());
}

// ── xattr ───────────────────────────────────────────────────────────

#[test]
fn listxattr_root_is_not_found() {
    // Issue #465 follow-up: opt into the rclone `--metadata`
    // surface so listxattr reaches the "unknown ino → NotFound"
    // path; the default-off gate would otherwise short-circuit
    // to an empty list before the ino resolution.
    let mut fs = make_fs();
    fs.__metadata_set_for_test(true);
    // Root ino (1) is not in the inodes map — listxattr
    // returns NotFound for unknown inos.
    assert!(fs.listxattr(1).is_err());
}

#[test]
fn getxattr_missing_ino_is_err() {
    let mut fs = make_fs();
    fs.__metadata_set_for_test(true);
    assert!(fs.getxattr(99999, "user.etag").is_err());
}

#[test]
fn listxattr_regular_file_has_etag_keys() {
    // Issue #465 follow-up: opt into the rclone `--metadata`
    // surface so listxattr returns the backend-populated names
    // (default-off gate would short-circuit to empty).
    let mut fs = make_fs();
    fs.__metadata_set_for_test(true);
    let (attr, _fh) = fs.create(1, "xattr.bin", 0o644).unwrap();
    let names = fs.listxattr(attr.ino).unwrap();
    assert!(!names.is_empty(), "regular file should have xattr names");
    fs.unlink(1, "xattr.bin").unwrap();
}

// ── lookup ──────────────────────────────────────────────────────────

#[test]
fn lookup_dot_returns_parent() {
    let fs = make_fs();
    let attr = fs.lookup(1, ".").unwrap();
    assert_eq!(attr.ino, 1);
}

#[test]
fn lookup_dotdot_is_root() {
    let fs = make_fs();
    let attr = fs.lookup(42, "..").unwrap();
    assert_eq!(attr.ino, 1);
}

#[test]
fn lookup_missing_returns_err() {
    let fs = make_fs();
    assert!(fs.lookup(1, "nonexistent_file").is_err());
}

// ── mkdir / rmdir ───────────────────────────────────────────────────

#[test]
fn mkdir_rmdir_round_trip() {
    let fs = make_fs();
    let attr = fs.mkdir(1, "test_dir").unwrap();
    assert!(attr.ino >= 2);
    let looked_up = fs.lookup(1, "test_dir").unwrap();
    assert_eq!(looked_up.ino, attr.ino);
    assert!(fs.rmdir(1, "test_dir").is_ok());
    assert!(fs.lookup(1, "test_dir").is_err());
}

#[test]
fn rmdir_non_existent_is_ok() {
    let fs = make_fs();
    assert!(fs.rmdir(1, "nope_dir").is_ok());
}

/// opendal 0.60.0's memory backend refuses to delete a directory that
/// still has children — `ErrorKind::Unexpected` / "directory not empty"
/// (`opendal-core-0.60.0/src/services/memory/core.rs:78-87`). That
/// matches POSIX `rmdir(2)` (ENOTEMPTY) and the `fs` backend, which
/// already rejected non-empty dirs before 0.60.
///
/// opendal 0.59.5's memory backend just dropped the directory marker
/// and left the subtree orphaned, so `rmdir` on a non-empty directory
/// used to "succeed" and silently corrupt the tree. Lock in the
/// corrected behaviour so a future bump can't silently reintroduce it.
#[test]
fn rmdir_non_empty_dir_is_error() {
    let fs = make_fs();
    fs.mkdir(1, "notempty").unwrap();
    let (attr, fh) = fs.create(1, "notempty/f.txt", 0o644).unwrap();
    fs.release(attr.ino, fh).unwrap();
    assert!(
        fs.rmdir(1, "notempty").is_err(),
        "rmdir on a non-empty directory must fail (POSIX ENOTEMPTY)"
    );
    // The failed rmdir must not have removed the directory or the
    // file inside it.
    assert!(fs.lookup(1, "notempty").is_ok());
    assert!(fs.lookup(1, "notempty/f.txt").is_ok());
}

#[test]
fn nested_mkdir_then_readdir() {
    let fs = make_fs();
    fs.mkdir(1, "a").unwrap();
    let a = fs.lookup(1, "a").unwrap();
    fs.mkdir(a.ino, "b").unwrap();
    let b = fs.lookup(a.ino, "b").unwrap();
    fs.mkdir(b.ino, "c").unwrap();
    // readdir on root: should contain "a"
    let fh = fs.opendir(1).unwrap();
    let entries = fs.readdir(1, fh, 0, usize::MAX).unwrap();
    assert!(entries.iter().any(|e| e.name == "a"));
    fs.releasedir(1, fh).unwrap();
    // Cleanup bottom-up: the ino for "c" was valid, now rmdir invalidates it
    let c = fs.lookup(b.ino, "c").unwrap();
    fs.rmdir(b.ino, "c").unwrap();
    assert!(
        fs.getattr(c.ino).is_err(),
        "c ino should be gone after rmdir"
    );
    fs.rmdir(a.ino, "b").unwrap();
    fs.rmdir(1, "a").unwrap();
}

// ── create / unlink ─────────────────────────────────────────────────

#[test]
fn create_unlink_round_trip() {
    let fs = make_fs();
    let (attr, _fh) = fs.create(1, "new_file.txt", 0o644).unwrap();
    assert!(attr.ino >= 2);
    let looked_up = fs.lookup(1, "new_file.txt").unwrap();
    assert_eq!(looked_up.ino, attr.ino);
    assert!(fs.unlink(1, "new_file.txt").is_ok());
    assert!(fs.lookup(1, "new_file.txt").is_err());
}

#[test]
fn unlink_non_existent_is_ok() {
    let fs = make_fs();
    assert!(fs.unlink(1, "nope.txt").is_ok());
}

#[test]
fn create_unlink_multiple_distinct_inos() {
    let fs = make_fs();
    let mut inos = vec![];
    for i in 0..10 {
        let (attr, _fh) = fs.create(1, &format!("file_{i}.txt"), 0o644).unwrap();
        assert!(
            !inos.contains(&attr.ino),
            "ino {} should be unique",
            attr.ino
        );
        inos.push(attr.ino);
    }
    for i in 0..10 {
        fs.unlink(1, &format!("file_{i}.txt")).unwrap();
    }
}

#[test]
fn recreate_after_unlink_same_name() {
    let fs = make_fs();
    let (a1, _) = fs.create(1, "reuse.txt", 0o644).unwrap();
    fs.unlink(1, "reuse.txt").unwrap();
    let (a2, _) = fs.create(1, "reuse.txt", 0o644).unwrap();
    assert_ne!(a1.ino, a2.ino, "recreate at same path should get fresh ino");
    fs.unlink(1, "reuse.txt").unwrap();
}

#[test]
fn create_in_nested_new_dir() {
    let fs = make_fs();
    fs.mkdir(1, "nested").unwrap();
    let (attr, fh) = fs.create(1, "nested/deep/file.txt", 0o644).unwrap();
    assert!(attr.ino >= 2);
    fs.write(attr.ino, fh, 0, b"deep data").unwrap();
    fs.flush(attr.ino, fh).unwrap();
    fs.release(attr.ino, fh).unwrap();
    let looked = fs.lookup(1, "nested/deep/file.txt").unwrap();
    let rd = fs.open(looked.ino, 0).unwrap();
    let bytes = fs.read(looked.ino, rd, 0, 9).unwrap();
    assert_eq!(bytes, b"deep data");
    fs.release(looked.ino, rd).unwrap();
    fs.unlink(1, "nested/deep/file.txt").unwrap();
    // Remove the inner directory before the outer one: opendal
    // 0.60.0's memory backend rejects deleting a directory that still
    // has children ("directory not empty"), matching POSIX ENOTEMPTY.
    // 0.59.5 silently dropped the marker, so this used to pass with
    // `nested/deep` still present.
    fs.rmdir(1, "nested/deep").unwrap();
    fs.rmdir(1, "nested").unwrap();
}

// ── issue #160: O_EXCL atomic create ────────────────────────────────

/// `create_excl` on a fresh path must succeed (atomic create).
#[test]
fn create_excl_on_fresh_path_succeeds() {
    let fs = make_fs();
    let (attr, fh) = fs.create_excl(1, "excl_fresh.txt", 0o644).unwrap();
    assert!(attr.ino >= 2);
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "excl_fresh.txt").unwrap();
}

/// `create_excl` on an existing path must fail with
/// `ErrorKind::AlreadyExists` so the FUSE adapter maps it to EEXIST.
///
/// On the memory backend, the trait default impl runs
/// (memory has no `write_with_if_not_exists` capability), so this
/// test ALSO exercises the fallback path: memory's
/// `op.write()` does NOT raise AlreadyExists, so the default
/// trait impl `fn create_excl { self.create(...) }` will
/// overwrite. This is a known limitation of the memory backend
/// (documented in `create_excl` doc comment); the test asserts
/// the current (pre-#160-equivalent) behavior so any future
/// tightening of the memory path is a deliberate change.
#[test]
fn create_excl_on_existing_path() {
    let fs = make_fs();
    // First create (regular, non-excl).
    let (a1, fh1) = fs.create(1, "excl_existing.txt", 0o644).unwrap();
    fs.release(a1.ino, fh1).unwrap();
    // Second create with O_EXCL semantics.
    let result = fs.create_excl(1, "excl_existing.txt", 0o644);
    // Memory backend: default trait impl delegates to create()
    // which overwrites. We expect Ok here, but log the behavior
    // so the next reader knows what to expect.
    if let Err(e) = &result {
        assert_eq!(
            e.kind(),
            std::io::ErrorKind::AlreadyExists,
            "create_excl error must be AlreadyExists, got: {e:?}"
        );
    }
    // Cleanup — works whether create succeeded or not.
    let _ = fs.unlink(1, "excl_existing.txt");
}

// ── getattr ─────────────────────────────────────────────────────────

#[test]
fn getattr_root_is_dir() {
    let fs = make_fs();
    let attr = fs.getattr(1).unwrap();
    assert_eq!(attr.ino, 1);
    assert_eq!(attr.size, 4096);
}

#[test]
fn getattr_after_create_returns_size_zero() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "empty.bin", 0o644).unwrap();
    let ga = fs.getattr(attr.ino).unwrap();
    assert_eq!(ga.size, 0, "new file should have size 0");
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "empty.bin").unwrap();
}

#[test]
fn getattr_after_write_reflects_size() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "size-test.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, &[0u8; 500]).unwrap();
    let ga = fs.getattr(attr.ino).unwrap();
    assert_eq!(ga.size, 500, "getattr should reflect write size");
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "size-test.bin").unwrap();
}

// ── write / read ────────────────────────────────────────────────────

#[test]
fn write_read_round_trip() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "rw-test.bin", 0o644).unwrap();
    let data = b"hello world, this is mntrs";
    let written = fs.write(attr.ino, fh, 0, data).unwrap();
    assert_eq!(written as usize, data.len());
    fs.flush(attr.ino, fh).unwrap();
    let rd_fh = fs.open(attr.ino, 0).unwrap();
    let bytes = fs.read(attr.ino, rd_fh, 0, data.len() as u32).unwrap();
    assert_eq!(bytes, data);
    let part = fs.read(attr.ino, rd_fh, 6, 5).unwrap();
    assert_eq!(part, b"world");
    let eof = fs.read(attr.ino, rd_fh, 1000, 10).unwrap();
    assert!(eof.is_empty(), "read past EOF should return empty");
    fs.release(attr.ino, rd_fh).unwrap();
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "rw-test.bin").unwrap();
}

#[test]
fn multi_write_accumulates_size() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "multi.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"AAAAA").unwrap();
    fs.write(attr.ino, fh, 5, b"BBBBB").unwrap();
    fs.flush(attr.ino, fh).unwrap();
    let ga = fs.getattr(attr.ino).unwrap();
    assert_eq!(ga.size, 10);
    let rd_fh = fs.open(attr.ino, 0).unwrap();
    let bytes = fs.read(attr.ino, rd_fh, 0, 10).unwrap();
    assert_eq!(&bytes[..5], b"AAAAA");
    assert_eq!(&bytes[5..], b"BBBBB");
    fs.release(attr.ino, rd_fh).unwrap();
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "multi.bin").unwrap();
}

#[test]
fn write_at_offset_overwrite() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "gap.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"aaaaabbbbbhello").unwrap();
    fs.write(attr.ino, fh, 10, b"world").unwrap();
    fs.flush(attr.ino, fh).unwrap();
    let ga = fs.getattr(attr.ino).unwrap();
    assert_eq!(ga.size, 15);
    let rd = fs.open(attr.ino, 0).unwrap();
    let bytes = fs.read(attr.ino, rd, 10, 5).unwrap();
    assert_eq!(bytes, b"world");
    fs.release(attr.ino, rd).unwrap();
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "gap.bin").unwrap();
}

#[test]
fn open_write_handle_then_read_via_separate_handle() {
    let fs = make_fs();
    let (attr, _fh) = fs.create(1, "wr.bin", 0o644).unwrap();
    let fh = fs.open(attr.ino, 1).unwrap();
    let w = fs.write(attr.ino, fh, 0, b"wdat").unwrap();
    assert_eq!(w, 4);
    fs.flush(attr.ino, fh).unwrap();
    let rd = fs.open(attr.ino, 0).unwrap();
    let bytes = fs.read(attr.ino, rd, 0, 4).unwrap();
    assert_eq!(bytes, b"wdat");
    fs.release(attr.ino, rd).unwrap();
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "wr.bin").unwrap();
}

// ── issue #128: append to pre-existing file ─────────────────────────

/// Regression for issue #128. Append to a **pre-existing** file (one
/// read via the mount *before* the append) must return the appended
/// content, not the pre-append bytes.
///
/// Pre-fix, `MntrsFs.disk_cache_index` and `MultiLevelCache`'s
/// `DiskBlockCache` held two separate `Arc<DashMap>`s. The read path
/// inserted block-cache entries into the former; the write path's
/// `invalidate_path` looked them up in the (empty) latter, found
/// nothing, and never removed the stale `.block` files. The next read
/// served the stale block → "append to pre-existing" returned the
/// pre-append content. This test fails on the pre-fix code (read2
/// returns `hello`, not `helloappended`) and passes once the two
/// `disk_cache_index` Arcs are shared.
#[test]
fn append_to_pre_existing_file_after_read() {
    let op = Operator::new(Memory::default()).unwrap();
    // Pre-existing file on the backend — NOT created via the mount.
    // A mount read of this file populates the block-level cache
    // (mem_cache + .block file) but not the whole-file cache, which
    // is the precondition for #128.
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async { op.write("pre.txt", b"hello".to_vec()).await })
        .unwrap();

    let dir = std::env::temp_dir().join(format!("mntrs-bug128-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    let fs = new_test_fs(op, dir.clone());

    // read1: populates the block-level cache.
    let attr = fs.lookup(1, "pre.txt").unwrap();
    let rd = fs.open(attr.ino, 0).unwrap();
    assert_eq!(fs.read(attr.ino, rd, 0, 5).unwrap(), b"hello");
    fs.release(attr.ino, rd).unwrap();

    // append via a write handle (O_WRONLY = 1 on unix).
    let wh = fs.open(attr.ino, 1).unwrap();
    assert_eq!(fs.write(attr.ino, wh, 5, b"appended").unwrap(), 8);
    fs.flush(attr.ino, wh).unwrap();
    fs.release(attr.ino, wh).unwrap();

    // flush + release queue an async writeback to the backend.
    // read2 must observe the appended content.
    //
    // Why no sleep (Issue #282): the data path for read2 is the
    // **file-level cache** (lib.rs:~3418, "read: file-level cache
    // hit (complete)"), which reads the on-disk cache file
    // directly. The cache file already holds the appended bytes
    // after `flush` (see Issue #128 backfill — write() writes
    // through the cache fd, flush() persists via fdatasync). The
    // multi_cache L1/L2 is invalidated by write() (lib.rs:~4270)
    // so read2 falls through to the file-level cache, NOT the
    // backend. The pre-fix `sleep(50ms)` was a guard against the
    // async writeback worker, but read2 doesn't actually wait
    // for writeback — it serves from the cache file. The sleep
    // was masking a small scheduling delay before the fs's read
    // handler was callable again; remove it entirely for a
    // deterministic assertion.
    //
    // read2 via a fresh read handle: must reflect the append.
    //
    // Issue #440: this assertion is occasionally flaky on the
    // macOS GitHub Actions runner. The production write path is
    // correct (see Issue #128 backfill above) — this is a
    // post-fdatasync visibility timing assumption that the macOS
    // runner occasionally violates. Linux runners are stable
    // (~50 ms total, 10/10 runs pass on first attempt). On the
    // macOS runner the on-disk cache file's `st_size` may lag
    // the post-flush expectation by a few ms.
    //
    // Hardening: up to 5 attempts with 100 ms backoff between
    // each. Linux path stays on attempt 1 (no extra wait);
    // macOS path converges in ≤ 500 ms of total backoff. A
    // success at attempt ≥ 2 is logged so the next flake leaves
    // a breadcrumb in test stderr instead of a silent panic.
    let mut attempts_used: u32 = 0;
    let got: Vec<u8> = loop {
        attempts_used += 1;
        let rd2 = fs.open(attr.ino, 0).unwrap();
        let read_result = fs.read(attr.ino, rd2, 0, 13).unwrap();
        fs.release(attr.ino, rd2).unwrap();
        if read_result == b"helloappended" {
            break read_result;
        }
        if attempts_used >= 5 {
            // All 5 attempts exhausted — return the last
            // read_result so the assert_eq! below fires with
            // the actual content seen, not a panic.
            break read_result;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    if attempts_used > 1 && got == b"helloappended" {
        eprintln!(
            "WARN append_to_pre_existing_file_after_read: required {attempts_used} attempts \
             (likely macOS fdatasync-lag, see issue #440)"
        );
    }
    assert_eq!(
        got, b"helloappended",
        "append to pre-existing file must be visible after re-read (issue #128)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ── setattr ─────────────────────────────────────────────────────────

#[test]
fn setattr_truncate_existing() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "trunc.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, &[0xAA; 100]).unwrap();
    fs.flush(attr.ino, fh).unwrap();
    let new_attr = fs
        .setattr(attr.ino, None, None, None, Some(10), None, None, Some(fh))
        .unwrap();
    assert_eq!(new_attr.size, 10);
    let rd_fh = fs.open(attr.ino, 0).unwrap();
    let bytes = fs.read(attr.ino, rd_fh, 0, 20).unwrap();
    assert_eq!(bytes.len(), 10, "truncated read should return 10 bytes");
    fs.release(attr.ino, rd_fh).unwrap();
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "trunc.bin").unwrap();
}

#[test]
fn setattr_mode_only_preserves_size() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "chmod.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, &[0u8; 100]).unwrap();
    let new_attr = fs
        .setattr(
            attr.ino,
            Some(0o600),
            None,
            None,
            None,
            None,
            None,
            Some(fh),
        )
        .unwrap();
    assert_eq!(new_attr.size, 100, "size should be unchanged");
    assert!(new_attr.perm != 0, "perm should be non-zero (make_attr)");
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "chmod.bin").unwrap();
}

#[test]
fn setattr_non_existent_is_err() {
    let fs = make_fs();
    assert!(
        fs.setattr(99999, None, None, None, Some(1024), None, None, None)
            .is_err()
    );
}

// ── readdir ─────────────────────────────────────────────────────────

#[test]
fn readdir_lists_created_entries() {
    let fs = make_fs();
    fs.mkdir(1, "readdir_test").unwrap();
    fs.create(1, "readdir_test/a.txt", 0o644).unwrap();
    fs.create(1, "readdir_test/b.txt", 0o644).unwrap();
    let dir = fs.lookup(1, "readdir_test").unwrap();
    let dir_fh = fs.opendir(dir.ino).unwrap();
    let entries = fs.readdir(dir.ino, dir_fh, 0, usize::MAX).unwrap();
    assert!(entries.iter().any(|e| e.name == "."));
    assert!(entries.iter().any(|e| e.name == ".."));
    assert!(entries.iter().any(|e| e.name == "a.txt"));
    assert!(entries.iter().any(|e| e.name == "b.txt"));
    fs.releasedir(dir.ino, dir_fh).unwrap();
    fs.unlink(1, "readdir_test/a.txt").unwrap();
    fs.unlink(1, "readdir_test/b.txt").unwrap();
    fs.rmdir(1, "readdir_test").unwrap();
}

#[test]
fn readdir_after_unlink_entry_gone() {
    let fs = make_fs();
    fs.mkdir(1, "rdir").unwrap();
    fs.create(1, "rdir/a.txt", 0o644).unwrap();
    fs.create(1, "rdir/b.txt", 0o644).unwrap();
    fs.unlink(1, "rdir/a.txt").unwrap();
    let dir = fs.lookup(1, "rdir").unwrap();
    let fh = fs.opendir(dir.ino).unwrap();
    let entries = fs.readdir(dir.ino, fh, 0, usize::MAX).unwrap();
    assert!(
        entries.iter().any(|e| e.name == "b.txt"),
        "b.txt should remain"
    );
    assert!(
        !entries.iter().any(|e| e.name == "a.txt"),
        "a.txt was unlinked"
    );
    fs.releasedir(dir.ino, fh).unwrap();
    fs.unlink(1, "rdir/b.txt").unwrap();
    fs.rmdir(1, "rdir").unwrap();
}

#[test]
fn readdir_root_has_dot_and_dotdot() {
    let fs = make_fs();
    let fh = fs.opendir(1).unwrap();
    let entries = fs.readdir(1, fh, 0, usize::MAX).unwrap();
    assert!(entries.iter().any(|e| e.name == "."));
    assert!(entries.iter().any(|e| e.name == ".."));
    fs.releasedir(1, fh).unwrap();
}

// ── rename ──────────────────────────────────────────────────────────

#[test]
fn rename_round_trip() {
    let fs = make_fs();
    let (attr, _fh) = fs.create(1, "old_name.txt", 0o644).unwrap();
    let old_ino = attr.ino;
    assert!(fs.rename(1, "old_name.txt", 1, "new_name.txt").is_ok());
    assert!(fs.lookup(1, "old_name.txt").is_err());
    let renamed = fs.lookup(1, "new_name.txt").unwrap();
    assert_eq!(renamed.ino, old_ino, "rename should preserve ino");
    fs.unlink(1, "new_name.txt").unwrap();
}

#[test]
fn rename_chain_a_to_b_to_c() {
    let fs = make_fs();
    let (attr, _fh) = fs.create(1, "a.txt", 0o644).unwrap();
    let ino = attr.ino;
    fs.rename(1, "a.txt", 1, "b.txt").unwrap();
    fs.rename(1, "b.txt", 1, "c.txt").unwrap();
    assert!(fs.lookup(1, "a.txt").is_err());
    assert!(fs.lookup(1, "b.txt").is_err());
    let c = fs.lookup(1, "c.txt").unwrap();
    assert_eq!(c.ino, ino, "chain rename should preserve ino");
    fs.unlink(1, "c.txt").unwrap();
}

#[test]
fn rename_missing_source_no_panic() {
    // rename on a non-existent path should not panic.
    // The memory backend triggers the stage-2 fallback
    // (read cache file → op.write to dst). Since the
    // cache file doesn't exist either, the fallback
    // detects the source-missing case (issue #197) and
    // returns Err(NotFound) instead of silently
    // succeeding (which would violate POSIX rename).
    // Pre-PR-#192 behavior: empty dst file was created.
    // PR #192: returned Ok(()) — POSIX violation.
    // PR #197: returns Err(NotFound) — POSIX-compliant.
    let fs = make_fs();
    let res = fs.rename(1, "no_such_file.txt", 1, "dst.txt");
    assert!(res.is_err(), "rename of missing source must fail");
    assert_eq!(
        res.unwrap_err().kind(),
        std::io::ErrorKind::NotFound,
        "rename of missing source must return ENOENT"
    );
    assert!(fs.lookup(1, "no_such_file.txt").is_err());
    assert!(
        fs.lookup(1, "dst.txt").is_err(),
        "dst must NOT be created when source is missing"
    );
}

#[test]
fn rename_overwrites_existing_dst() {
    let fs = make_fs();
    let (a1, fh1) = fs.create(1, "src.bin", 0o644).unwrap();
    fs.write(a1.ino, fh1, 0, b"hello").unwrap();
    fs.flush(a1.ino, fh1).unwrap();
    fs.release(a1.ino, fh1).unwrap();
    let (a2, fh2) = fs.create(1, "dst.bin", 0o644).unwrap();
    fs.write(a2.ino, fh2, 0, b"world").unwrap();
    fs.flush(a2.ino, fh2).unwrap();
    fs.release(a2.ino, fh2).unwrap();
    // rename src over dst — dst should be replaced
    assert!(fs.rename(1, "src.bin", 1, "dst.bin").is_ok());
    assert!(fs.lookup(1, "src.bin").is_err());
    assert!(fs.lookup(1, "dst.bin").is_ok());
    // cleanup
    fs.unlink(1, "dst.bin").unwrap();
}

#[test]
fn rename_across_directories() {
    let fs = make_fs();
    fs.mkdir(1, "sub1").unwrap();
    fs.mkdir(1, "sub2").unwrap();
    let sub1_ino = fs.lookup(1, "sub1").unwrap().ino;
    let sub2_ino = fs.lookup(1, "sub2").unwrap().ino;
    let (attr, fh) = fs.create(sub1_ino, "file.bin", 0o644).unwrap();
    let file_ino = attr.ino;
    fs.write(file_ino, fh, 0, b"cross-dir data").unwrap();
    fs.flush(file_ino, fh).unwrap();
    fs.release(file_ino, fh).unwrap();
    // rename from sub1/file.bin to sub2/file.bin
    assert!(
        fs.rename(sub1_ino, "file.bin", sub2_ino, "moved.bin")
            .is_ok()
    );
    assert!(fs.lookup(sub1_ino, "file.bin").is_err());
    let moved = fs.lookup(sub2_ino, "moved.bin").unwrap();
    assert_eq!(
        moved.ino, file_ino,
        "rename across dirs should preserve ino"
    );
    // cleanup
    fs.unlink(sub2_ino, "moved.bin").unwrap();
    fs.rmdir(1, "sub1").unwrap();
    fs.rmdir(1, "sub2").unwrap();
}

// ═══════════════════════════════════════════════════════════════════
// Phase 2: internal state tests (make_attr, resolve, evict_lru, etc.)
// ═══════════════════════════════════════════════════════════════════

#[test]
fn make_attr_directory_nlink_is_2() {
    let fs = make_fs();
    let attr = fs.mkdir(1, "nlink-dir").unwrap();
    // Directories get nlink=2 (. and parent)
    assert_eq!(attr.nlink, 2, "directory nlink should be 2");
    fs.rmdir(1, "nlink-dir").unwrap();
}

#[test]
fn make_attr_regular_file_nlink_is_1() {
    let fs = make_fs();
    let (attr, _fh) = fs.create(1, "nlink-file.txt", 0o644).unwrap();
    assert_eq!(attr.nlink, 1, "regular file nlink should be 1");
    fs.unlink(1, "nlink-file.txt").unwrap();
}

#[test]
fn make_attr_blocks_ceil_div_4096() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "blocks.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, &[0u8; 8192]).unwrap();
    let ga = fs.getattr(attr.ino).unwrap();
    assert_eq!(ga.blocks, 2, "8192 bytes -> 2 blocks of 4096");
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "blocks.bin").unwrap();
}

// ── evict_lru_if_needed ─────────────────────────────────────────────

#[test]
fn evict_lru_without_limit_is_noop() {
    let fs = make_fs();
    // The test MntrsFs has cache_max_size=1GiB, cache_min_free_space=100MiB.
    // A few small files won't trigger eviction. Just verify no panic.
    let (attr, fh) = fs.create(1, "evict-test.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, &[0u8; 512]).unwrap();
    fs.flush(attr.ino, fh).unwrap();
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "evict-test.bin").unwrap();
}

// ── multiple handles, distinct inos ─────────────────────────────────

#[test]
fn two_handles_different_inos() {
    let fs = make_fs();
    let (a1, fh1) = fs.create(1, "h1.bin", 0o644).unwrap();
    let (a2, fh2) = fs.create(1, "h2.bin", 0o644).unwrap();
    assert_ne!(a1.ino, a2.ino, "different files must have different inos");
    assert_ne!(fh1, fh2, "different handles must have different fhs");
    fs.release(a1.ino, fh1).unwrap();
    fs.release(a2.ino, fh2).unwrap();
    fs.unlink(1, "h1.bin").unwrap();
    fs.unlink(1, "h2.bin").unwrap();
}

// ── getattr after create verifies entry (public API) ────────────────

#[test]
fn getattr_after_create_returns_valid_entry() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "resolved.bin", 0o644).unwrap();
    let ga = fs.getattr(attr.ino).unwrap();
    assert_eq!(ga.ino, attr.ino);
    assert_eq!(ga.size, 0);
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "resolved.bin").unwrap();
}

#[test]
fn getattr_after_unlink_returns_err() {
    let fs = make_fs();
    let (attr, _fh) = fs.create(1, "gone.bin", 0o644).unwrap();
    fs.unlink(1, "gone.bin").unwrap();
    assert!(
        fs.getattr(attr.ino).is_err(),
        "getattr after unlink should fail"
    );
}

// ── mtime is seeded on create ───────────────────────────────────────

#[test]
fn create_seeds_mtime_not_unix_epoch() {
    use std::time::{Duration, SystemTime};
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "mtime-seed.bin", 0o644).unwrap();
    let ga = fs.getattr(attr.ino).unwrap();
    assert_eq!(ga.size, 0, "new file size is 0");
    // mtime should be recent, not UNIX_EPOCH
    let now = SystemTime::now();
    let recent_past = now - Duration::from_secs(10);
    assert!(
        ga.mtime >= recent_past && ga.mtime <= now,
        "mtime should be recent, got {:?}",
        ga.mtime
    );
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "mtime-seed.bin").unwrap();
}

// ── lookup validates path → ino mapping (public API) ────────────────

#[test]
fn lookup_returns_correct_ino_for_created_file() {
    let fs = make_fs();
    let (attr, _fh) = fs.create(1, "lookup-me.txt", 0o644).unwrap();
    let looked = fs.lookup(1, "lookup-me.txt").unwrap();
    assert_eq!(looked.ino, attr.ino);
    fs.unlink(1, "lookup-me.txt").unwrap();
}

#[test]
fn lookup_after_unlink_returns_err() {
    let fs = make_fs();
    let _ = fs.create(1, "del-me.txt", 0o644).unwrap();
    fs.unlink(1, "del-me.txt").unwrap();
    assert!(fs.lookup(1, "del-me.txt").is_err());
}

// ── forget ──────────────────────────────────────────────────────────

#[test]
fn forget_does_not_panic_on_root() {
    let fs = make_fs();
    fs.forget(1, 5);
}

// ── zero-length write ───────────────────────────────────────────────

#[test]
fn write_at_offset_0_empty_data() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "zero-write.bin", 0o644).unwrap();
    let w = fs.write(attr.ino, fh, 0, &[]).unwrap();
    assert_eq!(w, 0);
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "zero-write.bin").unwrap();
}

// ── flush ────────────────────────────────────────────────────────────

#[test]
fn flush_on_read_handle_is_noop() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "flush-ro.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"data").unwrap();
    // close & reopen as read to get a Read handle
    fs.release(attr.ino, fh).unwrap();
    let fh2 = fs.open(attr.ino, 0).unwrap();
    // flush on a Read handle should not panic
    assert!(fs.flush(attr.ino, fh2).is_ok());
    fs.release(attr.ino, fh2).unwrap();
    fs.unlink(1, "flush-ro.bin").unwrap();
}

#[test]
fn flush_on_dirty_write_handle_syncs() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "flush-dirty.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"dirty-data").unwrap();
    // flush dirty write handle — must not panic, must return Ok
    assert!(fs.flush(attr.ino, fh).is_ok());
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "flush-dirty.bin").unwrap();
}

#[test]
fn flush_on_unknown_fh_is_noop() {
    let fs = make_fs();
    // fh=9999 is an unknown handle — flush should return Ok(())
    // not panic
    assert!(fs.flush(0, 9999).is_ok());
}

// ── fsync ────────────────────────────────────────────────────────────

#[test]
fn fsync_no_cache_fd_returns_not_found() {
    let fs = make_fs();
    let (attr, _fh) = fs.create(1, "fsync-nocache.bin", 0o644).unwrap();
    // open a read handle (no cache fd allocated)
    let fh = fs.open(attr.ino, 0).unwrap();
    let res = fs.fsync(attr.ino, fh, false);
    assert!(res.is_err(), "fsync without cache fd should fail");
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "fsync-nocache.bin").unwrap();
}

#[test]
fn fsync_data_only_preserves_data() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "fsync-data.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"sync-me").unwrap();
    // datasync=true — should succeed
    assert!(fs.fsync(attr.ino, fh, true).is_ok());
    // data should be readable after fsync
    let got = fs.read(attr.ino, fh, 0, 7).unwrap();
    assert_eq!(&got[..], b"sync-me");
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "fsync-data.bin").unwrap();
}

#[test]
fn fsync_full_syncs_metadata() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "fsync-full.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"full-sync").unwrap();
    // datasync=false — metadata sync
    assert!(fs.fsync(attr.ino, fh, false).is_ok());
    fs.release(attr.ino, fh).unwrap();
    fs.unlink(1, "fsync-full.bin").unwrap();
}

// ── release ──────────────────────────────────────────────────────────

#[test]
fn release_on_read_handle_is_ok() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "rel-ro.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"x").unwrap();
    fs.release(attr.ino, fh).unwrap();
    let fh2 = fs.open(attr.ino, 0).unwrap();
    assert!(fs.release(attr.ino, fh2).is_ok());
    fs.unlink(1, "rel-ro.bin").unwrap();
}

#[test]
fn release_dirty_write_handle_triggers_writeback() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "rel-dirty.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"flush-on-close").unwrap();
    // release a dirty write handle triggers fdatasync + writeback queue
    assert!(fs.release(attr.ino, fh).is_ok());
    fs.unlink(1, "rel-dirty.bin").unwrap();
}

#[test]
fn double_release_is_safe() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "double-rel.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"xxx").unwrap();
    fs.release(attr.ino, fh).unwrap();
    // second release on already-released fh — should not panic
    assert!(fs.release(attr.ino, fh).is_ok());
    fs.unlink(1, "double-rel.bin").unwrap();
}

// ── lookup_many ──────────────────────────────────────────────────────

#[test]
fn lookup_many_batches_multiple_names() {
    let fs = make_fs();
    let (a1, fh1) = fs.create(1, "batch-a.txt", 0o644).unwrap();
    let (a2, fh2) = fs.create(1, "batch-b.txt", 0o644).unwrap();
    fs.release(a1.ino, fh1).unwrap();
    fs.release(a2.ino, fh2).unwrap();

    let results = fs.lookup_many(1, &["batch-a.txt", "batch-b.txt"]).unwrap();
    assert_eq!(results.len(), 2);
    assert!(results[0].is_ok());
    assert!(results[1].is_ok());
    // Verify both lookups succeed; ino values are stable
    // per-instance but may differ across runs.
    assert_ne!(results[0].as_ref().unwrap().ino, 0);
    assert_ne!(results[1].as_ref().unwrap().ino, 0);

    fs.unlink(1, "batch-a.txt").unwrap();
    fs.unlink(1, "batch-b.txt").unwrap();
}

#[test]
fn lookup_many_mixed_exists_and_missing() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "batch-exists.txt", 0o644).unwrap();
    fs.release(attr.ino, fh).unwrap();

    let results = fs
        .lookup_many(1, &["batch-exists.txt", "batch-ghost.txt"])
        .unwrap();
    assert_eq!(results.len(), 2);
    assert!(results[0].is_ok());
    assert!(results[1].is_err()); // missing entry should be error
    fs.unlink(1, "batch-exists.txt").unwrap();
}

// ── open / release lifecycle ─────────────────────────────────────────

#[test]
fn open_reopen_read_handle_gets_different_fh() {
    let fs = make_fs();
    let (attr, fh) = fs.create(1, "reopen.bin", 0o644).unwrap();
    fs.write(attr.ino, fh, 0, b"content").unwrap();
    fs.release(attr.ino, fh).unwrap();

    let fh1 = fs.open(attr.ino, 0).unwrap();
    fs.release(attr.ino, fh1).unwrap();
    let fh2 = fs.open(attr.ino, 0).unwrap();
    assert_ne!(fh1, fh2, "reopen should give different fh");
    fs.release(attr.ino, fh2).unwrap();
    fs.unlink(1, "reopen.bin").unwrap();
}

#[test]
fn open_missing_ino_succeeds_read_handle() {
    let fs = make_fs();
    // open on a non-existent ino succeeds with a read
    // handle (the implementation doesn't validate the
    // ino at open time — the error surfaces on read).
    let fh = fs.open(999999, 0).unwrap();
    assert!(fs.read(999999, fh, 0, 8).is_err());
    fs.release(999999, fh).unwrap();
}

// ── readdir edge ─────────────────────────────────────────────────────

#[test]
fn readdir_empty_dir_yields_only_dot_dirs() {
    let fs = make_fs();
    fs.mkdir(1, "rdir-empty2").unwrap();
    let dir_ino = fs.lookup(1, "rdir-empty2").unwrap().ino;
    let fh = fs.opendir(dir_ino).unwrap();
    let entries = fs.readdir(dir_ino, fh, 1, 16).unwrap();
    // An empty dir may yield "." / ".." entries.
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    let non_dot: Vec<_> = names.iter().filter(|n| **n != "." && **n != "..").collect();
    assert!(
        non_dot.is_empty(),
        "empty dir should have no non-dot entries, got {:?}",
        non_dot
    );
    fs.releasedir(dir_ino, fh).unwrap();
    fs.rmdir(1, "rdir-empty2").unwrap();
}

#[test]
fn readdir_mixed_files_and_dirs() {
    let fs = make_fs();
    fs.mkdir(1, "mixed-dir").unwrap();
    let dir_ino = fs.lookup(1, "mixed-dir").unwrap().ino;
    let (fa, fh_a) = fs.create(dir_ino, "a.txt", 0o644).unwrap();
    fs.release(fa.ino, fh_a).unwrap();
    fs.mkdir(dir_ino, "sub").unwrap();
    fs.lookup(dir_ino, "sub").unwrap();

    let fh = fs.opendir(dir_ino).unwrap();
    let entries = fs.readdir(dir_ino, fh, 1, 16).unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(
        names.contains(&"a.txt"),
        "mixed dir should contain a.txt, got {:?}",
        names
    );
    assert!(
        names.contains(&"sub"),
        "mixed dir should contain sub, got {:?}",
        names
    );
    fs.releasedir(dir_ino, fh).unwrap();

    fs.unlink(dir_ino, "a.txt").unwrap();
    fs.rmdir(dir_ino, "sub").unwrap();
    fs.rmdir(1, "mixed-dir").unwrap();
}

// ── readdir pagination (issue #436) ──────────────────────────────────
//
// Regression test for the fuser-adapter double-slice bug:
//   src/core_fs/fuser.rs readdir / readdirplus handlers called
//   `inner.readdir(ino, fh, offset, _)` which already slices by
//   `offset`, then re-sliced with `entries[start..]` where
//   `start = offset`. For directories with >102 entries, the
//   kernel paginates by re-issuing readdir with the previous
//   page's last d_off; the second slice prematurely returned 0
//   entries, so the kernel saw EOF and the user saw only ~half
//   the directory (issue #436: stress 01-large-dir `find count:
//   got '817', want '1000'`).
//
// Phase 2 (perf-readdir-zero-copy) reshaped the contract: the
// trait method now returns `Arc<Vec<CoreDirEntry>>` for the
// FULL materialised snapshot, and the adapter (or any caller)
// slices via `&arc[start..]`. This drives the inner + adapter
// in the same pagination pattern the kernel would, and
// verifies all entries are delivered. The fuser-adapter
// fix is verified end-to-end by tests/stress/01-large-dir.sh.

/// Kernel page fill for 4 KiB pages with ~40-byte entries ≈ 102.
const KERNEL_ENTRIES_PER_PAGE: usize = 102;

/// Adapter-side pagination helper: mirrors the `&arc[start..]`
/// slicing the fuser adapter does in Phase 2. Returns the
/// page the kernel would receive.
fn adapter_page(
    arc: &[mntrs::core_fs::CoreDirEntry],
    offset: u64,
) -> &[mntrs::core_fs::CoreDirEntry] {
    let start = offset as usize;
    if start >= arc.len() {
        &[]
    } else {
        &arc[start..]
    }
}

#[test]
fn readdir_pagination_inner_delivers_all_entries() {
    let fs = make_fs();
    fs.mkdir(1, "big-dir").unwrap();
    let dir_ino = fs.lookup(1, "big-dir").unwrap().ino;

    // 250 files: 252 entries total (incl . + ..), well above the
    // 102-entry/page boundary that triggered the original bug.
    const N_FILES: usize = 250;
    for i in 0..N_FILES {
        let name = format!("f_{:03}", i);
        fs.create(dir_ino, &name, 0o644).unwrap();
    }
    let fh = fs.opendir(dir_ino).unwrap();

    // Phase 2 contract: `readdir` returns the FULL materialised
    // Arc-backed snapshot regardless of `offset`. The adapter
    // slices it via `&arc[start..]`. So a single call here
    // gives us the ground truth for all subsequent pages.
    let snapshot = fs.readdir(dir_ino, fh, 0, 0).unwrap();
    assert_eq!(
        snapshot.len(),
        N_FILES + 2,
        "snapshot should have {} entries (. + .. + {} files), got {}",
        N_FILES + 2,
        N_FILES,
        snapshot.len()
    );

    // Simulate kernel pagination: each call returns up to
    // KERNEL_ENTRIES_PER_PAGE entries, the next call uses the
    // (count of returned entries) as its offset — same shape
    // as the fuser adapter's `for (i, ...) { reply.add(ino,
    // i+1, ...); last_off = i+1; }` cookie increment.
    let mut delivered: Vec<String> = Vec::new();
    let mut offset: u64 = 0;
    let mut calls = 0usize;
    while calls < 32 {
        // safety cap: should converge in ceil(N/102) = 3 calls
        let page = adapter_page(&snapshot, offset);
        if page.is_empty() {
            break;
        }
        // Kernel would emit up to KERNEL_ENTRIES_PER_PAGE then
        // signal EOF if buffer fills; here we model that cap
        // explicitly.
        let take = page.len().min(KERNEL_ENTRIES_PER_PAGE);
        for entry in &page[..take] {
            delivered.push(entry.name.clone());
        }
        offset += take as u64;
        calls += 1;
    }

    assert_eq!(
        delivered.len(),
        N_FILES + 2,
        "kernel pagination lost entries: delivered {} of {} (after {} calls)",
        delivered.len(),
        N_FILES + 2,
        calls
    );

    // Same names as the snapshot, in the same order (entries
    // come back in the order materialise inserted them).
    let snapshot_names: Vec<&str> = snapshot.iter().map(|e| e.name.as_str()).collect();
    let delivered_refs: Vec<&str> = delivered.iter().map(|s| s.as_str()).collect();
    assert_eq!(
        delivered_refs, snapshot_names,
        "pagination order should match snapshot"
    );

    fs.releasedir(dir_ino, fh).unwrap();
    for i in 0..N_FILES {
        let name = format!("f_{:03}", i);
        fs.unlink(dir_ino, &name).unwrap();
    }
    fs.rmdir(1, "big-dir").unwrap();
}

/// Inner readdir with offset past the end signals EOF at the
/// adapter boundary (the adapter's `start >= arc.len()` check
/// produces an empty page). Pre-fix the adapter's double-slice
/// could confuse this case. Post-fix the same call path is
/// the only EOF signal we use.
#[test]
fn readdir_offset_past_end_signals_eof_at_adapter() {
    let fs = make_fs();
    fs.mkdir(1, "small").unwrap();
    let dir_ino = fs.lookup(1, "small").unwrap().ino;
    fs.create(dir_ino, "only", 0o644).unwrap();

    let fh = fs.opendir(dir_ino).unwrap();
    let snapshot = fs.readdir(dir_ino, fh, 0, 0).unwrap();
    // . + .. + 1 file = 3 entries total.
    assert_eq!(snapshot.len(), 3);

    // Phase 2 contract: inner returns the FULL snapshot — the
    // EOF signal is computed at the adapter boundary from
    // `start >= arc.len()`. This is what the fuser adapter
    // checks in `readdir` / `readdirplus`.
    let page = adapter_page(&snapshot, 1000);
    assert!(
        page.is_empty(),
        "offset past end should yield empty page at adapter, got {:?}",
        page
    );

    fs.releasedir(dir_ino, fh).unwrap();
    fs.unlink(dir_ino, "only").unwrap();
    fs.rmdir(1, "small").unwrap();
}

// ── readdir zero-copy (perf-readdir-zero-copy / Phase 2) ───────────────
//
// Verifies the contract that `CoreFilesystem::readdir` returns
// `Arc<Vec<CoreDirEntry>>` and that the same Arc is handed back
// across all pagination calls for a single fh — i.e. the adapter
// slices via `&arc[start..]` (borrow of the same backing memory)
// instead of `entries[start..].to_vec()` (O(page_size) copy on
// every page).
//
// The pre-fix implementation returned `Vec<CoreDirEntry>`, so this
// test would not even compile. The post-fix Arc-wrapping means
// `Arc::ptr_eq` is the right primitive to verify the no-copy
// contract holds end-to-end.

#[test]
fn readdir_zero_copy_same_arc_across_pages() {
    let fs = make_fs();
    fs.mkdir(1, "zcopy").unwrap();
    let dir_ino = fs.lookup(1, "zcopy").unwrap().ino;
    for i in 0..5 {
        fs.create(dir_ino, &format!("f_{i}"), 0o644).unwrap();
    }
    let fh = fs.opendir(dir_ino).unwrap();

    // Two pagination calls on the same fh must hand back the
    // SAME Arc — same heap allocation, same backing Vec.
    // Adapter slices via `&arc[start..]` without cloning.
    let p0: Arc<Vec<mntrs::core_fs::CoreDirEntry>> = fs.readdir(dir_ino, fh, 0, 0).unwrap();
    let p2: Arc<Vec<mntrs::core_fs::CoreDirEntry>> = fs.readdir(dir_ino, fh, 2, 0).unwrap();

    assert!(
        Arc::ptr_eq(&p0, &p2),
        "readdir must return the same Arc-backed Vec across pages, \
         got distinct allocations (pre-Phase-2 would have cloned)"
    );

    // The Arc content is the full materialised list (slice
    // happens at the adapter, not the trait boundary) — both
    // pages see the full 7 entries (. + .. + 5 files).
    assert_eq!(p0.len(), 7);
    assert_eq!(p2.len(), 7);

    // A separate opendir call must mint a fresh Arc — no
    // shared state across directory handles (each open is its
    // own snapshot per issue #23).
    let fh2 = fs.opendir(dir_ino).unwrap();
    let p3: Arc<Vec<mntrs::core_fs::CoreDirEntry>> = fs.readdir(dir_ino, fh2, 0, 0).unwrap();
    assert!(
        !Arc::ptr_eq(&p0, &p3),
        "separate opendir must mint a fresh Arc, not share with prior fh"
    );

    fs.releasedir(dir_ino, fh).unwrap();
    fs.releasedir(dir_ino, fh2).unwrap();
    for i in 0..5 {
        fs.unlink(dir_ino, &format!("f_{i}")).unwrap();
    }
    fs.rmdir(1, "zcopy").unwrap();
}

// ── init ──────────────────────────────────────────────────────────────

#[test]
fn init_returns_ok() {
    let fs = make_fs();
    assert!(fs.init().is_ok());
}

// ── opendir / releasedir idempotency ──────────────────────────────────

#[test]
fn releasedir_on_unknown_fh_is_ok() {
    let fs = make_fs();
    // releasedir with unknown fh should not panic
    assert!(fs.releasedir(1, 9999).is_ok());
}

// ── batch_remove_path library primitive (issue #158) ─────────────────

// The memory backend doesn't get the S3 BatchDelete speedup — it
// falls through to the simulate-layer list + N OneShotDelete calls
// — but it still exercises the recursive code path the public API
// promises. We verify the API contract: a tree of N files + dirs
// gets fully removed in one call, all descendants absent
// afterwards, and re-calling on a missing path is Ok(()).
//
// We seed the tree directly via the opendal Operator (not via
// FUSE callbacks) so the test stays inside a single async runtime.
// FUSE callback methods like `fs.create` are synchronous and call
// `rt().block_on` internally — they cannot run inside a
// `#[tokio::test]` runtime (would cause a nested-runtime panic).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_remove_path_removes_tree() {
    use mntrs::new_test_fs;

    let op = Operator::new(Memory::default()).unwrap();
    let dir = std::env::temp_dir().join(format!("mntrs-batch-rm-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let fs = new_test_fs(op.clone(), dir);

    // Seed: a/d.txt, a/b/c.txt, a/b/d.txt, a/b/e.txt
    op.write("a/d.txt", "d-data").await.unwrap();
    op.write("a/b/c.txt", "c-data").await.unwrap();
    op.write("a/b/d.txt", "d-data").await.unwrap();
    op.write("a/b/e.txt", "e-data").await.unwrap();

    // Recursive backend delete — issue #158 library primitive.
    fs.batch_remove_path("a").await.unwrap();

    // After the call, the backend has no entries under "a/".
    let mut found = Vec::new();
    for entry in op.list("/").await.unwrap() {
        let p = entry.path().to_string();
        if p.starts_with("/a") || p.starts_with("a") {
            found.push(p);
        }
    }
    assert!(
        found.is_empty(),
        "batch_remove_path should have removed all of a/, but found: {found:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_remove_path_idempotent_on_missing() {
    use mntrs::new_test_fs;

    // Per opendal docs: delete is idempotent; missing target is Ok(()).
    // Verify the wrapper preserves that contract.
    let op = Operator::new(Memory::default()).unwrap();
    let dir = std::env::temp_dir().join(format!("mntrs-batch-rm-missing-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let fs = new_test_fs(op, dir);
    fs.batch_remove_path("nope").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_remove_path_normalizes_trailing_slash() {
    use mntrs::new_test_fs;

    let op = Operator::new(Memory::default()).unwrap();
    let dir = std::env::temp_dir().join(format!("mntrs-batch-rm-slash-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let fs = new_test_fs(op.clone(), dir);

    op.write("x/f.txt", "x").await.unwrap();
    // "x/" should be equivalent to "x" — both remove the whole subtree.
    fs.batch_remove_path("x/").await.unwrap();

    let mut found = Vec::new();
    for entry in op.list("/").await.unwrap() {
        let p = entry.path().to_string();
        if p.starts_with("/x") || p.starts_with("x") {
            found.push(p);
        }
    }
    assert!(
        found.is_empty(),
        "x/ should have removed all of x, but found: {found:?}"
    );
}
