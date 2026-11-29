#!/usr/bin/env bash
#
# tests/e2e/common/deploy-hdfs-pod.sh
#
# Shared HDFS-pod deployer for csi-e2e workflows (simple + kerberos).
# Replaces two near-duplicate 30–70-line inline blocks in
# .github/workflows/csi-e2e.yml. Manifests (hdfs-pod.yaml /
# hdfs-kerberos-pod.yaml) and the envsubst fix for hostAliases were
# extracted in earlier commits (8a7c414 / df37e6c / cb47063); this
# script absorbs the remaining deploy orchestration:
#   - namespace create (idempotent)
#   - kubectl apply (with envsubst for kerberos hostAliases)
#   - pod Ready wait
#   - svc ClusterIP → /etc/hosts (hostNetwork nodeplugin)
#   - 30-iteration dfsadmin -report readiness loop with `Live datanodes`
#     gate, success/failure diagnostic tails
#
# Behaviour split:
#   - simple    : kubectl apply -f hdfs-pod.yaml
#                 dfsadmin runs as `su - hdfs -c "..."` (no auth)
#                 120s pod-Ready timeout
#   - kerberos  : envsubst < hdfs-kerberos-pod.yaml | kubectl apply -f -
#                 dfsadmin runs directly (kinit handles auth)
#                 300s pod-Ready timeout (cold first-pull of dyrnq/hdfs)
#                 kinit each iteration; transient failure absorbed by `|| true`
#
# Usage:
#   # from a workflow step (sourced so function is in scope):
#   . tests/e2e/common/deploy-hdfs-pod.sh
#   deploy_hdfs_pod simple   csi-mntrs /tmp/kubeconfig
#   deploy_hdfs_pod kerberos csi-mntrs /tmp/kubeconfig
#
#   # direct invocation (local dev):
#   bash tests/e2e/common/deploy-hdfs-pod.sh kerberos csi-mntrs /tmp/kubeconfig
#
# All six parameters are optional (defaults shown below).

# Guard against double-include.
if [[ -n "${__DEPLOY_HDFS_POD_LOADED:-}" ]]; then
    return 0 2>/dev/null || true
fi
__DEPLOY_HDFS_POD_LOADED=1

# dump_hdfs_pod_internals <kubeconfig> <namespace>
#
# Collect the HDFS container's internal state after the readiness loop
# fails. `kubectl logs hdfs` only shows the s6 longrun banners — the
# `hdfs namenode -format` output lands in the per-daemon log file under
# /opt/hadoop/logs, and the resolver configuration decides whether the
# NameNode's startup-time name resolution can complete at all. Without
# these, a "NameNode never came up" failure is completely opaque.
#
# Best-effort throughout: the whole block must never turn a diagnostic
# into a second failure.
#
# TWO independent bounds, because the container runs processes that spin
# at ~100% CPU and never exit:
#
#   1. runner-side `timeout` around `kubectl exec`. The in-container
#      timeout can only kill the direct child (bash); a container-side
#      grandchild (the JVM) survives it and keeps the exec stdout pipe
#      open, so `kubectl exec` would never return and the whole CI job
#      would hang until GitHub's 6h timeout. Killing kubectl on the
#      runner side closes the pipe for good. The output is captured to
#      a file first so whatever arrived before the kill is still read.
#   2. in-container `timeout` around the remote script, so the remote
#      work also stops on its own.
#
# Every individual command inside the remote script is bounded too: one
# wedged command (a `getent` against a broken resolver, a `java -version`
# stuck on entropy) would otherwise block the whole remote script.
dump_hdfs_pod_internals() {
    local kubeconfig="${1:-/tmp/kubeconfig}"
    local namespace="${2:-csi-mntrs}"

    local pod_ip
    pod_ip=$(kubectl --kubeconfig "$kubeconfig" -n "$namespace" get pod hdfs \
        -o jsonpath='{.status.podIP}' 2>/dev/null || true)

    echo
    echo "=== HDFS pod internals ==="
    # The remote script is single-quoted, so it must stay free of
    # single quotes — the values it needs arrive via env.
    local dump_out=/tmp/hdfs-dump.txt
    timeout -k 10 420 kubectl --kubeconfig "$kubeconfig" -n "$namespace" exec hdfs -- \
        env POD_IP="$pod_ip" timeout -k 10 360 bash -c '
            echo "--- hostname / addresses ---"
            hostname 2>&1
            hostname -i 2>&1
            echo "--- /etc/hosts ---"
            cat /etc/hosts 2>&1
            echo "--- /etc/resolv.conf ---"
            cat /etc/resolv.conf 2>&1
            echo "--- /etc/nsswitch.conf ---"
            cat /etc/nsswitch.conf 2>&1
            echo "--- resolver timings ---"
            s=$(date +%s%N); timeout -k 2 10 getent hosts hdfs 2>&1; e=$(date +%s%N)
            echo "getent_hdfs_ms=$(( (e-s)/1000000 ))"
            s=$(date +%s%N); timeout -k 2 10 getent ahosts hdfs 2>&1 | head -6; e=$(date +%s%N)
            echo "ahosts_hdfs_ms=$(( (e-s)/1000000 ))"
            s=$(date +%s%N); timeout -k 2 10 getent hosts "$POD_IP" 2>&1; e=$(date +%s%N)
            echo "getent_podip_ms=$(( (e-s)/1000000 ))"

            # Process table with CPU time. /proc/<pid>/stat field 14/15 are
            # utime/stime in clock ticks — the direct measurement of the
            # "stuck at 100% CPU" symptom and of WHICH process burns it.
            echo "--- process table (stat / cmdline / wchan) ---"
            for p in /proc/[0-9]*; do
                [ -r "$p/stat" ] || continue
                pid=${p#/proc/}
                echo "STAT $pid :: $(cat $p/stat 2>/dev/null | cut -c1-260)"
                echo "CMD  $pid :: $(tr "\0" " " < $p/cmdline 2>/dev/null | cut -c1-200)"
                echo "WCH  $pid :: $(cat $p/wchan 2>/dev/null)"
            done

            # Detail of the processes that are stuck. The NameNode format
            # and the DataNode readiness probe both show up as
            # "gosu hdfs /opt/hadoop/bin/hdfs ..." pinned at ~100% CPU
            # with no java child — i.e. they never reach the JVM. The
            # exe/argv split below says which layer they are stuck in.
            echo "--- stuck process detail ---"
            for p in /proc/[0-9]*; do
                cmd=$(tr "\0" " " < "$p/cmdline" 2>/dev/null)
                case "$cmd" in
                    *format*|*dfsadmin*|*namenode*) ;;
                    *) continue ;;
                esac
                echo "== pid ${p#/proc/}"
                echo "   exe      : $(readlink -f "$p/exe" 2>&1)"
                echo "   argv     :"
                tr "\0" "\n" < "$p/cmdline" 2>/dev/null | sed "s/^/      /"
                echo "   wchan    : $(cat "$p/wchan" 2>&1)"
                grep -E "^State|^PPid|^Threads" "$p/status" 2>&1 | sed "s/^/   /"
                echo "   children : $(cat "$p/task/"*/children 2>/dev/null | tr "\n" " ")"
                echo "   fds      :"
                ls -l "$p/fd" 2>&1 | head -12 | sed "s/^/      /"
            done

            # Did the format get anywhere? `current/` + VERSION + the
            # fsimage in the name dir is the difference between "the
            # shell never reached the JVM" and "the JVM started and
            # died inside NameNode.format()".
            echo "--- name dir (did the format create anything?) ---"
            ls -la /var/lib/hadoop/namenode/ 2>&1
            echo "--- /opt/hadoop/logs ---"
            ls -la /opt/hadoop/logs/ 2>&1
            echo "--- namenode per-daemon log tail ---"
            for f in /opt/hadoop/logs/*namenode*; do
                [ -f "$f" ] || continue
                echo "## $f"
                tail -60 "$f"
            done
            echo "--- shared hadoop.log tail ---"
            tail -60 /opt/hadoop/logs/hadoop.log 2>&1

            echo "--- java / JAVA_HOME sanity ---"
            echo "JAVA_HOME=${JAVA_HOME:-<unset>}"
            echo "USER=${USER:-<unset>}"
            echo "EUID=$(id -u)"
            ls -l /usr/lib/jvm/ 2>&1
            echo "current-java -> $(readlink -f /usr/lib/jvm/current-java 2>&1)"
            command -v java 2>&1
            timeout -k 5 20 java -version 2>&1 | head -3
            echo "java_version_rc=$?"

            # The NameNode is launched by the s6 longrun as
            #   gosu hdfs /opt/hadoop/bin/hdfs namenode -format ...
            # while the CI readiness probe runs
            #   su - hdfs -c "/opt/hadoop/bin/hdfs dfsadmin -report"
            # The second one works (it reaches the JVM and fails with a
            # ConnectException), the first one spins. gosu preserves the
            # environment verbatim, su resets it — so diff the two.
            echo "--- env diff: gosu service env vs su - env ---"
            svc_pid=""
            for p in /proc/[0-9]*; do
                cmd=$(tr "\0" " " < "$p/cmdline" 2>/dev/null)
                case "$cmd" in
                    *"./run namenode"*) svc_pid="${p#/proc/}" ;;
                esac
            done
            echo "s6 namenode service pid: ${svc_pid:-<not found>}"
            if [ -n "$svc_pid" ]; then
                tr "\0" "\n" < "/proc/$svc_pid/environ" 2>/dev/null | sort > /tmp/env_gosu.txt
            else
                : > /tmp/env_gosu.txt
            fi
            timeout -k 5 20 su - hdfs -c "env" 2>/dev/null | sort > /tmp/env_su.txt
            echo "== only in the gosu/service env =="
            comm -23 /tmp/env_gosu.txt /tmp/env_su.txt
            echo "== only in the su - env =="
            comm -13 /tmp/env_gosu.txt /tmp/env_su.txt

            # A/B: same command, two environments. The readiness loop of
            # the container uses the -fs form (hdfs-common.sh
            # hdfs_wait_for_namenode); the CI probe uses the plain form.
            # If gosu hangs where su works, the environment is the
            # difference; if both hang, it is the network/pod.
            echo "--- A/B: gosu vs su - on the same command ---"
            ( ulimit -f 2048; timeout -k 5 40 gosu hdfs /opt/hadoop/bin/hdfs dfsadmin \
                -fs "hdfs://hdfs:8020" -report </dev/null > /tmp/ab_gosu_fs.log 2>&1 ) || true
            echo "== gosu -fs =="
            tail -8 /tmp/ab_gosu_fs.log 2>&1
            ( ulimit -f 2048; timeout -k 5 40 su - hdfs -c \
                "/opt/hadoop/bin/hdfs dfsadmin -fs hdfs://hdfs:8020 -report" \
                </dev/null > /tmp/ab_su_fs.log 2>&1 ) || true
            echo "== su - -fs =="
            tail -8 /tmp/ab_su_fs.log 2>&1

            # Run the FAILING startup path under "bash -x" so the trace
            # shows the exact line that spins. The command must be the
            # real one: "hdfs version" walks a DIFFERENT path than
            # "namenode -format" (version -> hadoop_java_exec, namenode
            # -> hadoop_daemon_handler), so a version trace says nothing
            # about the format hang. A throwaway name dir keeps the
            # state inside the container untouched.
            # Output goes to a FILE, never a pipe. The process being
            # diagnosed spins at 100% CPU and never exits, so it holds
            # the stdout pipe open forever and a plain `tail` blocks on
            # it — the diagnostic then hung the whole CI job for 40+
            # minutes and the job log was never uploaded, so there was
            # nothing left to read. `ulimit -f` caps the file (the
            # writer gets SIGXFSZ/EFBIG and dies once the cap is hit)
            # and `timeout -k` kills it when it is quiet instead of
            # chatty. With no pipe in the chain the writer can never
            # keep the shell blocked.
            echo "--- trace A: gosu + full env (the failing invocation) ---"
            ( ulimit -f 8192; timeout -k 5 40 gosu hdfs /bin/bash -x \
                /opt/hadoop/bin/hdfs namenode -format -force -nonInteractive \
                -Ddfs.namenode.name.dir=file:///tmp/nn-traceA \
                </dev/null > /tmp/traceA.log 2>&1 ) || true
            echo "traceA bytes: $(wc -c < /tmp/traceA.log 2>/dev/null || echo 0)"
            tail -80 /tmp/traceA.log 2>&1
            echo "--- trace B: su - (the variant that reaches the JVM) ---"
            ( ulimit -f 8192; timeout -k 5 40 su - hdfs -c \
                "/bin/bash -x /opt/hadoop/bin/hdfs namenode -format -force -nonInteractive -Ddfs.namenode.name.dir=file:///tmp/nn-traceB" \
                </dev/null > /tmp/traceB.log 2>&1 ) || true
            echo "traceB bytes: $(wc -c < /tmp/traceB.log 2>/dev/null || echo 0)"
            tail -60 /tmp/traceB.log 2>&1
            echo "--- trace C: gosu + empty env ---"
            ( ulimit -f 8192; timeout -k 5 40 gosu hdfs /usr/bin/env -i \
                PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
                /bin/bash -x /opt/hadoop/bin/hdfs namenode -format -force -nonInteractive \
                -Ddfs.namenode.name.dir=file:///tmp/nn-traceC \
                </dev/null > /tmp/traceC.log 2>&1 ) || true
            echo "traceC bytes: $(wc -c < /tmp/traceC.log 2>/dev/null || echo 0)"
            tail -60 /tmp/traceC.log 2>&1
        ' > "$dump_out" 2>&1 || true
    echo "dump bytes: $(wc -c < "$dump_out" 2>/dev/null || echo 0)"
    head -c 400000 "$dump_out" 2>/dev/null
    echo
    echo "=== end HDFS pod internals ==="
}

deploy_hdfs_pod() {
    local mode="${1:-simple}"            # simple | kerberos
    local namespace="${2:-csi-mntrs}"
    local kubeconfig="${3:-/tmp/kubeconfig}"
    local manifest="${4:-}"              # empty → auto-pick by mode
    local timeout="${5:-120}"            # 120 simple, 300 kerberos
    local attempts="${6:-30}"
    # Per-probe timeout. The bound lives on the RUNNER side, around the
    # whole `kubectl exec`. An in-container timeout is not enough: it
    # can only kill its direct child (`su`), and the JVM that `su`
    # started is a grandchild that survives the kill while still holding
    # the exec stdout pipe — `kubectl exec` then never returns and the
    # readiness loop wedges on its FIRST attempt.
    local probe_timeout="${7:-30}"

    # Default manifest to mode-appropriate path when caller didn't override.
    if [ -z "$manifest" ]; then
        if [ "$mode" = "kerberos" ]; then
            manifest="tests/e2e/csi/hdfs-kerberos-pod.yaml"
        else
            manifest="tests/e2e/csi/hdfs-pod.yaml"
        fi
    fi

    # Idempotent namespace create (create --dry-run=client + apply trick —
    # an earlier heredoc referenced `namespace: csi-mntrs` without ever
    # creating it, so apply failed with `namespaces "csi-mntrs" not found`
    # in csi-e2e run 28102259330, 2026-06-24).
    kubectl --kubeconfig "$kubeconfig" create namespace "$namespace" \
        --dry-run=client -o yaml \
        | kubectl --kubeconfig "$kubeconfig" apply -f -

    if [ "$mode" = "kerberos" ]; then
        # hostAliases needs the node's IP and name. hostNetwork makes the
        # HDFS pod share the runner's network namespace, so the DN binds
        # the node IP (not the Service ClusterIP, which on single-node
        # k3s is unreachable). See [[kerberos-single-node-k3s-hostnet]].
        local NODE_IP NODE_NAME
        NODE_IP=$(kubectl --kubeconfig "$kubeconfig" get nodes \
            -o jsonpath='{.items[0].status.addresses[?(@.type=="InternalIP")].address}')
        NODE_NAME=$(kubectl --kubeconfig "$kubeconfig" get nodes \
            -o jsonpath='{.items[0].metadata.name}')
        export NODE_IP NODE_NAME
        echo "node: ${NODE_NAME} ip: ${NODE_IP}"
        # Tighten the substitution surface to only what hostAliases needs —
        # any $HDFS_HOSTNAME/$HDFS_REALM in the manifest is left literal.
        # shellcheck disable=SC2016  # intentional: limit envsubst to these 2 vars
        envsubst '$NODE_IP $NODE_NAME' < "$manifest" \
            | kubectl --kubeconfig "$kubeconfig" apply -f -
    else
        kubectl --kubeconfig "$kubeconfig" apply -f "$manifest"
    fi

    kubectl --kubeconfig "$kubeconfig" -n "$namespace" wait \
        --for=condition=Ready pod/hdfs --timeout="${timeout}s"

    # Service ClusterIP → /etc/hosts so the hostNetwork nodeplugin can
    # resolve `hdfs` without going through kube-dns (which has flaked on
    # single-node k3s).
    local SVC_IP
    SVC_IP=$(kubectl --kubeconfig "$kubeconfig" -n "$namespace" get svc hdfs \
        -o jsonpath='{.spec.clusterIP}')
    echo "$SVC_IP hdfs" | sudo tee -a /etc/hosts

    # Build the dfsadmin -report command. simple uses `su - hdfs -c`
    # (no auth); kerberos uses direct exec (already authenticated by
    # kinit above). Array form avoids eval / quoting pitfalls.
    local report_cmd
    if [ "$mode" = "kerberos" ]; then
        report_cmd=( kubectl --kubeconfig "$kubeconfig" -n "$namespace" exec hdfs --
            /opt/hadoop/bin/hdfs dfsadmin -report )
    else
        report_cmd=( kubectl --kubeconfig "$kubeconfig" -n "$namespace" exec hdfs --
            su - hdfs -c "/opt/hadoop/bin/hdfs dfsadmin -report" )
    fi

    # kerberos failures are noisier (auth race, kdc reachability), so give
    # more log context on the fail-path tail.
    local fail_tail=20
    [ "$mode" = "kerberos" ] && fail_tail=30

    local i
    for i in $(seq 1 "$attempts"); do
        if [ "$mode" = "kerberos" ]; then
            # Transient kinit failure must not abort the loop under
            # `set -e` (GHA's default for `run:` blocks); the real gate
            # is dfsadmin -report below. Without `|| true` the loop
            # aborts in ~0.3s with no diagnostic — see #175 commit 8b5ff6e.
            kubectl --kubeconfig "$kubeconfig" -n "$namespace" exec hdfs -- \
                /usr/bin/kinit -kt /etc/hadoop/hdfs.keytab \
                "hdfs/${HDFS_HOSTNAME}@${HDFS_REALM}" 2>/dev/null || true
        fi
        # The probe writes to a FILE, never a pipe. A container-side
        # process that survives the kill cannot hold a pipe open, so
        # the shell can never be blocked by it — that is what turned
        # the readiness loop into a 6h hang. The runner-side timeout
        # is the outer bound; `|| probe_rc=$?` keeps the failure code.
        local probe_out=/tmp/hdfs-probe.out
        local probe_rc=0
        timeout -k 10 "$probe_timeout" "${report_cmd[@]}" > "$probe_out" 2>&1 || probe_rc=$?
        if [ "$probe_rc" -eq 0 ] && grep -q "Live datanodes" "$probe_out"; then
            echo "HDFS ready after ${i} attempts"
            kubectl --kubeconfig "$kubeconfig" -n "$namespace" logs hdfs 2>&1 | tail -5
            head -10 "$probe_out"
            return 0
        fi
        echo "  attempt $i: waiting for HDFS... (probe rc=$probe_rc)"
        head -5 "$probe_out" | sed "s/^/    /"
        if [ "$i" -eq "$attempts" ]; then
            echo "::error::HDFS not ready after $attempts attempts"
            head -20 "$probe_out"
            kubectl --kubeconfig "$kubeconfig" -n "$namespace" logs hdfs 2>&1 | tail -"$fail_tail"
            dump_hdfs_pod_internals "$kubeconfig" "$namespace"
            return 1
        fi
        sleep 3
    done
}

# Direct invocation dispatch (when not sourced).
if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    set -euo pipefail
    deploy_hdfs_pod "${1:-simple}" "${2:-csi-mntrs}" "${3:-/tmp/kubeconfig}" \
        "${4:-}" "${5:-120}" "${6:-30}"
fi
