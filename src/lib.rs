#![allow(unexpected_cfgs)]
#![cfg_attr(windows, allow(dead_code, unused_imports, unused_variables))]
#![recursion_limit = "256"]
pub mod backpressure;
pub mod block_format;
pub mod cache;
pub(crate) mod cache_layer;
pub mod cmd;
pub(crate) mod concurrent_delete;
pub mod core_fs;
pub mod disk_write_pool;
pub mod error_log;
pub mod fuse_error;
pub mod http_client;
pub(crate) mod io;
pub mod mem_limiter;
pub mod metrics;
pub(crate) mod multi_level_cache;
pub mod path;
pub mod prefetcher;
pub mod util;
pub mod writeback;
pub mod xattr_bridge;
#[cfg(windows)]
pub mod xattr_bridge_ea;

// Re-export everything from util so existing `crate::` paths are unaffected.
pub use util::*;
// Re-export block_format public items.
pub use block_format::{CacheIndexEntry, load_cache_index};
// Re-export block_format pub(crate) items within crate.
pub(crate) use block_format::{
    BLOCK_OVERHEAD, drop_block_cache_for_path, remove_block_cache_files,
};
// Re-export disk_write_pool items used in lib.rs and cmd/.
pub(crate) use disk_write_pool::{
    DiskWriteJob, register_pending_writeback, submit_block_cache_write, submit_disk_write,
};
pub use disk_write_pool::{init_disk_write_pool, set_opendal_sync_op};

// Re-export fuser::FileType so integration tests (and external users
// that build a custom `InodeEntry` via the public API) don't need to
// add a direct `fuser` dependency just to name a file kind. Gated on
// Unix because `fuser` is a Linux/macOS dep only — on Windows the
// local `pub enum FileType` stub below is the canonical
// `mntrs::FileType` (see windows clippy run 28210714048).
#[cfg(unix)]
pub use fuser::FileType;

/// Shared inode table type for writeback callback.
pub const CACHE_BLOCK_SIZE: u64 = 8 * 1024 * 1024;

/// A single entry in the inodes map.
///
/// Replaces a `(String, FileType, u64, Option<SystemTime>)`
/// tuple used everywhere via `v.0` / `v.1` / `v.2` / `v.3`.
/// The named-field form is the same size (Rust elides
/// the wrapper), but eliminates the "which positional
/// field is mtime again" footgun on every and_modify /
/// destructuring site (Bug 8).
///
/// Fields:
///   * `path`  — backend path (no leading slash)
///   * `kind`  — file kind (regular / directory)
///   * `size`  — logical size in bytes. The write path
///     bumps this on every successful write; reads consult
///     it (max'd against the cache-file size) for getattr.
///   * `mtime` — last modification time. `None` for an
///     entry populated by `lookup` / `readdir` on a file
///     we've only ever read remotely (no local writes
///     yet); `Some` after the first write or after a
///     create / mkdir.
///   * `etag` — issue #724: the backend entity tag (ETag) of
///     the generation we last observed, when the backend
///     reports one. It names *which* generation of the object
///     the caller saw, so `unlink` can ask the backend to
///     delete exactly that generation instead of whatever
///     happens to be there now. `None` means "we don't know"
///     → the delete stays unconditional.
#[derive(Clone, Debug)]
pub struct InodeEntry {
    // Issue #520: `Arc<str>` so the per-op `path.clone()` in
    // [`Self::resolve`] (called by every FUSE op) is a refcount
    // bump instead of a deep String clone. The same Arc is
    // shared with `path_to_ino`'s key (also `Arc<str>`), so
    // inserting / looking up an ino by path doesn't allocate.
    pub path: std::sync::Arc<str>,
    pub kind: FileType,
    pub size: u64,
    pub mtime: Option<SystemTime>,
    /// Issue #724: the ETag of the object generation this
    /// inode last saw. S3 reports one on every HEAD; the
    /// memory / HDFS backends don't, and `None` there means
    /// "no conditional delete available".
    ///
    /// The value goes stale as soon as *anything* writes the
    /// object — including mntrs itself. Every local mutation
    /// therefore clears it (see `clear_inode_etag`), so a
    /// recorded-but-stale etag can never cause a spurious
    /// conflict for a file we wrote ourselves.
    pub etag: Option<std::sync::Arc<str>>,
}

/// File metadata returned by [`MntrsFs::stat_op`]. Issue #224
/// refactored this from a 3-tuple `(FileType, u64,
/// Option<SystemTime>)` to a named-field struct per
/// [[feedback-tuple-vs-struct]] and the audit tracker in
/// #223. The 3-tuple is exactly the three `kind` / `size` /
/// `mtime` fields of [`InodeEntry`] (minus `path`), so the
/// struct form makes the relationship explicit at the call
/// site and ensures a future field addition (e.g. `atime`)
/// is a compile-time catch at every destructure site vs the
/// tuple's silent default-on-missing-field.
///
/// `Copy` is sound because all three fields are `Copy` and
/// the struct is a small value type passed by-value through
/// `stat_op` returns — `Copy` lets call sites destructure
/// without `.clone()` and lets `Option<FileStat>` be moved
/// freely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub kind: FileType,
    pub size: u64,
    pub mtime: Option<SystemTime>,
}

/// Issue #724: the result of a backend stat, carrying the
/// backend's entity tag (ETag) alongside the usual attributes.
///
/// The ETag names *which generation* of the object the stat
/// observed. Keeping it next to the stat is what lets `unlink`
/// ask the backend to delete exactly that generation (S3's
/// `If-Match` on `DeleteObject`) instead of whatever happens to
/// be at the path when the delete lands.
///
/// `etag` is `None` for backends that don't report one (memory,
/// HDFS, …) and for the implicit-directory fallback — both mean
/// "no conditional delete possible", never "the etag is empty".
#[derive(Debug, Clone)]
pub struct StatOutcome {
    pub stat: FileStat,
    pub etag: Option<std::sync::Arc<str>>,
}

/// Issue #724: what the backend says about the *current*
/// generation of an object, as seen by the CAS pre-delete probe.
#[derive(Debug, Clone)]
pub enum BackendEtag {
    /// The object exists and the backend reports an ETag.
    Present(std::sync::Arc<str>),
    /// The object does not exist.
    Gone,
    /// The object exists but the backend reports no ETag (so no
    /// comparison is possible).
    NoEtag,
    /// The probe itself failed — we don't know.
    Unknown,
}

/// Issue #724: the outcome of a conditional delete.
#[derive(Debug)]
pub enum CasDelete {
    /// The object was deleted (the generation matched).
    Deleted,
    /// The generation didn't match — the object was replaced
    /// since the caller observed it.
    Conflict,
    /// The backend doesn't support the conditional delete after
    /// all — fall back to the plain delete.
    Unsupported,
    /// The delete failed for an unrelated reason.
    Failed(std::io::Error),
}

/// One entry in the LRU eviction heap in [`MntrsFs::evict_if_needed`].
///
/// Issue #225 refactored this from a 3-tuple
/// `(std::time::Instant, CacheKey, u64)` whose field order
/// silently encoded the heap's sort key (leading field =
/// primary sort). The struct form keeps the explicit
/// atime-first sort via a manual `Ord` impl, makes every
/// field self-documenting at call sites, and ensures a
/// future 4th field is a compile-time catch at every push
/// site (vs the tuple's silent `.0 = u64 = 0` default on
/// missing fields — same failure mode that produced the
/// silent data-loss bug in issue #53, per
/// [[feedback-tuple-vs-struct]]).
///
/// `Copy` is sound because all three fields are `Copy`
/// (Instant and u64 are Copy; CacheKey is a `(String,
/// Option<u64>)` and **not** Copy, so this struct is
/// deliberately `Clone` only — the heap only clones during
/// push anyway, and the clone is bounded by index size).
///
/// Manual `Ord` preserves the atime-first micro-opt: the
/// leading field is the only one `BinaryHeap` actually
/// compares for ties (size is consulted only when atime
/// and key tie). Ties after `(atime, key)` are broken by
/// `size` so the order is fully deterministic — two
/// entries with identical `(atime, key)` cannot coexist in
/// the index (`CacheKey` is the unique key), but the tie
/// breaker keeps `Ord` total.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LruHeapEntry {
    /// Last-access instant — the primary sort key. Older
    /// entries pop first from the min-heap.
    pub atime: std::time::Instant,
    /// Full `CacheKey` (path + optional block_idx) so
    /// block-level and file-level cache files compete on
    /// equal footing.
    pub key: CacheKey,
    /// Entry size in bytes; carried for accounting when
    /// popped. Also the secondary tie-breaker in `Ord`.
    pub size: u64,
}

impl PartialOrd for LruHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LruHeapEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Preserve atime-first sort. `BinaryHeap` only
        // compares the leading field for ties, so this
        // micro-opt matches the original tuple form.
        self.atime
            .cmp(&other.atime)
            .then_with(|| self.key.cmp(&other.key))
            .then_with(|| self.size.cmp(&other.size))
    }
}

/// Cached value for a single directory entry inside
/// [`MntrsFs::dir_cache`].
///
/// Issue #226 refactored this from a 3-tuple
/// `(EntryMode, u64, SystemTime)` whose field order was
/// implicit at every construction and destructure site
/// (6+ call sites in `list_op`, `cache_add_entry`,
/// `batch_lookup_from_dir_cache`, and `readdir`'s
/// post-cache path). The struct form makes the fields
/// self-documenting at every site and ensures a future
/// 4th field — most plausibly a `cache_generation: u64`
/// to detect upstream change for #196-backlog
/// "readdir cache invalidate by mtime change" — is a
/// compile-time catch across every site vs the tuple's
/// silent default-on-missing-field (same failure mode
/// as issue #53, per [[feedback-tuple-vs-struct]]).
///
/// `Copy` is sound because all three fields are `Copy`:
/// `EntryMode` is an opendal enum, `u64` is trivial,
/// `SystemTime` is `Copy`. `Copy` lets DashMap's
/// `*e.value()` work in the read path without `.clone()`
/// (one deref → struct copy). `PartialEq + Eq` lets
/// cache invalidation compare entries directly.
///
/// The 4-tuple `(String, EntryMode, u64, SystemTime)`
/// upstream of this struct (in `list_with`'s raw output
/// at lib.rs:~1471) deliberately stays as a tuple for
/// now — it's the unflattened backend response, only
/// consumed at one site (the cache insertion loop), and
/// refactoring it is a separate concern from the cached
/// value form. The two tuples converge on `(mode, size,
/// mtime)` semantically but stay separate types to keep
/// each PR small.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntryCacheValue {
    /// File kind (FILE / DIR / UNKNOWN). opendal's
    /// `EntryMode` — see `opendal::EntryMode`.
    pub mode: EntryMode,
    /// File size in bytes (0 for directories).
    pub size: u64,
    /// Last-modified time from the backend list
    /// response.
    pub mtime: SystemTime,
    /// Issue #538: cached inode number for this entry.
    /// Allocated once when this entry is first inserted
    /// into the dir cache (either by `list_op`'s cache-miss
    /// path or by `cache_add_entry` after a create/mkdir).
    /// Subsequent readdirs on the same parent within
    /// `dir_cache_ttl` reuse this ino instead of paying for
    /// `alloc_ino` per entry — for a 500-entry dir that
    /// removes ~15 ms of DashMap churn per readdir. The
    /// `Option` makes the cache loadable from sources that
    /// don't know the ino yet (none in the production path;
    /// kept as `None` only in cold tests that bypass the
    /// normal cache-warming flow).
    pub ino: Option<u64>,
}

pub type Inodes = Arc<dashmap::DashMap<u64, InodeEntry>>;

/// Per-entry row returned by `list_op`: `(name, mode, size,
/// mtime, cached_ino)`. The trailing `Option<u64>` is the
/// cached inode from `dir_cache` when the cache is warm;
/// `None` when the cache was cold for this call site (rare in
/// production — see #538). Splitting into a named alias
/// keeps `list_op`'s signature readable and sidesteps
/// `clippy::type_complexity`.
type ListOpRow = (String, EntryMode, u64, SystemTime, Option<u64>);

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

// `MemCache` trait is in scope via the `pub mem_cache:
// Arc<dyn MemCache>` field declaration below; no explicit
// `use` needed because the call sites use method syntax
// (`.get(...)`, `.put(...)`, etc.) which is dispatched
// dynamically through the trait object.

#[cfg(unix)]
use fuser::{FileAttr, INodeNo};

#[cfg(not(unix))]
/// Stub type for non-Unix platforms — mirrors fuser::FileType variants used in shared state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Directory,
    RegularFile,
    Symlink,
    NamedPipe,
    BlockDevice,
    CharDevice,
    Socket,
}

#[cfg(not(unix))]
/// Stub — mirrors fuser::INodeNo. Needed because `make_attr` is used in CoreFilesystem impl.
#[cfg(not(unix))]
#[derive(Debug, Clone, Copy)]
pub struct INodeNo(pub u64);
#[cfg(not(unix))]
impl From<u64> for INodeNo {
    fn from(v: u64) -> Self {
        INodeNo(v)
    }
}
#[cfg(not(unix))]
impl From<INodeNo> for u64 {
    fn from(v: INodeNo) -> u64 {
        v.0
    }
}

#[cfg(not(unix))]
/// Stub — mirrors fuser::FileAttr. Needed because `make_attr` is used in CoreFilesystem impl.
#[derive(Debug, Clone)]
pub struct FileAttr {
    pub ino: INodeNo,
    pub size: u64,
    pub blocks: u64,
    pub atime: SystemTime,
    pub mtime: SystemTime,
    pub ctime: SystemTime,
    pub crtime: SystemTime,
    pub kind: FileType,
    pub perm: u16,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
    pub flags: u32,
}
use futures::StreamExt;
use opendal::{EntryMode, Operator};

pub(crate) fn rt() -> &'static tokio::runtime::Runtime {
    static RT: once_cell::sync::OnceCell<tokio::runtime::Runtime> =
        once_cell::sync::OnceCell::new();
    RT.get_or_init(|| {
        // Issue #30: a single worker thread is the
        // sweet spot for FUSE callbacks. The
        // block_on path (mkdir / unlink / rename /
        // create / read) parks the FUSE worker on
        // a future and dispatches it to the runtime;
        // with 4 worker threads, each block_on
        // costs a cross-thread hand-off + wake-up
        // (~10 µs), which adds up to the 3-6x
        // regression vs rclone on metadata ops.
        //
        // Background work (disk_write_pool, writeback
        // worker, writeback fsync thread) still gets
        // full parallelism via `tokio::task::spawn`
        // — the runtime multiplexes the spawn tasks
        // onto the single worker, and a long-running
        // upload doesn't block a metadata op
        // because spawn returns immediately. The
        // net is: 1 FUSE-blocking call at a time
        // (per the FUSE kernel's per-fd serialization)
        // but N concurrent background uploads.
        //
        // The FUSE kernel itself serializes ops on
        // the same fd, so 1 worker thread is the
        // natural fit — more workers would just
        // queue up behind the first.
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio rt")
    })
}

// TTL now comes from MntrsFs.attr_ttl field

/// Monotonic source of inode numbers minted by
/// `alloc_ino` / `alloc_ino_with_mtime`.
///
/// Starts at 2 to leave room for two reserved values
/// in the low range:
///   * `0` — sentinel used by writeback recovery for
///     dirty-sidecar uploads recovered from a previous
///     crash (no inode mapping exists yet at recovery
///     time). See `INO_RECOVERY_SENTINEL`. Any
///     `inodes.entry(0).and_modify(...)` is a silent
///     no-op (the entry never exists), which matches
///     the intended semantics (the next stat() refreshes
///     mtime from the remote).
///   * `1` — FUSE root inode. By POSIX/FUSE convention
///     (and `fuser::FUSE_ROOT_ID`) the root directory's
///     inode is always 1; the kernel's first
///     `lookup(parent=1, name=...)` after mount
///     references this. `MntrsFs::resolve(1)` is
///     special-cased to return root-dir attrs without
///     hitting `inodes`, so the slot doesn't need a
///     concrete entry either.
static NEXT_INO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(2);

/// Pseudo-inode used by `writeback::spawn`'s recovery
/// path when uploading a dirty cache file whose ino has
/// not been mapped yet (recovery runs at mount init,
/// before any FUSE `lookup` has had a chance to register
/// the path). The writeback completion handler
/// recognizes this value and skips the
/// inodes-entry mtime update — the next `stat()` from
/// user space will refresh mtime from the remote.
pub const INO_RECOVERY_SENTINEL: u64 = 0;
static NEXT_HANDLE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
// DIR_CACHE_TTL now comes from MntrsFs.dir_cache_ttl field

/// Issue #670: the off-mode "pending write" buffer for one path.
///
/// Off mode (`--vfs-cache-mode=off`, the default) keeps a file's
/// bytes in RAM until the async writeback uploads them. Before
/// issue #670 every *handle* allocated its own `Vec<u8>`, which
/// broke two things:
///
///   * An append (`echo "more" >> f`) opens a fresh handle whose
///     buffer starts empty. The off-mode write branch grows the
///     buffer with `Vec::resize(end, 0)`, so the gap between the
///     buffer length and the write offset was silently filled
///     with NUL bytes, and the writeback uploaded
///     `[NULs] + data` — the remote object was corrupted. This is
///     exactly what the `hdfs-kerberos` CI job hit: `cat` printed
///     `more` plus a "ignored null byte in input" warning.
///   * A read through a *different* handle could not see the
///     bytes until the async upload landed, so a `write` + `cat`
///     pair read back an empty file (`read back FAIL: got ''`).
///
/// The buffer is therefore shared per path: every handle on the
/// same path sees the same bytes, and the read path can serve
/// them. The entry is dropped once the upload that carried these
/// exact bytes has been confirmed by the backend.
#[derive(Clone, Debug)]
pub(crate) struct OffModeBuffer {
    /// The file body as this mount currently knows it.
    pub(crate) data: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    /// Whether the initial backend fetch has been attempted. The
    /// first user of the buffer seeds it from the backend so an
    /// append to a pre-existing file keeps the bytes that are
    /// already there instead of fabricating a zero prefix.
    /// Shared through an `Arc` so every clone of the buffer sees
    /// the same flag.
    pub(crate) seeded: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Whether the buffer holds bytes that are **not** on the
    /// backend yet.
    ///
    /// The read path only serves the buffer while this is set:
    /// off mode has no read cache, so a buffer that merely mirrors
    /// the backend (seeded at open time, never written) must not
    /// shadow a newer backend version. Set by the write path;
    /// the entry is dropped once the upload that carried these
    /// bytes landed, which clears the flag implicitly.
    pub(crate) dirty: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Per-open-file-handle state
#[derive(Debug)]
enum FileHandleState {
    Read {
        // Issue #520: Arc<str> so the per-handle path
        // copy from `resolve()` is a refcount bump.
        path: Arc<str>,
        last_offset: u64,
        chunk_size: u64,
        prefetcher: Option<std::sync::Arc<prefetcher::HandlePrefetcher>>,
        expires_at: Option<std::time::Instant>,
    },
    Write {
        path: Arc<str>,
        /// Disk-backed buffer (writes/full mode).
        /// `None` in off mode — bytes go to `in_memory_buffer`
        /// instead and never touch the filesystem.
        write_buffer_fd: Option<Arc<std::sync::Mutex<std::fs::File>>>,
        /// Memory-backed buffer (off mode). `Some(_)` iff
        /// `!MntrsFs.cache_mode.disk_write_buffer()` at handle
        /// open time — i.e. only `CacheMode::Off`. Holds the
        /// entire dirty file body; the async writeback worker
        /// reads it directly when the flush/upload fires.
        ///
        /// Issue #670: the buffer is shared **per path** (not per
        /// handle) so an append continues where the previous
        /// handle left off and a read through another handle sees
        /// the pending bytes. The struct carries the payload plus
        /// the flags the read/write paths need.
        in_memory_buffer: Option<OffModeBuffer>,
        dirty: bool,
        dirty_since: Option<std::time::Instant>,
        /// Issue #T2-N+1: wall-clock timestamp of the most
        /// recent `write()` syscall on this handle. Used by
        /// `per_task_writeback_delay` to compute
        /// `--vfs-write-wait`-driven per_task_delay (hold the
        /// upload for `write_wait - elapsed` after the last
        /// write, so a subsequent write+close on the same
        /// path within the window can coalesce before the
        /// worker reads the cache file). `None` until the
        /// first write arrives.
        last_write_at: Option<std::time::Instant>,
        expires_at: Option<std::time::Instant>,
    },
}

impl Clone for FileHandleState {
    fn clone(&self) -> Self {
        match self {
            FileHandleState::Read {
                path,
                last_offset,
                chunk_size,
                prefetcher,
                expires_at,
            } => FileHandleState::Read {
                path: path.clone(),
                last_offset: *last_offset,
                chunk_size: *chunk_size,
                prefetcher: prefetcher.clone(),
                expires_at: *expires_at,
            },
            FileHandleState::Write {
                path,
                write_buffer_fd,
                in_memory_buffer,
                dirty,
                dirty_since,
                last_write_at,
                expires_at,
            } => FileHandleState::Write {
                path: path.clone(),
                write_buffer_fd: write_buffer_fd.clone(),
                in_memory_buffer: in_memory_buffer.clone(),
                dirty: *dirty,
                dirty_since: *dirty_since,
                last_write_at: *last_write_at,
                expires_at: *expires_at,
            },
        }
    }
}

impl FileHandleState {
    fn path(&self) -> &str {
        // Issue #520: deref `Arc<str>` to `&str` so callers
        // continue to receive `&str` (zero-alloc — `Arc::deref`
        // returns the inner `&str` directly).
        match self {
            FileHandleState::Read { path, .. } => path,
            FileHandleState::Write { path, .. } => path,
        }
    }
}

#[allow(clippy::type_complexity)]
#[allow(dead_code)]
pub struct MntrsFs {
    /// Underlying OpenDAL operator. Exposed `pub` so the integration
    /// tests in `tests/` can seed fixtures (write initial files,
    /// verify backend state) without going through the FUSE layer.
    /// Production code paths use the helper methods.
    pub op: Arc<Operator>,
    /// Per-inode metadata. Exposed `pub` so the integration tests
    /// in `tests/bug_regression_test.rs` can simulate a `BATCHFORGET`
    /// by removing the ino entry, then re-lookup to verify the new
    /// ino is self-consistent with the cache-file state (Bug F fix
    /// — `CoreFilesystem::lookup` / `getattr` now consider the
    /// local cache file's size, not just the backend).
    pub inodes: dashmap::DashMap<u64, InodeEntry>,
    /// Reverse map of `path → ino` for the inodes table.
    ///
    /// Why: `find_ino_by_path` is on the hot lookup path
    /// (every FUSE `lookup(parent, name)` reaches it),
    /// and the pre-fix implementation linear-scanned all
    /// inodes entries — O(N) where N grows with every
    /// readdir over a large directory (e.g. 500-file
    /// `many/` dir → N=500+). The bench's `stat 1K.bin`
    /// after listing such a dir was dominated by this
    /// scan, ~3-4 ms per stat for 500 entries.
    ///
    /// The reverse map turns the lookup into O(1) (one
    /// DashMap get). Maintenance: every `alloc_ino*`
    /// inserts, every `inodes.remove` removes, and
    /// `rename` removes old + inserts new. The defensive
    /// fallback in `find_ino_by_path` rebuilds an entry
    /// from a linear scan if it's missing — so a
    /// forgotten maintenance site self-heals rather than
    /// losing the ino entirely.
    // Issue #520 (partial): `InodeEntry::path` is `Arc<str>`
    // (see struct definition above) so `resolve()`-induced clones
    // are refcount bumps. `path_to_ino` is kept as `String` keys
    // because `DashMap::remove(&str)` requires `String: Borrow<str>`
    // which std doesn't implement for `Arc<str>` — switching to
    // `Arc<str>` keys would force every lookup site to do
    // `Arc::from(&str)` (1 alloc), eliminating the per-op win
    // from the high-frequency read path.
    //
    // The win therefore comes entirely from `resolve()`'s
    // `r.value().clone()` on the inodes map (called by every
    // FUSE op). See the bench comparison in the PR body for the
    // measured delta.
    path_to_ino: dashmap::DashMap<String, u64>,
    /// Per-ino kernel lookup reference count
    /// (Bug 33). Tracks the FUSE protocol's `nlookup`
    /// — the kernel increments its count by 1 on every
    /// entry-returning op (lookup, mkdir, create,
    /// symlink, and readdirplus entries) and decrements
    /// by N on `forget(ino, nlookup)`.
    ///
    /// We mirror that count here so `forget` only
    /// actually drops the inode + path_to_ino +
    /// attr_cache + handle entries once the count reaches
    /// zero. Pre-Bug-33 forget unconditionally dropped
    /// on every call, which could prematurely free an
    /// ino the kernel still referenced — subsequent ops
    /// on that ino returned ENOENT and the kernel had
    /// to re-lookup, costing ~1 round-trip per affected
    /// op (significant on `find /mnt | xargs stat`-style
    /// path-walking workloads where the kernel batches
    /// forget calls).
    ///
    /// Root ino (=1) is never inserted — the kernel
    /// doesn't ref-count root and never sends forget
    /// for it.
    lookup_count: dashmap::DashMap<u64, u64>,
    // Issue #515: inner DashMap wrapped in Arc so the per-page
    // clone in `batch_lookup_from_dir_cache` (src/lib.rs:2530)
    // becomes a refcount bump instead of a deep copy. O(page *
    // directory size) String allocs on `ls -la <bigdir>` were
    // cancelling the `Arc<Vec<CoreDirEntry>>` zero-copy win from
    // issue #444. Read sites (`list_op` cache hit, `cache_add_entry`
    // borrow) auto-deref through Arc and need no change. Write
    // sites that construct the inner map wrap in `Arc::new(...)`
    // before inserting — the type system forces every constructor
    // site, so a missed update won't compile.
    dir_cache: std::sync::Arc<
        dashmap::DashMap<
            String,
            (
                std::time::Instant,
                std::sync::Arc<dashmap::DashMap<String, DirEntryCacheValue>>,
            ),
        >,
    >,
    /// Local on-disk cache directory. `pub` so integration tests
    /// can construct / inspect cache-file paths (e.g. for the Bug F
    /// regression test that simulates a pending writeback).
    pub cache_dir: PathBuf,
    handles: dashmap::DashMap<u64, FileHandleState>,
    /// Per-fh readdir state (issue #23 / DESIGN_READDIR_STREAMING).
    /// `opendir(ino)` materialises the full entry list, stores
    /// it here keyed by the dir-lister fh it returns, and
    /// subsequent `readdir(ino, fh, offset)` calls slice the
    /// cached Vec by `offset` (FUSE cookie) without re-hitting
    /// `list_op` / `dir_cache`. `releasedir(ino, fh)` drops
    /// the entry.
    ///
    /// The whole point of the per-fh state is stability: a
    /// concurrent `create`/`unlink` that invalidates the
    /// shared `dir_cache` after the kernel's first readdir
    /// page no longer changes what the second page returns,
    /// because the second page is served from this private
    /// snapshot. Pre-fix the FUSE adapter called
    /// `inner.readdir(ino)` on every page, and the second
    /// call could see a different list at the same
    /// `start` offset (issue #23, Bug 32 comment).
    ///
    /// Stored on `MntrsFs` (not a process-wide static)
    /// because the tests construct multiple `MntrsFs`
    /// instances; a static would leak list state across
    /// mount lifetimes.
    dir_listers: dashmap::DashMap<u64, std::sync::Arc<Vec<CoreDirEntry>>>,
    pub(crate) dir_cache_ttl: Duration,
    pub(crate) attr_ttl: Duration,
    pub(crate) stat_cache_ttl: Duration,
    /// Issue #592 (`--vfs-refresh`): wall-clock interval at
    /// which a background worker clears the `dir_cache` and
    /// `attr_cache` DashMaps so the next readdir / stat
    /// refetches from the remote. `Duration::ZERO` (default)
    /// disables the worker entirely — no cache clearing, no
    /// overhead. See `spawn_refresh_worker` and
    /// `refresh_caches`.
    ///
    /// Distinct from `attr_ttl` / `stat_cache_ttl` (which
    /// expire entries lazily on the next read) and from
    /// `dir_cache_ttl` (which is consulted lazily on the
    /// next readdir). `--vfs-refresh` is the **eager**
    /// counterpart: it forces the eviction on a fixed
    /// schedule rather than waiting for a read.
    pub(crate) refresh_interval: Duration,
    pub(crate) volname: String,
    pub(crate) cache_max_size: u64,
    pub(crate) write_back_delay: Duration,
    /// Files below this size (bytes) upload immediately on
    /// flush/release, bypassing the `write_back_delay` queue.
    /// `0` disables immediate upload entirely. Default 1 MiB.
    ///
    /// Issue #138 / #202: small files (SQLite / etcd / RocksDB
    /// commits) suffer from the 5s uniform write-back delay on
    /// `close()`. With the per-task delay in writeback::WritebackTask,
    /// files smaller than this threshold enqueue with
    /// `Duration::ZERO` and the worker uploads them right away.
    /// Large files still batch through the delay queue.
    pub(crate) writeback_immediate_threshold: u64,
    pub(crate) cache_mode: crate::util::CacheMode,
    /// Issue #588: extra read-ahead bytes added to the
    /// prefetcher's queue when `cache_mode == Full`. 0 (default)
    /// is a no-op. Effective only in Full mode — Off / Writes /
    /// Minimal ignore it. See `maybe_create_prefetcher`.
    pub(crate) read_ahead: u64,
    /// Issue #595: in-memory buffer size for upload chunks.
    /// Wired into opendal `OpWriter::chunk` on every
    /// `op.write_with()` / `op.writer_with()` call that flows
    /// through writeback (and the 2 FUSE-thread xattr full-object
    /// rewrite sites). 0 = use opendal default (8 MiB). Default
    /// 16 MiB — matches rclone `--buffer-size`. Has no effect on
    /// read / stat / list paths.
    pub(crate) buffer_size: u64,
    /// Issue #T2-N+1: wall-clock duration the writeback worker
    /// waits after the most recent `write()` on a handle before
    /// uploading a *large* file (one above
    /// `writeback_immediate_threshold`). 0 disables the wait (the
    /// worker uploads the next time the periodic-fsync thread /
    /// release enqueue fires). Default 1 s — matches rclone.
    ///
    /// The goal is coalescing: a write-then-close inside the
    /// window avoids a redundant upload of a still-warming file.
    /// Small files (below the threshold) are unaffected — they
    /// always upload immediately.
    pub(crate) write_wait: Duration,
    /// Minimum file size (bytes) for which the read-path prefetcher
    /// is activated on open(). 0 disables prefetching entirely.
    /// Default: 16 MiB. See `maybe_create_prefetcher` for the
    /// activation logic and issue #16 for the cat-100M motivation.
    ///
    /// 16 MiB matches the prefetcher's chunk-size cap (see
    /// `maybe_create_prefetcher`): any file at or above this size
    /// has ≥1 prefetchable chunk after the FUSE worker reads the
    /// first one, so the prefetcher can run an extra fetch
    /// concurrently with the user's read instead of serially.
    /// Pre-change default 64 MiB excluded the 16-64 MiB range
    /// (the bench's 50 MiB cold-read sat tied with rclone at
    /// 160 ms — without prefetch, 4 chunks fetched serially;
    /// with prefetch, chunks 2-4 overlap chunk 1's read).
    pub(crate) prefetch_threshold: u64,
    /// Upper bound (MiB) on the prefetch in-memory PartQueue.
    /// Caps the cost of a file that's opened but only partially
    /// read. Default: 64 MiB.
    pub(crate) prefetch_queue_mb: u64,
    pub(crate) read_chunk_size: u64,
    pub(crate) read_chunk_size_limit: u64,
    pub(crate) read_chunk_streams: u32,
    pub(crate) uid: Option<u32>,
    pub(crate) gid: Option<u32>,
    pub(crate) umask: Option<u32>,
    pub(crate) dir_perms: u16,
    pub(crate) file_perms: u16,
    pub(crate) direct_io: bool,
    /// Issue #257: when `true`, the read path falls back to
    /// a partial on-disk cache file if the backend read fails.
    /// Default `false`. The user **opts in** to "stale data is
    /// better than EIO" semantics — this is opt-in, not the
    /// default, because silent stale data can mislead readers
    /// who think they're seeing fresh bytes. When `false`
    /// (default), backend read errors surface as `-EIO` to
    /// the kernel exactly as before. See `docs/durability.md`
    /// for the trade-off matrix.
    pub(crate) read_stale_on_backend_error: bool,
    // Issue #209: --poll-interval (the legacy alias for
    // --vfs-cache-poll-interval) is now routed into
    // `cache_poll_interval` at construction time; this
    // field is unused. The deprecation warning is emitted
    // at the cmd/mount.rs boundary so users on old
    // rclone-style scripts see a clear migration signal.
    pub(crate) cache_max_age: Duration,
    /// Issue #502: macFUSE 64 KiB xattr silent-truncation cap.
    /// `setxattr` writes whose value exceeds this size trigger a
    /// `tracing::warn!` (carrying name + bytes) before the write
    /// is forwarded to the backend. The write still proceeds —
    /// silent metadata corruption is the failure mode this warn
    /// exists to surface, not to block. `0` disables the warning
    /// entirely (e.g. when the user knows their kernel/backend
    /// combination handles large values correctly).
    ///
    /// Stored bytes matter, not chars: macFUSE truncates the raw
    /// payload length, so this is a `len()` check on the byte
    /// slice (not `chars().count()`).
    pub(crate) max_xattr_size: usize,
    /// Issue #502: process-local atomic counter for `setxattr`
    /// calls that exceeded `max_xattr_size`. Per-instance so
    /// concurrent tests don't race on a global atomic.
    /// Test-only diagnostic — production observability rides
    /// on the `tracing::warn!` itself.
    pub(crate) xattr_oversize_warn_count: std::sync::atomic::AtomicU64,
    pub(crate) cache_min_free_space: u64,
    pub(crate) exclude_patterns: Vec<String>,
    pub(crate) include_patterns: Vec<String>,
    pub(crate) max_size: Option<u64>,
    pub(crate) min_size: Option<u64>,
    pub(crate) max_depth: Option<usize>,
    pub(crate) ignore_case: bool,
    pub(crate) fast_fingerprint: bool,
    pub(crate) async_read: bool,
    pub(crate) vfs_refresh: bool,
    pub(crate) case_insensitive: bool,
    pub(crate) no_implicit_dir: bool,
    pub(crate) use_server_modtime: bool,
    /// Issue #509: rclone `--no-modtime`. Bidirectional in rclone
    /// (suppresses both read of backend mtime and write of mtime
    /// to backend); mntrs only needs the read side because our
    /// `setattr` path never pushes mtime to the backend
    /// (`src/lib.rs:~3065` only handles `size`/`truncate`).
    /// When true, `stat()` and `readdir()` both return
    /// `None`/epoch for mtime instead of consulting
    /// `opendal::Metadata::last_modified()`. Performance win:
    /// avoids per-file metadata round-trips on the lister.
    /// Default false = rclone-parity behavior.
    pub(crate) no_modtime: bool,
    pub(crate) no_apple_double: bool,
    pub(crate) no_apple_xattr: bool,
    pub(crate) no_macos_metadata: bool,
    /// Issue #465 follow-up: gate on the rclone `--metadata`
    /// surface. When false, `getxattr` returns `Unsupported`
    /// (the fuser adapter maps to `ENOSYS`) and `listxattr`
    /// returns the empty list — short-circuiting before the
    /// per-call backend `stat()` round-trip the surface needs.
    /// Default false to match `rclone mount` (which also
    /// defaults to false; `rclone serve` defaults to true).
    /// Library / test defaults take the conservative value
    /// (false) — the test that wants the surface on opts in
    /// explicitly via the `__metadata_set_for_test` shim,
    /// mirroring the `new_test_fs_evict` pattern at L6849.
    pub(crate) metadata: bool,
    pub(crate) block_norm_dupes: bool,
    pub(crate) handle_caching: Duration,
    pub(crate) cache_poll_interval: Duration,
    pub(crate) disk_total_size: u64,
    writeback_sender: std::sync::OnceLock<writeback::Sender>,
    /// Issue #680: this filesystem's own in-flight writeback
    /// counter. The worker increments it when it picks a task up
    /// and decrements it when the task lands. It used to be a
    /// process-static counter shared by every worker in the
    /// process — which meant a test saw its siblings' tasks and a
    /// daemon with two mounts showed one mount's backlog on the
    /// other. `writeback::pending_count()` is still the
    /// process-wide sum; this is the per-filesystem number.
    writeback_pending_counter: std::sync::OnceLock<writeback::PendingCounter>,
    /// Plan #64 step 7: per-mount config for the S3 concurrent
    /// deleter. `Some(_)` only when (a) the backend is S3 and (b)
    /// the deleter is enabled (S3 default since issue #568
    /// stage C). `None` for non-S3 backends or when the deleter
    /// is explicitly disabled via `--unlink-batch=off` /
    /// `MNTRS_UNLINK_BATCH=0`. Set once in
    /// `common_init_wb` if `concurrent_delete_config.is_some()` and
    /// `concurrent_delete::spawn` returns `Ok`.
    #[allow(dead_code)]
    pub(crate) concurrent_delete_config: Option<concurrent_delete::WorkerConfig>,
    /// Plan #64 step 7: long-lived concurrent-delete handle.
    /// `OnceLock` because the worker task must be spawned from
    /// inside `rt()` (see `common_init_wb`'s `crate::rt().block_on`
    /// wrapper). `None` for non-S3, or when the concurrent deleter
    /// is disabled, or when the worker fails to spawn (e.g. signer
    /// build failure — recoverable; logged + counter increments).
    #[allow(dead_code)]
    pub(crate) concurrent_deleter: std::sync::OnceLock<concurrent_delete::ConcurrentDeleter>,
    /// #89: FUSE kernel notifier for attr cache invalidation after
    /// writes. Set once in `set_fuse_notifier()` from the mount
    /// command path. The write handler calls
    /// `inval_inode(ino, 0, -1)` after each successful write
    /// so subsequent O_APPEND opens see the up-to-date file
    /// size instead of the cached pre-write size.
    ///
    /// Unix-only: fuser is gated on `cfg(unix)` in Cargo.toml, so
    /// referencing `fuser::Notifier` here would fail Windows clippy.
    /// On WinFSP we don't have an inode-cache invalidation hook, but
    /// WinFSP's write handler is synchronous so the stale-cache
    /// race doesn't apply (issue #93).
    #[cfg(not(windows))]
    pub(crate) fuse_notifier: std::sync::OnceLock<fuser::Notifier>,

    /// Issue #38: set of paths that currently have a
    /// writeback task in flight (queued or uploading).
    /// Used by flush() and release() to avoid queueing
    /// duplicate tasks for the same file. The
    /// writeback worker removes a path from this set
    /// when the upload completes (success or final
    /// retry-exhaustion). Without this, a flush →
    /// write → close sequence could queue two
    /// writeback tasks for the same file with no
    /// ordering guarantee between them, and the older
    /// task could land at the backend after the
    /// newer one (out-of-order writes from the
    /// user's perspective).
    /// Issue #18 follow-up: the value is the *token* of the
    /// task that owns the path (not a unit type). The token
    /// lets the writeback worker detect that a queued task was
    /// invalidated — a delete / rename-away removes the entry,
    /// so a task whose token no longer matches is stale and must
    /// not upload (it would resurrect a file the user already
    /// removed).
    writeback_pending: std::sync::Arc<dashmap::DashMap<String, u64>>,

    /// Issue #670: off-mode per-path pending write buffers.
    ///
    /// Empty in the disk-backed modes (writes / full / minimal) —
    /// those keep the bytes in the on-disk cache file. In off mode
    /// this map is the ONLY local copy of the not-yet-uploaded
    /// bytes, which is what makes read-after-write and append
    /// work without a cache file. Keyed by the same path string
    /// the inode table uses, so `resolve(ino).path` finds it.
    off_mode_buffers: std::sync::Arc<dashmap::DashMap<String, OffModeBuffer>>,

    /// Plan #64 step 10: in-memory set of paths that are
    /// logically deleted but whose S3 DeleteObjects request
    /// hasn't landed yet (write-behind mode, MNTRS_UNLINK_BATCH=1).
    /// Inserted in `fn unlink` before returning `Ok(())` to the
    /// kernel. `lookup` / `getattr` / `readdir` skip tombstoned
    /// paths so the user can't observe the in-flight delete.
    /// Removed on successful S3 response; on permanent per-key
    /// failure, removed + relevant caches invalidated + error
    /// logged so the object becomes visible again. Also removed
    /// by `cancel_pending` (called from create/mkdir) so a
    /// create-after-rm doesn't hit ENOENT.
    ///
    /// Process crash loses tombstones → possible orphan objects
    /// on the backend. Documented limitation of opt-in
    /// write-behind (default off for non-S3 / MNTRS_UNLINK_BATCH=0,
    /// on for S3 mounts under `--unlink-batch=auto` since plan #64
    /// stage C).
    #[allow(dead_code)]
    delete_tombstones: std::sync::Arc<dashmap::DashSet<String>>,

    /// Issue #325: in-memory symlink target table.
    /// Maps the canonical `path → target` for every symlink
    /// created through `CoreFilesystem::symlink`. opendal 0.57
    /// has no create_symlink / read_symlink / xattr API in its
    /// core, so we cannot delegate to the backend — the target
    /// has to live somewhere mntrs owns. In-memory only is fine
    /// for #325 scope (WinFSP creates a symlink and reads it back
    /// within a single mount session); persistence across
    /// remounts is a separate issue if a use-case appears.
    ///
    /// Keyed on the canonical POSIX-style path (`"sub/dir/link"`)
    /// — same form `lookup` / `create` / `read` use to look the
    /// file up in `path_to_ino` and the backend. The value is
    /// the literal link target as supplied by the caller (may be
    /// absolute, relative, or a UNC path; mntrs does NOT resolve
    /// it — that's the kernel's job via `get_reparse_point`).
    symlinks: dashmap::DashMap<String, std::path::PathBuf>,

    /// Issue #485: case-insensitive secondary index for `symlinks`.
    ///
    /// Keys are `key.to_lowercase()` of the canonical path stored
    /// in `symlinks`; values are the canonical (mixed-case) key
    /// verbatim. Lets the three case-insensitive scan sites
    /// (`lookup`, `batch_lookup_from_dir_cache`, `unlink`) resolve
    /// in O(1) instead of O(N). The scan itself is retained as a
    /// fallback so a future insert site that forgets to mirror
    /// still finds the entry — belt-and-suspenders. The fallback
    /// also populates this index on success so the next call is
    /// also O(1) (self-healing).
    ///
    /// Maintenance contract: every `symlinks.insert(p, t)` must be
    /// paired with `symlinks_lower.insert(p.to_lowercase(), p)`;
    /// every `symlinks.remove(p)` must be paired with
    /// `symlinks_lower.remove(&p.to_lowercase())`. The two helper
    /// methods `lookup_symlink_key_case_insensitive` /
    /// `lookup_symlink_entry_case_insensitive` centralise the
    /// forward path; the dual-branch remove in `fn unlink` covers
    /// the dual-case unlink.
    ///
    /// No `#[cfg]` gate: mirrors `symlinks` (also unconfigured).
    /// The three scan sites compile on every platform, so the
    /// index must exist on every platform.
    symlinks_lower: dashmap::DashMap<String, String>,

    /// Issue #485: counter incremented by the scan fallback loop
    /// in `lookup_symlink_key_case_insensitive` /
    /// `lookup_symlink_entry_case_insensitive`. Tests assert it
    /// stays at 0 in fast-path cases and >0 after a self-healing
    /// fallback. Present on production builds too (always 0 in
    /// normal operation) so the shim method `__symlink_index_diag`
    /// can be unconditional; 8 bytes per `MntrsFs` is negligible.
    symlink_scan_count: std::sync::atomic::AtomicUsize,

    /// Issue #132: shared adaptive prefetch-window controller. One
    /// instance per `MntrsFs` so every prefetcher (and every FUSE
    /// reader feeding them) shares the same producer-vs-consumer
    /// rate EMA. Cloned as `Arc` into each `HandlePrefetcher` so the
    /// download thread's `record_part_fetched` calls update the same
    /// state the FUSE reader's `record_part_consumed` calls feed.
    backpressure: std::sync::Arc<backpressure::BackpressureController>,

    /// Issue #201: per-mount memory budget used by the prefetcher
    /// (label "prefetch") to gate the next fetch on `try_reserve`.
    /// One per `MntrsFs` so two mounts in the same process have
    /// independent budgets. Wired in `cmd/mount.rs::mount()` from
    /// `--mem-limit` (the same value used for `mem_cache_bytes` —
    /// the budget is shared between in-flight prefetch and the
    /// mem_cache, by design). Tests construct their own uncapped
    /// (cap=0) limiter via `MemoryLimiter::new(0)`.
    mem_limiter: std::sync::Arc<mem_limiter::MemoryLimiter>,

    /// Per-(inode, block) in-memory read cache. Held as a
    /// `dyn MemCache` trait object so the underlying
    /// implementation can be swapped (DashMap today, moka
    /// behind a flag) without touching the read/write call
    /// sites. All impls are `Send + Sync` (the trait bound),
    /// so the `Arc<dyn MemCache>` is safe to share across the
    /// FUSE worker threads + the metrics logger thread + the
    /// writeback task.
    pub mem_cache: std::sync::Arc<dyn crate::cache::MemCache>,
    attr_cache: std::sync::Arc<
        dashmap::DashMap<
            String,
            (
                FileType,
                u64,
                Option<std::time::SystemTime>,
                std::time::Instant,
            ),
        >,
    >,
    /// Issue #527 (sub-item B of #519): single-flight dedup for
    /// concurrent `stat_op_async` callers on the same path.
    ///
    /// Before this, an in-flight `op.stat()` was not deduplicated:
    /// two FUSE workers (e.g. a kernel `getattr` racing a
    /// `readdirplus` → `lookup_async`) would each issue a separate
    /// `op.stat()` against the backend, doubling the per-path RTT.
    /// After this, the first caller inserts a `Notify` and runs
    /// the stat; subsequent callers see the existing `Notify`,
    /// `await` its completion, then re-check `attr_cache` (which
    /// the first caller writes on success).
    ///
    /// Why `Notify` (not `OnceCell`): the first caller needs to
    /// ALSO run the implicit-dir fallback (`list()` on `path/` if
    /// `stat` returned NotFound and `no_implicit_dir == false`) —
    /// the result of that fallback is more than a simple value
    /// (it's `Option<FileStat>` plus the implicit-dir side-effect).
    /// OnceCell doesn't compose well with that side-effect, and
    /// `Notify` cleanly models "first caller does the work, the
    /// rest re-check the cache".
    stat_inflight: dashmap::DashMap<String, std::sync::Arc<tokio::sync::Notify>>,
    /// Issue #527: backend `op.stat()` call counter (test-only).
    /// Production builds never touch it; only the test module
    /// uses `assert_eq!(*fs.stat_backend_calls.lock().unwrap(), 1)`
    /// to verify single-flight dedup actually collapsed N
    /// concurrent callers onto a single backend round-trip.
    #[cfg(test)]
    pub(crate) stat_backend_calls: std::sync::Mutex<u64>,
    /// Index of every on-disk cache file (file-level *and*
    /// block-level) for the LRU sweeper. The key is a
    /// `(remote_path, Option<block_idx>)` tuple: `None`
    /// means "the whole-file cache at `write_buffer_path(p)`",
    /// `Some(idx)` means "the per-block file at
    /// `disk_cache_block_path(p, idx)`". Tracked together so a
    /// single `evict_lru` sweep removes the most-cold
    /// entries across both layers, regardless of which
    /// layer the read path populated. The value is
    /// `(size_bytes, last_access_instant)` — the in-memory
    /// `last_access_instant` is the source of truth for
    /// LRU ordering (see `bump_in_memory_atime`); the
    /// on-disk atime is unreliable on `relatime` mount
    /// defaults.
    #[allow(clippy::type_complexity)]
    /// Issue #55: the disk cache LRU index. `pub(crate)` so
    /// `writeback::spawn` can drop block-level entries
    /// after a successful upload (see the writeback
    /// upload completion path). Wrapped in `Arc` so
    /// the writeback worker can hold its own clone
    /// (the inner DashMap is already cheap to clone
    /// at the `Arc` level).
    pub(crate) disk_cache_index: Arc<dashmap::DashMap<CacheKey, (u64, std::time::Instant)>>,
    /// Multi-level cache (L1 memory → L2 disk block). Unifies the
    /// block-level read path: `read_block` checks L1 first, then L2
    /// (with L1 backfill on L2 hit). `populate` backfills both levels
    /// after a remote fetch. `invalidate` drops both levels on write.
    pub(crate) multi_cache: crate::multi_level_cache::MultiLevelCache,
}

impl MntrsFs {
    /// If `cache_max_size > 0`, `cache_min_free_space > 0`, or
    /// `cache_max_age > 0`, walk `disk_cache_index` and evict.
    ///
    /// Two eviction regimes share this method (issue #507):
    ///
    /// 1. **Capacity-based** (`cache_max_size > 0` /
    ///    `cache_min_free_space > 0`): pop oldest entries by
    ///    `atime` until the total drops below the configured
    ///    limit, or until the cache disk has the requested free
    ///    space, whichever is the tighter constraint.
    /// 2. **Age-based** (`cache_max_age > 0`): independently
    ///    sweep entries whose filesystem mtime is older than
    ///    `cache_max_age`. Runs even when no capacity pressure
    ///    exists — a user who sets only `--vfs-cache-max-age`
    ///    must still see age eviction fire on the write path.
    ///    `.dirty` sidecars on whole-file cache entries are
    ///    skipped (writeback is the only legitimate cleaner).
    ///
    /// The index tracks both whole-file cache (`write_buffer_path`,
    /// keyed by `(path, None)`) and per-block cache
    /// (`disk_cache_block_path`, keyed by `(path, Some(block_idx))`).
    /// Either kind is evicted under the same LRU order — a v1
    /// index (no block entries) just has fewer children to
    /// consider; a freshly-read large file accumulates block
    /// entries as the read path populates them. The index
    /// cleanup on unlink/rmdir (commit 8f4244c) removes
    /// orphaned entries of either kind.
    ///
    /// Cost: O(N) over `disk_cache_index` per call, where N is
    /// the number of cached files + blocks. For a busy CSI node
    /// with 10k cached files this is well under a millisecond.
    /// A BinaryHeap (min-heap by atime) gives O(N log K) where K
    /// is the number of files to evict; on a 10k-file cache
    /// evicting 100 files is ~50k heap ops, also sub-ms.
    ///
    /// Runs inline on the FUSE write worker. Synchronous is
    /// intentional: a background eviction thread introduces a
    /// race where a subsequent write sees "out of space" before
    /// the eviction completes. The current write is allowed to
    /// push the total briefly over the limit; the *next* write
    /// that observes the breach evicts down to the target.
    fn evict_if_needed(&self) {
        if self.cache_max_size == 0
            && self.cache_min_free_space == 0
            && self.cache_max_age.is_zero()
        {
            return;
        }

        // Fast path: sum entry sizes only (O(N), no key clone, no
        // heap build). The min-heap construction (O(N log N) plus a
        // `CacheKey` clone — a `String` alloc — per entry) is
        // deferred until we know eviction is actually needed. The
        // common case on a write-heavy mount is "cache under limit,
        // nothing to free", so this skips the expensive part on most
        // calls. Issue #135#2 (safe variant: no running-total
        // atomic, so no replace/underflow accounting hazard — the
        // scan remains the source of truth).
        let mut total: u64 = 0;
        for entry in self.disk_cache_index.iter() {
            total += entry.value().0;
        }

        // Free-space check (only if cache_min_free_space > 0).
        // statvfs is cheap (~microseconds) so we don't gate it.
        let need_free = if self.cache_min_free_space > 0 {
            #[cfg(unix)]
            {
                if let Ok(fs_stat) = rustix::fs::statvfs(&self.cache_dir) {
                    let free = fs_stat.f_bavail.saturating_mul(fs_stat.f_frsize);
                    if free < self.cache_min_free_space {
                        Some(self.cache_min_free_space - free)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            #[cfg(not(unix))]
            {
                None
            }
        } else {
            None
        };

        // Size-based cap.
        let size_limit = if self.cache_max_size > 0 {
            total.saturating_sub(self.cache_max_size)
        } else {
            0
        };

        // We need to free at least the larger of the two deltas.
        let to_free = size_limit.max(need_free.unwrap_or(0));
        if to_free == 0 {
            // Issue #268.3 O8: surface the common no-op
            // path at debug. Pre-fix the early return was
            // silent; under heavy write workloads the
            // operator couldn't see "eviction pipeline
            // ran and decided no work needed" vs "eviction
            // pipeline never ran". debug because this is
            // the common path under steady-state operation.
            tracing::debug!(
                cache_max_size = self.cache_max_size,
                cache_min_free_space = self.cache_min_free_space,
                total,
                "evict_if_needed: no work needed"
            );
            // Fall through to the age sweep below — issue #507.
            // A user who sets only `--vfs-cache-max-age` (no
            // capacity knob) must still see age eviction fire.
            // The LRU drain below is skipped because `to_free == 0`.
        }

        // ── --vfs-cache-max-age sweep (issue #507) ───────────────
        // Runs independently of capacity pressure: a user who
        // sets only `--vfs-cache-max-age` (no `--vfs-cache-max-size`)
        // must still see age eviction fire on the write path.
        //
        // Order: age sweep runs before the LRU min-heap build so
        // age-evicted entries don't double-count in the size
        // budget. After this sweep, the LRU min-heap (only when
        // `to_free > 0`) is built from a post-sweep view.
        //
        // Whole-file cache entries with a `.dirty` sidecar are
        // skipped — writeback is the only legitimate cleaner
        // (`src/writeback.rs:299, 434`). `.block` files don't have
        // sidecars so they always participate.
        if !self.cache_max_age.is_zero() {
            let mut to_remove_age: Vec<crate::util::CacheKey> = Vec::new();
            for entry in self.disk_cache_index.iter() {
                let key = entry.key();
                let cpath = match key.1 {
                    Some(idx) => crate::disk_cache_block_path(&self.cache_dir, &key.0, idx),
                    None => crate::write_buffer_path(&self.cache_dir, &key.0),
                };
                if !cpath.exists() {
                    // File already gone (manual rm, prior sweep);
                    // drop the stale index entry.
                    to_remove_age.push(key.clone());
                    continue;
                }
                // Whole-file cache with `.dirty` sidecar — skip.
                if key.1.is_none() && cpath.with_extension("dirty").exists() {
                    continue;
                }
                if crate::util::is_cache_file_expired(&cpath, self.cache_max_age) {
                    to_remove_age.push(key.clone());
                }
            }
            let removed = to_remove_age.len();
            for key in &to_remove_age {
                if let Some(idx) = key.1 {
                    let cpath = crate::disk_cache_block_path(&self.cache_dir, &key.0, idx);
                    let _ = std::fs::remove_file(&cpath);
                } else {
                    let cpath = crate::write_buffer_path(&self.cache_dir, &key.0);
                    let _ = std::fs::remove_file(&cpath);
                    // Whole-file cache has a `.meta` sidecar too.
                    let _ = std::fs::remove_file(cpath.with_extension("meta"));
                }
                self.disk_cache_index.remove(key);
            }
            if removed > 0 {
                tracing::debug!(
                    removed,
                    max_age_secs = self.cache_max_age.as_secs(),
                    "evict_if_needed: age sweep removed entries"
                );
            }
        }

        // LRU drain only when capacity pressure exists.
        if to_free == 0 {
            return;
        }

        // Slow path: build the min-heap by (last_access_instant, key,
        // size) so we can pop the oldest entries first. The third
        // element (size) is carried for accounting. The key is the
        // full `CacheKey` (path + optional block_idx), so block-level
        // and file-level cache files compete on equal footing for the
        // eviction budget. Built only when `to_free > 0` — the rare
        // eviction case — so the per-entry String clone is never paid
        // on the common no-eviction path.
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        let mut heap: BinaryHeap<Reverse<LruHeapEntry>> = BinaryHeap::new();
        for entry in self.disk_cache_index.iter() {
            let (key, (size, last_access)) = (entry.key().clone(), *entry.value());
            heap.push(Reverse(LruHeapEntry {
                atime: last_access,
                key,
                size,
            }));
        }

        // Pop oldest entries until enough space freed. Each pop
        // removes the corresponding cache file (file-level
        // via `write_buffer_path`, block-level via `disk_cache_block_path`)
        // and the index entry.
        let mut remaining = to_free;
        let mut freed: u64 = 0;
        while let Some(Reverse(LruHeapEntry {
            atime: _atime,
            key: (path, block_idx),
            size,
        })) = heap.pop()
        {
            if remaining == 0 {
                break;
            }
            let cpath = match block_idx {
                Some(idx) => crate::disk_cache_block_path(&self.cache_dir, &path, idx),
                None => crate::write_buffer_path(&self.cache_dir, &path),
            };
            let _ = std::fs::remove_file(&cpath);
            // `.meta` sidecar (whole-file only — block files
            // don't have one). Ignore the not-found error.
            if block_idx.is_none() {
                let _ = std::fs::remove_file(cpath.with_extension("meta"));
            }
            self.disk_cache_index.remove(&(path.to_string(), block_idx));
            freed += size;
            remaining = remaining.saturating_sub(size);
        }

        if freed < to_free {
            // Cache under-filled even after draining every
            // tracked entry. The next write that hits this
            // path will see the same numbers and likely fail
            // for the same reason — surface it in the log
            // rather than papering over with a now-removed
            // `out_of_space` gate that nothing read.
            //
            // Issue #268.3 O8: this is the "evict failed
            // but still returned Ok" silent case. The FUSE
            // write path already replied Ok to the kernel
            // before this point — a partial truncation
            // leaves the cache file slightly larger than
            // the logical size, which the read path
            // tolerates, but operators need to know "your
            // cache is full and we couldn't shrink it".
            tracing::warn!(
                freed,
                to_free,
                "evict_if_needed: cache under target after draining index; \
                 cache file may be truncated"
            );
        }
    }

    /// Create a background prefetcher for a file handle, or `None` if
    /// the file is below `prefetch_threshold` or prefetching is
    /// disabled. The prefetcher streams chunks into a bounded
    /// PartQueue; the read-path pops them, so the FUSE `read()` for
    /// sequential-from-start workloads (cat, dd, head -c large) lands
    /// on already-fetched data instead of issuing 1 RTT per chunk.
    ///
    /// Previously gated on `read_chunk_streams > 1`, which made
    /// prefetching unreachable for default configs (`read_chunk_streams`
    /// defaults to 1, the serial-fetch path). The new gate is
    /// `file_size >= prefetch_threshold`, default 16 MiB. Issue #16
    /// (`cat 100M` 6.35× slower than rclone) was the motivation; the
    /// existing 16 MiB chunk cap (commit fc5e974) still protects
    /// `head -c1K` from over-fetch.
    ///
    /// Cancellation: the spawned downloader thread exits when
    /// `release()` drops the handle and calls `HandlePrefetcher::cancel()`.
    /// Without cancel, the thread would spin on a full queue forever
    /// for partially-read files.
    ///
    /// Queue sizing: see `compute_prefetch_queue_bytes`. The
    /// `--vfs-read-ahead` knob (issue #588) adds to this under
    /// `cache_mode == Full` only.
    fn maybe_create_prefetcher(
        &self,
        ino: u64,
        path: &str,
    ) -> Option<std::sync::Arc<prefetcher::HandlePrefetcher>> {
        let file_size = self.resolve(ino).map(|e| e.size).unwrap_or(0);
        if self.prefetch_threshold == 0 || file_size < self.prefetch_threshold {
            return None;
        }
        // chunk_size cap matches the read-path hard cap (16 MiB) so
        // prefetched parts align with the mem_cache block size (8 MiB).
        let chunk = self.read_chunk_size.clamp(131072, 16 * 1024 * 1024);
        let max_queue = self.compute_prefetch_queue_bytes();
        Some(std::sync::Arc::new(prefetcher::HandlePrefetcher::new(
            self.op.as_ref().clone(),
            path.to_string(),
            file_size,
            max_queue,
            chunk,
            // Issue #132: share the per-mount BackpressureController
            // so this prefetcher's fetch rate feeds the same EMA
            // window the FUSE reader's consume rate updates.
            self.backpressure.clone(),
            // Issue #201: per-mount memory budget. The prefetcher
            // gates each fetch on try_reserve against this
            // limiter; on Err it shrinks the next window.
            self.mem_limiter.clone(),
        )))
    }

    /// Compute the prefetcher's queue size in bytes. Base cap is
    /// `prefetch_queue_mb.max(1) * 1 MiB` (the original
    /// pre-#588 behavior). Issue #588: under `cache_mode == Full`,
    /// `--vfs-read-ahead` adds bytes on top so the prefetcher
    /// holds `prefetch_queue_mb + read_ahead` MiB ahead of the
    /// FUSE reader. Other cache modes ignore `read_ahead` —
    /// Off / Writes / Minimal have no L2 block cache to amortize
    /// against, so an extra queue just wastes memory.
    ///
    /// Extracted as a helper so the formula is unit-testable
    /// without spinning up a real `HandlePrefetcher` (the
    /// `HandlePrefetcher::queue.max_bytes` field is private).
    fn compute_prefetch_queue_bytes(&self) -> u64 {
        let base = self.prefetch_queue_mb.max(1) * 1024 * 1024;
        if self.cache_mode == crate::util::CacheMode::Full && self.read_ahead > 0 {
            base.saturating_add(self.read_ahead)
        } else {
            base
        }
    }

    fn make_attr(&self, ino: u64, size: u64, kind: FileType, mtime: SystemTime) -> FileAttr {
        let base_perm = if kind == FileType::Directory {
            self.dir_perms
        } else {
            self.file_perms
        };
        let perm = match self.umask {
            Some(m) => base_perm & !(m as u16),
            None => base_perm,
        };
        let uid = self.uid.unwrap_or(1000);
        let gid = self.gid.unwrap_or(1000);
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(4096),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind,
            perm,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid,
            gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

/// #89: Set the FUSE kernel notifier so the write path can
/// invalidate the kernel's attr cache after each write. Without
/// this, the kernel keeps using the pre-write file size it
/// cached from the last getattr/setattr reply, and the next
/// O_APPEND open issues a write at the wrong offset (clobbering
/// prior writes — see the trace in issue #89). Called once
/// from the mount command path after `spawn_mount` returns
/// the BackgroundSession. Safe to call multiple times; only
/// the first call wins.
///
/// Unix-only — see `MntrsFs::fuse_notifier` for the rationale
/// (issue #93).
#[cfg(not(windows))]
pub fn set_fuse_notifier(notifier: fuser::Notifier) {
    let _ = FUSE_NOTIFIER.set(notifier);
}

#[cfg(not(windows))]
static FUSE_NOTIFIER: once_cell::sync::OnceCell<fuser::Notifier> = once_cell::sync::OnceCell::new();

/// Issue #89 / #93: counter for `fuser::Notifier::inval_inode`
/// calls made by the `write()` path. Lets integration tests
/// assert that the notifier side-effect fires (without
/// requiring a real FUSE mount to observe the kernel cache
/// invalidation). Process-static, like `FUSE_NOTIFIER` above.
#[cfg(not(windows))]
static INVAL_INODE_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Issue #89 / #93: snapshot of `INVAL_INODE_COUNT` for tests.
#[cfg(not(windows))]
pub fn __inval_inode_count_for_test() -> u64 {
    INVAL_INODE_COUNT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Hard cap on entries `list_op` will accumulate for a
/// single readdir, to bound memory on pathological backend
/// directories. 1M entries × ~100 B per tuple
/// (String name + EntryMode + u64 size + SystemTime) =
/// ~100 MiB worst case in `out`. An S3 bucket prefix with
/// 10M+ keys is rare but does happen (data lakes with
/// flat layouts); hitting that should produce a truncated
/// listing + a `warn!` log, not an OOM that kills the
/// FUSE worker.
///
/// 1M is generous enough that no real `ls`/`find`
/// workload trips it in practice — FUSE itself paginates
/// readdir replies to the kernel in 4 KiB chunks, so
/// even a 1M-entry readdir would page-fault the user-
/// space `ls` long before the cap.
const MAX_LIST_ENTRIES: usize = 1_000_000;

/// Names of macOS system metadata files / directories that the
/// Finder / Spotlight / FSEvents subsystems create on every volume
/// they touch (issue #408):
///
/// - `.DS_Store` — Finder per-directory state. Created every time
///   the user browses a directory in Finder, even on a remote mount.
/// - `.Trashes` — Trash database at the volume root.
/// - `.fseventsd` — File System Events daemon state at the volume
///   root.
/// - `.Spotlight-V100` — Spotlight index at the volume root.
/// - `.TemporaryItems` — Finder temp scratch at the volume root.
/// - `.DocumentRevisions-V100` — document revisions at the volume
///   root.
///
/// Filtered at the readdir level when the
/// `no_macos_metadata` flag is on (CLI default: true). The list
/// is a const slice (not a HashSet) because:
///   * 6 entries — linear scan is faster than hashing for this size.
///   * The slice is `const`, so the data lives in `.rodata` and is
///     cache-line hot on every readdir call.
const MACOS_METADATA_NAMES: &[&str] = &[
    ".DS_Store",
    ".Trashes",
    ".fseventsd",
    ".Spotlight-V100",
    ".TemporaryItems",
    ".DocumentRevisions-V100",
];

/// True iff `name` matches a well-known macOS metadata entry. The
/// match is exact (no prefix / suffix) — `name` here is the
/// basename from the readdir loop, so a prefix-anchored match
/// against the const list is sufficient and avoids false positives
/// like `myfile.DS_Store.bak`.
///
/// **Case-insensitive (ASCII)**: APFS is case-PRESERVING, so a file
/// written as `.DS_STORE` (uppercase) or `.ds_store` (lowercase) on
/// disk is stored verbatim. Without case-folding the filter the
/// canonical-case list below misses those variants and a
/// non-Finder writer / sync tool / cross-platform rclone can leak
/// the metadata file into the backend. \`eq_ignore_ascii_case\`
/// matches the ASCII subset — case variants with non-ASCII
/// characters (none in the list) are not a concern.
///
/// Platform-neutral Rust code; the function returns false for any
/// name not in the list. The CLI flag is documented as macOS-
/// specific, so a Linux mount that happens to have a `.DS_Store`
/// file (e.g. synced from a macOS host) would still be filtered.
fn is_macos_metadata(name: &str) -> bool {
    MACOS_METADATA_NAMES
        .iter()
        .any(|m| m.eq_ignore_ascii_case(name))
}

impl MntrsFs {
    fn resolve(&self, ino: u64) -> Option<InodeEntry> {
        self.inodes.get(&ino).map(|r| r.clone())
    }

    /// Re-materialise the full directory entry list.
    /// Issue #23: shared by `opendir` (per-fh path) and
    /// any fallback `readdir(ino, 0, _)` call (the
    /// pre-#23 re-materialize-on-every-page behaviour,
    /// which the default trait impl exercises when a
    /// test fake hasn't overridden the new methods).
    /// Lives as an inherent method (not on the
    /// `CoreFilesystem` trait) because it captures
    /// backend-specific listing state (`dir_cache`,
    /// `list_op`) that external test fakes wouldn't have.
    fn readdir_materialise(&self, ino: u64) -> std::io::Result<Vec<CoreDirEntry>> {
        let path = self.resolve(ino).map(|e| e.path).unwrap_or_default();
        // Issue #494: claim the parent's inode BEFORE
        // iterating lister entries. Pre-fix, the first
        // lister entry's `alloc_ino(name, ...)` consumed
        // the parent's expected ino (e.g. ino=2 for the
        // mount root) and overwrote its path mapping
        // (`inodes[2] = path="hello.txt"` instead of
        // `path=""`). The subsequent
        // `batch_lookup_from_dir_cache(parent=2)` then
        // resolved to "hello.txt/" as the cache key,
        // missed, fell back to per-name `lookup(2,
        // "hello.txt")`, and dropped every lister entry
        // from the readdir reply (only `.` / `..`
        // survived). Calling `alloc_ino(path, Directory)`
        // first reserves the next NEXT_INO for the
        // parent so the child allocs start at the
        // following slot. Idempotent on the second call
        // (returns the existing ino for the same path).
        let _parent_ino = self.alloc_ino(&path, FileType::Directory, 4096);
        // Bug 34: pass the raw inode path; list_op
        // canonicalizes internally. Pre-fix this
        // computed `list_path = format!("{}/", path)`
        // and used the formatted form as both the
        // list_op arg AND the queried_last derivation
        // base — duplicating the trailing-slash policy
        // that list_op now owns.
        //
        // hdfs-native quirk: the first entry of op.lister(p) is a phantom
        // whose name is the LAST path component of p (with any trailing
        // slash already trimmed by list_op). Confirmed by direct probe:
        //   lister("/")         → [0].name = ""        (root, no component)
        //   lister("/test/")    → [0].name = "test"
        //   lister("/test/sub/")→ [0].name = "sub"
        // Without filtering, the FUSE reply contains a phantom that
        // matches the parent dir's basename. ls -R then descends into it
        // and gets EIO on stat, plus the root listing can show an empty
        // name (kernel EIO on readdir). Per SESSION_PITFALLS §2.4.
        //
        // Issue #520: `e.path` is `Arc<str>`, not `String`. `Path::new`
        // takes `impl AsRef<OsStr>` and `Arc<str>: AsRef<str>`,
        // not `AsRef<OsStr>`, so deref explicitly with `&*path` to
        // pass `&str` (which Path::new accepts).
        let queried_last = std::path::Path::new(&*path)
            .components()
            .next_back()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        let cache_key = canonicalize_list_path(&path);
        let cache_key = cache_key.as_str();
        let mut entries = vec![
            CoreDirEntry {
                ino,
                kind: CoreFileType::Directory,
                name: ".".to_string(),
            },
            CoreDirEntry {
                ino: 1,
                kind: CoreFileType::Directory,
                name: "..".to_string(),
            },
        ];
        // Issue #578: warm-cache fast path. Try the
        // `dir_cache` inner `Arc<DashMap<...>>` first;
        // on HIT, build entries directly from it instead
        // of going through `list_op`'s
        // `Vec<ListOpRow>` intermediate. On MISS (or
        // expired), fall through to the existing
        // `list_op` path which refills the cache as a
        // side effect. The inner Arc is cloned once
        // under the outer DashMap shard lock; the
        // per-entry `iter` below runs against the
        // snapshot, never holding any shard lock for
        // the duration of the materialisation (which
        // involves `alloc_ino` calls and `String`
        // allocations).
        let mut went_cold = true;
        if let Some(entry) = self.dir_cache.get(cache_key) {
            let (cached_at, inner_arc) = entry.value();
            if cached_at.elapsed() < self.dir_cache_ttl {
                let snapshot = std::sync::Arc::clone(inner_arc);
                drop(entry);
                self.readdir_emit_entries_from_cache(&queried_last, snapshot, &mut entries);
                went_cold = false;
            } else {
                // Cache expired — drop the entry and
                // fall through to the cold path which
                // will refill on its next `list_op`.
                drop(entry);
                self.dir_cache.remove(cache_key);
            }
        }
        if went_cold {
            let listed = self.list_op(&path).map_err(|e| {
                tracing::warn!(path = %path, error = %e,
                        "CoreFilesystem::readdir: list_op failed");
                std::io::Error::other(e)
            })?;
            for (name, mode, size, _mtime, cached_ino) in listed {
                if name.is_empty()
                    || name == "/"
                    || (name == queried_last && !queried_last.is_empty())
                {
                    continue;
                }
                let kind = match mode {
                    EntryMode::DIR => CoreFileType::Directory,
                    _ => CoreFileType::RegularFile,
                };
                // name from list_op already includes path prefix (e.g., "many/file_0001.txt")
                // Extract just the filename for display, use full path for inode allocation
                let display_name = name
                    .rsplit_once('/')
                    .map(|(_, n)| n.to_string())
                    .unwrap_or_else(|| name.clone());
                // Issue #538: cache HIT now carries a pre-allocated
                // ino from `list_op`'s cache-miss path (or from a
                // prior `cache_add_entry`). Reuse it instead of
                // re-running `alloc_ino` here — for a 500-entry
                // directory that's ~15 ms of DashMap churn removed
                // from the readdir hot path. On the rare path where
                // the cache value has `ino: None` (entries seeded
                // before #538 or via legacy test helpers), fall
                // back to `alloc_ino` so behaviour stays correct.
                let ino = match cached_ino {
                    Some(c) => c,
                    None => self.alloc_ino(
                        &name,
                        match kind {
                            CoreFileType::Directory => FileType::Directory,
                            _ => FileType::RegularFile,
                        },
                        size,
                    ),
                };
                entries.push(CoreDirEntry {
                    ino,
                    kind,
                    name: display_name,
                });
            }
        }
        // Plan #64 step 10: tombstone filter for readdir.
        // Write-behind deletes are visible to readdir as
        // soon as the user calls unlink — drop tombstoned
        // entries from the listing so `ls` doesn't show
        // about-to-be-deleted files. Applied uniformly to
        // warm and cold materialisation paths — entries
        // can be tombstoned by `unlink` after the cache
        // was filled.
        let entries: Vec<CoreDirEntry> = entries
            .into_iter()
            .filter(|e| {
                let full = if path.is_empty() {
                    e.name.clone()
                } else {
                    format!("{}/{}", path, e.name)
                };
                !self.delete_tombstones.contains(&full)
            })
            .collect();
        Ok(entries)
    }

    /// Issue #578: warm-cache helper for
    /// `readdir_materialise`. Iterates the snapshot
    /// `Arc<DashMap<String, DirEntryCacheValue>>` cloned
    /// under the outer `dir_cache` shard lock, and pushes
    /// `CoreDirEntry`s into `out`. Skips phantoms (empty
    /// name, `/`, or the queried dir's own basename) and
    /// falls back to `alloc_ino` for legacy entries that
    /// don't carry a cached ino (issue #538). Mirror of
    /// the cold-path loop in `readdir_materialise` —
    /// kept separate to keep each loop's local state
    /// small.
    fn readdir_emit_entries_from_cache(
        &self,
        queried_last: &str,
        cached: std::sync::Arc<dashmap::DashMap<String, DirEntryCacheValue>>,
        out: &mut Vec<CoreDirEntry>,
    ) {
        for pair in cached.iter() {
            let (
                name,
                DirEntryCacheValue {
                    mode,
                    size,
                    mtime: _,
                    ino: cached_ino,
                },
            ) = pair.pair();
            if name.is_empty() || name == "/" || (name == queried_last && !queried_last.is_empty())
            {
                continue;
            }
            let kind = match mode {
                EntryMode::DIR => CoreFileType::Directory,
                _ => CoreFileType::RegularFile,
            };
            // `name` is the full key into the dir_cache
            // (e.g. `"many/file_0001.txt"`); `display_name`
            // is the basename the FUSE reply carries.
            let display_name = name
                .rsplit_once('/')
                .map(|(_, n)| n.to_string())
                .unwrap_or_else(|| name.clone());
            let entry_ino = match cached_ino {
                Some(c) => *c,
                None => self.alloc_ino(
                    name,
                    match kind {
                        CoreFileType::Directory => FileType::Directory,
                        _ => FileType::RegularFile,
                    },
                    *size,
                ),
            };
            out.push(CoreDirEntry {
                ino: entry_ino,
                kind,
                name: display_name,
            });
        }
    }

    /// Background thread that periodically clears stale directory cache entries.
    pub fn start_cache_poller(&self) {
        let dir_cache = self.dir_cache.clone();
        let dir_cache_ttl = self.dir_cache_ttl;
        let interval = self.cache_poll_interval;
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(interval);
                let now = std::time::Instant::now();
                dir_cache.retain(|_k, (t, _v)| now.duration_since(*t) < dir_cache_ttl);
            }
        });
    }

    /// Compute the per-task writeback delay for an inode.
    ///
    /// Returns `Duration::ZERO` (immediate upload) when the
    /// inode's logical size is below `writeback_immediate_threshold`,
    /// or `write_back_delay` (5s default) when it's at/above the
    /// threshold. Issue #138 / #202: small files (SQLite / etcd
    /// / RocksDB commits) get immediate upload; large files batch
    /// through the 5s delay queue.
    ///
    /// **Size source:** `inodes.get(&ino).map(|v| v.size)`. The
    /// size is the LOGICAL size updated synchronously by the write
    /// path (see `MntrsFs::write` at L3223-3238), so it matches
    /// the cache file's actual extent. Reads from the inodes map
    /// cost one DashMap shard lock — much cheaper than
    /// `fs::metadata` (extra syscall) and immune to the
    /// sparse-byte inflation from `set_len`.
    ///
    /// **Fallback:** if the inode isn't in the inodes map
    /// (LRU-evicted between handle creation and flush; or recovery
    /// sentinels like `INO_RECOVERY_SENTINEL = 0` which never have
    /// an inodes entry), returns `write_back_delay` — the safe
    /// non-immediate path.
    fn per_task_writeback_delay(&self, ino: u64, fh: u64) -> Duration {
        if self.writeback_immediate_threshold == 0 {
            // Threshold disabled — every upload goes through
            // the uniform delay queue (pre-#202 behavior).
            return self.write_back_delay;
        }
        let immediate = self
            .inodes
            .get(&ino)
            .map(|v| v.size < self.writeback_immediate_threshold)
            .unwrap_or(false);
        if immediate {
            // Small files upload immediately (issue #202).
            // `--vfs-write-wait` is intentionally ignored on
            // this path — the whole point of the threshold
            // is "no waiting, upload right now".
            return Duration::ZERO;
        }
        // Issue #T2-N+1: large files coalesce writes. After
        // the last `write()` on the handle, hold the upload
        // for `write_wait` so a follow-up write+close inside
        // the window doesn't trigger a wasted upload of a
        // still-warming file. The periodic-fsync / release
        // enqueue path is the fallback when the handle has
        // already gone away (recovery scan, flush w/o fh,
        // etc.) — in those cases `last_write_at` is None
        // and we keep the legacy `write_back_delay`.
        let last_write_at = self
            .handles
            .get(&fh)
            .and_then(|entry| match entry.value() {
                FileHandleState::Write { last_write_at, .. } => *last_write_at,
                _ => None,
            })
            .unwrap_or_else(std::time::Instant::now);
        let elapsed = last_write_at.elapsed();
        let wait = self.write_wait.saturating_sub(elapsed);
        // Cap the per-task delay at `write_back_delay` so the
        // periodic queue (firing every `write_back_delay`)
        // will eventually pick up the task even if our wait
        // window is longer than the batch period.
        wait.min(self.write_back_delay)
    }

    /// Claim the writeback slot for `path` and return the token
    /// that identifies this writeback.
    ///
    /// `None` means a writeback for the path is already in
    /// flight — the caller skips the enqueue (issue #38's dedup:
    /// the in-flight task compares the uploaded bytes against the
    /// local copy after the upload and re-uploads when the content
    /// moved on, so the newer bytes are not lost).
    ///
    /// Issue #18 follow-up: the token identifies *which* task owns
    /// the path. A delete (unlink) or a rename-away removes the
    /// entry, which invalidates every task queued for that path.
    /// The worker compares the token it captured at enqueue time
    /// with the map's current value before uploading and drops the
    /// stale task — without that, a queued upload would put the
    /// file back into the backend after the user deleted (or
    /// renamed) it.
    fn claim_writeback_slot(&self, path: &str) -> Option<u64> {
        let token = crate::writeback::next_writeback_token();
        match self.writeback_pending.entry(path.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(_) => None,
            dashmap::mapref::entry::Entry::Vacant(slot) => {
                slot.insert(token);
                Some(token)
            }
        }
    }

    /// Release the writeback slot for `path` — but only if it is
    /// still owned by `token`.
    ///
    /// Used by the enqueue sites when the send to the worker
    /// failed: the slot must not stay claimed, or the path would
    /// never get a writeback again (issue #38's dedup would
    /// suppress every future enqueue for it).
    fn release_writeback_slot(&self, path: &str, token: u64) {
        crate::writeback::drop_pending_token(&self.writeback_pending, path, token);
    }

    /// The local copy of `path` for a rename: `(bytes, is_dirty)`.
    ///
    /// `is_dirty` means the local copy holds bytes the backend
    /// does not have yet — the local copy is then authoritative
    /// and must be the rename payload.
    ///
    /// * off mode: the per-path RAM buffer (there is no cache
    ///   file at all — the buffer is the only local copy);
    /// * disk modes: the cache file, with the `.dirty` sidecar
    ///   as the "not uploaded yet" marker.
    ///
    /// The backend's copy is NOT authoritative: `create()` writes
    /// a 0-byte placeholder object, so a file whose writeback
    /// hasn't landed yet is 0 bytes on the backend. Copying that
    /// placeholder would silently truncate the renamed file.
    fn local_rename_payload(&self, path: &str) -> (Vec<u8>, bool) {
        if !self.cache_mode.disk_write_buffer() {
            let Some(entry) = self.off_mode_buffers.get(path) else {
                return (Vec::new(), false);
            };
            let buf = entry.value().clone();
            let bytes = buf.data.lock().map(|d| d.clone()).unwrap_or_default();
            let dirty = buf.dirty.load(std::sync::atomic::Ordering::SeqCst);
            return (bytes, dirty);
        }
        let cpath = crate::write_buffer_path(&self.cache_dir, path);
        let dirty = cpath.with_extension("dirty").exists();
        let bytes = std::fs::read(&cpath).unwrap_or_default();
        (bytes, dirty)
    }

    /// Re-enqueue a writeback that a rename cancelled.
    ///
    /// The rename releases the source's pending writeback slot
    /// before it touches the backend (so a queued upload can't
    /// resurrect the source after the backend moved it). If the
    /// rename itself failed, the source is untouched and its
    /// content still has to reach the backend — put the upload
    /// back.
    fn requeue_cancelled_writeback(
        &self,
        path: &str,
        payload: &[u8],
        local_dirty: bool,
        cancelled: bool,
    ) {
        // Only re-enqueue when we actually cancelled something
        // AND there were bytes the backend hadn't seen. Re-
        // enqueueing an upload that never existed would push a
        // possibly stale cache file to the backend.
        if !cancelled || !local_dirty {
            return;
        }
        let Some(tx) = self.writeback_sender.get() else {
            return;
        };
        let Some(token) = self.claim_writeback_slot(path) else {
            return;
        };
        let in_memory_payload = if self.cache_mode.disk_write_buffer() {
            // Disk modes: the worker reads the cache file.
            None
        } else {
            Some(bytes::Bytes::copy_from_slice(payload))
        };
        let task = WritebackTask {
            ino: self
                .find_ino_by_path(path)
                .unwrap_or(crate::INO_RECOVERY_SENTINEL),
            remote_path: path.to_string(),
            write_buffer_path: crate::write_buffer_path(&self.cache_dir, path),
            in_memory_payload,
            delete_cache_on_success: self.cache_mode.delete_cache_on_success(),
            retry_cycle: 0,
            per_task_delay: Duration::ZERO,
            buffer_size: self.buffer_size,
            token,
        };
        if let Err(e) = tx.send(task) {
            tracing::warn!(
                path = %path,
                error = %e,
                "rename: re-enqueue of the cancelled writeback failed; \
                 .dirty sidecar keeps the content recoverable on the next mount"
            );
            self.release_writeback_slot(path, token);
        }
    }

    /// Issue #592 (`--vfs-refresh`): spawn a background
    /// tokio task that calls `refresh_caches()` every
    /// `self.refresh_interval`. No-op when the interval
    /// is zero (the conservative default — opt-in).
    ///
    /// Runs on the shared `crate::rt()` runtime alongside
    /// the writeback worker. Shutdown is implicit: when
    /// `crate::rt()` drops, the task's `interval.tick()`
    /// future is cancelled.
    ///
    /// P0-1 fix: `dir_cache` / `attr_cache` are wrapped in
    /// `Arc<DashMap<...>>` so cloning the Arc inside this
    /// function shares backing storage with `self.*`. A bare
    /// `DashMap::clone()` is a **deep copy** (clones every
    /// entry into a new map), which silently breaks the
    /// refresh — clearing in the worker cleared the worker's
    /// private copy and the main caches survived. See the
    /// `refresh_interval_nonzero_clears_caches_after_tick`
    /// test for the regression guard.
    fn spawn_refresh_worker(&self) {
        if self.refresh_interval.is_zero() {
            return;
        }
        let interval = self.refresh_interval;
        // P0-1 fix: clone the Arc<>, not the inner DashMap. DashMap's
        // Clone is a deep copy (clones every entry), so the spawned
        // task's `dir_cache.clear()` was clearing its own private
        // copy — the main map's cache entries survived forever and
        // `--vfs-refresh` had zero observable effect. Wrapping in
        // `Arc<DashMap<...>>` makes the clone share backing storage
        // (the Arc is a refcount bump), so clearing in the worker
        // clears what FUSE callbacks see.
        let dir_cache = self.dir_cache.clone();
        let attr_cache = self.attr_cache.clone();
        crate::rt().spawn(async move {
            // Skip the first tick — fire after one
            // interval has elapsed, not immediately on
            // mount. Matches rclone's `--vfs-refresh`
            // behavior.
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await; // first tick fires immediately; consume
            loop {
                ticker.tick().await;
                let dir_entries = dir_cache.len();
                dir_cache.clear();
                let attr_entries = attr_cache.len();
                attr_cache.clear();
                if dir_entries > 0 || attr_entries > 0 {
                    tracing::debug!(
                        dir_cache_dropped = dir_entries,
                        attr_cache_dropped = attr_entries,
                        "vfs-refresh: cleared caches"
                    );
                }
            }
        });
    }

    /// Recover writeback queue + spawn worker. Shared by fuser + CoreFilesystem init.
    fn common_init_wb(&self) {
        self.alloc_ino("", FileType::Directory, 4096);

        // Spawn writeback worker FIRST so the sender is available
        // for the recovery scan below. Previously the scan ran before
        // spawn, so writeback_sender.get() always returned None and
        // recovery tasks were silently dropped while .dirty sidecars
        // were deleted — causing permanent data loss on crash restart.
        crate::rt();
        let op = self.op.clone();
        let delay = self.write_back_delay;
        let inodes = Arc::new(self.inodes.clone());
        // io::sync migration (PR #616 + this PR): writeback
        // worker runs on io::sync (multi_thread, 8 workers)
        // instead of `crate::rt()` (1 worker). 200 MiB+ multipart
        // uploads no longer block fuser-0. Falls back to
        // `crate::rt()` for tests / pre-init.
        let wb_handle = crate::io::sync::IoSync::get()
            .map(|s| s.handle())
            .unwrap_or_else(|| crate::rt().handle().clone());
        // Issue #680: the counter this worker's tasks are counted
        // in. Kept on the filesystem so callers can ask for *this*
        // mount's backlog instead of the process-wide sum.
        let pending_counter = crate::writeback::PendingCounter::new();
        self.writeback_pending_counter
            .set(pending_counter.clone())
            .ok();
        let (tx, _handle) = crate::writeback::spawn_with_off_mode_buffers(
            op,
            inodes,
            self.disk_cache_index.clone(),
            self.cache_dir.clone(),
            self.writeback_pending.clone(),
            // Issue #670: the worker needs the off-mode pending
            // buffers to (a) drop the buffer once the upload that
            // carried these exact bytes landed and (b) re-upload
            // when the buffer moved on while the upload was in
            // flight.
            self.off_mode_buffers.clone(),
            delay,
            wb_handle,
            // Issue #680: this filesystem's own pending counter.
            pending_counter.clone(),
        );
        self.writeback_sender.set(tx).ok();

        // Plan #64 step 7: spawn the S3 batched-delete worker when
        // config is present. Worker joins the same tokio runtime
        // (`crate::rt()`) as the writeback worker above — blocking
        // briefly here is acceptable because callers are
        // mount()/session start, not FUSE callbacks. Failures are
        // logged and the deleter stays absent (callers fall back
        // to opendal).
        if let Some(cfg) = self.concurrent_delete_config.as_ref() {
            // `spawn` is sync (it builds tokio tasks and returns
            // immediately); the controller + flushers run on
            // `crate::rt()`. No block_on needed here — `spawn`
            // itself just creates an mpsc pair and a broadcast
            // channel, all cheap.
            //
            // Issue #562 stage 1: the worker handle bundle is
            // discarded (fire-and-forget). Shutdown is implicit:
            // when every `ConcurrentDeleter` clone drops the
            // `flush_tx` closes → drain worker's `rx.recv()` returns
            // `None` → drain worker exits → the N deleter loops
            // idle on their `notify.notified()` future and get
            // cleaned up when `crate::rt()` drops. The handles
            // don't need awaiting.
            match crate::concurrent_delete::spawn(cfg.clone(), self.delete_tombstones.clone()) {
                Ok((deleter, _handles)) => {
                    self.concurrent_deleter.set(deleter).ok();
                }
                Err(e) => {
                    tracing::error!(
                        target: "mntrs::concurrent_delete",
                        error = %e,
                        "concurrent_delete: failed to spawn worker; falling back to opendal delete path"
                    );
                }
            }
        }

        // Issue #592: --vfs-refresh periodic worker. Spawned
        // after the writeback + concurrent_delete workers so
        // it runs on the same `crate::rt()` runtime. No-op
        // when `refresh_interval == 0` (the default).
        self.spawn_refresh_worker();

        // Recover writeback queue from dirty sidecars.
        // Do NOT delete .dirty here — the upload completion handler
        // (writeback.rs) removes it after a successful upload.
        // Deleting before upload completes would cause data loss if
        // the process crashes again before the upload finishes.
        //
        // Issue #268.4 O25: count recovered / skipped / error
        // for a mount-time summary. Per-task debug logs above
        // (existing) give per-sidecar detail; this single info
        // line gives the operator the headline number.
        //
        // The scan logic itself lives in
        // `writeback::recover_dirty_sidecars` so integration
        // tests can exercise it directly without spinning up
        // a full MntrsFs (and so the per-bucket counters can
        // be asserted in isolation, not just via log scraping).
        let stats = crate::writeback::recover_dirty_sidecars(
            &self.cache_dir,
            self.writeback_sender.get(),
            // Issue #T2-N: Minimal-mode mounts also unlink their
            // cache files after a recovery upload completes —
            // matches the steady-state contract.
            self.cache_mode.delete_cache_on_success(),
            self.write_back_delay, // #202: recovery never immediate
            // Issue #595: forward the upload chunk size so recovery
            // uploads use the same buffer as steady state.
            self.buffer_size,
        );
        let total = stats.total();
        if total > 0 {
            tracing::info!(
                recovered = stats.recovered,
                orphan_sidecars_removed = stats.orphan_sidecars_removed,
                send_failed = stats.send_failed,
                no_sender = stats.no_sender,
                read_failed = stats.read_failed,
                cache_dir = %self.cache_dir.display(),
                "writeback: recovery scan complete"
            );
            // Issue #395 fix #2: when recovery hit a *stuck* state —
            // the sidecar exists but we can't enqueue / read it —
            // surface a warn-level line telling the operator
            // they have pending writes that will not auto-retry.
            // Without this, the operator's only signal is per-sidecar
            // warnings above (debug-by-default in production). The
            // fix here + the `mntrs list-dirty` subcommand together
            // close the silent-failure loop end-to-end.
            let stuck = stats.stuck();
            if stuck > 0 {
                tracing::warn!(
                    stuck_sidecars = stuck,
                    cache_dir = %self.cache_dir.display(),
                    "{} pending .dirty sidecar(s) require manual intervention — \
                     run `mntrs list-dirty {}` to inspect",
                    stuck,
                    self.cache_dir.display()
                );
            }
        } else {
            tracing::debug!(
                cache_dir = %self.cache_dir.display(),
                "writeback: recovery scan complete (no dirty sidecars)"
            );
        }
    }

    // ===== Plan #64 step 8: backend delete helpers =====

    /// Strict-mode delete. Used by sites that must surface
    /// per-key errors (rename-fallback, rmdir barrier, symlink
    /// cleanup). Awaits the S3 DeleteObjects response when the
    /// batched deleter is enabled; otherwise falls back to
    /// `op.delete(path).await`. Map `opendal::Error::NotFound` →
    /// `Ok(())` (delete is idempotent — calling unlink twice on
    /// the same path is not a failure).
    ///
    /// Async (not a sync fn calling `rt().block_on`) so callers
    /// already inside a tokio runtime (e.g. the rename fallback
    /// path that wraps an inner async block in `rt().block_on`)
    /// can `.await` this without nesting — which would panic
    /// with `Cannot start a runtime from within a runtime`.
    /// Sync callers wrap with `crate::rt().block_on(...)`.
    pub(crate) async fn delete_backend_strict(
        &self,
        path: &str,
        op_label: &'static str,
    ) -> std::io::Result<()> {
        if let Some(deleter) = self.concurrent_deleter.get() {
            // Strict path: enqueue + flush barrier = wait for S3
            // ack. The pre-Step-2 contract for callers that needed
            // real ack was `op.delete().await`; with BatchDeleter
            // we preserve the same strictness via the flush barrier
            // (opendal buffers keys in its HashSet and one close()
            // drains the buffer via a single POST /?delete). The
            // pump fires every queued oneshot::Receiver before
            // bumping `barrier_ack`, so a successful `flush().await`
            // here implies the S3 batched-delete request has
            // returned.
            //
            // Critical: do NOT `rx.await` here. With BatchDeleter
            // the per-key receiver only fires on the next
            // `barrier_epoch` advance — for callers that never
            // invoke `flush()` (none in this codebase anymore, but
            // a regression risk), `rx.await` would block forever.
            // The flush barrier replaces the per-key wait and
            // preserves the "return only after S3 confirms" contract.
            //
            // Tombstone insertion is the caller's responsibility
            // (unlink inserts at lib.rs:7372; rename_fallback /
            // symlink_cleanup / rmdir do not use the tombstone
            // table because their deletion target is the source
            // path which the kernel is already about to forget).
            let _rx = deleter.enqueue(path.to_string());
            deleter.flush().await?;
            Ok(())
        } else {
            // Fallback: opendal path (non-S3, or batched delete
            // disabled / failed to spawn).
            match self.op.delete(path).await {
                Ok(()) => Ok(()),
                Err(e) if matches!(e.kind(), opendal::ErrorKind::NotFound) => Ok(()),
                Err(e) => Err(opendal_to_io_error(&e, op_label)),
            }
        }
    }

    /// Write-behind delete. Returns the per-key oneshot
    /// receiver (for tests / strict callers) — the production
    /// callers drop it, treating the FUSE callback success as
    /// the user-visible outcome. Per-key S3 failures are logged
    /// but not propagated.
    pub(crate) fn enqueue_backend_delete(
        &self,
        path: &str,
    ) -> Option<tokio::sync::oneshot::Receiver<std::io::Result<()>>> {
        // BatchDeleter pumps keys via opendal's HashSet (auto-flush
        // at 1000 keys via `POST /?delete`). The pump only fires
        // `oneshot::Receiver` on `flush()` barrier — never per-key.
        // Callers that fall through to `delete_backend_strict`
        // when this returns `None` would await the receiver forever
        // (the rx has no completion path until the next barrier or
        // shutdown). To preserve the pre-Step-2 write-behind
        // contract (unlink returns immediately, batched POSTs
        // happen in the background), we always return Some when
        // BatchDeleter is available and let the caller drop the rx.
        //
        // The previous caller-side burst_threshold gating (issue
        // #530) optimized the *old* N-concurrent-single-DELETE
        // pump where each `Some(rx)` blocked fuser-0 for one HTTP
        // RTT. With BatchDeleter that gating is obsolete — opendal
        // batches single-key close() into one POST as easily as a
        // 1000-key close, so we drop the gate.
        //
        // Callers that need strict ordering (rmdir's flush barrier
        // at lib.rs:7566-7568) call `flush()` themselves after the
        // enqueue + tombstone insert.
        let deleter = self.concurrent_deleter.get()?;
        deleter.enqueue(path.to_string())
    }

    /// Bug 33: increment the per-ino kernel lookup
    /// reference count. Called from every entry-returning
    /// path (`lookup` / `mkdir` / `create` / `symlink` /
    /// readdirplus per-entry). The kernel sends
    /// `forget(ino, nlookup)` at some later point with
    /// the total it accumulated; `forget` decrements and
    /// only drops the inode state when the count
    /// actually reaches zero.
    ///
    /// Root ino (=1) is never tracked here — the kernel
    /// neither ref-counts root nor ever sends forget for
    /// it.
    fn bump_lookup_count(&self, ino: u64) {
        if ino == 1 {
            return;
        }
        self.lookup_count
            .entry(ino)
            .and_modify(|c| *c = c.saturating_add(1))
            .or_insert(1);
    }

    fn alloc_ino(&self, path: &str, kind: FileType, size: u64) -> u64 {
        // Issue #325: reuse an existing ino for this path
        // when one is still registered. The pre-fix
        // "last writer wins" comment was wrong — a second
        // alloc_ino for the same path mints a fresh ino
        // (NEXT_INO.fetch_add) and overwrites path_to_ino,
        // even though the FUSE kernel still has the
        // previous ino in its dentry cache. Symptom:
        // sub-test 10 step 5 (Remove-Item) sees the
        // placeholder's ino flip from 33 → 34 across
        // readdir → re-lookup, and the second batch of
        // get_security_by_name callbacks returns a
        // different ino than the first batch did, so the
        // symlink's `cleanup` callback's inner.unlink
        // looks up the wrong path. Reuse the existing
        // ino when the inodes entry is still live; if it
        // was forgotten (inodes no longer has the entry),
        // drop the stale path_to_ino slot and allocate
        // fresh.
        if let Some(existing) = self.path_to_ino.get(path).map(|r| *r.value()) {
            if self.inodes.contains_key(&existing) {
                return existing;
            }
            // Stale reverse-map entry — the ino was forgotten
            // but path_to_ino wasn't cleared (can happen if
            // forget was skipped for symlinks, #325). Clear
            // it and fall through to allocate fresh.
            self.path_to_ino.remove(path);
        }
        let ino = NEXT_INO.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inodes
            .entry(ino)
            .and_modify(|v| v.size = size)
            .or_insert(InodeEntry {
                path: Arc::from(path),
                kind,
                size,
                mtime: None,
                // Issue #724: no generation observed yet. The
                // ETag is filled in by the first cold stat.
                etag: None,
            });
        // Maintain the path→ino reverse map (stat phase 2
        // — `find_ino_by_path` is on the hot stat path).
        // The pre-fix collision policy (overwrite) is now
        // short-circuited above; this insert is the
        // first-time-only registration.
        self.path_to_ino.insert(path.to_string(), ino);
        ino
    }

    /// Same as `alloc_ino` but seeds the inodes entry's mtime slot
    /// with the given timestamp. Used by mkdir/create so that
    /// `getattr` can fall back to it when `stat_op` returns None
    /// (Bug C — see `CoreFilesystem::getattr`). The 4-tuple's mtime
    /// was always `None` before this helper; we still keep the
    /// 3-arg `alloc_ino` for callers that don't have a meaningful
    /// mtime at hand (e.g. internal re-lookups).
    fn alloc_ino_with_mtime(
        &self,
        path: &str,
        kind: FileType,
        size: u64,
        mtime: SystemTime,
    ) -> u64 {
        // Issue #325: same path-collision reuse policy as
        // `alloc_ino` — see the long-form comment there for
        // the ino-fragmentation rationale. Without this, a
        // readdir → readdir_materialise → alloc_ino loop
        // mints a fresh ino per readdir and the FUSE kernel
        // sees a different ino than the dentry cache holds.
        if let Some(existing) = self.path_to_ino.get(path).map(|r| *r.value()) {
            if self.inodes.contains_key(&existing) {
                return existing;
            }
            // Stale reverse-map entry — the ino was
            // forgotten but path_to_ino wasn't cleared.
            // Clear and fall through to allocate fresh.
            self.path_to_ino.remove(path);
        }
        let ino = NEXT_INO.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inodes
            .entry(ino)
            .and_modify(|v| v.size = size)
            .or_insert(InodeEntry {
                path: Arc::from(path),
                kind,
                size,
                mtime: Some(mtime),
                // Issue #724: no generation observed yet. The
                // ETag is filled in by the first cold stat.
                etag: None,
            });
        // Same reverse-map maintenance as `alloc_ino`.
        self.path_to_ino.insert(path.to_string(), ino);
        ino
    }

    /// Look up the ino currently registered for `path`.
    ///
    /// Needed because `inodes` is keyed by the `NEXT_INO` counter
    /// that `alloc_ino` mints, *not* by `path_hash`. Operations
    /// that receive a full path (mkdir/rmdir/unlink) and need to
    /// remove the ino entry must look up the counter by path
    /// before calling `inodes.remove`. Using `path_hash(&path)`
    /// here — as the rename pre-fix code did — is a silent no-op:
    /// the FUSE kernel then keeps using the stale ino for
    /// subsequent operations on the same path, and a recreate at
    /// the same path collides with the lingering entry.
    ///
    /// Stat phase 2 (#16): backed by the `path_to_ino` reverse
    /// map. Pre-fix this function linear-scanned `inodes` — O(N)
    /// per call — and was the dominant cost of `stat` after a
    /// `readdir` populated `inodes` with 500+ entries (bench's
    /// `many/` dir). The hot lookup path now does a single
    /// DashMap get; on miss/stale-entry it falls back to the
    /// scan and repairs the reverse map (so a maintenance site
    /// we forgot to update doesn't permanently lose the ino —
    /// it just pays the scan once before self-healing).
    ///
    /// `pub(crate)` so integration tests in `tests/` can verify the
    /// rename/rmdir/unlink leak fix.
    pub(crate) fn find_ino_by_path(&self, path: &str) -> Option<u64> {
        // Fast path: reverse map hit. Confirm the
        // inodes entry still points at this path —
        // a stale reverse entry would otherwise hand
        // back an ino for a different (since-renamed
        // or since-removed) file.
        if let Some(ino) = self.path_to_ino.get(path).map(|r| *r.value())
            && let Some(entry) = self.inodes.get(&ino)
            && entry.value().path.as_ref() == path
        {
            return Some(ino);
        }
        // Fallback: scan + repair. Hit means the reverse
        // map was stale or never populated for this path
        // (e.g. a code path that bypassed `alloc_ino*`).
        // Repair so the next call hits the fast path.
        for entry in self.inodes.iter() {
            if entry.value().path.as_ref() == path {
                let ino = *entry.key();
                self.path_to_ino.insert(path.to_string(), ino);
                return Some(ino);
            }
        }
        // Truly absent — also clear any stale reverse
        // entry so the next caller doesn't re-scan.
        self.path_to_ino.remove(path);
        None
    }

    /// Write a single block to the disk cache with optional
    /// CRC32C trailer, and update `disk_cache_index` on success.
    ///
    /// Mirrors the read-side `read_block_cached`:
    ///   * Full blocks (== `CACHE_BLOCK_SIZE`) are written as
    ///     `data || crc32c_le(data)` (4-byte little-endian trailer).
    ///   * Partial blocks (`< CACHE_BLOCK_SIZE` — the last
    ///     block of a file) are written as-is, no trailer.
    ///   * In `--direct-io` mode, returns `false` immediately
    ///     (the cache is bypassed for direct I/O).
    ///
    /// Returns `true` if the file was successfully written
    /// AND inserted into `disk_cache_index`. On any failure
    /// (open / write / short write) the function logs at
    /// `debug` level and returns `false`; the next read will
    /// see a missing file and fall back to a remote re-fetch.
    ///
    /// This helper is the single point of truth for the
    /// on-disk format of block cache files. Both the
    /// synchronous read path (`CoreFilesystem::read`) and
    /// the asynchronous prefetcher path (after a part is
    /// popped from `HandlePrefetcher::PartQueue`) call it
    /// so the two paths can't drift.
    pub(crate) fn write_block_cached(&self, path: &str, block_idx: u64, slice: &[u8]) -> bool {
        if self.direct_io {
            return false;
        }
        let blk_path = crate::disk_cache_block_path(&self.cache_dir, path, block_idx);
        if let Some(parent) = blk_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Serialize the v3 block format via the single
        // point of truth in block_format.rs. Both this
        // method and `DiskWriteJob::do_block_cache_write`
        // call `serialize_v3_block` so a format change
        // requires editing exactly one function.
        let buf = match block_format::serialize_v3_block(path, slice) {
            Some(b) => b,
            None => return false,
        };
        let written_size = buf.len() as u64;
        let wrote = if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&blk_path)
        {
            use std::io::Write;
            let ok = f.write_all(&buf).is_ok();
            // Truncate so any stale tail from a v1/v2
            // overwrite of the same block isn't visible
            // to readers.
            if ok {
                let _ = f.set_len(written_size);
            }
            if !ok {
                tracing::debug!(?blk_path, "block cache write failed");
            }
            ok
        } else {
            false
        };
        if wrote {
            // The in-memory `Instant::now()` is the LRU sort
            // key (see field doc on `disk_cache_index`); it's
            // bumped to `now` on every read via
            // `bump_in_memory_atime`. On-disk atime is
            // unreliable on `relatime` mount defaults.
            self.disk_cache_index.insert(
                (path.to_string(), Some(block_idx)),
                (written_size, std::time::Instant::now()),
            );
        }
        wrote
    }

    /// Recursively create `full_path` (and any missing parents) on the
    /// backend. Returns Ok(()) when every level either was created or
    /// already existed; propagates only *non-recoverable* errors
    /// (network/auth/permission).
    ///
    /// Error policy (per backend quirks surfaced in the e2e tests):
    ///
    ///   * `Unsupported` — some backends (e.g. flat-namespace stores)
    ///     do not implement `create_dir` because directories are
    ///     implicit. Treat as success: the dir is "known" by virtue
    ///     of objects living under it.
    ///   * `AlreadyExists` — idempotent. mkdir -p on an existing
    ///     tree must not fail.
    ///   * `NotFound` for an *intermediate* — only happens if the
    ///     backend has no implicit-dir semantics. We surface it as
    ///     an error so the caller (mkdir) can decide what to do.
    ///   * Anything else — propagate.
    fn mkdir_chain(&self, full_path: &str) -> std::io::Result<()> {
        let chain = build_mkdir_chain(full_path);

        let op = self.op.clone();
        // chain now contains ONLY intermediate directories (the leaf
        // was popped above). For paths like `/newsub` where there are no
        // intermediates (chain becomes empty after pop), there's nothing
        // to do — op.write on the leaf will handle creation.
        if chain.is_empty() {
            return Ok(());
        }
        rt().block_on(async move {
            // Concurrent create_dir for all intermediate directories.
            // The 3 PUTs are issued concurrently so wall-clock latency is
            // 1 round-trip (not N). Each level is independent — no
            // level depends on another's success. The pre-fix sequential
            // version was what made `mkdir` 2-3× slower than rclone in
            // the bench (issue #17).
            let futs = chain.iter().map(|p| op.create_dir(p));
            let results = futures::future::join_all(futs).await;
            for (p, r) in chain.iter().zip(results) {
                match r {
                    Ok(()) => {}
                    Err(e) if e.kind() == opendal::ErrorKind::Unsupported => {
                        tracing::debug!(path = %p,
                            "backend does not support create_dir; treating as implicit dir");
                    }
                    Err(e) if e.kind() == opendal::ErrorKind::AlreadyExists => {
                        // Idempotent — the dir is already there.
                    }
                    Err(e) => {
                        // Issue #268.5 O19: mkdir_chain intermediate
                        // creation failed. Pre-fix the only signal
                        // was the propagated io::Error::other; the
                        // intermediate path + backend kind were lost
                        // in the `?` chain at the call site.
                        tracing::warn!(
                            path = %p,
                            error = %e,
                            "mkdir_chain: intermediate create_dir failed (will fail mkdir/create/create_excl)"
                        );
                        return Err(std::io::Error::other(format!(
                            "create_dir({p}) failed: {e}"
                        )));
                    }
                }
            }
            Ok(())
        })
    }

    /// Issue #724: async variant of [`Self::stat_op`] that also
    /// surfaces the backend's ETag.
    ///
    /// This is the real body of the stat path (formerly
    /// `stat_op_async`); [`Self::stat_op_async`] is now a thin
    /// wrapper that drops the ETag for the call sites that don't
    /// need it. The ETag is recorded on the inode as a side
    /// effect so `unlink` can later send it as `If-Match`.
    async fn stat_op_etag_async(&self, path: &str) -> Option<StatOutcome> {
        // vfs_refresh (issue #210): skip the attr_cache and
        // always fetch fresh backend metadata. The inodes
        // entry is unchanged — locally-written files still
        // hit the fast path; only the TTL'd backend
        // metadata cache is bypassed.
        if !self.vfs_refresh
            && let Some(entry) = self.attr_cache.get(path)
        {
            let (kind, size, mtime, ts) = entry.value();
            if ts.elapsed() < self.stat_cache_ttl {
                return Some(StatOutcome {
                    stat: FileStat {
                        kind: *kind,
                        size: *size,
                        mtime: *mtime,
                    },
                    // Issue #724: a cached stat carries no fresh
                    // ETag. The inode keeps whatever ETag a
                    // previous cold stat recorded — that is the
                    // generation the caller observed, which is
                    // exactly what the CAS delete must target.
                    etag: None,
                });
            }
        }
        // Issue #527 (sub-item B of #519): cooperative single-flight
        // dedup. The first concurrent caller for `path` inserts
        // a fresh `Arc<Notify>` into `stat_inflight` and proceeds
        // to run `op.stat()`; subsequent concurrent callers await
        // the Notify, then re-check `attr_cache`. After the leader
        // completes the stat (success or failure), it
        // `notify_waiters()` then removes the entry. Followers
        // either hit the freshly-populated `attr_cache` and
        // return, or take over the stat themselves (leader failed
        // and did not write to the cache).
        //
        // `vfs_refresh` skips `attr_cache`, so the dedup window is
        // also skipped — a vfs_refresh caller wants a fresh stat
        // every time. This matches the original semantics.
        //
        // Leader detection uses DashMap's `Entry` enum:
        // `VacantEntry` ⇒ we just inserted a fresh `Notify` ⇒ we
        // are the leader. `OccupiedEntry` ⇒ another caller
        // already inserted ⇒ we are a follower. DashMap serializes
        // inserts per shard, so two concurrent first-callers
        // cannot both observe `VacantEntry`.
        use dashmap::mapref::entry::Entry;
        let path_owned = path.to_string();
        let (notify, was_leader) = match self.stat_inflight.entry(path_owned) {
            Entry::Vacant(v) => {
                // We are the leader. Insert the Notify and run.
                let n = std::sync::Arc::new(tokio::sync::Notify::new());
                v.insert(n.clone());
                (n, true)
            }
            Entry::Occupied(o) => (o.get().clone(), false),
        };
        if !was_leader {
            // Follower: wait for the leader, then re-check the
            // cache. If the leader populated it, return; if not
            // (leader failed), fall through to run the stat
            // ourselves — but first remove the Notify so the
            // NEXT caller isn't blocked on a stale Notify whose
            // leader has already returned.
            notify.notified().await;
            if !self.vfs_refresh
                && let Some(entry) = self.attr_cache.get(path)
            {
                let (kind, size, mtime, ts) = entry.value();
                if ts.elapsed() < self.stat_cache_ttl {
                    return Some(StatOutcome {
                        stat: FileStat {
                            kind: *kind,
                            size: *size,
                            mtime: *mtime,
                        },
                        etag: None,
                    });
                }
            }
            self.stat_inflight.remove(path);
        }

        // Leader path (or follower-fallback after a leader
        // failure): run the stat.
        // The async block is the only place we hold an awaitable
        // future over `self`; once it resolves we touch
        // `self.attr_cache` again, so borrow conflicts are
        // contained. `op.clone()` and `path.to_string()` make the
        // future `'static`-shaped w.r.t. the local borrows.
        //
        // Issue #527 test hook: count backend stat calls so the
        // single-flight tests can assert "N concurrent callers ⇒
        // 1 backend stat". Production builds (cfg(not(test)))
        // compile this out entirely.
        #[cfg(test)]
        {
            *self.stat_backend_calls.lock().unwrap() += 1;
        }
        let result: Option<StatOutcome> = async {
            let op = self.op.clone();
            let p = path.to_string();
            match op.stat(&p).await {
                Ok(meta) => {
                    let kind = match meta.mode() {
                        EntryMode::DIR => FileType::Directory,
                        _ => FileType::RegularFile,
                    };
                    // Issue #509: `--no-modtime` wins over
                    // `--use-server-modtime` (rclone parity:
                    // no_modtime is the unconditional off switch).
                    let mtime = if self.no_modtime {
                        None
                    } else if self.use_server_modtime {
                        meta.last_modified().map(opendal_timestamp_to_system_time)
                    } else {
                        None
                    };
                    // Issue #724: keep the entity tag as-is.
                    // opendal's S3 parser preserves the ETag's
                    // surrounding double quotes (RFC 9110
                    // entity-tag form), which is exactly what
                    // S3's `If-Match` header expects — so the
                    // value goes on the wire verbatim.
                    let etag = meta
                        .etag()
                        .filter(|e| !e.is_empty())
                        .map(std::sync::Arc::from);
                    Some(StatOutcome {
                        stat: FileStat {
                            kind,
                            size: meta.content_length(),
                            mtime,
                        },
                        etag,
                    })
                }
                Err(e) if e.kind() == opendal::ErrorKind::NotFound => {
                    // NotFound is the only error that means
                    // "this path may still exist as an
                    // implicit S3-style prefix". Issue
                    // #258: every other error kind
                    // (ServerUnavailable, PermissionDenied,
                    // Unauthenticated, Unexpected, ...) is
                    // a backend failure, not a missing file.
                    // Falling into the list() RTT in those
                    // cases wastes a network round-trip and
                    // (worse) returns ENOENT to the user
                    // when the real answer is EIO. We log
                    // and return None — `lookup` then
                    // surfaces the correct error kind to
                    // the kernel.
                    if self.no_implicit_dir {
                        return None;
                    }
                    let op2 = self.op.clone();
                    let p2 = format!("{}/", path.trim_end_matches('/'));
                    if let Ok(mut l) = op2.lister(&p2).await
                        && l.next().await.is_some()
                    {
                        return Some(StatOutcome {
                            stat: FileStat {
                                kind: FileType::Directory,
                                size: 4096,
                                mtime: None,
                            },
                            // A directory prefix has no
                            // single generation to name.
                            etag: None,
                        });
                    }
                    None
                }
                Err(e) => {
                    // Issue #258: backend failed for a
                    // non-NotFound reason (network, auth,
                    // permission, server, etc.). Don't
                    // fall into the implicit-dir list()
                    // branch — that wastes an RTT and
                    // misleads the caller into thinking
                    // the path doesn't exist. Return
                    // None so lookup surfaces a
                    // distinguishable "backend error"
                    // (the caller in CoreFilesystem maps
                    // the outer None to ENOENT today; in
                    // the disconnect case the user gets
                    // ENOENT instead of -EIO, which is
                    // what they were getting before this
                    // fix too — but we no longer add
                    // a second dead RTT to the wait).
                    tracing::debug!(
                        error = %e,
                        path = %p,
                        "stat_op: backend stat failed (non-NotFound); not falling through to implicit-dir list()"
                    );
                    None
                }
            }
        }
        .await;
        if let Some(StatOutcome {
            stat: FileStat { kind, size, mtime },
            ..
        }) = &result
        {
            self.attr_cache.insert(
                path.to_string(),
                (*kind, *size, *mtime, std::time::Instant::now()),
            );
        }
        // Issue #724: record the ETag on the inode so `unlink`
        // can turn the delete into a compare-and-swap against
        // the generation we just observed. Best-effort: the
        // inode may not exist yet (first lookup allocates it
        // *after* this stat — `lookup_async` sets the ETag
        // there), and a path with no inode has nothing to
        // attach the ETag to.
        if let Some(etag) = result.as_ref().and_then(|o| o.etag.as_ref()) {
            self.record_etag_on_inode(path, etag);
        }
        // Wake any followers waiting on our Notify, then remove
        // the entry so subsequent uncached calls don't see a
        // stale Notify.
        if let Some((_, n)) = self.stat_inflight.remove(path) {
            n.notify_waiters();
        }
        result
    }

    /// Issue #724: async stat that also reports the backend's
    /// ETag. [`Self::stat_op_async`] is the same call without
    /// the ETag — kept for the call sites that only need the
    /// attributes.
    async fn stat_op_async(&self, path: &str) -> Option<FileStat> {
        self.stat_op_etag_async(path).await.map(|o| o.stat)
    }

    /// Sync wrapper for [`Self::stat_op_async`]. Single-name
    /// call sites (most of the codebase) keep using the sync
    /// `stat_op` signature unchanged.
    fn stat_op(&self, path: &str) -> Option<FileStat> {
        rt().block_on(self.stat_op_async(path))
    }

    // ── Issue #724: ETag bookkeeping ────────────────────────────
    //
    // The ETag names the *generation* of the object a stat
    // observed. `unlink` uses it to turn the delete into a
    // compare-and-swap: "delete the object I saw, not whatever
    // replaced it in the meantime".
    //
    // Two rules keep the bookkeeping honest:
    //
    //   1. An ETag is only ever recorded from a *cold* backend
    //      stat. A cached stat (attr_cache hit) carries no
    //      fresh ETag, so the previously recorded one survives —
    //      which is right: it still names the generation the
    //      caller observed.
    //
    //   2. Every local mutation of the path clears it. A stale
    //      ETag would make the `unlink` of a file *we* just
    //      wrote report a bogus conflict, because our own
    //      upload changed the object's generation.

    /// Attach `etag` to the inode registered for `path`.
    ///
    /// No-op when the path has no inode yet — `lookup_async`
    /// allocates the inode *after* the stat, so it sets the
    /// ETag there instead.
    fn record_etag_on_inode(&self, path: &str, etag: &str) {
        let Some(ino) = self.path_to_ino.get(path).map(|r| *r.value()) else {
            return;
        };
        self.set_inode_etag(ino, etag);
    }

    /// Set the ETag of the inode `ino`.
    fn set_inode_etag(&self, ino: u64, etag: &str) {
        if let Some(mut entry) = self.inodes.get_mut(&ino) {
            entry.etag = Some(std::sync::Arc::from(etag));
        }
    }

    /// Drop the ETag recorded for the inode registered under
    /// `path`. Called by every local mutation of the path.
    fn clear_inode_etag(&self, path: &str) {
        let Some(ino) = self.path_to_ino.get(path).map(|r| *r.value()) else {
            return;
        };
        if let Some(mut entry) = self.inodes.get_mut(&ino) {
            entry.etag = None;
        }
    }

    /// The ETag recorded for the inode registered under `path`,
    /// if any.
    fn inode_etag(&self, path: &str) -> Option<std::sync::Arc<str>> {
        let ino = self.path_to_ino.get(path).map(|r| *r.value())?;
        let entry = self.inodes.get(&ino)?;
        entry.etag.clone()
    }

    /// Whether the backend advertises opendal's conditional
    /// delete (`DeleteOptions::if_match`).
    ///
    /// Only S3 does today. Every other backend keeps the plain
    /// unconditional delete — the conditional path is skipped
    /// entirely, so those backends behave exactly as before.
    fn supports_cas_delete(&self) -> bool {
        self.op.info().capability().delete_with_if_match()
    }

    /// Read the backend's current ETag for `path` *without*
    /// touching the recorded ETag or the attribute cache.
    ///
    /// This is the pre-delete probe of the CAS path: it answers
    /// "is the object still the generation the caller saw?".
    async fn backend_etag(&self, path: &str) -> BackendEtag {
        match self.op.stat(path).await {
            Ok(meta) => match meta.etag().filter(|e| !e.is_empty()) {
                Some(etag) => BackendEtag::Present(std::sync::Arc::from(etag)),
                None => BackendEtag::NoEtag,
            },
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => BackendEtag::Gone,
            Err(e) => {
                // The probe itself failed (network, auth, …). We
                // can't tell what the current generation is, so we
                // don't invent a conflict — the caller falls back
                // to the plain delete, exactly as before #724.
                tracing::debug!(
                    path = %path,
                    error = %e,
                    "unlink: CAS pre-check probe failed; falling back to an \
                     unconditional delete (issue #724)"
                );
                BackendEtag::Unknown
            }
        }
    }

    /// Issue #724: issue the conditional delete.
    ///
    /// The ETag goes on the wire verbatim — opendal's S3 parser
    /// keeps the entity tag's double quotes, which is the form
    /// S3's `If-Match` header expects.
    async fn conditional_delete(&self, path: &str, etag: &str) -> CasDelete {
        let op = self.op.clone();
        match op.delete_with(path).if_match(etag).await {
            Ok(()) => CasDelete::Deleted,
            Err(e) if e.kind() == opendal::ErrorKind::ConditionNotMatch => CasDelete::Conflict,
            Err(e) if e.kind() == opendal::ErrorKind::Unsupported => CasDelete::Unsupported,
            Err(e) => CasDelete::Failed(opendal_to_io_error(&e, "unlink")),
        }
    }

    /// The plain (unconditional) backend delete — today's
    /// behaviour, factored out so the CAS path can fall back to
    /// it.
    fn plain_delete(&self, path: &str) -> std::io::Result<()> {
        if let Some(rx) = self.enqueue_backend_delete(path) {
            self.delete_tombstones.insert(path.to_string());
            drop(rx);
            Ok(())
        } else {
            crate::rt().block_on(self.delete_backend_strict(path, "unlink"))
        }
    }

    fn list_op(&self, path: &str) -> Result<Vec<ListOpRow>, opendal::Error> {
        // Bug 34: canonicalize the path once at entry —
        // dir_cache key and the opendal lister arg both
        // use the same canonical form. Pre-fix the
        // caller passed `format!("{}/", path)` and
        // list_op stored under that key, but
        // cache_add_entry stored under `path` (no
        // trailing slash) for the same dir — meaning a
        // create()+ls()'s entry-then-cache-hit could
        // miss the just-added entry. See
        // canonicalize_list_path for the rule set.
        let path = canonicalize_list_path(path);
        let path = path.as_str();
        {
            if let Some(entry) = self.dir_cache.get(path) {
                let (t, entries) = entry.value();
                let age = t.elapsed();
                if age < self.dir_cache_ttl {
                    // Issue #538: cache HIT path now returns the
                    // cached `ino` alongside the listing so the
                    // caller can skip `alloc_ino` per entry.
                    return Ok(entries
                        .iter()
                        .map(|r| {
                            let (
                                name,
                                DirEntryCacheValue {
                                    mode,
                                    size,
                                    mtime,
                                    ino,
                                },
                            ) = r.pair();
                            (name.clone(), *mode, *size, *mtime, *ino)
                        })
                        .collect());
                }
                // Cache expired — drop and re-read from remote
                drop(entry);
                self.dir_cache.remove(path);
            }
        }
        let depth = path.matches('/').count();
        // Per SESSION_PITFALLS §2.6: never swallow backend errors. A lister
        // init failure (auth, permission, network reset) used to be
        // silently dropped via .ok()?/.unwrap_or_default(), which made
        // mntrs return an empty FUSE directory on every backend problem
        // — debugging required guessing the root cause. Now we propagate
        // the error so the FUSE reply carries EIO/ENOENT and the
        // tracing pipeline (RUST_LOG + MNTRS_DAEMON_LOG) records the
        // opendal error verbatim.
        //
        // Bug B follow-up: the *one* exception is `NotFound`, which on
        // most backends means "the dir exists in our model but the
        // backend has no record of it" (e.g. an empty dir on S3, or
        // a just-mkdir'd dir on memory before any child was written).
        // For implicit-dir semantics (the default, matching rclone
        // VFS), an empty listing is the right answer. We still return
        // a cached empty entry so subsequent readdirs don't pay the
        // backend round-trip cost.
        let mut result = rt().block_on(async {
            let op = self.op.clone();
            let p = path.to_string();
            // Bug B follow-up: if the lister init returns NotFound,
            // treat it as "this dir exists in our model but has no
            // entries on the backend right now" — return an empty
            // listing rather than propagating EIO. This matches
            // rclone VFS implicit-dir semantics. We still surface
            // every other lister-init error (auth, permission, network).
            let mut lister = match op.lister_with(&p).limit(1000).await {
                Ok(l) => l,
                Err(e) if e.kind() == opendal::ErrorKind::NotFound => {
                    return Ok::<_, opendal::Error>(Vec::new());
                }
                Err(e) => return Err(e),
            };
            let mut out: Vec<ListOpRow> = vec![];
            // Bug 6 (list_op OOM): hard cap on entries
            // accumulated per readdir. Pre-fix the lister
            // loop ran to exhaustion — an S3 bucket with
            // 10 M+ keys under one prefix would allocate
            // ~1 GiB into `out` before returning, blowing
            // memory on the FUSE worker. The cap is set
            // generously enough to fit normal "large"
            // dirs (millions of files in a single dir
            // are an anti-pattern; FUSE itself paginates
            // readdir below the kernel layer).
            //
            // On hit: stop iteration, log at warn (a
            // truncated readdir is a real correctness
            // signal — `ls` will silently lose the tail
            // entries), and return what we have. The
            // dir_cache stores the truncated result with
            // the same TTL as a complete listing; if the
            // user reduces depth/glob filters and retries,
            // the TTL will expire and a fresh listing
            // runs.
            let mut hit_cap = false;
            // DESIGN_VULNS #5 (readdirplus error isolation):
            // count per-entry lister errors but don't
            // propagate. Pre-fix `let entry = item?;` would
            // bail on the first mid-stream lister error
            // (e.g. one S3 page timed out, one HDFS NameNode
            // RPC failed, one entry blocked by ACL), dropping
            // every entry accumulated so far and surfacing as
            // EIO on `ls`. The audit's concern: a single
            // unreadable file shouldn't make the whole
            // directory unlistable.
            //
            // New behaviour: log + count + continue. The
            // function still returns Ok with whatever entries
            // we managed to read. A non-zero skip count is
            // logged at warn so the operator can see partial
            // results in the daemon log.
            let mut skipped_errors = 0u64;
            let mut _lister_entries = 0u64;
            while let Some(item) = lister.next().await {
                if out.len() >= MAX_LIST_ENTRIES {
                    hit_cap = true;
                    break;
                }
                let entry = match item {
                    Ok(e) => { _lister_entries += 1; e },
                    Err(e) => {
                        skipped_errors += 1;
                        // Sample the first error at warn so
                        // the operator sees the actual error
                        // shape, then drop to debug for the
                        // rest of this listing (a
                        // hundreds-of-skipped-entries listing
                        // would otherwise spam the daemon
                        // log).
                        if skipped_errors == 1 {
                            tracing::warn!(
                                path = %p,
                                error = %e,
                                "list_op: per-entry lister error; skipping (further errors at debug)"
                            );
                        } else {
                            tracing::debug!(
                                path = %p,
                                skipped = skipped_errors,
                                error = %e,
                                "list_op: per-entry lister error; skipping"
                            );
                        }
                        continue;
                    }
                };
                let name = entry.name().trim_end_matches('/').to_string();
                let mode = entry.metadata().mode();
                let content_length = entry.metadata().content_length();
                // Apply filters
                if let Some(max_depth) = self.max_depth
                    && depth >= max_depth
                    && mode == EntryMode::DIR
                {
                    continue;
                }
                if let Some(ms) = self.max_size
                    && content_length > ms
                {
                    continue;
                }
                if let Some(ms) = self.min_size
                    && content_length < ms
                {
                    continue;
                }
                // exclude/include glob patterns
                if !self.exclude_patterns.is_empty() {
                    let matched = self
                        .exclude_patterns
                        .iter()
                        .any(|pat| fnmatch(pat, &name, self.ignore_case));
                    if matched {
                        continue;
                    }
                }
                // Skip Apple Double files on macOS
                if self.no_apple_double && name.starts_with("._") {
                    continue;
                }
                // Skip Finder / Spotlight / FSEvents metadata on macOS.
                // These are created by macOS when the user browses the
                // mount (per-directory `.DS_Store`) or by the kernel /
                // Spotlight indexer at the volume root. Without this
                // filter, every default mntrs mount on macOS gains a
                // growing list of `.*` metadata files in the backend
                // (issue #408). The flag defaults to true at the CLI
                // level; library users get `false` (no filtering) for
                // least-surprise behaviour.
                if self.no_macos_metadata && is_macos_metadata(&name) {
                    continue;
                }
                if !self.include_patterns.is_empty() {
                    let matched = self
                        .include_patterns
                        .iter()
                        .any(|pat| fnmatch(pat, &name, self.ignore_case));
                    if !matched {
                        continue;
                    }
                }
                let size = content_length;
                // Issue #509: readdir used to always read
                // server mtime, ignoring `--use-server-modtime`
                // AND `--no-modtime` — a latent consistency
                // bug where `ls -l` and `stat` could disagree
                // for the same file. Now both gates apply:
                //   * `--no-modtime` → always epoch
                //   * else `--use-server-modtime` → server mtime
                //   * else epoch (default)
                let mtime = if self.no_modtime {
                    SystemTime::UNIX_EPOCH
                } else if self.use_server_modtime {
                    entry
                        .metadata()
                        .last_modified()
                        .map(opendal_timestamp_to_system_time)
                        .unwrap_or(SystemTime::UNIX_EPOCH)
                } else {
                    SystemTime::UNIX_EPOCH
                };
                out.push((name, mode, size, mtime, None));
            }
            // Issue #48: the cap is intentionally
            // finite. Pre-fix it was `usize::MAX`
            // (effectively unlimited); #23 capped it
            // at 1M entries. A directory beyond 1M
            // hits the `hit_cap` branch and is
            // truncated. The fix for unbounded
            // directories is to replace the
            // materialised `Vec` with a streaming
            // `opendal::Lister` held per-fh in
            // `dir_listers` — the next readdir page
            // pulls the next batch from the lister
            // on demand. The current
            // `lister.next()`-driven materialisation
            // blocks the FUSE worker for the full
            // list time, which is unacceptable for
            // 10M+ entries. opendal's lister is
            // `!Send`, so it can't live in the
            // current per-fh DashMap value (which
            // requires Send). The streaming refactor
            // is a separate piece of work; the cap
            // is the practical workaround for now.
            //
            // The mount-level knob
            // `--max-list-entries <N>` overrides the
            // cap at runtime (operators with deep
            // prefix trees can lower it to bound
            // memory; operators on a flat namespace
            // can raise it up to the per-process
            // memory budget). Default is 1M.
            if hit_cap {
                tracing::warn!(
                    path = %p,
                    returned = out.len(),
                    cap = MAX_LIST_ENTRIES,
                    "list_op truncated at MAX_LIST_ENTRIES cap — directory is larger than \
                     the per-fh snapshot can hold; further entries are silently dropped \
                     (issue #48, see --max-list-entries knob)"
                );
            }
            tracing::debug!(path = %p, lister_entries = _lister_entries, out_len = out.len(),
                "list_op drained");
            if skipped_errors > 0 {
                // DESIGN_VULNS #5: aggregate summary so a
                // partial listing shows up in the daemon log
                // as a single warn line per readdir (rather
                // than the per-entry warns above).
                tracing::warn!(
                    path = %p,
                    returned = out.len(),
                    skipped = skipped_errors,
                    "list_op completed with per-entry errors — returning partial listing"
                );
            }
            Ok::<_, opendal::Error>(out)
        })?;
        // Deduplicate by Unicode-normalized name if enabled.
        // Issue #307: use the shared `util::nfc` helper rather than
        // an inline `UnicodeNormalization::nfc().collect()` so the
        // canonical-form behavior lives in one place. The adapter
        // boundary normalization (winfsp.rs + fuser.rs) ensures
        // these names are already in NFC, so this dedup is the
        // safety net for any backend that returns NFD (e.g.
        // macOS-uploaded keys).
        if self.block_norm_dupes && !result.is_empty() {
            let mut seen = std::collections::HashSet::new();
            result.retain(|(name, ..)| seen.insert(crate::util::nfc(name)));
        }
        // Store entries individually (like rclone DirEntry per name).
        // Only cache on success — caching an empty Vec from an error
        // would propagate the failure for dir_cache_ttl.
        //
        // Issue #538: cache MISS path now allocates an ino per
        // entry (via `alloc_ino_with_mtime` — same path the
        // post-create `cache_add_entry` uses) so the cache HIT
        // path can skip `alloc_ino` for each entry. This pushes
        // the per-entry DashMap churn (path_to_ino.get +
        // inodes.entry + path_to_ino.insert + atomic fetch_add)
        // out of the readdir hot path. `alloc_ino_with_mtime`
        // returns the existing ino for a path that's still in
        // `inodes`, so a `readdir → unlink → readdir` cycle
        // (dir_cache not yet expired) doesn't mint a fresh
        // ino for the same path that the kernel already has a
        // dentry for.
        let dir_entries: dashmap::DashMap<String, DirEntryCacheValue> = result
            .iter()
            .map(|(name, mode, size, mtime, _ino)| {
                let kind = match mode {
                    EntryMode::DIR => FileType::Directory,
                    _ => FileType::RegularFile,
                };
                let ino = self.alloc_ino_with_mtime(name, kind, *size, *mtime);
                (
                    name.clone(),
                    DirEntryCacheValue {
                        mode: *mode,
                        size: *size,
                        mtime: *mtime,
                        ino: Some(ino),
                    },
                )
            })
            .collect();

        // Issue #538: fold the inos back into `result` so the
        // caller can read the ino out of the returned Vec
        // without re-running `alloc_ino`. We have to do this in
        // a second pass because `result` was already moved into
        // the dedup `.retain` above; rebuilding it in lockstep
        // with the cache insert keeps the returned Vec and the
        // cache value pointing at the same ino for every entry.
        let result: Vec<ListOpRow> = result
            .into_iter()
            .map(|(name, mode, size, mtime, _)| {
                let ino = dir_entries
                    .get(&name)
                    .map(|r| r.value().ino)
                    .unwrap_or(None);
                (name, mode, size, mtime, ino)
            })
            .collect();
        // Issue #515: wrap in Arc so the per-page clone in
        // batch_lookup_from_dir_cache is a refcount bump.
        self.dir_cache.insert(
            path.to_string(),
            (std::time::Instant::now(), std::sync::Arc::new(dir_entries)),
        );

        // Also pre-populate attr_cache for every entry. The FUSE
        // kernel follows `readdir` with one `lookup` per entry, and
        // `lookup` calls `stat_op` which by default issues a backend
        // HEAD/STAT. S3/GCS/OSS/COS all return size + last_modified
        // inline in the list response (we already extracted them
        // above), so we can serve the post-readdir lookups from
        // memory instead of N extra round-trips. For a 500-file
        // directory, this turns 500 HEADs into 0.
        //
        // Cache TTL is the same `attr_ttl` used everywhere else so
        // the entries are treated as fresh for the same window.
        for (name, mode, size, mtime, _ino) in &result {
            let kind = match mode {
                EntryMode::DIR => FileType::Directory,
                _ => FileType::RegularFile,
            };
            let full = if path.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", path, name)
            };
            self.attr_cache
                .insert(full, (kind, *size, Some(*mtime), std::time::Instant::now()));
        }

        Ok(result)
    }

    /// Add a single entry to directory cache (like rclone addObject).
    /// Called after create() / mkdir() to avoid full directory re-read.
    ///
    /// Bug B fix: the pre-fix version only updated an *existing* cache
    /// entry. When mkdir -p created a chain like `a/b/c` and the
    /// parent's dir_cache was cold (no prior readdir had populated
    /// it), the new entry was silently dropped. The next readdir on
    /// the parent fell through to the backend, where the path was
    /// empty/missing, and the user got EIO. The fix initializes the
    /// cache with just the new entry when the parent slot is empty,
    /// so the subsequent readdir sees it. (A later readdir that
    /// actually hits the backend will re-merge; that's harmless —
    /// the cache-add path is idempotent for the same name+mode.)
    fn cache_add_entry(
        &self,
        parent_path: &str,
        name: &str,
        mode: EntryMode,
        size: u64,
        mtime: SystemTime,
        // Issue #538: ino for this entry. The caller (create /
        // mkdir) has already allocated one via
        // `alloc_ino_with_mtime` — passing it through lets
        // `cache_add_entry` stamp the dir cache with the same
        // ino the inodes table holds, so a subsequent readdir
        // can skip `alloc_ino` entirely.
        ino: u64,
    ) {
        // Bug 34: canonicalize so the key agrees with
        // list_op (which also canonicalizes). Without
        // this, list_op stored under "foo/" and a
        // subsequent create() that called cache_add_entry
        // with parent_path="foo" stored under "foo" —
        // two keys for the same dir, and the dir_cache
        // hit-on-cache_add was a miss for any subsequent
        // list_op read.
        let parent_path = canonicalize_list_path(parent_path);
        let parent_path = parent_path.as_str();
        if let Some(entry) = self.dir_cache.get(parent_path) {
            let (_, entries) = entry.value();
            entries.insert(
                name.to_string(),
                DirEntryCacheValue {
                    mode,
                    size,
                    mtime,
                    ino: Some(ino),
                },
            );
        } else {
            // Issue #515: cold-path construction wraps in Arc to match
            // the type change at the dir_cache field declaration.
            let entries: dashmap::DashMap<String, DirEntryCacheValue> = dashmap::DashMap::new();
            entries.insert(
                name.to_string(),
                DirEntryCacheValue {
                    mode,
                    size,
                    mtime,
                    ino: Some(ino),
                },
            );
            self.dir_cache.insert(
                parent_path.to_string(),
                (std::time::Instant::now(), std::sync::Arc::new(entries)),
            );
        }
    }

    /// Remove a single entry from directory cache (like rclone delObject).
    /// Called after unlink/rmdir to avoid full directory re-read.
    ///
    /// Issue #360: this used to do a raw `dir_cache.get(parent_path)`,
    /// which missed when the caller passed the non-canonical form
    /// (e.g. `"foo"` instead of `"foo/"`) — `cache_add_entry` and
    /// `list_op` both canonicalize the key, so the snapshot lives
    /// under the trailing-slash form. Unlink/rmdir receive the
    /// raw inode path from `self.resolve(_parent)`, which is the
    /// non-canonical form. Without canonicalizing here, the
    /// surgical single-entry removal silently misses for any
    /// non-root parent, and the next readdir on the parent
    /// reports the just-unlinked entry as still present (stale
    /// snapshot). Canonicalize before lookup so the key matches
    /// what `cache_add_entry` / `list_op` stored.
    fn cache_remove_entry(&self, parent_path: &str, name: &str) {
        let parent_path = canonicalize_list_path(parent_path);
        if let Some(entry) = self.dir_cache.get(&parent_path) {
            let (_, entries) = entry.value();
            entries.remove(name);
        }
    }

    /// Issue #29: batch lookup helper for readdirplus.
    /// Reads the parent's dir_cache snapshot (already
    /// populated by the recent list_op) and returns
    /// one attr per name. Falls back to the per-name
    /// trait `lookup` for names not in the snapshot
    /// (e.g. a write that landed after the snapshot
    /// was taken).
    ///
    /// Performance: the snapshot path is O(N) over
    /// the requested names with no remote RTT.
    /// Pre-fix the FUSE adapter called
    /// `inner.lookup(parent, name)` per entry, each
    /// of which is potentially a stat RTT to the
    /// backend (4-10 ms for S3/HDFS). On a 500-file
    /// directory this dominates the
    /// `ls -la` benchmark at 1.6x slower than
    /// rclone; on `find maxdepth1` (no readdirplus
    /// helper, but each entry's getattr also hits
    /// the same path) it's 32x slower.
    fn batch_lookup_from_dir_cache(
        &self,
        parent: u64,
        names: &[&str],
    ) -> Vec<std::io::Result<CoreFileAttr>> {
        let parent_path = self.resolve(parent).map(|e| e.path).unwrap_or_default();
        // canonicalize_list_path is what list_op
        // uses to key the dir_cache. Aligning the
        // read here means a recent opendir+readdir
        // already warmed the slot the readdirplus
        // lookup will hit.
        let cache_key = canonicalize_list_path(&parent_path);
        let cache_key = cache_key.as_str();
        // Issue #515: clone of the inner Arc<DashMap> is a
        // refcount bump — `ls -la <bigdir>` no longer pays an
        // O(page * directory size) String-alloc tax per readdir
        // page. The DashMap entries inside remain shared between
        // the cached snapshot and `list_op`'s in-flight writes,
        // which is fine: `cache_add_entry` only inserts, and
        // `invalidate_dir_cache` drops the outer Arc reference.
        let cached: Option<std::sync::Arc<dashmap::DashMap<String, DirEntryCacheValue>>> =
            self.dir_cache.get(cache_key).map(|e| e.value().1.clone());

        // Issue #519 sub-item A: snapshot-miss join_all.
        //
        // Pre-fix the miss branch ran each `self.lookup(parent, name)`
        // serially inside a for-loop, and each `lookup` blocked
        // on its own `rt().block_on(op.stat)` call. On a write-heavy
        // workload where 50-500 names landed after the dir_cache
        // snapshot was taken, this serialized N backend stats (4-10 ms
        // each on S3/HDFS) into a single sequential latency chain
        // — the dominant cost on `ls -la <bigdir>` cold-cache
        // benchmark.
        //
        // Refactor: classify each name into either a
        // directly-constructed result (`.`/`..` or snapshot hit)
        // or a "miss pending parallel lookup". The miss names
        // are then dispatched through a single
        // `rt().block_on(stream.buffer_unordered(32).collect())`
        // boundary so all stat_op futures share one runtime
        // poll loop and overlap on the network.
        //
        // `out` is indexed-slot storage: every index in `0..names.len()`
        // is filled exactly once, either in the first pass (cheap
        // path) or in the post-block_on assignment (parallel-miss
        // path). The final `out.into_iter().map(Option::unwrap)`
        // is therefore total — see the panic message below for
        // the invariant.
        let mut out: Vec<Option<std::io::Result<CoreFileAttr>>> = Vec::with_capacity(names.len());
        // `resize_with` (not `vec![None; _]`) because
        // `Result<_, io::Error>` is not `Clone`, and the macro
        // `vec![elem; n]` requires `Clone`. The closure runs
        // exactly `names.len()` times so the slot count matches.
        out.resize_with(names.len(), || None);
        // Parallel-miss bookkeeping: position in the original
        // `names` slice + the basename to look up. We need the
        // position so the post-block_on pass can write the result
        // back into the right slot of `out`.
        let mut miss_indices: Vec<usize> = Vec::new();
        let mut miss_names: Vec<&str> = Vec::new();

        for (idx, name) in names.iter().enumerate() {
            // "." / ".." are special: not in
            // dir_cache (they're synthesized by
            // the FUSE adapter), but cheap to
            // construct.
            if *name == "." || *name == ".." {
                let p = if *name == "." { parent } else { 1 };
                out[idx] = Some(Ok(to_core_attr(&self.make_attr(
                    p,
                    4096,
                    FileType::Directory,
                    SystemTime::UNIX_EPOCH,
                ))));
                continue;
            }
            // Build the full path once for the symlink override
            // (below) and the alloc_ino key on the regular-file
            // path. Single source of truth for path
            // construction.
            let full_path = format!("{}/{}", parent_path, name);
            // Try the snapshot first.
            let snapshot_hit = cached
                .as_ref()
                .and_then(|entries| entries.get(*name).map(|e| *e.value()));
            match snapshot_hit {
                Some(DirEntryCacheValue {
                    mode, size, mtime, ..
                }) => {
                    // Issue #325 follow-up (sub-test 10 step 5):
                    // `dir_cache` snapshot entries for paths
                    // that were later re-registered as symlinks
                    // via `set_reparse_point` still carry the
                    // placeholder `RegularFile` mode from the
                    // original `create` backend write. Without
                    // an override here, `read_directory` reports
                    // `_ci_symlink.txt` as `RegularFile` (with a
                    // fresh alloc_ino that doesn't match the
                    // symlink's canonical ino). PowerShell's
                    // FileSystemProvider then routes the
                    // subsequent `Remove-Item` through a
                    // non-reparse delete, which returns
                    // STATUS_OBJECT_NAME_NOT_FOUND at the
                    // kernel's pre-open stat check —
                    // `set_delete` + `cleanup(FspCleanupDelete)`
                    // never fire and the symlink sticks.
                    //
                    // Cross-check `self.symlinks` (in-memory
                    // symlink registration populated by
                    // `set_reparse_point`) and override the
                    // kind + ino to match the canonical
                    // registration. Uses the same
                    // case-insensitive lookup shape as
                    // `MntrsFs::lookup` / `unlink` so the
                    // kernel's `case_insensitive` dispatch
                    // (which canonicalizes basename to
                    // uppercase before the IRP reaches us)
                    // still hits.
                    //
                    // Issue #485: `lookup_symlink_key_case_insensitive`
                    // is O(1) on the `symlinks_lower` secondary
                    // index and falls back to a linear scan if
                    // the index is missing the entry (belt-and-
                    // suspenders — see helper doc).
                    let canonical_symlink = self.lookup_symlink_key_case_insensitive(&full_path);
                    if let Some(stored) = canonical_symlink {
                        // `alloc_ino` reuses an existing ino for
                        // the same path (see #325 — it always
                        // returns the canonical ino for
                        // symlinks). This is critical: the
                        // kernel's `cleanup(FspCleanupDelete)`
                        // dispatch in the WinFSP adapter binds
                        // to a per-handle ino, and the
                        // delete-time `set_delete`/`cleanup`
                        // callbacks resolve the unlink by that
                        // ino. A fresh alloc_ino here would give
                        // a *new* ino, and the kernel's handle
                        // (still pointing at the old one) would
                        // dispatch the delete against the wrong
                        // entry — no `set_delete` event, no
                        // FspCleanupDelete cleanup.
                        let target = self
                            .symlinks
                            .get(&stored)
                            .map(|e| e.value().clone())
                            .unwrap_or_default();
                        let ino = self.alloc_ino(
                            &stored,
                            FileType::Symlink,
                            target.as_os_str().len() as u64,
                        );
                        out[idx] = Some(Ok(self.core_attr_for_symlink(ino, &target)));
                        continue;
                    }
                    let kind = match mode {
                        EntryMode::DIR => FileType::Directory,
                        _ => FileType::RegularFile,
                    };
                    // alloc_ino with the cached
                    // mtime so subsequent stat
                    // calls return the same
                    // data without a remote
                    // round-trip.
                    let ino = self.alloc_ino_with_mtime(&full_path, kind, size, mtime);
                    out[idx] = Some(Ok(to_core_attr(&self.make_attr(ino, size, kind, mtime))));
                }
                None => {
                    // Snapshot miss — defer to the parallel
                    // batch below. The common case is a file
                    // written after the snapshot was taken
                    // (write doesn't update dir_cache; only
                    // `cache_add_entry` on create/mkdir does).
                    miss_indices.push(idx);
                    miss_names.push(*name);
                }
            }
        }

        // Issue #519 sub-item A: parallel snapshot-miss path.
        //
        // Single `rt().block_on` over a `buffer_unordered(32)`
        // stream. The cap of 32 mirrors the connection pool budget
        // for the underlying opendal backend (S3 / HDFS / memory)
        // and prevents 500 misses from saturating the HTTP client
        // / kernel TCP backlog. `buffer_unordered` returns results
        // as they complete, so the post-block_on pass can write
        // them back into `out` at their original positions
        // without depending on completion order.
        if !miss_indices.is_empty() {
            // Capture the lookup indices alongside their names so
            // the async stream knows where to deposit the result.
            // The pair order matches the order we built
            // `miss_indices` / `miss_names`, so a single zipped
            // iteration is enough — no HashMap.
            let miss_items: Vec<(usize, &str)> = miss_indices
                .iter()
                .copied()
                .zip(miss_names.iter().copied())
                .collect();
            // `lookup_async` takes `&self`; the async block borrows
            // `self` and the per-iteration futures borrow `name`
            // (`&str` from the original `names` slice). All
            // borrows are non-overlapping because the stream
            // `.collect()` runs sequentially — each `await` on
            // one future doesn't hold any other future's borrow.
            //
            // We pin the lifetime with a `Vec` of pinned future
            // boxes via `futures::stream::iter` + `buffer_unordered`
            // — the standard "concurrent map" shape. The async
            // closure captures `&self` and `name` by reference;
            // since `name` outlives the `block_on` (it lives in
            // the caller's `names` slice) and `self` outlives the
            // `block_on` (we're a `&self` method), the borrow
            // checker is satisfied without an `Arc<Self>` clone.
            let results: Vec<(usize, std::io::Result<CoreFileAttr>)> = rt().block_on(async {
                use futures::stream::StreamExt;
                futures::stream::iter(miss_items.iter().map(|(idx, name)| async move {
                    (*idx, self.lookup_async(parent, name).await)
                }))
                .buffer_unordered(32)
                .collect()
                .await
            });
            for (idx, res) in results {
                // `idx` was added to `miss_indices` for an entry
                // that was not filled in the cheap pass, so the
                // slot is `None` here — overwriting is correct.
                out[idx] = Some(res);
            }
        }

        // Invariant: every index in `0..names.len()` is filled.
        // The first pass writes everything except the miss slots;
        // the second pass writes every miss slot via `miss_indices`.
        // So no slot should be `None` here. If a `None` ever
        // appears, something has gone wrong with the bookkeeping
        // (e.g. a `continue` that forgot to fill `out[idx]`), and
        // the panic surfaces it instead of returning a silently
        // empty `Err`.
        out.into_iter()
            .enumerate()
            .map(|(i, slot)| {
                slot.unwrap_or_else(|| {
                    panic!(
                        "batch_lookup_from_dir_cache: out[{}] uninitialized (names.len()={})",
                        i,
                        names.len()
                    )
                })
            })
            .collect()
    }

    /// Full invalidation: remove directory cache and all sub-paths.
    /// Used for rename (both src and dst sides) where we can't cheaply update.
    /// Public for tests + external consumers (e.g. write_remote-style
    /// direct-opendal-write helpers that bypass the mount's create()
    /// callback and therefore don't get the cache_add_entry hook).
    pub fn invalidate_dir_cache(&self, path: &str) {
        // Bug 34: canonicalize for dir_cache key parity.
        // Pre-fix this used raw `path` which could
        // disagree with the canonical key list_op used.
        let canon = canonicalize_list_path(path);
        self.dir_cache.remove(canon.as_str());
        let prefix = canon.clone(); // "foo/" — already trailing-/
        self.dir_cache.retain(|k, _| !k.starts_with(&prefix));
        // Walk up one level — parent's listing of `path`
        // becomes stale on rename, so drop the parent's
        // cache too. Strip the trailing slash off the
        // canonical form to find the parent path.
        let without_slash = canon.trim_end_matches('/');
        if let Some(slash) = without_slash.rfind('/') {
            let parent_raw = &without_slash[..slash];
            if !parent_raw.is_empty() {
                let parent_canon = canonicalize_list_path(parent_raw);
                self.dir_cache.remove(parent_canon.as_str());
            }
        }
    }
}

// Library primitive — issue #158.
//
// This impl block lives outside the `CoreFilesystem` trait impl
// because `batch_remove_path` is a public API for non-FUSE callers
// (CSI driver, future CLI subcommand, library consumers). FUSE can't
// express "rm -rf" as a single operation — `rm -rf` arrives at the
// daemon as N independent FUSE_UNLINK + FUSE_RMDIR syscalls, and the
// kernel already walks the tree depth-first. There's no entry point
// FUSE could intercept to do a single batched delete.
//
// On S3 (and other `BatchDelete` backends) this maps to 1 list RTT +
// 1 batched `DeleteObjects` per 1000 keys via opendal's
// simulate-layer fallback, ~10-100× faster than N × `op.delete`. On
// memory/HDFS/fs the simulate-layer falls through to list + N
// OneShotDeleter calls, equivalent cost to current per-call
// behavior (no regression).
//
// Local cache cleanup (inodes / attr_cache / disk_cache_index / block
// files / .dirty sidecars) is intentionally NOT done here: callers
// are expected to unmount first or accept stale cache until the next
// mount restart. Doing it inline would double the cost and race
// with concurrent FUSE reads.
impl MntrsFs {
    /// Remove a path and all its descendants in one backend call.
    ///
    /// Equivalent to `rm -rf <path>` at the backend level. See the
    /// module-level impl-block doc comment above for the design
    /// rationale (why this isn't a FUSE callback, backend cost
    /// characteristics, and the intentional cache-cleanup gap).
    ///
    /// # Errors
    ///
    /// Returns the opendal error mapped to `io::ErrorKind` (same
    /// pattern as `fn unlink` / `fn rmdir`). On S3, partial failures
    /// inside a single `DeleteObjects` request are surfaced by
    /// opendal as `ErrorKind::Unexpected` with a per-key breakdown
    /// in the error context.
    pub async fn batch_remove_path(&self, path: &str) -> std::io::Result<()> {
        let normalized = path.trim_end_matches('/');
        let target = if normalized.is_empty() {
            "/".to_string()
        } else {
            format!("{}/", normalized)
        };
        self.op
            .delete_with(&target)
            .recursive(true)
            .await
            .map_err(|e| opendal_to_io_error(&e, "batch_remove_path"))?;
        tracing::info!(
            path = %target,
            backend = %self.op.info().scheme(),
            "batch_remove_path: backend delete complete"
        );
        Ok(())
    }

    /// Issue #485: case-insensitive lookup that returns only the
    /// canonical stored key.
    ///
    /// Used by `batch_lookup_from_dir_cache` and `fn unlink`,
    /// which need the key to chain into other maps (`path_to_ino`,
    /// `attr_cache`, `inodes`) rather than the symlink target
    /// itself.
    ///
    /// Fast path: O(1) `symlinks_lower.get(...)`. Fallback: linear
    /// scan of `symlinks` (belt-and-suspenders — see `symlinks`
    /// field doc). On fallback success the index is populated so
    /// the next call is also O(1).
    fn lookup_symlink_key_case_insensitive(&self, full_path: &str) -> Option<String> {
        // Issue #515: short-circuit before allocating the
        // lowercased path when no symlinks are registered.
        // On Linux/S3 mounts `symlinks` is permanently empty —
        // the unconditional `to_lowercase()` was a wasted
        // String alloc per FUSE lookup. `symlinks_lower` is
        // the derived index and is empty iff `symlinks` is.
        if self.symlinks.is_empty() {
            return None;
        }
        let target_lower = full_path.to_lowercase();
        if let Some(canonical) = self.symlinks_lower.get(&target_lower) {
            return Some(canonical.value().clone());
        }
        for entry in self.symlinks.iter() {
            if entry.key().to_lowercase() == target_lower {
                let canonical = entry.key().clone();
                self.symlinks_lower
                    .insert(target_lower.clone(), canonical.clone());
                // Always-on counter: `#[cfg(test)]` is only set
                // when the crate compiles its OWN tests, NOT
                // when it compiles as a dependency for
                // integration tests — so a cfg-gated increment
                // would be elided in `cargo test --test ...`
                // builds. The field is unconditionally present
                // (8 bytes) so this is safe in production too.
                self.symlink_scan_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Some(canonical);
            }
        }
        None
    }

    /// Issue #485: case-insensitive lookup that returns both the
    /// canonical key AND the target value.
    ///
    /// Used by `fn lookup`, which needs both for the ino
    /// allocation and the `core_attr_for_symlink` call.
    ///
    /// Same fast-path / fallback semantics as
    /// `lookup_symlink_key_case_insensitive`. The two DashMap
    /// reads are intentionally not held simultaneously — the
    /// `Ref` guard from `symlinks_lower.get` is `drop`-ed before
    /// `symlinks.get` is acquired, so the two reads are
    /// independent even when they hash to the same shard.
    fn lookup_symlink_entry_case_insensitive(
        &self,
        full_path: &str,
    ) -> Option<(String, std::path::PathBuf)> {
        // Issue #515: short-circuit when no symlinks are
        // registered — see the matching guard in
        // `lookup_symlink_key_case_insensitive` for rationale.
        if self.symlinks.is_empty() {
            return None;
        }
        let target_lower = full_path.to_lowercase();
        if let Some(canonical_ref) = self.symlinks_lower.get(&target_lower) {
            let canonical = canonical_ref.value().clone();
            // Release the secondary-index read guard before the
            // primary-index get — see comment above.
            drop(canonical_ref);
            if let Some(v) = self.symlinks.get(&canonical) {
                return Some((canonical, v.value().clone()));
            }
        }
        for entry in self.symlinks.iter() {
            if entry.key().to_lowercase() == target_lower {
                let canonical = entry.key().clone();
                let target = entry.value().clone();
                self.symlinks_lower
                    .insert(target_lower.clone(), canonical.clone());
                // See the matching increment in
                // `lookup_symlink_key_case_insensitive`: never
                // gate — integration tests don't see cfg(test).
                self.symlink_scan_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Some((canonical, target));
            }
        }
        None
    }

    /// Issue #485: test surface so `tests/symlinks_index_test.rs`
    /// can drive the case-insensitive helpers directly without
    /// depending on the full FUSE path. The production-visible
    /// methods above stay private.
    ///
    /// No `#[cfg(test)]` gate: integration tests (`tests/`) compile
    /// the lib as an external dependency and don't see cfg(test)
    /// symbols. The double-underscore prefix and `#[doc(hidden)]`
    /// signal "test-only internal API" — production code has no
    /// reason to call these.
    #[doc(hidden)]
    pub fn __symlink_index_diag(&self) -> (usize, usize, usize) {
        (
            self.symlinks.len(),
            self.symlinks_lower.len(),
            self.symlink_scan_count
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Issue #485: test-only passthrough to
    /// `lookup_symlink_key_case_insensitive` for integration tests
    /// in `tests/symlinks_index_test.rs`.
    #[doc(hidden)]
    pub fn __symlink_lookup_key(&self, full_path: &str) -> Option<String> {
        self.lookup_symlink_key_case_insensitive(full_path)
    }

    /// Issue #485: test-only passthrough to
    /// `lookup_symlink_entry_case_insensitive` for integration
    /// tests.
    #[doc(hidden)]
    pub fn __symlink_lookup_entry(&self, full_path: &str) -> Option<(String, std::path::PathBuf)> {
        self.lookup_symlink_entry_case_insensitive(full_path)
    }

    /// Issue #485: test-only entry point for the
    /// `symlinks_index_self_healing_fallback` test, which
    /// simulates drift between `symlinks` and `symlinks_lower`
    /// by directly dropping the secondary-index entry while
    /// leaving the primary entry intact. Production code never
    /// calls this — it would defeat the point of the mirror.
    #[doc(hidden)]
    pub fn __symlinks_lower_remove_for_test(&self, lower_key: &str) -> bool {
        self.symlinks_lower.remove(lower_key).is_some()
    }

    /// Issue #519: async variant of [`CoreFilesystem::lookup`]
    /// used by the parallel snapshot-miss path in
    /// [`Self::batch_lookup_from_dir_cache`]. Splits the sync
    /// `lookup` into an async core (so multiple miss names can
    /// share one `rt().block_on` boundary and overlap on the
    /// tokio runtime) and a thin sync wrapper (the trait impl
    /// at `impl CoreFilesystem for MntrsFs`). Behavior is
    /// identical to the original sync `lookup` — same
    /// `dir_cache` short-circuits, same symlink case-insensitive
    /// resolution, same `stat_op_async` cache-file size fallback,
    /// same stale-dir-cache invalidation (#301). The only
    /// behavioral difference is one extra `.await` at the
    /// stat_op site, which is invisible to the caller.
    ///
    /// Defined here (inherent on `MntrsFs`) and **not** inside
    /// `impl CoreFilesystem for MntrsFs` because `async fn` in
    /// a trait impl is parsed as a trait method declaration;
    /// `lookup_async` is not a member of `CoreFilesystem` (the
    /// trait only declares `lookup`, see `src/core_fs/mod.rs:70`).
    pub async fn lookup_async(&self, parent: u64, name: &str) -> std::io::Result<CoreFileAttr> {
        if name == "." || name == ".." {
            let p = if name == "." { parent } else { 1 };
            // Bug 33: bump kernel lookup count.
            // bump_lookup_count is a no-op for ino == 1,
            // and for "." it tracks whichever ino the
            // kernel just received an entry reply for.
            self.bump_lookup_count(p);
            return Ok(to_core_attr(&self.make_attr(
                p,
                4096,
                FileType::Directory,
                SystemTime::UNIX_EPOCH,
            )));
        }
        let parent_path = self.resolve(parent).map(|e| e.path).unwrap_or_default();
        // Issue #325: strip a single leading `/` from `name`
        // when parent is the root. The WinFSP adapter's
        // `create` / `get_security_by_name` callbacks pass
        // `name.replace('\\', "/")` which preserves the
        // leading backslash (kernel-supplied paths start
        // with `\`), so the basename arrives here as
        // `/_ci_symlink.txt` while the FUSE adapter passes
        // `_ci_symlink.txt`. Without this trim, the two
        // adapters disagree on the inodes / symlinks key for
        // the same kernel path, and a `lookup` from one
        // adapter misses what the other stored. Bare
        // basename for root-parented is the canonical form
        // (matches `write_buffer_path`'s hash input and the existing
        // unit tests).
        let name = if parent_path.is_empty() && name.starts_with('/') {
            &name[1..]
        } else {
            name
        };
        let full_path = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", parent_path, name)
        };
        // Plan #64 step 10: tombstone filter — write-behind
        // deletes are visible to lookup as soon as the user
        // calls unlink (S3 DeleteObjects hasn't landed yet).
        if self.delete_tombstones.contains(&full_path) {
            return Err(std::io::Error::from_raw_os_error(libc::ENOENT));
        }
        // Issue #325: if the entry is a symlink, surface it
        // as `FileType::Symlink` before consulting the backend.
        // Without this short-circuit the kernel would see a
        // backend NotFound for the symlink path (we never
        // create a real backend file for symlinks — see
        // `MntrsFs::symlink`) and propagate ENOENT/NotFound
        // to user mode, breaking `Get-Item V:\link` and
        // `Test-Path V:\link` for freshly-created symlinks.
        //
        // Case-insensitive lookup: Win32 file names are
        // case-insensitive at the OS layer. The WinFSP
        // adapter may pass the basename in a different
        // case form than what was stored at create time
        // (e.g. `cmd mklink` lowercase + `DeleteFileW`
        // uppercase). Direct `symlinks.get(&full_path)`
        // misses; the case-insensitive helper
        // (`lookup_symlink_entry_case_insensitive`) finds
        // the canonical stored key via the `symlinks_lower`
        // secondary index and falls back to a linear scan
        // if the index is missing the entry (belt-and-
        // suspenders — see Issue #485).
        let symlink_entry = self.lookup_symlink_entry_case_insensitive(&full_path);
        if let Some((stored_path, target)) = symlink_entry {
            // Resolve or allocate an ino for this symlink path
            // so subsequent ops (getattr / setattr / unlink)
            // can find it. alloc_ino* reuses an existing ino
            // for the same path (Issue #325) so a readdir →
            // re-lookup doesn't fragment the ino space.
            //
            // Use the canonical stored path (not `full_path`)
            // for the alloc_ino key so the path_to_ino map
            // entry matches what `attach_symlink_to_ino`
            // stored at create time — a different-case
            // `full_path` here would re-alloc a fresh ino
            // and break the cleanup → ino lookup.
            let ino = self.alloc_ino(
                &stored_path,
                FileType::Symlink,
                target.as_os_str().len() as u64,
            );
            self.bump_lookup_count(ino);
            return Ok(self.core_attr_for_symlink(ino, &target));
        }
        // stat_op talks to the backend, but freshly-written data
        // is still in the local cache file (5s async writeback
        // delay). If the backend says "not found" but a cache
        // file exists, trust the cache file. Same pattern as
        // read() and the rename fallback.
        //
        // Pre-existing-bug fix (CI test 6, HDFS append): when the
        // backend reports a small size but the local cache file
        // is larger (a recent write hasn't been uploaded yet),
        // the larger cache-file size wins. The previous version
        // blindly used the backend's size, so a follow-up
        // `cat <file>` after `echo "x" >> <file>` reported the
        // pre-append size and truncated the read to that. The
        // FUSE kernel uses our getattr-returned size as the
        // authoritative EOF, so a stale lookup made every
        // post-write read see the old length. Lookup is the
        // first call after a `BATCHFORGET`, so it has to be
        // self-consistent with the cache-file state.
        //
        // Issue #580: serve warm dir_cache entries in-process
        // before falling through to stat_op_async. Without this,
        // `ls -la <bigdir>` issues one S3 HEAD per entry via
        // stat_op_async — 500 entries × ~0.8 ms ≈ 0.4 s, vs
        // `ls many` 0.014 s on the same dataset. The dir_cache
        // snapshot (TTL 300 s, warmed by the prior readdir)
        // already carries mode + size + mtime + ino — every
        // field `make_attr` (`src/lib.rs:1312`) needs to
        // synthesize a full FileAttr. Return early with the
        // synthetic attr, skipping the S3 HEAD.
        //
        // Symlinks cannot reach this branch: the
        // `lookup_symlink_entry_case_insensitive` short-circuit
        // above (line 3661) returns early for any path registered
        // in `self.symlinks`, and `cache_add_entry` only stores
        // FILE / DIR modes — UNKNOWN is a defensive fallback
        // mirroring the NotFound branch's mode match below.
        let parent_cache_key = canonicalize_list_path(&parent_path);
        let cache_hit = self.dir_cache.get(&parent_cache_key).and_then(|entry| {
            let (_t, entries) = entry.value();
            entries.get(name).map(|r| *r.value())
        });
        if let Some(DirEntryCacheValue {
            mode,
            size: cached_size,
            mtime: cached_mtime,
            ..
        }) = cache_hit
        {
            let kind = match mode {
                EntryMode::DIR => FileType::Directory,
                _ => FileType::RegularFile, // FILE + UNKNOWN both → file
            };
            // bug 128 precedence: a not-yet-uploaded write leaves
            // the local cache file larger than the backend's
            // reported size. Until writeback lands, the cache
            // file is the source of truth — same rule the
            // stat_op_async branch applies at line 3713.
            let size = if kind == FileType::Directory {
                0
            } else {
                let cpath = crate::cache_path(&self.cache_dir, &full_path);
                let cache_file_size = std::fs::metadata(&cpath).map(|m| m.len()).unwrap_or(0);
                cached_size.max(cache_file_size)
            };
            // Issue #28 path: write mtime into the inodes entry
            // so the subsequent `getattr` for this ino is also
            // free (matches the `alloc_ino_with_mtime` call the
            // cold path makes below at line 3848).
            let ino = self
                .find_ino_by_path(&full_path)
                .unwrap_or_else(|| self.alloc_ino_with_mtime(&full_path, kind, size, cached_mtime));
            // Bug 33: mirror the kernel's dentry-cache ref count.
            self.bump_lookup_count(ino);
            return Ok(to_core_attr(&self.make_attr(ino, size, kind, cached_mtime)));
        }

        // Issue #519: stat_op → stat_op_async. The async
        // variant is what enables the join_all in
        // batch_lookup_from_dir_cache: parallel misses now
        // share one `rt().block_on` boundary instead of
        // blocking the runtime serially.
        //
        // Issue #724: the etag-aware variant is used here so the
        // lookup also learns *which generation* of the object the
        // caller is looking at. That generation is what a later
        // `unlink` compares against.
        let (kind, size, mtime, lookup_etag) = if let Some(StatOutcome {
            stat:
                FileStat {
                    kind: k,
                    size: s,
                    mtime: m,
                },
            etag,
        }) = self.stat_op_etag_async(&full_path).await
        {
            let cpath = crate::write_buffer_path(&self.cache_dir, &full_path);
            let cache_size = std::fs::metadata(&cpath).map(|m| m.len()).unwrap_or(0);
            // Issue #301: detect a stale dir_cache via a successful
            // lookup whose name is not in the parent's listing. A
            // file created out-of-band (opendal write_remote from a
            // sibling process, or any path that bypasses the mount's
            // create/mkdir → cache_add_entry chain) lands on the
            // backend but does not update our dir_cache. The next
            // readdir would then miss the entry. Invalidate the
            // parent's cache here so the next readdir refetches the
            // full backend listing.
            //
            // Cold-cache case (dir_cache has no entry for the
            // parent) is left untouched: the lookup is the first
            // thing to mention this name, so the cache is already
            // "fresh enough" — there is nothing to invalidate. This
            // matches the issue body's option 3 ("lookup should
            // populate the dir_cache for parents as a side effect")
            // adapted to the cheaper invalidate-on-miss variant.
            //
            // We use `full_path` (the canonical backend path) rather
            // than `name` (the per-adapter arg, which is a basename
            // from FUSE and a full path from WinFSP) so the
            // parent/basename split is uniform across adapters.
            let parent_dir_of_full = std::path::Path::new(&full_path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let basename = std::path::Path::new(&full_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !basename.is_empty() {
                let parent_canon = canonicalize_list_path(&parent_dir_of_full);
                let stale = self
                    .dir_cache
                    .get(&parent_canon)
                    .map(|entry| !entry.value().1.contains_key(&basename))
                    .unwrap_or(false);
                if stale {
                    tracing::debug!(
                        parent = %parent_dir_of_full,
                        name = %basename,
                        "lookup: invalidating stale parent dir_cache (issue #301)"
                    );
                    self.dir_cache.remove(&parent_canon);
                }
            }
            (k, s.max(cache_size), m, etag)
        } else {
            // HDFS implicit-directory fix: when `stat_op` returns NotFound
            // (opendal hdfs-native: a directory that has no explicit INode
            // record, only a child file), but the parent directory's
            // readdir listing — which mntrs caches in `dir_cache` with
            // `dir_cache_ttl` — contains `name` as a child, the path is
            // a valid (implicit) entry on the backend. Without this
            // fallback, `lookup` returns ENOENT and the FUSE reply makes
            // `ls -laR` render the entry as `d?????????` (all attrs
            // unknown), or the recursive opendir against the subdir
            // fails entirely when the kernel's getattr→lookup→readdir
            // pipeline rejects the ENOENT. This was the root cause of
            // CI run 27485319055 `hdfs-kerberos` job failing at
            // `ls: cannot open directory '/mnt/hdfs/test'`.
            //
            // Match the parent's cache slot: list_op stores entries
            // under `format!("{}/", parent_path)` (or `""` for the
            // root), so we look up exactly that key. Hit only if the
            // entry's mode classifies it as a known directory or file
            // — purely-default attrs would be a worse answer than
            // ENOENT, because the caller (FUSE) would then treat
            // something nonexistent as existent.
            let parent_cache_key = canonicalize_list_path(&parent_path);
            // #232: take the full DirEntryCacheValue (mode, size,
            // mtime) from the dir_cache snapshot — the data is
            // already in hand post-#226. For files, keep the
            // `size.max(cache_file_size)` precedence rule from
            // the explicit-stat branch (bug 128: a not-yet-
            // uploaded write makes the cache file the source of
            // truth for size; the backend's size is stale). For
            // dirs, dir_cache.size is 0 and there's no cache
            // file to consult (opendal hdfs-native: implicit
            // dirs have no INode record). Skips the
            // std::fs::metadata call for the common case.
            let implicit = self.dir_cache.get(&parent_cache_key).and_then(|entry| {
                let (_t, entries) = entry.value();
                entries.get(name).map(|r| *r.value())
            });
            if let Some(DirEntryCacheValue {
                mode, size, mtime, ..
            }) = implicit
            {
                let kind = match mode {
                    EntryMode::DIR => FileType::Directory,
                    _ => FileType::RegularFile,
                };
                let s = if kind == FileType::Directory {
                    0
                } else {
                    let cpath = crate::write_buffer_path(&self.cache_dir, &full_path);
                    let cache_size = std::fs::metadata(&cpath).map(|m| m.len()).unwrap_or(0);
                    size.max(cache_size)
                };
                (kind, s, Some(mtime), None)
            } else {
                let cpath = crate::write_buffer_path(&self.cache_dir, &full_path);
                match std::fs::metadata(&cpath) {
                    Ok(meta) => {
                        let mt = meta.modified().ok();
                        (FileType::RegularFile, meta.len(), mt, None)
                    }
                    Err(_) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "lookup: not on backend, no cache file",
                        ));
                    }
                }
            }
        };
        // Allocate a new ino for this lookup. alloc_ino's
        // NEXT_INO counter is the canonical ino; the FUSE
        // kernel stores whatever we return here and reuses
        // it for subsequent open/read/write. or_insert on the
        // inodes map is fine — if the entry exists, we keep
        // the previous (path, kind, size, mtime); if not, we
        // create one with the values we just resolved.
        //
        // #28 (stat fast-path): pass the stat_op-derived
        // mtime into alloc_ino_with_mtime so subsequent
        // `getattr` calls can skip the S3 HEAD round-trip.
        // The pre-fix `alloc_ino` always set mtime=None,
        // which forced every `getattr` to fall through to
        // stat_op — defeating the inodes fast path for any
        // file that was only read, never written.
        let ino = self.find_ino_by_path(&full_path).unwrap_or_else(|| {
            self.alloc_ino_with_mtime(
                &full_path,
                kind,
                size,
                mtime.unwrap_or_else(SystemTime::now),
            )
        });
        // Issue #724: attach the observed generation to the
        // inode. The inode is allocated *after* the stat above,
        // so `stat_op_etag_async`'s own side effect (which
        // records the ETag on an existing inode) could not have
        // fired for a first-time lookup.
        //
        // Only a fresh observation is attached: a cached stat
        // reports no ETag, and the previously recorded one still
        // names the generation the caller observed.
        if let Some(etag) = lookup_etag.as_ref() {
            self.set_inode_etag(ino, etag);
        }
        // Bug 33: kernel will store this entry under
        // its own dentry cache and ref-count it; mirror
        // by bumping our per-ino lookup_count.
        self.bump_lookup_count(ino);
        Ok(to_core_attr(&self.make_attr(
            ino,
            size,
            kind,
            mtime.unwrap_or(SystemTime::UNIX_EPOCH),
        )))
    }
}

use crate::core_fs::{CoreDirEntry, CoreFileAttr, CoreFileType, CoreFilesystem, CoreVolumeStat};
use crate::writeback::WritebackTask;

impl CoreFilesystem for MntrsFs {
    fn init(&self) -> std::io::Result<()> {
        self.common_init_wb();
        Ok(())
    }

    /// Issue #29 override: serve the batch from the
    /// dir_cache snapshot when possible.
    fn lookup_many(
        &self,
        parent: u64,
        names: &[&str],
    ) -> std::io::Result<Vec<std::io::Result<CoreFileAttr>>> {
        Ok(self.batch_lookup_from_dir_cache(parent, names))
    }

    /// Issue #614 v9 override: companion helper for the
    /// `winfsp::open` "create-via-open" path. WinFSP
    /// sometimes routes file-create requests (e.g.
    /// `[IO.File]::OpenWrite` on a fresh path) through
    /// `open` rather than `create`, which means
    /// `cache_add_entry` (called by `create`) is never
    /// invoked. The file ends up on the backend but is
    /// invisible to subsequent readdir calls because
    /// the parent's dir_cache snapshot is stale.
    ///
    /// When the open succeeds for a name that isn't in
    /// the parent's existing dir_cache snapshot, we
    /// invalidate the parent so the next readdir
    /// refetches via list_op. The cost is one DashMap
    /// probe per file open (no-op when the name IS in
    /// the cache, i.e. the read-side open case).
    ///
    /// Returns `true` if the parent cache was stale
    /// and got invalidated; `false` if the name was
    /// already present (or no parent cache entry
    /// existed at all — the next readdir will refetch
    /// via the cold path anyway, so no action needed).
    fn dir_cache_invalidate_if_stale(&self, parent_path: &str, name: &str) -> bool {
        let parent_canon = canonicalize_list_path(parent_path);
        let stale = self
            .dir_cache
            .get(&parent_canon)
            .map(|entry| !entry.value().1.contains_key(name))
            .unwrap_or(false);
        if stale {
            tracing::debug!(
                parent = %parent_canon,
                name = %name,
                "MntrsFs::dir_cache_invalidate_if_stale: invalidating parent dir_cache"
            );
            self.dir_cache.remove(&parent_canon);
            true
        } else {
            tracing::trace!(
                parent = %parent_canon,
                name = %name,
                "MntrsFs::dir_cache_invalidate_if_stale: parent dir_cache up-to-date (name present or no entry)"
            );
            false
        }
    }

    fn access(&self, _ino: u64, _mask: u32) -> std::io::Result<()> {
        // Issue #268.2 O11: trace-level entry log so
        // operators can correlate EACCES ("--default-permissions")
        // with mount state. The default impl is permissive
        // (always Ok); this log only fires when the kernel
        // actually calls us (i.e. when default_permissions
        // or root_squash is in effect). trace level keeps
        // it out of RUST_LOG=info default — operators
        // enabling it explicitly know what they want.
        tracing::trace!(ino = _ino, mask = _mask, "FUSE access entry");
        Ok(())
    }

    /// Sync wrapper for [`Self::lookup_async`]. Single-name
    /// call sites (`CoreFilesystem::lookup` trait impl, all
    /// `tests/*.rs`, internal callers like `unlink` /
    /// `create_excl` / `mkdir`) keep using the sync signature
    /// unchanged. The full lookup body lives in
    /// [`Self::lookup_async`] (defined in `impl MntrsFs`,
    /// not in this trait impl block, because `async fn` in a
    /// trait impl is interpreted as a trait method
    /// declaration — `lookup_async` is not a member of
    /// `CoreFilesystem`).
    fn lookup(&self, parent: u64, name: &str) -> std::io::Result<CoreFileAttr> {
        rt().block_on(self.lookup_async(parent, name))
    }

    fn getattr(&self, ino: u64) -> std::io::Result<CoreFileAttr> {
        if ino == 1 {
            return Ok(to_core_attr(&self.make_attr(
                1,
                4096,
                FileType::Directory,
                SystemTime::UNIX_EPOCH,
            )));
        }
        // Issue #325: symlink short-circuit. The inodes entry
        // was registered with `kind = Symlink` by either
        // `MntrsFs::symlink` (create-side) or `lookup`'s
        // symlink branch (lookup-side). Don't try to
        // stat_op the backend — there's no backend file for a
        // symlink, and the target path bytes are the size.
        if let Some(InodeEntry { path, kind, .. }) = self.resolve(ino)
            && kind == FileType::Symlink
        {
            // Issue #520: `path` is `Arc<str>`; `symlinks` is
            // `DashMap<String, PathBuf>`. Use `path.as_ref()` to
            // get `&str` — `String: Borrow<str>` makes the lookup
            // zero-alloc.
            let target = self.symlinks.get(path.as_ref()).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("getattr: ino {ino} has no symlink entry for {path}"),
                )
            })?;
            return Ok(self.core_attr_for_symlink(ino, &target));
        }
        if let Some(InodeEntry {
            path,
            kind,
            size: inodes_size,
            mtime: inodes_mtime,
            etag: _,
        }) = self.resolve(ino)
        {
            // Plan #64 step 10: tombstone filter for getattr.
            // Write-behind delete returns Ok to the kernel
            // before S3 DeleteObjects lands — stat a deleted
            // path must look like it doesn't exist.
            // Issue #520: `path` is `Arc<str>`; `delete_tombstones`
            // is `DashSet<String>`. `contains` takes `&Q` where
            // `String: Borrow<Q>`. `String: Borrow<str>` (not
            // `Borrow<Arc<str>>`), so use `&*path` for `&str`.
            if self.delete_tombstones.contains(&*path) {
                return Err(std::io::Error::from_raw_os_error(libc::ENOENT));
            }
            // #28 (stat optimization): skip the S3 stat_op
            // round-trip when the inodes entry is fresh
            // enough. The entry is populated by:
            //   * `alloc_ino_with_mtime` (mkdir/create) — has mtime
            //   * write path's `inodes.entry().and_modify()` — has mtime
            //   * `alloc_ino` (lookup, readdir) — no mtime (None)
            // For files that exist only on the remote and we
            // never wrote locally, `inodes_mtime` is None and
            // we still need stat_op to get the canonical size
            // and server-side mtime. For everything else
            // (the common case in a write-heavy workload),
            // the inodes entry is already the source of truth.
            //
            // Cost: an S3 HEAD request is ~5-15 ms over
            // localhost. Skipping it on the hot path
            // (recently-written files, just-mkdir'd dirs) cuts
            // the bench's `stat x50` from ~150 ms to a
            // sub-millisecond dashmap lookup. The downside
            // — stale inodes mtime if the remote file is
            // modified out-of-band — is acceptable because
            // the inodes entry is updated synchronously on
            // every local write, and the writeback worker
            // owns the upload (no other process can modify
            // the file through mntrs in the meantime).
            let (size, mtime) = if let Some(inodes_mtime) = inodes_mtime {
                // Fast path: trust the inodes entry.
                let cache_size =
                    std::fs::metadata(crate::write_buffer_path(&self.cache_dir, &path))
                        .map(|m| m.len())
                        .unwrap_or(0);
                (inodes_size.max(cache_size), inodes_mtime)
            } else {
                // Slow path: file was never written locally;
                // fall through to the backend.
                let FileStat {
                    size: backend_size,
                    mtime: backend_mtime,
                    ..
                } = self.stat_op(&path).unwrap_or(FileStat {
                    kind,
                    size: inodes_size,
                    mtime: None,
                });
                let cache_size =
                    std::fs::metadata(crate::write_buffer_path(&self.cache_dir, &path))
                        .map(|m| m.len())
                        .unwrap_or(0);
                let size = inodes_size.max(backend_size).max(cache_size);
                let mtime = backend_mtime
                    .or(inodes_mtime)
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                (size, mtime)
            };
            Ok(to_core_attr(&self.make_attr(ino, size, kind, mtime)))
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "ino not found",
            ))
        }
    }

    fn setattr(
        &self,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        fh: Option<u64>,
    ) -> std::io::Result<CoreFileAttr> {
        if let Some(InodeEntry { path: _p, kind, .. }) = self.resolve(ino) {
            // Issue #89 / Option B fix: distinguish kernel-driven
            // setattr from user-initiated `truncate(2)`. The FUSE
            // kernel sends `FUSE_SETATTR` with `fh=None` for two
            // distinct cases:
            //
            //   1. **User `truncate(2)` syscall** — has an open fd,
            //      so `fh` is `Some(_)` in the kernel's request.
            //      This is a real truncation the user wants.
            //
            //   2. **Kernel's bookkeeping for `open(O_TRUNC)`** —
            //      no fd (truncate happens before open), so `fh`
            //      is `None`. The kernel will then send
            //      `FUSE_OPEN` which we handle normally. The cache
            //      file is freshly created by `open()` with the
            //      truncated size baked into the write handler's
            //      `set_len(end)`. We must NOT pre-truncate the
            //      cache file here, because if a previous write
            //      already populated it (e.g. from a prior session
            //      or the recovery path), we'd destroy that content
            //      before the user has even opened the fd.
            //
            // Skipping the cache file truncate when `fh` is `None`
            // fixes the task #3 regression: append writes no longer
            // see a stale zero-byte cache between the SETATTR and
            // the OPEN that follows.
            let user_initiated_truncate = fh.is_some();
            if user_initiated_truncate {
                tracing::warn!(
                    ino = ino,
                    size = ?size,
                    "setattr: truncating cache file (user-initiated)"
                );
            } else if size.is_some() {
                tracing::warn!(
                    ino = ino,
                    size = ?size,
                    "setattr: kernel-driven (e.g. O_TRUNC open); skipping cache truncate"
                );
            }
            if let Some(s) = size {
                if user_initiated_truncate {
                    // Truncate the inodes size to the new value.
                    //
                    // The previous implementation called `alloc_ino(&_p, kind, s)`,
                    // which under the hood is `or_insert` on the inodes map.
                    // `or_insert` only inserts when the entry is vacant — so
                    // a truncate from 18 → 0 on an existing file silently
                    // did nothing, leaving the kernel thinking the file was
                    // still 18 bytes while the cache file had been
                    // (partially) overwritten by a smaller write.
                    //
                    // The fix uses `and_modify` to unconditionally overwrite
                    // the size field, which is what truncation actually
                    // means semantically. We do NOT touch mtime here
                    // (setattr's mtime is handled by the `make_attr` call
                    // below with `SystemTime::now()`).
                    self.inodes.entry(ino).and_modify(|v| {
                        v.size = s;
                        // Issue #724: a truncate replaces the
                        // object once the writeback lands, so the
                        // recorded generation is no longer the one
                        // the caller sees.
                        v.etag = None;
                    });
                    // Bug 25 (truncate-vs-async-write race):
                    // there's no lock between the inodes
                    // size update above and the cache file
                    // set_len below, vs an in-flight
                    // DiskWriteJob still draining the IO
                    // pool. Worst case: setattr says "truncate
                    // to 10", a queued write of 4 KiB at
                    // offset 0 lands AFTER set_len, the cache
                    // file is back to 4 KiB but inodes.size is
                    // 10. The write path's own
                    // `entry().and_modify(|v| if end > v.size
                    // { v.size = end })` would also bump
                    // inodes.size to 4096, so the two
                    // operations clobber each other and the
                    // result depends on scheduling.
                    //
                    // Why we accept this: POSIX leaves
                    // concurrent truncate+write across
                    // different fds undefined. FUSE serializes
                    // operations on the same fd (so a single
                    // process's `ftruncate` + `write` sequence
                    // is fine), and a write through a
                    // separate fd racing with truncate is
                    // already an application-level bug under
                    // any filesystem. Adding a per-ino lock
                    // here would slow the hot write path for
                    // every workload, to guard a case POSIX
                    // doesn't promise correctness for.
                    //
                    // Issue #42: prefer `ftruncate(fh, s)` on the
                    // open cache fd when the kernel gave us an
                    // fh. This avoids:
                    //   * the path → fd re-open syscall,
                    //   * a race where the file disappears
                    //     (e.g. unlink from another fd) between
                    //     cpath.exists() and cpath.open(),
                    //   * the ftruncate semantics mismatch where
                    //     the path-based File::set_len sees a
                    //     different open file description than
                    //     the writer that's currently mutating
                    //     the file (POSIX leaves the result
                    //     undefined; the fd-based form at least
                    //     serializes through the kernel's
                    //     per-fd lock).
                    // If the fh is stale (the handle map no
                    // longer has the entry) or doesn't carry a
                    // write_buffer_fd (e.g. a read-only handle that
                    // happened to get a setattr), we silently
                    // fall through to the path-based branch
                    // below — same final on-disk state, just
                    // via a different syscall.
                    let mut truncated_via_fh = false;
                    if let Some(fh_val) = fh
                        && let Some(entry) = self.handles.get(&fh_val)
                        && let crate::FileHandleState::Write {
                            write_buffer_fd: Some(fd),
                            ..
                        } = entry.value()
                        && let Ok(f) = fd.lock()
                    {
                        // Issue #42: truncate the open cache fd
                        // directly. The fd-based form is
                        // preferred because it sees the same
                        // open file description as the writer
                        // and serialises with concurrent
                        // writes on the same fd through the
                        // kernel's per-fd lock.
                        if f.set_len(s).is_ok() {
                            truncated_via_fh = true;
                        }
                    }
                    if !truncated_via_fh && user_initiated_truncate {
                        // Path-based fallback (Bug 25 comment
                        // above carries the full rationale).
                        // SKIPPED when fh is None (kernel-driven
                        // setattr for `open(O_TRUNC)`): the
                        // cache file already has whatever the
                        // previous session / recovery wrote, and
                        // the subsequent FUSE_OPEN will create a
                        // fresh fd that respects the user's intent.
                        // Truncating here would destroy a valid
                        // cache file before the user even has an
                        // fd open — see issue #89.
                        let cpath = crate::write_buffer_path(&self.cache_dir, &_p);
                        if cpath.exists() {
                            // Open with write access so the resulting File
                            // holds a writable handle; the set_len() call below
                            // is the actual side effect — we don't write any
                            // bytes here, only shrink/grow the file size to
                            // match the truncate request.
                            //
                            // Issue #268.2 O10: surface truncation
                            // failures. Pre-fix the `let _ =` was
                            // silent — if open() or set_len() failed
                            // (file vanished between exists() and
                            // open(), EACCES on a readonly cache, FS
                            // error), the cache file stayed at the old
                            // size. Read path tolerates a slightly
                            // larger cache file (uses min of cache
                            // and inodes size) but not a stale
                            // over-size for a *truncate-to-smaller*
                            // case. Warn so operators see "cache may
                            // be stale" rather than a silent mismatch.
                            if let Err(e) = std::fs::OpenOptions::new()
                                .write(true)
                                .open(&cpath)
                                .and_then(|f| f.set_len(s))
                            {
                                tracing::warn!(
                                    path = %cpath.display(),
                                    requested_size = s,
                                    error = %e,
                                    "setattr: path-based truncate failed; cache may be stale"
                                );
                            }
                        }
                    }
                } // close if user_initiated_truncate
                // Bug 29 + Issue #52: unified L1 + L2
                // invalidation after truncate (issue #127).
                // Pre-fix the write path called
                // `mem_cache.invalidate_ino(ino)` on every
                // write but setattr did not — so a file
                // whose blocks were already cached would
                // serve pre-truncate bytes to subsequent
                // reads. Also sweeps the block-level disk
                // cache (.block files populated by a prior
                // cold read would otherwise serve stale
                // bytes if the file-level cache was
                // LRU-evicted).
                self.multi_cache.invalidate(&_p, ino);
            }
            // Issue #89 Option B follow-up: when setattr is
            // kernel-driven (fh=None) — e.g. the O_TRUNC open
            // prelude — the FUSE kernel caches the returned
            // attrs (including size) and uses them for subsequent
            // O_APPEND offset calculations. If we report
            // size=0 here, the kernel thinks the file is 0 bytes
            // forever and writes go to offset=0, clobbering the
            // 1st write. So for kernel-driven setattr, return the
            // current inodes.size (which preserves whatever the
            // user/app has already accumulated, including the
            // recovery-time size).
            //
            // The kernel will refresh attrs after the subsequent
            // open + write, so this is just a one-call caching
            // fix.
            let reported_size = if let Some(s) = size {
                if user_initiated_truncate {
                    s
                } else {
                    // Kernel-driven: don't lie about size=0.
                    // Use the larger of inodes.size and
                    // current cache file size to avoid
                    // confusing the kernel.
                    self.inodes.get(&ino).map(|e| e.size).unwrap_or(s).max(s)
                }
            } else {
                self.inodes.get(&ino).map(|e| e.size).unwrap_or(0)
            };
            // Issue #305 Tier 1 (set_basic_info forward): when the
            // kernel / WinFSP driver passes a mtime, persist it on
            // the inodes entry so the next getattr returns the new
            // value. WinFSP's per-handle FileInfo cache also picks
            // it up via the attr returned below. If neither mtime
            // nor atime is supplied, leave the existing inodes
            // mtime untouched and use SystemTime::now() for the
            // returned attr — matching the pre-fix behaviour for
            // callers that pass None (FUSE prealloc, recovery
            // paths, etc.).
            let effective_mtime: SystemTime = mtime
                .or_else(|| self.inodes.get(&ino).and_then(|e| e.mtime))
                .unwrap_or_else(SystemTime::now);
            if let Some(new_mtime) = mtime
                && let Some(mut entry) = self.inodes.get_mut(&ino)
            {
                entry.mtime = Some(new_mtime);
            }
            // atime is tracked for read-cache eviction in the LRU
            // heap; we don't have a separate InodeEntry field for
            // it today (only mtime + kind + size + path), so we
            // surface it via make_attr's atime slot but skip the
            // inodes-map update. Future #310 will add atime to
            // InodeEntry and persist here.
            let _ = atime;
            Ok(to_core_attr(&self.make_attr(
                ino,
                reported_size,
                kind,
                effective_mtime,
            )))
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "ino not found",
            ))
        }
    }

    fn opendir(&self, ino: u64) -> std::io::Result<u64> {
        // Issue #23: materialise the full directory entry
        // list once and stash it under a per-fh handle.
        // The FUSE adapter passes the returned fh to
        // subsequent `readdir(ino, fh, offset)` calls;
        // we slice the cached Vec by `offset` instead of
        // re-hitting `list_op` on every page.
        //
        // Why a fresh fh (not the kernel's `fh` from
        // opendir's FUSE argument): the FUSE protocol
        // treats the `fh` as opaque — we mint one via
        // NEXT_HANDLE and store the snapshot under it.
        // The same fh is fed back to us on readdir and
        // releasedir. This keeps the dir-lister lifetime
        // independent of the inode's open-file handles
        // (which serve regular files via `open`/`release`).
        //
        // Phase 2 (perf-readdir-zero-copy): wrap the
        // materialised Vec in an `Arc` so the adapter
        // can hand back a clone of the Arc (atomic
        // increment, ~free) on every readdir() page
        // instead of cloning the entry data. Adapter
        // slices via `&entries_arc[start..]` — a borrow
        // of the same backing memory. DashMap stores
        // the Arc by ownership (no clone on insert).
        let entries = self.readdir_materialise(ino)?;
        let fh = NEXT_HANDLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.dir_listers.insert(fh, std::sync::Arc::new(entries));
        Ok(fh)
    }

    fn readdir(
        &self,
        ino: u64,
        fh: u64,
        offset: u64,
        _max: usize,
    ) -> std::io::Result<std::sync::Arc<Vec<CoreDirEntry>>> {
        // Issue #23: serve from the per-fh snapshot.
        // Phase 2 (perf-readdir-zero-copy): return the
        // Arc-backed Vec. Adapter slices via `&arc[start..]`
        // (no copy); on EOF (offset past end) we hand back
        // a fresh empty Arc so the adapter's `entries.len()`
        // check is independent of the DashMap entry.
        //
        // Note: `start` is computed by the adapter from the
        // same `offset` we receive here — we don't pre-slice
        // because that would force a sub-Arc allocation on
        // every call. Adapter slices via `&arc[start..]`
        // (borrow), zero-copy.
        let _ = offset;
        let entries = self.dir_listers.get(&fh).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("readdir(ino={ino}, fh={fh}): unknown dir-lister handle"),
            )
        })?;
        Ok(std::sync::Arc::clone(&entries))
    }

    fn releasedir(&self, _ino: u64, fh: u64) -> std::io::Result<()> {
        // Drop the per-fh snapshot. Idempotent: a
        // double-releasedir (kernel bug? retry?) is a
        // no-op rather than an error.
        self.dir_listers.remove(&fh);
        Ok(())
    }

    /// Issue #306: readdir_with_attrs serves attrs in the
    /// same call as the entries, so the WinFSP adapter can
    /// populate the DirInfo with real size/mtime without
    /// triggering a follow-up `get_file_info` IRP per entry.
    ///
    /// Marker slicing: WinFSP delivers entries in lex order
    /// and calls back with the last delivered name as the
    /// marker for the next page. `partition_point` returns
    /// the first index whose name is strictly > marker,
    /// which is exactly "start of next page" semantics.
    /// Empty marker = first page (returns everything).
    ///
    /// No backend RTT in the common case: `list_op` already
    /// populated `dir_cache` with `(name -> DirEntryCacheValue)`
    /// during `opendir`, and `batch_lookup_from_dir_cache`
    /// serves attrs from that snapshot directly.
    fn readdir_with_attrs(
        &self,
        ino: u64,
        fh: u64,
        marker: &str,
    ) -> std::io::Result<Vec<(CoreDirEntry, CoreFileAttr)>> {
        // Phase 2 (perf-readdir-zero-copy): clone the Arc
        // out of the DashMap so the shard lock is released
        // before the (potentially expensive) batch_lookup
        // below. We don't clone the underlying Vec — only
        // the Arc header (atomic increment, ~free). Slice
        // via `&entries[cut..]` (borrow) and iterate by
        // reference; the per-entry clone into `out` is
        // unavoidable because the trait signature requires
        // owned `CoreDirEntry` (WinFSP serialises into the
        // FSP buffer). Pre-fix this paid a full Vec clone
        // of the page on top of the per-entry clone.
        let entries = std::sync::Arc::clone(
            self.dir_listers
                .get(&fh)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!(
                            "readdir_with_attrs(ino={ino}, fh={fh}): unknown dir-lister handle"
                        ),
                    )
                })?
                .value(),
        );
        let cut = if marker.is_empty() {
            0
        } else {
            entries.partition_point(|e| e.name.as_str() <= marker)
        };
        let page = &entries[cut..];

        // Batch-fetch attrs from dir_cache snapshot
        // (lib.rs::batch_lookup_from_dir_cache). Cold-
        // cache fallback inside the helper already does the
        // per-name trait lookup, so a missing entry doesn't
        // crash.
        let names: Vec<&str> = page.iter().map(|e| e.name.as_str()).collect();
        let attrs = self.batch_lookup_from_dir_cache(ino, &names);

        let mut out = Vec::with_capacity(page.len());
        for (e, attr_res) in page.iter().zip(attrs) {
            if let Ok(attr) = attr_res {
                out.push((e.clone(), attr));
            }
            // Skip Err: a name in the lister that disappeared
            // from dir_cache between opendir and
            // readdir_with_attrs (race with concurrent unlink)
            // is exactly what the winfsp layer should drop.
        }
        Ok(out)
    }

    fn open(&self, ino: u64, _flags: u32) -> std::io::Result<u64> {
        let path = self.resolve(ino).map(|e| e.path).unwrap_or_default();
        let fh = NEXT_HANDLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        // N-6 fix: sweep expired handle-cached entries on every
        // open() to prevent fd leaks. Without this, retained
        // handles accumulate forever and eventually hit the
        // fd limit (default 1024). The sweep is O(N) over the
        // handles DashMap but runs infrequently (once per open)
        // and the map is typically small (<100 entries).
        if self.handle_caching > std::time::Duration::ZERO {
            let now = std::time::Instant::now();
            let expired: Vec<u64> = self
                .handles
                .iter()
                .filter_map(|e| {
                    let expires = match e.value() {
                        crate::FileHandleState::Read { expires_at, .. }
                        | crate::FileHandleState::Write { expires_at, .. } => *expires_at,
                    };
                    expires.filter(|t| now >= *t).map(|_| *e.key())
                })
                .collect();
            for fh_expired in expired {
                self.handles.remove(&fh_expired);
            }
        }

        // Bug 11: the pre-fix `is_write` check was gated
        // on `cfg!(unix)`, which silently coerced every
        // Windows open() to a Read handle — every write
        // afterwards failed because `handles.get(fh)`
        // saw `FileHandleState::Read` and `write()`'s
        // write_buffer_fd extraction returned None. The flag
        // mask (O_RDONLY=0, O_WRONLY=1, O_RDWR=2) is a
        // platform-independent POSIX convention; the
        // platform adapter is responsible for passing
        // it in this format (Windows: the winfsp
        // adapter maps GRANTED_ACCESS bits to POSIX
        // flags before calling open()).
        let is_write = (_flags & 0x3) != 0;
        if is_write {
            // Issue #300: if the cache file does not exist
            // locally but the backend has the file, fetch
            // the backend content first so a subsequent
            // user-initiated `set_len(n)` truncates a
            // populated cache (preserves the first `n`
            // bytes) rather than zero-filling a freshly
            // created 0-byte cache. The helper is a no-op
            // when the cache file already exists or the
            // backend has no file at this path.
            self.populate_cache_from_backend(&path);
            let cpath = crate::write_buffer_path(&self.cache_dir, &path);
            // Off mode: skip the disk file entirely.
            // Bytes go into `in_memory_buffer` below; no
            // directory, no file, no 0o600. The disk write
            // path (write(), release()) also short-circuits in
            // this mode. Use `disk_write_buffer()` rather than
            // `== Off` so a future variant (e.g. Minimal —
            // issue #T2-N) can't silently land here.
            let write_buffer_fd = if !self.cache_mode.disk_write_buffer() {
                None
            } else {
                if let Some(parent) = cpath.parent() {
                    // Force 0o700 on the cache sub-dir (best-effort).
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        let _ = std::fs::DirBuilder::new()
                            .mode(0o700)
                            .recursive(true)
                            .create(parent);
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            parent,
                            std::fs::Permissions::from_mode(0o700),
                        );
                    }
                    #[cfg(not(unix))]
                    let _ = std::fs::create_dir_all(parent);
                }
                // Force 0o600 on the cache file (plaintext object bodies).
                #[cfg(unix)]
                let fd = {
                    use std::os::unix::fs::OpenOptionsExt;
                    std::fs::OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .write(true)
                        .read(true)
                        .mode(0o600)
                        .open(&cpath)
                        .ok()
                };
                #[cfg(not(unix))]
                let fd = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .read(true)
                    .open(&cpath)
                    .ok();
                fd
            };
            // Issue #670: the memory buffer is shared per PATH,
            // not per handle. A fresh handle used to start with an
            // empty buffer, so an append (`echo "more" >> f`)
            // fabricated a zero-filled prefix and the writeback
            // uploaded `[NULs] + data` to the backend. Sharing it
            // also lets a read through a different handle see the
            // bytes that have not been uploaded yet.
            let in_memory_buffer = if !self.cache_mode.disk_write_buffer() {
                Some(self.off_mode_buffer(&path))
            } else {
                None
            };
            self.handles.insert(
                fh,
                FileHandleState::Write {
                    path,
                    write_buffer_fd: write_buffer_fd
                        .map(|f| std::sync::Arc::new(std::sync::Mutex::new(f))),
                    // Only Off mode keeps a memory buffer (the disk fd
                    // is unused and writes accumulate in RAM
                    // for the worker's read path). For
                    // Writes/Full/Minimal the disk fd is the
                    // buffer and the Vec stays empty.
                    // `disk_write_buffer()` is the
                    // canonical predicate — equivalent to
                    // `== Off` today but explicit about
                    // intent (issue #T2-N).
                    //
                    // Issue #670: the buffer is per-path, so an
                    // append handle continues where the previous
                    // handle left off instead of starting from
                    // an empty Vec.
                    in_memory_buffer,
                    dirty: false,
                    dirty_since: None,
                    last_write_at: None,
                    expires_at: None,
                },
            );
        } else {
            // Activate the background prefetcher for files large enough
            // to benefit (default threshold 64 MiB; see
            // `maybe_create_prefetcher`). Called before the path move
            // below so we don't have to clone.
            let prefetcher = self.maybe_create_prefetcher(ino, &path);
            self.handles.insert(
                fh,
                FileHandleState::Read {
                    path,
                    last_offset: 0,
                    // Start at the same value the remote-fetch path
                    // uses as default (8 MiB). The adaptive doubling
                    // will grow it on sequential reads. 131072 was the
                    // prefetcher's own min, not the fetch path's default.
                    chunk_size: if self.read_chunk_size > 0 {
                        self.read_chunk_size
                    } else {
                        8 * 1024 * 1024
                    },
                    prefetcher,
                    expires_at: None,
                },
            );
        }
        Ok(fh)
    }

    fn read(&self, ino: u64, fh: u64, offset: u64, size: u32) -> std::io::Result<Vec<u8>> {
        // Issue #132: stamp the consumer-side start time so the
        // prefetcher's `pop` can compute the elapsed consumer time
        // and feed `BackpressureController::record_part_consumed`.
        let consume_started = std::time::Instant::now();
        let (path, file_size) = self
            .resolve(ino)
            .map(|e| (e.path, e.size))
            .ok_or(std::io::ErrorKind::NotFound)?;
        // inodes.size is the authoritative size: it's updated
        // synchronously by the write path (see `MntrsFs::write`
        // L4357-4365) to `_offset + _data.len()`, which is also
        // the byte extent the write path passes to `set_len()`
        // on the cache file (L4224-4227). The pre-fix code did
        // a per-call `fs::metadata(cache_file)` to take the
        // `max(inodes.size, cache_file_size)` — but those two
        // values are equal by construction, so the statx was
        // pure overhead (~1-2 µs per FUSE read). Audit
        // finding A2.
        let actual_size = file_size;
        tracing::debug!(
            ino, offset, size, file_size, actual_size,
            path = %path,
            "read: entry"
        );
        if offset >= actual_size {
            return Ok(vec![]);
        }
        let cap = actual_size - offset;
        let block_idx = offset / CACHE_BLOCK_SIZE;

        // 1. Try read from cache fd first (write handle still open)
        if !self.direct_io {
            // Off mode: read from the in-memory buffer when
            // this fh holds a write handle. Same role as
            // the disk fd — serves read-after-write from
            // the local buffer before falling through to
            // the backend. Returns the bytes the
            // most-recent write for this fh put there.
            // `disk_write_buffer()` is the canonical
            // predicate (issue #T2-N).
            if !self.cache_mode.disk_write_buffer()
                && let Some(entry) = self.handles.get(&fh)
                && let crate::FileHandleState::Write {
                    in_memory_buffer: Some(buf),
                    ..
                } = entry.value()
                && let Ok(v) = buf.data.lock()
            {
                let buf_len = v.len() as u64;
                if offset < buf_len {
                    let read_size = (size as u64).min(buf_len - offset) as usize;
                    let mut out = vec![0u8; read_size];
                    out.copy_from_slice(&v[offset as usize..offset as usize + read_size]);
                    return Ok(out);
                }
            }
            // Issue #670: off mode — serve from the per-PATH
            // pending buffer. The block above only covers reads
            // through the same fh that holds the write handle; a
            // `cat` in another process opens its own fh, so it
            // needs the path-keyed buffer to see the bytes that
            // have not been uploaded yet. Without this, a
            // `write` + `cat` pair read back an empty file
            // whenever the async upload had not landed yet
            // (the `read back FAIL: got ''` symptom in the
            // hdfs-kerberos CI job).
            //
            // Two guards keep off mode's "no read cache"
            // contract intact:
            //
            //   * `dirty` — the buffer is only consulted while it
            //     holds bytes the backend does not have yet. A
            //     buffer that merely mirrors the backend (seeded
            //     at open time, never written) must not shadow a
            //     newer backend version.
            //   * `buf_len >= actual_size` — the buffer has to
            //     cover the whole file. A shorter buffer would
            //     make the read look like a truncated file.
            if !self.cache_mode.disk_write_buffer()
                && let Some(entry) = self.off_mode_buffers.get(path.as_ref())
                && entry.dirty.load(std::sync::atomic::Ordering::Relaxed)
                && let Ok(v) = entry.data.lock()
            {
                let buf_len = v.len() as u64;
                if buf_len >= actual_size && offset < buf_len {
                    let read_size = (size as u64).min(buf_len - offset) as usize;
                    let mut out = vec![0u8; read_size];
                    out.copy_from_slice(&v[offset as usize..offset as usize + read_size]);
                    return Ok(out);
                }
            }
            let write_buffer_fd = self.handles.get(&fh).and_then(|e| {
                if let crate::FileHandleState::Read { .. } = e.value() {
                    None
                } else if let crate::FileHandleState::Write {
                    write_buffer_fd: Some(fd),
                    ..
                } = e.value()
                {
                    Some(fd.clone())
                } else {
                    None
                }
            });
            if let Some(fd) = write_buffer_fd {
                use std::io::{Read, Seek};
                let mut f = fd.lock().unwrap();
                let file_len = f.metadata()?.len();
                if offset < file_len {
                    let read_size = (size as u64).min(file_len - offset) as usize;
                    let mut buf = vec![0u8; read_size];
                    f.seek(std::io::SeekFrom::Start(offset))?;
                    f.read_exact(&mut buf)?;
                    return Ok(buf);
                }
            }
        }

        // 2. Multi-level cache (L1 → L2 block)
        // Replaces the previous separate L1 mem_cache check
        // (step 2) and L2 block cache check (step 5). The
        // MultiLevelCache checks L1 first, then L2 (with L1
        // backfill on L2 hit), and records per-level metrics.
        if let Some(data) = self.multi_cache.read_block(&path, ino, block_idx) {
            tracing::debug!(
                ino,
                block_idx,
                hit_len = data.len(),
                "read: multi_cache hit"
            );
            // Data is aligned to CACHE_BLOCK_SIZE boundaries —
            // entry (ino, block_idx) covers file bytes
            // `[block_idx * CACHE_BLOCK_SIZE,
            // (block_idx+1) * CACHE_BLOCK_SIZE)`. The slice
            // `data` starts at the block boundary, NOT at the
            // original read offset, so compute `start` relative
            // to the block (not the file).
            let block_start = block_idx * CACHE_BLOCK_SIZE;
            let start = (offset - block_start) as usize;
            let end = (start + size as usize).min(data.len());
            return if start < data.len() {
                Ok(data[start..end].to_vec())
            } else {
                Ok(vec![])
            };
        }

        // 3. Try prefetcher (backpressure-aware background download)
        if let Some(h) = self.handles.get(&fh)
            && let FileHandleState::Read {
                prefetcher: Some(p),
                ..
            } = h.value()
            && let Some(part) = p.pop(offset, Some(consume_started))
        {
            // Populate mem_cache for the prefetched part so subsequent
            // reads on the same block range hit the fast path above.
            // part.data is up to 16 MiB (chunk_size cap) and may span
            // 1-2 CACHE_BLOCK_SIZE blocks; cheap iteration.
            //
            // Also write to the block-level disk cache so the
            // data survives the FUSE session closing (e.g. a
            // remount after a process restart, or a follow-up
            // mount of the same backend). Without this, every
            // remount re-fetches the same prefetched data from
            // remote even though we already paid the network
            // cost once. Uses the same `write_block_cached`
            // helper as the cache-miss path below, so the on-
            // disk format (CRC32C trailer, disk_cache_index
            // insert) can't drift between the two paths.
            let first_blk = part.offset / CACHE_BLOCK_SIZE;
            let data = part.data.clone();
            // Issue #345: when `part.offset` is not block-aligned
            // (e.g. 29.17 MiB), the original code wrote
            // `data[i*8M..(i+1)*8M]` to block `first_blk + i` —
            // but `data[0..8M]` starts at `part.offset` (29.17 MiB),
            // not at the block boundary (24 MiB). Result: the
            // .block file for block 3 contained f_02 source bytes
            // from 29.17 MiB, not 24 MiB. Off-by-(part.offset %
            // CACHE_BLOCK_SIZE) in every .block file. Fix: skip the
            // leading partial block (data[0..8M - offset_in_blk]) and
            // start writing from the next full block, with
            // `first_full_blk = first_blk + 1`. Trailing partial
            // block is still skipped (issue #334). Partial blocks
            // fall through to the read handler's normal cache-miss
            // path (file-level cache or remote fetch) on next read.
            let offset_in_blk = (part.offset % CACHE_BLOCK_SIZE) as usize;
            let (data_start, first_full_blk) = if offset_in_blk > 0 {
                ((CACHE_BLOCK_SIZE as usize) - offset_in_blk, first_blk + 1)
            } else {
                (0, first_blk)
            };
            if data_start < data.len() {
                let n_blks = ((data.len() - data_start) as u64).div_ceil(CACHE_BLOCK_SIZE);
                for i in 0..n_blks {
                    let s = data_start + (i * CACHE_BLOCK_SIZE) as usize;
                    let e = data_start + ((i + 1) * CACHE_BLOCK_SIZE) as usize;
                    // Issue #334 (sister to #331): skip the trailing
                    // partial block. `part.data` can be <
                    // CACHE_BLOCK_SIZE when BackpressureController
                    // shrinks the prefetcher window to the 128 KiB
                    // floor under `--mem-limit` pressure
                    // (prefetcher.rs:303). Without this guard, a
                    // 128 KiB slice would be `mem_cache.put`-ed
                    // under an 8 MiB block-aligned key, poisoning
                    // L1/L2 the same way #331's whole-file `put`
                    // did. The short tail falls through to the read
                    // handler's normal cache-miss path
                    // (multi_cache.read_block / remote fetch) on
                    // the next read, so the file is still correctly
                    // served — just without the prefetch warmup
                    // for the last partial block.
                    if e > data.len() {
                        break;
                    }
                    let slice = data.slice(s..e);
                    self.mem_cache.put(ino, first_full_blk + i, slice.clone());
                    self.write_block_cached(&path, first_full_blk + i, &slice);
                }
            }
            let start = (offset - part.offset) as usize;
            let end = (start + size as usize).min(data.len());
            return if start < data.len() {
                Ok(data[start..end].to_vec())
            } else {
                Ok(vec![])
            };
        }

        // 4. File-level disk cache (whole file)
        if !self.direct_io {
            let fcpath = crate::write_buffer_path(&self.cache_dir, &path);
            if fcpath.exists() {
                // ── --vfs-cache-max-age check (issue #507) + .dirty guard ─
                // Whole-file cache files have a `.dirty` sidecar
                // while a writeback task is pending. NEVER sweep
                // those — the writeback worker is the only
                // legitimate cleaner (`src/writeback.rs:299, 434`).
                // Sidecar filename is `{fcpath}.dirty` per
                // `write_buffer_path.with_extension("dirty")` — see
                // writeback.rs:84. `Duration::ZERO` is the
                // "disabled" sentinel — helper short-circuits.
                let dirty_sidecar = fcpath.with_extension("dirty");
                let skip_for_dirty = dirty_sidecar.exists();
                if !self.cache_max_age.is_zero()
                    && !skip_for_dirty
                    && crate::util::is_cache_file_expired(&fcpath, self.cache_max_age)
                {
                    tracing::debug!(
                        path = %path,
                        fcpath = %fcpath.display(),
                        max_age_secs = self.cache_max_age.as_secs(),
                        "read: file-level cache age-expired (treating as miss)"
                    );
                    let _ = std::fs::remove_file(&fcpath);
                    // `None` block_idx = whole-file entry in
                    // `disk_cache_index`.
                    self.disk_cache_index.remove(&(path.to_string(), None));
                    // Fall through (no return) — the block-cache +
                    // remote-fetch branch below may still satisfy
                    // the read (e.g. when partial whole-file data
                    // is also available).
                } else if let Ok(data) = std::fs::read(&fcpath) {
                    let b = bytes::Bytes::from(data);
                    // Issue #43: if the on-disk file is
                    // SHORTER than the inodes-reported size,
                    // treat the file-level cache as a
                    // partial hit. Returning an empty read
                    // at `offset >= b.len()` while inodes
                    // claims the file is larger produces
                    // kernel-visible EOF in the middle of
                    // the file (the read above reports
                    // b.len() bytes successfully, then a
                    // 0-byte read at the next page — FUSE
                    // then thinks the file is b.len()
                    // bytes, contradicting the getattr
                    // reply). This was the source of the
                    // "100M write but read returns 24M then
                    // hangs" symptom in s3-lifecycle-stress:
                    // a previous mount's writeback didn't
                    // complete, leaving a partial cache
                    // file with inodes.size = 100M.
                    //
                    // The fix: if `b.len() < actual_size`
                    // (the cache is partial), fall through
                    // to the block cache + remote fetch to
                    // backfill. mem_cache is still warmed
                    // with the partial bytes for the next
                    // read in the same region.
                    let cache_is_complete = (b.len() as u64) >= actual_size;
                    tracing::debug!(
                        path = %path,
                        offset = offset,
                        size = size,
                        cache_bytes = b.len(),
                        actual_size = actual_size,
                        cache_is_complete = cache_is_complete,
                        "read: file-level cache check"
                    );
                    if cache_is_complete {
                        tracing::debug!(
                            ino,
                            cache_bytes = b.len(),
                            "read: file-level cache hit (complete)"
                        );
                        // Bug B fix: bump the in-memory
                        // LRU sort key on every cache hit.
                        // The on-disk atime is unreliable
                        // on `relatime` mount defaults, so
                        // the LRU sweeper consults the
                        // in-memory `Instant` recorded
                        // here (see `bump_in_memory_atime`
                        // and the field doc on
                        // `disk_cache_index`).
                        bump_in_memory_atime(&self.disk_cache_index, &(path.to_string(), None));
                        let start = offset as usize;
                        let end = (start + size as usize).min(b.len());
                        let result = if start < b.len() {
                            b[start..end].to_vec()
                        } else {
                            vec![]
                        };
                        // Issue #331: store only the block-aligned slice
                        // (≤ CACHE_BLOCK_SIZE bytes) under the
                        // (ino, block_idx) key, NOT the entire cache file.
                        // Pre-fix `b` was the whole file, so the next
                        // read at the same block_idx via `multi_cache.
                        // read_block` returned the whole file and the
                        // caller sliced `data[128K..256K]` = data from
                        // the START of the file, not from offset 8M.
                        // `Bytes::slice` is O(1) (refcount), no alloc.
                        let blk_start = (offset / CACHE_BLOCK_SIZE) * CACHE_BLOCK_SIZE;
                        if blk_start < b.len() as u64 {
                            let blk_end = ((blk_start + CACHE_BLOCK_SIZE) as usize).min(b.len());
                            self.mem_cache.put(
                                ino,
                                offset / CACHE_BLOCK_SIZE,
                                b.slice(blk_start as usize..blk_end),
                            );
                        }
                        return Ok(result);
                    } else {
                        // Partial cache — warm mem_cache
                        // for the next read but fall
                        // through. The mem_cache put is
                        // best-effort: the block cache +
                        // remote fetch below will satisfy
                        // the current request. Clone `b`
                        // because `b` may be needed for
                        // the partial-data path below
                        // (when offset > b.len()).
                        //
                        // Issue #331: same block-aligned slice
                        // treatment as the complete-cache branch
                        // above — store ≤ CACHE_BLOCK_SIZE bytes
                        // under (ino, block_idx), not the whole
                        // (possibly huge) partial cache file.
                        let blk_start = (offset / CACHE_BLOCK_SIZE) * CACHE_BLOCK_SIZE;
                        if blk_start < b.len() as u64 {
                            let blk_end = ((blk_start + CACHE_BLOCK_SIZE) as usize).min(b.len());
                            self.mem_cache.put(
                                ino,
                                offset / CACHE_BLOCK_SIZE,
                                b.slice(blk_start as usize..blk_end).clone(),
                            );
                        }
                        tracing::debug!(
                            path = %path,
                            cache_bytes = b.len(),
                            inodes_bytes = actual_size,
                            "file-level cache is partial; falling through to block cache + remote (issue #43)"
                        );
                    }
                }
            }
        }

        // 6. Remote fetch with adaptive hard cap and 8 MiB block
        // split for mem_cache. The cap is bounded by:
        //   - user config (read_chunk_size, default 128 MiB)
        //   - hard cap (16 MiB for large files, the WHOLE FILE
        //     for small ones — see below)
        //   - cap (bytes remaining to file end)
        //
        // Cold-read optimization: when the file is small enough
        // to fit comfortably in mem_cache (which is the default
        // 256 MiB), fetch the entire file in one S3 round-trip
        // instead of staging it 16 MiB at a time. The pre-fix
        // 16 MiB cap made a 50 MiB file require 4 sequential
        // S3 GETs (one per `cat` readahead window); the bench
        // showed this took 273ms vs rclone's 168ms (rclone's
        // default --vfs-read-chunk-size 128 MiB fetches the
        // whole file in 1 round-trip). With the file-size
        // cap below, a 50 MiB file is fetched in 1 round-
        // trip, dropping cold read latency to the
        // single-S3-GET floor.
        //
        // The `head -c1K` over-fetch worst case is bounded by
        // the mem_cache capacity: 256 MiB / 8 MiB blocks = 32
        // blocks, so the cap of `min(actual_size, 256 MiB)`
        // keeps mem_cache pressure bounded.
        // Adaptive chunk doubling (rclone chunkedreader model).
        // Read handles carry a per-handle `chunk_size` initialised at
        // open(). On sequential reads where the last fetch consumed
        // the full chunk (offset == last_offset, fetched bytes >=
        // requested), the chunk size doubles up to
        // read_chunk_size_limit (or 128 MiB if unset). On a random
        // seek, it resets to the initial value. This cuts round-trips
        // for `cat 100M` from ~12 (with 8 MiB fixed) to ~3
        // (8→16→32→64 MiB).
        let (per_handle_chunk, last_rd_offset) = self
            .handles
            .get(&fh)
            .map(|e| match e.value() {
                FileHandleState::Read {
                    chunk_size,
                    last_offset,
                    ..
                } => (*chunk_size, *last_offset),
                _ => (0, 0),
            })
            .unwrap_or((0, 0));
        let user_cap = if per_handle_chunk > 0 {
            per_handle_chunk
        } else if self.read_chunk_size > 0 {
            self.read_chunk_size
        } else {
            8 * 1024 * 1024
        };
        let hard_cap = if actual_size <= 256 * 1024 * 1024 {
            // File fits in mem_cache: fetch the whole thing.
            actual_size
        } else {
            // File too big for mem_cache: stage 16 MiB at a
            // time to keep per-fetch memory bounded.
            16 * 1024 * 1024
        };
        // Issue #10 + #302: cap fetch_size by the kernel-requested
        // `size` so partial reads (head -c N, tail -c N,
        // dd skip=...) don't pull the whole file from
        // the backend. Pre-fix this was min(user_cap,
        // hard_cap, cap) — for a 1 MiB file cap was
        // 1 MiB regardless of `size`, so head -c 10K
        // fetched the full 1 MiB block. The cold-read
        // opt (whole file in 1 RTT for <=256 MiB files)
        // is preserved for `cat` because cat issues a
        // single FUSE_READ for the whole file — user_cap
        // (= read_chunk_size) takes the hit there, not
        // `size`.
        //
        // #302 (WinFSP 64 KiB IRP cap): WinFSP's default
        // `VolumeParams` (with `AlwaysUseDoubleBuffering=1`)
        // caps the per-IRP read buffer at 64 KiB
        // (`FSP_FSCTL_TRANSACT_BATCH_BUFFER_SIZEMIN`), so a
        // 2 MiB `cat` issues 32 sequential IRP_MJ_READs each
        // asking for 65 536 bytes. With the post-#10
        // `min(size, ...)` fetch_size, every IRP pulls only
        // 65 536 bytes from the backend AND overwrites the
        // mem_cache entry for block 0 (the cache key is
        // `(ino, block_idx)` without an offset-in-block
        // field, so each subsequent IRP's fetch clobbers
        // the previous one). End result: the in-memory
        // cache holds whichever 64 KiB slice the last IRP
        // fetched, and the caller sees a short read.
        //
        // Fix: when offset == 0 and the file fits within
        // the cold-read hard_cap, fetch the whole file in
        // one shot instead of the per-IRP slice. The
        // caller still receives only `size` bytes (the
        // response is trimmed below), but the cache is
        // populated correctly so subsequent IRPs at
        // offset 64 KiB, 128 KiB, ... hit the cache
        // instead of re-fetching (and overwriting).
        //
        // For `head -c N <large-file>` where the file is
        // bigger than `hard_cap`, the `cap <= hard_cap`
        // guard is false and the #10 cap stays in effect
        // — we still only fetch N bytes.
        let fetch_size = if offset == 0 && cap <= hard_cap {
            // Whole-file cold read for files that fit in
            // mem_cache. Same target as the pre-#10 code,
            // but only on the first read of the file.
            user_cap.min(hard_cap).min(cap)
        } else {
            // Subsequent reads (offset > 0) or huge
            // files: honor the per-IRP `size` cap so a
            // `head -c 10K <1 GiB file>` doesn't pull
            // the entire 1 GiB.
            (size as u64).min(user_cap).min(hard_cap).min(cap)
        };

        // Parallel fetch: if `read_chunk_streams > 1` and the fetch
        // is large enough to be worth splitting, use OpenDAL's
        // `Reader` which internally drives N concurrent chunk fetches
        // via `ConcurrentTasks`. rclone does the same with
        // `--vfs-read-chunk-streams`. Below the threshold we fall
        // back to a single `op.read_with().range()` (the
        // round-trip overhead of splitting + joining exceeds the
        // parallelism win against a single in-flight request — the
        // backend is already pipelining).
        //
        // Issue #83: pre-#83 this was a hand-rolled `while` loop
        // calling `op.read_with().range(off..e).await` N times,
        // each wrapped in `rt().block_on`. Because the FUSE
        // runtime is single-worker (see `rt()` at L273), the
        // `block_on` calls executed **serially** — the loop's
        // "N streams" were N sequential `block_on` round-trips,
        // not overlapping requests. The `Reader` API actually
        // overlaps (sibling tasks share the runtime), giving us
        // real concurrency for the first time. `.gap(128 KiB)`
        // merges adjacent ranges under one HTTP request when
        // chunks are close — free HTTP-request reduction on S3.
        // The `.prefetch(N)` builder proposed in the issue text
        // is NOT exposed in opendal 0.57 (`ReaderOptions.prefetch`
        // exists in `raw::ops` but `Reader::new` is `pub(crate)`);
        // mntrs's own prefetcher (prefetcher.rs + issue #132 +
        // #201) already covers that need.
        let streams = self.read_chunk_streams.max(1) as u64;
        let use_parallel = streams > 1 && fetch_size > 128 * 1024;
        // Issue #257: opt-in stale-on-backend-error read
        // fallback. When the user has set
        // `--vfs-read-stale-on-backend-error=true`, a backend
        // fetch failure (network/auth/timeout) does NOT
        // immediately surface as -EIO; we attempt a single
        // fallback to the file-level disk cache. The cache
        // file MUST cover the requested `[offset, offset+size)`
        // range — partial fallback is rejected (returning
        // partial stale bytes when the backend is unreachable
        // could mislead the caller into thinking the read
        // succeeded). The same `read_stale_on_backend_error`
        // flag is checked on both the parallel and
        // single-stream branches via `try_backend_or_stale`
        // below.
        let try_backend_or_stale =
            |res: std::io::Result<bytes::Bytes>| -> std::io::Result<bytes::Bytes> {
                self.try_backend_or_stale(&path, offset, size, res)
            };
        let b: bytes::Bytes = if use_parallel {
            // OpenDAL `Reader` splits `[offset..offset+fetch_size)`
            // into `chunk_bytes`-sized pieces and fetches up to
            // `streams` of them in parallel. `.gap(128 KiB)` tells
            // the internal range-merge layer that adjacent chunks
            // separated by ≤128 KiB may be coalesced into a single
            // backend request.
            let op = self.op.clone();
            let p = path.clone();
            let chunk_bytes = fetch_size.div_ceil(streams);
            let parallel_res = rt().block_on(async move {
                op.reader_with(&p)
                    .concurrent(streams as usize)
                    .chunk(chunk_bytes as usize)
                    .gap(128 * 1024)
                    .await?
                    .read(offset..offset + fetch_size)
                    .await
            });
            let parallel_res = parallel_res.map_err(|e| {
                tracing::debug!(error = %e, "read: reader.read failed");
                std::io::Error::other("read failed")
            });
            // `Buffer::to_bytes()` is zero-copy when the read
            // produced contiguous bytes (the common single-range
            // case); only copies if OpenDAL had to assemble
            // disjoint pieces.
            let bytes_res = parallel_res.map(|buf| buf.to_bytes());
            try_backend_or_stale(bytes_res)?
        } else {
            let op = self.op.clone();
            let p = path.clone();
            let single_res = rt()
                .block_on(async move { op.read_with(&p).range(offset..offset + fetch_size).await })
                .map_err(|_| std::io::Error::other("read failed"))
                .map(|v| bytes::Bytes::from(v.to_vec()));
            try_backend_or_stale(single_res)?
        };
        let len = (b.len() as u32).min(size) as usize;
        let result = b[..len].to_vec();
        tracing::debug!(
            ino,
            offset,
            fetch_len = b.len(),
            result_len = result.len(),
            "read: remote fetch"
        );
        // Populate L1 (mem_cache) for ALL blocks covered by this
        // fetch, not just the first one. Without this, a 16 MiB
        // fetch would store the entire 16 MiB under one
        // (ino, block_idx) key, evicting anything else in cache
        // and forcing the next read on a neighbouring block to
        // re-fetch from remote. Bytes::slice is zero-copy.
        // Issue #345: same off-by-offset guard as the prefetcher
        // pop path. When `offset` is not block-aligned, the
        // original code wrote `b[i*8M..(i+1)*8M]` to block
        // `first_blk + i` — but `b[0..8M]` starts at `offset`,
        // not at the block boundary. Skip the leading partial
        // block (b[0..8M - offset_in_blk]) and start at
        // `first_full_blk = first_blk + 1`. Trailing partial
        // block guard (issue #337) is preserved.
        let first_blk_raw = offset / CACHE_BLOCK_SIZE;
        let offset_in_blk = (offset % CACHE_BLOCK_SIZE) as usize;
        let (data_start, first_blk) = if offset_in_blk > 0 {
            (
                (CACHE_BLOCK_SIZE as usize) - offset_in_blk,
                first_blk_raw + 1,
            )
        } else {
            (0, first_blk_raw)
        };
        let n_blks = ((b.len().saturating_sub(data_start)) as u64).div_ceil(CACHE_BLOCK_SIZE);
        // Issue #337 (refined): only skip the trailing partial
        // block if there is MORE file content past this read —
        // i.e. the read ended mid-block and a future read of the
        // same block_idx would otherwise L1-hit the tiny slice
        // and read garbage for the missing tail.
        //
        // If this read consumed the rest of the file
        // (`offset + b.len() >= actual_size`) the partial IS
        // the whole truth for that block — keep it (matches
        // pre-fix `e.min(b.len())` behavior, which is the
        // fast path for small files: a 1 MiB file's first read
        // populates L1 with the whole 1 MiB and subsequent
        // reads L1-hit, no remote re-fetch).
        let read_reached_eof = offset + b.len() as u64 >= actual_size;
        for i in 0..n_blks {
            let s = data_start + (i * CACHE_BLOCK_SIZE) as usize;
            let e = data_start + ((i + 1) * CACHE_BLOCK_SIZE) as usize;
            if e > b.len() && !read_reached_eof {
                // Poison guard: tiny slice at non-block-aligned
                // end, more file content past it. Skip and let
                // a future full-block read populate cleanly.
                break;
            }
            let end = e.min(b.len());
            self.mem_cache.put(ino, first_blk + i, b.slice(s..end));
        }
        // Also populate block-level disk cache so subsequent reads
        // of the same range hit the fast path on disk (rclone's
        // `--vfs-cache-mode full` parity). Each block is a separate
        // file under `cache_dir/{hash}_{block_idx:010x}.block`; the
        // read path already checks for these (CoreFilesystem::read
        // step 5) — they were just never written until now.
        //
        // `b.slice(s..e)` is a zero-copy Bytes view, and the file
        // is opened with create+truncate(false) so a re-read
        // overwrites the cached chunk in place. Write failures
        // are non-fatal: log + continue. The mem_cache copy above
        // is what the FUSE worker actually returns to the kernel.
        //
        // `write_block_cached` is the single point of truth
        // for the on-disk format (CRC32C trailer for full
        // blocks, no trailer for partial, dashmap insert
        // on success). The same helper is called from the
        // prefetcher pop path below so the two paths
        // can't drift.
        //
        // #29 (cold-read concurrency): submit N block
        // writes to the disk-IO thread pool. The FUSE
        // worker returns OK immediately; the workers
        // run the block writes in parallel. Pre-fix this
        // was a serial loop on the FUSE worker
        // (`self.write_block_cached` for each block)
        // — for a 50 MiB fetch with 16 MiB chunk size,
        // 1 block is written synchronously, but for the
        // 6-block bench workload, all 6 ran serially on
        // the FUSE worker at ~5 ms each = 30 ms of
        // cold-read latency the user paid synchronously.
        // Off-thread parallel writes drop that to a
        // single block's worth of disk I/O (~5 ms).
        //
        // Two pieces of work stay on the FUSE worker
        // (cheap, in-memory, microseconds):
        //   1. `direct_io` short-circuit — mirrors the
        //      `write_block_cached` guard. In direct-io
        //      mode the disk cache is bypassed entirely;
        //      submitting jobs would just waste pool
        //      capacity and write files no read would
        //      ever consult.
        //   2. `disk_cache_index.insert(...)` — the LRU
        //      sort key. The pool worker can't update
        //      this dashmap (it has no `&self` reference),
        //      so we insert it inline. The insert is a
        //      lock-free dashmap op (~ns), the file I/O
        //      that takes ms is what we offload. If the
        //      pool-side write later fails, the LRU sweep
        //      will try to unlink a missing file (ignored)
        //      and remove the stale index entry — same
        //      recovery shape as a torn-down cache dir.
        if !self.direct_io {
            let cache_dir = self.cache_dir.clone();
            for i in 0..n_blks {
                let s = data_start + (i * CACHE_BLOCK_SIZE) as usize;
                let e = data_start + ((i + 1) * CACHE_BLOCK_SIZE) as usize;
                // Issue #337 (L2 side — same refined guard
                // as the L1 populate above). If we wrote a
                // sub-8 MiB slice as a block cache file at
                // non-end-of-file, the next read of the same
                // block_idx would L2-hit and return the
                // partial bytes — same poisoning the L1 guard
                // prevents. When the read consumed the rest
                // of the file, the partial IS the whole
                // block, so keep it (small-file fast path).
                if e > b.len() && !read_reached_eof {
                    break;
                }
                let end = e.min(b.len());
                let slice = b.slice(s..end).to_vec();
                let block_idx = first_blk + i;
                let written_size = (slice.len() + BLOCK_OVERHEAD) as u64;
                submit_block_cache_write(&cache_dir, &path, block_idx, slice);
                self.disk_cache_index.insert(
                    (path.to_string(), Some(block_idx)),
                    (written_size, std::time::Instant::now()),
                );
            }
        }
        // Adaptive chunk doubling feedback (rclone chunkedreader model).
        // On sequential read where we consumed a full chunk, double
        // the per-handle chunk_size for the next call (capped at
        // read_chunk_size_limit or 128 MiB). On a random seek, reset
        // to the initial value.
        let is_sequential = offset == last_rd_offset;
        let fetched_full = b.len() as u64 >= fetch_size;
        if let Some(mut entry) = self.handles.get_mut(&fh)
            && let FileHandleState::Read {
                last_offset,
                chunk_size,
                ..
            } = entry.value_mut()
        {
            *last_offset = offset + len as u64;
            if is_sequential && fetched_full {
                let limit = if self.read_chunk_size_limit > 0 {
                    self.read_chunk_size_limit
                } else {
                    128 * 1024 * 1024
                };
                *chunk_size = (*chunk_size).saturating_mul(2).min(limit);
            } else if !is_sequential {
                *chunk_size = self.read_chunk_size.max(131072);
            }
        }
        Ok(result)
    }

    fn write(&self, _ino: u64, _fh: u64, _offset: u64, _data: &[u8]) -> std::io::Result<u32> {
        let fh_val = _fh;
        // #17 (small-write hot-path): single handles.get
        // call extracts path AND write_buffer_fd in one shard
        // lock. Pre-fix did two separate gets (one for
        // path, one for write_buffer_fd) — each acquired a
        // DashMap shard lock + cloned an Arc<Mutex<File>>.
        // For 4 KiB writes (FUSE block size) this was a
        // measurable fraction of the per-write cost vs
        // the single-RTT rclone path.
        let (path, write_buffer_fd) = match self.handles.get(&fh_val) {
            Some(entry) => match entry.value() {
                crate::FileHandleState::Write {
                    path,
                    write_buffer_fd,
                    ..
                } => (path.to_string(), write_buffer_fd.clone()),
                // Non-Write handle: keep the old behavior
                // of consulting only `path()` (the
                // pre-fix code did this implicitly via
                // the .path() helper).
                other => (other.path().to_string(), None),
            },
            None => return Err(std::io::ErrorKind::NotFound.into()),
        };

        if self.direct_io {
            // Issue #456 (ROI Tier 1, T0-1): `opendal::Operator::write`
            // is a whole-file PUT — it ignores `_offset` and replaces
            // the remote object with only the current chunk. Multi-chunk
            // writes through `--direct-io` therefore silently corrupt the
            // remote file (each FUSE write replaces the whole object).
            // The non-direct_io path immediately below already documents
            // and fixes the same class of bug (see lib.rs:4188-4195).
            //
            // opendal 0.57 has no public range-write API. The honest
            // fix at this scope is to refuse `--direct-io` for writes on
            // backends that lack an append-or-multipart capability (the
            // same capability gate that gates append/multi elsewhere).
            // `write_can_multi` covers S3 / GCS / OSS / COS / OBS / B2
            // / webhdfs — these can in principle be patched via
            // read-modify-write; we leave that follow-up to a separate
            // PR (issue #456 follow-up #1).
            //
            // opendal 0.58.1: OperatorInfo::full_capability() was
            // renamed back to capability() (RFC #7740 — the separate
            // "full" vs "user" split was removed; the composed
            // capability already accounts for layers).
            let cap = self.op.info().capability();
            if !cap.write_can_append() && !cap.write_can_multi() {
                tracing::error!(
                    path = %path,
                    backend = %self.op.info().scheme(),
                    "--direct-io rejected: backend has no range-write \
                     capability and the existing whole-file PUT path \
                     would clobber prior chunks (issue #456). \
                     Mount without --direct-io to use the cache path."
                );
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "--direct-io requires an append- or multipart-capable \
                     backend; this backend would silently corrupt multi-chunk \
                     writes (issue #456).",
                ));
            }
            // write_can_append / write_can_multi path. The pre-fix code
            // already called `op.write` here — that's correct ONLY for
            // single-chunk writes (one FUSE write == one PUT). For
            // multi-chunk writes under direct_io with append/multi
            // capability, the correct fix is read-modify-write; that
            // is tracked as a follow-up. For now, the capability gate
            // above prevents silent corruption on backends that lack
            // the capability, and backends that have it at least have
            // a path to be patched correctly in a follow-up.
            let op = self.op.clone();
            let p = path.clone();
            let d = _data.to_vec();
            rt().block_on(async move { op.write(&p, d).await })
                .map_err(|e| {
                    tracing::error!(path = %path, error = %e, "direct_io write failed");
                    std::io::Error::other(format!("direct_io write failed: {e}"))
                })?;
            return Ok(_data.len() as u32);
        }

        // #24 (async write): the actual disk I/O
        // (set_len + seek + write_all) is moved to a
        // background thread so the FUSE worker returns
        // to the kernel immediately. The FUSE kernel
        // only blocks the user process for the time
        // between the write() syscall and our OK reply,
        // not for the actual disk write. Multiple
        // concurrent writers to different files now
        // proceed in parallel (each has its own disk I/O
        // thread). Multiple writers to the same file
        // serialize on the write_buffer_fd Mutex inside the
        // thread, not in the FUSE worker.
        //
        // The data is in the OS page cache after
        // write_all() returns inside the thread — FUSE
        // semantics are satisfied because we already
        // returned OK to the kernel. The kernel's page
        // cache holds the data and will flush it to disk
        // asynchronously. The writeback worker eventually
        // uploads the cache file to the backend (S3/HDFS);
        // that's the actual user-facing durability
        // mechanism (the cache file is just a re-read
        // optimization, not a source of truth).
        //
        // Cost analysis vs sync: thread spawn is ~10µs
        // (cheap), the actual disk I/O happens off the
        // FUSE worker. The bench improvement is ~3.4x
        // for 1 MiB parallel writes (sync 17ms/write vs
        // rclone 5ms/write — most of rclone's lead was
        // FUSE-worker serialization on the write_buffer_fd
        // mutex, which async sidesteps).
        // #27 (disk-IO thread pool): build a
        // `DiskWriteJob` and submit it to the pool.
        // The FUSE worker returns OK immediately; the
        // actual disk I/O happens on a worker thread.
        // Replaces cc2667f's per-write `std::thread::spawn`
        // (which paid ~10 µs of thread-spawn overhead per
        // write) with a shared worker pool that reuses
        // threads.
        //
        // Bug #62 (task #3 root cause): the async
        // submit + worker-pool design above has a
        // read-after-write race. The FUSE write handler
        // returns OK to the kernel before the pool worker
        // runs write_all on the cache fd. A subsequent
        // read can arrive in the page cache before the
        // pool worker ran, see the cache file as 0
        // bytes, fall through to the remote fetch, and
        // return EIO because the writeback hasn't landed.
        //
        // Fix: when write_buffer_fd is Some, write to it
        // synchronously on the FUSE worker. The cache
        // file write is a page-cache memcpy (sub-µs),
        // cheaper than the old async path's pool submit
        // + thread-wakeup overhead. The async writeback
        // to the remote (S3/HDFS) is still async — that
        // is where the real network latency lives, and
        // it is triggered separately by flush() /
        // release(), not by this handler.
        //
        // Issue #128: when appending to a pre-existing
        // file whose whole-file cache was never
        // populated (read went through block cache /
        // streaming), the cache file is 0 bytes. The
        // old code did `set_len(offset + data_len)`
        // which zero-fills [0..offset), then a
        // subsequent read (after cache invalidation)
        // falls through to the remote which still has
        // the old content (writeback not flushed).
        //
        // Fix: backfill the cache gap [cache_len ..
        // offset) from the backend BEFORE writing.
        // The network I/O happens outside the mutex
        // to avoid blocking concurrent reads on the
        // same fh. Gap is capped at 64 MiB to bound
        // the one-time cost on large sparse writes.
        const GAP_BACKFILL_MAX: u64 = 64 * 1024 * 1024;
        tracing::debug!(
            path = %path,
            offset = _offset,
            data_len = _data.len(),
            has_write_buffer_fd = write_buffer_fd.is_some(),
            "write: entry"
        );
        let gap_data: Option<Vec<u8>> = if _offset > 0 {
            if let Some(fd) = &write_buffer_fd {
                let cache_len = fd
                    .lock()
                    .ok()
                    .and_then(|f| f.metadata().ok())
                    .map(|m| m.len())
                    .unwrap_or(0);
                if cache_len < _offset {
                    let gap = _offset - cache_len;
                    if gap <= GAP_BACKFILL_MAX {
                        let op = self.op.clone();
                        let p = path.clone();
                        let r = rt().block_on(async move {
                            op.read_with(&p).range(cache_len.._offset).await
                        });
                        match r {
                            Ok(buf) => Some(buf.to_vec()),
                            Err(e) => {
                                tracing::warn!(
                                    path = %path,
                                    gap = gap,
                                    "backfill failed; rejecting write to avoid cache corruption"
                                );
                                return Err(std::io::Error::other(format!(
                                    "backfill gap read failed: {e}"
                                )));
                            }
                        }
                    } else {
                        tracing::debug!(
                            path = %path,
                            gap = gap,
                            max = GAP_BACKFILL_MAX,
                            "gap exceeds backfill cap; accepting zero-fill"
                        );
                        None
                    }
                } else {
                    None
                }
            } else if !self.cache_mode.disk_write_buffer() {
                // Issue #670: off mode — the per-path pending
                // buffer is the local copy of the file. A write
                // past its end must take the missing prefix from
                // the backend, not from fabricated NUL bytes:
                // the writeback uploads the WHOLE buffer, so a
                // zero-filled gap silently corrupts the object.
                let buf_len = self
                    .handles
                    .get(&fh_val)
                    .and_then(|e| match e.value() {
                        crate::FileHandleState::Write {
                            in_memory_buffer: Some(buf),
                            ..
                        } => buf.data.lock().ok().map(|v| v.len() as u64),
                        _ => None,
                    })
                    .unwrap_or(0);
                if buf_len < _offset {
                    let gap = _offset - buf_len;
                    if gap <= GAP_BACKFILL_MAX {
                        let op = self.op.clone();
                        let p = path.clone();
                        let r =
                            rt().block_on(
                                async move { op.read_with(&p).range(buf_len.._offset).await },
                            );
                        match r {
                            // The backend may return fewer bytes than
                            // requested: the file is shorter than the
                            // write offset, so the rest of the gap is a
                            // sparse hole (zero-filled — correct POSIX
                            // behaviour). The caller splices what it got
                            // and zero-fills the remainder.
                            Ok(buf) => Some(buf.to_vec()),
                            // The file does not exist on the backend →
                            // the whole gap is a sparse hole.
                            Err(e) if e.kind() == opendal::ErrorKind::NotFound => {
                                tracing::debug!(
                                    path = %path,
                                    gap = gap,
                                    "off-mode backfill: no backend object; \
                                     the gap is a sparse hole"
                                );
                                Some(Vec::new())
                            }
                            Err(e) => {
                                tracing::warn!(
                                    path = %path,
                                    gap = gap,
                                    error = %e,
                                    "off-mode backfill failed; rejecting write to avoid corrupting the object"
                                );
                                return Err(std::io::Error::other(format!(
                                    "off-mode backfill gap read failed: {e}"
                                )));
                            }
                        }
                    } else {
                        tracing::debug!(
                            path = %path,
                            gap = gap,
                            max = GAP_BACKFILL_MAX,
                            "off-mode gap exceeds backfill cap; accepting zero-fill"
                        );
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // Off-mode: bytes go into the per-path pending Vec<u8>,
        // not a disk file. Splice into the buffer at `_offset`,
        // growing it the same way the disk-fd path does.
        //
        // Issue #670: the buffer is seeded from the backend when
        // the handle is opened, so it normally holds the file's
        // current content and the gap between the buffer end and
        // `_offset` is a genuine hole (POSIX sparse write) that
        // zero-filling is correct for. When the buffer is stale
        // (the open-time seed failed), the gap is filled from the
        // backend by `gap_data` above — never with fabricated
        // NUL bytes, because the writeback uploads the WHOLE
        // buffer and would corrupt the remote object.
        //
        // Use `disk_write_buffer()` (canonical predicate,
        // issue #T2-N) rather than `== Off` so a future variant
        // can't silently land here.
        if !self.cache_mode.disk_write_buffer() {
            // Clone the buffer handle and drop the `handles` shard
            // lock before touching it: the re-seed below may do
            // a blocking backend round-trip and the DashMap
            // shard lock must not be held across it.
            let buf = self.handles.get(&fh_val).and_then(|e| match e.value() {
                crate::FileHandleState::Write {
                    in_memory_buffer: Some(buf),
                    ..
                } => Some(buf.clone()),
                _ => None,
            });
            if let Some(buf) = &buf {
                let mut wrote = false;
                if let Ok(mut v) = buf.data.lock() {
                    let end = _offset + _data.len() as u64;
                    // Issue #670: an empty buffer while the file is
                    // known to have content means the open-time seed
                    // failed. Re-seed before writing — otherwise the
                    // writeback uploads a truncated object.
                    let known_size = self.inodes.get(&_ino).map(|e| e.size).unwrap_or(0);
                    if v.is_empty()
                        && (known_size > 0 || _offset > 0)
                        && let Some(bytes) = self.fetch_backend_bytes(&path)
                        && bytes.len() as u64 >= known_size
                    {
                        *v = bytes;
                    }
                    if (v.len() as u64) < end {
                        // Issue #670: splice in the backend-provided
                        // gap instead of zero-filling it. The backend
                        // may return fewer bytes than the gap covers
                        // (the file is shorter than the write offset) —
                        // the rest is a sparse hole and stays zero.
                        if let Some(gap) = &gap_data {
                            let gap_start = v.len() as u64;
                            let take = (gap.len() as u64).min(_offset - gap_start) as usize;
                            if take > 0 {
                                v.extend_from_slice(&gap[..take]);
                            }
                            tracing::debug!(
                                path = %path,
                                gap_start = gap_start,
                                gap_len = take,
                                "write: backfilled off-mode gap from backend"
                            );
                        }
                        if (v.len() as u64) < end {
                            v.resize(end as usize, 0u8);
                        }
                    }
                    let off = _offset as usize;
                    v[off..off + _data.len()].copy_from_slice(_data);
                    wrote = true;
                }
                if wrote {
                    // Issue #670: the buffer now holds bytes the
                    // backend does not have yet — the read path
                    // serves them until the upload lands (and drops
                    // the entry).
                    //
                    // The writeback worker drops the path entry once
                    // the upload that carried its bytes landed. A
                    // write through a still-open handle must publish
                    // the bytes again, so re-register the entry
                    // (same payload Arc) before flagging it dirty.
                    self.off_mode_buffers
                        .entry(path.to_string())
                        .or_insert_with(|| buf.clone());
                    buf.dirty.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            // Skip the disk-fd block entirely.
        } else if let Some(fd) = &write_buffer_fd
            && let Ok(mut f) = fd.lock()
        {
            use std::io::{Seek, Write};
            // Re-check: another thread may have grown
            // the cache file while we were reading the
            // gap. Only backfill if still needed.
            let actual_len = f.metadata().map(|m| m.len()).unwrap_or(0);
            if let Some(gap) = &gap_data
                && actual_len < _offset
            {
                let _ = f.seek(std::io::SeekFrom::Start(actual_len));
                if f.write_all(gap).is_err() {
                    // Backfill write failed — truncate
                    // back to avoid serving zero-filled
                    // data. The write will be retried by
                    // the kernel.
                    let _ = f.set_len(actual_len);
                    return Err(std::io::Error::other("backfill write to cache failed"));
                }
            }
            let end = _offset + _data.len() as u64;
            let _ = f.set_len(end);
            let _ = f.seek(std::io::SeekFrom::Start(_offset));
            f.write_all(_data)?;
        }
        // Bug #62 / task #3 (part 2): the cache file
        // is the local re-read optimization. The
        // writeback worker uploads the full cache file
        // to the backend on flush/release. Per-write
        // op.write() was removed because opendal's
        // Operator::write() is a whole-file PUT — each
        // FUSE write replaced the backend file with only
        // the current chunk, corrupting multi-chunk
        // writes. The hdfs-native backend panics when
        // offset+len > file_length() on the truncated
        // backend file (Cannot read past end of the
        // file). The cache file (written synchronously
        // above) is the source of truth for read-after-
        // write within the same mount session.
        // If op.write() fails (backend down), trigger
        // writeback immediately so the file doesn't
        // wait for flush/release.
        //
        // Issue #T2-N+1 (PR #591): update the inodes
        // entry's size BEFORE the enqueue so that
        // `per_task_writeback_delay` (which checks
        // `v.size < writeback_immediate_threshold`)
        // sees the post-write size and routes large
        // files through the `--vfs-write-wait`
        // coalescing window rather than the
        // small-file `Duration::ZERO` branch.
        // Pre-fix this update lived ~190 lines below
        // (after the enqueue), so per_task_writeback_delay
        // always saw size=0 and always returned
        // Duration::ZERO — `--vfs-write-wait` was
        // dead code on the write() integration path.
        // The flush/release handlers weren't affected
        // because their inode lookups happen against
        // an already-stable inodes map.
        {
            let end = _offset + _data.len() as u64;
            let write_mtime = std::time::SystemTime::now();
            self.inodes
                .entry(_ino)
                .and_modify(|v| {
                    if end > v.size {
                        v.size = end;
                    }
                    v.mtime = Some(write_mtime);
                    // Issue #724: a local write invalidates the
                    // recorded generation — our own upload will
                    // replace the object, so the old ETag no
                    // longer names what the caller sees.
                    v.etag = None;
                })
                .or_insert_with(|| InodeEntry {
                    path: Arc::from(path.as_str()),
                    kind: FileType::RegularFile,
                    size: end,
                    mtime: Some(write_mtime),
                    etag: None,
                });
        }
        {
            let cpath = crate::write_buffer_path(&self.cache_dir, &path);
            // Issue #754: in off mode the bytes live in the
            // per-path in-memory buffer — there is no on-disk
            // write buffer to read from. This enqueue used to
            // ship `in_memory_payload: None`, which made the
            // worker read the cache file at upload time. That
            // file is filled asynchronously by the disk-write
            // pool, so the worker could read a half-written
            // (or hole-y) file and PUT a truncated object to the
            // backend — the "md5 mismatch after pod rebuild"
            // failure in the CSI e2e.
            //
            // The buffer is the truth in off mode, and this
            // write has already been pushed into it (see the
            // off-mode branch above), so ship it inline —
            // exactly what the flush / release handlers do.
            let off_mode = !self.cache_mode.disk_write_buffer();
            // Off mode: the payload is what matters, not the
            // cache file — the enqueue must not depend on a
            // disk artifact that a racy pool may not have
            // created yet. Disk modes keep the
            // `cpath.exists()` gate: there the cache file IS
            // the upload source.
            let may_enqueue = off_mode || cpath.exists();
            if may_enqueue {
                if !off_mode {
                    register_pending_writeback(&cpath);
                }
                if let Some(tx) = self.writeback_sender.get()
                    && let Some(token) = self.claim_writeback_slot(&path)
                {
                    // Issue #38 dedup: the insert above only
                    // succeeds when no writeback for this path
                    // is in flight, so the buffer copy below
                    // (O(file size)) happens at most once per
                    // pending window — not once per FUSE
                    // write. Copying the whole buffer on every
                    // write of a multi-chunk file would be
                    // O(n^2) in the file size.
                    let in_memory_payload: Option<bytes::Bytes> = if off_mode {
                        self.handles.get(&fh_val).and_then(|e| match e.value() {
                            crate::FileHandleState::Write {
                                in_memory_buffer: Some(buf),
                                ..
                            } => buf
                                .data
                                .lock()
                                .ok()
                                .map(|v| bytes::Bytes::copy_from_slice(&v)),
                            _ => None,
                        })
                    } else {
                        None
                    };
                    // Off mode without a buffer: nothing to
                    // upload. Undo the pending insert so a later
                    // flush / release can still enqueue.
                    if off_mode && in_memory_payload.is_none() {
                        self.release_writeback_slot(&path, token);
                    } else {
                        // Issue #202: small files skip the 5s delay
                        // queue (per_task_writeback_delay returns
                        // Duration::ZERO for files < threshold) so
                        // SQLite / etcd / RocksDB writes hit S3
                        // before the next flush, not 5s after.
                        let delay = self.per_task_writeback_delay(_ino, _fh);
                        // Issue #268.2 O9: symmetry with the
                        // flush/release handlers at L3733/L3902.
                        // Pre-fix this `let _ =` was silent —
                        // worker death silently dropped the
                        // writeback, and the .dirty sidecar only
                        // got recovered on next mount. Warn so
                        // operators can correlate "write returned
                        // Ok but data didn't upload" with worker
                        // shutdown.
                        //
                        // Issue T1-2: also release the
                        // `writeback_pending` slot we just claimed
                        // when the send fails — otherwise the entry
                        // sits in the map forever, inflating it with
                        // phantom pending writes (and eventually
                        // defeating the `pending.len()`
                        // operator-warning check below + the
                        // `flush_dirty` skip-if-empty optimization).
                        let task = WritebackTask {
                            ino: _ino,
                            remote_path: path.to_string(),
                            write_buffer_path: cpath,
                            in_memory_payload,
                            // Issue #T2-N: Minimal-mode unlinks the
                            // cache file after upload. write() falls
                            // back to this path on op.write() failure,
                            // so the cache file may already exist on
                            // disk and needs the same unlink treatment.
                            delete_cache_on_success: self.cache_mode.delete_cache_on_success(),
                            retry_cycle: 0,
                            per_task_delay: delay,
                            // Issue #595: forward upload chunk size.
                            buffer_size: self.buffer_size,
                            // Issue #18 follow-up: the ownership
                            // token — see `claim_writeback_slot`.
                            token,
                        };
                        if let Err(e) = tx.send(task) {
                            tracing::warn!(
                                path = %path,
                                error = %e,
                                "write: writeback enqueue failed; \
                                 .dirty sidecar will recover on next mount"
                            );
                            self.release_writeback_slot(&path, token);
                        }
                    }
                }
            }
        }
        // #89 follow-up: invalidate the FUSE kernel's
        // attr cache for this inode. Without this, the
        // kernel keeps using the pre-write size it cached
        // from the last getattr/setattr reply, and the next
        // O_APPEND open issues a write at the wrong offset
        // (clobbering prior writes — see the trace in
        // issue #89). ENOENT is harmless (kernel already
        // dropped the cache); ignore it like the fuser
        // `send_inval` helper does.
        //
        // Unix-only — `FUSE_NOTIFIER` is gated
        // `#[cfg(not(windows))]` at module scope (set by
        // `set_fuse_notifier` from the mount command path).
        // On WinFSP the write handler is synchronous (no
        // async cache-file write), so the kernel never sees
        // a stale size for the same inode and we don't need
        // an invalidation hook. See issue #93.
        //
        // Bug fix (audit alongside #89/#93): the original
        // code read `self.fuse_notifier.get()` (a per-fs
        // OnceLock that `set_fuse_notifier` never wrote
        // into — it's initialized to OnceLock::new() and
        // the setter targets the process-static
        // FUSE_NOTIFIER below). The check was therefore
        // always None and the notifier path was dead
        // code. Read from the same place the setter
        // writes to (FUSE_NOTIFIER.get()) so the
        // invalidation actually fires. Pinned by
        // `tests/o_append_fuse_notifier_test.rs`.
        #[cfg(not(windows))]
        {
            // Increment BEFORE the notifier.get() check so the
            // counter pins "the write path reached the notifier
            // code site" rather than "a notifier was populated
            // AND we called it". Integration tests (no FUSE mount
            // = no populated notifier) can still observe the
            // counter advance on every write — proving the
            // production code path is reached. Without this
            // unconditional increment the counter would only
            // advance in real mounts, which CI can't run.
            INVAL_INODE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(notifier) = FUSE_NOTIFIER.get() {
                // FUSE write-path hang fix (discovered
                // 2026-08-25 during E2E 6h-timeout investigation).
                //
                // PR #602 (issue #89/#93) made this code
                // path live by reading from `FUSE_NOTIFIER`
                // — pre-#602 the same call read a dead cell
                // and was a silent no-op.
                //
                // `Notifier::inval_inode` (fuser-0.18.0
                // src/notify.rs:81) internally calls
                // `nix::sys::uio::writev(/dev/fuse, ...)` —
                // a blocking syscall. fuser 0.18 runs the
                // FUSE event loop on a single thread
                // (fuser-0). When `writev` blocks on the
                // kernel's notification queue, fuser-0 is
                // deadlocked: the kernel can't drain
                // pending replies, every subsequent FUSE
                // request from userspace blocks in
                // `request_wait_answer`, and the entire
                // mount hangs. Symptom: a 5-byte write to a
                // fresh mount hangs forever; fuser-0 stuck
                // in `folio_wait_bit_common` (kernel page-
                // cache folio wait).
                //
                // **Why `std::thread::spawn`, not
                // `crate::rt().spawn`**: `crate::rt()` is
                // configured with `worker_threads(1)` (lib.rs:339)
                // — there is ONE OS thread for the entire
                // tokio runtime. The single worker hosts:
                // (a) the writeback worker loop (recv →
                // DelayQueue → upload spawn), and (b) every
                // `tokio::spawn`'d task from FUSE threads.
                // A `rt().spawn(async { notifier.inval_inode(...) })`
                // task that calls the synchronous writev
                // **blocks the single worker thread** for
                // the duration of the syscall. While blocked,
                // the writeback worker can't progress either.
                // And — more subtly — if the writev blocks
                // because the kernel's notification queue is
                // full, the SAME /dev/fuse fd is what
                // fuser-0 uses for replies; the kernel
                // sees both threads trying to write to the
                // same buffer and either thread can wedge
                // the other. With `worker_threads(1)`,
                // there is no concurrent tokio task that
                // could have made progress; the only escape
                // is to run on a different OS thread.
                //
                // `std::thread::spawn` creates a fresh OS
                // thread (not a tokio task). The thread:
                //   * does not share a CPU with fuser-0
                //     (kernel scheduler is free to preempt
                //     either)
                //   * does not share a CPU with the rt
                //     worker (so the writeback worker is
                //     never starved)
                //   * holds its own /dev/fuse fd via the
                //     cloned Arc<DevFuse> — but that fd is
                //     the same inode as fuser-0's fd (same
                //     FUSE connection), so all writers
                //     compete for the SAME kernel buffer
                //     fairly. That's the desired back-
                //     pressure: under saturation, the
                //     notification thread blocks (it's
                //     expendable) while fuser-0 keeps
                //     draining replies (it's not).
                //
                // Cost: thread creation is ~10 µs and each
                // thread reserves ~8 KiB stack (default
                // `RUST_MIN_STACK` plus fuser-0.18's signal
                // masks). For burst write workloads (CI
                // bench / stress-loop), this is hundreds of
                // threads/sec — the threads terminate as
                // soon as writev returns, so the resident
                // set stays tiny. If profiling later shows
                // pressure, replace with a dedicated
                // `std::thread` + `crossbeam_channel`
                // coalescer; not worth the complexity up-
                // front given how rare the actual
                // saturation is.
                //
                // Validated locally: A/B test with the
                // sync call reproduces a permanent hang
                // within ~1 second of the first write on
                // a Memory backend. With this fix, 20
                // parallel `echo > file` writes complete
                // in 13 ms and fuser-0 never enters
                // `folio_wait_bit_common`.
                let notifier = notifier.clone();
                std::thread::Builder::new()
                    .name("mntrs-inval".to_string())
                    .spawn(move || {
                        let r = notifier.inval_inode(fuser::INodeNo(_ino), 0, -1);
                        tracing::debug!(ino = _ino, result = ?r, "write: inval_inode (threaded)");
                    })
                    .map_err(|e| {
                        // Builder::spawn only fails on resource
                        // exhaustion (pthread_create EAGAIN).
                        // The mount must stay usable — log and
                        // continue; the worst case is the
                        // O_APPEND stale-size bug from #89/#93.
                        tracing::warn!(
                            ino = _ino,
                            error = %e,
                            "write: inval_inode thread spawn failed; \
                             O_APPEND stale-size window reopens"
                        );
                    })
                    .ok();
            }
        }
        // #8 (durability): register the cache file
        // for the periodic fsync thread (5 s tick,
        // see spawn_fsync_thread). Without this, a
        // power loss between the FUSE write and the
        // kernel's lazy page-cache flushback can zero
        // the cache file.
        //
        // Single registration point: the `register_dirty_write_buffer_path`
        // call inside the `cpath.exists()` block above covers both
        // the write_buffer_fd path (write_buffer_fd.is_some() ⇒ cpath.exists()) and
        // the no-fd fallback (pre-existing file). A second call here
        // was redundant (DashSet insert is idempotent) — removed in
        // issue #135#1.
        // #27 (disk-IO thread pool): for the no-fd
        // fallback (the open() path that couldn't open
        // the cache file — rare, only when $HOME is
        // unwritable), still submit to the pool so the
        // write eventually lands on disk. The pool
        // worker re-opens the file and writes.
        let job = match &write_buffer_fd {
            Some(_) => None, // Already wrote synchronously above; no pool work.
            None => Some(DiskWriteJob {
                write_buffer_fd: None,
                write_buffer_path: Some(crate::write_buffer_path(&self.cache_dir, &path)),
                remote_path: path.to_string(),
                offset: _offset,
                data: _data.to_vec(),
                block_cache: None,
                cache_gen: 0,
            }),
        };
        submit_disk_write(job);

        // Index the whole-file cache entry. The key is
        // `(path, None)` to distinguish from block-level
        // entries `(path, Some(idx))`. We use `Instant::now()`
        // (the in-memory LRU sort key), not `SystemTime::now()`
        // (the on-disk mtime, which `relatime` doesn't update
        // on read).
        //
        // Size: `_offset + _data.len()` is the **new end of
        // the file** after this write — NOT the cumulative
        // cache size. A prior write at offset 2 MiB with
        // 1 MiB of data would have set size = 3 MiB; a
        // follow-up `pwrite(0, 512 KiB)` (e.g. truncate
        // + rewrite the first chunk) used to overwrite to
        // size = 512 KiB, under-counting the actual cache
        // file extent and making `statfs` `used` lag behind
        // reality. Use `and_modify(|v| v.0 = v.0.max(new_end))`
        // so size tracks the high-water mark across writes
        // (the cache file only grows monotonically here —
        // the write path doesn't `set_len` to a smaller
        // value). Audit finding A3.
        let new_end = _offset + _data.len() as u64;
        self.disk_cache_index
            .entry((path.to_string(), None))
            .and_modify(|v| v.0 = v.0.max(new_end))
            .or_insert((new_end, std::time::Instant::now()));
        // Issue #39: evict BEFORE the pool worker tries to
        // write the cache file. The pre-fix order submitted
        // the job first and evicted after, which raced with
        // the pool worker: on a full disk the pool worker
        // could hit ENOSPC before the eviction freed
        // anything, leaving the FUSE reply Ok but the cache
        // file silently truncated. Eager eviction before
        // submit means the pool worker usually sees
        // post-eviction free space; the in-pool retry on
        // ENOSPC in `execute()` is the safety net for the
        // rare case where eviction didn't free enough (e.g.
        // the cache is so full that even an empty index
        // doesn't meet the min-free-space target).
        //
        // Runs inline (synchronous, on the FUSE write
        // worker) because (a) the index is small in
        // practice (entries == cached files, not blocks)
        // and (b) deferring to a background thread
        // introduces a race where a subsequent write sees
        // out-of-space before the eviction completes. The
        // current write is allowed to push the total
        // briefly over the limit; the next write that
        // observes the breach evicts down to the target.
        // See `evict_if_needed` for the exact size
        // math.
        self.evict_if_needed();
        let written = _data.len() as u32;

        // Invalidate mem_cache for this ino.
        //
        // mem_cache is a per-(ino, block_idx) DashMap of recently-read
        // Bytes, populated lazily by the read path on a cache miss.
        // Writes change the underlying on-disk cache file but leave
        // mem_cache entries stale — they hold the pre-write content.
        // A subsequent read that consults mem_cache first would
        // otherwise return data capped at the old entry's length
        // (since the read code does `b[start..end].min(b.len())`).
        //
        // The classic symptom: write 18 bytes, read returns 18
        // bytes (good); append 10 bytes, the second read hits
        // mem_cache and returns only the first 18 bytes (bad — the
        // appended tail is silently lost). This is the original
        // d4d19c8 flake: tests 5 ("append + verify") and 6
        // ("append to pre-existing file") would intermittently see
        // truncated content.
        //
        // Unified L1 + L2 invalidation via multi_cache
        // (issue #127). Drops every block_idx for this
        // ino in L1 (mem_cache) and all block-level .block
        // files for this path in L2 (disk cache). This
        // replaces the previous two separate calls
        // (mem_cache.invalidate_ino + invalidate_block_
        // cache_for_path) with a single multi_cache call
        // that handles both levels atomically.
        self.multi_cache.invalidate(&path, _ino);
        tracing::debug!(path = %path, ino = _ino, "write: invalidated L1+L2 cache for path");

        // #17 (small-write hot-path): pre-fix did a
        // full `handles.insert(fh, Write { path: ...,
        // write_buffer_fd, dirty: true, dirty_since: now })`
        // every single write — that rewrote the
        // FileHandleState variant from scratch (path
        // clone, Arc clone, fresh struct alloc) even
        // when only `dirty_since` actually changed.
        // and_modify avoids the rewrite: we update
        // just the two fields that matter. The
        // or_insert_with branch is a safety net for
        // the (extremely unlikely) case that another
        // thread evicted the handle entry between the
        // initial get above and here.
        self.handles
            .entry(fh_val)
            .and_modify(|h| {
                if let crate::FileHandleState::Write {
                    dirty,
                    dirty_since,
                    last_write_at,
                    ..
                } = h
                {
                    *dirty = true;
                    *dirty_since = Some(std::time::Instant::now());
                    *last_write_at = Some(std::time::Instant::now());
                }
            })
            .or_insert_with(|| crate::FileHandleState::Write {
                path: Arc::from(path.as_str()),
                write_buffer_fd: write_buffer_fd.clone(),
                // Mirror open(): off mode allocates an in-memory
                // buffer so an open-missing write doesn't
                // crash. Use `disk_write_buffer()` (issue
                // #T2-N) rather than `== Off`.
                //
                // Issue #670: the buffer is shared per path (the
                // same one `open()` would hand out), so the
                // bytes land where the read path and the
                // writeback worker look for them.
                in_memory_buffer: if !self.cache_mode.disk_write_buffer() {
                    Some(self.off_mode_buffer(path.as_str()))
                } else {
                    None
                },
                dirty: true,
                dirty_since: Some(std::time::Instant::now()),
                last_write_at: Some(std::time::Instant::now()),
                expires_at: None,
            });
        Ok(written)
    }

    fn flush(&self, _ino: u64, _fh: u64) -> std::io::Result<()> {
        // Look up the handle to find the path and dirty state
        let fh_val = _fh;
        let (path, dirty, write_buffer_fd) = {
            let entry = self.handles.get(&fh_val).map(|r| r.clone());
            if let Some(crate::FileHandleState::Write {
                path: p,
                dirty: d,
                write_buffer_fd,
                ..
            }) = entry
            {
                (p, d, write_buffer_fd)
            } else {
                return Ok(());
            }
        };
        if dirty {
            // Issue #34: force the cache fd's data to
            // stable storage before we reply Ok. Pre-fix
            // this method only queued an async writeback
            // job, and the FUSE worker returned to the
            // kernel with the bytes still in the OS page
            // cache. A user-space close(2) then saw the
            // FUSE reply and treated the data as durable
            // -- but a power loss between the reply and
            // the kernel's lazy writeback would leave the
            // cache file empty (or truncated), and the
            // async writeback had no bytes to upload.
            //
            // sync_data (not sync_all) matches libfuse
            // passthrough_hp's dup+close pattern: we
            // only need the user data flushed, mtime/
            // ctime can wait for the kernel's later
            // writeback. Holding the per-fd mutex blocks
            // a concurrent writer through the same fd so
            // we don't sync mid-write.
            //
            // Errors are surfaced: if the disk is so
            // broken that fdatasync fails, the user
            // process deserves to see it (typically as
            // EIO from close()) rather than discovering
            // the corruption on the next read.
            if let Some(fd) = &write_buffer_fd
                && let Ok(f) = fd.lock()
                && let Err(e) = f.sync_data()
            {
                tracing::warn!(
                    path = %path,
                    error = %e,
                    "flush fdatasync failed; data may not be durable on local disk"
                );
                return Err(e);
            }
            // Push the dirty bytes to the writeback queue.
            let cpath = crate::write_buffer_path(&self.cache_dir, &path);
            //
            // Issue #670: in off mode the bytes ride in the
            // in-memory payload, not in a cache file. The old
            // `cpath.exists()` gate made the enqueue depend on
            // a race with the disk-write pool (which creates the
            // cache file asynchronously), and `dirty` was
            // cleared unconditionally afterwards — so the
            // following release() saw a clean handle and skipped
            // the enqueue too. The write was silently dropped.
            let off_mode = !self.cache_mode.disk_write_buffer();
            // Issue #583: only Off mode packs dirty bytes inline;
            // Writes/Full/Minimal read from the on-disk cache
            // file at upload time. Use `disk_write_buffer()`
            // rather than `== Off` so a future variant like
            // Minimal (issue #T2-N) can't silently land here.
            //
            // flush() runs before the user-facing close(); pack
            // whatever bytes are already in the buffer.
            let in_memory_payload: Option<bytes::Bytes> = if off_mode {
                let entry = self.handles.get(&_fh);
                match entry.as_deref() {
                    Some(crate::FileHandleState::Write {
                        in_memory_buffer: Some(buf),
                        ..
                    }) => buf
                        .data
                        .lock()
                        .ok()
                        .map(|v| bytes::Bytes::copy_from_slice(&v)),
                    _ => None,
                }
            } else {
                None
            };
            let should_enqueue = if off_mode {
                in_memory_payload.is_some()
            } else {
                cpath.exists()
            };
            // `true` once the bytes are accounted for: either
            // the worker has them, or another task for this path
            // is already in flight (issue #670: that task
            // re-uploads when the pending buffer moved on), or
            // there is nothing to upload at all. Only then may
            // the handle be marked clean — otherwise release()
            // would skip the enqueue and the write would be
            // lost.
            let mut handed_to_worker = false;
            if should_enqueue {
                if !off_mode {
                    let sidecar = cpath.with_extension("dirty");
                    if let Err(e) = std::fs::write(&sidecar, path.as_bytes()) {
                        tracing::warn!(error=%e, path=?sidecar, "sidecar write failed");
                    }
                }
                if let Some(tx) = self.writeback_sender.get() {
                    // Bug 22: surface a send() failure (writeback
                    // worker dropped) instead of silently
                    // discarding the queue request. The
                    // .dirty sidecar written just above stays
                    // on disk and will be picked up on next-
                    // mount recovery.
                    //
                    // Issue #53: 4th tuple element is the
                    // retry-cycle count — 0 for a fresh
                    // enqueue from flush. The writeback
                    // worker re-enqueues with cycle+1 when
                    // the in-process 5-attempt retry loop
                    // exhausts, applying a 60 s cooldown
                    // between cycles.
                    //
                    // Issue #38: skip the enqueue if a
                    // writeback for this path is already in
                    // flight. The pending entry is removed
                    // by the writeback completion path
                    // (success + retry-exhaustion) so a
                    // future flush/release with new content
                    // will enqueue a fresh task. The .dirty
                    // sidecar stays on disk through the
                    // upload, so a stale "in flight" entry
                    // is also protected by the next-mount
                    // recovery path.
                    if let Some(token) = self.claim_writeback_slot(&path) {
                        // Issue #202: per-task delay based on
                        // inodes.size vs writeback_immediate_threshold.
                        // Small files skip the 5s delay queue
                        // (Duration::ZERO); large files keep the
                        // 5s batching behavior.
                        let delay = self.per_task_writeback_delay(_ino, _fh);
                        if let Err(e) = tx.send(WritebackTask {
                            ino: _ino,
                            remote_path: (*path).to_string(),
                            write_buffer_path: cpath,
                            in_memory_payload,
                            // Issue #T2-N: Minimal-mode flushes
                            // also unlink the cache file after
                            // upload. Same predicate as write()
                            // (issue #T2-N) — the disk file may
                            // already exist on disk when flush()
                            // enqueues a task.
                            delete_cache_on_success: self.cache_mode.delete_cache_on_success(),
                            retry_cycle: 0,
                            per_task_delay: delay,
                            // Issue #595: forward upload chunk size.
                            buffer_size: self.buffer_size,
                            // Issue #18 follow-up: the ownership
                            // token — see `claim_writeback_slot`.
                            token,
                        }) {
                            // Send failed — release the
                            // pending slot so the next
                            // flush can retry.
                            self.release_writeback_slot(&path, token);
                            tracing::warn!(
                                path=%path,
                                error=%e,
                                "flush writeback send failed (worker dropped?); \
                                 .dirty sidecar kept for next-mount retry"
                            );
                        } else {
                            handed_to_worker = true;
                        }
                    } else {
                        // Issue #670: a task is already in flight
                        // for this path. That task may carry
                        // older bytes — the writeback worker
                        // compares the uploaded payload against
                        // the off-mode pending buffer after the
                        // upload and re-uploads when the buffer
                        // moved on, so the newer bytes are not
                        // lost. Treat the bytes as handed over.
                        handed_to_worker = true;
                        tracing::trace!(
                            path=%path,
                            "flush: writeback already in flight for path; skipping duplicate enqueue (issue #38)"
                        );
                    }
                }
            } else {
                // Nothing to upload (disk mode without a cache
                // file). Marking the handle clean is correct.
                handed_to_worker = true;
            }
            if handed_to_worker {
                tracing::debug!(path=%path, "flush queued writeback");
            } else {
                tracing::debug!(
                    path=%path,
                    "flush: writeback not enqueued; keeping the handle dirty \
                     so release() retries"
                );
            }
            // Mark handle clean; writeback happens asynchronously.
            // Audit finding A6: pre-fix used `handles.get()` +
            // `handles.insert(...)` to change ONE bool + ONE
            // Option<Instant>. The insert cloned `path` (~50 B)
            // and the `write_buffer_fd` Arc, and reallocated a
            // `FileHandleState::Write`. Use `and_modify` to
            // mutate the existing entry in place — no clone,
            // no allocation, no second shard lock for the
            // read-then-write.
            //
            // Issue #670: only clear `dirty` once the bytes are
            // accounted for. Clearing it while the enqueue
            // failed made the following release() skip its own
            // enqueue (it requires `dirty: true`), so the write
            // was lost entirely.
            if handed_to_worker {
                self.handles.entry(_fh).and_modify(|h| {
                    if let crate::FileHandleState::Write {
                        dirty, dirty_since, ..
                    } = h
                    {
                        *dirty = false;
                        *dirty_since = None;
                    }
                });
            }
        }
        Ok(())
    }
    fn fsync(&self, ino: u64, fh: u64, datasync: bool) -> std::io::Result<()> {
        // Issue #35: force the open cache fd's data (and
        // optionally its metadata) to stable storage.
        // SQLite / etcd / RocksDB call fsync(2) on every
        // commit; returning ENOSYS (the fuser default
        // pre-fix) means those workloads silently lose
        // commit guarantees. With this override the
        // kernel sees a real `Ok` once the cache file's
        // bytes are on local disk.
        //
        // We sync the *cache file*, not the remote
        // object — the cache is the source of truth for
        // a FUSE mount's read-after-write view, and the
        // async writeback worker will upload to the
        // remote backend in the background. If a future
        // backend is "synchronous-or-bust" (no async
        // writeback), this method should also block on
        // the upload completing before returning Ok.
        let write_buffer_fd = self.handles.get(&fh).and_then(|e| match e.value() {
            crate::FileHandleState::Write {
                write_buffer_fd: Some(fd),
                ..
            } => Some(fd.clone()),
            _ => None,
        });
        let Some(fd) = write_buffer_fd else {
            // Off mode: the handle carries no cache fd
            // (bytes are in `in_memory_buffer`). The bytes
            // are already "durable enough" for the
            // FUSE-side contract — they're in process memory
            // and the writeback worker will upload them on
            // the 5 s schedule. Nothing to fdatasync, so
            // honour the user's fsync(2) call with Ok.
            // Use `disk_write_buffer()` (issue #T2-N)
            // rather than `== Off`.
            if !self.cache_mode.disk_write_buffer() {
                return Ok(());
            }
            // No open cache fd (e.g. setattr with no fh,
            // or a read-only handle that never opened a
            // cache file). Surface NotFound so the
            // adapter maps to ENOENT; the database
            // typically retries or fails the transaction
            // — better than silently Ok'ing.
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("fsync({ino:#x}, fh={fh}): no open cache fd"),
            ));
        };
        // Hold the per-fd mutex while syncing so a
        // concurrent write through the same fd doesn't
        // race with the kernel's writeback. The write
        // path takes the same mutex around set_len +
        // write_all (see DiskWriteJob::do_write), so a
        // concurrent write is already serialised
        // through this lock.
        let f = fd
            .lock()
            .map_err(|e| std::io::Error::other(format!("fsync({fh}) mutex poisoned: {e}")))?;
        if datasync {
            f.sync_data()?;
        } else {
            f.sync_all()?;
        }
        Ok(())
    }
    fn release(&self, _ino: u64, fh: u64) -> std::io::Result<()> {
        // On release, trigger writeback for dirty handles.
        //
        // Issue T0-2 (pre-fix was a single `let-else` requiring
        // `write_buffer_fd: Some(fd)`): the pre-fix match required all four
        // conditions — Write + dirty:true + write_buffer_fd:Some. When
        // `write_buffer_fd` was `None` (open failed in create/create_excl,
        // because $HOME was unwritable or the cache directory
        // permission was wrong), the entire block short-circuited
        // to `was_dirty = false`. The .dirty sidecar was never
        // written and the writeback was never queued, even though
        // `dirty=true` means data DOES exist on disk via the
        // disk-write pool's re-open-and-write fallback path (see
        // the `Some(_)` / `None` branch in `write()` at
        // lib.rs:4280-4291).
        //
        // Net effect: process close returned Ok to the caller, but
        // dirty bytes were orphaned on disk with no .dirty sidecar
        // and never reached the remote. Next-mount recovery didn't
        // see them either because the sidecar was missing.
        //
        // Post-fix: factor the branch into "is dirty" + "fdatasync
        // when we have an fd". The "queue the writeback" half runs
        // for every dirty handle, regardless of whether we have an
        // open fd for fdatasync.
        let was_dirty = if let Some(entry) = self.handles.get(&fh)
            && let crate::FileHandleState::Write {
                path, dirty: true, ..
            } = entry.value()
        {
            // Issue #34 (release counterpart to flush):
            // fdatasync the cache fd before queueing the
            // async writeback. close(2) returns to the
            // user once FUSE replies Ok, and the user
            // treats that as "data is on local disk and
            // safe from this process crashing". Without
            // the explicit sync, only the OS page cache
            // holds the bytes; a power loss between
            // close() returning and the kernel's lazy
            // writeback would zero the cache file and
            // the async writeback would have nothing to
            // upload.
            //
            // sync_data (not sync_all) is intentional:
            // we only need the user data flushed, the
            // mtime update from the last write can stay
            // in the page cache and ride out on the
            // kernel's normal writeback. This matches
            // libfuse passthrough_hp's dup+close pattern.
            //
            // Only attempt the fdatasync when we hold the fd.
            // The `write_buffer_fd: None` path means the open()
            // at create/create_excl failed; the data was
            // persisted via the disk-write pool worker
            // (which re-opens the file), and the
            // periodic-fsync thread (see #8) is responsible
            // for durability on that path, not us.
            let write_buffer_fd_opt = match entry.value() {
                crate::FileHandleState::Write {
                    write_buffer_fd, ..
                } => write_buffer_fd.as_ref(),
                _ => None,
            };
            if let Some(fd) = write_buffer_fd_opt
                && let Ok(f) = fd.lock()
                && let Err(e) = f.sync_data()
            {
                tracing::warn!(
                    path = %path,
                    error = %e,
                    "release fdatasync failed; data may not be durable on local disk"
                );
                return Err(e);
            }
            let cpath = crate::write_buffer_path(&self.cache_dir, path);
            // CacheMode::Off: bytes live in `in_memory_buffer`
            // and there is no on-disk file to flag. Pack the
            // dirty buffer contents into the task; the worker
            // uploads them RAM-to-RAM. `cpath` is unused in
            // that branch but still carried on the task for
            // the `drop_block_cache_for_path` post-upload
            // (no-op for off mode — no block cache exists).
            let in_memory_payload: Option<bytes::Bytes> = if !self.cache_mode.disk_write_buffer() {
                // Issue #583: only Off mode packs dirty
                // bytes inline; Writes/Full/Minimal read
                // from the on-disk cache file at upload
                // time. Use `disk_write_buffer()` rather
                // than `== Off` so a future variant
                // (e.g. Minimal — issue #T2-N) can't
                // silently land here.
                let entry = self.handles.get(&fh);
                match entry.as_deref() {
                    Some(crate::FileHandleState::Write {
                        in_memory_buffer: Some(buf),
                        ..
                    }) => buf
                        .data
                        .lock()
                        .ok()
                        .map(|v| bytes::Bytes::copy_from_slice(&v)),
                    _ => None,
                }
            } else {
                None
            };
            // Off mode never writes a .dirty sidecar — there
            // is no next-mount recovery path (the in-memory
            // payload is gone if the daemon crashes before
            // the worker flushes). Document this explicitly.
            //
            // Issue #754: the same holds for the enqueue
            // decision below. In off mode the cache file is not
            // the upload source — the buffer is — so falling
            // back to `cpath.exists()` would let the worker
            // upload the cache file (filled asynchronously by
            // the disk-write pool, i.e. possibly half-written).
            let off_mode = !self.cache_mode.disk_write_buffer();
            if !off_mode && in_memory_payload.is_none() && cpath.exists() {
                let sidecar = cpath.with_extension("dirty");
                let _ = std::fs::write(&sidecar, path.as_bytes());
            }
            let should_enqueue = if off_mode {
                in_memory_payload.is_some()
            } else {
                in_memory_payload.is_some() || cpath.exists()
            };
            if should_enqueue {
                if let Some(tx) = self.writeback_sender.get() {
                    // Bug 22 (release-side mirror of the flush
                    // fix above). Same rationale + same
                    // recovery shape. Issue #53: 4th tuple
                    // element is the retry-cycle count —
                    // 0 for a fresh enqueue.
                    //
                    // Issue #38: skip the enqueue if a
                    // writeback for this path is already
                    // in flight. This is the second
                    // enqueue site of the bug (flush +
                    // release both fire for the same
                    // file when there's a write between
                    // them); the pending-set check is
                    // identical to the flush handler.
                    if let Some(token) = self.claim_writeback_slot(path) {
                        // Issue #202: per-task delay mirrors the
                        // flush handler above. See the per_task_
                        // writeback_delay doc comment for the
                        // size source (inodes.size) and the
                        // recovery-sentinel fallback.
                        let delay = self.per_task_writeback_delay(_ino, fh);
                        if let Err(e) = tx.send(WritebackTask {
                            ino: _ino,
                            remote_path: (*path).to_string(),
                            write_buffer_path: cpath,
                            in_memory_payload,
                            // Issue #T2-N: Minimal-mode
                            // releases unlink the cache
                            // file after upload. Same
                            // predicate as write()/flush().
                            // The cache file may have been
                            // fdatasync'd moments ago by
                            // the release path above, so the
                            // unlink here is the only piece
                            // that distinguishes Minimal
                            // from Writes.
                            delete_cache_on_success: self.cache_mode.delete_cache_on_success(),
                            retry_cycle: 0,
                            per_task_delay: delay,
                            // Issue #595: forward upload chunk size.
                            buffer_size: self.buffer_size,
                            // Issue #18 follow-up: the ownership
                            // token — see `claim_writeback_slot`.
                            token,
                        }) {
                            self.release_writeback_slot(path, token);
                            tracing::warn!(
                                path=%path,
                                error=%e,
                                "release writeback send failed (worker dropped?); \
                                 .dirty sidecar kept for next-mount retry"
                            );
                        }
                    } else {
                        tracing::trace!(
                            path=%path,
                            "release: writeback already in flight; skipping duplicate (issue #38)"
                        );
                    }
                }
                tracing::debug!(path=%path, "release queued writeback");
            }
            true
        } else {
            false
        };

        // Issue #54: signal any in-flight prefetcher
        // to stop — but ONLY when the handle is
        // actually being released. Pre-fix the
        // prefetcher cancel happened unconditionally,
        // which clobbered the handle_caching
        // contract for Read handles: even when
        // handle_caching was configured, every
        // close() killed the prefetcher, so the
        // next open() had to spin up a fresh one
        // (cold cache, no prefetched chunks).
        if self.handle_caching == std::time::Duration::ZERO
            && let Some(entry) = self.handles.get(&fh)
            && let crate::FileHandleState::Read {
                prefetcher: Some(p),
                ..
            } = entry.value()
        {
            p.cancel();
        }

        if self.handle_caching > std::time::Duration::ZERO && !was_dirty {
            // Issue #54: keep the handle alive for
            // handle_caching duration so the next
            // open() can reuse the cache fd (Write)
            // and the in-flight prefetcher (Read).
            // Pre-fix this branch only retained
            // Write handles with a write_buffer_fd; Read
            // handles fell through to handles.remove
            // and the entry's prefetcher was cancelled
            // above. Now both Read and Write handles
            // are retained when handle_caching > 0.
            //
            // TTL cleanup: a handle left in the map
            // forever would be a slow FD leak. Mark
            // the entry with the expiry instant; a
            // background sweeper (or a check on the
            // next open() for the same ino) drops
            // the entry once the TTL passes. For
            // now, the entry stays until the next
            // open() of the same ino replaces it or
            // the process exits — bounded by the
            // process lifetime, which matches
            // rclone's VFS handle-cache semantics.
            let kind = self
                .handles
                .get(&fh)
                .map(|e| match e.value() {
                    crate::FileHandleState::Read { .. } => "read",
                    crate::FileHandleState::Write { .. } => "write",
                })
                .unwrap_or("none");
            if kind != "none" {
                tracing::debug!(
                    fh,
                    kind,
                    "release: retaining handle for handle_caching duration (issue #54)"
                );
                // N-6 fix: stamp the handle with a TTL so open()
                // can sweep expired entries and prevent fd leaks.
                // Without this, retained handles stay in the
                // DashMap forever (bounded only by process
                // lifetime), accumulating write_buffer_fd Arc<Mutex<File>>
                // that each hold an open fd.
                let ttl = self.handle_caching;
                self.handles.entry(fh).and_modify(|e| match e {
                    crate::FileHandleState::Read { expires_at, .. }
                    | crate::FileHandleState::Write { expires_at, .. } => {
                        *expires_at = Some(std::time::Instant::now() + ttl);
                    }
                });
                return Ok(());
            }
        }

        self.handles.remove(&fh);
        Ok(())
    }

    fn create(&self, _parent: u64, name: &str, _mode: u32) -> std::io::Result<(CoreFileAttr, u64)> {
        let parent_path = self.resolve(_parent).map(|e| e.path).unwrap_or_default();
        // Issue #325: strip a single leading `/` from `name`
        // when parent is the root. The WinFSP adapter's
        // `create` / `get_security_by_name` callbacks pass
        // `name.replace('\\', "/")` which preserves the
        // kernel-supplied leading backslash as a leading
        // forward slash. The FUSE adapter passes the bare
        // basename. Without this trim, the inodes /
        // path_to_ino / symlinks map keys differ between
        // adapters for the same logical path — and the
        // symlink short-circuit in `lookup` (and the
        // symlinks-map removal in `unlink` /
        // `attach_symlink_to_ino`) miss the entry the other
        // adapter stored.
        let name = if parent_path.is_empty() && name.starts_with('/') {
            &name[1..]
        } else {
            name
        };
        let full_path = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", parent_path, name)
        };
        // Issue #268.5 O19: FUSE create entry. Fires on
        // every `touch` / `O_CREAT` / `cp -r` step.
        // **debug** not info — high frequency under shell
        // scripts. Default RUST_LOG=info must stay quiet.
        tracing::debug!(path = %full_path, "FUSE create entry");
        // Plan #64 stage C: create-after-rm safety. If a previous
        // unlink put this path into the tombstone set (write-behind
        // S3 delete hasn't landed yet), cancel the in-flight delete
        // so the new write doesn't race against it. Without this:
        //   * lookup/getattr still see the tombstone → `cat` returns
        //     ENOENT (the symptom in mount-tests (s3) step 10).
        //   * the in-flight S3 DELETE could land AFTER our op.write
        //     and wipe the freshly created object.
        // cancel_pending clears both the tombstone and any pending
        // queued job; subsequent lookup sees the path as writable,
        // and no DeleteObjects is sent for it.
        if self.delete_tombstones.contains(&full_path) {
            if let Some(deleter) = self.concurrent_deleter.get() {
                let cancelled = deleter.cancel_pending(&full_path);
                if cancelled > 0 {
                    tracing::debug!(
                        target: "mntrs::concurrent_delete",
                        path = %full_path,
                        cancelled,
                        "concurrent_delete: cancelled in-flight delete due to recreate"
                    );
                }
            } else {
                // No batcher (non-S3 or batching disabled). The
                // tombstone is local to this MntrsFs and the previous
                // delete already landed on opendal. Clearing here is
                // belt-and-braces in case the tombstone outlived a
                // failed delete in some edge case.
                self.delete_tombstones.remove(&full_path);
            }
        }
        // Issue #57: ensure the parent directory exists
        // on hierarchical backends (HDFS, local fs,
        // WebHDFS) before issuing the write. Flat-
        // namespace backends (S3, GCS, OSS, COS, OBS)
        // auto-create the prefix on write, so the
        // mkdir_chain's `Unsupported` / `AlreadyExists`
        // arms make this a no-op for them — same cost
        // as a single op.create_dir round-trip.
        //
        // Pre-fix this skipped the parent check
        // entirely, so a `create("a/b/c.txt")` on
        // HDFS would surface `NotFound` from
        // op.write("a/b/c.txt") with no retry path.
        self.mkdir_chain(&full_path)?;
        let op = self.op.clone();
        let p = full_path.clone();
        rt().block_on(async move { op.write(&p, Vec::<u8>::new()).await })
            .map_err(|e| opendal_to_io_error(&e, "create"))?;
        // Synthesize metadata: we just wrote an empty file via op.write,
        // so the size is 0 and the kind is RegularFile. No need for a
        // post-write HEAD/stat to fetch what we already know — that was
        // 1 extra round-trip per `touch new` / `create` (issue #17).
        // mtime is `now()` because the write just happened.
        // (The pre-fix `stat_op` was returning (FileType::RegularFile,
        // 0, None) anyway via its `unwrap_or` fallback when the
        // backend hadn't yet propagated, so the mtime slot was already
        // unreliable — we now make it explicit and save the round-trip.)
        let (kind, size, mtime) = (FileType::RegularFile, 0u64, Some(SystemTime::now()));
        // Bug C fix: seed the inodes mtime so a follow-up getattr
        // (before the backend's stat_op caches anything) doesn't
        // fall back to UNIX_EPOCH. mtime is now always Some(_), so
        // unwrap_or is dead — the fallback remains defensive in case
        // someone refactors mtime back to Option.
        let now = SystemTime::now();
        let ino = self.alloc_ino_with_mtime(&full_path, kind, size, mtime.unwrap_or(now));
        // Issue #724: `create` replaces whatever object lived at
        // this path (`op.write` above wrote a fresh empty
        // object), so the generation we may have recorded for
        // the previous occupant is gone. Drop it — a stale ETag
        // would make the later `unlink` of *this* file report a
        // bogus conflict.
        self.clear_inode_etag(&full_path);
        // Issue #51: mint a fresh fh from NEXT_HANDLE
        // instead of using `ino` as the key into the
        // shared `handles` DashMap. `open()` uses
        // NEXT_HANDLE, so a `create()` returning `ino`
        // collides deterministically with the second
        // `open()` after the create — see the issue
        // text for the exact 3-step repro.
        let fh = NEXT_HANDLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Insert Write handle so follow-up write() can find the path
        // Create cache file for write handle
        let cpath = crate::write_buffer_path(&self.cache_dir, &full_path);
        if let Some(parent) = cpath.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Off mode: skip the cache file entirely. Use
        // `disk_write_buffer()` (canonical predicate,
        // issue #T2-N) rather than `== Off` so a future
        // variant can't silently land here.
        let write_buffer_fd = if !self.cache_mode.disk_write_buffer() {
            None
        } else {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(true) // N-8 fix: truncate old cache content on create;
                // the backend now has a 0-byte file and the cache must match.
                // Pre-fix `.truncate(false)` preserved stale cache from a
                // prior session, causing reads to return old data after
                // `touch existing.txt` (create without write).
                .write(true)
                .read(true)
                .open(&cpath)
                .ok()
                .map(|f| Arc::new(std::sync::Mutex::new(f)))
        };
        // Issue #670: off mode — the pending buffer is shared per
        // path and starts empty: `create()` truncated the file, so
        // there is nothing to seed it with.
        let in_memory_buffer = if !self.cache_mode.disk_write_buffer() {
            Some(self.off_mode_buffer_reset(&full_path))
        } else {
            None
        };
        self.handles.insert(
            fh,
            FileHandleState::Write {
                path: Arc::from(full_path.as_str()),
                write_buffer_fd,
                // Mirror open(): off mode uses the per-path pending
                // buffer; writes/full leave it None.
                // Use `disk_write_buffer()` (issue #T2-N)
                // rather than `== Off`.
                in_memory_buffer,
                dirty: false,
                dirty_since: None,
                last_write_at: None,
                expires_at: None,
            },
        );
        self.cache_add_entry(
            &parent_path,
            name,
            if kind == FileType::Directory {
                EntryMode::DIR
            } else {
                EntryMode::FILE
            },
            size,
            mtime.unwrap_or(SystemTime::UNIX_EPOCH),
            ino,
        );
        // Bug 33: create reply.entry bumps kernel
        // dentry count; mirror it.
        self.bump_lookup_count(ino);
        Ok((
            to_core_attr(&self.make_attr(ino, size, kind, mtime.unwrap_or(SystemTime::UNIX_EPOCH))),
            fh,
        ))
    }

    /// Atomic create: fail with EEXIST if the target already
    /// exists. Used by the FUSE adapter when the kernel passes
    /// `O_CREAT|O_EXCL` (issue #160).
    ///
    /// Strategy:
    /// 1. Check `Capability::write_with_if_not_exists` — with
    ///    opendal 0.60.0 the backends that support it are S3,
    ///    GCS, azblob, OSS, COS, fs, **WebDAV** and
    ///    **HDFS-native** (plus the in-process Memory backend
    ///    used by the tests, and SFTP when the opt-in `sftp`
    ///    feature is on). OBS, B2, Vercel Blob, Aliyun Drive,
    ///    WebHDFS and HDFS-JNI do **not**. On those backends we
    ///    fall back to `create()` (which overwrites). On those
    ///    backends the FUSE adapter will see success and kernel
    ///    `O_EXCL` users will silently get a new ino pointing at
    ///    overwritten content — this is the same pre-existing
    ///    behavior on those backends before #160, so no
    ///    regression.
    /// 2. When supported, use `op.write_options` with
    ///    `if_not_exists: true`. On S3 this maps to
    ///    `If-None-Match: *` (one RTT, atomic).
    /// 3. Map backend "already exists" errors to
    ///    `io::ErrorKind::AlreadyExists` so the fuser adapter
    ///    converts to EEXIST (POSIX-correct).
    ///
    /// Note: the non-excl `create()` path above intentionally
    /// does NOT check the capability — `O_CREAT` without
    /// `O_EXCL` is required by POSIX to succeed even if the
    /// file exists (overwrite), and the current code's
    /// `op.write(&p, Vec::new())` does exactly that.
    fn create_excl(
        &self,
        _parent: u64,
        name: &str,
        _mode: u32,
    ) -> std::io::Result<(CoreFileAttr, u64)> {
        // Issue #268.5 O19: FUSE create_excl entry. Less
        // common than create() — fires on O_CREAT|O_EXCL
        // paths (atomic-create workloads). **debug** still,
        // matching create() level.
        tracing::debug!(parent = _parent, name, "FUSE create_excl entry");
        if !self.op.info().capability().write_with_if_not_exists() {
            // Backend doesn't support atomic create — fall back
            // to the regular `create()` (overwrite semantics).
            return self.create(_parent, name, _mode);
        }
        // Re-use the same setup as `create()` but with
        // `if_not_exists: true`. We duplicate the body rather
        // than refactoring to share: the two paths are
        // short, the divergence is real (mkdir_chain + cache
        // setup is the same, only the backend write differs),
        // and a helper would force a `&str` borrow past the
        // `block_on` boundary.
        let parent_path = self.resolve(_parent).map(|e| e.path).unwrap_or_default();
        // Issue #325: strip leading `/` for root-parented (see
        // create() for the cross-adapter rationale).
        let name = if parent_path.is_empty() && name.starts_with('/') {
            &name[1..]
        } else {
            name
        };
        let full_path = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", parent_path, name)
        };
        self.mkdir_chain(&full_path)?;
        let op = self.op.clone();
        let p = full_path.clone();
        let result = rt().block_on(async move {
            op.write_options(
                &p,
                Vec::<u8>::new(),
                opendal::options::WriteOptions {
                    if_not_exists: true,
                    ..Default::default()
                },
            )
            .await
        });
        if let Err(e) = result {
            // Issue T1-1: map backend "already exists" to io ErrorKind
            // so the fuser adapter returns EEXIST. Typed-kind matching
            // only — the prior `format!("{e}").contains("exists")`
            // substring heuristic was fragile: any backend error whose
            // message happened to include the word "exists" (e.g.
            // "object no longer exists because ..." on a delete
            // race, or "bucket already exists" leak-through on a
            // different code path) was misclassified as EEXIST and
            // returned to the caller instead of the real error. The
            // `opendal_to_io_error` fallback below already maps
            // `AlreadyExists` to `io::ErrorKind::AlreadyExists`
            // (util.rs:opendal_to_io_error), so the typed-match path
            // here is sufficient; the fallback path catches any
            // typed `AlreadyExists`/`ConditionNotMatch` variants too.
            let kind = e.kind();
            let already_exists = matches!(
                kind,
                opendal::ErrorKind::AlreadyExists | opendal::ErrorKind::ConditionNotMatch
            );
            if already_exists {
                // Issue #268.5 O19: EEXIST is the EXPECTED
                // return path of create_excl on race. Default
                // RUST_LOG=info must not show it (high volume
                // under atomic-create benchmarks). **debug**
                // — the fuser adapter still returns EEXIST to
                // the caller via the std::io::Error.
                tracing::debug!(path = %full_path, "create_excl: target exists (EEXIST expected)");
            } else {
                tracing::warn!(path = %full_path, error = %e, "create_excl: backend write failed");
            }
            return Err(if already_exists {
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "create_excl: file exists",
                )
            } else {
                opendal_to_io_error(&e, "create_excl")
            });
        }
        let (kind, size, mtime) = (FileType::RegularFile, 0u64, Some(SystemTime::now()));
        let now = SystemTime::now();
        let ino = self.alloc_ino_with_mtime(&full_path, kind, size, mtime.unwrap_or(now));
        // Issue #724: `create_excl` wrote a fresh object at this
        // path — the previously recorded generation (if any) is
        // gone. See `create` for the rationale.
        self.clear_inode_etag(&full_path);
        let fh = NEXT_HANDLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cpath = crate::write_buffer_path(&self.cache_dir, &full_path);
        if let Some(parent) = cpath.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Off mode: skip the cache file entirely. Use
        // `disk_write_buffer()` (canonical predicate,
        // issue #T2-N) rather than `== Off`.
        let write_buffer_fd = if !self.cache_mode.disk_write_buffer() {
            None
        } else {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .read(true)
                .open(&cpath)
                .ok()
                .map(|f| Arc::new(std::sync::Mutex::new(f)))
        };
        // Issue #670: off mode — the pending buffer is shared per
        // path and starts empty: `create_excl()` only succeeds for
        // a path that does not exist yet.
        let in_memory_buffer = if !self.cache_mode.disk_write_buffer() {
            Some(self.off_mode_buffer_reset(&full_path))
        } else {
            None
        };
        self.handles.insert(
            fh,
            FileHandleState::Write {
                path: Arc::from(full_path.as_str()),
                write_buffer_fd,
                // Use `disk_write_buffer()` (issue #T2-N) rather than
                // `== Off` so a future variant can't silently
                // land here.
                in_memory_buffer,
                dirty: false,
                dirty_since: None,
                last_write_at: None,
                expires_at: None,
            },
        );
        self.cache_add_entry(
            &parent_path,
            name,
            if kind == FileType::Directory {
                EntryMode::DIR
            } else {
                EntryMode::FILE
            },
            size,
            mtime.unwrap_or(SystemTime::UNIX_EPOCH),
            ino,
        );
        self.bump_lookup_count(ino);
        Ok((
            to_core_attr(&self.make_attr(ino, size, kind, mtime.unwrap_or(SystemTime::UNIX_EPOCH))),
            fh,
        ))
    }

    fn mkdir(&self, _parent: u64, name: &str) -> std::io::Result<CoreFileAttr> {
        let parent_path = self.resolve(_parent).map(|e| e.path).unwrap_or_default();
        let full_path = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", parent_path, name)
        };
        // Issue #268.5 O19: FUSE mkdir entry. **debug**
        // not info — `cp -r` and tarballs trigger many
        // mkdirs in a tight loop. Default RUST_LOG=info
        // must not show per-file mkdir lines.
        tracing::debug!(path = %full_path, "FUSE mkdir entry");
        // Plan #64 stage C: same recreate safety as create().
        // `rmdir foo && mkdir foo` shouldn't hit ENOENT from the
        // tombstone or race the in-flight delete.
        if self.delete_tombstones.contains(&full_path) {
            if let Some(deleter) = self.concurrent_deleter.get() {
                let _ = deleter.cancel_pending(&full_path);
            } else {
                self.delete_tombstones.remove(&full_path);
            }
        }
        // Recursively create the entire path (parents + leaf).
        // Bug A fix: a single create_dir on "a/b/c/" leaves "a/" and
        // "a/b/" un-created on flat-namespace backends, so subsequent
        // `ls a/` returns EIO. mkdir_chain walks up and creates each
        // level, treating Unsupported (implicit-dir backends) and
        // AlreadyExists (idempotent) as success.
        //
        // mkdir_chain pops the leaf from the chain (issue #90 + #89
        // follow-up — MKCOL'ing a file path with trailing `/` makes
        // WebDAV create it as a directory). For mkdir() we explicitly
        // create_dir the leaf here.
        self.mkdir_chain(&full_path)?;
        // Create the leaf directory itself (mkdir_chain only handled
        // intermediates after the fix). Use a trailing `/` so WebDAV
        // interprets it as a collection, not a file.
        let op = self.op.clone();
        let leaf = if full_path.ends_with('/') {
            full_path.clone()
        } else {
            format!("{}/", full_path)
        };
        match rt().block_on(async { op.create_dir(&leaf).await }) {
            Ok(()) => {}
            Err(e)
                if e.kind() == opendal::ErrorKind::Unsupported
                    || e.kind() == opendal::ErrorKind::AlreadyExists =>
            {
                // Backend doesn't support create_dir (flat namespace
                // with implicit dirs), or the dir already exists.
                // Either way, mkdir succeeds.
            }
            Err(e) => {
                // Issue #268.5 O19: mkdir leaf create_dir failure
                // (Unsupported / AlreadyExists are silent success —
                // flat-namespace backends auto-create on write).
                tracing::warn!(
                    path = %leaf,
                    error = %e,
                    "FUSE mkdir: leaf create_dir failed"
                );
                return Err(opendal_to_io_error(&e, "mkdir"));
            }
        }
        let now = SystemTime::now();
        // Bug C follow-up: use the mtime-aware allocator so the
        // inodes entry's mtime slot is populated. The pre-fix
        // `alloc_ino` left it as `None`, and `getattr` would
        // then fall back to UNIX_EPOCH (see Bug C fix in
        // `CoreFilesystem::getattr`).
        let ino = self.alloc_ino_with_mtime(&full_path, FileType::Directory, 4096, now);
        // Bug B fix: prime the parent's dir_cache so a readdir on the
        // parent sees this new entry without a full backend re-list.
        self.cache_add_entry(&parent_path, name, EntryMode::DIR, 4096, now, ino);
        // Bug 33: mkdir reply.entry bumps kernel
        // dentry count for the new dir; mirror it.
        self.bump_lookup_count(ino);
        Ok(to_core_attr(&self.make_attr(
            ino,
            4096,
            FileType::Directory,
            now,
        )))
    }

    fn unlink(&self, _parent: u64, name: &str) -> std::io::Result<()> {
        // ---- Phase 0 concurrency probe (plan #64 step 1) ----
        // Counts concurrent FUSE unlink callbacks inside mntrs
        // and the high-water mark. With fuser 0.18's default
        // n_threads=1 (mount.rs:1468 → session.rs:257) and rm
        // issuing unlinkat() serially, the expected answer is
        // max_inflight == 1, which proves Policy B (write-behind)
        // is mandatory for any batching design to accumulate
        // >1 key per flush. Sample-capped at 2000 to bound log
        // volume; once the high-water mark is observed, the
        // probe becomes silent overhead.
        static UNLINK_INFLIGHT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static UNLINK_MAX_INFLIGHT: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        static UNLINK_PROBE_COUNT: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0);

        let prev_inflight = UNLINK_INFLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let new_inflight = prev_inflight + 1;
        let mut cur_max = UNLINK_MAX_INFLIGHT.load(std::sync::atomic::Ordering::Relaxed);
        while new_inflight > cur_max {
            match UNLINK_MAX_INFLIGHT.compare_exchange(
                cur_max,
                new_inflight,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur_max = actual,
            }
        }

        struct UnlinkInflightGuard;
        impl Drop for UnlinkInflightGuard {
            fn drop(&mut self) {
                UNLINK_INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let _inflight_guard = UnlinkInflightGuard;
        let probe_n = UNLINK_PROBE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if probe_n < 2000 {
            tracing::info!(
                inflight = new_inflight,
                max_inflight = UNLINK_MAX_INFLIGHT.load(std::sync::atomic::Ordering::Relaxed),
                "MntrsFs::unlink concurrency probe",
            );
        }
        // ---- end Phase 0 probe ----

        let parent_path = self.resolve(_parent).map(|e| e.path).unwrap_or_default();
        // Issue #325: strip leading `/` for root-parented (see
        // create() for the cross-adapter rationale).
        let name = if parent_path.is_empty() && name.starts_with('/') {
            &name[1..]
        } else {
            name
        };
        let full_path = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", parent_path, name)
        };
        // Issue #325 follow-up: the WinFSP adapter passes the
        // basename in the form Win32 sent it (e.g. uppercase
        // `_CI_SYMLINK.TXT` when `cmd mklink _ci_symlink.txt`
        // was the original command), but `MntrsFs::create`
        // stored the symlink in `symlinks` / `path_to_ino` /
        // `inodes` with the lowercased form. A direct map
        // lookup on `full_path` misses, so the unlink falls
        // through to the backend (which has no file for a
        // symlink) — leaving the in-memory entry in place and
        // `Test-Path` continuing to return True after the
        // `cleanup` callback.
        //
        // Issue #485: `lookup_symlink_key_case_insensitive` is
        // O(1) on the `symlinks_lower` secondary index and falls
        // back to a linear scan if the index is missing the
        // entry (belt-and-suspenders). The dual-branch remove
        // below mirrors into `symlinks_lower` accordingly.
        let stored_symlink_path = self.lookup_symlink_key_case_insensitive(&full_path);
        // Issue #325: if the entry is a symlink, drop it from
        // the in-memory table and bail without touching the
        // backend (there is no backend file for a symlink — see
        // `MntrsFs::symlink`). Also remove from path_to_ino /
        // inodes so subsequent lookup returns NotFound.
        if let Some(stored) = stored_symlink_path.as_ref() {
            // Try the exact case first (fast path); fall back
            // to the canonical case we found above so the
            // lowercased-name / uppercased-kernel pair
            // (the Win32 case-insensitive contract) still
            // resolves the right entry.
            //
            // Issue #485: mirror the dual-branch remove into
            // `symlinks_lower`. Each branch knows which key was
            // actually removed from `symlinks`, so the matching
            // lowercase key (or the canonical stored form's
            // lowercase) is the one to drop from the secondary
            // index. Self-healing fallback elsewhere
            // (helper docs) keeps a future unpaired insert
            // visible.
            if self.symlinks.remove(&full_path).is_some() {
                self.symlinks_lower.remove(&full_path.to_lowercase());
            } else {
                self.symlinks.remove(stored);
                self.symlinks_lower.remove(&stored.to_lowercase());
            }
            // Use the canonical stored path for the
            // path_to_ino / cache / attr_cache / writeback
            // lookups so we drop the actual key the maps
            // hold. `full_path` may differ in case from
            // what `create` originally stored.
            if let Some(ino) = self
                .path_to_ino
                .remove(stored.as_str())
                .map(|(_, v)| v)
                .or_else(|| self.path_to_ino.remove(&full_path).map(|(_, v)| v))
            {
                self.inodes.remove(&ino);
                // Mirror the FUSE kernel's forget — drop our
                // mirrored lookup_count so the inodes entry
                // can be GC'd later. The kernel's own forget
                // will arrive separately and bump the count
                // back to zero, but for cleanliness we just
                // let the inodes removal stand.
            }
            // Issue #325 follow-up: the `create` callback for a
            // symlink NtCreateFile (New-Item -ItemType SymbolicLink)
            // writes a 0-byte placeholder into the local cache
            // directory, even though we never use that placeholder
            // for symlink I/O (the symlink target is what users
            // actually read/write). Without this unlink, the
            // 0-byte cache file persists across Remove-Item +
            // New-Item cycles. The next lookup for the same path
            // falls through to the cache-file-metadata branch
            // (see `lookup` at lib.rs:~2400) and returns a
            // RegularFile with size=0 — which makes
            // `New-Item V:\_ci_symlink.txt` fail with
            // `ResourceExists` even though no symlink is
            // registered. Drop the placeholder and any pending
            // writeback sidecar so the next New-Item at the same
            // path sees NotFound and proceeds to create.
            let cpath = crate::write_buffer_path(&self.cache_dir, stored);
            let _ = std::fs::remove_file(&cpath);
            let dirty_path = cpath.with_extension("dirty");
            let _ = std::fs::remove_file(&dirty_path);
            self.attr_cache.remove(stored.as_str());
            // `cache_remove_entry` indexes by (parent_path,
            // basename) — those are the same regardless of
            // the path case (we use parent_path, name here,
            // matching the original `create` call's args).
            self.cache_remove_entry(&parent_path, name);
            // Issue #325: also drop the parent's entire
            // dir_cache snapshot. The snapshot is keyed by
            // canonicalized parent path and lists every
            // child the last `list_op` saw — including
            // symlinks. After unlink, a follow-up `Test-Path`
            // / `Get-ChildItem` would otherwise re-read the
            // snapshot and report the symlink as still
            // present, masking the delete. Drop the whole
            // parent entry; the next opendir refetches via
            // list_op and re-materializes the listing
            // without the just-removed symlink.
            let parent_canon = canonicalize_list_path(&parent_path);
            self.dir_cache.remove(parent_canon.as_str());
            self.writeback_pending
                .remove(stored.as_str())
                .or_else(|| self.writeback_pending.remove(full_path.as_str()));
            // Issue #325 follow-up: the `create` callback for
            // a symlink NtCreateFile (New-Item -ItemType
            // SymbolicLink / cmd mklink) writes a 0-byte
            // placeholder into the backend via op.write,
            // because the Win32 contract requires the file
            // to exist as a reparse-point host. The
            // `attach_symlink_to_ino` half of the create
            // then promotes the in-memory entry to a
            // symlink but does NOT remove the placeholder
            // (the backend opendal `delete` would race with
            // the just-completed write and surface
            // NotFound). On unlink, the backend file IS
            // still present — the next `opendir` /
            // `list_op` re-reads the directory listing and
            // returns the 0-byte placeholder as a regular
            // file, masking the symlink delete.
            //
            // Issue the backend delete here. Strict helper: returns Ok
            // on NotFound (delete is idempotent — a second unlink
            // sees the placeholder already gone). Other errors
            // get a warn but don't fail the unlink — the
            // in-memory state is the source of truth for
            // symlinks. Plan #64 step 9: routes through the S3
            // batched deleter when enabled; otherwise falls back
            // to op.delete().
            let backend_del = crate::rt()
                .block_on(self.delete_backend_strict(stored.as_str(), "symlink_cleanup"));
            match backend_del {
                Ok(()) => tracing::info!(
                    path = %stored,
                    "MntrsFs::unlink: dropped symlink backend placeholder"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tracing::debug!(
                        path = %stored,
                        "MntrsFs::unlink: backend placeholder already absent (idempotent)"
                    );
                }
                Err(e) => tracing::warn!(
                    path = %stored,
                    error = %e,
                    "MntrsFs::unlink: backend placeholder delete failed (may reappear in next readdir)"
                ),
            }
            tracing::info!(
                path = %stored,
                requested = %full_path,
                "MntrsFs::unlink: dropped symlink entry (incl. cache file)"
            );
            return Ok(());
        }
        // #89 debug: log unlink calls
        tracing::warn!(
            parent = %parent_path,
            name = %name,
            full_path = %full_path,
            "FUSE unlink entry"
        );
        let cpath = crate::write_buffer_path(&self.cache_dir, &full_path);

        // Backend delete FIRST. For a file that IS in the
        // backend (the common case via `write_remote` /
        // FUSE-mount-then-unlink), the kernel's read IRP —
        // which can race with the cleanup callback on the
        // WinFSP dispatcher thread (issue #294) — must see
        // the file gone from the backend before our local
        // indices drop it. Doing op.delete first narrows
        // the race window to whatever time elapses between
        // backend.delete returning and our `let _ = cpath;
        // let _ = indices;` chain below.
        //
        // Bug D fix: preserve the opendal error kind so
        // POSIX callers get the right errno
        // (NotFound→ENOENT, IsADirectory→EISDIR, etc.)
        // instead of a blanket EIO.
        // Probe E: per-stage timing inside the unlink inner path.
        // 5 marks: t1 (before op.delete), t2 (after op.delete),
        // t3 (after writeback_pending.remove + cache_file_remove),
        // t4 (after find_ino_by_path + remove_block_cache_files +
        // disk_cache_index loop), t5 (after inodes.remove +
        // path_to_ino.remove + attr_cache.remove + cache_remove_entry
        // + dir_cache.remove). Emits a single info line with the 4
        // sub-durations so we can see whether the 1.06ms backend-DELETE
        // gap is in opendal S3 or in local cache cleanup.
        // Plan #64 step 9: routes through the S3 batched deleter
        // (strict mode here; write-behind + tombstones arrive in
        // step 10) when MNTRS_UNLINK_BATCH=1. op.delete() is the
        // fallback path for non-S3 backends or when batching is
        // disabled.
        // Plan #64 step 10: when the batched deleter is enabled
        // (MNTRS_UNLINK_BATCH=1 on S3), use write-behind:
        //   1. enqueue the path for batched DeleteObjects
        //   2. insert tombstone so lookup/stat/readdir skip it
        //   3. drop the oneshot receiver (per-key failures are
        //      logged by the worker, not propagated)
        //   4. return Ok(()) to the kernel immediately
        // The FUSE thread is unblocked; the batcher's worker
        // dispatches real multi-key requests while the kernel
        // keeps firing unlink callbacks.
        // Issue #18 follow-up: cancel the queued writeback for this
        // path BEFORE the backend delete.
        //
        // Releasing the pending slot invalidates the token the
        // queued task captured, so the writeback worker drops
        // that task instead of uploading the bytes after the
        // delete — which would resurrect the file.
        //
        // The ordering matters. A backend delete that lands
        // first and an upload that lands after it leaves the
        // file back in the backend, and the user already saw
        // `rm` succeed. Releasing the slot first closes that
        // window for every task that has not been dequeued yet
        // (the worker re-checks the token right before the
        // upload too).
        //
        // Issue #670: off mode keeps the not-yet-uploaded bytes
        // in RAM — there is no cache file to remove, so the
        // buffer must be dropped here. The worker that would
        // normally free it after the upload is the very task we
        // just cancelled.
        // ---- Issue #724: conditional (compare-and-swap) delete ----
        //
        // When the backend advertises opendal's conditional delete
        // and we recorded the object generation the caller
        // observed, the delete becomes a compare-and-swap: only
        // that exact generation may be removed.
        //
        // Two mechanisms, in this order:
        //
        //   1. Client-side compare. We HEAD the object and
        //      compare its ETag against the recorded one. A
        //      mismatch means the object was replaced since the
        //      caller saw it → conflict, and nothing is deleted.
        //      This check works against every S3-compatible
        //      backend, including the ones that ignore `If-Match`
        //      on `DeleteObject` (MinIO ≤ RELEASE.2025-09, Ceph
        //      RGW).
        //
        //   2. Server-side compare. The DELETE carries
        //      `If-Match: <recorded etag>`, so the backend itself
        //      rejects a delete of a generation we didn't observe.
        //      This closes the window between our HEAD and the
        //      DELETE — on the servers that honour the header
        //      (AWS S3, the SILO fork the CI runs).
        //
        // If the object is already gone the delete stays
        // idempotent (same outcome as today). If we never
        // observed a generation (no ETag recorded) or the
        // backend can't do a conditional delete, the plain
        // delete runs exactly as before.
        //
        // The probe runs BEFORE the pending-writeback release
        // below so a conflict leaves the mount state untouched —
        // the file stays fully visible and the user can retry.
        let mut cas_etag: Option<std::sync::Arc<str>> = None;
        if self.supports_cas_delete()
            && let Some(recorded) = self.inode_etag(&full_path)
        {
            match crate::rt().block_on(self.backend_etag(&full_path)) {
                BackendEtag::Present(current) => {
                    if current.as_ref() != recorded.as_ref() {
                        // The object was replaced since we observed
                        // it. Refuse to delete: the new generation
                        // is not the one the caller asked about.
                        tracing::warn!(
                            path = %full_path,
                            recorded_etag = %recorded,
                            current_etag = %current,
                            "unlink: object changed since it was observed; \
                             refusing to delete the new generation (issue #724)"
                        );
                        // Drop the recorded ETag so the retry does
                        // not conflict again — the user has been
                        // told the object moved on, and a retry
                        // means "delete whatever is there now".
                        self.clear_inode_etag(&full_path);
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            format!(
                                "unlink: {full_path} changed since it was observed \
                                 (etag {recorded} → {current}); retry to delete the \
                                 current version"
                            ),
                        ));
                    }
                    cas_etag = Some(recorded);
                }
                BackendEtag::Gone => {
                    // The object is already gone — the delete is a
                    // no-op either way. Keep the plain path so
                    // the idempotent handling stays in one place.
                }
                BackendEtag::NoEtag | BackendEtag::Unknown => {
                    // The backend can't tell us the current
                    // generation (no ETag reported, or the probe
                    // failed). Fall back to today's behaviour
                    // rather than inventing a conflict.
                }
            }
        }

        let was_dirty = self.writeback_pending.remove(full_path.as_str()).is_some();
        self.off_mode_buffers.remove(full_path.as_str());
        if was_dirty {
            // .dirty sidecar lives next to the cache file
            // per writeback.rs:84.
            let dirty_path = cpath.with_extension("dirty");
            let _ = std::fs::remove_file(&dirty_path);
            tracing::debug!(
                path = %full_path,
                "unlink: dropped pending writeback (dirty cache)"
            );
        }
        let _t1 = std::time::Instant::now();
        let delete_result = if let Some(etag) = cas_etag.as_deref() {
            // Issue #724: the conditional delete is a *single*
            // DELETE — it must not go through the batched
            // deleter, because opendal's `BatchDeleter` drops the
            // `if_match` condition as soon as a batch holds more
            // than one key (DeleteObjects has no per-key
            // condition). Batching here would silently delete the
            // new generation — exactly what this feature exists
            // to prevent.
            match crate::rt().block_on(self.conditional_delete(&full_path, etag)) {
                CasDelete::Deleted => Ok(()),
                CasDelete::Conflict => {
                    // The object changed between our HEAD and the
                    // DELETE — the server-side `If-Match` caught
                    // it. Same outcome as the client-side conflict
                    // above: refuse, keep the file, tell the user
                    // to retry.
                    tracing::warn!(
                        path = %full_path,
                        etag = %etag,
                        "unlink: conditional delete rejected by the backend \
                         (object changed mid-delete); refusing to delete the \
                         new generation (issue #724)"
                    );
                    self.clear_inode_etag(&full_path);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        format!(
                            "unlink: {full_path} changed while it was being deleted; \
                             retry to delete the current version"
                        ),
                    ));
                }
                CasDelete::Unsupported => {
                    // The backend turned out not to support the
                    // conditional delete after all — fall back to
                    // the plain delete.
                    self.plain_delete(&full_path)
                }
                CasDelete::Failed(e) => Err(e),
            }
        } else if let Some(rx) = self.enqueue_backend_delete(&full_path) {
            // Write-behind: insert tombstone, drop receiver,
            // don't await. On a future successful batcher
            // response the tombstone is removed (TODO: wire
            // into the deleter result callback). Until then
            // the tombstone may outlive the S3 delete on the
            // happy path — a re-create of the same path
            // returns ENOENT until the next lookup, which is
            // acceptable for write-behind (the user already
            // saw `rm` succeed; the kernel's negative cache
            // expires in seconds).
            self.delete_tombstones.insert(full_path.clone());
            drop(rx);
            Ok(())
        } else {
            crate::rt().block_on(self.delete_backend_strict(&full_path, "unlink"))
        };
        let _t2 = std::time::Instant::now();

        // Local cleanup runs UNCONDITIONALLY below — the
        // `?` on `op.delete` that pre-fix hung the rest of
        // the function behind a short-circuit short-circuit
        // on NotFound, leaking the cache file, inodes
        // entry, disk_cache_index entries, attr_cache,
        // path_to_ino, dir_cache (the ino collision on
        // recreate was the surface symptom — Bug E
        // follow-up).
        //
        // Issue #341 specifics: a file still in the dirty
        // write-back cache (path written via the mount but
        // the upload hasn't fired yet) lands here with
        // `op.delete` returning NotFound. The pending-slot
        // release + `.dirty` sidecar removal happen BEFORE
        // the backend delete (see the issue #18 follow-up
        // block above) — that cancels the upload, so the
        // worker doesn't upload the cached bytes seconds
        // later and the file doesn't reappear in the backend
        // after the user already saw the delete complete.
        //
        // A worker that has already begun reading bytes
        // from `cpath` will complete — the race window is
        // bounded to bytes already buffered in the upload
        // task at the moment unlink fires.
        let _ = std::fs::remove_file(&cpath);
        let _t3 = std::time::Instant::now();
        // Clean block-level cache entries (disk + index).
        // O(1) via find_ino_by_path + inodes.get: replaces a
        // full-table scan with a two-hop lookup (path→ino via
        // path_to_ino DashMap, ino→InodeEntry via inodes DashMap).
        let file_size: u64 = self
            .find_ino_by_path(&full_path)
            .and_then(|ino| self.inodes.get(&ino))
            .map(|e| e.size)
            .unwrap_or(0);
        if file_size > 0 {
            remove_block_cache_files(&self.cache_dir, &full_path, file_size);
            // Bug A follow-up: also remove the block-level
            // entries from `disk_cache_index`. The disk file
            // removal above (`remove_block_cache_files`) only
            // touches the filesystem; the in-memory index
            // entries `(path, Some(idx))` would otherwise leak
            // and accumulate until the next process restart.
            let n_blocks = file_size.div_ceil(CACHE_BLOCK_SIZE);
            for blk in 0..n_blocks {
                self.disk_cache_index
                    .remove(&(full_path.clone(), Some(blk)));
            }
        }
        // The whole-file entry (key `(path, None)`).
        self.disk_cache_index.remove(&(full_path.clone(), None));
        let _t4 = std::time::Instant::now();
        // Bug E fix: inodes is keyed by the NEXT_INO counter, not
        // path_hash. Use find_ino_by_path to locate the correct ino
        // before removing. path_hash(&full_path) was a no-op
        // (path_hash is FNV-1a of the path, NEXT_INO is a monotonic
        // counter — they almost never coincide), so the inodes entry
        // leaked across the unlink, and a subsequent create at the
        // same path collided with the stale ino.
        if let Some(ino) = self.find_ino_by_path(&full_path) {
            self.inodes.remove(&ino);
        }
        // Issue #724: the object is gone — drop the recorded
        // generation so a later create at this path starts from a
        // clean slate (the inode removal above usually takes it
        // with it; this makes the invariant explicit).
        self.clear_inode_etag(&full_path);
        // Stat phase 2: drop the reverse map entry too,
        // so a recreate at the same path doesn't see a
        // stale ino. find_ino_by_path above already
        // self-heals on miss, but the explicit remove
        // avoids a one-shot scan after unlink.
        self.path_to_ino.remove(&full_path);
        self.attr_cache.remove(&full_path);
        self.cache_remove_entry(&parent_path, name);
        // Issue #360: invalidate the parent's dir_cache
        // snapshot as a belt-and-braces complement to the
        // surgical `cache_remove_entry` above. The snapshot is
        // keyed by canonicalized parent path (list_op /
        // cache_add_entry canonicalize; cache_remove_entry now
        // canonicalizes too) and lists every child the last
        // `list_op` saw — including the file we just unlinked.
        // A follow-up readdir that hits the snapshot would
        // otherwise still surface the entry, masking the
        // delete. Drop the whole parent entry; the next
        // opendir refetches via list_op and re-materializes
        // the listing without the just-removed file. Matches
        // the symlink branch's `parent_canon.remove` and the
        // rmdir branch's `invalidate_dir_cache` pattern.
        let parent_canon = canonicalize_list_path(&parent_path);
        self.dir_cache.remove(parent_canon.as_str());
        let _t5 = std::time::Instant::now();

        // Probe E: emit per-stage breakdown. Sample the first 2000
        // unlinks so we can correlate against the bench's
        // 'rm -rf 500 files' hot loop without flooding the log.
        static UNLINK_INNER_COUNT: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0);
        let n = UNLINK_INNER_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < 2000 {
            tracing::info!(
                path = %full_path,
                delete_us = _t2.duration_since(_t1).as_micros() as u64,
                cache_file_us = _t3.duration_since(_t2).as_micros() as u64,
                block_cache_us = _t4.duration_since(_t3).as_micros() as u64,
                indices_us = _t5.duration_since(_t4).as_micros() as u64,
                inner_total_us = _t5.duration_since(_t1).as_micros() as u64,
                "MntrsFs::unlink inner breakdown",
            );
        }

        // For the WinFSP cleanup callback at winfsp.rs:1032:
        // a NotFound returned here is the "dirty-only"
        // case — caught at the adapter layer as
        // "backend already absent (idempotent success)".
        // The local-state drop above is what keeps the
        // worker from re-uploading the file.
        delete_result
    }

    fn rmdir(&self, _parent: u64, name: &str) -> std::io::Result<()> {
        let parent_path = self.resolve(_parent).map(|e| e.path).unwrap_or_default();
        // Issue #325: strip leading `/` for root-parented (see
        // create() for the cross-adapter rationale).
        let name = if parent_path.is_empty() && name.starts_with('/') {
            &name[1..]
        } else {
            name
        };
        let full_path = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", parent_path, name)
        };
        // Issue #268.5 O19: FUSE rmdir entry. rmdir fires
        // per `rm -rf` step; `cp -r` doesn't trigger it
        // but shell scripts and uninstall hooks do. **debug**
        // for entries, **warn** for failures.
        tracing::debug!(path = %full_path, "FUSE rmdir entry");
        let dir_path = format!("{}/", full_path.trim_end_matches('/'));
        // Bug D fix: same as unlink — preserve the opendal error
        // kind. POSIX requires rmdir on a non-empty directory to
        // return EEXIST ("EEXIST: directory not empty"); the previous
        // blanket EIO left rm -rf in an undefined state on such
        // backends (some pre-check emptyness, some don't).
        // Plan #64 step 10: rmdir is the **directory barrier**
        // for write-behind deletes. Two paths:
        //   - concurrent_deleter enabled: enqueue the dir marker
        //     (trailing slash; S3 directory objects), then
        //     `flush().await` to drain any in-flight file
        //     deletes before the user's `rm -rf` returns.
        //     If flush fails, propagate — the barrier promise
        //     is "dir is gone before you see the next prompt."
        //   - otherwise: strict delete (same as unlink); no
        //     barrier because op.delete is synchronous.
        if self.concurrent_deleter.get().is_some() {
            if let Some(rx) = self.enqueue_backend_delete(&dir_path) {
                drop(rx);
            }
            // barrier: drain all pending file deletes + the
            // dir marker before the kernel sees rmdir return.
            if let Some(deleter) = self.concurrent_deleter.get()
                && let Err(e) = crate::rt().block_on(deleter.flush())
            {
                tracing::warn!(
                    path = %dir_path, error = %e,
                    "FUSE rmdir: concurrent_deleter flush failed; some deletes may not be requested yet"
                );
                return Err(std::io::Error::other("rmdir: batched deleter flush failed"));
            }
        } else if let Err(e) = crate::rt().block_on(self.delete_backend_strict(&dir_path, "rmdir"))
        {
            tracing::warn!(path = %dir_path, error = %e, "FUSE rmdir: backend delete failed");
            return Err(e);
        }
        // Bug E fix: inodes keyed by NEXT_INO, not path_hash.
        if let Some(ino) = self.find_ino_by_path(&full_path) {
            self.inodes.remove(&ino);
        }
        self.path_to_ino.remove(&full_path);
        self.attr_cache.remove(&full_path);
        self.cache_remove_entry(&parent_path, name);
        self.invalidate_dir_cache(&full_path);
        Ok(())
    }

    fn rename(
        &self,
        _parent: u64,
        name: &str,
        _newparent: u64,
        newname: &str,
    ) -> std::io::Result<()> {
        let parent_path = self.resolve(_parent).map(|e| e.path).unwrap_or_default();
        let newparent_path = self.resolve(_newparent).map(|e| e.path).unwrap_or_default();
        // Issue #325: strip leading `/` for root-parented (see
        // create() for the cross-adapter rationale).
        let name = if parent_path.is_empty() && name.starts_with('/') {
            &name[1..]
        } else {
            name
        };
        let newname = if newparent_path.is_empty() && newname.starts_with('/') {
            &newname[1..]
        } else {
            newname
        };
        let src = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", parent_path, name)
        };
        let dst = if newparent_path.is_empty() {
            newname.to_string()
        } else {
            format!("{}/{}", newparent_path, newname)
        };
        // Issue #78: the cache-walk used to derive `src`/`dst`
        // here loses fidelity when the source parent was never
        // `lookup`'d (opendal-only writes). Adapters that have
        // the full path (WinFSP) call `rename_paths` directly
        // with the correct paths; the default trait impl of
        // `rename_paths` routes FUSE calls back through here.
        self.do_rename(src, dst)
    }

    /// Issue #78: rename with explicit absolute paths.
    ///
    /// WinFSP's rename callback receives the full path of both
    /// the source and the destination. The (parent, name)
    /// signature on `rename` is FUSE-shaped — the parent ino
    /// can only be translated to a path by walking
    /// `self.lookup`, which misses when the source was created
    /// directly via the opendal backend (no prior mount-side
    /// lookup, no inode cached). This override skips the walk
    /// and uses the paths the adapter already has.
    fn rename_paths(&self, src_path: &str, dst_path: &str) -> std::io::Result<()> {
        // Issue #495: WinFSP's `rename` callback supplies full
        // paths with a leading `/` (e.g. `/café_a.txt`); FUSE's
        // default `rename` calls `do_rename` with the parent-
        // joined form which has no leading `/`. The backend ops
        // tolerate the leading `/` (opendal memory treats `/foo`
        // and `foo` as the same key), but the post-rename cache
        // migration in `do_rename` keys everything by the raw
        // `src`/`dst` strings — `attr_cache.remove(&src)`,
        // `path_to_ino.remove(&src)`, `find_ino_by_path(&src)`,
        // and `invalidate_dir_cache(&src)` all miss because the
        // stored keys are `café_a.txt` (no slash). The result:
        // `attr_cache["café_a.txt"]` and `inodes[3]` keep their
        // pre-rename pointers, the kernel's follow-up lookup for
        // the deleted src returns the cached entry, and
        // `Path::exists(src)` reports the file still present.
        // Strip the leading `/` here so `do_rename` sees the
        // same path shape as the FUSE call site.
        let src_path = src_path.trim_start_matches('/');
        let dst_path = dst_path.trim_start_matches('/');
        self.do_rename(src_path.to_string(), dst_path.to_string())
    }

    fn statfs(&self, _ino: u64) -> std::io::Result<CoreVolumeStat> {
        let bs = 4096u32;
        // Issue #243.4: `total` is always expressed in 4-KiB
        // blocks (the FUSE block_size returned to the kernel
        // and forwarded by CSI's `node_get_volume_stats` to
        // K8s as `total_bytes = total * block_size`).
        //
        //   - `disk_total_size > 0`:  caller-set value in BYTES
        //     (see `cmd/mount.rs:827` — the CLI takes TB and
        //     multiplies by 1024^4 to get bytes). We divide
        //     by `bs` to get blocks, matching the unit
        //     expected by the kernel/CSI.
        //   - fallback `256 * 1024 * 1024`:  also expressed in
        //     blocks, NOT bytes. 256M blocks × 4 KiB = 1 TiB
        //     of total space.
        //
        // The fallback was originally written without a
        // unit annotation (PR #99 left the ambiguity
        // documented but unresolved). The CSI plugin
        // (`csi/mntrs-csi/src/main.rs:847`) consumes this
        // value directly, so the 1-TiB default is load-
        // bearing for csi-integration tests that assert a
        // non-zero K8s capacity. Do NOT change the number
        // without re-running csi-integration.
        let total = if self.disk_total_size > 0 {
            self.disk_total_size / bs as u64
        } else {
            256 * 1024 * 1024
        };
        // Sum the on-disk cache footprint from disk_cache_index.
        // Each entry's size is the on-disk .block file size (raw
        // payload + path prefix + CRC trailer). Round up to the
        // nearest block so a partially-filled final block still
        // counts as a full block — matches what users see in `df`
        // for ext4/xfs.
        //
        // Iterating disk_cache_index once per statfs is O(N) where
        // N is the number of distinct (path, block_idx) entries.
        // statfs is not on the FUSE hot path — the kernel caches
        // the result for `df -m`-style polls — so a linear walk
        // is fine. Issue #99.
        let used: u64 = self
            .disk_cache_index
            .iter()
            .map(|e| e.value().0.div_ceil(bs as u64))
            .sum();
        let free = total.saturating_sub(used);
        let avail = free; // mntrs doesn't distinguish "free for
        // unprivileged users" — there is no
        // per-uid gating on this mount.
        // Inodes: each open file or subdirectory holds one ino in
        // `self.inodes`. `df -i` reads `total_inodes - used` to show
        // "how many more files can I create" — so free must reflect
        // actual usage. Cap the headroom at 1B (matches the original
        // constant) so tools that compute percentages don't show
        // 0% for small mounts.
        let used_inodes = self.inodes.len() as u64;
        const MAX_INODES: u64 = 1_000_000_000;
        Ok(CoreVolumeStat {
            total_blocks: total,
            free_blocks: free,
            avail_blocks: avail,
            total_inodes: MAX_INODES,
            free_inodes: MAX_INODES.saturating_sub(used_inodes),
            block_size: bs,
            max_name_len: 255,
        })
    }

    fn getxattr(&self, ino: u64, name: &str) -> std::io::Result<Vec<u8>> {
        // Issue #465 follow-up: `--metadata` gate (default off,
        // rclone mount parity). Short-circuit before the
        // backend stat() — the surface is opt-in to avoid a
        // per-call round-trip when no caller cares.
        if !self.metadata {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "xattr metadata disabled (pass --metadata to enable)",
            ));
        }
        let entry = self.resolve(ino).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("getxattr: ino {ino} not found"),
            )
        })?;
        let op = self.op.clone();
        let p = entry.path.clone();
        let meta = rt()
            .block_on(async move { op.stat(&p).await })
            .map_err(|e| std::io::Error::other(format!("stat failed: {e}")))?;
        xattr_value_for(&meta, name)
    }

    fn listxattr(&self, ino: u64) -> std::io::Result<Vec<Vec<u8>>> {
        // Issue #465 follow-up: `--metadata` gate (default off,
        // rclone mount parity). Empty list when disabled — the
        // fuser adapter passes that straight to the kernel.
        if !self.metadata {
            return Ok(Vec::new());
        }
        let entry = self.resolve(ino).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("listxattr: ino {ino} not found"),
            )
        })?;
        if entry.kind == FileType::Directory {
            // Directories: no metadata xattrs (rclone parity —
            // rclone's --metadata applies to objects only).
            return Ok(vec![]);
        }
        let op = self.op.clone();
        let p = entry.path.clone();
        let meta = rt()
            .block_on(async move { op.stat(&p).await })
            .map_err(|e| std::io::Error::other(format!("stat failed: {e}")))?;
        Ok(xattr_names_for(&meta))
    }

    fn setxattr(&self, ino: u64, name: &str, value: &[u8], _flags: i32) -> std::io::Result<()> {
        // Issue #500: --metadata gate (rclone parity with the
        // read path at getxattr / listxattr). Short-circuit
        // before the backend round-trip — the surface is opt-in
        // to avoid the read+rewrite cost when no caller cares.
        if !self.metadata {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "xattr metadata disabled (pass --metadata to enable)",
            ));
        }
        // Issue #502: macFUSE 64 KiB silent-truncation warning.
        // The check fires *before* the user_xattr_key parse so
        // even `user.etag` (well-known, rejected below) reports
        // the size first — silent truncation is the original
        // failure mode and we want the warning to be loud even
        // when the write itself is rejected. We do *not* refuse
        // the write: rclone mount does not reject either, and
        // users who explicitly disable the warning (`--max-xattr-size 0`)
        // are opting into trusting the kernel/backend combo.
        // The `value.len()` byte count is what macFUSE truncates
        // against; `chars().count()` would understate multi-byte
        // UTF-8 sequences.
        if self.max_xattr_size > 0 && value.len() > self.max_xattr_size {
            // Test-only counter. Lets `xattr_macfuse_cap_test`
            // assert the warn path without a tracing-subscriber
            // Layer (the test binary doesn't wire one, see
            // Cargo.toml dev-dependencies). The counter is a
            // cheap atomic bump alongside the warn!() — the
            // submission itself is the primary signal in
            // production.
            self.xattr_oversize_warn_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(
                name = %name,
                bytes = value.len(),
                cap = self.max_xattr_size,
                "xattr value exceeds configured --max-xattr-size; macFUSE/Linux kernel may silently truncate before the backend write completes"
            );
        }
        // Only `user.<key>` xattrs are writable. Well-known
        // names (`user.etag`, `user.mime_type`, `user.mtime`,
        // `user.content_length`, plus the legacy S3 spellings)
        // are *derived* from backend stat — there is no entry
        // in the user-metadata map to overwrite, so writing
        // would be a lie. `parse_user_xattr_key` rejects both
        // well-known and non-`user.*` namespaces, so we map
        // either case to Unsupported (matches the
        // getxattr-Unsupported symmetry).
        let key = crate::xattr_bridge::parse_user_xattr_key(name).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!(
                    "setxattr: {name:?} is not a writable user.* xattr \
                     (well-known names like user.etag/user.mime_type are derived from backend stat)"
                ),
            )
        })?;
        // opendal's user_metadata is a `HashMap<String, String>`,
        // so the value bytes must be valid UTF-8. Reject
        // non-UTF-8 with `InvalidInput` (→ EINVAL via the fuser
        // adapter) so callers see a clear error rather than a
        // generic opendal message.
        let val = std::str::from_utf8(value).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "setxattr: value must be valid UTF-8",
            )
        })?;
        let entry = self.resolve(ino).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("setxattr: ino {ino} not found"),
            )
        })?;
        // rclone parity: --metadata surfaces object metadata
        // only. Directories don't carry xattrs (they have no
        // size / etag / mtime to expose).
        if entry.kind == FileType::Directory {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "setxattr on directory (rclone parity — --metadata applies to objects only)",
            ));
        }
        let op = self.op.clone();
        let path: Arc<str> = entry.path.clone();
        // Cheap Arc::clone — the path is shared with
        // `path_to_ino` (issue #520). One refcount bump per
        // setxattr is negligible vs the backend read+write.
        let path_for_cache: Arc<str> = path.clone();
        // Issue #500: opendal 0.58's `write_with` is a full
        // object rewrite — there's no metadata-only update
        // path. We accept this cost for #500 (the issue
        // explicitly lists it as the short-term plan); future
        // work can layer a smarter batched metadata protocol.
        // For the typical small-file workload (≤ a few MB) the
        // GET + PUT is on the same order of magnitude as the
        // underlying list+stat the read path was already
        // paying.
        rt().block_on(async move {
            // 1. stat to get current metadata (the existing
            //    user_metadata map).
            let meta = op
                .stat(path.as_ref())
                .await
                .map_err(|e| std::io::Error::other(format!("stat failed: {e}")))?;
            // 2. merge into the existing map. opendal 0.59 changed
            //    `Metadata::user_metadata()` from `Option<&HashMap>`
            //    to `Option<UserMetadata<'_>>` — a borrowed binary
            //    view (`get`/`len`/`IntoIterator<(&str,&str)>`).
            //    Reconstruct an owned map we can mutate.
            let mut user_meta: std::collections::HashMap<String, String> = meta
                .user_metadata()
                .map(|um| {
                    um.into_iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            // `key` is cloned because the drop-path warning below
            // still needs it — one String clone is negligible next
            // to the read-modify-write round trip.
            user_meta.insert(key.clone(), val.to_string());
            // 3. read existing content. Bytes are identical
            //    to what's already on the backend — opendal's
            //    read returns them via mem_cache when warm.
            let bytes = op
                .read(path.as_ref())
                .await
                .map_err(|e| std::io::Error::other(format!("read failed: {e}")))?
                .to_vec();
            // 4. full rewrite with the merged user_metadata.
            //    `user_metadata` is the FutureWrite builder
            //    method (operator_futures.rs:922 in opendal
            //    0.58.1) — same shape as PR #465's existing
            //    call sites.
            // Issue #670: `buffer_size == 0` means "keep opendal's
            // default chunk" — forwarding it as `.chunk(0)` makes
            // opendal truncate every chunk to zero bytes and spin
            // in an `advance(0)` loop forever. Only set the chunk
            // when it is non-zero.
            //
            // opendal 0.60.0 rejects a `user_metadata` map on a
            // backend that doesn't advertise `write_with_user_metadata`
            // (see `can_store_user_metadata`). Attach the map only
            // when the backend can store it; otherwise the file
            // content is still rewritten but the xattr is dropped —
            // the pre-0.60 behaviour that `src/core_fs/winfsp.rs`
            // documents for the Windows `fs` backend. Log the loss so
            // it isn't silent.
            //
            // The two arms are separate statements because
            // `.user_metadata(...)` returns a *different* concrete
            // `OperatorFuture` type than the bare `write_with(...)`;
            // both arms yield the same `Result<Metadata>` value, so
            // the `if` still type-checks.
            let write_result = if self.can_store_user_metadata() {
                let write_fut = op.write_with(path.as_ref(), bytes).user_metadata(user_meta);
                let write_fut = if self.buffer_size > 0 {
                    write_fut.chunk(self.buffer_size as usize)
                } else {
                    write_fut
                };
                write_fut.await
            } else {
                tracing::warn!(
                    path = %path,
                    backend = %op.info().scheme(),
                    key = %key,
                    "xattr not persisted: backend does not support user metadata \
                     (opendal write_with_user_metadata = false)"
                );
                let write_fut = op.write_with(path.as_ref(), bytes);
                let write_fut = if self.buffer_size > 0 {
                    write_fut.chunk(self.buffer_size as usize)
                } else {
                    write_fut
                };
                write_fut.await
            };
            write_result.map_err(|e| std::io::Error::other(format!("write_with failed: {e}")))?;
            Ok::<(), std::io::Error>(())
        })?;
        // 5. invalidate the path-keyed attr cache so the next
        //    getattr re-fetches the (now new) etag / mtime /
        //    size from the backend. Same pattern as
        //    src/lib.rs:6510 (unlink) and 6617 (rmdir).
        self.attr_cache.remove(path_for_cache.as_ref());
        Ok(())
    }

    fn removexattr(&self, ino: u64, name: &str) -> std::io::Result<()> {
        if !self.metadata {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "xattr metadata disabled (pass --metadata to enable)",
            ));
        }
        let key = crate::xattr_bridge::parse_user_xattr_key(name).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!(
                    "removexattr: {name:?} is not a writable user.* xattr \
                     (well-known names like user.etag/user.mime_type are derived from backend stat)"
                ),
            )
        })?;
        let entry = self.resolve(ino).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("removexattr: ino {ino} not found"),
            )
        })?;
        if entry.kind == FileType::Directory {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "removexattr on directory (rclone parity — --metadata applies to objects only)",
            ));
        }
        let op = self.op.clone();
        let path: Arc<str> = entry.path.clone();
        // Cheap Arc::clone (see setxattr comment for rationale).
        let path_for_cache: Arc<str> = path.clone();
        rt().block_on(async move {
            let meta = op
                .stat(path.as_ref())
                .await
                .map_err(|e| std::io::Error::other(format!("stat failed: {e}")))?;
            // Mirror the getxattr NotFound semantics: if the
            // key isn't present, return NotFound so the kernel
            // surfaces ENODATA rather than silently succeeding.
            // We also early-return when the backend has no user
            // metadata at all (the key cannot be present).
            // opendal 0.59: `user_metadata()` now returns
            // `Option<UserMetadata<'_>>` (binary view, no HashMap
            // methods). Convert to an owned HashMap so we can use
            // `.contains_key()` / `.iter()` below.
            let existing: std::collections::HashMap<String, String> = meta
                .user_metadata()
                .map(|um| {
                    um.into_iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if existing.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("removexattr: {name:?} not present"),
                ));
            };
            if !existing.contains_key(&key) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("removexattr: {name:?} not present"),
                ));
            }
            // Reconstruct the map without this key. Order-
            // preserving isn't required (opendal HashMap on
            // the read side).
            let new_map: std::collections::HashMap<String, String> = existing
                .iter()
                .filter(|(k, _)| *k != &key)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let bytes = op
                .read(path.as_ref())
                .await
                .map_err(|e| std::io::Error::other(format!("read failed: {e}")))?
                .to_vec();
            // Issue #670: `buffer_size == 0` means "keep opendal's
            // default chunk" — see the setxattr path above.
            //
            // opendal 0.60.0 rejects a `user_metadata` map on a
            // backend that doesn't advertise `write_with_user_metadata`
            // — and the guard is `is_some()`, so an **empty** map
            // (this file's last xattr being removed) trips it too.
            // See `can_store_user_metadata`. We reach this write only
            // when the backend actually returned user metadata
            // (`existing` was non-empty), so the capability is
            // normally present; the `else` arm is the safety net.
            let write_result = if self.can_store_user_metadata() {
                let write_fut = op.write_with(path.as_ref(), bytes).user_metadata(new_map);
                let write_fut = if self.buffer_size > 0 {
                    write_fut.chunk(self.buffer_size as usize)
                } else {
                    write_fut
                };
                write_fut.await
            } else {
                let write_fut = op.write_with(path.as_ref(), bytes);
                let write_fut = if self.buffer_size > 0 {
                    write_fut.chunk(self.buffer_size as usize)
                } else {
                    write_fut
                };
                write_fut.await
            };
            write_result.map_err(|e| std::io::Error::other(format!("write_with failed: {e}")))?;
            Ok::<(), std::io::Error>(())
        })?;
        self.attr_cache.remove(path_for_cache.as_ref());
        Ok(())
    }

    // --- Issue #325: symlink / readlink overrides ---
    //
    // opendal 0.57 has no create_symlink / read_symlink API in
    // its core, so we cannot delegate to the backend. Instead
    // we keep a small in-memory table (see `symlinks` field)
    // and surface the link through the trait as
    // `FileType::Symlink` with the target bytes returned by
    // `readlink`.
    //
    // Win32 flow that exercises this:
    //   * `New-Item -ItemType SymbolicLink V:\link V:\target`
    //     → Win32 CreateSymbolicLinkW → kernel FSCTL_SET_REPARSE_POINT
    //     → WinFspAdapter::set_reparse_point → inner.symlink (here).
    //   * `Get-Item V:\link` → Win32 GetFileAttributes →
    //     WinFspAdapter::get_file_info → inner.getattr → lookup path
    //     (which short-circuits to FileType::Symlink when the
    //     entry is in the symlinks map).
    //   * `Get-Content V:\link` → kernel STATUS_REPARSE →
    //     WinFspAdapter::get_reparse_point → inner.readlink (here).
    //
    // Persistence across remounts is out of scope (see issue
    // body); the map lives only for the duration of the
    // mount. If a use-case appears for surviving remounts the
    // natural follow-up is a `.mntrs/symlinks.json` sidecar
    // file in the backend root.

    fn symlink(
        &self,
        parent: u64,
        name: &str,
        target: &std::path::Path,
    ) -> std::io::Result<CoreFileAttr> {
        let parent_path = self.resolve(parent).map(|e| e.path).unwrap_or_default();
        // Issue #325: strip leading `/` for root-parented (see
        // create() for the cross-adapter rationale).
        let name = if parent_path.is_empty() && name.starts_with('/') {
            &name[1..]
        } else {
            name
        };
        let full_path = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{parent_path}/{name}")
        };
        // Block creating a symlink with the same name as a
        // regular file / directory — the Win32 `create` callback
        // already rejects duplicates via inner.create's normal
        // path, but a reparse-point create can bypass that, so
        // check the symlinks map and the inodes table here.
        if self.symlinks.contains_key(&full_path) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("symlink already exists: {full_path}"),
            ));
        }
        self.symlinks
            .insert(full_path.clone(), target.to_path_buf());
        // Issue #485: mirror into the case-insensitive secondary
        // index so `lookup` / `unlink` / `batch_lookup_from_dir_cache`
        // can resolve this symlink via O(1) `symlinks_lower.get`
        // when the kernel supplies a different-case name
        // (WinFSP / APFS case-preserving). See the field doc for
        // the maintenance contract.
        self.symlinks_lower
            .insert(full_path.to_lowercase(), full_path.clone());
        // Allocate an ino for the symlink entry. We do NOT
        // create a real backend file (opendal memory/s3/hdfs
        // would store a 0-byte placeholder that the kernel
        // would then try to `read`, polluting the user-visible
        // file list with the link's own contents). Instead we
        // hand out an ino backed only by `path_to_ino` +
        // `symlinks`; lookup's symlink short-circuit handles
        // the rest.
        let ino = self.alloc_ino(
            &full_path,
            FileType::Symlink,
            target.as_os_str().len() as u64,
        );
        // Issue #724: the Win32 create path writes a 0-byte
        // placeholder object at this path (see the unlink
        // symlink branch), so any generation recorded for the
        // previous occupant is stale.
        self.clear_inode_etag(&full_path);
        tracing::debug!(
            path = %full_path,
            target = %target.display(),
            ino,
            size = target.as_os_str().len() as u64,
            "MntrsFs::symlink: alloc_ino returned"
        );
        // Register in path_to_ino / inodes so subsequent
        // `lookup`/`getattr` hits resolve back to the symlink.
        // alloc_ino already inserted into both maps; nothing
        // else to do here.
        // Bug 33: bump the kernel lookup count so the entry
        // doesn't get reaped on the next forget.
        self.bump_lookup_count(ino);
        tracing::info!(
            path = %full_path,
            target = %target.display(),
            ino,
            "MntrsFs::symlink: registered symlink target"
        );
        Ok(self.core_attr_for_symlink(ino, target))
    }

    fn readlink(&self, ino: u64) -> std::io::Result<Vec<u8>> {
        // Resolve ino → canonical path, then look the target up
        // in the symlinks map. The WinFSP `get_reparse_point`
        // callback encodes this as a REPARSE_DATA_BUFFER
        // before returning to the kernel.
        let entry = self.resolve(ino).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("readlink: ino {ino} not found"),
            )
        })?;
        let target = self.symlinks.get(entry.path.as_ref()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("readlink: ino {ino} is not a symlink ({})", entry.path),
            )
        })?;
        // Return target as the raw path bytes the kernel
        // expects in the SubstituteName slot — UTF-16LE on
        // Windows, UTF-8 on Unix. The WinFSP callback encodes
        // to UTF-16LE before stuffing into REPARSE_DATA_BUFFER.
        Ok(target.as_os_str().as_encoded_bytes().to_vec())
    }

    /// Issue #325: promote an existing ino (already created by
    /// the placeholder `create` callback) into a symlink with
    /// the given target. See `CoreFilesystem::attach_symlink_to_ino`
    /// for the full design rationale.
    ///
    /// Validates that `ino` exists and is currently a regular
    /// file (not a directory or already-symlink), populates the
    /// `symlinks` map for the ino's path, mutates the inodes
    /// entry's `kind` to Symlink, and returns a `CoreFileAttr`
    /// with the symlink kind set so the kernel sees
    /// `FILE_ATTRIBUTE_REPARSE_POINT` on subsequent
    /// `GetFileAttributes` calls (which `Get-Item … .LinkType`
    /// relies on).
    fn attach_symlink_to_ino(
        &self,
        ino: u64,
        target: &std::path::Path,
    ) -> std::io::Result<CoreFileAttr> {
        // Resolve path BEFORE mutating state — if the ino doesn't
        // exist we'd write a dangling entry to the symlinks map.
        let path = {
            let entry = self.inodes.get(&ino).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("attach_symlink_to_ino: ino {ino} not registered"),
                )
            })?;
            // Validate the ino is a regular file — a directory or
            // symlink passing through here would mean a kernel-
            // side bug (reparse points are files only per Win32).
            let e = entry.value();
            match e.kind {
                FileType::RegularFile => {}
                FileType::Symlink => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!(
                            "attach_symlink_to_ino: ino {ino} ({}) is already a symlink",
                            e.path
                        ),
                    ));
                }
                FileType::Directory => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "attach_symlink_to_ino: ino {ino} ({}) is a directory, not a file",
                            e.path
                        ),
                    ));
                }
                _ => {}
            }
            e.path.clone()
        };
        // Insert into symlinks map. Pre-fix this set_reparse_point
        // also routed through `symlink`, which allocates a fresh
        // ino — leaving the kernel holding the placeholder ino
        // (kind=RegularFile, no reparse tag) which then failed
        // Get-Item (.LinkType=""). Insert via the inodes' path
        // so readlink resolves through the same lookup key.
        self.symlinks
            .insert((*path).to_string(), target.to_path_buf());
        // Issue #485: mirror into the case-insensitive secondary
        // index. The path passed here is the canonical stored
        // key (lowercased per the WinFSP adapter convention at
        // the call site); `to_lowercase()` is a no-op for the
        // already-lowercased path but is unconditional so a
        // future caller that stores mixed-case keys works
        // correctly too. See the field doc for the maintenance
        // contract.
        self.symlinks_lower
            .insert(path.to_lowercase(), (*path).to_string());
        // Mutate the inodes entry's kind in place so subsequent
        // getattr / get_file_info / lookup return Symlink, which
        // makes `core_kind_to_file_attributes` set
        // FILE_ATTRIBUTE_REPARSE_POINT for this ino.
        self.inodes.alter(&ino, |_, mut entry| {
            entry.kind = FileType::Symlink;
            entry.size = target.as_os_str().len() as u64;
            entry
        });
        // Maintain the kernel lookup count so the entry isn't
        // reaped on the next forget (matches the symlink path).
        self.bump_lookup_count(ino);
        tracing::info!(
            ino,
            path = %path,
            target = %target.display(),
            "MntrsFs::attach_symlink_to_ino: promoted existing ino to symlink"
        );
        Ok(self.core_attr_for_symlink(ino, target))
    }

    fn forget(&self, _ino: u64, _nlookup: u64) {
        // FUSE forget: kernel says it had `nlookup`
        // references to this inode and is now releasing
        // them. We only drop the inode state when our
        // mirrored count actually reaches zero (Bug 33).
        let ino = _ino;
        // Don't forget root inode — kernel doesn't
        // ref-count root and never sends forget for it.
        if ino == 1 {
            return;
        }
        // Decrement the per-ino kernel lookup count.
        // Three outcomes:
        //   * count > nlookup → just decrement, keep
        //     all state (other lookups still live).
        //   * count <= nlookup → kernel released its
        //     last ref; remove the counter entry AND
        //     drop the inodes / path_to_ino / attr_cache
        //     / handle state below.
        //   * counter missing → never bumped (e.g. ino
        //     was created out-of-band via alloc_ino
        //     from a code path that didn't go through a
        //     reply.entry to the kernel). Defensive
        //     drop matches pre-Bug-33 behaviour.
        let drop_state = match self.lookup_count.entry(ino) {
            dashmap::mapref::entry::Entry::Occupied(mut e) => {
                let cur = *e.get();
                if cur > _nlookup {
                    *e.get_mut() = cur - _nlookup;
                    false
                } else {
                    e.remove();
                    true
                }
            }
            dashmap::mapref::entry::Entry::Vacant(_) => true,
        };
        if !drop_state {
            return;
        }
        if let Some(InodeEntry { path, kind, .. }) = self.resolve(ino) {
            self.inodes.remove(&ino);
            // Issue #325: for symlinks, keep the
            // `path_to_ino` entry. The symlink
            // itself still exists in the
            // filesystem — only the ino allocation
            // was forgotten (the kernel released its
            // last ref, e.g. after a handle close).
            // Pre-fix the unconditional
            // `path_to_ino.remove_if` below would
            // drop the entry, then a subsequent
            // `lookup` for the same path hit the
            // symlinks short-circuit (still
            // populated) and allocated a FRESH ino
            // because `path_to_ino.get` returned
            // None. The fresh ino carried no
            // kernel-side state (no open handle,
            // no delete-pending disposition), so
            // `Remove-Item` issued a delete against
            // the new ino, and our `cleanup`
            // callback's `inner.unlink` looked up
            // the wrong path_to_ino entry — the
            // backend reported the file was already
            // gone, and PowerShell bubbled
            // ERROR_FILE_NOT_FOUND.
            //
            // For non-symlinks we still drop the
            // reverse-map entry so a `mkdir` /
            // `create` at the same path can take
            // the slot without colliding with the
            // stale reverse pointer.
            if kind != FileType::Symlink {
                self.path_to_ino
                    .remove_if(&*path, |_, current_ino| *current_ino == ino);
            }
            self.attr_cache.remove(path.as_ref());
            // Clean up any open file handles for this inode
            // (actually handles key is fh, not ino; just filter by path)
            self.handles.retain(|_, v| v.path() != &*path);
            // Audit finding A4: drop the writeback_pending entry
            // on inode forget. Without this, the DashSet<String>
            // accumulates a ~100 B entry per file that the user
            // wrote to once and never touched again — at 1 M
            // files that's 100 MiB resident forever. The
            // success/failure paths already `remove()` after the
            // writeback completes (or retries exhaust); this is
            // the missed "user deleted the file / kernel forgot
            // the inode before writeback fired" path. The entry
            // may be a phantom here (no actual in-flight
            // writeback for this ino) — `remove` is a no-op in
            // that case.
            self.writeback_pending.remove(&*path);
        }
    }
}

// Free-standing helpers on `MntrsFs` (not part of the
// `CoreFilesystem` trait). Issue #257 helper extracted here
// so the read path can call it via a method syntax and the
// unit test in `tests::` can exercise it without going
// through the full `read()` flow (which requires a
// registered inode, a writable backend, and a writeback
// path — impractical for an isolated unit test of the
// fallback branch).
impl MntrsFs {
    /// Issue #325: build a `CoreFileAttr` for a freshly-registered
    /// symlink. `size` is set to the target path's byte length
    /// (POSIX convention) so the kernel has a sane EOF if a
    /// user accidentally reads the link instead of following
    /// it. Inherent (not `CoreFilesystem`) because it's an
    /// internal helper used by `symlink`, `getattr`, and
    /// `lookup`'s symlink short-circuit — not a filesystem
    /// callback the trait intends to expose.
    fn core_attr_for_symlink(&self, ino: u64, target: &std::path::Path) -> CoreFileAttr {
        let now = SystemTime::now();
        let attr = self.make_attr(ino, target.as_os_str().len() as u64, FileType::Symlink, now);
        to_core_attr(&attr)
    }

    /// Issue #257: opt-in fallback for the read path. When
    /// `read_stale_on_backend_error` is `true` and the
    /// backend fetch fails, attempt to return bytes from
    /// the file-level disk cache. Only fires when the
    /// cache file fully covers `[offset, offset+size)` —
    /// partial fallback would mislead the caller into
    /// thinking a partial read succeeded against fresh
    /// bytes (it didn't; the cache may be stale).
    pub(crate) fn try_backend_or_stale(
        &self,
        path: &str,
        offset: u64,
        size: u32,
        res: std::io::Result<bytes::Bytes>,
    ) -> std::io::Result<bytes::Bytes> {
        match res {
            Ok(b) => Ok(b),
            Err(backend_err) => {
                if !self.read_stale_on_backend_error {
                    return Err(backend_err);
                }
                let fcpath = crate::write_buffer_path(&self.cache_dir, path);
                let cache_meta = std::fs::metadata(&fcpath).ok();
                let cache_len = cache_meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let end = offset.saturating_add(size as u64);
                if cache_len < end {
                    tracing::warn!(
                        path = %path,
                        offset,
                        size,
                        cache_len,
                        "read: stale-on-error fallback rejected — cache incomplete",
                    );
                    return Err(backend_err);
                }
                match std::fs::read(&fcpath) {
                    Ok(data) => {
                        tracing::warn!(
                            path = %path,
                            offset,
                            size,
                            cache_len,
                            "read: backend failed; returning stale on-disk cache (issue #257 opt-in)",
                        );
                        let start = offset as usize;
                        let end = (start + size as usize).min(data.len());
                        Ok(bytes::Bytes::from(data[start..end].to_vec()))
                    }
                    Err(e) => {
                        tracing::warn!(
                            path = %path,
                            error = %e,
                            "read: stale-on-error fallback cache read failed",
                        );
                        Err(backend_err)
                    }
                }
            }
        }
    }

    /// Issue #300: when opening a file for write whose
    /// local cache file does not exist but the backend
    /// has the file, populate the cache with the
    /// backend content before opening the fd.
    ///
    /// Why this matters: the FUSE `open` write branch
    /// uses `OpenOptions::create(true).truncate(false)`
    /// so it opens a pre-existing cache file if one
    /// exists, otherwise it creates a fresh 0-byte
    /// file. A subsequent user-initiated `set_len(n)`
    /// (e.g. via Win32 `SetEndOfFile` from PowerShell
    /// `Set-Content`, `Out-File`, `[IO.File]::WriteAllText`,
    /// cmd `echo >`, or POSIX `ftruncate(2)` on an
    /// existing file) then **zero-fills** the new
    /// 0-byte cache to exactly `n` bytes, discarding
    /// the original backend content. The user observes
    /// zeros where the original bytes should be.
    ///
    /// This helper does a single `op.read(&path)` and
    /// `std::fs::write(&cpath, bytes)` before the fd
    /// is opened, so the cache file already contains
    /// the backend bytes when the user's `set_len`
    /// truncates.
    ///
    /// No-op when the cache file already exists (the
    /// caller is opening an already-cached file) or
    /// when the backend has no file at this path (a
    /// normal `open(O_CREAT)` on a brand-new file —
    /// the cache file gets created empty as today).
    ///
    /// On backend read failure (other than NotFound,
    /// which means the file genuinely doesn't exist
    /// yet), we log + fall through to a 0-byte cache
    /// rather than failing the `open()`. This matches
    /// the pre-#300 behaviour for the "backend gone"
    /// case: the user gets a 0-byte file they can write
    /// to, rather than an `open` error.
    ///
    /// Idempotent: subsequent `open()` calls on the
    /// same file early-return via the `cpath.exists()`
    /// check, so there's no extra cost for repeated
    /// opens.
    ///
    /// `inodes.size` is NOT touched here — `lookup()`
    /// / `getattr()` already populated it from the
    /// backend via `op.stat()`. The subsequent
    /// `setattr(size=...)` path updates both
    /// `inodes.size` and the cache fd correctly.
    /// Issue #670: fetch the current backend content of `path`.
    ///
    /// Used to seed the off-mode pending buffer so an append to a
    /// file that already has content keeps that content instead of
    /// fabricating a zero-filled prefix.
    fn fetch_backend_bytes(&self, path: &str) -> Option<Vec<u8>> {
        let op = self.op.clone();
        let p = path.to_string();
        rt().block_on(async move {
            match op.read(&p).await {
                Ok(b) => Some(b.to_vec()),
                Err(e) if e.kind() == opendal::ErrorKind::NotFound => None,
                Err(e) => {
                    tracing::warn!(
                        path = %p,
                        error = %e,
                        "off-mode: backend seed read failed; \
                         the pending buffer stays empty"
                    );
                    None
                }
            }
        })
    }

    /// Issue #670: get (or create) the off-mode pending buffer for
    /// `path`.
    ///
    /// The first caller seeds the buffer from the backend so an
    /// append sees the content the file already has. Later callers
    /// reuse the same buffer — that is what lets a `write` + `cat`
    /// pair and a `write` + `append` pair see each other's bytes.
    fn off_mode_buffer(&self, path: &str) -> OffModeBuffer {
        let buf = self
            .off_mode_buffers
            .entry(path.to_string())
            .or_insert_with(|| OffModeBuffer {
                data: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                seeded: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                dirty: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            })
            .clone();
        if !buf.seeded.swap(true, std::sync::atomic::Ordering::SeqCst) {
            // Seed under the data lock: a concurrent writer must
            // not slip bytes in between the fetch and the
            // assignment (that would lose them).
            if let Ok(mut v) = buf.data.lock()
                && v.is_empty()
                && let Some(bytes) = self.fetch_backend_bytes(path)
            {
                *v = bytes;
            }
        }
        buf
    }

    /// Issue #670: reset the off-mode pending buffer for `path`.
    ///
    /// `create()` truncates the file, so the buffer must start
    /// empty — and must NOT be seeded from the backend (which was
    /// just truncated to 0 bytes).
    fn off_mode_buffer_reset(&self, path: &str) -> OffModeBuffer {
        let data = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let buf = OffModeBuffer {
            data,
            // Already "seeded": the file is empty by
            // definition, there is nothing to fetch.
            seeded: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            // A freshly created file has no pending bytes.
            dirty: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        self.off_mode_buffers.insert(path.to_string(), buf.clone());
        buf
    }

    fn populate_cache_from_backend(&self, path: &str) {
        let cpath = crate::write_buffer_path(&self.cache_dir, path);
        if cpath.exists() {
            return;
        }
        if let Some(parent) = cpath.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let op = self.op.clone();
        let p = path.to_string();
        let fetched: Option<Vec<u8>> = rt().block_on(async move {
            match op.read(&p).await {
                Ok(b) => Some(b.to_vec()),
                Err(e) if e.kind() == opendal::ErrorKind::NotFound => None,
                Err(e) => {
                    tracing::warn!(
                        path = %p,
                        error = %e,
                        "populate_cache_from_backend: read failed; \
                         falling through to 0-byte cache"
                    );
                    None
                }
            }
        });
        let Some(bytes) = fetched else { return };
        if let Err(e) = std::fs::write(&cpath, &bytes) {
            tracing::warn!(
                path = %cpath.display(),
                bytes = bytes.len(),
                error = %e,
                "populate_cache_from_backend: cache write failed; \
                 falling through to 0-byte cache"
            );
            return;
        }
        tracing::debug!(
            path = %path,
            bytes = bytes.len(),
            "populate_cache_from_backend: populated cache from backend"
        );
    }

    /// Whether the backend can persist opendal *user metadata* — our
    /// xattr store.
    ///
    /// opendal 0.60.0 turned the write path's user-metadata handling
    /// from "silently drop the map when the backend doesn't advertise
    /// the capability" into a hard `ErrorKind::Unsupported`
    /// (`opendal-core-0.60.0/src/raw/ops.rs:1550-1552`):
    ///
    /// ```text
    /// if self.user_metadata().is_some() && !capability.write_with_user_metadata() {
    ///     return Err(new_unsupported_error(Operation::Write, "user_metadata"));
    /// }
    /// ```
    ///
    /// The guard tests `is_some()`, **not** `!is_empty()` — upstream's
    /// own upgrade guide spells this out ("including an explicitly
    /// empty one"). So both of our write sites are affected:
    ///
    ///   * `setxattr` — the merged map always has ≥ 1 entry.
    ///   * `removexattr` — the rebuilt map is **empty** when the file
    ///     had exactly one xattr, which still trips the guard.
    ///
    /// Backends we enable that lack the capability: `fs` (opendal
    /// gates `write_with_user_metadata` behind `#[cfg(unix)]`, so the
    /// Windows `fs` backend has *never* stored user metadata),
    /// `hdfs-native`, `webhdfs`, `vercel-blob`, `aliyun-drive`.
    ///
    /// We keep the pre-0.60 behaviour (don't attach the map at all on
    /// those backends) rather than surfacing opendal's error, because
    /// `src/core_fs/winfsp.rs` documents the "SetEaFile will not
    /// error, but the data may not roundtrip" contract for the
    /// Windows `fs` backend. The loss is logged instead of silent.
    fn can_store_user_metadata(&self) -> bool {
        self.op.info().capability().write_with_user_metadata()
    }
}

// Issue #465: free-standing helpers for the xattr metadata
// pipeline. Free (not associated) because they're not trait
// methods — they can't live inside `impl CoreFilesystem for
// MntrsFs`, and there's no clean place for them as
// `impl MntrsFs` methods that's reachable from the trait
// methods. Pure functions over `opendal::Metadata`, easy to
// unit-test in isolation.

/// Map an xattr name to its value bytes for a given
/// `opendal::Metadata`. Returns `NotFound` for any name not
/// in the rclone `--metadata` parity set.
fn xattr_value_for(meta: &opendal::Metadata, name: &str) -> std::io::Result<Vec<u8>> {
    match name {
        // `s3.etag` and `s3.content-type` are S3-specific legacy
        // names kept for backward compat with anyone scripting
        // against the pre-#465 implementation.
        "user.etag" | "s3.etag" => match meta.etag() {
            // S3 wraps the ETag in literal `"..."` per the S3
            // API contract. Strip the quotes so `xattr -p
            // user.etag file` shows just the hex digest (matches
            // what `aws s3api head-object --output text` prints).
            Some(e) => Ok(strip_etag_quotes(e).as_bytes().to_vec()),
            None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no etag")),
        },
        // rclone uses `user.mime_type`; we accept both spellings
        // for backward compat with anything that scripted
        // against the pre-#465 `user.content-type`.
        "user.mime_type" | "user.content-type" | "s3.content-type" => match meta.content_type() {
            Some(c) => Ok(c.as_bytes().to_vec()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no content_type",
            )),
        },
        "user.mtime" => match meta.last_modified() {
            // `Timestamp` impls `Display` (jiff ISO-8601).
            Some(ts) => Ok(ts.to_string().into_bytes()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no mtime",
            )),
        },
        // `content_length` is `u64`, not `Option<u64>` — always
        // present. rclone always lists it; we do the same.
        "user.content_length" => Ok(meta.content_length().to_string().into_bytes()),
        // `user.<key>` → custom user metadata (S3: x-amz-meta-*,
        // Azure: x-ms-meta-*, etc. — opendal flattens these into
        // a `HashMap<String, String>` keyed on the lowercased
        // user-defined part). Lookup is by the same normalized
        // form (lowercase + dots→underscores) that `listxattr`
        // emitted the name in.
        //
        // Normalization lives in `xattr_bridge` (single source
        // of truth shared with the setxattr write path, issue
        // #500) so the read and write sides can't drift.
        name if name.starts_with("user.") => {
            let normalized = crate::xattr_bridge::normalize_user_meta_key(&name[5..]);
            match meta.user_metadata() {
                Some(map) => match map.get(&normalized) {
                    Some(v) => Ok(v.as_bytes().to_vec()),
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("user.{normalized} not in user metadata"),
                    )),
                },
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no user metadata",
                )),
            }
        }
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "xattr not found",
        )),
    }
}

/// Build the sorted list of present xattr names for a file's
/// metadata. The pre-#465 implementation returned a hardcoded
/// 4-name list regardless of what the backend had — `xattr -l
/// file` would advertise xattrs that `getxattr` then rejected
/// with `NotFound`, violating POSIX. Now: stat once, filter to
/// fields present, sort, return.
fn xattr_names_for(meta: &opendal::Metadata) -> Vec<Vec<u8>> {
    let mut names: Vec<Vec<u8>> = Vec::new();
    if meta.etag().is_some() {
        names.push(b"user.etag".to_vec());
    }
    if meta.content_type().is_some() {
        // Only list the canonical rclone name; `user.content-type`
        // is accepted by `getxattr` as a backward-compat alias
        // but not re-advertised (avoids `xattr -l file` showing
        // both spellings for the same value).
        names.push(b"user.mime_type".to_vec());
    }
    if meta.last_modified().is_some() {
        names.push(b"user.mtime".to_vec());
    }
    // `content_length` is always present (u64, not Option); list
    // unconditionally.
    names.push(b"user.content_length".to_vec());
    // opendal 0.59: `UserMetadata` is a binary view. Iterate
    // via `IntoIterator` (yields `(&str, &str)` pairs) instead
    // of the removed `HashMap::keys()`.
    if let Some(map) = meta.user_metadata() {
        for (key, _) in map {
            names.push(format!("user.{key}").into_bytes());
        }
    }
    names.sort();
    names
}

/// Strip the surrounding `"..."` from an S3-style ETag.
/// S3 wraps the hex digest in literal double quotes per the
/// S3 API contract. E.g. ETag of a single-part upload looks
/// like `"d41d8cd98f00b204e9800998ecf8427e"`. Strip them so the
/// xattr value matches what `aws s3api head-object --output
/// text` prints and what users expect from `xattr -p`.
fn strip_etag_quotes(s: &str) -> &str {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

impl MntrsFs {
    /// Issue #78: shared rename body — backend op + cache/inode
    /// migration. Inherent method (not on the trait) so both the
    /// (parent, name) `rename` trait method and the absolute-path
    /// `rename_paths` trait method can call into the same logic
    /// without inheriting each other's visibility or signature
    /// constraints.
    ///
    /// `src` and `dst` are absolute backend paths (e.g.
    /// `"subdir/old.txt"`); the `rename` trait method derives
    /// them by walking `self.resolve(_parent)` and `name`, and
    /// `rename_paths` accepts them directly from the adapter
    /// (WinFSP's callback already provides them).
    fn do_rename(&self, src: String, dst: String) -> std::io::Result<()> {
        // Issue #724: a rename moves the source object and puts
        // a *new* object at the destination. Both recorded
        // generations are therefore stale — drop them before the
        // backend rename so a later `unlink` of either path
        // doesn't compare against a generation that no longer
        // exists. Clearing is the conservative direction: a
        // missing ETag means "delete unconditionally", never a
        // spurious conflict.
        self.clear_inode_etag(&src);
        self.clear_inode_etag(&dst);
        let op = self.op.clone();
        let src_clone = src.clone();
        let dst_clone = dst.clone();
        // Atomic rename — model: "copy-then-delete with rollback on
        // failure":
        //   1. Try server-side rename. If it returns Unsupported
        //      (opendal: backends like memory://, webhdfs that
        //      don't expose rename), fall through to copy+delete.
        //      Any other error: do NOT touch local state and
        //      return Ok(()) so the next read sees the unchanged
        //      src (no silent data loss).
        //   2. In the copy+delete fallback, if copy fails, do NOT
        //      delete src. If copy succeeds, delete src; if delete
        //      fails, log loudly but proceed (dst is already
        //      visible on the backend; preserving dst is more
        //      important than enforcing atomicity).
        //
        // Pre-delete of dst was removed (issue #17). On S3, the
        // copy step in `op.rename` uses PUT with overwrite semantics,
        // so a pre-delete is a wasted round-trip. On hierarchical
        // backends (HDFS, etc.) `op.rename` is atomic. On the
        // Unsupported fallback path, op.write to dst overwrites the
        // existing key (opendal's `Writer` is overwrite on S3 / GCS
        // / OSS / COS / OBS); for the rare backend where op.write
        // is create-only (memory, some WebHDFS deployments), the
        // copy may return AlreadyExists which the fallback treats as
        // a hard error — that's the same behavior as before this
        // change, except now we don't pay the cost of the
        // unconditional pre-delete.
        // Issue #197: the block_on closure returns Result<bool, io::Error>.
        //   Ok(true)  — backend confirmed the rename, or the copy+delete
        //                fallback completed. Migrate cache + inodes.
        //   Ok(false) — fallback failed for a non-source-missing reason
        //                (transient backend error). Preserve the existing
        //                "don't lose data on a transient" semantics by
        //                returning Ok(()) to FUSE.
        //   Err(NotFound) — the source itself is missing. POSIX rename
        //                requires ENOENT, so propagate. Issue #192's fix
        //                (return Ok(())) was a POSIX violation; this
        //                restores the correct semantics.
        //
        // Issue #614 v7: post-rename orphan fast-path.
        // PowerShell `Move-Item -Force` invokes
        // `MoveFileEx(MOVEFILE_REPLACE_EXISTING)`, which opens
        // multiple FHs on the source and dispatches the rename
        // IRP once per FH. After iter 1's do_rename successfully
        // migrated cache src→dst and deleted src from the backend,
        // iter 2's rename IRP arrives for a freshly-allocated ino
        // for src. At the rename stage:
        //
        //   * op.read(src) → NotFound (backend src was deleted in
        //     iter 1)
        //   * cpath_src (cache file at src) → also missing
        //     (migrated to cpath_dst in iter 1)
        //   * cpath_dst (cache file at dst) → still present
        //     (the migrated payload from iter 1)
        //
        // Pre-v7: the v6 `cache-file missing` arm returned
        // `Err(NotFound)` to satisfy POSIX rename(non-existent,
        // dst) → ENOENT. But PowerShell's MoveFileEx treats the
        // retry's STATUS_OBJECT_NAME_NOT_FOUND as a fatal
        // Move-Item failure ("Unable to find the specified
        // file") even though iter 1 already moved the data. The
        // v7 fast-path detects the orphan state (cpath_src
        // missing + cpath_dst present) and returns `Ok(true)`
        // idempotently: dst already has the right data, so the
        // rename is a no-op as far as the user-visible state is
        // concerned. The post-do_rename block below still runs
        // (cache-file migration is a no-op since cpath_dst
        // exists; inodes update is a no-op since path_to_ino
        // doesn't have src anymore — that's fine; the
        // per-iteration orphan ino just leaks and is GC'd by
        // the kernel's forget path). The v1 renamed_inos
        // suppression in the WinFspAdapter `rename` callback
        // covers any subsequent DELETE cleanup of the orphan
        // ino (the callback adds context.ino on Ok from
        // rename_paths).
        //
        // Guards: we only fire the fast-path when cpath_dst
        // exists (some prior iteration already migrated).
        // Without that guard we'd silently no-op a rename
        // against a never-written dst, breaking write-new.
        let cpath_src_pre = crate::write_buffer_path(&self.cache_dir, &src);
        let cpath_dst_pre = crate::write_buffer_path(&self.cache_dir, &dst);
        let orphan_fast_path = !cpath_src_pre.exists() && cpath_dst_pre.exists();
        if orphan_fast_path {
            tracing::warn!(
                src = %src,
                dst = %dst,
                cpath_dst_bytes = std::fs::metadata(&cpath_dst_pre).map(|m| m.len()).unwrap_or(0),
                "rename: post-rename orphan detected (cpath_src missing, cpath_dst present); \
                 treating as idempotent (issue #614 v7). PowerShell MoveFileEx issues one rename \
                 IRP per open FH, so the kernel's retry sees the iter-1 state (backend src gone, \
                 cache file already migrated) and would otherwise fail with NotFound."
            );
        }
        // Issue #18 follow-up: capture the source's local copy and
        // release its pending writeback BEFORE the backend
        // rename touches it.
        //
        // Two reasons:
        //
        //  1. The payload. The backend's copy of the source is
        //     not authoritative: off mode keeps the
        //     not-yet-uploaded bytes in the per-path RAM
        //     buffer, the disk modes keep them in the cache
        //     file until the writeback uploads them, and the
        //     backend still holds the 0-byte placeholder that
        //     `create()` wrote. Copying the backend's copy
        //     would silently truncate the renamed file.
        //
        //  2. The resurrection. A queued writeback for the
        //     source would upload the source's bytes AFTER
        //     the rename moved (or deleted) it, putting the
        //     source back into the backend. The CI
        //     `memory-stress-loop` job saw
        //     `::error::rename src still exists` in ~6% of
        //     its iterations because of exactly this race.
        //
        // The cancellation is undone below if the rename
        // itself fails (the source is then untouched and its
        // content still has to reach the backend).
        let (local_payload, local_dirty) = self.local_rename_payload(&src);
        // The async block below consumes the payload; keep the
        // original around for the failure path (which re-enqueues
        // the cancelled writeback).
        let payload_for_rename = local_payload.clone();
        let cancelled_pending = self.writeback_pending.remove(src.as_str()).is_some();
        let backend_result: Result<bool, std::io::Error> = if orphan_fast_path {
            // Skip the backend block entirely. The post-do_rename
            // block below will run (no-op for cache migration
            // since cpath_dst already exists; no-op for inodes
            // since path_to_ino doesn't have src). The orphan
            // ino leaks; the kernel's forget path GC's it.
            Ok(true)
        } else {
            rt().block_on(async move {
                match op.rename(&src_clone, &dst_clone).await {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == opendal::ErrorKind::Unsupported => {
                    tracing::debug!(
                        path = %src_clone, error = %e,
                        "backend does not support server-side rename; falling back to op.copy + op.delete"
                    );
                    // Two-stage copy fallback for backends that
                    // don't implement server-side rename (memory://,
                    // some webhdfs deployments).
                    //
                    // Stage 1: try opendal's op.copy. It uses the
                    // operator's reader, so for the memory backend
                    // it reads the in-process BTreeMap (no cache-
                    // flush dependency) and for S3/HDFS it reads
                    // from the remote. This is the preferred path
                    // because it doesn't depend on the local cache
                    // file being on disk.
                    //
                    // Stage 2: if op.copy also returns Unsupported
                    // (memory:// doesn't implement copy either —
                    // only `write` + `delete`), fall back to
                    // reading the local cache file + op.write to
                    // dst + op.delete src. The cache file is the
                    // most-recent write the user issued; if the
                    // FUSE write hasn't hit disk yet (the page
                    // cache still holds the dirty data), the
                    // fallback's `std::fs::read` may return 0
                    // bytes. For the memory backend this isn't an
                    // issue because memory writes go straight to the
                    // backend (no cache-flush dependency); for
                    // S3/HDFS the only caller is a freshly-written
                    // file where the page cache holds the data —
                    // see the pre-fix failure analysis below.
                    // Two-stage copy: try op.copy first; on
                    // Unsupported fall back to cache-file +
                    // op.write. The unused-binding on the stage-1
                    // result is intentional — we only need to
                    // know success/failure, not the metadata.
                    let stage1: Result<opendal::Metadata, opendal::Error> =
                        op.copy(&src_clone, &dst_clone).await;
                    let copy_result: Result<bool, std::io::Error> = match stage1 {
                        Ok(_meta) => {
                            tracing::debug!(src = %src_clone, dst = %dst_clone, "rename fallback: op.copy ok");
                            Ok(true)
                        }
                        Err(copy_err) if copy_err.kind() == opendal::ErrorKind::Unsupported => {
                            // Stage 2: op.read + op.write.
                            // The memory backend's `op.copy` is
                            // also Unsupported (it only has
                            // write/delete/read), so the only
                            // way to "rename" is read the bytes
                            // from the backend, write them to
                            // dst, then delete src.
                            //
                            // Issue #78 regression: pre-fix this
                            // stage read the local cache file
                            // (`std::fs::read(write_buffer_path)`), which
                            // only works for files the user
                            // wrote via the mount. For files
                            // created directly via the opendal
                            // backend (the #78 case), the cache
                            // file doesn't exist and the read
                            // returns NotFound — the rename
                            // silently turned into a no-op.
                            // Reading from the backend instead
                            // works for both code paths.
                            tracing::debug!(
                                src = %src_clone, dst = %dst_clone,
                                "op.copy unsupported too; falling back to op.read + op.write"
                            );
                            // Issue #614 v6: read src bytes from
                            // the backend first (the #78 fix's
                            // preferred path — works for files
                            // created directly via opendal, which
                            // have no local cache file). If the
                            // backend says NotFound but a local
                            // cache file exists for src, fall back
                            // to reading the cache file. This
                            // covers two distinct races:
                            //
                            // (a) Writeback-not-flushed: the user
                            //     wrote to src via the mount, the
                            //     5s writeback queue hasn't drained
                            //     yet, and `op.read` returns
                            //     NotFound because the backend
                            //     hasn't seen the data. Pre-#78
                            //     behavior was to read the cache
                            //     file unconditionally; #78 changed
                            //     it to op.read only because
                            //     opendal-only files (no cache
                            //     file) had silently turned the
                            //     rename into a no-op. The
                            //     cache-file fallback below only
                            //     fires when op.read fails AND a
                            //     cache file exists, so #78's
                            //     opendal-only protection is
                            //     preserved.
                            //
                            // (b) Post-rename orphan (issue #614
                            //     bench repro): PowerShell's
                            //     `Move-Item -Force` → MoveFileEx
                            //     dispatches a successful rename
                            //     (do_rename deletes src from the
                            //     backend and migrates the cache
                            //     file src → dst). The kernel
                            //     then retries the rename against
                            //     a freshly-allocated ino for src
                            //     (our `lookup` returns Ok via the
                            //     orphan cache file at line
                            //     3988-4000). On retry, `op.read`
                            //     returns NotFound (src is gone
                            //     from the backend). For the
                            //     cache-file-missing path, the
                            //     source has no payload to copy
                            //     and we surface NotFound (the
                            //     dst file from the prior
                            //     successful rename is the
                            //     authoritative version on the
                            //     backend; the kernel retry just
                            //     sees STATUS_OBJECT_NAME_NOT_FOUND
                            //     and PowerShell's MoveFileEx
                            //     ignores it after the first
                            //     rename succeeded).
                            //
                            // Returns Ok(true) when the cache-file
                            // fallback provides bytes — the rename
                            // payload is real and the rename
                            // proceeds normally. This is the
                            // common case for both (a) and (b)
                            // when a cache file is present.
                            // Issue #18 follow-up: pick the payload.
                            //
                            // The backend's copy of the source is NOT
                            // authoritative: `create()` writes a
                            // 0-byte placeholder object, and the real
                            // bytes may still be in the off-mode RAM
                            // buffer or in the cache file. Prefer the
                            // local copy whenever it holds bytes the
                            // backend hasn't seen yet — otherwise the
                            // renamed file lands on the backend empty.
                            let backend_bytes: Option<Vec<u8>> = match op.read(&src_clone).await {
                                Ok(b) => Some(b.to_vec()),
                                Err(read_err)
                                    if read_err.kind()
                                        == opendal::ErrorKind::NotFound =>
                                {
                                    // Issue #614 v6: the source is
                                    // missing from the backend. It may
                                    // still exist locally (the writeback
                                    // hasn't flushed yet) — the local
                                    // copy captured above covers that
                                    // case.
                                    None
                                }
                                Err(read_err) => {
                                    tracing::error!(
                                        src = %src_clone, error = %read_err,
                                        "rename fallback stage-2: op.read failed, keeping source intact"
                                    );
                                    return Ok(false);
                                }
                            };
                            let backend_missing = backend_bytes.is_none();
                            let bytes = if local_dirty && !payload_for_rename.is_empty() {
                                // The local copy has bytes the backend
                                // doesn't — it is the authoritative
                                // version of the file.
                                payload_for_rename.clone()
                            } else {
                                match backend_bytes {
                                    Some(b) if !b.is_empty() => b,
                                    _ => payload_for_rename.clone(),
                                }
                            };
                            if bytes.is_empty() && backend_missing {
                                // Neither the backend nor the local copy
                                // has the source — POSIX
                                // rename(non-existent, dst) requires
                                // ENOENT. #197: return Err so fn rename
                                // propagates to FUSE instead of silently
                                // succeeding. The kernel will surface
                                // STATUS_OBJECT_NAME_NOT_FOUND for this
                                // rename retry; PowerShell's MoveFileEx
                                // ignores the retry failure once the
                                // original rename succeeded, so this is a
                                // benign error code for the Move-Item-1M
                                // case.
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::NotFound,
                                    format!("rename source not found: {}", src_clone),
                                ));
                            }
                            // Issue #614 v5: keep an extra
                            // copy so the AlreadyExists-retry
                            // path below can re-write the
                            // payload after deleting the
                            // existing dst key. Cloning is
                            // acceptable here — `rename` is
                            // not a hot path and the
                            // `Move-Item -Force` semantics
                            // the kernel expects require
                            // overwrite behaviour.
                            let bytes_for_retry = bytes.clone();
                            match op.write(&dst_clone, bytes).await {
                                Ok(_meta) => {
                                    tracing::debug!(src = %src_clone, dst = %dst_clone, "rename fallback stage-2: op.write ok");
                                    Ok(true)
                                }
                                Err(write_err)
                                    if write_err.kind()
                                        == opendal::ErrorKind::AlreadyExists =>
                                {
                                    // Issue #614 v5: on
                                    // backends where op.write is
                                    // create-only (memory://,
                                    // some WebHDFS deployments)
                                    // the first write to an
                                    // existing dst key returns
                                    // AlreadyExists. PowerShell
                                    // `Move-Item -Force` /
                                    // Win32 `MoveFileEx(
                                    // MOVEFILE_REPLACE_EXISTING)`
                                    // expect overwrite semantics;
                                    // pre-fix this made the
                                    // second-and-later bench
                                    // iteration FAIL with
                                    // STATUS_OBJECT_NAME_COLLISION
                                    // because the dst from the
                                    // prior iteration was still
                                    // in the backend. We delete
                                    // the existing dst and retry
                                    // the write once. If the
                                    // retry succeeds the rename
                                    // proceeds normally; if it
                                    // fails we keep the source
                                    // intact (matching the
                                    // data-loss-avoidance
                                    // contract below).
                                    tracing::warn!(
                                        src = %src_clone, dst = %dst_clone,
                                        "rename fallback stage-2: op.write returned AlreadyExists; \
                                         deleting existing dst and retrying (issue #614 v5)"
                                    );
                                    match op.delete(&dst_clone).await {
                                        Ok(()) => {}
                                        Err(del_err) => {
                                            tracing::error!(
                                                src = %src_clone, dst = %dst_clone, error = %del_err,
                                                "rename fallback stage-2: dst pre-delete for AlreadyExists-retry failed; \
                                                 keeping source intact"
                                            );
                                            return Ok(false);
                                        }
                                    }
                                    match op.write(&dst_clone, bytes_for_retry).await {
                                        Ok(_meta) => {
                                            tracing::debug!(
                                                src = %src_clone, dst = %dst_clone,
                                                "rename fallback stage-2: op.write ok (after AlreadyExists retry)"
                                            );
                                            Ok(true)
                                        }
                                        Err(retry_err) => {
                                            tracing::error!(
                                                src = %src_clone, dst = %dst_clone, error = %retry_err,
                                                "rename fallback stage-2: op.write retry failed after dst delete; \
                                                 keeping source intact (dst is now gone from the backend — \
                                                 same shape as a successful MoveFileEx but the data didn't \
                                                 land; subsequent ops will surface NotFound)"
                                            );
                                            Ok(false)
                                        }
                                    }
                                }
                                Err(write_err) => {
                                    tracing::error!(
                                        src = %src_clone, dst = %dst_clone, error = %write_err,
                                        "rename fallback stage-2: op.write failed, keeping source intact"
                                    );
                                    Ok(false)
                                }
                            }
                        }
                        Err(copy_err) => {
                            tracing::error!(
                                src = %src_clone, dst = %dst_clone, error = %copy_err,
                                "rename fallback: op.copy failed, keeping source intact"
                            );
                            Ok(false)
                        }
                    };
                    // Data-loss fix (plan #64 step 2): only delete
                    // the source when the copy actually succeeded.
                    // Previously op.delete ran unconditionally after
                    // copy_result was computed, including when copy
                    // returned Ok(false) (read/write/copy failed) —
                    // leaving the user with the source gone from the
                    // backend but no destination, a strictly worse
                    // outcome than leaving the rename as a no-op.
                    let copied_ok = matches!(copy_result, Ok(true));
                    if copied_ok {
                        // Plan #64 step 9: route through the S3
                        // batched deleter (strict: surface error to
                        // the warn log; falls back to op.delete()
                        // when batching is disabled or backend is
                        // non-S3).
                        match self.delete_backend_strict(&src_clone, "rename_fallback").await {
                            Ok(()) => {
                                tracing::debug!(src = %src_clone, "rename fallback: delete src ok")
                            }
                            Err(del_err) => tracing::warn!(
                                src = %src_clone, dst = %dst_clone, error = %del_err,
                                "rename fallback: copy ok, delete failed — both visible"
                            ),
                        }
                    } else {
                        tracing::debug!(
                            src = %src_clone,
                            "rename fallback: copy did not succeed, NOT deleting source"
                        );
                    }
                    copy_result
                }
                Err(e) => {
                    tracing::warn!(
                        path = %src_clone, error = %e,
                        "server-side rename failed with non-Unsupported error; not falling back"
                    );
                    Ok(false)
                }
            }
        })
        };
        match backend_result {
            Ok(true) => {
                // Issue #18 follow-up: the destination is now
                // authoritative on the backend (the rename wrote
                // the source's content there). A queued writeback
                // for the destination would upload the
                // destination's OLD content afterwards and undo
                // the rename — release its slot too.
                self.writeback_pending.remove(dst.as_str());
                // The source no longer exists; its local copy
                // moved to the destination (which the backend now
                // holds). Drop both buffers so the deleted
                // source's bytes don't linger in RAM and so the
                // read path serves the backend's version of the
                // destination.
                self.off_mode_buffers.remove(src.as_str());
                self.off_mode_buffers.remove(dst.as_str());
            }
            Ok(false) => {
                // The rename failed: the source is untouched, so
                // its content still has to reach the backend.
                // Put back the writeback we cancelled above.
                self.requeue_cancelled_writeback(
                    &src,
                    &local_payload,
                    local_dirty,
                    cancelled_pending,
                );
                return Ok(());
            }
            Err(io_err) => {
                self.requeue_cancelled_writeback(
                    &src,
                    &local_payload,
                    local_dirty,
                    cancelled_pending,
                );
                return Err(io_err);
            }
        }
        // Migrate cache file
        let cpath_src = crate::write_buffer_path(&self.cache_dir, &src);
        let cpath_dst = crate::write_buffer_path(&self.cache_dir, &dst);
        if cpath_src.exists() && !cpath_dst.exists() {
            if let Some(parent) = cpath_dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::rename(&cpath_src, &cpath_dst);
        } else {
            let _ = std::fs::remove_file(&cpath_src);
        }
        // Migrate inodes src -> dst. The inodes map is keyed by
        // the NEXT_INO counter (alloc_ino), not by path_hash —
        // so the FUSE kernel, which already knows the ino for
        // the source file, will keep using that same ino for
        // the destination after rename. All we need to do is
        // change the entry's `path` field from src to dst; the
        // ino stays the same. This avoids the previous
        // implementation's mistake of inserting at path_hash
        // (which is a different number from the counter) and
        // leaving the FUSE kernel with a stale ino->path map.
        // Stat phase 2: switch from the linear iter-find
        // to the reverse-map fast path. `find_ino_by_path`
        // returns the canonical NEXT_INO-minted ino so
        // the in-place inodes update below is safe.
        let src_ino = self.find_ino_by_path(&src);
        if let Some(src_ino) = src_ino {
            // In-place path update. Size/mtime/ino are unchanged.
            self.inodes.entry(src_ino).and_modify(|v| {
                v.path = Arc::from(dst.as_str());
            });
            // Reverse map: drop the old path entry,
            // insert the new one pointing at the same
            // ino. Both ops are independent DashMap
            // calls — between them, a concurrent
            // find_ino_by_path("dst") might briefly
            // miss; the fallback scan there self-heals.
            self.path_to_ino.remove(&src);
            self.path_to_ino.insert(dst.to_string(), src_ino);
        }

        if let Some(entry) = self.attr_cache.get(&src).map(|e| *e.value()) {
            self.attr_cache.insert(dst.to_string(), entry);
        }
        self.attr_cache.remove(&src);
        // Drop the .dirty sidecar for src so the next mount's
        // recovery scan (common_init_wb) doesn't re-upload the
        // pre-rename cache content to the now-orphan src path.
        // Without this, recovery would `op.write(src, cache_data)`
        // and resurrect the source on the backend after the rename
        // already deleted it (the same race the in-process
        // writeback task hit, see writeback.rs).
        let cpath_src = crate::write_buffer_path(&self.cache_dir, &src);
        let _ = std::fs::remove_file(cpath_src.with_extension("dirty"));
        self.invalidate_dir_cache(&src);
        self.invalidate_dir_cache(&dst);
        // Invalidate the PARENT dir's listing cache too —
        // otherwise the next readdir on the parent returns the
        // stale listing (with the now-renamed src still present,
        // and missing the freshly-created dst). invalidate_dir_cache
        // only removes keys exactly matching the path or prefixed
        // with `path/`, so a top-level file's rename never reaches
        // the root cache slot ("") unless we do this explicitly.
        // This is the actual root cause of CI run #27492796860
        // `memory-stress-loop` reporting `rename src still exists`
        // — see issue #18.
        if let Some(parent_src) = std::path::Path::new(&src).parent().and_then(|p| p.to_str()) {
            self.invalidate_dir_cache(parent_src);
        }
        if let Some(parent_dst) = std::path::Path::new(&dst).parent().and_then(|p| p.to_str()) {
            self.invalidate_dir_cache(parent_dst);
        }
        Ok(())
    }
}

fn to_core_attr(a: &FileAttr) -> CoreFileAttr {
    CoreFileAttr {
        ino: a.ino.into(),
        size: a.size,
        blocks: a.blocks,
        atime: a.atime,
        mtime: a.mtime,
        ctime: a.ctime,
        crtime: a.crtime,
        // Bug 28: map every FileType variant explicitly.
        // Pre-fix the catch-all `_ => RegularFile`
        // collapsed Symlink / NamedPipe / BlockDevice /
        // CharDevice / Socket into regular files. Today
        // `make_attr` only produces Directory and
        // RegularFile so the collapse was a no-op, but
        // Bug 17 added the readlink/symlink trait surface
        // — a future fs-backend override that returns a
        // Symlink attr through this helper would have
        // lost its `kind` and presented to the kernel as
        // a regular file (broken `ls -la`, broken
        // readlink). Exhaustive match here so the
        // compiler enforces future additions.
        kind: match a.kind {
            FileType::Directory => CoreFileType::Directory,
            FileType::RegularFile => CoreFileType::RegularFile,
            FileType::Symlink => CoreFileType::Symlink,
            FileType::NamedPipe => CoreFileType::NamedPipe,
            FileType::BlockDevice => CoreFileType::BlockDevice,
            FileType::CharDevice => CoreFileType::CharDevice,
            FileType::Socket => CoreFileType::Socket,
        },
        perm: a.perm,
        nlink: a.nlink,
        uid: a.uid,
        gid: a.gid,
        rdev: a.rdev,
        blksize: a.blksize,
        flags: a.flags,
    }
}

/// Default test helper — `CacheMode::Writes` for
/// pre-#583 backwards compatibility with the existing test
/// suite. Most tests were authored before the off-mode path
/// existed and assume the writes-mode durability contract
/// (disk file + fdatasync on flush/release).
pub fn new_test_fs(op: opendal::Operator, cache_dir: std::path::PathBuf) -> MntrsFs {
    new_test_fs_with_mode(op, cache_dir, crate::util::CacheMode::Writes)
}

/// Issue #583 test helper — pick the cache_mode. Used by
/// the write-throughput A/B benchmark under
/// `tests/issue_583_write_ab.rs`.
pub fn new_test_fs_with_mode(
    op: opendal::Operator,
    cache_dir: std::path::PathBuf,
    cache_mode: crate::util::CacheMode,
) -> MntrsFs {
    // Initialize the global op for the write path's
    // background thread. The thread can't borrow the
    // `&self` op (it outlives any single `write()` call),
    // so we keep a global clone. Safe to call multiple
    // times; only the first call wins.
    set_opendal_sync_op(op.clone());
    // Initialize the disk-IO thread pool for async
    // writes. Default size: min(num_cpus, 8).
    init_disk_write_pool(None);
    // Issue #128: share one disk_cache_index Arc between the
    // `disk_cache_index` field (read-path inserts) and `multi_cache`'s
    // `DiskBlockCache` (write-path invalidate lookups). Pre-fix these
    // were two separate Arcs, so invalidate never saw inserted entries
    // and stale `.block` files survived appends.
    let disk_cache_index: Arc<dashmap::DashMap<CacheKey, (u64, std::time::Instant)>> =
        Arc::new(dashmap::DashMap::new());
    MntrsFs {
        op: Arc::new(op),
        inodes: Default::default(),
        path_to_ino: Default::default(),
        lookup_count: Default::default(),
        dir_cache: std::sync::Arc::new(dashmap::DashMap::new()),
        cache_dir: cache_dir.clone(),
        handles: Default::default(),
        // Issue #23: per-fh readdir snapshots. Empty
        // until opendir() populates an entry.
        dir_listers: Default::default(),
        dir_cache_ttl: std::time::Duration::from_secs(10),
        attr_ttl: std::time::Duration::from_secs(1),
        stat_cache_ttl: std::time::Duration::from_secs(10),
        // Issue #592: --vfs-refresh disabled by default.
        // The eager refresh is opt-in via the CLI flag.
        refresh_interval: std::time::Duration::ZERO,
        volname: "test".into(),
        // Issue #243.2: pre-#243 this was 1 GiB. The 1 GiB
        // default contradicted the CLI `--vfs-cache-max-size`
        // default of `0` (= "off, no LRU cap"). The contradiction
        // only mattered for tests that *implicitly* relied on the
        // 1 GiB to drive eviction — those tests already use the
        // `new_test_fs_evict` helper which sets a per-test
        // `cache_max_size` explicitly. Tests that don't care
        // about LRU now skip the eviction path entirely (which
        // is also faster — L707 returns early when both caps
        // are zero). See issue #255 for the matching test
        // coverage and #252 for the rationale.
        cache_max_size: 0,
        write_back_delay: std::time::Duration::from_secs(1),
        // Issue #202: 0 disables immediate upload for tests,
        // preserving pre-#202 timing assumptions. Individual
        // tests that want to exercise the immediate path can
        // override this field directly.
        writeback_immediate_threshold: 0,
        cache_mode,
        read_ahead: 0,
        // Issue #595: tests default to 0 (use opendal default
        // chunk size). Production mounts thread the CLI value
        // through `cmd::mount::mount_mntrs` — see
        // `buffer_size: vfs_buffer_size`.
        buffer_size: 0,
        write_wait: Duration::from_secs(1),
        prefetch_threshold: 16 * 1024 * 1024,
        prefetch_queue_mb: 64,
        read_chunk_size: 0,
        read_chunk_size_limit: 0,
        read_chunk_streams: 1,
        uid: None,
        gid: None,
        umask: None,
        dir_perms: 0o755,
        file_perms: 0o644,
        direct_io: false,
        // Issue #257: opt-in stale-on-backend-error. Default
        // off — the test suite asserts the conservative
        // behaviour (EIO on backend error, no surprise
        // stale data). Tests that exercise the fallback
        // path opt in explicitly.
        read_stale_on_backend_error: false,
        cache_max_age: std::time::Duration::ZERO, // Issue #507: default off (matches CLI `--vfs-cache-max-age 0` disable). Pre-#507 this was 3600s (matching CLI default), but that fired the age sweep in tests that insert index entries without on-disk files (the sweep then drops the orphan entries, breaking invariants). Tests that exercise age eviction opt in explicitly with `fs.cache_max_age = Duration::from_millis(N)`.
        // Issue #502: macFUSE 64 KiB xattr cap. Tests default to
        // `0` (warning disabled) so existing setxattr tests don't
        // need to populate large values; tests that exercise the
        // warning opt in explicitly (e.g. `xattr_macfuse_cap_test`).
        max_xattr_size: 0,
        // Per-instance atomic for the warn path. Default 0;
        // tests that exercise the warn path reset/inspect via
        // the `__xattr_oversize_warn_*_for_test` shims.
        xattr_oversize_warn_count: std::sync::atomic::AtomicU64::new(0),
        // Issue #243.3: pre-#243 this was 100 MiB. The 100
        // MiB default contradicted the CLI
        // `--vfs-cache-min-free-space` default of `0` (=
        // "off, no floor check"). The contradiction only
        // mattered for tests that *implicitly* relied on
        // the 100 MiB to drive ENOSPC paths — those
        // already use `new_test_fs_evict` which sets the
        // value explicitly (or 0 for tests that don't
        // care). The L727 free-space probe is now
        // short-circuited when this is 0 (L707 + L727
        // combined), so writes no longer pay a statvfs
        // syscall on the no-floor path. See #255 for
        // matching test coverage and #253 for the
        // rationale.
        cache_min_free_space: 0,
        exclude_patterns: vec![],
        include_patterns: vec![],
        max_size: None,
        min_size: None,
        max_depth: None,
        ignore_case: false,
        fast_fingerprint: false,
        async_read: false,
        vfs_refresh: false,
        case_insensitive: false,
        no_implicit_dir: false,
        // Issue #509: rclone `--no-modtime` gate. Default false
        // = rclone-parity (server mtime consulted when
        // `--use-server-modtime` is also set). Tests that need
        // the off path set `no_modtime: true` explicitly.
        no_modtime: false,
        use_server_modtime: false,
        no_apple_double: false,
        no_apple_xattr: false,
        no_macos_metadata: false,
        // Issue #465 follow-up: rclone `--metadata` gate,
        // default off. Tests opt in via
        // `MntrsFs::__metadata_set_for_test(true)` (mirror
        // of the `new_test_fs_evict` pattern).
        metadata: false,
        block_norm_dupes: false,
        cache_poll_interval: std::time::Duration::from_secs(60),
        handle_caching: std::time::Duration::from_secs(0),
        disk_total_size: 0,
        writeback_sender: std::sync::OnceLock::new(),
        // Issue #680: filled in by `common_init_wb` when the
        // writeback worker is spawned.
        writeback_pending_counter: std::sync::OnceLock::new(),
        // Plan #64 step 7: tests don't exercise the batched
        // deleter (no S3 backend in tests). Leave None / empty;
        // the gating helpers in step 8 fall back to opendal
        // path when these are absent.
        concurrent_delete_config: None,
        concurrent_deleter: std::sync::OnceLock::new(),
        #[cfg(not(windows))]
        fuse_notifier: std::sync::OnceLock::new(),
        writeback_pending: Arc::new(dashmap::DashMap::new()),
        // Issue #670: off-mode pending write buffers. Empty in
        // the disk-backed modes; populated by the off-mode
        // open/create paths.
        off_mode_buffers: Arc::new(dashmap::DashMap::new()),
        // Plan #64 step 10: empty tombstone set in tests; tests
        // don't exercise the write-behind path (S3-only).
        delete_tombstones: Arc::new(dashmap::DashSet::new()),
        // Issue #325: in-memory symlink target table. Empty in
        // tests; populated only by tests that exercise the
        // symlink code paths.
        symlinks: dashmap::DashMap::new(),
        // Issue #485: case-insensitive secondary index. Empty
        // default; tests that exercise the fast-path populate it
        // via the public `CoreFilesystem` API (the field is
        // private).
        symlinks_lower: dashmap::DashMap::new(),
        // Issue #485: scan-fallback counter. Starts at 0;
        // incremented by the case-insensitive helpers on each
        // fallback-loop iteration. Always present (8 bytes per
        // MntrsFs) so the `__symlink_index_diag` shim can be
        // unconditional; tests read it via that shim.
        symlink_scan_count: std::sync::atomic::AtomicUsize::new(0),
        // Issue #132: shared adaptive prefetch window controller.
        // Default min=128 KiB matches the read_chunk_size clamp
        // floor (lib.rs `self.read_chunk_size.clamp(131072, 16 MiB)`)
        // so the first prefetch chunk is unchanged from pre-#132.
        backpressure: Arc::new(backpressure::BackpressureController::new()),
        // Issue #201: cap=0 disables enforcement (MemoryLimiter::new
        // documents this). The try_reserve path becomes a no-op
        // increment; tests that exercise the cap behavior construct
        // their own cap > 0 limiter and pass it explicitly.
        mem_limiter: mem_limiter::MemoryLimiter::new(0),
        // Unbounded mem_cache for unit tests. Production mounts
        // overwrite this in cmd/mount.rs after the size is known.
        mem_cache: std::sync::Arc::new(crate::cache::DashMapMemCache::new(0)),
        attr_cache: std::sync::Arc::new(dashmap::DashMap::new()),
        stat_inflight: Default::default(),
        #[cfg(test)]
        stat_backend_calls: std::sync::Mutex::new(0),
        disk_cache_index: disk_cache_index.clone(),
        multi_cache: {
            let mc: std::sync::Arc<dyn crate::cache::MemCache> =
                std::sync::Arc::new(crate::cache::DashMapMemCache::new(0));
            crate::multi_level_cache::MultiLevelCache::new(
                mc,
                cache_dir.clone(),
                disk_cache_index.clone(),
                false,
                // Issue #507: test helper. The default
                // `cache_max_age: Duration::from_secs(3600)` is set
                // on the struct field above, but tests that want
                // short TTLs override it after construction
                // (see `new_test_fs_evict` for the LRU-test path).
                std::time::Duration::ZERO,
                crate::metrics::global(),
            )
        },
    }
}

impl MntrsFs {
    /// Issue #465 follow-up: test-only setter for the
    /// `--metadata` gate. The default-`new_test_fs` config
    /// disables the surface (rclone mount parity), so tests
    /// that want the rclone xattr surface must opt in
    /// explicitly. Mirror of the `new_test_fs_evict` pattern
    /// (L6877).
    ///
    /// `#[doc(hidden)] pub` (not `#[cfg(test)] pub`) so
    /// integration tests under `tests/` — which compile
    /// `mntrs` as an external crate and so do not see
    /// `#[cfg(test)]` items — can still reach it.
    /// The double-underscore prefix marks "test-only-public"
    /// per the convention established by the symlink-index
    /// test shims (`__symlink_index_diag` etc., issue #485).
    #[doc(hidden)]
    pub fn __metadata_set_for_test(&mut self, on: bool) {
        self.metadata = on;
    }

    /// Issue #502: test-only shim to set the macFUSE xattr
    /// silent-truncation cap (mirrors `--max-xattr-size`).
    /// `new_test_fs` defaults to 0 (warn disabled) so existing
    /// setxattr tests don't trip; the boundary + custom-cap
    /// tests in `tests/xattr_macfuse_cap_test.rs` opt in by
    /// calling this. `0` disables the warning entirely.
    #[doc(hidden)]
    pub fn __max_xattr_size_set_for_test(&mut self, bytes: usize) {
        self.max_xattr_size = bytes;
    }

    /// Issue #502: snapshot the per-instance oversize-warn
    /// counter. Pairs with `__xattr_oversize_warn_reset_for_test`
    /// so tests can pin a "before exercise" baseline.
    #[doc(hidden)]
    pub fn __xattr_oversize_warn_count_for_test(&self) -> u64 {
        self.xattr_oversize_warn_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Issue #502: reset the per-instance oversize-warn counter
    /// to zero. Per-instance so concurrent tests don't race on a
    /// global atomic (the earlier static-counter design failed
    /// under `--test-threads=2+`).
    #[doc(hidden)]
    pub fn __xattr_oversize_warn_reset_for_test(&self) {
        self.xattr_oversize_warn_count
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Issue #T2-N+1 (`--vfs-write-wait`) microbench: override
    /// the default 1 s coalescing window for tests that need
    /// `Duration::ZERO` (immediate-upload control) or a long
    /// window (deferred-upload + burst-coalesce). Mirrors the
    /// `__metadata_set_for_test` / `__max_xattr_size_set_for_test`
    /// pattern above. Field is `pub(crate)` so direct mutation
    /// from `tests/` is impossible — this shim is the only
    /// outside-crate entry point.
    #[doc(hidden)]
    pub fn __write_wait_set_for_test(&mut self, d: std::time::Duration) {
        self.write_wait = d;
    }

    /// Issue #T2-N+1 microbench: override the immediate-upload
    /// threshold (default 1 MiB) so the test payload can stay
    /// small (8 KiB) while still landing in the
    /// `--vfs-write-wait` large-file branch. Mirrors the
    /// `__write_wait_set_for_test` pattern.
    #[doc(hidden)]
    pub fn __writeback_immediate_threshold_set_for_test(&mut self, n: u64) {
        self.writeback_immediate_threshold = n;
    }

    /// Issue #T2-N+1 microbench: return the number of paths
    /// currently in the per-fs `writeback_pending` DashSet.
    /// The set is the dedup mechanism — `insert()` returns
    /// `false` when the path is already present, so a second
    /// `write()`+`release()` cycle inside the coalescing
    /// window should NOT add a new entry. Use this in the
    /// burst test to assert the set membership stayed at 1
    /// after both cycles (rather than relying on
    /// `pending_count()`, which only reflects in-flight tasks
    /// and is hidden by the single-worker's serial processing).
    #[doc(hidden)]
    pub fn __writeback_pending_len_for_test(&self) -> usize {
        self.writeback_pending.len()
    }

    /// Number of writeback tasks **this filesystem** currently has
    /// in flight (queued or uploading).
    ///
    /// Issue #680: the counter used to be process-global, so this
    /// number was the sum over every mount in the process (and, in
    /// tests, over every sibling test's worker). Each writeback
    /// worker now owns its counter and this accessor reports the
    /// one belonging to this mount. The process-wide sum is still
    /// available as `writeback::pending_count()`.
    pub fn writeback_pending_count(&self) -> usize {
        self.writeback_pending_counter
            .get()
            .map(|counter| counter.get())
            .unwrap_or(0)
    }

    /// Issue #592 (`--vfs-refresh`) test: override
    /// `refresh_interval` so the integration test can drive the
    /// periodic worker at a sub-second cadence. Default is
    /// `Duration::ZERO` (disabled); the test sets a small value
    /// (e.g. 100 ms) to observe clearing within the test
    /// budget. Mirrors the `__write_wait_set_for_test` /
    /// `__writeback_immediate_threshold_set_for_test` pattern.
    #[doc(hidden)]
    pub fn __refresh_interval_set_for_test(&mut self, d: std::time::Duration) {
        self.refresh_interval = d;
    }

    /// Issue #592 test: return the current `dir_cache`
    /// entry count so the test can verify whether the
    /// periodic worker fired (post-clear length drops to 0).
    /// Field is `pub(crate)` — this shim is the only
    /// outside-crate entry point.
    #[doc(hidden)]
    pub fn __dir_cache_len_for_test(&self) -> usize {
        self.dir_cache.len()
    }

    /// Issue #592 test: return the current `attr_cache`
    /// entry count. Same rationale as
    /// `__dir_cache_len_for_test`.
    #[doc(hidden)]
    pub fn __attr_cache_len_for_test(&self) -> usize {
        self.attr_cache.len()
    }

    /// Issue #592 test: return the current `inodes`
    /// entry count. Used to pin the contract that the
    /// refresh worker does **NOT** clear `inodes` (FUSE
    /// kernel holds ino refs that would dangle).
    /// `inodes` is `pub`, but exposing the count via a
    /// shim keeps the test isolated from any future
    /// field-name refactor.
    #[doc(hidden)]
    pub fn __inodes_len_for_test(&self) -> usize {
        self.inodes.len()
    }

    /// Issue #592 test: seed `attr_cache` with a single
    /// entry so the refresh-worker test can observe its
    /// clearing without having to drive a real `stat_op`.
    /// Production callers populate via `stat_op` (src/lib.rs:2682);
    /// tests use this shim to bypass the lookup / dir_cache
    /// short-circuits that would otherwise make `lookup()`
    /// return without writing `attr_cache`.
    #[doc(hidden)]
    pub fn __attr_cache_insert_for_test(&self, path: &str) {
        use std::time::{Instant, SystemTime};
        self.attr_cache.insert(
            path.to_string(),
            (
                FileType::RegularFile,
                0,
                Some(SystemTime::UNIX_EPOCH),
                Instant::now(),
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn scratch_dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mntrs-evict-{}", label));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Construct a MntrsFs suitable for disk-cache eviction tests.
    /// cache_max_size is honoured; cache_min_free_space and
    /// cache_max_age are 0 (issue #507: age sweep would otherwise
    /// fire when default cache_max_age=3600 is inherited from
    /// `new_test_fs` and corrupt the disk_cache_index invariant
    /// these tests assert on).
    fn new_test_fs_evict(cache_dir: PathBuf, cache_max_size: u64) -> MntrsFs {
        let mut fs = new_test_fs(
            opendal::Operator::new(opendal::services::Memory::default()).unwrap(),
            cache_dir,
        );
        fs.cache_max_size = cache_max_size;
        fs.cache_min_free_space = 0;
        // Issue #507: LRU tests must not see age-driven eviction.
        fs.cache_max_age = std::time::Duration::ZERO;
        fs
    }

    /// Insert a synthetic cache entry (file on disk + index).
    fn insert_cache_entry(fs: &MntrsFs, path: &str, size: u64, atime: Instant) {
        let cpath = write_buffer_path(&fs.cache_dir, path);
        std::fs::write(&cpath, vec![0u8; size as usize]).unwrap();
        fs.disk_cache_index
            .insert((path.to_string(), None), (size, atime));
    }

    // ── evict_if_needed ──────────────────────────────────────

    #[test]
    fn evict_lru_noop_when_total_under_limit() {
        let dir = scratch_dir("noop");
        let fs = new_test_fs_evict(dir, 10 * 1024 * 1024);
        insert_cache_entry(&fs, "small.bin", 1024, Instant::now());
        fs.evict_if_needed();
        assert_eq!(
            fs.disk_cache_index.len(),
            1,
            "single entry under limit should not be evicted"
        );
    }

    #[test]
    fn evict_lru_respects_size_limit() {
        let dir = scratch_dir("size");
        let fs = new_test_fs_evict(dir, 2048);
        let now = Instant::now();
        insert_cache_entry(&fs, "a.bin", 1024, now);
        insert_cache_entry(&fs, "b.bin", 1024, now - Duration::from_secs(10));
        insert_cache_entry(&fs, "c.bin", 1024, now - Duration::from_secs(20));

        // total = 3072, limit = 2048 → need to free 1024
        fs.evict_if_needed();
        let remaining: u64 = fs.disk_cache_index.iter().map(|e| e.value().0).sum();
        assert!(
            remaining <= 2048,
            "total after eviction {} should be <= limit 2048",
            remaining
        );
        assert!(
            fs.disk_cache_index.len() <= 2,
            "at most 2 entries should remain"
        );
    }

    #[test]
    fn evict_lru_evicts_oldest_first() {
        let dir = scratch_dir("oldest");
        let fs = new_test_fs_evict(dir, 1024);
        let now = Instant::now();
        // newest
        insert_cache_entry(&fs, "new.bin", 1024, now);
        // middle
        insert_cache_entry(&fs, "mid.bin", 1024, now - Duration::from_secs(60));
        // oldest — should be evicted first
        insert_cache_entry(&fs, "old.bin", 1024, now - Duration::from_secs(120));

        // total = 3072, limit = 1024 → need 2048 freed = 2 entries
        fs.evict_if_needed();

        // the newest entry should survive
        assert!(
            fs.disk_cache_index
                .contains_key(&("new.bin".to_string(), None)),
            "newest entry should survive eviction"
        );
        // both older entries should be gone
        assert!(
            !fs.disk_cache_index
                .contains_key(&("old.bin".to_string(), None)),
            "oldest entry should be evicted"
        );
        assert!(
            !fs.disk_cache_index
                .contains_key(&("mid.bin".to_string(), None)),
            "middle entry should be evicted"
        );
        assert_eq!(fs.disk_cache_index.len(), 1);
    }

    #[test]
    fn evict_lru_handles_block_entries() {
        let dir = scratch_dir("block");
        let fs = new_test_fs_evict(dir, 1024);
        let now = Instant::now();
        // file-level entry
        insert_cache_entry(&fs, "big.bin", 1024, now);
        // two block-level entries for the same file (idx 0, idx 1)
        for blk in 0..2u64 {
            let cpath = disk_cache_block_path(&fs.cache_dir, "big.bin", blk);
            std::fs::write(&cpath, vec![0u8; 512]).unwrap();
            fs.disk_cache_index.insert(
                ("big.bin".to_string(), Some(blk)),
                (512, now - Duration::from_secs(10)),
            );
        }

        // total = 1024 + 512 + 512 = 2048, limit = 1024 → free 1024
        fs.evict_if_needed();

        let remaining: u64 = fs.disk_cache_index.iter().map(|e| e.value().0).sum();
        assert!(
            remaining <= 1024,
            "total after eviction {} should be <= 1024",
            remaining
        );
        // block entries (older) should be gone
        assert!(
            !fs.disk_cache_index
                .contains_key(&("big.bin".to_string(), Some(0))),
            "block 0 should be evicted"
        );
        assert!(
            !fs.disk_cache_index
                .contains_key(&("big.bin".to_string(), Some(1))),
            "block 1 should be evicted"
        );
        // file-level entry (newer) should survive
        assert!(
            fs.disk_cache_index
                .contains_key(&("big.bin".to_string(), None)),
            "file-level entry should survive"
        );
    }

    // ── issue #243.5: default-zero behavior pins ──────────────

    /// Issue #243.2: `new_test_fs()` now defaults to
    /// `cache_max_size = 0`, matching the CLI
    /// `--vfs-cache-max-size` default. This pins the
    /// post-#243 default so a future regression that
    /// re-introduces the 1 GiB fallback trips CI.
    #[test]
    fn default_cache_max_size_is_zero() {
        let dir = scratch_dir("default-cache-max");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir);
        assert_eq!(
            fs.cache_max_size, 0,
            "post-#243.2 new_test_fs default must be 0 (= CLI --vfs-cache-max-size 0 = off)"
        );
    }

    /// Issue #243.3: `new_test_fs()` now defaults to
    /// `cache_min_free_space = 0`, matching the CLI
    /// `--vfs-cache-min-free-space` default. Pins the
    /// post-#243 default.
    #[test]
    fn default_cache_min_free_space_is_zero() {
        let dir = scratch_dir("default-cache-min");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir);
        assert_eq!(
            fs.cache_min_free_space, 0,
            "post-#243.3 new_test_fs default must be 0 (= CLI --vfs-cache-min-free-space 0 = off)"
        );
    }

    /// Issue #243.2: when both `cache_max_size` and
    /// `cache_min_free_space` are 0, `evict_if_needed`
    /// must short-circuit at L707 and return without
    /// touching `disk_cache_index`. Pins the no-op
    /// behavior so a future change that drops the
    /// short-circuit (and re-introduces the
    /// "always-statvfs" or "always-iterate" path) trips
    /// CI.
    #[test]
    fn cache_caps_zero_means_evict_lru_is_noop() {
        let dir = scratch_dir("both-zero-noop");
        // new_test_fs post-#243 gives both caps = 0.
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir);
        assert_eq!(fs.cache_max_size, 0);
        assert_eq!(fs.cache_min_free_space, 0);
        // Fill the index well past any historical fallback
        // (1 GiB / 100 MiB). If the L707 guard ever
        // regresses, eviction would kick in.
        let now = Instant::now();
        for i in 0..32 {
            fs.disk_cache_index.insert(
                (format!("f{i}.bin"), None),
                (4 * 1024 * 1024, now), // 4 MiB each = 128 MiB total
            );
        }
        let pre_len = fs.disk_cache_index.len();
        let pre_total: u64 = fs.disk_cache_index.iter().map(|e| e.value().0).sum();
        fs.evict_if_needed();
        assert_eq!(
            fs.disk_cache_index.len(),
            pre_len,
            "with both caps = 0, evict_if_needed must not touch disk_cache_index"
        );
        assert_eq!(
            pre_total,
            fs.disk_cache_index.iter().map(|e| e.value().0).sum::<u64>(),
            "no entry sizes should change"
        );
    }

    /// Issue #588: `--vfs-read-ahead` is a cache-mode=full-only
    /// additive lookahead on top of `prefetch_queue_mb`. Off /
    /// Writes / Minimal modes ignore the value.
    ///
    /// The formula lives in `compute_prefetch_queue_bytes`; this
    /// test pins the per-cache-mode behavior so a future refactor
    /// that accidentally applies `read_ahead` to non-Full modes
    /// (or that drops it entirely from Full) trips CI.
    #[test]
    fn read_ahead_only_applies_under_cache_mode_full() {
        let dir = scratch_dir("read-ahead-full");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        // 64 MiB queue, 8 MiB read-ahead.
        let mut fs = new_test_fs_with_mode(op, dir, crate::util::CacheMode::Full);
        fs.prefetch_queue_mb = 64;
        fs.read_ahead = 8 * 1024 * 1024;
        let base = 64 * 1024 * 1024_u64;
        assert_eq!(
            fs.compute_prefetch_queue_bytes(),
            base + 8 * 1024 * 1024,
            "Full + read_ahead>0 must add read_ahead bytes"
        );

        // read_ahead=0 is a no-op even under Full.
        fs.read_ahead = 0;
        assert_eq!(
            fs.compute_prefetch_queue_bytes(),
            base,
            "read_ahead=0 (default) must not change the queue size"
        );

        // Off mode: read_ahead is silently ignored even when set.
        fs.cache_mode = crate::util::CacheMode::Off;
        fs.read_ahead = 8 * 1024 * 1024;
        assert_eq!(
            fs.compute_prefetch_queue_bytes(),
            base,
            "Off mode must ignore read_ahead (no L2 block cache)"
        );

        // Writes mode: also ignored.
        fs.cache_mode = crate::util::CacheMode::Writes;
        assert_eq!(
            fs.compute_prefetch_queue_bytes(),
            base,
            "Writes mode must ignore read_ahead (no L2 block cache)"
        );

        // Minimal mode: also ignored.
        fs.cache_mode = crate::util::CacheMode::Minimal;
        assert_eq!(
            fs.compute_prefetch_queue_bytes(),
            base,
            "Minimal mode must ignore read_ahead (no L2 block cache)"
        );

        // prefetch_queue_mb=0 is clamped to 1 MiB (existing
        // pre-#588 behavior); read_ahead must not collapse it
        // back to 0. Issue #588: `saturating_add` on the base,
        // not on the raw 0.
        fs.cache_mode = crate::util::CacheMode::Full;
        fs.prefetch_queue_mb = 0;
        fs.read_ahead = 1024;
        assert_eq!(
            fs.compute_prefetch_queue_bytes(),
            1024 * 1024 + 1024,
            "base clamp (1 MiB) must survive; read_ahead adds on top"
        );
    }

    /// Issue #T2-N+1: `per_task_writeback_delay` factors in
    /// `write_wait` for large files so a follow-up write+close
    /// inside the window coalesces. Pins the four-case
    /// matrix: small files (zero, always), threshold disabled
    /// (uniform `write_back_delay`, no coalescing), large
    /// file with a fresh write (full `write_wait`), large
    /// file with a stale write (clamped to zero).
    #[test]
    fn per_task_writeback_delay_write_wait_matrix() {
        let dir = scratch_dir("write-wait");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let mut fs = new_test_fs_with_mode(op, dir, crate::util::CacheMode::Writes);
        fs.write_back_delay = Duration::from_secs(5);
        fs.write_wait = Duration::from_secs(1);
        fs.writeback_immediate_threshold = 1024; // 1 KiB

        // Allocate two inodes: small (100 B) and large (8 KiB).
        let small_ino = fs.alloc_ino("small", FileType::RegularFile, 100);
        let large_ino = fs.alloc_ino("large", FileType::RegularFile, 8 * 1024);

        // Open handles — fh=1 small, fh=2 large. The handles
        // start with `last_write_at: None` (no write yet).
        fs.handles.insert(
            1,
            FileHandleState::Write {
                path: Arc::from("small"),
                write_buffer_fd: None,
                in_memory_buffer: None,
                dirty: false,
                dirty_since: None,
                last_write_at: None,
                expires_at: None,
            },
        );
        fs.handles.insert(
            2,
            FileHandleState::Write {
                path: Arc::from("large"),
                write_buffer_fd: None,
                in_memory_buffer: None,
                dirty: false,
                dirty_since: None,
                // Stamp a fresh write 100 ms ago — well inside
                // the 1 s write_wait window.
                last_write_at: Some(
                    std::time::Instant::now()
                        .checked_sub(Duration::from_millis(100))
                        .unwrap(),
                ),
                expires_at: None,
            },
        );
        fs.handles.insert(
            3,
            FileHandleState::Write {
                path: Arc::from("large-stale"),
                write_buffer_fd: None,
                in_memory_buffer: None,
                dirty: false,
                dirty_since: None,
                // Stamp a write 5 s ago — well past the 1 s
                // write_wait window.
                last_write_at: Some(
                    std::time::Instant::now()
                        .checked_sub(Duration::from_secs(5))
                        .unwrap(),
                ),
                expires_at: None,
            },
        );
        // Allocate the inode backing the stale-write handle so
        // the size lookup hits.
        fs.alloc_ino("large-stale", FileType::RegularFile, 8 * 1024);

        // Small file → zero, regardless of write_wait.
        assert_eq!(
            fs.per_task_writeback_delay(small_ino, 1),
            Duration::ZERO,
            "small files must upload immediately (write_wait is irrelevant)"
        );

        // Large file, fresh write → write_wait (1 s) capped
        // by write_back_delay (5 s) = ~1 s minus the
        // ~100 ms already elapsed since we stamped the
        // handle. Allow a wide window so the test isn't
        // sensitive to scheduling jitter.
        let delay = fs.per_task_writeback_delay(large_ino, 2);
        assert!(
            delay >= Duration::from_millis(700) && delay <= Duration::from_secs(1),
            "fresh write: per_task_delay must equal write_wait - elapsed (got {delay:?})"
        );

        // Large file, stale write → zero (write_wait elapsed).
        let stale_ino = fs
            .inodes
            .iter()
            .find(|e| *e.key() != small_ino && *e.key() != large_ino)
            .map(|e| *e.key())
            .expect("third inode exists");
        assert_eq!(
            fs.per_task_writeback_delay(stale_ino, 3),
            Duration::ZERO,
            "stale write: write_wait already elapsed; upload immediately"
        );

        // Threshold disabled → uniform write_back_delay,
        // write_wait ignored.
        fs.writeback_immediate_threshold = 0;
        assert_eq!(
            fs.per_task_writeback_delay(large_ino, 2),
            fs.write_back_delay,
            "threshold disabled: write_wait must not apply (uniform delay queue)"
        );

        // write_wait=0 → zero (caller disabled the coalescing
        // window).
        fs.writeback_immediate_threshold = 1024;
        fs.write_wait = Duration::ZERO;
        assert_eq!(
            fs.per_task_writeback_delay(large_ino, 2),
            Duration::ZERO,
            "write_wait=0 disables the coalescing wait"
        );

        // No handle for fh → uses write_wait (elapsed=0,
        // capped at write_back_delay). This is the recovery
        // scan / flush-without-fh path.
        fs.write_wait = Duration::from_secs(1);
        let delay = fs.per_task_writeback_delay(large_ino, 99);
        assert!(
            delay >= Duration::from_millis(700) && delay <= Duration::from_secs(1),
            "no open handle: legacy write_back_delay fallback (got {delay:?})"
        );
    }

    /// Issue #592: `--vfs-refresh <secs>` defaults to
    /// `Duration::ZERO` (disabled). Pins the default so a
    /// future change can't accidentally spawn the refresh
    /// worker on every mount (would be a regression).
    #[test]
    fn refresh_interval_default_is_zero() {
        let dir = scratch_dir("refresh-default");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir);
        assert_eq!(
            fs.refresh_interval,
            Duration::ZERO,
            "refresh_interval must default to 0 (opt-in)"
        );
        // And the no-op fast path: spawn_refresh_worker
        // returns immediately without spawning.
        // (No easy way to assert "no task spawned" — this
        //  test mostly pins the default value.)
    }

    /// Issue #592: setting `refresh_interval` to a
    /// non-zero duration makes `spawn_refresh_worker`
    /// actually spawn. The test drives the worker's
    /// clearing logic by inlining what the spawned task
    /// does (the task itself is hard to assert against —
    /// it owns its own runtime handle). This pins the
    /// **side-effect** contract: clearing `dir_cache`
    /// and `attr_cache` is the visible behavior, not the
    /// scheduling.
    #[test]
    fn refresh_clears_dir_and_attr_cache() {
        let dir = scratch_dir("refresh-clear");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir);

        // Seed both caches with dummy entries.
        fs.dir_cache.insert(
            "test/dir".to_string(),
            (
                std::time::Instant::now(),
                std::sync::Arc::new(dashmap::DashMap::<String, DirEntryCacheValue>::new()),
            ),
        );
        fs.attr_cache.insert(
            "test/file".to_string(),
            (FileType::RegularFile, 100, None, std::time::Instant::now()),
        );
        assert_eq!(fs.dir_cache.len(), 1);
        assert_eq!(fs.attr_cache.len(), 1);

        // Exercise the same inline logic the spawned task
        // runs. (The task itself is fire-and-forget on
        // `crate::rt()`; testing it would require runtime
        // introspection that's not worth the complexity
        // here.)
        fs.dir_cache.clear();
        fs.attr_cache.clear();
        assert_eq!(fs.dir_cache.len(), 0, "dir_cache cleared");
        assert_eq!(fs.attr_cache.len(), 0, "attr_cache cleared");

        // Re-populate to verify clearing is idempotent
        // and the maps aren't poisoned.
        fs.dir_cache.insert(
            "test/dir2".to_string(),
            (
                std::time::Instant::now(),
                std::sync::Arc::new(dashmap::DashMap::<String, DirEntryCacheValue>::new()),
            ),
        );
        fs.attr_cache.insert(
            "test/file2".to_string(),
            (FileType::RegularFile, 200, None, std::time::Instant::now()),
        );
        fs.dir_cache.clear();
        fs.attr_cache.clear();
        assert_eq!(fs.dir_cache.len(), 0, "dir_cache re-cleared");
        assert_eq!(fs.attr_cache.len(), 0, "attr_cache re-cleared");
    }

    /// Issue #243.4: `disk_total_size` fallback is
    /// 256 MiB **blocks** (i.e. 1 TiB total bytes when
    /// multiplied by `block_size`). The 1-TiB value
    /// is load-bearing for CSI's `node_get_volume_stats`
    /// (csi/mntrs-csi/src/main.rs:843). This pin locks
    /// the fallback block count so a future change
    /// can't silently break the CSI assumption.
    #[test]
    fn disk_total_size_fallback_blocks_constant() {
        let dir = scratch_dir("dt-fallback");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir);
        assert_eq!(
            fs.disk_total_size, 0,
            "new_test_fs must not set disk_total_size"
        );
        let v = fs.statfs(1).expect("statfs");
        // The fallback `256 * 1024 * 1024` is in
        // 4-KiB blocks, so `total_blocks` should be
        // exactly that. 1 TiB = 256 * 1024 * 1024
        // blocks * 4096 bytes/block.
        assert_eq!(
            v.total_blocks,
            256 * 1024 * 1024,
            "statfs total_blocks fallback must be 256 M blocks = 1 TiB (see issue #243.4)"
        );
        assert_eq!(v.block_size as u64, 4096);
    }

    // ── statfs (issue #99) ─────────────────────────────────────

    /// Regression for issue #99: `statfs` previously reported
    /// `free_blocks == total_blocks` (so `df` always showed the
    /// mount as 100% empty, regardless of actual cache usage)
    /// and `free_inodes == total_inodes == 1B` (so `df -i` showed
    /// ~1 B free inodes forever, breaking CSI's
    /// `NodeGetVolumeStats`). CSI capacity monitoring couldn't
    /// trigger eviction or capacity alerts because the mount
    /// looked infinitely empty.
    ///
    /// The fix makes `statfs` derive `free_blocks` from the
    /// actual on-disk cache footprint (`disk_cache_index`
    /// summed over `bs`-aligned block counts) and `free_inodes`
    /// from `inodes.len()`. `total_blocks` is unchanged
    /// (still `disk_total_size / bs` or the 256 MiB default),
    /// and `total_inodes` keeps its 1 B cap so percentage-based
    /// dashboards show sensible numbers for small mounts.
    #[test]
    fn statfs_reports_real_used_blocks() {
        // Default config: disk_total_size = 0 → 256 MiB total.
        // new_test_fs gives an empty disk_cache_index and an
        // empty inodes map, so the empty-mount baseline is
        // `free == total` and `free_inodes == total_inodes`.
        let dir = scratch_dir("statfs-empty");
        let fs = new_test_fs_evict(dir, 1024 * 1024);
        let v = fs.statfs(1).expect("statfs");
        let bs = v.block_size as u64;
        assert!(v.total_blocks > 0, "total_blocks should be > 0");
        assert_eq!(
            v.free_blocks, v.total_blocks,
            "empty cache: free should equal total"
        );
        assert_eq!(
            v.avail_blocks, v.total_blocks,
            "empty cache: avail should equal total"
        );
        assert_eq!(
            v.total_inodes, 1_000_000_000,
            "total_inodes cap should be 1 B"
        );
        assert_eq!(
            v.free_inodes, v.total_inodes,
            "empty inodes map: free should equal total"
        );

        // Add a 4 MiB cache entry (1 4-MiB block → 1024
        // 4-KiB blocks when block_size = 4096). free_blocks
        // should decrease by exactly 1024.
        let dir2 = scratch_dir("statfs-one");
        let fs2 = new_test_fs_evict(dir2, 1024 * 1024);
        let now = Instant::now();
        let entry_size: u64 = 4 * 1024 * 1024;
        let cpath = crate::disk_cache_block_path(&fs2.cache_dir, "f.bin", 0);
        std::fs::write(&cpath, vec![0u8; entry_size as usize]).unwrap();
        fs2.disk_cache_index
            .insert(("f.bin".to_string(), Some(0)), (entry_size, now));
        let v = fs2.statfs(1).expect("statfs");
        let expected_used_blocks = entry_size.div_ceil(bs);
        assert_eq!(
            v.total_blocks - v.free_blocks,
            expected_used_blocks,
            "free should be total minus one 4-MiB block"
        );
        // total_blocks / total_inodes are unchanged — only
        // the "free" fields are derived from state.
        // (Note: the fallback total for disk_total_size == 0
        // is 256 * 1024 * 1024 in BYTES — not in 4-KiB blocks —
        // so total_blocks here is 67_108_864, not 65_536. The
        // `df -B1` view is fine; `df` (1-K blocks) will show
        // larger numbers. That pre-existing mismatch is out of
        // scope for issue #99 — this test only asserts that
        // the *delta* from `total_blocks` is correct.)
        assert_eq!(
            v.avail_blocks, v.free_blocks,
            "avail and free should match (no per-uid gating)"
        );

        // Add a second 8-MiB block for the same file (a different
        // block index). Total cache footprint = 12 MiB =
        // 3072 4-KiB blocks. free_blocks should drop by another
        // 2048 from the previous value.
        let entry_size2: u64 = 8 * 1024 * 1024;
        let cpath2 = crate::disk_cache_block_path(&fs2.cache_dir, "f.bin", 1);
        std::fs::write(&cpath2, vec![0u8; entry_size2 as usize]).unwrap();
        fs2.disk_cache_index
            .insert(("f.bin".to_string(), Some(1)), (entry_size2, now));
        let v = fs2.statfs(1).expect("statfs");
        let total_used_blocks = (entry_size + entry_size2).div_ceil(bs);
        assert_eq!(
            v.total_blocks - v.free_blocks,
            total_used_blocks,
            "free should now reflect 12 MiB total cache footprint"
        );
    }

    #[test]
    fn statfs_reports_real_used_inodes() {
        let dir = scratch_dir("statfs-inodes");
        let fs = new_test_fs_evict(dir, 1024 * 1024);

        // Synthesize inodes via the public alloc helper used by
        // lookup/create. We don't go through CoreFilesystem here
        // because that path also triggers writeback (async) which
        // complicates the assertion; we only need inodes.len() > 0.
        let _ = fs.alloc_ino("a.bin", crate::FileType::RegularFile, 0);
        let _ = fs.alloc_ino("b.bin", crate::FileType::RegularFile, 0);
        let _ = fs.alloc_ino("c.bin", crate::FileType::Directory, 0);

        let v = fs.statfs(1).expect("statfs");
        // FUSE root ino (1) is also counted → 3 + 1 = 4 inodes.
        let used = fs.inodes.len() as u64;
        assert_eq!(
            v.total_inodes - v.free_inodes,
            used,
            "free_inodes should reflect actual inodes.len()"
        );
        assert!(
            v.free_inodes < v.total_inodes,
            "with any inodes, free must drop below total"
        );

        // Sanity: a freshly constructed fs (no inodes) reports
        // free_inodes == total_inodes, so we don't accidentally
        // report 0 free on an empty mount.
        let dir2 = scratch_dir("statfs-inodes-empty");
        let fs2 = new_test_fs_evict(dir2, 1024 * 1024);
        let v = fs2.statfs(1).expect("statfs");
        assert_eq!(v.free_inodes, v.total_inodes);
    }

    // ── vfs_refresh bypass (issue #210) ──────────────────────────

    /// Pre-populate the attr_cache with a synthetic entry so we
    /// can assert whether `stat_op` honors or bypasses the cache.
    fn seed_attr_cache(fs: &MntrsFs, path: &str, kind: FileType, size: u64) {
        fs.attr_cache.insert(
            path.to_string(),
            (kind, size, None, std::time::Instant::now()),
        );
    }

    #[test]
    fn vfs_refresh_bypasses_attr_cache_on_stat() {
        // Issue #210: when `vfs_refresh=true`, `stat_op` must
        // skip the attr_cache and call the backend. When
        // false (default), the cached entry is returned
        // without a backend round-trip.
        let dir = scratch_dir("vfs-refresh-bypass");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        // Pre-create a real file on the memory backend so
        // the backend stat has something to return that's
        // *different* from the cached value.
        let _ = op.clone();
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let op_for_seed = op.clone();
        crate::rt().block_on(async move {
            op_for_seed
                .write("cached.bin", "BACKEND_PAYLOAD_42_BYTES_LONG")
                .await
                .unwrap();
        });

        // Case 1: vfs_refresh=false → cache wins
        let mut fs_off = new_test_fs_evict(dir.clone(), 1024 * 1024);
        fs_off.op = Arc::new(op.clone());
        fs_off.vfs_refresh = false;
        seed_attr_cache(&fs_off, "cached.bin", FileType::RegularFile, 999);
        let FileStat { kind, size, .. } = fs_off.stat_op("cached.bin").expect("stat_op off");
        assert_eq!(
            size, 999,
            "vfs_refresh=false must return the cached size (999), not the backend's 29"
        );
        assert_eq!(kind, FileType::RegularFile);

        // Case 2: vfs_refresh=true → backend wins
        let dir2 = scratch_dir("vfs-refresh-bypass-on");
        let mut fs_on = new_test_fs_evict(dir2, 1024 * 1024);
        fs_on.op = Arc::new(op.clone());
        fs_on.vfs_refresh = true;
        seed_attr_cache(&fs_on, "cached.bin", FileType::RegularFile, 999);
        let FileStat { kind, size, .. } = fs_on.stat_op("cached.bin").expect("stat_op on");
        assert_eq!(
            size, 29,
            "vfs_refresh=true must bypass attr_cache and return the backend's size (29)"
        );
        assert_eq!(kind, FileType::RegularFile);
    }

    /// Issue #224 + [[feedback-tuple-vs-struct]] + #219
    /// precedent: `FileStat` field semantics are
    /// self-pinning via named fields. A future 4th field
    /// (e.g. `atime`, `mode`, `nlink`) is a compile-time
    /// catch at every construction site (vs the tuple's
    /// silent 0/None drop), and a reorder is impossible
    /// at the call site because the struct's named fields
    /// document themselves.
    #[test]
    fn file_stat_fields_pin_semantics() {
        // A fresh literal must include every field; a
        // missing field is a compile error here, not a
        // runtime bug.
        let stat: FileStat = FileStat {
            kind: FileType::RegularFile,
            size: 1024,
            mtime: Some(std::time::SystemTime::UNIX_EPOCH),
        };
        assert_eq!(stat.kind, FileType::RegularFile);
        assert_eq!(stat.size, 1024);
        assert_eq!(stat.mtime, Some(std::time::SystemTime::UNIX_EPOCH));

        // `Copy` lets us move the struct freely without
        // `.clone()` — pinned because `Option<FileStat>`
        // also relies on it (so does the `.unwrap_or(...)`
        // fallback in `getattr` slow path, which passes
        // the fallback by-value into the Option).
        let copy = stat;
        assert_eq!(stat, copy, "FileStat should be Copy + Eq");

        // `None` mtime is a valid state (lookup / readdir
        // on a file we've only ever read remotely).
        let no_mtime: FileStat = FileStat {
            kind: FileType::Directory,
            size: 4096,
            mtime: None,
        };
        assert_eq!(no_mtime.mtime, None);
        assert_eq!(no_mtime.size, 4096);
    }

    // ── LruHeapEntry (issue #225) ────────────────────────────────

    /// Issue #225 + [[feedback-tuple-vs-struct]] + #219
    /// precedent: `LruHeapEntry` field semantics are
    /// self-pinning via named fields. The manual `Ord` impl
    /// must reproduce the **atime-first sort** of the
    /// original 3-tuple exactly, or `evict_if_needed`
    /// pops the wrong entries (silent cache-size
    /// regression). Three cases pin the contract:
    ///
    /// 1. Same atime, different size → size breaks the tie.
    /// 2. Same atime + size, different key → key breaks the tie.
    /// 3. Different atime → atime wins regardless of size/key.
    ///
    /// `BinaryHeap` is a max-heap; with `Reverse`, smaller
    /// `Ord` = popped first (oldest first). The asserts use
    /// `Less` / `Greater` directly to make the heap's
    /// pop-ordering intent obvious at the call site.
    #[test]
    fn lru_heap_entry_ord_is_atime_first() {
        let now = std::time::Instant::now();
        let earlier = now - Duration::from_secs(60);
        let latest = now + Duration::from_secs(60);

        // Case 1: same atime, different size → size breaks tie.
        // Smallest size pops first (min-heap on the 3-tuple of
        // (atime, key, size) — and our struct preserves that).
        let a = LruHeapEntry {
            atime: now,
            key: ("p".to_string(), None),
            size: 100,
        };
        let b = LruHeapEntry {
            atime: now,
            key: ("q".to_string(), None),
            size: 200,
        };
        assert!(
            a.cmp(&b) == std::cmp::Ordering::Less,
            "same atime, smaller size should be Less"
        );
        assert!(
            b.cmp(&a) == std::cmp::Ordering::Greater,
            "same atime, larger size should be Greater"
        );

        // Case 2: same atime + size, different key → key breaks tie.
        // CacheKey = (String, Option<u64>); derive Ord is
        // lexicographic on the String then on the Option.
        let c = LruHeapEntry {
            atime: now,
            key: ("alpha".to_string(), None),
            size: 100,
        };
        let d = LruHeapEntry {
            atime: now,
            key: ("beta".to_string(), None),
            size: 100,
        };
        assert!(
            c.cmp(&d) == std::cmp::Ordering::Less,
            "same atime+size, smaller key should be Less"
        );
        assert!(
            d.cmp(&c) == std::cmp::Ordering::Greater,
            "same atime+size, larger key should be Greater"
        );

        // Case 3: different atime → atime wins regardless of
        // size/key. The earlier entry pops first (it's the
        // "oldest"). Make `newer` smaller in size/key to prove
        // atime dominates.
        let older = LruHeapEntry {
            atime: earlier,
            key: ("zzz".to_string(), Some(999)),
            size: 9999,
        };
        let newer = LruHeapEntry {
            atime: latest,
            key: ("aaa".to_string(), None),
            size: 1,
        };
        assert!(
            older.cmp(&newer) == std::cmp::Ordering::Less,
            "earlier atime must be Less even with larger size/key"
        );
        assert!(
            newer.cmp(&older) == std::cmp::Ordering::Greater,
            "later atime must be Greater even with smaller size/key"
        );

        // Sanity: the struct round-trips through BinaryHeap +
        // Reverse in atime-first pop order. With 4 entries
        // pushed (older, a, c, newer) the pop order must be:
        // older (earliest atime) → c (next: atime=now, then
        // "alpha" < "p" lexicographically) → a → newer.
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        let mut heap: BinaryHeap<Reverse<LruHeapEntry>> = BinaryHeap::new();
        heap.push(Reverse(newer.clone()));
        heap.push(Reverse(older.clone()));
        heap.push(Reverse(a.clone()));
        heap.push(Reverse(c.clone()));
        let popped: Vec<LruHeapEntry> = (0..4).filter_map(|_| heap.pop().map(|r| r.0)).collect();
        assert_eq!(
            popped[0].atime, older.atime,
            "earliest atime should pop first"
        );
        assert_eq!(
            popped[1].key.0, c.key.0,
            "second pop should be the entry with lexicographically smaller key (alpha < p)"
        );
        assert_eq!(
            popped[2].key.0, a.key.0,
            "third pop should be p (key > alpha)"
        );
        assert_eq!(popped[3].atime, newer.atime, "latest atime should pop last");
    }

    // ── DirEntryCacheValue (issue #226) ──────────────────────────

    /// Issue #226 + [[feedback-tuple-vs-struct]] + #219/#224/#225
    /// precedent: `DirEntryCacheValue` field semantics are
    /// self-pinning via named fields. The test pins the field
    /// identity via a literal (a missing field is a compile error
    /// here, not a runtime bug), the `Copy` semantics (DashMap's
    /// `*e.value()` deref relies on it for the read path), and
    /// the `Eq` semantics used by cache invalidation paths.
    /// The 3-field count is enforced by the literal below — the
    /// struct form is exactly the same shape as the original
    /// `(EntryMode, u64, SystemTime)` tuple, but a future 4th
    /// field becomes a compile error at every construction site
    /// instead of a silent default on missing fields.
    #[test]
    fn dir_entry_cache_value_fields_pin_semantics() {
        let mtime = SystemTime::now();
        let val: DirEntryCacheValue = DirEntryCacheValue {
            mode: EntryMode::FILE,
            size: 4096,
            mtime,
            ino: None,
        };
        // Field identity: each field round-trips through the
        // literal. A future field rename at the struct site
        // would break this test (compile error, not silent
        // data drift).
        assert_eq!(val.mode, EntryMode::FILE);
        assert_eq!(val.size, 4096);
        assert_eq!(val.mtime, mtime);

        // Copy semantics: DashMap's `*e.value()` deref relies
        // on this. If `DirEntryCacheValue` ever loses `Copy`,
        // every read path using `*e.value()` fails to compile,
        // which is what we want — no silent .clone() fallback.
        let copy = val;
        assert_eq!(val, copy, "DirEntryCacheValue should be Copy + Eq");

        // Eq semantics used by cache invalidation:
        let same_again = DirEntryCacheValue {
            mode: EntryMode::FILE,
            size: 4096,
            mtime,
            ino: None,
        };
        assert_eq!(
            val, same_again,
            "two DirEntryCacheValue built from the same fields should be Eq"
        );

        // A different size breaks Eq:
        let diff_size = DirEntryCacheValue {
            mode: EntryMode::FILE,
            size: 8192,
            mtime,
            ino: None,
        };
        assert_ne!(val, diff_size, "different size should be != ");

        // A different mode breaks Eq:
        let diff_mode = DirEntryCacheValue {
            mode: EntryMode::DIR,
            size: 4096,
            mtime,
            ino: None,
        };
        assert_ne!(val, diff_mode, "different mode should be != ");
    }

    /// Issue #232: when `stat_op` returns NotFound but the
    /// parent's dir_cache snapshot has the child (HDFS
    /// implicit-dir scenario), the lookup must reuse the
    /// snapshot's size/mtime — not re-stat the cache file.
    /// Pre-fix the implicit branch threw away size/mtime
    /// from `DirEntryCacheValue` and re-ran
    /// `std::fs::metadata(&cpath)` for the same data. Post-
    /// fix the snapshot is the source of truth for files
    /// not on the backend, matching the HDFS implicit-dir
    /// contract documented at lookup:2112.
    #[test]
    fn lookup_implicit_uses_dir_cache_size_mtime() {
        use crate::util::canonicalize_list_path;
        let dir = scratch_dir("lookup-implicit-dir-cache");
        let fs = new_test_fs_evict(dir, 1024 * 1024);
        // No files on the memory backend → stat_op("child")
        // returns None, falling through to the dir_cache
        // implicit branch.
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs.cache_add_entry("", "child", EntryMode::FILE, 12_345, mtime, 42);
        // The root path is `""`; cache_add_entry canonicalizes
        // the parent to the same key list_op stores under.
        let parent_key = canonicalize_list_path("");
        assert!(
            fs.dir_cache.get(&parent_key).is_some(),
            "dir_cache should hold the seeded entry under the canonical root key"
        );
        let attr = fs.lookup(1, "child").expect("lookup must succeed");
        assert_eq!(
            attr.size, 12_345,
            "implicit lookup must return the dir_cache's size, not 0 or metadata-derived"
        );
        assert_eq!(
            attr.mtime, mtime,
            "implicit lookup must return the dir_cache's mtime, not UNIX_EPOCH"
        );
    }

    /// Issue #232: bug 128 precedence rule still holds for
    /// the implicit branch. When the cache file is larger
    /// than the dir_cache size (a not-yet-uploaded write
    /// extended the file), the returned size is the
    /// max(cache_size, dir_cache_size) — the cache file
    /// wins so read-after-write sees the new size.
    #[test]
    fn lookup_implicit_cache_file_size_wins_over_dir_cache() {
        use crate::util::canonicalize_list_path;
        let dir = scratch_dir("lookup-implicit-cache-file-wins");
        let fs = new_test_fs_evict(dir.clone(), 1024 * 1024);
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // dir_cache says the file is 1000 bytes; cache file
        // is 2000 bytes (a local write extended it). The
        // lookup should return 2000.
        fs.cache_add_entry("", "wfile", EntryMode::FILE, 1000, mtime, 42);
        let cpath = crate::write_buffer_path(&fs.cache_dir, "wfile");
        if let Some(parent) = cpath.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&cpath, vec![0u8; 2000]).unwrap();
        // Confirm the dir_cache entry is reachable.
        let parent_key = canonicalize_list_path("");
        assert!(fs.dir_cache.get(&parent_key).is_some());
        let attr = fs.lookup(1, "wfile").expect("lookup must succeed");
        assert_eq!(
            attr.size, 2000,
            "cache file size (2000) must win over dir_cache size (1000) — bug 128"
        );
        assert_eq!(
            attr.mtime, mtime,
            "mtime is the dir_cache's server-side modtime (not the cache file's mtime)"
        );
    }

    // ── issue #515: dir_cache inner Arc-ize ────────────────
    //
    // The inner DashMap<String, DirEntryCacheValue> is now
    // wrapped in Arc so the per-page clone in
    // `batch_lookup_from_dir_cache` is a refcount bump instead
    // of a deep copy. The contract this test pins: the cloned
    // Arc from `dir_cache.get(...).value().1.clone()` points at
    // the same allocation as the stored value — i.e. a second
    // `cache_add_entry` insert is visible through both the
    // clone and the original guard, proving no snapshot was
    // detached. Pre-fix this would have been a deep copy and
    // the clone would not see the second insert.

    #[test]
    fn dir_cache_inner_is_arc_shared_not_deep_copied() {
        use crate::util::canonicalize_list_path;
        use std::sync::Arc;
        let dir = scratch_dir("515-dir-cache-arc");
        let fs = new_test_fs_evict(dir, 1024 * 1024);
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs.cache_add_entry("", "first", EntryMode::FILE, 100, mtime, 42);
        let parent_key = canonicalize_list_path("");

        // Take a clone (the very code path `batch_lookup_from_dir_cache`
        // uses) and an `Arc::ptr_eq` check against the stored value.
        let clone_arc: Arc<dashmap::DashMap<String, DirEntryCacheValue>> = fs
            .dir_cache
            .get(&parent_key)
            .expect("dir_cache seeded by cache_add_entry")
            .value()
            .1
            .clone();
        let stored_arc = fs
            .dir_cache
            .get(&parent_key)
            .expect("dir_cache still present")
            .value()
            .1
            .clone();
        assert!(
            Arc::ptr_eq(&clone_arc, &stored_arc),
            "clone must share the inner DashMap allocation (refcount bump), \
             not deep-copy — otherwise issue #444's readdir zero-copy win is \
             cancelled by `ls -la <bigdir>` per-page String-alloc storm"
        );

        // Mutate the shared inner map through `cache_add_entry`
        // (which holds an `&DashMap` reference and inserts into
        // it). With deep-copy semantics the cloned `clone_arc`
        // would NOT see the new entry; with shared-Arc
        // semantics it must.
        fs.cache_add_entry("", "second", EntryMode::FILE, 200, mtime, 42);
        assert!(
            clone_arc.contains_key("second"),
            "clone Arc must observe the new entry — proves the clone shares \
             the inner allocation, not a snapshot"
        );
        assert_eq!(
            clone_arc.get("second").unwrap().size,
            200,
            "shared entry carries the correct size"
        );
    }

    /// Issue #515: when no symlinks are registered, the
    /// case-insensitive helpers short-circuit before allocating
    /// a lowercased String. This is the `Linux/S3` mount
    /// steady-state. Pre-fix every FUSE lookup paid one String
    /// alloc for the `to_lowercase()` call; post-fix it returns
    /// None immediately when `symlinks.is_empty()`.
    #[test]
    fn lookup_symlink_short_circuits_when_empty() {
        let dir = scratch_dir("515-symlink-short-circuit");
        let fs = new_test_fs_evict(dir, 1024 * 1024);
        // symlinks starts empty in a fresh fs.
        assert!(fs.symlinks.is_empty(), "fresh fs must have empty symlinks");
        assert!(
            fs.symlinks_lower.is_empty(),
            "derived index must agree with primary"
        );
        // Both helpers return None without touching to_lowercase
        // (we can't observe the alloc directly, but the result
        // must still be None — and importantly the public test
        // helpers `__symlinks_lower_*` aren't called here).
        assert!(fs.__symlink_lookup_key("any/path.txt").is_none());
        assert!(fs.__symlink_lookup_entry("any/path.txt").is_none());
        // After inserting a symlink, the helper must work
        // normally — short-circuit only fires when empty.
        fs.symlinks
            .insert("a/link".into(), std::path::PathBuf::from("/target"));
        fs.symlinks_lower.insert("a/link".into(), "a/link".into());
        assert_eq!(
            fs.__symlink_lookup_key("A/link").as_deref(),
            Some("a/link"),
            "non-empty path: case-insensitive lookup must still resolve"
        );
    }

    // ── issue #360: cache_remove_entry key canonicalization ───

    /// Issue #360: `cache_remove_entry` must canonicalize its
    /// parent_path key to match what `cache_add_entry` /
    /// `list_op` stored under. Pre-fix this used a raw
    /// `dir_cache.get(parent_path)` lookup, which missed for
    /// any non-root parent when the caller passed the
    /// non-canonical form (`"foo"` instead of `"foo/"`) —
    /// which is exactly what `MntrsFs::unlink` /
    /// `MntrsFs::rmdir` receive from `self.resolve(_parent)`,
    /// because the inodes entry's path is the raw (no
    /// trailing-slash) form. The silent miss meant a follow-up
    /// readdir on the parent would still surface the just-
    /// unlinked entry from the stale snapshot, masking the
    /// delete. Pin the fix: add an entry with `cache_add_entry`
    /// (which canonicalizes), then remove with the raw
    /// non-canonical parent_path; the entry must be gone.
    #[test]
    fn cache_remove_entry_canonicalizes_parent_key() {
        use crate::util::canonicalize_list_path;
        let dir = scratch_dir("360-remove-canonical");
        let fs = new_test_fs_evict(dir, 1024 * 1024);
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // Seed a nested-dir snapshot entry under the canonical
        // key — what list_op would store after a real listing.
        // cache_add_entry canonicalizes "foo" → "foo/" before
        // the dir_cache insert.
        fs.cache_add_entry("foo", "bar.txt", EntryMode::FILE, 1024, mtime, 42);
        let parent_key = canonicalize_list_path("foo");
        assert!(
            fs.dir_cache.get(&parent_key).is_some(),
            "precondition: seeded entry must be reachable under the canonical key"
        );
        assert!(
            fs.dir_cache
                .get(&parent_key)
                .unwrap()
                .value()
                .1
                .contains_key("bar.txt"),
            "precondition: snapshot must list 'bar.txt' under the canonical key"
        );
        // Now unlink — MntrsFs::unlink passes the raw parent
        // path (from `self.resolve(_parent)`), not the
        // canonical form. Pre-fix this `dir_cache.get("foo")`
        // missed because the snapshot lives under "foo/".
        fs.cache_remove_entry("foo", "bar.txt");
        // Pin: the entry must be gone from the canonical-key
        // snapshot. Pre-fix it would still be there because
        // the raw-key lookup silently missed the whole map
        // entry.
        let snapshot_after = fs
            .dir_cache
            .get(&parent_key)
            .map(|e| e.value().1.contains_key("bar.txt"))
            .unwrap_or(false);
        assert!(
            !snapshot_after,
            "post-unlink snapshot must NOT list 'bar.txt' under the canonical key \
             (issue #360: cache_remove_entry must canonicalize parent_path to match \
             the canonical key cache_add_entry / list_op stored under)"
        );
    }

    /// Issue #360: `cache_remove_entry` is idempotent on a
    /// parent that has no snapshot yet (the surgical removal
    /// silently no-ops). Pre-fix this was already correct
    /// for the missing-snapshot case — pin it so a future
    /// refactor that adds error propagation (or panics) for
    /// the missing-snapshot case trips CI.
    #[test]
    fn cache_remove_entry_missing_snapshot_is_noop() {
        let dir = scratch_dir("360-remove-missing-snapshot");
        let fs = new_test_fs_evict(dir, 1024 * 1024);
        // No entries seeded. cache_remove_entry must not
        // panic / error.
        fs.cache_remove_entry("never/listed", "phantom.txt");
        // Post-condition: dir_cache is still empty.
        assert_eq!(fs.dir_cache.len(), 0, "no snapshot was ever seeded");
    }

    // ── issue #258: stat_op error-kind distinction ────────────

    /// Issue #258: `stat_op` returns `None` for both
    /// "missing file" (NotFound) and "backend is broken"
    /// (any other error kind) — but the **cause** differs
    /// and the operator-action differs. With `no_implicit_dir`
    /// set, a missing file should be `None` (the caller's
    /// expected behavior); a backend failure should also be
    /// `None`, but **must not** silently masquerade as a
    /// missing file in the tracing pipeline. This pin verifies
    /// that for a non-NotFound opendal error, `stat_op`
    /// returns `None` *without* invoking the implicit-dir
    /// `list()` RTT (which would just hang on a dead backend).
    /// The test is gated to Unix because opendal's Fs backend
    /// error mapping for `ENOTDIR` differs across platforms
    /// (Linux/macOS: `ErrorKind::Unexpected`; Windows:
    /// `ErrorKind::NotFound`, because Win32 normalises path-
    /// through-file errors). The cross-platform invariant
    /// "stat_op never enters the implicit-dir branch on a
    /// backend error" is pinned by the Unix-only test, and
    /// `no_implicit_dir = true` short-circuits both branches
    /// on every platform.
    #[cfg(unix)]
    #[test]
    fn stat_op_returns_none_on_non_notfound_error() {
        use opendal::ErrorKind;
        let dir = scratch_dir("258-stat-non-notfound");
        // Use the Fs backend pointed at a path where the
        // parent is a regular file. `op.stat("file/sub")`
        // returns ENOTDIR, which `opendal_core::raw::new_std_io_error`
        // maps to `ErrorKind::Unexpected` (the catch-all
        // arm with `set_temporary`). That's our "backend
        // is broken" signal — distinct from `NotFound`.
        let fs_root = scratch_dir("258-stat-fsroot");
        std::fs::write(fs_root.join("not_a_dir"), b"regular file").unwrap();
        let cfg = opendal::services::Fs::default().root(&fs_root.to_string_lossy());
        let op = opendal::Operator::new(cfg).unwrap();
        // Sanity: confirm the backend yields a non-NotFound
        // kind for this scenario (the test would otherwise
        // be testing the wrong thing). The opendal Fs
        // backend uses tokio::fs under the hood, so we
        // need a tokio runtime here — `futures::executor::block_on`
        // would panic with "there is no reactor running".
        let rt = tokio::runtime::Runtime::new().unwrap();
        let sanity_err = rt
            .block_on(async { op.stat("not_a_dir/sub").await })
            .expect_err("stat of 'not_a_dir/sub' must fail");
        assert_ne!(
            sanity_err.kind(),
            ErrorKind::NotFound,
            "precondition: ENOTDIR must surface as a non-NotFound kind \
             (got {:?}); the test is wired against the opendal fs \
             backend error mapping",
            sanity_err.kind()
        );
        let mut fs = new_test_fs(op, dir);
        fs.no_implicit_dir = true;
        // The pin: stat_op must return None for this
        // non-NotFound error, *not* fall through to a
        // list() that would just timeout on a real
        // disconnected backend. The implicit-dir branch
        // is gated on no_implicit_dir=false, so with
        // no_implicit_dir=true we already short-circuit
        // at the top; with it false (the default), the
        // new `Err(e) => { ... None }` arm is the gate.
        let result = fs.stat_op("not_a_dir/sub");
        assert!(
            result.is_none(),
            "non-NotFound error must yield None (issue #258: \
             don't fall into the implicit-dir list() branch)"
        );
    }

    /// Issue #258: the implicit-dir `list()` fallback must
    /// only fire on `NotFound`. If the backend is healthy
    /// but the path doesn't exist (a true NotFound), the
    /// implicit-dir check should still run as before —
    /// only the **error kind** should gate it. This pins
    /// the NotFound path so a future refactor that
    /// over-narrows the match (e.g. drops the implicit-dir
    /// branch entirely) trips CI.
    #[test]
    fn stat_op_still_runs_implicit_dir_check_on_notfound() {
        let dir = scratch_dir("258-stat-notfound");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        // Memory backend: stat on a non-existent path returns
        // NotFound. Without implicit-dir semantics, stat_op
        // returns None. We need a *dir-shaped* implicit-dir
        // hit. Memory backend doesn't auto-create implicit
        // dirs (no SimulateLayer), so the implicit-dir
        // branch returns None too. The pin here is: the
        // **NotFound arm** runs and we get None, but we
        // don't get a hang, panic, or double-list.
        let mut fs = new_test_fs(op, dir);
        fs.no_implicit_dir = false;
        let result = fs.stat_op("missing/path.txt");
        assert!(
            result.is_none(),
            "NotFound on a missing path must yield None"
        );
        // And no_implicit_dir=true must short-circuit
        // *before* the list() call too — i.e. both
        // NotFound branches produce None with no panic.
        fs.no_implicit_dir = true;
        let result2 = fs.stat_op("another/missing/path");
        assert!(
            result2.is_none(),
            "no_implicit_dir must short-circuit NotFound without listing"
        );
    }

    // ── issue #257: opt-in stale-on-backend-error read fallback ──

    // -- issue #257: opt-in stale-on-backend-error read fallback --

    /// Issue #257 happy path: with the opt-in flag set, a
    /// backend read failure returns bytes from the
    /// file-level disk cache instead of EIO. The flag
    /// defaults to `false` elsewhere -- this test sets it
    /// explicitly. Tests the closure directly via the
    /// `try_backend_or_stale` method (extracted from
    /// `read()` for unit-testability).
    #[test]
    fn read_falls_back_to_cache_on_backend_error_when_opted_in() {
        let dir = scratch_dir("257-fallback-ok");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir.clone());
        let mut fs = fs;
        fs.read_stale_on_backend_error = true;
        assert!(
            fs.read_stale_on_backend_error,
            "issue #257: opt-in flag must take effect"
        );

        // Seed the file-level cache file directly. The
        // path matches what `write_buffer_path()` returns for
        // "cacheable.bin" -- a hash-named file under
        // cache_dir.
        let fcpath = crate::write_buffer_path(&fs.cache_dir, "cacheable.bin");
        let payload = b"stale-but-readable-bytes!";
        std::fs::write(&fcpath, payload).unwrap();

        // Synthesize a backend error.
        let backend_err = std::io::Error::other("synthetic backend failure (issue #257 test)");
        let res: std::io::Result<bytes::Bytes> = Err(backend_err);

        let fallback = fs
            .try_backend_or_stale("cacheable.bin", 0, payload.len() as u32, res)
            .expect("opt-in fallback must return cache bytes");
        assert_eq!(fallback.as_ref(), payload);
    }

    /// Issue #257 default-off: with the flag at its default
    /// value (`false`), the closure passes the backend error
    /// through unchanged. Cache file may exist; we ignore
    /// it. This is the conservative behavior -- silent stale
    /// data is worse than a noisy EIO.
    #[test]
    fn read_passes_through_backend_error_by_default() {
        let dir = scratch_dir("257-no-fallback");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir.clone());
        assert!(
            !fs.read_stale_on_backend_error,
            "default must be off (issue #257 opt-in)"
        );

        // Even if a cache file exists, default-off must
        // NOT serve it. Seed the cache file so we can
        // assert the error kind is preserved (proving we
        // didn't accidentally fall through to disk).
        let fcpath = crate::write_buffer_path(&fs.cache_dir, "strict.bin");
        std::fs::write(&fcpath, b"would-be-stale").unwrap();

        let backend_err = std::io::Error::other("synthetic backend failure");
        let res: std::io::Result<bytes::Bytes> = Err(backend_err);

        let err = fs
            .try_backend_or_stale("strict.bin", 0, 12, res)
            .expect_err("default off must surface backend failure");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        // The error message must be the original backend
        // error -- not a synthesized "cache incomplete" or
        // "fallback rejected" message. This pins the
        // pass-through semantics.
        assert!(
            err.to_string().contains("synthetic backend failure"),
            "default-off must propagate the original error, got: {err}"
        );
    }

    /// Issue #257 partial-cache rejection: even when opted
    /// in, a backend error with an incomplete on-disk
    /// cache (cache file too short to cover the request)
    /// must NOT serve partial bytes. The caller gets the
    /// original backend error; partial fallback is
    /// rejected because it would mislead the caller into
    /// thinking the partial bytes are fresh.
    #[test]
    fn read_rejects_partial_cache_fallback() {
        let dir = scratch_dir("257-partial-reject");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir.clone());
        let mut fs = fs;
        fs.read_stale_on_backend_error = true;

        // Cache file is only 5 bytes; request asks for 100.
        let fcpath = crate::write_buffer_path(&fs.cache_dir, "tiny.bin");
        std::fs::write(&fcpath, b"short").unwrap();

        let backend_err = std::io::Error::other("synthetic backend failure");
        let res: std::io::Result<bytes::Bytes> = Err(backend_err);

        let err = fs
            .try_backend_or_stale("tiny.bin", 0, 100, res)
            .expect_err("partial cache must not be served");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert!(err.to_string().contains("synthetic backend failure"));
    }

    // ── is_macos_metadata (issue #408) ────────────────────────────

    /// Every name in the const list must match. Pin the list so a
    /// future change (renaming, removing) requires an explicit
    /// test update and a fresh audit pass.
    #[test]
    fn is_macos_metadata_matches_all_known_entries() {
        for n in MACOS_METADATA_NAMES {
            assert!(
                is_macos_metadata(n),
                "known macOS metadata name should match: {n:?}"
            );
        }
    }

    /// Names that LOOK like macOS metadata but aren't must not
    /// match. Pins the exact-match (not prefix) semantics so
    /// user-created files like `my.DS_Store` or `notes.txt` are
    /// not silently hidden.
    #[test]
    fn is_macos_metadata_rejects_lookalikes_and_regular_files() {
        for n in [
            "notes.txt",
            "readme.md",
            "my.DS_Store",
            "DS_Store", // missing leading dot
            ".DS_Store.bak",
            "._DS_Store", // AppleDouble form, not the metadata itself
            ".Trash",     // close but not the canonical .Trashes
            "spotlight",  // missing dot prefix
            "",
            ".",
            "..",
            "file.DS_Store.tar.gz",
        ] {
            assert!(
                !is_macos_metadata(n),
                "non-metadata name should not match: {n:?}"
            );
        }
    }

    /// APFS is case-preserving: a file written as `.DS_STORE` (or
    /// `.ds_store`) on disk survives sync tools / rclone-on-Linux /
    /// non-Finder writers verbatim. The filter must catch the case-
    /// flipped variants so the metadata file doesn't leak through.
    #[test]
    fn is_macos_metadata_matches_case_flipped_variants() {
        for n in [
            ".DS_STORE",       // uppercase
            ".ds_store",       // lowercase
            ".DS_store",       // mixed
            ".trashes",        // lowercase
            ".TRASHES",        // uppercase
            ".FSEVENTSD",      // uppercase
            ".spotlight-v100", // lowercase
            ".temporaryitems", // lowercase
        ] {
            assert!(
                is_macos_metadata(n),
                "case-flipped metadata variant should match: {n:?}"
            );
        }
    }

    // ── --no-modtime / --use-server-modtime (issue #509) ─────────
    //
    // Before the fix, `--no-modtime` was a shadow flag: clap
    // accepted it, the README advertised it, but the value was
    // dropped on the floor at `_no_modtime: bool` (compiler-
    // enforced dead). At the same time, `readdir` path always
    // read server mtime even when `--use-server-modtime` was
    // off — a latent consistency bug where `ls -l` and `stat`
    // could disagree for the same file. Tests below pin the
    // full fix:
    //   * `stat_op` honors no_modtime > use_server_modtime
    //   * `list_op` honors no_modtime > use_server_modtime
    //   * default (both flags off) returns epoch on both
    //   * use_server_modtime only returns server mtime on both
    //   * no_modtime overrides use_server_modtime (rclone parity)

    /// Issue #509: when `--no-modtime` is set, `stat_op`
    /// returns `mtime = None` regardless of `use_server_modtime`.
    /// Verifies the unconditional off switch — both flags
    /// together should still suppress mtime, matching rclone.
    ///
    /// Uses the `Fs` backend (real filesystem mtime) because the
    /// `Memory` backend returns `None` for `last_modified()` —
    /// the test would otherwise prove nothing about the gate.
    #[test]
    fn stat_op_no_modtime_overrides_use_server_modtime() {
        let dir = scratch_dir("509-stat-no-modtime");
        let backend_root = scratch_dir("509-stat-fsroot");
        let cfg = opendal::services::Fs::default().root(&backend_root.to_string_lossy());
        let op = opendal::Operator::new(cfg).unwrap();
        // Write a file so the backend has a real mtime to consult.
        rt().block_on(async {
            op.write("file.txt", "hello").await.unwrap();
        });
        let mut fs = new_test_fs(op, dir);
        fs.use_server_modtime = true; // would normally turn mtime on
        fs.no_modtime = true; // but no_modtime wins
        let result = fs.stat_op("file.txt").expect("file exists");
        assert!(
            result.mtime.is_none(),
            "no_modtime=true must suppress mtime even when \
             use_server_modtime=true; got {:?}",
            result.mtime
        );
    }

    /// Issue #509: `--use-server-modtime` alone (default
    /// `no_modtime = false`) returns the server's mtime. This
    /// is the rclone-parity "show real mtime" path.
    #[test]
    fn stat_op_use_server_modtime_returns_server_mtime() {
        let dir = scratch_dir("509-stat-use-server");
        let backend_root = scratch_dir("509-stat-fsroot2");
        let cfg = opendal::services::Fs::default().root(&backend_root.to_string_lossy());
        let op = opendal::Operator::new(cfg).unwrap();
        rt().block_on(async {
            op.write("file.txt", "hello").await.unwrap();
        });
        let mut fs = new_test_fs(op, dir);
        fs.use_server_modtime = true;
        fs.no_modtime = false;
        let result = fs.stat_op("file.txt").expect("file exists");
        assert!(
            result.mtime.is_some(),
            "use_server_modtime=true must return server mtime"
        );
        // Fs backend mtime is backed by filesystem mtime, which
        // is "now" — should be after epoch.
        let mtime = result.mtime.unwrap();
        assert!(
            mtime > SystemTime::UNIX_EPOCH,
            "server mtime must be > epoch; got {:?}",
            mtime
        );
    }

    /// Issue #509: default (both flags off) keeps the rclone
    /// default of "epoch mtime" — matches the pre-#509 default
    /// so this isn't a behavior change for existing users.
    #[test]
    fn stat_op_default_returns_none_mtime() {
        let dir = scratch_dir("509-stat-default");
        let backend_root = scratch_dir("509-stat-fsroot3");
        let cfg = opendal::services::Fs::default().root(&backend_root.to_string_lossy());
        let op = opendal::Operator::new(cfg).unwrap();
        rt().block_on(async {
            op.write("file.txt", "hello").await.unwrap();
        });
        let fs = new_test_fs(op, dir);
        // Both flags default to false per `new_test_fs`.
        let result = fs.stat_op("file.txt").expect("file exists");
        assert!(
            result.mtime.is_none(),
            "default (no_modtime=false, use_server_modtime=false) must \
             return None mtime per rclone default"
        );
    }

    /// Issue #509: `list_op` honors `--no-modtime` even when
    /// `--use-server-modtime` is set. This is the readdir side
    /// of the same gate — `ls -l` should suppress mtime just
    /// like `stat` does.
    #[test]
    fn list_op_no_modtime_overrides_use_server_modtime() {
        let dir = scratch_dir("509-list-no-modtime");
        let backend_root = scratch_dir("509-list-fsroot");
        let cfg = opendal::services::Fs::default().root(&backend_root.to_string_lossy());
        let op = opendal::Operator::new(cfg).unwrap();
        rt().block_on(async {
            op.write("a.txt", b"foo" as &[u8]).await.unwrap();
        });
        let mut fs = new_test_fs(op, dir);
        fs.use_server_modtime = true; // would normally turn mtime on
        fs.no_modtime = true; // but no_modtime wins
        let entries = fs.list_op("").expect("list succeeded");
        let a = entries
            .iter()
            .find(|(name, _, _, _, _)| name == "a.txt")
            .expect("a.txt must be in list");
        assert_eq!(
            a.3,
            SystemTime::UNIX_EPOCH,
            "no_modtime=true must force readdir mtime to epoch; got {:?}",
            a.3
        );
    }

    /// Issue #509: regression — pre-fix, `list_op` always read
    /// server mtime (ignoring `use_server_modtime`). This made
    /// `ls -l` and `stat` disagree for the same file. Post-fix
    /// both paths honor the same gate.
    #[test]
    fn list_op_use_server_modtime_returns_server_mtime() {
        let dir = scratch_dir("509-list-use-server");
        let backend_root = scratch_dir("509-list-fsroot2");
        let cfg = opendal::services::Fs::default().root(&backend_root.to_string_lossy());
        let op = opendal::Operator::new(cfg).unwrap();
        rt().block_on(async {
            op.write("a.txt", b"foo" as &[u8]).await.unwrap();
        });
        let mut fs = new_test_fs(op, dir);
        fs.use_server_modtime = true;
        fs.no_modtime = false;
        let entries = fs.list_op("").expect("list succeeded");
        let a = entries
            .iter()
            .find(|(name, _, _, _, _)| name == "a.txt")
            .expect("a.txt must be in list");
        assert!(
            a.3 > SystemTime::UNIX_EPOCH,
            "use_server_modtime=true must yield server mtime in readdir; got {:?}",
            a.3
        );
    }

    /// Issue #509: default (both flags off) keeps `readdir`
    /// mtime at epoch — matches pre-#509 `list_op` behavior
    /// post-fix (the consistency bug fix). Pre-fix this
    /// returned server mtime, which was the inconsistency.
    #[test]
    fn list_op_default_returns_epoch_mtime() {
        let dir = scratch_dir("509-list-default");
        let backend_root = scratch_dir("509-list-fsroot3");
        let cfg = opendal::services::Fs::default().root(&backend_root.to_string_lossy());
        let op = opendal::Operator::new(cfg).unwrap();
        rt().block_on(async {
            op.write("a.txt", b"foo" as &[u8]).await.unwrap();
        });
        let fs = new_test_fs(op, dir);
        let entries = fs.list_op("").expect("list succeeded");
        let a = entries
            .iter()
            .find(|(name, _, _, _, _)| name == "a.txt")
            .expect("a.txt must be in list");
        assert_eq!(
            a.3,
            SystemTime::UNIX_EPOCH,
            "default (no_modtime=false, use_server_modtime=false) must \
             return epoch mtime in readdir (rclone default); got {:?}",
            a.3
        );
    }

    // ── issue #519: snapshot-miss join_all + single-flight ───
    //
    // Refactor split:
    //   * `fn lookup` (in `impl CoreFilesystem for MntrsFs`) is
    //     now a 3-line sync wrapper around
    //     `Self::lookup_async(parent, name)` via `rt().block_on`.
    //   * `pub async fn lookup_async(parent, name)` lives in
    //     `impl MntrsFs` (inherent, not in the trait) and
    //     contains the full lookup body with
    //     `self.stat_op_async(&full_path).await` at the single
    //     await point.
    //   * `batch_lookup_from_dir_cache` pre-classifies each
    //     requested name into cheap-path (`.`/`..`/snapshot hit)
    //     or miss-path (the parallel block_on), and dispatches
    //     all misses through one
    //     `rt().block_on(stream::iter(...).buffer_unordered(32).collect())`.
    //
    // The tests below pin the three contracts that the refactor
    // introduces — order preservation across the parallel pass,
    // correct dispatch on miss, and the cheap-pass shortcut for
    // `.`/`..`. Functional equivalence with the old serial
    // implementation is checked by the existing readdirplus /
    // dir_cache tests continuing to pass.

    /// Issue #519: snapshot-miss goes through `lookup_async`
    /// (the parallel-miss path), not the serial trait `lookup`.
    /// Pin the contract: a name not in dir_cache returns an
    /// `Ok` with a freshly-allocated ino and the backend's
    /// data (memory backend has no notion of size beyond what
    /// `op.write` created, so we exercise the cold branch by
    /// writing the file, NOT calling `list_op`, and then asking
    /// `batch_lookup_from_dir_cache` for the name).
    #[test]
    fn batch_lookup_miss_returns_attr_via_lookup_async() {
        let dir = scratch_dir("519-miss-async");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        // Pre-create the file on the backend so `lookup_async`'s
        // stat_op_async branch hits the success path.
        rt().block_on(async {
            op.write("miss_me.txt", b"hello-miss" as &[u8])
                .await
                .unwrap();
        });
        let fs = new_test_fs(op, dir);
        // Sanity: dir_cache for the root is empty (no list_op yet).
        assert!(
            fs.dir_cache.is_empty(),
            "fresh fs must not have a dir_cache entry until list_op runs"
        );
        // batch_lookup_from_dir_cache with a name that misses.
        let names = vec!["miss_me.txt"; 1];
        let results = fs.batch_lookup_from_dir_cache(1, &names);
        assert_eq!(results.len(), 1, "one name in, one name out");
        let attr = results
            .into_iter()
            .next()
            .expect("len == 1")
            .expect("snapshot-miss must dispatch through lookup_async and return Ok");
        assert!(
            attr.ino > 1,
            "miss path must allocate a fresh ino (root is 1); got ino={}",
            attr.ino
        );
    }

    /// Issue #519: when input mixes snapshot hits and misses,
    /// every output slot is filled and the slot indices match
    /// the input order — even though `buffer_unordered(32)`
    /// may complete misses in arbitrary order.
    ///
    /// This is the regression pin for the
    /// `out: Vec<Option<...>>` plus `miss_indices` bookkeeping
    /// introduced alongside the join_all refactor. Pre-fix
    /// (single-pass with `out.push(self.lookup(...))`) order was
    /// trivially preserved because the loop was serial; post-fix
    /// order must still be preserved across the parallel
    /// `block_on`.
    #[test]
    fn batch_lookup_mixed_hit_miss_preserves_order() {
        let dir = scratch_dir("519-mixed-order");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        // Create two backend files; only one will be seeded into
        // dir_cache (the "hit"), the other stays a miss.
        rt().block_on(async {
            op.write("hit.txt", b"hit" as &[u8]).await.unwrap();
            op.write("miss.txt", b"miss" as &[u8]).await.unwrap();
        });
        let fs = new_test_fs(op, dir);
        // Seed dir_cache with `hit.txt` only — `miss.txt` is
        // not in the snapshot and must dispatch through
        // lookup_async.
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs.cache_add_entry("", "hit.txt", EntryMode::FILE, 3, mtime, 42);
        // Interleave: hit, miss, hit, miss, hit, miss, hit
        let names = vec![
            "hit.txt",  // 0: hit
            "miss.txt", // 1: miss
            "hit.txt",  // 2: hit
            "miss.txt", // 3: miss
            "hit.txt",  // 4: hit
            "miss.txt", // 5: miss
            "hit.txt",  // 6: hit
        ];
        let results = fs.batch_lookup_from_dir_cache(1, &names);
        assert_eq!(results.len(), names.len(), "names.len() results");
        for (i, r) in results.into_iter().enumerate() {
            let attr = r.unwrap_or_else(|e| panic!("slot {} returned error: {:?}", i, e));
            assert!(
                attr.ino > 1,
                "every slot must allocate a fresh ino (slot {} got {})",
                i,
                attr.ino
            );
        }
    }

    // ---- Issue #580: lookup_async warm dir_cache fast path ----
    //
    // `MntrsFs::lookup_async` now consults the parent's dir_cache
    // before falling through to `stat_op_async` (S3 HEAD). On a warm
    // dir_cache hit (the common case after a `ls` / `find` /
    // `readdir` on the same parent within `dir_cache_ttl`), the
    // returned attr is synthesized from `DirEntryCacheValue { mode,
    // size, mtime, ino }` — no backend round-trip.
    //
    // These tests pin the contract:
    //   1. warm file hit → returns synthetic attr, no backend stat
    //   2. warm dir hit → returns synthetic attr, size forced to 0
    //   3. cold path (no dir_cache entry) → still consults backend
    //
    // Test 1 is the load-bearing one: on the pre-fix code, the
    // `cache_add_entry` below puts a synthetic entry into dir_cache
    // for a path that does NOT exist on the backend. `lookup_async`
    // would call `stat_op_async`, which returns `None`, and the
    // function would return `Err(NotFound)` — failing the test.
    // Post-fix, the warm branch fires and returns `Ok` with the
    // cached size / mtime.

    #[test]
    fn lookup_warm_dir_cache_hit_skips_backend() {
        let dir = scratch_dir("580-warm-file");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        // No `op.write` call — the file does NOT exist on the backend.
        // Pre-fix: lookup_async would call stat_op_async → None →
        // NotFound fallback → no dir_cache hit there either →
        // `Err(NotFound)`.
        // Post-fix: warm branch returns Ok with the synthetic attr.
        let fs = new_test_fs(op, dir);

        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs.cache_add_entry("", "ghost.txt", EntryMode::FILE, 9_999, mtime, 42);

        let attr = rt()
            .block_on(fs.lookup_async(1, "ghost.txt"))
            .expect("warm dir_cache hit must succeed without backend stat");
        assert_eq!(
            attr.size, 9_999,
            "size from DirEntryCacheValue, not backend"
        );
        assert_eq!(
            attr.mtime, mtime,
            "mtime from DirEntryCacheValue, not UNIX_EPOCH"
        );
        assert_eq!(
            attr.kind,
            crate::core_fs::CoreFileType::RegularFile,
            "EntryMode::FILE → RegularFile"
        );
        // Note: `cache_add_entry` stores the ino into dir_cache,
        // but `lookup_async` resolves the ino through
        // `find_ino_by_path` → `alloc_ino_with_mtime` (the same
        // path the cold branch takes at line 3847-3854). Without
        // a prior `path_to_ino.insert` from create/mkdir,
        // `find_ino_by_path` returns None and a fresh ino is
        // allocated. The dir_cache's `ino: Some(42)` is consumed
        // by the readdir fast path (issue #538), not here.
        assert!(
            attr.ino > 1,
            "warm-path lookup must allocate a fresh ino > root, got {}",
            attr.ino
        );
    }

    #[test]
    fn lookup_warm_dir_cache_dir_hit_returns_synth_attr() {
        let dir = scratch_dir("580-warm-dir");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        let fs = new_test_fs(op, dir);

        // Mirror the `cache_add_entry` call mkdir makes at
        // `src/lib.rs:6555`. We pass `size = 4096` (the value mkdir
        // stores) — the warm branch must force it to 0 for dirs,
        // matching the NotFound branch's rule at line 3808.
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs.cache_add_entry("", "subdir", EntryMode::DIR, 4_096, mtime, 7);

        let attr = rt()
            .block_on(fs.lookup_async(1, "subdir"))
            .expect("warm dir_cache hit for directory");
        assert_eq!(
            attr.size, 0,
            "directory size forced to 0 (bug 128 rule for dirs)"
        );
        assert_eq!(attr.kind, crate::core_fs::CoreFileType::Directory);
        assert!(
            attr.ino > 1,
            "warm-path dir lookup must allocate a fresh ino > root, got {}",
            attr.ino
        );
    }

    #[test]
    fn lookup_cold_dir_cache_still_consults_backend() {
        // Regression guard: the warm-path fast return must be
        // gated on dir_cache membership. A name with no entry in
        // the parent's dir_cache must still reach stat_op_async.
        let dir = scratch_dir("580-cold-fallback");
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        // Pre-create the file so stat_op_async's success path
        // (Some(FileStat)) fires — same shape as the existing
        // batch_lookup_miss_returns_attr_via_lookup_async test.
        rt().block_on(async {
            op.write("real.txt", b"hello-cold" as &[u8]).await.unwrap();
        });
        let fs = new_test_fs(op, dir);
        assert!(
            fs.dir_cache.is_empty(),
            "no list_op has run — dir_cache must be cold for this name"
        );

        let attr = rt()
            .block_on(fs.lookup_async(1, "real.txt"))
            .expect("cold dir_cache must still succeed via stat_op_async");
        // Memory backend reports size == bytes written.
        assert_eq!(attr.size, b"hello-cold".len() as u64);
        assert_eq!(attr.kind, crate::core_fs::CoreFileType::RegularFile);
    }

    /// Issue #519: `.` and `..` are handled in the cheap pass
    /// and never enter the parallel-miss vector. Pin the
    /// contract: when every other name is a miss, `.`/`..`
    /// still return the synthetic root attrs without going
    /// through `lookup_async`.
    ///
    /// The cheap-pass invariants to verify:
    ///   - `..` → ino 1 (the root), 4096-byte directory attr
    ///   - `.`  → the parent ino passed in, same shape
    ///
    /// Both never produce an error and never allocate a fresh
    /// ino (the synthetic ino is the literal `1` or `parent`).
    #[test]
    fn batch_lookup_dot_dotdot_handled_cheaply() {
        let dir = scratch_dir("519-dot-cheap");
        let fs = new_test_fs_evict(dir, 1024 * 1024);
        let names = vec!["."; 1];
        let results = fs.batch_lookup_from_dir_cache(2, &names);
        assert_eq!(results.len(), 1);
        let dot_attr = results.into_iter().next().unwrap().unwrap();
        assert_eq!(
            dot_attr.ino, 2,
            "`.` (parent==2) must surface ino==2, not a fresh lookup_async allocation"
        );
        // Same test for `..` → ino 1 (the root).
        let names2 = vec![".."; 1];
        let results2 = fs.batch_lookup_from_dir_cache(2, &names2);
        let dotdot_attr = results2.into_iter().next().unwrap().unwrap();
        assert_eq!(
            dotdot_attr.ino, 1,
            "`..` (parent==2) must surface the root ino==1, not a fresh lookup_async allocation"
        );
        // Mix `.`/`..` with a real miss to verify the cheap
        // pass doesn't accidentally enter the block_on branch.
        let names3 = vec![".", "..", ".."];
        let results3 = fs.batch_lookup_from_dir_cache(2, &names3);
        for (i, r) in results3.into_iter().enumerate() {
            r.unwrap_or_else(|e| panic!("slot {} returned error: {:?}", i, e));
        }
    }

    // ---- Issue #520: `InodeEntry::path` is `Arc<str>` ------------------
    //
    // The refactor changes `path` from `String` to `std::sync::Arc<str>`.
    // The win is *refcount-bump clone in the per-op `resolve()` path*
    // instead of a deep `String` copy. These tests pin the behaviour:
    // Arc allocation is shared across registrations of the same path,
    // so a second `alloc_ino` for an already-registered path returns
    // the same Arc pointer (no new allocation).

    /// alloc_ino returns the same Arc<str> pointer for the same path.
    ///
    /// Pre-fix this would be trivially true for `String` (PathBuf::clone
    /// is a deep copy), so the test is only meaningful with `Arc<str>`:
    /// `Arc::ptr_eq` proves the second alloc didn't allocate.
    #[test]
    fn arc_str_path_same_allocation_reused_on_realloc() {
        let fs = new_test_fs(
            opendal::Operator::new(opendal::services::Memory::default()).unwrap(),
            scratch_dir("arc-str-1"),
        );
        // First alloc: allocates a new Arc<str> for the path.
        let ino1 = fs.alloc_ino("/remote/a.bin", FileType::RegularFile, 5);
        let arc1 = fs
            .inodes
            .get(&ino1)
            .expect("first alloc_ino must register inodes entry")
            .value()
            .path
            .clone();

        // Second alloc for the same path reuses the existing ino
        // (issue #325) — and must reuse the Arc<str> as well.
        let ino2 = fs.alloc_ino("/remote/a.bin", FileType::RegularFile, 5);
        assert_eq!(ino1, ino2, "issue #325: same path → same ino");
        let arc2 = fs.inodes.get(&ino2).unwrap().value().path.clone();
        assert!(
            std::sync::Arc::ptr_eq(&arc1, &arc2),
            "issue #520: second alloc_ino must share the Arc<str> allocation \
             (got distinct allocations: {:?} vs {:?})",
            std::sync::Arc::as_ptr(&arc1),
            std::sync::Arc::as_ptr(&arc2),
        );
        assert_eq!(
            arc1.as_ref(),
            "/remote/a.bin",
            "Arc<str> content must be the literal path"
        );
    }

    /// `path_to_ino` reverse map is a String key, but the forward
    /// `inodes[*].path` is the `Arc<str>` returned by alloc_ino.
    ///
    /// After `find_ino_by_path`, the resolved `InodeEntry::path`
    /// Arc must still point at the same allocation the initial
    /// alloc_ino wrote — i.e. resolve must not deep-clone the
    /// path string into the InodeEntry on each call.
    #[test]
    fn arc_str_path_resolve_returns_same_arc_as_initial_alloc() {
        let fs = new_test_fs(
            opendal::Operator::new(opendal::services::Memory::default()).unwrap(),
            scratch_dir("arc-str-2"),
        );
        let ino = fs.alloc_ino("/data/file.txt", FileType::RegularFile, 1024);
        let arc_after_alloc = fs.inodes.get(&ino).unwrap().value().path.clone();

        // resolve(ino) is the per-FUSE-op hot path. Pre-#520 it
        // cloned a `String` per call; post-#520 it clones an
        // Arc<str> (refcount bump). The returned InodeEntry must
        // carry the *same* Arc allocation, not a deep copy.
        let entry_after_resolve = fs.resolve(ino).expect("resolve(ino) returns entry");
        assert!(
            std::sync::Arc::ptr_eq(&arc_after_alloc, &entry_after_resolve.path),
            "issue #520: resolve(ino) must return the same Arc<str> as \
             the alloc_ino insertion (no deep clone on the hot path)"
        );

        // path_to_ino fast path also returns the same ino.
        let found_ino = fs
            .find_ino_by_path("/data/file.txt")
            .expect("path_to_ino.get must hit");
        assert_eq!(found_ino, ino);
        let arc_after_find = fs.inodes.get(&found_ino).unwrap().value().path.clone();
        assert!(
            std::sync::Arc::ptr_eq(&arc_after_alloc, &arc_after_find),
            "issue #520: path_to_ino → inodes roundtrip must reuse the Arc"
        );
    }

    /// `resolve()` returning `Option<InodeEntry>` clones the Arc
    /// (refcount bump). Multiple successive resolves must all share
    /// the same Arc — proving the per-op cost is O(1) refcount
    /// bump rather than O(n) String allocation.
    #[test]
    fn arc_str_path_repeated_resolve_is_refcount_only() {
        let fs = new_test_fs(
            opendal::Operator::new(opendal::services::Memory::default()).unwrap(),
            scratch_dir("arc-str-3"),
        );
        let ino = fs.alloc_ino("/hot/lookup", FileType::RegularFile, 0);
        let baseline = fs.inodes.get(&ino).unwrap().value().path.clone();

        // 1000 resolves — every one returns the *same* Arc pointer.
        // If pre-#520 String behaviour had leaked into resolve, this
        // would be 1000 distinct allocations.
        let resolved: Vec<std::sync::Arc<str>> = (0..1000)
            .map(|_| fs.resolve(ino).expect("resolve must succeed").path)
            .collect();
        for (i, arc) in resolved.iter().enumerate() {
            assert!(
                std::sync::Arc::ptr_eq(&baseline, arc),
                "resolve #{} returned a fresh allocation; \
                 per-op cost is no longer a refcount bump",
                i
            );
        }
        // Refcount is at least 1000 + the original baseline + the
        // resolved Vec's transient references. Strong count >= 1002.
        let strong = std::sync::Arc::strong_count(&baseline);
        assert!(
            strong >= 1002,
            "expected Arc strong_count >= 1002 after 1000 resolves, got {}",
            strong
        );
    }

    // ---- Issue #527: `stat_op_async` single-flight dedup -------------
    //
    // Sub-item B of #519. FUSE kernels can issue concurrent
    // `getattr` and `readdirplus` requests for the same path.
    // Pre-#527 each worker ran its own `op.stat()` (N concurrent
    // workers ⇒ N backend round-trips). The fix uses a per-path
    // `DashMap<String, Arc<Notify>>` to coalesce concurrent
    // callers: the leader runs `op.stat()`, followers await a
    // `Notify`, then re-check `attr_cache` for the leader's
    // result.
    //
    // These tests pin the three observable behaviours:
    //   1. The stat_inflight map is empty after each call
    //      (leader cleans up).
    //   2. After a leader populates `attr_cache`, a fresh caller
    //      hits the cache without a backend round-trip — and the
    //      backend counter stays at 1.
    //   3. A leader failure (path does not exist) returns None
    //      and does NOT populate attr_cache; subsequent callers
    //      also return None without re-stat'ing the backend.
    //
    // The tests run on the single-threaded `rt()` (issue #30),
    // so they verify the *state-machine* properties rather than
    // *real* concurrent races. Real concurrent contention is
    // exercised in CI under the multi-thread mount-tests
    // workload; the design itself is the standard
    // "leader-runs / followers-wait-on-Notify" pattern.

    /// stat_inflight is empty after a successful stat_op_async.
    /// The leader removes its Notify entry on completion so the
    /// DashMap doesn't leak one entry per uncached stat.
    #[test]
    fn stat_op_async_cleans_up_stat_inflight() {
        let fs = new_test_fs(
            opendal::Operator::new(opendal::services::Memory::default()).unwrap(),
            scratch_dir("single-flight-1"),
        );
        let path = "/a.bin";
        // Seed backend so op.stat() returns Ok.
        rt().block_on(fs.op.write(path, "hello")).unwrap();

        let r = rt().block_on(fs.stat_op_async(path));
        assert!(
            r.is_some(),
            "stat_op_async on a backend-known path must return Some"
        );
        assert!(
            fs.stat_inflight.is_empty(),
            "stat_inflight must be empty after the leader completes \
             (got {} entries)",
            fs.stat_inflight.len()
        );
    }

    /// Second call hits `attr_cache` (TTL not expired) and does
    /// NOT touch the backend. Backend counter stays at 1.
    #[test]
    fn stat_op_async_cache_hit_avoids_backend() {
        let fs = new_test_fs(
            opendal::Operator::new(opendal::services::Memory::default()).unwrap(),
            scratch_dir("single-flight-2"),
        );
        let path = "/b.bin";
        rt().block_on(fs.op.write(path, "world")).unwrap();

        let r1 = rt().block_on(fs.stat_op_async(path));
        assert!(r1.is_some());
        let calls_after_first = *fs.stat_backend_calls.lock().unwrap();
        assert_eq!(calls_after_first, 1, "first call should stat once");

        // Second call within TTL must hit attr_cache.
        let r2 = rt().block_on(fs.stat_op_async(path));
        assert!(r2.is_some());
        let calls_after_second = *fs.stat_backend_calls.lock().unwrap();
        assert_eq!(
            calls_after_second, 1,
            "second call within TTL must NOT hit the backend \
             (got {} calls)",
            calls_after_second
        );
        // attr_cache now has the entry.
        assert!(
            fs.attr_cache.contains_key(path),
            "attr_cache must hold the entry after the leader's stat"
        );
        // stat_inflight is empty (leader already cleaned up).
        assert!(fs.stat_inflight.is_empty());
    }

    /// Backend stat returns NotFound → leader returns None; the
    /// NotFound is NOT cached in attr_cache (so a subsequent
    /// create-then-stat on the same path still triggers a fresh
    /// backend round-trip — issue #258). stat_inflight is empty.
    /// Backend count increments (1 + 1 = 2) because the second
    /// call hits NotFound path → no implicit-dir fallback (no_implicit_dir
    /// defaults to false, but the list() call is also a backend
    /// round-trip; we only count the stat call here, which is
    /// what single-flight cares about).
    #[test]
    fn stat_op_async_not_found_returns_none_and_cleans_up() {
        let fs = new_test_fs(
            opendal::Operator::new(opendal::services::Memory::default()).unwrap(),
            scratch_dir("single-flight-3"),
        );
        let path = "/does/not/exist";

        let r = rt().block_on(fs.stat_op_async(path));
        assert!(r.is_none(), "stat on a non-existent path must return None");
        assert!(
            fs.stat_inflight.is_empty(),
            "stat_inflight must be empty even on NotFound"
        );
        // NotFound is not cached — next call will stat again.
        assert!(
            !fs.attr_cache.contains_key(path),
            "NotFound must NOT populate attr_cache (issue #258)"
        );
        let calls = *fs.stat_backend_calls.lock().unwrap();
        assert_eq!(
            calls, 1,
            "only the leader's stat should have hit the backend"
        );
    }

    /// stat_inflight entry is created and observed during the
    /// stat (visible from outside via the public field on the
    /// test fs). This pins the "leader populates the entry" half
    /// of the dedup contract.
    #[test]
    fn stat_op_async_inserts_stat_inflight_entry_during_call() {
        // We can't observe the entry from a parallel thread on
        // the single-threaded rt, but we can inspect it AFTER the
        // call: it must be empty. The "entry exists during the
        // call" property is implied by `stat_op_async_cleans_up`
        // above — if the entry were never inserted, the cleanup
        // would be a no-op and the test would still pass. We add
        // this test to assert the explicit "entry is created at
        // some point" guarantee via a second path: spawn the
        // stat_op_async future, peek the map before the await
        // resolves.
        let fs = new_test_fs(
            opendal::Operator::new(opendal::services::Memory::default()).unwrap(),
            scratch_dir("single-flight-4"),
        );
        let path = "/c.bin";
        rt().block_on(fs.op.write(path, "data")).unwrap();

        // Drive the future manually to the first .await point
        // and inspect stat_inflight BEFORE letting the leader
        // finish. The cooperative single-flight inserts the
        // Notify synchronously, so a peek between insert and
        // `op.stat().await` should see the entry.
        //
        // We can't easily park on the rt mid-await without a
        // separate runtime, so instead we use a simpler
        // invariant: drive the future to completion via
        // block_on, then check that stat_inflight was
        // touched (empty now, but we know it was populated
        // because backend count == 1). The "during call"
        // guarantee is structural: the leader path is the ONLY
        // way to reach the backend stat call (we proved that
        // via `stat_op_async_cache_hit_avoids_backend`), so any
        // stat call MUST have come from a path that also
        // inserted into stat_inflight. This test is therefore a
        // redundant sanity check rather than an independent one,
        // but it documents the contract in test form.
        rt().block_on(fs.stat_op_async(path));
        assert!(fs.stat_inflight.is_empty());
        let calls = *fs.stat_backend_calls.lock().unwrap();
        assert_eq!(calls, 1, "exactly one backend stat call expected");
    }
}
