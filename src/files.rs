use cap_std::{
    ambient_authority,
    fs::{
        Dir, MetadataExt as CapMetadataExt, OpenOptions, OpenOptionsExt,
        PermissionsExt as CapPermissionsExt,
    },
};
use serde::Serialize;
use std::{
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path},
    sync::Mutex,
    time::UNIX_EPOCH,
};

pub struct Store {
    root: Dir,
    mutations: Mutex<()>,
}
#[derive(Serialize, Debug)]
pub struct Entry {
    pub name: String,
    pub kind: &'static str,
    pub size: u64,
    pub modified: Option<u64>,
    pub etag: String,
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
            mutations: Mutex::new(()),
        })
    }
    fn directory(&self, segments: &[&str]) -> io::Result<Dir> {
        let mut dir = self.root.try_clone()?;
        for segment in segments {
            dir = open_directory(&dir, segment)?;
        }
        Ok(dir)
    }
    pub fn stat(&self, path: &str) -> io::Result<Entry> {
        if path.is_empty() {
            let meta = self.root.dir_metadata()?;
            return Ok(Entry {
                name: String::new(),
                kind: "directory",
                size: 0,
                etag: etag(&meta),
                modified: meta
                    .modified()
                    .ok()
                    .and_then(|t| t.into_std().duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs()),
            });
        }
        let (dir, name) = self.parent(path)?;
        let m = dir.symlink_metadata(&name)?;
        let kind = if m.is_dir() {
            "directory"
        } else if m.is_file() {
            "file"
        } else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        Ok(Entry {
            name,
            kind,
            size: m.len(),
            etag: etag(&m),
            modified: m
                .modified()
                .ok()
                .and_then(|t| t.into_std().duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs()),
        })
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
                etag: etag(&meta),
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
    pub fn check_directory(&self, path: &str) -> io::Result<()> {
        self.directory(&parts(path)?)?;
        Ok(())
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
    #[cfg(test)]
    pub fn move_to(&self, source: &str, target: &str) -> io::Result<()> {
        self.move_between(source, self, target)
    }
    pub fn move_between(&self, source: &str, destination: &Store, target: &str) -> io::Result<()> {
        if std::ptr::eq(self, destination) {
            reject_descendant(source, target)?;
        }
        let (src, sname) = self.parent(source)?;
        let (dst, dname) = destination.parent(target)?;
        let meta = src.symlink_metadata(&sname)?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        rename_no_replace(&src, &sname, &dst, &dname)
    }
    #[cfg(test)]
    pub fn copy_to(&self, source: &str, target: &str) -> io::Result<()> {
        self.copy_between(source, self, target)
    }
    pub fn copy_between(&self, source: &str, destination: &Store, target: &str) -> io::Result<()> {
        if std::ptr::eq(self, destination) {
            reject_descendant(source, target)?;
        }
        let (src, sname) = self.parent(source)?;
        let (dst, dname) = destination.parent(target)?;
        copy_object(&src, &sname, dst, &dname)
    }
    pub fn upload_stage(&self, path: &str) -> io::Result<(Stage, String)> {
        let (dir, name) = self.parent(path)?;
        if dir.symlink_metadata(&name).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok((Stage::new(dir)?, name))
    }
    fn move_stage(id: &str) -> io::Result<String> {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        Ok(format!(".filemint-stage-move-{id}"))
    }
    pub fn quarantine_move(&self, path: &str, id: &str) -> io::Result<()> {
        let (dir, name) = self.parent(path)?;
        let stage = Self::move_stage(id)?;
        let meta = dir.symlink_metadata(&name)?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        rename_no_replace(&dir, &name, &dir, &stage)
    }
    pub fn restore_move(&self, path: &str, id: &str) -> io::Result<bool> {
        let (dir, name) = self.parent(path)?;
        let stage = Self::move_stage(id)?;
        match dir.symlink_metadata(&stage) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        }
        rename_no_replace(&dir, &stage, &dir, &name)?;
        Ok(true)
    }
    pub fn copy_quarantined(
        &self,
        path: &str,
        id: &str,
        target_store: &Store,
        target: &str,
    ) -> io::Result<()> {
        let (src, _) = self.parent(path)?;
        let stage = Self::move_stage(id)?;
        let (dst, dname) = target_store.parent(target)?;
        let before = tree_hash(&src, &stage)?;
        copy_object(&src, &stage, dst, &dname)?;
        let after = tree_hash(&src, &stage)?;
        let (dst, dname) = target_store.parent(target)?;
        let copied = tree_hash(&dst, &dname)?;
        if before != after || after != copied {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "source changed during move; destination copy retained",
            ));
        }
        Ok(())
    }
    pub fn remove_quarantine(&self, path: &str, id: &str) -> io::Result<()> {
        let (dir, _) = self.parent(path)?;
        let stage = Self::move_stage(id)?;
        let m = dir.symlink_metadata(&stage)?;
        if m.is_dir() {
            dir.remove_dir_all(stage)
        } else if m.is_file() {
            dir.remove_file(stage)
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
    fn resume_name(id: &str) -> io::Result<String> {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        Ok(format!(".filemint-stage-resume-{id}"))
    }
    pub fn resume_create(&self, path: &str, id: &str) -> io::Result<String> {
        let (dir, name) = self.parent(path)?;
        match dir.symlink_metadata(&name) {
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let stage = Self::resume_name(id)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        let file = dir.open_with(&stage, &opts)?.into_std();
        resume_identity(&file)
    }
    fn resume_open(
        &self,
        path: &str,
        id: &str,
        identity: &str,
    ) -> io::Result<(Dir, String, String, std::fs::File)> {
        let (dir, name) = self.parent(path)?;
        let stage = Self::resume_name(id)?;
        let mut opts = OpenOptions::new();
        opts.read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = dir.open_with(&stage, &opts)?.into_std();
        if !file.metadata()?.is_file() || resume_identity(&file)? != identity {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok((dir, name, stage, file))
    }
    pub fn resume_status(
        &self,
        path: &str,
        id: &str,
        identity: &str,
        total: u64,
    ) -> io::Result<(u64, bool)> {
        match self.resume_open(path, id, identity) {
            Ok((_, _, _, file)) => {
                let len = file.metadata()?.len();
                if len > total {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok((len, false))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let (file, len) = self.open(path)?;
                if len == total && resume_identity(&file)? == identity {
                    Ok((total, true))
                } else {
                    Err(io::ErrorKind::AlreadyExists.into())
                }
            }
            Err(e) => Err(e),
        }
    }
    pub fn resume_append(
        &self,
        path: &str,
        id: &str,
        identity: &str,
        offset: u64,
        total: u64,
        data: &[u8],
    ) -> io::Result<(u64, bool)> {
        use std::io::{Seek, SeekFrom};
        let (dir, name, stage, mut file) = self.resume_open(path, id, identity)?;
        if file.metadata()?.len() != offset
            || offset
                .checked_add(data.len() as u64)
                .is_none_or(|end| end > total)
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        file.seek(SeekFrom::Start(offset))?;
        if let Err(e) = file.write_all(data).and_then(|_| file.sync_all()) {
            let _ = file.set_len(offset);
            return Err(e);
        }
        let size = offset + data.len() as u64;
        if size == total {
            rename_no_replace(&dir, &stage, &dir, &name)?;
            Ok((size, true))
        } else {
            Ok((size, false))
        }
    }
    pub fn resume_cancel(&self, path: &str, id: &str, identity: &str) -> io::Result<()> {
        let (dir, _, stage, _) = self.resume_open(path, id, identity)?;
        dir.remove_file(stage)
    }
    pub fn archive(&self, paths: &[String], target: &str) -> io::Result<()> {
        if paths.is_empty() || paths.len() > 100 {
            return Err(invalid());
        }
        let (dst, name) = self.parent(target)?;
        let stage = Stage::new(dst)?;
        let mut zip = zip::ZipWriter::new(stage.writer()?);
        let mut names = std::collections::HashSet::new();
        let mut count = 0usize;
        for source in paths {
            reject_descendant(source, target)?;
            let (dir, name) = self.parent(source)?;
            if !names.insert(name.clone()) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            zip_add(&dir, &name, &name, &mut zip, &mut count, 0)?;
        }
        zip.finish().map_err(zip_err)?.sync_all()?;
        stage.publish(&name)
    }
    pub fn extract(&self, source: &str, target: &str) -> io::Result<()> {
        reject_descendant(source, target)?;
        let (file, _) = self.open(source)?;
        let mut zip = zip::ZipArchive::new(file).map_err(zip_err)?;
        if zip.len() > 100_000 {
            return Err(invalid());
        }
        let (dst, name) = self.parent(target)?;
        let staging = stage_name()?;
        dst.create_dir(&staging)?;
        let result = (|| {
            let dir = open_directory(&dst, &staging)?;
            let mut total = 0u64;
            let mut seen = std::collections::HashSet::new();
            for index in 0..zip.len() {
                let mut entry = zip.by_index(index).map_err(zip_err)?;
                if entry.enclosed_name().is_none() {
                    return Err(invalid());
                }
                let path = entry.name().trim_end_matches('/');
                let pieces = parts(path)?;
                if pieces.is_empty() || pieces.len() > 128 || !seen.insert(path.to_owned()) {
                    return Err(invalid());
                }
                if entry
                    .unix_mode()
                    .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o040000 | 0o100000))
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                total = total.checked_add(entry.size()).ok_or_else(invalid)?;
                if total > 100 * 1024 * 1024 * 1024 {
                    return Err(invalid());
                }
                let (leaf, parents) = pieces.split_last().ok_or_else(invalid)?;
                let mut parent = dir.try_clone()?;
                for part in parents {
                    match parent.create_dir(part) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                    parent = open_directory(&parent, part)?;
                }
                if entry.is_dir() {
                    match parent.create_dir(leaf) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                            open_directory(&parent, leaf)?;
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    let mut opts = OpenOptions::new();
                    opts.write(true).create_new(true).mode(0o600);
                    let mut output = parent.open_with(leaf, &opts)?;
                    let len = entry.size();
                    let count =
                        io::copy(&mut (&mut entry).take(len.saturating_add(1)), &mut output)?;
                    if count != len {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    output.sync_all()?;
                }
            }
            rename_no_replace(&dst, &staging, &dst, &name)
        })();
        if result.is_err() {
            let _ = dst.remove_dir_all(&staging);
        }
        result
    }
    pub fn read_text(&self, path: &str) -> io::Result<TextDocument> {
        let (file, len) = self.open(path)?;
        if len > 1_048_576 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "text too large"));
        }
        let mut bytes = Vec::new();
        file.take(1_048_577).read_to_end(&mut bytes)?;
        if bytes.len() > 1_048_576 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let text = String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData)?;
        if text.contains('\0') {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let revision = revision(text.as_bytes());
        Ok(TextDocument { text, revision })
    }
    pub fn save_text(&self, path: &str, expected: &str, text: &str) -> io::Result<()> {
        if text.len() > 1_048_576 || text.contains('\0') {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let _guard = self
            .mutations
            .lock()
            .map_err(|_| io::Error::other("mutation lock"))?;
        let (dir, name) = self.parent(path)?;
        let current = open_regular(&dir, &name)?.into_std();
        let before = current.metadata()?;
        let mut bytes = Vec::new();
        (&current).take(1_048_577).read_to_end(&mut bytes)?;
        if bytes.len() > 1_048_576 || revision(&bytes) != expected {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let mut stage = Stage::new(dir)?;
        stage.file.write_all(text.as_bytes())?;
        // Recheck identity and content immediately before publishing. The lock serializes editor writes.
        let mut latest = open_regular(&stage.dir, &name)?.into_std();
        let meta = latest.metadata()?;
        let mut check = Vec::new();
        (&mut latest).take(1_048_577).read_to_end(&mut check)?;
        if (meta.dev(), meta.ino()) != (before.dev(), before.ino()) || revision(&check) != expected
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        stage
            .file
            .set_permissions(cap_std::fs::Permissions::from_std(before.permissions()))?;
        stage.file.sync_all()?;
        stage.dir.rename(&stage.name, &stage.dir, &name)?;
        stage.published = true;
        Ok(())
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
#[derive(Serialize)]
pub struct TextDocument {
    pub text: String,
    pub revision: String,
}
fn revision(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
fn copy_object(src: &Dir, sname: &str, dst: Dir, dname: &str) -> io::Result<()> {
    let meta = src.symlink_metadata(sname)?;
    if meta.is_file() {
        let mut input = open_regular(src, sname)?;
        let mut stage = Stage::new(dst)?;
        io::copy(&mut input, &mut stage.file)?;
        stage
            .file
            .set_permissions(cap_std::fs::Permissions::from_std(
                std::fs::Permissions::from_mode(meta.permissions().mode() & 0o777),
            ))?;
        stage.publish(dname)
    } else if meta.is_dir() {
        let source_dir = open_directory(src, sname)?;
        let name = stage_name()?;
        dst.create_dir(&name)?;
        let result = (|| {
            let stage = open_directory(&dst, &name)?;
            copy_dir(&source_dir, &stage, 0)?;
            rename_no_replace(&dst, &name, &dst, dname)
        })();
        if result.is_err() {
            let _ = dst.remove_dir_all(&name);
        }
        result
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}
fn tree_hash(dir: &Dir, name: &str) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    fn visit(
        dir: &Dir,
        name: &str,
        hasher: &mut Sha256,
        depth: usize,
        count: &mut usize,
    ) -> io::Result<()> {
        if depth > 128 || *count >= 100_000 {
            return Err(invalid());
        }
        *count += 1;
        let meta = dir.symlink_metadata(name)?;
        if meta.is_file() {
            hasher.update(b"F");
            hasher.update(meta.len().to_le_bytes());
            let mut f = open_regular(dir, name)?;
            let mut buf = [0u8; 64 * 1024];
            let mut total = 0u64;
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                total += n as u64;
            }
            if total != meta.len() {
                return Err(io::ErrorKind::InvalidData.into());
            }
        } else if meta.is_dir() {
            hasher.update(b"D");
            let child = open_directory(dir, name)?;
            let mut names = Vec::new();
            for item in child.entries()? {
                let n = item?.file_name().into_string().map_err(|_| invalid())?;
                if n.starts_with(".filemint-stage-") {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "directory contains pending operation",
                    ));
                }
                names.push(n);
            }
            names.sort();
            for n in names {
                hasher.update((n.len() as u64).to_le_bytes());
                hasher.update(n.as_bytes());
                visit(&child, &n, hasher, depth + 1, count)?;
            }
            hasher.update(b"E");
        } else {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
    let mut h = Sha256::new();
    let mut count = 0;
    visit(dir, name, &mut h, 0, &mut count)?;
    Ok(format!("{:x}", h.finalize()))
}
fn resume_identity(file: &std::fs::File) -> io::Result<String> {
    let m = file.metadata()?;
    Ok(format!("{}:{}", m.dev(), m.ino()))
}
fn zip_err(e: zip::result::ZipError) -> io::Error {
    match e {
        zip::result::ZipError::Io(e) => e,
        _ => io::Error::new(io::ErrorKind::InvalidData, e),
    }
}
fn zip_add(
    dir: &Dir,
    name: &str,
    archive: &str,
    zip: &mut zip::ZipWriter<std::fs::File>,
    count: &mut usize,
    depth: usize,
) -> io::Result<()> {
    if depth >= 128 || *count >= 100_000 {
        return Err(invalid());
    }
    *count += 1;
    let meta = dir.symlink_metadata(name)?;
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    if meta.is_file() {
        let mut input = open_regular(dir, name)?;
        zip.start_file(archive, opts).map_err(zip_err)?;
        io::copy(&mut input, zip)?;
    } else if meta.is_dir() {
        zip.add_directory(format!("{archive}/"), opts)
            .map_err(zip_err)?;
        let child = open_directory(dir, name)?;
        for item in child.entries()? {
            let name = item?.file_name().into_string().map_err(|_| invalid())?;
            if name.starts_with(".filemint-stage-") {
                continue;
            }
            zip_add(
                &child,
                &name,
                &format!("{archive}/{name}"),
                zip,
                count,
                depth + 1,
            )?;
        }
    } else {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
fn etag(m: &cap_std::fs::Metadata) -> String {
    format!(
        "W/\"{:x}-{:x}-{:x}-{:x}-{:x}\"",
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    )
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
        let path = root.join("unsafe.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            zip.start_file("../escape.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"unsafe").unwrap();
            zip.finish().unwrap();
        }
        assert!(s.extract("unsafe.zip", "unsafe-output").is_err());
        assert!(!root.join("unsafe-output").exists());
        assert!(!root.join("escape.txt").exists());
        let id = "a".repeat(64);
        s.quarantine_move("dir/a.txt", &id).unwrap();
        assert!(!root.join("dir/a.txt").exists());
        assert!(s.restore_move("dir/a.txt", &id).unwrap());
        assert_eq!(fs::read(root.join("dir/a.txt")).unwrap(), b"abc");
    }
}
