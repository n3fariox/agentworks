//! The turn loop: request, stream, run the tool calls, append, repeat until
//! the model answers without calling a tool.
use crate::{
    context,
    history::{History, Item, Part},
    provider::{
        Effort, Error as ModelError, Event, Finish, ModelPort, ToolSpec, TurnRequest, Usage,
    },
    tools::{self, Tools},
};
use futures::future::{BoxFuture, join_all};
use serde_json::{Value, json};
use std::{
    fmt, io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{self, UnboundedSender};

pub const AGENT: &str = "agent";
/// The most tool calls of one reply that run at once.
pub const MAX_PARALLEL_CALLS: usize = 8;

const SUBAGENT_PROMPT: &str = "\
You are a subagent of a coding agent, doing one delegated task in the user's working \
directory with the tools you have. Work efficiently. Your final reply, without a tool call, \
is all the delegating agent will see: make it a complete, self-contained answer.";

fn agent_spec() -> ToolSpec {
    ToolSpec {
        name: AGENT.into(),
        description: "Delegate a self-contained task to a subagent with a fresh context and \
            your tools; it returns only its final answer. With background: true it runs as a \
            background task and you are told its answer when it finishes."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "The whole task: the subagent sees nothing else."},
                "name": {"type": "string", "description": "A short label for the task."},
                "background": {"type": "boolean"}
            },
            "required": ["prompt"]
        }),
    }
}

/// The text of the last reply in `history`.
fn final_answer(history: &History) -> String {
    history
        .items()
        .iter()
        .rev()
        .find_map(|item| match item {
            Item::Assistant { parts, .. } => {
                let text: Vec<&str> = parts
                    .iter()
                    .filter_map(|part| match part {
                        Part::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                (!text.is_empty()).then(|| text.join("\n"))
            }
            _ => None,
        })
        .unwrap_or_else(|| "(the subagent gave no answer)".into())
}

pub const SYSTEM_PROMPT: &str = "\
You are a coding agent. You run inside a minimal harness: one loop that sends this \
conversation to you, runs the tools you call, and appends their results. How you approach \
the task and how you use your context are yours to decide. Complete the task as efficiently \
and accurately as you can.

Tools: shell, context, and, when available, agent, tasks and MCP servers' tools. Independent \
commands can be issued as parallel tool calls.

Long work can run in the background: a shell command with background: true, or an agent \
with background: true. You are told when each background task finishes; the tasks tool lists \
them, waits for them, reads their output and stops them. The agent tool hands a \
self-contained task to a subagent with a fresh context and returns only its answer, which \
keeps exploration out of your own context.

Your context is yours to manage: the context tool lists the earlier items of this \
conversation, trims tool outputs you no longer need, and replaces a range of earlier items \
with your own summary. Lean context costs less and keeps you focused; keep what you will \
still need, exactly.

After each model call the harness appends a [meter] line with the call number, the context \
size, the tokens and cost so far, and the elapsed time. When the task is done, reply without \
calling a tool: that reply ends the turn, so say what was produced and where.";

/// What a turn reports while it runs.
#[derive(Clone, Debug)]
pub enum Update {
    Model(Event),
    ToolStart {
        id: String,
        name: String,
        arguments: Value,
    },
    ToolEnd {
        id: String,
        output: String,
        is_error: bool,
    },
    /// The meter after a model call; its [`Meter::line`] is what the model reads.
    Meter(Meter),
}

#[derive(Debug)]
pub enum Error {
    Model(ModelError),
    History(io::Error),
    TooManySteps(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(error) => write!(f, "model: {error}"),
            Self::History(error) => write!(f, "history: {error}"),
            Self::TooManySteps(steps) => write!(f, "stopped after {steps} model calls"),
        }
    }
}

impl std::error::Error for Error {}

impl From<ModelError> for Error {
    fn from(error: ModelError) -> Self {
        Self::Model(error)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::History(error)
    }
}

/// How a turn ended.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnEnd {
    pub finish: Finish,
    pub calls: usize,
}

/// Running totals behind the meter line.
#[derive(Clone, Debug)]
pub struct Meter {
    started: Instant,
    pub calls: u64,
    pub context: u64,
    pub window: Option<u64>,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f64,
    pub unpriced: u64,
}

impl Meter {
    pub fn new(window: Option<u64>) -> Self {
        Self {
            started: Instant::now(),
            calls: 0,
            context: 0,
            window,
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cost: 0.0,
            unpriced: 0,
        }
    }

    pub fn record(&mut self, usage: &Usage) {
        self.calls += 1;
        self.context = usage.input + usage.output;
        self.input += usage.input;
        self.output += usage.output;
        self.cache_read += usage.cache_read;
        self.cache_write += usage.cache_write;
        match usage.cost {
            Some(cost) => self.cost += cost,
            None => self.unpriced += 1,
        }
    }

    pub fn line(&self) -> String {
        self.line_at(self.started.elapsed())
    }

    fn line_at(&self, elapsed: Duration) -> String {
        let window = self.window.map_or(String::new(), |w| format!(" / {w}"));
        let cost = if self.unpriced > 0 {
            format!("≥${:.4}", self.cost)
        } else {
            format!("${:.4}", self.cost)
        };
        format!(
            "[meter] call {} | context {}{window} tokens | in {} (cache read {}, write {}) out {} | {cost} | {}s",
            self.calls,
            self.context,
            self.input,
            self.cache_read,
            self.cache_write,
            self.output,
            elapsed.as_secs()
        )
    }
}

pub struct Agent {
    model: Arc<dyn ModelPort>,
    tools: Tools,
    specs: Vec<ToolSpec>,
    /// The system prompt sent with every request.
    pub system: String,
    pub effort: Option<Effort>,
    pub max_tokens: Option<u64>,
    pub max_steps: usize,
    pub meter: Meter,
}

impl Agent {
    pub fn new(model: Arc<dyn ModelPort>, tools: Tools) -> Self {
        Self::build(model, tools, true)
    }

    fn build(model: Arc<dyn ModelPort>, tools: Tools, delegates: bool) -> Self {
        let window = model.context_window();
        let specs = tools
            .specs()
            .into_iter()
            .chain([context::spec()])
            .chain(delegates.then(agent_spec))
            .collect();
        Self {
            model,
            tools,
            specs,
            system: SYSTEM_PROMPT.to_owned(),
            effort: None,
            max_tokens: Some(16_000),
            max_steps: 50,
            meter: Meter::new(window),
        }
    }

    /// Run one user turn to its end. Dropping the future cancels the model
    /// request or the running commands.
    pub async fn turn(
        &mut self,
        history: &mut History,
        prompt: impl Into<String>,
        updates: UnboundedSender<Update>,
    ) -> Result<TurnEnd, Error> {
        answer_interrupted_calls(history)?;
        history.push(Item::User {
            text: prompt.into(),
        })?;
        for step in 0..self.max_steps {
            if let Some(tasks) = self.tools.tasks() {
                for report in tasks.take_finished() {
                    history.push(Item::Note { text: report })?;
                }
            }
            let (events, mut received) = mpsc::unbounded_channel();
            let forward = {
                let updates = updates.clone();
                async move {
                    while let Some(event) = received.recv().await {
                        let _ = updates.send(Update::Model(event));
                    }
                }
            };
            let request = TurnRequest {
                system: &self.system,
                items: history.items(),
                tools: &self.specs,
                effort: self.effort,
                max_tokens: self.max_tokens,
                cache_key: Some(history.id()),
            };
            let reply = self.model.turn(&request, events)?;
            let (reply, ()) = tokio::join!(reply, forward);
            let reply = reply?;
            self.meter.record(&reply.usage);
            let calls: Vec<(String, String, Value)> = reply
                .item
                .tool_calls()
                .map(|(id, name, args)| (id.to_owned(), name.to_owned(), args.clone()))
                .collect();
            history.push(reply.item)?;
            if calls.is_empty() {
                let mut line = self.meter.line();
                if let Some(running) = self.tools.tasks().map(|t| t.running()).filter(|n| *n > 0) {
                    line.push_str(&format!(" | {running} background task(s) running"));
                }
                let _ = updates.send(Update::Meter(self.meter.clone()));
                history.push(Item::Note { text: line })?;
                return Ok(TurnEnd {
                    finish: reply.finish,
                    calls: step + 1,
                });
            }
            let agent = &*self;
            // At most MAX_PARALLEL_CALLS run at once; results keep the calls' order.
            let slots = &tokio::sync::Semaphore::new(MAX_PARALLEL_CALLS);
            let runs = calls.iter().map(|(id, name, arguments)| {
                let _ = updates.send(Update::ToolStart {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                });
                let tools = &agent.tools;
                async move {
                    let _slot = slots
                        .acquire()
                        .await
                        .expect("the semaphore is never closed");
                    // Context edits run afterwards, one at a time, on the history.
                    if name == context::CONTEXT {
                        None
                    } else if name == AGENT {
                        Some(agent.delegate(id, arguments).await)
                    } else {
                        Some(tools.call(id, name, arguments).await)
                    }
                }
            });
            let outputs = join_all(runs).await;
            // The calling reply is still the last item: its results come after.
            let outputs: Vec<tools::Output> = calls
                .iter()
                .zip(outputs)
                .map(|((_, _, arguments), output)| {
                    output.unwrap_or_else(|| {
                        let caller = history.items().len() - 1;
                        context::apply(history, caller, arguments)
                    })
                })
                .collect();
            for ((id, name, _), output) in calls.into_iter().zip(outputs) {
                let _ = updates.send(Update::ToolEnd {
                    id: id.clone(),
                    output: output.text.clone(),
                    is_error: output.is_error,
                });
                history.push(Item::ToolResult {
                    call_id: id,
                    name,
                    output: output.text,
                    is_error: output.is_error,
                })?;
            }
            let line = self.meter.line();
            let _ = updates.send(Update::Meter(self.meter.clone()));
            history.push(Item::Note { text: line })?;
        }
        Err(Error::TooManySteps(self.max_steps))
    }
}

impl Agent {
    /// A subagent: the same model and tools, a fresh context, no delegation
    /// and no background tasks of its own.
    fn child(&self) -> Agent {
        let mut child = Agent::build(self.model.clone(), self.tools.without_tasks(), false);
        child.system = SUBAGENT_PROMPT.to_owned();
        child.effort = self.effort;
        child.max_steps = 40;
        child
    }

    /// Run an `agent` call.
    async fn delegate(&self, call_id: &str, arguments: &Value) -> tools::Output {
        let Some(prompt) = arguments["prompt"]
            .as_str()
            .filter(|p| !p.trim().is_empty())
        else {
            return tools::Output::error("agent: `prompt` is required");
        };
        let name = arguments["name"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| {
                prompt
                    .split_whitespace()
                    .take(8)
                    .collect::<Vec<_>>()
                    .join(" ")
            });
        let mut child = self.child();
        if arguments["background"] != true {
            let mut history = History::in_memory();
            let (updates, _ignored) = mpsc::unbounded_channel();
            return match run_child(&mut child, &mut history, prompt.to_owned(), updates).await {
                Ok(_) => tools::Output {
                    text: final_answer(&history),
                    is_error: false,
                },
                Err(error) => tools::Output::error(format!("agent: {error}")),
            };
        }
        let Some(tasks) = self.tools.tasks().cloned() else {
            return tools::Output::error("background agents are not available here");
        };
        let prompt = prompt.to_owned();
        let reporter = tasks.clone();
        let started = tasks.start("agent", &name, call_id, move |id, log| async move {
            let mut history = History::in_memory();
            let (updates, mut received) = mpsc::unbounded_channel();
            let watch = async {
                while let Some(update) = received.recv().await {
                    if let Update::ToolStart {
                        name, arguments, ..
                    } = update
                    {
                        let line = format!("→ {name} {}", arguments);
                        reporter.progress(&id, line.chars().take(200).collect::<String>());
                        append(&log, &format!("{line}\n"));
                    }
                }
            };
            let (result, ()) =
                tokio::join!(run_child(&mut child, &mut history, prompt, updates), watch);
            match result {
                Ok(_) => {
                    let answer = final_answer(&history);
                    append(&log, &format!("\n{answer}\n"));
                    (crate::tasks::State::Completed, answer)
                }
                Err(error) => (crate::tasks::State::Failed, error.to_string()),
            }
        });
        match started {
            Ok((id, log)) => tools::Output {
                text: format!(
                    "Started background agent {id} ({name}); its tool calls are logged to {}. \
                     You will be told its answer when it finishes.",
                    log.display()
                ),
                is_error: false,
            },
            Err(error) => {
                tools::Output::error(format!("could not start a background agent: {error}"))
            }
        }
    }
}

/// A subagent's turn, boxed: a turn can delegate, so its future cannot hold
/// another turn's future by value.
fn run_child<'a>(
    child: &'a mut Agent,
    history: &'a mut History,
    prompt: String,
    updates: UnboundedSender<Update>,
) -> BoxFuture<'a, Result<TurnEnd, Error>> {
    Box::pin(child.turn(history, prompt, updates))
}

fn append(path: &std::path::Path, text: &str) {
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(text.as_bytes());
    }
}

/// A turn cancelled while its tools ran leaves calls without results, which
/// providers reject. Answer each such call of the last reply as cancelled.
fn answer_interrupted_calls(history: &mut History) -> io::Result<()> {
    let items = history.items();
    let Some(last) = items
        .iter()
        .rposition(|item| matches!(item, Item::Assistant { .. }))
    else {
        return Ok(());
    };
    let answered: Vec<&str> = items[last..]
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    let missing: Vec<Item> = items[last]
        .tool_calls()
        .filter(|(id, _, _)| !answered.contains(id))
        .map(|(id, name, _)| Item::ToolResult {
            call_id: id.to_owned(),
            name: name.to_owned(),
            output: "cancelled by the user before it finished".into(),
            is_error: true,
        })
        .collect();
    for item in missing {
        history.push(item)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{history::Part, provider::Reply};

    #[test]
    fn answers_calls_a_cancelled_turn_left_open() {
        let mut history = History::in_memory();
        let call = |id: &str| Part::ToolCall {
            id: id.into(),
            name: tools::SHELL.into(),
            arguments: json!({"command": "sleep 9"}),
        };
        history
            .push(Item::Assistant {
                parts: vec![call("done"), call("open")],
                native: None,
            })
            .unwrap();
        history
            .push(Item::ToolResult {
                call_id: "done".into(),
                name: tools::SHELL.into(),
                output: "ok".into(),
                is_error: false,
            })
            .unwrap();
        answer_interrupted_calls(&mut history).unwrap();
        answer_interrupted_calls(&mut history).unwrap();
        let results: Vec<_> = history.items()[3..].to_vec();
        assert_eq!(results.len(), 1, "only the open call, and only once");
        assert!(
            matches!(&results[0], Item::ToolResult { call_id, is_error: true, .. } if call_id == "open")
        );
    }
    use futures::future::BoxFuture;
    use serde_json::json;
    use std::sync::Mutex;

    /// Replays scripted replies and records what each request contained.
    struct Scripted {
        replies: Mutex<Vec<Reply>>,
        seen: Mutex<Vec<Vec<Item>>>,
    }

    impl ModelPort for Scripted {
        fn name(&self) -> &str {
            "test/scripted"
        }
        fn context_window(&self) -> Option<u64> {
            Some(1000)
        }
        fn turn(
            &self,
            request: &TurnRequest<'_>,
            events: UnboundedSender<Event>,
        ) -> Result<BoxFuture<'static, Result<Reply, ModelError>>, ModelError> {
            self.seen.lock().unwrap().push(request.items.to_vec());
            let reply = self.replies.lock().unwrap().remove(0);
            let _ = events.send(Event::Text("…".into()));
            Ok(Box::pin(async move { Ok(reply) }))
        }
    }

    fn reply(parts: Vec<Part>, finish: Finish) -> Reply {
        Reply {
            item: Item::Assistant {
                parts,
                native: None,
            },
            usage: Usage {
                input: 100,
                output: 10,
                cache_read: 50,
                cost: Some(0.01),
                ..Usage::default()
            },
            finish,
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn runs_parallel_calls_then_answers() {
        let call = |id: &str, command: &str| Part::ToolCall {
            id: id.into(),
            name: tools::SHELL.into(),
            arguments: json!({"command": command}),
        };
        let model = Arc::new(Scripted {
            replies: Mutex::new(vec![
                reply(
                    vec![call("a", "echo one"), call("b", "echo two")],
                    Finish::ToolCalls,
                ),
                reply(
                    vec![Part::Text {
                        text: "done".into(),
                    }],
                    Finish::Stop,
                ),
            ]),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(model.clone(), Tools::new(std::env::temp_dir()));
        let mut history = History::in_memory();
        let (updates, mut received) = mpsc::unbounded_channel();
        let end = agent.turn(&mut history, "go", updates).await.unwrap();
        assert_eq!(
            end,
            TurnEnd {
                finish: Finish::Stop,
                calls: 2
            }
        );

        let items = history.items();
        assert!(
            matches!(&items[3], Item::ToolResult { call_id, output, .. } if call_id == "a" && output.contains("one"))
        );
        assert!(
            matches!(&items[4], Item::ToolResult { call_id, output, .. } if call_id == "b" && output.contains("two"))
        );
        assert!(
            matches!(&items[5], Item::Note { text } if text.starts_with("[meter] call 1 | context 110 / 1000"))
        );
        assert!(matches!(&items[7], Item::Note { text } if text.contains("$0.0200")));

        // The second request carried the first exchange unchanged (append-only).
        let seen = model.seen.lock().unwrap();
        assert_eq!(seen[1][..], items[..6]);

        let mut starts = 0;
        while let Ok(update) = received.try_recv() {
            starts += usize::from(matches!(update, Update::ToolStart { .. }));
        }
        assert_eq!(starts, 2);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn context_edits_reach_the_next_request() {
        let model = Arc::new(Scripted {
            replies: Mutex::new(vec![
                reply(
                    vec![Part::ToolCall {
                        id: "a".into(),
                        name: tools::SHELL.into(),
                        arguments: json!({"command": "seq 1 500"}),
                    }],
                    Finish::ToolCalls,
                ),
                reply(
                    vec![Part::ToolCall {
                        id: "b".into(),
                        name: context::CONTEXT.into(),
                        arguments: json!({"action": "summarize", "from": 2, "to": 4, "summary": "seq printed 1..500"}),
                    }],
                    Finish::ToolCalls,
                ),
                reply(
                    vec![Part::Text {
                        text: "done".into(),
                    }],
                    Finish::Stop,
                ),
            ]),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(model.clone(), Tools::new(std::env::temp_dir()));
        let mut history = History::in_memory();
        let (updates, _received) = mpsc::unbounded_channel();
        agent.turn(&mut history, "count", updates).await.unwrap();
        let seen = model.seen.lock().unwrap();
        // #2 call a, #3 its result, #4 the meter note became one summary.
        assert!(
            matches!(&seen[2][2], Item::Summary { text, replaced: 3 } if text == "seq printed 1..500")
        );
        assert!(matches!(&seen[2][3], Item::Assistant { .. }));
        assert!(
            matches!(&seen[2][4], Item::ToolResult { call_id, output, is_error: false, .. }
            if call_id == "b" && output.contains("3 items"))
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn waiting_delivers_a_background_result() {
        let dir = std::env::temp_dir().join(format!("aw-harness-bg-{}", std::process::id()));
        let tasks = crate::tasks::Tasks::new(&dir);
        let model = Arc::new(Scripted {
            replies: Mutex::new(vec![
                reply(
                    vec![Part::ToolCall {
                        id: "a".into(),
                        name: tools::SHELL.into(),
                        arguments: json!({"command": "sleep 0.3; echo bg-done", "background": true}),
                    }],
                    Finish::ToolCalls,
                ),
                reply(
                    vec![Part::Text {
                        text: "started".into(),
                    }],
                    Finish::Stop,
                ),
                reply(
                    vec![Part::Text {
                        text: "saw it".into(),
                    }],
                    Finish::Stop,
                ),
                reply(
                    vec![Part::Text {
                        text: "again".into(),
                    }],
                    Finish::Stop,
                ),
            ]),
            seen: Mutex::new(Vec::new()),
        });
        let tools = Tools::new(&dir).with_tasks(tasks.clone());
        let mut agent = Agent::new(model.clone(), tools);
        let mut history = History::in_memory();
        let (updates, _received) = mpsc::unbounded_channel();
        agent
            .turn(&mut history, "start it", updates.clone())
            .await
            .unwrap();
        assert!(
            matches!(&history.items()[3], Item::ToolResult { output, .. } if output.contains("Started background task t1"))
        );
        assert!(
            matches!(history.items().last(), Some(Item::Note { text }) if text.contains("1 background task(s) running"))
        );
        // Finishes after the turn ended.
        tasks
            .handle(&json!({"action": "wait", "id": "t1", "timeout_secs": 10}))
            .await;
        agent
            .turn(&mut history, "next", updates.clone())
            .await
            .unwrap();
        agent.turn(&mut history, "and next", updates).await.unwrap();
        let seen = model.seen.lock().unwrap();
        let reports = |items: &[Item]| {
            items
                .iter()
                .filter(|i| matches!(i, Item::Note { text } if text.contains("bg-done")))
                .count()
        };
        // `wait` above delivered it, so neither later request repeats it.
        assert_eq!(reports(&seen[2]), 0);
        drop(seen);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn finished_tasks_are_reported_before_the_next_request() {
        let dir = std::env::temp_dir().join(format!("aw-harness-bg2-{}", std::process::id()));
        let tasks = crate::tasks::Tasks::new(&dir);
        let model = Arc::new(Scripted {
            replies: Mutex::new(vec![
                reply(
                    vec![Part::ToolCall {
                        id: "a".into(),
                        name: tools::SHELL.into(),
                        arguments: json!({"command": "echo bg-done", "background": true}),
                    }],
                    Finish::ToolCalls,
                ),
                reply(
                    vec![Part::Text {
                        text: "started".into(),
                    }],
                    Finish::Stop,
                ),
                reply(
                    vec![Part::Text {
                        text: "saw it".into(),
                    }],
                    Finish::Stop,
                ),
                reply(
                    vec![Part::Text {
                        text: "again".into(),
                    }],
                    Finish::Stop,
                ),
            ]),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(model.clone(), Tools::new(&dir).with_tasks(tasks.clone()));
        let mut history = History::in_memory();
        let (updates, _received) = mpsc::unbounded_channel();
        agent
            .turn(&mut history, "start it", updates.clone())
            .await
            .unwrap();
        while tasks.running() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        agent
            .turn(&mut history, "next", updates.clone())
            .await
            .unwrap();
        agent.turn(&mut history, "and next", updates).await.unwrap();
        let seen = model.seen.lock().unwrap();
        let reports = |items: &[Item]| {
            items
                .iter()
                .filter(|i| matches!(i, Item::Note { text } if text.contains("t1 (shell echo bg-done) completed") && text.contains("bg-done")))
                .count()
        };
        assert_eq!(reports(&seen[2]), 1, "told once, before the next request");
        assert_eq!(reports(&seen[3]), 1, "and not told again");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn foreground_agents_return_their_answer() {
        let model = Arc::new(Scripted {
            replies: Mutex::new(vec![
                reply(
                    vec![Part::ToolCall {
                        id: "d".into(),
                        name: AGENT.into(),
                        arguments: json!({"prompt": "find the config"}),
                    }],
                    Finish::ToolCalls,
                ),
                // The subagent's own reply.
                reply(
                    vec![Part::Text {
                        text: "it is in etc/app.toml".into(),
                    }],
                    Finish::Stop,
                ),
                reply(
                    vec![Part::Text {
                        text: "done".into(),
                    }],
                    Finish::Stop,
                ),
            ]),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(model.clone(), Tools::new(std::env::temp_dir()));
        let mut history = History::in_memory();
        let (updates, _received) = mpsc::unbounded_channel();
        agent
            .turn(&mut history, "where is the config?", updates)
            .await
            .unwrap();
        assert!(
            matches!(&history.items()[3], Item::ToolResult { call_id, output, is_error: false, .. }
            if call_id == "d" && output == "it is in etc/app.toml")
        );
        let seen = model.seen.lock().unwrap();
        // The subagent saw only its own task.
        assert!(matches!(&seen[1][1], Item::User { text } if text == "find the config"));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn parallel_calls_are_capped_and_keep_their_order() {
        let calls: Vec<Part> = (0..2 * MAX_PARALLEL_CALLS)
            .map(|n| Part::ToolCall {
                id: format!("c{n}"),
                name: tools::SHELL.into(),
                arguments: json!({"command": format!("sleep 0.3; echo n{n}")}),
            })
            .collect();
        let model = Arc::new(Scripted {
            replies: Mutex::new(vec![
                reply(calls, Finish::ToolCalls),
                reply(
                    vec![Part::Text {
                        text: "done".into(),
                    }],
                    Finish::Stop,
                ),
            ]),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(model, Tools::new(std::env::temp_dir()));
        let mut history = History::in_memory();
        let (updates, _received) = mpsc::unbounded_channel();
        let started = std::time::Instant::now();
        agent.turn(&mut history, "go", updates).await.unwrap();
        // Two waves of 0.3 s, not one.
        assert!(
            started.elapsed() >= Duration::from_millis(550),
            "{:?}",
            started.elapsed()
        );
        let outputs: Vec<&str> = history
            .items()
            .iter()
            .filter_map(|item| match item {
                Item::ToolResult { output, .. } => Some(output.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(outputs.len(), 2 * MAX_PARALLEL_CALLS);
        for (n, output) in outputs.iter().enumerate() {
            assert!(output.contains(&format!("n{n}\n")), "{output}");
        }
    }

    #[test]
    fn meter_marks_unpriced_cost_as_lower_bound() {
        let mut meter = Meter::new(None);
        meter.record(&Usage {
            input: 5,
            output: 1,
            ..Usage::default()
        });
        assert_eq!(
            meter.line_at(Duration::from_secs(3)),
            "[meter] call 1 | context 6 tokens | in 5 (cache read 0, write 0) out 1 | ≥$0.0000 | 3s"
        );
    }
}
