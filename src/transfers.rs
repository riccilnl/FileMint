use crate::{files::Store, meta::Identity, roots::Roots};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
fn db(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}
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
}
impl Transfers {
    pub fn open(path: &Path) -> io::Result<Self> {
        let conn = Connection::open(path).map_err(db)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; CREATE TABLE IF NOT EXISTS moves(id TEXT PRIMARY KEY,root TEXT NOT NULL,root_path TEXT NOT NULL,source TEXT NOT NULL,target_root TEXT NOT NULL,target TEXT NOT NULL);").map_err(db)?;
        Ok(Self {
            db: Mutex::new(conn),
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
    pub fn recover(&self, roots: &Roots) -> io::Result<Vec<Recovery>> {
        let conn = self
            .db
            .lock()
            .map_err(|_| io::Error::other("transfer lock"))?;
        let mut pending = Vec::new();
        for rec in Self::rows(&conn)? {
            let r = &rec.recovery;
            let result = if roots
                .configs()
                .iter()
                .any(|x| x.id == r.root && x.path == rec.root_path)
            {
                roots
                    .get(&r.root, true)
                    .and_then(|s| s.restore_move(&r.source, &r.id))
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            };
            if result.is_ok() {
                conn.execute("DELETE FROM moves WHERE id=?1", [&r.id])
                    .map_err(db)?;
            } else {
                pending.push(rec.recovery);
            }
        }
        Ok(pending)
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
        self.cross(roots, root, source, target_root, target, src, dst)
    }
    #[allow(clippy::too_many_arguments)]
    fn cross(
        &self,
        roots: &Roots,
        root: &str,
        source: &str,
        target_root: &str,
        target: &str,
        src: Arc<Store>,
        dst: Arc<Store>,
    ) -> io::Result<()> {
        let conn = self
            .db
            .lock()
            .map_err(|_| io::Error::other("transfer lock"))?;
        let config = roots
            .configs()
            .into_iter()
            .find(|r| r.id == root)
            .ok_or(io::ErrorKind::NotFound)?;
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random unavailable"))?;
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        conn.execute(
            "INSERT INTO moves VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                id,
                root,
                config.path.to_str().ok_or(io::ErrorKind::InvalidInput)?,
                source,
                target_root,
                target
            ],
        )
        .map_err(db)?;
        if let Err(e) = src.quarantine_move(source, &id) {
            conn.execute("DELETE FROM moves WHERE id=?1", [&id])
                .map_err(db)?;
            return Err(e);
        }
        let result = src.copy_quarantined(source, &id, &dst, target);
        if let Err(e) = result {
            if src.restore_move(source, &id).is_ok() {
                conn.execute("DELETE FROM moves WHERE id=?1", [&id])
                    .map_err(db)?;
            }
            return Err(e);
        }
        if let Err(e) = src.remove_quarantine(source, &id) {
            // Destination was published and verified. Never remove it on uncertainty.
            if src.restore_move(source, &id).is_ok() {
                conn.execute("DELETE FROM moves WHERE id=?1", [&id])
                    .map_err(db)?;
            }
            return Err(e);
        }
        conn.execute("DELETE FROM moves WHERE id=?1", [&id])
            .map_err(db)?;
        Ok(())
    }
}
