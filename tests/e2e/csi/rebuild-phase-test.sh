#!/usr/bin/env bash
#
# tests/e2e/csi/rebuild-phase-test.sh
#
# Behavioural test for the pod-rebuild phase's backend confirmation
# (issue #706).
#
# The phase used to sleep a fixed 10 s and then compare the md5 pod 2
# reads with the md5 pod 1 wrote. That is a guess, and it fails in two
# ways the message could not tell apart:
#
#   * the upload is merely late → the phase reports an md5 mismatch
#     that says nothing about which leg broke;
#   * the data never reaches the backend at all, but pod 2 reads the
#     right bytes out of the node-local cache the nodeplugin keeps
#     under $MNTRS_CACHE_DIR/<encoded volume id> → the phase PASSES
#     without proving anything about persistence.
#
# The phase now polls the backend out of band (the optional
# csi_e2e_backend_object_md5 hook) until the backend holds exactly
# the bytes pod 1 wrote, and names the broken leg when it does not:
# "the object never appeared in the backend" (writeback) is a
# different bug from "the backend has it but pod 2 read something
# else" (publish / FUSE / cache).
#
# This test exercises that logic without a cluster: `kubectl` is a
# stub and the phase is run out of the real shared core, so the test
# cannot drift from the code it tests.
#
# Exit codes:
#   0  all assertions hold
#   1  at least one assertion failed
#
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." >/dev/null 2>&1 && pwd)"
CORE="${REPO_ROOT}/tests/e2e/common/csi-e2e-core.sh"

ERRORS=0
err() { printf '\033[1;31m[FAIL]\033[0m %s\n' "$*" >&2; ERRORS=$((ERRORS + 1)); }
ok()  { printf '\033[1;32m[ OK ]\033[0m %s\n' "$*"; }

if [[ ! -f "${CORE}" ]]; then
    err "the shared core ${CORE} does not exist"
    exit 1
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/csi-rebuild.XXXXXX")"
STUB_BIN="${WORK}/bin"
mkdir -p "${STUB_BIN}"

# `kubectl` stub: answers the handful of calls the rebuild phase makes
# and records every invocation.
#
#   * `exec <pod> -- sh -c "dd … && md5sum …"`  → pod 1's md5
#   * `exec <pod> -- md5sum /data/_ci_persist.bin` → pod 2's md5
#   * `get pod … -o jsonpath`                  → "Succeeded"
#   * `get pvc … -o jsonpath`                  → "Bound"
#   * `get pods -l … -o name`                  → one nodeplugin pod
#   * `logs <pod> -c mntrs`                    → one driver log line
cat > "${STUB_BIN}/kubectl" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${KUBECTL_LOG}"
args="$*"
# `apply -f -` reads the manifest from stdin — drain it, or the writer
# gets EPIPE.
case "${args}" in
    *"apply -f -"*) cat >/dev/null 2>&1 || true ;;
esac
case "${args}" in
    *"md5sum /data/_ci_persist.bin"*)
        if [[ "${args}" == *"-- sh -c"* ]]; then
            printf '%s\n' "${POD1_MD5}"
        else
            printf '%s\n' "${POD2_MD5}"
        fi
        ;;
    *"get pod"*"jsonpath"*) printf 'Succeeded\n' ;;
    *"get pvc"*"jsonpath"*) printf 'Bound\n' ;;
    *"get pods"*) printf 'pod/csi-nodeplugin-mntrs-abcde\n' ;;
    *" logs "*) printf 'mntrs_csi: advertising node service capabilities\n' ;;
esac
exit 0
STUB
chmod +x "${STUB_BIN}/kubectl"

POD1_MD5="11111111111111111111111111111111"
OTHER_MD5="22222222222222222222222222222222"

# The phase runner: the shared core plus a stubbed backend probe.
#
# $1 = the file the runner is written to
# $2 = the hook's answer: "match" | "other" | "missing" | "none"
write_runner() {
    local out="$1" hook_mode="$2"
    cat > "${out}" <<EOF
#!/usr/bin/env bash
set -uo pipefail
KUBECONFIG=/nonexistent/kubeconfig
KUBECTL="kubectl --kubeconfig \${KUBECONFIG}"
CSI_NAMESPACE=csi-mntrs
E2E_NAMESPACE=default
E2E_POD_NAME=test-pod
E2E_PVC_NAME=test-pvc
E2E_PV_NAME=test-pv
DYN_SC_NAME=test-sc
DYN_PVC_NAME=test-dyn-pvc
DYN_POD_NAME=test-dyn-pod
DYN_POD_NAME_2=test-dyn-pod-2
# Keep the failure scenarios fast: the deadline is what ends the poll,
# not the number of retries.
E2E_BACKEND_WAIT_SECONDS=1
. "${CORE}"
case "${hook_mode}" in
    none) ;;
    *)
        csi_e2e_backend_object_md5() {
            case "${hook_mode}" in
                match)  printf '%s\n' "\${POD1_MD5}" ;;
                other)  printf '%s\n' "\${OTHER_MD5}" ;;
                missing) ;;
            esac
            return 0
        }
        ;;
esac
csi_e2e_run_rebuild_phase
EOF
    chmod +x "${out}"
}

# Run the phase with the given hook behaviour.
#
# $1 = the hook's answer ("match" | "other" | "missing" | "none")
# $2 = the file the output goes to
# Sets REBUILD_RC to the phase's exit code.
run_phase() {
    local hook_mode="$1" out="$2"
    local runner="${WORK}/runner.${hook_mode}.sh"
    write_runner "${runner}" "${hook_mode}"
    PATH="${STUB_BIN}:${PATH}" \
    KUBECTL_LOG="${WORK}/kubectl.log" \
    POD1_MD5="${POD1_MD5}" \
    POD2_MD5="${POD1_MD5}" \
    OTHER_MD5="${OTHER_MD5}" \
        bash "${runner}" > "${out}" 2>&1
    REBUILD_RC=$?
}

printf '=== csi e2e rebuild-phase behaviour ===\n'

# --- 1. the backend holds the object: the phase proceeds and passes ---
run_phase match "${WORK}/match.out"
if [[ "${REBUILD_RC}" -eq 0 ]]; then
    ok "the phase passes when the backend holds the object"
else
    err "the phase failed (exit ${REBUILD_RC}) although the backend held the object — $(grep -i 'fail' "${WORK}/match.out" | head -2 | tr '\n' ' ')"
fi

if grep -q 'the backend holds the object' "${WORK}/match.out"; then
    ok "the phase says the backend was confirmed"
else
    err "the phase does not report the backend confirmation"
fi

if grep -q 'data persisted across pod rebuild' "${WORK}/match.out"; then
    ok "the phase reports the data as persisted"
else
    err "the phase does not report the data as persisted"
fi

# --- 2. the backend never gets the object: the writeback leg is named ---
run_phase missing "${WORK}/missing.out"
if [[ "${REBUILD_RC}" -ne 0 ]]; then
    ok "the phase fails when the object never lands in the backend"
else
    err "the phase passed although the backend never held the object"
fi

if grep -q 'never appeared in the backend' "${WORK}/missing.out"; then
    ok "the failure names the writeback leg (the object never appeared)"
else
    err "the failure does not name the writeback leg — $(grep -i 'fail' "${WORK}/missing.out" | head -2 | tr '\n' ' ')"
fi

# The phase must not have gone on to compare pod 2's md5: the data
# never reached the backend, so pod 2's read proves nothing.
if grep -q 'new md5 (pod 2)' "${WORK}/missing.out"; then
    err "the phase read pod 2 although the object never reached the backend"
else
    ok "the phase stops before the pod-2 read when the backend has nothing"
fi

# --- 3. the backend holds a DIFFERENT object: the upload is truncated ---
run_phase other "${WORK}/other.out"
if [[ "${REBUILD_RC}" -ne 0 ]]; then
    ok "the phase fails when the backend holds a different object"
else
    err "the phase passed although the backend held a different object"
fi

if grep -q 'DIFFERENT object' "${WORK}/other.out"; then
    ok "the failure names the truncated/corrupted upload"
else
    err "the failure does not mention the different object — $(grep -i 'fail' "${WORK}/other.out" | head -2 | tr '\n' ' ')"
fi

# --- 4. the backend is confirmed but pod 2 reads other bytes ---
# This is the publish / FUSE / node-local-cache leg: the writeback
# was fine, so the message must say so.
write_runner "${WORK}/runner.match.sh" match
PATH="${STUB_BIN}:${PATH}" \
KUBECTL_LOG="${WORK}/kubectl.log" \
POD1_MD5="${POD1_MD5}" \
POD2_MD5="${OTHER_MD5}" \
OTHER_MD5="${OTHER_MD5}" \
    bash "${WORK}/runner.match.sh" > "${WORK}/mismatch.out" 2>&1
REBUILD_RC=$?

if [[ "${REBUILD_RC}" -ne 0 ]]; then
    ok "the phase fails when pod 2 reads other bytes"
else
    err "the phase passed although pod 2 read different bytes"
fi

if grep -q 'BACKEND was verified' "${WORK}/mismatch.out"; then
    ok "the failure names the read leg (the backend was verified to hold the object)"
else
    err "the failure does not say the backend was verified — $(grep -i 'fail' "${WORK}/mismatch.out" | head -2 | tr '\n' ' ')"
fi

# --- 5. a driver without the hook keeps the old fixed wait ---
run_phase none "${WORK}/none.out"
if grep -q 'waiting 10s for writeback queue to flush' "${WORK}/none.out"; then
    ok "a driver without the hook keeps the fixed wait"
else
    err "a driver without the hook does not fall back to the fixed wait"
fi

printf '=== %d error(s) ===\n' "${ERRORS}"
[[ "${ERRORS}" -eq 0 ]] || exit 1
exit 0
