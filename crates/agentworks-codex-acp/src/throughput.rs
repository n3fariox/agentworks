//! Observed model time: turn wall time with the union of tool intervals removed.
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

pub(super) struct Meter {
    started: Instant,
    tools: HashSet<String>,
    paused: Option<Instant>,
    tool_time: Duration,
    before: Option<u64>,
    after: Option<u64>,
    compacted: bool,
}

impl Meter {
    pub(super) fn new(before: Option<u64>) -> Self {
        Self {
            started: Instant::now(),
            tools: HashSet::new(),
            paused: None,
            tool_time: Duration::ZERO,
            before,
            after: None,
            compacted: false,
        }
    }

    pub(super) fn observe(&mut self, method: &str, p: &Value) {
        if method == "thread/tokenUsage/updated" {
            if let Some(total) = p["tokenUsage"]["total"]["outputTokens"].as_u64() {
                // A loaded thread has no baseline until its first fresh response.
                if self.before.is_none() {
                    self.before = p["tokenUsage"]["last"]["outputTokens"]
                        .as_u64()
                        .and_then(|last| total.checked_sub(last));
                }
                self.after = Some(total);
            }
        }
        let item = &p["item"];
        // Compaction can reset counters or add hidden output. Skip this turn
        // instead of combining its tokens with ordinary model-response timing.
        self.compacted |= item["type"] == "contextCompaction" || method == "thread/compacted";
        if !matches!(
            item["type"].as_str(),
            Some(
                "commandExecution"
                    | "mcpToolCall"
                    | "dynamicToolCall"
                    | "fileChange"
                    | "webSearch"
                    | "imageGeneration"
                    | "collabAgentToolCall"
                    | "imageView"
                    | "subAgentActivity"
                    | "contextCompaction"
            )
        ) {
            return;
        }
        let Some(id) = item["id"].as_str() else {
            return;
        };
        if method == "item/started" {
            if self.tools.insert(id.into()) && self.paused.is_none() {
                self.paused = Some(Instant::now());
            }
        } else if method == "item/completed" && self.tools.remove(id) && self.tools.is_empty() {
            if let Some(start) = self.paused.take() {
                self.tool_time += start.elapsed();
            }
        }
    }

    pub(super) fn sample(&self, id: &Value) -> Option<Value> {
        if self.compacted {
            return None;
        }
        let id = id.as_str()?;
        let tokens = self.after?.checked_sub(self.before?)?;
        let tools = self.tool_time + self.paused.map(|p| p.elapsed()).unwrap_or_default();
        let ms = self.started.elapsed().saturating_sub(tools).as_millis();
        (ms > 0).then(|| {
            json!({"version":1,"sampleId":id,
            "outputTokens":tokens,"elapsedMs":ms,"timing":"observed"})
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_deltas_and_removes_overlapping_tools_once() {
        let mut meter = Meter::new(Some(100));
        meter.started -= Duration::from_secs(10);
        for id in ["a", "b"] {
            meter.observe(
                "item/started",
                &json!({"item":{"type":"mcpToolCall","id":id}}),
            );
        }
        meter.paused = Some(Instant::now() - Duration::from_secs(6));
        meter.observe(
            "item/completed",
            &json!({"item":{"type":"mcpToolCall","id":"a"}}),
        );
        assert!(meter.paused.is_some());
        meter.observe(
            "item/completed",
            &json!({"item":{"type":"mcpToolCall","id":"b"}}),
        );
        meter.observe(
            "thread/tokenUsage/updated",
            &json!({"tokenUsage":{"total":{"outputTokens":300}}}),
        );
        let sample = meter.sample(&json!("turn")).unwrap();
        assert_eq!(sample["outputTokens"], 200);
        assert!((3900..4100).contains(&sample["elapsedMs"].as_u64().unwrap()));
        meter.observe(
            "item/started",
            &json!({"item":{"type":"contextCompaction","id":"compact"}}),
        );
        assert!(meter.sample(&json!("turn")).is_none());
    }
    #[test]
    fn restored_threads_need_real_counts_and_counter_resets_are_rejected() {
        let mut meter = Meter::new(None);
        meter.started -= Duration::from_secs(1);
        assert!(meter.sample(&json!("turn")).is_none());
        meter.observe(
            "thread/tokenUsage/updated",
            &json!({"tokenUsage":{
            "total":{"outputTokens":300},"last":{"outputTokens":50}}}),
        );
        assert_eq!(meter.sample(&json!("turn")).unwrap()["outputTokens"], 50);
        meter.observe(
            "thread/tokenUsage/updated",
            &json!({"tokenUsage":{"total":{"outputTokens":10}}}),
        );
        assert!(meter.sample(&json!("turn")).is_none());
    }
}
