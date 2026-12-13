use crate::db::error as db;
use crate::{meta::Identity, roots::Roots};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};
#[derive(Serialize)]
pub struct Recovery {
    pub id: String,
    pub root: String,
    pub source: String,
    pub target_root: String,
    pub target: String,
}
struct Record {
    recovery: Recovery,
    root_path: PathBuf,
}
pub struct Transfers {
    db: Mutex<Connection>,
    operation: Mutex<()>,
}
impl Transfers {
    pub fn open(path: &Path) -> io::Result<Self> {
        let conn = crate::db::open(path)?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS moves(id TEXT PRIMARY KEY,root TEXT NOT NULL,root_path TEXT NOT NULL,source TEXT NOT NULL,target_root TEXT NOT NULL,target TEXT NOT NULL);").map_err(db)?;
        Ok(Self {
            db: Mutex::new(conn),
            operation: Mutex::new(()),
        })
    }
    fn rows(conn: &Connection) -> io::Result<Vec<Record>> {
        let mut st = conn
            .prepare("SELECT id,root,root_path,source,target_root,target FROM moves")
            .map_err(db)?;
        let rows = st
            .query_map([], |r| {
                Ok(Record {
                    recovery: Recovery {
                        id: r.get(0)?,
                        root: r.get(1)?,
                        source: r.get(3)?,
                        target_root: r.get(4)?,
                        target: r.get(5)?,
                    },
                    root_path: PathBuf::from(r.get::<_, String>(2)?),
                })
            })
            .map_err(db)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db)
    }
    fn journal(&self) -> io::Result<std::sync::MutexGuard<'_, Connection>> {
        self.db
            .lock()
            .map_err(|_| io::Error::other("transfer lock"))
    }
    fn forget(&self, id: &str) -> io::Result<()> {
        self.journal()?
            .execute("DELETE FROM moves WHERE id=?1", [id])
            .map_err(db)?;
        Ok(())
    }
    pub fn recover(&self, roots: &Roots) -> io::Result<Vec<Recovery>> {
        let _operation = self
            .operation
            .lock()
            .map_err(|_| io::Error::other("transfer operation lock"))?;
        let rows = {
            let conn = self.journal()?;
            Self::rows(&conn)?
        };
        let mut pending = Vec::new();
        for rec in rows {
            let r = &rec.recovery;
            let result = roots
                .get_bound(&r.root, &rec.root_path, true)
                .and_then(|s| s.restore_move(&r.source, &r.id));
            if result.is_ok() {
                self.forget(&r.id)?;
            } else {
                pending.push(rec.recovery);
            }
        }
        Ok(pending)
    }
    // Root removal must not race the creation of a cross-filesystem journal.
    // Fail immediately rather than waiting behind a potentially large transfer.
    pub fn with_root_change<T>(
        &self,
        f: impl FnOnce() -> Result<T, crate::ApiError>,
    ) -> Result<T, crate::ApiError> {
        let _operation = self.operation.try_lock().map_err(|e| match e {
            std::sync::TryLockError::WouldBlock => (
                axum::http::StatusCode::CONFLICT,
                "move or recovery in progress",
            ),
            std::sync::TryLockError::Poisoned(_) => (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "transfer operation lock",
            ),
        })?;
        f()
    }
    pub fn pending(&self) -> io::Result<Vec<Recovery>> {
        let conn = self
            .db
            .lock()
            .map_err(|_| io::Error::other("transfer lock"))?;
        Ok(Self::rows(&conn)?.into_iter().map(|r| r.recovery).collect())
    }
    pub fn execute(
        &self,
        roots: &Roots,
        who: &Identity,
        root: &str,
        source: &str,
        target_root: &str,
        target: &str,
    ) -> io::Result<()> {
        let root = if root.is_empty() { "local" } else { root };
        let target_root = if target_root.is_empty() {
            "local"
        } else {
            target_root
        };
        let src = roots.get_for(who, root, true)?;
        let dst = roots.get_for(who, target_root, true)?;
        match src.move_between(source, &dst, target) {
            Ok(()) => return Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
            Err(e) => return Err(e),
        }
        self.cross(roots, who, root, source, target_root, target)
    }
    fn cross(
        &self,
        roots: &Roots,
        who: &Identity,
        root: &str,
        source: &str,
        target_root: &str,
        target: &str,
    ) -> io::Result<()> {
        let _operation = self
            .operation
            .lock()
            .map_err(|_| io::Error::other("transfer operation lock"))?;
        // Re-resolve after the operation lock, so a removed/rebound root cannot
        // enter a new recovery journal using an obsolete Store.
        let (config, src) = roots.get_for_config(who, root, true)?;
        let dst = roots.get_for(who, target_root, true)?;
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random unavailable"))?;
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.journal()?
            .execute(
                "INSERT INTO moves VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    id,
                    config.id,
                    config.path.to_str().ok_or(io::ErrorKind::InvalidInput)?,
                    source,
                    target_root,
                    target
                ],
            )
            .map_err(db)?;
        if let Err(e) = src.quarantine_move(source, &id) {
            self.forget(&id)?;
            return Err(e);
        }
        let result = src.copy_quarantined(source, &id, &dst, target);
        if let Err(e) = result {
            if src.restore_move(source, &id).is_ok() {
                self.forget(&id)?;
            }
            return Err(e);
        }
        if let Err(e) = src.remove_quarantine(source, &id) {
            // Destination was published and verified. Never remove it on uncertainty.
            if src.restore_move(source, &id).is_ok() {
                self.forget(&id)?;
            }
            return Err(e);
        }
        self.forget(&id)?;
        Ok(())
    }
}
