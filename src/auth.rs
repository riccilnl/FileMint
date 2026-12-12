use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
pub struct Auth {
    hash: String,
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
    if !(12..=1024).contains(&password.len()) {
        return Err("password must be 12–1024 bytes".into());
    }
    let salt = SaltString::encode_b64(&random_bytes::<16>()?)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| io::Error::other(e.to_string()))?
        .to_string();
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    out.write_all(hash.as_bytes())?;
    out.sync_all()?;
    Ok(())
}
impl Auth {
    pub fn new(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let hash = std::fs::read_to_string(path)?;
        PasswordHash::new(hash.trim()).map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self {
            hash: hash.trim().to_owned(),
            sessions: Mutex::new(HashMap::new()),
            last_attempt: Mutex::new(None),
        })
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
        let hash = PasswordHash::new(&self.hash).map_err(|_| 500u16)?;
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
