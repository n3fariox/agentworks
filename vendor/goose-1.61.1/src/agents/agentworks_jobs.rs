//! Agentworks patch: background shell jobs.
//!
//! `shell` with `background: true` registers its process here and returns at once.
//! The registry is process-wide so the embedding bridge can report jobs to its client
//! and stop them, and the background state-machine operation can deliver their
//! outcomes to the model of the session that started them.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Running,
    /// Exited with code 0.
    Completed,
    /// Exited with a non-zero code, by a signal, or could not be waited on.
    Failed,
    /// Stopped by `job_kill`, the client, or the end of the process.
    Stopped,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Completed => "completed",
            JobState::Failed => "failed",
            JobState::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobInfo {
    pub id: String,
    /// The Goose session whose tool call started the job (a subagent's own session
    /// when a subagent started it).
    pub session_id: String,
    pub tool_call_id: Option<String>,
    pub command: String,
    pub output_path: PathBuf,
    pub state: JobState,
    pub exit_code: Option<i32>,
    pub started: Instant,
    pub ended: Option<Instant>,
}

impl JobInfo {
    pub fn runtime(&self) -> Duration {
        self.ended.unwrap_or_else(Instant::now) - self.started
    }

    /// One line the model and the user can read.
    pub fn outcome(&self) -> String {
        match (self.state, self.exit_code) {
            (JobState::Running, _) => "is still running".to_string(),
            (JobState::Stopped, _) => "was stopped".to_string(),
            (_, Some(code)) => format!("exited with code {code}"),
            (_, None) => "ended without an exit code (killed by a signal)".to_string(),
        }
    }
}

pub enum JobEvent<'a> {
    Started(&'a JobInfo),
    Finished(&'a JobInfo),
}

pub type JobObserver = Arc<dyn Fn(JobEvent<'_>) + Send + Sync>;

struct Entry {
    info: JobInfo,
    stop: CancellationToken,
    /// Unix process group, killed directly when the process must exit at once.
    process_group: Option<i32>,
    /// The model has been told how the job ended.
    delivered: bool,
}

#[derive(Default)]
struct Registry {
    jobs: Mutex<HashMap<String, Entry>>,
    observer: OnceLock<JobObserver>,
}

static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::default);
/// Bumped on every change, so waiters can wake without polling.
static CHANGES: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);
static OUTPUT_DIR: OnceLock<Result<tempfile::TempDir, String>> = OnceLock::new();

/// Register once per process. Later registrations are refused.
pub fn set_observer(observer: JobObserver) -> Result<(), &'static str> {
    REGISTRY
        .observer
        .set(observer)
        .map_err(|_| "A background job observer is already registered")
}

fn notify(event: JobEvent<'_>) {
    if let Some(observer) = REGISTRY.observer.get() {
        observer(event);
    }
}

fn changed() {
    CHANGES.send_modify(|n| *n = n.wrapping_add(1));
}

pub(crate) fn output_dir() -> Result<PathBuf, String> {
    OUTPUT_DIR
        .get_or_init(|| {
            crate::utils::private_tempdir_builder()
                .prefix("goose-jobs-")
                .tempdir()
                .map_err(|error| format!("Could not create a job output directory: {error}"))
        })
        .as_ref()
        .map(|dir| dir.path().to_path_buf())
        .map_err(Clone::clone)
}

pub(crate) fn new_id() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("job-{}", &id[..8])
}

pub(crate) fn register(info: JobInfo, stop: CancellationToken, process_group: Option<i32>) {
    let snapshot = info.clone();
    REGISTRY.jobs.lock().unwrap().insert(
        info.id.clone(),
        Entry {
            info,
            stop,
            process_group,
            delivered: false,
        },
    );
    notify(JobEvent::Started(&snapshot));
    changed();
}

pub(crate) fn finish(id: &str, state: JobState, exit_code: Option<i32>) {
    let snapshot = {
        let mut jobs = REGISTRY.jobs.lock().unwrap();
        let Some(entry) = jobs.get_mut(id) else {
            return;
        };
        if entry.info.state != JobState::Running {
            return;
        }
        entry.info.state = state;
        entry.info.exit_code = exit_code;
        entry.info.ended = Some(Instant::now());
        entry.info.clone()
    };
    notify(JobEvent::Finished(&snapshot));
    changed();
}

pub fn get(id: &str) -> Option<JobInfo> {
    REGISTRY
        .jobs
        .lock()
        .unwrap()
        .get(id)
        .map(|entry| entry.info.clone())
}

/// Jobs started by `session_id`, oldest first.
pub fn list(session_id: &str) -> Vec<JobInfo> {
    let mut jobs: Vec<_> = REGISTRY
        .jobs
        .lock()
        .unwrap()
        .values()
        .filter(|entry| entry.info.session_id == session_id)
        .map(|entry| entry.info.clone())
        .collect();
    jobs.sort_by_key(|job| job.started);
    jobs
}

/// Asks a running job to stop. False when it is unknown or already ended.
pub fn stop(id: &str) -> bool {
    let jobs = REGISTRY.jobs.lock().unwrap();
    match jobs.get(id) {
        Some(entry) if entry.info.state == JobState::Running => {
            entry.stop.cancel();
            true
        }
        _ => false,
    }
}

/// Stops every running job, for example when the embedding process shuts down.
pub fn stop_all() {
    for entry in REGISTRY.jobs.lock().unwrap().values() {
        entry.stop.cancel();
    }
}

/// Kills every running job's process tree synchronously, for a process that is about
/// to exit without running destructors (for example on SIGTERM). Each job runs in its
/// own process group, which a signal to the embedding process's group does not reach.
/// On Windows, each job's Job Object already ends its tree when the process exits.
pub fn kill_all_now() {
    for entry in REGISTRY.jobs.lock().unwrap().values() {
        if entry.info.state != JobState::Running {
            continue;
        }
        entry.stop.cancel();
        #[cfg(unix)]
        if let Some(group) = entry.process_group.filter(|group| *group > 0) {
            // SAFETY: a positive PGID created for this job's shell, never our own group.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }
}

/// Ended jobs of `session_id` that the model has not been told about. They are
/// marked as told, so each outcome is delivered once.
pub(crate) fn take_undelivered(session_id: &str) -> Vec<JobInfo> {
    let mut jobs: Vec<_> = REGISTRY
        .jobs
        .lock()
        .unwrap()
        .values_mut()
        .filter(|entry| {
            entry.info.session_id == session_id
                && entry.info.state != JobState::Running
                && !entry.delivered
        })
        .map(|entry| {
            entry.delivered = true;
            entry.info.clone()
        })
        .collect();
    jobs.sort_by_key(|job| job.ended);
    jobs
}

pub(crate) fn has_undelivered(session_id: &str) -> bool {
    REGISTRY.jobs.lock().unwrap().values().any(|entry| {
        entry.info.session_id == session_id
            && entry.info.state != JobState::Running
            && !entry.delivered
    })
}

/// Marks a job as told, when a tool result already reported its end.
pub(crate) fn mark_delivered(id: &str) {
    if let Some(entry) = REGISTRY.jobs.lock().unwrap().get_mut(id) {
        if entry.info.state != JobState::Running {
            entry.delivered = true;
        }
    }
}

pub(crate) fn subscribe() -> watch::Receiver<u64> {
    CHANGES.subscribe()
}

/// Waits until the job ends, `timeout` passes or `cancel` fires, and returns the job
/// as it then is.
pub(crate) async fn wait(
    id: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Option<JobInfo> {
    let mut changes = subscribe();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let job = get(id)?;
        if job.state != JobState::Running {
            return Some(job);
        }
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return Some(job);
                }
            }
            _ = tokio::time::sleep_until(deadline) => return get(id),
            _ = cancel.cancelled() => return get(id),
        }
    }
}

/// The last `lines` lines of a job's output file.
pub fn tail(job: &JobInfo, lines: usize) -> String {
    const MAX_BYTES: u64 = 64 * 1024;
    let Ok(mut file) = std::fs::File::open(&job.output_path) else {
        return String::new();
    };
    use std::io::{Read, Seek, SeekFrom};
    let length = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = length.saturating_sub(MAX_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    // A partial first line from the byte cut is dropped unless it is all there is.
    let skip_partial = usize::from(start > 0 && all.len() > 1);
    let kept = &all[skip_partial..];
    kept[kept.len().saturating_sub(lines)..].join("\n")
}

pub fn round_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
pub(crate) fn test_info(session_id: &str, state: JobState) -> JobInfo {
    JobInfo {
        id: new_id(),
        session_id: session_id.to_string(),
        tool_call_id: None,
        command: "true".to_string(),
        output_path: PathBuf::from("/nonexistent"),
        state,
        exit_code: None,
        started: Instant::now(),
        ended: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_are_delivered_once_per_session() {
        let session = format!("jobs-test-{}", new_id());
        let info = test_info(&session, JobState::Running);
        let id = info.id.clone();
        register(info, CancellationToken::new(), None);
        assert!(!has_undelivered(&session));
        finish(&id, JobState::Failed, Some(3));
        // A second report of the end changes nothing.
        finish(&id, JobState::Completed, Some(0));
        assert!(has_undelivered(&session));
        assert!(!has_undelivered("another-session"));
        let delivered = take_undelivered(&session);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].state, JobState::Failed);
        assert_eq!(delivered[0].outcome(), "exited with code 3");
        assert!(take_undelivered(&session).is_empty());
        assert!(!stop(&id), "an ended job cannot be stopped");
    }

    #[test]
    fn stop_cancels_only_running_jobs() {
        let session = format!("jobs-test-{}", new_id());
        let info = test_info(&session, JobState::Running);
        let id = info.id.clone();
        let token = CancellationToken::new();
        register(info, token.clone(), None);
        assert!(stop(&id));
        assert!(token.is_cancelled());
        assert!(!stop("job-unknown"));
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.log");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let mut info = test_info("tail", JobState::Completed);
        info.output_path = path;
        assert_eq!(tail(&info, 2), "two\nthree");
        assert_eq!(tail(&info, 10), "one\ntwo\nthree");
    }
}
