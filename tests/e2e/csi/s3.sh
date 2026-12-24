#!/usr/bin/env bash
#
# End-to-end test: mntrs CSI driver + S3 backend (MinIO) on a real K8s cluster.
#
# What it does:
#   1. Builds mntrs-csi (glibc) + pushes it to $REGISTRY
#   2. Deploys MinIO (StatefulSet + Service + PV/PVC) in $MINIO_NAMESPACE
#   3. Deploys csi-mntrs (namespace, RBAC, controller, nodeplugin) in $CSI_NAMESPACE
#      using the pushed image, with imagePullSecrets wired up
#   4. Creates a test bucket and a pre-existing object in MinIO
#   5. Creates a static PV + PVC + test pod using the mntrs CSI driver
#   6. Runs read/write/append/cleanup operations against the FUSE mount
#   7. Tears everything down
#
# Required env:
#   KUBECONFIG                Path to kubeconfig
#
# Optional env (with defaults):
#   REGISTRY                  Private registry host:port (default: 10.5.26.11:5000)
#   REGISTRY_USER             Registry username (default: test)
#   REGISTRY_PASS             Registry password (default: test)
#   IMAGE_TAG                 Image tag (default: dev)
#   MNIO_IMAGE                S3 storage image (default: pgsty/silo:latest)
#                             Variable name kept as MNIO_IMAGE for backward
#                             compat with callers that pass it explicitly.
#                             Image is pgsty/silo — the community-maintained
#                             MinIO fork (drop-in compatible). Upstream
#                             minio/minio:latest is no longer pullable.
#   MNIO_NAMESPACE            Namespace for the S3 storage (default: minio)
#   MNIO_ROOT_USER            Root user (default: minioadmin)
#   MNIO_ROOT_PASSWORD        Root password (default: minioadmin)
#   MNIO_BUCKET               Bucket name (default: mntrs-csi-e2e)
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
# the S3-specific part: the MinIO fixture, the bucket, the S3
# volumeAttributes and the MinIO teardown.
#
set -euo pipefail

# ---------- configuration ----------
KUBECONFIG="${KUBECONFIG:?KUBECONFIG must be set}"
REGISTRY="${REGISTRY:-10.5.26.11:5000}"
REGISTRY_USER="${REGISTRY_USER:-test}"
REGISTRY_PASS="${REGISTRY_PASS:-test}"
IMAGE_TAG="${IMAGE_TAG:-dev}"
IMAGE="${IMAGE:-${REGISTRY}/mntrs-csi:${IMAGE_TAG}}"

MINIO_IMAGE="${MINIO_IMAGE:-pgsty/silo:latest}"
MINIO_NAMESPACE="${MINIO_NAMESPACE:-minio}"
MINIO_ROOT_USER="${MINIO_ROOT_USER:-minioadmin}"
MINIO_ROOT_PASSWORD="${MINIO_ROOT_PASSWORD:-minioadmin}"
MINIO_BUCKET="${MINIO_BUCKET:-mntrs-csi-e2e}"
# Override the auto-discovered MinIO endpoint. Useful for CI services or
# when the e2e job pod can't reach the in-cluster MinIO service (e.g. via
# hostNetwork / firewall). Format: http://host:port (no trailing slash).
MINIO_ENDPOINT="${MINIO_ENDPOINT:-}"
# MINIO_PV_SIZE removed — MinIO uses emptyDir, no PV needed

CSI_NAMESPACE="${CSI_NAMESPACE:-csi-mntrs}"
E2E_NAMESPACE="${E2E_NAMESPACE:-default}"
E2E_PV_NAME="${E2E_PV_NAME:-mntrs-csi-e2e-pv}"
E2E_PVC_NAME="${E2E_PVC_NAME:-mntrs-csi-e2e-pvc}"
E2E_POD_NAME="${E2E_POD_NAME:-mntrs-csi-e2e}"
E2E_VOLUME_ID="${E2E_VOLUME_ID:-e2e-vol}"
# The backend root URL of the static volume. The dynamic StorageClass
# uses the same value; the driver joins the prefix and the path
# pattern onto it (issue #741 / #742).
STORAGE_URL="s3://${MINIO_BUCKET}"
# Key prefix used by the dynamically provisioned StorageClass (issue
# #741). The driver's `prefix` parameter is joined between the backend
# URL and the per-PVC path pattern, so the dynamic volume is rooted at
# s3://<bucket>/<DYN_PREFIX>.
DYN_PREFIX="${DYN_PREFIX:-csi-e2e-dyn}"
# The PVC the dynamic StorageClass provisions. `pathPattern` expands to
# the PVC's namespace and name (issue #742), so the object seeding in
# phase 4 needs them before the PVC even exists.
DYN_PVC_NAME="${DYN_PVC_NAME:-mntrs-csi-e2e-dyn}"

DYN_SC_NAME="mntrs-dyn-e2e"
DYN_POD_NAME="mntrs-csi-e2e-dyn"
DYN_POD_NAME_2="mntrs-csi-e2e-dyn-2"

# The content of the I/O suite (see csi-e2e-core.sh).
E2E_PREEXISTING_DESC="FUSE mount shows pre-existing file"
E2E_PREEXISTING_PATH="pre-existing.txt"
E2E_PREEXISTING_TEXT="hello from csi e2e"
E2E_WRITE_TEXT="hello from csi e2e"
E2E_LS_NEEDLE="pre-existing.txt"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." >/dev/null 2>&1 && pwd)"
KUBECTL="kubectl --kubeconfig ${KUBECONFIG}"

# ---------- backend cleanup ----------
# The MinIO fixture is this driver's own resource: the bucket job and
# (unless KEEP_MINIO=1) the namespace it lives in. The rest of the
# teardown is shared (see csi-e2e-core.sh).
csi_e2e_cleanup_backend() {
    ${KUBECTL} delete job -n "${MINIO_NAMESPACE}" -l app=mntrs-e2e --ignore-not-found 2>/dev/null || true
    if [[ "${KEEP_MINIO:-0}" != "1" ]]; then
        ${KUBECTL} delete namespace "${MINIO_NAMESPACE}" --ignore-not-found 2>/dev/null || true
    fi
}

# ---------- helpers ----------
# The helpers, cleanup() and the whole shared flow live in the common
# core (issue #740) — one implementation, shared by the three drivers.
# shellcheck source=tests/e2e/common/csi-e2e-core.sh
. "${SCRIPT_DIR}/../common/csi-e2e-core.sh"
trap cleanup EXIT

# ---------- preflight ----------
csi_e2e_preflight 1

# ---------- 1. build & push image ----------
if [[ "${SKIP_BUILD:-0}" == "1" ]]; then
    log "[1/11] skip build (SKIP_BUILD=1), using ${IMAGE}"
else
    log "[1/11] building mntrs-csi (glibc)..."
    csi_e2e_build_push_image
fi

# ---------- 2. deploy MinIO ----------
if [[ "${KEEP_MINIO:-0}" == "1" ]] && ${KUBECTL} get namespace "${MINIO_NAMESPACE}" >/dev/null 2>&1; then
    log "[2/11] MinIO namespace ${MINIO_NAMESPACE} already exists, skipping"
else
    log "[2/11] deploying MinIO to ${MINIO_NAMESPACE}..."
    cat <<EOF | ${KUBECTL} apply -f -
apiVersion: v1
kind: Namespace
metadata: {name: ${MINIO_NAMESPACE}}
---
apiVersion: v1
kind: Service
metadata: {name: minio, namespace: ${MINIO_NAMESPACE}}
spec:
  ports: [{name: api, port: 9000, targetPort: 9000}]
  selector: {app: minio}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: minio, namespace: ${MINIO_NAMESPACE}}
spec:
  replicas: 1
  selector: {matchLabels: {app: minio}}
  template:
    metadata: {labels: {app: minio}}
    spec:
      containers:
      - name: minio
        image: ${MINIO_IMAGE}
        args: ["server", "/data", "--address", ":9000"]
        env:
        - {name: MINIO_ROOT_USER,    value: "${MINIO_ROOT_USER}"}
        - {name: MINIO_ROOT_PASSWORD, value: "${MINIO_ROOT_PASSWORD}"}
        ports: [{containerPort: 9000}]
        volumeMounts: [{name: data, mountPath: /data}]
        readinessProbe:
          tcpSocket: {port: 9000}
          initialDelaySeconds: 5
          periodSeconds: 5
      volumes:
      - name: data
        emptyDir: {}
EOF
    log "  waiting for MinIO pod Ready..."
    ${KUBECTL} wait -n "${MINIO_NAMESPACE}" --for=condition=Available deploy/minio --timeout=120s
fi

# ---------- 3. deploy csi-mntrs ----------
if [[ "${SKIP_DEPLOY:-0}" == "1" ]]; then
    log "[3/11] skip deploy (SKIP_DEPLOY=1)"
else
    log "[3/11] deploying csi-mntrs to ${CSI_NAMESPACE}..."

    # Pre-create the docker-registry secret so the pod templates can
    # reference it directly. Earlier versions of this script did
    # `kubectl apply` (without imagePullSecrets) and then `kubectl patch`
    # to add the secret afterwards. That patch mutates the DaemonSet /
    # StatefulSet pod template, which k3s's controller picks up on its
    # next 30s ResyncPeriod reconcile — long after `kubectl wait` reports
    # the pods Ready. The rolling restart then tears csi.sock down
    # mid-test and the dynamic mount RPCs land on a closed socket
    # (visible in the k3s journal as 13×
    #   "MountVolume.MountDevice failed ... use of closed network connection"
    # and eventually
    #   "driver name csi-mntrs not found in the list of registered CSI
    #    drivers").
    csi_e2e_deploy_driver
fi

# ---------- 4. create test bucket ----------
log "[4/11] creating test bucket ${MINIO_BUCKET}..."
# Always use the in-cluster MinIO endpoint for the create-bucket job, which
# runs inside k3s and cannot reach host-level endpoints like localhost:9000.
MINIO_POD_IP=$(${KUBECTL} -n "${MINIO_NAMESPACE}" get pod -l app=minio -o jsonpath='{.items[0].status.podIP}')
MINIO_POD_EP="http://${MINIO_POD_IP}:9000"
log "  MinIO pod IP: ${MINIO_POD_IP}"
if [[ -n "${MINIO_ENDPOINT}" ]]; then
    log "  (MINIO_ENDPOINT override ${MINIO_ENDPOINT} ignored for in-cluster job)"
fi
# Strip http:// or https:// prefix for the Host header
# Use pod endpoint host for the create-bucket job Host header
MINIO_HOST=$(echo "${MINIO_POD_EP}" | sed -E 's|^https?://||')

${KUBECTL} -n "${MINIO_NAMESPACE}" delete job create-bucket --ignore-not-found 2>/dev/null
cat <<EOF | ${KUBECTL} apply -f -
apiVersion: batch/v1
kind: Job
metadata: {name: create-bucket, namespace: ${MINIO_NAMESPACE}}
spec:
  template:
    spec:
      restartPolicy: Never
      containers:
      - name: c
        image: python:3.12-alpine
        command: ["python3", "-u", "-c"]
        args:
        - |
          import urllib.request, hashlib, hmac, datetime
          MINIO = "${MINIO_POD_EP}"
          AK, SK = "${MINIO_ROOT_USER}", "${MINIO_ROOT_PASSWORD}"
          REGION = "us-east-1"
          def sign(k,m): return hmac.new(k, m.encode(), hashlib.sha256).digest()
          def sigv4(method, path, body=b"", query=""):
              now = datetime.datetime.utcnow()
              amzdate = now.strftime("%Y%m%dT%H%M%SZ")
              datestamp = now.strftime("%Y%m%d")
              ph = hashlib.sha256(body).hexdigest()
              ch = "host:${MINIO_HOST}\nx-amz-content-sha256:"+ph+"\nx-amz-date:"+amzdate+"\n"
              sh = "host;x-amz-content-sha256;x-amz-date"
              cr = method+"\n"+path+"\n"+query+"\n"+ch+"\n"+sh+"\n"+ph
              cs = datestamp+"/"+REGION+"/s3/aws4_request"
              sts = "AWS4-HMAC-SHA256\n"+amzdate+"\n"+cs+"\n"+hashlib.sha256(cr.encode()).hexdigest()
              kd = sign(("AWS4"+SK).encode(), datestamp)
              kr = sign(kd, REGION)
              ks = sign(kr, "s3")
              kk = sign(ks, "aws4_request")
              sig = hmac.new(kk, sts.encode(), hashlib.sha256).hexdigest()
              return {
                  "x-amz-date": amzdate,
                  "x-amz-content-sha256": ph,
                  "Authorization": "AWS4-HMAC-SHA256 Credential="+AK+"/"+cs+", SignedHeaders="+sh+", Signature="+sig,
              }
          def req(method, path, body=b""):
              h = sigv4(method, path, body)
              if body: h["Content-Length"] = str(len(body))
              r = urllib.request.Request(MINIO+path, data=body if body else None, method=method, headers=h)
              try:
                  resp = urllib.request.urlopen(r, timeout=10)
                  return resp.status
              except urllib.error.HTTPError as e:
                  return e.code
          c = req("PUT", "/${MINIO_BUCKET}/", b"")
          if c != 200: raise SystemExit(f"create bucket failed: {c}")
          c = req("PUT", "/${MINIO_BUCKET}/pre-existing.txt", b"hello from csi e2e\n")
          if c != 200: raise SystemExit(f"upload failed: {c}")
          # The dynamically provisioned volume is rooted at
          # s3://<bucket>/<DYN_PREFIX> (issue #741) — seed it too, so
          # the dynamic pod sees a pre-existing file there.
          c = req("PUT", "/${MINIO_BUCKET}/${DYN_PREFIX}/pre-existing.txt", b"hello from csi e2e\n")
          if c != 200: raise SystemExit(f"prefixed upload failed: {c}")
          # With \`pathPattern\` the dynamic volume is rooted one level
          # deeper: s3://<bucket>/<DYN_PREFIX>/<namespace>/<pvc>
          # (issue #742). Seed that path as well, otherwise the
          # dynamic pod mounts an empty volume and the "pre-existing
          # file" assertions would prove nothing.
          c = req("PUT", "/${MINIO_BUCKET}/${DYN_PREFIX}/${E2E_NAMESPACE}/${DYN_PVC_NAME}/pre-existing.txt", b"hello from csi e2e\n")
          if c != 200: raise SystemExit(f"path-pattern upload failed: {c}")
          print("bucket + pre-existing.txt ready")
EOF
${KUBECTL} -n "${MINIO_NAMESPACE}" wait --for=condition=Complete job/create-bucket --timeout=60s
log "  bucket ready"

# ---------- 5. create PV + PVC + test pod ----------
log "[5/11] creating PV + PVC + test pod..."
# Always use the in-cluster MinIO service for K8s resources (PV/PVC/StorageClass),
# since the CSI driver pods run inside k3s and need a cluster-reachable endpoint.
MINIO_SVC_IP=$(${KUBECTL} -n "${MINIO_NAMESPACE}" get svc minio -o jsonpath='{.spec.clusterIP}')
MINIO_ENDPOINT="http://${MINIO_SVC_IP}:9000"
log "  MinIO service IP: ${MINIO_SVC_IP}"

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
      storage: "s3://${MINIO_BUCKET}"
      region: "us-east-1"
      endpoint: "${MINIO_ENDPOINT}"
      access-key: "${MINIO_ROOT_USER}"
      secret-key: "${MINIO_ROOT_PASSWORD}"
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

# ---------- 6. run e2e tests ----------
log "[6/11] running e2e tests in pod..."
csi_e2e_run_static_phase "${E2E_POD_NAME}"

# ---------- 7. dynamic provision e2e ----------
# Clean up the static PV/PVC/pod before the next phase so names don't
# clash and so we can re-use the test pod name with a different volume.
log "[7/11] dynamic provision e2e (StorageClass.parameters + CreateVolume)..."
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
  storage: "s3://${MINIO_BUCKET}"
  # Issue #741: the prefix is joined between the backend URL and the
  # per-PVC path pattern. Before this fix it was silently dropped and
  # the volume was rooted at the bucket root.
  prefix: "${DYN_PREFIX}"
  # Issue #742: the path pattern is the per-PVC suffix. It expands to
  # the PVC's namespace and name — the csi-provisioner passes them in
  # as request parameters (--extra-create-metadata).
  pathPattern: "\${.PVC.namespace}/\${.PVC.name}"
  region: "us-east-1"
  endpoint: "${MINIO_ENDPOINT}"
  access-key: "${MINIO_ROOT_USER}"
  secret-key: "${MINIO_ROOT_PASSWORD}"
EOF

log "  creating PVC ${DYN_PVC_NAME} (no selector → K8s will dynamic-provision)..."
csi_e2e_apply_dynamic_pvc

log "  waiting for dynamic PV creation + binding..."
csi_e2e_wait_for_dynamic_bound

# Verify the dynamically-created PV has the right driver and volumeAttributes
csi_e2e_assert_dynamic_pv_basic
PV_EP=$(${KUBECTL} get pv "${DYN_PV_NAME}" -o jsonpath='{.spec.csi.volumeAttributes.endpoint}')
assert_in "dynamic PV inherited endpoint param" "9000" "${PV_EP}"
# Issue #741: the resolved storage URL — backend + prefix — has to
# reach the volume context. Before the fix the `prefix` parameter was
# dropped and this URL was the bare bucket.
PV_STORAGE=$(${KUBECTL} get pv "${DYN_PV_NAME}" -o jsonpath='{.spec.csi.volumeAttributes.storage}')
log "  resolved storage URL: ${PV_STORAGE}"
assert_in "dynamic PV storage URL includes the prefix" \
    "s3://${MINIO_BUCKET}/${DYN_PREFIX}" "${PV_STORAGE}"
# Issue #742: the path pattern expands to the PVC's namespace and name.
# The full URL — backend + prefix + expanded pattern — is what the node
# stage mounts, so this is the assertion that the expansion actually
# happened with the *real* PVC identity, not just with a literal.
EXPECTED_STORAGE="s3://${MINIO_BUCKET}/${DYN_PREFIX}/${E2E_NAMESPACE}/${DYN_PVC_NAME}"
assert_in "dynamic PV storage URL expands the pathPattern" \
    "${EXPECTED_STORAGE}" "${PV_STORAGE}"
# The provisioner hands the PVC identity to the driver as request
# parameters (--extra-create-metadata); they have to survive into the
# volume context.
PV_PVC_NAME=$(${KUBECTL} get pv "${DYN_PV_NAME}" -o jsonpath='{.spec.csi.volumeAttributes.csi\.storage\.k8s\.io/pvc/name}')
assert_in "dynamic PV volume context carries the PVC name" \
    "${DYN_PVC_NAME}" "${PV_PVC_NAME}"
PV_PVC_NS=$(${KUBECTL} get pv "${DYN_PV_NAME}" -o jsonpath='{.spec.csi.volumeAttributes.csi\.storage\.k8s\.io/pvc/namespace}')
assert_in "dynamic PV volume context carries the PVC namespace" \
    "${E2E_NAMESPACE}" "${PV_PVC_NS}"

log "  creating test pod ${DYN_POD_NAME}..."
csi_e2e_apply_test_pod "${DYN_POD_NAME}" "${DYN_PVC_NAME}"
csi_e2e_wait_pod_ready "${DYN_POD_NAME}" 300s

# Re-run the same read/write suite against the dynamic volume
csi_e2e_run_dynamic_phase_io "${DYN_POD_NAME}"

# ---------- 8. pod rebuild persistence (issue #150) ----------
# Core CSI guarantee: data persists across pod recreation. Same
# PVC, different pod. Exercises the full mntrs-csi publish path
# a second time without rebuilding the StorageClass / PV.
log "[8/11] pod rebuild persistence..."
csi_e2e_run_rebuild_phase

# ---------- 9. volume expansion assertion ----------
# The driver implements neither ControllerExpandVolume nor
# NodeExpandVolume (both return UNIMPLEMENTED) and does not
# advertise EXPAND_VOLUME. Object storage has no filesystem
# capacity to grow, so the behaviour worth asserting is "the
# volume stays the size it was provisioned with".
#
# Issue #744: the old assertion here read the StorageClass's
# allowVolumeExpansion field — a field the *user* wrote. It said
# nothing about the driver: even if the driver started advertising
# EXPAND_VOLUME tomorrow, that check would have stayed green. The
# size comparison below is about the driver.
log "[9/11] volume expansion assertion (the driver implements no expansion)..."
csi_e2e_assert_no_expansion_capability

# The StorageClass is part of the same story, but it is a *user*
# setting, not a driver capability: it says the user did not opt
# into expansion.
ALLOW_EXPAND=$(${KUBECTL} get sc "${DYN_SC_NAME}" -o jsonpath='{.allowVolumeExpansion}' 2>/dev/null)
log "  StorageClass ${DYN_SC_NAME}.allowVolumeExpansion = ${ALLOW_EXPAND:-<unset>} (a user setting, not a driver capability)"
[[ "${ALLOW_EXPAND}" != "true" ]] || \
    fail "  the e2e's StorageClass opts into expansion, but the driver implements none" 2

csi_e2e_assert_size_unchanged_after_resize

# ---------- 10. CSI protocol conformance (issue #739) ----------
# The e2e assertions above all look at the data path. This phase runs
# the reference conformance suite — csi-sanity, somebody else's
# implementation of the CSI spec's expectations — against the driver
# that is serving this job's volumes, so the Controller RPCs a
# StorageClass depends on are checked at the protocol level against
# S3 as well.
log "[10/11] CSI protocol conformance (csi-sanity)..."
csi_e2e_run_sanity_phase

# ---------- 11. summary ----------
# `fail` aborts on the first failure, so reaching this point means every
# check passed. The tally is printed here on the success path and by
# cleanup() on the failure path (a failing run never reaches this line).
log "[11/11] e2e done: ${PASS} passed, ${FAIL} failed"
[[ "${FAIL}" -eq 0 ]] || exit 2
exit 0
