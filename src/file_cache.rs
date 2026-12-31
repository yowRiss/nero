//! Per-worker cache of open static files with prebuilt response heads.
//!
//! Hits are validated with a `stat` of the requested path, at most once per
//! [`VALIDATE_INTERVAL`]: device, inode, size, mtime, and ctime must equal those
//! of the cached open file. A replaced, edited, or re-linked file is therefore
//! noticed within a millisecond, a response never mixes two versions, and the containment check made when the file was opened stays valid
//! for exactly that file.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use http::{HeaderMap, StatusCode};

use crate::compress::{self, WHOLE_FILE_LIMIT};
use crate::http_util::{apply_server_header, mime_for_path, write_head_fields};
use crate::model::{Config, RouteConfig, ServerConfig};
use crate::static_files::{self, Located};

/// Bodies up to this size are kept in memory; larger files use `sendfile`,
/// unless they are compressed.
const INLINE_LIMIT: u64 = 32 * 1024;
/// Process-wide bounds, divided evenly between the workers.
const MAX_ENTRIES: usize = 2048;
const MAX_INLINE_BYTES: usize = 64 * 1024 * 1024;
/// A burst of requests for one file shares a single `stat`.
const VALIDATE_INTERVAL: Duration = Duration::from_millis(1);
/// Path resolution (index order, symlinks) is repeated after this time.
const RESOLVE_TTL: Duration = Duration::from_secs(1);
/// Unused entries are closed after this time so deleted files free their space.
const IDLE_LIMIT: Duration = Duration::from_secs(15);
/// A file changed this recently may change again within the same timestamp
/// tick, which `stat` could not reveal, so it is served but not cached.
const SETTLE_TIME: Duration = Duration::from_secs(2);

/// Identity of one version of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl FileId {
    fn of(meta: &Metadata) -> Self {
        FileId {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

pub enum FileContent {
    Memory(Bytes),
    Open(File),
}

/// One servable file for one server block and request path.
pub struct CachedFile {
    pub route: Arc<RouteConfig>,
    pub content: FileContent,
    pub len: u64,
    pub etag: String,
    pub modified: SystemTime,
    /// Status line and headers, without `Date`, `Connection`, and the final
    /// blank line.
    pub ok_head: Vec<u8>,
    pub not_modified_head: Vec<u8>,
    /// True when the configuration sets its own `Date`.
    pub has_date: bool,
    candidate: PathBuf,
    canonical: PathBuf,
    id: FileId,
    /// Times below are nanoseconds since this moment.
    created: Instant,
    resolved: AtomicU64,
    validated: AtomicU64,
}

impl CachedFile {
    fn inline_len(&self) -> usize {
        match &self.content {
            FileContent::Memory(body) => body.len(),
            FileContent::Open(_) => 0,
        }
    }

    /// Read from the page cache only. `None` means a blocking read is needed.
    pub fn read_cached(&self, buffer: &mut [u8], offset: u64) -> Option<usize> {
        use rustix::io::ReadWriteFlags;
        let FileContent::Open(file) = &self.content else {
            return None;
        };
        let mut buffers = [io::IoSliceMut::new(buffer)];
        // Errors are reported by the blocking read that follows.
        rustix::io::preadv2(file, &mut buffers, offset, ReadWriteFlags::NOWAIT).ok()
    }

    pub fn read_blocking(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        match &self.content {
            FileContent::Open(file) => file.read_at(buffer, offset),
            FileContent::Memory(_) => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    fn is_current(&self) -> bool {
        // A `stat` of a path that was just served is answered from the kernel's
        // dentry cache, so it is cheaper here than a blocking-pool hop.
        std::fs::metadata(&self.candidate).is_ok_and(|meta| FileId::of(&meta) == self.id)
    }

    fn age(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.created).as_nanos() as u64
    }

    /// True when the check last made at `last` must be repeated. The time is
    /// updated first, so only one of several concurrent requests repeats it.
    fn is_due(&self, last: &AtomicU64, age: u64, interval: Duration) -> bool {
        let due = age.saturating_sub(last.load(Ordering::Relaxed)) >= interval.as_nanos() as u64;
        if due {
            last.store(age, Ordering::Relaxed);
        }
        due
    }

    /// Every use validates the file at least once per interval, so the last
    /// validation also tells when it was last used.
    fn idle_for(&self) -> Duration {
        let age = self.age(Instant::now());
        Duration::from_nanos(age.saturating_sub(self.validated.load(Ordering::Relaxed)))
    }
}

/// Which cached files a request can use.
#[derive(Clone, Copy)]
pub struct Slot {
    pub generation: u64,
    pub server: usize,
    /// The client takes gzip, and compression is enabled.
    pub gzip: bool,
}

impl Slot {
    fn index(self) -> usize {
        self.server * 2 + usize::from(self.gzip)
    }
}

#[derive(Default)]
struct Cache {
    /// The configuration the entries were made with.
    generation: u64,
    /// Indexed by [`Slot::index`], then by the raw request path.
    slots: Vec<HashMap<Box<[u8]>, Arc<CachedFile>>>,
    entries: usize,
    inline_bytes: usize,
}

impl Cache {
    fn remove(&mut self, slot: usize, raw_path: &[u8]) {
        if let Some(old) = self
            .slots
            .get_mut(slot)
            .and_then(|map| map.remove(raw_path))
        {
            self.entries -= 1;
            self.inline_bytes -= old.inline_len();
        }
    }

    fn insert(&mut self, slot: usize, raw_path: &[u8], file: Arc<CachedFile>, workers: usize) {
        self.remove(slot, raw_path);
        let max_entries = (MAX_ENTRIES / workers).max(16);
        let max_bytes = (MAX_INLINE_BYTES / workers).max(INLINE_LIMIT as usize);
        if self.entries >= max_entries || self.inline_bytes + file.inline_len() > max_bytes {
            *self = Cache {
                generation: self.generation,
                ..Cache::default()
            };
        }
        if self.slots.len() <= slot {
            self.slots.resize_with(slot + 1, HashMap::new);
        }
        self.entries += 1;
        self.inline_bytes += file.inline_len();
        self.slots[slot].insert(raw_path.into(), file);
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
    static COMPRESSING: Arc<tokio::sync::Mutex<()>> = Arc::default();
}

/// Close files that were not requested recently.
pub fn sweep() {
    CACHE.with_borrow_mut(|cache| {
        let mut entries = 0;
        let mut inline_bytes = 0;
        for map in &mut cache.slots {
            map.retain(|_, file| {
                let keep = file.idle_for() < IDLE_LIMIT;
                if keep {
                    entries += 1;
                    inline_bytes += file.inline_len();
                }
                keep
            });
        }
        cache.entries = entries;
        cache.inline_bytes = inline_bytes;
    });
}

/// Return the cached file for a request path if it is still current.
pub async fn lookup(slot: Slot, raw_path: &[u8], now: Instant) -> Option<Arc<CachedFile>> {
    let file = CACHE.with_borrow(|cache| {
        let slots = (cache.generation == slot.generation).then_some(&cache.slots)?;
        slots.get(slot.index())?.get(raw_path).cloned()
    })?;
    let age = file.age(now);
    if !file.is_due(&file.validated, age, VALIDATE_INTERVAL) {
        return Some(file);
    }
    let current = file.is_current()
        && (!file.is_due(&file.resolved, age, RESOLVE_TTL)
            || still_resolves(raw_path, &file).await);
    if !current {
        CACHE.with_borrow_mut(|cache| {
            if cache.generation == slot.generation {
                cache.remove(slot.index(), raw_path);
            }
        });
        return None;
    }
    Some(file)
}

async fn still_resolves(raw_path: &[u8], file: &CachedFile) -> bool {
    let Some(path) = std::str::from_utf8(raw_path)
        .ok()
        .and_then(|raw| crate::http_util::normalize_path(raw).ok())
    else {
        return false;
    };
    matches!(
        static_files::locate(&path, &file.route).await,
        Located::File { candidate, canonical, .. }
            if candidate == file.candidate && canonical == file.canonical
    )
}

/// Open the file for a request path and cache it. `None` means the request
/// needs the general static handler (errors, redirects, fallbacks).
pub async fn load(
    config: &Config,
    slot: Slot,
    raw_path: &[u8],
    path: &str,
    route: &Arc<RouteConfig>,
) -> Option<Arc<CachedFile>> {
    let Located::File {
        candidate,
        canonical,
        mime_name,
    } = static_files::locate(path, route).await
    else {
        return None;
    };
    let compression = config.compression.as_ref().filter(|_| slot.gzip);
    // Read what may be compressed; most other files stay on disk.
    let mime = mime_for_path(&mime_name, &config.http.mime_types);
    let mime = mime.split(';').next().unwrap_or_default().trim();
    let may_compress = compression
        .is_some_and(|options| options.types.iter().any(|t| t.eq_ignore_ascii_case(mime)));
    let mut read_limit = INLINE_LIMIT;
    let mut _turn = None;
    if may_compress {
        read_limit = WHOLE_FILE_LIMIT;
        // One at a time, so that a burst of requests compresses a file once.
        _turn = Some(COMPRESSING.with(Arc::clone).lock_owned().await);
        if let Some(file) = lookup(slot, raw_path, Instant::now()).await {
            return Some(file);
        }
    }
    let (open_path, check_path) = (canonical.clone(), candidate.clone());
    let (mut content, metadata) =
        tokio::task::spawn_blocking(move || open_verified(&open_path, &check_path, read_limit))
            .await
            .ok()?
            .ok()??;

    let server: &ServerConfig = &config.servers[slot.server];
    let described = static_files::describe(&metadata, &mime_name, config);
    let headers = |status: StatusCode| {
        let mut headers = described.headers(status);
        server.headers.apply(&mut headers);
        route.headers.apply(&mut headers);
        headers
    };
    let mut ok = headers(StatusCode::OK);
    let mut not_modified = headers(StatusCode::NOT_MODIFIED);
    let mut len = metadata.len();
    if let Some(options) = &config.compression {
        compress::negotiate_not_modified(options, slot.gzip, &mut not_modified, ok.clone());
        if compress::negotiate(options, slot.gzip, StatusCode::OK, &mut ok) {
            // Large files are compressed on the general path while they are sent.
            let FileContent::Memory(body) = content else {
                return None;
            };
            let level = options.level;
            let compressed = tokio::task::spawn_blocking(move || compress::gzip(level, &body));
            let compressed = compressed.await.ok()?;
            len = compressed.len() as u64;
            ok.insert(http::header::CONTENT_LENGTH, len.into());
            content = FileContent::Memory(compressed.into());
        }
    }
    let head = |status: StatusCode, headers: &mut HeaderMap| {
        apply_server_header(headers, config.http.server_header);
        let mut out = Vec::with_capacity(512);
        write_head_fields(&mut out, status, headers);
        out
    };
    let ok_head = head(StatusCode::OK, &mut ok);
    let has_date = ok.contains_key(http::header::DATE);
    let not_modified_head = head(StatusCode::NOT_MODIFIED, &mut not_modified);
    let file = Arc::new(CachedFile {
        route: route.clone(),
        content,
        len,
        etag: described.etag,
        modified: described.modified,
        ok_head,
        not_modified_head,
        has_date,
        candidate,
        canonical,
        id: FileId::of(&metadata),
        created: Instant::now(),
        resolved: AtomicU64::new(0),
        validated: AtomicU64::new(0),
    });
    if is_settled(&metadata) {
        let workers = config.runtime.worker_threads.resolve().max(1);
        CACHE.with_borrow_mut(|cache| {
            if cache.generation < slot.generation {
                *cache = Cache {
                    generation: slot.generation,
                    ..Cache::default()
                };
            }
            if cache.generation == slot.generation {
                cache.insert(slot.index(), raw_path, file.clone(), workers);
            }
        });
    }
    Some(file)
}

/// Open `canonical` and make sure it is the file `candidate` refers to now.
fn open_verified(
    canonical: &Path,
    candidate: &Path,
    read_limit: u64,
) -> io::Result<Option<(FileContent, Metadata)>> {
    let mut file = File::open(canonical)?;
    let metadata = file.metadata()?;
    let id = FileId::of(&metadata);
    if !metadata.is_file() || FileId::of(&std::fs::metadata(candidate)?) != id {
        return Ok(None);
    }
    if metadata.len() > read_limit {
        return Ok(Some((FileContent::Open(file), metadata)));
    }
    let mut body = Vec::with_capacity(metadata.len() as usize + 1);
    (&mut file).take(read_limit + 1).read_to_end(&mut body)?;
    // Changed while it was being read: let the general handler deal with it.
    if body.len() as u64 != metadata.len() || FileId::of(&file.metadata()?) != id {
        return Ok(None);
    }
    Ok(Some((FileContent::Memory(body.into()), metadata)))
}

fn is_settled(metadata: &Metadata) -> bool {
    let changed = metadata.mtime().max(metadata.ctime());
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    now.saturating_sub(changed) > SETTLE_TIME.as_secs() as i64
}
