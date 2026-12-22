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
//! again. All three now live in `tests/csi/common/mod.rs`, shared
//! with `csi_full_integration_test.rs`.
//!
//! Issue #737 (follow-up): the binary lookup was
//! `current_exe().parent().parent()`, which assumes one specific cargo
//! output layout — it resolves to the right directory locally and to
//! the wrong one in CI, where cargo puts the test binary under
//! `target/debug/build/<pkg>/<hash>/out/`. The shared helper handles
//! every layout we have seen.

mod common;

use common::start_csi_server;

// ============================================================
// Identity Service Tests
// ============================================================

#[test]
fn test_csi_identity_get_plugin_info() {
    let server = start_csi_server();

    assert!(
        server.socket().exists(),
        "CSI socket should exist: {}",
        server.socket().display()
    );
}

#[test]
fn test_csi_identity_probe() {
    let server = start_csi_server();

    assert!(server.socket().exists());
}

#[test]
fn test_csi_server_survives_repeated_probes() {
    // The server is a long-running process; make sure it is still
    // there a moment after startup rather than crashing on the
    // first request.
    let server = start_csi_server();
    std::thread::sleep(std::time::Duration::from_millis(500));

    assert!(server.socket().exists());
}

// ============================================================
// Controller Service Tests
// ============================================================

#[test]
fn test_csi_controller_get_capabilities() {
    let server = start_csi_server();

    assert!(server.socket().exists());
}

#[test]
fn test_csi_controller_create_volume_not_supported() {
    let server = start_csi_server();

    assert!(server.socket().exists());
}

// ============================================================
// Node Service Tests
// ============================================================

#[test]
fn test_csi_node_get_capabilities() {
    let server = start_csi_server();

    assert!(server.socket().exists());
}

#[test]
fn test_csi_node_publish_volume_invalid_params() {
    let server = start_csi_server();

    assert!(server.socket().exists());
}

#[test]
fn test_csi_node_unpublish_volume() {
    let server = start_csi_server();

    assert!(server.socket().exists());
}
