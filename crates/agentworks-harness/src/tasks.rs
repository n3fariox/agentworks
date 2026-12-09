//! Background tasks: shell commands and subagents that outlive the tool call
//! and the turn that started them. A session owns its tasks. The model hears
//! of each finished task once, as a note before its next request, and can
//! list, wait for, read and stop them with the `tasks` tool.
use crate::{provider::ToolSpec, tools::Output};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc::UnboundedSender},
    task::AbortHandle,
};

pub const TASKS: &str = "tasks";
const RESULT_TAIL: usize = 4_000;
const MAX_WAIT: Duration = Duration::from_secs(600);
/// The most tasks one session runs at once.
pub const MAX_RUNNING: usize = 16;
/// Finished tasks a session keeps, with their logs; older ones are pruned.
pub const MAX_FINISHED: usize = 32;
/// The most bytes the logs of a session's finished tasks keep.
pub const MAX_FINISHED_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Running,
    Completed,
    Failed,
    Stopped,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// What a client is told about tasks.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Spawned {
        id: String,
        name: String,
        kind: &'static str,
        call_id: String,
        output: PathBuf,
    },
    Progress {
        id: String,
        summary: String,
    },
    /// More of a background command's output, for the tool call that started it.
    Output {
        id: String,
        call_id: String,
        data: String,
    },
    State {
        id: String,
        state: State,
        call_id: String,
        summary: String,
    },
}

struct Task {
    name: String,
    kind: &'static str,
    call_id: String,
    state: State,
    output: PathBuf,
    result: String,
    /// The model has been told how it ended.
    delivered: bool,
    abort: Option<AbortHandle>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    tasks: BTreeMap<u64, Task>,
    events: Option<UnboundedSender<Event>>,
}

/// One session's tasks.
pub struct Tasks {
    dir: PathBuf,
    inner: Mutex<Inner>,
    finished: Notify,
    max_finished: usize,
    max_finished_bytes: u64,
}

/// Whether `name` is a task log this module writes (`t<n>.log`).
fn is_log(name: &str) -> bool {
    name.strip_suffix(".log")
        .and_then(|id| id.strip_prefix('t'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn parse_id(id: &str) -> Option<u64> {
    id.strip_prefix('t')?.parse().ok()
}

fn ok(text: impl Into<String>) -> Output {
    Output {
        text: text.into(),
        is_error: false,
    }
}

fn error(text: impl Into<String>) -> Output {
    Output {
        text: text.into(),
        is_error: true,
    }
}

/// The end of a file's text, reading at most four bytes per character.
pub fn tail(path: &Path, chars: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let length = file.metadata().map_or(0, |m| m.len());
    let start = length.saturating_sub(chars as u64 * 4);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err()
        || file.take(chars as u64 * 4).read_to_end(&mut bytes).is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let count = text.chars().count();
    let text: String = text.chars().skip(count.saturating_sub(chars)).collect();
    if start > 0 || count > chars {
        format!("[... earlier output not shown]\n{text}")
    } else {
        text
    }
}

impl Tasks {
    /// Tasks whose output files go in `dir`.
    /// Tasks whose logs go in `dir`. Logs an earlier process left there are
    /// deleted: their tasks are not restored.
    pub fn new(dir: impl Into<PathBuf>) -> Arc<Self> {
        Self::with_retention(dir, MAX_FINISHED, MAX_FINISHED_BYTES)
    }

    fn with_retention(
        dir: impl Into<PathBuf>,
        max_finished: usize,
        max_finished_bytes: u64,
    ) -> Arc<Self> {
        let tasks = Self {
            dir: dir.into(),
            inner: Mutex::default(),
            finished: Notify::new(),
            max_finished,
            max_finished_bytes,
        };
        tasks.remove_logs();
        Arc::new(tasks)
    }

    /// Delete every task log in the directory.
    fn remove_logs(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(is_log) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let _ = std::fs::remove_dir(&self.dir);
    }

    /// Stop every task and delete the logs: the session is closing.
    pub fn close(&self) {
        self.stop_all();
        self.inner.lock().unwrap().tasks.clear();
        self.remove_logs();
    }

    /// Keep at most `max_finished` finished tasks and `max_finished_bytes`
    /// of their logs, dropping the oldest, those the model was told about
    /// first, and deleting their logs.
    fn prune(&self, inner: &mut Inner) {
        let size = |task: &Task| std::fs::metadata(&task.output).map_or(0, |m| m.len());
        loop {
            let finished: Vec<(u64, bool, u64)> = inner
                .tasks
                .iter()
                .filter(|(_, task)| task.state != State::Running)
                .map(|(n, task)| (*n, task.delivered, size(task)))
                .collect();
            let bytes: u64 = finished.iter().map(|(_, _, b)| b).sum();
            if finished.len() <= self.max_finished && bytes <= self.max_finished_bytes {
                return;
            }
            let oldest = finished
                .iter()
                .find(|(_, delivered, _)| *delivered)
                .or(finished.first())
                .map(|(n, _, _)| *n);
            let Some(task) = oldest.and_then(|n| inner.tasks.remove(&n)) else {
                return;
            };
            let _ = std::fs::remove_file(&task.output);
        }
    }

    /// Send task events to `events` from now on.
    pub fn subscribe(&self, events: UnboundedSender<Event>) {
        self.inner.lock().unwrap().events = Some(events);
    }

    fn emit(inner: &Inner, event: Event) {
        if let Some(events) = &inner.events {
            let _ = events.send(event);
        }
    }

    /// Start a task. `run` gets the task's id and output file and ends with
    /// its state and result; stopping the task drops it.
    pub fn start<F>(
        self: &Arc<Self>,
        kind: &'static str,
        name: &str,
        call_id: &str,
        run: impl FnOnce(String, PathBuf) -> F,
    ) -> std::io::Result<(String, PathBuf)>
    where
        F: Future<Output = (State, String)> + Send + 'static,
    {
        std::fs::create_dir_all(&self.dir)?;
        let mut inner = self.inner.lock().unwrap();
        let running = inner
            .tasks
            .values()
            .filter(|task| task.state == State::Running)
            .count();
        if running >= MAX_RUNNING {
            return Err(std::io::Error::other(format!(
                "{MAX_RUNNING} background tasks are already running; wait for or stop one first"
            )));
        }
        inner.next += 1;
        let number = inner.next;
        let id = format!("t{number}");
        let output = self.dir.join(format!("{id}.log"));
        let work = run(id.clone(), output.clone());
        let tasks = self.clone();
        let handle = tokio::spawn(async move {
            let (state, result) = work.await;
            tasks.finish(number, state, result);
        });
        inner.tasks.insert(
            number,
            Task {
                name: name.to_owned(),
                kind,
                call_id: call_id.to_owned(),
                state: State::Running,
                output: output.clone(),
                result: String::new(),
                delivered: false,
                abort: Some(handle.abort_handle()),
            },
        );
        Self::emit(
            &inner,
            Event::Spawned {
                id: id.clone(),
                name: name.to_owned(),
                kind,
                call_id: call_id.to_owned(),
                output: output.clone(),
            },
        );
        Ok((id, output))
    }

    /// Pass on more of a running task's output.
    pub fn stream(&self, id: &str, data: String) {
        let inner = self.inner.lock().unwrap();
        let task = parse_id(id).and_then(|n| inner.tasks.get(&n));
        if let Some(task) = task.filter(|task| task.state == State::Running) {
            let event = Event::Output {
                id: id.to_owned(),
                call_id: task.call_id.clone(),
                data,
            };
            Self::emit(&inner, event);
        }
    }

    pub fn progress(&self, id: &str, summary: impl Into<String>) {
        let inner = self.inner.lock().unwrap();
        let running = parse_id(id)
            .and_then(|n| inner.tasks.get(&n))
            .is_some_and(|task| task.state == State::Running);
        if running {
            Self::emit(
                &inner,
                Event::Progress {
                    id: id.to_owned(),
                    summary: summary.into(),
                },
            );
        }
    }

    fn finish(&self, number: u64, state: State, result: String) {
        let mut inner = self.inner.lock().unwrap();
        let Some(task) = inner.tasks.get_mut(&number) else {
            return;
        };
        if task.state != State::Running {
            return;
        }
        task.state = state;
        task.result = result;
        task.abort = None;
        let event = Event::State {
            id: format!("t{number}"),
            state,
            call_id: task.call_id.clone(),
            summary: task.result.clone(),
        };
        Self::emit(&inner, event);
        self.prune(&mut inner);
        drop(inner);
        self.finished.notify_waiters();
    }

    /// Stop a running task. Whether it was running.
    pub fn stop(&self, id: &str) -> bool {
        let abort = {
            let mut inner = self.inner.lock().unwrap();
            match parse_id(id).and_then(|n| inner.tasks.get_mut(&n)) {
                Some(task) if task.state == State::Running => task.abort.take(),
                _ => None,
            }
        };
        let Some(abort) = abort else {
            return false;
        };
        abort.abort();
        if let Some(number) = parse_id(id) {
            self.finish(number, State::Stopped, "stopped before it finished".into());
        }
        true
    }

    pub fn stop_all(&self) {
        let running: Vec<String> = {
            let inner = self.inner.lock().unwrap();
            inner
                .tasks
                .iter()
                .filter(|(_, task)| task.state == State::Running)
                .map(|(n, _)| format!("t{n}"))
                .collect()
        };
        for id in running {
            self.stop(&id);
        }
    }

    fn report(number: u64, task: &Task) -> String {
        format!(
            "[background task t{number} ({} {}) {}]\n{}",
            task.kind,
            task.name,
            task.state.word(),
            task.result
        )
    }

    /// Finished tasks the model has not been told about, now told.
    pub fn take_finished(&self) -> Vec<String> {
        let mut inner = self.inner.lock().unwrap();
        inner
            .tasks
            .iter_mut()
            .filter(|(_, task)| task.state != State::Running && !task.delivered)
            .map(|(number, task)| {
                task.delivered = true;
                Self::report(*number, task)
            })
            .collect()
    }

    pub fn running(&self) -> usize {
        let inner = self.inner.lock().unwrap();
        inner
            .tasks
            .values()
            .filter(|task| task.state == State::Running)
            .count()
    }

    fn list(&self) -> String {
        let inner = self.inner.lock().unwrap();
        if inner.tasks.is_empty() {
            return "No background tasks.".into();
        }
        inner
            .tasks
            .iter()
            .map(|(number, task)| {
                format!(
                    "t{number} {} {} — {} (output: {})",
                    task.kind,
                    task.name,
                    task.state.word(),
                    task.output.display()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Wait until `id` (or, without one, any undelivered task) has finished.
    async fn wait(&self, id: Option<u64>, timeout: Duration) -> Output {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.finished.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut inner = self.inner.lock().unwrap();
                match id {
                    Some(number) => match inner.tasks.get_mut(&number) {
                        None => return error(format!("tasks: no task t{number}")),
                        Some(task) if task.state != State::Running => {
                            task.delivered = true;
                            return ok(Self::report(number, task));
                        }
                        Some(_) => {}
                    },
                    None => {
                        let ready: Vec<String> = inner
                            .tasks
                            .iter_mut()
                            .filter(|(_, task)| task.state != State::Running && !task.delivered)
                            .map(|(number, task)| {
                                task.delivered = true;
                                Self::report(*number, task)
                            })
                            .collect();
                        if !ready.is_empty() {
                            return ok(ready.join("\n\n"));
                        }
                        if !inner.tasks.values().any(|t| t.state == State::Running) {
                            return ok("No background task is running.");
                        }
                    }
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return ok(format!(
                    "Still running after {}s; wait again or keep working.",
                    timeout.as_secs()
                ));
            }
        }
    }

    pub fn spec() -> ToolSpec {
        ToolSpec {
            name: TASKS.into(),
            description: "Manage background tasks (shell commands started with background: true, \
                and background agents). `list` shows them; `wait` blocks until the given task, or \
                any task, finishes (up to timeout_secs, default 300); `output` reads the end of a \
                task's output; `stop` ends one. You are also told when each task finishes."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "wait", "output", "stop"]},
                    "id": {"type": "string", "description": "A task id such as t1."},
                    "timeout_secs": {"type": "integer", "minimum": 1}
                },
                "required": ["action"]
            }),
        }
    }

    /// Run one `tasks` call.
    pub async fn handle(&self, arguments: &Value) -> Output {
        let id = arguments["id"].as_str();
        let number = match id.map(|id| parse_id(id).ok_or(id)) {
            Some(Err(bad)) => return error(format!("tasks: `{bad}` is not a task id")),
            Some(Ok(number)) => Some(number),
            None => None,
        };
        match arguments["action"].as_str() {
            Some("list") => ok(self.list()),
            Some("wait") => {
                let timeout = arguments["timeout_secs"]
                    .as_u64()
                    .map_or(Duration::from_secs(300), Duration::from_secs)
                    .min(MAX_WAIT);
                self.wait(number, timeout).await
            }
            Some("output") => {
                let Some(number) = number else {
                    return error("tasks output: `id` is required");
                };
                let path = {
                    let inner = self.inner.lock().unwrap();
                    inner.tasks.get(&number).map(|t| t.output.clone())
                };
                match path {
                    Some(path) => ok(tail(&path, RESULT_TAIL)),
                    None => error(format!("tasks: no task t{number}")),
                }
            }
            Some("stop") => match id {
                Some(id) if self.stop(id) => ok(format!("Stopped {id}.")),
                Some(id) => ok(format!("{id} was not running.")),
                None => error("tasks stop: `id` is required"),
            },
            _ => error("tasks: `action` must be list, wait, output or stop"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("aw-harness-tasks-{name}-{}", std::process::id()))
    }

    #[tokio::test]
    async fn tasks_report_once_and_can_be_awaited() {
        let tasks = Tasks::new(dir("report"));
        let (events, mut received) = mpsc::unbounded_channel();
        tasks.subscribe(events);
        let (id, output) = tasks
            .start("shell", "echo hi", "call-1", |_, path| async move {
                std::fs::write(&path, "hi\n").unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                (State::Completed, "exit status: 0".to_owned())
            })
            .unwrap();
        assert_eq!(id, "t1");
        assert!(tasks.take_finished().is_empty());
        let waited = tasks.handle(&json!({"action": "wait", "id": "t1"})).await;
        assert!(
            waited.text.contains("t1 (shell echo hi) completed"),
            "{}",
            waited.text
        );
        // Waiting delivered it: the next request does not repeat it.
        assert!(tasks.take_finished().is_empty());
        let read = tasks.handle(&json!({"action": "output", "id": "t1"})).await;
        assert_eq!(read.text, "hi\n");
        assert!(
            matches!(received.recv().await, Some(Event::Spawned { id, kind: "shell", call_id, output: o, .. })
            if id == "t1" && call_id == "call-1" && o == output)
        );
        assert!(matches!(
            received.recv().await,
            Some(Event::State {
                state: State::Completed,
                ..
            })
        ));
        std::fs::remove_dir_all(dir("report")).ok();
    }

    #[test]
    fn tail_reads_only_the_end() {
        let path = dir("tail").with_extension("log");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = "x".repeat(2_000_000);
        text.push_str("THE END");
        std::fs::write(&path, &text).unwrap();
        let end = tail(&path, 100);
        assert!(end.starts_with("[... earlier output not shown]\n"));
        assert!(end.ends_with("THE END"));
        assert_eq!(end.lines().last().unwrap().chars().count(), 100);
        std::fs::write(&path, "short").unwrap();
        assert_eq!(tail(&path, 100), "short");
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn at_most_sixteen_tasks_run_at_once() {
        let tasks = Tasks::new(dir("cap"));
        let slow = |_: String, _: PathBuf| async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            (State::Completed, String::new())
        };
        for _ in 0..MAX_RUNNING {
            tasks.start("shell", "slow", "c", slow).unwrap();
        }
        let refused = tasks.start("shell", "one more", "c", slow).unwrap_err();
        assert!(refused.to_string().contains("already running"));
        tasks.stop("t1");
        assert!(tasks.start("shell", "now fits", "c", slow).is_ok());
        tasks.stop_all();
        std::fs::remove_dir_all(dir("cap")).ok();
    }

    /// A task that writes `bytes` to its log and finishes.
    fn writer(
        bytes: usize,
    ) -> impl FnOnce(String, PathBuf) -> std::pin::Pin<Box<dyn Future<Output = (State, String)> + Send>>
    {
        move |_, path| {
            Box::pin(async move {
                std::fs::write(&path, vec![b'x'; bytes]).unwrap();
                (State::Completed, String::new())
            })
        }
    }

    async fn settle(tasks: &Tasks) {
        while tasks.running() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn logs(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort_by_key(|n| {
            n.trim_start_matches('t')
                .trim_end_matches(".log")
                .parse::<u64>()
                .unwrap_or(0)
        });
        names
    }

    #[tokio::test]
    async fn finished_tasks_and_their_logs_are_pruned_oldest_first() {
        let path = dir("retain");
        let tasks = Tasks::with_retention(&path, 4, u64::MAX);
        for _ in 0..10 {
            tasks.start("shell", "w", "c", writer(10)).unwrap();
            settle(&tasks).await;
        }
        assert_eq!(logs(&path), ["t7.log", "t8.log", "t9.log", "t10.log"]);
        assert_eq!(
            tasks
                .handle(&json!({"action": "list"}))
                .await
                .text
                .lines()
                .count(),
            4
        );
        std::fs::remove_dir_all(&path).ok();
    }

    #[tokio::test]
    async fn log_bytes_are_bounded_and_told_tasks_go_first() {
        let path = dir("bytes");
        let tasks = Tasks::with_retention(&path, 100, 250);
        tasks.start("shell", "a", "c", writer(100)).unwrap();
        settle(&tasks).await;
        tasks.start("shell", "b", "c", writer(100)).unwrap();
        settle(&tasks).await;
        // The model hears of t1 and t2; t3 is still news when t4 pushes past 250 bytes.
        assert_eq!(tasks.take_finished().len(), 2);
        tasks.start("shell", "c", "c", writer(100)).unwrap();
        settle(&tasks).await;
        assert_eq!(logs(&path), ["t2.log", "t3.log"]);
        tasks.start("shell", "d", "c", writer(100)).unwrap();
        settle(&tasks).await;
        assert_eq!(logs(&path), ["t3.log", "t4.log"]);
        std::fs::remove_dir_all(&path).ok();
    }

    #[tokio::test]
    async fn reopening_removes_stale_logs_and_closing_removes_all() {
        let path = dir("stale");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("t7.log"), "old").unwrap();
        std::fs::write(path.join("notes.txt"), "not ours").unwrap();
        let tasks = Tasks::new(&path);
        assert_eq!(logs(&path), ["notes.txt"]);
        tasks
            .start("shell", "slow", "c", |_, log| async move {
                std::fs::write(&log, "running").unwrap();
                tokio::time::sleep(Duration::from_secs(60)).await;
                (State::Completed, String::new())
            })
            .unwrap();
        tasks.start("shell", "w", "c", writer(5)).unwrap();
        while logs(&path).len() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tasks.close();
        assert_eq!(tasks.running(), 0);
        assert_eq!(logs(&path), ["notes.txt"]);
        std::fs::remove_dir_all(&path).ok();
    }

    #[tokio::test]
    async fn stopping_drops_the_work_and_is_reported() {
        let tasks = Tasks::new(dir("stop"));
        let (dropped, mut was_dropped) = mpsc::unbounded_channel::<()>();
        struct Guard(mpsc::UnboundedSender<()>);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        tasks
            .start("agent", "slow", "c", |_, _| async move {
                let _guard = Guard(dropped);
                tokio::time::sleep(Duration::from_secs(60)).await;
                (State::Completed, String::new())
            })
            .unwrap();
        assert_eq!(tasks.running(), 1);
        tokio::task::yield_now().await;
        assert!(tasks.stop("t1"));
        assert!(!tasks.stop("t1"));
        assert!(was_dropped.recv().await.is_some());
        assert_eq!(tasks.running(), 0);
        let told = tasks.take_finished();
        assert_eq!(told.len(), 1);
        assert!(told[0].contains("stopped"));
        std::fs::remove_dir_all(dir("stop")).ok();
    }

    #[tokio::test]
    async fn waiting_for_any_times_out_while_work_continues() {
        let tasks = Tasks::new(dir("timeout"));
        tasks
            .start("shell", "sleep", "c", |_, _| async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                (State::Completed, String::new())
            })
            .unwrap();
        let out = tasks
            .handle(&json!({"action": "wait", "timeout_secs": 1}))
            .await;
        assert!(out.text.starts_with("Still running after 1s"));
        assert!(
            tasks
                .handle(&json!({"action": "stop", "id": "x9"}))
                .await
                .is_error
        );
        tasks.stop_all();
        assert_eq!(tasks.running(), 0);
        std::fs::remove_dir_all(dir("timeout")).ok();
    }
}
