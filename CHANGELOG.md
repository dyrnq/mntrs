# Changelog

All notable changes to mntrs are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/),
and this project follows [Semantic Versioning](https://semver.org/).
Versions before 1.0.0 (including this `0.0.1-alpha`) are **alpha /
pre-release** — APIs may change without notice; do not rely on this
build for production workloads. Dates use the YYYY-MM-DD form.

## Unreleased

### Fixed

- **#700 — the `csi-e2e` HDFS fixture failed on every runner image from
  2026-11-08 on.** The `dyrnq/hdfs` pod never brought up its NameNode:
  the container's `gosu hdfs /opt/hadoop/bin/hdfs ...` children spun at
  100% CPU with the JVM never started, so the readiness loop exhausted
  all 30 attempts with `Connection refused` on `hdfs:8020`. Ubuntu 26.04
  kernels from 7.0.0-41 on stack the containerd AppArmor profile on top
  of the inherited one (CVE-2026-90231), and the stacked label silently
  drops a signal sent between two threads of the same process — which
  is exactly what `gosu`'s `syscall.AllThreadsSyscall` privilege drop
  relies on. Both HDFS pod manifests now set
  `appArmorProfile: Unconfined`, and the temporary `ubuntu-24.04`
  runner pin is gone: both jobs run on `ubuntu-latest` again.

## [0.0.1-alpha.4] - 2026-11-29

Fourth public alpha. Unlike `0.0.1-alpha.3` — which was dependency
maintenance only — this one carries **one user-facing source behavior
change**: the off-mode write path no longer corrupts remote objects
and no longer drops the writeback. On top of that, `Cargo.lock` moved
**119 entries** (112 version bumps + 4 new + 3 removed) across 12
dependency-bump PRs, each one audited by source diff rather than by
reading the upstream changelog alone.

### Highlights

- **#670 — off-mode append corrupted the object and the writeback was
  lost** (#677, `src/lib.rs` / `src/writeback.rs`). Three defects
  stacked on the same off-mode write path:
  1. The pending write buffer was **per handle**. A fresh handle
     started empty and the off-mode write branch grew it with
     `Vec::resize(end, 0)`, so an append (`echo "more" >> f`)
     fabricated a zero-filled prefix and the writeback uploaded
     `[NULs] + data` — **corrupting the remote object**.
  2. A read through a *different* handle could not see the bytes
     until the async upload landed, so `write` + `cat` read back an
     empty file.
  3. `flush()` gated its enqueue on `cpath.exists()` — a race with
     the disk-write pool that creates the cache file asynchronously
     — and cleared the handle's `dirty` flag unconditionally. The
     following `release()` requires `dirty: true`, so it skipped its
     own enqueue and **the write was dropped entirely**.

  The buffer is now **shared per path**
  (`MntrsFs::off_mode_buffers`, a `DashMap<String, OffModeBuffer>`):
  a write-open seeds it from the backend, so an append keeps the bytes
  the file already has; the read path serves it while it holds bytes
  the backend does not have yet; the writeback worker drops the entry
  once the upload carrying exactly those bytes landed, and re-uploads
  the current content when the buffer moved on while the upload was
  in flight; `flush()` only clears `dirty` once the bytes are
  accounted for, so `release()` retries the enqueue instead of losing
  the write. A gap between the buffer end and the write offset is now
  backfilled from the backend instead of zero-filled, and a failed
  backfill rejects the write rather than corrupting the object.

  Also fixes `--vfs-buffer-size=0` reaching opendal as `.chunk(0)`:
  opendal stores `Some(0)`, truncates every chunk to zero bytes and
  spins forever, so the upload never completes — and since the future
  never yields, even the 120 s timeout cannot fire, leaving the
  writeback worker **stalled with its permit held**. `0` now means
  "keep opendal's default chunk".

  Regression: `tests/issue_670_off_mode.rs` (6 cases — append, append
  to a pre-existing backend object, read-after-write, flush+release,
  release-only, and a disk-mode control), wired into the Linux and
  Windows CI.

### Build

- Bump package version `0.0.1-alpha.3` → `0.0.1-alpha.4` in both
  `Cargo.toml` and `csi/mntrs-csi/Cargo.toml`.
- Regenerate `Cargo.lock` for the new version stamp.
- `csi/Dockerfile` builder image Rust `1.91` → `1.99` (#664) — the
  `Atomic*::try_update` API used by `src/mem_limiter.rs` and
  `src/metrics.rs` only stabilized in Rust 1.95, so the 1.91 builder
  aborted with `E0658` and the CSI image could not be published.
- CI probes the FUSE runtime package name instead of hard-coding
  `libfuse3-3` (#665) — `ubuntu-latest` is now Ubuntu 26.04, where the
  package is named `libfuse3-4`.
- The Windows bench regression baseline is seeded and tracked **per
  bench event type** (#688 / #687) — a `pull_request` runner runs up
  to 40% faster than `push`/`schedule`, so a single absolute-time
  baseline held neither.

### Dependency maintenance

12 PRs, `Cargo.lock` only: #667, #674, #676, #679, #682, #684, #686,
#689, #691, #693, #695, #697.

- **9 upstream bug fixes**: `hickory-net` (QoS self-wakeup
  off-by-one), `h2` (HPACK sensitive-header index side channel),
  `hyper` (chunked-trailer bare-LF request smuggling), `hickory-proto`,
  `reqsign-aws-core`, `reqsign-aws-v4`, `reqsign-google`,
  `toml_parser` (key-nesting depth DoS), `find-msvc-tools` (null-BSTR
  undefined behavior).
- **3 behavior changes**:
  - `reqsign-aws-core` 3.4.0 resolves the AWS credential chain as
    `env → role chain → profile → sso → fallback`. A selected profile
    that sets `role_arn` now expands into an STS AssumeRole chain,
    so **the IAM identity in use can change** — previously such a
    profile was silently skipped.
  - `hickory-resolver` 0.26.4 changed the DNS query strategy behind
    every outbound HTTP request (mntrs's `reqwest` uses
    `hickory-dns`): the new `diversify_batch` spreads the servers of
    a parallel batch across TLS providers and address families, and
    **`ServFail` is no longer a terminal error** — it now falls
    through to the next server.
  - `reqsign-aws-v4` 3.5.0 decides the S3 Express session token by
    *signing service* instead of guessing from the authority
    hostname. **Byte-for-byte identical for mntrs** — all three
    `opendal-service-s3` signers were checked individually.
- **Two major versions coexist**: `jiff` 0.2.46 + 1.0.3 and the four
  other jiff-family packages, pulled in by `reqsign-core` 3.3.4
  raising its jiff requirement to `"1.0.1"`.
- **OSV**: a full scan of the registry tree leaves one live advisory,
  `RUSTSEC-2023-0071` (`rsa`, Marvin Attack). It is pinned by
  `reqsign-core`'s `rsa ^0.9.2` requirement and reachable only
  through azblob client-certificate authentication.

### Known issues

- **#680** — `writeback::PENDING_COUNT` is a process-global counter,
  so the integration tests pollute each other when run in parallel.
  The #670 fix above rewrote the off-mode buffering but did not
  address this counter.
- **#651 / #652** — `matchit` and `generic-array` remain pinned by
  upstream (`axum 0.8.9` requires `matchit =0.8.4`; `crypto-common
  0.1.7` requires `generic-array =0.14.7`). Unchanged since alpha.3;
  no action available until those upstream constraints loosen.
- **#473** — writes succeed but newly created files stay invisible to
  `readdir` on `memory://` under macOS. Untouched since alpha.3.

## [0.0.1-alpha.3] - 2026-10-26

Third public alpha. No behavior changes since `0.0.1-alpha.2` — the
delta is **dependency maintenance only**: 118 crates changed version
across 12 dependency-bump PRs, plus two Rust 1.99 compatibility fixes.
No mntrs source behavior was altered.

### Highlights

- **opendal 0.59.3 → 0.59.5** (#630, #655) — patch releases on the
  storage layer that mntrs is built on.
- **winfsp 0.13.1 → 0.13.2** (#659) — carries upstream's
  "don't write a NUL terminator in `set_name`" fix. WinFSP derives the
  filename length from `FileNameBytes = Size - sizeof(header)`, so the
  0.13.1 behavior reported a trailing `\0` inside the UTF-16 name to
  the kernel. mntrs calls `set_name` from exactly one place — the
  `FILE_ACTION_REMOVED` notification path — so this only affects
  notification filenames. **#621 (FspFileSystemNotify not updating
  WinFSP's per-volume dir cache) is not resolved by this**; that
  symptom is still open.
- **rustls-webpki 0.103.16** (#659) — rejects certificate paths whose
  SPKI bytes match the static distrusted-key list, including leaves and
  trust anchors.
- **ctutils 0.4.5** (#661) — picks up 0.4.4's two security fixes:
  verified constant-time codegen for `Choice::to_*_mask`, and
  constant-time `u128` comparison on 32-bit targets. Reaches mntrs via
  `digest 0.11.3 → hmac 0.13.0` (HDFS native + request signing).
- **webpki-root-certs 1.0.11** (#661) — Mozilla root store update;
  drops `emSign Root CA - C1` and `emSign ECC Root CA - C3`.
- **tokio 1.54.0 → 1.54.1** (#658, #661) — 1.54.1 reverts 1.54.0's
  "remove the runtime handle from timers" change.
- **Rust 1.99 compatibility** (#642) — `AtomicU64::fetch_update` →
  `try_update` in the atomic helper, plus rustfmt applied to the
  `forward!` macro args in the WinFSP integration test.

### Build

- Bump package version `0.0.1-alpha.2` → `0.0.1-alpha.3` in both
  `Cargo.toml` and `csi/mntrs-csi/Cargo.toml`.
- Bump the `csi/Dockerfile` builder image from `rust:1.91-slim-bookworm`
  to `rust:1.99-slim-bookworm`. The `Atomic*::try_update` API used by
  `src/mem_limiter.rs` and `src/metrics.rs` only stabilized in Rust
  1.95.0, so the 1.91 builder aborted with `E0658: use of unstable
  library feature 'atomic_try_update'` and the CSI image was not
  published on the first attempt at this tag. 1.99 matches the
  `stable` channel every CI workflow builds with. The release was
  re-published on 2026-10-26 with the fixed builder, so
  `ghcr.io/dyrnq/mntrs-csi:v0.0.1-alpha.3` and
  `docker.io/dyrnq/mntrs-csi:v0.0.1-alpha.3` now exist
  (`linux/amd64` + `linux/arm64`), and `:latest` on both registries
  points at the same digests.
- Regenerate `Cargo.lock` for the new version stamp.
- Verify with `cargo build` (debug) and `cargo build --release`; the
  `mntrs-csi` binary is Linux-only and is built by the release
  workflow's Linux targets.

### Known issues

- **#621** — `FspFileSystemNotify` does not update WinFSP's per-volume
  directory cache for newly-created files. Still open; the winfsp
  0.13.2 `set_name` change above is related but does not fix it.
- **#651 / #652** — `matchit` and `generic-array` remain pinned by
  upstream (`axum 0.8.9` requires `matchit =0.8.4`; `crypto-common
  0.1.7` requires `generic-array =0.14.7`). No action available until
  those upstream constraints loosen.

## [0.0.1-alpha.2] - 2026-09-24

Second public alpha. No behavior changes since `0.0.1-alpha.1`;
this tag exists to (a) validate the build + release-toolchain path
against the freshly-cut `release/v0.0.1-alpha.2` branch and (b)
provide a stable anchor for downstream issue trackers referencing
the alpha-2 build (`#628` CSI image build, `#630` opendal 0.59.3
bump, `#632` transitive patch bumps — all merged into `main`
between alpha-1 and alpha-2).

### Build

- Bump package version `0.0.1-alpha.1` → `0.0.1-alpha.2` in both
  `Cargo.toml` and `csi/mntrs-csi/Cargo.toml`.
- Regenerate `Cargo.lock` for the new version stamp.
- Verify with `cargo build --workspace --release` (both `mntrs`
  and `mntrs-csi` produce clean release binaries).

## [0.0.1-alpha.1] - 2026-09-21

### Highlights

This is the first public alpha release of mntrs (`v0.0.1-alpha.1`),
marking entry into testing. Expect rough edges; APIs may change
before 1.0.0. Major themes since project start:

- **vfs-cache-mode is now a real selector** (#583). The previously
  shadow-string default `writes` is now `off`; users relying on the
  implicit crash safety must now pass `--vfs-cache-mode=writes`
  explicitly.
- **Windows rename correctness** (#614 v1-v9): idempotent `do_rename`,
  skip post-rename cleanup DELETE on Windows, WinFspAdapter::overwrite
  implemented, dir_cache invalidation on open name allocation.
- **opendal 0.58 → 0.59** with 4 `Metadata::user_metadata()` migrations
  (setxattr / removexattr / listxattr); hdfs-native 0.13 → 0.14 via
  apache/opendal#7910 + Kimahriman/hdfs-native#303, dropping the
  `[patch.crates-io]` fork.
- **batched_delete** ships default-ON for S3 with N concurrent worker
  loops, workload-adaptive profiles, single-key short-circuit,
  threshold-based fast path.
- **io::sync isolated runtime** for opendal network IO (#616) — fixes
  BatchDeleter `rx.await` hangs on unlink / rmdir / rename / symlink.

### Breaking changes

- **`--vfs-cache-mode` is now a real per-mode selector.** The flag
  was previously accepted but stored as a `String` with no
  behavioral effect (a "shadow field"). It is now backed by a
  typed `crate::util::CacheMode` enum and dispatched at the
  relevant sites (`open`, `create`, `create_excl`, `write`,
  `read`, `fsync`, `flush`, `release`).

  | Mode       | Write buffer          | Read cache          | Crash safety                |
  |------------|-----------------------|---------------------|------------------------------|
  | `off`      | in-memory `Vec<u8>`   | L1 mem_cache only   | dirty bytes lost on crash    |
  | `writes`   | disk file + fdatasync | L1 mem_cache only   | dirty bytes durable          |
  | `full`     | disk file + fdatasync | L1 + L2 `.block`    | dirty bytes durable          |
  | `minimal`  | disk file + fdatasync, unlinked after upload | L1 mem_cache only | dirty bytes durable across the upload window, no on-disk footprint between writes |

  **Default changed from `writes` to `off`.** Users who relied on
  the implicit crash safety of the previous default must now pass
  `--vfs-cache-mode=writes` (or `--vfs-cache-mode=full`)
  explicitly. CSI deployments in particular should set this in
  the mount options — pod reschedule is a "soft crash" and loses
  un-uploaded bytes only in `off` mode.

  See `docs/durability.md` for the per-mode guarantees and the
  `src/util.rs::CacheMode` doc comment for the dispatch
  predicates. Implementation: issue #583.

- **`MntrsFs::cache_mode` field type changed from `String` to
  `crate::util::CacheMode`.** This is a struct-internal type
  change; it does not affect the CLI surface (the flag still
  accepts the same four string values) and does not affect the
  on-disk format (the cache directory layout is unchanged).
  Any external code that reached into `MntrsFs::cache_mode`
  directly will fail to compile and need to switch to pattern
  matching on the enum (or use `CacheMode::parse` to convert
  from a string).

### Fixes

- **`--max-read-ahead` is now wired (was silently shadowed).**
  Pre-fix, `FuserAdapter::init()` hardcoded
  `config.set_max_readahead(1024 * 1024)` (1 MiB) regardless of
  the CLI value, and `cmd/mount.rs` accepted `--max-read-ahead`
  into a `_max_read_ahead: u64` underscore-prefixed param — dead
  at compile time. The flag parsed without error and silently had
  no effect. Post-fix:

  - `FuserAdapter` gains a `pub max_read_ahead: u32` field.
  - `cmd/mount.rs` declares `max_read_ahead: u64` (no leading
    underscore) and forwards the value through `FuserAdapter::new`.
  - `init()` calls `config.set_max_readahead(self.max_read_ahead)`
    instead of the hardcoded literal.

  Default remains 131072 (128 KiB, matches rclone). Behavioural
  change is observable only for users who set the flag explicitly
  (pre-fix their value was discarded silently). Pin test:
  `tests/max_read_ahead_test.rs` (3 cases: user override, rclone
  default, zero passthrough). CLI drift guard:
  `tests/cli_defaults_test.rs` now includes `--max-read-ahead`.

- **Cleaned stale `--vfs-cache-mode` "no effect" docstring and
  SHADOW-warn entry.** Three pieces of stale code were lingering
  after the flag was wired in #583 / #T2-N:

  - `src/main.rs` L150-156 docstring still read "**No effect in
    mntrs** — this is a deprecation alias for the four-knob
    composition `--attr-cache-ttl 0 --dir-cache-ttl 0
    --cache-max-size 0 --writeback-immediate`". Rewritten to
    describe the actual `CacheMode` dispatch (off / writes / full
    / minimal) and point at `docs/durability.md#cache-mode-summary`.
  - `src/main.rs` SHADOW-warn entry
    (`if vfs_cache_mode != "off" { shadow.push("--vfs-cache-mode"); }`)
    fired the spurious warn on every mount using a non-default
    mode (`writes`, `full`, `minimal`). Deleted.
  - `docs/vfs-cache-flags.md` top + L76 still classified
    `--vfs-cache-mode` as SHADOW; updated to WIRED and pointed at
    the four-mode semantics doc.
  - `README.md` listed `--vfs-cache-mode` and `--vfs-refresh` in
    the "not yet implemented" group; both are now wired, removed
    from that group.

- **Fixed octal-vs-decimal bug in `--link-perms` SHADOW-warn
  comparison.** The flag's clap default is `default_value = "777"`
  (parsed as decimal u32 = 777), but the warn check was
  `link_perms != 0o777` (octal 511). The two values were never
  equal, so the warn fired on EVERY mount using the default —
  i.e. every mount that did not explicitly pass `--link-perms`.
  Changed the comparison to `!= 777` (decimal) to match the
  actual default. `--link-perms=755` (real shadow) still fires
  the warn correctly.

### Additions

- **`--vfs-cache-mode=minimal` is now a distinct mode.** Previously
  it parsed to `CacheMode::Off` (silent alias). It is now backed
  by a new `CacheMode::Minimal` variant with the following
  semantics:

  - Write buffer: on-disk cache file with `fdatasync` (same as
    `writes` / `full`).
  - Read cache: L1 mem_cache only — the on-disk file is
    `remove_file`'d after a successful upload, so it does not
    survive between writes.
  - Crash safety: dirty bytes are `fdatasync`'d during the upload
    window and re-enqueued by the recovery scan if the daemon
    crashes; once an upload completes, the file is removed and
    there is no on-disk footprint.

  This is the mode to use when you want disk-backed write
  durability (your bytes survive a daemon crash or a power
  loss) without retaining a permanent local cache file. The
  `WritebackTask` struct gained a `delete_cache_on_success: bool`
  field to thread the unlink decision from the enqueue site
  (`src/lib.rs`) into the worker (`src/writeback.rs`).

  Implementation: issue #T2-N. The 13 `== CacheMode::Off` dispatch
  sites in `src/lib.rs` were also refactored to use the
  `disk_write_buffer()` / `disk_read_cache()` /
  `delete_cache_on_success()` predicates so a future cache-mode
  variant cannot silently mis-route. No CLI change — `minimal`
  already parsed before #T2-N; only its behavior changed.

- **`--vfs-read-ahead` is now wired (issue #588).** The flag was
  previously accepted but stored and discarded (a "shadow
  flag"); it is now consumed by `MntrsFs::maybe_create_prefetcher`
  under `cache-mode=full` only.

  Effect: with `cache-mode=full`, the prefetcher's queue cap
  becomes `prefetch_queue_mb + read_ahead` MiB. Off / Writes /
  Minimal modes silently ignore the value (no L2 block cache to
  amortize against, so an extra queue just wastes memory). The
  formula is extracted into `compute_prefetch_queue_bytes` and
  pinned by a unit test covering all four cache modes.

  Default 0 (matches rclone). No CLI change. The SHADOW warning
  in the mount log for `--vfs-read-ahead != 0` is gone.

- **`--vfs-write-wait` is now wired (issue #T2-N+1).** The flag
  was previously accepted but stored and discarded (a "shadow
  flag"); it is now consumed by `per_task_writeback_delay` for
  large files (above `--writeback-immediate-threshold`).

  Effect: a writeback task for a large file is enqueued with
  `per_task_delay = write_wait - elapsed_since_last_write`
  instead of the uniform `--write-back` delay. The intent is
  coalescing — a follow-up write+close inside the window
  lands in a single upload rather than triggering a wasted
  upload of a still-warming file. Small files (below the
  threshold) are unaffected — they still upload immediately.
  The delay is capped at `--write-back` so the periodic queue
  (which fires every `--write-back` seconds) will still pick
  up the task even if the `write_wait` window is longer than
  the batch period.

  Per-handle `FileHandleState::Write` gained a
  `last_write_at: Option<Instant>` field; the `Clone` impl
  forwards it. The function signature is now
  `per_task_writeback_delay(&self, ino: u64, fh: u64)`.
  When the handle is gone (recovery scan, flush-without-fh,
  etc.) `per_task_writeback_delay` falls back to
  `--write-back` — no coalescing info available.

  Default 1 s (matches rclone). No CLI change. The SHADOW
  warning in the mount log for `--vfs-write-wait != 1` is
  gone.

  Fixed in the same change: the `write()` integration path was
  enqueuing the writeback BEFORE updating the inodes entry's
  size, so `per_task_writeback_delay` always saw `size == 0`
  and always routed to the small-file `Duration::ZERO`
  immediate-upload branch — making the entire
  `--vfs-write-wait` flag dead code on `write()`. The inode
  size update now runs before the enqueue. Pinned by
  `tests/write_wait_microbench.rs`.

- **`--vfs-write-wait` microbench (issue #T2-N+1).**
  `tests/write_wait_microbench.rs` pins the three behavioral
  claims of the coalescing window via
  `mntrs::writeback::pending_count()` timing assertions:

  - `write_wait=0` → upload drains inside 200 ms.
  - `write_wait=2s` (capped at `--write-back`) → upload is
    still pending at 200 ms, drains at ~1 s.
  - Two back-to-back `write()+release()` cycles inside the
    coalescing window produce ONE task, not two (the
    `writeback_pending.insert()` skip-if-already-present check
    holds).

  Run with
  `cargo test --release --test write_wait_microbench -- --test-threads=1`.

- **`--vfs-refresh` periodic mode is now wired (issue #592).**
  The flag was previously accepted only as a boolean one-shot
  toggle (issue #210, "skip attr_cache on every stat"). A new
  `--vfs-refresh <secs>` form takes a duration and spawns a
  background tokio task that clears `dir_cache` and
  `attr_cache` every N seconds so the next readdir / stat
  refetches from the remote.

  Effect: with `--vfs-refresh 60`, the readdir / stat caches
  are dropped on a fixed 60-second schedule. `inodes` is left
  alone (the FUSE kernel holds `ino` references that would
  dangle if we removed the entries); `disk_cache_index` is
  left alone (individual file contents are still valid until
  `--vfs-cache-max-age` expires them).

  Default `0` (disabled) — deliberately more conservative
  than rclone's `5m` default. mntrs's existing
  `--dir-cache-ttl` and `--attr-cache-ttl` already provide
  per-cache-class freshness on the lazy read path; the eager
  periodic clear is opt-in for users who need tighter
  visibility into out-of-band remote changes.

  `MntrsFs::refresh_interval: Duration` (default
  `Duration::ZERO`) was added; `spawn_refresh_worker` is
  invoked from `common_init_wb` after the writeback and
  concurrent_delete workers. No CLI change beyond the new
  `--vfs-refresh <secs>` form.

- **`--vfs-buffer-size <bytes>` wired into opendal upload
  chunk (issue #595).** Default `16777216` (16 MiB),
  matching rclone. The value is forwarded to opendal's
  `OpWriter::chunk` on every writeback / upload path
  (multipart for files >200 MiB, one-shot otherwise) plus
  the 2 FUSE-thread xattr full-object rewrites at
  `setxattr` / `removexattr`. 0 keeps opendal's default
  (8 MiB) — pre-#595 behavior. Read / stat / list /
  mkdir / delete are unaffected. See
  `docs/vfs-cache-flags.md` for service-floor caveats
  (S3 multipart enforces a 5 MiB minimum part size).

- **Fixed `--vfs-refresh` (issue #592 / PR #593) silently doing
  nothing at runtime.** The refresh worker's `dir_cache.clear()`
  and `attr_cache.clear()` were operating on a *deep-copy* clone
  of the maps: `DashMap::clone` clones every entry into a new
  map, so the spawned task was clearing its own private copy and
  the main maps — what FUSE callbacks see — survived forever.
  Both fields are now wrapped in `Arc<DashMap<...>>`; the worker's
  `clone()` is now a refcount bump that shares backing storage,
  and `clear()` actually drains the live maps. A new integration
  test (`tests/refresh_interval_test.rs`) pins the three
  behavioral claims: zero-interval fast-paths the worker out,
  nonzero interval drains both caches within two ticks, and
  `inodes` is left untouched.

- **Pinned `--vfs-buffer-size` chunk_size floor (issue #595).**
  The multipart branch's `if buffer_size >= 5 MiB { buffer_size } else { 5 MiB }`
  logic is now extracted into a pure `pub const fn multipart_chunk_size(u64) -> usize`
  helper in `src/writeback.rs`, alongside a `pub const S3_MIN_MULTIPART_PART: u64 = 5 MiB`.
  Three new unit tests in `writeback::tests` pin the boundary semantics:
  below-floor falls back to 5 MiB, at-floor `buffer_size` wins (>=, not >),
  above-floor `buffer_size` wins. A fourth test pins the one-shot path's
  *non*-floor semantics: `buffer_size=0` is a valid value that delegates to
  opendal's 8 MiB default — a future refactor that copy-pastes the multipart
  floor here would silently bump the one-shot default above 8 MiB, and this
  test catches that.

- **Fixed `--vfs-refresh` write-path notifier never reached the
  kernel (audit alongside issue #89 / #93).** The `write()`
  handler called `self.fuse_notifier.get()` to fetch the FUSE
  kernel notifier, but the `fuse_notifier` field is initialized
  to `OnceLock::new()` and `set_fuse_notifier()` (called from the
  mount command path) writes to a process-static `FUSE_NOTIFIER`
  cell instead. The check was therefore always `None` and the
  notifier side-effect was dead code. The `O_APPEND` write-offset
  bug described in #89 (kernel uses stale cached size) would
  therefore have resurfaced as soon as the test suite ran in a
  setup that populated the notifier. The fix reads from
  `FUSE_NOTIFIER.get()` (same place the setter writes). Pinned
  by `tests/o_append_fuse_notifier_test.rs` via a process-static
  `INVAL_INODE_COUNT` counter exposed through
  `mntrs::__inval_inode_count_for_test()`.

### Migration

- Add `--vfs-cache-mode=writes` (or `full`) to existing mount
  invocations if you depended on the pre-#583 default.
- No code changes required for CLI users.
- Library users pinning the old field type need to switch to the
  enum.

## Past releases

Prior changes were tracked in git history (commit messages) and
in GitHub releases. This file starts tracking at the change
introduced by issue #583.