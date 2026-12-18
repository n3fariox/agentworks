//! Shared embedding: one dialect, typed host preludes, separate capability globals.
//!
//! Typing is enabled at all three levels starlark-rust supports:
//! 1. `DialectTypes::Enable`: annotations are checked at runtime on every call.
//! 2. `AstModuleTypecheck::typecheck`: the whole script is linted on install
//!    against the capability's globals and prelude interface. It does not
//!    evaluate, so annotations naming loaded record types resolve to `typing.Any`.
//! 3. `Evaluator::enable_static_typechecking`: when the module is compiled, every
//!    `def` (called or not) is checked using real values, including prelude records.
//!
//! The host additionally requires the compiled entry point's type to match the
//! versioned host API exactly, so unannotated or mistyped entries are rejected.

pub mod action_form;
mod registration;
pub use registration::{HookInfo, RegisteredScript};

use std::cell::RefCell;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use starlark::PrintHandler;
use starlark::environment::{FrozenModule, Globals, GlobalsBuilder, LibraryExtension, Module};
use starlark::eval::{Evaluator, ReturnFileLoader};
use starlark::starlark_module;
use starlark::syntax::{AstModule, Dialect, DialectTypes};
use starlark::typing::{AstModuleTypecheck, Interface, Ty};
use starlark::values::FrozenHeapName;
use starlark::values::OwnedFrozenValue;
use starlark::values::none::NoneOr;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub timeout_seconds: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExecResponse {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

const MAX_INLINE_EXEC_CALLS: usize = 8;

struct EvalClock {
    max_wall: Duration,
    elapsed: Duration,
    resumed_at: Instant,
    paused: bool,
}

impl EvalClock {
    fn new(max_wall: Duration) -> Self {
        Self {
            max_wall,
            elapsed: Duration::ZERO,
            resumed_at: Instant::now(),
            paused: false,
        }
    }
    fn is_expired(&self) -> bool {
        !self.paused && self.elapsed + self.resumed_at.elapsed() > self.max_wall
    }
    fn pause(&mut self) {
        if !self.paused {
            self.elapsed += self.resumed_at.elapsed();
            self.paused = true;
        }
    }
    fn resume(&mut self) {
        if self.paused {
            self.resumed_at = Instant::now();
            self.paused = false;
        }
    }
}

type ExecFn = Arc<Mutex<dyn FnMut(ExecRequest) -> Result<ExecResponse, String> + Send>>;

#[derive(Clone)]
struct ActiveExec {
    func: ExecFn,
    clock: Arc<Mutex<EvalClock>>,
    remaining: Arc<Mutex<usize>>,
}

thread_local! { static ACTIVE_EXEC: RefCell<Option<ActiveExec>> = const { RefCell::new(None) }; }

struct ExecScope(Option<ActiveExec>);
impl Drop for ExecScope {
    fn drop(&mut self) {
        ACTIVE_EXEC.with(|value| *value.borrow_mut() = self.0.take());
    }
}

struct PauseClock(Arc<Mutex<EvalClock>>);
impl Drop for PauseClock {
    fn drop(&mut self) {
        self.0.lock().unwrap().resume();
    }
}

// Host-bound session context. Scripts never receive a target-session argument.
thread_local! { static BADGE_SESSION: RefCell<Option<String>> = const { RefCell::new(None) }; }
pub struct BadgeScope(Option<String>, std::marker::PhantomData<std::rc::Rc<()>>);
impl Drop for BadgeScope {
    fn drop(&mut self) {
        BADGE_SESSION.with(|value| *value.borrow_mut() = self.0.take());
    }
}
pub type BadgeSink = Arc<dyn Fn(&str, &str, &str, &[Json]) + Send + Sync>;

pub const HOST_API_VERSION: u32 = 1;
const PROGRESS_PRELUDE: &str = "@agentworks//progress.star";
const MESSAGE_PRELUDE: &str = "@agentworks//message.star";
const WORKFLOW_PRELUDE: &str = "@agentworks//workflow.star";
const TOOL_PRELUDE: &str = "@agentworks//tool.star";
pub const GITHUB_EVENT_KINDS: [&str; 6] = [
    "pr.tracked",
    "pr.snapshot",
    "pr.status_changed",
    "pr.unavailable",
    "pr.untracked",
    "github.availability_changed",
];
const GITHUB_PRELUDE: &str = "@agentworks//github.star";
const CHAT_PRELUDE: &str = "@agentworks//chat.star";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Interprets tool output. Pattern helpers only; no actions.
    Parser,
    /// Human-invoked function with scoped application operations.
    Action,
    /// Proposes workflow actions as data. No pattern helpers, no I/O.
    Workflow,
    /// Formats peer message data as Markdown. No actions or I/O.
    MessageFormatter,
    /// Chooses the one-line header shown for a tool card. Display only.
    ToolHeader,
    /// Rewrites one line of an agent (`chat.agent`) or user (`chat.user`)
    /// chat message as Markdown. Display only.
    ChatFormatter,
    /// Observes GitHub PR state changes; badge setters only, no actions or I/O.
    Github,
}

impl Capability {
    fn prelude(self) -> (&'static str, &'static str) {
        match self {
            Capability::Action => ("@agentworks//action.star", include_str!("../host/action.star")),
            Capability::Parser => (PROGRESS_PRELUDE, include_str!("../host/progress.star")),
            Capability::MessageFormatter => (MESSAGE_PRELUDE, include_str!("../host/message.star")),
            Capability::Workflow => (WORKFLOW_PRELUDE, include_str!("../host/workflow.star")),
            Capability::ToolHeader => (TOOL_PRELUDE, include_str!("../host/tool.star")),
            Capability::Github => (GITHUB_PRELUDE, include_str!("../host/github.star")),
            Capability::ChatFormatter => (CHAT_PRELUDE, include_str!("../host/chat.star")),
        }
    }
    fn entry(self) -> &'static str {
        match self {
            Capability::Action => "run",
            Capability::Parser => "on_line",
            Capability::Workflow => "on_event",
            Capability::MessageFormatter => "format_message",
            Capability::ToolHeader => "tool_header",
            Capability::ChatFormatter => "format_line",
            Capability::Github => "on_github",
        }
    }
    /// Host API v1 entry signature, as rendered by the starlark typechecker.
    pub fn signature(self) -> &'static str {
        match self {
            Capability::Action => "def(ctx: ActionContext) -> None",
            Capability::Parser => "def(ctx: LineContext, line: str) -> None | Progress",
            Capability::Workflow => "def(ctx: WorkflowContext, event: Event) -> list[Action]",
            Capability::MessageFormatter => "def(ctx: MessageContext, message: PeerMessage) -> str",
            Capability::ToolHeader => "def(ctx: ToolContext, tool: ToolCall) -> None | str",
            Capability::ChatFormatter => "def(ctx: ChatContext, line: str) -> None | str",
            Capability::Github => "def(ctx: GithubContext, event: dict[str, typing.Any]) -> None",
        }
    }
    /// Prelude record type for the hook's `ctx` argument.
    fn context_type(self) -> &'static str {
        match self {
            Capability::Action => "ActionContext",
            Capability::Parser => "LineContext",
            Capability::Workflow => "WorkflowContext",
            Capability::MessageFormatter => "MessageContext",
            Capability::ToolHeader => "ToolContext",
            Capability::ChatFormatter => "ChatContext",
            Capability::Github => "GithubContext",
        }
    }
}

/// Per-evaluation bounds. Tick and heap limits are best-effort inside the
/// process (see starlark-rust docs); `worker` adds OS limits for hard stops.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Limits {
    pub max_source_bytes: usize,
    pub max_input_bytes: usize,
    pub max_state_bytes: usize,
    pub max_output_bytes: usize,
    pub max_ticks: u64,
    pub max_heap_bytes: usize,
    pub max_callstack: usize,
    pub max_wall: Duration,
}

impl Limits {
    pub fn parser() -> Self {
        Limits {
            max_source_bytes: 64 * 1024,
            max_input_bytes: 16 * 1024,
            max_state_bytes: 16 * 1024,
            max_output_bytes: 16 * 1024,
            max_ticks: 20_000,
            max_heap_bytes: 8 * 1024 * 1024,
            max_callstack: 32,
            max_wall: Duration::from_millis(50),
        }
    }
    pub fn workflow() -> Self {
        Limits {
            max_source_bytes: 64 * 1024,
            max_input_bytes: 64 * 1024,
            max_state_bytes: 64 * 1024,
            max_output_bytes: 64 * 1024,
            max_ticks: 50_000,
            max_heap_bytes: 16 * 1024 * 1024,
            max_callstack: 32,
            max_wall: Duration::from_millis(200),
        }
    }
    pub fn for_capability(capability: Capability) -> Self {
        match capability {
            Capability::Parser => Self::parser(),
            Capability::Workflow | Capability::Action => Self::workflow(),
            Capability::MessageFormatter | Capability::ToolHeader | Capability::ChatFormatter | Capability::Github => {
                Self::parser()
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticKind {
    Install,
    Syntax,
    Type,
    Capability,
    Runtime,
    Limit,
    InvalidResult,
    Panic,
    Worker,
}

/// Attributable failure: which installed script, which version, what went wrong.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub script: String,
    pub hash: String,
    pub kind: DiagnosticKind,
    pub message: String,
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let short = &self.hash[..self.hash.len().min(12)];
        write!(f, "{}@{} {:?}: {}", self.script, short, self.kind, self.message)
    }
}

/// Bound diagnostic text, keeping the start and the final error of long tracebacks.
fn bounded(message: impl std::fmt::Display) -> String {
    let text = message.to_string();
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 2000 {
        return text;
    }
    let head: String = chars[..600].iter().collect();
    let tail: String = chars[chars.len() - 1200..].iter().collect();
    format!("{head}\n…\n{tail}")
}

pub fn content_hash(source: &str) -> String {
    blake3::hash(source.as_bytes()).to_hex().to_string()
}

/// An explicit installation record. Scripts are never discovered implicitly:
/// the host compiles only enabled installations whose content hash matches.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Installation {
    pub name: String,
    pub capability: Capability,
    pub hash: String,
    pub enabled: bool,
}

impl Installation {
    pub fn of(name: &str, capability: Capability, source: &str) -> Self {
        Installation {
            name: name.into(),
            capability,
            hash: content_hash(source),
            enabled: true,
        }
    }
}

pub fn dialect() -> Dialect {
    Dialect {
        enable_types: DialectTypes::Enable,
        enable_f_strings: true,
        ..Dialect::Standard
    }
}

#[starlark_module]
fn parser_helpers(builder: &mut GlobalsBuilder) {
    /// Host pattern matching: capture groups of the first match, or None.
    /// Uses the linear-time `regex` crate; compiled patterns are cached and bounded.
    fn regex_match(
        #[starlark(require = pos)] pattern: &str,
        #[starlark(require = pos)] text: &str,
    ) -> anyhow::Result<NoneOr<Vec<String>>> {
        let regex = cached_regex(pattern)?;
        Ok(match regex.captures(text) {
            None => NoneOr::None,
            Some(c) => NoneOr::Other(
                c.iter()
                    .skip(1)
                    .map(|m| m.map(|m| m.as_str().to_owned()).unwrap_or_default())
                    .collect(),
            ),
        })
    }

    /// Replaces every match of `pattern` in `text`; `$1` or `${name}` in
    /// `replacement` refer to capture groups, and `$$` is a literal `$`.
    fn regex_replace(
        #[starlark(require = pos)] pattern: &str,
        #[starlark(require = pos)] text: &str,
        #[starlark(require = pos)] replacement: &str,
    ) -> anyhow::Result<String> {
        Ok(cached_regex(pattern)?.replace_all(text, replacement).into_owned())
    }

    /// Applies `function` to the parts of one Markdown line outside inline code,
    /// links, images, autolinks, bare URLs and HTML tags, which stay as they are.
    fn map_prose<'v>(
        #[starlark(require = pos)] line: &str,
        #[starlark(require = pos)] function: starlark::values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        let mut out = String::with_capacity(line.len());
        for (prose, part) in prose_segments(line) {
            if !prose {
                out.push_str(part);
                continue;
            }
            let part = eval.heap().alloc(part);
            let value = eval
                .eval_function(function, &[part], &[])
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            out.push_str(
                value
                    .unpack_str()
                    .ok_or_else(|| anyhow::anyhow!("map_prose function must return str"))?,
            );
        }
        Ok(out)
    }
}

/// Splits a Markdown line into `(is_prose, text)` runs. Code spans follow
/// CommonMark: a backtick run closes only at a run of the same length.
pub fn prose_segments(line: &str) -> Vec<(bool, &str)> {
    static PROTECTED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"!?\[[^\]]*\]\([^)]*\)|<[^\s<>]+>|https?://[^\s<>]+").unwrap());
    let ticks = |from: usize| line[from..].bytes().take_while(|&b| b == b'`').count();
    let mut segments = Vec::new();
    let mut push = |from: usize, to: usize, prose: bool| {
        if to > from {
            segments.push((prose, &line[from..to]));
        }
    };
    let (mut prose_start, mut at) = (0, 0);
    while at < line.len() {
        if line.as_bytes()[at] == b'`' {
            let width = ticks(at);
            let mut search = at + width;
            let mut end = None;
            while let Some(offset) = line[search..].find('`') {
                let run = search + offset;
                let length = ticks(run);
                if length == width {
                    end = Some(run + length);
                    break;
                }
                search = run + length;
            }
            match end {
                Some(end) => {
                    push(prose_start, at, true);
                    push(at, end, false);
                    (prose_start, at) = (end, end);
                }
                None => at += width,
            }
            continue;
        }
        let next_tick = line[at..].find('`').map_or(line.len(), |i| at + i);
        match PROTECTED.find(&line[at..next_tick]) {
            Some(found) => {
                let (start, end) = (at + found.start(), at + found.end());
                push(prose_start, start, true);
                push(start, end, false);
                (prose_start, at) = (end, end);
            }
            None => at = next_tick,
        }
    }
    push(prose_start, line.len(), true);
    segments
}

/// Shared through `Arc`: cloning a `Regex` would give each call a cold match cache.
fn cached_regex(pattern: &str) -> anyhow::Result<Arc<regex::Regex>> {
    static CACHE: Mutex<Option<HashMap<String, Arc<regex::Regex>>>> = Mutex::new(None);
    anyhow::ensure!(pattern.len() <= 512, "regex_match pattern exceeds 512 bytes");
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(r) = cache.get(pattern) {
        return Ok(r.clone());
    }
    let regex = Arc::new(regex::RegexBuilder::new(pattern).size_limit(1 << 20).build()?);
    if cache.len() >= 64 {
        cache.clear();
    }
    cache.insert(pattern.to_owned(), regex.clone());
    Ok(regex)
}

type ActionFn = Box<dyn FnMut(&str, Json) -> Result<Json, String> + Send>;
struct ActiveAction {
    call: ActionFn,
    clock: Option<Arc<Mutex<EvalClock>>>,
    remaining: usize,
}
thread_local! { static ACTIVE_ACTION: RefCell<Option<ActiveAction>> = const { RefCell::new(None) }; }
struct ActionScope(Option<ActiveAction>);
impl Drop for ActionScope {
    fn drop(&mut self) {
        ACTIVE_ACTION.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}
#[starlark_module]
fn action_helpers(builder: &mut GlobalsBuilder) {
    fn __action_call<'v>(
        op: &str,
        payload: starlark::values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<starlark::values::Value<'v>> {
        let payload = payload.to_json_value()?;
        anyhow::ensure!(payload.to_string().len() <= 65536, "Action operation exceeds 64 KB");
        let result = ACTIVE_ACTION.with(|slot| {
            let mut active = slot.borrow_mut();
            let active = active
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("Action operations are only available in a human-invoked action"))?;
            anyhow::ensure!(active.remaining > 0, "At most 16 operations per action");
            active.remaining -= 1;
            let clock = active
                .clock
                .clone()
                .ok_or_else(|| anyhow::anyhow!("Missing action evaluation clock"))?;
            clock.lock().unwrap().pause();
            let _resume = PauseClock(clock);
            (active.call)(op, payload).map_err(anyhow::Error::msg)
        })?;
        Ok(eval.heap().alloc(result))
    }
}

#[starlark_module]
fn workflow_helpers(builder: &mut GlobalsBuilder) {
    fn __host_exec<'v>(
        #[starlark(require = pos)] argv: starlark::values::list::UnpackList<String>,
        #[starlark(require = pos)] cwd: NoneOr<&str>,
        #[starlark(require = pos)] timeout_seconds: NoneOr<i32>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<starlark::values::Value<'v>> {
        let active = ACTIVE_EXEC
            .with(|slot| slot.borrow().clone())
            .ok_or_else(|| anyhow::anyhow!("exec is not available in this context"))?;
        let argv = argv.items;
        anyhow::ensure!(
            !argv.is_empty()
                && argv.len() <= 64
                && !argv[0].is_empty()
                && argv.iter().all(|s| !s.contains('\0'))
                && argv.iter().map(String::len).sum::<usize>() <= 16 * 1024,
            "exec argv must be 1 to 64 non-empty strings without NUL bytes"
        );
        let cwd = cwd.into_option().map(str::to_owned);
        anyhow::ensure!(
            cwd.as_deref().is_none_or(|c| !c.trim().is_empty() && !c.contains('\0')),
            "exec cwd must be non-empty"
        );
        let timeout_seconds = timeout_seconds.into_option().map(i64::from);
        anyhow::ensure!(
            timeout_seconds.is_none_or(|t| (1..=3600).contains(&t)),
            "exec timeout_seconds must be between 1 and 3600"
        );
        {
            let mut remaining = active.remaining.lock().unwrap();
            anyhow::ensure!(
                *remaining > 0,
                "at most {MAX_INLINE_EXEC_CALLS} exec calls per automation run"
            );
            *remaining -= 1;
        }
        active.clock.lock().unwrap().pause();
        let _resume = PauseClock(active.clock.clone());
        let response = (active.func.lock().unwrap())(ExecRequest {
            argv,
            cwd,
            timeout_seconds,
        })
        .map_err(anyhow::Error::msg)?;
        Ok(eval.heap().alloc(serde_json::json!({
            "code": response.code,
            "stdout": response.stdout,
            "stderr": response.stderr,
            "timed_out": response.timed_out,
        })))
    }
}

fn globals(capability: Capability) -> Globals {
    let base = [
        LibraryExtension::RecordType,
        LibraryExtension::EnumType,
        LibraryExtension::Typing,
        LibraryExtension::Map,
        LibraryExtension::Filter,
    ];
    let workflow_base = [
        LibraryExtension::RecordType,
        LibraryExtension::EnumType,
        LibraryExtension::Typing,
        LibraryExtension::Map,
        LibraryExtension::Filter,
        LibraryExtension::Print,
    ];
    match capability {
        Capability::Action => GlobalsBuilder::extended_by(&workflow_base).with(action_helpers).build(),
        Capability::Parser => GlobalsBuilder::extended_by(&base)
            .with(parser_helpers)
            .with_namespace("agent", registration::registration_helpers)
            .build(),
        Capability::MessageFormatter | Capability::ToolHeader | Capability::ChatFormatter | Capability::Github => {
            GlobalsBuilder::extended_by(&base)
                .with_namespace("agent", registration::registration_helpers)
                .build()
        }
        Capability::Workflow => GlobalsBuilder::extended_by(&workflow_base)
            .with(workflow_helpers)
            .build(),
    }
}

fn registration_globals() -> Globals {
    let extensions = [
        LibraryExtension::RecordType,
        LibraryExtension::EnumType,
        LibraryExtension::Typing,
        LibraryExtension::Map,
        LibraryExtension::Filter,
        LibraryExtension::Print,
    ];
    GlobalsBuilder::extended_by(&extensions)
        .with(parser_helpers)
        .with_namespace("agent", registration::registration_helpers)
        .build()
}

const MAX_PRINT_LINES: usize = 200;
const MAX_PRINT_BYTES: usize = 16 * 1024;
const MAX_PRINT_LINE_BYTES: usize = 1024;

#[derive(Default)]
struct PrintBuffer {
    state: Mutex<PrintBufferState>,
}

#[derive(Default)]
struct PrintBufferState {
    lines: Vec<String>,
    bytes: usize,
    truncated: bool,
}

impl PrintBuffer {
    fn take_lines(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().lines)
    }
}

impl PrintHandler for PrintBuffer {
    fn println(&self, text: &str) -> starlark::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.truncated {
            return Ok(());
        }
        let clipped = if text.len() > MAX_PRINT_LINE_BYTES {
            let mut end = MAX_PRINT_LINE_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}…", &text[..end])
        } else {
            text.to_owned()
        };
        if state.lines.len() >= MAX_PRINT_LINES || state.bytes + clipped.len() > MAX_PRINT_BYTES {
            state.lines.push("[print output truncated]".into());
            state.truncated = true;
            return Ok(());
        }
        state.bytes += clipped.len();
        state.lines.push(clipped);
        Ok(())
    }
}

struct DiscardPrintHandler;

impl PrintHandler for DiscardPrintHandler {
    fn println(&self, _text: &str) -> starlark::Result<()> {
        Ok(())
    }
}

struct Prelude {
    id: &'static str,
    module: FrozenModule,
    interface: Interface,
    context: OwnedFrozenValue,
    /// Builds the workflow `Event` record from JSON; parsers receive a plain `str`.
    event: Option<OwnedFrozenValue>,
}

/// A compiled, frozen script. Values are immutable and shared across calls;
/// each call gets its own temporary heap, so no interpreter state accumulates.
pub struct Compiled {
    pub name: String,
    pub hash: String,
    pub capability: Capability,
    entry: OwnedFrozenValue,
    context: OwnedFrozenValue,
    event: Option<OwnedFrozenValue>,
    /// Parser scripts: `DISPLAY_NAME`, shown before the phase. Workflows: the script name.
    pub display_name: String,
    /// Parser scripts: `COMMAND_PATTERN`. Rust routes only matching commands' output.
    pub command_pattern: Option<Arc<regex::Regex>>,
    /// Formatters and tool headers: only matching text reaches the hook; None matches everything.
    pub text_pattern: Option<Arc<regex::Regex>>,
    pub message_type: Option<String>,
    /// Exact event names routed before evaluation; None means all GitHub events.
    pub github_events: Option<Vec<String>>,
    pub automation_trigger: Option<Json>,
    /// Function registration and form schema for a human-invoked action.
    pub action: Option<Json>,
    pub compile_time: Duration,
}

impl Compiled {
    pub fn accepts_github_event(&self, kind: &str) -> bool {
        self.capability == Capability::Github
            && self
                .github_events
                .as_ref()
                .is_none_or(|events| events.iter().any(|event| event == kind))
    }
    fn diagnostic(&self, kind: DiagnosticKind, message: impl std::fmt::Display) -> Diagnostic {
        Diagnostic {
            script: self.name.clone(),
            hash: self.hash.clone(),
            kind,
            message: bounded(message),
        }
    }
}

/// Metrics for one evaluation.
#[derive(Clone, Copy, Debug, Default)]
pub struct CallStats {
    pub ticks: u64,
    pub elapsed: Duration,
}

pub struct Engine {
    badge_sink: Mutex<Option<BadgeSink>>,
    parser_globals: Globals,
    workflow_globals: Globals,
    message_globals: Globals,
    tool_globals: Globals,
    parser_prelude: Prelude,
    workflow_prelude: Prelude,
    message_prelude: Prelude,
    tool_prelude: Prelude,
    chat_globals: Globals,
    chat_prelude: Prelude,
    github_prelude: Prelude,
    action_globals: Globals,
    action_prelude: Prelude,
    cache: Mutex<HashMap<String, Arc<Compiled>>>,
    hook_globals: Globals,
    hook_cache: Mutex<HashMap<(String, String), Arc<RegisteredScript>>>,
}

impl Engine {
    pub fn new() -> Result<Self, String> {
        let action_globals = globals(Capability::Action);
        let action_prelude = prelude(Capability::Action, &action_globals)?;
        let parser_globals = globals(Capability::Parser);
        let workflow_globals = globals(Capability::Workflow);
        let message_globals = globals(Capability::MessageFormatter);
        let message_prelude = prelude(Capability::MessageFormatter, &message_globals)?;
        let tool_globals = globals(Capability::ToolHeader);
        let tool_prelude = prelude(Capability::ToolHeader, &tool_globals)?;
        let github_prelude = prelude(Capability::Github, &message_globals)?;
        let chat_globals = globals(Capability::ChatFormatter);
        let chat_prelude = prelude(Capability::ChatFormatter, &chat_globals)?;
        let parser_prelude = prelude(Capability::Parser, &parser_globals)?;
        let workflow_prelude = prelude(Capability::Workflow, &workflow_globals)?;
        Ok(Engine {
            badge_sink: Mutex::new(None),
            action_globals,
            action_prelude,
            parser_globals,
            workflow_globals,
            message_globals,
            message_prelude,
            tool_globals,
            tool_prelude,
            chat_globals,
            chat_prelude,
            github_prelude,
            parser_prelude,
            workflow_prelude,
            cache: Mutex::default(),
            hook_globals: registration_globals(),
            hook_cache: Mutex::default(),
        })
    }

    pub fn set_badge_sink(&self, sink: BadgeSink) {
        *self.badge_sink.lock().unwrap() = Some(sink);
    }
    pub fn badge_scope(&self, session: Option<&str>) -> BadgeScope {
        BadgeScope(
            BADGE_SESSION.with(|value| value.replace(session.map(str::to_owned))),
            std::marker::PhantomData,
        )
    }
    /// Call only after the host has accepted the hook's return value.
    pub fn publish_badge_effects(&self, script: &Compiled, effects: &[Json]) {
        if effects.is_empty() {
            return;
        }
        let target = BADGE_SESSION.with(|value| value.borrow().clone());
        let sink = self.badge_sink.lock().unwrap().clone();
        if let (Some(session), Some(sink)) = (target, sink) {
            sink(&session, &script.name, &script.hash, effects);
        }
    }
    pub fn publish_badges(&self, script: &Compiled, value: &Json) {
        if let Some(effects) = value["badgeEffects"].as_array() {
            self.publish_badge_effects(script, effects);
        }
    }

    fn parts(&self, capability: Capability) -> (&Globals, &Prelude) {
        match capability {
            Capability::Action => (&self.action_globals, &self.action_prelude),
            Capability::Parser => (&self.parser_globals, &self.parser_prelude),
            Capability::Workflow => (&self.workflow_globals, &self.workflow_prelude),
            Capability::MessageFormatter => (&self.message_globals, &self.message_prelude),
            Capability::ToolHeader => (&self.tool_globals, &self.tool_prelude),
            Capability::ChatFormatter => (&self.chat_globals, &self.chat_prelude),
            Capability::Github => (&self.message_globals, &self.github_prelude),
        }
    }

    /// Compile an explicitly installed script. Cached by content hash.
    pub fn compile(&self, install: &Installation, source: &str) -> Result<Arc<Compiled>, Diagnostic> {
        let fail = |kind, message: String| Diagnostic {
            script: install.name.clone(),
            hash: install.hash.clone(),
            kind,
            message: bounded(message),
        };
        if !install.enabled {
            return Err(fail(
                DiagnosticKind::Install,
                "script is installed but not enabled".into(),
            ));
        }
        if content_hash(source) != install.hash {
            return Err(fail(
                DiagnosticKind::Install,
                "source does not match the installed content hash".into(),
            ));
        }
        if let Some(c) = self.cache.lock().unwrap().get(&install.hash)
            && c.capability == install.capability
            && c.name == install.name
        {
            return Ok(c.clone());
        }
        let limits = Limits::for_capability(install.capability);
        if source.len() > limits.max_source_bytes {
            return Err(fail(
                DiagnosticKind::Install,
                format!("source exceeds {} bytes", limits.max_source_bytes),
            ));
        }
        let started = Instant::now();
        let (globals, prelude) = self.parts(install.capability);
        let ast = AstModule::parse(&install.name, source.to_owned(), &dialect())
            .map_err(|e| fail(DiagnosticKind::Syntax, e.to_string()))?;
        for load in ast.loads() {
            if load.module_id != prelude.id {
                return Err(fail(
                    DiagnosticKind::Capability,
                    format!(
                        "{} scripts may only load {:?}, not {:?}",
                        cap_name(install.capability),
                        prelude.id,
                        load.module_id
                    ),
                ));
            }
        }
        // Static typecheck of the whole module, including functions never called.
        let loads = HashMap::from([(prelude.id.to_owned(), prelude.interface.clone())]);
        let (errors, _, interface, _) = ast.clone().typecheck(globals, &loads);
        if !errors.is_empty() {
            let text: Vec<String> = errors.iter().take(5).map(|e| e.to_string()).collect();
            return Err(fail(DiagnosticKind::Type, text.join("\n")));
        }
        if interface.get(install.capability.entry()).is_none() {
            return Err(fail(
                DiagnosticKind::Type,
                format!("missing entry point `{}`", install.capability.entry()),
            ));
        }
        let entry_name = install.capability.entry();
        let modules = HashMap::from([(prelude.id, &prelude.module)]);
        let loader = ReturnFileLoader { modules: &modules };
        let module = Module::with_temp_heap(|module| -> Result<FrozenModule, Diagnostic> {
            module.set_extra_value(
                module
                    .heap()
                    .alloc(starlark::values::list::AllocList(Vec::<starlark::values::Value>::new())),
            );
            {
                let discard = DiscardPrintHandler;
                let mut eval = Evaluator::new(&module);
                eval.set_print_handler(&discard);
                eval.set_loader(&loader);
                eval.enable_static_typechecking(true);
                eval.set_max_tick_count(limits.max_ticks)
                    .map_err(|e| fail(DiagnosticKind::Install, e.to_string()))?;
                eval.eval_module(ast, globals)
                    .map_err(|e| fail(DiagnosticKind::Type, e.to_string()))?;
            }
            module
                .freeze_named(FrozenHeapName::User(Box::new(install.name.clone())))
                .map_err(|e| fail(DiagnosticKind::Install, format!("{e:?}")))
        })?;
        let entry = module
            .get(entry_name)
            .map_err(|e| fail(DiagnosticKind::Type, e.to_string()))?;
        // The entry contract uses the compiled function's type: the standalone checker
        // renders loaded record annotations as `typing.Any`, compiled values do not.
        let declared = Ty::of_value(entry.value()).to_string();
        if declared != install.capability.signature() {
            return Err(fail(
                DiagnosticKind::Type,
                format!(
                    "entry point `{entry_name}` must be declared as `{}`; found `{declared}`",
                    install.capability.signature()
                ),
            ));
        }
        let (display_name, command_pattern) = match install.capability {
            Capability::Parser => {
                let constant = |name: &str| -> Result<String, Diagnostic> {
                    let value = module.get_option(name).ok().flatten().ok_or_else(|| {
                        fail(
                            DiagnosticKind::Type,
                            format!("parser scripts must define `{name}: str`"),
                        )
                    })?;
                    value
                        .unpack_str()
                        .map(str::to_owned)
                        .ok_or_else(|| fail(DiagnosticKind::Type, format!("`{name}` must be a str")))
                };
                let display = constant("DISPLAY_NAME")?;
                if display.is_empty() || display.len() > 32 {
                    return Err(fail(DiagnosticKind::Type, "`DISPLAY_NAME` must be 1..=32 bytes".into()));
                }
                let pattern = constant("COMMAND_PATTERN")?;
                let regex = (pattern.len() <= 512)
                    .then(|| regex::RegexBuilder::new(&pattern).size_limit(1 << 20).build().ok())
                    .flatten()
                    .ok_or_else(|| {
                        fail(
                            DiagnosticKind::Type,
                            "`COMMAND_PATTERN` must be a valid regex of at most 512 bytes".into(),
                        )
                    })?;
                (display, Some(Arc::new(regex)))
            }
            Capability::Action
            | Capability::Workflow
            | Capability::MessageFormatter
            | Capability::ToolHeader
            | Capability::ChatFormatter
            | Capability::Github => (install.name.clone(), None),
        };
        let compiled = Arc::new(Compiled {
            name: install.name.clone(),
            hash: install.hash.clone(),
            capability: install.capability,
            entry,
            context: prelude.context.clone(),
            event: prelude.event.clone(),
            display_name,
            command_pattern,
            text_pattern: None,
            message_type: None,
            github_events: None,
            automation_trigger: None,
            action: None,
            compile_time: started.elapsed(),
        });
        self.cache
            .lock()
            .unwrap()
            .insert(install.hash.clone(), compiled.clone());
        Ok(compiled)
    }

    /// Evaluate `entry(ctx, input)` in a fresh heap with limits. `first` holds the
    /// `ctx` fields, including `state`; `second` is the line (parser) or event JSON
    /// (workflow). Returns `{result, state}`; `state` is null for provisional calls.
    /// Never panics; all failures become attributable diagnostics.
    pub fn call(&self, script: &Compiled, first: &Json, second: &Json) -> Result<(Json, CallStats), Diagnostic> {
        self.call_with_logs(script, first, second).0
    }

    /// Execute an explicitly invoked action with host operations scoped to this call.
    pub fn call_action<F>(&self, script: &Compiled, context: &Json, call: F) -> Result<(Json, CallStats), Diagnostic>
    where
        F: FnMut(&str, Json) -> Result<Json, String> + Send + 'static,
    {
        if script.capability != Capability::Action {
            return Err(script.diagnostic(DiagnosticKind::Capability, "Expected an action handler"));
        }
        let _scope = ActionScope(ACTIVE_ACTION.with(|slot| {
            slot.replace(Some(ActiveAction {
                call: Box::new(call),
                clock: None,
                remaining: 16,
            }))
        }));
        self.call(script, context, &Json::Null)
    }

    /// Like `call`, and also returns any captured `print(...)` lines (even on error).
    pub fn call_with_logs(
        &self,
        script: &Compiled,
        first: &Json,
        second: &Json,
    ) -> (Result<(Json, CallStats), Diagnostic>, Vec<String>) {
        self.call_inner_logged(script, first, second, None)
    }

    /// Like `call_with_logs`, also providing a synchronous `exec(...)` host callback
    /// scoped to this single evaluation.
    pub fn call_with_exec<F>(
        &self,
        script: &Compiled,
        first: &Json,
        second: &Json,
        exec_fn: F,
    ) -> (Result<(Json, CallStats), Diagnostic>, Vec<String>)
    where
        F: FnMut(ExecRequest) -> Result<ExecResponse, String> + Send + 'static,
    {
        self.call_inner_logged(script, first, second, Some(Arc::new(Mutex::new(exec_fn))))
    }

    fn call_inner_logged(
        &self,
        script: &Compiled,
        first: &Json,
        second: &Json,
        exec_fn: Option<ExecFn>,
    ) -> (Result<(Json, CallStats), Diagnostic>, Vec<String>) {
        let limits = Limits::for_capability(script.capability);
        let (state, input) = (&first["state"], second);
        let state_len = serde_json::to_string(state).map(|s| s.len()).unwrap_or(usize::MAX);
        if state_len > limits.max_state_bytes {
            return (
                Err(script.diagnostic(
                    DiagnosticKind::Limit,
                    format!("state exceeds {} bytes", limits.max_state_bytes),
                )),
                Vec::new(),
            );
        }
        let input_len = serde_json::to_string(input).map(|s| s.len()).unwrap_or(usize::MAX);
        if input_len > limits.max_input_bytes {
            return (
                Err(script.diagnostic(
                    DiagnosticKind::Limit,
                    format!("input exceeds {} bytes", limits.max_input_bytes),
                )),
                Vec::new(),
            );
        }
        let clock = Arc::new(Mutex::new(EvalClock::new(limits.max_wall)));
        ACTIVE_ACTION.with(|slot| {
            if let Some(active) = slot.borrow_mut().as_mut() {
                active.clock = Some(clock.clone());
            }
        });
        let _exec_scope = ExecScope(ACTIVE_EXEC.with(|slot| {
            slot.replace(exec_fn.map(|func| ActiveExec {
                func,
                clock: clock.clone(),
                remaining: Arc::new(Mutex::new(MAX_INLINE_EXEC_CALLS)),
            }))
        }));
        let prints = PrintBuffer::default();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            self.call_inner(script, &limits, first, second, &prints, clock)
        }));
        let logs = prints.take_lines();
        let result = match outcome {
            Ok(result) => result,
            Err(_) => Err(script.diagnostic(DiagnosticKind::Panic, "interpreter panicked; evaluation discarded")),
        };
        (result, logs)
    }

    fn call_inner(
        &self,
        script: &Compiled,
        limits: &Limits,
        first: &Json,
        second: &Json,
        prints: &PrintBuffer,
        clock: Arc<Mutex<EvalClock>>,
    ) -> Result<(Json, CallStats), Diagnostic> {
        let started = Instant::now();
        Module::with_temp_heap(|module| {
            use starlark::values::{list::AllocList, tuple::AllocTuple};
            let heap = module.heap();
            module.set_extra_value(heap.alloc(AllocTuple([
                heap.alloc("badge_effects"),
                heap.alloc(AllocList(Vec::<starlark::values::Value>::new())),
            ])));
            let mut eval = Evaluator::new(&module);
            eval.set_print_handler(prints);
            let setup = |e: anyhow::Error| script.diagnostic(DiagnosticKind::Runtime, e);
            eval.set_max_tick_count(limits.max_ticks).map_err(setup)?;
            eval.set_max_heap_size(limits.max_heap_bytes).map_err(setup)?;
            eval.set_max_callstack_size(limits.max_callstack).map_err(setup)?;
            eval.set_check_cancelled(Box::new(move || clock.lock().unwrap().is_expired()));
            let heap = module.heap();
            let classify = |e: starlark::Error| {
                let mut text = e.to_string();
                if text.contains("Evaluation cancelled") {
                    text = format!("{text}: wall-clock limit of {:?} exceeded", limits.max_wall);
                }
                let kind = if text.contains("Heap memory limit of")
                    || text.contains("Execution duration limit of")
                    || text.contains("wall-clock limit of")
                    || text.contains("Starlark call stack overflow")
                {
                    DiagnosticKind::Limit
                } else if text.contains("does not match the type annotation") || text.contains("type annotation") {
                    DiagnosticKind::Type
                } else {
                    DiagnosticKind::Runtime
                };
                script.diagnostic(kind, text)
            };
            // SAFETY: the call module's frozen heap now references the script's heap,
            // so these frozen values outlive every use inside this temporary module.
            let (context, entry, event) = unsafe {
                (
                    script.context.owned_frozen_value(module.frozen_heap()).to_value(),
                    script.entry.owned_frozen_value(module.frozen_heap()).to_value(),
                    script
                        .event
                        .as_ref()
                        .map(|e| e.owned_frozen_value(module.frozen_heap()).to_value()),
                )
            };
            // `ctx.state` is a fresh mutable copy of plain data. Nothing from a previous
            // call's heap is referenced, so states never chain heaps across calls.
            let state = heap.alloc(first["state"].clone());
            let mut fields = vec![("state", state)];
            for (key, value) in first.as_object().into_iter().flatten() {
                if key != "state" {
                    fields.push((key.as_str(), heap.alloc(value.clone())));
                }
            }
            let ctx = eval.eval_function(context, &[], &fields).map_err(classify)?;
            let input = match event {
                Some(event) => eval
                    .eval_function(event, &[heap.alloc(second.clone())], &[])
                    .map_err(classify)?,
                None => heap.alloc(second.clone()),
            };
            let args = if script.capability == Capability::Action {
                vec![ctx]
            } else {
                vec![ctx, input]
            };
            let result = eval.eval_function(entry, &args, &[]).map_err(classify)?;
            let result = result.to_json_value().map_err(|e| {
                script.diagnostic(
                    DiagnosticKind::InvalidResult,
                    format!("result is not JSON-compatible: {e}"),
                )
            })?;
            let size = serde_json::to_string(&result).map(|s| s.len()).unwrap_or(usize::MAX);
            if size > limits.max_output_bytes {
                return Err(script.diagnostic(
                    DiagnosticKind::Limit,
                    format!("result exceeds {} bytes", limits.max_output_bytes),
                ));
            }
            // Provisional parser calls never commit, so their state is not even copied out.
            let committed = if first["provisional"] == true {
                Json::Null
            } else {
                let committed = state.to_json_value().map_err(|e| {
                    script.diagnostic(
                        DiagnosticKind::InvalidResult,
                        format!("ctx.state must hold only plain data: {e}"),
                    )
                })?;
                let size = serde_json::to_string(&committed).map(|s| s.len()).unwrap_or(usize::MAX);
                if size > limits.max_state_bytes {
                    return Err(script.diagnostic(
                        DiagnosticKind::Limit,
                        format!("ctx.state exceeds {} bytes", limits.max_state_bytes),
                    ));
                }
                committed
            };
            let mut json = serde_json::json!({"result": result, "state": committed});
            if first["provisional"] != true {
                use starlark::values::tuple::TupleRef;
                let extra = module
                    .extra_value()
                    .and_then(TupleRef::from_value)
                    .expect("host effect buffer");
                let effects = extra.content()[1]
                    .to_json_value()
                    .map_err(|error| script.diagnostic(DiagnosticKind::InvalidResult, error))?;
                if effects.as_array().is_some_and(|values| !values.is_empty()) {
                    if effects.to_string().len() + json["result"].to_string().len() > limits.max_output_bytes {
                        return Err(script.diagnostic(DiagnosticKind::Limit, "badge effects exceed output limit"));
                    }
                    json["badgeEffects"] = effects;
                }
            }
            Ok((
                json,
                CallStats {
                    ticks: eval.get_total_tick_count(),
                    elapsed: started.elapsed(),
                },
            ))
        })
    }

    /// Construct a diagnostic for a host-side validation failure of a result.
    pub fn invalid(script: &Compiled, message: impl std::fmt::Display) -> Diagnostic {
        script.diagnostic(DiagnosticKind::InvalidResult, message)
    }
}

fn cap_name(c: Capability) -> &'static str {
    match c {
        Capability::Action => "action",
        Capability::Parser => "parser",
        Capability::Workflow => "workflow",
        Capability::MessageFormatter => "message_formatter",
        Capability::ToolHeader => "tool_header",
        Capability::ChatFormatter => "chat_formatter",
        Capability::Github => "github",
    }
}

fn prelude(capability: Capability, globals: &Globals) -> Result<Prelude, String> {
    let (id, source) = capability.prelude();
    let ast = AstModule::parse(id, source.to_owned(), &dialect()).map_err(|e| e.to_string())?;
    let (errors, ..) = ast.clone().typecheck(globals, &HashMap::new());
    if let Some(e) = errors.first() {
        return Err(format!("host prelude {id} failed typecheck: {e}"));
    }
    let module = Module::with_temp_heap(|module| -> Result<FrozenModule, String> {
        {
            let discard = DiscardPrintHandler;
            let mut eval = Evaluator::new(&module);
            eval.set_print_handler(&discard);
            eval.enable_static_typechecking(true);
            eval.eval_module(ast, globals).map_err(|e| e.to_string())?;
        }
        module
            .freeze_named(FrozenHeapName::User(Box::new(id.to_owned())))
            .map_err(|e| format!("{e:?}"))
    })?;
    let context = module.get(capability.context_type()).map_err(|e| e.to_string())?;
    let event = match capability {
        Capability::Action | Capability::Parser | Capability::ChatFormatter | Capability::Github => None,
        Capability::MessageFormatter => Some(module.get("message_from_json").map_err(|e| e.to_string())?),
        Capability::ToolHeader => Some(module.get("tool_from_json").map_err(|e| e.to_string())?),
        Capability::Workflow => Some(module.get("event_from_json").map_err(|e| e.to_string())?),
    };
    // The standalone typechecker does not evaluate `record(...)`, so names bound to
    // record types would be `typing.Any`. Describe the prelude from its frozen values.
    let mut bindings: HashMap<String, Ty> = HashMap::new();
    for name in module.names() {
        let value = module.get(name.as_str()).map_err(|e| e.to_string())?;
        bindings.insert(name.as_str().to_owned(), Ty::of_value(value.value()));
    }
    let interface = Interface::new(bindings);
    Ok(Prelude {
        id,
        module,
        interface,
        context,
        event,
    })
}
