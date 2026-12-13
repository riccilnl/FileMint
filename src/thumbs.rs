//! On-demand raster thumbnails; no background scanner or database.
use image::{ImageDecoder, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Cursor, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
const INPUT_MAX: u64 = 24 * 1024 * 1024;
const PIXELS_MAX: u64 = 24_000_000;
const DECODE_MAX: u64 = 96 * 1024 * 1024;
const SIDE: u32 = 320;
const OUTPUT_MAX: u64 = 512 * 1024;
const CACHE_MAX: u64 = 64 * 1024 * 1024;
const CACHE_COUNT: usize = 512;

pub fn format(path: &str) -> Option<ImageFormat> {
    match Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        "webp" => Some(ImageFormat::WebP),
        "bmp" => Some(ImageFormat::Bmp),
        _ => None,
    }
}
fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "thumbnail unavailable")
}
fn identity(file: &File, fmt: ImageFormat) -> io::Result<String> {
    let m = file.metadata()?;
    if !m.is_file() || m.len() > INPUT_MAX {
        return Err(invalid());
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(
            format!(
                "v1:{fmt:?}:{}:{}:{}:{}:{}:{}:{}",
                m.dev(),
                m.ino(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec()
            )
            .as_bytes()
        )
    ))
}
fn decode(file: &mut File, fmt: ImageFormat) -> io::Result<Vec<u8>> {
    // Bound the compressed input even if an external writer grows the file.
    let mut bytes = Vec::new();
    file.take(INPUT_MAX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > INPUT_MAX {
        return Err(invalid());
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(DECODE_MAX);
    let mut reader = ImageReader::with_format(BufReader::new(Cursor::new(bytes)), fmt);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(|_| invalid())?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > PIXELS_MAX || w == 0 || h == 0 {
        return Err(invalid());
    }
    limits
        .reserve(decoder.total_bytes())
        .map_err(|_| invalid())?;
    decoder.set_limits(limits).map_err(|_| invalid())?;
    let orientation = decoder.orientation().map_err(|_| invalid())?;
    let image = image::DynamicImage::from_decoder(decoder).map_err(|_| invalid())?;
    let mut thumb = image.thumbnail(SIDE, SIDE);
    drop(image);
    thumb.apply_orientation(orientation);
    // Flatten alpha against a light neutral background, not arbitrary hidden RGB.
    let rgba = thumb.to_rgba8();
    let rgb = image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let p = rgba.get_pixel(x, y).0;
        let a = u16::from(p[3]);
        image::Rgb(std::array::from_fn(|i| {
            ((u16::from(p[i]) * a + 245 * (255 - a)) / 255) as u8
        }))
    });
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 80)
        .encode_image(&rgb)
        .map_err(|_| invalid())?;
    if out.len() as u64 > OUTPUT_MAX {
        return Err(invalid());
    }
    Ok(out)
}

struct Cached {
    size: u64,
    used: u64,
}
struct Disk {
    path: PathBuf,
    entries: HashMap<String, Cached>,
    bytes: u64,
    clock: u64,
}
impl Disk {
    fn open(path: &Path) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(path) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let m = fs::symlink_metadata(path)?;
        if !m.is_dir() || m.permissions().mode() & 0o077 != 0 {
            return Err(invalid());
        }
        let mut disk = Self {
            path: path.to_owned(),
            entries: HashMap::new(),
            bytes: 0,
            clock: 0,
        };
        // Index only our own cache entries, once per process; discard interrupted writes.
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let Some(name) = entry.file_name().into_string().ok() else {
                continue;
            };
            let meta = fs::symlink_metadata(entry.path())?;
            if !meta.is_file() {
                continue;
            }
            if name.starts_with(".tmp-")
                && name.len() == 37
                && name[5..].bytes().all(|x| x.is_ascii_hexdigit())
            {
                let _ = fs::remove_file(entry.path());
                continue;
            }
            if name.len() != 64 || !name.bytes().all(|x| x.is_ascii_hexdigit()) {
                continue;
            }
            if meta.len() == 0 || meta.len() > OUTPUT_MAX {
                fs::remove_file(entry.path())?;
                continue;
            }
            let used = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |t| t.as_secs());
            disk.clock = disk.clock.max(used);
            disk.bytes += meta.len();
            disk.entries.insert(
                name,
                Cached {
                    size: meta.len(),
                    used,
                },
            );
            disk.evict(0, 0)?;
        }
        Ok(disk)
    }
    fn evict(&mut self, extra: u64, count: usize) -> io::Result<()> {
        while self.bytes.saturating_add(extra) > CACHE_MAX
            || self.entries.len() + count > CACHE_COUNT
        {
            let key = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.used)
                .map(|(k, _)| k.clone())
                .ok_or_else(invalid)?;
            match fs::remove_file(self.path.join(&key)) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
            self.bytes -= self.entries.remove(&key).expect("indexed entry").size;
        }
        Ok(())
    }
    fn get(&mut self, key: &str) -> Option<Vec<u8>> {
        let entry = self.entries.get_mut(key)?;
        let mut data = Vec::new();
        let result = (|| -> io::Result<()> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(self.path.join(key))?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.len() != entry.size {
                return Err(invalid());
            }
            file.take(OUTPUT_MAX + 1).read_to_end(&mut data)?;
            if data.len() as u64 != entry.size {
                return Err(invalid());
            }
            Ok(())
        })();
        if result.is_err() {
            self.bytes -= self.entries.remove(key)?.size;
            return None;
        }
        self.clock = self.clock.saturating_add(1);
        entry.used = self.clock;
        Some(data)
    }
    fn put(&mut self, key: String, data: &[u8]) -> io::Result<()> {
        if self.entries.contains_key(&key) {
            return Ok(());
        }
        self.evict(data.len() as u64, 1)?;
        let mut rnd = [0u8; 16];
        getrandom::fill(&mut rnd).map_err(|_| invalid())?;
        let name = rnd.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let temp = self.path.join(format!(".tmp-{name}"));
        let result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(data)?;
            fs::rename(&temp, self.path.join(&key))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result?;
        self.clock = self.clock.saturating_add(1);
        self.bytes += data.len() as u64;
        self.entries.insert(
            key,
            Cached {
                size: data.len() as u64,
                used: self.clock,
            },
        );
        Ok(())
    }
}
enum Cache {
    Pending(PathBuf),
    Ready(Disk),
    Disabled,
}
pub struct Thumbs {
    pub gate: Arc<tokio::sync::Semaphore>,
    cache: Mutex<Cache>,
}
impl Thumbs {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
            cache: Mutex::new(path.map_or(Cache::Disabled, Cache::Pending)),
        }
    }
    pub fn get(&self, mut file: File, fmt: ImageFormat) -> io::Result<Vec<u8>> {
        let key = identity(&file, fmt)?;
        {
            let mut cache = self.cache.lock().map_err(|_| invalid())?;
            if let Cache::Pending(path) = &*cache {
                *cache = Disk::open(path).map_or(Cache::Disabled, Cache::Ready);
            }
            if let Cache::Ready(disk) = &mut *cache
                && let Some(data) = disk.get(&key)
            {
                if identity(&file, fmt)? != key {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                return Ok(data);
            }
        }
        let data = decode(&mut file, fmt)?;
        if identity(&file, fmt)? != key {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if let Ok(mut cache) = self.cache.lock()
            && let Cache::Ready(disk) = &mut *cache
        {
            // A cache error must not prevent the user seeing a valid thumbnail.
            let _ = disk.put(key, &data);
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_thumbnail_and_cache() {
        let base = std::env::temp_dir().join(format!("filemint-thumbs-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        let src = base.join("fixture.png");
        image::RgbImage::from_pixel(800, 400, image::Rgb([30, 80, 160]))
            .save(&src)
            .unwrap();
        let thumbs = Thumbs::new(Some(base.join("cache")));
        let first = thumbs
            .get(File::open(&src).unwrap(), ImageFormat::Png)
            .unwrap();
        let decoded = image::load_from_memory_with_format(&first, ImageFormat::Jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (320, 160));
        assert_eq!(
            first,
            thumbs
                .get(File::open(&src).unwrap(), ImageFormat::Png)
                .unwrap()
        );
        assert_eq!(fs::read_dir(base.join("cache")).unwrap().count(), 1);
        image::RgbImage::from_pixel(400, 800, image::Rgb([180, 30, 80]))
            .save(&src)
            .unwrap();
        let second = thumbs
            .get(File::open(&src).unwrap(), ImageFormat::Png)
            .unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read_dir(base.join("cache")).unwrap().count(), 2);
        fs::write(&src, b"not an image").unwrap();
        assert!(
            thumbs
                .get(File::open(&src).unwrap(), ImageFormat::Png)
                .is_err()
        );
        let mut disk = Disk::open(&base.join("cache")).unwrap();
        for i in 0..CACHE_COUNT + 4 {
            disk.put(format!("{i:064x}"), &[1; 1024]).unwrap();
        }
        assert!(disk.entries.len() <= CACHE_COUNT && disk.bytes <= CACHE_MAX);
        assert!(fs::read_dir(base.join("cache")).unwrap().count() <= CACHE_COUNT);
    }
}
