#![cfg(target_os = "linux")]
#![allow(clippy::zombie_processes)]
//! CSI driver process test — the driver *binary* as a subprocess.
//!
//! Spawns `mntrs-csi` and checks that the process is still alive
//! while its Unix socket is up. The `csi/mntrs-csi` sub-crate is
//! unix-only at the crate level
//! (`[target.'cfg(not(windows))'.dependencies]`), so on Windows this
//! file isn't compiled at all.
//!
//! Build requirement: `cargo build --package mntrs-csi`
//! before running, since we spawn the compiled binary directly.
//!
//! Scope: this file asserts that the driver **process** stays alive
//! while it serves — the socket file outliving a crashed process is
//! exactly the failure an `exists()` check cannot see.
//!
//! Where the RPC assertions live
//! ------------------------------
//!
//! The test that used to live here was named `csi_full_lifecycle` and
//! promised a full RPC lifecycle, while its body only asserted that
//! the socket file exists. The protocol-level assertions now live
//! where they can actually be made:
//! `csi/mntrs-csi/tests/csi_protocol_test.rs` speaks real gRPC to a
//! real driver process over its Unix socket and asserts the response
//! bodies of all 26 CSI RPCs.
//!
//! Issue #737: the child used to inherit the test harness's stdout /
//! stderr. A child that outlives the test and holds that pipe keeps
//! the harness from ever seeing EOF, so the whole run hangs — which is
//! what kept this target out of CI. The child's streams now go to
//! /dev/null, and the socket path is unique per test binary.
//!
//! Issue #737 (follow-up): the binary lookup used to be
//! `current_exe().parent().parent()`, which assumes one specific cargo
//! output layout. It resolves to the right directory locally and to
//! the wrong one in CI, where cargo puts the test binary under
//! `target/debug/build/<pkg>/<hash>/out/`. The lookup now lives in
//! `tests/csi/common/mod.rs` and handles both layouts.

mod common;

use common::{is_socket, start_csi_server};

#[test]
fn driver_process_stays_alive_while_the_socket_is_up() {
    let mut server = start_csi_server();

    assert!(
        is_socket(server.socket()),
        "CSI endpoint should be a Unix socket: {}",
        server.socket().display()
    );
    assert!(
        server.is_running(),
        "the mntrs-csi process should still be running while it serves"
    );
}
