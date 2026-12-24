#!/usr/bin/env bash
#
# tests/e2e/common/csi-sanity-assert.sh
#
# The CSI protocol conformance phase of the e2e drivers (issue #739).
#
# csi-sanity (csi-test) is the reference conformance suite: an
# *external* implementation of the CSI spec's expectations, driven
# against a live driver socket. Its verdict is not the driver's own
# opinion about itself — that is the point of running somebody else's
# expectations against it.
#
# ci.yml already runs csi-sanity, but against a memory:// driver that
# the workflow starts itself. This phase runs it against the driver
# that is already serving the backend's volumes — the nodeplugin's
# socket on the node — so the S3, the HDFS and the HDFS-Kerberos jobs
# get protocol-level coverage of the Controller RPCs as well
# (issue #739, item B).
#
# Why the nodeplugin's socket and not the controller's: the
# controller's socket lives in an emptyDir, so it only exists inside
# the cluster. The nodeplugin's socket is a hostPath file — the very
# file the kubelet registers the plugin with — so the CI runner can
# dial it directly:
#
#   /var/lib/kubelet/plugins/csi-mntrs/csi.sock
#
# On a k3s runner that path leads into /var/lib/rancher/k3s/agent,
# which k3s creates root-only: the e2e script runs as an
# unprivileged user, so the lookup and the dial both run as root
# (see csi_sanity_as_root).
#
# The driver registers the Identity, the Controller *and* the Node
# service on that one socket, so the Controller RPCs are reachable
# there too.
#
# The suite's parameters come from the dynamically provisioned PV: its
# resolved storage URL, so the suite talks to the backend this job is
# about (see csi_sanity_write_params).
#
# The phase does not take the suite's word for it: it reads the
# suite's own output back and checks that the specs it claims to cover
# really ran (see csi_sanity_assert_ran). A conformance suite that ran
# nothing is green, and green is what a phase that tests nothing looks
# like.
#
# The suite is skipped when CSI_SANITY_BIN is not set — a local run
# without the binary cannot run it. The CI side is pinned by the lint
# (tests/e2e/csi/lint-failure-paths.sh): every backend job has to
# provide the binary, so the phase cannot silently vanish in CI.

# Guard against double-include.
if [[ -n "${__CSI_SANITY_ASSERT_LOADED:-}" ]]; then
    return 0 2>/dev/null || true
fi
__CSI_SANITY_ASSERT_LOADED=1

# The e2e scripts have their own `log`; fall back to a plain echo when
# this file is used on its own (same trick as csi-expansion-assert.sh).
_csi_sanity_log() {
    if declare -F log >/dev/null 2>&1; then
        log "$@"
    else
        printf '%s\n' "$@" >&2
    fi
}

# ---------- what the phase covers ----------

# The RPCs this phase focuses on.
#
# The Controller RPCs are the point of the phase: until now the only
# protocol-level test of the driver ran against a memory:// driver
# that CI starts itself, and the e2e jobs only ever checked the data
# path. These are exactly the RPCs a StorageClass depends on, so a
# driver that answers them wrongly breaks dynamic provisioning in a
# way no I/O assertion would notice.
#
# The node-side RPCs are limited to the two that mount nothing:
# NodeGetCapabilities and NodeGetInfo. NodeStageVolume /
# NodePublishVolume mount inside the nodeplugin's container, while
# the suite runs on the runner — a different mount namespace — so
# they cannot be exercised from here.
#
# The identity RPCs come along for free on the same socket and pin
# what the sidecars read at registration time.
#
# The pattern is matched against the *full* spec text (the Describe,
# the Context and the It joined), so "CreateVolume" selects the whole
# CreateVolume suite.
CSI_SANITY_FOCUS='ControllerGetCapabilities|CreateVolume|DeleteVolume|NodeGetCapabilities|NodeGetInfo|GetPluginCapabilities|GetPluginInfo|Probe'

# The specs the driver deliberately does not satisfy, and why.
#
#   * the same name with a different capacity -> the spec asks for
#     ALREADY_EXISTS. The driver is stateless: its volume id is the
#     storage URL, so it cannot tell the two requests apart. It needs
#     a name -> capacity map, which is its own issue (#772).
#
# The three INVALID_ARGUMENT specs that used to be here — "no name",
# "no volume capabilities" and "no volume id" — are gone since issue
# #771: the driver rejects those fields now, so the specs run and
# pass. The rejection is pinned by the protocol tests in
# csi/mntrs-csi/tests/csi_protocol_test.rs, which assert the error
# code and the exact message for every REQUIRED field.
#
# The list must not grow: every alternative here suppresses a spec
# the driver does not satisfy, so adding one hides a regression
# instead of reporting it. The lint in tests/e2e/csi/lint-failure-
# paths.sh (invariant I32) holds the list to this one entry — a
# change that genuinely needs another gap has to update that
# invariant in the same commit.
#
# The pattern is scoped by its suite ("CreateVolume...") on purpose:
# the same It text exists in the node-side suites, and an unscoped
# alternation would skip those too.
#
# This list describes the spec set of csi-test v5.6.0, which is the
# version the CI workflow pins.
CSI_SANITY_SKIP='CreateVolume.*should fail when requesting to create a volume with already existing name and different capacity'

# How many specs the focused set runs on csi-test v5.6.0.
#
# The focus regex selects a set of the suite's specs; of those, the
# skip list above removes the ones the driver does not satisfy, some
# are pending, and the suite skips others itself (the capability-gated
# source-snapshot / source-volume / attribute-class specs). The phase
# asserts that the suite really *ran* at least CSI_SANITY_MIN_SPECS of
# them: a focus regex that matches nothing leaves ginkgo with nothing
# to do, and it exits 0 when it runs no spec at all. That is the same
# false-green shape issue #738 was about, one level down.
#
# The exact count moves with every csi-test version bump, and nothing
# asserts it — the floor is deliberately loose so a version bump does
# not turn the phase red for no reason.
CSI_SANITY_MIN_SPECS=10

# The RPCs the suite has to have *run* — not merely to know about. If
# the focus regex ever stops matching one of them (a renamed spec), the
# phase would quietly test less than it claims to.
CSI_SANITY_EXPECTED_RPCS='ControllerGetCapabilities CreateVolume DeleteVolume NodeGetCapabilities NodeGetInfo'

# ---------- the parameters ----------

# Quote a value as a YAML double-quoted scalar.
#
# The suite decodes the parameters file into a map[string]string, so
# an unquoted "true" / "false" would fail to load (YAML reads it as a
# boolean) and an unquoted URL with a colon would not be a plain
# string either. Every value is quoted.
_csi_sanity_yaml_quote() {
    local v="$1"
    v="${v//\\/\\\\}"   # backslash
    v="${v//\"/\\\"}"   # double quote
    printf '"%s"' "${v}"
}

# Write the csi-sanity parameters file.
#
# $1 = the file to write
# $2 = the dynamic PV to take the storage URL from
#
# The suite gets one parameter: the dynamic PV's resolved storage
# URL, so it talks to the backend this job is about, plus a
# "/csi-sanity" suffix so the volume the suite creates is not the
# live volume of the e2e run. The suite unstages every volume it
# created, and the driver's unstage removes the volume's cache
# directory — which is the live mount's cache directory when the id
# is the live volume's.
#
# The raw `prefix` / `path` / `pathPattern` are *not* passed on: the
# PV already carries the resolved URL, and feeding the raw prefix
# and path pattern back in would join them a second time (the
# driver's resolver joins them in the StorageClass stage, which is
# the stage CreateVolume runs in).
#
# Prints nothing; returns non-zero when the PV has no storage URL.
csi_sanity_write_params() {
    local out="$1" pv="$2" storage

    : > "${out}"
    chmod 0600 "${out}"

    # The resolved storage URL is the only parameter the driver needs
    # for the RPCs the suite calls. The PV's other attributes — the
    # credentials — are never touched by CreateVolume / DeleteVolume:
    # the driver resolves the URL and hands it back, it does not talk
    # to the backend. Copying them into a temp file would only spread
    # secrets, so they stay in the PV.
    #
    # `storage` is always there: the controller stage resolves the
    # StorageClass's parameters and writes the resolved URL back into
    # the volume context, and the volume context is what the PV
    # carries. So the URL below is already the *resolved* one — base
    # plus prefix plus the expanded path pattern — and it must not be
    # joined a second time.
    storage="$(${KUBECTL:-kubectl} get pv "${pv}" \
        -o jsonpath='{.spec.csi.volumeAttributes.storage}' 2>/dev/null || true)"

    [[ -n "${storage}" ]] || return 1

    # The "/csi-sanity" suffix keeps the suite's volume out of the
    # live volume's prefix: the suite deletes every volume it created
    # and the driver's unstage removes the volume's cache directory —
    # which is the live mount's cache directory when the id is the
    # live volume's.
    printf 'storage: %s\n' \
        "$(_csi_sanity_yaml_quote "${storage%/}/csi-sanity")" >> "${out}"
    return 0
}

# ---------- the suite ----------

# Run a command as root.
#
# The nodeplugin's socket is created by the driver, which runs as root
# in the container, and it lives under the kubelet's plugin directory.
# On a k3s runner that directory is reached through
# /var/lib/rancher/k3s/agent/kubelet, which k3s creates root-only —
# so an unprivileged user cannot even *stat* the socket, let alone
# dial it. Everything that touches the socket therefore runs as root.
#
# Prints nothing; returns the command's own exit code. When there is
# no root to escalate to (no sudo, and we are not root ourselves), the
# command is run as the current user — which is the right thing for a
# local run where the driver was started by hand.
csi_sanity_as_root() {
    if [[ "$(id -u)" == "0" ]]; then
        "$@"
        return $?
    fi
    if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
        sudo -n "$@"
        return $?
    fi
    # No passwordless sudo on this host: run as ourselves. Where the
    # kubelet's plugin directory is readable by this user that works
    # fine; where it is not, the lookup reports "not found" and the
    # phase says so.
    "$@"
}

# Derive the host path of the nodeplugin's socket from the DaemonSet.
#
# The deployment mounts the kubelet's plugin directory into the
# container as /plugin and the driver serves its socket there
# (csi/deploy/kubernetes/1.20/05-nodeplugin.yaml). The host path of
# that directory is what the runner has to dial, and it is written
# down in the DaemonSet's volume spec — asking the cluster beats
# guessing the layout of the runner's kubelet.
#
# Prints the socket path; returns 1 when the DaemonSet does not say.
csi_sanity_socket_from_daemonset() {
    local ds hostpath
    ds="${CSI_SANITY_DAEMONSET:-csi-nodeplugin-mntrs}"

    hostpath="$(${KUBECTL:-kubectl} get ds "${ds}" -n "${CSI_NAMESPACE:-csi-mntrs}" \
        -o jsonpath='{.spec.template.spec.volumes[?(@.name=="plugin-dir")].hostPath.path}' \
        2>/dev/null)" || return 1

    [[ -n "${hostpath}" ]] || return 1
    printf '%s/csi.sock' "${hostpath%/}"
}

# Find the nodeplugin's socket on this host.
#
# The candidates, in order:
#
#   1. $CSI_SANITY_SOCKET — an explicit override.
#   2. the host path the DaemonSet mounts the plugin directory at.
#   3. the kubelet's default plugin directory.
#   4. a search under the kubelet's plugin directories.
#
# The search runs as root (see csi_sanity_as_root): on k3s the
# kubelet's plugin directory is not traversable by the user the e2e
# script runs as, and a lookup that cannot stat the path reports "not
# found" for a socket that is right there.
#
# Prints the socket path; returns 1 when there is none.
csi_sanity_find_socket() {
    local socket dir found

    for socket in "${CSI_SANITY_SOCKET:-}" \
                  "$(csi_sanity_socket_from_daemonset 2>/dev/null || true)" \
                  "/var/lib/kubelet/plugins/csi-mntrs/csi.sock"; do
        [[ -n "${socket}" ]] || continue
        if csi_sanity_as_root test -S "${socket}" 2>/dev/null; then
            printf '%s' "${socket}"
            return 0
        fi
    done

    for dir in /var/lib/kubelet/plugins /var/lib/rancher/k3s/agent/kubelet/plugins; do
        found="$(csi_sanity_as_root find "${dir}" -maxdepth 3 -type s -name 'csi.sock' 2>/dev/null | head -1 || true)"
        if [[ -n "${found}" ]]; then
            printf '%s' "${found}"
            return 0
        fi
    done
    return 1
}

# Print what the socket search turned up.
#
# A "the socket was not found" failure is only actionable with the
# host's layout in front of you: whether the directory exists, who
# owns it, whether it is traversable at all. This dumps the kubelet's
# plugin directories into the CI log so the next run says *why*
# instead of just "no".
#
# The listing runs as the current user, on purpose: "Permission
# denied" is itself the answer when the directory is root-only.
csi_sanity_dump_socket_search() {
    local dir

    _csi_sanity_log "  the kubelet plugin directories on this host:"
    for dir in /var/lib/kubelet /var/lib/kubelet/plugins \
               /var/lib/rancher/k3s/agent/kubelet \
               /var/lib/rancher/k3s/agent/kubelet/plugins; do
        _csi_sanity_log "    ${dir}: $(ls -ld "${dir}" 2>&1 | head -1)"
    done
}

# Run the csi-sanity suite.
#
# $1 = the socket to dial (unix:///path)
# $2 = the parameters file
# $3 = the working directory (the mount + staging dirs live in it)
#
# The workdir has to be fresh: the suite creates the mount and the
# staging directory itself and *fails* if they already exist.
#
# The suite's output goes to stderr (that is where the CI log wants
# it) and to $3/sanity.log — the phase's assertion reads the file back
# to tell the specs that ran from the ones the suite skipped. The
# JUnit report is written to $3/report.xml.
#
# Returns the suite's exit code.
csi_sanity_run() {
    local socket="$1" params="$2" workdir="$3"
    local socket_path="${socket#unix://}"
    local -a cmd
    local rc=0

    cmd=("${CSI_SANITY_BIN}")
    if [[ "$(id -u)" != "0" ]] && [[ ! -w "${socket_path}" ]]; then
        # Dialing a unix socket needs write permission on the socket
        # file, and *reaching* the file needs permission on every
        # directory above it. The socket is created by the driver,
        # which runs as root in the container, and it lives under the
        # kubelet's plugin directory — root-only on a k3s runner. The
        # e2e scripts run as an unprivileged user, so the suite runs
        # under sudo.
        if ! command -v sudo >/dev/null 2>&1; then
            _csi_sanity_log "  no sudo on this host and ${socket_path} is not writable by $(id -un)"
            return 1
        fi
        cmd=(sudo -n "${CSI_SANITY_BIN}")
    fi

    # The redirect happens in this shell, so the log file belongs to
    # the e2e user even when the suite itself runs as root.
    "${cmd[@]}" \
        --csi.endpoint="${socket}" \
        --csi.testvolumeparameters="${params}" \
        --csi.mountdir="${workdir}/mount" \
        --csi.stagingdir="${workdir}/staging" \
        --ginkgo.focus="${CSI_SANITY_FOCUS}" \
        --ginkgo.skip="${CSI_SANITY_SKIP}" \
        --ginkgo.junit-report="${workdir}/report.xml" \
        --ginkgo.v > "${workdir}/sanity.log" 2>&1 || rc=$?

    cat "${workdir}/sanity.log" >&2

    return "${rc}"
}

# Print the specs the suite actually ran.
#
# $1 = the suite's output
#
# ginkgo's verbose output prints one block per spec, separated by a
# line of dashes: the spec's text, the source location, the STEP lines
# and then either a "• [N seconds]" bullet — the spec ran — or an
# "S [SKIPPED] [N seconds]" marker, which the suite prints for the
# specs it skips itself. The bullet is what tells the two apart.
#
# The JUnit report cannot answer this: ginkgo writes *every* spec into
# it, the skipped ones included, so its entries say nothing about what
# ran.
#
# Prints the text of every spec that ran, one per line.
csi_sanity_ran_specs() {
    local log="$1"

    awk '
        BEGIN { state = 0; spec = "" }
        {
            # ginkgo colours its output; the markers below are plain.
            gsub(/\033\[[0-9;]*m/, "")
            if ($0 ~ /^-+[[:space:]]*$/) { state = 1; spec = ""; next }
            if (state == 0) { next }
            if (state == 1) {
                if ($0 ~ /^[[:space:]]*$/) { next }
                spec = $0
                state = 2
                next
            }
            if ($0 ~ /^[[:space:]]*•[[:space:]]\[/) { print spec; state = 0 }
        }
    ' "${log}"
}

# Assert that the suite really ran the specs the phase claims to cover.
#
# $1 = the suite's output
#
# Two things have to hold:
#
#   * the suite ran enough specs. A focus regex that matches nothing
#     (a renamed spec, a typo) leaves ginkgo with nothing to do, and it
#     exits 0 when it runs no spec at all — the same false-green shape
#     issue #738 was about, one level down.
#   * the specs it ran include the RPCs the phase is about. One
#     renamed spec would otherwise cost one RPC its coverage without
#     the phase noticing.
csi_sanity_assert_ran() {
    local log="$1" names ran rpc

    if [[ ! -s "${log}" ]]; then
        _csi_sanity_log "  the suite wrote no output — it did not run"
        return 1
    fi

    names="$(csi_sanity_ran_specs "${log}")"
    ran="$(grep -c . <<< "${names}" || true)"

    if [[ "${ran}" -lt "${CSI_SANITY_MIN_SPECS}" ]]; then
        _csi_sanity_log "  the suite ran only ${ran} spec(s), expected at least ${CSI_SANITY_MIN_SPECS}"
        return 1
    fi

    for rpc in ${CSI_SANITY_EXPECTED_RPCS}; do
        # The name has to stand on its own: "ControllerGetCapabilities"
        # is a substring of the group controller's similarly named
        # spec, and that one never runs.
        if ! grep -qE "(^|[^[:alnum:]])${rpc}([^[:alnum:]]|$)" <<< "${names}"; then
            _csi_sanity_log "  the suite did not run the ${rpc} spec — the focus regex no longer matches it"
            return 1
        fi
    done

    _csi_sanity_log "  the suite ran ${ran} specs"
    return 0
}

# Assert that the suite wrote its JUnit report.
#
# $1 = the JUnit report
#
# The report is what the CI artifacts and the test dashboards read; a
# suite that ran without writing one (a misspelled flag, a driver that
# died early) leaves nothing behind.
#
# What the report *contains* is not checked here: ginkgo writes every
# spec into it, the skipped ones included, so its entries say nothing
# about what ran — csi_sanity_assert_ran answers that.
csi_sanity_assert_report() {
    local report="$1"

    if [[ ! -s "${report}" ]]; then
        _csi_sanity_log "  the suite wrote no JUnit report — it did not run"
        return 1
    fi
    return 0
}
