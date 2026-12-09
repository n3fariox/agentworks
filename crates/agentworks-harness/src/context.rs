//! The `context` tool: the model manages its own context. It lists the items
//! of the conversation, trims tool outputs it no longer needs, and replaces a
//! range of earlier items with its own summary (compaction on demand).
//!
//! Edits reach only items before the reply that called the tool, and never
//! separate a tool call from its result, so every request stays valid. They
//! invalidate the provider's prompt cache from the first edited item on.
use crate::{
    history::{History, Item, Part},
    provider::ToolSpec,
    tools::Output,
};
use serde_json::{Value, json};
use std::collections::HashSet;

pub const CONTEXT: &str = "context";
const PREVIEW: usize = 80;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: CONTEXT.into(),
        description: "Manage your own context. `list` shows the earlier items of this \
            conversation with their index, kind and size. `trim` replaces the output of the \
            given tool_result items with a short marker. `summarize` replaces the items `from` \
            through `to` (inclusive) with your `summary`; the range must hold each tool call \
            together with its result. Edits apply to the next request; indexes change after an \
            edit, so list again before another. Each edit makes the provider re-read the \
            conversation from the first edited item, so batch edits and keep what you still need."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "trim", "summarize"]},
                "items": {"type": "array", "items": {"type": "integer"},
                          "description": "trim: the tool_result items to trim."},
                "from": {"type": "integer", "description": "summarize: first item."},
                "to": {"type": "integer", "description": "summarize: last item."},
                "summary": {"type": "string", "description": "summarize: what to keep of the range."}
            },
            "required": ["action"]
        }),
    }
}

fn error(text: impl Into<String>) -> Output {
    Output {
        text: text.into(),
        is_error: true,
    }
}

fn ok(text: impl Into<String>) -> Output {
    Output {
        text: text.into(),
        is_error: false,
    }
}

/// Run one `context` call made by the reply at `caller`, the last item.
pub fn apply(history: &mut History, caller: usize, arguments: &Value) -> Output {
    match arguments["action"].as_str() {
        Some("list") => ok(list(&history.items()[..caller])),
        Some("trim") => trim(history, caller, &arguments["items"]),
        Some("summarize") => summarize(history, caller, arguments),
        _ => error("context: `action` must be list, trim or summarize"),
    }
}

fn preview(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(PREVIEW) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

fn list(items: &[Item]) -> String {
    let mut out = String::new();
    for (index, item) in items.iter().enumerate().skip(1) {
        let line = match item {
            Item::User { text } => format!("user {}c: {}", text.len(), preview(text)),
            Item::Assistant { parts, .. } => {
                let mut size = 0;
                let mut shown = Vec::new();
                for part in parts {
                    match part {
                        Part::Text { text } => {
                            size += text.len();
                            shown.push(preview(text));
                        }
                        Part::Reasoning { text } => size += text.len(),
                        Part::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let arguments = arguments.to_string();
                            size += arguments.len();
                            shown.push(format!("call {name} [{id}] {}", preview(&arguments)));
                        }
                    }
                }
                format!("assistant {size}c: {}", shown.join(" | "))
            }
            Item::ToolResult {
                call_id,
                name,
                output,
                is_error,
            } => format!(
                "tool_result {name} [{call_id}]{} {}c: {}",
                if *is_error { " error" } else { "" },
                output.len(),
                preview(output)
            ),
            Item::Note { text } => format!("note: {}", preview(text)),
            Item::Image { media_type, data } => format!("image {media_type} {}c", data.len()),
            Item::Summary { text, replaced } => {
                format!(
                    "summary of {replaced} items {}c: {}",
                    text.len(),
                    preview(text)
                )
            }
            Item::Session { .. } | Item::Settings { .. } => continue,
        };
        out.push_str(&format!("#{index} {line}\n"));
    }
    if out.is_empty() {
        out.push_str("(no earlier items)\n");
    }
    out
}

fn trim(history: &mut History, caller: usize, indexes: &Value) -> Output {
    let Some(indexes) = indexes.as_array() else {
        return error("context trim: `items` is required");
    };
    let mut items = history.items()[..caller].to_vec();
    let mut saved = 0;
    for index in indexes {
        let Some(index) = index.as_u64().map(|i| i as usize) else {
            return error("context trim: items are indexes");
        };
        let Some(Item::ToolResult { output, .. }) = items.get_mut(index).filter(|_| index > 0)
        else {
            return error(format!(
                "context trim: #{index} is not an earlier tool_result"
            ));
        };
        let marker = format!("[output trimmed from context: {} characters]", output.len());
        if output.len() > marker.len() {
            saved += output.len() - marker.len();
            *output = marker;
        }
    }
    let first = indexes.iter().filter_map(Value::as_u64).min().unwrap_or(1) as usize;
    let tail = items.split_off(first);
    if let Err(e) = history.splice(first..caller, tail) {
        return error(format!("context trim: {e}"));
    }
    ok(format!(
        "Trimmed {} tool result(s), about {saved} characters.",
        indexes.len()
    ))
}

fn summarize(history: &mut History, caller: usize, arguments: &Value) -> Output {
    let (Some(from), Some(to)) = (arguments["from"].as_u64(), arguments["to"].as_u64()) else {
        return error("context summarize: `from` and `to` are required");
    };
    let (from, to) = (from as usize, to as usize);
    let Some(summary) = arguments["summary"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    else {
        return error("context summarize: `summary` is required");
    };
    if from == 0 || from > to || to >= caller {
        return error(format!(
            "context summarize: the range must lie within #1..#{}",
            caller - 1
        ));
    }
    let range = &history.items()[from..=to];
    let calls: HashSet<&str> = range
        .iter()
        .flat_map(Item::tool_calls)
        .map(|(id, _, _)| id)
        .collect();
    let results: HashSet<&str> = range
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    if let Some(id) = calls.symmetric_difference(&results).next() {
        return error(format!(
            "context summarize: tool call {id} and its result must both be inside the range or both outside it"
        ));
    }
    let replaced = to - from + 1;
    let item = Item::Summary {
        text: summary.to_owned(),
        replaced,
    };
    match history.splice(from..to + 1, vec![item]) {
        Ok(()) => ok(format!(
            "Replaced #{from}..#{to} ({replaced} items) with your summary."
        )),
        Err(e) => error(format!("context summarize: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str) -> Part {
        Part::ToolCall {
            id: id.into(),
            name: "shell".into(),
            arguments: json!({"command": "cat big.log"}),
        }
    }

    fn result(id: &str, output: &str) -> Item {
        Item::ToolResult {
            call_id: id.into(),
            name: "shell".into(),
            output: output.into(),
            is_error: false,
        }
    }

    /// #1 user, #2 call a, #3 result a, #4 call b, #5 result b, #6 the caller.
    fn history() -> History {
        let mut history = History::in_memory();
        let items = [
            Item::User {
                text: "look at the logs".into(),
            },
            Item::Assistant {
                id: String::new(),
                parts: vec![call("a")],
                native: None,
            },
            result("a", &"x".repeat(5000)),
            Item::Assistant {
                id: String::new(),
                parts: vec![call("b")],
                native: None,
            },
            result("b", "short"),
            Item::Assistant {
                id: String::new(),
                parts: vec![call("c")],
                native: None,
            },
        ];
        for item in items {
            history.push(item).unwrap();
        }
        history
    }

    #[test]
    fn lists_earlier_items_only() {
        let mut history = history();
        let out = apply(&mut history, 6, &json!({"action": "list"}));
        assert!(!out.is_error);
        let lines: Vec<&str> = out.text.lines().collect();
        assert_eq!(lines.len(), 5);
        assert!(lines[0].starts_with("#1 user 16c: look at the logs"));
        assert!(lines[2].starts_with("#3 tool_result shell [a] 5000c: xxx"));
        assert!(lines[2].ends_with('…'));
    }

    #[test]
    fn trims_tool_outputs() {
        let mut history = history();
        let out = apply(&mut history, 6, &json!({"action": "trim", "items": [3]}));
        assert!(!out.is_error, "{}", out.text);
        assert!(
            matches!(&history.items()[3], Item::ToolResult { output, .. }
            if output == "[output trimmed from context: 5000 characters]")
        );
        assert_eq!(history.items().len(), 7);
        assert!(apply(&mut history, 6, &json!({"action": "trim", "items": [2]})).is_error);
        assert!(apply(&mut history, 6, &json!({"action": "trim", "items": [0]})).is_error);
        assert!(apply(&mut history, 6, &json!({"action": "trim", "items": [6]})).is_error);
    }

    #[test]
    fn summarizes_whole_exchanges_only() {
        let mut history = history();
        let split = apply(
            &mut history,
            6,
            &json!({"action": "summarize", "from": 1, "to": 2, "summary": "s"}),
        );
        assert!(split.is_error);
        assert!(split.text.contains("tool call a"));
        let caller = apply(
            &mut history,
            6,
            &json!({"action": "summarize", "from": 1, "to": 6, "summary": "s"}),
        );
        assert!(caller.is_error);
        let out = apply(
            &mut history,
            6,
            &json!({"action": "summarize", "from": 1, "to": 3, "summary": "The logs are fine."}),
        );
        assert!(!out.is_error, "{}", out.text);
        let items = history.items();
        assert_eq!(items.len(), 5);
        assert_eq!(
            items[1],
            Item::Summary {
                text: "The logs are fine.".into(),
                replaced: 3
            }
        );
        assert!(matches!(&items[4], Item::Assistant { .. }));
    }
}
