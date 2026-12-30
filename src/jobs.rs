//! In-memory registry of upload jobs and their progress.
use crate::store::now_secs;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Queued,
    Downloading,
    Processing,
    Done,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
pub struct Job {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub state: JobState,
    /// 0.0 to 1.0 within the current state.
    pub progress: f32,
    pub message: Option<String>,
    pub video_id: Option<String>,
    pub created_at: u64,
}

#[derive(Default)]
pub struct Jobs {
    inner: Mutex<HashMap<String, Job>>,
}

impl Jobs {
    pub fn create(&self, kind: &str, source: &str) -> String {
        let id = crate::store::new_id();
        let job = Job {
            id: id.clone(),
            kind: kind.into(),
            source: source.into(),
            state: JobState::Queued,
            progress: 0.0,
            message: None,
            video_id: None,
            created_at: now_secs(),
        };
        self.inner.lock().unwrap().insert(id.clone(), job);
        id
    }

    pub fn update(&self, id: &str, f: impl FnOnce(&mut Job)) {
        if let Some(j) = self.inner.lock().unwrap().get_mut(id) {
            f(j);
        }
    }

    pub fn set_state(&self, id: &str, state: JobState) {
        self.update(id, |j| {
            j.state = state;
            j.progress = 0.0;
        });
    }

    pub fn set_progress(&self, id: &str, p: f32) {
        self.update(id, |j| j.progress = p.clamp(0.0, 1.0));
    }

    pub fn finish(&self, id: &str, video_id: String) {
        self.update(id, |j| {
            j.state = JobState::Done;
            j.progress = 1.0;
            j.video_id = Some(video_id);
        });
    }

    pub fn fail(&self, id: &str, msg: String) {
        self.update(id, |j| {
            j.state = JobState::Failed;
            j.message = Some(msg);
        });
    }

    /// Forget finished and failed jobs. Returns how many were removed.
    pub fn clear_finished(&self) -> usize {
        let mut m = self.inner.lock().unwrap();
        let before = m.len();
        m.retain(|_, j| !matches!(j.state, JobState::Done | JobState::Failed));
        before - m.len()
    }

    pub fn get(&self, id: &str) -> Option<Job> {
        self.inner.lock().unwrap().get(id).cloned()
    }

    /// Newest first. Keeps at most the 50 most recent jobs.
    pub fn list(&self) -> Vec<Job> {
        let mut m = self.inner.lock().unwrap();
        let mut jobs: Vec<Job> = m.values().cloned().collect();
        jobs.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id)));
        for old in jobs.iter().skip(50) {
            m.remove(&old.id);
        }
        jobs.truncate(50);
        jobs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle() {
        let j = Jobs::default();
        let id = j.create("url", "http://x/y.mp4");
        assert_eq!(j.get(&id).unwrap().state, JobState::Queued);
        j.set_state(&id, JobState::Downloading);
        j.set_progress(&id, 1.7);
        let job = j.get(&id).unwrap();
        assert_eq!(job.state, JobState::Downloading);
        assert_eq!(job.progress, 1.0);
        j.finish(&id, "abc".into());
        let job = j.get(&id).unwrap();
        assert_eq!(
            (job.state, job.video_id.as_deref()),
            (JobState::Done, Some("abc"))
        );
    }

    #[test]
    fn failure_keeps_message() {
        let j = Jobs::default();
        let id = j.create("url", "s");
        j.fail(&id, "boom".into());
        let job = j.get(&id).unwrap();
        assert_eq!(
            (job.state, job.message.as_deref()),
            (JobState::Failed, Some("boom"))
        );
        assert!(j.get("missing").is_none());
    }

    #[test]
    fn clear_finished_keeps_running_jobs() {
        let j = Jobs::default();
        let a = j.create("url", "a");
        let b = j.create("url", "b");
        let c = j.create("url", "c");
        j.finish(&a, "v".into());
        j.fail(&b, "x".into());
        j.set_state(&c, JobState::Downloading);
        assert_eq!(j.clear_finished(), 2);
        assert_eq!(j.list().len(), 1);
    }

    #[test]
    fn list_is_capped() {
        let j = Jobs::default();
        for _ in 0..60 {
            j.create("url", "s");
        }
        assert_eq!(j.list().len(), 50);
        assert_eq!(j.list().len(), 50);
    }
}
