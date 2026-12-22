//! Regression tests for issue #754 — the off-mode writeback
//! uploaded the **on-disk write buffer** instead of the in-memory
//! buffer.
//!
//! In off mode (`CacheMode::Off`, the default) the bytes of a file
//! live in a per-path in-memory buffer (`OffModeBuffer`). By design
//! there is no on-disk write buffer — but the write-side writeback
//! enqueue still shipped `in_memory_payload: None`, which made the
//! writeback worker read the cache file at upload time:
//!
//! ```text
//! write()  ──┬── enqueue writeback (in_memory_payload: None)
//!            │        │
//!            │        └── worker: std::fs::read(cache_file)  ← whatever the
//!            │            disk-write pool had written so far
//!            │
//!            └── submit_disk_write(job) ──► disk-write pool fills
//!                                            the cache file asynchronously
//! ```
//!
//! The upload therefore raced the disk-write pool and could carry a
//! half-written file — the backend ended up with a **truncated
//! object**. That is what the CSI e2e caught as "md5 mismatch after
//! pod rebuild" (run 50963297409, `csi-e2e (S3 / MinIO)`).
//!
//! The fix ships the in-memory buffer inline from the write-side
//! enqueue too (like the flush / release handlers already did), so
//! no off-mode upload ever reads the disk.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use mntrs::core_fs::CoreFilesystem;
use mntrs::util::CacheMode;
use opendal::Operator;
use opendal::services::Memory;

/// Production default (`--vfs-write-wait`): files below 1 MiB skip
/// the 5 s delay queue and upload immediately (issue #202), so the
/// write-side enqueue really does race the writeback worker.
const IMMEDIATE_THRESHOLD: u64 = 1024 * 1024;

/// One-shot tracing init so the writeback worker's own logs are
/// visible when a test fails.
fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("mntrs=debug")),
        )
        .with_test_writer()
        .try_init();
}

fn make_fs(mode: CacheMode, tag: &str) -> (mntrs::MntrsFs, Operator, PathBuf) {
    init_tracing();
    let op = Operator::new(Memory::default()).unwrap();
    let cache_dir = std::env::temp_dir().join(format!("mntrs-issue754-{tag}"));
    let _ = std::fs::remove_dir_all(&cache_dir);
    let _ = std::fs::create_dir_all(&cache_dir);
    let mut fs = mntrs::new_test_fs_with_mode(op.clone(), cache_dir.clone(), mode);
    fs.__writeback_immediate_threshold_set_for_test(IMMEDIATE_THRESHOLD);
    fs.init().expect("init (spawns writeback worker)");
    (fs, op, cache_dir)
}

/// Poll the backend until `path` reads back as `want` (or timeout).
fn wait_remote(op: &Operator, path: &str, want: &[u8]) -> Vec<u8> {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let start = Instant::now();
    loop {
        let got = rt
            .block_on(async { op.read(path).await.ok() })
            .map(|b| b.to_vec())
            .unwrap_or_default();
        if got == want || start.elapsed() > Duration::from_secs(15) {
            return got;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Write `chunks` × `chunk` bytes through one handle, the way the
/// FUSE kernel splits a 1 MiB `write(2)` (128 KiB per write).
fn write_chunks(fs: &mntrs::MntrsFs, path: &str, data: &[u8], chunk: usize) -> u64 {
    let (attr, wfh) = CoreFilesystem::create(fs, 1, path, 0o644).expect("create");
    let mut off = 0usize;
    while off < data.len() {
        let end = (off + chunk).min(data.len());
        let n =
            CoreFilesystem::write(fs, attr.ino, wfh, off as u64, &data[off..end]).expect("write");
        assert_eq!(n as usize, end - off, "short write");
        off = end;
    }
    // The FUSE kernel sends FLUSH on close(2).
    CoreFilesystem::flush(fs, attr.ino, wfh).expect("flush");
    CoreFilesystem::release(fs, attr.ino, wfh).expect("release");
    attr.ino
}

/// Issue #754 (the e2e contract): a multi-chunk write in off mode
/// must reach the **backend** intact — length and content.
///
/// The read-back has to come from the backend, not from the
/// mount's own in-memory buffer: the buffer is what the write path
/// already had, the backend object is what a *different* pod (a
/// second mount of the same volume) sees.
#[test]
fn off_mode_multi_chunk_write_lands_on_the_backend_intact() {
    let (fs, op, _cache_dir) = make_fs(CacheMode::Off, "intact");
    let path = "persist.bin";
    // The e2e writes 1 MiB of random data.
    let data: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();

    write_chunks(&fs, path, &data, 128 * 1024);

    let remote = wait_remote(&op, path, &data);
    assert_eq!(
        remote.len(),
        data.len(),
        "the backend object is {} bytes, expected {} — the upload carried \
         a half-written file instead of the in-memory buffer",
        remote.len(),
        data.len()
    );
    assert_eq!(
        remote, data,
        "the backend object differs from what was written"
    );
}

/// Issue #754 (the invariant): **no off-mode upload may read the
/// on-disk write buffer.**
///
/// The test makes the on-disk write buffer unreadable — a directory
/// in its place: `exists()` is true (so the pre-fix enqueue gate
/// passed) but `read()` fails (so the worker could not get any
/// bytes). Pre-fix the worker dropped the task, and because the
/// path's `writeback_pending` entry was only cleared on the upload
/// success path, the entry stayed set forever: every later enqueue
/// (the flush and the release) was deduped away and the file never
/// reached the backend at all.
///
/// Post-fix the bytes ride in the task's in-memory payload, so the
/// backend receives the full content regardless of what is (or is
/// not) on disk.
#[test]
fn off_mode_writeback_does_not_read_the_disk_write_buffer() {
    let (fs, op, cache_dir) = make_fs(CacheMode::Off, "nodisk");
    let path = "persist.bin";
    let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();

    // Put a directory where the on-disk write buffer would go:
    // `exists()` → true, `read()` → Err(EISDIR).
    let cpath = mntrs::write_buffer_path(&cache_dir, path);
    std::fs::create_dir_all(&cpath).expect("create the placeholder");

    write_chunks(&fs, path, &data, 128 * 1024);

    let remote = wait_remote(&op, path, &data);
    assert_eq!(
        remote.len(),
        data.len(),
        "the backend object is {} bytes, expected {} — the off-mode \
         writeback still depends on the on-disk write buffer",
        remote.len(),
        data.len()
    );
    assert_eq!(
        remote, data,
        "the backend object differs from what was written"
    );
}
