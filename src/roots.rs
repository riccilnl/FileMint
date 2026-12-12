use crate::files::Store;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RootConfig {
    id: String,
    label: String,
    path: PathBuf,
    #[serde(default)]
    read_only: bool,
}
#[derive(Clone, Serialize)]
pub struct RootInfo {
    pub id: String,
    pub label: String,
    pub read_only: bool,
}
pub struct Roots {
    entries: BTreeMap<String, (RootInfo, Arc<Store>)>,
}
impl Roots {
    pub fn load(default: &Path, config: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let items = match std::fs::read_to_string(config) {
            Ok(s) => serde_json::from_str::<Vec<RootConfig>>(&s)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        let mut entries = BTreeMap::new();
        entries.insert(
            "local".into(),
            (
                RootInfo {
                    id: "local".into(),
                    label: "本地文件".into(),
                    read_only: false,
                },
                Arc::new(Store::new(default)?),
            ),
        );
        for item in items {
            if item.id.is_empty()
                || item.id.len() > 64
                || !item
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                || item.label.trim().is_empty()
                || !item.path.is_absolute()
                || entries.contains_key(&item.id)
            {
                return Err("invalid or duplicate root".into());
            }
            let store = Store::new(&item.path)?;
            entries.insert(
                item.id.clone(),
                (
                    RootInfo {
                        id: item.id,
                        label: item.label,
                        read_only: item.read_only,
                    },
                    Arc::new(store),
                ),
            );
        }
        Ok(Self { entries })
    }
    pub fn list(&self) -> Vec<RootInfo> {
        self.entries
            .values()
            .map(|(info, _)| info.clone())
            .collect()
    }
    pub fn get(&self, id: &str, write: bool) -> io::Result<Arc<Store>> {
        let (info, store) = self
            .entries
            .get(if id.is_empty() { "local" } else { id })
            .ok_or(io::ErrorKind::NotFound)?;
        if write && info.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(store.clone())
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
        std::fs::create_dir(&local).unwrap();
        std::fs::create_dir(&extra).unwrap();
        let config = base.join("roots.json");
        std::fs::write(
            &config,
            serde_json::json!([{"id":"extra","label":"Extra","path":extra,"read_only":true}])
                .to_string(),
        )
        .unwrap();
        let roots = Roots::load(&local, &config).unwrap();
        assert_eq!(roots.list().len(), 2);
        assert!(roots.get("extra", false).is_ok());
        assert!(roots.get("extra", true).is_err());
        assert!(roots.get("unknown", false).is_err());
        roots.get("", true).unwrap().mkdir("new").unwrap();
        assert!(local.join("new").is_dir());
    }
}
