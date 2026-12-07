//! The tools the model can call. Freehand-style: the shell is the main tool.
use crate::{
    mcp::McpServers,
    provider::ToolSpec,
    tasks::{self, State, Tasks},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command};

pub const SHELL: &str = "shell";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// Longest output kept in the conversation; the middle is cut.
pub const MAX_OUTPUT_CHARS: usize = 30_000;

fn shell_spec(background: bool) -> ToolSpec {
    let mut description = format!(
        "Run a command with {} in the working directory and return its exit status, \
         stdout and stderr. Set timeout_secs for long commands (default {}).",
        shell_name(),
        DEFAULT_TIMEOUT.as_secs()
    );
    let mut properties = json!({
        "command": {"type": "string", "description": "The command line to run."},
        "timeout_secs": {"type": "integer", "minimum": 1}
    });
    if background {
        description.push_str(
            " With background: true it returns at once and runs as a background task \
             (servers, watchers, long builds), with no timeout; you are told when it ends.",
        );
        properties["background"] = json!({"type": "boolean"});
    }
    ToolSpec {
        name: SHELL.into(),
        description,
        parameters: json!({"type": "object", "properties": properties, "required": ["command"]}),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub text: String,
    pub is_error: bool,
}

impl Output {
    pub(crate) fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

/// Runs tool calls in one working directory, with a session's MCP servers.
#[derive(Clone)]
pub struct Tools {
    cwd: PathBuf,
    mcp: Option<Arc<McpServers>>,
    tasks: Option<Arc<Tasks>>,
}

impl Tools {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            mcp: None,
            tasks: None,
        }
    }

    /// Let commands run in the background as tasks of `tasks`.
    pub fn with_tasks(mut self, tasks: Arc<Tasks>) -> Self {
        self.tasks = Some(tasks);
        self
    }

    pub fn tasks(&self) -> Option<&Arc<Tasks>> {
        self.tasks.as_ref()
    }

    /// These tools without background tasks.
    pub fn without_tasks(&self) -> Self {
        Self {
            tasks: None,
            ..self.clone()
        }
    }

    pub fn with_mcp(mut self, servers: Arc<McpServers>) -> Self {
        self.mcp = Some(servers);
        self
    }

    /// Every tool these calls reach.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mcp = self
            .mcp
            .iter()
            .flat_map(|servers| servers.specs().iter().cloned());
        let tasks = self.tasks.iter().map(|_| Tasks::spec());
        std::iter::once(shell_spec(self.tasks.is_some()))
            .chain(tasks)
            .chain(mcp)
            .collect()
    }

    /// Run call `id`. Dropping the future kills a foreground command.
    pub async fn call(&self, id: &str, name: &str, arguments: &Value) -> Output {
        match name {
            SHELL => {
                let Some(command) = arguments.get("command").and_then(Value::as_str) else {
                    return Output::error("shell: `command` is required");
                };
                if arguments["background"] == true {
                    return self.background(id, command);
                }
                let timeout = arguments
                    .get("timeout_secs")
                    .and_then(Value::as_u64)
                    .map_or(DEFAULT_TIMEOUT, Duration::from_secs);
                self.shell(command, timeout).await
            }
            tasks::TASKS => match &self.tasks {
                Some(tasks) => tasks.handle(arguments).await,
                None => Output::error("background tasks are not available here"),
            },
            other => match &self.mcp {
                Some(servers) if servers.offers(other) => servers.call(other, arguments).await,
                _ => Output::error(format!("unknown tool `{other}`")),
            },
        }
    }

    fn background(&self, call_id: &str, command: &str) -> Output {
        let Some(tasks) = &self.tasks else {
            return Output::error("background tasks are not available here");
        };
        let name = command
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(80)
            .collect::<String>();
        let cwd = self.cwd.clone();
        let line = command.to_owned();
        match tasks.start("shell", &name, call_id, move |_, output| {
            run_to_file(cwd, line, output)
        }) {
            Ok((id, output)) => Output {
                text: format!(
                    "Started background task {id}; its output goes to {}. You will be told when \
                     it finishes; `tasks` can wait for it, read its output or stop it.",
                    output.display()
                ),
                is_error: false,
            },
            Err(error) => Output::error(format!("could not start a background task: {error}")),
        }
    }

    async fn shell(&self, command: &str, timeout: Duration) -> Output {
        let mut command = shell_command(command);
        command
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Its own process group, so cancelling kills what the shell started too.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return Output::error(format!("could not start {}: {error}", shell_name()));
            }
        };
        let mut group = Group(child.id());
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let run = async {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let (read_out, read_err, status) = tokio::join!(
                stdout.read_to_end(&mut out),
                stderr.read_to_end(&mut err),
                child.wait()
            );
            read_out.and(read_err)?;
            Ok::<_, std::io::Error>((status?, out, err))
        };
        let finished = tokio::time::timeout(timeout, run).await;
        if matches!(finished, Ok(Ok(_))) {
            group.0 = None;
        }
        drop(group);
        match finished {
            Err(_) => Output::error(format!(
                "timed out after {}s and was killed",
                timeout.as_secs()
            )),
            Ok(Err(error)) => Output::error(format!("shell failed: {error}")),
            Ok(Ok((status, out, err))) => {
                let mut text = format!(
                    "exit status: {}\n",
                    status.code().map_or("signal".into(), |c| c.to_string())
                );
                let out = String::from_utf8_lossy(&out);
                let err = String::from_utf8_lossy(&err);
                if !out.is_empty() {
                    text.push_str("stdout:\n");
                    text.push_str(&out);
                    if !out.ends_with('\n') {
                        text.push('\n');
                    }
                }
                if !err.is_empty() {
                    text.push_str("stderr:\n");
                    text.push_str(&err);
                }
                Output {
                    text: truncate_middle(&text, MAX_OUTPUT_CHARS),
                    is_error: !status.success(),
                }
            }
        }
    }
}

/// Run `command` to its end with its output going to `output`; dropping the
/// future (stopping the task) kills its whole process group.
async fn run_to_file(cwd: PathBuf, command: String, output: PathBuf) -> (State, String) {
    let file = match std::fs::File::create(&output) {
        Ok(file) => file,
        Err(error) => {
            return (
                State::Failed,
                format!("could not create {}: {error}", output.display()),
            );
        }
    };
    let err = match file.try_clone() {
        Ok(err) => err,
        Err(error) => return (State::Failed, format!("could not open the output: {error}")),
    };
    let mut process = shell_command(&command);
    process
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(err)
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) => {
            return (
                State::Failed,
                format!("could not start {}: {error}", shell_name()),
            );
        }
    };
    let mut group = Group(child.id());
    let status = child.wait().await;
    group.0 = None;
    let text = |status: String| format!("{status}\n{}", tasks::tail(Path::new(&output), 2_000));
    match status {
        Ok(status) if status.success() => (State::Completed, text("exit status: 0".into())),
        Ok(status) => (
            State::Failed,
            text(format!(
                "exit status: {}",
                status.code().map_or("signal".into(), |c| c.to_string())
            )),
        ),
        Err(error) => (
            State::Failed,
            format!("could not wait for the command: {error}"),
        ),
    }
}

/// A command's process group, killed when dropped unless it finished:
/// on cancellation (the future is dropped) and on timeout.
// TODO(windows): put the child in a job object; `kill_on_drop` only ends the
// shell itself there.
struct Group(Option<u32>);

impl Drop for Group {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.and_then(|pid| libc::pid_t::try_from(pid).ok()) {
            // SAFETY: killpg only sends a signal; the group is the one the
            // child leads, created by `process_group(0)` at spawn.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        command,
    ]);
    cmd
}

#[cfg(not(windows))]
fn shell_command(command: &str) -> Command {
    let mut cmd = Command::new("bash");
    cmd.args(["-c", command]);
    cmd
}

fn shell_name() -> &'static str {
    if cfg!(windows) { "PowerShell" } else { "bash" }
}

/// Keep the start and the end, where commands put what matters.
pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars / 2;
    let head: String = text.chars().take(keep).collect();
    let tail: String = text.chars().skip(count - keep).collect();
    format!(
        "{head}\n[... {} characters cut ...]\n{tail}",
        count - 2 * keep
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_the_middle() {
        let text = "a".repeat(10) + &"b".repeat(10);
        let cut = truncate_middle(&text, 8);
        assert!(cut.starts_with("aaaa\n[... 12 characters cut ...]\nbbbb"));
        assert_eq!(truncate_middle("short", 8), "short");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_reports_status_and_streams() {
        let tools = Tools::new(std::env::temp_dir());
        let ok = tools
            .call("c", SHELL, &json!({"command": "echo out; echo err >&2"}))
            .await;
        assert!(!ok.is_error);
        assert!(ok.text.contains("exit status: 0"));
        assert!(ok.text.contains("stdout:\nout\n"));
        assert!(ok.text.contains("stderr:\nerr\n"));
        let failed = tools.call("c", SHELL, &json!({"command": "exit 3"})).await;
        assert!(failed.is_error);
        assert!(failed.text.contains("exit status: 3"));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_times_out() {
        let tools = Tools::new(std::env::temp_dir());
        let out = tools
            .call(
                "c",
                SHELL,
                &json!({"command": "sleep 5", "timeout_secs": 1}),
            )
            .await;
        assert!(out.is_error);
        assert!(out.text.contains("timed out after 1s"));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn cancelling_kills_what_the_shell_started() {
        let dir = std::env::temp_dir().join(format!("aw-harness-group-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tools = Tools::new(&dir);
        let call = json!({"command": "sleep 30 & echo $! > pid; wait"});
        let run = tools.call("c", SHELL, &call);
        let pid_file = dir.join("pid");
        let cancelled = async {
            while std::fs::read_to_string(&pid_file).map_or(true, |s| s.trim().is_empty()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            _ = run => panic!("the command should still be running"),
            () = cancelled => {}
        }
        let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut alive = true;
        for _ in 0..50 {
            // SAFETY: signal 0 only checks that the process exists.
            alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            !alive,
            "the background sleep outlived the cancelled command"
        );
    }

    #[tokio::test]
    async fn rejects_bad_calls() {
        let tools = Tools::new(std::env::temp_dir());
        assert!(tools.call("c", "nope", &json!({})).await.is_error);
        assert!(tools.call("c", SHELL, &json!({})).await.is_error);
    }
}
