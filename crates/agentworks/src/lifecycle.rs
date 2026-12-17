//! Human lifecycle controls. Metadata lives in the versioned JSON state so old databases
//! retain their original names and visibility without a destructive migration.
use crate::*;

#[derive(Default, Deserialize)]
pub struct Filter {
    // active (default), archived, or all. Archiving leaves harness execution unchanged; its terminal is stopped.
    archived: Option<String>,
}
impl Filter {
    pub fn includes(&self, archived: bool) -> bool {
        match self.archived.as_deref() {
            Some("all") => true,
            Some("true") => archived,
            _ => !archived,
        }
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Update {
    title: Option<String>,
    archived: Option<bool>,
    /// C-04b archive cleanup of an owned worktree; omitted means `auto`.
    worktree: Option<crate::worktree_cleanup::Cleanup>,
    /// Fingerprint from `GET /worktree` that the human confirmed for dirty removal.
    confirm_dirty: Option<String>,
    /// IDs of sessions sharing the worktree that the human confirmed no longer use it.
    #[serde(default)]
    confirm_unused: Vec<String>,
}
impl Update {
    /// MCP archive exposes only the default safe cleanup policy.
    pub fn archive() -> Self {
        Self {
            title: None,
            archived: Some(true),
            worktree: None,
            confirm_dirty: None,
            confirm_unused: Vec::new(),
        }
    }
}
pub async fn update(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<Update>,
) -> ApiResult {
    let _run = app.run_lock.lock().await;
    let s = session(&app, &id)?;
    let title = req.title.map(|s| s.trim().to_owned());
    if title
        .as_ref()
        .is_some_and(|s| s.is_empty() || s.chars().count() > 80 || s.chars().any(char::is_control))
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Use a title of 1–80 characters without control characters",
        ));
    }
    if req.archived != Some(true)
        && (req.worktree.is_some() || req.confirm_dirty.is_some() || !req.confirm_unused.is_empty())
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "worktree, confirmDirty and confirmUnused only apply when archiving",
        ));
    }
    if req.archived == Some(true) {
        crate::communication::not_slotted(&app, &s, "Archiving")?;
    }
    let partner = if req.archived.is_some() {
        s.data
            .lock()
            .unwrap()
            .pair
            .as_ref()
            .and_then(|p| session(&app, &p.partner_id).ok())
    } else {
        None
    };
    if req.archived == Some(true)
        && let Some(p) = partner.as_ref()
    {
        crate::communication::not_slotted(&app, p, "Archiving")?;
    }
    let was_archived = s.data.lock().unwrap().lifecycle.archived;
    let partner_was_archived = partner
        .as_ref()
        .is_some_and(|p| p.data.lock().unwrap().lifecycle.archived);
    let mut cleanup = None;
    if req.archived == Some(true) && (!was_archived || (partner.is_some() && !partner_was_archived))
    {
        if !was_archived {
            between_turns(&s)?;
        }
        if let Some(p) = partner.as_ref()
            && !partner_was_archived
        {
            between_turns(p)?;
        }
        let owner = std::iter::once(&s)
            .chain(partner.as_ref())
            .find(|sess| sess.data.lock().unwrap().worktree.is_some())
            .cloned();
        if let Some(owner) = owner
            && !owner.data.lock().unwrap().lifecycle.archived
        {
            cleanup = Some(
                crate::worktree_cleanup::cleanup(
                    &app,
                    &owner,
                    req.worktree.unwrap_or_default(),
                    req.confirm_dirty.as_deref(),
                    &req.confirm_unused,
                )
                .await?,
            );
        }
    }
    let mut restored = None;
    if req.archived == Some(false) && (was_archived || partner_was_archived) {
        // A failed or occupied restore leaves both paired sessions archived.
        let owner = std::iter::once(&s)
            .chain(partner.as_ref())
            .find(|sess| sess.data.lock().unwrap().worktree.is_some())
            .cloned();
        if let Some(owner) = owner
            && owner.data.lock().unwrap().lifecycle.archived
        {
            restored = crate::worktree_cleanup::restore(&app, &owner).await?;
        }
    }
    let Json(mut meta) = apply(&app, &s, title, req.archived).await?;
    if let Some(archived) = req.archived
        && let Some(p) = partner.as_ref()
        && ((archived && !partner_was_archived) || (!archived && partner_was_archived))
    {
        let _ = apply(&app, p, None, Some(archived)).await?;
    }
    if let Some(outcome) = cleanup {
        meta["worktreeCleanup"] = outcome;
    }
    if let Some(outcome) = restored {
        meta["worktreeRestore"] = outcome;
    }
    Ok(Json(meta))
}
/// Archiving stops the harness, so it never cuts a turn short.
pub fn between_turns(s: &Session) -> Result<(), (StatusCode, String)> {
    let data = s.data.lock().unwrap();
    if data.turn_active || matches!(data.status.as_str(), "running" | "waiting" | "cancelling") {
        return Err(fail(
            StatusCode::CONFLICT,
            format!(
                "\"{}\" is in a turn; wait for it to finish, or stop it, before archiving",
                data.lifecycle.title.as_deref().unwrap_or(&s.title)
            ),
        ));
    }
    Ok(())
}
/// Stops the harness and keeps it stopped until a deliberate resume. Callers hold the run lock.
pub async fn release(app: &App, s: &Session) -> Result<(), (StatusCode, String)> {
    let stopped = {
        let data = s.data.lock().unwrap();
        data.status == "suspended" && data.lifecycle.suspended
    };
    if s.commands.lock().unwrap().is_some() || !stopped {
        let restart = crate::service_restart::stop_requester(app, &s.id).err();
        let _ = suspend_locked(s).await?;
        if let Some(error) = restart {
            return Err(error);
        }
    }
    Ok(())
}
/// Server start: sessions archived before archive stopped harnesses get the same state.
pub fn settle_archived(data: &mut crate::SessionData) {
    if data.lifecycle.archived && !data.lifecycle.suspended {
        data.lifecycle.suspended = true;
        data.lifecycle.asleep = false;
        data.continuation.stop("Session archived");
    }
}
/// Commits title/archive metadata; callers hold the run lock.
pub async fn apply(
    app: &App,
    s: &Session,
    title: Option<String>,
    archived: Option<bool>,
) -> ApiResult {
    if archived == Some(true) {
        // Archived sessions are inactive: drop pending wakes; the authorization stays for unarchive.
        crate::inbox_delivery::stop(s, "Recipient archived")?;
    }
    commit(s, title, archived)?;
    if archived == Some(true) {
        release(app, s).await?;
        let _ = crate::terminal::archive(s).await?;
    }
    let meta = s.meta();
    s.emit("session_updated", meta.clone());
    Ok(Json(meta))
}
/// Commit before publishing: failed metadata changes are never acknowledged.
pub fn commit(
    s: &Session,
    title: Option<String>,
    archived: Option<bool>,
) -> Result<(), (StatusCode, String)> {
    let mut data = s.data.lock().unwrap();
    let mut next = data.clone();
    if let Some(title) = title {
        next.lifecycle.title = Some(title);
    }
    if let Some(archived) = archived {
        next.lifecycle.archived = archived;
    }
    s.store
        .lock()
        .unwrap()
        .save_state(&s.id, &next)
        .map_err(|_| {
            fail(
                StatusCode::INSUFFICIENT_STORAGE,
                "Could not save lifecycle metadata",
            )
        })?;
    *data = next;
    Ok(())
}
pub async fn stop_worker(s: &Session) {
    s.mcp_upstreams.revoke();
    let worker = s.worker.lock().unwrap().take();
    let commands = s.commands.lock().unwrap().take();
    if let Some(mut worker) = worker {
        let supports_close =
            s.data.lock().unwrap().agent_capabilities["sessionCapabilities"]["close"].is_object();
        if !worker.is_finished() && supports_close {
            s.clear_approvals();
            let (reply, result) = tokio::sync::oneshot::channel();
            let sent = commands.as_ref().is_some_and(|tx| {
                tx.try_send(crate::session_runtime::Command::Close(reply))
                    .is_ok()
            });
            let outcome = if sent {
                match tokio::time::timeout(std::time::Duration::from_secs(6), result).await {
                    Ok(Ok(Ok(()))) => "closed",
                    Ok(Ok(Err(_))) => "failed",
                    Ok(Err(_)) => "disconnected",
                    Err(_) => "timeout",
                }
            } else {
                "unavailable"
            };
            s.emit("provider_close", json!({"outcome":outcome}));
            if outcome == "closed"
                && tokio::time::timeout(std::time::Duration::from_secs(1), &mut worker)
                    .await
                    .is_ok()
            {
                return;
            }
        }
        worker.abort();
        // Join before acknowledging shutdown: the old runtime must never
        // publish a late ready/idle or rewrite provider history after delete.
        let _ = worker.await;
    }
}
pub async fn suspend_locked(s: &Session) -> ApiResult {
    // Queued wakes are held, not dropped, and resume with the session.
    let inbox_error = crate::inbox_delivery::interrupt_inflight(s, "Explicit suspend").err();
    {
        let mut data = s.data.lock().unwrap();
        data.lifecycle.suspended = true;
        data.lifecycle.asleep = false;
        data.continuation.stop("Explicit suspend");
        data.queued_prompt = None;
        data.input_queue
            .block("Explicit suspend; inspect, then resume.");
    }
    s.emit("continuation", json!({"decision":"Explicit suspend"}));
    stop_worker(s).await;
    s.clear_approvals();
    if s.data.lock().unwrap().turn_active {
        s.emit("interrupted", json!({"message":"Harness suspended explicitly during this turn. Inspect the last tool result before resuming; no input was replayed."}));
    }
    s.status("suspended");
    if s.data.lock().unwrap().storage_error.is_some() {
        return Err(fail(
            StatusCode::INSUFFICIENT_STORAGE,
            "Harness suspended, but saving failed; inspect server storage",
        ));
    }
    if let Some(error) = inbox_error {
        return Err(error);
    }
    Ok(Json(s.meta()))
}
pub async fn suspend(State(app): State<App>, Path(id): Path<String>) -> ApiResult {
    let _run = app.run_lock.lock().await;
    let s = session(&app, &id)?;
    let restart_error = crate::service_restart::stop_requester(&app, &id).err();
    let result = suspend_locked(&s).await;
    if let Some(error) = restart_error {
        return Err(error);
    }
    result
}
