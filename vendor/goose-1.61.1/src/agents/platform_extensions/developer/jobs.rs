//! Agentworks patch: background shell jobs (`shell` with `background: true`,
//! `job_status`, `job_kill`). The registry lives in `agents::agentworks_jobs`.
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::shell::{build_shell_command, ShellOutput};
use super::shell_process::ShellProcess;
use crate::agents::agentworks_jobs::{self as jobs, JobInfo, JobState};

const DEFAULT_TAIL_LINES: usize = 40;
const MAX_TAIL_LINES: usize = 500;
const MAX_WAIT_SECS: u64 = 600;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JobStatusParams {
    /// The job to report. Omit to list every job this session started.
    #[serde(default)]
    pub job_id: Option<String>,
    /// Wait up to this many seconds (at most 600) for the job to exit before
    /// reporting. Requires `job_id`.
    #[serde(default)]
    pub wait_secs: Option<u64>,
    /// How many of the job's last output lines to include (default 40, at most 500).
    #[serde(default)]
    pub tail_lines: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JobKillParams {
    /// The job to stop.
    pub job_id: String,
}

fn text(text: impl Into<String>) -> Vec<ContentBlock> {
    vec![ContentBlock::text(text)]
}

fn error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(text(message))
}

/// Starts `command` with stdout and stderr appended to one output file, registers it,
/// and returns the shell tool's result describing the job.
pub(super) async fn start(
    command_line: &str,
    working_dir: Option<&Path>,
    session_id: Option<&str>,
    tool_call_id: Option<&str>,
) -> CallToolResult {
    start_with_watchdog(
        command_line,
        working_dir,
        session_id,
        tool_call_id,
        WATCHDOG_SHELL,
    )
    .await
}

const WATCHDOG_SHELL: &str = "/bin/sh";

async fn start_with_watchdog(
    command_line: &str,
    working_dir: Option<&Path>,
    session_id: Option<&str>,
    tool_call_id: Option<&str>,
    watchdog_shell: &str,
) -> CallToolResult {
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return error("Background jobs need a session.");
    };
    let dir = match jobs::output_dir() {
        Ok(dir) => dir,
        Err(message) => return error(message),
    };
    let id = jobs::new_id();
    let output_path = dir.join(format!("{id}.log"));
    let file = match std::fs::File::create(&output_path) {
        Ok(file) => file,
        Err(e) => return error(format!("Could not create the job output file: {e}")),
    };
    let stderr = match file.try_clone() {
        Ok(stderr) => stderr,
        Err(e) => return error(format!("Could not open the job output file: {e}")),
    };
    let mut command = build_shell_command(command_line, working_dir, Some(session_id)).await;
    command.stdout(Stdio::from(file));
    command.stderr(Stdio::from(stderr));
    command.stdin(Stdio::null());
    let mut process = match ShellProcess::spawn(&mut command) {
        Ok(process) => process,
        Err(e) => return error(format!("Failed to spawn background job: {e}")),
    };
    // `ShellProcess` starts each Unix shell as the leader of a new process group. The
    // shell has not been waited on, so its group exists (at worst as a zombie) while the
    // watchdog joins it.
    let process_group = if cfg!(unix) {
        process.child.id().map(|pid| pid as i32)
    } else {
        None
    };
    let watchdog = match process_group.map(|group| Watchdog::start(watchdog_shell, group)) {
        None => None,
        Some(Ok(watchdog)) => Some(watchdog),
        // Without crash cleanup the job could outlive this process: fail closed.
        Some(Err(e)) => {
            if let Err(kill) = process.kill().await {
                tracing::warn!(error = %kill, "stopping an unguarded background job failed");
            }
            return error(format!(
                "Failed to start the background job's watchdog, so the job was stopped: {e}"
            ));
        }
    };
    let stop = CancellationToken::new();
    let info = JobInfo {
        id: id.clone(),
        session_id: session_id.to_string(),
        tool_call_id: tool_call_id.map(str::to_owned),
        command: command_line.to_string(),
        output_path: output_path.clone(),
        state: JobState::Running,
        exit_code: None,
        started: Instant::now(),
        ended: None,
    };
    jobs::register(info, stop.clone(), process_group);
    let job_id = id.clone();
    // Owned by the runtime: dropping it (process exit) kills the job's process tree.
    tokio::spawn(async move {
        let _watchdog = watchdog;
        let (state, code) = tokio::select! {
            status = process.wait() => match status {
                Ok(status) => {
                    let code = status.code();
                    (if code == Some(0) { JobState::Completed } else { JobState::Failed }, code)
                }
                Err(e) => {
                    tracing::warn!(job = %job_id, error = %e, "waiting on background job failed");
                    (JobState::Failed, None)
                }
            },
            _ = stop.cancelled() => {
                if let Err(e) = process.kill().await {
                    tracing::warn!(job = %job_id, error = %e, "stopping background job failed");
                }
                (JobState::Stopped, None)
            }
        };
        jobs::finish(&job_id, state, code);
    });

    let message = format!(
        "Started background job {id}.\nOutput file: {}\n\
         It keeps running while you work. You will be told when it exits. Use \
         `job_status` to check its output or wait for it, and `job_kill` to stop it.",
        output_path.display()
    );
    let output = ShellOutput {
        stdout: message.clone(),
        stderr: String::new(),
        exit_code: None,
        timed_out: false,
        output_truncated: false,
        output_collection_error: None,
    };
    let mut meta = rmcp::model::MetaObject::new();
    meta.0
        .insert("agentworks_background_job".into(), serde_json::json!(id));
    let mut result = CallToolResult::success(text(message)).with_meta(Some(meta));
    result.structured_content = serde_json::to_value(&output).ok();
    result
}

/// Ends a Unix job's process group if this process dies without cleaning up, for
/// example when its supervisor kills it: the job leads its own process group, which a
/// signal to ours does not reach, and destructors do not run on SIGKILL.
///
/// The watchdog is a `/bin/sh` that joins the job's process group and waits for end of
/// file on a pipe only this process writes to. The kernel closes the pipe when this
/// process exits however it exits, and the watchdog then kills its own group, the
/// job's. It never names the group by number: as a member, it keeps the group ID from
/// being reused until it exits, even after the job's shell has exited and been reaped.
/// When the job ends normally, this process kills the watchdog (its own unreaped child)
/// instead. The supervisor's signal to this process's group does not reach it.
struct Watchdog {
    child: Option<tokio::process::Child>,
    _pipe: Option<tokio::process::ChildStdin>,
}

impl Watchdog {
    fn start(shell: &str, process_group: i32) -> std::io::Result<Self> {
        let mut command = tokio::process::Command::new(shell);
        command
            .args(["-c", "cat >/dev/null; kill -9 0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        command.process_group(process_group);
        #[cfg(not(unix))]
        let _ = process_group;
        let mut child = command.spawn()?;
        let pipe = child.stdin.take();
        Ok(Self {
            child: Some(child),
            _pipe: pipe,
        })
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // Killed before the pipe closes, so it never kills the group. Tokio reaps
            // the dropped child.
            let _ = child.start_kill();
        }
    }
}

fn describe(job: &JobInfo, tail_lines: usize) -> String {
    let mut text = format!(
        "{} `{}` {} ({}).\nOutput file: {}",
        job.id,
        job.command,
        job.outcome(),
        jobs::round_duration(job.runtime()),
        job.output_path.display()
    );
    if tail_lines > 0 {
        let tail = jobs::tail(job, tail_lines);
        if tail.is_empty() {
            text.push_str("\nNo output yet.");
        } else {
            text.push_str(&format!("\nLast output lines:\n{tail}"));
        }
    }
    text
}

fn owned(session_id: &str, job_id: &str) -> Option<JobInfo> {
    jobs::get(job_id).filter(|job| job.session_id == session_id)
}

pub(super) async fn status(
    session_id: &str,
    params: JobStatusParams,
    cancel: CancellationToken,
) -> CallToolResult {
    let tail_lines = params
        .tail_lines
        .unwrap_or(DEFAULT_TAIL_LINES)
        .min(MAX_TAIL_LINES);
    let Some(job_id) = params.job_id.filter(|id| !id.trim().is_empty()) else {
        if params.wait_secs.is_some() {
            return error("`wait_secs` requires `job_id`.");
        }
        let all = jobs::list(session_id);
        if all.is_empty() {
            return CallToolResult::success(text("No background jobs."));
        }
        let lines: Vec<String> = all.iter().map(|job| describe(job, 0)).collect();
        return CallToolResult::success(text(lines.join("\n\n")));
    };
    let Some(mut job) = owned(session_id, &job_id) else {
        return error(format!("Unknown background job {job_id}."));
    };
    if let Some(secs) = params.wait_secs.filter(|secs| *secs > 0) {
        let timeout = Duration::from_secs(secs.min(MAX_WAIT_SECS));
        job = jobs::wait(&job_id, timeout, &cancel).await.unwrap_or(job);
    }
    if job.state != JobState::Running {
        // This result reports the end, so it is not delivered again.
        jobs::mark_delivered(&job.id);
    }
    CallToolResult::success(text(describe(&job, tail_lines)))
}

pub(super) fn kill(session_id: &str, params: JobKillParams) -> CallToolResult {
    match owned(session_id, &params.job_id) {
        None => error(format!("Unknown background job {}.", params.job_id)),
        Some(job) if job.state != JobState::Running => CallToolResult::success(text(format!(
            "{} already ended: it {}.",
            job.id,
            job.outcome()
        ))),
        Some(job) => {
            jobs::stop(&job.id);
            CallToolResult::success(text(format!("Stopping {}.", job.id)))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn result_text(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn job_id(result: &CallToolResult) -> String {
        result.meta.as_ref().unwrap().0["agentworks_background_job"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn a_job_runs_in_the_background_and_reports_its_exit() {
        let dir = tempfile::tempdir().unwrap();
        let session = format!("job-session-{}", jobs::new_id());
        let started = start(
            "echo first; sleep 0.3; echo second; exit 4",
            Some(dir.path()),
            Some(&session),
            Some("call-1"),
        )
        .await;
        assert_eq!(started.is_error, Some(false), "{}", result_text(&started));
        let id = job_id(&started);
        let job = jobs::get(&id).unwrap();
        assert_eq!(job.state, JobState::Running);
        assert_eq!(job.tool_call_id.as_deref(), Some("call-1"));

        let waited = status(
            &session,
            JobStatusParams {
                job_id: Some(id.clone()),
                wait_secs: Some(10),
                tail_lines: None,
            },
            CancellationToken::new(),
        )
        .await;
        let text = result_text(&waited);
        assert!(text.contains("exited with code 4"), "{text}");
        assert!(text.contains("first\nsecond"), "{text}");
        // The wait reported the end, so it is not delivered again.
        assert!(jobs::take_undelivered(&session).is_empty());

        let other = status(
            "another-session",
            JobStatusParams {
                job_id: Some(id),
                wait_secs: None,
                tail_lines: None,
            },
            CancellationToken::new(),
        )
        .await;
        assert_eq!(other.is_error, Some(true));
    }

    fn group_leader() -> std::process::Child {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap()
    }

    async fn exits_within(child: &mut std::process::Child, secs: u64) -> bool {
        for _ in 0..secs * 20 {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    fn process_group_of(pid: u32) -> i32 {
        // SAFETY: getpgid only reads the group of the given process.
        unsafe { libc::getpgid(pid as libc::pid_t) }
    }

    async fn watchdog_exits(watchdog: &mut Watchdog, secs: u64) -> bool {
        let child = watchdog.child.as_mut().unwrap();
        tokio::time::timeout(Duration::from_secs(secs), child.wait())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn the_watchdog_kills_the_group_when_this_process_would_die() {
        let mut leader = group_leader();
        let mut watchdog = Watchdog::start(WATCHDOG_SHELL, leader.id() as i32).unwrap();
        // What the kernel does when this process exits: the write end closes.
        drop(watchdog._pipe.take());
        assert!(
            exits_within(&mut leader, 10).await,
            "the job group survived"
        );
        assert!(watchdog_exits(&mut watchdog, 10).await);
    }

    #[tokio::test]
    async fn the_watchdog_pins_the_group_after_the_job_is_reaped() {
        let mut leader = group_leader();
        let group = leader.id() as i32;
        let mut watchdog = Watchdog::start(WATCHDOG_SHELL, group).unwrap();
        let watchdog_pid = watchdog.child.as_ref().unwrap().id().unwrap();
        assert_eq!(process_group_of(watchdog_pid), group);
        // The job's shell exits and is reaped: only the watchdog keeps the group, so
        // its ID cannot name an unrelated group.
        leader.kill().unwrap();
        leader.wait().unwrap();
        assert!(!watchdog_exits(&mut watchdog, 1).await);
        assert_eq!(process_group_of(watchdog_pid), group);
        let mut unrelated = group_leader();
        drop(watchdog._pipe.take());
        assert!(watchdog_exits(&mut watchdog, 10).await);
        // Only its own group was signalled.
        assert!(!exits_within(&mut unrelated, 1).await);
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
    }

    #[tokio::test]
    async fn a_dropped_watchdog_leaves_the_group_alone() {
        let mut leader = group_leader();
        drop(Watchdog::start(WATCHDOG_SHELL, leader.id() as i32).unwrap());
        assert!(!exits_within(&mut leader, 1).await);
        leader.kill().unwrap();
        leader.wait().unwrap();
    }

    #[tokio::test]
    async fn a_job_without_a_watchdog_is_stopped_and_refused() {
        let dir = tempfile::tempdir().unwrap();
        let session = format!("job-session-{}", jobs::new_id());
        let pid_file = dir.path().join("pid");
        let command = format!("echo $$ > {}; sleep 30", pid_file.display());
        let result = start_with_watchdog(
            &command,
            Some(dir.path()),
            Some(&session),
            None,
            "/nonexistent/watchdog-shell",
        )
        .await;
        assert_eq!(result.is_error, Some(true));
        assert!(result_text(&result).contains("watchdog"));
        assert!(
            jobs::list(&session).is_empty(),
            "an unguarded job was registered"
        );
        // The shell may not have written its PID before it was killed; if it did, it
        // must be gone.
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = pid.trim().parse::<libc::pid_t>() {
                // SAFETY: signal 0 only checks whether the process exists.
                assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the job survived");
            }
        }
    }

    #[tokio::test]
    async fn killing_a_job_stops_its_process_tree() {
        let dir = tempfile::tempdir().unwrap();
        let session = format!("job-session-{}", jobs::new_id());
        let started = start(
            "sleep 30 & sleep 30",
            Some(dir.path()),
            Some(&session),
            None,
        )
        .await;
        let id = job_id(&started);
        let killed = kill(&session, JobKillParams { job_id: id.clone() });
        assert_eq!(killed.is_error, Some(false));
        let job = jobs::wait(&id, Duration::from_secs(10), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(job.state, JobState::Stopped);
        let undelivered = jobs::take_undelivered(&session);
        assert_eq!(undelivered.len(), 1);
        assert_eq!(undelivered[0].outcome(), "was stopped");
    }
}
