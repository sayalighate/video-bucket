//! Runtime configuration, read from `VB_*` environment variables.
use anyhow::{bail, Result};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscodeMode {
    /// Remux without re-encoding when the source is browser-compatible, else build a quality ladder.
    Auto,
    /// Always build an adaptive quality ladder.
    Ladder,
    /// Remux when possible (same as Auto, kept for explicitness).
    Copy,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub data_dir: PathBuf,
    pub bind: String,
    pub admin_hash: String,
    /// Free space that must always remain on the disk.
    pub reserve_bytes: u64,
    /// Show a warning when free space drops below this percentage.
    pub warn_percent: f64,
    pub ffmpeg: String,
    pub ffprobe: String,
    pub transcode: TranscodeMode,
    /// Highest rendition height produced when encoding.
    pub max_height: u32,
    pub session_ttl_secs: u64,
}

const GIB: u64 = 1024 * 1024 * 1024;

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let admin_hash = match get("VB_ADMIN_HASH") {
            Some(h) if !h.trim().is_empty() => h.trim().to_string(),
            _ => bail!("VB_ADMIN_HASH is required (create one with `video-bucket hash-password`)"),
        };
        let num = |key: &str, default: f64| -> Result<f64> {
            match get(key) {
                Some(v) => v
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| anyhow::anyhow!("{key} must be a number")),
                None => Ok(default),
            }
        };
        let transcode = match get("VB_TRANSCODE").as_deref().map(str::trim) {
            None | Some("") | Some("auto") => TranscodeMode::Auto,
            Some("ladder") => TranscodeMode::Ladder,
            Some("copy") => TranscodeMode::Copy,
            Some(other) => bail!("VB_TRANSCODE must be auto, ladder or copy (got {other})"),
        };
        let warn_percent = num("VB_WARN_PERCENT", 10.0)?;
        if !(0.0..=100.0).contains(&warn_percent) {
            bail!("VB_WARN_PERCENT must be between 0 and 100");
        }
        Ok(Config {
            data_dir: PathBuf::from(get("VB_DATA_DIR").unwrap_or_else(|| "data".into())),
            bind: get("VB_BIND").unwrap_or_else(|| "127.0.0.1:8095".into()),
            admin_hash,
            reserve_bytes: (num("VB_RESERVE_GB", 2.0)? * GIB as f64) as u64,
            warn_percent,
            ffmpeg: get("VB_FFMPEG").unwrap_or_else(|| "ffmpeg".into()),
            ffprobe: get("VB_FFPROBE").unwrap_or_else(|| "ffprobe".into()),
            transcode,
            max_height: num("VB_MAX_HEIGHT", 1080.0)? as u32,
            session_ttl_secs: num("VB_SESSION_HOURS", 24.0)? as u64 * 3600,
        })
    }

    pub fn videos_dir(&self) -> PathBuf {
        self.data_dir.join("videos")
    }
    /// Password hash saved by uth.change_password. Overrides VB_ADMIN_HASH when present.
    pub fn admin_hash_file(&self) -> PathBuf {
        self.data_dir.join("admin.hash")
    }
    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn requires_admin_hash() {
        assert!(Config::from_lookup(lookup(&[])).is_err());
    }

    #[test]
    fn defaults() {
        let c = Config::from_lookup(lookup(&[("VB_ADMIN_HASH", "x")])).unwrap();
        assert_eq!(c.bind, "127.0.0.1:8095");
        assert_eq!(c.reserve_bytes, 2 * GIB);
        assert_eq!(c.transcode, TranscodeMode::Auto);
        assert_eq!(c.max_height, 1080);
    }

    #[test]
    fn overrides_and_validation() {
        let c = Config::from_lookup(lookup(&[
            ("VB_ADMIN_HASH", "x"),
            ("VB_TRANSCODE", "ladder"),
            ("VB_RESERVE_GB", "0.5"),
            ("VB_MAX_HEIGHT", "720"),
        ]))
        .unwrap();
        assert_eq!(c.transcode, TranscodeMode::Ladder);
        assert_eq!(c.reserve_bytes, GIB / 2);
        assert_eq!(c.max_height, 720);
        assert!(Config::from_lookup(lookup(&[("VB_ADMIN_HASH", "x"), ("VB_TRANSCODE", "bogus")])).is_err());
        assert!(Config::from_lookup(lookup(&[("VB_ADMIN_HASH", "x"), ("VB_WARN_PERCENT", "150")])).is_err());
        assert!(Config::from_lookup(lookup(&[("VB_ADMIN_HASH", "x"), ("VB_RESERVE_GB", "abc")])).is_err());
    }
}
