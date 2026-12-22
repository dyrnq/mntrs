//! `--vfs-write-wait` microbench (issue #T2-N+1)
//!
//! Pins the three behavioral claims of `--vfs-write-wait` via
//! timing-based observations of the filesystem's own writeback
//! backlog (`MntrsFs::writeback_pending_count`, issue #680):
//!
//! 1. **`write_wait_zero_uploads_immediately`** — with the coalescing
//!    window set to `Duration::ZERO`, the upload completes inside
//!    the `wait_for_drain(2s)` window (no perceptible delay). Pins
//!    the "0 means immediate" branch of `per_task_writeback_delay`.
//!    Uses `wait_for_drain` rather than an absolute `pending == 0`
//!    check, because the worker processes a `delay=0` task in
//!    microseconds — by the time the test reads the pending count
//!    after `write()`, the upload may have already completed.
//!
//! 2. **`write_wait_long_defers_upload`** — with the coalescing
//!    window set to 2 s, the same workload shows the pending count
//!    still > 0 after 200 ms (well inside the window) and only
//!    drains to 0 after the window elapses. Pins the load-bearing
//!    delay application in `per_task_writeback_delay` (issue #T2-N+1
//!    fix: inode size update must run BEFORE the write() enqueue
//!    for `v.size < writeback_immediate_threshold` to evaluate
//!    against the post-write size).
//!
//! 3. **`write_wait_coalesces_burst`** — two back-to-back
//!    `write()+release()` cycles on the same inode within the
//!    coalescing window leave the pending count unchanged. Pins the
//!    `writeback_pending.insert()` skip-if-already-present check
//!    at `src/lib.rs:5851` (write path) and `src/lib.rs:6457`
//!    (release path). Without that check, the second cycle
//!    would enqueue a second task, the counter would bump, and the
//!    test fails.
//!
//! The benchmark script `tests/bench/scripts/run-bench.sh` exercises
//! only sub-MiB writes (1K / 4K / 64K / 1M), all below the 1 MiB
//! `--writeback-immediate-threshold` default — so it never hits
//! `per_task_writeback_delay`'s large-file branch and never trips
//! the coalesce path. This microbench fills that gap.
//!
//! Run:
//!   cargo test --test write_wait_microbench --release -- --nocapture
//!
//! `--release` matters — debug builds add 10-100× of their own
//! overhead and obscure the timing windows.
//!
//! Parallel execution is fine (issue #680). The pending counter used
//! to be a process-static `AtomicU64`, so the three tests' counts
//! overlapped: a sibling test's worker kept touching the shared
//! number, which made the drain check either wait for a stranger's
//! upload or return early because the stranger's task had just been
//! counted down. Each writeback worker now owns its counter and the
//! tests read their own filesystem's number, so the three tests no
//! longer see each other.
//!
//! Verification (regression guards):
//!   - `write_wait_zero_uploads_immediately` fails if the worker
//!     stops draining (i.e. if the per-task delay was regressed
//!     to `Duration::MAX` instead of `Duration::ZERO` for
//!     `write_wait=0`).
//!   - `write_wait_long_defers_upload` fails if the per-task delay
//!     ignores `write_wait` and uses `Duration::ZERO` (the original
//!     pre-fix behavior — see `src/lib.rs` ~line 5810 + ~line 6022).
//!   - `write_wait_coalesces_burst` fails if the
//!     `writeback_pending.insert()` skip-if-already-present check
//!     is removed (or always-returns-true change) at BOTH
//!     `src/lib.rs:5851` (write) and `src/lib.rs:6457` (release).
//!     Removing only one of them still coalesces because the
//!     other site catches the duplicate path — the test asserts
//!     on `writeback_pending.len()` to require both checks.

use std::time::{Duration, Instant};

use mntrs::core_fs::CoreFilesystem;
use mntrs::{CacheMode, new_test_fs_with_mode, writeback};
use opendal::Operator;
use opendal::services::Memory;

const ROOT_INO: u64 = 1;

/// Build an MntrsFs against opendal Memory backend with the given
/// `write_wait` and `--writeback-immediate-threshold` overrides.
///
/// `new_test_fs_with_mode` constructs the fs but does NOT call
/// `init()` — and without `init()`, `common_init_wb` never runs, so
/// `writeback_sender` stays `None` and `release()`'s
/// `if let Some(tx) = self.writeback_sender.get() && ...` guard
/// silently skips the enqueue. We call `init()` explicitly to
/// actually exercise the writeback path.
fn build_fs(write_wait: Duration, threshold: u64, label: &str) -> (mntrs::MntrsFs, Operator) {
    let op = Operator::new(Memory::default()).unwrap();
    let cache_dir = std::env::temp_dir().join(format!(
        "mntrs-ww-{}-{}-{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&cache_dir);
    std::fs::create_dir_all(&cache_dir).unwrap();

    let mut fs = new_test_fs_with_mode(op.clone(), cache_dir, CacheMode::Writes);
    fs.__write_wait_set_for_test(write_wait);
    fs.__writeback_immediate_threshold_set_for_test(threshold);
    fs.init().expect("init: spawn writeback worker");
    (fs, op)
}

/// Poll the backend until `path` reads back as `want`, or until
/// `timeout` elapses. Returns what the backend had when the wait
/// ended (empty when the object never appeared).
///
/// The backend is the only *unambiguous* witness that an upload
/// happened: the pending counter is 0 both before the worker picks
/// the task up and after it lands, so "the counter is 0" alone
/// cannot tell "not started yet" from "already done" (issue
/// #680).
fn wait_remote(op: &Operator, path: &str, want: &[u8], timeout: Duration) -> Vec<u8> {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let start = Instant::now();
    loop {
        let got = rt
            .block_on(async { op.read(path).await.ok() })
            .map(|b| b.to_vec())
            .unwrap_or_default();
        if got == want || start.elapsed() > timeout {
            return got;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait until the filesystem's pending count returns 0 (upload
/// drained), with a hard timeout.
///
/// Issue #680: the counter is **per filesystem** now. The old
/// process-global counter made this test order-dependent: a sibling
/// test's worker kept touching the shared number, so the drain
/// check either waited for a stranger's upload or returned early
/// because the stranger's task had just been counted down.
fn wait_for_drain(fs: &mntrs::MntrsFs, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if fs.writeback_pending_count() == 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    fs.writeback_pending_count() == 0
}

/// Wait until `pending_count() - baseline >= delta`, with a
/// short hard timeout. Used in `write_wait_coalesces_burst` to
/// tolerate the worker's scheduling latency: `tx.send(task)` is
/// synchronous from the FUSE thread, but the receiver
/// (`PENDING_COUNT.fetch_add`) runs on the tokio runtime and
/// may not have been polled yet when the test reads the
/// counter. Poll every 5 ms for up to 500 ms — well under the
/// 1 s per-task delay so we never falsely observe a drained
/// counter.
fn wait_for_pending_delta(
    fs: &mntrs::MntrsFs,
    baseline: usize,
    delta: usize,
    timeout: Duration,
) -> usize {
    let deadline = Instant::now() + timeout;
    loop {
        let cur = fs.writeback_pending_count();
        if cur.saturating_sub(baseline) >= delta {
            return cur;
        }
        if Instant::now() >= deadline {
            return cur;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn write_wait_zero_uploads_immediately() {
    // write_wait=0 → per_task_delay = 0 → worker picks the task
    // up on the next tick. Assert via `wait_for_drain` rather than
    // an absolute `pending == 0` because the task can be
    // fully processed before the test reads the counter.
    let (fs, op) = build_fs(Duration::ZERO, 1024, "zero");
    // Issue #680: the backlog is counted per filesystem, and this
    // filesystem is brand new — there is nothing to drain, and no
    // sibling test's worker can push this number around.
    assert_eq!(
        fs.writeback_pending_count(),
        0,
        "precondition: a fresh filesystem has no pending writeback tasks"
    );
    let payload = vec![0xABu8; 8 * 1024]; // 8 KiB > 1 KiB threshold
    let (attr, fh) = fs.create(ROOT_INO, "f1", 0o644).expect("create");
    fs.write(attr.ino, fh, 0, &payload).expect("write");
    fs.release(attr.ino, fh).expect("release");

    // The backend is the witness that the upload happened. The
    // pending counter cannot answer this on its own: it is 0
    // before the worker picks the task up *and* after it lands
    // (issue #680).
    let remote = wait_remote(&op, "f1", &payload, Duration::from_secs(2));
    assert_eq!(
        remote.len(),
        payload.len(),
        "write_wait=0 → the upload should land in the backend within 2 s. \
         Got {} bytes. If this times out, per_task_writeback_delay regressed \
         to a non-zero delay for write_wait=0",
        remote.len()
    );
    assert!(
        wait_for_drain(&fs, Duration::from_secs(2)),
        "write_wait=0 → the writeback queue should be drained within 2 s"
    );
}

#[test]
fn write_wait_long_defers_upload() {
    // write_wait=2 s, write_back_delay=1 s default cap →
    // per_task_delay = min(2 s, 1 s) = 1 s. The upload must NOT
    // happen inside 200 ms, and must complete inside 4 s.
    //
    // The witness is the **backend**: the object must not be there
    // yet after 200 ms, and must be there a moment later. The
    // pending counter cannot answer "has the upload happened?"
    // (it is 0 before the worker picks the task up as well as
    // after it lands — issue #680).
    let (fs, op) = build_fs(Duration::from_secs(2), 1024, "long");
    let payload = vec![0xABu8; 8 * 1024];
    let (attr, fh) = fs.create(ROOT_INO, "f2", 0o644).expect("create");

    let start = Instant::now();
    fs.write(attr.ino, fh, 0, &payload).expect("write");
    fs.release(attr.ino, fh).expect("release");

    // 200 ms is well inside the 1 s effective coalescing window
    // (write_wait=2 s capped at write_back_delay=1 s). The upload
    // must NOT have completed: the backend must not have the object
    // yet. With write_wait broken (delay=0) the object is there in
    // <50 ms.
    let early = wait_remote(&op, "f2", &payload, Duration::from_millis(200));
    assert!(
        early.len() < payload.len(),
        "200 ms is inside the write_wait=2 s window: the upload should NOT have \
         landed yet, but the backend already has {} bytes. If the object is \
         there, per_task_writeback_delay regressed to Duration::ZERO \
         (pre-fix #T2-N+1 ordering bug)",
        early.len()
    );
    let elapsed_so_far = start.elapsed();
    assert!(
        elapsed_so_far >= Duration::from_millis(200),
        "the check returned too early ({} ms) — write_wait is not holding the upload",
        elapsed_so_far.as_millis()
    );

    // After the window elapses the worker uploads the file.
    let remote = wait_remote(&op, "f2", &payload, Duration::from_secs(4));
    assert_eq!(
        remote.len(),
        payload.len(),
        "upload should land in the backend after the write_wait window elapses"
    );
    assert!(
        wait_for_drain(&fs, Duration::from_secs(4)),
        "upload should drain after write_wait window elapses"
    );
    let total = start.elapsed();
    assert!(
        total >= Duration::from_millis(800),
        "write_wait=2s capped at write_back_delay=1s → upload must take at least \
         ~1 s. Got {} ms",
        total.as_millis()
    );
}

#[test]
fn write_wait_coalesces_burst() {
    // The main behavioral claim: two write()+release() cycles
    // inside the coalescing window produce ONE task, not two.
    // The dedup mechanism is writeback_pending.insert() returning
    // false on the second cycle (path already in set from the
    // first cycle's write() pre-emptive enqueue).
    //
    // The second cycle MUST run while the first task is still
    // in flight (i.e. within the per_task_delay window), or the
    // worker will complete the first upload, remove the path
    // from writeback_pending, and the second cycle's insert()
    // correctly returns true (a fresh enqueue). With
    // write_wait=2 s capped at write_back_delay=1 s, the first
    // task is in flight for ~1 s — so the second cycle must
    // fire within that window.
    let (fs, _op) = build_fs(Duration::from_secs(2), 1024, "burst");
    let payload = vec![0xABu8; 8 * 1024];

    // Issue #680: the baseline is this filesystem's own pending
    // count, and this filesystem is brand new — a sibling test's
    // worker cannot contribute to it.
    assert_eq!(
        fs.writeback_pending_count(),
        0,
        "precondition: a fresh filesystem has no pending writeback tasks"
    );

    // First cycle: create + write + release.
    let (attr, fh) = fs.create(ROOT_INO, "f3", 0o644).expect("create");
    let baseline = fs.writeback_pending_count();
    fs.write(attr.ino, fh, 0, &payload).expect("write");
    // Poll for the worker to drain the channel into the DelayQueue
    // (the receiver increments the counter on a different tokio
    // task — there's a small scheduling-latency window after
    // `tx.send` returns). 500 ms is well under the 1 s per-task
    // delay, so observing a drained counter means the upload
    // actually completed, not that the receiver is slow.
    let after_first_write = wait_for_pending_delta(&fs, baseline, 1, Duration::from_millis(500));
    fs.release(attr.ino, fh).expect("release");
    // release() is a no-op while the path is in
    // writeback_pending (insert returns false). Give the worker
    // a moment to process the channel.
    std::thread::sleep(Duration::from_millis(50));
    let after_first_release = fs.writeback_pending_count();
    let pending_after_first_cycle = fs.__writeback_pending_len_for_test();

    assert_eq!(
        after_first_write.saturating_sub(baseline),
        1,
        "first write() should enqueue exactly one task (delta from baseline = {})",
        baseline
    );
    assert_eq!(
        after_first_release, after_first_write,
        "first release() should be a no-op (path already in writeback_pending). \
         Got after_first_write={after_first_write}, after_first_release={after_first_release}"
    );
    assert_eq!(
        pending_after_first_cycle, 1,
        "first write() should add exactly one entry to writeback_pending. \
         Got {pending_after_first_cycle}"
    );

    // Second cycle on the SAME inode (must use `open` — `create`
    // would fail with EEXIST since the file now exists). Run
    // immediately so we're well inside the 1 s coalescing
    // window. Different fh, same path → writeback_pending.insert()
    // returns false → write() and release() both no-op.
    let fh2 = fs.open(attr.ino, 1 /* O_WRONLY */).expect("open");
    fs.write(attr.ino, fh2, 0, &payload).expect("write");
    std::thread::sleep(Duration::from_millis(50));
    let after_second_write = fs.writeback_pending_count();
    fs.release(attr.ino, fh2).expect("release");
    std::thread::sleep(Duration::from_millis(50));
    let after_second_release = fs.writeback_pending_count();
    let pending_after_second_cycle = fs.__writeback_pending_len_for_test();

    assert_eq!(
        after_second_write, after_first_release,
        "second write() inside write_wait window must coalesce into the first \
         (pending stays at {after_first_release}, got {after_second_write}). \
         If this is +1, write()'s writeback_pending.insert() \
         skip-if-already-present check at src/lib.rs:5851 has regressed"
    );
    assert_eq!(
        after_second_release, after_second_write,
        "second release() should also be a no-op (got {after_second_release})"
    );
    assert_eq!(
        pending_after_second_cycle, 1,
        "second cycle must NOT add a new entry to writeback_pending. \
         Got {pending_after_second_cycle}. If this is 2, both write() (src/lib.rs:5851) \
         and release() (src/lib.rs:6457) skip-if-already-present checks have regressed"
    );

    // After the window elapses, the SINGLE coalesced upload drains.
    assert!(
        wait_for_drain(&fs, Duration::from_secs(4)),
        "single coalesced upload should drain after window elapses"
    );
}

/// Issue #680: the writeback backlog is counted **per filesystem**.
///
/// Before the fix the counter was one process-static `AtomicU64`
/// shared by every worker, so a filesystem's number included its
/// siblings' tasks — which is what made this whole target flaky
/// (and made a daemon with two mounts show one mount's backlog on
/// the other). Two filesystems, two workers, two counters: fs_b
/// must not see fs_a's task.
#[test]
fn pending_count_is_per_filesystem() {
    let (fs_a, _op_a) = build_fs(Duration::from_secs(2), 1024, "iso-a");
    let (fs_b, _op_b) = build_fs(Duration::from_secs(2), 1024, "iso-b");

    let payload = vec![0xABu8; 8 * 1024];
    let (attr, fh) = fs_a.create(ROOT_INO, "iso", 0o644).expect("create");
    fs_a.write(attr.ino, fh, 0, &payload).expect("write");
    fs_a.release(attr.ino, fh).expect("release");

    // write_wait=2 s → the task stays in flight for ~1 s, so the
    // observation window is wide.
    let a_pending = wait_for_pending_delta(&fs_a, 0, 1, Duration::from_millis(500));
    assert!(
        a_pending >= 1,
        "fs_a should have one writeback task in flight, got {a_pending}"
    );

    assert_eq!(
        fs_b.writeback_pending_count(),
        0,
        "a sibling filesystem's writeback task must not show up in this one's count"
    );

    // The process-wide view still sees the live worker's task.
    assert!(
        writeback::pending_count() >= 1,
        "the process-wide total must include the live worker's tasks"
    );
}
