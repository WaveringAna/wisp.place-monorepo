//! The disk tier: a body at `{root}/{encoded key}` with its `.meta` JSON beside it, the layout the
//! TypeScript services share.
//!
//! Everything here blocks; [`Disk::run`] is the way in from async code. Writers of one key exclude
//! each other through a lock stripe, and whole-directory work excludes all writers through `gate`.
//! Readers take no lock: files appear and disappear by rename and unlink, so a reader holds a
//! whole object or finds none.
use crate::{config::EvictionPolicy, metadata::Metadata, stats::TierSize};
use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    hash::{BuildHasher, RandomState},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc,
    },
};
use tokio::sync::{OnceCell, Semaphore};

/// Directories under the root that hold work in progress, never keys.
const INVALIDATED: &str = ".invalidated";
const STAGING: &str = ".staging";
const STRIPES: usize = 64;
/// Eviction candidates found per scan of the index.
const VICTIM_BATCH: usize = 4096;
const INDEX_WORKERS: usize = 8;
/// Total attempts to create the parent and install the metadata.
const WRITE_ATTEMPTS: usize = 5;

#[derive(Clone, Copy)]
struct Entry {
    size: u64,
    /// What eviction sorts by, lowest first: last access, creation, or negated size.
    rank: i64,
}

/// What the tier holds, for accounting and eviction only; reads go to the files.
#[derive(Default)]
struct Index {
    entries: HashMap<Arc<str>, Entry>,
    used: u64,
    /// The lowest-ranked entries as of the last scan. An entry whose rank has moved since is
    /// skipped when it comes up, so evicting costs a scan per batch instead of a sort per write.
    victims: BTreeSet<(i64, Arc<str>)>,
    /// The highest rank `victims` was scanned up to: anything at or below it belongs in there.
    horizon: i64,
}

impl Index {
    fn insert(&mut self, key: Arc<str>, entry: Entry) {
        self.used += entry.size;
        if !self.victims.is_empty() && entry.rank <= self.horizon {
            self.victims.insert((entry.rank, key.clone()));
        }
        if let Some(old) = self.entries.insert(key, entry) {
            self.used -= old.size;
        }
    }

    fn remove(&mut self, key: &str) -> bool {
        let removed = self.entries.remove(key);
        self.used -= removed.map_or(0, |e| e.size);
        removed.is_some()
    }

    fn raise(&mut self, key: &str, rank: i64) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.rank = entry.rank.max(rank);
        }
    }

    fn scan_victims(&mut self) {
        let mut ranked: Vec<_> = self.entries.iter().map(|(key, e)| (e.rank, key)).collect();
        if ranked.len() > VICTIM_BATCH {
            ranked.select_nth_unstable(VICTIM_BATCH - 1);
            ranked.truncate(VICTIM_BATCH);
        }
        self.horizon = ranked
            .iter()
            .map(|(rank, _)| *rank)
            .max()
            .unwrap_or(i64::MIN);
        self.victims = ranked
            .into_iter()
            .map(|(rank, key)| (rank, key.clone()))
            .collect();
    }

    /// Take the next entry to evict out of the index.
    fn pop_victim(&mut self) -> Option<Arc<str>> {
        loop {
            if self.victims.is_empty() {
                if self.entries.is_empty() {
                    return None;
                }
                self.scan_victims();
            }
            let (rank, key) = self.victims.pop_first()?;
            if self.entries.get(&key).is_some_and(|e| e.rank == rank) {
                self.remove(&key);
                return Some(key);
            }
        }
    }
}

pub(crate) struct Disk {
    root: PathBuf,
    max_bytes: u64,
    policy: EvictionPolicy,
    index: Mutex<Index>,
    /// Held shared by work on single keys, exclusively to move a directory away.
    gate: RwLock<()>,
    stripes: [Mutex<()>; STRIPES],
    hasher: RandomState,
    ready: OnceCell<()>,
    readers: Arc<Semaphore>,
    names: AtomicU64,
}

/// A body read whole, or left open when it is over the caller's limit.
pub(crate) enum DiskBody {
    Full(Bytes),
    File(File),
}

pub(crate) struct DiskObject {
    pub info: Metadata,
    pub len: u64,
    pub body: DiskBody,
}

pub(crate) enum Payload {
    Bytes(Bytes),
    /// A finished file in the staging directory.
    Staged(StagedFile),
}

/// A file in the staging directory, unlinked unless a commit renames it away.
pub(crate) struct StagedFile {
    path: PathBuf,
    pub len: u64,
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// `encodeKey` with colons kept: characters a filename cannot safely hold become `%XX`.
fn encode_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for c in key.chars() {
        match c {
            '%' | '\\' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => {
                out.push_str(&format!("%{:02X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Whether an error means there is no such object, rather than that it could not be read.
fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::IsADirectory
    )
}

fn absent_ok<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if is_absent(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

// A neighbour can prune an empty parent between mkdir and the directory
// check in create_dir_all (AlreadyExists), or before rename (NotFound).
fn retry_parent_race(mut install: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for _ in 1..WRITE_ATTEMPTS {
        match install() {
            Err(error)
                if matches!(error.kind(), ErrorKind::AlreadyExists | ErrorKind::NotFound) => {}
            result => return result,
        }
    }
    install()
}

fn meta_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".meta");
    name.into()
}

fn invalid_key(reason: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, reason.to_owned())
}

impl Disk {
    pub fn new(root: PathBuf, max_bytes: u64, policy: EvictionPolicy) -> Self {
        // Keep room in Tokio's blocking pool for cache writes and invalidations during read bursts.
        let readers = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(4, 16));
        Self {
            root,
            readers: Arc::new(Semaphore::new(readers)),
            max_bytes,
            policy,
            index: Mutex::default(),
            gate: RwLock::default(),
            stripes: std::array::from_fn(|_| Mutex::default()),
            hasher: RandomState::new(),
            ready: OnceCell::new(),
            names: AtomicU64::new(0),
        }
    }

    /// Run blocking work on this tier. Work that writes awaits [`Disk::ready`] first.
    pub async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let disk = self.clone();
        tokio::task::spawn_blocking(move || work(&disk))
            .await
            .map_err(io::Error::other)?
    }

    pub async fn open(
        self: &Arc<Self>,
        key: Arc<str>,
        limit: u64,
        strict: bool,
    ) -> io::Result<Option<DiskObject>> {
        let permit = self
            .readers
            .clone()
            .acquire_owned()
            .await
            .map_err(io::Error::other)?;
        self.run(move |disk| {
            // Once submitted the job can outlive its caller.
            let _permit = permit;
            disk.read(&key, limit, strict)
        })
        .await
    }

    /// Finish startup: clear work a previous process left behind, build the index and enforce the
    /// cap. Runs once; a failure is retried by the next caller. Nothing touches the directory
    /// before a first operation needs it.
    pub async fn ready(self: &Arc<Self>) -> io::Result<()> {
        self.ready
            .get_or_try_init(|| self.run(Self::initialize))
            .await
            .copied()
    }

    pub fn is_ready(&self) -> bool {
        self.ready.initialized()
    }

    fn initialize(&self) -> io::Result<()> {
        fs::create_dir_all(&self.root)?;
        for dir in [INVALIDATED, STAGING] {
            match fs::remove_dir_all(self.root.join(dir)) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        let mut index = Index::default();
        // Startup is mostly waiting on thousands of small reads, so several wait at once.
        std::thread::scope(|scope| {
            let (paths, queue) = mpsc::sync_channel::<PathBuf>(4096);
            let queue = Arc::new(Mutex::new(queue));
            let workers: Vec<_> = (0..INDEX_WORKERS)
                .map(|_| {
                    let queue = queue.clone();
                    scope.spawn(move || {
                        let mut found = Vec::new();
                        loop {
                            let next = queue.lock().recv();
                            let Ok(path) = next else { return found };
                            let info = fs::read(meta_path(&path))
                                .ok()
                                .and_then(|raw| Metadata::from_file(&raw));
                            if let (Some(info), Ok(stat)) = (info, fs::metadata(&path)) {
                                found.push((
                                    Arc::<str>::from(info.key.as_str()),
                                    self.entry(&info, stat.len()),
                                ));
                            }
                        }
                    })
                })
                .collect();
            let walked = self.walk(&self.root, &mut |path| {
                paths
                    .send(path)
                    .map_err(|_| io::Error::other("index worker stopped"))
            });
            drop(paths);
            for worker in workers {
                for (key, entry) in worker
                    .join()
                    .map_err(|_| io::Error::other("index worker panicked"))?
                {
                    index.insert(key, entry);
                }
            }
            walked
        })?;
        *self.index.lock() = index;
        self.make_room(0);
        Ok(())
    }

    /// Visit every body file under `dir`.
    fn walk(&self, dir: &Path, visit: &mut dyn FnMut(PathBuf) -> io::Result<()>) -> io::Result<()> {
        let entries = match fs::read_dir(dir) {
            Err(error) if is_absent(&error) => return Ok(()),
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_dir() {
                if name != INVALIDATED && name != STAGING {
                    self.walk(&entry.path(), visit)?;
                }
            } else if !name.as_encoded_bytes().ends_with(b".meta") {
                visit(entry.path())?;
            }
        }
        Ok(())
    }

    fn entry(&self, info: &Metadata, size: u64) -> Entry {
        let rank = match self.policy {
            EvictionPolicy::Lru => info.last_accessed,
            EvictionPolicy::Fifo => info.created_at,
            EvictionPolicy::Size => -(size as i64),
        };
        Entry { size, rank }
    }

    /// Where a key's body lives. `.` and `..` segments are refused even when they stay inside the
    /// root: they would file an object under another site's prefix, out of its invalidation's reach.
    fn path(&self, key: &str) -> io::Result<PathBuf> {
        let encoded = encode_key(key);
        if encoded.split('/').any(|s| s == "." || s == "..") {
            return Err(invalid_key("Storage key contains a traversal segment"));
        }
        if encoded.starts_with('/') || encoded.split('/').all(str::is_empty) {
            return Err(invalid_key(
                "Storage key resolves outside configured directory",
            ));
        }
        let mut path = self.root.clone();
        path.extend(encoded.split('/').filter(|s| !s.is_empty()));
        Ok(path)
    }

    fn stripe(&self, key: &str) -> &Mutex<()> {
        &self.stripes[self.hasher.hash_one(key) as usize % STRIPES]
    }

    /// Read metadata, and the body too when it is at most `full_limit` bytes. `strict` treats a
    /// body whose length disagrees with its metadata (cut short by a crash) as absent.
    pub fn read(&self, key: &str, full_limit: u64, strict: bool) -> io::Result<Option<DiskObject>> {
        let path = self.path(key)?;
        let Some(info) = self.read_meta(&path)? else {
            return Ok(None);
        };
        let Some(mut file) = absent_ok(File::open(&path))? else {
            return Ok(None);
        };
        let stat = file.metadata()?;
        let len = stat.len();
        if !stat.is_file() || (strict && len != info.size) {
            return Ok(None);
        }
        let body = if len <= full_limit {
            let mut data = Vec::with_capacity(len as usize);
            file.read_to_end(&mut data)?;
            DiskBody::Full(data.into())
        } else {
            DiskBody::File(file)
        };
        Ok(Some(DiskObject { info, len, body }))
    }

    fn read_meta(&self, path: &Path) -> io::Result<Option<Metadata>> {
        Ok(absent_ok(fs::read(meta_path(path)))?.and_then(|raw| Metadata::from_file(&raw)))
    }

    pub fn metadata(&self, key: &str) -> io::Result<Option<Metadata>> {
        self.read_meta(&self.path(key)?)
    }

    pub fn exists(&self, key: &str) -> io::Result<bool> {
        Ok(absent_ok(fs::metadata(self.path(key)?))?.is_some_and(|stat| stat.is_file()))
    }

    /// Store a body, evicting to make room. One over the cap only removes the key's old body.
    pub fn store(&self, info: &Metadata, payload: Payload) -> io::Result<()> {
        let key = info.key.as_str();
        let path = self.path(key)?;
        let size = match &payload {
            Payload::Bytes(data) => data.len() as u64,
            Payload::Staged(file) => file.len,
        };
        if size > self.max_bytes {
            return self.remove(key);
        }
        let _gate = self.gate.read();
        self.index.lock().remove(key);
        self.make_room(size);
        {
            let _stripe = self.stripe(key).lock();
            if let Err(error) = self.write_pair(&path, info, payload) {
                self.index.lock().remove(key);
                self.unlink(&path);
                return Err(error);
            }
            self.index.lock().insert(key.into(), self.entry(info, size));
        }
        // Writes that made room at the same time may have counted on the same space.
        self.make_room(0);
        Ok(())
    }

    fn write_pair(&self, path: &Path, info: &Metadata, payload: Payload) -> io::Result<()> {
        let staged = match payload {
            Payload::Staged(file) => file,
            Payload::Bytes(data) => {
                let (mut file, staged) = self.create_staged()?;
                file.write_all(&data)?;
                staged
            }
        };
        let (mut file, meta) = self.create_staged()?;
        file.write_all(&info.to_file())?;
        drop(file);
        let parent = path.parent().expect("a key path is below the root");
        let destination = meta_path(path);
        retry_parent_race(|| {
            fs::create_dir_all(parent)?;
            fs::rename(&meta.path, &destination)
        })?;
        // The metadata now keeps the parent nonempty until the body is in place.
        fs::rename(&staged.path, path)
    }

    /// Evict until `incoming` more bytes fit. A victim written again since it was picked is kept.
    fn make_room(&self, incoming: u64) {
        loop {
            let victim = {
                let mut index = self.index.lock();
                if index.used + incoming <= self.max_bytes {
                    return;
                }
                index.pop_victim()
            };
            let Some(victim) = victim else { return };
            let _stripe = self.stripe(&victim).lock();
            if !self.index.lock().entries.contains_key(&victim)
                && let Ok(path) = self.path(&victim)
            {
                self.unlink(&path);
            }
        }
    }

    /// Remove both files and any directories that leaves empty.
    fn unlink(&self, path: &Path) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(meta_path(path));
        for dir in path.ancestors().skip(1).take_while(|dir| *dir != self.root) {
            if fs::remove_dir(dir).is_err() {
                break;
            }
        }
    }

    pub fn remove(&self, key: &str) -> io::Result<()> {
        let path = self.path(key)?;
        let _gate = self.gate.read();
        let _stripe = self.stripe(key).lock();
        self.index.lock().remove(key);
        self.unlink(&path);
        Ok(())
    }

    /// Remove every key under `prefix`, returning how many the index held. A directory prefix is
    /// renamed away in one step; pass the path it returns to [`Disk::discard`] afterwards.
    pub fn remove_prefix(&self, prefix: &str) -> io::Result<(u64, Option<PathBuf>)> {
        let under = |index: &Index| -> Vec<Arc<str>> {
            index
                .entries
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect()
        };
        if !prefix.ends_with('/') {
            let keys = under(&self.index.lock());
            for key in &keys {
                self.remove(key)?;
            }
            return Ok((keys.len() as u64, None));
        }
        let dir = self.path(prefix)?;
        let _gate = self.gate.write();
        if !dir.exists() {
            return Ok((0, None));
        }
        let detached = self.scratch(INVALIDATED)?;
        if absent_ok(fs::rename(&dir, &detached))?.is_none() {
            return Ok((0, None));
        }
        let mut index = self.index.lock();
        let keys = under(&index);
        for key in &keys {
            index.remove(key);
        }
        Ok((keys.len() as u64, Some(detached)))
    }

    /// Delete a directory [`Disk::remove_prefix`] detached.
    pub fn discard(detached: &Path) {
        let _ = fs::remove_dir_all(detached);
    }

    /// Keys on disk under `prefix`, including ones another process wrote.
    pub fn list(&self, prefix: &str) -> io::Result<Vec<String>> {
        let dir = if prefix.ends_with('/') {
            self.path(prefix)?
        } else {
            self.root.clone()
        };
        let mut keys = Vec::new();
        self.walk(&dir, &mut |path| {
            if let Ok(Some(info)) = self.read_meta(&path)
                && info.key.starts_with(prefix)
            {
                keys.push(info.key);
            }
            Ok(())
        })?;
        Ok(keys)
    }

    /// Replace a held object's metadata with what `update` makes of it; `None` leaves it alone.
    /// Returns whether the object was there to update.
    pub fn update_metadata(
        &self,
        key: &str,
        update: impl FnOnce(&Metadata) -> Option<Metadata>,
    ) -> io::Result<bool> {
        let path = self.path(key)?;
        let _gate = self.gate.read();
        let _stripe = self.stripe(key).lock();
        let Some(updated) = self.read_meta(&path)?.as_ref().and_then(update) else {
            return Ok(false);
        };
        // An unindexed object belongs to another process; leave its files to it.
        if !self.index.lock().entries.contains_key(key) {
            return Ok(true);
        }
        let (mut file, staged) = self.create_staged()?;
        file.write_all(&updated.to_file())?;
        fs::rename(&staged.path, meta_path(&path))?;
        self.touch(key, updated.last_accessed);
        Ok(true)
    }

    /// Note a read, so eviction never takes a body for unread before its statistics are written.
    pub fn touch(&self, key: &str, at: i64) {
        if self.policy == EvictionPolicy::Lru {
            self.index.lock().raise(key, at);
        }
    }

    /// A memory hit is useful eviction evidence, but never make it wait on an index scan.
    pub fn touch_cached(&self, key: &str) {
        if self.policy == EvictionPolicy::Lru
            && let Some(mut index) = self.index.try_lock()
        {
            index.raise(key, crate::metadata::now_ms());
        }
    }

    pub fn used_bytes(&self) -> u64 {
        self.index.lock().used
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// What the index holds: constant time, unlike TypeScript's directory walk.
    pub fn size(&self) -> TierSize {
        let index = self.index.lock();
        TierSize {
            bytes: index.used,
            items: index.entries.len() as u64,
        }
    }

    pub fn keys(&self) -> Vec<Arc<str>> {
        self.index.lock().entries.keys().cloned().collect()
    }

    /// A new unique path in one of the internal directories.
    fn scratch(&self, kind: &str) -> io::Result<PathBuf> {
        let dir = self.root.join(kind);
        fs::create_dir_all(&dir)?;
        let serial = self.names.fetch_add(1, Relaxed);
        Ok(dir.join(format!(
            "{}-{}-{serial}",
            std::process::id(),
            crate::metadata::now_ms()
        )))
    }

    pub fn create_staged(&self) -> io::Result<(File, StagedFile)> {
        let path = self.scratch(STAGING)?;
        let file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok((file, StagedFile { path, len: 0 }))
    }
}

/// Collects a stream into a staged file, writing in batches so memory stays bounded.
pub(crate) struct StagedWriter {
    disk: Arc<Disk>,
    open: Option<(File, StagedFile)>,
    pending: Vec<Bytes>,
    pending_bytes: usize,
}

const STAGE_BATCH: usize = 256 * 1024;

impl StagedWriter {
    pub fn new(disk: Arc<Disk>) -> Self {
        Self {
            disk,
            open: None,
            pending: Vec::new(),
            pending_bytes: 0,
        }
    }

    pub async fn write(&mut self, chunk: Bytes) -> io::Result<()> {
        self.pending_bytes += chunk.len();
        self.pending.push(chunk);
        if self.pending_bytes >= STAGE_BATCH {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> io::Result<()> {
        let (chunks, open) = (std::mem::take(&mut self.pending), self.open.take());
        self.pending_bytes = 0;
        let written = self
            .disk
            .run(move |disk| {
                let (mut file, mut staged) = match open {
                    Some(open) => open,
                    None => disk.create_staged()?,
                };
                for chunk in chunks {
                    file.write_all(&chunk)?;
                    staged.len += chunk.len() as u64;
                }
                Ok((file, staged))
            })
            .await?;
        self.open = Some(written);
        Ok(())
    }

    pub async fn finish(mut self) -> io::Result<StagedFile> {
        self.flush().await?;
        Ok(self.open.take().expect("flush leaves the file open").1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn info(key: &str, size: usize, at: i64) -> Metadata {
        Metadata {
            key: key.into(),
            size: size as u64,
            created_at: at,
            last_accessed: at,
            checksum: "sum".into(),
            ..Default::default()
        }
    }

    fn open(dir: &TempDir, max: u64, policy: EvictionPolicy) -> Disk {
        let disk = Disk::new(dir.path().join("cache"), max, policy);
        disk.initialize().unwrap();
        disk
    }

    fn put(disk: &Disk, key: &str, size: usize, at: i64) {
        disk.store(
            &info(key, size, at),
            Payload::Bytes(vec![b'x'; size].into()),
        )
        .unwrap();
    }

    fn body(disk: &Disk, key: &str) -> Option<Bytes> {
        match disk.read(key, u64::MAX, true).unwrap()?.body {
            DiskBody::Full(data) => Some(data),
            DiskBody::File(_) => unreachable!("no limit was given"),
        }
    }

    fn files(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(files(&path))
            } else {
                out.push(path)
            }
        }
        out
    }

    #[test]
    fn layout_matches_typescript() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 1 << 20, EvictionPolicy::Lru);
        let key = r#"did:plc:abc/site/a%b*c?"<>|\d é.html"#;
        put(&disk, key, 3, 1);
        let path = disk
            .root
            .join("did:plc:abc/site/a%25b%2Ac%3F%22%3C%3E%7C%5Cd é.html");
        assert_eq!(fs::read(&path).unwrap(), b"xxx");
        assert!(meta_path(&path).exists());
        assert_eq!(body(&disk, key).unwrap(), "xxx");
        assert_eq!(disk.list("did:plc:abc/site/").unwrap(), [key]);
        assert!(files(&disk.root.join(STAGING)).is_empty());
    }

    #[test]
    fn unsafe_keys_are_refused() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 1 << 20, EvictionPolicy::Lru);
        for key in [
            "../x",
            "a/site/../../b/site/x",
            "a/./b",
            "/etc/passwd",
            "",
            "/",
            ".",
        ] {
            assert!(disk.read(key, 10, true).is_err(), "{key:?}");
            assert!(
                disk.store(&info(key, 1, 1), Payload::Bytes("x".into()))
                    .is_err(),
                "{key:?}"
            );
            assert!(disk.remove(key).is_err(), "{key:?}");
        }
        assert!(files(dir.path()).is_empty());
    }

    #[test]
    fn missing_partial_and_directory_reads_are_misses() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 1 << 20, EvictionPolicy::Lru);
        put(&disk, "a/b", 4, 1);
        for key in ["nope", "a", "a/b/c"] {
            assert!(body(&disk, key).is_none(), "{key}");
            assert!(!disk.exists(key).unwrap(), "{key}");
        }
        fs::write(disk.root.join("a/b"), "x").unwrap();
        assert!(body(&disk, "a/b").is_none(), "cut short");
        assert!(
            disk.read("a/b", 10, false).unwrap().is_some(),
            "the source of truth is not second-guessed"
        );
        fs::write(disk.root.join("a/b.meta"), "{\"key\":").unwrap();
        assert!(disk.read("a/b", 10, false).unwrap().is_none());
    }

    #[test]
    fn evicts_lowest_rank_first_for_each_policy() {
        for (policy, evicted) in [
            (EvictionPolicy::Lru, "old"),
            (EvictionPolicy::Fifo, "old"),
            (EvictionPolicy::Size, "big"),
        ] {
            let dir = TempDir::new().unwrap();
            let disk = open(&dir, 100, policy);
            put(&disk, "d/old", 20, 1);
            put(&disk, "d/mid", 20, 2);
            put(&disk, "e/big", 50, 3);
            put(&disk, "d/new", 30, 4);
            let gone: Vec<_> = ["d/old", "d/mid", "e/big", "d/new"]
                .into_iter()
                .filter(|key| body(&disk, key).is_none())
                .collect();
            let expected = match evicted {
                "big" => vec!["e/big"],
                _ => vec!["d/old"],
            };
            assert_eq!(gone, expected, "{policy:?}");
            assert_eq!(
                disk.used_bytes(),
                files(&disk.root)
                    .iter()
                    .filter(|p| p.extension().is_none())
                    .map(|p| fs::metadata(p).unwrap().len())
                    .sum::<u64>()
            );
        }
    }

    #[test]
    fn a_read_or_a_background_fill_moves_eviction_order() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 40, EvictionPolicy::Lru);
        for (index, key) in ["a", "b", "c", "d"].into_iter().enumerate() {
            put(&disk, key, 10, index as i64 + 1);
        }
        put(&disk, "e", 10, 10); // evicts a and leaves b, c, d queued as candidates
        disk.touch("b", 11);
        put(&disk, "mirrored", 10, 0); // evicts c; never read, so it goes before anything else
        put(&disk, "f", 10, 12);
        assert!(body(&disk, "mirrored").is_none());
        put(&disk, "g", 10, 13);
        let held: Vec<_> = ["a", "b", "c", "d", "e", "f", "g"]
            .into_iter()
            .filter(|k| body(&disk, k).is_some())
            .collect();
        assert_eq!(held, ["b", "e", "f", "g"]);
    }

    #[test]
    fn eviction_order_holds_across_candidate_scans() {
        let mut index = Index::default();
        let count = VICTIM_BATCH as i64 + 500;
        for n in 0..count {
            let rank = (n * 7919) % count;
            index.insert(format!("{rank}").as_str().into(), Entry { size: 1, rank });
        }
        for expected in 0..count {
            assert_eq!(&*index.pop_victim().unwrap(), expected.to_string());
        }
        assert_eq!((index.used, index.pop_victim().is_none()), (0, true));
    }

    #[test]
    fn a_body_over_the_cap_removes_only_its_own_key() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 10, EvictionPolicy::Lru);
        put(&disk, "keep", 4, 1);
        put(&disk, "a/b", 4, 2);
        put(&disk, "a/b", 11, 3);
        assert!(body(&disk, "a/b").is_none() && body(&disk, "keep").is_some());
        assert_eq!(disk.used_bytes(), 4);
        assert!(!disk.root.join("a").exists(), "empty parents are pruned");
    }

    #[test]
    fn overwriting_replaces_the_size() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 100, EvictionPolicy::Lru);
        put(&disk, "a", 60, 1);
        put(&disk, "a", 70, 2);
        assert_eq!(
            disk.size(),
            TierSize {
                bytes: 70,
                items: 1
            }
        );
    }

    #[test]
    fn a_new_process_rebuilds_the_index_and_enforces_the_cap() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 1000, EvictionPolicy::Lru);
        for n in 0..20 {
            put(&disk, &format!("s{}/f{n}", n % 3), 10, n);
        }
        fs::write(disk.root.join("orphan"), "no metadata").unwrap();
        fs::write(disk.root.join("bad"), "x").unwrap();
        fs::write(disk.root.join("bad.meta"), "{").unwrap();
        for leftover in [STAGING, INVALIDATED] {
            fs::create_dir_all(disk.root.join(leftover).join("x")).unwrap();
            fs::write(disk.root.join(leftover).join("x/y"), "z").unwrap();
        }
        let reopened = open(&dir, 50, EvictionPolicy::Lru);
        assert_eq!(
            reopened.size(),
            TierSize {
                bytes: 50,
                items: 5
            }
        );
        let mut keys = reopened.list("").unwrap();
        keys.sort();
        assert_eq!(keys, ["s0/f15", "s0/f18", "s1/f16", "s1/f19", "s2/f17"]);
        assert!(!reopened.root.join(STAGING).join("x").exists());
        assert!(!reopened.root.join(INVALIDATED).exists());
    }

    #[test]
    fn prefix_removal_spares_siblings() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 1000, EvictionPolicy::Lru);
        for key in ["did/site/a", "did/site/n/b", "did/site2/a", "did/sit"] {
            put(&disk, key, 5, 1);
        }
        let (count, detached) = disk.remove_prefix("did/site/").unwrap();
        assert_eq!(count, 2);
        assert!(body(&disk, "did/site/a").is_none());
        Disk::discard(&detached.unwrap());
        assert_eq!(disk.remove_prefix("did/site/").unwrap().0, 0);
        assert_eq!(
            disk.remove_prefix("did/sit").unwrap().0,
            2,
            "not a directory: matches by key"
        );
        assert_eq!(disk.used_bytes(), 0);
    }

    #[test]
    fn an_open_body_outlives_its_removal() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 1000, EvictionPolicy::Lru);
        put(&disk, "a/b", 100, 1);
        let DiskBody::File(mut file) = disk.read("a/b", 10, true).unwrap().unwrap().body else {
            panic!("over the limit")
        };
        disk.remove("a/b").unwrap();
        let mut data = Vec::new();
        file.read_to_end(&mut data).unwrap();
        assert_eq!(data.len(), 100);
    }

    #[test]
    fn metadata_updates_need_a_held_object() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 1000, EvictionPolicy::Lru);
        put(&disk, "a", 1, 5);
        let bump = |m: &Metadata| {
            Some(Metadata {
                access_count: m.access_count + 2,
                last_accessed: 9,
                ..m.clone()
            })
        };
        assert!(disk.update_metadata("a", bump).unwrap());
        assert_eq!(disk.metadata("a").unwrap().unwrap().access_count, 2);
        assert!(!disk.update_metadata("a", |_| None).unwrap());
        assert!(!disk.update_metadata("gone", bump).unwrap());
        assert_eq!(files(&disk.root).len(), 2);
    }

    #[test]
    fn parent_creation_and_metadata_rename_share_a_retry_limit() {
        let mut failures = [ErrorKind::AlreadyExists, ErrorKind::NotFound].into_iter();
        retry_parent_race(|| match failures.next() {
            Some(kind) => Err(kind.into()),
            None => Ok(()),
        })
        .unwrap();

        for (kind, expected) in [
            (ErrorKind::AlreadyExists, WRITE_ATTEMPTS),
            (ErrorKind::NotFound, WRITE_ATTEMPTS),
            (ErrorKind::PermissionDenied, 1),
        ] {
            let mut attempts = 0;
            let error = retry_parent_race(|| {
                attempts += 1;
                Err(kind.into())
            })
            .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert_eq!(attempts, expected);
        }
    }

    #[test]
    fn concurrent_writers_never_pass_the_cap_or_lose_a_body() {
        let dir = TempDir::new().unwrap();
        let disk = open(&dir, 500, EvictionPolicy::Lru);
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let disk = &disk;
                scope.spawn(move || {
                    for n in 0..200 {
                        // Shared directories, so deletes prune parents that writers just created.
                        let key = format!("d{}/f{}", n % 3, (n * 7 + worker) % 20);
                        match n % 5 {
                            0 => disk.remove(&key).unwrap(),
                            1 if n % 25 == 1 => {
                                disk.remove_prefix("d1/").unwrap();
                            }
                            _ => put(disk, &key, 40, n),
                        }
                    }
                });
            }
        });
        let on_disk: u64 = disk
            .list("")
            .unwrap()
            .iter()
            .map(|key| {
                assert!(body(&disk, key).is_some(), "{key} is whole");
                40
            })
            .sum();
        assert_eq!(disk.used_bytes(), on_disk);
        assert!(on_disk <= 500, "{on_disk}");
        put(&disk, "after", 40, 1_000);
        assert!(body(&disk, "after").is_some());
    }
}
