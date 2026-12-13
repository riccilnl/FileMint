use crate::db::{error as db_error, now};
use crate::{auth, roots::Roots};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
fn random_id() -> io::Result<String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|_| io::Error::other("random unavailable"))?;
    Ok(b.iter().map(|b| format!("{b:02x}")).collect())
}
fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Grant {
    pub root: String,
    pub path: PathBuf,
    pub read_only: bool,
}
#[derive(Clone)]
pub struct Identity {
    pub name: String,
    pub grants: Vec<Grant>,
}
impl Identity {
    pub fn admin() -> Self {
        Self {
            name: "admin".into(),
            grants: vec![],
        }
    }
    pub fn is_admin(&self) -> bool {
        self.name == "admin"
    }
    pub fn permits_config(&self, root: &crate::roots::RootConfig, write: bool) -> bool {
        (!write || !root.read_only)
            && (self.is_admin()
                || self
                    .grants
                    .iter()
                    .any(|g| g.root == root.id && g.path == root.path && (!write || !g.read_only)))
    }
}
#[derive(Deserialize)]
pub struct UserInput {
    pub name: String,
    #[serde(default)]
    pub password: String,
    pub grants: Vec<GrantInput>,
}
#[derive(Deserialize)]
pub struct GrantInput {
    pub root: String,
    pub read_only: bool,
}
#[derive(Serialize)]
pub struct UserInfo {
    pub name: String,
    pub grants: Vec<Grant>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Location {
    pub root: String,
    pub path: String,
}
#[derive(Serialize)]
pub struct ShareInfo {
    pub id: String,
    pub root: String,
    pub path: String,
    pub expires: u64,
}
pub struct Share {
    pub owner: String,
    pub root: String,
    pub root_path: PathBuf,
    pub path: String,
    pub file_id: String,
}
pub struct Meta {
    db: Mutex<Connection>,
    sharing: AtomicBool,
}
impl Meta {
    pub fn open(path: &Path) -> io::Result<Self> {
        let db = crate::db::open(path)?;
        db.execute_batch("
CREATE TABLE IF NOT EXISTS users(name TEXT PRIMARY KEY,hash TEXT NOT NULL,grants TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS favorites(owner TEXT NOT NULL,root TEXT NOT NULL,path TEXT NOT NULL,PRIMARY KEY(owner,root,path));
CREATE TABLE IF NOT EXISTS shares(id TEXT PRIMARY KEY,owner TEXT NOT NULL,root TEXT NOT NULL,root_path TEXT NOT NULL,path TEXT NOT NULL,file_id TEXT NOT NULL,expires INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS feature_flags(name TEXT PRIMARY KEY,enabled INTEGER NOT NULL CHECK(enabled IN (0,1)));
INSERT OR IGNORE INTO feature_flags VALUES('sharing',1);
").map_err(db_error)?;
        let version: u32 = db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(db_error)?;
        if version == 0 {
            db.pragma_update(None, "user_version", 1)
                .map_err(db_error)?;
        }
        let sharing = db
            .query_row(
                "SELECT enabled FROM feature_flags WHERE name='sharing'",
                [],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        Ok(Self {
            db: Mutex::new(db),
            sharing: AtomicBool::new(sharing),
        })
    }
    fn db(&self) -> io::Result<std::sync::MutexGuard<'_, Connection>> {
        self.db
            .lock()
            .map_err(|_| io::Error::other("metadata lock"))
    }
    pub fn sharing_enabled(&self) -> bool {
        self.sharing.load(Ordering::Acquire)
    }
    pub fn set_sharing(&self, enabled: bool) -> io::Result<()> {
        // Serialize with share creation/revocation/lookup; publish state only after
        // the SQLite write succeeds. Hold the guard until the flag is published.
        let db = self.db()?;
        db.execute(
            "UPDATE feature_flags SET enabled=?1 WHERE name='sharing'",
            [enabled],
        )
        .map_err(db_error)?;
        self.sharing.store(enabled, Ordering::Release);
        Ok(())
    }
    fn sharing_db(&self) -> io::Result<std::sync::MutexGuard<'_, Connection>> {
        if !self.sharing_enabled() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let db = self.db()?;
        if !self.sharing_enabled() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(db)
    }
    pub fn prune_expired(&self) -> io::Result<usize> {
        self.db()?
            .execute("DELETE FROM shares WHERE expires<=?1", [now()])
            .map_err(db_error)
    }
    pub fn credentials(&self, name: &str) -> io::Result<Option<String>> {
        self.db()?
            .query_row("SELECT hash FROM users WHERE name=?1", [name], |r| r.get(0))
            .optional()
            .map_err(db_error)
    }
    pub fn identity(&self, name: &str) -> io::Result<Option<Identity>> {
        if name == "admin" {
            return Ok(Some(Identity::admin()));
        }
        let json: Option<String> = self
            .db()?
            .query_row("SELECT grants FROM users WHERE name=?1", [name], |r| {
                r.get(0)
            })
            .optional()
            .map_err(db_error)?;
        json.map(|s| {
            Ok(Identity {
                name: name.into(),
                grants: serde_json::from_str(&s).map_err(db_error)?,
            })
        })
        .transpose()
    }
    pub fn users(&self) -> io::Result<Vec<UserInfo>> {
        let db = self.db()?;
        let mut stmt = db
            .prepare("SELECT name,grants FROM users ORDER BY name")
            .map_err(db_error)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(db_error)?;
        let mut out = Vec::new();
        for row in rows {
            let (name, json) = row.map_err(db_error)?;
            out.push(UserInfo {
                name,
                grants: serde_json::from_str(&json).map_err(db_error)?,
            });
        }
        Ok(out)
    }
    pub fn upsert_user(&self, input: UserInput, roots: &Roots) -> io::Result<()> {
        if input.name == "admin"
            || input.name.is_empty()
            || input.name.len() > 64
            || !input
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let configs = roots.configs()?;
        let mut grants = Vec::new();
        for g in input.grants {
            let r = configs
                .iter()
                .find(|r| r.id == g.root)
                .ok_or(io::ErrorKind::InvalidInput)?;
            if grants.iter().any(|x: &Grant| x.root == g.root) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            grants.push(Grant {
                root: g.root,
                path: r.path.clone(),
                read_only: g.read_only || r.read_only,
            });
        }
        let hash = if input.password.is_empty() {
            self.credentials(&input.name)?
                .ok_or(io::ErrorKind::InvalidInput)?
        } else {
            auth::make_hash(&input.password).map_err(|_| io::ErrorKind::InvalidInput)?
        };
        self.db()?.execute("INSERT INTO users VALUES(?1,?2,?3) ON CONFLICT(name) DO UPDATE SET hash=excluded.hash,grants=excluded.grants",params![input.name,hash,serde_json::to_string(&grants).map_err(db_error)?]).map_err(db_error)?;
        Ok(())
    }
    pub fn revoke_root(&self, id: &str) -> io::Result<()> {
        let mut conn = self.db()?;
        let tx = conn.transaction().map_err(db_error)?;
        let rows = {
            let mut st = tx
                .prepare("SELECT name,grants FROM users")
                .map_err(db_error)?;
            let rows = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)?
        };
        for (name, json) in rows {
            let mut grants: Vec<Grant> = serde_json::from_str(&json).map_err(db_error)?;
            grants.retain(|g| g.root != id);
            tx.execute(
                "UPDATE users SET grants=?1 WHERE name=?2",
                params![serde_json::to_string(&grants).map_err(db_error)?, name],
            )
            .map_err(db_error)?;
        }
        tx.execute("DELETE FROM favorites WHERE root=?1", [id])
            .map_err(db_error)?;
        tx.execute("DELETE FROM shares WHERE root=?1", [id])
            .map_err(db_error)?;
        tx.commit().map_err(db_error)
    }
    pub fn delete_user(&self, name: &str) -> io::Result<()> {
        if name == "admin" {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut db = self.db()?;
        let tx = db.transaction().map_err(db_error)?;
        if tx
            .execute("DELETE FROM users WHERE name=?1", [name])
            .map_err(db_error)?
            == 0
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        tx.execute("DELETE FROM favorites WHERE owner=?1", [name])
            .map_err(db_error)?;
        tx.execute("DELETE FROM shares WHERE owner=?1", [name])
            .map_err(db_error)?;
        tx.commit().map_err(db_error)
    }
    pub fn favorites(&self, owner: &str) -> io::Result<Vec<Location>> {
        let db = self.db()?;
        let mut stmt = db
            .prepare("SELECT root,path FROM favorites WHERE owner=?1 ORDER BY root,path")
            .map_err(db_error)?;
        let rows = stmt
            .query_map([owner], |r| {
                Ok(Location {
                    root: r.get(0)?,
                    path: r.get(1)?,
                })
            })
            .map_err(db_error)?;
        rows.collect::<Result<_, _>>().map_err(db_error)
    }
    pub fn favorite(&self, owner: &str, loc: &Location, on: bool) -> io::Result<()> {
        let db = self.db()?;
        if on {
            db.execute(
                "INSERT OR IGNORE INTO favorites VALUES(?1,?2,?3)",
                params![owner, loc.root, loc.path],
            )
            .map_err(db_error)?;
        } else {
            db.execute(
                "DELETE FROM favorites WHERE owner=?1 AND root=?2 AND path=?3",
                params![owner, loc.root, loc.path],
            )
            .map_err(db_error)?;
        }
        Ok(())
    }
    pub fn share(
        &self,
        owner: &str,
        loc: &Location,
        root_path: &Path,
        file_id: &str,
        seconds: u64,
    ) -> io::Result<(String, u64)> {
        if !(60..=604800).contains(&seconds) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let token = random_id()?;
        let expires = now() + seconds;
        self.sharing_db()?
            .execute(
                "INSERT INTO shares VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    digest(&token),
                    owner,
                    loc.root,
                    root_path.to_str().ok_or(io::ErrorKind::InvalidInput)?,
                    loc.path,
                    file_id,
                    expires
                ],
            )
            .map_err(db_error)?;
        Ok((token, expires))
    }
    pub fn resolve_share(&self, token: &str) -> io::Result<Option<Share>> {
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let db = match self.sharing_db() {
            Ok(db) => db,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
            Err(e) => return Err(e),
        };
        db.query_row(
            "SELECT owner,root,root_path,path,file_id FROM shares WHERE id=?1 AND expires>?2",
            params![digest(token), now()],
            |r| {
                Ok(Share {
                    owner: r.get(0)?,
                    root: r.get(1)?,
                    root_path: PathBuf::from(r.get::<_, String>(2)?),
                    path: r.get(3)?,
                    file_id: r.get(4)?,
                })
            },
        )
        .optional()
        .map_err(db_error)
    }
    pub fn shares(&self, owner: &str) -> io::Result<Vec<ShareInfo>> {
        let db = self.sharing_db()?;
        let mut stmt=db.prepare("SELECT id,root,path,expires FROM shares WHERE owner=?1 AND expires>?2 ORDER BY expires").map_err(db_error)?;
        let rows = stmt
            .query_map(params![owner, now()], |r| {
                Ok(ShareInfo {
                    id: r.get(0)?,
                    root: r.get(1)?,
                    path: r.get(2)?,
                    expires: r.get(3)?,
                })
            })
            .map_err(db_error)?;
        rows.collect::<Result<_, _>>().map_err(db_error)
    }
    pub fn revoke_share(&self, owner: &str, id: &str) -> io::Result<()> {
        if self
            .sharing_db()?
            .execute(
                "DELETE FROM shares WHERE owner=?1 AND id=?2",
                params![owner, id],
            )
            .map_err(db_error)?
            == 0
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expiration_and_version_are_preserved() {
        let path = std::env::temp_dir().join(format!(
            "filemint-meta-maintenance-{}.db",
            std::process::id()
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _guard = Cleanup(path.clone());
        let m = Meta::open(&path).unwrap();
        {
            let db = m.db().unwrap();
            db.pragma_update(None, "user_version", 7).unwrap();
            for (id, expiration) in [("expired", now() - 1), ("valid", now() + 3600)] {
                db.execute(
                    "INSERT INTO shares VALUES(?1,'admin','local','/fixture','a','id',?2)",
                    params![id, expiration],
                )
                .unwrap();
            }
        }
        drop(m);
        let m = Meta::open(&path).unwrap();
        assert_eq!(
            m.db()
                .unwrap()
                .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            7
        );
        assert_eq!(m.prune_expired().unwrap(), 1);
        assert_eq!(m.shares("admin").unwrap().len(), 1);
    }
}
