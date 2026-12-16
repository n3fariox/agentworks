//! Directory listing and bounded file reading inside allowed workspace roots.
//!
//! Shared by the server (local host) and the remote worker. Every path is
//! canonicalized on the host that owns the filesystem and checked against the
//! configured roots before listing or reading.
use crate::{
    Error,
    directories::canonical_roots,
    fail,
    paths::{canonicalize, display},
};
use http::StatusCode;
use serde_json::{Value, json};
use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

/// Maximum directory entries scanned per listing.
pub const SCAN_LIMIT: usize = 5000;
/// Maximum file size served for inline preview (10 MiB).
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum chunk size for streamed file downloads (1 MiB).
pub const DOWNLOAD_CHUNK_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub struct FileData {
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
pub struct DownloadFile {
    pub file: tokio::fs::File,
    pub mime: &'static str,
    pub size: u64,
}

#[derive(Debug)]
pub struct FileChunk {
    pub mime: &'static str,
    pub total_size: u64,
    pub bytes: Vec<u8>,
}

fn resolve_base(roots: &[PathBuf], cwd: &str) -> Result<(PathBuf, Vec<PathBuf>), Error> {
    let canonical_roots = canonical_roots(roots);
    let base = canonicalize(cwd).map_err(|_| {
        fail(
            StatusCode::BAD_REQUEST,
            "Choose an existing project directory",
        )
    })?;
    if !base.is_dir() {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Choose an existing project directory",
        ));
    }
    if !canonical_roots.iter().any(|r| base.starts_with(r)) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "Project must be inside an allowed root directory",
        ));
    }
    Ok((base, canonical_roots))
}

fn resolve_inside(root: &Path, path: &str, outside_message: &str) -> Result<PathBuf, Error> {
    let requested = PathBuf::from(path);
    let joined = if requested.is_absolute() {
        requested
    } else {
        root.join(requested)
    };
    let canonical = canonicalize(joined)
        .map_err(|_| fail(StatusCode::NOT_FOUND, "File or directory not found"))?;
    if !canonical.starts_with(root) {
        return Err(fail(StatusCode::FORBIDDEN, outside_message));
    }
    Ok(canonical)
}

/// Lists one directory inside `cwd` (which itself must lie inside `roots`).
/// Symlinks resolving outside `cwd` are returned with `kind: "blocked"`.
pub fn list(roots: &[PathBuf], cwd: &str, path: &str, hidden: bool) -> Result<Value, Error> {
    let (root, _) = resolve_base(roots, cwd)?;
    let dir = resolve_inside(&root, path, "Path is outside this project directory")?;
    let reader = std::fs::read_dir(&dir)
        .map_err(|_| fail(StatusCode::BAD_REQUEST, "Directory cannot be read"))?;
    let mut entries = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    for entry in reader {
        scanned += 1;
        if scanned > SCAN_LIMIT {
            truncated = true;
            break;
        }
        let entry =
            entry.map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "Directory read failed"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !hidden && name.starts_with('.') {
            continue;
        }
        let canonical = canonicalize(entry.path()).ok();
        let blocked = canonical.as_ref().is_none_or(|p| !p.starts_with(&root));
        let meta = if blocked {
            None
        } else {
            std::fs::metadata(entry.path()).ok()
        };
        let kind = match meta.as_ref() {
            Some(m) if m.is_dir() => "directory",
            Some(m) if m.is_file() => "file",
            _ => "blocked",
        };
        let rel = entry
            .path()
            .strip_prefix(&root)
            .map(display)
            .unwrap_or_default();
        entries.push(json!({
            "name": name,
            "path": rel,
            "kind": kind,
            "size": meta.filter(|m| m.is_file()).map(|m| m.len()),
        }));
    }
    entries.sort_by(|a, b| {
        let ad = a["kind"] == "directory";
        let bd = b["kind"] == "directory";
        bd.cmp(&ad).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
                .cmp(&b["name"].as_str().unwrap_or_default().to_lowercase())
        })
    });
    let rel_dir = dir.strip_prefix(&root).map(display).unwrap_or_default();
    Ok(json!({
        "path": rel_dir,
        "root": display(&root),
        "entries": entries,
        "truncated": truncated,
    }))
}

fn mime_for_extension(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        "pdf" => Some("application/pdf"),
        _ => None,
    }
}

fn is_utf8_prefix(bytes: &[u8]) -> bool {
    !bytes.contains(&0)
        && match std::str::from_utf8(bytes) {
            Ok(_) => true,
            Err(err) => err.error_len().is_none(),
        }
}

fn mime_for_sample(path: &Path, sample: &[u8], full_file: bool) -> &'static str {
    if let Some(mime) = mime_for_extension(path) {
        return mime;
    }
    let is_text = if full_file {
        !sample.contains(&0) && std::str::from_utf8(sample).is_ok()
    } else {
        is_utf8_prefix(sample)
    };
    if is_text {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn resolve_for_scope(
    roots: &[PathBuf],
    cwd: &str,
    path: &str,
    session_scope: bool,
) -> Result<PathBuf, Error> {
    if !session_scope {
        let (root, _) = resolve_base(roots, cwd)?;
        return resolve_inside(&root, path, "Path is outside this project directory");
    }
    let (base, canonical_roots) = resolve_base(roots, cwd)?;
    let joined = base.join(PathBuf::from(path));
    let resolved = canonicalize(joined)
        .map_err(|_| fail(StatusCode::NOT_FOUND, "File or directory not found"))?;
    if !canonical_roots.iter().any(|r| resolved.starts_with(r)) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "Path is outside allowed workspace roots",
        ));
    }
    Ok(resolved)
}

fn open_regular_file(path: &Path) -> Result<(std::fs::File, u64), Error> {
    let meta =
        std::fs::metadata(path).map_err(|_| fail(StatusCode::NOT_FOUND, "File unavailable"))?;
    if !meta.is_file() {
        return Err(fail(StatusCode::BAD_REQUEST, "Not a regular file"));
    }
    let file = std::fs::File::open(path)
        .map_err(|_| fail(StatusCode::NOT_FOUND, "File cannot be read"))?;
    let file_meta = file
        .metadata()
        .map_err(|_| fail(StatusCode::NOT_FOUND, "File cannot be read"))?;
    if !file_meta.is_file() {
        return Err(fail(StatusCode::BAD_REQUEST, "Not a regular file"));
    }
    Ok((file, file_meta.len()))
}

fn read_bytes(path: &Path) -> Result<FileData, Error> {
    let (file, size) = open_regular_file(path)?;
    if size > MAX_FILE_BYTES {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Preview limit: 10 MB. Use Download for larger files.",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| fail(StatusCode::NOT_FOUND, "File cannot be read"))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "File grew beyond the 10 MB preview limit",
        ));
    }
    let mime = mime_for_sample(path, &bytes, true);
    Ok(FileData { mime, bytes })
}

/// Reads a file strictly inside `cwd` (location-scoped preview).
pub fn read_in_location(roots: &[PathBuf], cwd: &str, path: &str) -> Result<FileData, Error> {
    let resolved = resolve_for_scope(roots, cwd, path, false)?;
    read_bytes(&resolved)
}

/// Reads a file referenced by a session inside `cwd`: relative paths resolve from
/// `cwd`, and canonical targets must remain inside one of `roots`.
pub fn read_in_session(roots: &[PathBuf], cwd: &str, path: &str) -> Result<FileData, Error> {
    let resolved = resolve_for_scope(roots, cwd, path, true)?;
    read_bytes(&resolved)
}

/// Opens a file of any size for streamed download within the location or session scope.
pub fn open_download(
    roots: &[PathBuf],
    cwd: &str,
    path: &str,
    session_scope: bool,
) -> Result<DownloadFile, Error> {
    let resolved = resolve_for_scope(roots, cwd, path, session_scope)?;
    let (mut file, size) = open_regular_file(&resolved)?;
    let mime = if let Some(mime) = mime_for_extension(&resolved) {
        mime
    } else {
        let mut sample = Vec::new();
        (&mut file)
            .take(8192)
            .read_to_end(&mut sample)
            .map_err(|_| fail(StatusCode::NOT_FOUND, "File cannot be read"))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|_| fail(StatusCode::NOT_FOUND, "File cannot be read"))?;
        mime_for_sample(&resolved, &sample, sample.len() as u64 == size)
    };
    Ok(DownloadFile {
        file: tokio::fs::File::from_std(file),
        mime,
        size,
    })
}

/// Reads a bounded chunk from a file of any size for streamed remote downloads.
pub fn read_chunk(
    roots: &[PathBuf],
    cwd: &str,
    path: &str,
    session_scope: bool,
    offset: u64,
    length: usize,
) -> Result<FileChunk, Error> {
    let length = length.clamp(1, DOWNLOAD_CHUNK_BYTES);
    let resolved = resolve_for_scope(roots, cwd, path, session_scope)?;
    let (mut file, total_size) = open_regular_file(&resolved)?;
    if offset >= total_size {
        let mime = mime_for_extension(&resolved).unwrap_or("application/octet-stream");
        return Ok(FileChunk {
            mime,
            total_size,
            bytes: Vec::new(),
        });
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| fail(StatusCode::NOT_FOUND, "File cannot be read"))?;
    let mut bytes = Vec::with_capacity(length.min((total_size - offset) as usize));
    file.take(length as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| fail(StatusCode::NOT_FOUND, "File cannot be read"))?;
    let mime = if offset == 0 {
        let probe = &bytes[..bytes.len().min(8192)];
        mime_for_sample(&resolved, probe, bytes.len() as u64 == total_size)
    } else {
        mime_for_extension(&resolved).unwrap_or("application/octet-stream")
    };
    Ok(FileChunk {
        mime,
        total_size,
        bytes,
    })
}

/// Restricts MIME types received from a worker to the safe preview/download set.
pub fn safe_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "image/png",
        "image/jpeg" => "image/jpeg",
        "image/gif" => "image/gif",
        "image/webp" => "image/webp",
        "image/svg+xml" => "image/svg+xml",
        "application/pdf" => "application/pdf",
        "text/plain; charset=utf-8" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn temp() -> Temp {
        let dir = std::env::temp_dir().join(format!("agentworks-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Temp(canonicalize(dir).unwrap())
    }

    #[test]
    fn svg_preview_mime_is_preserved_for_local_and_worker_files() {
        let t = temp();
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100000 80000\"/>";
        std::fs::write(t.0.join("diagram.SVG"), svg).unwrap();
        let data =
            read_in_location(std::slice::from_ref(&t.0), &display(&t.0), "diagram.SVG").unwrap();
        assert_eq!(data.mime, "image/svg+xml");
        assert_eq!(data.bytes, svg);
        assert_eq!(safe_mime(data.mime), "image/svg+xml");
        assert_eq!(safe_mime("text/html"), "application/octet-stream");
    }

    #[test]
    fn lists_and_reads_within_location_and_blocks_escapes() {
        let t = temp();
        let root = t.0.join("root");
        let work = root.join("app");
        let sibling = root.join("other");
        let outside = t.0.join("outside");
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(work.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(work.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(work.join("doc.pdf"), "%PDF-1.4").unwrap();
        std::fs::write(sibling.join("shared.txt"), "shared").unwrap();
        std::fs::write(outside.join("secret.txt"), "nope").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret.txt"), work.join("escape")).unwrap();

        let roots = vec![root.clone()];
        let work_str = display(&work);

        let listed = list(&roots, &work_str, "", false).unwrap();
        let names: Vec<&str> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"src"));
        assert!(names.contains(&"doc.pdf"));
        assert!(!names.contains(&".env"));
        #[cfg(unix)]
        assert_eq!(
            listed["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["name"] == "escape")
                .unwrap()["kind"],
            "blocked"
        );

        let hidden = list(&roots, &work_str, "", true).unwrap();
        assert!(
            hidden["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["name"] == ".env")
        );

        let rs = read_in_location(&roots, &work_str, "src/main.rs").unwrap();
        assert_eq!(rs.mime, "text/plain; charset=utf-8");
        assert_eq!(rs.bytes, b"fn main() {}\n");

        let pdf = read_in_location(&roots, &work_str, "doc.pdf").unwrap();
        assert_eq!(pdf.mime, "application/pdf");

        // Location read cannot escape cwd into a sibling folder even inside the same root.
        assert_eq!(
            read_in_location(&roots, &work_str, "../other/shared.txt")
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        // Session read allows another file inside the same root, but blocks outside roots.
        let shared = read_in_session(&roots, &work_str, "../other/shared.txt").unwrap();
        assert_eq!(shared.bytes, b"shared");
        assert_eq!(
            read_in_session(&roots, &work_str, "../../outside/secret.txt")
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        #[cfg(unix)]
        assert_eq!(
            read_in_session(&roots, &work_str, "escape").unwrap_err().0,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn download_and_chunks_stream_beyond_preview_limit() {
        use tokio::io::AsyncReadExt as _;

        let t = temp();
        let root = t.0.join("root");
        let work = root.join("app");
        let sibling = root.join("other");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        let big_len = (MAX_FILE_BYTES as usize) + 128 * 1024;
        let big = vec![b'a'; big_len];
        std::fs::write(work.join("large.txt"), &big).unwrap();
        std::fs::write(sibling.join("shared.bin"), [0u8, 1, 2, 3]).unwrap();

        let roots = vec![root];
        let work_str = display(&work);

        // Inline preview still enforces the 10 MB cap.
        assert_eq!(
            read_in_location(&roots, &work_str, "large.txt")
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );

        // Local download handle reads the entire file from offset 0.
        let mut dl = open_download(&roots, &work_str, "large.txt", false).unwrap();
        assert_eq!(dl.mime, "text/plain; charset=utf-8");
        assert_eq!(dl.size, big_len as u64);
        let mut streamed = Vec::new();
        dl.file.read_to_end(&mut streamed).await.unwrap();
        assert_eq!(streamed, big);

        // Chunked download reassembles files larger than DOWNLOAD_CHUNK_BYTES and MAX_FILE_BYTES.
        let mut reassembled = Vec::new();
        let mut offset = 0u64;
        let mut first_mime = "";
        loop {
            let chunk = read_chunk(
                &roots,
                &work_str,
                "large.txt",
                false,
                offset,
                DOWNLOAD_CHUNK_BYTES,
            )
            .unwrap();
            if offset == 0 {
                first_mime = chunk.mime;
            }
            assert_eq!(chunk.total_size, big_len as u64);
            if chunk.bytes.is_empty() {
                break;
            }
            offset += chunk.bytes.len() as u64;
            reassembled.extend_from_slice(&chunk.bytes);
            if offset >= chunk.total_size {
                break;
            }
        }
        assert_eq!(first_mime, "text/plain; charset=utf-8");
        assert_eq!(reassembled, big);

        // Scope rules still apply to downloads and chunks.
        assert_eq!(
            open_download(&roots, &work_str, "../other/shared.bin", false)
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        let shared = read_chunk(&roots, &work_str, "../other/shared.bin", true, 0, 16).unwrap();
        assert_eq!(shared.mime, "application/octet-stream");
        assert_eq!(shared.bytes, [0u8, 1, 2, 3]);
    }
}
