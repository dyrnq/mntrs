#!/usr/bin/env bash
#
# tests/e2e/common/install-k3s.sh
#
# Shared k3s installer for csi-integration and csi-e2e workflows.
# Defaults to 3 retries; csi-integration overrides to 1 (see PR notes).
# Writes kubeconfig to BOTH <kubeconfig> and ~/.kube/config so callers
# can use either (csi-e2e uses --kubeconfig, csi-integration uses default).
#
# Usage:
#   bash tests/e2e/common/install-k3s.sh [retries] [kubeconfig-path]
#   # default: 3 retries, /tmp/kubeconfig

# Guard against double-include.
if [[ -n "${__INSTALL_K3S_LOADED:-}" ]]; then
    return 0 2>/dev/null || true
fi
__INSTALL_K3S_LOADED=1

# The k3s version is pinned on purpose.
#
# `get.k3s.io` installs the floating `stable` channel by default, which makes
# a CI result depend on *when* the workflow ran rather than on the commit
# under test. The stable channel moved from v1.36.5+k3s1 to v1.37.2+k3s1
# between 2026-10-26 and 2026-11-08, and under v1.37.2 the CSI e2e HDFS
# fixture's NameNode never finishes coming up — the readiness loop always
# exhausts its 30 attempts with "Connection refused" on hdfs:8020. See issue
# #700 for the full analysis. v1.36.5+k3s1 is the last version under which
# every k3s-backed job was green (CSI e2e HDFS simple + HDFS Kerberos, and
# CSI Integration Test).
#
# Override with K3S_VERSION=vX.Y.Z+k3sN when bumping deliberately.
K3S_VERSION="${K3S_VERSION:-v1.36.5+k3s1}"

install_k3s() {
    local retries="${1:-3}"
    local kubeconfig="${2:-/tmp/kubeconfig}"
    local i
    # get.k3s.io reads INSTALL_K3S_VERSION from the environment and installs
    # exactly that version rather than whatever `stable` currently points at.
    export INSTALL_K3S_VERSION="${K3S_VERSION}"
    for i in $(seq 1 "$retries"); do
        echo "k3s install attempt $i (version ${K3S_VERSION})..."
        if curl -sfL --retry 3 --retry-delay 5 https://get.k3s.io | sh -; then
            break
        fi
        if [ "$i" -eq "$retries" ]; then
            echo "::error::k3s install failed after $retries attempts"
            return 1
        fi
        echo "::warning::k3s install attempt $i failed, retrying in 10s"
        sleep 10
    done

    sudo mkdir -p /root/.kube "$(dirname "$kubeconfig")"
    sudo cp /etc/rancher/k3s/k3s.yaml "$kubeconfig"
    sudo chown "$(id -u)":"$(id -g)" "$kubeconfig"
    # Mirror to ~/.kube/config only if different from primary path
    # (csi-integration passes '~/.kube/config' as \$kubeconfig — would cp to itself).
    # mkdir -p WITHOUT sudo keeps ~/.kube user-owned so the user-mode `cp` works.
    if [ "$kubeconfig" != "$HOME/.kube/config" ]; then
        mkdir -p ~/.kube
        cp "$kubeconfig" ~/.kube/config
    fi
    # The node has to be *registered* before `kubectl wait` can match it.
    #
    # `kubectl wait --all` does NOT block when it currently matches zero
    # objects — it fails immediately with "error: no matching resources
    # found". The `--timeout` flag only starts counting once something
    # matches; it is not "wait at most N seconds".
    #
    # The k3s API server can be listening before the node has registered
    # itself, so there is a window where `kubectl get nodes` returns an
    # empty list. On a slow runner this window is long enough to make
    # the wait below fail with exit code 1 — a race, not a regression
    # (other jobs running the same setup in the same run are often green).
    #
    # So: first poll until at least one node shows up, then wait for it to
    # become Ready. Both steps are bounded and report a clear error.
    for i in $(seq 1 30); do
        if kubectl --kubeconfig "$kubeconfig" get nodes --no-headers 2>/dev/null | grep -q .; then
            break
        fi
        if [ "$i" -eq 30 ]; then
            echo "::error::no k3s node registered within 60s"
            return 1
        fi
        sleep 2
    done
    # The node is registered but may still be NotReady (or get re-created
    # while registering), so retry the Ready wait itself as well.
    for i in $(seq 1 3); do
        if kubectl --kubeconfig "$kubeconfig" wait --for=condition=Ready node --all --timeout=60s; then
            break
        fi
        if [ "$i" -eq 3 ]; then
            echo "::error::k3s node never became Ready"
            return 1
        fi
        echo "::warning::k3s node not Ready yet (attempt $i/3), retrying in 5s"
        sleep 5
    done
}

# Direct invocation dispatch (when not sourced).
if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    set -euo pipefail
    install_k3s "${1:-3}" "${2:-/tmp/kubeconfig}"
fi
