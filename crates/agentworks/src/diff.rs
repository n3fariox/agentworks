//! HTTP adapter for per-session comparisons.
use crate::{ApiResult, App, effective_roots, fail, hosts, session};
pub use agentworks_workspace::diff::Request;
use agentworks_workspace::diff::session_diff;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use std::time::Duration;

pub async fn view(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(req): Query<Request>,
) -> ApiResult {
    match tokio::time::timeout(Duration::from_secs(10), view_inner(app, id, req)).await {
        Ok(result) => result,
        Err(_) => Err(fail(
            StatusCode::REQUEST_TIMEOUT,
            "Git diff inspection timed out",
        )),
    }
}

async fn view_inner(app: App, id: String, req: Request) -> ApiResult {
    let s = session(&app, &id)?;
    if s.host_id != "local" {
        return hosts::diff(&app, &s.host_id, &s.cwd().to_string_lossy(), &req).await;
    }
    let roots = effective_roots(&app);
    session_diff(&roots, &s.cwd(), &req).await.map(Json)
}
