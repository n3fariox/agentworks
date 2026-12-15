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

/// What a shell command shows while it runs.
#[derive(Clone, Debug, PartialEq)]
pub enum Stream {
    /// More of its output, stdout and stderr as they arrive.
    Output(String),
    /// It ended, with this exit code when it exited by itself.
    Exit(Option<i32>),
}

/// Receives the live output of a call: its id and what happened.
pub type StreamSink = Arc<dyn Fn(&str, Stream) + Send + Sync>;

/// Live output stops after this much per command; the command goes on.
pub const MAX_STREAM: usize = 1024 * 1024;
/// Output waits at most this long before it is sent.
const STREAM_EVERY: Duration = Duration::from_millis(100);
/// Output is sent at once when this much has gathered.
const STREAM_BATCH: usize = 8 * 1024;

/// Which of a command's output pipes bytes came from.
#[derive(Clone, Copy)]
enum Pipe {
    Stdout = 0,
    Stderr = 1,
}

/// Turns a command's output bytes into text batches for a [`StreamSink`]:
/// decodes each pipe's UTF-8 on its own across chunk boundaries (the pipes
/// interleave, so a character split in one must not take bytes of the other),
/// gathers small writes, and stops after [`MAX_STREAM`].
struct Streamer {
    emit: Box<dyn FnMut(String) + Send>,
    /// The start of a character not yet complete, per [`Pipe`].
    undecoded: [Vec<u8>; 2],
    text: String,
    last: std::time::Instant,
    sent: usize,
    stopped: bool,
}

impl Streamer {
    fn new(emit: impl FnMut(String) + Send + 'static) -> Self {
        Self {
            emit: Box::new(emit),
            undecoded: [Vec::new(), Vec::new()],
            text: String::new(),
            last: std::time::Instant::now(),
            sent: 0,
            stopped: false,
        }
    }

    fn push(&mut self, pipe: Pipe, bytes: &[u8]) {
        if self.stopped {
            return;
        }
        self.undecoded[pipe as usize].extend_from_slice(bytes);
        self.decode(pipe, false);
        if self.text.len() >= STREAM_BATCH || self.last.elapsed() >= STREAM_EVERY {
            self.flush();
        }
    }

    /// Send what waited longer than [`STREAM_EVERY`].
    fn tick(&mut self) {
        if self.last.elapsed() >= STREAM_EVERY {
            self.flush();
        }
    }

    /// Decode a pipe's whole characters; at the end, the rest too, lossily.
    fn decode(&mut self, pipe: Pipe, end: bool) {
        let undecoded = &mut self.undecoded[pipe as usize];
        loop {
            match std::str::from_utf8(undecoded) {
                Ok(text) => {
                    self.text.push_str(text);
                    undecoded.clear();
                    return;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    self.text
                        .push_str(std::str::from_utf8(&undecoded[..valid]).unwrap());
                    match error.error_len() {
                        Some(bad) => {
                            self.text.push(char::REPLACEMENT_CHARACTER);
                            undecoded.drain(..valid + bad);
                        }
                        // An incomplete character waits for its next bytes.
                        None if !end => {
                            undecoded.drain(..valid);
                            return;
                        }
                        None => {
                            self.text.push(char::REPLACEMENT_CHARACTER);
                            undecoded.clear();
                            return;
                        }
                    }
                }
            }
        }
    }

    fn flush(&mut self) {
        self.last = std::time::Instant::now();
        if self.text.is_empty() || self.stopped {
            return;
        }
        let mut text = std::mem::take(&mut self.text);
        let room = MAX_STREAM.saturating_sub(self.sent);
        if text.len() > room {
            let mut cut = room;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push_str("\n[live output stops here; the command goes on]\n");
            self.stopped = true;
        }
        self.sent += text.len();
        (self.emit)(text);
    }

    fn finish(&mut self) {
        if !self.stopped {
            self.decode(Pipe::Stdout, true);
            self.decode(Pipe::Stderr, true);
            self.flush();
        }
    }
}

/// Runs `work` while flushing `streamer` every [`STREAM_EVERY`], so output
/// written before a pause is not held back until the next write.
async fn with_ticks<T>(
    streamer: Option<&Mutex<Streamer>>,
    work: impl std::future::Future<Output = T>,
) -> T {
    let Some(streamer) = streamer else {
        return work.await;
    };
    tokio::pin!(work);
    let mut ticks = tokio::time::interval(STREAM_EVERY);
    loop {
        tokio::select! {
            result = &mut work => return result,
            _ = ticks.tick() => streamer.lock().unwrap().tick(),
        }
    }
}

/// Runs tool calls in one working directory, with a session's MCP servers.
#[derive(Clone)]
pub struct Tools {
    cwd: PathBuf,
    mcp: Option<Arc<McpServers>>,
    tasks: Option<Arc<Tasks>>,
    stream: Option<StreamSink>,
}

impl Tools {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            mcp: None,
            tasks: None,
            stream: None,
        }
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Send shell commands' output to `sink` while they run.
    pub fn with_stream(mut self, sink: StreamSink) -> Self {
        self.stream = Some(sink);
        self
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
                self.shell(id, command, timeout(arguments)).await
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
        let live = self.stream.is_some().then(|| tasks.clone());
        match tasks.start("shell", &name, call_id, move |id, output| {
            // A background command's output streams through its task, which
            // outlives the turn that started it.
            let streamer = live.map(|tasks| Streamer::new(move |text| tasks.stream(&id, text)));
            run_to_file(cwd, line, output, streamer)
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

    async fn shell(&self, id: &str, command: &str, timeout: Duration) -> Output {
        let mut tree = match Tree::spawn(command, &self.cwd) {
            Ok(tree) => tree,
            Err(error) => {
                return Output::error(format!("could not start {}: {error}", shell_name()));
            }
        };
        let stdout = tree.child.stdout().take().expect("stdout is piped");
        let stderr = tree.child.stderr().take().expect("stderr is piped");
        let streamer = self.stream.clone().map(|sink| {
            let id = id.to_owned();
            Mutex::new(Streamer::new(move |text| sink(&id, Stream::Output(text))))
        });
        let live = |pipe, bytes: &[u8]| {
            if let Some(streamer) = &streamer {
                streamer.lock().unwrap().push(pipe, bytes);
            }
        };
        let run = async {
            let (mut out, mut err) = (Capture::new(CAPTURE_EDGE), Capture::new(CAPTURE_EDGE));
            let (read_out, read_err, status) = tokio::join!(
                drain(stdout, |bytes| {
                    out.push(bytes);
                    live(Pipe::Stdout, bytes);
                }),
                drain(stderr, |bytes| {
                    err.push(bytes);
                    live(Pipe::Stderr, bytes);
                }),
                tree.child.wait()
            );
            read_out.and(read_err)?;
            Ok::<_, std::io::Error>((status?, out.text(), err.text()))
        };
        let finished = tokio::time::timeout(timeout, with_ticks(streamer.as_ref(), run)).await;
        // Kills the whole tree unless the command ended by itself.
        tree.finished = matches!(finished, Ok(Ok(_)));
        drop(tree);
        if let (Some(streamer), Some(sink)) = (&streamer, &self.stream) {
            streamer.lock().unwrap().finish();
            let code = match &finished {
                Ok(Ok((status, _, _))) => status.code(),
                _ => None,
            };
            sink(id, Stream::Exit(code));
        }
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
async fn run_to_file(
    cwd: PathBuf,
    command: String,
    output: PathBuf,
    streamer: Option<Streamer>,
) -> (State, String) {
    run_logged(cwd, command, output, MAX_LOG_BYTES, streamer).await
}

async fn run_logged(
    cwd: PathBuf,
    command: String,
    output: PathBuf,
    limit: u64,
    streamer: Option<Streamer>,
) -> (State, String) {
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
    let streamer = streamer.map(Mutex::new);
    let push = |pipe, bytes: &[u8]| {
        log.lock().unwrap().push(bytes);
        if let Some(streamer) = &streamer {
            streamer.lock().unwrap().push(pipe, bytes);
        }
    };
    let (read_out, read_err, status) = with_ticks(streamer.as_ref(), async {
        tokio::join!(
            drain(stdout, |bytes| push(Pipe::Stdout, bytes)),
            drain(stderr, |bytes| push(Pipe::Stderr, bytes)),
            tree.child.wait()
        )
    })
    .await;
    tree.finished = true;
    if let Some(streamer) = &streamer {
        streamer.lock().unwrap().finish();
    }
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
            None,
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

    #[test]
    fn streamer_decodes_split_characters_and_caps() {
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut streamer = {
            let sent = sent.clone();
            Streamer::new(move |text| sent.lock().unwrap().push(text))
        };
        // "é" split across two writes, both inside one batch window.
        streamer.push(Pipe::Stdout, b"caf\xc3");
        // Stderr writes between the halves of stdout's "é".
        streamer.push(Pipe::Stderr, b"\xe2\x9c");
        streamer.push(Pipe::Stdout, b"\xa9 ");
        streamer.push(Pipe::Stderr, b"\x93!");
        assert!(
            sent.lock().unwrap().is_empty(),
            "small writes wait for the batch"
        );
        streamer.push(Pipe::Stdout, &vec![b'x'; STREAM_BATCH]);
        assert_eq!(sent.lock().unwrap().len(), 1, "a full batch goes at once");
        // Each pipe's character whole, never mixed with the other's bytes.
        let first = sent.lock().unwrap()[0].clone();
        assert!(first.starts_with("café ✓!"), "{:?}", &first[..12]);
        streamer.push(Pipe::Stdout, &vec![b'y'; MAX_STREAM]);
        streamer.push(Pipe::Stdout, b"after the cap");
        streamer.finish();
        let sent = sent.lock().unwrap();
        let total: usize = sent.iter().map(String::len).sum();
        assert!(total <= MAX_STREAM + 100, "{total}");
        assert!(sent.last().unwrap().ends_with("the command goes on]\n"));
        assert!(!sent.concat().contains("after the cap"));
    }

    #[tokio::test]
    async fn shell_streams_output_as_it_comes_then_the_exit() {
        let seen = Arc::new(Mutex::new(
            Vec::<(String, Stream, std::time::Instant)>::new(),
        ));
        let sink: StreamSink = {
            let seen = seen.clone();
            Arc::new(move |id: &str, stream| {
                seen.lock()
                    .unwrap()
                    .push((id.to_owned(), stream, std::time::Instant::now()))
            })
        };
        let tools = Tools::new(std::env::temp_dir()).with_stream(sink);
        let out = tools
            .call(
                "c1",
                SHELL,
                &json!({"command": sh(
                    "echo one; sleep 0.6; echo two; exit 4",
                    "Write-Output one; Start-Sleep -Milliseconds 600; Write-Output two; exit 4"
                )}),
            )
            .await;
        assert!(out.text.contains("exit status: 4"), "{}", out.text);
        let seen = seen.lock().unwrap();
        assert!(seen.iter().all(|(id, ..)| id == "c1"));
        let (last, outputs) = seen.split_last().unwrap();
        assert_eq!(last.1, Stream::Exit(Some(4)));
        let text: String = outputs
            .iter()
            .map(|(_, stream, _)| match stream {
                Stream::Output(text) => text.as_str(),
                Stream::Exit(_) => panic!("exit before the end"),
            })
            .collect();
        assert_eq!(lines(&text), "one\ntwo\n");
        // "one" went out during the pause, not with "two".
        let first = &outputs[0];
        assert!(
            matches!(&first.1, Stream::Output(t) if lines(t) == "one\n"),
            "{outputs:?}"
        );
        assert!(last.2.duration_since(first.2) >= Duration::from_millis(400));
    }

    #[tokio::test]
    async fn background_output_streams_to_its_task() {
        let dir = std::env::temp_dir().join(format!("aw-harness-stream-{}", std::process::id()));
        let tasks = Tasks::new(dir.clone());
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        tasks.subscribe(events);
        let tools = Tools::new(std::env::temp_dir())
            .with_tasks(tasks)
            .with_stream(Arc::new(|_: &str, _| {}));
        let started = tools
            .call(
                "c2",
                SHELL,
                &json!({"command": sh("echo hi; sleep 0.3; echo bye", "Write-Output hi; Start-Sleep -Milliseconds 300; Write-Output bye"),
                        "background": true}),
            )
            .await;
        assert!(!started.is_error, "{}", started.text);
        let mut text = String::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(20), received.recv())
                .await
                .unwrap()
                .unwrap();
            match event {
                crate::tasks::Event::Output { call_id, data, .. } => {
                    assert_eq!(call_id, "c2");
                    text.push_str(&data);
                }
                crate::tasks::Event::State { .. } => break,
                _ => {}
            }
        }
        assert_eq!(lines(&text), "hi\nbye\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rejects_bad_calls() {
        let tools = Tools::new(std::env::temp_dir());
        assert!(tools.call("c", "nope", &json!({})).await.is_error);
        assert!(tools.call("c", SHELL, &json!({})).await.is_error);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_runs_in_configured_cwd_not_process_cwd() {
        let dir = std::env::temp_dir().join(format!("aw-harness-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = std::fs::canonicalize(&dir).unwrap();
        let tasks = Tasks::new(dir.join("tasks"));
        let tools = Tools::new(&canonical).with_tasks(tasks.clone());

        let fg = tools
            .call("c1", SHELL, &json!({"command": "pwd; echo PWD=$PWD"}))
            .await;
        assert!(!fg.is_error, "{}", fg.text);
        let expected = canonical.to_string_lossy();
        assert!(
            fg.text.contains(&format!("stdout:\n{expected}\nPWD={expected}\n")),
            "{}",
            fg.text
        );

        let bg = tools
            .call("c2", SHELL, &json!({"command": "pwd", "background": true}))
            .await;
        assert!(!bg.is_error, "{}", bg.text);
        let waited = tasks.handle(&json!({"action": "wait", "id": "t1"})).await;
        assert!(!waited.is_error, "{}", waited.text);
        assert!(waited.text.contains(expected.as_ref()), "{}", waited.text);

        std::fs::remove_dir_all(&dir).ok();
    }
}
