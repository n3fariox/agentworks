//! The turn loop: request, stream, run the tool calls, append, repeat until
//! the model answers without calling a tool.
use crate::{
    context,
    history::{History, Item},
    provider::{
        Effort, Error as ModelError, Event, Finish, ModelPort, ToolSpec, TurnRequest, Usage,
    },
    tools::{self, Tools},
};
use futures::future::join_all;
use serde_json::Value;
use std::{
    fmt, io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{self, UnboundedSender};

pub const SYSTEM_PROMPT: &str = "\
You are a coding agent. You run inside a minimal harness: one loop that sends this \
conversation to you, runs the tools you call, and appends their results. How you approach \
the task and how you use your context are yours to decide. Complete the task as efficiently \
and accurately as you can.

Tools: shell, and context. Independent commands can be issued as parallel tool calls.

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
        let window = model.context_window();
        Self {
            model,
            tools,
            specs: tools::specs()
                .into_iter()
                .chain([context::spec()])
                .collect(),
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
                let line = self.meter.line();
                let _ = updates.send(Update::Meter(self.meter.clone()));
                history.push(Item::Note { text: line })?;
                return Ok(TurnEnd {
                    finish: reply.finish,
                    calls: step + 1,
                });
            }
            let runs = calls.iter().map(|(id, name, arguments)| {
                let _ = updates.send(Update::ToolStart {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                });
                let tools = &self.tools;
                async move {
                    // Context edits run afterwards, one at a time, on the history.
                    if name == context::CONTEXT {
                        None
                    } else {
                        Some(tools.call(name, arguments).await)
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
