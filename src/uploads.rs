use crate::db::{error as db_error, now};
use crate::{files::Store, meta::Identity, roots::Roots};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
const RECEIPT_RETENTION: u64 = 30 * 24 * 3600;
#[derive(Deserialize)]
pub struct Start {
    pub root: String,
    pub path: String,
    pub total: u64,
    pub tag: String,
}
#[derive(Serialize)]
pub struct Progress {
    pub id: String,
    pub offset: u64,
    pub total: u64,
    pub done: bool,
}
struct Row {
    id: String,
    owner: String,
    root: String,
    root_path: PathBuf,
    path: String,
    total: u64,
    tag: String,
    identity: String,
    done: bool,
}
pub struct Uploads {
    db: Mutex<Connection>,
    operation: Mutex<()>,
}
impl Uploads {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut db = crate::db::open(path)?;
        let tx = db.transaction().map_err(db_error)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS resumable(id TEXT PRIMARY KEY,owner TEXT NOT NULL,root TEXT NOT NULL,root_path TEXT NOT NULL,path TEXT NOT NULL,total INTEGER NOT NULL,tag TEXT NOT NULL,identity TEXT NOT NULL,done INTEGER NOT NULL DEFAULT 0);").map_err(db_error)?;
        let has_timestamp: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('resumable') WHERE name='completed_at')",
            [], |r| r.get(0)).map_err(db_error)?;
        if !has_timestamp {
            tx.execute_batch("ALTER TABLE resumable ADD COLUMN completed_at INTEGER;")
                .map_err(db_error)?;
        }
        tx.execute(
            "UPDATE resumable SET completed_at=?1 WHERE done=1 AND completed_at IS NULL",
            [now()],
        )
        .map_err(db_error)?;
        tx.execute_batch("CREATE INDEX IF NOT EXISTS resumable_owner_pending ON resumable(owner,root,root_path,path) WHERE done=0;
CREATE INDEX IF NOT EXISTS resumable_completed_at ON resumable(completed_at) WHERE done=1;").map_err(db_error)?;
        let version: u32 = tx
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(db_error)?;
        if version < 2 {
            tx.pragma_update(None, "user_version", 2)
                .map_err(db_error)?;
        }
        tx.commit().map_err(db_error)?;
        Ok(Self {
            db: Mutex::new(db),
            operation: Mutex::new(()),
        })
    }
    fn journal(&self) -> io::Result<std::sync::MutexGuard<'_, Connection>> {
        self.db.lock().map_err(|_| io::Error::other("upload lock"))
    }
    pub fn prune_completed(&self) -> io::Result<usize> {
        let _operation = self
            .operation
            .lock()
            .map_err(|_| io::Error::other("upload operation lock"))?;
        let conn = self.journal()?;
        // Legacy versions may have finalized a receipt without a timestamp.
        conn.execute(
            "UPDATE resumable SET completed_at=?1 WHERE done=1 AND completed_at IS NULL",
            [now()],
        )
        .map_err(db_error)?;
        conn.execute(
            "DELETE FROM resumable WHERE done=1 AND completed_at<=?1",
            [now().saturating_sub(RECEIPT_RETENTION)],
        )
        .map_err(db_error)
    }
    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
        Ok(Row {
            id: r.get(0)?,
            owner: r.get(1)?,
            root: r.get(2)?,
            root_path: PathBuf::from(r.get::<_, String>(3)?),
            path: r.get(4)?,
            total: r.get(5)?,
            tag: r.get(6)?,
            identity: r.get(7)?,
            done: r.get(8)?,
        })
    }
    fn resolve(row: &Row, who: &Identity, roots: &Roots) -> io::Result<Arc<Store>> {
        if row.owner != who.name {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        roots.get_bound_for(who, &row.root, &row.root_path, true)
    }
    fn progress(&self, row: &Row, store: &Store) -> io::Result<Progress> {
        let (offset, done) = if row.done {
            (row.total, true)
        } else {
            store.resume_status(&row.path, &row.id, &row.identity, row.total)?
        };
        if done && !row.done {
            self.journal()?
                .execute(
                    "UPDATE resumable SET done=1,completed_at=?2 WHERE id=?1",
                    params![row.id, now()],
                )
                .map_err(db_error)?;
        }
        Ok(Progress {
            id: row.id.clone(),
            offset,
            total: row.total,
            done,
        })
    }
    fn load(db: &Connection, id: &str) -> io::Result<Row> {
        db.query_row("SELECT id,owner,root,root_path,path,total,tag,identity,done FROM resumable WHERE id=?1",[id],Self::row).optional().map_err(db_error)?.ok_or(io::ErrorKind::NotFound.into())
    }
    pub fn start(&self, who: &Identity, roots: &Roots, q: Start) -> io::Result<Progress> {
        if q.total == 0
            || q.total > 1024 * 1024 * 1024 * 1024
            || q.tag.is_empty()
            || q.tag.len() > 256
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if q.root.is_empty() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let (root, store) = roots.get_for_config(who, &q.root, true)?;
        let _operation = self
            .operation
            .lock()
            .map_err(|_| io::Error::other("upload operation lock"))?;
        let path = root.path.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let existing=self.journal()?.query_row("SELECT id,owner,root,root_path,path,total,tag,identity,done FROM resumable WHERE owner=?1 AND root=?2 AND root_path=?3 AND path=?4 AND done=0",params![who.name,q.root,path,q.path],Self::row).optional().map_err(db_error)?;
        if let Some(row) = existing {
            if row.total != q.total || row.tag != q.tag {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            return self.progress(&row, &store);
        }
        let count: u64 = self
            .journal()?
            .query_row(
                "SELECT count(*) FROM resumable WHERE owner=?1 AND done=0",
                [&who.name],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if count >= 32 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random unavailable"))?;
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let identity = store.resume_create(&q.path, &id)?;
        let inserted = self.journal().and_then(|db| db.execute("INSERT INTO resumable(id,owner,root,root_path,path,total,tag,identity) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",params![id,who.name,q.root,path,q.path,q.total,q.tag,identity]).map_err(db_error));
        if let Err(e) = inserted {
            let _ = store.resume_cancel(&q.path, &id, &identity);
            return Err(e);
        }
        Ok(Progress {
            id,
            offset: 0,
            total: q.total,
            done: false,
        })
    }
    pub fn status(&self, who: &Identity, roots: &Roots, id: &str) -> io::Result<Progress> {
        let _operation = self
            .operation
            .lock()
            .map_err(|_| io::Error::other("upload operation lock"))?;
        let row = {
            let conn = self.journal()?;
            Self::load(&conn, id)?
        };
        let store = Self::resolve(&row, who, roots)?;
        self.progress(&row, &store)
    }
    pub fn append(
        &self,
        who: &Identity,
        roots: &Roots,
        id: &str,
        offset: u64,
        data: &[u8],
    ) -> io::Result<Progress> {
        if data.len() > 8 * 1024 * 1024 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let _operation = self
            .operation
            .lock()
            .map_err(|_| io::Error::other("upload operation lock"))?;
        let row = {
            let conn = self.journal()?;
            Self::load(&conn, id)?
        };
        let store = Self::resolve(&row, who, roots)?;
        let progress = self.progress(&row, &store)?;
        if progress.done {
            return Ok(progress);
        }
        if progress.offset != offset {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if data.is_empty() && offset != row.total {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let (offset, done) =
            store.resume_append(&row.path, id, &row.identity, offset, row.total, data)?;
        if done {
            self.journal()?
                .execute(
                    "UPDATE resumable SET done=1,completed_at=?2 WHERE id=?1",
                    params![id, now()],
                )
                .map_err(db_error)?;
        }
        Ok(Progress {
            id: id.into(),
            offset,
            total: row.total,
            done,
        })
    }
    pub fn cancel(&self, who: &Identity, roots: &Roots, id: &str) -> io::Result<()> {
        let _operation = self
            .operation
            .lock()
            .map_err(|_| io::Error::other("upload operation lock"))?;
        let row = {
            let conn = self.journal()?;
            Self::load(&conn, id)?
        };
        let store = Self::resolve(&row, who, roots)?;
        if !row.done && !self.progress(&row, &store)?.done {
            store.resume_cancel(&row.path, id, &row.identity)?;
        }
        self.journal()?
            .execute("DELETE FROM resumable WHERE id=?1", [id])
            .map_err(db_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migrate_and_prune_only_completed_receipts() {
        let path =
            std::env::temp_dir().join(format!("filemint-upload-migrate-{}.db", std::process::id()));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _guard = Cleanup(path.clone());
        let old = Connection::open(&path).unwrap();
        old.execute_batch("CREATE TABLE resumable(id TEXT PRIMARY KEY,owner TEXT NOT NULL,root TEXT NOT NULL,root_path TEXT NOT NULL,path TEXT NOT NULL,total INTEGER NOT NULL,tag TEXT NOT NULL,identity TEXT NOT NULL,done INTEGER NOT NULL DEFAULT 0);
INSERT INTO resumable VALUES('old','admin','local','/fixture','old',1,'tag','identity',1);
INSERT INTO resumable VALUES('active','admin','local','/fixture','active',1,'tag','identity',0);
INSERT INTO resumable VALUES('recent','admin','local','/fixture','recent',1,'tag','identity',1);").unwrap();
        drop(old);
        let u = Uploads::open(&path).unwrap();
        assert_eq!(u.prune_completed().unwrap(), 0);
        u.journal()
            .unwrap()
            .execute(
                "UPDATE resumable SET completed_at=1 WHERE id IN ('old','active')",
                [],
            )
            .unwrap();
        assert_eq!(u.prune_completed().unwrap(), 1);
        let conn = u.journal().unwrap();
        assert!(Uploads::load(&conn, "old").is_err());
        assert!(!Uploads::load(&conn, "active").unwrap().done);
        assert!(Uploads::load(&conn, "recent").unwrap().done);
        drop(conn);
        drop(u);
        assert_eq!(Uploads::open(&path).unwrap().prune_completed().unwrap(), 0);
    }
}
