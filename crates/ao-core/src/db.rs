use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type Db = Arc<Mutex<Connection>>;

const SCHEMA_V1: &str = r#"
CREATE TABLE blobs(
  id TEXT PRIMARY KEY, created INTEGER NOT NULL, kind TEXT NOT NULL,
  bytes INTEGER NOT NULL, content TEXT NOT NULL);
CREATE INDEX blobs_created ON blobs(created);

CREATE TABLE commands(
  id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, project TEXT NOT NULL, cmd TEXT NOT NULL,
  exit_code INTEGER NOT NULL, raw_bytes INTEGER NOT NULL, out_bytes INTEGER NOT NULL,
  filter TEXT, dur_ms INTEGER NOT NULL);
CREATE INDEX commands_ts ON commands(ts);

CREATE TABLE requests(
  id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, project TEXT, model_in TEXT, model_out TEXT,
  provider TEXT, status INTEGER, input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0, cache_read INTEGER NOT NULL DEFAULT 0,
  cache_write INTEGER NOT NULL DEFAULT 0, saved_est INTEGER NOT NULL DEFAULT 0,
  added_est INTEGER NOT NULL DEFAULT 0, cost_usd REAL, baseline_usd REAL,
  routed INTEGER NOT NULL DEFAULT 0, stream INTEGER NOT NULL DEFAULT 0);
CREATE INDEX requests_ts ON requests(ts);

CREATE TABLE facts(
  id INTEGER PRIMARY KEY, project TEXT NOT NULL, kind TEXT NOT NULL, key TEXT NOT NULL,
  text TEXT NOT NULL, file TEXT, file_sha TEXT, tree_hash TEXT, exit_code INTEGER,
  created INTEGER NOT NULL, UNIQUE(project, kind, key));
CREATE VIRTUAL TABLE facts_fts USING fts5(text, project UNINDEXED, fid UNINDEXED);

CREATE TABLE files(
  project TEXT NOT NULL, path TEXT NOT NULL, sha TEXT NOT NULL, size INTEGER NOT NULL,
  mtime INTEGER NOT NULL, PRIMARY KEY(project, path));
CREATE TABLE symbols(
  project TEXT NOT NULL, path TEXT NOT NULL, line INTEGER NOT NULL, kind TEXT NOT NULL,
  name TEXT NOT NULL);
CREATE INDEX symbols_name ON symbols(project, name);
CREATE INDEX symbols_path ON symbols(project, path);
"#;

/// v2: dependency graph. Existing indexes are cleared so every file is re-read
/// once and its imports captured.
const SCHEMA_V2: &str = r#"
DELETE FROM files;
DELETE FROM symbols;
CREATE TABLE imports(project TEXT NOT NULL, path TEXT NOT NULL, spec TEXT NOT NULL);
CREATE INDEX imports_path ON imports(project, path);
CREATE TABLE edges(project TEXT NOT NULL, src TEXT NOT NULL, dst TEXT NOT NULL,
  PRIMARY KEY(project, src, dst));
CREATE INDEX edges_dst ON edges(project, dst);
"#;

/// v3: separate first-time savings from re-sent ones, and price them.
const SCHEMA_V3: &str = r#"
ALTER TABLE requests ADD COLUMN saved_new INTEGER NOT NULL DEFAULT 0;
ALTER TABLE requests ADD COLUMN edits_saved_usd REAL;
"#;

const LATEST: i64 = 3;
const BUSY: Duration = Duration::from_secs(5);

pub fn open() -> Result<Db> {
    let dir = crate::paths::data_dir();
    crate::paths::ensure_private_dir(&dir)
        .with_context(|| format!("creating data dir {}", dir.display()))?;
    open_at(&crate::paths::db_path())
}

/// [`open_spill`], or read-only access to it where even the temp directory is
/// not writable.
pub fn open_spill_for_reading() -> Result<Db> {
    open_spill().or_else(|_| open_read_only(&crate::paths::spill_dir()?.join("ao.db")))
}

/// Like [`open`], but falls back to read-only access when the data directory is
/// not writable, as inside an agent's sandbox.
pub fn open_for_reading() -> Result<Db> {
    open().or_else(|e| open_read_only(&crate::paths::db_path()).map_err(|_| e))
}

fn open_read_only(path: &Path) -> Result<Db> {
    let name = path
        .to_string_lossy()
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    // A WAL database needs its -shm file, which cannot be created here. If no
    // other process has it open, `immutable` reads the file without one.
    let mut last = None;
    for query in ["mode=ro", "immutable=1"] {
        let conn = Connection::open_with_flags(format!("file:{name}?{query}"), flags)?;
        conn.busy_timeout(BUSY)?;
        match conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)) {
            Ok(v) => {
                anyhow::ensure!(v == LATEST, "database schema v{v}, expected v{LATEST}");
                return Ok(Arc::new(Mutex::new(conn)));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or_else(|| anyhow::anyhow!("unreadable"), Into::into))
}

/// Store for output captured while the data directory is read-only. Only stored
/// originals and command statistics belong here: a sandboxed command can write
/// to it, so nothing in it may reach the prompt as project memory.
pub fn open_spill() -> Result<Db> {
    open_at(&crate::paths::spill_dir()?.join("ao.db"))
}

pub fn open_at(path: &Path) -> Result<Db> {
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    #[cfg(unix)]
    if path.exists() && path.to_str() != Some(":memory:") {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    conn.busy_timeout(BUSY)?;
    // Switching to WAL can report "locked" at once, ignoring busy_timeout, when
    // several processes (hook, proxy, `ao run`) open a new database together.
    let deadline = Instant::now() + BUSY;
    while let Err(e) = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
        let locked = matches!(
            e.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        );
        if !locked || Instant::now() > deadline {
            return Err(e.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
    migrate(&conn)?;
    Ok(Arc::new(Mutex::new(conn)))
}

fn migrate(conn: &Connection) -> Result<()> {
    let version = || conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
    if version()? == LATEST {
        return Ok(());
    }
    // Take the write lock before looking again: another process may be migrating.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let v = version()?;
    anyhow::ensure!(
        v <= LATEST,
        "database schema v{v} is newer than this build (v{LATEST}); upgrade ao"
    );
    for (ver, sql) in [(1, SCHEMA_V1), (2, SCHEMA_V2), (3, SCHEMA_V3)] {
        if v < ver {
            tx.execute_batch(sql)?;
            tx.execute_batch(&format!("PRAGMA user_version={ver};"))?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Lock helper that survives a poisoned mutex (a panicked writer must not
/// take the whole proxy down).
pub fn lock(db: &Db) -> std::sync::MutexGuard<'_, Connection> {
    db.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_first_open_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ao.db");
        std::thread::scope(|s| {
            let hs: Vec<_> = (0..12)
                .map(|_| s.spawn(|| open_at(&path).map(|_| ())))
                .collect();
            for h in hs {
                h.join().unwrap().unwrap();
            }
        });
    }

    #[test]
    fn old_schema_is_upgraded_and_newer_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ao.db");
        let c = Connection::open(&path).unwrap();
        c.execute_batch(SCHEMA_V1).unwrap();
        c.execute_batch(
            "INSERT INTO requests(ts, saved_est) VALUES (1, 7); PRAGMA user_version=1;",
        )
        .unwrap();
        drop(c);
        let db = open_at(&path).unwrap();
        let row: (i64, i64) = lock(&db)
            .query_row("SELECT saved_est, saved_new FROM requests", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(row, (7, 0));
        lock(&db).execute_batch("PRAGMA user_version=99;").unwrap();
        drop(db);
        assert!(open_at(&path).is_err());
    }

    #[test]
    fn read_only_open_sees_data_and_cannot_write() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("a?b#c%.db");
        let id = {
            let db = open_at(&path).unwrap();
            crate::blobs::put(&db, "t", "hello").unwrap()
        };
        let ro = open_read_only(&path).unwrap();
        assert_eq!(crate::blobs::get(&ro, &id).unwrap().unwrap(), "hello");
        assert!(crate::blobs::put(&ro, "t", "other").is_err());
    }
}
