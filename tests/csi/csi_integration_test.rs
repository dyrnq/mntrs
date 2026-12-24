#![cfg(target_os = "linux")]
#![allow(clippy::zombie_processes)]
//! CSI driver smoke test — the driver *binary* as a subprocess.
//!
//! Spawns an `mntrs-csi` subprocess and checks that it comes up on
//! its Unix-socket endpoint and stays up. The `csi/mntrs-csi`
//! sub-crate is unix-only at the crate level
//! (`[target.'cfg(not(windows))'.dependencies]`), so on Windows this
//! file isn't compiled at all.
//!
//! Build requirement: `cargo build --package mntrs-csi`
//! before running, since we spawn the compiled binary directly.
//!
//! Scope: this file asserts that the driver **starts and keeps
//! running** — that the endpoint is a Unix socket and stays one. It
//! does not speak gRPC, and the test names below say exactly that.
//!
//! Where the RPC assertions live
//! ------------------------------
//!
//! The tests that used to live here were named after CSI RPCs —
//! `test_csi_identity_get_plugin_info`, `test_csi_identity_probe`,
//! `test_csi_controller_get_capabilities`, … — while their bodies
//! only ever asserted that the socket file exists:
//!
//! ```text
//! assert!(Path::new(&socket).exists(), "CSI socket should exist");
//! ```
//!
//! Seven names promising seven RPCs, seven copies of the same one
//! assertion. Issue #739 called that out as the repository's
//! "false advertising" layer, and the protocol-level assertions now
//! live where they can actually be made:
//! `csi/mntrs-csi/tests/csi_protocol_test.rs` speaks real gRPC to a
//! real driver process over its Unix socket and asserts the response
//! bodies of all 26 CSI RPCs.
//!
//! What is left here is what only this layer can check: that the
//! *binary* starts, binds its endpoint, and survives its first
//! moments. Two tests, because there are two distinct behaviours —
//! it comes up, and it stays up.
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
//! again. All three now live in `tests/csi/common/mod.rs`.
//!
//! Issue #737 (follow-up): the binary lookup was
//! `current_exe().parent().parent()`, which assumes one specific cargo
//! output layout — it resolves to the right directory locally and to
//! the wrong one in CI, where cargo puts the test binary under
//! `target/debug/build/<pkg>/<hash>/out/`. The shared helper handles
//! every layout we have seen.

mod common;

use common::{is_socket, start_csi_server};

#[test]
fn driver_starts_and_serves_on_its_unix_socket() {
    let server = start_csi_server();

    assert!(
        server.socket().exists(),
        "CSI socket should exist: {}",
        server.socket().display()
    );
    assert!(
        is_socket(server.socket()),
        "CSI endpoint should be a Unix socket, not a plain file: {}",
        server.socket().display()
    );
}

#[test]
fn driver_keeps_running_after_startup() {
    // The server is a long-running process; make sure it is still
    // there a moment after startup rather than dying on the first
    // request.
    let server = start_csi_server();
    std::thread::sleep(std::time::Duration::from_millis(500));

    assert!(
        is_socket(server.socket()),
        "CSI endpoint should still be a Unix socket: {}",
        server.socket().display()
    );
}
