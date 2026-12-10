# OpenDAL upstream tracking

> **Scope:** Apache OpenDAL upstream issues that affect mntrs
> and any workarounds we currently carry (typically via a
> `[patch.crates-io]` block in `Cargo.toml`). Supersedes the
> GitHub issue tracker reference — when an opendal release is
> cut, scan this document and bump the "resolved in" column.

## Current pinned versions

| Crate | Version | Source | Reason |
|-------|---------|--------|--------|
| `opendal` | `0.60` | crates.io | Bumped from `0.59.5` on 2026-12-10 (issue #722). `0.60.0` ships the S3 conditional delete (#7607), the `Capability` field→accessor rewrite, the `auto-simulate` default feature, and the path-normalization change (#7801). |
| `hdfs-native` | `0.15.1` | crates.io | Reached via opendal 0.60's `opendal-service-hdfs-native`. The `dfs.client.use.datanode.hostname` fork is **no longer needed** — upstream shipped it in `hdfs-native 0.14.1` and the `[patch.crates-io]` block is gone. `0.15.x` is a pure crate split (`hadoop-native 0.1.0`); the Kerberos GSSAPI bytes are unchanged. |

---

## 🔴 High priority — affects write durability or rename semantics

### opendal#7400 — WriteGenerator buffered data loss on write failure

- **Tracking:** <https://github.com/apache/opendal/pull/7400>
- **Status:** PR closed **without merging** (2026-11). **Needs re-verification against opendal 0.60.0**: the write path was rewritten (`WriteGenerator` → `opendal-core/src/types/write/writer.rs`), so the original analysis no longer describes the code that ships.
- **Impact on mntrs:** mntrs calls `op.write_with()` (one-shot) on the cold-cache write path, and `op.writer_with()` only on the multi-part path (when the backend advertises `write_can_multi`). The buffered-bytes-lost-on-failure failure mode described in the original PR applied to `WriteGenerator`'s internal buffer.
- **Workaround (current):** `mntrs list-dirty <cache-dir>` (PR #401) surfaces the orphan sidecar; `writeback_recovery` reattempts on next mount. We accept silent-loss-of-buffered-bytes on remote failure as a documented opendal limitation.
- **Action:** Re-check whether 0.60.0's `Writer` still drops unwritten buffered bytes when the inner write fails. If it does not, drop the `list-dirty` workaround. If it does, keep it.

### opendal#7607 — S3 conditional `DeleteObject` (`If-Match`)

- **Tracking:** <https://github.com/apache/opendal/pull/7607>
- **Status:** **Merged 2026-08-24**, shipped in **opendal 0.60.0** (`feat(services/s3): add conditional delete with if-match`). Azure services got the same in #8142.
- **Impact on mntrs:** Tied to issue [#145](../issues/145) (rename/unlink S3 semantics). Today mntrs sends unconditional `DeleteObject` on `unlink`; if the object was modified between `lookup` and `unlink` (or by an external writer on a shared bucket), we silently delete the newer version. `If-Match` would give us CAS semantics — safe-delete against the version we stat'd.
- **Workaround (current):** None. Document the race in the user-facing `mount` help; advise against concurrent writers on shared buckets.
- **Action:** **Follow-up needed.** Wire the conditional delete into the FUSE `unlink` handler. Tracked in issue #722's follow-up list — deliberately *not* done in the opendal 0.60.0 bump PR: the unlink path carries the #614 / #619 / #620 fixes, and the change needs `InodeEntry` to carry the stat-time etag/version first.

---

## 🟡 Medium priority — affects specific backends or path handling

### opendal#7801 — `normalize_path` whitespace trim removal

- **Tracking:** <https://github.com/apache/opendal/pull/7801>
- **Status:** **Landed in opendal 0.60.0** (verified by source diff: `opendal-core-0.60.0/src/raw/path.rs:107` no longer calls `path.trim()`, and strips `.` components). This also closed opendal#6577 ("fail to read files with trailing whitespaces").
- **Impact on mntrs:** Operation paths now preserve leading/trailing whitespace and drop `.` components. mntrs builds backend paths as `format!("{}/{}", parent_path, name)` from the kernel-supplied name, so a POSIX file literally named `" foo"` now addresses the key `" foo"` instead of the trimmed `"foo"`. That is a **fix**, not a regression: before, such a file was unreachable (the trimmed key did not exist), and objects created by mntrs under a padded name were stored under the trimmed key — those keys are still listed and still stat-able, since the backend holds them verbatim.
- **Workaround (current):** None needed.
- **Action:** Done in issue #722 (the 0.60.0 bump) — the local mount test matrix was re-run against the new opendal: 291 unit tests + the xattr integration targets pass.

### opendal#7705 — recursive `list` non-trailing-slash path fix

- **Tracking:** <https://github.com/apache/opendal/pull/7705>
- **Status:** Closed 2026-11-21 **without a merge commit** — the fix landed in opendal 0.60.0 by another route.
- **Impact on mntrs:** Improves list-path slash handling correctness; included automatically in the 0.60.0 bump.
- **Action:** None — mntrs never issues a recursive list (`op.lister_with()` in `src/lib.rs:2698` is non-recursive), so the native recursive-list path is not on our hot path.

### opendal#4256 — WebDAV `list` implementation incorrect

- **Tracking:** <https://github.com/apache/opendal/issues/4256>
- **Status:** **Closed 2026-11-22**, the same day opendal#7629 (glob listing) merged.
- **Impact on mntrs:** Users on the WebDAV backend may see `ls` return wrong results (missing entries, duplicates, or stale listings). The HDFS+Kerberos + WebDAV paths in `tests/e2e/csi/` would surface this if exercised.
- **Workaround (current):** None. Document in user-facing docs that WebDAV `list` is best-effort.
- **Action:** Run the WebDAV CI matrix when one exists — there is no WebDAV job in CI today, so this is verified only by the local unit + integration suites.

---

## 🟢 Low priority — small surface area or rare triggers

| Issue | Title | Tracking | Impact |
|-------|-------|----------|--------|
| opendal#7629 | `list_with_glob` via `GlobLayer` | <https://github.com/apache/opendal/pull/7629> | **Merged 2026-11-22**, shipped in opendal 0.60.0 — `Capability::list_with_glob()` is now available, with client-side simulation via `SimulateLayer`. mntrs has no glob-aware list path today; this only matters if we expose `--include`/`--exclude` patterns. |
| opendal#6577 | Trailing-whitespace filename can't be read | <https://github.com/apache/opendal/issues/6577> | **Closed** — fixed in opendal 0.60.0 by the path-normalization change (see #7801 above). mntrs no longer needs to work around it. |

---

## hdfs-native fork: `dfs.client.use.datanode.hostname` — **dropped**

This was the only `Cargo.toml [patch.crates-io]` block we carried. It existed to make the k8s HDFS path work end-to-end; full background is in [issue #148](https://github.com/dyrnq/mntrs/issues/148). **The block is gone** — `hdfs-native` now comes straight from crates.io.

### Why a fork (not upstream)

`opendal-service-hdfs-native` was pinned to `hdfs-native ^0.13` in opendal `0.57.0` and `0.58.0` (yanked). The fork `dyrnq/hdfs-native` (rev `419cd0e`) added the missing `dfs.client.use.datanode.hostname` config knob so the client connects to DataNodes via their k8s Service DNS host_name instead of the in-container loopback `ip_addr=127.0.0.1`.

### Upstream status — resolved

- Upstream merged the equivalent in [Kimahriman/hdfs-native#303](https://github.com/Kimahriman/hdfs-native/pull/303) (commit `e339b560`, 2026-06-23).
- Released in `hdfs-native v0.14.1` (2026-07-11).
- opendal side: [apache/opendal#7910](https://github.com/apache/opendal/pull/7910) merged `hdfs-native → 0.14` into opendal — shipped in **`v0.58.1` (2026-07-31)**.
- All four drop-fork conditions were met; the `[patch.crates-io]` block was removed at the opendal 0.58.1 bump.
- opendal 0.60.0 (issue #722) moves to `hdfs-native 0.15.1`, which is a **pure crate split** (`hadoop-native 0.1.0` absorbs the `security` / `common` / `hdfs` modules). The Kerberos GSSAPI request bytes are unchanged (`gssapi.rs:311-405`), and the CRC32C implementation was swapped for a bit-identical one (verified over 20,000 random buffers).

---

## Update policy

When bumping `opendal` (or any related crate) in `Cargo.toml`:

1. Run `cargo update -p opendal` and note the new version.
2. Scan this document for any "Status: Merged" → "Status: Released in opendal X.Y.Z" entries. Update the row.
3. For each entry that says "Action: When #N ships, do X", either land X in the same PR as the version bump, or open a follow-up issue linking to it.
4. If a `[patch.crates-io]` block becomes obsolete (e.g., the hdfs-native fork), delete the block and add a one-line commit message referencing this document and the upstream issue that made the patch unnecessary.

If you find an upstream issue that affects mntrs and isn't listed here, **add it** — this document is the single source of truth for the upgrade-impact matrix.
