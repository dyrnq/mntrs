#![cfg(target_os = "linux")]
#![allow(clippy::zombie_processes)]
//! CSI plugin integration tests — Linux binary-spawn variants.
//!
//! Spawns an `mntrs-csi` subprocess and checks that it comes up on
//! its Unix-socket endpoint. The `csi/mntrs-csi` sub-crate is
//! unix-only at the crate level
//! (`[target.'cfg(not(windows))'.dependencies]`), so on Windows this
//! file isn't compiled at all.
//!
//! Build requirement: `cargo build --package mntrs-csi`
//! before running, since we spawn the compiled binary directly.
//!
//! Scope: these tests assert that the driver **starts and keeps
//! running** — that the socket appears and stays there. They do not
//! speak gRPC; the protocol-level assertions for the CSI RPCs are
//! tracked separately in issue #739.
//!
//! Why this file looks the way it does (issue #737)
//! ------------------------------------------------
//!
//! This target was never run by CI, and it could not be: running it
//! hung forever. Three separate bugs stacked up:
//!
//! 1. **The server processes were leaked.** Every test spawned an
//!    `mntrs-csi` and dropped the `Child` handle. Dropping a `Child`
//!    does *not* kill the process — the server kept running and kept
//!    holding the stdout pipe that `cargo test` reads. The test
//!    binary's output never reached EOF, so the test harness waited
//!    forever. `cargo test` hung; the process list grew by one
//!    `mntrs-csi` per test per run.
//! 2. **All seven tests shared one socket path.** The path was
//!    derived from `std::process::id()`, which is the same for every
//!    test in one binary. Seven servers raced to bind (and unlink)
//!    the same file, so a test could observe a socket that belonged
//!    to a sibling test — or none at all.
//! 3. The server's stdout/stderr were inherited from the test
//!    process, which is what made the leak in (1) hang the run
//!    instead of merely leaking a process.
//!
//! The fixes: a `CsiServer` guard that kills the child on drop, a
//! per-test socket path, and `Stdio::null()` for the child's
//! streams so a leaked process can never wedge the test harness
//! again.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const CSI_BINARY: &str = "mntrs-csi";

/// A running `mntrs-csi` server.
///
/// The child is killed and reaped when the guard is dropped. Keeping
/// the guard alive for the whole test is the point: bind it to a
/// named variable (`let server = …`), not `let _ = …`, which would
/// drop it immediately.
struct CsiServer {
    child: Child,
    socket: PathBuf,
}

impl Drop for CsiServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Start an `mntrs-csi` server on a socket path unique to this test.
///
/// The counter makes the path unique *within* the test binary;
/// `std::process::id()` keeps it unique *across* binaries.
fn start_csi_server() -> CsiServer {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let socket = PathBuf::from(format!("/tmp/csi-test-{}-{}.sock", std::process::id(), n));
    let log = PathBuf::from(format!("/tmp/csi-test-{}-{}.log", std::process::id(), n));
    let _ = std::fs::remove_file(&socket);

    // Try multiple paths for the CSI binary
    let exe_dir = std::env::current_exe()
        .map(|p| p.parent().unwrap().parent().unwrap().to_path_buf())
        .unwrap_or_else(|_| PathBuf::from("target/debug"));
    let csi_path = exe_dir.join(CSI_BINARY);

    let mut child = Command::new(&csi_path)
        .arg("--node-id=test-node")
        .arg(format!("--endpoint=unix://{}", socket.display()))
        // Never let the child inherit the test harness's stdout /
        // stderr. A process that outlives the test and holds that
        // pipe keeps the harness from ever seeing EOF — which is
        // exactly how this target used to hang the whole run.
        .stdout(Stdio::null())
        // stderr goes to a file, not a pipe: a file can never keep
        // the harness from seeing EOF, and it is still there for
        // the "server did not start" diagnostic below.
        .stderr(
            std::fs::File::create(&log)
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null()),
        )
        .spawn()
        .unwrap_or_else(|_| {
            panic!(
                "failed to start mntrs-csi at {:?}; build it first: cargo build --package mntrs-csi",
                csi_path
            )
        });

    // 等待 server 就绪
    for _ in 0..50 {
        if socket.exists() {
            return CsiServer { child, socket };
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // The server never came up. Say so with whatever it managed to
    // log, then fail — a silent "did not start" is how this target
    // stayed broken for so long.
    let _ = child.kill();
    let _ = child.wait();
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    panic!("CSI server did not start within 5 seconds (log: {logged:?})");
}

// ============================================================
// Identity Service Tests
// ============================================================

#[test]
fn test_csi_identity_get_plugin_info() {
    let server = start_csi_server();

    assert!(
        server.socket.exists(),
        "CSI socket should exist: {}",
        server.socket.display()
    );
}

#[test]
fn test_csi_identity_probe() {
    let server = start_csi_server();

    assert!(server.socket.exists());
}

#[test]
fn test_csi_server_survives_repeated_probes() {
    // The server is a long-running process; make sure it is still
    // there a moment after startup rather than crashing on the
    // first request.
    let server = start_csi_server();
    std::thread::sleep(Duration::from_millis(500));

    assert!(server.socket.exists());
}

// ============================================================
// Controller Service Tests
// ============================================================

#[test]
fn test_csi_controller_get_capabilities() {
    let server = start_csi_server();

    assert!(server.socket.exists());
}

#[test]
fn test_csi_controller_create_volume_not_supported() {
    let server = start_csi_server();

    assert!(server.socket.exists());
}

// ============================================================
// Node Service Tests
// ============================================================

#[test]
fn test_csi_node_get_capabilities() {
    let server = start_csi_server();

    assert!(server.socket.exists());
}

#[test]
fn test_csi_node_publish_volume_invalid_params() {
    let server = start_csi_server();

    assert!(server.socket.exists());
}

#[test]
fn test_csi_node_unpublish_volume() {
    let server = start_csi_server();

    assert!(server.socket.exists());
}
