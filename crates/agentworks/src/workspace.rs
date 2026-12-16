use crate::{ApiResult, App, FileQuery, checked_cwd, effective_roots, fail, hosts};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::Response,
};
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncReadExt as _;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterLocation {
    #[serde(default)]
    host_id: Option<String>,
    cwd: String,
    project_id: Option<String>,
}
pub async fn register_location(
    State(app): State<App>,
    Json(req): Json<RegisterLocation>,
) -> ApiResult {
    if let Some(id) = req.project_id.as_deref()
        && !app.catalog.lock().unwrap().contains(id)
    {
        return Err(fail(StatusCode::BAD_REQUEST, "Project not found"));
    }
    let host_id = req.host_id.as_deref().unwrap_or("local");
    let cwd = if host_id == "local" {
        checked_cwd(&app, &req.cwd)?
    } else {
        hosts::remote_directory(&app, host_id, &req.cwd).await?
    };
    let mut catalog = app.catalog.lock().unwrap();
    if req
        .project_id
        .as_deref()
        .is_some_and(|id| !catalog.contains(id))
    {
        return Err(fail(StatusCode::BAD_REQUEST, "Project not found"));
    }
    let location = catalog.location_on(host_id, &cwd).map_err(|_| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save directory",
        )
    })?;
    if let Some(id) = req.project_id {
        catalog.attach_location(&id, &location.id).map_err(|_| {
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save project directory",
            )
        })?;
    }
    Ok(Json(json!(location)))
}
fn location(app: &App, id: &str) -> Result<crate::catalog::Location, (StatusCode, String)> {
    app.catalog
        .lock()
        .unwrap()
        .data
        .locations
        .iter()
        .find(|l| l.id == id)
        .cloned()
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "Directory not found"))
}
#[derive(Deserialize)]
pub struct DirectoryQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    hidden: bool,
}
pub async fn list_files(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(req): Query<DirectoryQuery>,
) -> ApiResult {
    let loc = location(&app, &id)?;
    let cwd = loc.path.to_string_lossy().into_owned();
    if loc.host_id != "local" {
        return hosts::list_files(&app, &loc.host_id, &cwd, &req.path, req.hidden).await;
    }
    checked_cwd(&app, &cwd)?;
    let roots = effective_roots(&app);
    tokio::task::spawn_blocking(move || {
        agentworks_workspace::files::list(&roots, &cwd, &req.path, req.hidden)
    })
    .await
    .map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "Directory read failed"))?
    .map(Json)
}
pub async fn read_file(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(req): Query<FileQuery>,
) -> Result<Response, (StatusCode, String)> {
    let loc = location(&app, &id)?;
    let cwd = loc.path.to_string_lossy().into_owned();
    serve_file(&app, &loc.host_id, &cwd, &req.path, req.download, false).await
}

pub async fn serve_file(
    app: &App,
    host_id: &str,
    cwd: &str,
    path: &str,
    download: Option<bool>,
    session_scope: bool,
) -> Result<Response, (StatusCode, String)> {
    if host_id != "local" {
        if download == Some(true) {
            return hosts::download_file(app, host_id, cwd, path, session_scope).await;
        }
        let (mime, bytes) = hosts::read_file(app, host_id, cwd, path, session_scope).await?;
        return Ok(file_response(mime, bytes, download));
    }
    checked_cwd(app, cwd)?;
    let roots = effective_roots(app);
    let cwd = cwd.to_owned();
    let path = path.to_owned();
    if download == Some(true) {
        let dl = tokio::task::spawn_blocking(move || {
            agentworks_workspace::files::open_download(&roots, &cwd, &path, session_scope)
        })
        .await
        .map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "File read failed"))??;
        const STREAM_BUF_BYTES: usize = 64 * 1024;
        struct LocalStream {
            file: tokio::fs::File,
            remaining: u64,
            buf: Vec<u8>,
        }
        let state = LocalStream {
            file: dl.file,
            remaining: dl.size,
            buf: vec![0u8; STREAM_BUF_BYTES],
        };
        let stream = futures::stream::try_unfold(state, |mut state| async move {
            if state.remaining == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            let max_read = state.buf.len().min(state.remaining as usize);
            let n = state.file.read(&mut state.buf[..max_read]).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "File shrunk during download",
                ));
            }
            state.remaining -= n as u64;
            let chunk = Bytes::copy_from_slice(&state.buf[..n]);
            Ok(Some((chunk, state)))
        });
        return Ok(file_stream_response(dl.mime, dl.size, download, stream));
    }
    let data = tokio::task::spawn_blocking(move || {
        if session_scope {
            agentworks_workspace::files::read_in_session(&roots, &cwd, &path)
        } else {
            agentworks_workspace::files::read_in_location(&roots, &cwd, &path)
        }
    })
    .await
    .map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "File read failed"))??;
    Ok(file_response(data.mime, data.bytes, download))
}

fn finish_file_response(
    mime: &'static str,
    size: Option<u64>,
    download: Option<bool>,
    mut response: Response,
) -> Response {
    let attachment =
        download == Some(true) || matches!(mime, "application/pdf" | "application/octet-stream");
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        if mime == "application/pdf" {
            "application/octet-stream"
        } else {
            mime
        }
        .parse()
        .unwrap(),
    );
    if attachment {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, "attachment".parse().unwrap());
    }
    if let Some(size) = size {
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, size.to_string().parse().unwrap());
    }
    response
}

pub fn file_response(mime: &'static str, bytes: Vec<u8>, download: Option<bool>) -> Response {
    let size = bytes.len() as u64;
    finish_file_response(mime, Some(size), download, Response::new(Body::from(bytes)))
}

pub fn file_stream_response<S>(
    mime: &'static str,
    size: u64,
    download: Option<bool>,
    stream: S,
) -> Response
where
    S: futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    finish_file_response(
        mime,
        Some(size),
        download,
        Response::new(Body::from_stream(stream)),
    )
}
