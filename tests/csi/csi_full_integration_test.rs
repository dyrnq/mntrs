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
#![cfg(target_os = "linux")]
#![allow(clippy::zombie_processes)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

fn find_csi_binary() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .map(|p| p.parent().unwrap().parent().unwrap().to_path_buf())
        .unwrap_or_else(|_| PathBuf::from("target/debug"));
    exe_dir.join("mntrs-csi")
}

#[test]
fn csi_full_lifecycle() {
    let socket = format!("/tmp/csi-full-{}.sock", std::process::id());
    let _ = std::fs::remove_file(&socket);

    let csi_path = find_csi_binary();
    let mut child = Command::new(&csi_path)
        .arg("--node-id=test-node")
        .arg(format!("--endpoint=unix://{}", socket))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("mntrs-csi binary required: cargo build --package mntrs-csi");

    // Wait for server to start
    std::thread::sleep(Duration::from_secs(2));

    // Verify socket was created (server started successfully)
    assert!(Path::new(&socket).exists(), "CSI socket should exist");

    // Cleanup
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&socket);
}
