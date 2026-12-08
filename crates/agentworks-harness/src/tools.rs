//! The tools the model can call. Freehand-style: the shell is the main tool.
use crate::{
    mcp::McpServers,
    provider::ToolSpec,
    tasks::{self, State, Tasks},
};
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt};

pub const SHELL: &str = "shell";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// The longest a foreground command may run; longer work runs with
/// `background: true`.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
/// Bytes kept from each end of a foreground command's stdout and stderr.
const CAPTURE_EDGE: usize = 64 * 1024;
/// The most a background task's log file holds.
pub const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
/// Bytes of a background task's output kept in memory for its result.
const RESULT_EDGE: usize = 8 * 1024;
/// Longest output kept in the conversation; the middle is cut.
pub const MAX_OUTPUT_CHARS: usize = 30_000;

fn shell_spec(background: bool) -> ToolSpec {
    let mut description = format!(
        "Run a command with {} in the working directory and return its exit status, \
         stdout and stderr. Set timeout_secs for long commands (default {}, at most {}).",
        shell_name(),
        DEFAULT_TIMEOUT.as_secs(),
        MAX_TIMEOUT.as_secs()
    );
    let mut properties = json!({
        "command": {"type": "string", "description": "The command line to run."},
        "timeout_secs": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT.as_secs()}
    });
    if background {
        description.push_str(
            " With background: true it returns at once and runs as a background task \
             (servers, watchers, long builds), with no timeout; you are told when it ends. \
             Its log keeps the first 4 MiB of output.",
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
                self.shell(command, timeout(arguments)).await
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
        let mut tree = match Tree::spawn(command, &self.cwd) {
            Ok(tree) => tree,
            Err(error) => {
                return Output::error(format!("could not start {}: {error}", shell_name()));
            }
        };
        let stdout = tree.child.stdout().take().expect("stdout is piped");
        let stderr = tree.child.stderr().take().expect("stderr is piped");
        let run = async {
            let (mut out, mut err) = (Capture::new(CAPTURE_EDGE), Capture::new(CAPTURE_EDGE));
            let (read_out, read_err, status) = tokio::join!(
                drain(stdout, |bytes| out.push(bytes)),
                drain(stderr, |bytes| err.push(bytes)),
                tree.child.wait()
            );
            read_out.and(read_err)?;
            Ok::<_, std::io::Error>((status?, out.text(), err.text()))
        };
        let finished = tokio::time::timeout(timeout, run).await;
        // Kills the whole tree unless the command ended by itself.
        tree.finished = matches!(finished, Ok(Ok(_)));
        drop(tree);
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

/// A call's `timeout_secs`, within 1 second and [`MAX_TIMEOUT`].
fn timeout(arguments: &Value) -> Duration {
    arguments
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_TIMEOUT, |secs| {
            Duration::from_secs(secs.clamp(1, MAX_TIMEOUT.as_secs()))
        })
}

/// The start and the end of a stream, in bounded memory.
struct Capture {
    head_limit: usize,
    tail_limit: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}

impl Capture {
    /// The first and the last `edge` bytes.
    fn new(edge: usize) -> Self {
        Self {
            head_limit: edge,
            tail_limit: edge,
            head: Vec::new(),
            tail: VecDeque::new(),
            total: 0,
        }
    }

    /// Only the last `edge` bytes.
    fn tail_only(edge: usize) -> Self {
        Self {
            head_limit: 0,
            ..Self::new(edge)
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        let room = self
            .head_limit
            .saturating_sub(self.head.len())
            .min(bytes.len());
        self.head.extend_from_slice(&bytes[..room]);
        let rest = &bytes[room..];
        let rest = &rest[rest.len().saturating_sub(self.tail_limit)..];
        self.tail.extend(rest);
        let excess = self.tail.len().saturating_sub(self.tail_limit);
        self.tail.drain(..excess);
    }

    fn kept(&self) -> u64 {
        (self.head.len() + self.tail.len()) as u64
    }

    fn text(&self) -> String {
        let (front, back) = self.tail.as_slices();
        let tail = String::from_utf8_lossy(&[front, back].concat()).into_owned();
        let head = String::from_utf8_lossy(&self.head);
        match self.total - self.kept() {
            0 => format!("{head}{tail}"),
            cut => format!("{head}\n[... {cut} bytes cut ...]\n{tail}"),
        }
    }
}

/// Read `reader` to its end in chunks, handing each to `sink`.
async fn drain(
    mut reader: impl AsyncRead + Unpin,
    mut sink: impl FnMut(&[u8]),
) -> std::io::Result<()> {
    let mut buffer = vec![0u8; 8 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        sink(&buffer[..read]);
    }
}

/// A background task's log: the first `limit` bytes of its output, then a
/// marker; later output is read and discarded so the command never blocks.
/// The end of the output is kept in memory for the task's result.
struct Log {
    file: std::fs::File,
    written: u64,
    limit: u64,
    truncated: bool,
    end: Capture,
}

impl Log {
    fn new(file: std::fs::File, limit: u64) -> Self {
        Self {
            file,
            written: 0,
            limit,
            truncated: false,
            end: Capture::tail_only(RESULT_EDGE),
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.end.push(bytes);
        let room = self
            .limit
            .saturating_sub(self.written)
            .min(bytes.len() as u64) as usize;
        if room > 0 && self.file.write_all(&bytes[..room]).is_ok() {
            self.written += room as u64;
        }
        if room < bytes.len() && !self.truncated {
            self.truncated = true;
            let _ = write!(
                self.file,
                "\n[log truncated at {} bytes; later output was discarded]\n",
                self.limit
            );
        }
    }

    fn end(&self) -> String {
        self.end.text()
    }
}

/// Run `command` to its end with its output going to `output`, at most
/// [`MAX_LOG_BYTES`] of it; dropping the future (stopping the task) kills its
/// whole process group.
async fn run_to_file(cwd: PathBuf, command: String, output: PathBuf) -> (State, String) {
    run_logged(cwd, command, output, MAX_LOG_BYTES).await
}

async fn run_logged(cwd: PathBuf, command: String, output: PathBuf, limit: u64) -> (State, String) {
    let file = match std::fs::File::create(&output) {
        Ok(file) => file,
        Err(error) => {
            return (
                State::Failed,
                format!("could not create {}: {error}", output.display()),
            );
        }
    };
    let mut tree = match Tree::spawn(&command, &cwd) {
        Ok(tree) => tree,
        Err(error) => {
            return (
                State::Failed,
                format!("could not start {}: {error}", shell_name()),
            );
        }
    };
    let stdout = tree.child.stdout().take().expect("stdout is piped");
    let stderr = tree.child.stderr().take().expect("stderr is piped");
    let log = Mutex::new(Log::new(file, limit));
    let (read_out, read_err, status) = tokio::join!(
        drain(stdout, |bytes| log.lock().unwrap().push(bytes)),
        drain(stderr, |bytes| log.lock().unwrap().push(bytes)),
        tree.child.wait()
    );
    tree.finished = true;
    let log = log.into_inner().unwrap();
    let text = |status: String| {
        let mut text = format!("{status}\n{}", truncate_middle(&log.end(), 2_000));
        if log.truncated {
            text.push_str(&format!(
                "\n[the log keeps only the first {} bytes]",
                log.limit
            ));
        }
        text
    };
    match (status, read_out.and(read_err)) {
        (Ok(status), _) if status.success() => (State::Completed, text("exit status: 0".into())),
        (Ok(status), _) => (
            State::Failed,
            text(format!(
                "exit status: {}",
                status.code().map_or("signal".into(), |c| c.to_string())
            )),
        ),
        (Err(error), _) => (
            State::Failed,
            format!("could not wait for the command: {error}"),
        ),
    }
}

/// A shell command and everything it starts: a process group on Unix, a
/// job object on Windows. Dropped before it finished by itself (cancelled,
/// timed out, stopped), it kills the whole tree.
struct Tree {
    child: Box<dyn ChildWrapper>,
    finished: bool,
}

impl Tree {
    fn spawn(command: &str, cwd: &Path) -> std::io::Result<Self> {
        let (program, args) = shell_argv(command);
        let mut wrapped = CommandWrap::with_new(program, |process| {
            process
                .args(args)
                .current_dir(cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        });
        wrapped.wrap(KillOnDrop);
        #[cfg(unix)]
        wrapped.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        wrapped.wrap(process_wrap::tokio::JobObject);
        Ok(Self {
            child: wrapped.spawn()?,
            finished: false,
        })
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if !self.finished {
            // The group's or the job's kill, not just the shell's.
            let _ = self.child.start_kill();
        }
    }
}

/// The shell and its arguments for running `command`.
fn shell_argv(command: &str) -> (&'static str, Vec<&str>) {
    if cfg!(windows) {
        let flags = ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"];
        (
            "powershell.exe",
            flags.into_iter().chain([command]).collect(),
        )
    } else {
        ("bash", vec!["-c", command])
    }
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

    /// The command for this platform's shell: bash, or PowerShell on Windows.
    fn sh<'a>(unix: &'a str, windows: &'a str) -> &'a str {
        if cfg!(windows) { windows } else { unix }
    }

    /// Output with Windows line endings made Unix ones.
    fn lines(text: &str) -> String {
        text.replace("\r\n", "\n")
    }

    /// Whether process `pid` still exists.
    fn alive(pid: u32) -> bool {
        #[cfg(unix)]
        {
            // SAFETY: signal 0 only checks that the process exists.
            unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
        }
        #[cfg(windows)]
        {
            let listed = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&listed.stdout).contains(&pid.to_string())
        }
    }

    #[test]
    fn truncates_the_middle() {
        let text = "a".repeat(10) + &"b".repeat(10);
        let cut = truncate_middle(&text, 8);
        assert!(cut.starts_with("aaaa\n[... 12 characters cut ...]\nbbbb"));
        assert_eq!(truncate_middle("short", 8), "short");
    }

    #[tokio::test]
    async fn shell_reports_status_and_streams() {
        let tools = Tools::new(std::env::temp_dir());
        let ok = tools
            .call(
                "c",
                SHELL,
                &json!({"command": sh("echo out; echo err >&2", "Write-Output out; [Console]::Error.WriteLine('err')")}),
            )
            .await;
        assert!(!ok.is_error, "{}", ok.text);
        let text = lines(&ok.text);
        assert!(text.contains("exit status: 0"));
        assert!(text.contains("stdout:\nout\n"), "{text}");
        assert!(text.contains("stderr:\nerr\n"), "{text}");
        let failed = tools.call("c", SHELL, &json!({"command": "exit 3"})).await;
        assert!(failed.is_error);
        assert!(failed.text.contains("exit status: 3"));
    }

    #[tokio::test]
    async fn shell_times_out() {
        let tools = Tools::new(std::env::temp_dir());
        let out = tools
            .call(
                "c",
                SHELL,
                &json!({"command": sh("sleep 5", "Start-Sleep 5"), "timeout_secs": 1}),
            )
            .await;
        assert!(out.is_error);
        assert!(out.text.contains("timed out after 1s"));
    }

    #[tokio::test]
    async fn cancelling_kills_what_the_shell_started() {
        let dir = std::env::temp_dir().join(format!("aw-harness-group-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tools = Tools::new(&dir);
        let call = json!({"command": sh(
            "sleep 30 & echo $! > pid; wait",
            "$p = Start-Process ping -ArgumentList '-n','60','127.0.0.1' -PassThru -WindowStyle Hidden; Set-Content pid $p.Id; Wait-Process -Id $p.Id",
        )});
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
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut still = true;
        for _ in 0..100 {
            still = alive(pid);
            if !still {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let alive = still;
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            !alive,
            "the background sleep outlived the cancelled command"
        );
    }

    #[test]
    fn timeouts_stay_within_bounds() {
        assert_eq!(timeout(&json!({"timeout_secs": u64::MAX})), MAX_TIMEOUT);
        assert_eq!(timeout(&json!({"timeout_secs": 0})), Duration::from_secs(1));
        assert_eq!(timeout(&json!({})), DEFAULT_TIMEOUT);
        let spec = shell_spec(false);
        assert_eq!(
            spec.parameters["properties"]["timeout_secs"]["maximum"],
            MAX_TIMEOUT.as_secs()
        );
    }

    #[tokio::test]
    async fn the_largest_timeout_does_not_panic() {
        let tools = Tools::new(std::env::temp_dir());
        let out = tools
            .call(
                "c",
                SHELL,
                &json!({"command": "echo ok", "timeout_secs": u64::MAX}),
            )
            .await;
        assert!(!out.is_error && out.text.contains("ok"), "{}", out.text);
    }

    #[test]
    fn captures_keep_bounded_ends() {
        let mut capture = Capture::new(10);
        for chunk in (0..100u8).collect::<Vec<_>>().chunks(7) {
            let text: Vec<u8> = chunk.iter().map(|n| b'a' + n % 26).collect();
            capture.push(&text);
        }
        assert_eq!(capture.total, 100);
        assert_eq!(capture.kept(), 20);
        assert_eq!(
            capture.text(),
            "abcdefghij\n[... 80 bytes cut ...]\nmnopqrstuv"
        );
        let mut end = Capture::tail_only(4);
        end.push(b"0123456789");
        assert_eq!(end.text(), "\n[... 6 bytes cut ...]\n6789");
    }

    #[tokio::test]
    async fn noisy_commands_come_back_bounded() {
        let tools = Tools::new(std::env::temp_dir());
        let out = tools
            .call(
                "c",
                SHELL,
                &json!({"command": sh(
                    "head -c 3000000 /dev/zero | tr '\\0' a; echo; echo end-marker",
                    "Write-Output ('a' * 3000000); Write-Output end-marker",
                )}),
            )
            .await;
        assert!(
            out.text.chars().count() <= MAX_OUTPUT_CHARS + 100,
            "{}",
            out.text.len()
        );
        // The capture's cut and then the conversation limit's both fall in the middle.
        assert!(out.text.contains("characters cut") || out.text.contains("bytes cut"));
        assert!(out.text.contains("end-marker"));
    }

    #[tokio::test]
    async fn background_logs_are_capped_and_drained() {
        let dir = std::env::temp_dir().join(format!("aw-harness-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("t1.log");
        let (state, result) = run_logged(
            dir.clone(),
            sh(
                "head -c 100000 /dev/zero | tr '\\0' b; echo; echo finished-ok",
                "Write-Output ('b' * 100000); Write-Output finished-ok",
            )
            .into(),
            log.clone(),
            1000,
        )
        .await;
        assert_eq!(state, State::Completed);
        assert!(result.contains("finished-ok"), "{result}");
        assert!(result.contains("only the first 1000 bytes"));
        let written = std::fs::read_to_string(&log).unwrap();
        assert!(written.len() < 1100, "{}", written.len());
        assert!(lines(&written).ends_with("later output was discarded]\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn rejects_bad_calls() {
        let tools = Tools::new(std::env::temp_dir());
        assert!(tools.call("c", "nope", &json!({})).await.is_error);
        assert!(tools.call("c", SHELL, &json!({})).await.is_error);
    }
}
