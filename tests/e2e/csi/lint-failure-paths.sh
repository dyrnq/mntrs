#!/usr/bin/env bash
#
# tests/e2e/csi/lint-failure-paths.sh
#
# Static invariants for the failure paths of the CSI e2e scripts.
#
# Why this exists (issue #738): the three e2e scripts carried failure-path
# defects that NO cluster test can catch, because a broken failure path
# still reports success:
#
#   * `fail()` exited without bumping the FAIL counter, so every run
#     reported "0 failed" — including runs that had just failed.
#   * `cleanup()` in s3.sh / hdfs.sh ignored KEEP_ON_FAIL, so the CI
#     failure dump ran against an already-deleted namespace and
#     captured nothing.
#   * the scripts disabled the EXIT trap unconditionally, so the
#     "leave the resources for inspection" contract was never honoured
#     and the teardown never ran at all.
#
# Those are grep-able, so they are checked here instead of being trusted
# to code review. This lint runs in ci.yml on every push — it needs no
# cluster, no k3s and no backend.
#
# Every *.sh in this directory is treated as an e2e driver script, so a
# new backend script (gcs.sh, azblob.sh, ...) cannot be added without
# inheriting the same contract.
#
# Since issue #740 the failure-path helpers (fail / pass / assert_in /
# assert_eq / cleanup) live in ONE place — tests/e2e/common/csi-e2e-core.sh —
# and the drivers source it. So the invariants about *those* helpers are
# checked against the core, and the drivers are checked for the things
# that are still theirs: they source the core, and they do not grow a
# second copy of a helper.
#
# Exit codes:
#   0  all invariants hold
#   1  at least one invariant is violated
#
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." >/dev/null 2>&1 && pwd)"

ERRORS=0

err() { printf '\033[1;31m[FAIL]\033[0m %s\n' "$*" >&2; ERRORS=$((ERRORS + 1)); }
ok()  { printf '\033[1;32m[ OK ]\033[0m %s\n' "$*"; }

# The driver scripts are the e2e backends. Two harnesses live in this
# directory too — the lint itself and the failure-path behaviour test —
# and they are not drivers: they have no fail()/cleanup() contract.
# A new harness added here has to be excluded as well (the lint will
# fail loudly until it is).
mapfile -t SCRIPTS < <(find "${SCRIPT_DIR}" -maxdepth 1 -name '*.sh' \
    ! -name 'lint-*.sh' ! -name 'failure-path-test.sh' | sort)

if [[ "${#SCRIPTS[@]}" -eq 0 ]]; then
    err "no e2e scripts found in ${SCRIPT_DIR}"
    exit 1
fi

# ---------- the shared core ----------
# Everything the drivers used to duplicate lives here now (issue #740).
CORE="${REPO_ROOT}/tests/e2e/common/csi-e2e-core.sh"

printf '=== csi e2e failure-path lint ===\n'

if [[ ! -f "${CORE}" ]]; then
    err "csi-e2e-core.sh: missing (${CORE}) — the drivers have nowhere to source the shared helpers from"
    CORE=""
fi

if [[ -n "${CORE}" ]]; then
    core_name="csi-e2e-core.sh"

    # I1 — the core must parse.
    if bash -n "${CORE}" 2>/dev/null; then
        ok "${core_name}: syntax ok"
    else
        err "${core_name}: bash -n failed"
        bash -n "${CORE}" 2>&1 || true
    fi

    # I2 — fail() must record the failure before exiting. Without this the
    # tally printed by cleanup() is always "0 failed".
    fail_def="$(grep -m1 -E '^fail\(\)' "${CORE}" || true)"
    if [[ "${fail_def}" =~ FAIL=\$\(\(FAIL[[:space:]]*\+[[:space:]]*1\)\) ]]; then
        ok "${core_name}: fail() increments the FAIL counter"
    else
        err "${core_name}: fail() does not increment the FAIL counter"
    fi

    # I3 — FAIL must be initialized before the first fail() *call*,
    # otherwise `set -u` aborts on the very first failure.
    init_line="$(grep -n -m1 -E '^FAIL=0[[:space:]]*$' "${CORE}" | cut -d: -f1)"
    if [[ -n "${init_line}" ]]; then
        ok "${core_name}: FAIL is initialized"
    else
        err "${core_name}: FAIL is never initialized"
    fi

    # The body of cleanup(), from its definition to the closing brace.
    cleanup_body="$(awk '/^cleanup\(\)/,/^}/' "${CORE}")"

    # I4 — cleanup() must honour KEEP_ON_FAIL, otherwise the CI failure
    # dump (tests/e2e/common/csi-dump-failure.sh) finds an empty cluster.
    if grep -q 'KEEP_ON_FAIL' <<<"${cleanup_body}" && grep -q 'exit_code' <<<"${cleanup_body}"; then
        ok "${core_name}: cleanup() honours KEEP_ON_FAIL"
    else
        err "${core_name}: cleanup() does not honour KEEP_ON_FAIL"
    fi

    # I5 — cleanup() must print the tally, so a failing run (which never
    # reaches the end-of-script summary) still reports what passed.
    if grep -q '${PASS}' <<<"${cleanup_body}" && grep -q '${FAIL}' <<<"${cleanup_body}"; then
        ok "${core_name}: cleanup() prints the PASS/FAIL tally"
    else
        err "${core_name}: cleanup() does not print the PASS/FAIL tally"
    fi

    # I6 — the EXIT trap must not be disabled unconditionally: that is
    # what made the "keep the resources for inspection" contract dead and
    # stopped the teardown from ever running.
    if grep -q 'trap - EXIT' "${CORE}"; then
        err "${core_name}: disables the EXIT trap — cleanup() never runs"
    else
        ok "${core_name}: EXIT trap stays armed"
    fi

    # I7 — the dead `[[ ... && $FAIL -gt 0 ]] || exit 0` tail must be
    # gone: $FAIL was never incremented, so it always took the exit 0
    # branch and the script could never report a test failure.
    if grep -qE '\[\[.*FAIL.*-gt 0.*\]\].*\|\| exit 0' "${CORE}"; then
        err "${core_name}: still uses the dead KEEP_ON_FAIL/FAIL tail guard"
    else
        ok "${core_name}: no dead FAIL tail guard"
    fi

    # I12 — the core must be the ONE implementation of the shared
    # helpers. If one of them is missing here, a driver has to define
    # it itself — which is the duplication issue #740 removes.
    for fn in assert_in assert_eq pass fail cleanup; do
        if grep -qE "^${fn}\(\)" "${CORE}"; then
            ok "${core_name}: defines ${fn}()"
        else
            err "${core_name}: does not define ${fn}() — a driver would have to"
        fi
    done

    # I13 — the 1 MiB check must compare the byte count. The old
    # assertion only looked for the substring "bytes" in dd's summary
    # line, and dd prints "0 bytes (0 bytes) copied" for an empty file
    # too — so a mount that wrote nothing at all passed (issue #740).
    if grep -q 'assert_eq' "${CORE}" && grep -q 'E2E_1M_BYTES' "${CORE}" \
        && grep -q 'wc -c' "${CORE}"; then
        ok "${core_name}: the 1M assertion compares the byte count"
    else
        err "${core_name}: the 1M assertion does not compare the byte count"
    fi
fi

# ---------- the drivers ----------
check_script() {
    local f="$1"
    local name core_line first_fail_call

    name="$(basename "${f}")"

    # I1 — the script must parse.
    if bash -n "${f}" 2>/dev/null; then
        ok "${name}: syntax ok"
    else
        err "${name}: bash -n failed"
        bash -n "${f}" 2>&1 || true
    fi

    # I14 — the driver must source the shared core. A driver that does
    # not has no helpers at all (or worse, a private copy of them).
    core_line="$(grep -n -m1 -E '^[[:space:]]*\.[[:space:]]+.*csi-e2e-core\.sh' "${f}" | cut -d: -f1)"
    if [[ -n "${core_line}" ]]; then
        ok "${name}: sources the shared core"
    else
        err "${name}: does not source tests/e2e/common/csi-e2e-core.sh"
    fi

    # I3 (driver half) — the first fail() call must come after the core
    # was sourced, because FAIL=0 is set there.
    first_fail_call="$(grep -n -m1 -E '(^|[^[:alnum:]_])fail[[:space:]]+"' "${f}" | cut -d: -f1)"
    if [[ -n "${core_line}" && -n "${first_fail_call}" && "${core_line}" -lt "${first_fail_call}" ]]; then
        ok "${name}: FAIL is initialized before the first fail() call"
    else
        err "${name}: FAIL is not initialized before the first fail() call (core=${core_line:-none} call=${first_fail_call:-none})"
    fi

    # I15 — the driver must NOT define a helper of its own. A second
    # implementation of assert_in / pass / fail / cleanup is exactly the
    # duplication issue #740 removes.
    if grep -nE '^(assert_in|assert_eq|pass|fail|cleanup)\(\)' "${f}" >/dev/null; then
        err "${name}: defines its own assert_in/assert_eq/pass/fail/cleanup — the shared core is the only implementation"
    else
        ok "${name}: no second implementation of the shared helpers"
    fi

    # I16 — the driver must not inline the vacuous 1M check.
    if grep -q 'assert_in "1M random write+read" "bytes"' "${f}"; then
        err "${name}: still asserts the 1M write by looking for the substring 'bytes'"
    else
        ok "${name}: no inline 1M substring assertion"
    fi

    # I6 — the EXIT trap must not be disabled unconditionally.
    if grep -q 'trap - EXIT' "${f}"; then
        err "${name}: disables the EXIT trap — cleanup() never runs"
    else
        ok "${name}: EXIT trap stays armed"
    fi

    # I7 — the dead `[[ ... && $FAIL -gt 0 ]] || exit 0` tail must be
    # gone: $FAIL was never incremented, so it always took the exit 0
    # branch and the script could never report a test failure.
    if grep -qE '\[\[.*FAIL.*-gt 0.*\]\].*\|\| exit 0' "${f}"; then
        err "${name}: still uses the dead KEEP_ON_FAIL/FAIL tail guard"
    else
        ok "${name}: no dead FAIL tail guard"
    fi
}

for f in "${SCRIPTS[@]}"; do
    check_script "${f}"
done

# --- the workflow side of the same contract ---

CI_YML="${REPO_ROOT}/.github/workflows/ci.yml"
E2E_YML="${REPO_ROOT}/.github/workflows/csi-e2e.yml"

# I8 — the csi-sanity exit code must be captured explicitly. The old
# `CSI_EXIT=$?` sat on its own line after the csi-sanity invocation, but
# GitHub Actions runs `run:` blocks under `bash -e`, so the step aborted
# before that line: the "demote to a warning" branch was dead code and
# the comment describing it was wrong.
if grep -qE '^[[:space:]]*CSI_EXIT=\$\?[[:space:]]*$' "${CI_YML}"; then
    err "ci.yml: unreachable 'CSI_EXIT=\$?' after csi-sanity (bash -e aborts first)"
else
    ok "ci.yml: no unreachable csi-sanity demotion"
fi

if grep -qE '\|\|[[:space:]]+CSI_EXIT=\$\?' "${CI_YML}"; then
    ok "ci.yml: csi-sanity exit code is captured explicitly"
else
    err "ci.yml: csi-sanity exit code is not captured explicitly"
fi

# I9 — CI must enable KEEP_ON_FAIL, otherwise the failure dump is empty
# again even with the scripts fixed.
if grep -qE "KEEP_ON_FAIL:[[:space:]]*'?1'?" "${E2E_YML}"; then
    ok "csi-e2e.yml: KEEP_ON_FAIL is enabled"
else
    err "csi-e2e.yml: no job enables KEEP_ON_FAIL"
fi

keep_off="$(grep -nE "KEEP_ON_FAIL:[[:space:]]*'?0'?" "${E2E_YML}" | grep -v 'env.KEEP_ON_FAIL' || true)"
if [[ -n "${keep_off}" ]]; then
    err "csi-e2e.yml: a job sets KEEP_ON_FAIL=0 — the failure dump would be empty"
else
    ok "csi-e2e.yml: no job disables KEEP_ON_FAIL"
fi

# --- the dump must still find the pods it is supposed to dump ---

DUMP_SH="${REPO_ROOT}/tests/e2e/common/csi-dump-failure.sh"
CSI_DEPLOY="${REPO_ROOT}/csi/deploy/kubernetes/1.20"

# I10 — the label selectors the dump uses must match the labels the
#       deployed pods carry. A rename on either side would silently
#       turn the dump back into an empty file — the same false-green
#       failure mode as this issue, one level down.
for label in app=csi-controller-mntrs app=csi-nodeplugin-mntrs; do
    short="${label#app=}"
    # Anchored on both sides: an unanchored "app: csi-nodeplugin-mntrs"
    # would still match a renamed "app: csi-nodeplugin-mntrs-v2".
    if grep -qE -- "-l ${label}([[:space:]]|\$)" "${DUMP_SH}" \
        && grep -rqsE "app: ${short}[[:space:]]*\$" "${CSI_DEPLOY}"; then
        ok "the failure dump's selector ${label} matches the deployed pods"
    else
        err "the failure dump's selector ${label} matches no deployed pod"
    fi
done

# I11 — the pod names the dump describes must be the ones the scripts
#       actually create, and the dynamic pod must be the "<test_pod>-dyn"
#       the dump looks for.
for f in "${SCRIPTS[@]}"; do
    name="$(basename "${f}")"
    static_pod="$(grep -m1 -E '^E2E_POD_NAME="\$\{E2E_POD_NAME:-[^}]+\}"' "${f}" \
        | sed -E 's/^E2E_POD_NAME="\$\{E2E_POD_NAME:-([^}]+)\}"$/\1/')"
    dyn_pod="$(grep -m1 -E '^DYN_POD_NAME="[^"]+"' "${f}" \
        | sed -E 's/^DYN_POD_NAME="([^"]+)"$/\1/')"

    if [[ -z "${static_pod}" ]]; then
        err "${name}: could not read the E2E_POD_NAME default"
        continue
    fi

    if grep -qE "test_pod: ${static_pod}([[:space:]]|\$)" "${E2E_YML}"; then
        ok "${name}: the failure dump describes the static pod ${static_pod}"
    else
        err "${name}: no 'test_pod: ${static_pod}' in csi-e2e.yml — the dump would describe nothing"
    fi

    if [[ "${dyn_pod}" == "${static_pod}-dyn" ]]; then
        ok "${name}: the dynamic pod ${dyn_pod} matches the dump's '<test_pod>-dyn'"
    else
        err "${name}: the dynamic pod is '${dyn_pod}', but the dump looks for '${static_pod}-dyn'"
    fi
done

printf '=== %d error(s) ===\n' "${ERRORS}"
[[ "${ERRORS}" -eq 0 ]] || exit 1
exit 0
