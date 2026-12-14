use rusqlite::Connection;
use std::{
    io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}
pub fn open(path: &Path) -> io::Result<Connection> {
    let db = Connection::open(path).map_err(error)?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")
        .map_err(error)?;
    Ok(db)
}
// All schema changes run in a single transaction before opening module connections.
// Reconcile the legacy shape even when an older executable rewrote user_version.
pub fn migrate(path: &Path) -> io::Result<()> {
    let mut db = open(path)?;
    let tx = db.transaction().map_err(error)?;
    tx.execute_batch("
CREATE TABLE IF NOT EXISTS users(name TEXT PRIMARY KEY,hash TEXT NOT NULL,grants TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS favorites(owner TEXT NOT NULL,root TEXT NOT NULL,path TEXT NOT NULL,PRIMARY KEY(owner,root,path));
CREATE TABLE IF NOT EXISTS shares(id TEXT PRIMARY KEY,owner TEXT NOT NULL,root TEXT NOT NULL,root_path TEXT NOT NULL,path TEXT NOT NULL,file_id TEXT NOT NULL,expires INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS feature_flags(name TEXT PRIMARY KEY,enabled INTEGER NOT NULL CHECK(enabled IN (0,1)));
INSERT OR IGNORE INTO feature_flags VALUES('sharing',1);
CREATE TABLE IF NOT EXISTS moves(id TEXT PRIMARY KEY,root TEXT NOT NULL,root_path TEXT NOT NULL,source TEXT NOT NULL,target_root TEXT NOT NULL,target TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS resumable(id TEXT PRIMARY KEY,owner TEXT NOT NULL,root TEXT NOT NULL,root_path TEXT NOT NULL,path TEXT NOT NULL,total INTEGER NOT NULL,tag TEXT NOT NULL,identity TEXT NOT NULL,done INTEGER NOT NULL DEFAULT 0);
").map_err(error)?;
    let has_timestamp: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('resumable') WHERE name='completed_at')",
            [],
            |r| r.get(0),
        )
        .map_err(error)?;
    if !has_timestamp {
        tx.execute_batch("ALTER TABLE resumable ADD COLUMN completed_at INTEGER;")
            .map_err(error)?;
    }
    tx.execute(
        "UPDATE resumable SET completed_at=?1 WHERE done=1 AND completed_at IS NULL",
        [now()],
    )
    .map_err(error)?;
    tx.execute_batch("CREATE INDEX IF NOT EXISTS resumable_owner_pending ON resumable(owner,root,root_path,path) WHERE done=0;
CREATE INDEX IF NOT EXISTS resumable_completed_at ON resumable(completed_at) WHERE done=1;").map_err(error)?;
    let version: u32 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(error)?;
    if version < 2 {
        tx.pragma_update(None, "user_version", 2).map_err(error)?;
    }
    tx.commit().map_err(error)
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
