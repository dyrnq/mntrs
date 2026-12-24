#![cfg(target_os = "linux")]
//! CSI protocol-level integration test — issue #739.
//!
//! # What was missing
//!
//! The repository has 26 CSI RPCs and, until now, **zero**
//! protocol-level assertions. `tests/csi/csi_integration_test.rs` and
//! `tests/csi/csi_full_integration_test.rs` used to promise RPC
//! coverage in their names and their doc comments ("Hits the
//! Unix-socket gRPC endpoint", "Runs through Identity/Controller/Node
//! gRPC calls"), but their bodies only ever asserted that the socket
//! file exists:
//!
//! ```text
//! assert!(Path::new(&socket).exists(), "CSI socket should exist");
//! ```
//!
//! Those two targets are now honest about what they check — that the
//! driver *binary* starts and keeps serving. The RPC-level
//! assertions are here.
//!
//! The reason was structural: the root crate had no `tonic` / `prost`
//! dependency, so it could not construct a CSI client at all. This
//! file is that missing layer — it speaks real gRPC to a real
//! `mntrs-csi` process over the driver's Unix socket and asserts the
//! **response bodies**, not just "the call did not error".
//!
//! It lives in the driver's own package for two reasons:
//!
//!   * `CARGO_BIN_EXE_mntrs-csi` is only set for the binaries of the
//!     package that owns the test. From here, cargo hands us the exact
//!     path of the server to spawn — the root crate had to guess it
//!     out of the target directory, and that guessing is what broke
//!     in CI before (see `tests/csi/common/mod.rs`).
//!   * The package already depends on `tonic` / `prost` and already
//!     generates the CSI types (`src/csi.rs`), so the test can build
//!     a client without a single new dependency.
//!
//! # Coverage
//!
//! | service          | RPCs | what is asserted                                     |
//! |------------------|------|------------------------------------------------------|
//! | Identity         | 3    | plugin name, the one advertised capability, probe      |
//! | Controller       | 15   | capabilities, create/delete volume, publish/unpublish, 10 × UNIMPLEMENTED |
//! | Node             | 8    | capabilities, node id, stage/unstage/publish/unpublish, volume stats, UNIMPLEMENTED |
//! | GroupController  | 4    | UNIMPLEMENTED (the service is not registered)          |
//! | SnapshotMetadata | 2    | UNIMPLEMENTED (the service is not registered)          |
//!
//! Every one of the 26 registered RPCs is called at least once, and
//! every response body is asserted.
//!
//! # Required fields (issue #771)
//!
//! The CSI spec marks a set of request fields REQUIRED and asks for
//! `INVALID_ARGUMENT` when they are missing. The driver used to accept
//! every one of them, and three csi-sanity specs had to be skipped
//! because of it. The rejection of each of those fields is pinned
//! here — the error code *and* the exact message — so a regression
//! that made the driver accept them again turns this file red.
//!
//! | RPC | REQUIRED fields it rejects |
//! |---|---|
//! | `CreateVolume` | `name`, `volume_capabilities` |
//! | `DeleteVolume` | `volume_id` |
//! | `ControllerPublishVolume` | `volume_id`, `node_id`, `volume_capability` |
//! | `ControllerUnpublishVolume` | `volume_id`, `node_id` |
//! | `NodeStageVolume` | `volume_capability` |
//! | `NodeUnstageVolume` | `volume_id` |
//! | `NodeGetVolumeStats` | `volume_id`, `volume_path` |
//!
//! The other REQUIRED fields of the implemented RPCs were already
//! rejected before issue #771 (`NodeStageVolume`'s `volume_id` and
//! `staging_target_path`, `NodePublishVolume`'s four, `NodeUnpublishVolume`'s
//! two) — their tests are the ones that were already here.
//!
//! # What it needs
//!
//! * `cargo build --package mntrs-csi` — the driver binary, spawned
//!   as a subprocess. `cargo test --package mntrs-csi` builds it
//!   itself; CI runs that step (issue #737 / #748).
//! * No k3s, no backend, no FUSE mount: the driver is only asked for
//!   the things that do not touch a backend — capabilities, volume id
//!   encoding, error codes.
//!
//! # Deliberately not covered
//!
//! Two behaviours need a *real* FUSE mount and therefore live in the
//! e2e scripts (`tests/e2e/csi/*.sh`) instead:
//!
//! * `NodeStageVolume`'s happy path (it mounts mntrs on the staging
//!   path and waits for the mountpoint to appear);
//! * `NodePublishVolume`'s ALREADY_EXISTS conflict (the first publish
//!   has to succeed — which needs a mounted staging path — before a
//!   second publish to a different target can collide).
//!
//! Everything else — including every failure path that does not need
//! a mount — is asserted here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tonic::transport::Channel;
use tonic::Code;

/// The generated CSI types, compiled by this package's own build
/// script (`build.rs`) into the package's `OUT_DIR`. The driver
/// binary includes the very same file (`src/csi.rs`), so the client
/// and the server cannot drift apart.
mod csi {
    #![allow(clippy::all)]
    tonic::include_proto!("csi.v1");
}

use csi::controller_client::ControllerClient;
use csi::group_controller_client::GroupControllerClient;
use csi::identity_client::IdentityClient;
use csi::node_client::NodeClient;
use csi::snapshot_metadata_client::SnapshotMetadataClient;
use csi::*;

// ============================================================
// Harness
// ============================================================

/// The `mntrs-csi` server binary of *this* package.
///
/// Cargo sets `CARGO_BIN_EXE_<name>` for the binaries of the package
/// that owns the test — and this test lives in the driver's own
/// package, so the path is exact. No target-directory guessing.
const CSI_BIN: &str = env!("CARGO_BIN_EXE_mntrs-csi");

/// How long to wait for the server to create its socket.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// A running `mntrs-csi` server.
///
/// The child is killed and reaped when the guard is dropped. Keeping
/// the guard alive for the whole test is the point: bind it to a
/// named variable (`let server = …`), not `let _ = …`, which would
/// drop it immediately.
struct CsiServer {
    child: Child,
    socket: PathBuf,
    log: PathBuf,
}

impl CsiServer {
    /// Path of the Unix socket the server is listening on.
    fn socket(&self) -> &Path {
        &self.socket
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
fn start_csi_server() -> CsiServer {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let stem = format!("csi-test-{}-{}", std::process::id(), n);
    let socket = std::env::temp_dir().join(format!("{stem}.sock"));
    let log = std::env::temp_dir().join(format!("{stem}.log"));
    let _ = std::fs::remove_file(&socket);

    let child = Command::new(CSI_BIN)
        .arg("--node-id=test-node")
        .arg(format!("--endpoint=unix://{}", socket.display()))
        // Never let the child inherit the test harness's stdout /
        // stderr. A process that outlives the test and holds that
        // pipe keeps the harness from ever seeing EOF — which is
        // exactly how the sibling CSI targets used to hang the run.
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
        .unwrap_or_else(|e| panic!("failed to start mntrs-csi at {CSI_BIN}: {e}"));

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
    // log, then fail — a silent "did not start" is how the sibling
    // CSI targets stayed broken for so long.
    let logged = std::fs::read_to_string(&server.log).unwrap_or_default();
    panic!("CSI server did not start within {STARTUP_TIMEOUT:?} (log: {logged:?})");
}

// ============================================================
// Helpers
// ============================================================

/// Connect to the driver's Unix socket.
///
/// tonic 0.14 has a built-in Unix-domain-socket transport: an
/// endpoint whose URI starts with `unix://` is dialed through a
/// `UdsConnector` instead of TCP, so no extra crate and no
/// `hyper-util` plumbing is needed.
async fn channel(socket: &Path) -> Channel {
    let endpoint = tonic::transport::Endpoint::from_shared(format!("unix://{}", socket.display()))
        .expect("a unix:// endpoint is always a valid endpoint");
    endpoint
        .connect()
        .await
        .expect("the driver must accept a connection on its socket")
}

/// A volume capability the driver accepts: a mount, single-node-writer.
fn capability() -> VolumeCapability {
    VolumeCapability {
        access_type: Some(volume_capability::AccessType::Mount(
            volume_capability::MountVolume {
                fs_type: "ext4".to_string(),
                mount_flags: Vec::new(),
                volume_mount_group: String::new(),
            },
        )),
        access_mode: Some(volume_capability::AccessMode {
            mode: volume_capability::access_mode::Mode::SingleNodeWriter as i32,
        }),
    }
}

/// Assert that an RPC answered `UNIMPLEMENTED` with the given message.
///
/// The message is part of the contract: the driver says *which* RPC is
/// not implemented and why ("snapshot not supported" vs "expand not
/// supported"), and the e2e scripts and the operator read those
/// strings. If somebody implements one of these RPCs (issue #247's
/// VolumeSnapshot, for example), this test fails and says so.
fn assert_unimplemented(status: &tonic::Status, expected_message: &str, rpc: &str) {
    assert_eq!(
        status.code(),
        Code::Unimplemented,
        "{rpc} must answer UNIMPLEMENTED, got {status:?}"
    );
    assert_eq!(
        status.message(),
        expected_message,
        "{rpc} must keep its error message"
    );
}

/// The storage URL a `CreateVolume` call must resolve to.
fn storage_of(volume: &Volume) -> Option<&str> {
    volume.volume_context.get("storage").map(String::as_str)
}

// ============================================================
// Identity
// ============================================================

#[tokio::test]
async fn identity_get_plugin_info_reports_the_driver_name() {
    let server = start_csi_server();
    let mut client = IdentityClient::new(channel(server.socket()).await);

    let info = client
        .get_plugin_info(GetPluginInfoRequest {})
        .await
        .expect("GetPluginInfo must succeed")
        .into_inner();

    assert_eq!(
        info.name, "csi-mntrs",
        "the plugin name is what the sidecars and the e2e scripts key off"
    );
    assert!(
        !info.vendor_version.is_empty(),
        "the plugin must report a vendor version, got {:?}",
        info.vendor_version
    );
}

#[tokio::test]
async fn identity_get_plugin_capabilities_advertises_only_the_controller_service() {
    let server = start_csi_server();
    let mut client = IdentityClient::new(channel(server.socket()).await);

    let caps = client
        .get_plugin_capabilities(GetPluginCapabilitiesRequest {})
        .await
        .expect("GetPluginCapabilities must succeed")
        .into_inner()
        .capabilities;

    assert_eq!(
        caps.len(),
        1,
        "the driver implements the controller service only, got {caps:?}"
    );
    match caps[0].r#type.as_ref() {
        Some(plugin_capability::Type::Service(service)) => assert_eq!(
            service.r#type,
            plugin_capability::service::Type::ControllerService as i32,
            "the only advertised plugin capability is CONTROLLER_SERVICE"
        ),
        other => panic!("expected a Service capability, got {other:?}"),
    }
}

#[tokio::test]
async fn identity_probe_answers_ok() {
    let server = start_csi_server();
    let mut client = IdentityClient::new(channel(server.socket()).await);

    let probe = client
        .probe(ProbeRequest {})
        .await
        .expect("Probe must succeed")
        .into_inner();

    // `ready` is a google.protobuf.BoolValue wrapper, which prost maps
    // to `Option<bool>`. The driver leaves it unset, and the CSI spec
    // says an absent value means "assume the plugin is ready" — so an
    // unset `ready` means ready, and an explicit `false` would not.
    match probe.ready {
        None => {}
        Some(ready) => assert!(ready, "Probe must not report an unready plugin"),
    }
}

// ============================================================
// Controller
// ============================================================

#[tokio::test]
async fn controller_get_capabilities_advertises_exactly_two_rpcs() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    let caps = client
        .controller_get_capabilities(ControllerGetCapabilitiesRequest {})
        .await
        .expect("ControllerGetCapabilities must succeed")
        .into_inner()
        .capabilities;

    let names: Vec<&'static str> = caps
        .iter()
        .map(|cap| match cap.r#type.as_ref() {
            Some(controller_service_capability::Type::Rpc(rpc)) => {
                if rpc.r#type == controller_service_capability::rpc::Type::CreateDeleteVolume as i32
                {
                    "CREATE_DELETE_VOLUME"
                } else if rpc.r#type
                    == controller_service_capability::rpc::Type::PublishUnpublishVolume as i32
                {
                    "PUBLISH_UNPUBLISH_VOLUME"
                } else {
                    "OTHER"
                }
            }
            _ => "NOT_AN_RPC",
        })
        .collect();

    assert_eq!(
        names,
        ["CREATE_DELETE_VOLUME", "PUBLISH_UNPUBLISH_VOLUME"],
        "the driver advertises exactly these two controller RPCs — in particular it must NOT \
         advertise expansion (issue #744)"
    );
}

#[tokio::test]
async fn create_volume_encodes_the_storage_url_into_the_volume_id() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    let response = client
        .create_volume(CreateVolumeRequest {
            name: "pvc-protocol-test".to_string(),
            capacity_range: Some(CapacityRange {
                required_bytes: 1024 * 1024,
                ..Default::default()
            }),
            parameters: HashMap::from([(
                "storage".to_string(),
                "s3://test-bucket/data".to_string(),
            )]),
            volume_capabilities: vec![capability()],
            ..Default::default()
        })
        .await
        .expect("CreateVolume must succeed")
        .into_inner();

    let volume = response.volume.expect("CreateVolume must return a volume");
    // `encode_volume_id`: ':' → "_3a", '/' → "_2f", '_' → "_5f".
    assert_eq!(
        volume.volume_id, "s3_3a_2f_2ftest-bucket_2fdata",
        "the volume id is the encoded storage URL"
    );
    assert_eq!(
        volume.capacity_bytes,
        1024 * 1024,
        "the requested capacity is echoed back"
    );
    assert_eq!(
        storage_of(&volume),
        Some("s3://test-bucket/data"),
        "the resolved storage URL is written back into the volume context (issue #741)"
    );
}

#[tokio::test]
async fn create_volume_is_idempotent_for_the_same_name_and_parameters() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    let request = || CreateVolumeRequest {
        name: "pvc-idempotent".to_string(),
        capacity_range: Some(CapacityRange {
            required_bytes: 4096,
            ..Default::default()
        }),
        parameters: HashMap::from([(
            "storage".to_string(),
            "s3://test-bucket/idempotent".to_string(),
        )]),
        volume_capabilities: vec![capability()],
        ..Default::default()
    };

    let first = client
        .create_volume(request())
        .await
        .expect("the first CreateVolume must succeed")
        .into_inner()
        .volume
        .expect("CreateVolume must return a volume");
    let second = client
        .create_volume(request())
        .await
        .expect("the second CreateVolume must succeed")
        .into_inner()
        .volume
        .expect("CreateVolume must return a volume");

    assert_eq!(
        first.volume_id, second.volume_id,
        "the same name + parameters must produce the same volume id — the kubelet retries \
         CreateVolume and must not end up with two volumes"
    );
    assert_eq!(
        first.volume_context, second.volume_context,
        "the volume context must be stable across retries"
    );
}

#[tokio::test]
async fn create_volume_falls_back_to_the_memory_backend_without_a_storage_parameter() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    let response = client
        .create_volume(CreateVolumeRequest {
            name: "pvc-no-storage".to_string(),
            parameters: HashMap::new(),
            volume_capabilities: vec![capability()],
            ..Default::default()
        })
        .await
        .expect("CreateVolume must succeed")
        .into_inner();

    let volume = response.volume.expect("CreateVolume must return a volume");
    assert_eq!(
        storage_of(&volume),
        Some("memory://pvc-no-storage"),
        "a StorageClass without a storage parameter gets an ephemeral in-memory volume"
    );
    assert_eq!(
        volume.volume_id, "memory_3a_2f_2fpvc-no-storage",
        "the fallback URL is encoded into the volume id like any other"
    );
}

#[tokio::test]
async fn create_volume_rejects_an_empty_name() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    // Issue #771: the CSI spec marks `name` REQUIRED and asks for
    // INVALID_ARGUMENT when it is missing. The driver used to accept
    // it and hand out a `memory://` volume with an empty name.
    let status = client
        .create_volume(CreateVolumeRequest {
            name: String::new(),
            volume_capabilities: vec![capability()],
            ..Default::default()
        })
        .await
        .expect_err("an empty name must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "name must not be empty");
}

#[tokio::test]
async fn create_volume_rejects_a_request_without_capabilities() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    // Issue #771: `volume_capabilities` is REQUIRED too. The driver
    // never read the list, so an empty one was accepted.
    let status = client
        .create_volume(CreateVolumeRequest {
            name: "pvc-no-capability".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("a request without capabilities must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_capabilities must be provided");
}

#[tokio::test]
async fn delete_volume_is_accepted_for_any_volume_id() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    // DeleteVolume is a deliberate no-op: the driver has no CSI
    // metadata store at all (no DB, no file, no ConfigMap, no etcd),
    // so there is nothing to delete — and it must never delete the
    // backend bucket ("S3 bucket/prefix not deleted (safe by
    // default)"). The protocol-level fact that can be asserted is
    // that the call succeeds — also for a volume that was never
    // created, because the kubelet retries it.
    let response = client
        .delete_volume(DeleteVolumeRequest {
            volume_id: "s3_3a_2f_2ftest-bucket_2fdata".to_string(),
            ..Default::default()
        })
        .await
        .expect("DeleteVolume must succeed");

    // DeleteVolumeResponse carries no fields: the success *is* the
    // assertion.
    let _ = response.into_inner();
}

#[tokio::test]
async fn delete_volume_rejects_an_empty_volume_id() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    // Issue #771: `volume_id` is REQUIRED. DeleteVolume is a no-op by
    // design — but that is not a reason to accept an empty id: the
    // spec asks for INVALID_ARGUMENT, and an empty id used to reach
    // `decode_volume_id` and produce a meaningless volume.
    let status = client
        .delete_volume(DeleteVolumeRequest {
            volume_id: String::new(),
            ..Default::default()
        })
        .await
        .expect_err("an empty volume id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_id must not be empty");
}

#[tokio::test]
async fn controller_publish_and_unpublish_volume_succeed() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    let published = client
        .controller_publish_volume(ControllerPublishVolumeRequest {
            volume_id: "s3_3a_2f_2ftest-bucket_2fdata".to_string(),
            node_id: "test-node".to_string(),
            volume_capability: Some(capability()),
            ..Default::default()
        })
        .await
        .expect("ControllerPublishVolume must succeed")
        .into_inner();

    assert!(
        published.publish_context.is_empty(),
        "the driver records the (volume, node) pair in its own map and returns no publish \
         context, got {:?}",
        published.publish_context
    );

    client
        .controller_unpublish_volume(ControllerUnpublishVolumeRequest {
            volume_id: "s3_3a_2f_2ftest-bucket_2fdata".to_string(),
            node_id: "test-node".to_string(),
            ..Default::default()
        })
        .await
        .expect("ControllerUnpublishVolume must succeed");
}

#[tokio::test]
async fn controller_publish_volume_rejects_empty_identifiers() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    // Issue #771: `volume_id`, `node_id` and `volume_capability` are
    // all REQUIRED. The driver used to accept a request that left all
    // three out and recorded the (volume, node) pair in its
    // bookkeeping map anyway.
    let base = ControllerPublishVolumeRequest {
        volume_id: "s3_3a_2f_2ftest-bucket_2fdata".to_string(),
        node_id: "test-node".to_string(),
        volume_capability: Some(capability()),
        ..Default::default()
    };

    let mut empty_id = base.clone();
    empty_id.volume_id = String::new();
    let status = client
        .controller_publish_volume(empty_id)
        .await
        .expect_err("an empty volume id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_id must not be empty");

    let mut empty_node = base.clone();
    empty_node.node_id = String::new();
    let status = client
        .controller_publish_volume(empty_node)
        .await
        .expect_err("an empty node id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "node_id must not be empty");

    let mut no_capability = base.clone();
    no_capability.volume_capability = None;
    let status = client
        .controller_publish_volume(no_capability)
        .await
        .expect_err("a missing volume capability must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_capability must be provided");
}

#[tokio::test]
async fn controller_unpublish_volume_rejects_empty_identifiers() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    // Issue #771: `volume_id` and `node_id` are REQUIRED here too.
    let base = ControllerUnpublishVolumeRequest {
        volume_id: "s3_3a_2f_2ftest-bucket_2fdata".to_string(),
        node_id: "test-node".to_string(),
        ..Default::default()
    };

    let mut empty_id = base.clone();
    empty_id.volume_id = String::new();
    let status = client
        .controller_unpublish_volume(empty_id)
        .await
        .expect_err("an empty volume id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_id must not be empty");

    let mut empty_node = base.clone();
    empty_node.node_id = String::new();
    let status = client
        .controller_unpublish_volume(empty_node)
        .await
        .expect_err("an empty node id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "node_id must not be empty");
}

#[tokio::test]
async fn the_unimplemented_controller_rpcs_answer_unimplemented() {
    let server = start_csi_server();
    let mut client = ControllerClient::new(channel(server.socket()).await);

    let status = client
        .validate_volume_capabilities(ValidateVolumeCapabilitiesRequest {
            volume_id: "v".to_string(),
            volume_capabilities: vec![capability()],
            parameters: HashMap::new(),
            ..Default::default()
        })
        .await
        .expect_err("ValidateVolumeCapabilities is not implemented");
    assert_unimplemented(
        &status,
        "validate not implemented",
        "ValidateVolumeCapabilities",
    );

    let status = client
        .list_volumes(ListVolumesRequest::default())
        .await
        .expect_err("ListVolumes is not implemented");
    assert_unimplemented(&status, "list not supported", "ListVolumes");

    let status = client
        .get_capacity(GetCapacityRequest::default())
        .await
        .expect_err("GetCapacity is not implemented");
    assert_unimplemented(&status, "get_capacity not supported", "GetCapacity");

    let status = client
        .create_snapshot(CreateSnapshotRequest {
            source_volume_id: "v".to_string(),
            name: "snap".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("CreateSnapshot is not implemented");
    assert_unimplemented(&status, "snapshot not supported", "CreateSnapshot");

    let status = client
        .delete_snapshot(DeleteSnapshotRequest {
            snapshot_id: "snap".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("DeleteSnapshot is not implemented");
    assert_unimplemented(&status, "snapshot not supported", "DeleteSnapshot");

    let status = client
        .list_snapshots(ListSnapshotsRequest::default())
        .await
        .expect_err("ListSnapshots is not implemented");
    assert_unimplemented(&status, "snapshot not supported", "ListSnapshots");

    let status = client
        .get_snapshot(GetSnapshotRequest {
            snapshot_id: "snap".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("GetSnapshot is not implemented");
    assert_unimplemented(&status, "snapshot not supported", "GetSnapshot");

    let status = client
        .controller_expand_volume(ControllerExpandVolumeRequest {
            volume_id: "v".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("ControllerExpandVolume is not implemented");
    assert_unimplemented(&status, "expand not supported", "ControllerExpandVolume");

    let status = client
        .controller_get_volume(ControllerGetVolumeRequest {
            volume_id: "v".to_string(),
        })
        .await
        .expect_err("ControllerGetVolume is not implemented");
    assert_unimplemented(&status, "get_volume not supported", "ControllerGetVolume");

    let status = client
        .controller_modify_volume(ControllerModifyVolumeRequest {
            volume_id: "v".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("ControllerModifyVolume is not implemented");
    assert_unimplemented(&status, "modify not supported", "ControllerModifyVolume");
}

// ============================================================
// Node
// ============================================================

#[tokio::test]
async fn node_get_capabilities_advertises_exactly_two_rpcs() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    let caps = client
        .node_get_capabilities(NodeGetCapabilitiesRequest {})
        .await
        .expect("NodeGetCapabilities must succeed")
        .into_inner()
        .capabilities;

    let names: Vec<&'static str> = caps
        .iter()
        .map(|cap| match cap.r#type.as_ref() {
            Some(node_service_capability::Type::Rpc(rpc)) => {
                if rpc.r#type == node_service_capability::rpc::Type::StageUnstageVolume as i32 {
                    "STAGE_UNSTAGE_VOLUME"
                } else if rpc.r#type == node_service_capability::rpc::Type::GetVolumeStats as i32 {
                    "GET_VOLUME_STATS"
                } else {
                    "OTHER"
                }
            }
            _ => "NOT_AN_RPC",
        })
        .collect();

    assert_eq!(
        names,
        ["STAGE_UNSTAGE_VOLUME", "GET_VOLUME_STATS"],
        "the driver advertises exactly these two node RPCs — in particular it must NOT advertise \
         expansion (issue #744)"
    );
}

#[tokio::test]
async fn node_get_info_reports_the_node_id() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    let info = client
        .node_get_info(NodeGetInfoRequest {})
        .await
        .expect("NodeGetInfo must succeed")
        .into_inner();

    assert_eq!(
        info.node_id, "test-node",
        "the node id is the --node-id flag; the DaemonSet passes spec.nodeName"
    );
    assert_eq!(
        info.max_volumes_per_node, 0,
        "the driver does not limit the number of volumes per node, so the field stays unset"
    );
}

#[tokio::test]
async fn node_stage_volume_rejects_empty_identifiers() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    let status = client
        .node_stage_volume(NodeStageVolumeRequest {
            volume_id: String::new(),
            staging_target_path: "/tmp/never-used".to_string(),
            volume_capability: Some(capability()),
            ..Default::default()
        })
        .await
        .expect_err("an empty volume id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_id must not be empty");

    let status = client
        .node_stage_volume(NodeStageVolumeRequest {
            volume_id: "v".to_string(),
            staging_target_path: String::new(),
            volume_capability: Some(capability()),
            ..Default::default()
        })
        .await
        .expect_err("an empty staging path must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "staging_target_path must not be empty");
}

#[tokio::test]
async fn node_stage_volume_rejects_a_volume_context_without_a_storage_key() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    // The node stage has to know *which* backend to mount. A volume
    // context without a `storage` key cannot answer that, and
    // mounting the wrong (or an empty) backend would silently serve
    // the wrong data — so the driver refuses instead.
    let status = client
        .node_stage_volume(NodeStageVolumeRequest {
            volume_id: "v".to_string(),
            staging_target_path: "/tmp/never-used".to_string(),
            volume_capability: Some(capability()),
            volume_context: HashMap::new(),
            ..Default::default()
        })
        .await
        .expect_err("a volume context without 'storage' must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume context missing 'storage' key");
}

#[tokio::test]
async fn node_stage_volume_rejects_a_missing_capability() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    // Issue #771: `volume_capability` is REQUIRED. The driver does not
    // act on the capability's contents yet, but the spec asks for
    // INVALID_ARGUMENT when it is missing.
    let status = client
        .node_stage_volume(NodeStageVolumeRequest {
            volume_id: "v".to_string(),
            staging_target_path: "/tmp/never-used".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("a missing volume capability must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_capability must be provided");
}

#[tokio::test]
async fn node_unstage_volume_is_idempotent() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    // The kubelet retries unstage, so un-staging a path that was
    // never staged must succeed: the driver only unmounts when the
    // path really is a mountpoint.
    client
        .node_unstage_volume(NodeUnstageVolumeRequest {
            volume_id: "v".to_string(),
            staging_target_path: "/tmp/never-staged".to_string(),
        })
        .await
        .expect("unstaging a path that was never staged must succeed");

    let status = client
        .node_unstage_volume(NodeUnstageVolumeRequest {
            volume_id: "v".to_string(),
            staging_target_path: String::new(),
        })
        .await
        .expect_err("an empty staging path must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "staging_target_path must not be empty");
}

#[tokio::test]
async fn node_unstage_volume_rejects_an_empty_volume_id() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    // Issue #771: `volume_id` is REQUIRED — and the check is not
    // cosmetic. The unstage cleans up the cache directory the stage
    // created, at `{MNTRS_CACHE_DIR}/{volume_id}`. An empty id made
    // that `{MNTRS_CACHE_DIR}/` and the cleanup deleted the whole
    // cache root of the node plugin, every other volume's cache
    // included.
    let status = client
        .node_unstage_volume(NodeUnstageVolumeRequest {
            volume_id: String::new(),
            staging_target_path: "/tmp/never-staged".to_string(),
        })
        .await
        .expect_err("an empty volume id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_id must not be empty");
}

#[tokio::test]
async fn node_publish_volume_rejects_bad_input() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    let base = NodePublishVolumeRequest {
        volume_id: "v".to_string(),
        staging_target_path: "/tmp/staging".to_string(),
        target_path: "/tmp/target".to_string(),
        volume_capability: Some(capability()),
        volume_context: HashMap::new(),
        ..Default::default()
    };

    let mut empty_id = base.clone();
    empty_id.volume_id = String::new();
    let status = client
        .node_publish_volume(empty_id)
        .await
        .expect_err("an empty volume id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_id must not be empty");

    let mut empty_target = base.clone();
    empty_target.target_path = String::new();
    let status = client
        .node_publish_volume(empty_target)
        .await
        .expect_err("an empty target path must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "target_path must not be empty");

    let mut empty_staging = base.clone();
    empty_staging.staging_target_path = String::new();
    let status = client
        .node_publish_volume(empty_staging)
        .await
        .expect_err("an empty staging path must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "staging_target_path must not be empty");

    let mut no_capability = base.clone();
    no_capability.volume_capability = None;
    let status = client
        .node_publish_volume(no_capability)
        .await
        .expect_err("a missing volume capability must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_capability must be provided");
}

#[tokio::test]
async fn node_publish_volume_reports_a_staging_path_that_is_not_mounted() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    // The staging path is not a mountpoint: nothing was staged, so
    // there is nothing to bind-mount onto the target.
    //
    // The CSI spec asks for FAILED_PRECONDITION here ("the volume is
    // not staged"); the driver answers INTERNAL. The behaviour is
    // pinned as it is — changing the code is a separate concern from
    // pinning it, and the kubelet treats both as a failed publish.
    let staging = tempfile::tempdir().expect("a temp dir");
    let target = tempfile::tempdir().expect("a temp dir");

    let status = client
        .node_publish_volume(NodePublishVolumeRequest {
            volume_id: "v".to_string(),
            staging_target_path: staging.path().to_string_lossy().to_string(),
            target_path: target.path().to_string_lossy().to_string(),
            volume_capability: Some(capability()),
            volume_context: HashMap::new(),
            ..Default::default()
        })
        .await
        .expect_err("publishing an unstaged volume must fail");
    assert_eq!(status.code(), Code::Internal, "{status:?}");
    assert!(
        status.message().contains("staging path not mounted"),
        "the error must say why the publish failed, got {:?}",
        status.message()
    );
}

#[tokio::test]
async fn node_unpublish_volume_is_idempotent() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    // Un-publishing a target that was never published must succeed:
    // the kubelet retries unpublish after a failed publish.
    client
        .node_unpublish_volume(NodeUnpublishVolumeRequest {
            volume_id: "v".to_string(),
            target_path: "/tmp/never-published".to_string(),
        })
        .await
        .expect("unpublishing an unknown target must succeed");

    let status = client
        .node_unpublish_volume(NodeUnpublishVolumeRequest {
            volume_id: String::new(),
            target_path: "/tmp/never-published".to_string(),
        })
        .await
        .expect_err("an empty volume id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_id must not be empty");

    let status = client
        .node_unpublish_volume(NodeUnpublishVolumeRequest {
            volume_id: "v".to_string(),
            target_path: String::new(),
        })
        .await
        .expect_err("an empty target path must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "target_path must not be empty");
}

#[tokio::test]
async fn node_get_volume_stats_reports_real_numbers() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    // A plain directory is enough here: the RPC has to answer with
    // real `statvfs` numbers, not the canned 4 KiB directory size
    // the driver used to report (Bug 14).
    let dir = tempfile::tempdir().expect("a temp dir");
    let response = client
        .node_get_volume_stats(NodeGetVolumeStatsRequest {
            volume_id: "v".to_string(),
            volume_path: dir.path().to_string_lossy().to_string(),
            ..Default::default()
        })
        .await
        .expect("NodeGetVolumeStats must succeed")
        .into_inner();

    assert_eq!(response.usage.len(), 1, "one usage entry per volume");
    let usage = &response.usage[0];
    assert_eq!(
        usage.unit,
        volume_usage::Unit::Bytes as i32,
        "the usage is reported in bytes"
    );
    assert!(usage.total > 0, "the total must not be zero, got {usage:?}");
    assert!(
        usage.available <= usage.total,
        "the available bytes cannot exceed the total, got {usage:?}"
    );
    assert!(
        usage.used <= usage.total,
        "the used bytes cannot exceed the total, got {usage:?}"
    );

    let condition = response
        .volume_condition
        .expect("the driver reports the volume condition");
    assert!(!condition.abnormal, "the volume must not be abnormal");
}

#[tokio::test]
async fn node_get_volume_stats_rejects_empty_identifiers() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    // Issue #771: `volume_id` and `volume_path` are REQUIRED. An empty
    // path used to reach the statvfs call and come back as a
    // confusing `internal` error ("statvfs(): ...") instead of the
    // INVALID_ARGUMENT the spec asks for.
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().to_string_lossy().to_string();

    let status = client
        .node_get_volume_stats(NodeGetVolumeStatsRequest {
            volume_id: String::new(),
            volume_path: path.clone(),
            ..Default::default()
        })
        .await
        .expect_err("an empty volume id must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_id must not be empty");

    let status = client
        .node_get_volume_stats(NodeGetVolumeStatsRequest {
            volume_id: "v".to_string(),
            volume_path: String::new(),
            ..Default::default()
        })
        .await
        .expect_err("an empty volume path must be rejected");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert_eq!(status.message(), "volume_path must not be empty");
}

#[tokio::test]
async fn node_get_volume_stats_reports_a_missing_path_as_an_error() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    // A path that does not exist cannot be stat'ed. The driver
    // surfaces the cause instead of returning a silent zero, so the
    // kubelet can tell "empty volume" from "volume is gone".
    let missing = format!("/tmp/mntrs-csi-missing-{}", std::process::id());
    let status = client
        .node_get_volume_stats(NodeGetVolumeStatsRequest {
            volume_id: "v".to_string(),
            volume_path: missing.clone(),
            ..Default::default()
        })
        .await
        .expect_err("a missing path must be reported as an error");
    assert_eq!(status.code(), Code::Internal, "{status:?}");
    assert!(
        status.message().contains("statvfs"),
        "the error must name the failing syscall, got {:?}",
        status.message()
    );
}

#[tokio::test]
async fn node_expand_volume_is_unimplemented() {
    let server = start_csi_server();
    let mut client = NodeClient::new(channel(server.socket()).await);

    let status = client
        .node_expand_volume(NodeExpandVolumeRequest {
            volume_id: "v".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("NodeExpandVolume is not implemented");
    assert_unimplemented(&status, "expand not supported", "NodeExpandVolume");
}

// ============================================================
// Services the driver does not register
// ============================================================

#[tokio::test]
async fn the_unregistered_services_answer_unimplemented() {
    let server = start_csi_server();

    // `csi.proto` also defines GroupController and SnapshotMetadata.
    // The driver never registers them on the server, so a call has to
    // fail with UNIMPLEMENTED — it must not hang, and it must not
    // answer with an empty success.
    let mut group = GroupControllerClient::new(channel(server.socket()).await);

    let status = group
        .group_controller_get_capabilities(GroupControllerGetCapabilitiesRequest {})
        .await
        .expect_err("the GroupController service is not registered");
    assert_eq!(status.code(), Code::Unimplemented, "{status:?}");

    let status = group
        .create_volume_group_snapshot(CreateVolumeGroupSnapshotRequest {
            name: "snap".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("the GroupController service is not registered");
    assert_eq!(status.code(), Code::Unimplemented, "{status:?}");

    let status = group
        .delete_volume_group_snapshot(DeleteVolumeGroupSnapshotRequest {
            group_snapshot_id: "snap".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("the GroupController service is not registered");
    assert_eq!(status.code(), Code::Unimplemented, "{status:?}");

    let status = group
        .get_volume_group_snapshot(GetVolumeGroupSnapshotRequest {
            group_snapshot_id: "snap".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("the GroupController service is not registered");
    assert_eq!(status.code(), Code::Unimplemented, "{status:?}");

    let mut metadata = SnapshotMetadataClient::new(channel(server.socket()).await);

    let status = metadata
        .get_metadata_allocated(GetMetadataAllocatedRequest {
            snapshot_id: "snap".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("the SnapshotMetadata service is not registered");
    assert_eq!(status.code(), Code::Unimplemented, "{status:?}");

    let status = metadata
        .get_metadata_delta(GetMetadataDeltaRequest {
            base_snapshot_id: "snap".to_string(),
            target_snapshot_id: "snap".to_string(),
            ..Default::default()
        })
        .await
        .expect_err("the SnapshotMetadata service is not registered");
    assert_eq!(status.code(), Code::Unimplemented, "{status:?}");
}
