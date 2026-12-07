//! The conversation as the harness keeps it: append-only items in our own
//! format, one JSON object per line on disk.
//!
//! An assistant item keeps the provider's own form of the reply as an opaque
//! `native` blob next to our canonical parts. The provider layer replays the
//! blob unchanged when it is present, which preserves reasoning signatures and
//! encrypted reasoning, and rebuilds the reply from `parts` when it is absent.
//! Anything that edits an assistant item must clear `native`.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    /// The session's identity; the first line of every history file.
    Session { id: String },
    /// What the person typed.
    User { text: String },
    /// One model reply.
    Assistant {
        parts: Vec<Part>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native: Option<Value>,
    },
    /// The result of one tool call.
    ToolResult {
        call_id: String,
        name: String,
        output: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
    /// Text the harness adds for the model, such as the meter line.
    Note { text: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
}

impl Item {
    pub fn tool_calls(&self) -> impl Iterator<Item = (&str, &str, &Value)> {
        let parts = match self {
            Item::Assistant { parts, .. } => parts.as_slice(),
            _ => &[],
        };
        parts.iter().filter_map(|part| match part {
            Part::ToolCall {
                id,
                name,
                arguments,
            } => Some((id.as_str(), name.as_str(), arguments)),
            _ => None,
        })
    }
}

/// The conversation, optionally mirrored to a JSONL file as it grows.
#[derive(Debug)]
pub struct History {
    id: String,
    items: Vec<Item>,
    file: Option<PathBuf>,
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl History {
    pub fn in_memory() -> Self {
        let id = new_id();
        Self {
            items: vec![Item::Session { id: id.clone() }],
            id,
            file: None,
        }
    }

    /// Open `path`, loading the items already saved there, or start a new
    /// session there.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let items = match File::open(&path) {
            Ok(file) => read_items(file)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        match items.first() {
            Some(Item::Session { id }) => Ok(Self {
                id: id.clone(),
                items,
                file: Some(path),
            }),
            Some(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "history does not start with a session line",
            )),
            None => {
                let mut history = Self {
                    id: new_id(),
                    items: Vec::new(),
                    file: Some(path),
                };
                history.push(Item::Session {
                    id: history.id.clone(),
                })?;
                Ok(history)
            }
        }
    }

    /// Stable across processes: providers route their prompt caches by it.
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn path(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    pub fn push(&mut self, item: Item) -> io::Result<()> {
        if let Some(path) = &self.file {
            let mut file = OpenOptions::new().create(true).append(true).open(path)?;
            let mut line = serde_json::to_vec(&item)?;
            line.push(b'\n');
            file.write_all(&line)?;
        }
        self.items.push(item);
        Ok(())
    }
}

fn read_items(file: File) -> io::Result<Vec<Item>> {
    let mut items = Vec::new();
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let item = serde_json::from_str(&line).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("history line {}: {error}", index + 1),
            )
        })?;
        items.push(item);
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_through_jsonl() {
        let dir = std::env::temp_dir().join(format!("aw-harness-history-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let _ = std::fs::remove_file(&path);
        let items = vec![
            Item::User { text: "hi".into() },
            Item::Assistant {
                parts: vec![
                    Part::Reasoning {
                        text: "think".into(),
                    },
                    Part::ToolCall {
                        id: "call_1".into(),
                        name: "bash".into(),
                        arguments: json!({"command": "ls"}),
                    },
                ],
                native: Some(json!({"opaque": [1, 2, 3]})),
            },
            Item::ToolResult {
                call_id: "call_1".into(),
                name: "bash".into(),
                output: "a\nb".into(),
                is_error: false,
            },
            Item::Note {
                text: "[meter] turn 1".into(),
            },
        ];
        let mut history = History::open(&path).unwrap();
        for item in &items {
            history.push(item.clone()).unwrap();
        }
        let reopened = History::open(&path).unwrap();
        assert_eq!(reopened.id(), history.id());
        assert_eq!(&reopened.items()[1..], items.as_slice());
        let calls: Vec<_> = reopened.items()[2].tool_calls().collect();
        assert_eq!(calls, vec![("call_1", "bash", &json!({"command": "ls"}))]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_a_file_without_a_session_line() {
        let dir = std::env::temp_dir().join(format!("aw-harness-nosession-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        std::fs::write(&path, "{\"type\":\"user\",\"text\":\"hi\"}\n").unwrap();
        assert!(History::open(&path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
