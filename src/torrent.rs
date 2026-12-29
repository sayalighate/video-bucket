//! Torrent downloads (magnet links or .torrent URLs) via librqbit.
use anyhow::Result;
use std::path::{Path, PathBuf};

const VIDEO_EXTS: [&str; 9] = ["mp4", "mkv", "avi", "mov", "webm", "m4v", "ts", "flv", "wmv"];

pub fn is_video_file(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Largest video file below `dir`, which is what a movie torrent is really about.
pub fn pick_video(dir: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, best: &mut Option<(u64, PathBuf)>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, best);
            } else if is_video_file(&p) {
                let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                if best.as_ref().is_none_or(|(l, _)| len > *l) {
                    *best = Some((len, p));
                }
            }
        }
    }
    let mut best = None;
    walk(dir, &mut best);
    best.map(|(_, p)| p)
}

#[cfg(feature = "torrent")]
pub async fn download(
    source: &str,
    dir: &Path,
    reserve: u64,
    progress: impl Fn(u64, u64),
) -> Result<PathBuf> {
    use crate::storage;
    use anyhow::{anyhow, bail, Context};
    use librqbit::{AddTorrent, AddTorrentOptions, Session};
    use std::time::Duration;

    let session = Session::new(dir.to_path_buf())
        .await
        .context("could not start torrent session")?;
    let result = async {
        let opts = AddTorrentOptions {
            overwrite: true,
            ..Default::default()
        };
        let handle = session
            .add_torrent(AddTorrent::from_url(source), Some(opts))
            .await
            .context("could not add torrent")?
            .into_handle()
            .ok_or_else(|| anyhow!("torrent was not started"))?;
        let mut checked_size = false;
        loop {
            let st = handle.stats();
            if st.total_bytes > 0 {
                if !checked_size {
                    checked_size = true;
                    let free = storage::disk_info(dir)?.free;
                    storage::check_upload(free, Some(st.total_bytes), reserve)?;
                }
                progress(st.progress_bytes, st.total_bytes);
            }
            if st.finished {
                break;
            }
            if storage::disk_info(dir)?.free < reserve {
                bail!("disk is nearly full, torrent stopped");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        pick_video(dir).ok_or_else(|| anyhow!("torrent contains no video file"))
    }
    .await;
    session.stop().await;
    result
}

#[cfg(not(feature = "torrent"))]
pub async fn download(_: &str, _: &Path, _: u64, _: impl Fn(u64, u64)) -> Result<PathBuf> {
    anyhow::bail!("this build has no torrent support")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_extensions() {
        assert!(is_video_file(Path::new("a/b.MKV")));
        assert!(is_video_file(Path::new("x.mp4")));
        assert!(!is_video_file(Path::new("readme.txt")));
        assert!(!is_video_file(Path::new("noext")));
    }

    #[test]
    fn picks_largest_video_recursively() {
        let t = tempfile::tempdir().unwrap();
        let sub = t.path().join("Movie");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("big.mkv"), vec![0u8; 500]).unwrap();
        std::fs::write(sub.join("sample.mp4"), vec![0u8; 50]).unwrap();
        std::fs::write(sub.join("huge.nfo"), vec![0u8; 5000]).unwrap();
        assert_eq!(pick_video(t.path()).unwrap(), sub.join("big.mkv"));
        assert!(pick_video(&sub.join("nothing")).is_none());
    }
}
