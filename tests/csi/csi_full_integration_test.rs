//! Full CSI lifecycle integration test — starts mntrs-csi binary via subprocess.
//!
//! Scope: this checks that the driver comes up on its Unix socket
//! and stays up. The protocol-level assertions for the CSI RPCs live
//! in issue #739.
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
#![cfg(target_os = "linux")]
#![allow(clippy::zombie_processes)]

mod common;

use common::start_csi_server;

#[test]
fn csi_full_lifecycle() {
    let server = start_csi_server();

    assert!(
        server.socket().exists(),
        "CSI socket should exist: {}",
        server.socket().display()
    );
}
