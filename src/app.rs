//! Shared application state and the upload pipeline (download, convert, publish).
use crate::config::Config;
use crate::jobs::{JobState, Jobs};
use crate::store::{self, Store, Video};
use crate::{auth::Auth, sources, storage, torrent, transcode};
use anyhow::{bail, Context, Result};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use url::Url;

pub struct Inner {
    pub cfg: Config,
    pub store: Store,
    pub jobs: Jobs,
    pub auth: Auth,
    pub http: reqwest::Client,
    /// Only one conversion runs at a time to protect a small server.
    pub slot: Semaphore,
}

pub type AppState = Arc<Inner>;

pub fn build_state(cfg: Config) -> Result<AppState> {
    std::fs::create_dir_all(cfg.tmp_dir())?;
    // Anything in tmp belongs to a job that died with the previous process.
    let _ = std::fs::remove_dir_all(cfg.tmp_dir());
    std::fs::create_dir_all(cfg.tmp_dir())?;
    let store = Store::new(cfg.videos_dir())?;
    let removed = store.remove_incomplete();
    if removed > 0 {
        tracing::info!("removed {removed} incomplete upload(s)");
    }
    let http = reqwest::Client::builder()
        .user_agent(concat!("video-bucket/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()?;
    let admin_hash = std::fs::read_to_string(cfg.admin_hash_file())
        .ok()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| cfg.admin_hash.clone());
    let auth = Auth::new(admin_hash, Duration::from_secs(cfg.session_ttl_secs));
    Ok(Arc::new(Inner {
        cfg,
        store,
        jobs: Jobs::default(),
        auth,
        http,
        slot: Semaphore::new(1),
    }))
}

#[derive(Clone, Debug)]
pub enum Source {
    Url(Url),
    Torrent(String),
}

impl Source {
    pub fn kind(&self) -> &'static str {
        match self {
            Source::Url(_) => "url",
            Source::Torrent(_) => "torrent",
        }
    }
}

pub fn spawn_upload(state: AppState, job_id: String, src: Source, title: Option<String>) {
    tokio::spawn(async move {
        let outcome = run(&state, &job_id, src, title).await;
        let _ = tokio::fs::remove_dir_all(state.cfg.tmp_dir().join(&job_id)).await;
        match outcome {
            Ok(video_id) => state.jobs.finish(&job_id, video_id),
            Err(e) => {
                tracing::warn!("job {job_id} failed: {e:#}");
                state.jobs.fail(&job_id, format!("{e:#}"));
            }
        }
    });
}

fn dir_size(p: &Path) -> u64 {
    std::fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

async fn run(state: &AppState, job_id: &str, src: Source, title: Option<String>) -> Result<String> {
    let cfg = &state.cfg;
    let tmp = cfg.tmp_dir().join(job_id);
    tokio::fs::create_dir_all(&tmp).await?;
    state.jobs.set_state(job_id, JobState::Downloading);

    let input = match &src {
        Source::Url(u) => {
            let jobs = &state.jobs;
            sources::download(&state.http, u, &tmp, cfg.reserve_bytes, |done, total| {
                if let Some(t) = total.filter(|t| *t > 0) {
                    jobs.set_progress(job_id, done as f32 / t as f32);
                }
            })
            .await?
        }
        Source::Torrent(s) => {
            let jobs = &state.jobs;
            torrent::download(s, &tmp, cfg.reserve_bytes, |done, total| {
                jobs.set_progress(job_id, done as f32 / total as f32);
            })
            .await?
        }
    };

    let file_name = input
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| sources::title_from_filename(&file_name));

    let input_size = tokio::fs::metadata(&input).await?.len();
    let free = storage::disk_info(&tmp)?.free;
    let needed = input_size.saturating_add(cfg.reserve_bytes);
    if free < needed {
        bail!(storage::SpaceError { needed, free });
    }

    state.jobs.set_state(job_id, JobState::Processing);
    let _permit = state.slot.acquire().await?;
    let id = store::new_id();
    let dir = state.store.video_dir(&id);
    tokio::fs::create_dir_all(&dir).await?;
    let processed = transcode::process(cfg, &input, &dir, |p| state.jobs.set_progress(job_id, p)).await;
    let processed = match processed {
        Ok(p) => p,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(e);
        }
    };
    let video = Video {
        id: id.clone(),
        title,
        duration_secs: processed.duration,
        size_bytes: dir_size(&dir),
        created_at: store::now_secs(),
        renditions: processed.renditions,
        has_thumb: processed.has_thumb,
        audio_tracks: processed.audio_tracks,
        subtitles: processed.subtitles,
    };
    state.store.save(&video).context("could not save video")?;
    Ok(id)
}
