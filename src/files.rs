use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions, OpenOptionsExt},
};
use serde::Serialize;
use std::{
    io,
    path::{Component, Path},
    time::UNIX_EPOCH,
};

pub struct Store {
    root: Dir,
}
#[derive(Serialize, Debug)]
pub struct Entry {
    pub name: String,
    pub kind: &'static str,
    pub size: u64,
    pub modified: Option<u64>,
}
fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "invalid relative path")
}
fn parts(path: &str) -> io::Result<Vec<&str>> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let p = Path::new(path);
    if path.contains(['\\', '\0']) || p.is_absolute() {
        return Err(invalid());
    }
    let segments: Vec<_> = path.split('/').collect();
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == "..")
        || p.components().any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(invalid());
    }
    Ok(segments)
}
impl Store {
    pub fn new(path: &Path) -> io::Result<Self> {
        Ok(Self {
            root: Dir::open_ambient_dir(path, ambient_authority())?,
        })
    }
    fn directory(&self, segments: &[&str]) -> io::Result<Dir> {
        let mut dir = self.root.try_clone()?;
        for segment in segments {
            // The capability API confines resolution; explicitly reject visible symlinks.
            if dir.symlink_metadata(segment)?.file_type().is_symlink() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            dir = dir.open_dir(segment)?;
        }
        Ok(dir)
    }
    pub fn list(&self, path: &str) -> io::Result<Vec<Entry>> {
        let dir = self.directory(&parts(path)?)?;
        let mut result = Vec::new();
        for entry in dir.entries()? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 filename"))?;
            let meta = match dir.symlink_metadata(&name) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let kind = if meta.is_dir() {
                "directory"
            } else if meta.is_file() {
                "file"
            } else if meta.file_type().is_symlink() {
                "symlink"
            } else {
                "other"
            };
            result.push(Entry {
                name,
                kind,
                size: meta.len(),
                modified: meta
                    .modified()
                    .ok()
                    .and_then(|t| t.into_std().duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs()),
            });
        }
        result.sort_unstable_by(|a, b| {
            (a.kind != "directory", &a.name).cmp(&(b.kind != "directory", &b.name))
        });
        Ok(result)
    }
    pub fn mkdir(&self, path: &str) -> io::Result<()> {
        let segments = parts(path)?;
        let (name, parents) = segments.split_last().ok_or_else(invalid)?;
        self.directory(parents)?.create_dir(name)
    }
    pub fn open(&self, path: &str) -> io::Result<(std::fs::File, u64)> {
        let segments = parts(path)?;
        let (name, parents) = segments.split_last().ok_or_else(invalid)?;
        let dir = self.directory(parents)?;
        if !dir.symlink_metadata(name)?.is_file() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = dir.open_with(name, &options)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok((file.into_std(), metadata.len()))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    #[test]
    fn rejects_unsafe_paths() {
        for p in [
            "../a", "a/../b", "/etc", "a//b", "a/", "./a", "a\\b", "a\0b",
        ] {
            assert!(parts(p).is_err(), "{p:?}");
        }
        assert!(parts("").is_ok());
        assert_eq!(parts("a/中文.txt").unwrap(), vec!["a", "中文.txt"]);
    }
    #[test]
    fn confines_reads() {
        let base = std::env::temp_dir().join(format!("filemint-test-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        let root = base.join("root");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/a.txt"), b"abc").unwrap();
        fs::write(base.join("outside"), b"secret").unwrap();
        symlink(base.join("outside"), root.join("escape")).unwrap();
        symlink(&base, root.join("outdir")).unwrap();
        let s = Store::new(&root).unwrap();
        assert_eq!(s.list("").unwrap()[0].name, "dir");
        assert_eq!(s.open("dir/a.txt").unwrap().1, 3);
        for p in ["escape", "outdir/outside", "../outside", "dir"] {
            assert!(s.open(p).is_err());
        }
        assert!(s.list("outdir").is_err());
        s.mkdir("dir/new").unwrap();
        assert!(root.join("dir/new").is_dir());
        assert!(s.mkdir("dir/new").is_err());
        assert!(s.mkdir("outdir/new").is_err());
        assert!(s.mkdir("../new").is_err());
        assert!(!base.join("new").exists());
    }
}
