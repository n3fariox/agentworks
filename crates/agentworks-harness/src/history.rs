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
    Session {
        id: String,
        /// The working directory the session belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
    },
    /// What the person typed.
    User { text: String },
    /// An image the person attached, after the text it came with.
    Image {
        /// Its MIME type, such as `image/png`.
        media_type: String,
        /// Base64.
        data: String,
    },
    /// One model reply.
    Assistant {
        /// Stable across edits; clients name a reply by it, such as to fork
        /// at it. Empty in histories written before ids.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        id: String,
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
    /// What the model wrote in place of `replaced` earlier items.
    Summary { text: String, replaced: usize },
    /// The session's model and reasoning effort from here on; never sent
    /// to the model.
    Settings {
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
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
    cwd: Option<PathBuf>,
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
            items: vec![Item::Session {
                id: id.clone(),
                cwd: None,
            }],
            id,
            cwd: None,
            file: None,
        }
    }

    /// Start a new session for `cwd`, saved as `<dir>/<id>.jsonl`.
    pub fn create_in(dir: &Path, cwd: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let id = new_id();
        let mut history = Self {
            file: Some(dir.join(format!("{id}.jsonl"))),
            id: id.clone(),
            cwd: Some(cwd.to_owned()),
            items: Vec::new(),
        };
        history.push(Item::Session {
            id,
            cwd: Some(cwd.to_owned()),
        })?;
        Ok(history)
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
            Some(Item::Session { id, cwd }) => Ok(Self {
                id: id.clone(),
                cwd: cwd.clone(),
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
                    cwd: None,
                    items: Vec::new(),
                    file: Some(path),
                };
                history.push(Item::Session {
                    id: history.id.clone(),
                    cwd: None,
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

    pub fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    /// The model and effort last chosen, if any.
    pub fn settings(&self) -> Option<(&str, Option<&str>)> {
        self.items.iter().rev().find_map(|item| match item {
            Item::Settings { model, effort } => Some((model.as_str(), effort.as_deref())),
            _ => None,
        })
    }

    /// The first thing the person typed, for listings.
    pub fn title(&self) -> Option<String> {
        self.items.iter().find_map(|item| match item {
            Item::User { text } => Some(title_of(text)),
            _ => None,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// Replace `range` with `with`, rewriting the file in one step. The
    /// session line cannot be replaced.
    pub fn splice(&mut self, range: std::ops::Range<usize>, with: Vec<Item>) -> io::Result<()> {
        if range.start == 0 || range.end > self.items.len() || range.start > range.end {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid range"));
        }
        let mut items = self.items.clone();
        // The session's settings outlive whatever replaces their range.
        let settings = items[range.clone()]
            .iter()
            .rev()
            .find(|item| matches!(item, Item::Settings { .. }))
            .cloned();
        let mut with = with;
        with.extend(settings);
        items.splice(range, with);
        if let Some(path) = &self.file {
            let mut text = Vec::new();
            for item in &items {
                serde_json::to_writer(&mut text, item)?;
                text.push(b'\n');
            }
            let temp = path.with_extension(format!("jsonl.{}.tmp", std::process::id()));
            std::fs::write(&temp, &text)?;
            std::fs::rename(&temp, path)?;
        }
        self.items = items;
        Ok(())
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

fn title_of(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    match line.char_indices().nth(80) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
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
                id: String::new(),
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
    fn creates_sessions_with_their_directory_and_title() {
        let dir = std::env::temp_dir().join(format!("aw-harness-create-{}", std::process::id()));
        let mut history = History::create_in(&dir, Path::new("/work/repo")).unwrap();
        history
            .push(Item::User {
                text: format!("\n  fix the {} bug\nmore", "x".repeat(90)),
            })
            .unwrap();
        let path = dir.join(format!("{}.jsonl", history.id()));
        let reopened = History::open(&path).unwrap();
        assert_eq!(reopened.cwd(), Some(Path::new("/work/repo")));
        let title = reopened.title().unwrap();
        assert!(title.starts_with("fix the xxx") && title.ends_with('…'));
        assert_eq!(title.chars().count(), 81);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn splices_rewrite_the_file() {
        let dir = std::env::temp_dir().join(format!("aw-harness-splice-{}", std::process::id()));
        let mut history = History::create_in(&dir, Path::new("/w")).unwrap();
        for text in ["a", "b", "c"] {
            history.push(Item::User { text: text.into() }).unwrap();
        }
        let summary = Item::Summary {
            text: "a and b".into(),
            replaced: 2,
        };
        history.splice(1..3, vec![summary.clone()]).unwrap();
        assert!(history.splice(0..1, vec![]).is_err());
        let path = dir.join(format!("{}.jsonl", history.id()));
        let reopened = History::open(&path).unwrap();
        assert_eq!(reopened.items(), history.items());
        assert_eq!(
            reopened.items()[1..],
            [summary, Item::User { text: "c".into() }]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_survive_a_splice_and_the_last_one_counts() {
        let mut history = History::in_memory();
        let settings = |model: &str| Item::Settings {
            model: model.into(),
            effort: Some("high".into()),
        };
        history.push(Item::User { text: "a".into() }).unwrap();
        history.push(settings("m1")).unwrap();
        history.push(settings("m2")).unwrap();
        history.push(Item::User { text: "b".into() }).unwrap();
        assert_eq!(history.settings(), Some(("m2", Some("high"))));
        let summary = Item::Summary {
            text: "s".into(),
            replaced: 3,
        };
        history.splice(1..4, vec![summary.clone()]).unwrap();
        assert_eq!(
            history.items()[1..],
            [summary, settings("m2"), Item::User { text: "b".into() }]
        );
        assert_eq!(history.settings(), Some(("m2", Some("high"))));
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
