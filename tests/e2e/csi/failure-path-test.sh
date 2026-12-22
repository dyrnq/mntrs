#!/usr/bin/env bash
#
# tests/e2e/csi/failure-path-test.sh
#
# Behavioural test for the failure path of the CSI e2e scripts
# (issue #738).
#
# lint-failure-paths.sh pins the *shape* of the failure-path code (static
# greps). This pins what that code actually *does* at runtime — the part
# that decides whether a CI run is red or green:
#
#   * `fail` aborts with the documented exit code (2 = test failure, not
#     0), and the tally it leaves behind reports the failure instead of
#     "0 failed".
#   * cleanup() tears the cluster down on failure ...
#   * ... unless KEEP_ON_FAIL=1, in which case nothing is deleted, so the
#     CI failure dump (tests/e2e/common/csi-dump-failure.sh) still finds
#     the nodeplugin logs.
#   * the driver's own teardown hook (csi_e2e_cleanup_backend) runs as
#     part of cleanup().
#
# No cluster required: `kubectl` is replaced by a stub that records every
# invocation, and the shared helpers/cleanup are *sourced* from the real
# csi-e2e-core.sh rather than copied — so the test cannot drift from the
# code it is testing. Since issue #740 the helpers live in that one
# shared core, so the test sources it and only extracts what is still
# the driver's own: its cleanup hook and its summary tail.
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

# The namespace the s3 driver owns; its cleanup hook must tear it down.
MINIO_NAMESPACE=minio

if [[ ! -f "${CORE}" ]]; then
    err "the shared core ${CORE} does not exist"
    exit 1
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/csi-failpath.XXXXXX")"
STUB_BIN="${WORK}/bin"
mkdir -p "${STUB_BIN}"

# `kubectl` stub: record the invocation, succeed. The e2e scripts call
# `${KUBECTL} <verb> ...`, i.e. "kubectl --kubeconfig <path> <verb> ...".
cat > "${STUB_BIN}/kubectl" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${KUBECTL_LOG}"
exit 0
STUB
chmod +x "${STUB_BIN}/kubectl"

# Extract the driver's own cleanup hook. It is the only part of the
# teardown that is still the driver's own (the shared part lives in
# csi-e2e-core.sh). An empty result means the driver has no hook.
extract_cleanup_hook() {
    sed -n '/^csi_e2e_cleanup_backend()/,/^}/p' "$1"
}

# Extract the summary/tail block (the last phase of every script).
extract_tail() {
    sed -n '/^# ---------- [0-9][0-9]*\. summary ----------$/,$p' "$1"
}

# Variables every script's cleanup() touches. SKIP_DEPLOY=1 keeps the
# harness away from the `rm -rf "${DEPLOY_DIR}"` branch; the pod/pvc/pv
# deletes are enough to prove the teardown ran.
write_driver() {
    local target="$1" keep_on_fail="$2" out="$3"
    {
        echo '#!/usr/bin/env bash'
        echo 'set -uo pipefail'
        echo 'KUBECONFIG=/nonexistent/kubeconfig'
        echo 'KUBECTL="kubectl --kubeconfig ${KUBECONFIG}"'
        echo 'E2E_NAMESPACE=default'
        echo 'E2E_POD_NAME=test-pod'
        echo 'E2E_PVC_NAME=test-pvc'
        echo 'E2E_PV_NAME=test-pv'
        echo 'MINIO_NAMESPACE=minio'
        echo 'MINIO_BUCKET=test-bucket'
        echo 'DYN_SC_NAME=test-sc'
        echo 'DYN_PVC_NAME=test-dyn-pvc'
        echo 'DYN_POD_NAME=test-dyn-pod'
        echo 'DYN_POD_NAME_2=test-dyn-pod-2'
        echo 'DEPLOY_DIR=""'
        echo 'SKIP_DEPLOY=1'
        echo 'KEEP_MINIO=1'
        echo "KEEP_ON_FAIL=\"${keep_on_fail}\""
        # The driver's own hook, if it has one.
        extract_cleanup_hook "${target}"
        # The shared helpers + cleanup(), from the real core.
        echo ". \"${CORE}\""
        echo 'trap cleanup EXIT'
        echo 'fail "boom" 2'
    } > "${out}"
    chmod +x "${out}"
}

# Extract the tail into a standalone snippet, with a log() stub.
write_tail_driver() {
    local target="$1" fail_count="$2" out="$3"
    {
        echo '#!/usr/bin/env bash'
        echo 'set -uo pipefail'
        echo 'log() { printf "%s\n" "$*" >&2; }'
        echo "FAIL=${fail_count}"
        echo 'PASS=7'
        extract_tail "${target}"
    } > "${out}"
    chmod +x "${out}"
}

check_script() {
    local target="$1"
    local name driver out rc hook
    name="$(basename "${target}")"
    hook="$(extract_cleanup_hook "${target}")"

    # --- 1. fail() aborts with exit code 2 and the tally counts it ---
    driver="${WORK}/${name}.fail.driver"
    write_driver "${target}" 0 "${driver}"
    out="${WORK}/${name}.fail.out"
    PATH="${STUB_BIN}:${PATH}" KUBECTL_LOG="${WORK}/${name}.kubectl.log" \
        bash "${driver}" > "${out}" 2>&1
    rc=$?

    if [[ "${rc}" -eq 2 ]]; then
        ok "${name}: fail() exits 2 (test failure), got ${rc}"
    else
        err "${name}: fail() exited ${rc}, expected 2"
    fi

    if grep -qE 'summary: [0-9]+ passed, 1 failed' "${out}"; then
        ok "${name}: the tally reports the failure (1 failed)"
    else
        err "${name}: the tally does not report the failure — got: $(grep -i 'summary' "${out}" | tr '\n' ' ')"
    fi

    if grep -q 'boom' "${out}"; then
        ok "${name}: the failure message is logged"
    else
        err "${name}: the failure message is missing from the output"
    fi

    # --- 2. without KEEP_ON_FAIL the teardown runs ---
    if [[ -s "${WORK}/${name}.kubectl.log" ]]; then
        ok "${name}: cleanup() tears the cluster down when KEEP_ON_FAIL is unset"
    else
        err "${name}: cleanup() did not delete anything — the teardown never ran"
    fi

    # --- 2b. the driver's own cleanup hook runs too ---
    if [[ -n "${hook}" ]]; then
        # The hook owns the driver's own resources (the MinIO job and
        # namespace for s3.sh); its teardown must show up in the log.
        if grep -q "${MINIO_NAMESPACE}" "${WORK}/${name}.kubectl.log"; then
            ok "${name}: the driver's own cleanup hook ran"
        else
            err "${name}: the driver's cleanup hook did not run"
        fi
    fi

    # --- 3. with KEEP_ON_FAIL=1 nothing is deleted ---
    driver="${WORK}/${name}.keep.driver"
    write_driver "${target}" 1 "${driver}"
    out="${WORK}/${name}.keep.out"
    : > "${WORK}/${name}.keep.kubectl.log"
    PATH="${STUB_BIN}:${PATH}" KUBECTL_LOG="${WORK}/${name}.keep.kubectl.log" \
        bash "${driver}" > "${out}" 2>&1
    rc=$?

    if [[ "${rc}" -eq 2 ]]; then
        ok "${name}: KEEP_ON_FAIL=1 preserves the exit code (2)"
    else
        err "${name}: KEEP_ON_FAIL=1 changed the exit code to ${rc} (expected 2)"
    fi

    if [[ ! -s "${WORK}/${name}.keep.kubectl.log" ]]; then
        ok "${name}: KEEP_ON_FAIL=1 leaves every resource in place"
    else
        err "${name}: KEEP_ON_FAIL=1 still deleted resources: $(head -1 "${WORK}/${name}.keep.kubectl.log")"
    fi

    if grep -q 'KEEP_ON_FAIL=1' "${out}"; then
        ok "${name}: KEEP_ON_FAIL=1 says so in the log"
    else
        err "${name}: KEEP_ON_FAIL=1 is not mentioned in the log"
    fi

    # --- 4. the tail: 0 failures exits 0, a failure exits 2 ---
    write_tail_driver "${target}" 0 "${WORK}/${name}.tail0.sh"
    bash "${WORK}/${name}.tail0.sh" >/dev/null 2>&1
    rc=$?
    if [[ "${rc}" -eq 0 ]]; then
        ok "${name}: the tail exits 0 when nothing failed"
    else
        err "${name}: the tail exited ${rc} with 0 failures (expected 0)"
    fi

    write_tail_driver "${target}" 1 "${WORK}/${name}.tail1.sh"
    bash "${WORK}/${name}.tail1.sh" >/dev/null 2>&1
    rc=$?
    if [[ "${rc}" -eq 2 ]]; then
        ok "${name}: the tail exits 2 when a check failed"
    else
        err "${name}: the tail exited ${rc} with 1 failure (expected 2)"
    fi
}

printf '=== csi e2e failure-path behaviour ===\n'
for f in "${SCRIPT_DIR}/s3.sh" "${SCRIPT_DIR}/hdfs.sh" "${SCRIPT_DIR}/hdfs-kerberos.sh"; do
    check_script "${f}"
done

printf '=== %d error(s) ===\n' "${ERRORS}"
[[ "${ERRORS}" -eq 0 ]] || exit 1
exit 0
