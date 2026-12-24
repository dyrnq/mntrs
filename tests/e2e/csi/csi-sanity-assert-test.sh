#!/usr/bin/env bash
#
# tests/e2e/csi/csi-sanity-assert-test.sh
#
# Behavioural test for the csi-sanity phase's assertion (issue #739).
#
# lint-failure-paths.sh pins the *shape* of the assertion (static
# greps). This pins what it does: it reads the suite's own output and
# tells the specs that ran from the specs the suite skipped.
#
# The suite is not needed. The output is rebuilt here in the format
# csi-test v5.6.0 prints it — one block per spec, separated by a line
# of dashes, ended by a bullet when the spec ran and by an
# "S [SKIPPED]" marker when the suite skipped it. The spec names are
# the ones from the suite's own source (pkg/sanity/*.go).
#
# What the *format* is worth is bounded by the phase itself: it runs
# the same assertion against the real suite's output in every backend
# job, so a format that drifted fails the job rather than this test.
# What this test pins is the parser's behaviour — that it tells ran
# from skipped, and that the assertion fails when the suite ran
# nothing or ran something else.
#
# Exit codes:
#   0  all assertions hold
#   1  at least one assertion failed
#
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." >/dev/null 2>&1 && pwd)"
HELPER="${REPO_ROOT}/tests/e2e/common/csi-sanity-assert.sh"

ERRORS=0
err() { printf '\033[1;31m[FAIL]\033[0m %s\n' "$*" >&2; ERRORS=$((ERRORS + 1)); }
ok()  { printf '\033[1;32m[ OK ]\033[0m %s\n' "$*"; }

if [[ ! -f "${HELPER}" ]]; then
    err "the sanity helper ${HELPER} does not exist"
    exit 1
fi

# shellcheck source=/dev/null
. "${HELPER}"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/csi-sanity-assert.XXXXXX")"
FIXTURE="${WORK}/suite-output.log"

# The specs csi-test v5.6.0 runs against the driver on the S3 backend.
#
# The three "should fail ..." specs at the end are the ones the driver
# used to get wrong: it accepted the missing name, the missing
# capability list and the missing volume id. Since issue #771 it
# rejects all three, so the specs run and pass instead of being
# skipped.
RAN_SPECS=(
    "Identity Service GetPluginCapabilities should return appropriate capabilities"
    "Identity Service Probe should return appropriate information"
    "Identity Service GetPluginInfo should return appropriate information"
    "Node Service NodeGetCapabilities should return appropriate capabilities"
    "Node Service NodeGetInfo should return appropriate values"
    "Controller Service [Controller Server] ControllerGetCapabilities should return appropriate capabilities"
    "Controller Service [Controller Server] CreateVolume should return appropriate values SingleNodeWriter NoCapacity"
    "Controller Service [Controller Server] CreateVolume should return appropriate values SingleNodeWriter WithCapacity 1Gi"
    "Controller Service [Controller Server] CreateVolume should not fail when requesting to create a volume with already existing name and same capacity"
    "Controller Service [Controller Server] CreateVolume should not fail when creating volume with maximum-length name"
    "Controller Service [Controller Server] DeleteVolume should succeed when an invalid volume id is used"
    "Controller Service [Controller Server] DeleteVolume should return appropriate values (no optional values added)"
    "Controller Service [Controller Server] CreateVolume should fail when no name is provided"
    "Controller Service [Controller Server] CreateVolume should fail when no volume capabilities are provided"
    "Controller Service [Controller Server] DeleteVolume should fail when no volume id is provided"
)

# The spec the suite skips itself: the driver does not implement the
# group controller service.
SKIPPED_SPEC="GroupController Service [GroupController Server] GroupControllerGetCapabilities should return appropriate capabilities"

# Print one spec block the way ginkgo's verbose output does.
#
# $1 = the spec's text
# $2 = the marker that ends the block: the bullet for a spec that ran,
#      the skip marker for one the suite skipped
emit_block() {
    printf -- '------------------------------\n'
    printf -- '%s\n' "$1"
    printf -- '/home/runner/go/pkg/mod/github.com/kubernetes-csi/csi-test/v5@v5.6.0/pkg/sanity/sanity.go:123\n'
    printf -- '  STEP: reusing connection to CSI driver at unix:///var/lib/kubelet/plugins/csi-mntrs/csi.sock @ 12/23/26 14:42:31.789\n'
    printf -- '%s\n' "$2"
}

# The bullet ginkgo prints for a spec that ran — coloured, because the
# parser has to see through the colour codes.
BULLET="$(printf '\033[38;5;10m• \033[0m\033[1m[0.002 seconds]\033[0m')"
# The marker ginkgo prints for a spec the suite skipped itself.
SKIP_MARK="$(printf 'S \033[1m[SKIPPED]\033[0m \033[1m[0.001 seconds]\033[0m')"

{
    printf 'Will run 20 of 103 specs\n'
    for spec in "${RAN_SPECS[@]}"; do
        emit_block "${spec}" "${BULLET}"
    done
    emit_block "${SKIPPED_SPEC}" "${SKIP_MARK}"
    # The extra block ginkgo prints for a skipped spec.
    printf -- '%s\n' "GroupController Service [GroupController Server] [BeforeEach] GroupControllerGetCapabilities should return appropriate capabilities"
    printf -- '  [BeforeEach] /home/runner/go/pkg/mod/github.com/kubernetes-csi/csi-test/v5@v5.6.0/pkg/sanity/groupcontroller.go:54\n'
    printf -- '  [It] /home/runner/go/pkg/mod/github.com/kubernetes-csi/csi-test/v5@v5.6.0/pkg/sanity/groupcontroller.go:90\n'
    printf -- '\n'
    printf -- '  [SKIPPED] GroupControllerService not supported\n'
    printf -- 'Ran 15 of 103 Specs in 0.042 seconds\n'
    printf -- 'SUCCESS! -- 15 Passed | 0 Failed | 1 Pending | 87 Skipped\n'
} > "${FIXTURE}"

# --- the parser tells the specs that ran from the ones skipped ---
ran="$(csi_sanity_ran_specs "${FIXTURE}")"
count="$(grep -c . <<< "${ran}" || true)"
if [[ "${count}" == "${#RAN_SPECS[@]}" ]]; then
    ok "the parser finds the ${count} specs the suite ran"
else
    err "the parser found ${count} specs, expected ${#RAN_SPECS[@]}"
fi

if grep -q 'GroupControllerGetCapabilities' <<< "${ran}"; then
    err "the parser counted a spec the suite skipped"
else
    ok "the parser leaves out the specs the suite skipped"
fi

for rpc in ${CSI_SANITY_EXPECTED_RPCS}; do
    if grep -qE "(^|[^[:alnum:]])${rpc}([^[:alnum:]]|$)" <<< "${ran}"; then
        ok "the ${rpc} spec is among the specs that ran"
    else
        err "the ${rpc} spec is not among the specs that ran"
    fi
done

# --- the assertion accepts a run that covered what it claims ---
if csi_sanity_assert_ran "${FIXTURE}" >/dev/null 2>&1; then
    ok "the assertion accepts a run that covered the RPCs it claims"
else
    err "the assertion rejects a run that covered the RPCs it claims"
fi

# --- a focus regex that matches nothing ---
# Without the bullets, no spec ran — and ginkgo exits 0 in that case.
grep -v '•' "${FIXTURE}" > "${WORK}/nothing-ran.log"
if csi_sanity_assert_ran "${WORK}/nothing-ran.log" >/dev/null 2>&1; then
    err "the assertion accepts a run in which no spec ran"
else
    ok "the assertion rejects a run in which no spec ran"
fi

# --- the specs ran, but not the ones the phase claims to cover ---
sed 's/ControllerGetCapabilities/ControllerGetsNothing/g' "${FIXTURE}" > "${WORK}/other-rpc.log"
if csi_sanity_assert_ran "${WORK}/other-rpc.log" >/dev/null 2>&1; then
    err "the assertion accepts a run that did not cover ControllerGetCapabilities"
else
    ok "the assertion rejects a run that did not cover ControllerGetCapabilities"
fi

# --- no output at all ---
: > "${WORK}/empty.log"
if csi_sanity_assert_ran "${WORK}/empty.log" >/dev/null 2>&1; then
    err "the assertion accepts an empty run"
else
    ok "the assertion rejects an empty run"
fi

printf '=== %d error(s) ===\n' "${ERRORS}"
[[ "${ERRORS}" -eq 0 ]] || exit 1
exit 0
