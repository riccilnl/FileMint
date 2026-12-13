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
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
