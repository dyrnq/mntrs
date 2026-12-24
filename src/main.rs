use clap::{Parser, Subcommand};
use std::collections::HashMap;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(
    name = "mntrs",
    about = "Mount remote storage to local directory via FUSE",
    version = VERSION,
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// Mount storage to a local directory
    Mount {
        storage: String,
        mountpoint: String,
        /// Storage options: --opt endpoint=URL --opt access-key=KEY
        #[arg(long = "opt", value_name = "KEY=VAL", num_args = 0..)]
        opt: Vec<String>,
        /// Mount as read-only
        #[arg(long)]
        read_only: bool,
        /// Mount as network drive instead of fixed disk (Windows only)
        #[arg(long)]
        network_mode: bool,
        /// Directory cache TTL in seconds (default: 300, matches rclone 5m)
        #[arg(long, default_value = "300")]
        dir_cache_time: u64,
        /// Attribute cache TTL in seconds (default: 5).
        ///
        /// Kernel-side TTL on entry attributes returned by `lookup`,
        /// `readdirplus`, `getattr`, `create`, etc. 5s lets #467's
        /// `FUSE_READDIRPLUS_AUTO` cap materialize bench wins
        /// (`ls -la many`, `find`, `stat ×N`) by letting kernel reuse
        /// attrs from a single readdir reply instead of re-fetching
        /// within seconds. Trade-off: out-of-band backend mutations
        /// (e.g. another client PUTting the same file) are invisible
        /// to local reads for up to 5s. CSI deployments keep the
        /// explicit `5` value in `mount_internal` so this stays
        /// aligned with the CLI default.
        #[arg(long, default_value = "5")]
        attr_timeout: u64,
        #[arg(long, default_value = "10")]
        type_cache_ttl: u64,
        #[arg(long, default_value = "1")]
        stat_cache_ttl: u64,
        /// Allow other users to access the mount.
        /// ⚠️  Security: enables access for ALL local users.
        ///     Use with --uid/--gid to control file ownership.
        #[arg(long, verbatim_doc_comment)]
        allow_other: bool,
        /// Debug FUSE (print FUSE kernel requests)
        #[arg(long)]
        debug_fuse: bool,
        /// Volume name (shown in mount table)
        #[arg(long, default_value = "mntrs")]
        volname: String,
        /// Device name shown in mount table
        #[arg(long)]
        devname: Option<String>,
        /// Enable write-back caching (kernel buffers writes before sending to mntrs).
        /// **Linux / Windows only** — silently ignored on macOS; macFUSE manages
        /// its own write buffering outside the FUSE writeback capability. The
        /// flag stays accepted on macOS so mixed-fleet scripts don't fail at
        /// the CLI layer; a warning is logged at mount time when it is set.
        #[arg(long)]
        write_back_cache: bool,
        /// Raw FUSE option (repeatable), e.g. -o allow_other
        #[arg(short = 'o', long = "option", value_name = "OPT", num_args = 0..)]
        option: Vec<String>,
        /// Additional FUSE flags to pass to kernel (repeatable)
        #[arg(long = "fuse-flag", value_name = "FLAG", num_args = 0..)]
        fuse_flag: Vec<String>,
        /// Run as a background daemon (detach from terminal)
        #[arg(long)]
        daemon: bool,
        /// Wait for mount to be ready before returning (used with --daemon)
        #[arg(long)]
        daemon_wait: bool,
        /// Timeout in seconds for --daemon-wait (default: 10)
        #[arg(long, default_value = "10")]
        daemon_timeout: u64,
        /// Internal: set by parent when re-exec'ing daemon child
        #[arg(long, hide = true)]
        internal_daemon: bool,
        /// Allow root user to access the mount
        #[arg(long)]
        allow_root: bool,
        /// Allow UID/GID id mapping (Windows only)
        #[arg(long)]
        allow_idmap: bool,
        /// Permissions for symlinks (octal, default: 0777).
        /// **No effect in mntrs** — symlink permissions are governed by
        /// the platform. Accepted for rclone compat. See
        /// docs/vfs-cache-flags.md.
        #[arg(long, default_value = "777")]
        link_perms: u32,
        /// Max local cache size in MB (default: 0 = off, matches rclone)
        #[arg(long, default_value = "0")]
        vfs_cache_max_size: u64,
        #[arg(long, default_value = "256")]
        mem_limit: u64,
        /// Underlying `MemCache` impl: "dashmap" (default) or
        /// "moka". Both honor the same `MemCache` trait, so
        /// the choice is transparent to callers; it only
        /// changes eviction policy (FIFO vs TinyLFU). Use
        /// with `--mem-cache-metrics-interval` for a
        /// head-to-head A/B.
        #[arg(long, default_value = "dashmap", value_parser = ["dashmap", "moka", "foyer"])]
        mem_cache_impl: String,
        /// Plan #64 stage C: control batched-delete opt-in.
        ///
        /// - `auto` (default): enable on S3 backends unless
        ///   `MNTRS_UNLINK_BATCH` is set to `0`. Disable on
        ///   non-S3 backends. Auto-detects whether the user
        ///   ever touched the env var — explicit `=0` or `=1`
        ///   still wins.
        /// - `on`: always enable (errors on non-S3 backends).
        /// - `off`: always disable.
        ///
        /// See `docs/plan64_stage_a_results.md` for the A/B
        /// measurements that justify `auto`'s S3 default.
        #[arg(long, default_value = "auto", value_parser = ["auto", "on", "off"])]
        unlink_batch: String,
        /// Emit mem_cache stats (hits/misses/inserts/evictions/
        /// entries/used/capacity) as one structured tracing
        /// event every N seconds. 0 = off (no background thread
        /// spawned). The numbers come from `MemCache::stats()`
        /// and use the same shape across all implementations
        /// (DashMap today, moka once it lands) so a
        /// head-to-head comparison is one log filter away.
        #[arg(long, default_value = "0")]
        mem_cache_metrics_interval: u64,
        /// Write-back delay in seconds before uploading dirty cache files (default: 5)
        #[arg(long, default_value = "5")]
        vfs_write_back: u64,
        /// Issue #202: files below this size (bytes) upload
        /// immediately on close, bypassing the vfs-write-back delay.
        /// Set to 0 to disable immediate upload entirely.
        /// Default: 1048576 (1 MiB).
        #[arg(long, default_value = "1048576")]
        writeback_immediate_threshold: u64,
        /// VFS cache mode: off, writes, full, minimal (default: off, matches rclone).
        ///
        /// Wired (issues #583, #T2-N) — dispatches per-mode write buffer / read cache /
        /// crash safety semantics at the `open` / `create` / `read` / `write` /
        /// `flush` / `release` sites via the typed `crate::util::CacheMode` enum.
        /// The four modes are:
        ///
        /// * `off` — in-memory `Vec<u8>` write buffer, L1 mem_cache only; dirty bytes
        ///   lost on crash. **Default.**
        /// * `writes` — disk file + fdatasync write buffer, L1 only; dirty bytes durable.
        /// * `full` — disk file + fdatasync write buffer, L1 + L2 `.block`; dirty bytes
        ///   durable.
        /// * `minimal` — disk file + fdatasync, unlinked after successful upload;
        ///   dirty bytes durable across the upload window, no on-disk footprint
        ///   between writes.
        ///
        /// Pre-#583 the field was a shadow `String` stored and discarded — that stale
        /// docstring was finally removed in this commit. See
        /// `docs/durability.md#cache-mode-summary` for the canonical semantics and
        /// `src/util.rs::CacheMode` for the dispatch predicates.
        #[arg(long, default_value = "off")]
        vfs_cache_mode: String,
        /// Read-ahead size in bytes (default: 0 = off, matches rclone).
        /// Adds extra lookahead bytes on top of the prefetch queue
        /// when `cache-mode=full`. Off/Writes/Minimal ignore the
        /// value. See docs/vfs-cache-flags.md (issue #588).
        #[arg(long, default_value = "0")]
        vfs_read_ahead: u64,
        /// Issue #595: in-memory buffer size for upload chunks
        /// (default: 16 MiB, matches rclone). Controls the
        /// opendal `OpWriter::chunk` for `op.write_with()` /
        /// `op.writer_with()` calls on the writeback path —
        /// 0 keeps opendal's default. Has no effect on read,
        /// stat, list, or non-upload op paths.
        #[arg(long, default_value = "16777216")]
        vfs_buffer_size: u64,
        /// Read chunk size in bytes (default: 128MiB, matches rclone)
        #[arg(long, default_value = "134217728")]
        vfs_read_chunk_size: u64,
        /// Enable kernel permission checking (default_permissions FUSE flag)
        #[arg(long)]
        default_permissions: bool,
        /// Override UID for all files
        #[arg(long)]
        uid: Option<u32>,
        /// Override GID for all files
        #[arg(long)]
        gid: Option<u32>,
        /// Override umask (e.g. 022)
        #[arg(long)]
        umask: Option<u32>,
        /// Directory permissions (default: 0755)
        #[arg(long)]
        dir_perms: Option<u32>,
        /// File permissions (default: 0644)
        #[arg(long)]
        file_perms: Option<u32>,
        /// Allow mounting on a non-empty directory
        #[arg(long)]
        allow_non_empty: bool,
        /// Custom cache directory path
        #[arg(long)]
        cache_dir: Option<String>,
        /// Disable local caching, read/write directly to remote
        #[arg(long)]
        direct_io: bool,
        /// Remote polling interval in seconds (default: 60).
        /// **Deprecated**: use `--vfs-cache-poll-interval` instead.
        #[arg(long)]
        poll_interval: Option<u64>,
        /// Max age of cached files in seconds (default: 3600, 0 to disable).
        /// Cache files older than this are evicted on the next access —
        /// absolute age from cache write time, matching rclone semantics.
        /// Note: the in-memory L1 layer (`--mem-limit`) is not age-evicted.
        /// See docs/vfs-cache-flags.md for the full implementation note.
        #[arg(long, default_value = "3600")]
        vfs_cache_max_age: u64,
        /// Minimum free disk space before triggering cache eviction (MB, default: 0 = off, matches rclone)
        #[arg(long, default_value = "0")]
        vfs_cache_min_free_space: u64,
        /// Glob pattern to exclude (repeatable)
        #[arg(long = "exclude", value_name = "PATTERN", num_args = 0..)]
        exclude: Vec<String>,
        /// Glob pattern to include (repeatable, overrides exclude)
        #[arg(long = "include", value_name = "PATTERN", num_args = 0..)]
        include: Vec<String>,
        /// Max file size in bytes
        #[arg(long)]
        max_size: Option<u64>,
        /// Min file size in bytes
        #[arg(long)]
        min_size: Option<u64>,
        /// Max directory depth (1 = shallow)
        #[arg(long)]
        max_depth: Option<usize>,
        /// Case-insensitive filtering
        #[arg(long)]
        ignore_case: bool,
        /// Don't read/write modification times
        #[arg(long)]
        no_modtime: bool,
        /// Use server-side modification time (last_modified) instead of epoch
        #[arg(long)]
        use_server_modtime: bool,
        /// Don't compare checksums
        #[arg(long)]
        no_checksum: bool,
        /// Don't allow seeking in files
        #[arg(long)]
        no_seek: bool,
        /// Translate symlinks
        #[arg(long)]
        links: bool,
        /// macOS: ignore Apple Double files (._ prefix, rclone defaults to true)
        #[arg(long, default_value_t = true)]
        noapple_double: bool,
        /// macOS: ignore Apple extended attributes (rclone defaults to true)
        #[arg(long, default_value_t = true)]
        noapple_xattr: bool,
        /// macOS: skip Finder / Spotlight / FSEvents metadata entries
        /// (.DS_Store per-directory, .Trashes / .fseventsd /
        /// .Spotlight-V100 / .TemporaryItems / .DocumentRevisions-V100
        /// at volume root). Default true so a normal Finder browsing
        /// session doesn't write a `.DS_Store` per directory into the
        /// backend. Matches the precedent set by `--noapple-double` /
        /// `--noapple-xattr` (rclone parity). Library users without the
        /// CLI default get `false` (no filtering) for least-surprise.
        #[arg(long, default_value_t = true)]
        no_macos_metadata: bool,
        /// Expose backend object metadata as FUSE extended attributes
        /// (`user.etag`, `user.mime_type`, `user.mtime`,
        /// `user.content_length`, `user.<key>` — see the README
        /// "Object Metadata (xattr)" section for the full table).
        /// Matches `rclone mount`'s `--metadata` semantics: default
        /// **off** here (rclone also defaults to false for `mount`;
        /// `rclone serve` defaults to true). When off, `getxattr`
        /// returns `ENOSYS` and `listxattr` returns the empty list,
        /// avoiding the per-call backend `stat()` round-trip the
        /// surface needs. Pass `--metadata` to enable.
        ///
        /// Issue #465: the surface itself shipped unconditionally in
        /// the prior commit (PR #491); this flag adds the gate.
        #[arg(long, action = clap::ArgAction::SetTrue)]
        metadata: bool,
        /// `--no-metadata` mirror. Field starts at false (SetFalse
        /// defaults to false in clap 4.6). Use-site reads `metadata`
        /// only; this field exists so clap recognises `--no-metadata`
        /// on the CLI (matches the `--slow-statfs` / `--no-slow-statfs`
        /// pair at L277-304) — rclone scripts that pass `--no-metadata`
        /// don't trigger an "unexpected arg" failure.
        #[arg(long = "no-metadata", action = clap::ArgAction::SetFalse)]
        _no_metadata: bool,
        /// Consistent hash-based sharding: k of n (e.g. --hash-filter 1/4).
        /// **No effect in mntrs** — accepted for rclone compat, no
        /// backend currently implements consistent hash sharding in
        /// the dispatch path. See docs/vfs-cache-flags.md.
        #[arg(long, value_name = "K/N")]
        hash_filter: Option<String>,
        /// macOS: tell OS the mount is case-insensitive
        #[arg(long)]
        mount_case_insensitive: bool,
        /// macOS: disable macFUSE's 5s negative-vnode cache.
        /// When on, the kernel asks the filesystem on every
        /// lookup (not just the cache). Fixes the Finder
        /// "delete hangs for 5s" symptom because macFUSE's
        /// default cache would otherwise keep entries that
        /// were already removed from the underlying storage.
        /// Ignored on Linux/Windows.
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        #[arg(long, default_value_t = false)]
        negative_vncache: bool,
        /// macOS: pass `-o auto_cache` to macFUSE so the kernel
        /// caches attributes for the default `attr_timeout`
        /// (1s). Reduces stat() roundtrips for repeated small-
        /// file ops (Finder Get Info, Spotlight).
        /// Ignored on Linux/Windows.
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        #[arg(long, default_value_t = false)]
        auto_cache: bool,
        /// macOS: macFUSE daemon timeout in seconds. If the
        /// FUSE session stops responding for this long,
        /// macFUSE forcibly unmounts. Default 60s; lower for
        /// CI fast-fail, higher for heavy-backend warmup.
        /// Ignored on Linux/Windows.
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
        #[arg(long, value_name = "SECS", default_value = "60")]
        daemon_timeout_macos: u64,
        /// macOS: pass `-o slow_statfs` to macFUSE so the kernel
        /// doesn't block Finder / Spotlight / diskutil on a slow
        /// statfs roundtrip. Finder cascades statfs into every
        /// directory browse; with a remote backend (S3/HDFS/OSS)
        /// each RTT is 50-300 ms and Finder shows a 5-10s
        /// beachball. rclone enables slow_statfs by default for
        /// every macFUSE mount for the same reason. Default true;
        /// ignored on Linux/Windows. Use `--no-slow-statfs` to
        /// disable (only useful when the backend is genuinely
        /// local: memory://, disk://, or a POSIX mountpoint).
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
        #[arg(long, action = clap::ArgAction::SetTrue)]
        slow_statfs: bool,
        /// Negation of `--slow-statfs`. See that flag's docs.
        /// `ArgAction::SetFalse` + `default_value_t = true` means
        /// the field is true by default (option fires), and
        /// `--no-slow-statfs` on the CLI flips it to false (option
        /// suppressed). The use-site ANDs both fields so the
        /// default-true semantics are preserved exactly.
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
        #[arg(
            long = "no-slow-statfs",
            action = clap::ArgAction::SetFalse,
            default_value_t = true
        )]
        _no_slow_statfs: bool,
        /// macFUSE / kernel-side xattr value size cap, in bytes.
        /// macFUSE silently truncates single xattr values above
        /// this threshold (default 64 KiB — historical macFUSE
        /// documented cap); the FUSE write returns success but the
        /// backend only sees the truncated bytes, which silently
        /// corrupts metadata round-trips such as `user.author`
        /// written by `xattr -w` / Spotlight.
        ///
        /// Issue #502: when a `setxattr` value exceeds this cap,
        /// mntrs emits `tracing::warn!` (with name + bytes) before
        /// forwarding to the backend. Set `0` to disable the warning
        /// entirely (e.g. when you've confirmed your kernel/backend
        /// combination handles large values correctly).
        ///
        /// If you configure a value above the kernel hard limit,
        /// we log a one-shot warning at startup so silent truncation
        /// becomes loud at the next mount.
        #[arg(long, default_value_t = 64 * 1024)]
        max_xattr_size: usize,
        /// Issue #157: the Prometheus metrics backend.
        ///
        /// - `none` (default): no opendal metrics layer. The
        ///   operator behaves exactly as it did before.
        /// - `prometheus`: install opendal's
        ///   `PrometheusClientLayer`, which records per-operation
        ///   latency, byte counts and error counters for every
        ///   backend call (labels: scheme, namespace, root,
        ///   operation, error, status code).
        ///
        /// The metrics are exported in the Prometheus text format
        /// together with the FUSE-level counters — to the file named
        /// by `--metrics-file`, or to the log when no file is given.
        /// `MNTRS_METRICS_BACKEND` is the equivalent knob for the
        /// CSI driver, which has no command line; an explicit flag
        /// always wins over the environment.
        #[arg(long, value_name = "BACKEND", value_parser = ["none", "prometheus"])]
        metrics_backend: Option<String>,
        /// Issue #157: write the Prometheus exposition to this file
        /// (replaced atomically on every refresh). Without it the
        /// exposition is written to the log instead. The refresh
        /// interval is `MNTRS_METRICS_INTERVAL_SECS` (default 60).
        #[arg(long, value_name = "PATH")]
        metrics_file: Option<String>,
        /// macOS: volume name shown in Finder sidebar / `diskutil list`.
        /// Default (when unset): `mntrs-<basename(mountpoint)>`, truncated
        /// to 64 chars (macFUSE hard limit). Ignored on Linux/Windows.
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        #[arg(long, value_name = "NAME")]
        volume_name: Option<String>,
        /// macOS: pass `-o local` to macFUSE so the kernel treats the
        /// mount like a local APFS volume (faster path for repeated
        /// small-file ops). Default true; ignored on Linux/Windows.
        /// Use `--no-finder-local` to disable — useful on remote
        /// backends where `-o local` interacts poorly with
        /// `--allow-other` (see issue tracking the readdir quirk).
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
        #[arg(long, action = clap::ArgAction::SetTrue)]
        finder_local: bool,
        /// Negation of `--finder-local`. See that flag's docs.
        /// `ArgAction::SetFalse` + `default_value_t = true` means
        /// the field is true by default (option fires), and
        /// `--no-finder-local` on the CLI flips it to false (option
        /// suppressed). The use-site ANDs both fields.
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
        #[arg(
            long = "no-finder-local",
            action = clap::ArgAction::SetFalse,
            default_value_t = true
        )]
        _no_finder_local: bool,
        /// Max read-ahead in bytes (default: 131072)
        #[arg(long, default_value = "131072")]
        max_read_ahead: u64,
        /// Read chunk size limit in bytes (default: 0 = unlimited)
        #[arg(long, default_value = "0")]
        vfs_read_chunk_size_limit: u64,
        /// Number of parallel read streams (default: 0 = serial, matches rclone)
        #[arg(long, default_value = "0")]
        vfs_read_chunk_streams: u32,
        /// Min file size (bytes) to enable the read-path prefetcher
        /// (default: 16 MiB; 0 = disabled). Speeds up sequential
        /// reads on large files (cat, dd, head -c large) by issuing
        /// the next chunk in the background while the kernel reads
        /// the current one. 16 MiB matches the prefetcher chunk-size
        /// cap — any file at or above this size has ≥1 prefetchable
        /// chunk after the first read, so the threshold doesn't waste
        /// thread spawns on files too small to overlap.
        #[arg(long, default_value = "16777216")]
        vfs_prefetch_threshold: u64,
        /// Max prefetch in-memory queue size in MiB (default: 64).
        /// Caps memory cost when a large file is opened but only
        /// partially read.
        #[arg(long, default_value = "64")]
        vfs_prefetch_queue_mb: u64,
        /// Use fast fingerprint (size+mtime) instead of checksums.
        /// **No effect in mntrs** — use `--hash-filter K/N` instead.
        /// See docs/vfs-cache-flags.md.
        #[arg(long)]
        vfs_fast_fingerprint: bool,
        /// Use async reads (don't wait for full read before replying to kernel)
        #[arg(long)]
        async_read: bool,
        /// Refresh directory cache on mount (issue #210 — boolean
        /// one-shot "skip attr_cache" mode; see also `--vfs-refresh`
        /// for the periodic version).
        #[arg(long)]
        vfs_refresh: bool,
        /// Periodic remote-state refresh interval in seconds
        /// (default: 0 = disabled). When set to a positive
        /// value, a background tokio task clears `dir_cache`
        /// and `attr_cache` every N seconds so the next
        /// readdir / stat refetches from the remote. Distinct
        /// from `--vfs-cache-max-age` (lazy TTL on cache
        /// files) and `--dir-cache-ttl` (lazy TTL on
        /// readdir entries). See docs/vfs-cache-flags.md
        /// (issue #592).
        #[arg(long, default_value = "0")]
        vfs_refresh_secs: u64,
        /// Case-insensitive file name matching.
        /// **No effect in mntrs** — case sensitivity is governed by the
        /// platform filesystem. See docs/vfs-cache-flags.md.
        #[arg(long)]
        vfs_case_insensitive: bool,
        #[arg(long)]
        no_implicit_dir: bool,
        /// Block Unicode normalization duplicates (NFC/NFD)
        #[arg(long)]
        vfs_block_norm_dupes: bool,
        /// Translate symlinks.
        /// **No effect in mntrs** — symlink support is governed by
        /// `--link-perms`. See docs/vfs-cache-flags.md.
        #[arg(long)]
        vfs_links: bool,
        /// Use file size for used space in statfs
        #[arg(long)]
        vfs_used_is_size: bool,
        /// Metadata file extension
        #[arg(long)]
        vfs_metadata_extension: Option<String>,
        /// Default S3 storage class for uploaded objects (e.g.
        /// `STANDARD`, `STANDARD_IA`, `GLACIER`, `DEEP_ARCHIVE`).
        /// Maps to opendal's `default_storage_class` on the S3
        /// builder, which propagates as the `x-amz-storage-class`
        /// header on PUT/Copy/CreateMultipartUpload. **Only effective
        /// on the `s3://` backend**; other backends silently ignore
        /// the value (use their own `--oss-storage-class` etc.).
        ///
        /// Valid values: `STANDARD`, `STANDARD_IA`, `ONEZONE_IA`,
        /// `INTELLIGENT_TIERING`, `GLACIER_IR`, `GLACIER`,
        /// `DEEP_ARCHIVE`, `OUTPOSTS`, `REDUCED_REDUNDANCY`.
        /// Invalid values fail at startup (clap value_parser).
        #[arg(long, value_parser = ["STANDARD", "STANDARD_IA", "ONEZONE_IA", "INTELLIGENT_TIERING", "GLACIER_IR", "GLACIER", "DEEP_ARCHIVE", "OUTPOSTS", "REDUCED_REDUNDANCY"])]
        storage_class: Option<String>,
        /// Write wait timeout in seconds (default: 1, matches rclone).
        /// After the most recent `write()` on a file handle, hold
        /// the upload for this many seconds so a follow-up
        /// write+close inside the window coalesces into a single
        /// upload. Only affects files *above*
        /// `--writeback-immediate-threshold` (small files upload
        /// immediately, as before). See docs/vfs-cache-flags.md
        /// (issue #T2-N+1).
        #[arg(long, default_value = "1")]
        vfs_write_wait: u64,
        /// Read wait timeout in seconds (default: 1).
        /// **No effect in mntrs** — read backpressure is governed by
        /// `--vfs-prefetch-threshold`. Accepted for rclone compat.
        /// See docs/vfs-cache-flags.md.
        #[arg(long, default_value = "1")]
        vfs_read_wait: u64,
        /// Cache poll interval in seconds (default: 60)
        #[arg(long, default_value = "60")]
        vfs_cache_poll_interval: u64,
        /// Time in seconds to keep file handles open after last close for reuse (0 to disable, default: 0)
        #[arg(long, default_value = "0")]
        vfs_handle_caching: u64,
        /// Total disk space to report in statfs (TB, default: 0 = off, matches rclone)
        #[arg(long, default_value = "0")]
        vfs_disk_space_total_size: u64,
        /// Issue #257: when the backend read fails (network/auth/
        /// timeout), fall back to a partial on-disk cache file
        /// instead of returning EIO. Off by default — opt-in.
        /// Useful for read-heavy workloads that can tolerate
        /// stale data during backend outages.
        #[arg(long, default_value = "false")]
        vfs_read_stale_on_backend_error: bool,
        /// Issue #316a (WinFSP audit #305): number of WinFSP
        /// dispatcher threads to spawn (`FspFileSystemStartDispatcher`
        /// arg). 0 = driver default (8). >0 = pin to that count.
        /// **Windows only** — accepted but ignored on macOS/Linux
        /// (the unix FUSE backend has its own dispatcher pool).
        /// Use a small count (2-4) to verify concurrent IRP
        /// handling during e2e (mount-test.ps1 sub-test 9 runs 3
        /// parallel `Get-Content` against the same file); bump
        /// higher only if a slow backend (S3 GET on a cold object)
        /// blocks other open handles.
        #[arg(long, default_value = "0")]
        winfsp_dispatcher_threads: u32,
    },
    /// Unmount a mounted directory (use "all" to unmount all)
    Unmount { target: String },
    /// List active mounts
    List,
    /// List pending `.dirty` sidecars in a cache dir (issue #395 fix #1).
    ///
    /// After an upload failure the daemon leaves a `.dirty` sidecar
    /// next to the cache file. There's no other CLI surface for these —
    /// without this command the user has no way to discover that a
    /// write silently failed to upload. Always returns exit 0 even if
    /// the dir is empty (a clean cache is the healthy state).
    Dirty {
        /// Path to the cache dir to scan (e.g. /var/cache/mntrs)
        cache_dir: std::path::PathBuf,
    },
    /// Install systemd service
    Install {
        #[command(subcommand)]
        action: Option<InstallAction>,
    },
}

#[derive(Subcommand)]
enum InstallAction {
    /// Generate a systemd user service file to mount on login
    Systemd,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    mntrs::install_panic_logger();
    if let Some(limit) = mntrs::detect_cgroup_memory_limit() {
        tracing::info!(
            memory_limit_mb = limit / 1024 / 1024,
            "detected cgroup memory limit"
        );
    }
    let cli = Cli::parse();
    match cli.command {
        Commands::Mount {
            storage,
            mountpoint,
            opt,
            read_only,
            network_mode,
            dir_cache_time,
            attr_timeout,
            type_cache_ttl,
            stat_cache_ttl,
            allow_other,
            debug_fuse,
            volname,
            devname,
            write_back_cache,
            option,
            fuse_flag,
            daemon,
            daemon_wait,
            daemon_timeout,
            #[allow(unused_variables)]
            internal_daemon,
            allow_root,
            allow_idmap,
            link_perms,
            vfs_cache_max_size,
            mem_limit,
            mem_cache_impl,
            mem_cache_metrics_interval,
            unlink_batch,
            vfs_write_back,
            writeback_immediate_threshold,
            vfs_cache_mode,
            vfs_read_ahead,
            vfs_buffer_size,
            vfs_read_chunk_size,
            default_permissions,
            uid,
            gid,
            umask,
            dir_perms,
            file_perms,
            allow_non_empty,
            cache_dir,
            direct_io,
            poll_interval,
            vfs_cache_max_age,
            vfs_cache_min_free_space,
            exclude,
            include,
            max_size,
            min_size,
            max_depth,
            ignore_case,
            no_modtime,
            use_server_modtime,
            no_checksum,
            no_seek,
            links,
            noapple_double,
            noapple_xattr,
            no_macos_metadata,
            metadata,
            _no_metadata,
            hash_filter,
            mount_case_insensitive,
            negative_vncache,
            auto_cache,
            daemon_timeout_macos,
            slow_statfs,
            _no_slow_statfs,
            max_xattr_size,
            metrics_backend,
            metrics_file,
            volume_name,
            finder_local,
            _no_finder_local,
            max_read_ahead,
            vfs_read_chunk_size_limit,
            vfs_read_chunk_streams,
            vfs_prefetch_threshold,
            vfs_prefetch_queue_mb,
            vfs_fast_fingerprint,
            async_read,
            vfs_refresh,
            vfs_refresh_secs,
            vfs_case_insensitive,
            no_implicit_dir,
            vfs_block_norm_dupes,
            vfs_links,
            vfs_used_is_size,
            vfs_metadata_extension,
            storage_class,
            vfs_write_wait,
            vfs_read_wait,
            vfs_cache_poll_interval,
            vfs_handle_caching,
            vfs_disk_space_total_size,
            vfs_read_stale_on_backend_error,
            winfsp_dispatcher_threads,
            ..
        } => {
            // Sprint 8 (#229): consolidated warn for rclone-compat
            // shadow flags. clap defaults are applied, so we
            // check non-default values to detect "user explicitly
            // set this." One line per mount, not nine.
            //
            // --vfs-cache-mode was removed from this warn block in
            // this commit: it was wired in #583 / #T2-N, and the
            // previous `if vfs_cache_mode != "off"` check would
            // have spuriously fired for every non-default mode.
            let mut shadow = Vec::new();
            // Issue #507: --vfs-cache-max-age is now wired (was a
            // shadow flag under the #455 audit). The CLI default
            // (3600s) and any user override flow into
            // `MultiLevelCache::new` as the L2 TTL.
            // (No shadow-warn entry needed here.)
            //
            // Issue #588: --vfs-read-ahead is now wired (was a
            // shadow flag). Effective only with cache-mode=full;
            // Off/Writes/Minimal silently ignore the value. The CLI
            // value flows into `MntrsFs.read_ahead` and adds to the
            // prefetcher's queue size in `maybe_create_prefetcher`.
            // (No shadow-warn entry needed here.)
            if vfs_fast_fingerprint {
                shadow.push("--vfs-fast-fingerprint");
            }
            if vfs_case_insensitive {
                shadow.push("--vfs-case-insensitive");
            }
            if vfs_links {
                shadow.push("--vfs-links");
            }
            if vfs_used_is_size {
                shadow.push("--vfs-used-is-size");
            }
            if vfs_metadata_extension.is_some() {
                shadow.push("--vfs-metadata-extension");
            }
            // T3-12: 5 more rclone-compat flags accepted but with
            // no daemon effect (audit issue #455). Each only fires
            // the warn when the user explicitly moved it off its
            // default — clap applies the default in the destructure
            // above.
            //
            // --link-perms default is the literal decimal `777`
            // (per the clap `default_value = "777"` at L103 — clap
            // parses the string as decimal u32, NOT octal). The
            // previous `!= 0o777` compare was an octal-vs-decimal
            // mismatch that spuriously fired the warn on every
            // mount that used the default. Fixed in this commit.
            if link_perms != 777 {
                shadow.push("--link-perms");
            }
            if hash_filter.is_some() {
                shadow.push("--hash-filter");
            }
            // --vfs-write-wait is now wired (issue #T2-N+1):
            // removed from the SHADOW list. --vfs-read-wait
            // stays SHADOW (deferred — no per-handle read
            // backpressure knob in mntrs; reads are throttled
            // by --vfs-prefetch-threshold / --vfs-prefetch-
            // queue-mb / --read-chunk-streams instead).
            if vfs_read_wait != 1 {
                shadow.push("--vfs-read-wait");
            }
            if !shadow.is_empty() {
                tracing::warn!(
                    "{}",
                    format!(
                        "mount: rclone-compat shadow flag(s) have no effect in mntrs (see docs/vfs-cache-flags.md): {}",
                        shadow.join(", ")
                    )
                );
            }

            let mut opts = HashMap::new();
            for kv in &opt {
                match kv.split_once('=') {
                    Some((k, v)) => {
                        opts.insert(k.to_string(), v.to_string());
                    }
                    None => {
                        return Err(anyhow::anyhow!("--opt value must be KEY=VAL, got: {kv:?}"));
                    }
                }
            }
            // --storage-class is consumed by the S3 backend builder
            // (see `build_s3` in src/cmd/mount.rs). Plumb it through
            // the same opts channel as `--opt storage-class=...` so
            // the wiring matches every other backend-config key.
            // Non-S3 backends silently ignore this key.
            if let Some(sc) = storage_class.as_deref() {
                opts.insert("storage-class".to_string(), sc.to_string());
            }
            mntrs::cmd::mount::mount(
                &storage,
                &mountpoint,
                &opts,
                read_only,
                network_mode,
                dir_cache_time,
                attr_timeout,
                type_cache_ttl,
                stat_cache_ttl,
                allow_other,
                debug_fuse,
                &volname,
                devname.as_deref(),
                write_back_cache,
                &option,
                &fuse_flag,
                daemon,
                daemon_wait,
                daemon_timeout,
                allow_root,
                allow_idmap,
                vfs_cache_max_size,
                mem_limit,
                &mem_cache_impl,
                mem_cache_metrics_interval,
                &unlink_batch,
                vfs_write_back,
                writeback_immediate_threshold,
                &vfs_cache_mode,
                vfs_read_ahead,
                vfs_buffer_size,
                vfs_read_chunk_size,
                default_permissions,
                uid,
                gid,
                umask,
                dir_perms,
                file_perms,
                Some(link_perms),
                allow_non_empty,
                cache_dir.as_deref(),
                direct_io,
                poll_interval,
                vfs_cache_max_age,
                vfs_cache_min_free_space,
                exclude,
                include,
                max_size,
                min_size,
                max_depth,
                ignore_case,
                no_modtime,
                use_server_modtime,
                no_checksum,
                no_seek,
                links,
                noapple_double,
                noapple_xattr,
                no_macos_metadata,
                metadata,
                _no_metadata,
                hash_filter,
                mount_case_insensitive,
                negative_vncache,
                auto_cache,
                daemon_timeout_macos,
                slow_statfs,
                _no_slow_statfs,
                volume_name.as_deref(),
                finder_local,
                _no_finder_local,
                max_read_ahead,
                vfs_read_chunk_size_limit,
                vfs_read_chunk_streams,
                vfs_prefetch_threshold,
                vfs_prefetch_queue_mb,
                vfs_fast_fingerprint,
                async_read,
                vfs_refresh,
                vfs_refresh_secs,
                vfs_case_insensitive,
                no_implicit_dir,
                vfs_block_norm_dupes,
                vfs_links,
                vfs_used_is_size,
                vfs_metadata_extension,
                storage_class.as_deref(),
                vfs_write_wait,
                vfs_read_wait,
                vfs_cache_poll_interval,
                vfs_handle_caching,
                vfs_disk_space_total_size,
                vfs_read_stale_on_backend_error,
                winfsp_dispatcher_threads,
                max_xattr_size,
                metrics_backend.as_deref(),
                metrics_file.as_deref(),
            )?;
        }
        Commands::Unmount { target } => {
            mntrs::cmd::unmount::unmount(&target)?;
        }
        Commands::List => {
            mntrs::cmd::list::list()?;
        }
        Commands::Dirty { cache_dir } => {
            mntrs::cmd::dirty::list_dirty(&cache_dir)?;
        }
        Commands::Install { action } => match action {
            Some(InstallAction::Systemd) | None => {
                #[cfg(target_os = "linux")]
                {
                    mntrs::cmd::install::systemd()?;
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = action;
                    anyhow::bail!(
                        "`mntrs install` is only supported on Linux; \
                         this build targets a non-Linux OS"
                    );
                }
            }
        },
    }
    Ok(())
}
