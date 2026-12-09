//! ChatGPT subscription limits from the Codex backend's `x-codex-*` response
//! headers, in the `_codex/subscriptionLimits` form Agentworks reads from
//! `usage_update`s (the same as the Codex and Goose bridges report). Each
//! value keeps the time it was observed across partial responses.
use http::HeaderMap;
use serde_json::{Map, Value, json};

#[derive(Debug, Default)]
pub struct Quota {
    limits: Map<String, Value>,
}

impl Quota {
    pub fn observe(&mut self, headers: &HeaderMap) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.observe_at(headers, now);
    }

    fn observe_at(&mut self, headers: &HeaderMap, timestamp: u64) {
        // The default family and any model-specific ones the backend adds.
        // https://github.com/openai/codex/blob/main/codex-rs/codex-api/src/rate_limits.rs
        let mut prefixes = std::collections::BTreeSet::from(["x-codex".to_owned()]);
        for name in headers.keys() {
            for role in ["primary", "secondary"] {
                for field in ["used-percent", "window-minutes", "reset-at"] {
                    if let Some(prefix) = name.as_str().strip_suffix(&format!("-{role}-{field}"))
                        && prefix.starts_with("x-")
                    {
                        prefixes.insert(prefix.to_owned());
                    }
                }
            }
        }
        for prefix in prefixes {
            let id = prefix.trim_start_matches("x-").replace('-', "_");
            for role in ["primary", "secondary"] {
                for (suffix, field) in [
                    ("used-percent", "usedPercent"),
                    ("window-minutes", "windowDurationMins"),
                    ("reset-at", "resetsAt"),
                ] {
                    let Some(raw) = headers.get(format!("{prefix}-{role}-{suffix}")) else {
                        continue;
                    };
                    let value = raw
                        .to_str()
                        .ok()
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|n| n.is_finite() && *n >= 0.0)
                        .filter(|n| match field {
                            "usedPercent" => *n <= 100.0,
                            "windowDurationMins" => *n > 0.0 && n.fract() == 0.0,
                            _ => n.fract() == 0.0 && *n <= 8.64e12,
                        });
                    let entry = self
                        .limits
                        .entry(&id)
                        .or_insert_with(|| json!({"limitId": id}));
                    if let Some(name) = headers
                        .get(format!("{prefix}-limit-name"))
                        .and_then(|v| v.to_str().ok())
                    {
                        entry["limitName"] = json!(name);
                    }
                    if !entry[role].is_object() {
                        entry[role] = json!({});
                    }
                    // An invalid report clears the field; an absent one keeps it.
                    entry[role][field] = json!({"value": value, "observedAtMs": timestamp});
                }
            }
        }
    }

    /// Add the limits seen so far to a `usage_update`.
    pub fn attach(&self, update: &mut Value) {
        if self.limits.is_empty() {
            return;
        }
        if !update["_meta"].is_object() {
            update["_meta"] = json!({});
        }
        update["_meta"]["_codex/subscriptionLimits"] =
            json!({"version": 1, "limits": self.limits.values().collect::<Vec<_>>()});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| (k.parse::<http::HeaderName>().unwrap(), v.parse().unwrap()))
            .collect()
    }

    #[test]
    fn limits_keep_observation_times_and_invalid_fields_clear() {
        let mut quota = Quota::default();
        quota.observe_at(
            &headers(&[
                ("x-codex-primary-used-percent", "12.5"),
                ("x-codex-primary-window-minutes", "300"),
                ("x-codex-primary-reset-at", "1800000000"),
                ("x-codex-secondary-used-percent", "25"),
                ("x-codex-fast-primary-used-percent", "80"),
                ("x-codex-fast-limit-name", "Fast model"),
            ]),
            1000,
        );
        quota.observe_at(
            &headers(&[
                ("x-codex-primary-used-percent", "20"),
                ("x-codex-secondary-used-percent", "NaN"),
            ]),
            2000,
        );
        let mut update = json!({"sessionUpdate": "usage_update", "used": 1, "size": 2});
        quota.attach(&mut update);
        let limits = &update["_meta"]["_codex/subscriptionLimits"];
        assert_eq!(limits["version"], 1);
        let codex = limits["limits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["limitId"] == "codex")
            .unwrap();
        assert_eq!(
            codex["primary"]["usedPercent"],
            json!({"value": 20.0, "observedAtMs": 2000})
        );
        assert_eq!(
            codex["primary"]["windowDurationMins"],
            json!({"value": 300.0, "observedAtMs": 1000})
        );
        assert_eq!(
            codex["secondary"]["usedPercent"],
            json!({"value": null, "observedAtMs": 2000})
        );
        let fast = limits["limits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["limitId"] == "codex_fast")
            .unwrap();
        assert_eq!(fast["limitName"], "Fast model");
    }

    #[test]
    fn nothing_is_attached_before_a_report() {
        let mut update = json!({"sessionUpdate": "usage_update"});
        Quota::default().attach(&mut update);
        assert!(update.get("_meta").is_none());
    }
}
