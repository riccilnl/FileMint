use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
pub struct Auth {
    hash: Mutex<Option<String>>,
    path: PathBuf,
    sessions: Mutex<HashMap<String, Instant>>,
    last_attempt: Mutex<Option<Instant>>,
}
fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut buf = [0; N];
    getrandom::fill(&mut buf).map_err(|_| io::Error::other("system random unavailable"))?;
    Ok(buf)
}
pub fn init(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut password = String::new();
    io::stdin().take(4097).read_to_string(&mut password)?;
    let password = password.trim_end_matches(['\r', '\n']);
    persist(path, password)?;
    Ok(())
}
fn persist(path: &Path, value: &str) -> Result<String, Box<dyn std::error::Error>> {
    if !(12..=1024).contains(&value.len()) {
        return Err("password must be 12–1024 bytes".into());
    }
    let salt = SaltString::encode_b64(&random_bytes::<16>()?)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let hash = Argon2::default()
        .hash_password(value.as_bytes(), &salt)
        .map_err(|e| io::Error::other(e.to_string()))?
        .to_string();
    let suffix: String = random_bytes::<16>()?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let temp = path.with_extension(format!("tmp-{suffix}"));
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| -> io::Result<()> {
        out.write_all(hash.as_bytes())?;
        out.sync_all()?;
        std::fs::hard_link(&temp, path)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&temp);
    result?;
    Ok(hash)
}
impl Auth {
    pub fn new(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let hash = match std::fs::read_to_string(path) {
            Ok(hash) => {
                PasswordHash::new(hash.trim()).map_err(|e| io::Error::other(e.to_string()))?;
                Some(hash.trim().to_owned())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            hash: Mutex::new(hash),
            path: path.to_owned(),
            sessions: Mutex::new(HashMap::new()),
            last_attempt: Mutex::new(None),
        })
    }
    pub fn needs_setup(&self) -> bool {
        self.hash.lock().is_ok_and(|h| h.is_none())
    }
    pub fn setup(&self, value: &str) -> Result<(), u16> {
        if !(12..=1024).contains(&value.len()) {
            return Err(400);
        }
        let mut hash = self.hash.lock().map_err(|_| 500u16)?;
        if hash.is_some() {
            return Err(409);
        }
        *hash = Some(persist(&self.path, value).map_err(|_| 500u16)?);
        Ok(())
    }
    pub fn login(&self, password: &str) -> Result<String, u16> {
        if password.len() > 1024 {
            return Err(401);
        }
        {
            let mut last = self.last_attempt.lock().map_err(|_| 500u16)?;
            let now = Instant::now();
            if last.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)) {
                return Err(429);
            }
            *last = Some(now);
        }
        let stored = self
            .hash
            .lock()
            .map_err(|_| 500u16)?
            .clone()
            .ok_or(428u16)?;
        let hash = PasswordHash::new(&stored).map_err(|_| 500u16)?;
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .map_err(|_| 401u16)?;
        let bytes = random_bytes::<32>().map_err(|_| 500u16)?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut sessions = self.sessions.lock().map_err(|_| 500u16)?;
        let now = Instant::now();
        sessions.retain(|_, t| *t > now);
        if sessions.len() >= 128 {
            return Err(429);
        }
        sessions.insert(token.clone(), now + SESSION_TTL);
        Ok(token)
    }
    pub fn valid(&self, token: &str) -> bool {
        token.len() == 64
            && self
                .sessions
                .lock()
                .is_ok_and(|s| s.get(token).is_some_and(|t| *t > Instant::now()))
    }
    pub fn logout(&self, token: &str) {
        if let Ok(mut s) = self.sessions.lock() {
            s.remove(token);
        }
    }
}
