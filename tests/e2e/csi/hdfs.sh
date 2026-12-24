#!/usr/bin/env bash
#
# End-to-end test: mntrs CSI driver + HDFS backend on a real K8s cluster.
#
# What it does:
#   1. Builds mntrs-csi (glibc) + pushes it to $REGISTRY
#   2. Deploys csi-mntrs (namespace, RBAC, controller, nodeplugin) in $CSI_NAMESPACE
#      using the pushed image, with imagePullSecrets wired up
#   3. Creates test data in HDFS (via kubectl exec into the HDFS Pod)
#   4. Creates a static PV + PVC + test pod using the mntrs CSI driver
#   5. Runs read/write/append/cleanup operations against the FUSE mount
#   6. Tears everything down
#
# Assumes HDFS is already running as a k8s Pod named "hdfs" in $HDFS_NAMESPACE:
#   - Simple auth (HADOOP_SECURITY_AUTHENTICATION=simple)
#   - A k8s Service "hdfs" exposes the NameNode RPC port
#   - /etc/hosts has an entry mapping "hdfs" to the Service ClusterIP
#   - $KUBECONFIG is pointed at the cluster
#
# Required env:
#   KUBECONFIG                Path to kubeconfig
#
# Optional env (with defaults):
#   REGISTRY                  Private registry host:port (default: 10.5.26.11:5000)
#   REGISTRY_USER             Registry username (default: test)
#   REGISTRY_PASS             Registry password (default: test)
#   IMAGE_TAG                 Image tag (default: dev)
#   HDFS_HOST                 HDFS namenode host:port (default: hdfs:8020)
#   HDFS_NAMESPACE            Namespace for the HDFS Pod (default: csi-mntrs)
#   CSI_NAMESPACE             Namespace for csi-mntrs (default: csi-mntrs)
#   SKIP_BUILD                Set to 1 to skip building/pushing the image
#   SKIP_DEPLOY               Set to 1 to assume csi-mntrs is already deployed
#   KEEP_ON_FAIL              Set to 1 to keep resources on failure for debugging
#
# Exit codes:
#   0  success
#   1  setup failure (build, push, deploy)
#   2  test failure (e2e operation mismatch)
#
# The backend-independent half of this script — the helpers, cleanup(),
# the image build, the driver deploy, the assertion suites, the pod
# rebuild and the expansion phase — lives in
# tests/e2e/common/csi-e2e-core.sh (issue #740). What is left here is
# the HDFS-specific part: the HDFS Pod check, the test data and the
# volumeAttributes that point at the NameNode.
#
set -euo pipefail

# ---------- configuration ----------
KUBECONFIG="${KUBECONFIG:?KUBECONFIG must be set}"
REGISTRY="${REGISTRY:-10.5.26.11:5000}"
REGISTRY_USER="${REGISTRY_USER:-test}"
REGISTRY_PASS="${REGISTRY_PASS:-test}"
IMAGE_TAG="${IMAGE_TAG:-dev}"
IMAGE="${IMAGE:-${REGISTRY}/mntrs-csi:${IMAGE_TAG}}"

HDFS_HOST="${HDFS_HOST:-hdfs:8020}"
HDFS_NAMESPACE="${HDFS_NAMESPACE:-csi-mntrs}"

CSI_NAMESPACE="${CSI_NAMESPACE:-csi-mntrs}"
E2E_NAMESPACE="${E2E_NAMESPACE:-default}"
E2E_PV_NAME="${E2E_PV_NAME:-mntrs-csi-e2e-hdfs-pv}"
E2E_PVC_NAME="${E2E_PVC_NAME:-mntrs-csi-e2e-hdfs-pvc}"
E2E_POD_NAME="${E2E_POD_NAME:-mntrs-csi-e2e-hdfs}"
E2E_VOLUME_ID="${E2E_VOLUME_ID:-e2e-hdfs-vol}"
# Optional: pin test pods to a specific node (needed for multi-node clusters
# where HDFS Pod is only reachable from one node). In CI (single-node k3s)
# this is unnecessary — all pods land on the same node.
NODE_NAME="${NODE_NAME:-}"
NODE_SELECTOR=""
if [[ -n "${NODE_NAME}" ]]; then
    NODE_SELECTOR="nodeName: ${NODE_NAME}"
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." >/dev/null 2>&1 && pwd)"
KUBECTL="kubectl --kubeconfig ${KUBECONFIG}"
STORAGE_URL="hdfs://${HDFS_HOST}/"

# The dynamically provisioned resources (phase 6).
DYN_SC_NAME="mntrs-dyn-hdfs-e2e"
DYN_PVC_NAME="mntrs-csi-e2e-hdfs-dyn"
DYN_PV_NAME="mntrs-csi-e2e-hdfs-dyn-pv"
DYN_POD_NAME="mntrs-csi-e2e-hdfs-dyn"
DYN_POD_NAME_2="mntrs-csi-e2e-hdfs-dyn-2"

# The content of the I/O suite (see csi-e2e-core.sh).
E2E_PREEXISTING_DESC="FUSE mount shows test directory"
E2E_PREEXISTING_PATH="test/pre-existing.txt"
E2E_PREEXISTING_TEXT="hello from csi hdfs e2e"
E2E_WRITE_TEXT="hello from csi e2e"
E2E_LS_NEEDLE="test"

# ---------- helpers ----------
# The helpers, cleanup() and the whole shared flow live in the common
# core (issue #740) — one implementation, shared by the three drivers.
# shellcheck source=tests/e2e/common/csi-e2e-core.sh
. "${SCRIPT_DIR}/../common/csi-e2e-core.sh"
trap cleanup EXIT

# ---------- preflight ----------
csi_e2e_preflight 0

# Check HDFS Pod
log "checking HDFS Pod in namespace '${HDFS_NAMESPACE}'..."
if ! ${KUBECTL} -n "${HDFS_NAMESPACE}" get pod hdfs >/dev/null 2>&1; then
    fail "HDFS Pod 'hdfs' not found in namespace '${HDFS_NAMESPACE}' — deploy it first:
  kubectl apply -f - <<'EOF'
  apiVersion: v1
  kind: Service
  metadata: {name: hdfs, namespace: ${HDFS_NAMESPACE}}
  spec:
    type: ClusterIP
    selector: {app: hdfs}
    ports:
      - {name: nn-rpc, port: 8020, targetPort: 8020}
      - {name: dn-data, port: 9866, targetPort: 9866}
  ---
  apiVersion: v1
  kind: Pod
  metadata: {name: hdfs, namespace: ${HDFS_NAMESPACE}, labels: {app: hdfs}}
  spec:
    hostname: hdfs
    # Pin to the same node the hdfs Service alias points to (the hostAliases
    # below map hdfs -> <NODE_IP>; the NN advertises hdfs:8020). Multi-node
    # clusters MUST set NODE_NAME; single-node (k3s CI) can omit it.
    ${NODE_SELECTOR}
    hostNetwork: true
    dnsPolicy: ClusterFirstWithHostNet
    # Required only when pulling from a private registry (e.g. multi-node
    # cluster using 10.5.26.11:5000). Public CI doesn't need this — remove
    # the block when applying there.
    imagePullSecrets:
      - name: reg-cred
    hostAliases:
      # hdfs MUST resolve to the LOCAL pod's IP, otherwise dfs clients
      # (and the embedded DN's block-server registration) hit a different
      # node's HDFS instance. With hostNetwork=true the kernel hostname
      # is the node's (e.g. z13), not spec.hostname — and the k8s JVM's
      # getServerPrincipal() / getLocalHostName() calls that hostname.
      # Replace <HDFS_POD_IP> with the node IP where the pod actually runs.
      - hostnames: [hdfs, z11, z12, z13, z14, f11, f12, f13]
        ip: <HDFS_POD_IP>
    containers:
      - name: hdfs
        # dyrnq/hdfs:latest-debian (post-issues #13/#14) renders the XMLs
        # from an entrypoint heredoc and, in simple mode, AUTO-STRIPS the
        # kerberos-only properties (principal/keytab/spnego/
        # dfs.data.transfer.protection/hadoop.rpc.protection + disables
        # block.access.token.enable & security.authorization) via envtoxml's
        # `!remove` sentinel. So mntrs no longer passes any of those env
        # vars — HADOOP_SECURITY_AUTHENTICATION=simple alone strips them.
        #
        # BIND vs ADVERTISE split (the subtle part):
        # The image heredoc sets dfs.namenode.rpc-bind-host=0.0.0.0 (NN
        # bind/advertise decoupled) but has NO dfs.datanode.bind-host, so
        # dfs.datanode.address is BOTH bind and advertise. It expands from
        # __HDFS_HOSTNAME__, so:
        #   * HDFS_HOSTNAME=<FQDN>  -> datanode.address resolves the FQDN via
        #     kube-dns to the Service ClusterIP; under IPVS the ClusterIP is
        #     local (kube-ipvs0) so the DN BINDS its data server to the
        #     ClusterIP. But the NN records the DN's ip_addr as the node IP
        #     (registration RPC source, docker-hdfs#8), so clients connect to
        #     <node-ip>:9866 -> Connection refused -> every write fails with
        #     '1 node(s) are excluded'. Verified broken.
        #   * HDFS_HOSTNAME=hdfs (short) -> hostAliases resolves 'hdfs' to the
        #     node IP (a real local iface) -> the DN binds its data server to
        #     <node-ip>:9866, which is exactly where the NN tells clients to
        #     connect. Verified working.
        # So HDFS_HOSTNAME MUST be the short 'hdfs' (bind to node IP). The
        # ADVERTISED FQDN for cross-namespace clients is supplied separately
        # via the two env overrides below (rpc-address is advertise-only
        # because rpc-bind-host=0.0.0.0; datanode.hostname sets only the
        # DatanodeID.hostName field).
        image: dyrnq/hdfs:latest-debian
        imagePullPolicy: IfNotPresent
        env:
          - {name: HADOOP_SECURITY_AUTHENTICATION, value: simple}
          # SHORT name -> hostAliases -> node IP. Drives the BIND addresses
          # (datanode.address/http(s).address, fs.defaultFS). Do NOT set this
          # to the FQDN here — see the BIND vs ADVERTISE comment above.
          - {name: HDFS_HOSTNAME, value: hdfs}
          # JAVA_TOOL_OPTIONS=-Djava.net.preferIPv4Stack=true fixes the
          # IPv6-only DataNode info-server bind (docker-hdfs#12); the
          # image does NOT default this, hostNetwork pods opt in.
          - {name: JAVA_TOOL_OPTIONS, value: -Djava.net.preferIPv4Stack=true}
          # ADVERTISE the FQDN so cross-namespace clients (the csi-mntrs
          # nodeplugin, which lives in a different namespace) resolve the
          # NN/DN via kube-dns to THIS namespace's Service. Without these,
          # 'hdfs' resolves in the CLIENT's namespace to the wrong Service
          # (often the kerberos one) -> hdfs-native fetches blocks from the
          # wrong DN -> EIO on every read. Single-namespace setups (k3s CI)
          # can drop both overrides and rely on the short 'hdfs'.
          # Replace <HDFS_SERVICE_FQDN> with hdfs.<NS>.svc.cluster.local.
          - {name: HDFS-SITE.XML_dfs.namenode.rpc-address, value: <HDFS_SERVICE_FQDN>:8020}
          - {name: HDFS-SITE.XML_dfs.datanode.hostname, value: <HDFS_SERVICE_FQDN>}
          # hdfs-native hardcodes the DN ip_addr from the NN's LocatedBlock,
          # ignoring dfs.datanode.hostname. The image heredoc does NOT set
          # this client knob; setting it forces the client to re-resolve the
          # DN by hostname (the FQDN above, via kube-dns -> Service -> DNAT
          # to the node IP where the data server actually listens) — required
          # for cross-node block fetch. Harmless on single-node CI.
          - {name: HDFS-SITE.XML_dfs.client.use.datanode.hostname, value: 'true'}
        ports:
          - {containerPort: 8020, name: nn-rpc, hostPort: 8020}
          - {containerPort: 9866, name: dn-data, hostPort: 9866}
          - {containerPort: 9864, name: dn-http, hostPort: 9864}
  EOF

  Then add the Service ClusterIP to /etc/hosts:
    SVC_IP=\$(kubectl -n ${HDFS_NAMESPACE} get svc hdfs -o jsonpath='{.spec.clusterIP}')
    echo \"\$SVC_IP hdfs\" >> /etc/hosts" 1
fi

HDFS_POD_PHASE=$(${KUBECTL} -n "${HDFS_NAMESPACE}" get pod hdfs -o jsonpath='{.status.phase}')
[[ "${HDFS_POD_PHASE}" == "Running" ]] || fail "HDFS Pod is not Running (phase=${HDFS_POD_PHASE})" 1

# kubectl exec defaults to root, but in simple-auth mode the HDFS superuser is
# hdfs. Use su so the process identity matches the superuser for chown/chmod/put.
if ! ${KUBECTL} -n "${HDFS_NAMESPACE}" exec hdfs -- su - hdfs -c "/opt/hadoop/bin/hdfs dfsadmin -report" 2>&1 | grep "Live datanodes" > /dev/null; then
    fail "HDFS Pod is not ready (no live datanode)" 1
fi
log "  HDFS ready ($(${KUBECTL} -n "${HDFS_NAMESPACE}" exec hdfs -- su - hdfs -c "/opt/hadoop/bin/hdfs dfsadmin -report" 2>&1 | grep 'Live datanodes'))"

# ---------- 1. build & push image ----------
if [[ "${SKIP_BUILD:-0}" == "1" ]]; then
    log "[1/10] skip build (SKIP_BUILD=1), using ${IMAGE}"
else
    log "[1/10] building mntrs-csi (glibc)..."
    csi_e2e_build_push_image
fi

# ---------- 2. deploy csi-mntrs ----------
if [[ "${SKIP_DEPLOY:-0}" == "1" ]]; then
    log "[2/10] skip deploy (SKIP_DEPLOY=1)"
else
    log "[2/10] deploying csi-mntrs to ${CSI_NAMESPACE}..."
    csi_e2e_deploy_driver
fi

# ---------- 3. create test data in HDFS ----------
log "[3/10] creating test data in HDFS..."
# The HDFS Pod boots with drwxr-xr-x on / (owner hdfs:supergroup).
# With simple auth, opendal authenticates as the OS user (root inside its
# container), so it can't write to / without this chmod. See
# tests/e2e/common/hdfs-prep.sh for the shared prep rationale.
# shellcheck source=tests/e2e/common/hdfs-prep.sh
. "$(cd "$(dirname "$0")" && pwd)/../common/hdfs-prep.sh"
hdfs_prep_kubectl_simple "${HDFS_NAMESPACE}"
echo "hello from csi hdfs e2e" | ${KUBECTL} -n "${HDFS_NAMESPACE}" exec -i hdfs -- su - hdfs -c "/opt/hadoop/bin/hdfs dfs -put -f - /test/pre-existing.txt" 2>/dev/null
${KUBECTL} -n "${HDFS_NAMESPACE}" exec hdfs -- su - hdfs -c "/opt/hadoop/bin/hdfs dfs -chmod 644 /test/pre-existing.txt" 2>/dev/null || true
${KUBECTL} -n "${HDFS_NAMESPACE}" exec hdfs -- su - hdfs -c "/opt/hadoop/bin/hdfs dfs -ls /test/" 2>/dev/null
log "  test data ready"

# ---------- out-of-band backend probe (issue #706) ----------
# The rebuild phase has to prove the data actually landed in the
# BACKEND before it may claim "the data persisted across pod
# recreation". The pod only ever sees the FUSE mount, and the
# nodeplugin keeps a node-local cache under
# $MNTRS_CACHE_DIR/<encoded volume id> — a pod that reads the right
# bytes out of that cache proves nothing about the backend (that is
# exactly how the phase could pass without anything being persisted).
#
# This hook reads the object straight out of HDFS — through the HDFS
# Pod's own client, i.e. bypassing the FUSE mount and the node-local
# cache — and prints the md5 of the bytes the BACKEND holds. It prints
# NOTHING when the object cannot be read (missing, or a failed read):
# the core reads that as "not there yet" and keeps polling.
#
# The volume root is the HDFS root (STORAGE_URL carries no prefix), so
# the in-pod path /data/<name> maps to the HDFS path /<name>.
csi_e2e_backend_object_md5() {
    local in_pod_path="${1:-}"
    local name tmp
    [ -n "${in_pod_path}" ] || return 0

    name="${in_pod_path#/data/}"
    case "${name}" in
        /*|"") return 0 ;;    # not under the mount point
    esac
    name="${name#/}"

    tmp="$(mktemp)"
    # `hdfs dfs -cat` exits non-zero when the file does not exist (and
    # prints the error to stderr) — that is the "not there yet" case,
    # not a failure of the probe.
    if ! ${KUBECTL} -n "${HDFS_NAMESPACE}" exec hdfs -- \
            su - hdfs -c "/opt/hadoop/bin/hdfs dfs -cat '/${name}'" >"${tmp}" 2>/dev/null; then
        rm -f "${tmp}"
        return 0
    fi
    # Only a non-empty object counts: an empty (or half-written) one is
    # not the data pod 1 wrote, and the core would (correctly) keep
    # polling instead of accepting a truncated upload.
    if [ -s "${tmp}" ]; then
        md5sum "${tmp}" | awk '{print $1}'
    fi
    rm -f "${tmp}"
    return 0
}

# ---------- 4. create PV + PVC + test pod ----------
log "[4/10] creating PV + PVC + test pod..."

cat <<EOF | ${KUBECTL} apply -f -
apiVersion: v1
kind: PersistentVolume
metadata: {name: ${E2E_PV_NAME}, labels: {name: ${E2E_PV_NAME}}}
spec:
  accessModes: [ReadWriteMany]
  capacity: {storage: 10Gi}
  storageClassName: mntrs
  csi:
    driver: csi-mntrs
    volumeHandle: ${E2E_VOLUME_ID}
    volumeAttributes:
      storage: "${STORAGE_URL}"
      dfs.client.use.datanode.hostname: "true"
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: ${E2E_PVC_NAME}, namespace: ${E2E_NAMESPACE}}
spec:
  accessModes: [ReadWriteMany]
  resources: {requests: {storage: 10Gi}}
  storageClassName: mntrs
  selector: {matchLabels: {name: ${E2E_PV_NAME}}}
---
apiVersion: v1
kind: Pod
metadata: {name: ${E2E_POD_NAME}, namespace: ${E2E_NAMESPACE}}
spec:
  restartPolicy: Never
  ${NODE_SELECTOR}
  containers:
  - name: test
    image: busybox:1.37
    command: ["sh", "-c", "sleep 600"]
    volumeMounts: [{name: data, mountPath: /data}]
  volumes:
  - {name: data, persistentVolumeClaim: {claimName: ${E2E_PVC_NAME}}}
EOF
log "  waiting for test pod Ready..."
${KUBECTL} -n "${E2E_NAMESPACE}" wait --for=condition=Ready pod/"${E2E_POD_NAME}" --timeout=120s

# ---------- 5. run e2e tests ----------
log "[5/10] running e2e tests in pod..."
# The suite itself is shared (see csi-e2e-core.sh): the read / write /
# append / 1 MiB / cleanup checks are the same for every backend.
csi_e2e_run_static_phase "${E2E_POD_NAME}"

# ---------- 6. dynamic provision e2e ----------
log "[6/10] dynamic provision e2e (StorageClass.parameters + CreateVolume)..."
csi_e2e_delete_static_volume

log "  creating StorageClass ${DYN_SC_NAME} with parameters..."
cat <<EOF | ${KUBECTL} apply -f -
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata: {name: ${DYN_SC_NAME}}
provisioner: csi-mntrs
reclaimPolicy: Delete
volumeBindingMode: Immediate
parameters:
  storage: "${STORAGE_URL}"
  dfs.client.use.datanode.hostname: "true"
EOF

log "  creating PVC ${DYN_PVC_NAME} (no selector -> K8s will dynamic-provision)..."
csi_e2e_apply_dynamic_pvc

log "  waiting for dynamic PV creation + binding..."
csi_e2e_wait_for_dynamic_bound

# Verify the dynamically-created PV has the right driver and volumeAttributes
csi_e2e_assert_dynamic_pv_basic

log "  creating test pod ${DYN_POD_NAME}..."
csi_e2e_apply_test_pod "${DYN_POD_NAME}" "${DYN_PVC_NAME}"
csi_e2e_wait_pod_ready "${DYN_POD_NAME}" 300s

# Re-run the same read/write suite against the dynamic volume
csi_e2e_run_dynamic_phase_io "${DYN_POD_NAME}"

# ---------- 7. pod rebuild persistence (issue #150) ----------
# Core CSI guarantee: data persists across pod recreation. Same
# PVC, different pod. Exercises the full mntrs-csi publish path
# a second time without rebuilding the StorageClass / PV.
log "[7/10] pod rebuild persistence..."

csi_e2e_run_rebuild_phase

# ---------- 8. volume expansion assertion ----------
# The driver implements neither ControllerExpandVolume nor
# NodeExpandVolume (both return UNIMPLEMENTED) and does not
# advertise EXPAND_VOLUME. Object storage has no filesystem
# capacity to grow, so the behaviour worth asserting is "the volume
# stays the size it was provisioned with".
#
# Issue #744: hdfs.sh had no expansion phase at all, and the two
# scripts that had one "asserted" it in ways that could not fail —
# the kerberos one only logged the result of the resize request,
# the s3 one checked a StorageClass field the *user* wrote.
#
# This script does not send the resize request itself: the request
# mutates a PVC in the cluster the script runs against, and that
# cluster is not always the disposable one a CI job owns. The
# request — and the comparison of the capacity before and after it
# — is done by the s3 and kerberos scripts against the same driver.
# What is checked here is the driver-side answer (the capability
# list the driver hands to the sidecars) and the cluster-side steady
# state.
log "[8/10] volume expansion assertion (the driver implements no expansion)..."

# The driver's own answer: the capability list it hands to the
# sidecars must not contain an expansion capability. This is the
# assertion issue #744 asked for — "on the RPC, not on a K8s
# object". The log line it reads is generated from the very list the
# RPC returns, and the unit tests in csi/mntrs-csi/src/main.rs pin
# the names.
csi_e2e_assert_no_expansion_capability

csi_e2e_assert_provisioned_size

# ---------- 9. CSI protocol conformance (issue #739) ----------
# The e2e assertions above all look at the data path. This phase runs
# the reference conformance suite — csi-sanity, somebody else's
# implementation of the CSI spec's expectations — against the driver
# that is serving this job's volumes, so the Controller RPCs a
# StorageClass depends on are checked at the protocol level against
# HDFS as well.
log "[9/10] CSI protocol conformance (csi-sanity)..."
csi_e2e_run_sanity_phase

# ---------- 10. summary ----------
# `fail` aborts on the first failure, so reaching this point means every
# check passed. The tally is printed here on the success path and by
# cleanup() on the failure path (a failing run never reaches this line).
log "[10/10] e2e done: ${PASS} passed, ${FAIL} failed"
[[ "${FAIL}" -eq 0 ]] || exit 2
exit 0
