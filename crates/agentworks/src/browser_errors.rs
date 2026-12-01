//! Bounded browser diagnostics go to the service journal, not session transcripts.
use axum::{Json, http::StatusCode};
use serde::{Deserialize, Serialize};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Report {
    id: String,
    time: u64,
    kind: String,
    message: String,
    stack: String,
    source: String,
    line: u32,
    column: u32,
    context: Context,
    actions: Vec<Action>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Context {
    build: Option<String>,
    session: Option<String>,
    host: Option<String>,
    provider: Option<String>,
    view: Option<String>,
    status: Option<String>,
    connection: Option<String>,
    user_agent: String,
    width: u32,
    height: u32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Action {
    time: u64,
    control: String,
}

impl Report {
    fn valid(&self) -> bool {
        let identifier = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        };
        identifier(&self.id)
            && matches!(
                self.kind.as_str(),
                "error" | "rejection" | "resource" | "caught" | "console"
            )
            && self.message.len() <= 8000
            && self.stack.len() <= 24000
            && self.source.len() <= 2000
            && self.context.user_agent.len() <= 2000
            && [
                &self.context.build,
                &self.context.session,
                &self.context.host,
                &self.context.provider,
                &self.context.view,
                &self.context.status,
                &self.context.connection,
            ]
            .iter()
            .all(|s| s.as_ref().is_none_or(|s| s.len() <= 400))
            && self.actions.len() <= 20
            && self.actions.iter().all(|a| identifier(&a.control))
    }
}

// Also remove known service credentials, including their common encoded forms.
fn redact(text: &str) -> String {
    let vars: Vec<_> = std::env::vars()
        .filter(|(name, value)| {
            let name = name.to_ascii_uppercase();
            !value.is_empty()
                && ["TOKEN", "SECRET", "PASSWORD", "API_KEY"]
                    .iter()
                    .any(|part| name.contains(part))
        })
        .collect();
    let forms = agentworks_secrets::redact::forms_for(
        vars.iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    agentworks_secrets::redact::replace(&forms, text)
}

pub(crate) async fn receive(Json(report): Json<Report>) -> StatusCode {
    if !report.valid() {
        return StatusCode::BAD_REQUEST;
    }
    // Bound journal growth even if a faulty page repeatedly reloads or sends errors.
    static RATE: LazyLock<Mutex<(Instant, u32)>> =
        LazyLock::new(|| Mutex::new((Instant::now(), 0)));
    {
        let mut rate = RATE.lock().unwrap();
        if rate.0.elapsed() >= Duration::from_secs(60) {
            *rate = (Instant::now(), 0);
        }
        if rate.1 >= 60 {
            return StatusCode::TOO_MANY_REQUESTS;
        }
        rate.1 += 1;
    }
    // JSON keeps newlines escaped, so a report cannot forge journal entries.
    let mut value = serde_json::to_value(&report).unwrap();
    if let Some(session) = &report.context.session {
        crate::secrets::scrub(session, &mut value);
    }
    let report = redact(&serde_json::to_string(&value).unwrap());
    tracing::warn!(target: "agentworks::browser_errors", server_build = agentworks_runtime::remote::BUILD, browser_report = %report, "Browser UI error (client reported)");
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;
    fn report() -> Report {
        serde_json::from_value(serde_json::json!({
            "id":"test-report", "time":1, "kind":"error", "message":"Cannot set properties of null (setting 'hidden')",
            "stack":"at updateControls (https://example.test/app.js:42:7)","source":"https://example.test/app.js",
            "line":42,"column":7,"context":{"userAgent":"Mobile Safari","width":390,"height":844},
            "actions":[{"time":1,"control":"session-more"}]
        })).unwrap()
    }
    #[test]
    fn browser_errors_validate_bounds_and_schema() {
        assert!(report().valid());
        let mut r = report();
        r.actions = (0..21)
            .map(|_| Action {
                time: 1,
                control: "send".into(),
            })
            .collect();
        assert!(!r.valid());
        let mut r = report();
        r.stack = "x".repeat(24001);
        assert!(!r.valid());
        let mut r = report();
        r.id = "line\ninjection".into();
        assert!(!r.valid());
        let mut r = serde_json::to_value(report()).unwrap();
        r["prompt"] = "private".into();
        assert!(serde_json::from_value::<Report>(r).is_err());
    }
    #[tokio::test]
    async fn browser_errors_accept_valid_reports_and_reject_invalid() {
        assert_eq!(receive(Json(report())).await, StatusCode::NO_CONTENT);
        let mut r = report();
        r.message = "x".repeat(8001);
        assert_eq!(receive(Json(r)).await, StatusCode::BAD_REQUEST);
    }
}
