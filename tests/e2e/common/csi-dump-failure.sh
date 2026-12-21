#!/usr/bin/env bash
#
# tests/e2e/common/csi-dump-failure.sh
#
# Dump CSI / kubelet state when a csi-e2e job fails. Used as the
# `Dump on failure` step in csi-e2e.yml (three callsites: s3, hdfs,
# hdfs-kerberos).
#
# Usage:
#   . tests/e2e/common/csi-dump-failure.sh
#   csi_dump_failure <kubeconfig> <namespace> <test_pod> [out_dir]
#
#   defaults: kubeconfig=/tmp/kubeconfig, namespace=csi-mntrs,
#             out_dir=/tmp/csi-dump
#
# Writes every dump into out_dir AND echoes it to stdout — the files
# are what the `Dump on failure` step uploads as an artifact, and the
# stdout copy means the dump also shows up in the job log.
#
# All kubectl calls are `|| true` because the resources may not
# exist yet if the failure was during csi-controller/nodeplugin
# startup (e.g. image pull failure).
#
# test_pod: the static-publish pod name. The dynamic-publish pod
# name is `<test_pod>-dyn`. The e2e scripts create the static PV
# inline (a heredoc inside the script) and the dynamic one through a
# StorageClass, so the two pod names come from the script's
# E2E_POD_NAME / DYN_POD_NAME rather than from a manifest file. The
# static pod is torn down before the dynamic phase starts, so at most
# one of the two exists at a time.
#
# This only produces anything useful if the e2e script left the
# cluster in place — hence KEEP_ON_FAIL=1 in csi-e2e.yml (issue #738:
# before the fix, s3.sh / hdfs.sh deleted everything on the way out
# and this dump came up empty).

# Guard against double-include.
if [[ -n "${__CSI_DUMP_FAILURE_LOADED:-}" ]]; then
    return 0 2>/dev/null || true
fi
__CSI_DUMP_FAILURE_LOADED=1

csi_dump_failure() {
    local kubeconfig="${1:-/tmp/kubeconfig}"
    local namespace="${2:-csi-mntrs}"
    local test_pod="${3:-mntrs-csi-e2e}"
    local out_dir="${4:-/tmp/csi-dump}"

    mkdir -p "$out_dir"

    echo "=== csi-mntrs pods ==="
    kubectl --kubeconfig "$kubeconfig" -n "$namespace" get pods -o wide \
        > "$out_dir/pods.txt" 2>&1 || true
    cat "$out_dir/pods.txt"

    echo
    echo "=== csi-controller log (last 50) ==="
    kubectl --kubeconfig "$kubeconfig" -n "$namespace" \
        logs -l app=csi-controller-mntrs --tail=50 \
        > "$out_dir/controller.log" 2>&1 || true
    cat "$out_dir/controller.log"

    echo
    echo "=== csi-nodeplugin log (last 50) ==="
    kubectl --kubeconfig "$kubeconfig" -n "$namespace" \
        logs -l app=csi-nodeplugin-mntrs --tail=50 \
        > "$out_dir/nodeplugin.log" 2>&1 || true
    cat "$out_dir/nodeplugin.log"

    echo
    echo "=== test pod events (dynamic) ==="
    kubectl --kubeconfig "$kubeconfig" describe pod "${test_pod}-dyn" \
        > "$out_dir/test-pod-dyn.txt" 2>&1 || true
    cat "$out_dir/test-pod-dyn.txt"

    echo
    echo "=== test pod events (static) ==="
    kubectl --kubeconfig "$kubeconfig" describe pod "$test_pod" \
        > "$out_dir/test-pod.txt" 2>&1 || true
    cat "$out_dir/test-pod.txt"

    echo
    echo "=== recent events (last 30) ==="
    kubectl --kubeconfig "$kubeconfig" get events --sort-by=.lastTimestamp \
        > "$out_dir/events.txt" 2>&1 || true
    tail -30 "$out_dir/events.txt"
}

# Direct invocation dispatch (when not sourced).
if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    set -euo pipefail
    csi_dump_failure "$@"
fi