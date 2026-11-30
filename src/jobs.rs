//! Live progress of link analysis. Clients tag a request with their own job id
//! and follow `/api/jobs/stream` to watch each link move through the steps.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use tokio::sync::broadcast;

/// Finished jobs stay in the snapshot this long so a client that reconnects
/// (app resumed, network blip) still learns how they ended.
const FINISHED_RETENTION_MINUTES: i64 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobState {
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobStep {
    Fetching,
    Analyzing,
    Saving,
    Media,
    Done,
    Failed,
}

impl JobStep {
    fn label(self) -> &'static str {
        match self {
            Self::Fetching => "抓取页面内容",
            Self::Analyzing => "AI 分析整理",
            Self::Saving => "保存到资料库",
            Self::Media => "缓存封面图片",
            Self::Done => "已整理完成",
            Self::Failed => "解析失败",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct JobEvent {
    pub(crate) job_id: String,
    /// Position of the link within the request's shared text.
    pub(crate) index: usize,
    pub(crate) url: String,
    pub(crate) state: JobState,
    pub(crate) step: JobStep,
    pub(crate) label: &'static str,
    /// 0.0 to 1.0.
    pub(crate) progress: f32,
    pub(crate) title: Option<String>,
    pub(crate) item_id: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) updated_at: DateTime<Utc>,
}

pub(crate) struct JobBoard {
    events: broadcast::Sender<JobEvent>,
    latest: Mutex<HashMap<(String, usize), JobEvent>>,
}

impl Default for JobBoard {
    fn default() -> Self {
        Self {
            events: broadcast::channel(256).0,
            latest: Mutex::new(HashMap::new()),
        }
    }
}

impl JobBoard {
    /// Current state of every known job plus a receiver for what follows.
    /// Subscribing first means nothing falls between the two; a duplicate
    /// event is harmless to the client.
    pub(crate) fn subscribe(&self) -> (Vec<JobEvent>, broadcast::Receiver<JobEvent>) {
        let receiver = self.events.subscribe();
        let mut snapshot = self
            .latest
            .lock()
            .map(|latest| latest.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        snapshot.sort_by_key(|event| event.updated_at);
        (snapshot, receiver)
    }

    fn publish(&self, job_id: &str, index: usize, url: &str, update: impl FnOnce(&mut JobEvent)) {
        let now = Utc::now();
        let event = {
            let Ok(mut latest) = self.latest.lock() else {
                return;
            };
            let cutoff = now - Duration::minutes(FINISHED_RETENTION_MINUTES);
            latest.retain(|_, event| event.state == JobState::Running || event.updated_at > cutoff);
            let event = latest
                .entry((job_id.to_string(), index))
                .or_insert_with(|| JobEvent {
                    job_id: job_id.to_string(),
                    index,
                    url: url.to_string(),
                    state: JobState::Running,
                    step: JobStep::Fetching,
                    label: JobStep::Fetching.label(),
                    progress: 0.0,
                    title: None,
                    item_id: None,
                    error: None,
                    updated_at: now,
                });
            update(event);
            event.updated_at = now;
            event.clone()
        };
        // No receivers is fine: nobody is watching right now.
        let _ = self.events.send(event);
    }
}

/// Reports one link's progress. A request without a job id gets a reporter
/// that does nothing, so the analysis code never has to check.
#[derive(Clone)]
pub(crate) struct JobReporter {
    board: Arc<JobBoard>,
    job_id: Option<String>,
    index: usize,
    url: String,
}

impl JobReporter {
    pub(crate) fn new(board: Arc<JobBoard>, job_id: Option<&str>, index: usize, url: &str) -> Self {
        Self {
            board,
            job_id: job_id.filter(|id| valid_job_id(id)).map(str::to_string),
            index,
            url: url.to_string(),
        }
    }

    fn publish(&self, update: impl FnOnce(&mut JobEvent)) {
        if let Some(job_id) = &self.job_id {
            self.board.publish(job_id, self.index, &self.url, update);
        }
    }

    pub(crate) fn step(&self, step: JobStep, progress: f32) {
        self.publish(|event| {
            event.step = step;
            event.label = step.label();
            event.progress = progress.clamp(0.0, 1.0);
        });
    }

    pub(crate) fn found(&self, title: &str, item_id: Option<&str>) {
        let title = title.trim();
        self.publish(|event| {
            if !title.is_empty() {
                event.title = Some(title.to_string());
            }
            if let Some(item_id) = item_id {
                event.item_id = Some(item_id.to_string());
            }
        });
    }

    pub(crate) fn done(&self) {
        self.publish(|event| {
            event.state = JobState::Done;
            event.step = JobStep::Done;
            event.label = JobStep::Done.label();
            event.progress = 1.0;
        });
    }

    pub(crate) fn failed(&self, error: &str) {
        self.publish(|event| {
            event.state = JobState::Failed;
            event.step = JobStep::Failed;
            event.label = JobStep::Failed.label();
            event.error = Some(error.to_string());
        });
    }
}

/// Client-chosen ids are echoed back to every stream subscriber, so keep them
/// short and plain.
fn valid_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reporter_publishes_steps_and_keeps_the_latest_snapshot() {
        let board = Arc::new(JobBoard::default());
        let (_, mut receiver) = board.subscribe();
        let reporter = JobReporter::new(Arc::clone(&board), Some("job-1"), 0, "https://a.test");
        reporter.step(JobStep::Fetching, 0.1);
        reporter.found("标题", Some("item-1"));
        reporter.step(JobStep::Analyzing, 0.6);
        reporter.done();

        let first = receiver.try_recv().unwrap();
        assert_eq!(first.step, JobStep::Fetching);
        let (snapshot, _) = board.subscribe();
        assert_eq!(snapshot.len(), 1);
        let last = &snapshot[0];
        assert_eq!(last.state, JobState::Done);
        assert_eq!(last.title.as_deref(), Some("标题"));
        assert_eq!(last.item_id.as_deref(), Some("item-1"));
        assert_eq!(last.progress, 1.0);
    }

    #[test]
    fn reporter_without_a_valid_job_id_stays_silent() {
        let board = Arc::new(JobBoard::default());
        for id in [None, Some(""), Some("has space"), Some("<script>")] {
            JobReporter::new(Arc::clone(&board), id, 0, "https://a.test")
                .step(JobStep::Fetching, 0.1);
        }
        assert!(board.subscribe().0.is_empty());
    }
}
