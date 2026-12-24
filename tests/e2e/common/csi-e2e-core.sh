#!/usr/bin/env bash
#
# tests/e2e/common/csi-e2e-core.sh
#
# The backend-independent half of the CSI e2e drivers (issue #740).
#
# The three drivers — tests/e2e/csi/{s3,hdfs,hdfs-kerberos}.sh — were
# 2150 lines of near-verbatim duplication: the helpers, the cleanup(),
# the image build, the driver deploy, the static PV/PVC/pod, the
# read/write/append/1M/cleanup assertion suite, the dynamic provisioning
# phase, the pod-rebuild persistence phase and the expansion assertion
# were copy-pasted three times. Adding a fourth backend meant copying
# ~600 more lines.
#
# What lives here is everything that does NOT depend on the backend. A
# driver now only keeps:
#
#   * its own configuration and its own backend fixture (MinIO, the HDFS
#     Pod, the Kerberos initContainer injection);
#   * the SC / PV manifests — they carry the backend's credentials, its
#     endpoint and its principal, so they are the backend's own;
#   * the backend-specific part of cleanup().
#
# Adding a fifth backend is a handful of lines instead of ~600.
#
# Usage (sourced by a driver):
#
#   . "${SCRIPT_DIR}/../common/csi-e2e-core.sh"
#   trap cleanup EXIT
#
# The driver must set these before it sources this file (they are read
# by the functions, not at source time, so the order is not critical —
# but the values must exist before the first call):
#
#   KUBECTL               the kubectl command line, e.g. "kubectl --kubeconfig ..."
#   KUBECONFIG            path to the kubeconfig
#   REPO_ROOT             the repository root
#   CSI_NAMESPACE         namespace csi-mntrs is deployed into
#   E2E_NAMESPACE         namespace the test volume + pod live in
#   E2E_PV_NAME           the static PV
#   E2E_PVC_NAME          the static PVC
#   E2E_POD_NAME          the static test pod
#   E2E_VOLUME_ID         the static volumeHandle
#   STORAGE_URL           the backend root URL of the static volume
#   DYN_SC_NAME           the dynamically provisioned StorageClass
#   DYN_PVC_NAME          the dynamically provisioned PVC
#   DYN_POD_NAME          the test pod on the dynamic volume
#   DYN_POD_NAME_2        the rebuild pod on the dynamic volume
#   NODE_SELECTOR         "nodeName: <node>" or "" — pins the test pods
#   IMAGE / REGISTRY / REGISTRY_USER / REGISTRY_PASS / REPO_ROOT
#
#   and the three content knobs of the I/O suite:
#
#   E2E_PREEXISTING_DESC   description of the "the mount shows the
#                          pre-existing entry" assertion
#   E2E_PREEXISTING_PATH   the pre-existing file, relative to /data
#                          (e.g. "pre-existing.txt" or
#                          "test/pre-existing.txt")
#   E2E_PREEXISTING_TEXT   the marker inside the pre-existing file
#   E2E_WRITE_TEXT         the marker the write test writes
#   E2E_LS_NEEDLE          the marker the listing assertion looks for
#
# A driver may also define three optional hooks. All of them are looked
# up at the moment they are needed (at cleanup time / at deploy time /
# in the rebuild phase), so they can be defined either before or after
# this file is sourced:
#
#   csi_e2e_cleanup_backend()        the driver's own resources (e.g.
#                                    the MinIO job + namespace)
#   csi_e2e_deploy_driver_extra()    the driver's extra deploy
#                                    injection (e.g. the kerberos
#                                    initContainers + RBAC)
#   csi_e2e_backend_object_md5()     the driver's out-of-band read of
#                                    one object: prints the md5 of the
#                                    object's bytes as the BACKEND sees
#                                    them (bypassing the FUSE mount and
#                                    the node-local cache), and prints
#                                    nothing when the backend has no
#                                    such object. The pod-rebuild
#                                    phase polls it to wait for the
#                                    data to actually reach the
#                                    backend instead of sleeping a
#                                    fixed 10 s (issue #706). A driver
#                                    that cannot read its backend out
#                                    of band simply does not define it
#                                    — the phase then keeps the fixed
#                                    wait.
#
# Exit codes:
#   0  success
#   1  setup failure (build, push, deploy)
#   2  test failure (e2e operation mismatch)
#

# Guard against double-include.
if [[ -n "${__CSI_E2E_CORE_LOADED:-}" ]]; then
    return 0 2>/dev/null || true
fi
__CSI_E2E_CORE_LOADED=1

# The expansion assertions live next to this file; they are shared by
# every driver too (issue #744 put them in a common/ helper).
# shellcheck source=tests/e2e/common/csi-expansion-assert.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)/csi-expansion-assert.sh"

# The csi-sanity phase lives next to this file too: which RPCs it
# covers and which specs it skips is the same for every backend
# (issue #739 put the protocol conformance run in a common/ helper).
# shellcheck source=tests/e2e/common/csi-sanity-assert.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)/csi-sanity-assert.sh"

# ---------- counters ----------
# Failure accounting (issue #738). `fail` is the script's single abort
# path: it bumps FAIL *before* exiting, so the tally cleanup() prints
# reflects what actually happened. Before that fix, FAIL was never
# incremented and every run -- including failing ones -- reported
# "0 failed".
#
# `pass` bumps PASS itself. Before the unification (issue #740) each
# driver had its own idea of when to count a passing check: the
# kerberos driver counted the "cleanup left no _ci_* files" check and
# the s3 / hdfs drivers printed the very same line without counting
# it, so the three jobs reported different tallies for the same set of
# checks. Now every PASS line counts exactly once.
PASS=0
FAIL=0

# ---------- helpers ----------
log()  { printf '\033[1;34m[%s]\033[0m %s\n' "$(date +%H:%M:%S)" "$*" >&2; }
fail() { FAIL=$((FAIL + 1)); printf '\033[1;31m[FAIL]\033[0m %s\n' "$*" >&2; exit "${2:-1}"; }
pass() { printf '\033[1;32m[PASS]\033[0m %s\n' "$*" >&2; PASS=$((PASS + 1)); }

# Assert that `haystack` contains `needle`.
#
# $1 = description, $2 = the needle, $3 = the haystack
assert_in() {
    local desc="$1" needle="$2" haystack="$3"
    if echo "${haystack}" | grep -qF "${needle}"; then
        pass "  ${desc}"
    else
        echo "  expected: ${needle}" >&2
        echo "  actual:   ${haystack}" >&2
        fail "  ${desc}" 2
    fi
}

# Assert that `actual` is exactly `expected`.
#
# $1 = description, $2 = the expected value, $3 = the actual value
assert_eq() {
    local desc="$1" expected="$2" actual="$3"
    if [[ "${expected}" == "${actual}" ]]; then
        pass "  ${desc}"
    else
        echo "  expected: ${expected}" >&2
        echo "  actual:   ${actual}" >&2
        fail "  ${desc}" 2
    fi
}

# ---------- cleanup ----------
# The backend-specific part of the teardown (e.g. the MinIO namespace)
# and the driver-specific part of the deploy (the kerberos
# initContainers + RBAC) are optional hooks. They are looked up when
# they are needed — at cleanup time / at deploy time — so a driver may
# define them anywhere before that point, and a driver that has none
# simply skips them.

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
    # the nodeplugin logs / test pod / HDFS pod can be inspected. The
    # HDFS Pod lives in the same namespace as the CSI deploy, so
    # deleting the deploy (which includes 00-namespace.yaml) would also
    # destroy it — guard the whole teardown behind this flag on failure.
    # Without this the CI failure dump (tests/e2e/common/csi-dump-failure.sh)
    # ran against an already-deleted namespace and captured nothing (issue #738).
    if [[ "${KEEP_ON_FAIL:-0}" == "1" && "${exit_code}" -ne 0 ]]; then
        log "  KEEP_ON_FAIL=1: leaving all resources in place for debugging"
        exit "${exit_code}"
    fi
    # Each cleanup line uses `|| true` so set -e from the top of the
    # script remains in effect. The --ignore-not-found + 2>/dev/null
    # suppress noise; || true keeps errexit happy.
    ${KUBECTL} delete pod "${E2E_POD_NAME}" -n "${E2E_NAMESPACE}" --force --grace-period=0 --ignore-not-found 2>/dev/null || true
    # The second pod of the shared-volume phase (issue #755). The
    # phase deletes it itself; this is the safety net for a run that
    # failed in the middle of it — a pod that still holds the PVC
    # would block the PVC delete below.
    if [[ -n "${E2E_SHARED_POD_NAME:-}" ]]; then
        ${KUBECTL} delete pod "${E2E_SHARED_POD_NAME}" -n "${E2E_NAMESPACE}" --force --grace-period=0 --ignore-not-found 2>/dev/null || true
    fi
    ${KUBECTL} delete pvc "${E2E_PVC_NAME}" -n "${E2E_NAMESPACE}" --ignore-not-found 2>/dev/null || true
    ${KUBECTL} delete pv "${E2E_PV_NAME}" --ignore-not-found 2>/dev/null || true
    # Dynamic provision e2e resources (the dynamic pod, its rebuild
    # sibling and the dynamically provisioned PVC).
    ${KUBECTL} delete pod "${DYN_POD_NAME}" -n "${E2E_NAMESPACE}" --force --grace-period=0 --ignore-not-found 2>/dev/null || true
    ${KUBECTL} delete pod "${DYN_POD_NAME_2}" -n "${E2E_NAMESPACE}" --force --grace-period=0 --ignore-not-found 2>/dev/null || true
    ${KUBECTL} delete pvc "${DYN_PVC_NAME}" -n "${E2E_NAMESPACE}" --ignore-not-found 2>/dev/null || true
    # PVs created by the dynamic SC have reclaimPolicy=Delete, so the
    # PVC delete above cascades. No explicit PV delete needed.
    ${KUBECTL} delete sc "${DYN_SC_NAME}" --ignore-not-found 2>/dev/null || true
    # The backend's own resources (MinIO job / namespace, ...). The hook
    # is optional — only the drivers that own extra resources define it.
    if declare -F csi_e2e_cleanup_backend >/dev/null 2>&1; then
        csi_e2e_cleanup_backend
    fi
    if [[ "${SKIP_DEPLOY:-0}" != "1" && -n "${DEPLOY_DIR:-}" ]]; then
        # --wait=false: the namespace teardown runs through the namespace
        # controller and can stall on a pod that refuses to terminate (a
        # live FUSE mount is a known cause). The cluster is disposable, so
        # don't block the script on it.
        ${KUBECTL} delete -f "${DEPLOY_DIR}/" --ignore-not-found --wait=false 2>/dev/null || true
        rm -rf "${DEPLOY_DIR}"
    fi
    exit "${exit_code}"
}

# ---------- preflight ----------
# The cluster must be reachable and the kubeconfig must exist.
#
# $1 = "1" when the driver also needs docker (it builds the image)
csi_e2e_preflight() {
    local need_docker="${1:-0}"
    log "preflight..."
    command -v kubectl >/dev/null || fail "kubectl not found"
    if [[ "${need_docker}" == "1" ]]; then
        command -v docker >/dev/null || fail "docker not found"
    fi
    [[ -f "${KUBECONFIG}" ]] || fail "KUBECONFIG ${KUBECONFIG} not found"
    ${KUBECTL} get nodes >/dev/null || fail "cannot reach cluster"
    log "  cluster reachable: $(${KUBECTL} get nodes -o jsonpath='{range .items[*]}{.metadata.name}{" "}{end}')"
}

# ---------- build & push ----------
# Build the glibc mntrs-csi binary, bake it into the image and push it.
#
# The caller decides whether to call this at all (it logs its own phase
# header — "[1/9] building mntrs-csi (glibc dynamic)..." — and skips the
# build when SKIP_BUILD=1), so this function always builds.
csi_e2e_build_push_image() {
    rustup target add x86_64-unknown-linux-gnu 2>/dev/null || true
    (cd "${REPO_ROOT}" && cargo build --release --package mntrs-csi --target x86_64-unknown-linux-gnu)
    cp "${REPO_ROOT}/target/x86_64-unknown-linux-gnu/release/mntrs-csi" "${REPO_ROOT}/docker/csi/mntrs-csi"

    log "  building image ${IMAGE}..."
    (cd "${REPO_ROOT}/docker/csi" && docker build -t "${IMAGE}" .)

    log "  logging in to ${REGISTRY}..."
    echo "${REGISTRY_PASS}" | docker login "${REGISTRY}" -u "${REGISTRY_USER}" --password-stdin

    log "  pushing ${IMAGE}..."
    docker push "${IMAGE}"
}

# ---------- deploy ----------
# Deploy csi-mntrs (namespace, RBAC, controller, nodeplugin) with the
# pushed image and imagePullSecrets wired up.
csi_e2e_deploy_driver() {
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

    # Backend-specific injection (the kerberos initContainers + RBAC).
    # The hook is optional — only the drivers that need an extra
    # injection define it.
    if declare -F csi_e2e_deploy_driver_extra >/dev/null 2>&1; then
        csi_e2e_deploy_driver_extra
    fi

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
}

# ---------- the test pod ----------
# Apply a busybox pod that mounts `pvc` at /data.
#
# $1 = the pod name, $2 = the PVC name
csi_e2e_apply_test_pod() {
    local name="$1" pvc="$2" selector=""
    # The node selector is optional (the s3 driver has none); leave the
    # line out entirely when it is empty instead of emitting a blank
    # line into the manifest.
    if [[ -n "${NODE_SELECTOR:-}" ]]; then
        selector="  ${NODE_SELECTOR}"
    fi
    cat <<EOF | ${KUBECTL} apply -f -
apiVersion: v1
kind: Pod
metadata: {name: ${name}, namespace: ${E2E_NAMESPACE}}
spec:
  restartPolicy: Never
${selector}
  containers:
  - name: test
    image: busybox:1.37
    command: ["sh", "-c", "sleep 600"]
    volumeMounts: [{name: data, mountPath: /data}]
  volumes:
  - {name: data, persistentVolumeClaim: {claimName: ${pvc}}}
EOF
}

# Wait for a pod to become Ready.
#
# $1 = the pod name, $2 = the timeout (e.g. "120s")
csi_e2e_wait_pod_ready() {
    local name="$1" timeout="${2:-300s}"
    ${KUBECTL} -n "${E2E_NAMESPACE}" wait --for=condition=Ready pod/"${name}" --timeout="${timeout}"
}

# ---------- the I/O assertion suite ----------
# The size the random-write test writes: dd bs=1M count=1.
E2E_1M_BYTES=1048576

# The shared read / write / append / 1M / cleanup suite.
#
# $1 = the pod to run in
# $2 = a prefix for the assertion descriptions ("dynamic: " for the
#      dynamically provisioned volume, "" for the static one)
csi_e2e_assert_io_suite() {
    local pod="$1" prefix="$2"
    local ls_out cat_out write_out append_out bytes

    ls_out=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- ls -la /data)
    assert_in "${prefix}${E2E_PREEXISTING_DESC}" "${E2E_LS_NEEDLE}" "${ls_out}"

    cat_out=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- cat "/data/${E2E_PREEXISTING_PATH}")
    assert_in "${prefix}read pre-existing file" "${E2E_PREEXISTING_TEXT}" "${cat_out}"

    ${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- \
        sh -c "echo '${E2E_WRITE_TEXT}' > /data/_ci_small.txt" >/dev/null
    write_out=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- cat /data/_ci_small.txt)
    assert_in "${prefix}write + read back small file" "${E2E_WRITE_TEXT}" "${write_out}"

    ${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- \
        sh -c "echo 'appended' >> /data/_ci_small.txt" >/dev/null
    append_out=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- cat /data/_ci_small.txt)
    assert_in "${prefix}append works" "appended" "${append_out}"

    # 1 MiB of random data, written and read back.
    #
    # The size is compared byte for byte. The old assertion only looked
    # for the substring "bytes" in dd's summary line — and dd prints
    # "0 bytes (0 bytes) copied" for an empty file too, so a mount that
    # wrote nothing at all passed the check (issue #740).
    ${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- \
        sh -c "dd if=/dev/urandom of=/data/_ci_1m.bin bs=1M count=1 2>/dev/null && \
               dd if=/data/_ci_1m.bin of=/dev/null bs=64K 2>/dev/null && echo OK" >/dev/null
    bytes=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- \
        sh -c "wc -c < /data/_ci_1m.bin" 2>/dev/null | grep -oE '[0-9]+' | head -1)
    assert_eq "${prefix}1M random write+read (byte count)" "${E2E_1M_BYTES}" "${bytes}"

    ${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- \
        sh -c "rm -f /data/_ci_small.txt /data/_ci_1m.bin" >/dev/null
}

# Assert that the test files are gone from the mount.
#
# $1 = the output of `ls -la /data`
csi_e2e_assert_no_ci_leftovers() {
    local ls_out="$1"
    if echo "${ls_out}" | grep -q "_ci_"; then
        fail "  cleanup left _ci_* files behind" 2
    fi
    pass "  cleanup removed _ci_* files"
}

# The static phase: the I/O suite, the two cleanup assertions and
# the shared-volume phase.
#
# $1 = the pod to run in
csi_e2e_run_static_phase() {
    local pod="$1" ls_final
    csi_e2e_assert_io_suite "${pod}" ""
    ls_final=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${pod}" -- ls -la /data)
    assert_in "cleanup removed test files" "${E2E_LS_NEEDLE}" "${ls_final}"
    csi_e2e_assert_no_ci_leftovers "${ls_final}"
    # A second pod on the same volume — the publish-conflict
    # semantics, against a real cluster (issue #755).
    csi_e2e_run_shared_volume_phase "${pod}" "${E2E_PVC_NAME}" "${pod}-2"
}

# The dynamic phase's I/O suite (no leftover check — the dynamic phase
# only removes the files, it does not re-list the mount).
#
# $1 = the pod to run in
csi_e2e_run_dynamic_phase_io() {
    csi_e2e_assert_io_suite "$1" "dynamic: "
}

# ---------- the publish-conflict semantics (issue #755) ----------
# The CSI spec's ALREADY_EXISTS for NodePublishVolume means "this
# target path is already published by *another volume*". It does NOT
# mean "this volume was published before": the kubelet gives every
# pod its own target path, so a second pod on the same
# ReadWriteMany volume is the *normal* case and its publish must
# succeed.
#
# The old driver keyed its publish table by volume id and answered
# ALREADY_EXISTS whenever the same volume came back on a different
# target path. In a cluster that meant two things:
#
#   * a second pod on a RWX volume never mounts at all — the kubelet
#     gives up with "rpc error: code = AlreadyExists"; and
#   * a pod recreated after `kubectl delete pod --force` hits the
#     kubelet's "unpublish + re-stage" recovery path, which tears the
#     staging FUSE mount down and re-creates it, so the new pod reads
#     the backend copy instead of the bytes the dead pod had written
#     (issue #755 — the e2e md5 mismatch).
#
# The driver's decision table is unit-tested in
# csi/mntrs-csi/src/main.rs, and the same file pins the gRPC status
# code. What this phase adds is the cluster-side half: the second
# pod must become Ready and must see the same data.
#
# The two pods have to land on the same node for the check to mean
# anything — on different nodes they are two independent publishes.
# The e2e cluster is a single-node k3s, and the drivers that pin
# their pods (NODE_SELECTOR) pin both of them to the same node.
#
# $1 = the pod that already runs on the volume
# $2 = the PVC that pod uses
# $3 = the name to give the second pod
csi_e2e_run_shared_volume_phase() {
    local first_pod="$1" pvc="$2" second_pod="$3"
    local second_out i

    # Remember the name so cleanup() can take the pod down even when
    # this phase fails half way through.
    E2E_SHARED_POD_NAME="${second_pod}"

    log "  starting a second pod on ${pvc} (${second_pod}) — the same volume, a different target path"
    csi_e2e_apply_test_pod "${second_pod}" "${pvc}"

    if ! csi_e2e_wait_pod_ready "${second_pod}" 120s; then
        _csi_publish_conflict_evidence "${second_pod}"
        fail "  the second pod on ${pvc} never became Ready — the driver rejected the publish" 2
    fi
    pass "  the second pod on the same volume became Ready (the publish was not a conflict)"

    second_out=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${second_pod}" -- \
        cat "/data/${E2E_PREEXISTING_PATH}" 2>&1 || true)
    assert_in "the second pod sees the same data" "${E2E_PREEXISTING_TEXT}" "${second_out}"

    # Take the second pod down again: the next phase deletes the PVC,
    # and a pod that still holds it blocks that delete on the PVC
    # protection finalizer.
    ${KUBECTL} -n "${E2E_NAMESPACE}" delete pod "${second_pod}" \
        --force --grace-period=0 --ignore-not-found 2>/dev/null || true
    for i in $(seq 1 30); do
        if ! ${KUBECTL} -n "${E2E_NAMESPACE}" get pod "${second_pod}" >/dev/null 2>&1; then
            break
        fi
        sleep 1
    done
}

# Print what the cluster and the driver said about a publish the
# kubelet rejected. The reason is in the nodeplugin's log and in the
# pod's events, not in the kubectl output.
#
# $1 = the pod that never became Ready
_csi_publish_conflict_evidence() {
    local pod="$1"
    log "  the nodeplugin's publish lines:"
    csi_driver_log "${CSI_NAMESPACE}" "app=csi-nodeplugin-mntrs" 2>/dev/null \
        | grep -E 'publish|staging|bind mount' | tail -20 >&2 || true
    log "  the pod's mount events:"
    ${KUBECTL} -n "${E2E_NAMESPACE}" describe pod "${pod}" 2>&1 \
        | grep -iE 'mount|failed|error' | tail -20 >&2 || true
}

# Assert that the driver never reported a publish conflict.
#
# The driver logs one line per conflict:
#
#   publish conflict: target path is already published by another volume
#
# A conflict is only legitimate when two *different* volumes fight
# over the same target path. This e2e has one volume per target
# path, so every such line is a false conflict — the issue #755
# regression, which sent the kubelet down its "unpublish + re-stage"
# recovery path and made the pod read the backend copy instead of
# what the previous pod had written.
#
# The md5 comparison in the rebuild phase does not catch it: when the
# backend copy happens to be right, the recovery path still produces
# the right md5.
csi_e2e_assert_no_publish_conflict() {
    local node_log conflicts

    node_log=$(csi_driver_log "${CSI_NAMESPACE}" "app=csi-nodeplugin-mntrs")

    # Guard against a vacuous check: if the nodeplugin's log cannot be
    # read, "no conflict line" would hold for the wrong reason.
    if ! grep -qE 'mntrs_csi:|advertising node service capabilities' <<<"${node_log}"; then
        fail "  the nodeplugin's log carries none of the driver's own lines — the publish-conflict check would be vacuous" 2
    fi

    conflicts=$(grep -F 'publish conflict' <<<"${node_log}" || true)
    if [[ -n "${conflicts}" ]]; then
        printf '%s\n' "${conflicts}" >&2
        fail "  the driver reported a publish conflict — a volume that was published before is not a conflict" 2
    fi
    pass "  the driver reported no publish conflict"
}

# ---------- the dynamic volume ----------
# Remove the static volume so the dynamic phase can reuse the names.
csi_e2e_delete_static_volume() {
    ${KUBECTL} -n "${E2E_NAMESPACE}" delete pod "${E2E_POD_NAME}" --force --grace-period=0 --ignore-not-found 2>/dev/null
    ${KUBECTL} -n "${E2E_NAMESPACE}" delete pvc "${E2E_PVC_NAME}" --ignore-not-found 2>/dev/null
    ${KUBECTL} delete pv "${E2E_PV_NAME}" --ignore-not-found 2>/dev/null
}

# Apply the PVC the dynamic StorageClass provisions.
csi_e2e_apply_dynamic_pvc() {
    cat <<EOF | ${KUBECTL} apply -f -
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: ${DYN_PVC_NAME}, namespace: ${E2E_NAMESPACE}}
spec:
  accessModes: [ReadWriteMany]
  resources: {requests: {storage: 1Gi}}
  storageClassName: ${DYN_SC_NAME}
EOF
}

# Wait until the dynamically provisioned PV is Bound.
#
# Sets DYN_PV_NAME to the name of the PV that was provisioned.
csi_e2e_wait_for_dynamic_bound() {
    local i pv_name pv_phase=""
    for i in $(seq 1 30); do
        pv_name=$(${KUBECTL} -n "${E2E_NAMESPACE}" get pvc "${DYN_PVC_NAME}" -o jsonpath='{.spec.volumeName}' 2>/dev/null)
        pv_phase=$(${KUBECTL} get pv "${pv_name}" -o jsonpath='{.status.phase}' 2>/dev/null)
        if [[ "${pv_phase}" == "Bound" ]]; then
            log "  dynamic PV ${pv_name} bound in ${i}s"
            break
        fi
        sleep 2
    done
    [[ "${pv_phase}" == "Bound" ]] || fail "dynamic PV never bound (last phase=${pv_phase})"
    DYN_PV_NAME="${pv_name}"
}

# Assert the two things every dynamically provisioned PV must have.
csi_e2e_assert_dynamic_pv_basic() {
    local driver handle
    driver=$(${KUBECTL} get pv "${DYN_PV_NAME}" -o jsonpath='{.spec.csi.driver}')
    assert_in "dynamic PV uses csi-mntrs driver" "csi-mntrs" "${driver}"
    handle=$(${KUBECTL} get pv "${DYN_PV_NAME}" -o jsonpath='{.spec.csi.volumeHandle}')
    log "  volumeHandle: ${handle}"
    [[ -n "${handle}" ]] || fail "dynamic PV has empty volumeHandle"
}

# ---------- pod rebuild persistence (issue #150) ----------
# Core CSI guarantee: data persists across pod recreation. Same PVC,
# different pod. Exercises the full mntrs-csi publish path a second time
# without rebuilding the StorageClass / PV.
csi_e2e_run_rebuild_phase() {
    local orig_md5 pod_phase pvc_phase new_md5 i
    local backend_md5 wait_deadline wait_secs
    # 1 when the driver could read the backend out of band AND the
    # backend was confirmed to hold exactly the bytes pod 1 wrote. It
    # changes the diagnosis of a later md5 mismatch (step 7): the
    # writeback leg is then known to be good.
    local backend_verified=0

    # 1. Write 1 MiB random data and capture its md5 inside pod 1.
    orig_md5=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME}" -- \
        sh -c "dd if=/dev/urandom of=/data/_ci_persist.bin bs=1M count=1 2>/dev/null && \
               md5sum /data/_ci_persist.bin | awk '{print \$1}'")
    [[ -n "${orig_md5}" ]] || fail "could not capture original md5 of /data/_ci_persist.bin"
    log "  original md5 (pod 1): ${orig_md5}"

    # 2. Wait until the data has actually landed in the BACKEND.
    #
    #    The old code slept a fixed 10 s ("--vfs-write-back defaults
    #    to 5 s, so 10 s is a safe upper bound"). That is a guess, and
    #    a guess that fails in two different ways (issue #706):
    #
    #      * the upload takes longer than 10 s under load → the phase
    #        reports an md5 mismatch that says nothing about which leg
    #        broke (the data was merely late, not lost);
    #      * the data never reaches the backend at all, but pod 2
    #        still reads the RIGHT bytes — from the node-local cache
    #        the nodeplugin keeps under $MNTRS_CACHE_DIR/<encoded
    #        volume id> (same volume id + same node = same cache
    #        dir) → the phase passes without proving anything about
    #        persistence.
    #
    #    When the driver can read the backend out of band, we poll the
    #    backend until it holds exactly the bytes pod 1 wrote. That
    #    makes the wait self-terminating (no fixed guess), and turns
    #    the failure into a diagnosis: "the backend never got the
    #    object" (upload lost / truncated) is a different bug from
    #    "the backend has it but pod 2 read something else" (FUSE /
    #    cache / publish).
    #
    #    Drivers without an out-of-band reader keep the old fixed wait.
    if declare -F csi_e2e_backend_object_md5 >/dev/null 2>&1; then
        wait_secs="${E2E_BACKEND_WAIT_SECONDS:-60}"
        wait_deadline=$(( $(date +%s) + wait_secs ))
        log "  waiting up to ${wait_secs}s for the object to land in the backend..."
        while :; do
            # `|| true`: the hook is a probe, not an assertion — a driver
            # whose probe fails (missing object, unreadable backend)
            # must report "not there yet" rather than abort the phase.
            backend_md5="$(csi_e2e_backend_object_md5 "/data/_ci_persist.bin" || true)"
            if [[ "${backend_md5}" == "${orig_md5}" ]]; then
                backend_verified=1
                log "  the backend holds the object (md5 ${backend_md5})"
                break
            fi
            if [[ "$(date +%s)" -ge "${wait_deadline}" ]]; then
                if [[ -z "${backend_md5}" ]]; then
                    fail "the object never appeared in the backend within ${wait_secs}s \
(the backend probe found nothing; pod 1 md5: ${orig_md5}) — \
the writeback did not complete: the data was never persisted"
                fi
                fail "the backend holds a DIFFERENT object than pod 1 wrote, after ${wait_secs}s \
(backend md5: ${backend_md5}, pod 1 md5: ${orig_md5}) — \
the upload was truncated or corrupted: the data was not persisted intact"
            fi
            sleep 3
        done
    else
        log "  waiting 10s for writeback queue to flush..."
        sleep 10
    fi

    # 3. Delete the pod (keep PVC + PV). The dynamic provision
    #    SC has reclaimPolicy=Delete, but that only fires on
    #    PVC delete — pod delete is safe.
    ${KUBECTL} -n "${E2E_NAMESPACE}" delete pod "${DYN_POD_NAME}" \
        --force --grace-period=0 --ignore-not-found

    # 4. Wait for the pod to fully terminate.
    for i in $(seq 1 30); do
        pod_phase=$(${KUBECTL} -n "${E2E_NAMESPACE}" get pod "${DYN_POD_NAME}" \
            -o jsonpath='{.status.phase}' 2>/dev/null || echo "")
        if [[ -z "${pod_phase}" || "${pod_phase}" == "Succeeded" || "${pod_phase}" == "Failed" ]]; then
            break
        fi
        sleep 1
    done
    log "  pod 1 terminated after ${i}s"

    # 5. Verify the PVC is still Bound.
    pvc_phase=$(${KUBECTL} -n "${E2E_NAMESPACE}" get pvc "${DYN_PVC_NAME}" \
        -o jsonpath='{.status.phase}')
    [[ "${pvc_phase}" == "Bound" ]] || fail "PVC went ${pvc_phase} after pod delete (expected Bound)"
    log "  PVC still Bound: ${DYN_PVC_NAME}"

    # 6. Create a new pod with the SAME PVC. Different name to
    #    avoid the kubelet's name-reuse race.
    csi_e2e_apply_test_pod "${DYN_POD_NAME_2}" "${DYN_PVC_NAME}"
    csi_e2e_wait_pod_ready "${DYN_POD_NAME_2}" 300s \
        || fail "rebuild pod never became Ready"

    # 7. Read the file back from pod 2. The CSI driver must
    #    re-publish the same remote path on the new mount, and
    #    the FUSE must serve the data from the backend (not from
    #    a stale local cache that pod 1 may have populated).
    new_md5=$(${KUBECTL} -n "${E2E_NAMESPACE}" exec "${DYN_POD_NAME_2}" -- \
        md5sum /data/_ci_persist.bin | awk '{print $1}')
    log "  new md5 (pod 2): ${new_md5}"
    if [[ "${new_md5}" != "${orig_md5}" ]]; then
        if [[ "${backend_verified}" == "1" ]]; then
            # The backend was read out of band and DID hold exactly the
            # bytes pod 1 wrote, before pod 1 was deleted. So the
            # writeback was not the broken leg — pod 2 read something
            # else, i.e. the publish / FUSE / node-local-cache leg.
            fail "md5 mismatch after pod rebuild: ${orig_md5} != ${new_md5} — the BACKEND was verified to hold the object before pod 1 was deleted, so the writeback leg is not the broken one; pod 2 read different bytes (publish / FUSE / node-local-cache leg)"
        fi
        fail "md5 mismatch after pod rebuild: ${orig_md5} != ${new_md5} (data NOT persisted across pod recreation)"
    fi

    pass "  data persisted across pod rebuild (md5 match)"

    # This is the last phase that publishes anything, so the
    # nodeplugin's log now holds every publish of the whole run: a
    # publish conflict anywhere in it is a false conflict (issue
    # #755).
    csi_e2e_assert_no_publish_conflict
}

# ---------- volume expansion (issue #744) ----------
# The driver implements neither ControllerExpandVolume nor
# NodeExpandVolume (both return UNIMPLEMENTED) and does not advertise
# EXPAND_VOLUME. Object storage has no filesystem capacity to grow, so
# the behaviour worth asserting is "the volume stays the size it was
# provisioned with".
#
# The driver's own answer: the capability list it hands to the sidecars
# must not contain an expansion capability. This is the assertion issue
# #744 asked for — "on the RPC, not on a K8s object". The log line it
# reads is generated from the very list the RPC returns, and the unit
# tests in csi/mntrs-csi/src/main.rs pin the names.
csi_e2e_assert_no_expansion_capability() {
    if ! csi_assert_no_expand_capability "${CSI_NAMESPACE}"; then
        fail "  the driver advertises volume expansion" 2
    fi
    pass "  the driver does not advertise expansion"
}

# Ask the cluster to resize the volume and assert it did not grow.
#
# The resize request mutates a PVC in the cluster the script runs
# against, so only the drivers whose cluster is disposable send it.
csi_e2e_assert_size_unchanged_after_resize() {
    local before resize_err
    before=$(csi_pvc_size "${E2E_NAMESPACE}" "${DYN_PVC_NAME}")
    log "  size before the resize request: ${before:-<none>}"

    # The resize request. The API server rejects it when the
    # StorageClass does not allow expansion; when the request does get
    # through, the external-resizer gets UNIMPLEMENTED from the driver
    # and the volume stays the size it was.
    resize_err=$(${KUBECTL} -n "${E2E_NAMESPACE}" patch pvc "${DYN_PVC_NAME}" --type=json \
        -p='[{"op":"replace","path":"/spec/resources/requests/storage","value":"2Gi"}]' 2>&1 || true)
    log "  resize request: ${resize_err}"

    if ! csi_assert_size_unchanged "${E2E_NAMESPACE}" "${DYN_PVC_NAME}" "${before}"; then
        fail "  the volume changed size although the driver implements no expansion" 2
    fi
    pass "  the volume did not grow (the driver implements no expansion)"
}

# Assert the volume is exactly the size it was provisioned with.
csi_e2e_assert_provisioned_size() {
    if ! csi_assert_provisioned_size "${E2E_NAMESPACE}" "${DYN_PVC_NAME}"; then
        fail "  the volume is not the size it was provisioned with" 2
    fi
    pass "  the volume is exactly the size it was provisioned with"
}

# ---------- the CSI protocol conformance phase (issue #739) ----------
# Run the csi-sanity suite against the driver that is serving this
# job's volumes.
#
# The suite is somebody else's implementation of the CSI spec's
# expectations; the e2e drivers' own assertions only ever looked at
# the data path. Which RPCs are covered, which specs are skipped and
# why — all of that lives in tests/e2e/common/csi-sanity-assert.sh.
csi_e2e_run_sanity_phase() {
    local socket workdir params rc

    if [[ -z "${CSI_SANITY_BIN:-}" ]]; then
        log "  CSI_SANITY_BIN is not set — skipping the csi-sanity phase"
        log "  (CI installs csi-sanity in .github/workflows/csi-e2e.yml; a local run without the binary cannot run the suite)"
        return 0
    fi
    if [[ ! -x "${CSI_SANITY_BIN}" ]]; then
        fail "  CSI_SANITY_BIN=${CSI_SANITY_BIN} is not an executable file" 2
    fi

    if ! socket="$(csi_sanity_find_socket)"; then
        # Print what the host actually looks like before failing: a
        # "socket not found" without the layout is a dead end.
        csi_sanity_dump_socket_search
        fail "  the nodeplugin's socket was not found — the driver is not serving" 2
    fi
    log "  csi-sanity endpoint: unix://${socket}"

    # A fresh workdir: the suite creates the mount and the staging
    # directory itself and fails when they already exist.
    workdir="$(mktemp -d "${TMPDIR:-/tmp}/csi-sanity-XXXXXX")"
    # mktemp creates it 0700, but the suite runs as root (the
    # nodeplugin's socket is only dialable by root) and writes the
    # JUnit report into it — root can write into a 0700 directory, but
    # then *this* shell could not read the report back out of it.
    chmod 0755 "${workdir}"

    params="${workdir}/params.yaml"
    if ! csi_sanity_write_params "${params}" "${DYN_PV_NAME}"; then
        fail "  could not build the csi-sanity parameters from PV ${DYN_PV_NAME}" 2
    fi
    # The parameters are not logged: they are the PV's own attributes
    # and they carry its credentials. A CI transcript is not the place
    # for a secret — the file itself keeps them.

    rc=0
    csi_sanity_run "unix://${socket}" "${params}" "${workdir}" || rc=$?
    if [[ "${rc}" -ne 0 ]]; then
        fail "  csi-sanity failed (exit ${rc})" 2
    fi
    if ! csi_sanity_assert_report "${workdir}/report.xml"; then
        fail "  csi-sanity wrote no report — it did not run" 2
    fi
    if ! csi_sanity_assert_ran "${workdir}/sanity.log"; then
        fail "  csi-sanity did not cover the RPCs it claims to" 2
    fi
    pass "  csi-sanity passed (focus: ${CSI_SANITY_FOCUS})"
}
