#!/usr/bin/env bash
#
# tests/e2e/common/csi-expansion-assert.sh
#
# Assert that a CSI volume does not grow — the behaviour the
# mntrs-csi driver actually has.
#
# The driver implements neither ControllerExpandVolume nor
# NodeExpandVolume (both return UNIMPLEMENTED) and does not
# advertise EXPAND_VOLUME in ControllerGetCapabilities. Object
# storage has no filesystem capacity to grow, so "the volume stays
# the size it was provisioned with" is the behaviour worth
# asserting.
#
# Issue #744: the three e2e scripts "asserted" expansion in two ways
# that could not fail:
#   - hdfs-kerberos.sh phase 8 asked for a resize and only logged
#     the result. The comment said "Assert we get the expected
#     error" but nothing was compared and the PVC was never read
#     back — the phase passed no matter what the driver did.
#   - s3.sh phase 9 checked the StorageClass's allowVolumeExpansion
#     field. That field is something the *user* wrote; even if the
#     driver started advertising EXPAND_VOLUME tomorrow, the
#     assertion would stay green.
#
# What this helper asserts is what the cluster can actually show:
#
#   1. the driver's own capability list does not advertise expansion
#      (`csi_assert_no_expand_capability`) — the driver-side answer,
#      read from the log line the driver prints when it hands its
#      capabilities to the sidecars;
#   2. the volume's capacity does not change across a resize request,
#      and the PVC does not end up in a resize-pending state
#      (`csi_pvc_size` + `csi_assert_size_unchanged`).
#
# Usage (sourced):
#   . "$(dirname "$0")/../common/csi-expansion-assert.sh"
#   csi_assert_no_expand_capability "${CSI_NAMESPACE}" \
#       || fail "the driver advertises expansion" 2
#   before=$(csi_pvc_size "${E2E_NAMESPACE}" "${DYN_PVC_NAME}")
#   # ... ask the cluster to resize the volume ...
#   if ! csi_assert_size_unchanged "${E2E_NAMESPACE}" "${DYN_PVC_NAME}" "${before}"; then
#       fail "the volume changed size although the driver implements no expansion"
#   fi
#
# Exit codes:
#   0  the volume did not grow (and the PVC is not stuck resizing)
#   1  the volume grew, the PVC is stuck resizing, or the PVC does
#      not report a size at all (which would make the check vacuous)

# Guard against double-include.
if [[ -n "${__CSI_EXPANSION_ASSERT_LOADED:-}" ]]; then
    return 0 2>/dev/null || true
fi
__CSI_EXPANSION_ASSERT_LOADED=1

# The e2e scripts have their own `log`; fall back to a plain echo
# when this file is used on its own.
_csi_expansion_log() {
    if declare -F log >/dev/null 2>&1; then
        log "$@"
    else
        printf '%s\n' "$@" >&2
    fi
}

# The driver's log, for every pod matching `selector`.
#
# The `-c mntrs` is not optional: both the nodeplugin and the
# controller pod run the driver next to a sidecar, and `kubectl
# logs` refuses to guess which container to read.
#
# $1 = namespace, $2 = label selector
csi_driver_log() {
    local ns="$1" selector="$2" pod
    while read -r pod; do
        [[ -n "${pod}" ]] || continue
        ${KUBECTL:-kubectl} -n "${ns}" logs "${pod}" -c mntrs 2>/dev/null || true
    done < <(${KUBECTL:-kubectl} -n "${ns}" get pods -l "${selector}" -o name 2>/dev/null || true)
}

# Assert that the driver does not advertise volume expansion.
#
# The driver logs the capability list it hands to the sidecars:
#
#   csi: advertising controller service capabilities
#       capabilities=["CreateDeleteVolume", "PublishUnpublishVolume"]
#
# That list *is* the driver's answer to ControllerGetCapabilities /
# NodeGetCapabilities — so this is a capability assertion on the
# driver, not on a StorageClass field the user wrote (issue #744).
# The names are generated from the same list the RPC returns, and
# the unit tests in csi/mntrs-csi/src/main.rs pin both.
#
# $1 = the CSI namespace (default: $CSI_NAMESPACE)
#
# Exit codes:
#   0  the driver advertised its capabilities and none of them is
#      an expansion capability
#   1  the driver advertises expansion, or it never logged its
#      capability list (which would make the check vacuous)
csi_assert_no_expand_capability() {
    local ns="${1:-${CSI_NAMESPACE:-csi-mntrs}}"
    local line found=0

    for selector in app=csi-controller-mntrs app=csi-nodeplugin-mntrs; do
        while read -r line; do
            [[ -n "${line}" ]] || continue
            found=1
            if grep -q 'ExpandVolume' <<<"${line}"; then
                _csi_expansion_log "  the driver advertises expansion: ${line}"
                return 1
            fi
        done < <(csi_driver_log "${ns}" "${selector}" \
            | grep 'advertising .* service capabilities' || true)
    done

    if [[ "${found}" -eq 0 ]]; then
        _csi_expansion_log "  the driver did not log its capability list — the assertion would be vacuous"
        return 1
    fi
    return 0
}

# The volume's size, as the cluster reports it.
#
# `.status.capacity.storage` is the size the volume actually has.
# The PVC controller copies the bound PV's capacity into it, but not
# always immediately after binding, so the bound PV's
# `.spec.capacity.storage` is used as a fallback — it is the same
# number.
#
# The *requested* size (`.spec.resources.requests.storage`) is
# deliberately NOT used here: that is the field a resize request
# changes, so comparing it would assert that the request did not
# happen rather than that the volume did not grow. Use
# `csi_pvc_request` for that.
#
# Prints the value on stdout, nothing when the size is unknown.
csi_pvc_size() {
    local ns="$1" pvc="$2" cap pv pv_cap
    cap=$(${KUBECTL:-kubectl} -n "${ns}" get pvc "${pvc}" \
        -o jsonpath='{.status.capacity.storage}' 2>/dev/null || true)
    if [[ -n "${cap}" ]]; then
        printf '%s' "${cap}"
        return 0
    fi
    pv=$(${KUBECTL:-kubectl} -n "${ns}" get pvc "${pvc}" \
        -o jsonpath='{.spec.volumeName}' 2>/dev/null || true)
    if [[ -n "${pv}" ]]; then
        pv_cap=$(${KUBECTL:-kubectl} get pv "${pv}" \
            -o jsonpath='{.spec.capacity.storage}' 2>/dev/null || true)
        if [[ -n "${pv_cap}" ]]; then
            printf '%s' "${pv_cap}"
            return 0
        fi
    fi
    printf ''
}

# The size the PVC asks for.
#
# Prints the value on stdout, nothing when the PVC does not ask for
# one.
csi_pvc_request() {
    local ns="$1" pvc="$2"
    ${KUBECTL:-kubectl} -n "${ns}" get pvc "${pvc}" \
        -o jsonpath='{.spec.resources.requests.storage}' 2>/dev/null || true
}

# The PVC's conditions, one `Type=Status` per line.
_csi_pvc_conditions() {
    local ns="$1" pvc="$2"
    ${KUBECTL:-kubectl} -n "${ns}" get pvc "${pvc}" \
        -o jsonpath='{range .status.conditions[*]}{.type}{"="}{.status}{"\n"}{end}' 2>/dev/null || true
}

# A PVC whose resize request was accepted but never answered is
# stuck in FileSystemResizePending / Resizing.
#
# 0 = not stuck, 1 = stuck.
_csi_resize_pending() {
    local ns="$1" pvc="$2" conditions
    conditions=$(_csi_pvc_conditions "${ns}" "${pvc}")
    if grep -Eq '^(FileSystemResizePending|Resizing)=True$' <<<"${conditions}"; then
        _csi_expansion_log "  the PVC is stuck in a resize-pending state:"
        printf '%s\n' "${conditions}" >&2
        return 1
    fi
    return 0
}

# Assert that the volume behind `pvc` still has the size it had.
#
# $1 = namespace, $2 = PVC name, $3 = the size the PVC had before
# the resize request.
csi_assert_size_unchanged() {
    local ns="$1" pvc="$2" before="$3"
    local after

    if [[ -z "${ns}" || -z "${pvc}" ]]; then
        _csi_expansion_log "csi_assert_size_unchanged: namespace and PVC name are required"
        return 1
    fi
    if [[ -z "${before}" ]]; then
        _csi_expansion_log "the PVC reports no size — the assertion would be vacuous"
        return 1
    fi

    after=$(csi_pvc_size "${ns}" "${pvc}")
    if [[ "${after}" != "${before}" ]]; then
        _csi_expansion_log "  the volume's size changed from ${before} to ${after}"
        return 1
    fi
    _csi_expansion_log "  size after the resize request: ${after} (unchanged)"

    _csi_resize_pending "${ns}" "${pvc}"
}

# Assert that the volume is exactly as big as it was provisioned
# with, and that no expansion is pending.
#
# This is the cluster-side steady state: a driver that expanded
# volumes on its own, or a resize request that was accepted but
# never answered, breaks it.
#
# $1 = namespace, $2 = PVC name
csi_assert_provisioned_size() {
    local ns="$1" pvc="$2"
    local cap req

    if [[ -z "${ns}" || -z "${pvc}" ]]; then
        _csi_expansion_log "csi_assert_provisioned_size: namespace and PVC name are required"
        return 1
    fi

    cap=$(csi_pvc_size "${ns}" "${pvc}")
    req=$(csi_pvc_request "${ns}" "${pvc}")
    if [[ -z "${cap}" || -z "${req}" ]]; then
        _csi_expansion_log "  the PVC reports no size (capacity=${cap:-<none>} request=${req:-<none>}) — the assertion would be vacuous"
        return 1
    fi
    if [[ "${cap}" != "${req}" ]]; then
        _csi_expansion_log "  the volume's capacity (${cap}) is not the size it was provisioned with (${req})"
        return 1
    fi
    _csi_expansion_log "  capacity ${cap} == requested ${req} (the volume did not grow)"

    _csi_resize_pending "${ns}" "${pvc}"
}
