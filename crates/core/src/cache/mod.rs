//! Thumbnail cache — SQLite + in-memory LRU fallback

use std::path::{Path, PathBuf};
use std::sync::Arc;
use parking_lot::RwLock;
use rusqlite::{params, Connection, OpenFlags};
use anyhow::Result;
use tracing::info;

#[derive(Debug, Clone)]
pub struct ThumbCacheConfig {
    pub max_entries: usize,
    pub db_path: PathBuf,
    pub thumb_size: (u32, u32),
    pub jpeg_quality: u8,
}

impl Default for ThumbCacheConfig {
    fn default() -> Self {
        let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
        let db_path = base.join("ApertureNeo").join("thumbs").join("cache.db");
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        Self {
            max_entries: 2000,
            db_path,
            thumb_size: (200, 200),
            jpeg_quality: 85,
        }
    }
}

pub struct ThumbCache {
    conn: Arc<RwLock<Connection>>,
    mem_cache: Arc<RwLock<lru::LruCache<String, Vec<u8>>>>,
    config: ThumbCacheConfig,
}

impl ThumbCache {
    pub fn new(config: ThumbCacheConfig) -> Result<Self> {
        if let Some(parent) = config.db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&config.db_path, flags)?;
        Self::from_connection(conn, config)
    }

    /// A cache that lives only in memory — the last-resort fallback when no
    /// writable location exists. Thumbnails still work for the session; they
    /// simply aren't reused on the next launch.
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, ThumbCacheConfig::default())
    }

    fn from_connection(conn: Connection, config: ThumbCacheConfig) -> Result<Self> {
        // Without a busy timeout the very next statement fails with
        // SQLITE_BUSY when a second instance of the app (or an Explorer
        // preview) already holds the DB — and that used to abort startup.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // WAL and the other pragmas are optimizations, not requirements:
        // a failure here must not stop the app from starting. (An in-memory
        // DB rejects WAL outright, which is expected and harmless.)
        if let Err(e) = conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA cache_size = -4096;
             PRAGMA temp_store = MEMORY;",
        ) {
            tracing::warn!("thumbnail DB pragmas failed (continuing): {e}");
        }
        conn.execute(
            "CREATE TABLE IF NOT EXISTS thumbnails (
                path TEXT PRIMARY KEY,
                mtime INTEGER NOT NULL,
                data BLOB NOT NULL,
                width INTEGER NOT NULL,
                height INTEGER NOT NULL,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
            );",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_created_at ON thumbnails(created_at);",
            [],
        )?;
        let cap = std::num::NonZeroUsize::new(config.max_entries.min(500))
            .unwrap_or_else(|| std::num::NonZeroUsize::new(500).unwrap());
        let mem_cache = Arc::new(RwLock::new(lru::LruCache::new(cap)));
        Ok(Self { conn: Arc::new(RwLock::new(conn)), mem_cache, config })
    }

    pub fn get(&self, path: &Path, mtime: u64) -> Option<Vec<u8>> {
        let key = path.to_string_lossy().to_string();
        let from_mem = {
            let mut cache = self.mem_cache.write();
            // `get`, not `peek`: `peek` doesn't refresh the LRU position, so
            // the "LRU" degraded to FIFO and a hot entry could be evicted.
            cache.get(&key).cloned()
        };
        if let Some(data) = from_mem {
            return Some(data);
        }
        let conn = self.conn.read();
        let mut stmt = conn.prepare("SELECT data FROM thumbnails WHERE path = ?1 AND mtime = ?2").ok()?;
        let data: Option<Vec<u8>> = stmt.query_row(params![&key, mtime as i64], |row| row.get(0)).ok();
        if let Some(ref d) = data {
            self.mem_cache.write().put(key, d.clone());
        }
        data
    }

    pub fn put(&self, path: &Path, mtime: u64, data: &[u8], w: u32, h: u32) -> Result<()> {
        let key = path.to_string_lossy().to_string();
        // DB first: writing the memory cache before the durable write meant a
        // failed insert left the cache serving data that isn't in the DB.
        let conn = self.conn.read();
        conn.execute(
            "INSERT OR REPLACE INTO thumbnails (path, mtime, data, width, height, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, strftime('%s','now'))",
            params![&key, mtime as i64, data, w as i32, h as i32],
        )?;
        drop(conn);
        {
            let mut cache = self.mem_cache.write();
            cache.put(key, data.to_vec());
        }
        self.maybe_evict()
    }

    fn maybe_evict(&self) -> Result<()> {
        let conn = self.conn.read();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM thumbnails", [], |r| r.get(0))?;
        if count > self.config.max_entries as i64 {
            let to_delete = count - self.config.max_entries as i64 + 100;
            conn.execute(
                "DELETE FROM thumbnails WHERE path IN (
                    SELECT path FROM thumbnails ORDER BY created_at ASC LIMIT ?1
                )",
                params![to_delete],
            )?;
            info!("Evicted {} old thumbnails", to_delete);
        }
        Ok(())
    }
}