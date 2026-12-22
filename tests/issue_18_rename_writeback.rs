//! Regression tests for the rename / writeback race (issue #18
//! follow-up).
//!
//! The memory backend has no server-side rename, so `rename`
//! falls back to read + write + delete. That fallback ran into
//! the writeback worker:
//!
//! ```text
//! write()   ──► writeback task queued (the bytes live in the
//!               off-mode RAM buffer / the cache file)
//! rename()  ──► backend: write(dst, bytes) + delete(src)
//! worker    ──► upload(src)   ← the queued task, uploaded AFTER
//!                              the rename deleted the source
//! ```
//!
//! Two things went wrong:
//!
//!  1. **The source came back.** The queued upload landed after
//!     the rename's backend delete, so `src` reappeared on the
//!     backend. The CI `memory-stress-loop` job saw
//!     `::error::rename src still exists` in ~6% of its 50
//!     iterations.
//!
//!  2. **The destination was empty.** The rename copied the
//!     *backend's* copy of the source — and the backend only had
//!     the 0-byte placeholder that `create()` writes. The real
//!     bytes were still in the off-mode RAM buffer. The local
//!     cache file masked the empty object on the read-back, so
//!     the bug was invisible from inside the mount.
//!
//! The fix: the rename captures the source's local copy (RAM
//! buffer / cache file) as the payload, and releases the source's
//! pending writeback slot before it touches the backend — the
//! worker then drops the stale task instead of uploading it.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use mntrs::core_fs::CoreFilesystem;
use mntrs::util::CacheMode;
use opendal::Operator;
use opendal::services::Memory;
use tokio::runtime::Runtime;

const PAYLOAD: &[u8] = b"rename payload bytes that must survive the rename";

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

struct Harness {
    fs: mntrs::MntrsFs,
    op: Operator,
    rt: Runtime,
}

fn make_fs(mode: CacheMode, tag: &str) -> Harness {
    init_tracing();
    let op = Operator::new(Memory::default()).unwrap();
    let cache_dir: PathBuf = std::env::temp_dir().join(format!("mntrs-issue18-{tag}"));
    let _ = std::fs::remove_dir_all(&cache_dir);
    let _ = std::fs::create_dir_all(&cache_dir);
    let mut fs = mntrs::new_test_fs_with_mode(op.clone(), cache_dir, mode);
    // Threshold 0 → every writeback goes through the uniform
    // delay queue (1 s in the test fs) instead of uploading
    // immediately. That is what makes the race deterministic:
    // the upload is still queued when the rename lands.
    fs.__writeback_immediate_threshold_set_for_test(0);
    fs.init().expect("init (spawns writeback worker)");
    Harness {
        fs,
        op,
        rt: Runtime::new().unwrap(),
    }
}

/// Write `data` through one handle and close it, the way the
/// FUSE kernel does (`create` → `write` → `flush` → `release`).
fn write_file(h: &Harness, path: &str, data: &[u8]) {
    let (attr, wfh) = CoreFilesystem::create(&h.fs, 1, path, 0o644).expect("create");
    let n = CoreFilesystem::write(&h.fs, attr.ino, wfh, 0, data).expect("write");
    assert_eq!(n as usize, data.len(), "short write");
    CoreFilesystem::flush(&h.fs, attr.ino, wfh).expect("flush");
    CoreFilesystem::release(&h.fs, attr.ino, wfh).expect("release");
}

/// Read `path` from the backend (the authoritative copy — what a
/// second mount of the same volume would see).
fn remote(h: &Harness, path: &str) -> Option<Vec<u8>> {
    h.rt.block_on(async { h.op.read(path).await.ok() })
        .map(|b| b.to_vec())
}

/// Wait until `path` is absent from the backend (or the timeout
/// expires). The queued writeback of a deleted source would land
/// within the delay window, so the absence has to hold *after*
/// that window.
fn assert_remote_absent(h: &Harness, path: &str, what: &str) {
    let start = Instant::now();
    loop {
        let got = remote(h, path);
        if got.is_none() {
            return;
        }
        if start.elapsed() > Duration::from_secs(10) {
            panic!(
                "{what}: the backend still holds `{path}` ({} bytes) after 10s",
                got.map(|b| b.len()).unwrap_or(0)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The destination must carry the file's **content**.
///
/// Pre-fix the rename copied the backend's copy of the source —
/// the 0-byte placeholder `create()` wrote — so the renamed
/// object on the backend was empty while the local cache file
/// still had the bytes (which is why the bug was invisible from
/// inside the mount).
#[test]
fn rename_carries_the_content_to_the_destination() {
    let h = make_fs(CacheMode::Off, "payload");
    let src = "src.bin";
    let dst = "dst.bin";

    write_file(&h, src, PAYLOAD);
    CoreFilesystem::rename_paths(&h.fs, src, dst).expect("rename");

    // Let the (now stale) writeback window pass.
    std::thread::sleep(Duration::from_millis(2500));

    let got = remote(&h, dst).unwrap_or_else(|| {
        panic!("the destination `{dst}` is missing from the backend after the rename")
    });
    assert_eq!(
        got,
        PAYLOAD,
        "the backend object for `{dst}` is {} bytes, expected {} — the rename copied \
         the 0-byte create() placeholder instead of the local copy",
        got.len(),
        PAYLOAD.len()
    );
}

/// The source must **stay gone**.
///
/// Pre-fix the queued writeback for the source landed after the
/// rename's backend delete and put the source back — the CI
/// `memory-stress-loop` job reported this as
/// `::error::rename src still exists`.
#[test]
fn rename_does_not_resurrect_the_source() {
    let h = make_fs(CacheMode::Off, "resurrect");
    let src = "src.bin";
    let dst = "dst.bin";

    write_file(&h, src, PAYLOAD);
    CoreFilesystem::rename_paths(&h.fs, src, dst).expect("rename");

    // The stale upload would land ~1 s after the writeback was
    // queued; wait past that window before checking.
    std::thread::sleep(Duration::from_millis(2500));

    assert_remote_absent(&h, src, "the source came back");
    // Sanity: the destination did land — the source's absence
    // must not be the result of a rename that moved nothing.
    assert!(
        remote(&h, dst).is_some(),
        "the destination is missing — the rename did not copy anything"
    );
}

/// The same race, but on the delete path: a file that is
/// unlinked while its writeback is queued must not reappear.
#[test]
fn unlink_does_not_resurrect_the_file() {
    let h = make_fs(CacheMode::Off, "unlink");
    let path = "gone.bin";

    write_file(&h, path, PAYLOAD);
    CoreFilesystem::unlink(&h.fs, 1, path).expect("unlink");

    std::thread::sleep(Duration::from_millis(2500));

    assert_remote_absent(&h, path, "the unlinked file came back");
}
