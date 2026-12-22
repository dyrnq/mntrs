//! Cross-platform tests for `mntrs::cmd::mount::mount_internal`.
//!
//! Issue #493: these three tests were originally in
//! `tests/platform/windows/winfsp_integration_test.rs` but
//! `mount_internal` only validates credentials eagerly on Linux —
//! on Windows it accepts `s3://bucket` without creds and the
//! `assert!(result.is_err())` fails. They were moved here with
//! `#![cfg(not(windows))]` so they run on Linux CI but don't
//! compile (and don't fail) on Windows.
//!
//! `test_generic_unmount_various_paths` stays in the WinFSP
//! integration file because `unmount_internal` behaves the same
//! on both platforms.
//!
//! Issue #737 (this target's first CI run): the file hung CI on
//! 2026-12-22 — `check (test)` reported "integration target hung:
//! mount_internal_test exceeded 300s". The hang was the test's
//! fault, and it was hiding a wrong assumption:
//!
//! * `mount_internal` is the CSI driver's mount entry point and it
//!   **blocks for the lifetime of the FUSE session** — `mount()`
//!   ends in `session.join()` (`src/cmd/mount.rs`), and
//!   `csi/mntrs-csi/src/main.rs` spawns it on a dedicated OS thread
//!   for exactly that reason.
//! * opendal resolves credentials **lazily**, so a credential-less
//!   `gs://bucket` / `hdfs://bucket` does not fail at mount time:
//!   the operator builds fine and the mount comes up. (`s3://`,
//!   `azblob://`, `oss://`, `cos://`, `obs://` and `b2://` do fail
//!   up front — missing region / endpoint / bucket id — but `gs://`
//!   and `hdfs://` have no such required field.)
//! * The old `assert!(result.is_err())` therefore only held on dev
//!   boxes, where the `--allow-other` guard in `src/cmd/mount.rs`
//!   rejects the mount before the FUSE session starts (no
//!   `user_allow_other` in /etc/fuse.conf). CI's
//!   `install-linux-deps.sh` adds that line, so on CI the mount
//!   succeeded and the test blocked forever.
//!
//! So this file now asserts the contract that actually holds:
//!
//! 1. Input `mount_internal` can reject up front is rejected with
//!    an `Err` — an unknown scheme, unreadable TLS material — and
//!    never with a panic.
//! 2. For every backend scheme the product claims to support,
//!    `mount_internal` either fails cleanly or brings the mount up;
//!    it never panics and never blocks the caller forever.
//! 3. A mount that did come up is torn down again, so the target
//!    leaves no stray FUSE mount behind.
#![cfg(not(windows))]

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long one `mount_internal` call may take before we call it a
/// hang. The operator build plus the FUSE mount takes well under a
/// second on a warm runner, so this is pure slack — it only ever
/// fires on a real hang, never on a slow mount.
const CALL_BUDGET: Duration = Duration::from_secs(20);

/// How long the teardown of a mount may take before we fall back to
/// a lazy kernel-side unmount.
const TEARDOWN_BUDGET: Duration = Duration::from_secs(20);

/// The FUSE session registry (`FUSE_SESSION`), the mount registry
/// and the mountpoint→cache-dir map are process-global, so two
/// `mount_internal` calls must not overlap. Cargo runs the tests of
/// one binary in parallel by default; this lock serializes the ones
/// that touch a mount.
static MOUNT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What a single `mount_internal` call did.
#[derive(Debug)]
enum Outcome {
    /// The call returned inside the budget.
    Returned(Result<(), String>),
    /// The call brought the mount up and is now blocked in the FUSE
    /// session join — the behaviour the CSI driver depends on. The
    /// flag says whether the teardown got rid of the mount again.
    Mounted { torn_down: bool },
    /// The call neither returned nor brought a mount up inside the
    /// budget: a genuine hang.
    Hung,
    /// The thread running the call panicked.
    Panicked(String),
}

/// Run `mount_internal` on a background thread and classify what it
/// did, without ever blocking the test for longer than
/// `CALL_BUDGET`.
///
/// `mount_internal` blocks for the lifetime of the FUSE session, so
/// calling it straight from a test thread is a hang waiting to
/// happen — that is exactly how this target hung CI (see the module
/// doc). Running it on its own thread turns "blocked forever" into
/// an outcome we can observe, assert on and clean up.
fn call_mount_internal(storage: &str, mountpoint: &str, opts: &HashMap<String, String>) -> Outcome {
    let (tx, rx) = std::sync::mpsc::channel();
    let storage = storage.to_string();
    let mountpoint_in_thread = mountpoint.to_string();
    let mountpoint = mountpoint.to_string();
    let opts = opts.clone();
    let handle = std::thread::spawn(move || {
        let result =
            mntrs::cmd::mount::mount_internal(&storage, &mountpoint_in_thread, &opts, false)
                .map_err(|e| e.to_string());
        // If the call panicked this send never happens and the
        // receiver sees a disconnected channel.
        let _ = tx.send(result);
    });

    let deadline = Instant::now() + CALL_BUDGET;
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => {
                let _ = handle.join();
                return Outcome::Returned(result);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // The thread died before it could report: it panicked.
                let payload = handle
                    .join()
                    .err()
                    .map(|p| panic_message(&*p))
                    .unwrap_or_else(|| "thread exited without a result".to_string());
                return Outcome::Panicked(payload);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if mntrs::cmd::mount::is_mount_point(&mountpoint) {
            // The mount is up and the call is blocked in the session
            // join. That is the documented CSI behaviour, not a bug.
            break;
        }
        if Instant::now() >= deadline {
            // Neither a result nor a mount: hung. Do not join — the
            // thread is stuck and joining would block the test just
            // as long. Dropping the handle detaches it; the test
            // binary exits when the test function returns.
            return Outcome::Hung;
        }
    }

    // The mount came up. Tear it down so the next call starts from a
    // clean slate, then let the mount thread notice and return.
    let torn_down = teardown(&mountpoint);
    let finished = rx.recv_timeout(TEARDOWN_BUDGET).is_ok();
    if finished {
        let _ = handle.join();
    }
    if !finished {
        return Outcome::Hung;
    }
    Outcome::Mounted { torn_down }
}

/// Tear a mount down and report whether the mount is gone afterwards.
///
/// `unmount_internal` takes the FUSE session out of the global
/// registry and unmounts it. It can block if the session does not
/// come down, so it runs on its own thread with a bounded wait; when
/// that wait expires we fall back to a lazy kernel-side unmount —
/// the same last resort the product itself uses (`src/cmd/unmount.rs`).
fn teardown(mountpoint: &str) -> bool {
    let mp = mountpoint.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = mntrs::cmd::mount::unmount_internal(&mp);
        let _ = tx.send(());
    });
    if rx.recv_timeout(TEARDOWN_BUDGET).is_err() {
        // `unmount_internal` did not come back in time — go straight
        // to the lazy unmount.
        let _ = std::process::Command::new("fusermount3")
            .arg("-u")
            .arg("-z")
            .arg(mountpoint)
            .status();
    }
    wait_until_unmounted(mountpoint, TEARDOWN_BUDGET)
}

/// Wait for the mountpoint to disappear from the mount table.
fn wait_until_unmounted(mountpoint: &str, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if !mntrs::cmd::mount::is_mount_point(mountpoint) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Render a panic payload as a string.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic payload is not a string".to_string()
    }
}

/// A fresh, empty mountpoint directory. Every call needs its own:
/// `mount_internal` refuses to reuse a path that is already mounted
/// from a different backend, so sharing one directory across the
/// scheme sweep would turn the second call into a bogus "already
/// mounted from a different backend" error.
fn scratch_mountpoint(tag: &str) -> String {
    let dir = std::env::temp_dir().join(format!("mntrs-mount-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch mountpoint");
    dir.display().to_string()
}

/// An unknown scheme must be rejected while the operator is built —
/// before anything touches the FUSE session.
#[test]
fn test_generic_mount_internal_rejects_unknown_scheme() {
    let _guard = MOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mountpoint = scratch_mountpoint("unknown-scheme");
    let opts = HashMap::new();

    match call_mount_internal("bogus://bucket", &mountpoint, &opts) {
        Outcome::Returned(Err(e)) => {
            assert!(
                e.contains("unsupported scheme"),
                "an unknown scheme must be reported as unsupported, got: {e}"
            );
        }
        Outcome::Returned(Ok(())) => panic!("an unknown scheme must not mount"),
        Outcome::Mounted { .. } => panic!("an unknown scheme must not mount"),
        Outcome::Hung => panic!("mount_internal hung on an unknown scheme"),
        Outcome::Panicked(p) => panic!("mount_internal panicked on an unknown scheme: {p}"),
    }
    let _ = std::fs::remove_dir_all(&mountpoint);
}

/// TLS material that cannot be read must be rejected before the
/// mount starts.
///
/// This one is deterministic in every environment: the CA bundle /
/// client certificate is read while the HTTP client is built, which
/// happens before the S3 builder is finalized (and therefore before
/// the "region is missing" check that depends on the ambient AWS
/// environment).
#[test]
fn test_generic_mount_tls_options() {
    let _guard = MOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mountpoint = scratch_mountpoint("tls");

    // With cacert that doesn't exist — should fail
    let opts = HashMap::from([("cacert".to_string(), "/nonexistent/ca.pem".to_string())]);
    match call_mount_internal("s3://bucket", &mountpoint, &opts) {
        Outcome::Returned(Err(e)) => {
            assert!(
                e.contains("cacert"),
                "unexpected error for a bad cacert: {e}"
            );
        }
        Outcome::Returned(Ok(())) => panic!("a nonexistent cacert must not mount"),
        Outcome::Mounted { .. } => panic!("a nonexistent cacert must not mount"),
        Outcome::Hung => panic!("mount_internal hung on a nonexistent cacert"),
        Outcome::Panicked(p) => panic!("mount_internal panicked on a nonexistent cacert: {p}"),
    }

    // With cert that doesn't exist
    let opts = HashMap::from([
        ("cert".to_string(), "/nonexistent/cert.pem".to_string()),
        ("key".to_string(), "/nonexistent/key.pem".to_string()),
    ]);
    match call_mount_internal("s3://bucket", &mountpoint, &opts) {
        Outcome::Returned(Err(e)) => {
            assert!(e.contains("cert"), "unexpected error for a bad cert: {e}");
        }
        Outcome::Returned(Ok(())) => panic!("a nonexistent cert must not mount"),
        Outcome::Mounted { .. } => panic!("a nonexistent cert must not mount"),
        Outcome::Hung => panic!("mount_internal hung on a nonexistent cert"),
        Outcome::Panicked(p) => panic!("mount_internal panicked on a nonexistent cert: {p}"),
    }

    let _ = std::fs::remove_dir_all(&mountpoint);
}

/// Every scheme the product claims to support must be wired up, and
/// `mount_internal` must come back (or mount) instead of hanging.
///
/// A scheme that is wired up may still fail — no credentials, no
/// region, no endpoint — and that is a legitimate outcome. What is
/// *not* legitimate is the "unsupported scheme" error, a panic, or a
/// call that never returns.
#[test]
fn test_generic_mount_internal_schemes() {
    let _guard = MOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    for scheme in &["s3", "gs", "azblob", "oss", "cos", "obs", "b2", "hdfs"] {
        let mountpoint = scratch_mountpoint(scheme);
        let opts = HashMap::new();

        match call_mount_internal(&format!("{scheme}://bucket"), &mountpoint, &opts) {
            Outcome::Returned(Ok(())) => {}
            Outcome::Returned(Err(e)) => {
                assert!(
                    !e.contains("unsupported scheme"),
                    "{scheme}:// is not wired up: {e}"
                );
            }
            Outcome::Mounted { torn_down } => {
                assert!(
                    torn_down,
                    "{scheme}:// mounted, but the teardown left the mount behind"
                );
            }
            Outcome::Hung => panic!("mount_internal hung for {scheme}://"),
            Outcome::Panicked(p) => panic!("mount_internal panicked for {scheme}://: {p}"),
        }

        let _ = std::fs::remove_dir_all(&mountpoint);
    }
}

/// The VFS params must not change the outcome of the call: whether a
/// mount can start is decided by the operator build, and the params
/// are applied on top of it.
///
/// Note that `mount_internal` takes the VFS knobs from its own
/// arguments — it ignores the `vfs_*` keys in `opts` (the CSI driver
/// passes them through `mntrs mount`'s CLI instead). This test is
/// therefore a smoke test: a pile of options must not make the call
/// misbehave.
#[test]
fn test_generic_mount_vfs_params() {
    let _guard = MOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mountpoint = scratch_mountpoint("vfs-params");

    // Various VFS params passed as --opt
    let opts = HashMap::from([
        ("dir_cache_time".to_string(), "30".to_string()),
        ("attr_timeout".to_string(), "5".to_string()),
        ("vfs_cache_max_size".to_string(), "2048".to_string()),
        ("vfs_write_back".to_string(), "10".to_string()),
        ("vfs_read_ahead".to_string(), "262144".to_string()),
        ("read_only".to_string(), "true".to_string()),
    ]);
    match call_mount_internal("s3://bucket", &mountpoint, &opts) {
        Outcome::Returned(Ok(())) => {}
        Outcome::Returned(Err(e)) => {
            assert!(
                !e.contains("unsupported scheme"),
                "s3:// is not wired up: {e}"
            );
        }
        Outcome::Mounted { torn_down } => {
            assert!(
                torn_down,
                "s3:// mounted, but the teardown left the mount behind"
            );
        }
        Outcome::Hung => panic!("mount_internal hung with vfs params"),
        Outcome::Panicked(p) => panic!("mount_internal panicked with vfs params: {p}"),
    }

    let _ = std::fs::remove_dir_all(&mountpoint);
}
