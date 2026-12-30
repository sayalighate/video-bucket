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
    hash: Mutex<String>,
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
            hash: Mutex::new(hash),
            ttl,
            sessions: Mutex::default(),
            fails: Mutex::default(),
        }
    }

    /// Check a password against the stored hash.
    /// Five failures within a minute lock all password checks for the rest of that minute.
    pub fn check_password(&self, password: &str) -> Result<(), AuthError> {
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
        let stored = self.hash.lock().unwrap().clone();
        let ok = PasswordHash::new(&stored)
            .map(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
            .unwrap_or(false);
        if !ok {
            self.fails.lock().unwrap().push_back(now);
            return Err(AuthError::Invalid);
        }
        self.fails.lock().unwrap().clear();
        Ok(())
    }

    /// Verify the password and return a new session token.
    pub fn login(&self, password: &str) -> Result<String, AuthError> {
        self.check_password(password)?;
        let now = Instant::now();
        let mut raw = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw);
        let token = hex::encode(raw);
        let mut s = self.sessions.lock().unwrap();
        s.retain(|_, exp| *exp > now);
        s.insert(token.clone(), now + self.ttl);
        Ok(token)
    }

    /// Verify the current password and hash the new one. Nothing changes until `apply_hash`.
    pub fn prepare_change(&self, current: &str, new: &str) -> Result<String, AuthError> {
        self.check_password(current)?;
        hash_password(new).map_err(|_| AuthError::Invalid)
    }

    /// Switch to a new password hash and sign out every session except `keep_token`.
    pub fn apply_hash(&self, new_hash: String, keep_token: Option<&str>) {
        *self.hash.lock().unwrap() = new_hash;
        self.sessions
            .lock()
            .unwrap()
            .retain(|t, _| Some(t.as_str()) == keep_token);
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
    fn change_password_replaces_hash_and_drops_other_sessions() {
        let a = auth(Duration::from_secs(60));
        let mine = a.login("hunter2").unwrap();
        let other = a.login("hunter2").unwrap();
        assert_eq!(a.prepare_change("wrong", "newpassword1"), Err(AuthError::Invalid));
        let h = a.prepare_change("hunter2", "newpassword1").unwrap();
        assert!(a.login("hunter2").is_ok(), "nothing changes before apply");
        a.apply_hash(h, Some(&mine));
        assert!(a.is_valid(&mine));
        assert!(!a.is_valid(&other));
        assert_eq!(a.login("hunter2"), Err(AuthError::Invalid));
        assert!(a.login("newpassword1").is_ok());
    }

    #[test]
    fn wrong_current_password_counts_towards_lockout() {
        let a = auth(Duration::from_secs(60));
        for _ in 0..MAX_FAILS {
            assert_eq!(a.prepare_change("bad", "newpassword1"), Err(AuthError::Invalid));
        }
        assert_eq!(
            a.prepare_change("hunter2", "newpassword1"),
            Err(AuthError::Locked)
        );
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
