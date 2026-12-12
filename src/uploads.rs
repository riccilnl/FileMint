use crate::{files::Store, meta::Identity, roots::Roots};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
fn db(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}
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
}
impl Uploads {
    pub fn open(path: &Path) -> io::Result<Self> {
        let db = Connection::open(path).map_err(db)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
CREATE TABLE IF NOT EXISTS resumable(id TEXT PRIMARY KEY,owner TEXT NOT NULL,root TEXT NOT NULL,root_path TEXT NOT NULL,path TEXT NOT NULL,total INTEGER NOT NULL,tag TEXT NOT NULL,identity TEXT NOT NULL,done INTEGER NOT NULL DEFAULT 0);").map_err(crate::uploads::db)?;
        Ok(Self { db: Mutex::new(db) })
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
        if row.owner != who.name
            || !who.permits(roots, &row.root, true)
            || !roots
                .configs()
                .iter()
                .any(|r| r.id == row.root && r.path == row.root_path)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        roots.get(&row.root, true)
    }
    fn progress(db: &Connection, row: &Row, store: &Store) -> io::Result<Progress> {
        let (offset, done) = if row.done {
            (row.total, true)
        } else {
            store.resume_status(&row.path, &row.id, &row.identity, row.total)?
        };
        if done && !row.done {
            db.execute("UPDATE resumable SET done=1 WHERE id=?1", [&row.id])
                .map_err(crate::uploads::db)?;
        }
        Ok(Progress {
            id: row.id.clone(),
            offset,
            total: row.total,
            done,
        })
    }
    fn load(db: &Connection, id: &str) -> io::Result<Row> {
        db.query_row("SELECT id,owner,root,root_path,path,total,tag,identity,done FROM resumable WHERE id=?1",[id],Self::row).optional().map_err(crate::uploads::db)?.ok_or(io::ErrorKind::NotFound.into())
    }
    pub fn start(&self, who: &Identity, roots: &Roots, q: Start) -> io::Result<Progress> {
        if q.total == 0
            || q.total > 1024 * 1024 * 1024 * 1024
            || q.tag.is_empty()
            || q.tag.len() > 256
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let root = roots
            .configs()
            .into_iter()
            .find(|r| r.id == q.root)
            .ok_or(io::ErrorKind::NotFound)?;
        if !who.permits(roots, &q.root, true) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let store = roots.get(&q.root, true)?;
        let conn = self
            .db
            .lock()
            .map_err(|_| io::Error::other("upload lock"))?;
        let path = root.path.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let existing=conn.query_row("SELECT id,owner,root,root_path,path,total,tag,identity,done FROM resumable WHERE owner=?1 AND root=?2 AND root_path=?3 AND path=?4 AND done=0",params![who.name,q.root,path,q.path],Self::row).optional().map_err(db)?;
        if let Some(row) = existing {
            if row.total != q.total || row.tag != q.tag {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            return Self::progress(&conn, &row, &store);
        }
        let count: u64 = conn
            .query_row(
                "SELECT count(*) FROM resumable WHERE owner=?1 AND done=0",
                [&who.name],
                |r| r.get(0),
            )
            .map_err(db)?;
        if count >= 32 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random unavailable"))?;
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let identity = store.resume_create(&q.path, &id)?;
        if let Err(e)=conn.execute("INSERT INTO resumable(id,owner,root,root_path,path,total,tag,identity) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",params![id,who.name,q.root,path,q.path,q.total,q.tag,identity]){
            let _=store.resume_cancel(&q.path,&id,&identity);return Err(db(e));
        }
        Ok(Progress {
            id,
            offset: 0,
            total: q.total,
            done: false,
        })
    }
    pub fn status(&self, who: &Identity, roots: &Roots, id: &str) -> io::Result<Progress> {
        let conn = self
            .db
            .lock()
            .map_err(|_| io::Error::other("upload lock"))?;
        let row = Self::load(&conn, id)?;
        let store = Self::resolve(&row, who, roots)?;
        Self::progress(&conn, &row, &store)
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
        let conn = self
            .db
            .lock()
            .map_err(|_| io::Error::other("upload lock"))?;
        let row = Self::load(&conn, id)?;
        let store = Self::resolve(&row, who, roots)?;
        let progress = Self::progress(&conn, &row, &store)?;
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
            conn.execute("UPDATE resumable SET done=1 WHERE id=?1", [id])
                .map_err(db)?;
        }
        Ok(Progress {
            id: id.into(),
            offset,
            total: row.total,
            done,
        })
    }
    pub fn cancel(&self, who: &Identity, roots: &Roots, id: &str) -> io::Result<()> {
        let conn = self
            .db
            .lock()
            .map_err(|_| io::Error::other("upload lock"))?;
        let row = Self::load(&conn, id)?;
        let store = Self::resolve(&row, who, roots)?;
        if !row.done && !Self::progress(&conn, &row, &store)?.done {
            store.resume_cancel(&row.path, id, &row.identity)?;
        }
        conn.execute("DELETE FROM resumable WHERE id=?1", [id])
            .map_err(db)?;
        Ok(())
    }
}
