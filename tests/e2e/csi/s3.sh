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
# Key prefix used by the dynamically provisioned StorageClass (issue
# #741). The driver's `prefix` parameter is joined between the backend
# URL and the per-PVC path pattern, so the dynamic volume is rooted at
# s3://<bucket>/<DYN_PREFIX>.
DYN_PREFIX="${DYN_PREFIX:-csi-e2e-dyn}"
# The PVC the dynamic StorageClass provisions. `pathPattern` expands to
# the PVC's namespace and name (issue #742), so the object seeding in
# phase 4 needs them before the PVC even exists.
DYN_PVC_NAME="${DYN_PVC_NAME:-mntrs-csi-e2e-dyn}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." >/dev/null 2>&1 && pwd)"
KUBECTL="kubectl --kubeconfig ${KUBECONFIG}"

# ---------- helpers ----------
# Failure accounting (issue #738). `fail` is the script's single abort
# path: it bumps FAIL *before* exiting, so the tally cleanup() prints
# reflects what actually happened. Before this, FAIL was never
# incremented and every run -- including failing ones -- reported
# "0 failed".
PASS=0
FAIL=0

log()  { printf '\033[1;34m[%s]\033[0m %s\n' "$(date +%H:%M:%S)" "$*" >&2; }
fail() { FAIL=$((FAIL + 1)); printf '\033[1;31m[FAIL]\033[0m %s\n' "$*" >&2; exit "${2:-1}"; }
pass() { printf '\033[1;32m[PASS]\033[0m %s\n' "$*" >&2; }

# shellcheck disable=SC2329  # invoked via trap below
cleanup() {
    # Capture the script's exit code BEFORE running any other command
    # (the trap fires on script exit; subsequent commands in this
    # function would otherwise overwrite $? and the real failure mode
    # would be lost).
    local exit_code=$?
    log "cleanup (exit=$exit_code)..."
    # A failing run aborts before the end-of-script summary, so print the
    # tally here — otherwise the log says "0 failed" no matter what went
    # wrong (issue #738).
    if [[ "${exit_code}" -ne 0 ]]; then
        log "  summary: ${PASS} passed, ${FAIL} failed"
    fi
    # KEEP_ON_FAIL=1: on a non-zero exit, leave everything in place so
    # the nodeplugin logs / test pod can be inspected. Without this the
    # CI failure dump (tests/e2e/common/csi-dump-failure.sh) ran against
    # an already-deleted namespace and captured nothing (issue #738).
    if [[ "${KEEP_ON_FAIL:-0}" == "1" && "${exit_code}" -ne 0 ]]; then
        log "  KEEP_ON_FAIL=1: leaving all resources in place for debugging"
        exit "${exit_code}"
    fi
    # Each cleanup line uses `|| true` so set -e from the top of the
    # script remains in effect. The --ignore-not-found + 2>/dev/null
    # suppress noise; || true keeps errexit happy.
    ${KUBECTL} delete pod "${E2E_POD_NAME}" -n "${E2E_NAMESPACE}" --force --grace-period=0 --ignore-not-found 2>/dev/null || true
    ${KUBECTL} delete pvc "${E2E_PVC_NAME}" -n "${E2E_NAMESPACE}" --ignore-not-found 2>/dev/null || true
    ${KUBECTL} delete pv "${E2E_PV_NAME}" --ignore-not-found 2>/dev/null || true
    # Dynamic provision e2e resources (phase 7/8/9)
    ${KUBECTL} delete pod "mntrs-csi-e2e-dyn" -n "${E2E_NAMESPACE}" --force --grace-period=0 --ignore-not-found 2>/dev/null || true
    ${KUBECTL} delete pod "mntrs-csi-e2e-dyn-2" -n "${E2E_NAMESPACE}" --force --grace-period=0 --ignore-not-found 2>/dev/null || true
    ${KUBECTL} delete pvc "mntrs-csi-e2e-dyn" -n "${E2E_NAMESPACE}" --ignore-not-found 2>/dev/null || true
    # PVs created by the dynamic SC have reclaimPolicy=Delete, so the
    # PVC delete above cascades. No explicit PV delete needed.
    ${KUBECTL} delete sc "mntrs-dyn-e2e" --ignore-not-found 2>/dev/null || true
    ${KUBECTL} delete job -n "${MINIO_NAMESPACE}" -l app=mntrs-e2e --ignore-not-found 2>/dev/null || true
    if [[ "${SKIP_DEPLOY:-0}" != "1" && -n "${DEPLOY_DIR:-}" ]]; then
        # --wait=false: the namespace teardown runs through the namespace
        # controller and can stall on a pod that refuses to terminate (a
        # live FUSE mount is a known cause). The cluster is disposable, so
        # don't block the script on it.
        ${KUBECTL} delete -f "${DEPLOY_DIR}/" --ignore-not-found --wait=false 2>/dev/null || true
        rm -rf "${DEPLOY_DIR}"
    fi
    if [[ "${KEEP_MINIO:-0}" != "1" ]]; then
        ${KUBECTL} delete namespace "${MINIO_NAMESPACE}" --ignore-not-found 2>/dev/null || true
    fi
    exit "$exit_code"
}
trap cleanup EXIT

# ---------- preflight ----------
log "preflight..."
command -v kubectl >/dev/null || fail "kubectl not found"
command -v docker  >/dev/null || fail "docker not found"
[[ -f "${KUBECONFIG}" ]] || fail "KUBECONFIG ${KUBECONFIG} not found"
${KUBECTL} get nodes >/dev/null || fail "cannot reach cluster"
log "  cluster reachable: $(${KUBECTL} get nodes -o jsonpath='{range .items[*]}{.metadata.name}{" "}{end}')"

# ---------- 1. build & push image ----------
if [[ "${SKIP_BUILD:-0}" == "1" ]]; then
    log "[1/10] skip build (SKIP_BUILD=1), using ${IMAGE}"
else
    log "[1/10] building mntrs-csi (glibc)..."
    rustup target add x86_64-unknown-linux-gnu 2>/dev/null || true
    (cd "${REPO_ROOT}" && cargo build --release --package mntrs-csi --target x86_64-unknown-linux-gnu)
    cp "${REPO_ROOT}/target/x86_64-unknown-linux-gnu/release/mntrs-csi" "${REPO_ROOT}/docker/csi/mntrs-csi"

    log "  building image ${IMAGE}..."
    (cd "${REPO_ROOT}/docker/csi" && docker build -t "${IMAGE}" .)

    log "  logging in to ${REGISTRY}..."
    echo "${REGISTRY_PASS}" | docker login "${REGISTRY}" -u "${REGISTRY_USER}" --password-stdin

    log "  pushing ${IMAGE}..."
    docker push "${IMAGE}"
fi

# ---------- 2. deploy MinIO ----------
if [[ "${KEEP_MINIO:-0}" == "1" ]] && ${KUBECTL} get namespace "${MINIO_NAMESPACE}" >/dev/null 2>&1; then
    log "[2/10] MinIO namespace ${MINIO_NAMESPACE} already exists, skipping"
else
    log "[2/10] deploying MinIO to ${MINIO_NAMESPACE}..."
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
    log "[3/10] skip deploy (SKIP_DEPLOY=1)"
else
    log "[3/10] deploying csi-mntrs to ${CSI_NAMESPACE}..."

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
    DEPLOY_DIR="$(mktemp -d)"
    SRC="${REPO_ROOT}/csi/deploy/kubernetes/1.20"
    for f in 00-namespace.yaml 01-csidriver.yaml 02-controller-rbac.yaml \
             03-controller.yaml 04-nodeplugin-rbac.yaml 05-nodeplugin.yaml \
             06-storageclass.yaml; do
        sed "s|image: csi-mntrs:latest|image: ${IMAGE}|" \
            "${SRC}/${f}" > "${DEPLOY_DIR}/${f}"
    done
    # Inject imagePullSecrets into the pod spec of the StatefulSet and
    # DaemonSet so the apply below lands with the secret already wired up.
    # This is what avoids the post-apply 30s rolling restart.
    for f in 03-controller.yaml 05-nodeplugin.yaml; do
        sed -i "/^      serviceAccountName: csi-/a\\
      imagePullSecrets:\\
        - name: reg-e2e" \
            "${DEPLOY_DIR}/${f}"
    done

    # Apply 00-namespace.yaml first so the reg-e2e secret we create next
    # lands in a real namespace. Then create the secret, then apply the
    # rest of the manifests.
    log "  creating namespace ${CSI_NAMESPACE}..."
    ${KUBECTL} apply -f "${DEPLOY_DIR}/00-namespace.yaml"

    log "  creating docker-registry secret reg-e2e in ${CSI_NAMESPACE}..."
    ${KUBECTL} -n "${CSI_NAMESPACE}" create secret docker-registry reg-e2e \
        --docker-server="${REGISTRY}" \
        --docker-username="${REGISTRY_USER}" \
        --docker-password="${REGISTRY_PASS}" \
        --docker-email=e2e@example.com \
        --dry-run=client -o yaml | ${KUBECTL} apply -f -

    ${KUBECTL} apply -f "${DEPLOY_DIR}/"

    log "  waiting for csi-mntrs pods Ready..."
    # kubectl wait does NOT wait for the labelled resources to appear; if the
    # pod hasn't been created yet (StatefulSet/DaemonSet controllers are
    # async and can take ~1-2s after apply), wait returns immediately with
    # "no matching resources found" — which our trap then turns into a
    # premature cleanup. Poll for at least one matching pod first, then
    # wait for the Ready condition.
    for label in app=csi-controller-mntrs app=csi-nodeplugin-mntrs; do
        for i in $(seq 1 30); do
            if ${KUBECTL} -n "${CSI_NAMESPACE}" get pod -l "$label" -o name 2>/dev/null | grep . > /dev/null; then
                break
            fi
            sleep 1
        done
        ${KUBECTL} -n "${CSI_NAMESPACE}" wait --for=condition=Ready pod -l "$label" --timeout=120s
    done
fi

# ---------- 4. create test bucket ----------
log "[4/10] creating test bucket ${MINIO_BUCKET}..."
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
          # With `pathPattern` the dynamic volume is rooted one level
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
log "[5/10] creating PV + PVC + test pod..."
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
log "[6/10] running e2e tests in pod..."
# PASS / FAIL are initialized with the helpers at the top of the script,
# so failures in the setup phases are counted as well (issue #738).

assert_in() {
    local desc="$1" needle="$2" haystack="$3"
    if echo "${haystack}" | grep -qF "${needle}"; then
        pass "  ${desc}"
        PASS=$((PASS+1))
    else
        echo "  expected: ${needle}" >&2
        echo "  actual:   ${haystack}" >&2
        fail "  ${desc}" 2
    fi
}

LS_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- ls -la /data)
assert_in "FUSE mount shows pre-existing file" "pre-existing.txt" "${LS_OUT}"

CAT_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- cat /data/pre-existing.txt)
assert_in "read pre-existing file" "hello from csi e2e" "${CAT_OUT}"

${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- \
    sh -c "echo 'hello from csi e2e' > /data/_ci_small.txt" >/dev/null
WRITE_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- cat /data/_ci_small.txt)
assert_in "write + read back small file" "hello from csi e2e" "${WRITE_OUT}"

${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- \
    sh -c "echo 'appended' >> /data/_ci_small.txt" >/dev/null
APPEND_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- cat /data/_ci_small.txt)
assert_in "append works" "appended" "${APPEND_OUT}"

${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- \
    sh -c "dd if=/dev/urandom of=/data/_ci_1m.bin bs=1M count=1 2>/dev/null && \
           dd if=/data/_ci_1m.bin of=/dev/null bs=64K 2>/dev/null && echo OK" >/dev/null
DD_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- \
    sh -c "dd if=/data/_ci_1m.bin of=/dev/null bs=64K 2>&1 | tail -1")
assert_in "1M random write+read" "bytes" "${DD_OUT}"

${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- \
    sh -c "rm -f /data/_ci_small.txt /data/_ci_1m.bin" >/dev/null
LS_FINAL=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${E2E_POD_NAME}" -- ls -la /data)
assert_in "cleanup removed test files" "pre-existing.txt" "${LS_FINAL}"
if echo "${LS_FINAL}" | grep -q "_ci_"; then
    fail "  cleanup left _ci_* files behind" 2
fi
pass "  cleanup removed _ci_* files"

# ---------- 7. dynamic provision e2e ----------
# Clean up the static PV/PVC/pod before the next phase so names don't
# clash and so we can re-use the test pod name with a different volume.
log "[7/10] dynamic provision e2e (StorageClass.parameters + CreateVolume)..."
${KUBECTL} -n "${E2E_NAMESPACE}" delete pod "${E2E_POD_NAME}" --force --grace-period=0 --ignore-not-found 2>/dev/null
${KUBECTL} -n "${E2E_NAMESPACE}" delete pvc "${E2E_PVC_NAME}" --ignore-not-found 2>/dev/null
${KUBECTL} delete pv "${E2E_PV_NAME}" --ignore-not-found 2>/dev/null

DYN_SC_NAME="mntrs-dyn-e2e"
# shellcheck disable=SC2034  # reserved for future use
DYN_PV_NAME="mntrs-csi-e2e-dyn-pv"
DYN_POD_NAME="mntrs-csi-e2e-dyn"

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
cat <<EOF | ${KUBECTL} apply -f -
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: ${DYN_PVC_NAME}, namespace: ${E2E_NAMESPACE}}
spec:
  accessModes: [ReadWriteMany]
  resources: {requests: {storage: 1Gi}}
  storageClassName: ${DYN_SC_NAME}
EOF

log "  waiting for dynamic PV creation + binding..."
for i in $(seq 1 30); do
    PV_NAME=$(${KUBECTL} -n "${E2E_NAMESPACE}" get pvc "${DYN_PVC_NAME}" -o jsonpath='{.spec.volumeName}' 2>/dev/null)
    PV_PHASE=$(${KUBECTL} get pv "${PV_NAME}" -o jsonpath='{.status.phase}' 2>/dev/null)
    if [[ "${PV_PHASE}" == "Bound" ]]; then
        log "  dynamic PV ${PV_NAME} bound in ${i}s"
        break
    fi
    sleep 2
done
[[ "${PV_PHASE}" == "Bound" ]] || fail "dynamic PV never bound (last phase=${PV_PHASE})"

# Verify the dynamically-created PV has the right driver and volumeAttributes
PV_DRIVER=$(${KUBECTL} get pv "${PV_NAME}" -o jsonpath='{.spec.csi.driver}')
assert_in "dynamic PV uses csi-mntrs driver" "csi-mntrs" "${PV_DRIVER}"
PV_HANDLE=$(${KUBECTL} get pv "${PV_NAME}" -o jsonpath='{.spec.csi.volumeHandle}')
log "  volumeHandle: ${PV_HANDLE}"
[[ -n "${PV_HANDLE}" ]] || fail "dynamic PV has empty volumeHandle"
PV_EP=$(${KUBECTL} get pv "${PV_NAME}" -o jsonpath='{.spec.csi.volumeAttributes.endpoint}')
assert_in "dynamic PV inherited endpoint param" "9000" "${PV_EP}"
# Issue #741: the resolved storage URL — backend + prefix — has to
# reach the volume context. Before the fix the `prefix` parameter was
# dropped and this URL was the bare bucket.
PV_STORAGE=$(${KUBECTL} get pv "${PV_NAME}" -o jsonpath='{.spec.csi.volumeAttributes.storage}')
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
PV_PVC_NAME=$(${KUBECTL} get pv "${PV_NAME}" -o jsonpath='{.spec.csi.volumeAttributes.csi\.storage\.k8s\.io/pvc/name}')
assert_in "dynamic PV volume context carries the PVC name" \
    "${DYN_PVC_NAME}" "${PV_PVC_NAME}"
PV_PVC_NS=$(${KUBECTL} get pv "${PV_NAME}" -o jsonpath='{.spec.csi.volumeAttributes.csi\.storage\.k8s\.io/pvc/namespace}')
assert_in "dynamic PV volume context carries the PVC namespace" \
    "${E2E_NAMESPACE}" "${PV_PVC_NS}"

log "  creating test pod ${DYN_POD_NAME}..."
cat <<EOF | ${KUBECTL} apply -f -
apiVersion: v1
kind: Pod
metadata: {name: ${DYN_POD_NAME}, namespace: ${E2E_NAMESPACE}}
spec:
  restartPolicy: Never
  containers:
  - name: test
    image: busybox:1.37
    command: ["sh", "-c", "sleep 600"]
    volumeMounts: [{name: data, mountPath: /data}]
  volumes:
  - {name: data, persistentVolumeClaim: {claimName: ${DYN_PVC_NAME}}}
EOF
${KUBECTL} -n "${E2E_NAMESPACE}" wait --for=condition=Ready pod/"${DYN_POD_NAME}" --timeout=300s

# Re-run the same read/write suite against the dynamic volume
LS_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- ls -la /data)
assert_in "dynamic: FUSE mount shows pre-existing file" "pre-existing.txt" "${LS_OUT}"
CAT_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- cat /data/pre-existing.txt)
assert_in "dynamic: read pre-existing file" "hello from csi e2e" "${CAT_OUT}"
${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- \
    sh -c "echo 'hello from csi e2e' > /data/_ci_small.txt" >/dev/null
WRITE_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- cat /data/_ci_small.txt)
assert_in "dynamic: write + read back" "hello from csi e2e" "${WRITE_OUT}"
${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- \
    sh -c "echo 'appended' >> /data/_ci_small.txt" >/dev/null
APPEND_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- cat /data/_ci_small.txt)
assert_in "dynamic: append" "appended" "${APPEND_OUT}"
${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- \
    sh -c "dd if=/dev/urandom of=/data/_ci_1m.bin bs=1M count=1 2>/dev/null && \
           dd if=/data/_ci_1m.bin of=/dev/null bs=64K 2>/dev/null && echo OK" >/dev/null
DD_OUT=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- \
    sh -c "dd if=/data/_ci_1m.bin of=/dev/null bs=64K 2>&1 | tail -1")
assert_in "dynamic: 1M random write+read" "bytes" "${DD_OUT}"
${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- \
    sh -c "rm -f /data/_ci_small.txt /data/_ci_1m.bin" >/dev/null

# ---------- 8. pod rebuild persistence (issue #150) ----------
# Core CSI guarantee: data persists across pod recreation. Same
# PVC, different pod. Exercises the full mntrs-csi publish path
# a second time without rebuilding the StorageClass / PV.
log "[8/10] pod rebuild persistence..."

# 1. Write 1 MiB random data and capture its md5 inside pod 1.
ORIG_MD5=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- \
    sh -c "dd if=/dev/urandom of=/data/_ci_persist.bin bs=1M count=1 2>/dev/null && \
           md5sum /data/_ci_persist.bin | awk '{print \$1}'")
[[ -n "${ORIG_MD5}" ]] || fail "could not capture original md5 of /data/_ci_persist.bin"
log "  original md5 (pod 1): ${ORIG_MD5}"

# 2. Wait for the FUSE writeback queue to flush. Default
#    --vfs-write-back is 5s, so 10s is a safe upper bound.
#    Without this wait, pod 2 may mount before the data has
#    been uploaded, and the readback fails for the wrong
#    reason (writeback hasn't happened yet) rather than the
#    right reason (CSI driver is broken).
log "  waiting 10s for writeback queue to flush..."
sleep 10

# 3. Delete the pod (keep PVC + PV). The dynamic provision
#    SC has reclaimPolicy=Delete, but that only fires on
#    PVC delete — pod delete is safe.
${KUBECTL} -n "${E2E_NAMESPACE}" delete pod "${DYN_POD_NAME}" \
    --force --grace-period=0 --ignore-not-found

# 4. Wait for the pod to fully terminate.
for i in $(seq 1 30); do
    POD_PHASE=$(${KUBECTL} -n "${E2E_NAMESPACE}" get pod "${DYN_POD_NAME}" \
        -o jsonpath='{.status.phase}' 2>/dev/null || echo "")
    if [[ -z "${POD_PHASE}" || "${POD_PHASE}" == "Succeeded" || "${POD_PHASE}" == "Failed" ]]; then
        break
    fi
    sleep 1
done
log "  pod 1 terminated after ${i}s"

# 5. Verify the PVC is still Bound.
PVC_PHASE=$(${KUBECTL} -n "${E2E_NAMESPACE}" get pvc "${DYN_PVC_NAME}" \
    -o jsonpath='{.status.phase}')
[[ "${PVC_PHASE}" == "Bound" ]] || fail "PVC went ${PVC_PHASE} after pod delete (expected Bound)"
log "  PVC still Bound: ${DYN_PVC_NAME}"

# 6. Create a new pod with the SAME PVC. Different name to
#    avoid the kubelet's name-reuse race.
DYN_POD_NAME_2="mntrs-csi-e2e-dyn-2"
cat <<EOF | ${KUBECTL} apply -f -
apiVersion: v1
kind: Pod
metadata: {name: ${DYN_POD_NAME_2}, namespace: ${E2E_NAMESPACE}}
spec:
  restartPolicy: Never
  containers:
  - name: test
    image: busybox:1.37
    command: ["sh", "-c", "sleep 600"]
    volumeMounts: [{name: data, mountPath: /data}]
  volumes:
  - {name: data, persistentVolumeClaim: {claimName: ${DYN_PVC_NAME}}}
EOF
${KUBECTL} -n "${E2E_NAMESPACE}" wait --for=condition=Ready pod/"${DYN_POD_NAME_2}" --timeout=300s \
    || fail "rebuild pod never became Ready"

# 7. Read the file back from pod 2. The CSI driver must
#    re-publish the same remote path on the new mount, and
#    the FUSE must serve the data from the backend (not from
#    a stale local cache that pod 1 may have populated).
NEW_MD5=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME_2}" -- \
    md5sum /data/_ci_persist.bin | awk '{print $1}')
log "  new md5 (pod 2): ${NEW_MD5}"
[[ "${NEW_MD5}" == "${ORIG_MD5}" ]] || \
    fail "md5 mismatch after pod rebuild: ${ORIG_MD5} != ${NEW_MD5} (data NOT persisted across pod recreation)"

pass "  data persisted across pod rebuild (md5 match)"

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
log "[9/10] volume expansion assertion (the driver implements no expansion)..."
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../common/csi-expansion-assert.sh"

# The driver's own answer: the capability list it hands to the
# sidecars must not contain an expansion capability. This is the
# assertion issue #744 asked for — "on the RPC, not on a K8s
# object". The log line it reads is generated from the very list the
# RPC returns, and the unit tests in csi/mntrs-csi/src/main.rs pin
# the names.
if ! csi_assert_no_expand_capability "${CSI_NAMESPACE}"; then
    fail "  the driver advertises volume expansion" 2
fi
pass "  the driver does not advertise expansion"
PASS=$((PASS+1))

# The StorageClass is part of the same story, but it is a *user*
# setting, not a driver capability: it says the user did not opt
# into expansion.
ALLOW_EXPAND=$(${KUBECTL} get sc "${DYN_SC_NAME}" -o jsonpath='{.allowVolumeExpansion}' 2>/dev/null)
log "  StorageClass ${DYN_SC_NAME}.allowVolumeExpansion = ${ALLOW_EXPAND:-<unset>} (a user setting, not a driver capability)"
[[ "${ALLOW_EXPAND}" != "true" ]] || \
    fail "  the e2e's StorageClass opts into expansion, but the driver implements none" 2

SIZE_BEFORE=$(csi_pvc_size "${E2E_NAMESPACE}" "${DYN_PVC_NAME}")
log "  size before the resize request: ${SIZE_BEFORE:-<none>}"

# The resize request. The API server rejects it when the
# StorageClass does not allow expansion; when the request does get
# through, the external-resizer gets UNIMPLEMENTED from the driver
# and the volume stays the size it was.
RESIZE_ERR=$(${KUBECTL} -n "${E2E_NAMESPACE}" patch pvc "${DYN_PVC_NAME}" --type=json \
    -p='[{"op":"replace","path":"/spec.resources/requests/storage","value":"2Gi"}]' 2>&1 || true)
log "  resize request: ${RESIZE_ERR}"

if ! csi_assert_size_unchanged "${E2E_NAMESPACE}" "${DYN_PVC_NAME}" "${SIZE_BEFORE}"; then
    fail "  the volume changed size although the driver implements no expansion" 2
fi
pass "  the volume did not grow (the driver implements no expansion)"
PASS=$((PASS+1))

# ---------- 10. summary ----------
# `fail` aborts on the first failure, so reaching this point means every
# check passed. The tally is printed here on the success path and by
# cleanup() on the failure path (a failing run never reaches this line).
log "[10/10] e2e done: ${PASS} passed, ${FAIL} failed"
[[ "${FAIL}" -eq 0 ]] || exit 2
exit 0
