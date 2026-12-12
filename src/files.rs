use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions, OpenOptionsExt},
};
use serde::Serialize;
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd},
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
        .any(|s| s.is_empty() || *s == "." || *s == ".." || s.starts_with(".filemint-stage-"))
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
            dir = open_directory(&dir, segment)?;
        }
        Ok(dir)
    }
    pub fn list(&self, path: &str) -> io::Result<Vec<Entry>> {
        let dir = self.directory(&parts(path)?)?;
        let mut result = Vec::new();
        for entry in dir.entries()? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with(".filemint-stage-") {
                continue;
            }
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
    fn parent(&self, path: &str) -> io::Result<(Dir, String)> {
        let segments = parts(path)?;
        let (name, parents) = segments.split_last().ok_or_else(invalid)?;
        Ok((self.directory(parents)?, (*name).to_owned()))
    }
    pub fn remove(&self, path: &str) -> io::Result<()> {
        let (dir, name) = self.parent(path)?;
        let meta = dir.symlink_metadata(&name)?;
        if meta.is_dir() {
            dir.remove_dir_all(&name)
        } else if meta.is_file() || meta.file_type().is_symlink() {
            dir.remove_file(&name)
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
    pub fn move_to(&self, source: &str, target: &str) -> io::Result<()> {
        reject_descendant(source, target)?;
        let (src, sname) = self.parent(source)?;
        let (dst, dname) = self.parent(target)?;
        let meta = src.symlink_metadata(&sname)?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        rename_no_replace(&src, &sname, &dst, &dname)
    }
    pub fn copy_to(&self, source: &str, target: &str) -> io::Result<()> {
        reject_descendant(source, target)?;
        let (src, sname) = self.parent(source)?;
        let (dst, dname) = self.parent(target)?;
        let meta = src.symlink_metadata(&sname)?;
        if meta.is_file() {
            let mut input = open_regular(&src, &sname)?;
            let mut stage = Stage::new(dst)?;
            io::copy(&mut input, &mut stage.file)?;
            stage.publish(&dname)
        } else if meta.is_dir() {
            let source_dir = open_directory(&src, &sname)?;
            let name = stage_name()?;
            dst.create_dir(&name)?;
            let result = (|| {
                let stage = open_directory(&dst, &name)?;
                copy_dir(&source_dir, &stage, 0)?;
                rename_no_replace(&dst, &name, &dst, &dname)
            })();
            if result.is_err() {
                let _ = dst.remove_dir_all(&name);
            }
            result
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
    pub fn upload_stage(&self, path: &str) -> io::Result<(Stage, String)> {
        let (dir, name) = self.parent(path)?;
        if dir.symlink_metadata(&name).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok((Stage::new(dir)?, name))
    }
    pub fn search(&self, path: &str, query: &str) -> io::Result<Vec<SearchHit>> {
        if query.is_empty() || query.len() > 256 {
            return Err(invalid());
        }
        let dir = self.directory(&parts(path)?)?;
        let mut out = Vec::new();
        let mut budget = 100_000usize;
        search_dir(&dir, path, &query.to_lowercase(), &mut out, &mut budget, 0)?;
        Ok(out)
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
fn cstr(s: &str) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(s).map_err(|_| invalid())
}
fn open_directory(dir: &Dir, name: &str) -> io::Result<Dir> {
    let name = cstr(name)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Dir::from_std_file(unsafe {
        std::fs::File::from_raw_fd(fd)
    }))
}
fn open_regular(dir: &Dir, name: &str) -> io::Result<cap_std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let f = dir.open_with(name, &opts)?;
    if !f.metadata()?.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(f)
}
fn reject_descendant(source: &str, target: &str) -> io::Result<()> {
    parts(source)?;
    parts(target)?;
    if source == target
        || target
            .strip_prefix(source)
            .is_some_and(|x| x.starts_with('/'))
    {
        return Err(invalid());
    }
    Ok(())
}
fn rename_no_replace(src: &Dir, sname: &str, dst: &Dir, dname: &str) -> io::Result<()> {
    let s = cstr(sname)?;
    let d = cstr(dname)?;
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            src.as_raw_fd(),
            s.as_ptr(),
            dst.as_raw_fd(),
            d.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let rc = unsafe {
        libc::renameatx_np(
            src.as_raw_fd(),
            s.as_ptr(),
            dst.as_raw_fd(),
            d.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
fn stage_name() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random unavailable"))?;
    Ok(format!(
        ".filemint-stage-{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}
pub struct Stage {
    dir: Dir,
    name: String,
    file: cap_std::fs::File,
    published: bool,
}
impl Stage {
    fn new(dir: Dir) -> io::Result<Self> {
        let name = stage_name()?;
        let mut opt = OpenOptions::new();
        opt.write(true).create_new(true).mode(0o600);
        let file = dir.open_with(&name, &opt)?;
        Ok(Self {
            dir,
            name,
            file,
            published: false,
        })
    }
    pub fn writer(&self) -> io::Result<std::fs::File> {
        Ok(self.file.try_clone()?.into_std())
    }
    pub fn publish(mut self, target: &str) -> io::Result<()> {
        self.file.sync_all()?;
        rename_no_replace(&self.dir, &self.name, &self.dir, target)?;
        self.published = true;
        Ok(())
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}
fn copy_dir(src: &Dir, dst: &Dir, depth: usize) -> io::Result<()> {
    if depth >= 128 {
        return Err(invalid());
    }
    for item in src.entries()? {
        let item = item?;
        let name = item.file_name().into_string().map_err(|_| invalid())?;
        if name.starts_with(".filemint-stage-") {
            continue;
        }
        let meta = src.symlink_metadata(&name)?;
        if meta.is_dir() {
            dst.create_dir(&name)?;
            copy_dir(
                &open_directory(src, &name)?,
                &open_directory(dst, &name)?,
                depth + 1,
            )?;
        } else if meta.is_file() {
            let mut input = open_regular(src, &name)?;
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true).mode(0o600);
            let mut out = dst.open_with(&name, &opts)?;
            io::copy(&mut input, &mut out)?;
            out.sync_all()?;
        } else {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}
#[derive(Serialize)]
pub struct SearchHit {
    pub path: String,
    pub kind: &'static str,
}
fn search_dir(
    dir: &Dir,
    path: &str,
    query: &str,
    out: &mut Vec<SearchHit>,
    budget: &mut usize,
    depth: usize,
) -> io::Result<()> {
    if depth >= 128 {
        return Ok(());
    }
    for item in dir.entries()? {
        if *budget == 0 || out.len() >= 500 {
            break;
        }
        *budget -= 1;
        let item = item?;
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if name.starts_with(".filemint-stage-") {
            continue;
        }
        let meta = match dir.symlink_metadata(&name) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let full = if path.is_empty() {
            name.clone()
        } else {
            format!("{path}/{name}")
        };
        if name.to_lowercase().contains(query) {
            out.push(SearchHit {
                path: full.clone(),
                kind: if meta.is_dir() {
                    "directory"
                } else if meta.is_file() {
                    "file"
                } else if meta.file_type().is_symlink() {
                    "symlink"
                } else {
                    "other"
                },
            });
        }
        if meta.is_dir() {
            if let Ok(child) = open_directory(dir, &name) {
                search_dir(&child, &full, query, out, budget, depth + 1)?;
            }
        }
    }
    Ok(())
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
        s.copy_to("dir/a.txt", "copy.txt").unwrap();
        assert_eq!(fs::read(root.join("copy.txt")).unwrap(), b"abc");
        assert!(s.copy_to("copy.txt", "dir/a.txt").is_err());
        s.move_to("copy.txt", "moved.txt").unwrap();
        assert!(s.move_to("moved.txt", "dir/a.txt").is_err());
        s.copy_to("dir", "clone").unwrap();
        assert!(root.join("clone/new").is_dir());
        assert!(s.copy_to("dir", "dir/nested").is_err());
        s.remove("clone").unwrap();
        assert!(!root.join("clone").exists());
        s.remove("escape").unwrap();
        assert!(base.join("outside").exists());
        assert_eq!(s.search("", "a.txt").unwrap().len(), 1);
        let (stage, name) = s.upload_stage("uploaded").unwrap();
        use std::io::Write;
        stage.writer().unwrap().write_all(b"upload").unwrap();
        stage.publish(&name).unwrap();
        assert_eq!(fs::read(root.join("uploaded")).unwrap(), b"upload");
    }
}
