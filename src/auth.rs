use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

fn valid_length(value: &str) -> bool {
    value.chars().count() >= 6 && value.len() <= 1024
}

const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
pub struct Auth {
    hash: Mutex<Option<String>>,
    path: PathBuf,
    sessions: Mutex<HashMap<String, (String, Instant)>>,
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
pub fn make_hash(value: &str) -> Result<String, Box<dyn std::error::Error>> {
    if !valid_length(value) {
        return Err("invalid password length".into());
    }
    let salt = SaltString::encode_b64(&random_bytes::<16>()?)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let hash = Argon2::default()
        .hash_password(value.as_bytes(), &salt)
        .map_err(|e| io::Error::other(e.to_string()))?
        .to_string();
    Ok(hash)
}
pub fn verify_hash(stored: &str, value: &str) -> bool {
    if value.len() > 1024 {
        return false;
    }
    PasswordHash::new(stored).is_ok_and(|hash| {
        Argon2::default()
            .verify_password(value.as_bytes(), &hash)
            .is_ok()
    })
}
fn persist(path: &Path, value: &str) -> Result<String, Box<dyn std::error::Error>> {
    if !valid_length(value) {
        return Err("password must contain at least 6 characters and at most 1024 bytes".into());
    }
    let hash = make_hash(value)?;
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
        if !valid_length(value) {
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
        let stored = self
            .hash
            .lock()
            .map_err(|_| 500u16)?
            .clone()
            .ok_or(428u16)?;
        self.login_named("admin", password, &stored)
    }
    pub fn verify_admin(&self, value: &str) -> bool {
        self.hash
            .lock()
            .is_ok_and(|h| h.as_ref().is_some_and(|hash| verify_hash(hash, value)))
    }
    pub fn login_named(&self, name: &str, value: &str, stored: &str) -> Result<String, u16> {
        {
            let mut last = self.last_attempt.lock().map_err(|_| 500u16)?;
            let now = Instant::now();
            if last.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)) {
                return Err(429);
            }
            *last = Some(now);
        }
        if !verify_hash(stored, value) {
            return Err(401);
        }
        let bytes = random_bytes::<32>().map_err(|_| 500u16)?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut sessions = self.sessions.lock().map_err(|_| 500u16)?;
        let now = Instant::now();
        sessions.retain(|_, (_, t)| *t > now);
        if sessions.len() >= 128 {
            return Err(429);
        }
        sessions.insert(token.clone(), (name.to_owned(), now + SESSION_TTL));
        Ok(token)
    }
    pub fn principal(&self, token: &str) -> Option<String> {
        if token.len() != 64 {
            return None;
        }
        self.sessions
            .lock()
            .ok()?
            .get(token)
            .filter(|(_, t)| *t > Instant::now())
            .map(|(n, _)| n.clone())
    }
    #[cfg(test)]
    pub fn valid(&self, token: &str) -> bool {
        self.principal(token).is_some()
    }
    pub fn revoke_user(&self, name: &str) {
        if let Ok(mut s) = self.sessions.lock() {
            s.retain(|_, (n, _)| n != name);
        }
    }
    pub fn logout(&self, token: &str) {
        if let Ok(mut s) = self.sessions.lock() {
            s.remove(token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn minimum_length_inclusive() {
        assert!(!valid_length("abcde"));
        assert!(valid_length("abcdef"));
        assert!(valid_length("1234567"));
        assert!(!valid_length("中文测试"));
        assert!(valid_length("中文六位测试"));
        assert!(!valid_length(&"a".repeat(1025)));
    }
    #[test]
    fn first_run_and_session_lifecycle() {
        let base = std::env::temp_dir().join(format!("filemint-auth-test-{}", std::process::id()));
        std::fs::create_dir(&base).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(base.clone());
        let path = base.join("test.hash");
        let value: String = random_bytes::<24>()
            .unwrap()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let auth = Auth::new(&path).unwrap();
        assert!(auth.needs_setup());
        auth.setup(&value).unwrap();
        assert!(!auth.needs_setup());
        assert_eq!(auth.setup(&value), Err(409));
        let token = auth.login(&value).unwrap();
        assert!(auth.valid(&token));
        auth.logout(&token);
        assert!(!auth.valid(&token));
        let restarted = Auth::new(&path).unwrap();
        assert!(!restarted.needs_setup());
        assert!(!restarted.valid(&token));
        assert!(restarted.login(&value).is_ok());
    }
}
