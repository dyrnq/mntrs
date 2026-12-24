//! mntrs CSI plugin — Kubernetes CSI driver for cloud storage mounts.

#![allow(clippy::all)]

#[cfg(not(windows))]
use mntrs::cmd::mount::{mount_internal, pending_writebacks, unmount_internal};
use std::collections::HashMap;
use std::sync::Mutex;

use clap::Parser;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

mod csi;

// Manifest ↔ driver key-set drift guard (issue #743). Kept in its own
// file so it does not collide with the tests in `mod tests`.
#[cfg(test)]
mod manifest_keys_test;

// ============================================================
// ControllerPublishVolume bookkeeping (issue #41)
// ============================================================

/// Process-wide bookkeeping for ControllerPublishVolume
/// calls. Maps `volume_id → Vec<node_id>`. A subsequent
/// `ControllerGetVolume` would expose this; for now it's
/// an in-memory log of who has published what, useful
/// for ops debugging. The Mutex is fine: publish /
/// unpublish are infrequent (kubelet events) and the
/// critical section is < 100 ns.
static CONTROLLER_PUBLISHES: std::sync::LazyLock<Mutex<HashMap<String, Vec<String>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

// ============================================================
// VolumeID Encoding — bucket:prefix → volume_id
// ============================================================

/// Encode a storage URL into a K8s volume ID.
/// Uses `_XX` hex escaping for `:`, `/`, and `_` so the encoding
/// is fully reversible and never ambiguous (unlike the old `-`
/// replacement which collapsed `://`, `/`, `:` and `-` all to `-`).
fn encode_volume_id(storage_url: &str) -> String {
    let mut out = String::with_capacity(storage_url.len());
    for c in storage_url.chars() {
        match c {
            ':' => out.push_str("_3a"),
            '/' => out.push_str("_2f"),
            '_' => out.push_str("_5f"),
            _ => out.push(c),
        }
    }
    out
}

/// Decode a volume ID back to a storage URL (exact inverse of encode).
fn decode_volume_id(volume_id: &str) -> String {
    let mut bytes = Vec::new();
    let mut chars = volume_id.chars();
    while let Some(c) = chars.next() {
        if c == '_' {
            let hex: String = chars.by_ref().take(2).collect();
            if hex.len() == 2 {
                if let Ok(b) = u8::from_str_radix(&hex, 16) {
                    bytes.push(b);
                    continue;
                }
            }
            // Malformed or incomplete escape — pass through literally
            bytes.push(b'_');
            bytes.extend_from_slice(hex.as_bytes());
        } else {
            let mut buf = [0u8; 4];
            let s = c.encode_utf8(&mut buf);
            bytes.extend_from_slice(s.as_bytes());
        }
    }
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

// ============================================================
// StorageClass parameter resolution (issue #741)
// ============================================================

/// StorageClass / volume-context parameters that may carry the backend
/// URL, in lookup priority order.
///
/// `create_volume` and `parse_volume_context` MUST agree on this list.
/// Before issue #741 they did not: `create_volume` only knew `storage`
/// and `storageUrl`, while `parse_volume_context` additionally claimed
/// to understand `storage-url`. A StorageClass using `storage-url`
/// therefore fell back to `memory://<name>` in the controller stage —
/// and because `create_volume` wrote that fallback back into the
/// volume context under the `storage` key, the node stage mounted the
/// empty in-memory backend too. The volume looked healthy and lost
/// every byte on pod restart.
const STORAGE_KEYS: &[&str] = &["storage", "storageUrl", "storage-url"];

/// StorageClass parameter holding a fixed key prefix. Joined between
/// the backend URL and the per-PVC path pattern.
const PREFIX_KEY: &str = "prefix";

/// Alias for [`PREFIX_KEY`] — joined the same way. `prefix` wins when
/// both are present.
const PATH_KEY: &str = "path";

/// StorageClass parameter holding the per-PVC path pattern.
const PATH_PATTERN_KEY: &str = "pathPattern";

/// PVC identity parameters, injected into the StorageClass parameters
/// by the external-provisioner.
const PVC_NAME_KEY: &str = "csi.storage.k8s.io/pvc/name";
const PVC_NAMESPACE_KEY: &str = "csi.storage.k8s.io/pvc/namespace";

/// Find the backend URL in a parameter map, honouring [`STORAGE_KEYS`]
/// priority. Returns the matched key and its value, or `None` when no
/// storage key is present (or every one of them is empty).
fn find_storage_key(params: &HashMap<String, String>) -> Option<(&'static str, String)> {
    STORAGE_KEYS.iter().find_map(|key| {
        params
            .get(*key)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(|v| (*key, v.to_string()))
    })
}

/// Join a base URL with a sub-path, collapsing the slash between them.
fn join_url(base: &str, suffix: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        suffix.trim_start_matches('/')
    )
}

/// The PVC identity that path patterns are expanded against.
fn pvc_identity(params: &HashMap<String, String>, fallback_name: &str) -> (String, String) {
    let name = params
        .get(PVC_NAME_KEY)
        .cloned()
        .unwrap_or_else(|| fallback_name.to_string());
    let ns = params
        .get(PVC_NAMESPACE_KEY)
        .cloned()
        .unwrap_or_else(|| "default".to_string());
    (name, ns)
}

/// The prefix to join, if any. `prefix` wins over the `path` alias.
fn prefix_of(params: &HashMap<String, String>) -> Option<String> {
    params
        .get(PREFIX_KEY)
        .or_else(|| params.get(PATH_KEY))
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string())
}

/// The path component of a storage URL — everything after the scheme
/// and the authority, without a trailing slash.
fn url_path(url: &str) -> &str {
    match url.find("://") {
        Some(i) => match url[i + 3..].find('/') {
            Some(j) => url[i + 4 + j..].trim_end_matches('/'),
            None => "",
        },
        None => url.trim_start_matches('/').trim_end_matches('/'),
    }
}

/// Whether the path of `url` contains `segment` as a whole path
/// component sequence.
fn url_path_contains(url: &str, segment: &str) -> bool {
    let segment = segment.trim_matches('/');
    if segment.is_empty() {
        return true;
    }
    let path = url_path(url);
    path == segment
        || path.starts_with(&format!("{segment}/"))
        || path.contains(&format!("/{segment}/"))
        || path.ends_with(&format!("/{segment}"))
}

/// Whether the path of `url` ends with `segment`.
fn url_path_ends_with(url: &str, segment: &str) -> bool {
    let segment = segment.trim_matches('/');
    if segment.is_empty() {
        return true;
    }
    url_path(url).ends_with(segment)
}

/// Whether `s` carries a `${.PVC.*}` placeholder.
fn has_pvc_placeholder(s: &str) -> bool {
    s.contains("${.PVC.")
}

/// Where a parameter map came from. It decides whether the `storage`
/// key is a raw base URL or an already-resolved one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamSource {
    /// Raw StorageClass parameters — the controller stage. `storage`
    /// is the base URL and the prefix / path pattern still have to be
    /// joined onto it.
    StorageClass,
    /// A volume context — the node stage. `create_volume` wrote the
    /// fully resolved URL there, so it is used verbatim.
    VolumeContext,
}

/// Warn when a prefix / path pattern sits next to an already-resolved
/// `storage` URL but is not part of it. That parameter was dropped,
/// which is exactly the silent failure issue #741 is about.
fn warn_if_unresolved(params: &HashMap<String, String>, base: &str, pvc_name: &str, pvc_ns: &str) {
    let known_identity = !pvc_name.is_empty();
    if let Some(p) = prefix_of(params) {
        if known_identity || !has_pvc_placeholder(&p) {
            let expanded = expand_path_pattern(&p, pvc_name, pvc_ns);
            if !url_path_contains(base, &expanded) {
                tracing::warn!(
                    storage = %base,
                    prefix = %p,
                    "volume context carries an authoritative 'storage' URL that does not \
                     include the prefix — the prefix is ignored; encode it in the \
                     storage URL path, or use 'storage-url' instead of 'storage'"
                );
            }
        }
    }
    if let Some(pattern) = params
        .get(PATH_PATTERN_KEY)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        if known_identity || !has_pvc_placeholder(pattern) {
            let expanded = expand_path_pattern(pattern, pvc_name, pvc_ns);
            if !url_path_ends_with(base, &expanded) {
                tracing::warn!(
                    storage = %base,
                    path_pattern = %pattern,
                    "volume context carries an authoritative 'storage' URL that does not \
                     include the path pattern — the path pattern is ignored"
                );
            }
        }
    }
}

/// Resolve the backend URL of a volume from its parameter map.
///
/// `Ok(None)` means "no storage key at all" — the caller decides what
/// that means (CreateVolume falls back to `memory://`, NodeStageVolume
/// rejects it).
///
/// # Rules (issue #741)
///
/// * In a **volume context**, `storage` is **authoritative**:
///   `create_volume` wrote the fully resolved URL (backend + prefix +
///   path pattern) there, so it is used verbatim. This is what keeps
///   volumes provisioned by older driver versions byte-identical —
///   their `prefix` keeps being ignored instead of silently
///   relocating live data to a new key prefix underneath the running
///   pod.
/// * Everywhere else the URL is **unresolved**: the prefix and the
///   path pattern are joined onto it, in that order.
///
/// A `prefix` or `pathPattern` sitting next to an authoritative
/// `storage` but not part of the resolved URL is reported as a
/// warning — that parameter was dropped.
fn resolve_storage_url(
    params: &HashMap<String, String>,
    source: ParamSource,
    pvc_name: &str,
    pvc_ns: &str,
) -> Result<Option<String>, Status> {
    let Some((key, base)) = find_storage_key(params) else {
        return Ok(None);
    };

    if source == ParamSource::VolumeContext && key == "storage" {
        warn_if_unresolved(params, &base, pvc_name, pvc_ns);
        return Ok(Some(base));
    }

    let prefix = prefix_of(params);
    let pattern = params
        .get(PATH_PATTERN_KEY)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string());

    // A placeholder can only be expanded when we know the PVC
    // identity. Guessing would silently produce a wrong key path.
    for (label, value) in [("prefix", &prefix), ("pathPattern", &pattern)] {
        if let Some(v) = value {
            if has_pvc_placeholder(v) && pvc_name.is_empty() {
                return Err(Status::invalid_argument(format!(
                    "{label} '{v}' needs the PVC identity parameters \
                     ('{PVC_NAME_KEY}' / '{PVC_NAMESPACE_KEY}')"
                )));
            }
        }
    }

    // Append the prefix, then the path pattern.
    let mut url = base;
    let mut joined = false;
    if let Some(p) = &prefix {
        url = join_url(&url, &expand_path_pattern(p, pvc_name, pvc_ns));
        joined = true;
    }
    if let Some(pattern) = &pattern {
        url = join_url(&url, &expand_path_pattern(pattern, pvc_name, pvc_ns));
        joined = true;
    }
    if joined {
        // Drop a trailing slash so the resolved URL — and therefore
        // the volume id — doesn't depend on whether the user wrote
        // `data/2026` or `data/2026/`.
        url = url.trim_end_matches('/').to_string();
    }
    Ok(Some(url))
}

// ============================================================
// gRPC Logging Interceptor
// ============================================================

// gRPC logging: each service method already has tracing::info! at entry

use csi::*;

// ============================================================
// Advertised capabilities (issue #744)
// ============================================================

/// The controller service capabilities, spelled the way the CSI
/// enum spells them.
///
/// The protobuf message carries the capability as an `i32`, so a
/// `Debug` print of the response shows numbers (`Type: Some(Rpc(Rpc
/// { r#type: 1 }))`). The *names* are what the sidecars read and
/// what an operator needs to see — and they are what the e2e
/// scripts grep for when they assert that the driver does not
/// advertise expansion.
fn controller_capability_names(caps: &[ControllerServiceCapability]) -> Vec<String> {
    caps.iter()
        .filter_map(|c| c.r#type.as_ref())
        .filter_map(|t| match t {
            controller_service_capability::Type::Rpc(rpc) => Some(rpc.r#type),
        })
        .map(
            |v| match controller_service_capability::rpc::Type::try_from(v) {
                Ok(t) => format!("{t:?}"),
                Err(_) => format!("Unknown({v})"),
            },
        )
        .collect()
}

/// The node service capabilities, spelled the way the CSI enum
/// spells them. See [`controller_capability_names`].
fn node_capability_names(caps: &[NodeServiceCapability]) -> Vec<String> {
    caps.iter()
        .filter_map(|c| c.r#type.as_ref())
        .filter_map(|t| match t {
            node_service_capability::Type::Rpc(rpc) => Some(rpc.r#type),
        })
        .map(|v| match node_service_capability::rpc::Type::try_from(v) {
            Ok(t) => format!("{t:?}"),
            Err(_) => format!("Unknown({v})"),
        })
        .collect()
}

// ============================================================
// Identity Service
// ============================================================

#[derive(Debug, Default)]
pub struct IdentityService;

#[tonic::async_trait]
impl identity_server::Identity for IdentityService {
    async fn get_plugin_info(
        &self,
        _request: Request<GetPluginInfoRequest>,
    ) -> Result<Response<GetPluginInfoResponse>, Status> {
        Ok(Response::new(GetPluginInfoResponse {
            name: "csi-mntrs".to_string(),
            vendor_version: env!("CARGO_PKG_VERSION").to_string(),
            ..Default::default()
        }))
    }

    async fn get_plugin_capabilities(
        &self,
        _request: Request<GetPluginCapabilitiesRequest>,
    ) -> Result<Response<GetPluginCapabilitiesResponse>, Status> {
        Ok(Response::new(GetPluginCapabilitiesResponse {
            capabilities: vec![PluginCapability {
                r#type: Some(plugin_capability::Type::Service(
                    plugin_capability::Service {
                        r#type: plugin_capability::service::Type::ControllerService as i32,
                    },
                )),
            }],
        }))
    }

    async fn probe(
        &self,
        _request: Request<ProbeRequest>,
    ) -> Result<Response<ProbeResponse>, Status> {
        // Verify mntrs binary is available and functional
        // Just checking the binary exists is enough for a basic health probe
        let mntrs_path = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        tracing::debug!("health probe: binary={}", mntrs_path);
        Ok(Response::new(ProbeResponse::default()))
    }
}

// ============================================================
// Controller Service
// ============================================================

#[derive(Debug, Default)]
pub struct ControllerService;

#[tonic::async_trait]
impl controller_server::Controller for ControllerService {
    async fn create_volume(
        &self,
        request: Request<CreateVolumeRequest>,
    ) -> Result<Response<CreateVolumeResponse>, Status> {
        let req = request.into_inner();

        // Issue #771: the CSI spec marks `name` and
        // `volume_capabilities` REQUIRED and asks for INVALID_ARGUMENT
        // when they are missing. The driver used to accept both — an
        // empty name became a `memory://` volume and an empty
        // capability list was never looked at. csi-sanity has the two
        // matching specs; they were skipped because of this.
        //
        // The checks come before the destructure below: it moves
        // `capacity_range` and `parameters` out of `req`, so the
        // capability check has to read `req` first.
        if req.name.is_empty() {
            return Err(Status::invalid_argument("name must not be empty"));
        }
        if req.volume_capabilities.is_empty() {
            return Err(Status::invalid_argument(
                "volume_capabilities must be provided",
            ));
        }

        let name = req.name;
        let capacity = req.capacity_range.map(|r| r.required_bytes).unwrap_or(0);
        let params = req.parameters;

        let pvc_name = params
            .get("csi.storage.k8s.io/pvc/name")
            .cloned()
            .unwrap_or_else(|| name.clone());
        let pvc_ns = params
            .get("csi.storage.k8s.io/pvc/namespace")
            .cloned()
            .unwrap_or_else(|| "default".to_string());

        // Issue #741: resolve the backend URL through the shared
        // resolver so the controller stage and the node stage can
        // never disagree about which parameter wins. Before this,
        // `storage-url` was understood here but *not* in
        // `parse_volume_context`, and a StorageClass using it fell
        // back to `memory://<name>` — silently.
        let storage_url =
            match resolve_storage_url(&params, ParamSource::StorageClass, &pvc_name, &pvc_ns)? {
                Some(url) => url,
                None => {
                    // No storage parameter at all — fall back to the
                    // in-memory backend (documented behaviour, issue
                    // #743). Warn, because a StorageClass that carries a
                    // storage parameter under a name we don't recognise
                    // lands here too and gets an ephemeral volume.
                    tracing::warn!(
                        volume = %name,
                        "no storage parameter found — falling back to memory://"
                    );
                    format!("memory://{}", name)
                }
            };

        let volume_id = encode_volume_id(&storage_url);
        let mut ctx = params.clone();
        // The resolved URL goes back into the context under
        // `storage`, so the node stage mounts exactly what the
        // controller stage decided (and treats it as authoritative).
        ctx.insert("storage".to_string(), storage_url.clone());

        tracing::info!(volume_id, storage=%storage_url, capacity, pvc=%pvc_name, ns=%pvc_ns, "create_volume");

        Ok(Response::new(CreateVolumeResponse {
            volume: Some(Volume {
                volume_id: volume_id.clone(),
                capacity_bytes: capacity as i64,
                volume_context: ctx,
                ..Default::default()
            }),
        }))
    }

    async fn delete_volume(
        &self,
        request: Request<DeleteVolumeRequest>,
    ) -> Result<Response<DeleteVolumeResponse>, Status> {
        let volume_id = request.into_inner().volume_id;

        // Issue #771: `volume_id` is REQUIRED. DeleteVolume is a no-op
        // by design (it never deletes the bucket), but that is not a
        // reason to accept an empty id — the spec asks for
        // INVALID_ARGUMENT, and csi-sanity says so.
        if volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id must not be empty"));
        }

        let storage_url = decode_volume_id(&volume_id);
        tracing::info!(volume_id, storage=%storage_url, "delete_volume — S3 bucket/prefix not deleted (safe by default)");
        // Never delete the actual S3 bucket — only remove CSI metadata
        Ok(Response::new(DeleteVolumeResponse::default()))
    }

    async fn controller_publish_volume(
        &self,
        request: Request<ControllerPublishVolumeRequest>,
    ) -> Result<Response<ControllerPublishVolumeResponse>, Status> {
        // Issue #41: basic RWO support. The pre-fix
        // code returned Unimplemented, which made
        // the kubelet log a warning and fall back
        // to a "stage-only" path that worked for
        // RWX but could not enforce single-writer
        // for RWO. We now return success and
        // record the (volume_id → node_id) mapping
        // in a process-wide state map. For a
        // second publish on the same volume from
        // a different node, the kubelet (with
        // --strict-topology) would get the conflict
        // from its own scheduling layer; without
        // --strict-topology we return success and
        // let the operator decide via the
        // access_mode declared in the storage
        // class.
        //
        // Note: mntrs does not enforce RWO at the
        // mount layer. The FUSE mount on each node
        // has its own cache + writeback queue, and
        // concurrent writes from multiple nodes
        // would race at the backend (last-writer-wins
        // on the remote object). This matches the
        // pre-fix behaviour — adding real RWO
        // enforcement would require a distributed
        // lock (etcd / Redis), which is out of scope
        // for a stateless CSI driver. Documented in
        // the storage class as "best-effort RWO".
        let req = request.into_inner();
        let volume_id = req.volume_id;
        let node_id = req.node_id;

        // Issue #771: `volume_id`, `node_id` and `volume_capability`
        // are REQUIRED. The checks come before the bookkeeping write
        // below: a rejected publish must not leave a (volume, node)
        // pair in the map.
        if volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id must not be empty"));
        }
        if node_id.is_empty() {
            return Err(Status::invalid_argument("node_id must not be empty"));
        }
        if req.volume_capability.is_none() {
            return Err(Status::invalid_argument(
                "volume_capability must be provided",
            ));
        }

        // Lightweight bookkeeping: log + record
        // the (volume, node) pair. A subsequent
        // ControllerGetVolume would expose this
        // map; left for a future PR.
        tracing::info!(volume_id, node_id, "controller_publish_volume");
        CONTROLLER_PUBLISHES
            .lock()
            .unwrap()
            .entry(volume_id.clone())
            .or_default()
            .push(node_id.clone());
        Ok(Response::new(ControllerPublishVolumeResponse {
            publish_context: HashMap::new(),
        }))
    }

    async fn controller_unpublish_volume(
        &self,
        request: Request<ControllerUnpublishVolumeRequest>,
    ) -> Result<Response<ControllerUnpublishVolumeResponse>, Status> {
        // Issue #41: counterpart to the publish
        // handler. Removes the (volume_id, node_id)
        // pair from the bookkeeping map. Idempotent:
        // unpublishing a volume that was never
        // published is a no-op.
        let req = request.into_inner();
        let volume_id = req.volume_id;
        let node_id = req.node_id;

        // Issue #771: `volume_id` and `node_id` are REQUIRED. The
        // checks come before the map update below, so a rejected
        // unpublish does not touch the bookkeeping.
        if volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id must not be empty"));
        }
        if node_id.is_empty() {
            return Err(Status::invalid_argument("node_id must not be empty"));
        }

        tracing::info!(volume_id, node_id, "controller_unpublish_volume");
        CONTROLLER_PUBLISHES
            .lock()
            .unwrap()
            .entry(volume_id)
            .and_modify(|nodes| nodes.retain(|n| n != &node_id));
        Ok(Response::new(ControllerUnpublishVolumeResponse::default()))
    }

    async fn validate_volume_capabilities(
        &self,
        _request: Request<ValidateVolumeCapabilitiesRequest>,
    ) -> Result<Response<ValidateVolumeCapabilitiesResponse>, Status> {
        Err(Status::unimplemented("validate not implemented"))
    }

    async fn list_volumes(
        &self,
        _request: Request<ListVolumesRequest>,
    ) -> Result<Response<ListVolumesResponse>, Status> {
        Err(Status::unimplemented("list not supported"))
    }

    async fn get_capacity(
        &self,
        _request: Request<GetCapacityRequest>,
    ) -> Result<Response<GetCapacityResponse>, Status> {
        Err(Status::unimplemented("get_capacity not supported"))
    }

    async fn controller_get_capabilities(
        &self,
        _request: Request<ControllerGetCapabilitiesRequest>,
    ) -> Result<Response<ControllerGetCapabilitiesResponse>, Status> {
        let capabilities = vec![
            ControllerServiceCapability {
                r#type: Some(controller_service_capability::Type::Rpc(
                    controller_service_capability::Rpc {
                        r#type: controller_service_capability::rpc::Type::CreateDeleteVolume as i32,
                    },
                )),
            },
            ControllerServiceCapability {
                r#type: Some(controller_service_capability::Type::Rpc(
                    controller_service_capability::Rpc {
                        r#type: controller_service_capability::rpc::Type::PublishUnpublishVolume
                            as i32,
                    },
                )),
            },
        ];
        // The sidecars ask for the capabilities once at startup, so
        // this line is the driver's own answer to
        // ControllerGetCapabilities. It is what the e2e scripts read
        // to assert that the driver does not advertise expansion
        // (issue #744) — a capability assertion on the driver, not on
        // a StorageClass field the user wrote.
        tracing::info!(
            capabilities = ?controller_capability_names(&capabilities),
            "csi: advertising controller service capabilities"
        );
        Ok(Response::new(ControllerGetCapabilitiesResponse {
            capabilities,
        }))
    }

    async fn create_snapshot(
        &self,
        _request: Request<CreateSnapshotRequest>,
    ) -> Result<Response<CreateSnapshotResponse>, Status> {
        Err(Status::unimplemented("snapshot not supported"))
    }

    async fn delete_snapshot(
        &self,
        _request: Request<DeleteSnapshotRequest>,
    ) -> Result<Response<DeleteSnapshotResponse>, Status> {
        Err(Status::unimplemented("snapshot not supported"))
    }

    async fn list_snapshots(
        &self,
        _request: Request<ListSnapshotsRequest>,
    ) -> Result<Response<ListSnapshotsResponse>, Status> {
        Err(Status::unimplemented("snapshot not supported"))
    }

    async fn get_snapshot(
        &self,
        _request: Request<GetSnapshotRequest>,
    ) -> Result<Response<GetSnapshotResponse>, Status> {
        Err(Status::unimplemented("snapshot not supported"))
    }

    async fn controller_expand_volume(
        &self,
        _request: Request<ControllerExpandVolumeRequest>,
    ) -> Result<Response<ControllerExpandVolumeResponse>, Status> {
        Err(Status::unimplemented("expand not supported"))
    }

    async fn controller_get_volume(
        &self,
        _request: Request<ControllerGetVolumeRequest>,
    ) -> Result<Response<ControllerGetVolumeResponse>, Status> {
        Err(Status::unimplemented("get_volume not supported"))
    }

    async fn controller_modify_volume(
        &self,
        _request: Request<ControllerModifyVolumeRequest>,
    ) -> Result<Response<ControllerModifyVolumeResponse>, Status> {
        Err(Status::unimplemented("modify not supported"))
    }
}

// ============================================================
// Node Service
// ============================================================

/// One published target path of a CSI volume on this node.
///
/// This is the driver's own record of what it published: "this
/// target path holds a bind mount of this volume". Tracked in
/// `NodeService.mounts` so `node_publish_volume` can tell *whose*
/// mount sits at a target path — the kernel's mount table can only
/// say that *something* is mounted there.
///
/// The table is keyed by the **target path**, not by the volume id
/// (issue #755). One volume can be published to several target
/// paths at the same time: that is the normal shape of a
/// ReadWriteMany volume used by two pods on the same node, and it
/// is also what a pod rebuild after `kubectl delete pod --force`
/// looks like, because the new pod gets a fresh target path for
/// the same volume. Keyed by volume id, the second publish of a
/// volume looked like a conflict and the driver answered
/// ALREADY_EXISTS — which sent the kubelet down its "unpublish +
/// re-stage" recovery path, and the new pod then read the backend
/// copy instead of the bytes the dead pod had written.
#[derive(Clone, Debug)]
struct MountState {
    /// The volume that owns this target path.
    volume_id: String,
    /// `true` if the bind mount was remounted read-only at
    /// publish time (issue #36). Tracked for ops visibility
    /// / unpublish logging; the kernel's mount table is the
    /// source of truth for the actual ro/rw state.
    read_only: bool,
}

/// What `node_publish_volume` should do about a target path.
///
/// The decision has two inputs: the kernel's mount table ("is
/// something mounted here?") and the driver's own record ("did we
/// publish it, and for which volume?"). The kernel is the source of
/// truth for the first; only the driver knows the second.
#[derive(Debug, PartialEq, Eq)]
enum PublishDecision {
    /// Nothing is mounted here — go ahead and bind mount.
    Fresh,
    /// This target path is mounted and published by this volume:
    /// an idempotent retry of a publish we already did.
    AlreadyOurs,
    /// This target path is mounted but published by *another*
    /// volume. This is the one case the CSI spec asks us to report
    /// as ALREADY_EXISTS ("the target path is already published by
    /// another volume") — issue #755.
    OwnedByOtherVolume {
        /// The volume that owns the target path.
        owner: String,
    },
    /// Something is mounted here, but the driver does not know
    /// what (the nodeplugin restarted, or the mount was made
    /// outside the driver). We cannot prove a conflict, so we treat
    /// it as an idempotent retry.
    PublishedByUnknown,
}

/// Decide what a publish request for `target_path` means.
///
/// `recorded` is the driver's own record for that target path
/// (`None` when it has none) and `mounted` is what the kernel's
/// mount table says.
///
/// The rule this implements (issue #755): ALREADY_EXISTS means
/// "this *target path* is taken by another volume" — not "this
/// volume was published before". The kubelet gives every pod its
/// own target path, so after `kubectl delete pod --force` the new
/// pod's publish carries the same volume id and a *different*
/// target path. Answering ALREADY_EXISTS there sent the kubelet
/// down its "unpublish + re-stage" recovery path, which tore down
/// the staging FUSE mount — and the new pod then read the backend
/// copy instead of the bytes the dead pod had written.
fn classify_publish(
    recorded: Option<&MountState>,
    mounted: bool,
    volume_id: &str,
) -> PublishDecision {
    if !mounted {
        return PublishDecision::Fresh;
    }
    match recorded {
        Some(m) if m.volume_id == volume_id => PublishDecision::AlreadyOurs,
        Some(m) => PublishDecision::OwnedByOtherVolume {
            owner: m.volume_id.clone(),
        },
        None => PublishDecision::PublishedByUnknown,
    }
}

/// CSI `VolumeCapability::AccessMode::Mode` values that
/// map to a read-only bind mount at the node. Pulled from
/// csi.proto (see proto/csi.proto:484). Encoded as raw
/// i32 because the generated enum is only visible after
/// the build script has run; the constants are stable in
/// the CSI spec and have not changed since v1.0.
mod access_mode {
    pub const SINGLE_NODE_READER_ONLY: i32 = 2;
    pub const MULTI_NODE_READER_ONLY: i32 = 3;
    /// MULTI_NODE_SINGLE_WRITER (4) is read-only on every
    /// node except the elected writer. K8s asks each node
    /// to publish with the per-node mode that matches its
    /// actual read/write capability, so seeing 4 here means
    /// "publish ro here".
    pub const MULTI_NODE_SINGLE_WRITER: i32 = 4;
}

fn access_mode_is_read_only(mode: i32) -> bool {
    matches!(
        mode,
        access_mode::SINGLE_NODE_READER_ONLY
            | access_mode::MULTI_NODE_READER_ONLY
            | access_mode::MULTI_NODE_SINGLE_WRITER
    )
}

pub struct NodeService {
    /// Published target paths: `target_path -> MountState`.
    ///
    /// Keyed by the target path, not by the volume id — see
    /// `MountState` (issue #755).
    mounts: Mutex<HashMap<String, MountState>>,
    node_id: String,
}

impl NodeService {
    pub fn new(node_id: String) -> Self {
        Self {
            mounts: Mutex::new(HashMap::new()),
            node_id,
        }
    }

    /// What the driver recorded about `target_path`, if anything.
    fn recorded_target(&self, target_path: &str) -> Option<MountState> {
        self.mounts.lock().unwrap().get(target_path).cloned()
    }

    /// Record `target_path` as published by `volume_id`.
    fn record_target(&self, target_path: &str, volume_id: &str, read_only: bool) {
        self.mounts.lock().unwrap().insert(
            target_path.to_string(),
            MountState {
                volume_id: volume_id.to_string(),
                read_only,
            },
        );
    }

    /// Forget `target_path` — but only if it was published by
    /// `volume_id`.
    ///
    /// The volume id check matters now that the table is keyed by
    /// target path: an unpublish for volume A must not drop volume
    /// B's record of the same target path (issue #755).
    fn forget_target(&self, target_path: &str, volume_id: &str) -> Option<MountState> {
        let mut mounts = self.mounts.lock().unwrap();
        let ours = matches!(mounts.get(target_path), Some(m) if m.volume_id == volume_id);
        if !ours {
            return None;
        }
        mounts.remove(target_path)
    }
}

#[tonic::async_trait]
impl node_server::Node for NodeService {
    async fn node_stage_volume(
        &self,
        request: Request<NodeStageVolumeRequest>,
    ) -> Result<Response<NodeStageVolumeResponse>, Status> {
        let req = request.into_inner();
        let staging_path = req.staging_target_path;
        let volume_id = req.volume_id;
        let vol_ctx = req.volume_context;

        if volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id must not be empty"));
        }
        if staging_path.is_empty() {
            return Err(Status::invalid_argument(
                "staging_target_path must not be empty",
            ));
        }
        // Issue #771: `volume_capability` is REQUIRED too. The driver
        // does not act on the capability's contents yet, but the spec
        // asks for INVALID_ARGUMENT when it is missing.
        if req.volume_capability.is_none() {
            return Err(Status::invalid_argument(
                "volume_capability must be provided",
            ));
        }

        // Already mounted? Only if it is the same volume.
        //
        // Issue #747: the short-circuit used to run first and only
        // asked "is there a mount at this path?". Without the storage
        // URL the driver cannot tell whether that mount is *this*
        // volume's — so a staging path reused for another volume
        // (re-created PV with the same name, inline ephemeral volume
        // whose backend changed) silently served the previous
        // volume's data, and both RPCs reported success.
        if is_mountpoint(&staging_path) {
            match parse_volume_context(&vol_ctx, &volume_id) {
                Ok((storage_url, _, _)) => {
                    let existing =
                        mntrs::cmd::mount::classify_existing_mount(&staging_path, &storage_url);
                    classify_staged(existing, &staging_path, &storage_url)?;
                }
                Err(e) => {
                    // A volume context we cannot parse means we cannot
                    // *verify* the backend — it is not a reason to
                    // fail an idempotent retry that used to succeed.
                    tracing::warn!(
                        volume_id,
                        error=%e,
                        "cannot verify the backend of an already-mounted staging path"
                    );
                }
            }
            return Ok(Response::new(NodeStageVolumeResponse::default()));
        }

        let (storage_url, read_only, mut opts) = parse_volume_context(&vol_ctx, &volume_id)?;

        let _volume_id = encode_volume_id(&storage_url);
        let _ = std::fs::create_dir_all(&staging_path);

        tracing::info!(volume_id, storage=%storage_url, staging=%staging_path, "staging FUSE mount");
        if let Some(cache_base) = std::env::var("MNTRS_CACHE_DIR").ok() {
            let vol_cache = format!("{}/{}", cache_base, encode_volume_id(&storage_url));
            opts.insert("cache-dir".to_string(), vol_cache);
        }
        // FUSE mount blocks in session.run() — spawn on a dedicated OS thread.
        //
        // Bug 13: pre-fix this thread was fully detached
        // (just `std::thread::spawn(move || { if let
        // Err(e) = mount_internal(...) { error!(); } })`).
        // If mount setup failed (auth, bad endpoint, perm
        // denied) the error landed only in the daemon's
        // tracing log; the gRPC caller waited the full
        // `wait_for_mount` timeout and saw
        // `DeadlineExceeded`, with no hint at the real
        // cause. CSI's standard error semantics expect a
        // mount setup failure to come back as
        // `Status::internal(message)` so kubelet can
        // record + retry meaningfully.
        //
        // Fix: send the mount thread's Err through a
        // one-shot channel and race the wait loop
        // against it. If the thread errors before the
        // mountpoint comes up, surface that error
        // verbatim; otherwise the timeout still fires.
        // We also detect thread panic (channel
        // disconnected without a send) — same idea.
        let (mount_err_tx, mount_err_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        {
            let su = storage_url.clone();
            let sp = staging_path.clone();
            let ro = read_only;
            std::thread::spawn(move || match mount_internal(&su, &sp, &opts, ro) {
                Ok(()) => {
                    // mount_internal only returns Ok on a
                    // clean unmount (session.run() exit).
                    // For stage purposes, treat as success
                    // signal so the channel disconnect
                    // below isn't read as a panic.
                    let _ = mount_err_tx.send(Ok(()));
                }
                Err(e) => {
                    tracing::error!(error=%e, "stage FUSE mount thread failed");
                    let _ = mount_err_tx.send(Err(format!("{e}")));
                }
            });
        }

        // Wait for either:
        //   - the mountpoint to appear (success path)
        //   - the mount thread to send an error (fast-fail)
        //   - the channel to disconnect without an
        //     error (thread panicked — treat as failed)
        //   - timeout (preserve the pre-fix DeadlineExceeded
        //     behaviour for genuinely-slow mounts)
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            match mount_err_rx.try_recv() {
                Ok(Err(e)) => {
                    return Err(Status::internal(format!("mount setup failed: {e}")));
                }
                Ok(Ok(())) => {
                    // mount_internal returned Ok mid-stage —
                    // shouldn't happen (it runs the FUSE
                    // session loop), but be defensive.
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(Status::internal(
                        "mount thread exited unexpectedly (panic?)",
                    ));
                }
            }
            if is_mountpoint(&staging_path) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(Status::deadline_exceeded(format!(
                    "mountpoint {} not ready after 60s",
                    staging_path
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        Ok(Response::new(NodeStageVolumeResponse::default()))
    }

    async fn node_unstage_volume(
        &self,
        request: Request<NodeUnstageVolumeRequest>,
    ) -> Result<Response<NodeUnstageVolumeResponse>, Status> {
        let req = request.into_inner();
        let staging_path = req.staging_target_path;
        let volume_id = req.volume_id;

        if staging_path.is_empty() {
            return Err(Status::invalid_argument(
                "staging_target_path must not be empty",
            ));
        }
        // Issue #771: `volume_id` is REQUIRED — and the check is not
        // cosmetic. The cache cleanup further down builds its path as
        // `{cache_base}/{volume_id}`; an empty id made that
        // `{cache_base}/` and `remove_dir_all` deleted the whole cache
        // root of the node plugin, every other volume's cache
        // included. The spec asks for INVALID_ARGUMENT, so the request
        // never reaches the filesystem.
        if volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id must not be empty"));
        }

        if is_mountpoint(&staging_path) {
            tracing::info!(staging=%staging_path, "unstaging FUSE mount");
            // Issue #139: drain in-flight writeback uploads before
            // unmounting. mntrs stages the mount in-process (a
            // dedicated OS thread running mount_internal), so the
            // process-global writeback counter reflects this mount's
            // uploads. Without the drain, unmount interrupts uploads
            // and data sits in `.dirty` sidecars that only the *next*
            // mount recovers — which may be on a different node after
            // K8s rescheduling, so a node termination before remount
            // loses data. The drain is best-effort: on timeout it
            // proceeds to unmount (today's behaviour) rather than
            // blocking the gRPC handler forever.
            drain_writebacks(drain_timeout()).await;
            unmount_internal(&staging_path)
                .map_err(|e| Status::internal(format!("unstage unmount failed: {e}")))?;
        }

        let _ = std::fs::remove_dir(&staging_path);

        // Bug 30: clean the actual cache dir that
        // node_stage_volume created at
        // `{MNTRS_CACHE_DIR}/{volume_id}`. Pre-fix CSI
        // relied on mntrs's unmount_internal auto-
        // cleanup, but that uses cache_dir_for_mount()
        // (which derives a /tmp/mntrs-csi-cache/<slug>
        // path from the mountpoint) — a different path
        // than the one stage actually used. Result: the
        // mntrs cleanup tried to remove a non-existent
        // dir (warn-logged + no-op) while the real cache
        // files leaked under MNTRS_CACHE_DIR.
        //
        // CSI knows both MNTRS_CACHE_DIR and the
        // volume_id, so it can reconstruct the exact
        // path stage used and clean it directly.
        // Failures are debug-logged: missing dir is
        // normal (mount may have never been staged
        // here, or already cleaned by a prior crash).
        //
        // `volume_id` is known to be non-empty here: the handler
        // rejects an empty id before it gets here (issue #771). A
        // volume id that is non-empty but contains a path separator
        // is a different matter — see issue #773.
        if let Some(cache_base) = std::env::var("MNTRS_CACHE_DIR").ok() {
            let vol_cache = format!("{}/{}", cache_base, volume_id);
            match std::fs::remove_dir_all(&vol_cache) {
                Ok(()) => tracing::debug!(cache=%vol_cache, "csi unstage cache cleanup"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(cache=%vol_cache, error=%e, "csi unstage cache cleanup failed");
                }
            }
        }

        Ok(Response::new(NodeUnstageVolumeResponse::default()))
    }

    async fn node_publish_volume(
        &self,
        request: Request<NodePublishVolumeRequest>,
    ) -> Result<Response<NodePublishVolumeResponse>, Status> {
        let req = request.into_inner();
        let target_path = req.target_path.clone();
        let volume_id = req.volume_id.clone();
        let staging_target_path = req.staging_target_path.clone();

        if volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id must not be empty"));
        }
        if target_path.is_empty() {
            return Err(Status::invalid_argument("target_path must not be empty"));
        }
        if staging_target_path.is_empty() {
            return Err(Status::invalid_argument(
                "staging_target_path must not be empty",
            ));
        }
        if req.volume_capability.is_none() {
            return Err(Status::invalid_argument(
                "volume_capability must be provided",
            ));
        }

        // What do we know about this target path?
        //
        // - the kernel's mount table: is *something* mounted here?
        // - the driver's own table: did *we* publish it, and for
        //   which volume?
        //
        // The CSI spec's ALREADY_EXISTS for NodePublishVolume means
        // "this target path is already published by *another*
        // volume". It does NOT mean "this volume was published
        // before" — the kubelet gives every pod its own target path,
        // so after `kubectl delete pod --force` the new pod's
        // publish carries the same volume id and a *different*
        // target path. Answering ALREADY_EXISTS there sent the
        // kubelet down its "unpublish + re-stage" recovery path: the
        // staging FUSE mount was torn down and re-created, so the
        // new pod read the backend copy instead of the bytes the
        // dead pod had written (issue #755).
        let recorded = self.recorded_target(&target_path);
        let mounted = is_mountpoint(&target_path);

        match classify_publish(recorded.as_ref(), mounted, &volume_id) {
            PublishDecision::OwnedByOtherVolume { owner } => {
                // The one genuine conflict: this target path is
                // taken by another volume. The message names both
                // volumes and the way out — a bare "already
                // published" leaves the operator guessing.
                //
                // Logged as well: the gRPC status only reaches the
                // kubelet, and a conflict that sends the kubelet
                // down its "unpublish + re-stage" recovery path is
                // worth seeing in the nodeplugin's own log.
                tracing::warn!(
                    volume_id,
                    owner,
                    target=%target_path,
                    "publish conflict: target path is already published by another volume"
                );
                return Err(Status::already_exists(format!(
                    "target path {target_path} is already published by volume {owner} \
                     (requested volume {volume_id}); unmount it first \
                     (`umount {target_path}`) or delete the pod that still uses it"
                )));
            }
            PublishDecision::AlreadyOurs | PublishDecision::PublishedByUnknown => {
                // The bind mount at `target_path` sources the staging
                // path, so what the pod ends up reading is whatever is
                // mounted at the *staging* path. Check that it serves
                // this volume's backend before handing it over — the
                // same reuse hazard as NodeStageVolume (issue #747).
                match parse_volume_context(&req.volume_context, &volume_id) {
                    Ok((storage_url, _, _)) => {
                        let existing = mntrs::cmd::mount::classify_existing_mount(
                            &staging_target_path,
                            &storage_url,
                        );
                        classify_staged(existing, &staging_target_path, &storage_url)?;
                    }
                    Err(e) => {
                        // The publish path does not need the volume
                        // context otherwise. A context we cannot parse
                        // only means we cannot *verify* the backend —
                        // it is not a reason to fail an idempotent retry.
                        tracing::warn!(
                            volume_id,
                            error=%e,
                            "cannot verify the staging backend for an already-published target"
                        );
                    }
                }
                tracing::info!(volume_id, target=%target_path, "already mounted (bind)");
                // Reflect this in our internal map so a later
                // unpublish for the same target works through the
                // normal remove path. We don't know the original
                // read_only intent when the driver has no record of
                // the target (the kernel just says "is a
                // mountpoint"); default to false — unpublish
                // behaviour is the same either way (umount), and the
                // log line is cosmetic.
                let read_only = recorded.as_ref().map(|m| m.read_only).unwrap_or(false);
                self.record_target(&target_path, &volume_id, read_only);
                return Ok(Response::new(NodePublishVolumeResponse::default()));
            }
            PublishDecision::Fresh => {}
        }

        // Ensure staging is mounted (FUSE mount done in NodeStageVolume)
        if !is_mountpoint(&staging_target_path) {
            return Err(Status::internal(format!(
                "staging path not mounted: {staging_target_path}"
            )));
        }

        // Ensure target exists for bind mount
        std::fs::create_dir_all(&target_path)
            .map_err(|e| Status::internal(format!("create_dir_all {}: {}", target_path, e)))?;

        // Bind mount: staging → target (like k8s-csi-s3).
        // CSI nodeplugin runs in privileged mode — mount --bind works without sudo.
        tracing::info!(volume_id, staging=%staging_target_path, target=%target_path, "bind mounting");
        let output = std::process::Command::new("mount")
            .args(["--bind", &staging_target_path, &target_path])
            .output()
            .map_err(|e| Status::internal(format!("mount --bind failed: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Status::internal(format!("mount --bind: {stderr}")));
        }

        // Issue #36: honour the access_mode declared by the
        // pod's storage class. Without this remount, a PVC
        // that asked for readOnly access would still see
        // `rw` in /proc/mounts (bind mounts inherit the
        // source's flags), and write syscalls would slip
        // past the kernel VFS to FUSE — wasting a FUSE
        // round-trip before the FUSE layer rejected with
        // EROFS. A `remount,bind,ro` on the same path
        // flips the kernel's per-mount read-only flag so
        // the write is rejected at VFS lookup (EIO or
        // EROFS) before any FUSE traffic.
        //
        // We do the remount unconditionally *after* the
        // bind (the only legal order on Linux — see
        // mount(8): "You must change mount options of a
        // mount that already exists"). If the remount
        // fails we tear down the bind mount and surface
        // the error, so the caller doesn't end up with a
        // half-configured ro state and our `mounts` map
        // staying consistent with reality.
        let read_only = req
            .volume_capability
            .as_ref()
            .and_then(|vc| vc.access_mode.as_ref())
            .map(|am| access_mode_is_read_only(am.mode))
            .unwrap_or(false);
        if read_only {
            tracing::info!(volume_id, target=%target_path, "remounting bind ro (issue #36)");
            let output = std::process::Command::new("mount")
                .args(["-o", "remount,bind,ro", &target_path])
                .output()
                .map_err(|e| Status::internal(format!("mount -o remount,bind,ro failed: {e}")))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                // Tear down the bind we just created so we
                // don't leak an rw mount that the storage
                // class asked to be ro.
                let _ = std::process::Command::new("umount")
                    .arg(&target_path)
                    .output();
                let _ = std::fs::remove_dir_all(&target_path);
                return Err(Status::internal(format!(
                    "mount -o remount,bind,ro {target_path}: {stderr}"
                )));
            }
        }

        self.record_target(&target_path, &volume_id, read_only);
        tracing::info!(volume_id, staging=%staging_target_path, target=%target_path, read_only, "volume published");
        Ok(Response::new(NodePublishVolumeResponse::default()))
    }

    async fn node_unpublish_volume(
        &self,
        request: Request<NodeUnpublishVolumeRequest>,
    ) -> Result<Response<NodeUnpublishVolumeResponse>, Status> {
        let req = request.into_inner();
        let volume_id = req.volume_id;
        let target_path = req.target_path;

        if volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id must not be empty"));
        }
        if target_path.is_empty() {
            return Err(Status::invalid_argument("target_path must not be empty"));
        }

        #[cfg(not(windows))]
        {
            // Unmount bind mount first
            let output = std::process::Command::new("umount")
                .arg(&target_path)
                .output();
            if let Ok(o) = &output {
                if !o.status.success() {
                    tracing::warn!(target=%target_path, stderr=%String::from_utf8_lossy(&o.stderr), "umount failed, trying force");
                    std::process::Command::new("umount")
                        .args(["-l", &target_path])
                        .output()
                        .ok();
                }
            }
        }
        std::fs::remove_dir_all(&target_path).ok();

        // The map entry is removed whether or not the prior
        // umount succeeded; tracking the ro state at publish
        // time gives ops a hint about what was actually mounted,
        // but the kernel's mount table is the source of truth
        // for what umount just operated on.
        //
        // The table is keyed by target path (issue #755), so the
        // removal is scoped to this target — and only when this
        // volume is the one that published it, so an unpublish for
        // volume A cannot drop volume B's record of the same path.
        let read_only = self
            .forget_target(&target_path, &volume_id)
            .map(|m| m.read_only)
            .unwrap_or(false);

        tracing::info!(target=%target_path, vol=%volume_id, read_only, "volume unmounted");
        Ok(Response::new(NodeUnpublishVolumeResponse::default()))
    }

    async fn node_get_volume_stats(
        &self,
        request: Request<NodeGetVolumeStatsRequest>,
    ) -> Result<Response<NodeGetVolumeStatsResponse>, Status> {
        let req = request.into_inner();
        let target_path = req.volume_path;

        // Issue #771: `volume_id` and `volume_path` are REQUIRED. The
        // checks come before the statvfs below: an empty path used to
        // reach it and come back as a confusing `internal` error
        // ("statvfs(): ...") instead of the INVALID_ARGUMENT the spec
        // asks for.
        if req.volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id must not be empty"));
        }
        if target_path.is_empty() {
            return Err(Status::invalid_argument("volume_path must not be empty"));
        }

        // Bug 14: pre-fix this returned
        // std::fs::metadata(target_path).len() as both
        // `available` and `total`. `len()` on a directory
        // is the directory inode size (4 KiB on most
        // filesystems) — useless as a volume stat. Kubelet
        // then exposed "4096 / 4096 bytes" for every
        // mount, breaking VolumeStatsAggregation alerts
        // and capacity-based scheduling.
        //
        // Fix: `statvfs(target_path)`. The syscall enters
        // the kernel, sees the FUSE mount on `target_path`,
        // and routes the request to mntrs's
        // CoreFilesystem::statfs() — which returns the
        // `disk_total_size` (or the 256 M-blocks ≈ 1 TiB
        // fallback — see issue #243.4 for the unit note)
        // for the cache disk. That's the right source of
        // truth for the CSI response; the actual S3 bucket
        // has no fixed capacity, but the cache disk
        // does, and an empty/full cache is what kubelet
        // most cares about.
        //
        // Stat errors propagate as Status::internal so
        // kubelet records the cause rather than seeing
        // a silent zero.
        //
        // Issue #268.2 O12: surface statvfs failure on
        // the daemon side too. Pre-fix only the gRPC
        // Status::internal was logged (via the
        // grpc-tonic layer); the daemon process itself
        // was silent, so a kubelet retry loop showed
        // "Error: Internal statvfs..." with no
        // daemon-side breadcrumb to chase. Warn-level
        // so flapping ENOENT (e.g. mid-unmount) shows
        // up without the operator having to set RUST_LOG
        // (see the default filter in main()).
        let stat = rustix::fs::statvfs(target_path.as_str()).map_err(|e| {
            tracing::warn!(
                target = %target_path,
                volume_id = %req.volume_id,
                error = %e,
                "node_get_volume_stats: statvfs failed"
            );
            Status::internal(format!("statvfs({target_path}): {e}"))
        })?;

        let block_size = stat.f_frsize;
        let total_bytes = stat.f_blocks.saturating_mul(block_size) as i64;
        let available_bytes = stat.f_bavail.saturating_mul(block_size) as i64;
        // Used = total - free (the bytes consumed by all
        // users; vs `total - avail` which excludes
        // reserved-for-root blocks too).
        let free_bytes = stat.f_bfree.saturating_mul(block_size);
        let used_bytes =
            (stat.f_blocks.saturating_mul(block_size)).saturating_sub(free_bytes) as i64;

        Ok(Response::new(NodeGetVolumeStatsResponse {
            usage: vec![VolumeUsage {
                available: available_bytes,
                total: total_bytes,
                used: used_bytes,
                unit: volume_usage::Unit::Bytes as i32,
            }],
            volume_condition: Some(VolumeCondition {
                abnormal: false,
                message: "".to_string(),
            }),
        }))
    }

    async fn node_get_capabilities(
        &self,
        _request: Request<NodeGetCapabilitiesRequest>,
    ) -> Result<Response<NodeGetCapabilitiesResponse>, Status> {
        // node_get_volume_stats is implemented below
        // (via rustix::statvfs on the FUSE mountpoint, which
        // hits MntrsFs::statfs). CSI requires that any
        // advertised capability corresponds to a working
        // RPC, and conversely that any implemented RPC be
        // declared — kubelet uses the capability list to
        // decide whether to call NodeGetVolumeStats for
        // VolumeStatsAggregation. Without GET_VOLUME_STATS
        // the kubelet skips the call, capacity monitoring
        // shows stale data, and CSI sidecars log
        // "GetVolumeStats not supported" warnings.
        let capabilities = vec![
            NodeServiceCapability {
                r#type: Some(node_service_capability::Type::Rpc(
                    node_service_capability::Rpc {
                        r#type: node_service_capability::rpc::Type::StageUnstageVolume as i32,
                    },
                )),
            },
            NodeServiceCapability {
                r#type: Some(node_service_capability::Type::Rpc(
                    node_service_capability::Rpc {
                        r#type: node_service_capability::rpc::Type::GetVolumeStats as i32,
                    },
                )),
            },
        ];
        // See the controller counterpart for why this is logged: it
        // is the driver's own answer to NodeGetCapabilities, and it
        // is what the e2e scripts grep for when they assert that the
        // driver does not advertise expansion (issue #744).
        tracing::info!(
            capabilities = ?node_capability_names(&capabilities),
            "csi: advertising node service capabilities"
        );
        Ok(Response::new(NodeGetCapabilitiesResponse { capabilities }))
    }

    async fn node_expand_volume(
        &self,
        _request: Request<NodeExpandVolumeRequest>,
    ) -> Result<Response<NodeExpandVolumeResponse>, Status> {
        Err(Status::unimplemented("expand not supported"))
    }

    async fn node_get_info(
        &self,
        _request: Request<NodeGetInfoRequest>,
    ) -> Result<Response<NodeGetInfoResponse>, Status> {
        Ok(Response::new(NodeGetInfoResponse {
            node_id: self.node_id.clone(),
            ..Default::default()
        }))
    }
}

// ============================================================
// Main
// ============================================================

// ============================================================
// CSI Helpers
// ============================================================

/// Check if `path` appears as an exact mount target in the given mounts content.
/// Extracted from `is_mountpoint` so it can be unit-tested with synthetic data.
///
/// `#[cfg(test)]` since Bug 16: production `is_mountpoint` now delegates to
/// `mntrs::cmd::mount::is_mount_point`, which canonicalizes the path before
/// matching `/proc/mounts`. This pure helper stays gated to test builds so
/// the regression suite below can still exercise the exact-match logic with
/// synthetic mount-content strings (no `/proc/mounts` dependency).
#[cfg(test)]
fn is_mountpoint_in(path: &str, mounts_content: &str) -> bool {
    for line in mounts_content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && parts[1] == path {
            return true;
        }
    }
    false
}

/// Check if a path is a mountpoint.
///
/// Bug 16: pre-fix this read `/proc/mounts` and compared `parts[1] == path`
/// directly — no canonicalization. If the input path contained a symlink
/// component (common in Kubernetes: kubelet may stage a PVC at
/// `/var/lib/kubelet/...` while `/var/lib` itself is a symlink to
/// `/data/k8s/var-lib` on some host setups), the raw-path comparison missed
/// the mount entirely. Every `is_mountpoint(staging_path)` short-circuit in
/// node_stage_volume / node_publish_volume / unstage / unpublish then took
/// the wrong branch — re-mounting an already-mounted volume, or skipping
/// the unmount of a mounted one, depending on the call site.
///
/// Fix: delegate to `mntrs::cmd::mount::is_mount_point`, which has always
/// canonicalized the path first (resolving symlinks via
/// `std::fs::canonicalize`) before matching `/proc/mounts`. Same source of
/// truth as the mntrs CLI / mount_internal, so behaviour now agrees across
/// CSI and the standalone binary.
fn is_mountpoint(path: &str) -> bool {
    mntrs::cmd::mount::is_mount_point(path)
}

/// Configurable writeback-drain timeout for CSI unstage. Issue #139.
///
/// `MNTRS_CSI_DRAIN_TIMEOUT_SECS` env var overrides (default 60 s,
/// capped at 300 s so a misconfiguration can't hold the unstage RPC
/// open beyond K8s's typical CSI operation window). `0` disables the
/// drain entirely (restores the pre-fix behaviour for operators who
/// prefer immediate unmount).
fn drain_timeout() -> std::time::Duration {
    const DEFAULT_SECS: u64 = 60;
    const MAX_SECS: u64 = 300;
    let secs = std::env::var("MNTRS_CSI_DRAIN_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_SECS)
        .min(MAX_SECS);
    std::time::Duration::from_secs(secs)
}

/// Wait for in-flight writeback uploads to complete (or `timeout` to
/// elapse) before unmounting. Issue #139.
///
/// Polls `pending_writebacks()` (the process-wide total of queued
/// + uploading tasks — the sum over the live writeback workers,
/// issue #680) until it reaches 0. Uses `tokio::time::sleep` so
/// the tonic gRPC handler yields between polls — it does NOT block the
/// runtime worker thread. On timeout, returns so the caller proceeds
/// to unmount; the `.dirty` sidecar recovery path is unchanged, this
/// only adds a best-effort window for uploads to finish.
async fn drain_writebacks(timeout: std::time::Duration) {
    if timeout.is_zero() {
        return;
    }
    let deadline = std::time::Instant::now() + timeout;
    let mut last_logged = usize::MAX;
    loop {
        let pending = pending_writebacks();
        if pending == 0 {
            tracing::info!("csi drain: writeback queue empty, proceeding to unmount");
            return;
        }
        if std::time::Instant::now() >= deadline {
            tracing::warn!(
                pending,
                timeout_secs = timeout.as_secs(),
                "csi drain: timeout reached with uploads still in flight; \
                 proceeding to unmount (.dirty sidecars recovered on next mount)"
            );
            return;
        }
        if pending != last_logged {
            tracing::info!(
                pending,
                "csi drain: waiting for writeback uploads to complete"
            );
            last_logged = pending;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

// Bug 14 follow-up: removed `fn wait_for_mount` —
// its only caller (node_stage_volume) was inlined in
// Bug 13 to integrate with the mount-error channel
// poll. No other call sites; rather than leave dead
// code behind, drop it.

/// Expand pathPattern placeholders like ${.PVC.namespace}/${.PVC.name}
fn expand_path_pattern(pattern: &str, pvc_name: &str, pvc_namespace: &str) -> String {
    // The `${.PVC.namespace}/${.PVC.name}` case needs no special
    // handling: replacing `${.PVC.namespace}` first already turns it
    // into "<ns>/${.PVC.name}", and the second replacement then
    // finishes the job.
    pattern
        .replace("${.PVC.namespace}", pvc_namespace)
        .replace("${.PVC.name}", pvc_name)
}

/// Inject MNTRS_* environment variables as mount options
#[allow(dead_code)]
fn inject_env_opts(opts: &mut HashMap<String, String>) {
    for (k, v) in std::env::vars() {
        if let Some(flag) = k.strip_prefix("MNTRS_") {
            let key = flag.to_lowercase().replace('_', "-");
            opts.entry(key).or_insert(v);
        }
    }
}
fn parse_volume_context(
    ctx: &HashMap<String, String>,
    volume_id: &str,
) -> Result<(String, bool, HashMap<String, String>), Status> {
    // Issue #741: the same resolver the controller stage uses, so the
    // two stages can never disagree about which parameter wins or
    // about how the prefix / path pattern are joined.
    let (pvc_name, pvc_ns) = pvc_identity(ctx, "");
    let storage = resolve_storage_url(ctx, ParamSource::VolumeContext, &pvc_name, &pvc_ns)?
        .ok_or_else(|| Status::invalid_argument("volume context missing 'storage' key"))?;

    let read_only = ctx.get("readOnly").map(|v| v == "true").unwrap_or(false);

    let mut opts = HashMap::new();
    for (k, v) in ctx {
        match k.as_str() {
            // Storage / layout parameters are consumed by the
            // resolver above — they are not mount options.
            "storage" | "storageUrl" | "storage-url" | "readOnly" | "prefix" | "path"
            | "pathPattern" => continue,
            _ => {
                opts.insert(k.clone(), v.clone());
            }
        }
    }

    let _ = volume_id; // used for logging, not logic
    Ok((storage, read_only, opts))
}

/// Decide what to do about a mount that already exists at a path.
///
/// Issue #747: the "already mounted" short-circuits in `NodeStageVolume`
/// and `NodePublishVolume` only asked "is there a mount at this path?"
/// — never "is it a mount of *this* volume?". The registry already
/// records the storage URL of every mount, so the question can be
/// answered; this function turns the answer into a CSI status.
///
/// The decision is split out from the handlers so it can be
/// unit-tested without a filesystem.
fn classify_staged(
    existing: mntrs::cmd::mount::ExistingMount,
    staging_path: &str,
    storage_url: &str,
) -> Result<(), Status> {
    use mntrs::cmd::mount::ExistingMount;
    match existing {
        ExistingMount::SameVolume => {
            tracing::info!(
                staging=%staging_path,
                storage=%storage_url,
                "stage already mounted"
            );
            Ok(())
        }
        ExistingMount::DifferentVolume { mounted } => {
            tracing::warn!(
                staging=%staging_path,
                requested=%storage_url,
                mounted=%mounted,
                "staging path is already mounted from a different backend"
            );
            eprintln!(
                "mntrs-csi: {staging_path} is already mounted from a different backend \
                 ({mounted}); refusing to hand it to a volume that wants {storage_url}"
            );
            Err(Status::failed_precondition(format!(
                "staging path {staging_path} is already mounted from a different backend \
                 ({mounted}); refusing to reuse it for {storage_url}"
            )))
        }
        ExistingMount::Unregistered => {
            // The registry is per-user; a mount made by another
            // process (or before the registry existed) leaves no row.
            // We cannot prove it is the same volume — say so loudly,
            // but do not break the retry path.
            tracing::warn!(
                staging=%staging_path,
                storage=%storage_url,
                "staging path is already mounted but the mount registry has no record \
                 of it — assuming it is the same volume"
            );
            eprintln!(
                "mntrs-csi: {staging_path} is already mounted but not in the mount \
                 registry; assuming it is the same volume ({storage_url})"
            );
            Ok(())
        }
    }
}

/// Resolve the CSI socket path with three precedence levels.
///
/// Precedence (highest first):
/// 1. `--endpoint=unix:///full/path.sock` (full explicit, current behavior)
/// 2. `--socket-dir=/path` (binds to `<socket-dir>/mntrs-csi.sock`)
/// 3. Default: `/run/csi/mntrs-csi.sock` (kubelet standard scan path;
//    persists across reboots, not tmpfs, safe for multi-node daemonset)
///
/// Issue #261.1: prior default `/tmp/csi.sock` was broken on K8s 1.25+
/// ReadOnlyRootFilesystem + tmpfs-on-reboot (kubelet lost the driver
/// after every node restart).
fn resolve_socket_path(endpoint: &str, socket_dir: Option<&str>) -> String {
    // Explicit --endpoint always wins.
    let stripped = endpoint
        .strip_prefix("unix://")
        .or_else(|| endpoint.strip_prefix("unix:"));
    if let Some(p) = stripped {
        // If the user passed a bare filename (no '/'), they're using
        // shorthand and we should join with socket_dir if provided.
        if !p.contains('/') {
            let dir = socket_dir.unwrap_or("/run/csi");
            return format!("{}/{}", dir.trim_end_matches('/'), p);
        }
        return p.to_string();
    }
    // No scheme prefix — treat the whole string as a path.
    if endpoint.contains('/') {
        return endpoint.to_string();
    }
    // Bare filename, no scheme: join with socket_dir or default.
    let dir = socket_dir.unwrap_or("/run/csi");
    format!("{}/{}", dir.trim_end_matches('/'), endpoint)
}

#[derive(Parser)]
#[command(name = "mntrs-csi", about = "Kubernetes CSI driver for mntrs")]
struct Cli {
    #[arg(long, default_value = "mntrs-csi-node")]
    node_id: String,

    /// CSI gRPC endpoint (e.g. `unix:///run/csi/mntrs-csi.sock`).
    /// Default: `/run/csi/mntrs-csi.sock` — kubelet standard scan path,
    /// persists across reboots (not tmpfs).
    #[arg(long, default_value = "unix:///run/csi/mntrs-csi.sock")]
    endpoint: String,

    /// Directory for the CSI socket when `--endpoint` is a bare filename.
    /// Falls back to `/run/csi` if unset. Also reads `MNTRS_CSI_SOCKET_DIR`
    /// env var (CLI flag overrides env).
    #[arg(long)]
    socket_dir: Option<String>,
}

/// Default log filter spec for the CSI driver.
///
/// The driver's own events are lifecycle-level (create / stage / publish /
/// unpublish), so they are worth seeing without configuration. The `mntrs`
/// library's warnings fire per I/O operation and would flood the pod log,
/// so they stay at ERROR. RUST_LOG overrides this entirely.
const DEFAULT_LOG_FILTER: &str = "mntrs_csi=info,error";

/// Build the driver's log filter.
///
/// `tracing_subscriber::fmt::init()` uses `EnvFilter::from_default_env()`,
/// whose default is `LevelFilter::ERROR` — so every `tracing::warn!` in
/// this binary was invisible unless RUST_LOG was set, and nothing in the
/// shipped manifests sets it. The default was therefore *less* strict than
/// the code it governed: the warnings exist, they just never print.
///
/// This matters for issue #741 (a dropped provisioning parameter has to be
/// loud) and issue #747 (a mount that silently did nothing has to be
/// visible).
fn log_filter() -> tracing_subscriber::EnvFilter {
    match std::env::var("RUST_LOG") {
        Ok(v) if !v.trim().is_empty() => tracing_subscriber::EnvFilter::builder().parse_lossy(v),
        _ => tracing_subscriber::EnvFilter::builder().parse_lossy(DEFAULT_LOG_FILTER),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .init();
    let cli = Cli::parse();
    let node_id = cli.node_id;

    let socket_dir_env = std::env::var("MNTRS_CSI_SOCKET_DIR").ok();
    let socket_path = resolve_socket_path(
        &cli.endpoint,
        cli.socket_dir.as_deref().or(socket_dir_env.as_deref()),
    );

    let _ = std::fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(&socket_path)?;
    let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);

    tracing::info!(endpoint=%cli.endpoint, node_id, "starting CSI driver");

    Server::builder()
        .add_service(identity_server::IdentityServer::new(IdentityService))
        .add_service(controller_server::ControllerServer::new(ControllerService))
        .add_service(node_server::NodeServer::new(NodeService::new(node_id)))
        .serve_with_incoming(incoming)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{decode_volume_id, encode_volume_id, is_mountpoint_in};
    use std::collections::HashMap;

    // ============================================================
    // StorageClass parameter resolution (issue #741)
    //
    // These call the production resolver and the production gRPC
    // handlers. The previous versions of these tests re-implemented
    // the join logic inline and asserted their own copy of it — they
    // stayed green while the feature did not exist at all.
    // ============================================================

    /// A minimal, valid volume capability.
    ///
    /// The driver does not act on the capability's contents, but the
    /// CSI spec marks the field REQUIRED (issue #771), so every
    /// request that reaches a handler has to carry one.
    fn test_capability() -> super::csi::VolumeCapability {
        use super::csi::volume_capability::{AccessMode, AccessType, MountVolume};
        super::csi::VolumeCapability {
            access_type: Some(AccessType::Mount(MountVolume {
                fs_type: "ext4".to_string(),
                mount_flags: Vec::new(),
                volume_mount_group: String::new(),
            })),
            access_mode: Some(AccessMode {
                mode: super::csi::volume_capability::access_mode::Mode::SingleNodeWriter as i32,
            }),
        }
    }

    /// Run the real `create_volume` handler and return
    /// `(volume_id, volume_context)`.
    async fn create_volume(params: &[(&str, &str)]) -> (String, HashMap<String, String>) {
        use super::csi::controller_server::Controller;
        use super::csi::CreateVolumeRequest;
        use super::ControllerService;

        let mut p = HashMap::new();
        for (k, v) in params {
            p.insert(k.to_string(), v.to_string());
        }
        let req = tonic::Request::new(CreateVolumeRequest {
            name: "pvc-123".to_string(),
            // Issue #771: `volume_capabilities` is REQUIRED, so the
            // request has to carry one — the driver rejects the
            // request otherwise.
            volume_capabilities: vec![test_capability()],
            parameters: p,
            ..Default::default()
        });
        let resp = ControllerService
            .create_volume(req)
            .await
            .expect("create_volume failed");
        let vol = resp.into_inner().volume.expect("no volume in response");
        (vol.volume_id, vol.volume_context)
    }

    // ============================================================
    // Already-mounted classification (issue #747)
    //
    // NodeStageVolume / NodePublishVolume short-circuit on "is there
    // a mount at this path?". Before #747 they never asked whether
    // that mount served *this* volume's backend, so a staging path
    // reused for another volume silently served the previous volume's
    // data and both RPCs reported success.
    // ============================================================

    /// A staging path that is already mounted from a *different*
    /// backend must be refused, and the refusal must name the backend
    /// that is actually there — otherwise the operator sees a bare
    /// "failed precondition" with no way to tell which mount to tear
    /// down.
    #[test]
    fn a_staging_path_with_a_different_backend_is_refused() {
        let err = super::classify_staged(
            mntrs::cmd::mount::ExistingMount::DifferentVolume {
                mounted: "s3://other-bucket".to_string(),
            },
            "/var/lib/kubelet/staging/pvc-1",
            "s3://my-bucket",
        )
        .expect_err("a different backend must not be handed to this volume");
        assert_eq!(
            err.code(),
            tonic::Code::FailedPrecondition,
            "a backend mismatch is a precondition failure, not an internal error"
        );
        assert!(
            err.message().contains("s3://other-bucket"),
            "the error must name the mounted backend, got: {err:?}"
        );
        assert!(
            err.message().contains("s3://my-bucket"),
            "the error must name the requested backend, got: {err:?}"
        );
    }

    /// Re-staging the *same* volume is an idempotent retry: kubelet
    /// does it on every remount, so it must succeed.
    #[test]
    fn the_same_volume_may_be_staged_again() {
        assert!(
            super::classify_staged(
                mntrs::cmd::mount::ExistingMount::SameVolume,
                "/var/lib/kubelet/staging/pvc-1",
                "s3://my-bucket",
            )
            .is_ok(),
            "re-staging the same volume must succeed"
        );
    }

    /// A mount with no registry row cannot be proven either way. We
    /// allow it (the alternative breaks the retry path for mounts made
    /// by another user) but it must not pass silently.
    #[test]
    fn an_unregistered_mount_is_allowed() {
        assert!(
            super::classify_staged(
                mntrs::cmd::mount::ExistingMount::Unregistered,
                "/var/lib/kubelet/staging/pvc-1",
                "s3://my-bucket",
            )
            .is_ok(),
            "an unregistered mount must not block the stage"
        );
    }

    // ============================================================
    // Publish target ownership (issue #755)
    //
    // The bug: after `kubectl delete pod --force`, the new pod's
    // publish carries the same volume id and a *different* target
    // path. The driver answered ALREADY_EXISTS, the kubelet tore the
    // volume down and re-staged it (a new FUSE mount, an empty
    // in-memory buffer), and the new pod read the backend copy
    // instead of the bytes the dead pod had written.
    //
    // The CSI spec's ALREADY_EXISTS for NodePublishVolume means
    // "this target path is already published by *another* volume".
    // These tests pin that reading — and pin that the kernel's
    // mount table, not the driver's own bookkeeping, decides
    // whether something is mounted at all.
    // ============================================================

    fn state(volume_id: &str) -> super::MountState {
        super::MountState {
            volume_id: volume_id.to_string(),
            read_only: false,
        }
    }

    /// The new pod after a force delete publishes the same volume to
    /// a fresh target path. Nothing is mounted there and the driver
    /// has no record of it — that is a plain publish, not a
    /// conflict.
    #[test]
    fn a_fresh_target_for_the_same_volume_is_not_a_conflict() {
        assert_eq!(
            super::classify_publish(None, false, "vol-1"),
            super::PublishDecision::Fresh,
            "a target path nobody published must be publishable"
        );
    }

    /// Re-publishing the very same target path is the kubelet's
    /// idempotent retry — it must succeed.
    #[test]
    fn the_same_target_for_the_same_volume_is_idempotent() {
        assert_eq!(
            super::classify_publish(Some(&state("vol-1")), true, "vol-1"),
            super::PublishDecision::AlreadyOurs,
            "re-publishing our own target must succeed"
        );
    }

    /// The one genuine conflict: another volume owns this target
    /// path. The CSI spec asks for ALREADY_EXISTS here — and only
    /// here.
    #[test]
    fn a_target_owned_by_another_volume_is_a_conflict() {
        match super::classify_publish(Some(&state("vol-2")), true, "vol-1") {
            super::PublishDecision::OwnedByOtherVolume { owner } => {
                assert_eq!(owner, "vol-2", "the error must name the owning volume")
            }
            other => panic!("expected a conflict, got {other:?}"),
        }
    }

    /// The driver's own table is not the truth about *whether*
    /// something is mounted — the kernel's mount table is. A record
    /// left over from a mount that is gone must not block a publish.
    #[test]
    fn a_stale_record_does_not_block_a_fresh_mount() {
        assert_eq!(
            super::classify_publish(Some(&state("vol-2")), false, "vol-1"),
            super::PublishDecision::Fresh,
            "a record without a mount is stale, not a conflict"
        );
    }

    /// Something is mounted at the target path, but the driver does
    /// not know what (the nodeplugin restarted). We cannot prove a
    /// conflict, so this stays an idempotent retry.
    #[test]
    fn an_unknown_mount_is_treated_as_an_idempotent_retry() {
        assert_eq!(
            super::classify_publish(None, true, "vol-1"),
            super::PublishDecision::PublishedByUnknown,
            "an unknown mount must not be reported as a conflict"
        );
    }

    /// The published-target table is keyed by target path, so one
    /// volume can hold several of them (ReadWriteMany with two pods
    /// on the same node; a pod rebuild after a force delete). An
    /// unpublish may only drop the record of the volume that owns
    /// it.
    #[test]
    fn unpublishing_one_volume_keeps_the_other_records() {
        let svc = super::NodeService::new("node-1".to_string());
        svc.record_target("/target/a", "vol-a", false);
        svc.record_target("/target/b", "vol-b", true);

        assert!(
            svc.forget_target("/target/a", "vol-b").is_none(),
            "volume B must not be able to drop volume A's record"
        );
        assert!(
            svc.recorded_target("/target/a").is_some(),
            "volume A's record must survive another volume's unpublish"
        );

        let removed = svc
            .forget_target("/target/a", "vol-a")
            .expect("volume A's own record must be droppable");
        assert!(!removed.read_only);
        assert!(
            svc.recorded_target("/target/b").is_some(),
            "the other target's record must be untouched"
        );
        assert!(svc.recorded_target("/target/a").is_none());
    }

    /// The read-only intent recorded at publish time (issue #36)
    /// survives a re-publish of the same target — the idempotent
    /// path must not reset it to `false`.
    #[test]
    fn a_republish_keeps_the_recorded_read_only_intent() {
        let svc = super::NodeService::new("node-1".to_string());
        svc.record_target("/target/a", "vol-a", true);
        let recorded = svc.recorded_target("/target/a").expect("recorded");
        assert!(recorded.read_only);
    }

    #[test]
    fn storage_key_priority_is_storage_then_storageurl_then_storage_url() {
        let mut ctx = HashMap::new();
        ctx.insert("storage".to_string(), "s3://b1".to_string());
        ctx.insert("storageUrl".to_string(), "s3://b2".to_string());
        ctx.insert("storage-url".to_string(), "s3://b3".to_string());

        let url = super::resolve_storage_url(&ctx, super::ParamSource::StorageClass, "pvc", "ns")
            .expect("resolver failed")
            .expect("storage key present");
        assert_eq!(url, "s3://b1");
    }

    #[tokio::test]
    async fn storage_url_key_is_honoured_end_to_end() {
        // Issue #741: `storage-url` used to be understood by
        // `parse_volume_context` but *not* by `create_volume`, which
        // fell back to `memory://<name>`. The volume came up empty
        // and lost every byte on pod restart.
        let (volume_id, ctx) = create_volume(&[("storage-url", "s3://real-bucket")]).await;

        assert_eq!(
            ctx.get("storage").map(String::as_str),
            Some("s3://real-bucket"),
            "storage-url must reach the volume context"
        );
        assert_eq!(volume_id, super::encode_volume_id("s3://real-bucket"));
        assert!(
            !volume_id.contains("memory"),
            "storage-url must not fall back to memory://, got {volume_id}"
        );
    }

    #[tokio::test]
    async fn create_volume_rejects_an_empty_name() {
        // Issue #771: `name` is REQUIRED. An empty name used to be
        // accepted and produced a `memory://` volume with an empty
        // name — csi-sanity's "CreateVolume should fail when no name
        // is provided" was skipped because of it.
        use super::csi::controller_server::Controller;
        use super::csi::CreateVolumeRequest;
        use super::ControllerService;

        let status = ControllerService
            .create_volume(tonic::Request::new(CreateVolumeRequest {
                name: String::new(),
                volume_capabilities: vec![test_capability()],
                ..Default::default()
            }))
            .await
            .expect_err("an empty name must be rejected");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(status.message(), "name must not be empty");
    }

    #[tokio::test]
    async fn create_volume_rejects_a_request_without_capabilities() {
        // Issue #771: `volume_capabilities` is REQUIRED. The driver
        // never looked at the list, so an empty one was accepted.
        use super::csi::controller_server::Controller;
        use super::csi::CreateVolumeRequest;
        use super::ControllerService;

        let status = ControllerService
            .create_volume(tonic::Request::new(CreateVolumeRequest {
                name: "pvc-123".to_string(),
                ..Default::default()
            }))
            .await
            .expect_err("a request without capabilities must be rejected");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(status.message(), "volume_capabilities must be provided");
    }

    #[tokio::test]
    async fn prefix_is_joined_into_the_storage_url() {
        // Issue #741: `prefix` used to be dropped on the floor.
        let (volume_id, ctx) =
            create_volume(&[("storage", "s3://bucket"), ("prefix", "data/2026/")]).await;

        assert_eq!(
            ctx.get("storage").map(String::as_str),
            Some("s3://bucket/data/2026"),
            "prefix must be joined into the storage URL"
        );
        assert_eq!(volume_id, super::encode_volume_id("s3://bucket/data/2026"));
    }

    #[tokio::test]
    async fn prefix_and_path_pattern_are_both_applied() {
        // `prefix` is the fixed prefix, `pathPattern` the per-PVC
        // suffix. Order: backend + prefix + pattern.
        let (volume_id, ctx) = create_volume(&[
            ("storage", "s3://bucket"),
            ("prefix", "data/2026/"),
            ("pathPattern", "${.PVC.namespace}/${.PVC.name}"),
            ("csi.storage.k8s.io/pvc/namespace", "default"),
            ("csi.storage.k8s.io/pvc/name", "my-pvc"),
        ])
        .await;

        assert_eq!(
            ctx.get("storage").map(String::as_str),
            Some("s3://bucket/data/2026/default/my-pvc")
        );
        assert_eq!(
            volume_id,
            super::encode_volume_id("s3://bucket/data/2026/default/my-pvc")
        );
    }

    #[tokio::test]
    async fn path_is_an_alias_for_prefix() {
        let (_, ctx) = create_volume(&[("storage", "s3://bucket"), ("path", "data/")]).await;
        assert_eq!(
            ctx.get("storage").map(String::as_str),
            Some("s3://bucket/data")
        );
    }

    #[tokio::test]
    async fn no_storage_parameter_falls_back_to_memory() {
        // Documented behaviour (issue #743): a StorageClass with no
        // parameters at all provisions an in-memory volume.
        let (volume_id, ctx) = create_volume(&[]).await;
        assert_eq!(
            ctx.get("storage").map(String::as_str),
            Some("memory://pvc-123")
        );
        assert_eq!(volume_id, super::encode_volume_id("memory://pvc-123"));
    }

    #[tokio::test]
    async fn controller_and_node_stages_agree_on_the_storage_url() {
        // The whole point of the shared resolver: the stage that
        // provisions the volume and the stage that mounts it must
        // agree on the backend, byte for byte.
        let (_, ctx) = create_volume(&[
            ("storage", "s3://bucket"),
            ("prefix", "data/2026/"),
            ("pathPattern", "${.PVC.namespace}/${.PVC.name}"),
            ("csi.storage.k8s.io/pvc/namespace", "default"),
            ("csi.storage.k8s.io/pvc/name", "my-pvc"),
        ])
        .await;

        let (storage, _read_only, _opts) =
            super::parse_volume_context(&ctx, "volume-id").expect("parse_volume_context failed");
        assert_eq!(storage, "s3://bucket/data/2026/default/my-pvc");
    }

    #[test]
    fn old_volume_context_is_left_untouched() {
        // Backward compatibility: a context provisioned by an older
        // driver version already carries a resolved `storage` URL
        // (plus the raw prefix / path pattern it was created with).
        // It must keep resolving to exactly the same backend — the
        // prefix stays ignored rather than relocating live data.
        let mut ctx = HashMap::new();
        ctx.insert("storage".to_string(), "s3://bucket/default/pvc".to_string());
        ctx.insert("prefix".to_string(), "data/2026/".to_string());
        ctx.insert(
            "pathPattern".to_string(),
            "${.PVC.namespace}/${.PVC.name}".to_string(),
        );
        ctx.insert(
            "csi.storage.k8s.io/pvc/namespace".to_string(),
            "default".to_string(),
        );
        ctx.insert("csi.storage.k8s.io/pvc/name".to_string(), "pvc".to_string());

        let (storage, _read_only, _opts) =
            super::parse_volume_context(&ctx, "volume-id").expect("parse_volume_context failed");
        assert_eq!(storage, "s3://bucket/default/pvc");
    }

    #[test]
    fn unresolved_storage_url_gets_the_prefix_joined() {
        // A context that carries `storage-url` (no `storage`) is not
        // resolved yet, so the prefix and the path pattern apply.
        let mut ctx = HashMap::new();
        ctx.insert("storage-url".to_string(), "s3://bucket".to_string());
        ctx.insert("prefix".to_string(), "data/2026/".to_string());

        let (storage, _read_only, _opts) =
            super::parse_volume_context(&ctx, "volume-id").expect("parse_volume_context failed");
        assert_eq!(storage, "s3://bucket/data/2026");
    }

    #[test]
    fn layout_parameters_do_not_leak_into_mount_options() {
        let mut ctx = HashMap::new();
        ctx.insert("storage".to_string(), "s3://bucket".to_string());
        ctx.insert("prefix".to_string(), "data/".to_string());
        ctx.insert("path".to_string(), "other/".to_string());
        ctx.insert("pathPattern".to_string(), "${.PVC.name}".to_string());
        ctx.insert("readOnly".to_string(), "true".to_string());
        ctx.insert("cache-dir".to_string(), "/var/cache/mntrs".to_string());

        let (_storage, read_only, opts) =
            super::parse_volume_context(&ctx, "volume-id").expect("parse_volume_context failed");

        assert!(read_only);
        assert_eq!(
            opts.get("cache-dir").map(String::as_str),
            Some("/var/cache/mntrs")
        );
        for leaked in [
            "storage",
            "storageUrl",
            "storage-url",
            "prefix",
            "path",
            "pathPattern",
            "readOnly",
        ] {
            assert!(
                !opts.contains_key(leaked),
                "'{leaked}' must not become a mount option"
            );
        }
    }

    #[test]
    fn parse_read_only_flag() {
        let mut ctx = HashMap::new();
        ctx.insert("storage".to_string(), "s3://bucket".to_string());
        ctx.insert("readOnly".to_string(), "true".to_string());
        let (_storage, ro, _opts) =
            super::parse_volume_context(&ctx, "volume-id").expect("parse_volume_context failed");
        assert!(ro);

        let mut ctx2 = HashMap::new();
        ctx2.insert("storage".to_string(), "s3://bucket".to_string());
        ctx2.insert("readOnly".to_string(), "false".to_string());
        let (_storage, ro2, _opts) =
            super::parse_volume_context(&ctx2, "volume-id").expect("parse_volume_context failed");
        assert!(!ro2);
    }

    // ============================================================
    // access_mode_is_read_only — issue #36 readOnly remount
    // ============================================================

    #[test]
    fn access_mode_ro_classification() {
        use super::access_mode_is_read_only;
        // CSI spec v1 (csi.proto:484) enum values. UNKNOWN
        // and the SINGLE/MULTI NODE_WRITER modes must NOT
        // remount ro, otherwise write PVCs would silently
        // become read-only.
        assert!(access_mode_is_read_only(
            super::access_mode::SINGLE_NODE_READER_ONLY
        ));
        assert!(access_mode_is_read_only(
            super::access_mode::MULTI_NODE_READER_ONLY
        ));
        assert!(access_mode_is_read_only(
            super::access_mode::MULTI_NODE_SINGLE_WRITER
        ));
        // Everything else is rw (UNKNOWN defaults to rw for
        // forward compat with future CSI spec extensions).
        assert!(!access_mode_is_read_only(0)); // UNKNOWN
        assert!(!access_mode_is_read_only(1)); // SINGLE_NODE_WRITER
        assert!(!access_mode_is_read_only(5)); // MULTI_NODE_MULTI_WRITER
        assert!(!access_mode_is_read_only(99)); // unknown future mode → rw
    }

    // ============================================================
    // is_mountpoint_in — exact match regression tests
    // ============================================================

    #[test]
    fn mountpoint_exact_match() {
        let mounts = "mntrs /a/pvc-old/globalmount fuse mntrs rw 0 0\n";
        assert!(is_mountpoint_in("/a/pvc-old/globalmount", mounts));
    }

    #[test]
    fn mountpoint_substring_no_false_positive() {
        // The old contains() bug: /a/pvc-old/globalmount in /proc/mounts
        // should NOT match /a/pvc-old/globalmountx
        let mounts = "mntrs /a/pvc-old/globalmount fuse mntrs rw 0 0\n";
        assert!(!is_mountpoint_in("/a/pvc-old/globalmountx", mounts));
    }

    #[test]
    fn mountpoint_prefix_no_false_positive() {
        // /a/pvc-old/globalmount should NOT match /a/pvc-old
        let mounts = "mntrs /a/pvc-old/globalmount fuse mntrs rw 0 0\n";
        assert!(!is_mountpoint_in("/a/pvc-old", mounts));
    }

    #[test]
    fn mountpoint_not_found() {
        let mounts = "mntrs /a/pvc-old/globalmount fuse mntrs rw 0 0\n";
        assert!(!is_mountpoint_in("/a/pvc-new/globalmount", mounts));
    }

    #[test]
    fn mountpoint_empty_mounts() {
        assert!(!is_mountpoint_in("/anything", ""));
    }

    // ============================================================
    // volume_id encode/decode — round-trip tests
    // ============================================================

    #[test]
    fn volume_id_roundtrip_basic() {
        let url = "s3://bucket/prefix";
        assert_eq!(decode_volume_id(&encode_volume_id(url)), url);
    }

    #[test]
    fn volume_id_roundtrip_hyphens() {
        let url = "s3://my-custom-bucket/some/path";
        assert_eq!(decode_volume_id(&encode_volume_id(url)), url);
    }

    #[test]
    fn volume_id_roundtrip_oss() {
        let url = "oss://endpoint-bucket/data";
        assert_eq!(decode_volume_id(&encode_volume_id(url)), url);
    }

    #[test]
    fn volume_id_roundtrip_no_path() {
        let url = "s3://b1";
        assert_eq!(decode_volume_id(&encode_volume_id(url)), url);
    }

    #[test]
    fn volume_id_no_ambiguity() {
        // These two URLs must produce DIFFERENT volume IDs
        let a = encode_volume_id("s3://a/b-c");
        let b = encode_volume_id("s3://a-b/c");
        assert_ne!(a, b, "different URLs must not collide");
        assert_eq!(decode_volume_id(&a), "s3://a/b-c");
        assert_eq!(decode_volume_id(&b), "s3://a-b/c");
    }

    #[test]
    fn volume_id_roundtrip_underscores() {
        let url = "s3://my_bucket/my_path";
        assert_eq!(decode_volume_id(&encode_volume_id(url)), url);
    }

    #[test]
    fn volume_id_malformed_short_escape() {
        // _3 (only 1 hex digit) should NOT decode to 0x03
        assert_eq!(decode_volume_id("_3"), "_3");
        assert_eq!(decode_volume_id("_"), "_");
        assert_eq!(decode_volume_id("_zz"), "_zz");
    }

    #[test]
    fn mountpoint_multiple_entries() {
        let mounts = "\
mntrs /a/pvc-1/globalmount fuse mntrs rw 0 0
mntrs /a/pvc-2/globalmount fuse mntrs rw 0 0
s3fs /a/pvc-3/s3mount fuse s3fs rw 0 0
";
        assert!(is_mountpoint_in("/a/pvc-2/globalmount", mounts));
        assert!(!is_mountpoint_in("/a/pvc-2", mounts));
        assert!(!is_mountpoint_in("/a/pvc-2/globalmount/extra", mounts));
    }

    // Issue #261.1: resolve_socket_path precedence tests.
    use super::resolve_socket_path;

    #[test]
    fn resolve_socket_full_endpoint_wins() {
        // Explicit unix://path.sock always wins, even with --socket-dir set.
        assert_eq!(
            resolve_socket_path("unix:///var/run/foo.sock", Some("/tmp")),
            "/var/run/foo.sock"
        );
    }

    #[test]
    fn resolve_socket_unix_prefix_no_path() {
        // "unix:foo.sock" — bare filename with unix: prefix, no '/'.
        // Joins with socket_dir.
        assert_eq!(
            resolve_socket_path("unix:foo.sock", Some("/run/csi")),
            "/run/csi/foo.sock"
        );
    }

    #[test]
    fn resolve_socket_bare_filename_with_socket_dir() {
        // Bare "mntrs-csi.sock" + --socket-dir=/plugin → /plugin/mntrs-csi.sock
        // (matches K8s emptyDir mountpoint convention)
        assert_eq!(
            resolve_socket_path("mntrs-csi.sock", Some("/plugin")),
            "/plugin/mntrs-csi.sock"
        );
    }

    #[test]
    fn resolve_socket_bare_filename_default_dir() {
        // Bare filename, no socket_dir → /run/csi/  (new default after #261.1)
        assert_eq!(
            resolve_socket_path("mntrs-csi.sock", None),
            "/run/csi/mntrs-csi.sock"
        );
    }

    #[test]
    fn resolve_socket_full_default_no_socket_dir() {
        // CLI default with no socket_dir override → /run/csi/mntrs-csi.sock
        // (regression guard for #261.1)
        assert_eq!(
            resolve_socket_path("unix:///run/csi/mntrs-csi.sock", None),
            "/run/csi/mntrs-csi.sock"
        );
    }

    #[test]
    fn resolve_socket_socket_dir_trailing_slash() {
        // Trailing slash on --socket-dir should be normalized away.
        assert_eq!(
            resolve_socket_path("foo.sock", Some("/var/run/csi/")),
            "/var/run/csi/foo.sock"
        );
    }

    #[test]
    fn resolve_socket_no_scheme_contains_slash() {
        // No scheme prefix, contains '/' → treat as plain path.
        assert_eq!(
            resolve_socket_path("/run/csi/foo.sock", None),
            "/run/csi/foo.sock"
        );
    }

    // ============================================================
    // Log visibility (issue #741 / #747)
    //
    // `fmt::init()` defaults to LevelFilter::ERROR, so every
    // warn!/info! in this binary was invisible unless RUST_LOG was
    // set — and nothing in the shipped manifests sets it. The
    // warnings that make a dropped parameter or a silent no-op
    // mount visible existed but never printed. These tests pin the
    // default filter that fixes that.
    // ============================================================

    /// Counts the events that reach the subscriber.
    struct EventCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EventCounter {
        fn on_event(
            &self,
            _event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Record how many events the default filter lets through.
    fn record<F: FnOnce()>(emit: F) -> usize {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tracing_subscriber::layer::SubscriberExt;

        let count = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry()
            .with(EventCounter(count.clone()))
            .with(super::log_filter());
        tracing::subscriber::with_default(subscriber, emit);
        count.load(Ordering::Relaxed)
    }

    #[test]
    fn default_filter_keeps_the_driver_own_events_visible() {
        // The driver's own target must not be filtered out at ERROR:
        // the dropped-parameter warning in #741 and the "stage already
        // mounted" line in #747 are the operator's only breadcrumb.
        let driver_info = record(|| {
            tracing::event!(target: "mntrs_csi", tracing::Level::INFO, "probe");
        });
        let driver_warn = record(|| {
            tracing::event!(target: "mntrs_csi", tracing::Level::WARN, "probe");
        });
        assert_eq!(driver_info, 1, "the driver's own INFO events must survive");
        assert_eq!(driver_warn, 1, "the driver's own WARN events must survive");
    }

    #[test]
    fn default_filter_keeps_the_library_at_error() {
        // The `mntrs` library warns per I/O operation; letting those
        // through by default would flood the pod log. Errors are never
        // filtered out.
        let lib_info = record(|| {
            tracing::event!(target: "mntrs::cmd::mount", tracing::Level::INFO, "probe");
        });
        let lib_error = record(|| {
            tracing::event!(target: "mntrs::cmd::mount", tracing::Level::ERROR, "probe");
        });
        assert_eq!(lib_info, 0, "library INFO events must stay filtered out");
        assert_eq!(
            lib_error, 1,
            "library ERROR events must never be filtered out"
        );
    }

    // ============================================================
    // Advertised capabilities (issue #744)
    //
    // The driver implements neither ControllerExpandVolume nor
    // NodeExpandVolume. The e2e scripts used to "assert" that by
    // reading the StorageClass's allowVolumeExpansion field — a
    // field the *user* wrote, which stays green even if the driver
    // starts advertising EXPAND_VOLUME. The real signal is the
    // capability list the driver hands to the sidecars; the log line
    // the e2e greps for is generated from that very list.
    // ============================================================

    /// The controller's capabilities, spelled the way the CSI enum
    /// spells them.
    async fn controller_capabilities() -> Vec<String> {
        use super::csi::controller_server::Controller;
        use super::csi::ControllerGetCapabilitiesRequest;
        use super::ControllerService;

        let resp = ControllerService
            .controller_get_capabilities(tonic::Request::new(
                ControllerGetCapabilitiesRequest::default(),
            ))
            .await
            .expect("controller_get_capabilities failed")
            .into_inner();
        super::controller_capability_names(&resp.capabilities)
    }

    /// The node's capabilities, spelled the way the CSI enum spells
    /// them.
    async fn node_capabilities() -> Vec<String> {
        use super::csi::node_server::Node;
        use super::csi::NodeGetCapabilitiesRequest;
        use super::NodeService;

        let resp = NodeService::new("node-1".to_string())
            .node_get_capabilities(tonic::Request::new(NodeGetCapabilitiesRequest::default()))
            .await
            .expect("node_get_capabilities failed")
            .into_inner();
        super::node_capability_names(&resp.capabilities)
    }

    #[tokio::test]
    async fn the_controller_does_not_advertise_expansion() {
        let caps = controller_capabilities().await;
        assert!(
            !caps.iter().any(|c| c.contains("Expand")),
            "the controller must not advertise expansion, got {caps:?}"
        );
    }

    #[tokio::test]
    async fn the_node_does_not_advertise_expansion() {
        let caps = node_capabilities().await;
        assert!(
            !caps.iter().any(|c| c.contains("Expand")),
            "the node must not advertise expansion, got {caps:?}"
        );
    }

    /// The names the e2e scripts grep for. If a capability is
    /// renamed in the CSI proto, the grep in
    /// tests/e2e/common/csi-expansion-assert.sh goes stale — this
    /// test is what notices.
    #[tokio::test]
    async fn the_capability_names_are_the_ones_the_e2e_greps_for() {
        assert_eq!(
            controller_capabilities().await,
            vec!["CreateDeleteVolume", "PublishUnpublishVolume"]
        );
        assert_eq!(
            node_capabilities().await,
            vec!["StageUnstageVolume", "GetVolumeStats"]
        );
    }

    /// The driver answers the expand RPCs with UNIMPLEMENTED, so a
    /// sidecar that asks for an expansion gets a clear answer
    /// instead of a timeout.
    #[tokio::test]
    async fn the_expand_rpcs_are_unimplemented() {
        use super::csi::controller_server::Controller;
        use super::csi::node_server::Node;
        use super::csi::{ControllerExpandVolumeRequest, NodeExpandVolumeRequest};
        use super::{ControllerService, NodeService};

        let err = ControllerService
            .controller_expand_volume(tonic::Request::new(ControllerExpandVolumeRequest::default()))
            .await
            .expect_err("controller_expand_volume must not succeed");
        assert_eq!(err.code(), tonic::Code::Unimplemented);

        let err = NodeService::new("node-1".to_string())
            .node_expand_volume(tonic::Request::new(NodeExpandVolumeRequest::default()))
            .await
            .expect_err("node_expand_volume must not succeed");
        assert_eq!(err.code(), tonic::Code::Unimplemented);
    }

    // ============================================================
    // The publish conflict, at the RPC level (issue #755)
    //
    // `classify_publish` pins the decision table; these pin what the
    // RPC answers *with*. The distinction is not cosmetic: the
    // kubelet reacts to ALREADY_EXISTS by unmounting the target path
    // and re-staging the volume, which tears the staging FUSE mount
    // down and re-creates it — so the new holder of that path reads
    // the backend copy instead of the bytes the previous holder had
    // written (issue #755).
    //
    // The CSI spec asks for ALREADY_EXISTS in exactly one of the
    // three cases: the target path is taken by *another volume*.
    // ============================================================

    /// A path that is mounted right now.
    ///
    /// The conflict check asks the kernel's mount table whether
    /// something is mounted at the target path — that answer is what
    /// separates "a conflict" from "a fresh publish". The root
    /// filesystem is mounted on every Linux, so it is the one path a
    /// test can rely on without mounting anything itself.
    #[cfg(target_os = "linux")]
    const MOUNTED_TARGET: &str = "/";

    /// A publish request for `volume_id` at `target_path`.
    ///
    /// The staging path is deliberately one that is not mounted: the
    /// driver answers "staging path not mounted" for it, which is a
    /// *different* answer from ALREADY_EXISTS. That is enough to
    /// tell the two apart, and it keeps the test free of a real
    /// FUSE mount.
    #[cfg(target_os = "linux")]
    fn publish_request(volume_id: &str, target_path: &str) -> super::csi::NodePublishVolumeRequest {
        use super::csi::NodePublishVolumeRequest;
        NodePublishVolumeRequest {
            volume_id: volume_id.to_string(),
            target_path: target_path.to_string(),
            staging_target_path: "/mntrs-not-staged".to_string(),
            volume_capability: Some(Default::default()),
            ..Default::default()
        }
    }

    /// The one genuine conflict: another volume owns this target
    /// path. The CSI spec asks for ALREADY_EXISTS here — and only
    /// here.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_target_owned_by_another_volume_is_rejected_with_already_exists() {
        use super::csi::node_server::Node;
        use tonic::Code;

        let svc = super::NodeService::new("node-1".to_string());
        svc.record_target(MOUNTED_TARGET, "vol-owner", false);

        let err = svc
            .node_publish_volume(tonic::Request::new(publish_request(
                "vol-other",
                MOUNTED_TARGET,
            )))
            .await
            .expect_err("publishing over another volume's target path must fail");

        assert_eq!(
            err.code(),
            Code::AlreadyExists,
            "a target path owned by another volume is the one case the spec asks \
             to be reported as ALREADY_EXISTS"
        );
        assert!(
            err.message().contains("vol-owner"),
            "the error must name the volume that owns the target path: {}",
            err.message()
        );
    }

    /// Re-publishing the very same target path is the kubelet's
    /// idempotent retry — it must succeed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn re_publishing_our_own_target_succeeds() {
        use super::csi::node_server::Node;

        let svc = super::NodeService::new("node-1".to_string());
        svc.record_target(MOUNTED_TARGET, "vol-1", false);

        svc.node_publish_volume(tonic::Request::new(publish_request(
            "vol-1",
            MOUNTED_TARGET,
        )))
        .await
        .expect("re-publishing our own target path must succeed");
    }

    /// The same volume on a *different* target path is the normal
    /// case — a second pod on a ReadWriteMany volume, or the new pod
    /// after a force delete. It must not be reported as a conflict:
    /// the old driver keyed its table by volume id and answered
    /// ALREADY_EXISTS here, which sent the kubelet down its
    /// "unpublish + re-stage" recovery path (issue #755).
    ///
    /// The publish itself fails — the staging path is not mounted —
    /// but it must fail *there*, past the conflict check.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_same_volume_on_another_target_is_not_a_conflict() {
        use super::csi::node_server::Node;
        use tonic::Code;

        let svc = super::NodeService::new("node-1".to_string());
        svc.record_target("/mnt/target-a", "vol-1", false);

        let err = svc
            .node_publish_volume(tonic::Request::new(publish_request(
                "vol-1",
                "/mnt/target-b",
            )))
            .await
            .expect_err("the staging path is not mounted, so the publish cannot succeed");

        assert_ne!(
            err.code(),
            Code::AlreadyExists,
            "the same volume on a fresh target path is not a conflict"
        );
        assert_eq!(
            err.code(),
            Code::Internal,
            "the publish must fail on the missing staging path, not on a conflict"
        );
    }
}

// `pathPattern` expansion tests (issue #742). Kept in their own file
// so they don't collide with the tests in `mod tests`.
#[cfg(test)]
mod path_pattern_test;
