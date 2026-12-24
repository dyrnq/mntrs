//! Shared helpers for the CSI integration test targets.
//!
//! Both `csi_integration_test` and `csi_full_integration_test` spawn
//! the `mntrs-csi` server as a subprocess and look at its Unix-socket
//! endpoint. Two things they both need, and both of which used to be
//! broken:
//!
//!   * **Finding the binary.** `CARGO_BIN_EXE_*` is only set for the
//!     binaries of the package that owns the test, and `mntrs-csi` is a
//!     *different* package of this workspace — so cargo hands us
//!     nothing directly. The `current_exe().parent().parent()` trick
//!     that used to be used assumes one specific cargo output layout
//!     and breaks on the others (see `find_csi_binary`).
//!   * **Reaping the child.** Dropping a `Child` does not kill the
//!     process; the server used to keep running, holding the test
//!     harness's stdout pipe, and the run hung forever.
//!
//! Issue #737 is what put these targets into CI; this module is the
//! reason they can survive there.

#![allow(clippy::zombie_processes)]

use std::ffi::OsStr;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Whether `path` is a Unix domain socket.
///
/// Stronger than "the path exists": a driver that created a regular
/// file there would pass an `exists()` check and still not be
/// listening on anything.
pub fn is_socket(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_socket())
        .unwrap_or(false)
}

/// Environment variable that pins the path of the `mntrs-csi` binary.
///
/// Escape hatch for environments where neither the walk-up nor the
/// target-dir guesses can find the binary.
pub const CSI_BIN_ENV: &str = "MNTRS_CSI_BIN";

/// The binary's own name. Cargo keeps the `-` for a bin target; the
/// *unit-test* binary of the same target is spelled with `_`
/// (`mntrs_csi-<hash>`), which is a different program and must never
/// be spawned as the server.
const BIN_NAME: &str = "mntrs-csi";

/// How long to wait for the server to create its socket.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Locate the `mntrs-csi` server binary.
///
/// Cargo's output layout for a *test* binary is not stable:
///
/// ```text
/// classic : <target>/debug/deps/<test>-<hash>
/// newer   : <target>/debug/build/<pkg>/<unit-hash>/out/<test>-<hash>
/// ```
///
/// and the sibling server binary is either uplifted next to `deps/`
/// (`<target>/debug/mntrs-csi`) or lives in cargo's per-unit output
/// directory (`<target>/debug/build/mntrs-csi/<hash>/out/mntrs-csi-<hash>`).
/// A lookup that hard-codes one of those layouts passes locally and
/// fails in CI, which is exactly what happened to issue #737's first
/// attempt.
///
/// Resolution order:
///
/// 1. `$MNTRS_CSI_BIN` — explicit override.
/// 2. Walk up from `current_exe()`, looking for a sibling `mntrs-csi`.
/// 3. While walking up, look inside `<…>/build/mntrs-csi/*/out/` for
///    cargo's per-unit output directories.
/// 4. The manifest's target dir (`$CARGO_MANIFEST_DIR/target/debug`,
///    or `$CARGO_TARGET_DIR/debug`).
pub fn find_csi_binary() -> Option<PathBuf> {
    let env_bin = std::env::var_os(CSI_BIN_ENV).map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    find_csi_binary_with(env_bin.as_deref(), exe.as_deref(), &target_dir_candidates())
}

/// The pure part of [`find_csi_binary`], so the layout rules can be
/// unit-tested without mutating the process environment.
fn find_csi_binary_with(
    env_bin: Option<&Path>,
    exe: Option<&Path>,
    target_dirs: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(p) = env_bin
        && p.is_file()
    {
        return Some(p.to_path_buf());
    }

    if let Some(exe) = exe {
        let mut dir = exe.parent();
        while let Some(d) = dir {
            let sibling = d.join(BIN_NAME);
            if sibling.is_file() {
                return Some(sibling);
            }
            // cargo's per-unit output layout:
            //   <target>/debug/build/<pkg>/<unit-hash>/out/<binary>
            if d.file_name() == Some(OsStr::new("build"))
                && let Some(found) = scan_unit_output_dirs(&d.join("mntrs-csi"))
            {
                return Some(found);
            }
            dir = d.parent();
        }
    }

    for dir in target_dirs {
        let candidate = dir.join(BIN_NAME);
        if candidate.is_file() {
            return Some(candidate);
        }
        if let Some(found) = scan_unit_output_dirs(&dir.join("build").join("mntrs-csi")) {
            return Some(found);
        }
    }

    None
}

/// Scan `<…>/build/mntrs-csi/<unit-hash>/out/` for the server binary.
///
/// Only names starting with `mntrs-csi-` are accepted. `mntrs_csi-<hash>`
/// (underscores) is the *unit-test* binary of the bin target — running
/// it would start `cargo test`'s harness instead of the server, and it
/// would exit without ever creating the socket.
fn scan_unit_output_dirs(pkg_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(pkg_dir).ok()?;
    let mut found: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let out = entry.path().join("out");
        let Ok(files) = std::fs::read_dir(&out) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let Some(name) = path.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if name.starts_with(&format!("{BIN_NAME}-")) && path.is_file() {
                found = Some(path);
                break;
            }
        }
        if found.is_some() {
            break;
        }
    }
    found
}

/// Candidate target directories, most specific first.
fn target_dir_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let dir = PathBuf::from(dir);
        out.push(dir.join("debug"));
        out.push(dir);
    }
    if let Some(dir) = std::env::var_os("CARGO_MANIFEST_DIR") {
        let target = PathBuf::from(dir).join("target");
        out.push(target.join("debug"));
        out.push(target);
    }
    out.push(PathBuf::from("target").join("debug"));
    out
}

/// A running `mntrs-csi` server.
///
/// The child is killed and reaped when the guard is dropped. Keeping
/// the guard alive for the whole test is the point: bind it to a
/// named variable (`let server = …`), not `let _ = …`, which would
/// drop it immediately.
pub struct CsiServer {
    child: Child,
    socket: PathBuf,
    log: PathBuf,
}

impl CsiServer {
    /// Path of the Unix socket the server is listening on.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Whether the server process is still running.
    ///
    /// `try_wait` reaps the child if it has already exited, so this is
    /// a one-shot answer: a `false` here means the driver died instead
    /// of serving.
    ///
    /// Only the `csi_full_integration_test` target asserts on it; the
    /// attribute keeps the sibling target warning-free (CI builds
    /// with `-D warnings`).
    #[allow(dead_code)]
    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for CsiServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(&self.log);
    }
}

/// Start an `mntrs-csi` server on a socket path unique to this test.
///
/// The counter makes the path unique *within* one test binary;
/// `std::process::id()` keeps it unique *across* binaries.
pub fn start_csi_server() -> CsiServer {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let stem = format!("csi-test-{}-{}", std::process::id(), n);
    let socket = std::env::temp_dir().join(format!("{stem}.sock"));
    let log = std::env::temp_dir().join(format!("{stem}.log"));
    let _ = std::fs::remove_file(&socket);

    let csi_path = find_csi_binary().unwrap_or_else(|| {
        panic!(
            "mntrs-csi binary not found — build it first: \
             `cargo build --package mntrs-csi` (or point {CSI_BIN_ENV} at it)"
        )
    });

    let child = Command::new(&csi_path)
        .arg("--node-id=test-node")
        .arg(format!("--endpoint=unix://{}", socket.display()))
        // Never let the child inherit the test harness's stdout /
        // stderr. A process that outlives the test and holds that
        // pipe keeps the harness from ever seeing EOF — which is
        // exactly how this target used to hang the whole run.
        .stdout(Stdio::null())
        // stderr goes to a file, not a pipe: a file can never keep
        // the harness from seeing EOF, and it is still there for the
        // "server did not start" diagnostic below.
        .stderr(
            std::fs::File::create(&log)
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null()),
        )
        .spawn()
        .unwrap_or_else(|e| panic!("failed to start mntrs-csi at {:?}: {e}", csi_path));

    let server = CsiServer { child, socket, log };

    // Wait for the server to bind its socket. The socket file is the
    // server's "I am listening" signal.
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if server.socket.exists() {
            return server;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // The server never came up. Say so with whatever it managed to
    // log, then fail — a silent "did not start" is how this target
    // stayed broken for so long.
    let logged = std::fs::read_to_string(&server.log).unwrap_or_default();
    panic!("CSI server did not start within {STARTUP_TIMEOUT:?} (log: {logged:?})");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a file (and its parent directories) standing in for a
    /// compiled binary.
    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"#!/bin/sh\n").unwrap();
    }

    /// A unique scratch directory under the temp dir.
    fn scratch(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mntrs-csi-lookup-{}-{}-{}",
            std::process::id(),
            tag,
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn env_override_wins_over_everything_else() {
        let dir = scratch("env");
        let override_bin = dir.join("somewhere/mntrs-csi");
        touch(&override_bin);

        let found = find_csi_binary_with(
            Some(&override_bin),
            Some(&dir.join("target/debug/deps/test-bin")),
            &[],
        );
        assert_eq!(found.as_deref(), Some(override_bin.as_path()));
    }

    #[test]
    fn finds_sibling_binary_in_the_classic_layout() {
        let dir = scratch("classic");
        let bin = dir.join("target/debug/mntrs-csi");
        touch(&bin);

        let found =
            find_csi_binary_with(None, Some(&dir.join("target/debug/deps/csi_test-bin")), &[]);
        assert_eq!(found.as_deref(), Some(bin.as_path()));
    }

    #[test]
    fn finds_binary_in_the_per_unit_output_layout() {
        let dir = scratch("unit-out");
        let bin = dir.join("target/debug/build/mntrs-csi/abc123/out/mntrs-csi-abc123");
        touch(&bin);

        let found = find_csi_binary_with(
            None,
            Some(&dir.join("target/debug/build/mntrs/def456/out/csi_test-def456")),
            &[],
        );
        assert_eq!(found.as_deref(), Some(bin.as_path()));
    }

    #[test]
    fn ignores_the_unit_test_binary_of_the_bin_target() {
        // `mntrs_csi-<hash>` (underscores) is cargo's unit-test
        // harness for the bin target, not the server. Spawning it
        // would run the tests and exit without binding a socket.
        let dir = scratch("unit-test-bin");
        touch(&dir.join("target/debug/build/mntrs-csi/abc123/out/mntrs_csi-abc123"));

        let found = find_csi_binary_with(
            None,
            Some(&dir.join("target/debug/build/mntrs/def456/out/csi_test-def456")),
            &[],
        );
        assert_eq!(found, None, "must not pick the unit-test harness");
    }

    #[test]
    fn falls_back_to_the_target_dir() {
        let dir = scratch("target-dir");
        let bin = dir.join("mntrs-csi");
        touch(&bin);

        let found = find_csi_binary_with(None, None, std::slice::from_ref(&dir));
        assert_eq!(found.as_deref(), Some(bin.as_path()));
    }
}
