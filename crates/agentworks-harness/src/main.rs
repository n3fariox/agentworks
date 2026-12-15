//! `agentworks-harness [options] PROMPT...` runs one turn and prints it.
use agentworks_harness::{
    agent::{Agent, SYSTEM_PROMPT, Update},
    history::History,
    project::{Homes, Project},
    provider::{Connection, Effort, Event, RigModel},
    tasks::Tasks,
    tools::Tools,
};
use std::{io::Write, process::ExitCode, sync::Arc};
use tokio::sync::mpsc;

const USAGE: &str = "usage: agentworks-harness [--model VENDOR/MODEL] [--session FILE] \
[--effort low|medium|high|max] [--base-url URL] [--cwd DIR] PROMPT...";

struct Args {
    model: String,
    session: Option<String>,
    effort: Option<Effort>,
    connection: Connection,
    cwd: Option<String>,
    prompt: String,
}

fn parse() -> Result<Args, String> {
    let mut args = Args {
        model: "anthropic/claude-sonnet-5-5".into(),
        session: None,
        effort: None,
        connection: Connection::default(),
        cwd: None,
        prompt: String::new(),
    };
    let mut words = Vec::new();
    let mut input = std::env::args().skip(1);
    while let Some(arg) = input.next() {
        let mut value = || input.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--model" => args.model = value()?,
            "--session" => args.session = Some(value()?),
            "--effort" => {
                let text = value()?;
                args.effort = Some(Effort::parse(&text).ok_or(format!("unknown effort {text}"))?);
            }
            "--base-url" => args.connection.base_url = Some(value()?),
            "--cwd" => args.cwd = Some(value()?),
            "-h" | "--help" => return Err(USAGE.into()),
            _ if arg.starts_with("--") => return Err(format!("unknown option {arg}\n{USAGE}")),
            _ => words.push(arg),
        }
    }
    if words.is_empty() {
        return Err(USAGE.into());
    }
    // Credentials come from the environment, never from argv.
    args.connection.api_key = std::env::var("AGENTWORKS_HARNESS_API_KEY")
        .ok()
        .filter(|key| !key.is_empty());
    args.connection.account_id = std::env::var("AGENTWORKS_HARNESS_ACCOUNT_ID")
        .ok()
        .filter(|id| !id.is_empty());
    args.prompt = words.join(" ");
    Ok(args)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<(), String> {
    let model = RigModel::connect(&args.model, &args.connection).map_err(|e| e.to_string())?;
    let cwd = match args.cwd {
        Some(dir) => dir.into(),
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };
    let mut history = match &args.session {
        Some(path) => History::open(path).map_err(|e| e.to_string())?,
        None => History::in_memory(),
    };
    // Background tasks live as long as this process; their output sits next
    // to the session file, or in the temporary directory.
    let tasks_dir = match history.path() {
        Some(path) => path.with_extension("tasks"),
        None => std::env::temp_dir().join(format!("agentworks-harness-{}", history.id())),
    };
    let tools = Tools::new(cwd.clone()).with_tasks(Tasks::new(tasks_dir));
    let project = Project::load(&cwd, &Homes::from_env(None));
    for problem in &project.problems {
        eprintln!("note: {problem}");
    }
    let prompt = project.expand(&args.prompt)?.unwrap_or(args.prompt);
    let mut agent = Agent::new(Arc::new(model), tools);
    agent.effort = args.effort;
    agent.system = format!(
        "{SYSTEM_PROMPT}\n\nWorking directory: {}{}",
        cwd.display(),
        project.prompt_section()
    );

    let (updates, mut received) = mpsc::unbounded_channel();
    let printer = tokio::spawn(async move {
        let mut out = std::io::stdout();
        while let Some(update) = received.recv().await {
            match update {
                Update::MessageStart { .. } | Update::Terminal { .. } => {}
                Update::Model(Event::Text(text)) => print!("{text}"),
                Update::Model(Event::Reasoning(text)) => eprint!("\x1b[2m{text}\x1b[0m"),
                Update::Model(Event::ToolCall { name }) => eprintln!("\n→ {name}"),
                Update::ToolStart { id, arguments, .. } => eprintln!("  [{id}] {arguments}"),
                Update::ToolEnd {
                    id,
                    output,
                    is_error,
                } => {
                    let mark = if is_error { "✗" } else { "✓" };
                    let first = output.lines().take(6).collect::<Vec<_>>().join("\n    ");
                    eprintln!("  {mark} [{id}]\n    {first}");
                }
                Update::Meter(meter) => eprintln!("\n{}", meter.line()),
                Update::Retry {
                    attempt,
                    delay,
                    reason,
                } => {
                    eprintln!(
                        "\n[retry {attempt} in {:.1}s: {reason}]",
                        delay.as_secs_f32()
                    )
                }
                Update::Compacted { replaced } => {
                    eprintln!("\n[compacted {replaced} earlier items]")
                }
            }
            let _ = out.flush();
        }
    });
    let turn = agent.turn(&mut history, prompt, updates);
    let result = tokio::select! {
        result = turn => result.map_err(|e| e.to_string()),
        _ = tokio::signal::ctrl_c() => Err("cancelled".into()),
    };
    let _ = printer.await;
    let end = result?;
    eprintln!("finish: {:?} after {} model calls", end.finish, end.calls);
    Ok(())
}
