use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
const PREFIX: &str = "https://github.com/riccilnl/FileMint/releases/latest/download/";
const ASSET: &str = "filemint-linux-x86_64-musl";
const MAX_BINARY: u64 = 32 * 1024 * 1024;
const MANAGED_CONFIG: &[&str] = &[
    "admin.hash",
    "roots.json",
    "filemint.db",
    "filemint.db-wal",
    "filemint.db-shm",
];
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub version: String,
    pub target: String,
    pub size: u64,
    pub sha256: String,
    pub commit: String,
}
#[derive(Serialize, Deserialize)]
struct Package {
    manifest: String,
    signature: String,
}
#[derive(Serialize, Deserialize)]
struct Trial {
    version: String,
    sha256: String,
    previous: String,
}
#[derive(Serialize)]
pub struct Status {
    pub version: &'static str,
    pub enabled: bool,
    pub pending: Option<String>,
    pub trial: bool,
}
pub struct Updater {
    base: PathBuf,
    config: PathBuf,
    gate: Mutex<()>,
}
fn invalid(s: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s)
}
fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}
fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn read_limited(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(invalid("file too large"));
    }
    Ok(bytes)
}
fn key(config: &Path) -> io::Result<VerifyingKey> {
    let data = read_limited(&config.join("update.pub"), 256)?;
    let bytes = STANDARD
        .decode(std::str::from_utf8(&data).map_err(other)?.trim())
        .map_err(other)?;
    VerifyingKey::from_bytes(
        &bytes
            .try_into()
            .map_err(|_| invalid("invalid key length"))?,
    )
    .map_err(other)
}
fn verify_manifest(config: &Path, p: &Package) -> io::Result<Manifest> {
    let raw = STANDARD.decode(&p.manifest).map_err(other)?;
    if raw.len() > 8192 {
        return Err(invalid("manifest too large"));
    }
    let sig = Signature::from_slice(&STANDARD.decode(p.signature.trim()).map_err(other)?)
        .map_err(other)?;
    key(config)?
        .verify_strict(&raw, &sig)
        .map_err(|_| invalid("signature verification failed"))?;
    let m: Manifest = serde_json::from_slice(&raw).map_err(other)?;
    if m.format != 1
        || m.target != "x86_64-unknown-linux-musl"
        || m.size < 64
        || m.size > MAX_BINARY
        || m.sha256.len() != 64
        || !m.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        || m.commit.len() != 40
        || !m.commit.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid("invalid update manifest"));
    }
    semver::Version::parse(&m.version).map_err(other)?;
    Ok(m)
}
fn verify_binary(m: &Manifest, data: &[u8]) -> io::Result<()> {
    if data.len() as u64 != m.size
        || sha(data) != m.sha256
        || data.get(..6) != Some(b"\x7fELF\x02\x01")
        || data.get(18..20) != Some(&[62, 0])
    {
        return Err(invalid("binary verification failed"));
    }
    Ok(())
}
fn atomic(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| other("random unavailable"))?;
    let tmp = path.with_extension(format!(
        "tmp-{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ));
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        fs::File::open(path.parent().ok_or_else(|| invalid("parent"))?)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
fn json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    atomic(path, &serde_json::to_vec(value).map_err(other)?, 0o600)
}
fn load<T: for<'a> Deserialize<'a>>(path: &Path) -> io::Result<T> {
    serde_json::from_slice(&read_limited(path, 64 * 1024)?).map_err(other)
}
fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
impl Updater {
    pub fn new(base: PathBuf, config: PathBuf) -> Self {
        Self {
            base,
            config,
            gate: Mutex::new(()),
        }
    }
    fn active(&self) -> PathBuf {
        self.base.join("filemint")
    }
    fn next(&self) -> PathBuf {
        self.base.join(".filemint-next")
    }
    fn package(&self) -> PathBuf {
        self.config.join("update-pending.json")
    }
    fn apply(&self) -> PathBuf {
        self.config.join("update-apply")
    }
    fn trial(&self) -> PathBuf {
        self.config.join("update-trial.json")
    }
    fn backup(&self) -> PathBuf {
        self.base.join("recovery/previous")
    }
    pub fn enabled(&self) -> bool {
        self.active().is_file()
            && self.base.join("recovery/filemint").is_file()
            && key(&self.config).is_ok()
    }
    pub fn is_trial(&self) -> bool {
        self.trial().exists()
    }
    pub fn status(&self) -> Status {
        Status {
            version: env!("CARGO_PKG_VERSION"),
            enabled: self.enabled(),
            pending: load::<Package>(&self.package())
                .ok()
                .and_then(|p| verify_manifest(&self.config, &p).ok())
                .map(|m| m.version),
            trial: self.is_trial(),
        }
    }
    fn client() -> io::Result<reqwest::blocking::Client> {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(90))
            .connect_timeout(Duration::from_secs(10))
            .user_agent("FileMint-updater/1")
            .redirect(reqwest::redirect::Policy::custom(|a| {
                if a.previous().len() >= 5
                    || a.url().scheme() != "https"
                    || !matches!(
                        a.url().host_str(),
                        Some(
                            "github.com"
                                | "release-assets.githubusercontent.com"
                                | "objects.githubusercontent.com"
                                | "github-releases.githubusercontent.com"
                        )
                    )
                {
                    a.error("unsupported redirect")
                } else {
                    a.follow()
                }
            }))
            .build()
            .map_err(other)
    }
    fn download(client: &reqwest::blocking::Client, name: &str, limit: u64) -> io::Result<Vec<u8>> {
        let response = client
            .get(format!("{PREFIX}{name}"))
            .send()
            .and_then(|r| r.error_for_status())
            .map_err(other)?;
        if response.content_length().is_some_and(|n| n > limit) {
            return Err(invalid("release asset too large"));
        }
        let mut data = Vec::new();
        response.take(limit + 1).read_to_end(&mut data)?;
        if data.len() as u64 > limit {
            return Err(invalid("release asset too large"));
        }
        Ok(data)
    }
    pub fn stage_online(&self) -> io::Result<Manifest> {
        let _lock = self.gate.lock().map_err(|_| other("update lock"))?;
        if !self.enabled() || self.is_trial() || self.apply().exists() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let client = Self::client()?;
        let raw = Self::download(&client, &format!("{ASSET}.manifest.json"), 8192)?;
        let signature = String::from_utf8(Self::download(&client, &format!("{ASSET}.sig"), 256)?)
            .map_err(other)?;
        let p = Package {
            manifest: STANDARD.encode(raw),
            signature,
        };
        let m = verify_manifest(&self.config, &p)?;
        if semver::Version::parse(&m.version).map_err(other)?
            <= semver::Version::parse(env!("CARGO_PKG_VERSION")).map_err(other)?
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let data = Self::download(&client, ASSET, m.size)?;
        verify_binary(&m, &data)?;
        atomic(&self.next(), &data, 0o755)?;
        json(&self.package(), &p)?;
        Ok(m)
    }
    fn verified_pending(&self) -> io::Result<Manifest> {
        let p: Package = load(&self.package())?;
        let m = verify_manifest(&self.config, &p)?;
        verify_binary(&m, &read_limited(&self.next(), MAX_BINARY)?)?;
        Ok(m)
    }
    pub fn request_apply(&self) -> io::Result<Manifest> {
        let _lock = self.gate.lock().map_err(|_| other("update lock"))?;
        if !self.enabled() || self.is_trial() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let m = self.verified_pending()?;
        if semver::Version::parse(&m.version).map_err(other)?
            <= semver::Version::parse(env!("CARGO_PKG_VERSION")).map_err(other)?
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        atomic(&self.apply(), b"apply\n", 0o600)?;
        Ok(m)
    }
    fn backup_state(&self) -> io::Result<String> {
        let backup = self.backup();
        fs::create_dir_all(&backup)?;
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o700))?;
        let active = read_limited(&self.active(), MAX_BINARY)?;
        atomic(&backup.join("filemint"), &active, 0o755)?;
        for name in MANAGED_CONFIG {
            let src = self.config.join(name);
            let dst = backup.join(name);
            match fs::symlink_metadata(&src) {
                Ok(m) if m.is_file() => atomic(&dst, &fs::read(&src)?, 0o600)?,
                Ok(_) => return Err(invalid("invalid config file type")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => remove(&dst)?,
                Err(e) => return Err(e),
            }
        }
        Ok(sha(&active))
    }
    pub fn pre(&self) -> io::Result<()> {
        if self.is_trial() {
            self.rollback()?;
            return Ok(());
        }
        if !self.apply().exists() {
            return Ok(());
        }
        let m = match self.verified_pending() {
            Ok(m) => m,
            Err(e) => {
                remove(&self.apply())?;
                eprintln!("FileMint update rejected: {e}");
                return Ok(());
            }
        };
        let previous = self.backup_state()?;
        json(
            &self.trial(),
            &Trial {
                version: m.version,
                sha256: m.sha256,
                previous,
            },
        )?;
        remove(&self.apply())?;
        fs::rename(self.next(), self.active())?;
        fs::File::open(&self.base)?.sync_all()?;
        remove(&self.package())?;
        Ok(())
    }
    pub fn rollback(&self) -> io::Result<()> {
        if !self.is_trial() {
            return Ok(());
        }
        let trial: Trial = load(&self.trial())?;
        let backup = self.backup();
        let data = read_limited(&backup.join("filemint"), MAX_BINARY)?;
        if sha(&data) != trial.previous {
            return Err(invalid("recovery binary digest mismatch"));
        }
        atomic(&self.active(), &data, 0o755)?;
        for name in MANAGED_CONFIG {
            let src = backup.join(name);
            let dst = self.config.join(name);
            match fs::symlink_metadata(&src) {
                Ok(m) if m.is_file() => atomic(&dst, &fs::read(src)?, 0o600)?,
                Ok(_) => return Err(invalid("invalid recovery state")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => remove(&dst)?,
                Err(e) => return Err(e),
            }
        }
        remove(&self.apply())?;
        remove(&self.package())?;
        remove(&self.trial())?;
        eprintln!("FileMint update rolled back");
        Ok(())
    }
    pub fn health(&self, port: u16) -> io::Result<()> {
        if !self.is_trial() {
            return Ok(());
        }
        let trial: Trial = load(&self.trial())?;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let until = Instant::now() + Duration::from_secs(12);
        while Instant::now() < until {
            let ready = (|| -> io::Result<bool> {
                let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
                s.set_read_timeout(Some(Duration::from_secs(1)))?;
                s.write_all(
                    format!("GET /version HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )?;
                let mut response = String::new();
                s.take(8192).read_to_string(&mut response)?;
                Ok(response.starts_with("HTTP/1.1 200 ")
                    && response
                        .split_once("\r\n\r\n")
                        .is_some_and(|(_, body)| body.trim() == trial.version))
            })()
            .unwrap_or(false);
            if ready {
                // Verify the active file at the moment the candidate reports its version.
                // A digest mismatch is a terminal failure, not a transient readiness delay.
                if sha(&read_limited(&self.active(), MAX_BINARY)?) != trial.sha256 {
                    return Err(other("candidate digest mismatch"));
                }
                remove(&self.trial())?;
                eprintln!("FileMint update healthy: {}", trial.version);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Err(other("candidate health check failed"))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    #[test]
    fn signed_manifest_and_rollback() {
        let base =
            std::env::temp_dir().join(format!("filemint-update-test-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(base.clone());
        let config = base.join("config");
        fs::create_dir(&config).unwrap();
        let key = SigningKey::from_bytes(&[42u8; 32]);
        fs::write(
            config.join("update.pub"),
            STANDARD.encode(key.verifying_key().to_bytes()),
        )
        .unwrap();
        let mut payload = vec![0u8; 128];
        payload[..6].copy_from_slice(b"\x7fELF\x02\x01");
        payload[18] = 62;
        let m = Manifest {
            format: 1,
            version: "9.0.0".into(),
            target: "x86_64-unknown-linux-musl".into(),
            size: payload.len() as u64,
            sha256: sha(&payload),
            commit: "a".repeat(40),
        };
        let raw = serde_json::to_vec(&m).unwrap();
        let mut p = Package {
            manifest: STANDARD.encode(&raw),
            signature: STANDARD.encode(key.sign(&raw).to_bytes()),
        };
        assert!(verify_manifest(&config, &p).is_ok());
        assert!(verify_binary(&m, &payload).is_ok());
        let orig = p.signature.clone();
        p.signature = STANDARD.encode([0u8; 64]);
        assert!(verify_manifest(&config, &p).is_err());
        p.signature = orig;
        let u = Updater::new(base.clone(), config.clone());
        fs::write(u.active(), b"old binary fixture").unwrap();
        fs::write(config.join("roots.json"), b"old").unwrap();
        atomic(&u.next(), &payload, 0o755).unwrap();
        json(&u.package(), &p).unwrap();
        atomic(&u.apply(), b"apply", 0o600).unwrap();
        u.pre().unwrap();
        assert!(u.is_trial());
        assert_eq!(fs::read(u.active()).unwrap(), payload);
        fs::write(config.join("roots.json"), b"changed").unwrap();
        fs::write(config.join("filemint.db"), b"new").unwrap();
        u.rollback().unwrap();
        assert!(!u.is_trial());
        assert_eq!(fs::read(u.active()).unwrap(), b"old binary fixture");
        assert_eq!(fs::read(config.join("roots.json")).unwrap(), b"old");
        assert!(!config.join("filemint.db").exists());
    }
}
