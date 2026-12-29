//! Admin authentication: argon2 password check and in-memory session tokens.
use argon2::password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use rand::RngCore;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_FAILS: usize = 5;
const FAIL_WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub enum AuthError {
    Invalid,
    Locked,
}

pub struct Auth {
    hash: String,
    ttl: Duration,
    sessions: Mutex<HashMap<String, Instant>>,
    fails: Mutex<VecDeque<Instant>>,
}

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("hashing failed: {e}"))
}

impl Auth {
    pub fn new(hash: String, ttl: Duration) -> Self {
        Auth {
            hash,
            ttl,
            sessions: Mutex::default(),
            fails: Mutex::default(),
        }
    }

    /// Verify the password and return a new session token.
    /// Five failures within a minute lock logins for the rest of that minute.
    pub fn login(&self, password: &str) -> Result<String, AuthError> {
        let now = Instant::now();
        {
            let mut fails = self.fails.lock().unwrap();
            while fails
                .front()
                .is_some_and(|t| now.duration_since(*t) > FAIL_WINDOW)
            {
                fails.pop_front();
            }
            if fails.len() >= MAX_FAILS {
                return Err(AuthError::Locked);
            }
        }
        let ok = PasswordHash::new(&self.hash)
            .map(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
            .unwrap_or(false);
        if !ok {
            self.fails.lock().unwrap().push_back(now);
            return Err(AuthError::Invalid);
        }
        self.fails.lock().unwrap().clear();
        let mut raw = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw);
        let token = hex::encode(raw);
        let mut s = self.sessions.lock().unwrap();
        s.retain(|_, exp| *exp > now);
        s.insert(token.clone(), now + self.ttl);
        Ok(token)
    }

    pub fn is_valid(&self, token: &str) -> bool {
        let mut s = self.sessions.lock().unwrap();
        match s.get(token) {
            Some(exp) if *exp > Instant::now() => true,
            Some(_) => {
                s.remove(token);
                false
            }
            None => false,
        }
    }

    pub fn logout(&self, token: &str) {
        self.sessions.lock().unwrap().remove(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(ttl: Duration) -> Auth {
        Auth::new(hash_password("hunter2").unwrap(), ttl)
    }

    #[test]
    fn login_and_logout() {
        let a = auth(Duration::from_secs(60));
        assert_eq!(a.login("wrong"), Err(AuthError::Invalid));
        let t = a.login("hunter2").unwrap();
        assert_eq!(t.len(), 64);
        assert!(a.is_valid(&t));
        assert!(!a.is_valid("nope"));
        a.logout(&t);
        assert!(!a.is_valid(&t));
    }

    #[test]
    fn tokens_are_unique() {
        let a = auth(Duration::from_secs(60));
        assert_ne!(a.login("hunter2").unwrap(), a.login("hunter2").unwrap());
    }

    #[test]
    fn tokens_expire() {
        let a = auth(Duration::from_millis(1));
        let t = a.login("hunter2").unwrap();
        std::thread::sleep(Duration::from_millis(10));
        assert!(!a.is_valid(&t));
    }

    #[test]
    fn locks_after_repeated_failures() {
        let a = auth(Duration::from_secs(60));
        for _ in 0..MAX_FAILS {
            assert_eq!(a.login("bad"), Err(AuthError::Invalid));
        }
        assert_eq!(a.login("hunter2"), Err(AuthError::Locked));
    }

    #[test]
    fn bad_stored_hash_never_logs_in() {
        let a = Auth::new("garbage".into(), Duration::from_secs(60));
        assert_eq!(a.login("anything"), Err(AuthError::Invalid));
    }
}
