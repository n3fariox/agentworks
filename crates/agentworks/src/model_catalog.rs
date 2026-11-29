//! Last known model list per harness, so model pickers can offer choices without
//! starting a discovery harness every time.
//!
//! Entries are keyed by host, harness and model provider profile. They are learned
//! from explicit discovery (`POST /api/models`) and from the model lists running
//! sessions advertise, and are kept in a small JSON file beside the database.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Bounds the file if profiles or hosts churn; the oldest entries go first.
const MAX_ENTRIES: usize = 256;
/// Bounds one harness's list; real harnesses advertise far fewer.
const MAX_OPTIONS: usize = 500;
/// An unchanged list only refreshes the saved "listed at" time this often, so
/// sessions reporting the same models do not rewrite the file on every report.
const CONFIRM_SAVE_MS: u64 = 60_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub host_id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    pub options: Vec<ModelOption>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelOption {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

struct Catalog {
    path: Option<PathBuf>,
    entries: Vec<Entry>,
}

static CATALOG: OnceLock<Mutex<Catalog>> = OnceLock::new();

fn catalog() -> &'static Mutex<Catalog> {
    CATALOG.get_or_init(|| {
        Mutex::new(Catalog {
            path: None,
            entries: vec![],
        })
    })
}

/// Loads the cache file; a missing or damaged file starts an empty cache.
pub fn init(path: PathBuf) {
    let entries = read(&path);
    let mut catalog = catalog().lock().unwrap();
    catalog.entries = entries;
    catalog.path = Some(path);
}

fn read(path: &Path) -> Vec<Entry> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|v| serde_json::from_value(v["entries"].clone()).ok())
        .unwrap_or_default()
}

/// Model choices from a discovery result or a session's `models` state.
pub fn options(models: &Value) -> Vec<ModelOption> {
    let mut out: Vec<ModelOption> = vec![];
    for option in models["options"].as_array().into_iter().flatten() {
        let Some(value) = option["value"].as_str().filter(|v| !v.is_empty()) else {
            continue;
        };
        if out.iter().any(|o| o.value == value) {
            continue;
        }
        let text = |key: &str| {
            option[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        out.push(ModelOption {
            value: value.to_owned(),
            name: text("name"),
            description: text("description"),
        });
        if out.len() == MAX_OPTIONS {
            break;
        }
    }
    out
}

/// Records a harness's current model list. An empty list is ignored, so a session
/// that has not reported models yet never erases what discovery found.
pub fn record(host_id: &str, provider: &str, model_provider: Option<&str>, models: &Value) {
    let options = options(models);
    if options.is_empty() {
        return;
    }
    let mut catalog = catalog().lock().unwrap();
    if !catalog.update(host_id, provider, model_provider, options, now_ms()) {
        return;
    }
    if let Some(path) = catalog.path.clone() {
        let body = json!({"entries": catalog.entries});
        if let Err(error) = write(&path, &serde_json::to_vec(&body).unwrap_or_default()) {
            eprintln!("agentworks: model cache not saved: {error}");
        }
    }
}

impl Catalog {
    /// Returns whether the entries need saving. `updated_at` is when the harness
    /// last confirmed the list; a saved copy may lag it by under `CONFIRM_SAVE_MS`.
    fn update(
        &mut self,
        host_id: &str,
        provider: &str,
        model_provider: Option<&str>,
        options: Vec<ModelOption>,
        now: u64,
    ) -> bool {
        let key = |e: &Entry| {
            e.host_id == host_id
                && e.provider == provider
                && e.model_provider.as_deref() == model_provider
        };
        if let Some(entry) = self.entries.iter_mut().find(|e| key(e)) {
            if entry.options == options {
                if now.saturating_sub(entry.updated_at) < CONFIRM_SAVE_MS {
                    return false;
                }
                entry.updated_at = now;
                return true;
            }
            entry.options = options;
            entry.updated_at = now;
            return true;
        }
        self.entries.push(Entry {
            host_id: host_id.to_owned(),
            provider: provider.to_owned(),
            model_provider: model_provider.map(str::to_owned),
            options,
            updated_at: now,
        });
        if self.entries.len() > MAX_ENTRIES {
            self.entries
                .sort_by_key(|e| std::cmp::Reverse(e.updated_at));
            self.entries.truncate(MAX_ENTRIES);
        }
        true
    }
}

pub fn entries() -> Vec<Entry> {
    catalog().lock().unwrap().entries.clone()
}

fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_flatten_dedupe_and_skip_blank_values() {
        let models = json!({"options":[
            {"value":"a","name":"A"},{"value":"a","name":"dup"},{"value":""},{"name":"no value"},
            {"value":"b","description":"Fast"}
        ]});
        let got = options(&models);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name.as_deref(), Some("A"));
        assert_eq!(got[1].description.as_deref(), Some("Fast"));
    }

    #[test]
    fn update_keeps_lists_apart_and_reports_changes() {
        let mut c = Catalog {
            path: None,
            entries: vec![],
        };
        let list = |v: &str| options(&json!({"options":[{"value":v}]}));
        assert!(c.update("local", "codex", None, list("gpt"), 1));
        assert!(c.update("local", "goose", Some("p1"), list("x"), 2));
        assert!(c.update("rock", "codex", None, list("gpt"), 3));
        // A quick identical report changes nothing, so the saved copy stays exact.
        assert!(!c.update("local", "codex", None, list("gpt"), 4));
        assert_eq!(c.entries.len(), 3);
        assert_eq!(c.entries[0].updated_at, 1);
        assert!(c.update("local", "codex", None, list("gpt-2"), 5));
        assert_eq!(c.entries[0].options[0].value, "gpt-2");
        assert_eq!(c.entries[0].updated_at, 5);
    }

    #[test]
    fn identical_list_confirmation_is_saved_once_stale() {
        let mut c = Catalog {
            path: None,
            entries: vec![],
        };
        let list = || options(&json!({"options":[{"value":"gpt"}]}));
        assert!(c.update("local", "codex", None, list(), 0));
        // Re-confirming the same list later moves "listed at" and asks for a save,
        // so a restart reads the same time the running server showed.
        assert!(c.update("local", "codex", None, list(), CONFIRM_SAVE_MS));
        assert_eq!(c.entries[0].updated_at, CONFIRM_SAVE_MS);
    }

    #[test]
    fn update_drops_oldest_beyond_limit() {
        let mut c = Catalog {
            path: None,
            entries: vec![],
        };
        for i in 0..=MAX_ENTRIES as u64 {
            c.update(
                &format!("h{i}"),
                "codex",
                None,
                options(&json!({"options":[{"value":"m"}]})),
                i,
            );
        }
        assert_eq!(c.entries.len(), MAX_ENTRIES);
        assert!(!c.entries.iter().any(|e| e.host_id == "h0"));
    }
}
