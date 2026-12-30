//! Video metadata kept as one `meta.json` per video directory.
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Subtitle {
    /// File name stem inside `subs/`, for example `s0` or `u1a2b3c`.
    pub id: String,
    pub label: String,
    pub lang: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioTrack {
    pub label: String,
    pub lang: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub duration_secs: f64,
    pub size_bytes: u64,
    pub created_at: u64,
    /// Video rendition names, for example `["480p", "720p"]` or `["source"]`.
    pub renditions: Vec<String>,
    pub has_thumb: bool,
    /// Only filled when the file has several audio tracks.
    #[serde(default)]
    pub audio_tracks: Vec<AudioTrack>,
    #[serde(default)]
    pub subtitles: Vec<Subtitle>,
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    /// Serializes read-modify-write cycles on meta.json.
    lock: Arc<Mutex<()>>,
}

pub fn is_valid_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn new_id() -> String {
    use rand::RngCore;
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

impl Store {
    pub fn new(root: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        Ok(Store {
            root,
            lock: Arc::default(),
        })
    }

    pub fn root(&self) -> &PathBuf {
        &self.root
    }

    pub fn video_dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    pub fn save(&self, v: &Video) -> io::Result<()> {
        if !is_valid_id(&v.id) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid video id"));
        }
        let dir = self.video_dir(&v.id);
        fs::create_dir_all(&dir)?;
        let tmp = dir.join("meta.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(v)?)?;
        fs::rename(tmp, dir.join("meta.json"))
    }

    pub fn get(&self, id: &str) -> Option<Video> {
        if !is_valid_id(id) {
            return None;
        }
        let bytes = fs::read(self.video_dir(id).join("meta.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Change a video's metadata atomically. Returns None when the video does not exist.
    pub fn update<R>(&self, id: &str, f: impl FnOnce(&mut Video) -> R) -> io::Result<Option<R>> {
        let _guard = self.lock.lock().unwrap();
        let Some(mut v) = self.get(id) else {
            return Ok(None);
        };
        let out = f(&mut v);
        self.save(&v)?;
        Ok(Some(out))
    }

    /// Newest first.
    pub fn list(&self) -> Vec<Video> {
        let mut out: Vec<Video> = fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| self.get(&e.file_name().to_string_lossy()))
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// Returns false when the video does not exist.
    pub fn delete(&self, id: &str) -> io::Result<bool> {
        if !is_valid_id(id) || !self.video_dir(id).exists() {
            return Ok(false);
        }
        fs::remove_dir_all(self.video_dir(id))?;
        Ok(true)
    }

    /// Remove directories left behind by interrupted uploads (no `meta.json`).
    pub fn remove_incomplete(&self) -> usize {
        let mut n = 0;
        for e in fs::read_dir(&self.root).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() && !p.join("meta.json").exists() && fs::remove_dir_all(&p).is_ok() {
                n += 1;
            }
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str, created: u64) -> Video {
        Video {
            id: id.into(),
            title: format!("t-{id}"),
            duration_secs: 12.5,
            size_bytes: 100,
            created_at: created,
            renditions: vec!["720p".into()],
            has_thumb: true,
            audio_tracks: vec![],
            subtitles: vec![],
        }
    }

    #[test]
    fn id_validation() {
        assert!(is_valid_id(&new_id()));
        assert!(!is_valid_id("../etc/passwd"));
        assert!(!is_valid_id("0123456789ABCDEF"));
        assert!(!is_valid_id("short"));
    }

    #[test]
    fn save_get_list_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Store::new(tmp.path().join("videos")).unwrap();
        s.save(&video("aaaaaaaaaaaaaaaa", 1)).unwrap();
        s.save(&video("bbbbbbbbbbbbbbbb", 2)).unwrap();
        assert_eq!(s.get("aaaaaaaaaaaaaaaa"), Some(video("aaaaaaaaaaaaaaaa", 1)));
        let ids: Vec<_> = s.list().into_iter().map(|v| v.id).collect();
        assert_eq!(ids, ["bbbbbbbbbbbbbbbb", "aaaaaaaaaaaaaaaa"]);
        assert!(s.delete("aaaaaaaaaaaaaaaa").unwrap());
        assert!(!s.delete("aaaaaaaaaaaaaaaa").unwrap());
        assert_eq!(s.list().len(), 1);
    }

    #[test]
    fn update_changes_meta_and_reports_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Store::new(tmp.path().join("videos")).unwrap();
        s.save(&video("aaaaaaaaaaaaaaaa", 1)).unwrap();
        let n = s
            .update("aaaaaaaaaaaaaaaa", |v| {
                v.title = "New".into();
                v.subtitles.push(Subtitle {
                    id: "s0".into(),
                    label: "English".into(),
                    lang: "en".into(),
                });
                v.subtitles.len()
            })
            .unwrap();
        assert_eq!(n, Some(1));
        assert_eq!(s.get("aaaaaaaaaaaaaaaa").unwrap().title, "New");
        assert_eq!(s.update("bbbbbbbbbbbbbbbb", |_| ()).unwrap(), None);
    }

    #[test]
    fn old_meta_without_new_fields_still_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Store::new(tmp.path().join("videos")).unwrap();
        let dir = s.video_dir("aaaaaaaaaaaaaaaa");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("meta.json"), r#"{"id":"aaaaaaaaaaaaaaaa","title":"t","duration_secs":1.0,"size_bytes":1,"created_at":1,"renditions":[],"has_thumb":false}"#).unwrap();
        let v = s.get("aaaaaaaaaaaaaaaa").unwrap();
        assert!(v.subtitles.is_empty() && v.audio_tracks.is_empty());
    }

    #[test]
    fn rejects_path_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Store::new(tmp.path().join("videos")).unwrap();
        assert!(s.get("../").is_none());
        assert!(!s.delete("..").unwrap());
        assert!(s.save(&video("../evil", 0)).is_err());
    }

    #[test]
    fn cleans_incomplete_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Store::new(tmp.path().join("videos")).unwrap();
        s.save(&video("aaaaaaaaaaaaaaaa", 1)).unwrap();
        fs::create_dir_all(s.video_dir("cccccccccccccccc")).unwrap();
        assert_eq!(s.remove_incomplete(), 1);
        assert_eq!(s.list().len(), 1);
    }
}
