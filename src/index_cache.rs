//! Versioned, deletable on-disk cache of derived index data, shared by every STDIO process
//! of the same user.
//!
//! One SQLite database per cache format holds two kinds of entries:
//!
//! - `record`: one indexed JAR or class directory, keyed by canonical artifact path and
//!   reused only when its stamps, identity and limits still match (see `index::persisted`);
//! - `classpath`: the Maven-selected classpath of one project context, reused only while the
//!   project fingerprint, the classpath inputs and every classpath entry are unchanged.
//!
//! Entries are also keyed by the writing tool version. The small metadata of an entry
//! (`records`) is stored apart from its payload (`payloads`), so sizing, touching and
//! evicting never walk a payload: a deleted entry's payload is only queued (`orphans`) and
//! freed in batches after the commit. The database uses the write-ahead log, so a reader is not
//! blocked by a writer. Every write is one SQLite transaction, so a crash or a concurrent
//! process never exposes a partial entry, and every payload is a zlib stream whose checksum
//! is verified on read; a record's stream follows a short header (see `index::persisted`). An unreadable, corrupt or incompatible database is deleted and
//! rebuilt; a failed lookup is a cache miss and a failed write only loses the cached copy.
//! A cache another process keeps busy or locked is left alone for the rest of the request.
//! The Maven repository is only read.

use std::{
    cell::Cell,
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    build_info,
    config::{ChildEnvironment, Config, JavaEnvironment},
    index::{PersistableRecord, PersistedRecords},
    project_cache::ProjectFingerprint,
    runtime_stats::unix_ms,
};

mod maven_environment;
mod model_inputs;

use maven_environment::{ReferenceFiles, environment_digest, referenced_digest};

/// Version of the database layout and of every payload; bump it whenever a stored shape or
/// the derivation of a stored record changes. Each format uses its own database file.
pub const INDEX_CACHE_FORMAT: u32 = 10;
/// SQLite lock wait of one cache operation before persistence is skipped.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Wait for the recovery `flock` before persistence is skipped.
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);
/// The use of an entry is recorded only when the stored time is at least this old, so a warm
/// start does not write every record it reuses.
const TOUCH_INTERVAL_MS: i64 = 60 * 60 * 1000;
/// Most free pages one write returns to the file system, so compaction stays short.
const VACUUM_PAGES: u32 = 1024;
/// Payloads of deleted entries freed in one transaction, so the write lock is held briefly.
const RECLAIM_BATCH: u32 = 16;
/// Upper bound of one decoded payload, so a damaged length cannot exhaust memory.
const MAX_DECODED_PAYLOAD_BYTES: u64 = 1 << 30;
const RECORD_KIND: &str = "record";
const CLASSPATH_KIND: &str = "classpath";

/// Serializes `value` as zlib-compressed JSON. The JSON is compressed in one call: streaming
/// serde's many small writes into the encoder is an order of magnitude slower.
pub fn encode_payload<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(value).context("cannot serialize cache payload")?;
    let mut encoder = ZlibEncoder::new(Vec::with_capacity(json.len() / 4), Compression::fast());
    encoder
        .write_all(&json)
        .context("cannot compress cache payload")?;
    let mut payload = encoder.finish().context("cannot compress cache payload")?;
    // A payload is charged to the memory budget by its length while it is held.
    payload.shrink_to_fit();
    Ok(payload)
}

/// Decodes a payload written by [`encode_payload`], verifying its zlib checksum.
pub fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T> {
    let mut json = Vec::new();
    ZlibDecoder::new(payload)
        .take(MAX_DECODED_PAYLOAD_BYTES + 1)
        .read_to_end(&mut json)
        .context("cache payload is corrupt")?;
    if json.len() as u64 > MAX_DECODED_PAYLOAD_BYTES {
        bail!("cache payload exceeds its decoded size limit");
    }
    serde_json::from_slice(&json).context("cache payload has an unexpected shape")
}

/// Identity of the writing binary; entries of other versions are never reused.
fn tool_version() -> String {
    format!(
        "{}+{}",
        build_info::PACKAGE_VERSION,
        build_info::build_commit().unwrap_or("unidentified")
    )
}

#[derive(Debug)]
pub struct PersistentIndexCache {
    directory: PathBuf,
    max_bytes: u64,
    tool: String,
    busy_timeout: Duration,
    lock_timeout: Duration,
}

/// The entries one successful build adds to or refreshes in the cache.
#[derive(Debug, Default)]
pub struct CacheUpdate<'a> {
    pub classpath: Option<(&'a str, Vec<u8>)>,
    pub records: &'a [PersistableRecord],
    pub reused: &'a [PathBuf],
}

impl PersistentIndexCache {
    /// Does no I/O: the directory and the database are created by the first index build.
    pub fn new(directory: PathBuf, max_bytes: u64) -> Self {
        Self {
            directory,
            max_bytes,
            tool: tool_version(),
            busy_timeout: BUSY_TIMEOUT,
            lock_timeout: LOCK_TIMEOUT,
        }
    }

    pub fn database_path(&self) -> PathBuf {
        self.directory
            .join(format!("index-v{INDEX_CACHE_FORMAT}.sqlite3"))
    }

    /// A reader for the stored entries; `None` (logged) when the cache cannot be opened.
    /// A busy or locked cache yields a reader that finds nothing and whose
    /// [`CacheReader::skips_persistence`] is set.
    pub fn reader(&self) -> Option<CacheReader> {
        let (connection, contended) = match self.open() {
            Ok(connection) => (Some(connection), false),
            Err(error) if is_contended(&error) => {
                log_persistence_skip(&error);
                (None, true)
            }
            Err(error) => {
                tracing::warn!(
                    error_kind = %crate::log_safety::error_category(&error),
                    "index cache is unavailable; building without it"
                );
                return None;
            }
        };
        Some(CacheReader {
            connection,
            tool: self.tool.clone(),
            contended: Cell::new(contended),
        })
    }

    /// Writes one build's entries atomically and evicts least recently used entries until
    /// the cache fits its budget. An unchanged classpath and an entry used within the last
    /// hour are not written, and a write with nothing to change takes no write lock. A
    /// database found corrupt is rebuilt and written once more.
    pub fn write(&self, update: &CacheUpdate<'_>) -> Result<()> {
        let epoch = self.recovery_epoch()?;
        match self.try_write(update) {
            Err(error) if is_damaged(&error) => {
                tracing::warn!(
                    error_kind = %crate::log_safety::error_category(&error),
                    "rebuilding a damaged index cache"
                );
                drop(self.recover(epoch)?);
                self.try_write(update)
            }
            result => result,
        }
    }

    /// Forgets every classpath of the project at `root`, whatever environment or
    /// configuration it was resolved with; its records stay valid by their stamps.
    pub fn forget_project_classpaths(&self, root: &Path) -> Result<()> {
        let mut connection = self.open()?;
        connection.execute(
            "DELETE FROM records WHERE kind = ?1 AND substr(key, 1, length(?2)) = ?2",
            params![CLASSPATH_KIND, project_scope(root)],
        )?;
        tidy(&mut connection, false);
        Ok(())
    }

    fn try_write(&self, update: &CacheUpdate<'_>) -> Result<()> {
        let mut connection = self.open()?;
        let now = i64::try_from(unix_ms()).unwrap_or(i64::MAX);
        let changes = self.pending_changes(&connection, update, now)?;
        let limit = i64::try_from(self.max_bytes).unwrap_or(i64::MAX);
        if changes.is_empty() && total_bytes(&connection)? <= limit {
            // Payloads an earlier write could not free are still picked up.
            tidy(&mut connection, false);
            return Ok(());
        }
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((context, payload)) = changes.classpath {
            self.store(&transaction, CLASSPATH_KIND, context, payload, now)?;
        }
        for record in update.records {
            let Some(key) = record.path.to_str() else {
                continue;
            };
            self.store(&transaction, RECORD_KIND, key, &record.payload, now)?;
        }
        self.touch(&transaction, &changes.touched, now)?;
        evict_to_budget(&transaction, self.max_bytes)?;
        transaction.commit()?;
        let replaced = changes.classpath.is_some() || !update.records.is_empty();
        tidy(&mut connection, replaced);
        Ok(())
    }

    /// Records the use of the entries that are still due. That is decided again under the
    /// write lock, so a use another process recorded while this one waited is kept.
    fn touch(
        &self,
        connection: &Connection,
        entries: &[(&'static str, &str)],
        now: i64,
    ) -> Result<()> {
        let mut touch = connection.prepare(
            "UPDATE records SET last_used = ?1
             WHERE kind = ?2 AND key = ?3 AND tool_version = ?4 AND last_used <= ?5",
        )?;
        for (kind, key) in entries {
            touch.execute(params![now, kind, key, self.tool, stale_before(now)])?;
        }
        Ok(())
    }

    /// What `update` changes besides its new records, decided without the write lock.
    fn pending_changes<'a>(
        &self,
        connection: &Connection,
        update: &'a CacheUpdate<'_>,
        now: i64,
    ) -> Result<PendingChanges<'a>> {
        let stale = stale_before(now);
        let mut changes = PendingChanges {
            records: !update.records.is_empty(),
            ..PendingChanges::default()
        };
        if let Some((context, payload)) = &update.classpath {
            let stored = connection
                .query_row(
                    "SELECT records.last_used, payloads.payload = ?4
                     FROM records JOIN payloads USING (id)
                     WHERE kind = ?1 AND key = ?2 AND tool_version = ?3",
                    params![CLASSPATH_KIND, context, self.tool, payload],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
                )
                .optional()?;
            match stored {
                Some((last_used, true)) => {
                    if last_used <= stale {
                        changes.touched.push((CLASSPATH_KIND, context));
                    }
                }
                _ => changes.classpath = Some((context, payload)),
            }
        }
        let mut due = connection.prepare(
            "SELECT 1 FROM records
             WHERE kind = ?1 AND key = ?2 AND tool_version = ?3 AND last_used <= ?4",
        )?;
        for key in update.reused.iter().filter_map(|path| path.to_str()) {
            if due.exists(params![RECORD_KIND, key, self.tool, stale])? {
                changes.touched.push((RECORD_KIND, key));
            }
        }
        Ok(changes)
    }

    /// Inserts or replaces the metadata and the payload of one entry.
    fn store(
        &self,
        connection: &Connection,
        kind: &str,
        key: &str,
        payload: &[u8],
        now: i64,
    ) -> Result<()> {
        let id: i64 = connection
            .prepare_cached(
                "INSERT INTO records (kind, key, tool_version, bytes, last_used, created)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT (kind, key, tool_version) DO UPDATE SET
                     bytes = excluded.bytes,
                     last_used = excluded.last_used,
                     created = excluded.created
                 RETURNING id",
            )?
            .query_row(
                params![kind, key, self.tool, entry_bytes(key, payload), now],
                |row| row.get(0),
            )?;
        connection
            .prepare_cached("INSERT OR REPLACE INTO payloads (id, payload) VALUES (?1, ?2)")?
            .execute(params![id, payload])?;
        Ok(())
    }

    /// Opens the database, creating the private directory, the file and the schema when
    /// needed. An unreadable or incompatible database is deleted and created again. The shared
    /// lock is held while opening, so no recovery deletes the file between its creation and
    /// its use, and a diagnosis always belongs to the epoch read with it.
    fn open(&self) -> Result<Connection> {
        let lock = self.lock_file()?;
        self.lock_within(&lock, File::try_lock_shared)?;
        let epoch = read_epoch(&lock)?;
        let opened = self.try_open();
        drop(lock);
        match opened {
            Err(error) if is_damaged(&error) => {
                tracing::warn!(
                    error_kind = %crate::log_safety::error_category(&error),
                    "rebuilding a damaged or incompatible index cache"
                );
                self.recover(epoch)
            }
            result => result,
        }
    }

    fn lock_path(&self) -> PathBuf {
        let mut path = self.database_path().into_os_string();
        path.push(".lock");
        PathBuf::from(path)
    }

    /// The private lock file that serializes recovery between processes. It holds the
    /// recovery epoch: the number of times the database was deleted and created again.
    fn lock_file(&self) -> Result<File> {
        create_private_directory(&self.directory)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.lock_path())
            .context("cannot open the index cache lock")
    }

    /// The recovery epoch observed before a diagnosis, read under a shared lock so that it
    /// never sees a recovery in progress.
    fn recovery_epoch(&self) -> Result<u64> {
        let lock = self.lock_file()?;
        self.lock_within(&lock, File::try_lock_shared)?;
        read_epoch(&lock)
    }

    /// Takes a `flock` through `try_lock`, waiting at most the lock timeout for its holder.
    fn lock_within(
        &self,
        lock: &File,
        try_lock: fn(&File) -> Result<(), TryLockError>,
    ) -> Result<()> {
        let deadline = Instant::now() + self.lock_timeout;
        loop {
            match try_lock(lock) {
                Ok(()) => return Ok(()),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(LOCK_RETRY_INTERVAL);
                }
                Err(TryLockError::WouldBlock) => return Err(CacheLockTimeout.into()),
                Err(TryLockError::Error(error)) => {
                    return Err(error).context("cannot lock the index cache");
                }
            }
        }
    }

    /// Deletes and creates the database again unless another process already did since
    /// `observed` was read: the exclusive lock serializes every recovery, and the epoch shows
    /// whether the damaged file this process diagnosed is still the one at the path. The new
    /// schema is created before the lock is released, so no recovery can delete it half made.
    fn recover(&self, observed: u64) -> Result<Connection> {
        let mut lock = self.lock_file()?;
        self.lock_within(&lock, File::try_lock)?;
        let current = read_epoch(&lock)?;
        if current == observed {
            self.reset()?;
            write_epoch(&mut lock, current.wrapping_add(1))?;
        }
        self.try_open()
    }

    fn try_open(&self) -> Result<Connection> {
        create_private_directory(&self.directory)?;
        let path = self.database_path();
        // Created before SQLite opens it, so the file is never readable by other users.
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .context("cannot create the index cache database")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let connection = Connection::open(&path).context("cannot open the index cache database")?;
        connection.busy_timeout(self.busy_timeout)?;
        // Durable enough for derived data: a power loss can only lose recent writes.
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        // Switching a new database to the write-ahead log can report busy without waiting
        // while another process creates it.
        let deadline = Instant::now() + self.busy_timeout;
        loop {
            match initialize_schema(&connection) {
                Err(error) if is_busy(&error) && Instant::now() < deadline => {
                    thread::sleep(LOCK_RETRY_INTERVAL);
                }
                result => break result?,
            }
        }
        Ok(connection)
    }

    /// Deletes the database and its journals; every entry is derived data. Only
    /// [`Self::recover`] calls it, under the exclusive recovery lock. The database goes last:
    /// until it is gone no process can create a new one whose journal this would delete.
    fn reset(&self) -> Result<()> {
        for suffix in ["-journal", "-wal", "-shm", ""] {
            let mut file = self.database_path().into_os_string();
            file.push(suffix);
            match fs::remove_file(PathBuf::from(file)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("cannot delete the damaged index cache"),
            }
        }
        Ok(())
    }
}

fn read_epoch(mut lock: &File) -> Result<u64> {
    let mut text = String::new();
    lock.read_to_string(&mut text)
        .context("cannot read the index cache lock")?;
    // An empty or unreadable epoch is the initial one: a recovery always rewrites it.
    Ok(text.trim().parse().unwrap_or(0))
}

fn write_epoch(lock: &mut File, epoch: u64) -> Result<()> {
    use std::io::{Seek, SeekFrom};

    lock.set_len(0)?;
    lock.seek(SeekFrom::Start(0))?;
    lock.write_all(epoch.to_string().as_bytes())?;
    lock.sync_data()
        .context("cannot record the index cache recovery")
}

/// The entries one write changes, besides adding its new records.
#[derive(Debug, Default)]
struct PendingChanges<'a> {
    /// The classpath manifest, when it differs from the stored one.
    classpath: Option<(&'a str, &'a [u8])>,
    records: bool,
    /// Kind and key of every reused entry whose recorded use is due for an update.
    touched: Vec<(&'static str, &'a str)>,
}

impl PendingChanges<'_> {
    fn is_empty(&self) -> bool {
        self.classpath.is_none() && !self.records && self.touched.is_empty()
    }
}

/// A use recorded at or before this time is due for an update.
fn stale_before(now: i64) -> i64 {
    now.saturating_sub(TOUCH_INTERVAL_MS)
}

/// Read access to stored entries through one open connection.
pub struct CacheReader {
    /// `None` when the cache was busy or locked while it was opened.
    connection: Option<Connection>,
    tool: String,
    contended: Cell<bool>,
}

impl CacheReader {
    /// The stored classpath manifest payload of one project context, if any.
    pub fn load_classpath(&self, context: &str) -> Option<Vec<u8>> {
        self.load(CLASSPATH_KIND, context)
    }

    /// Whether another process kept the cache busy or locked. Every later lookup then finds
    /// nothing without waiting again, and the request must not write to the cache.
    pub fn skips_persistence(&self) -> bool {
        self.contended.get()
    }

    fn load(&self, kind: &str, key: &str) -> Option<Vec<u8>> {
        if self.contended.get() {
            return None;
        }
        self.connection
            .as_ref()?
            .query_row(
                "SELECT payload FROM records JOIN payloads USING (id)
                 WHERE kind = ?1 AND key = ?2 AND tool_version = ?3",
                params![kind, key, self.tool],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
            .unwrap_or_else(|error| {
                let error = anyhow::Error::from(error);
                if is_busy(&error) {
                    self.contended.set(true);
                    log_persistence_skip(&error);
                } else {
                    tracing::warn!(
                        error_kind = %crate::log_safety::error_category(&error),
                        "index cache lookup failed; treating it as a miss"
                    );
                }
                None
            })
    }
}

impl PersistedRecords for CacheReader {
    fn load(&self, path: &Path) -> Option<Vec<u8>> {
        CacheReader::load(self, RECORD_KIND, path.to_str()?)
    }
}

/// The recovery lock stayed held by another process for the whole bounded wait.
#[derive(Debug)]
pub(crate) struct CacheLockTimeout;

impl std::fmt::Display for CacheLockTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("timed out waiting for the index cache lock")
    }
}

impl std::error::Error for CacheLockTimeout {}

fn is_busy(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| matches!(code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
    })
}

/// Whether `error` only says that another process is using the cache.
pub(crate) fn is_contended(error: &anyhow::Error) -> bool {
    error.is::<CacheLockTimeout>() || is_busy(error)
}

/// The one warning of a request that leaves a busy or locked cache alone.
pub(crate) fn log_persistence_skip(error: &anyhow::Error) {
    tracing::warn!(
        error_kind = %crate::log_safety::error_category(error),
        "index cache is in use by another process; skipping persistence"
    );
}

/// A database that exists but was written in another format.
#[derive(Debug)]
struct IncompatibleCache(String);

impl std::fmt::Display for IncompatibleCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "index cache has incompatible format {}", self.0)
    }
}

impl std::error::Error for IncompatibleCache {}

fn is_damaged(error: &anyhow::Error) -> bool {
    error.is::<IncompatibleCache>()
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code)
                .is_some_and(|code| {
                    matches!(code, ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
                })
        })
}

fn initialize_schema(connection: &Connection) -> Result<()> {
    let format = INDEX_CACHE_FORMAT.to_string();
    let stored = connection
        .query_row("SELECT value FROM meta WHERE name = 'format'", [], |row| {
            row.get::<_, String>(0)
        })
        .optional();
    match stored {
        Ok(Some(value)) if value == format => Ok(()),
        Ok(Some(value)) => Err(IncompatibleCache(value).into()),
        Ok(None) => Err(IncompatibleCache("marker missing".to_owned()).into()),
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.starts_with("no such table") =>
        {
            create_schema(connection, &format)
        }
        Err(error) => Err(error.into()),
    }
}

fn create_schema(connection: &Connection, format: &str) -> Result<()> {
    // auto_vacuum must be chosen before anything is written, including the journal mode.
    connection.execute_batch(
        "PRAGMA auto_vacuum = INCREMENTAL;
         PRAGMA journal_mode = WAL;
         BEGIN IMMEDIATE;",
    )?;
    let created = connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS records (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 kind TEXT NOT NULL,
                 key TEXT NOT NULL,
                 tool_version TEXT NOT NULL,
                 bytes INTEGER NOT NULL,
                 last_used INTEGER NOT NULL,
                 created INTEGER NOT NULL,
                 UNIQUE (kind, key, tool_version)
             );
             CREATE INDEX IF NOT EXISTS records_by_use ON records (last_used);
             CREATE TABLE IF NOT EXISTS payloads (id INTEGER PRIMARY KEY, payload BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS orphans (id INTEGER PRIMARY KEY);
             CREATE TRIGGER IF NOT EXISTS records_orphan AFTER DELETE ON records
             BEGIN
                 INSERT OR IGNORE INTO orphans (id) VALUES (old.id);
             END;",
        )
        .and_then(|()| {
            connection.execute(
                "INSERT OR IGNORE INTO meta (name, value) VALUES ('format', ?1)",
                params![format],
            )
        })
        .and_then(|_| connection.execute_batch("COMMIT;"));
    if let Err(error) = created {
        let _ = connection.execute_batch("ROLLBACK;");
        return Err(error.into());
    }
    // A concurrent process may have created the schema first.
    initialize_schema(connection)
}

fn entry_bytes(key: &str, payload: &[u8]) -> i64 {
    i64::try_from(key.len() + payload.len()).unwrap_or(i64::MAX)
}

/// Deletes the least recently used entries, oldest first, until the cache fits `max_bytes`.
/// Only the metadata is read and deleted; [`tidy`] frees the payloads.
fn evict_to_budget(connection: &Connection, max_bytes: u64) -> Result<()> {
    let limit = i64::try_from(max_bytes).unwrap_or(i64::MAX);
    let mut excess = total_bytes(connection)?.saturating_sub(limit);
    if excess <= 0 {
        return Ok(());
    }
    let mut victims = Vec::new();
    {
        let mut oldest =
            connection.prepare("SELECT id, bytes FROM records ORDER BY last_used, id")?;
        let mut rows = oldest.query([])?;
        while excess > 0
            && let Some(row) = rows.next()?
        {
            victims.push(row.get::<_, i64>(0)?);
            excess -= row.get::<_, i64>(1)?;
        }
    }
    let mut delete = connection.prepare("DELETE FROM records WHERE id = ?1")?;
    for id in &victims {
        delete.execute(params![id])?;
    }
    Ok(())
}

fn total_bytes(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row("SELECT COALESCE(SUM(bytes), 0) FROM records", [], |row| {
        row.get(0)
    })
}

/// Best-effort cleanup after a committed write: frees the payloads of deleted entries, then,
/// when pages were freed or `replaced` says so, returns free pages to the file system. It
/// never waits for another process and its failure is only logged; a later write picks up
/// what is left. `connection` must not be used for anything that may wait afterwards.
fn tidy(connection: &mut Connection, replaced: bool) {
    let tidied = connection.busy_timeout(Duration::ZERO).and_then(|()| {
        if reclaim_payloads(connection)? || replaced {
            compact(connection)?;
        }
        Ok(())
    });
    if let Err(error) = tidied {
        tracing::debug!(
            error_kind = %crate::log_safety::error_category(&error.into()),
            "index cache cleanup skipped"
        );
    }
}

/// Deletes the queued payloads, one short transaction per [`RECLAIM_BATCH`], and returns
/// whether there were any. Ids are never reused, so a queued payload has no entry.
fn reclaim_payloads(connection: &mut Connection) -> rusqlite::Result<bool> {
    let mut reclaimed = false;
    while connection
        .prepare_cached("SELECT 1 FROM orphans")?
        .exists([])?
    {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "DELETE FROM payloads WHERE id IN (SELECT id FROM orphans ORDER BY id LIMIT ?1)",
            params![RECLAIM_BATCH],
        )?;
        transaction.execute(
            "DELETE FROM orphans WHERE id IN (SELECT id FROM orphans ORDER BY id LIMIT ?1)",
            params![RECLAIM_BATCH],
        )?;
        transaction.commit()?;
        reclaimed = true;
    }
    Ok(reclaimed)
}

/// Returns at most [`VACUUM_PAGES`] free pages to the file system.
fn compact(connection: &Connection) -> rusqlite::Result<()> {
    let mut statement =
        connection.prepare(&format!("PRAGMA incremental_vacuum({VACUUM_PAGES})"))?;
    // Each step frees one page.
    let mut pages = statement.query([])?;
    while pages.next()?.is_some() {}
    Ok(())
}

fn create_private_directory(directory: &Path) -> Result<()> {
    fs::create_dir_all(directory).context("cannot create the index cache directory")?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
        .context("cannot make the index cache directory private")
}

/// The Maven-selected classpath of one project context and the stamps it depends on.
#[derive(Debug, Serialize, Deserialize)]
pub struct ClasspathManifest {
    context: String,
    project: ProjectFingerprint,
    inputs: ResolutionInputs,
    classpath: Vec<PathBuf>,
}

impl ClasspathManifest {
    /// `None` when a stamp is too recent to prove that a later change would be visible.
    pub fn settled(
        context: &str,
        project: &ProjectFingerprint,
        inputs: ResolutionInputs,
        classpath: Vec<PathBuf>,
    ) -> Option<Self> {
        (project.is_settled() && inputs.is_settled()).then(|| Self {
            context: context.to_owned(),
            project: project.clone(),
            inputs,
            classpath,
        })
    }

    /// The classpath and the inputs it was resolved from, when the manifest belongs to
    /// `context`, the project fingerprint is unchanged, no classpath input (including a
    /// variable a model POM outside the reactor references) changed, and every classpath
    /// entry still exists.
    pub fn reusable_classpath(
        self,
        context: &str,
        project: &ProjectFingerprint,
        environment: &ChildEnvironment,
    ) -> Option<(Vec<PathBuf>, ResolutionInputs)> {
        (self.context == context
            && self.project == *project
            && self.inputs.is_current(environment)
            && self.classpath.iter().all(|path| path.exists()))
        .then_some((self.classpath, self.inputs))
    }
}

/// Every input of one classpath resolution that the classpath context does not cover: the
/// stamps of the files outside the reactor, and the variables the POMs Maven's model
/// building read reference. A parent, imported BOM or dependency POM outside the reactor
/// is known only after the resolution, so its `${env.NAME}` references cannot be part of
/// the context key; they are stored here by name, and their values only as a digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionInputs {
    stamps: ProjectFingerprint,
    model_references: BTreeSet<String>,
    model_environment: u64,
}

impl ResolutionInputs {
    fn new(
        stamps: ProjectFingerprint,
        model_references: BTreeSet<String>,
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Self {
        let model_environment = referenced_digest(variables, &model_references);
        Self {
            stamps,
            model_references,
            model_environment,
        }
    }

    /// Whether every stamp and every referenced variable of the Maven child is unchanged.
    pub fn is_current(&self, environment: &ChildEnvironment) -> bool {
        self.stamps.is_current() && self.matches_environment(environment.variables())
    }

    /// Whether the referenced variables among `variables` have the recorded names and values.
    fn matches_environment(
        &self,
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> bool {
        referenced_digest(variables, &self.model_references) == self.model_environment
    }

    /// See [`ProjectFingerprint::is_settled`].
    fn is_settled(&self) -> bool {
        self.stamps.is_settled()
    }

    /// See [`ProjectFingerprint::was_settled_at`].
    pub fn was_settled_at(&self, moment: SystemTime) -> bool {
        self.stamps.was_settled_at(moment)
    }
}

#[derive(Serialize)]
struct ClasspathContext<'a> {
    format: u32,
    project_root: &'a Path,
    classpath_scope: &'a str,
    maven_executable: Option<&'a Path>,
    execution_repository: Option<&'a Path>,
    network_enabled: bool,
    java: String,
    /// FNV-1a digest of the Maven child's variables that can change its resolution (see
    /// `maven_environment`), so their values (possibly credentials) are never written to the
    /// cache.
    environment: String,
}

/// What one classpath context is derived from besides the configuration.
pub struct ContextSources<'a> {
    pub root: &'a Path,
    pub config: &'a Config,
    /// Every reactor POM; their `${env.NAME}` references take part.
    pub reactor_poms: &'a [PathBuf],
    /// Directories of the Maven installation (global `conf`, `lib/ext`).
    pub installation: &'a [PathBuf],
}

/// Exact identity of a classpath resolution: project, scope, the configuration that selects
/// Maven, the repository and Java, and every variable of the Maven child it can read. Host-session
/// variables (`CLAUDE_CODE_SESSION_ID`, `PWD`, `SSH_AUTH_SOCK`, ...) are left out, so a host
/// restart reuses the classpath; see `maven_environment` for the selection.
pub fn classpath_context(sources: &ContextSources<'_>) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let referenced = ReferenceFiles::of_project(
        sources.root,
        sources.reactor_poms,
        sources.installation,
        home.as_deref(),
    )
    .referenced_names();
    context_key(
        sources.root,
        sources.config,
        environment_digest(
            sources.config.execution.child_environment.variables(),
            referenced.as_ref(),
        ),
    )
}

/// The key of a classpath context: the project scope of `root`, then the identity JSON.
fn context_key(root: &Path, config: &Config, environment: u64) -> String {
    let execution = &config.execution;
    let java = match &execution.java_environment {
        JavaEnvironment::Inherit => "inherit".to_owned(),
        JavaEnvironment::Jenv { root } => format!("jenv:{}", root.display()),
    };
    let identity = serde_json::to_string(&ClasspathContext {
        format: INDEX_CACHE_FORMAT,
        project_root: root,
        classpath_scope: "test",
        maven_executable: execution.maven_executable.as_deref(),
        execution_repository: execution.execution_repository.as_deref(),
        network_enabled: execution.network_enabled,
        java,
        environment: format!("{environment:016x}"),
    })
    .unwrap_or_default();
    format!("{}{identity}", project_scope(root))
}

/// The key prefix every classpath context of `root` starts with. The JSON string cannot
/// contain a raw line break, so no other root's scope is a prefix of it.
fn project_scope(root: &Path) -> String {
    format!("{}\n", serde_json::to_string(root).unwrap_or_default())
}

/// Files outside the reactor that can change which artifacts Maven selects: user settings,
/// toolchains and extensions, the `mavenrc` files the launcher sources, the jenv version
/// files that select Java, and the POM beside every repository artifact.
pub fn classpath_inputs(
    root: &Path,
    config: &Config,
    classpath: &[PathBuf],
    repository_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from("/etc/mavenrc")];
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        paths.push(home.join(".m2/settings.xml"));
        paths.push(home.join(".m2/toolchains.xml"));
        paths.push(home.join(".m2/extensions.xml"));
        paths.push(home.join(".mavenrc"));
    }
    if let JavaEnvironment::Jenv { root: jenv_root } = &config.execution.java_environment {
        paths.push(jenv_root.join("version"));
        paths.extend(
            root.ancestors()
                .map(|directory| directory.join(".java-version")),
        );
    }
    paths.extend(repository_poms(classpath, repository_root));
    paths.sort();
    paths.dedup();
    paths
}

fn repository_poms(classpath: &[PathBuf], repository_root: Option<&Path>) -> Vec<PathBuf> {
    let Some(repository_root) = repository_root else {
        return Vec::new();
    };
    classpath
        .iter()
        .filter(|path| {
            crate::index::repository_root::canonicalize_lenient(path).starts_with(repository_root)
        })
        .filter_map(|path| sibling_pom(path))
        .collect()
}

/// What one Maven classpath resolution read besides the reactor model.
pub struct ResolutionSources<'a> {
    pub root: &'a Path,
    pub config: &'a Config,
    pub classpath: &'a [PathBuf],
    pub repository_root: Option<&'a Path>,
    /// Every reactor POM; their relative parents and imports are followed.
    pub reactor_poms: &'a [PathBuf],
    /// Directories of the Maven installation (global `conf`, `lib/ext`).
    pub installation: &'a [PathBuf],
}

/// Every input of one classpath resolution: the stamps of [`classpath_inputs`], of the Maven
/// installation's configuration, and of the parent and imported BOM POMs of the reactor and
/// of every repository artifact, transitively, plus the variables those POMs reference with
/// their current values. `None` when a parent or import cannot be identified, so the
/// classpath must not be persisted.
pub fn resolution_inputs(sources: &ResolutionSources<'_>) -> Option<ResolutionInputs> {
    let model = model_inputs::model_inputs(
        sources.reactor_poms,
        &repository_poms(sources.classpath, sources.repository_root),
        sources.repository_root,
    )?;
    let stamps = ProjectFingerprint::capture_trees(
        classpath_inputs(
            sources.root,
            sources.config,
            sources.classpath,
            sources.repository_root,
        )
        .into_iter()
        .chain(sources.installation.iter().cloned())
        .chain(model.paths),
    );
    Some(ResolutionInputs::new(
        stamps,
        model.env_references,
        sources.config.execution.child_environment.variables(),
    ))
}

/// `<artifactId>-<version>.pom` in the directory of a repository artifact file.
fn sibling_pom(artifact: &Path) -> Option<PathBuf> {
    let version_directory = artifact.parent()?;
    let version = version_directory.file_name()?.to_str()?;
    let artifact_id = version_directory.parent()?.file_name()?.to_str()?;
    Some(version_directory.join(format!("{artifact_id}-{version}.pom")))
}

pub(crate) const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// FNV-1a over `bytes` followed by a separator, so adjacent values cannot shift into each
/// other.
pub(crate) fn fnv1a(hash: u64, bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .chain(std::iter::once(&0xff))
        .fold(hash, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
        })
}

#[cfg(test)]
#[path = "../tests/unit/index_cache.rs"]
mod tests;
