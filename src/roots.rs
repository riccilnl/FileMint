use crate::files::Store;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RootConfig {
    pub id: String,
    pub label: String,
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}
#[derive(Clone, Serialize)]
pub struct RootInfo {
    pub id: String,
    pub label: String,
    pub read_only: bool,
}
type Entries = BTreeMap<String, (RootConfig, Arc<Store>)>;
pub struct Roots {
    entries: RwLock<Entries>,
    mutation: Mutex<()>,
    config: PathBuf,
    protected: PathBuf,
}
fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}
fn normalize(
    mut item: RootConfig,
    entries: &Entries,
    protected: &Path,
) -> io::Result<(RootConfig, Arc<Store>)> {
    if !valid_id(&item.id)
        || item.id == "local"
        || item.label.trim().is_empty()
        || item.label.len() > 128
        || !item.path.is_absolute()
    {
        return Err(invalid());
    }
    item.path = item.path.canonicalize()?;
    if overlaps(&item.path, protected)
        || entries
            .iter()
            .any(|(id, (r, _))| id != &item.id && overlaps(&r.path, &item.path))
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let store = Arc::new(Store::new(&item.path)?);
    Ok((item, store))
}
impl Roots {
    pub fn load(default: &Path, config: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let items = match std::fs::read_to_string(config) {
            Ok(s) => serde_json::from_str::<Vec<RootConfig>>(&s)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        let mut entries = BTreeMap::new();
        let default = default.canonicalize()?;
        let protected = config.parent().ok_or_else(invalid)?.canonicalize()?;
        // In production config is separate from data. In test layouts protect the config file instead.
        let protected = if default.starts_with(&protected) {
            config.to_owned()
        } else {
            protected
        };
        entries.insert(
            "local".into(),
            (
                RootConfig {
                    id: "local".into(),
                    label: "本地文件".into(),
                    path: default.clone(),
                    read_only: false,
                },
                Arc::new(Store::new(&default)?),
            ),
        );
        for item in items {
            if entries.contains_key(&item.id) {
                return Err(invalid().into());
            }
            let item = normalize(item, &entries, &protected)?;
            entries.insert(item.0.id.clone(), item);
        }
        Ok(Self {
            entries: RwLock::new(entries),
            mutation: Mutex::new(()),
            config: config.to_owned(),
            protected,
        })
    }
    pub fn list_for(&self, who: &crate::meta::Identity) -> io::Result<Vec<RootInfo>> {
        Ok(self
            .entries
            .read()
            .map_err(|_| io::Error::other("root lock"))?
            .values()
            .filter(|(r, _)| who.permits_config(r, false))
            .map(|(r, _)| RootInfo {
                id: r.id.clone(),
                label: r.label.clone(),
                read_only: !who.permits_config(r, true),
            })
            .collect())
    }
    pub fn configs(&self) -> io::Result<Vec<RootConfig>> {
        Ok(self
            .entries
            .read()
            .map_err(|_| io::Error::other("root lock"))?
            .values()
            .map(|(r, _)| r.clone())
            .collect())
    }
    fn persist(&self, entries: &Entries) -> io::Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let rows: Vec<_> = entries
            .values()
            .filter(|(r, _)| r.id != "local")
            .map(|(r, _)| r)
            .collect();
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| io::Error::other("random unavailable"))?;
        let temp = self.config.with_extension(format!(
            "tmp-{}",
            random
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ));
        let result = (|| -> io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temp)?;
            serde_json::to_writer_pretty(&mut file, &rows).map_err(io::Error::other)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            std::fs::rename(&temp, &self.config)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
    pub fn upsert(&self, item: RootConfig) -> io::Result<()> {
        let _mutation = self
            .mutation
            .lock()
            .map_err(|_| io::Error::other("root mutation lock"))?;
        let mut next = self
            .entries
            .read()
            .map_err(|_| io::Error::other("root lock"))?
            .clone();
        if let Some((old, _)) = next.get(&item.id) {
            if old.path != item.path.canonicalize()? {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
        }
        let item = normalize(item, &next, &self.protected)?;
        next.insert(item.0.id.clone(), item);
        self.persist(&next)?;
        *self
            .entries
            .write()
            .map_err(|_| io::Error::other("root lock"))? = next;
        Ok(())
    }
    pub fn remove(&self, id: &str) -> io::Result<()> {
        if id == "local" {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let _mutation = self
            .mutation
            .lock()
            .map_err(|_| io::Error::other("root mutation lock"))?;
        let mut next = self
            .entries
            .read()
            .map_err(|_| io::Error::other("root lock"))?
            .clone();
        next.remove(id).ok_or(io::ErrorKind::NotFound)?;
        self.persist(&next)?;
        *self
            .entries
            .write()
            .map_err(|_| io::Error::other("root lock"))? = next;
        Ok(())
    }
    fn resolve<T>(
        &self,
        id: &str,
        check: impl FnOnce(&RootConfig) -> bool,
        output: impl FnOnce(&RootConfig, &Arc<Store>) -> T,
    ) -> io::Result<T> {
        let entries = self
            .entries
            .read()
            .map_err(|_| io::Error::other("root lock"))?;
        let (r, store) = entries
            .get(if id.is_empty() { "local" } else { id })
            .ok_or(io::ErrorKind::NotFound)?;
        if !check(r) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(output(r, store))
    }
    pub fn get_for(
        &self,
        who: &crate::meta::Identity,
        id: &str,
        write: bool,
    ) -> io::Result<Arc<Store>> {
        self.resolve(
            id,
            |r| who.permits_config(r, write),
            |_, store| store.clone(),
        )
    }
    pub fn get_for_config(
        &self,
        who: &crate::meta::Identity,
        id: &str,
        write: bool,
    ) -> io::Result<(RootConfig, Arc<Store>)> {
        self.resolve(
            id,
            |r| who.permits_config(r, write),
            |r, store| (r.clone(), store.clone()),
        )
    }
    pub fn get_bound_for(
        &self,
        who: &crate::meta::Identity,
        id: &str,
        path: &Path,
        write: bool,
    ) -> io::Result<Arc<Store>> {
        self.resolve(
            id,
            |r| r.path == path && who.permits_config(r, write),
            |_, store| store.clone(),
        )
    }
    pub fn get_bound(&self, id: &str, path: &Path, write: bool) -> io::Result<Arc<Store>> {
        self.resolve(
            id,
            |r| r.path == path && (!write || !r.read_only),
            |_, store| store.clone(),
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn configured_roots_and_read_only() {
        let base = std::env::temp_dir().join(format!("filemint-roots-test-{}", std::process::id()));
        std::fs::create_dir(&base).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(base.clone());
        let local = base.join("local");
        let extra = base.join("extra");
        let cfg = base.join("config");
        for p in [&local, &extra, &cfg] {
            std::fs::create_dir(p).unwrap();
        }
        let extra = extra.canonicalize().unwrap();
        let local = local.canonicalize().unwrap();
        let path = cfg.join("roots.json");
        let roots = Roots::load(&local, &path).unwrap();
        let item = RootConfig {
            id: "extra".into(),
            label: "Extra".into(),
            path: extra.clone(),
            read_only: true,
        };
        roots.upsert(item).unwrap();
        let admin = crate::meta::Identity::admin();
        assert!(roots.get_for(&admin, "extra", true).is_err());
        assert!(roots.get_for(&admin, "extra", false).is_ok());
        let user = crate::meta::Identity {
            name: "reader".into(),
            grants: vec![crate::meta::Grant {
                root: "extra".into(),
                path: extra.clone(),
                read_only: false,
            }],
        };
        assert_eq!(roots.list_for(&user).unwrap().len(), 1);
        assert!(roots.list_for(&user).unwrap()[0].read_only);
        assert!(roots.get_for(&user, "local", false).is_err());
        assert!(roots.get_bound_for(&user, "extra", &extra, false).is_ok());
        assert!(roots.get_bound_for(&user, "extra", &extra, true).is_err());
        assert!(roots.get_bound_for(&admin, "extra", &local, false).is_err());
        assert_eq!(
            Roots::load(&local, &path)
                .unwrap()
                .list_for(&crate::meta::Identity::admin())
                .unwrap()
                .len(),
            2
        );
        assert!(
            roots
                .upsert(RootConfig {
                    id: "bad".into(),
                    label: "Bad".into(),
                    path: base.clone(),
                    read_only: false
                })
                .is_err()
        );
        roots.remove("extra").unwrap();
        assert!(roots.list_for(&user).unwrap().is_empty());
        assert!(roots.get_bound_for(&admin, "extra", &extra, false).is_err());
        assert_eq!(
            Roots::load(&local, &path)
                .unwrap()
                .list_for(&crate::meta::Identity::admin())
                .unwrap()
                .len(),
            1
        );
    }
}
