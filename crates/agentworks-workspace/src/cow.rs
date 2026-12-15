//! Reflink population from a clean, commit-keyed linked checkout.
//! Git owns registration/index/branches; only regular-file data is cloned.
use crate::{
    Error,
    config::{CopyMode, Settings},
    fail,
    worktrees::{self, Context, Repository},
};
use http::StatusCode;
use std::{
    fs,
    path::{Component, Path},
};

fn error(message: impl Into<String>) -> Error {
    fail(StatusCode::CONFLICT, message)
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn is_unsupported_cow_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        matches!(
            err.raw_os_error(),
            Some(libc::EXDEV | libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL)
        )
    }
    #[cfg(target_os = "macos")]
    {
        matches!(
            err.raw_os_error(),
            Some(libc::EXDEV | libc::ENOTSUP | libc::ENOTTY | libc::EINVAL)
        )
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SAME_DEVICE,
            ERROR_NOT_SUPPORTED,
        };
        matches!(
            err.raw_os_error(),
            Some(c) if matches!(
                c as u32,
                ERROR_NOT_SAME_DEVICE
                    | ERROR_INVALID_FUNCTION
                    | ERROR_NOT_SUPPORTED
                    | ERROR_INVALID_PARAMETER
            )
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = err;
        false
    }
}

#[cfg(target_os = "linux")]
fn clone_file(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let source = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)?;
    let target_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let res = (|| {
        if unsafe {
            libc::ioctl(
                target_file.as_raw_fd(),
                0x40049409 as libc::c_ulong,
                source.as_raw_fd(),
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        target_file.set_permissions(source.metadata()?.permissions())?;
        Ok(())
    })();
    if res.is_err() {
        drop(target_file);
        let _ = fs::remove_file(target);
    }
    res
}

#[cfg(target_os = "macos")]
fn clone_file(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    const CLONE_NOOWNERCOPY: u32 = 0x0002;

    let source_file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)?;
    if !source_file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "CoW source must be a regular file",
        ));
    }
    let target_parent = target.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Missing target parent")
    })?;
    let target_name = target.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Missing target filename")
    })?;
    let dst_dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(target_parent)?;
    let dst_name = CString::new(target_name.as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid target filename")
    })?;
    let mut rc = unsafe {
        libc::fclonefileat(
            source_file.as_raw_fd(),
            dst_dir.as_raw_fd(),
            dst_name.as_ptr(),
            0,
        )
    };
    if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
        rc = unsafe {
            libc::fclonefileat(
                source_file.as_raw_fd(),
                dst_dir.as_raw_fd(),
                dst_name.as_ptr(),
                CLONE_NOOWNERCOPY,
            )
        };
    }
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
mod win_refs {
    use std::fs::{self, File};
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use std::path::Path;
    use windows_sys::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE, FILE_FLAG_OPEN_REPARSE_POINT,
        },
        System::{
            IO::DeviceIoControl,
            Ioctl::{
                DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                FSCTL_GET_INTEGRITY_INFORMATION, FSCTL_GET_INTEGRITY_INFORMATION_BUFFER,
                FSCTL_SET_INTEGRITY_INFORMATION, FSCTL_SET_INTEGRITY_INFORMATION_BUFFER,
                FSCTL_SET_SPARSE,
            },
        },
    };

    fn fsctl_in<T>(handle: HANDLE, code: u32, input: &T) -> std::io::Result<()> {
        let mut bytes_returned = 0u32;
        if unsafe {
            DeviceIoControl(
                handle,
                code,
                (input as *const T).cast(),
                std::mem::size_of::<T>() as u32,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn fsctl_out<T: Default>(handle: HANDLE, code: u32) -> std::io::Result<T> {
        let mut out = T::default();
        let mut bytes_returned = 0u32;
        if unsafe {
            DeviceIoControl(
                handle,
                code,
                std::ptr::null(),
                0,
                (&mut out as *mut T).cast(),
                std::mem::size_of::<T>() as u32,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(out)
    }

    fn fsctl_empty(handle: HANDLE, code: u32) -> std::io::Result<()> {
        let mut bytes_returned = 0u32;
        if unsafe {
            DeviceIoControl(
                handle,
                code,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn clone_extents(
        source: &File,
        target: &File,
        source_meta: &fs::Metadata,
        cluster: u64,
    ) -> std::io::Result<()> {
        let len = source_meta.len();
        if len == 0 {
            return Ok(());
        }
        let source_handle = source.as_raw_handle() as HANDLE;
        let target_handle = target.as_raw_handle() as HANDLE;
        if source_meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0 {
            fsctl_empty(target_handle, FSCTL_SET_SPARSE)?;
        }
        if cluster == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "ReFS reported zero cluster size",
            ));
        }
        let aligned_len = len
            .checked_next_multiple_of(cluster)
            .filter(|&v| i64::try_from(v).is_ok())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "File too large for ReFS extent duplication",
                )
            })?;

        // ReFS requires ByteCount to be cluster-aligned and not extend past the
        // destination EndOfFile, so extend to the cluster boundary first and
        // restore the exact length afterwards.
        target.set_len(aligned_len)?;
        let chunk_limit = (1u64 << 30).max(cluster);
        let mut offset = 0u64;
        while offset < aligned_len {
            let count = (aligned_len - offset).min(chunk_limit);
            let dup = DUPLICATE_EXTENTS_DATA {
                FileHandle: source_handle,
                SourceFileOffset: offset as i64,
                TargetFileOffset: offset as i64,
                ByteCount: count as i64,
            };
            fsctl_in(target_handle, FSCTL_DUPLICATE_EXTENTS_TO_FILE, &dup)?;
            offset += count;
        }
        if aligned_len != len {
            target.set_len(len)?;
        }
        Ok(())
    }

    pub(super) fn clone_file(source: &Path, target: &Path) -> std::io::Result<()> {
        let source_file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(source)?;
        let source_meta = source_file.metadata()?;
        if source_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || !source_meta.is_file()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "CoW source must be a regular file",
            ));
        }
        let target_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(target)?;

        let res = (|| -> std::io::Result<()> {
            let source_handle = source_file.as_raw_handle() as HANDLE;
            let target_handle = target_file.as_raw_handle() as HANDLE;
            // Query integrity on both files first: ReFS supports this even with
            // checksums off and supplies ClusterSizeInBytes, while NTFS/FAT reject it.
            let src_integrity: FSCTL_GET_INTEGRITY_INFORMATION_BUFFER =
                fsctl_out(source_handle, FSCTL_GET_INTEGRITY_INFORMATION)?;
            let dst_integrity: FSCTL_GET_INTEGRITY_INFORMATION_BUFFER =
                fsctl_out(target_handle, FSCTL_GET_INTEGRITY_INFORMATION)?;
            if src_integrity.ChecksumAlgorithm != dst_integrity.ChecksumAlgorithm
                || src_integrity.Flags != dst_integrity.Flags
            {
                let set_integrity = FSCTL_SET_INTEGRITY_INFORMATION_BUFFER {
                    ChecksumAlgorithm: src_integrity.ChecksumAlgorithm,
                    Reserved: 0,
                    Flags: src_integrity.Flags,
                };
                fsctl_in(
                    target_handle,
                    FSCTL_SET_INTEGRITY_INFORMATION,
                    &set_integrity,
                )?;
            }
            clone_extents(
                &source_file,
                &target_file,
                &source_meta,
                u64::from(src_integrity.ClusterSizeInBytes),
            )?;
            target_file.set_permissions(source_meta.permissions())?;
            Ok(())
        })();

        if res.is_err() {
            drop(target_file);
            let _ = fs::remove_file(target);
        }
        res
    }
}

#[cfg(target_os = "windows")]
fn clone_file(source: &Path, target: &Path) -> std::io::Result<()> {
    win_refs::clone_file(source, target)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn clone_file(source: &Path, target: &Path) -> std::io::Result<()> {
    let _ = (source, target);
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Reflink backend requires Linux, macOS, or Windows",
    ))
}

fn copy_symlink(
    source: &Path,
    target: &Path,
    source_meta: &fs::Metadata,
    kind: &str,
) -> Result<(), Error> {
    let link =
        fs::read_link(source).map_err(|_| error(format!("Could not read {kind} symlink")))?;
    #[cfg(unix)]
    {
        let _ = source_meta;
        std::os::unix::fs::symlink(link, target)
            .map_err(|_| error(format!("Could not copy {kind} symlink")))
    }
    #[cfg(windows)]
    {
        use std::io::Write;
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::{
            Foundation::ERROR_PRIVILEGE_NOT_HELD, Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY,
        };
        let is_dir = (source_meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0;
        let res = if is_dir {
            std::os::windows::fs::symlink_dir(&link, target)
        } else {
            std::os::windows::fs::symlink_file(&link, target)
        };
        match res {
            Ok(()) => Ok(()),
            Err(e) if e.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32) => {
                // Match Git's `core.symlinks=false` fallback when symlink creation
                // privileges are unavailable: write the target path as a plain file.
                let text = link.to_string_lossy().replace('\\', "/");
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(target)
                    .map_err(|_| error(format!("Could not copy {kind} symlink")))?;
                file.write_all(text.as_bytes())
                    .map_err(|_| error(format!("Could not copy {kind} symlink")))
            }
            Err(_) => Err(error(format!("Could not copy {kind} symlink"))),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (link, target, source_meta);
        Err(error(format!(
            "Copied symlinks are unsupported on this platform ({kind})"
        )))
    }
}

fn checked_directory(path: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() && !is_symlink_or_reparse(&m) => Ok(()),
        Ok(_) => Err(error(
            "CoW cache must not traverse symlinks or non-directories",
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path).map_err(|_| error("Could not create CoW cache directory"))
        }
        Err(_) => Err(error("CoW cache is unavailable")),
    }
}
fn unsupported(settings: &Settings, reason: &str) -> Result<Option<String>, Error> {
    if settings.copy == CopyMode::RequireCow {
        Err(error(format!("CoW required: {reason}")))
    } else {
        Ok(Some(format!("plain: {reason}")))
    }
}

/// Returns a plain-checkout reason before destination mutation, or None after CoW population.
pub async fn populate(
    app: &(impl Context + ?Sized),
    repo: &Repository,
    path: &Path,
    commit: &str,
    branch: &str,
    new: bool,
    settings: &Settings,
) -> Result<Option<String>, Error> {
    if settings.copy == CopyMode::Plain {
        return Ok(Some("plain".into()));
    }
    if app.cow_disabled()
        || crate::config::cow_disabled_value(
            std::env::var(crate::config::DISABLE_COW_ENV)
                .ok()
                .as_deref(),
        )
    {
        return Ok(Some(format!(
            "plain: disabled by {}",
            crate::config::DISABLE_COW_ENV
        )));
    }
    // Avoid checkout formats whose per-worktree metadata requires additional handling.
    for key in [
        "core.sparseCheckout",
        "core.splitIndex",
        "extensions.worktreeConfig",
    ] {
        let root = worktrees::allowed(app, &repo.top)?;
        let (_, out, _, _) =
            crate::git::git_bounded(&repo.top, &root, &["config", "--bool", "--get", key], 4096)
                .await
                .map_err(error)?;
        if out == "true" {
            return unsupported(
                settings,
                "repository uses sparse, split-index, or worktree-specific configuration",
            );
        }
    }
    let tree =
        worktrees::git_limit(app, &repo.top, &["ls-tree", "-r", commit], 16 * 1024 * 1024).await?;
    if tree.lines().any(|l| l.starts_with("160000 ")) {
        return unsupported(settings, "repository contains submodules");
    }
    let cache = repo.common.join("agentworks-cow");
    checked_directory(&cache)?;
    let lock_path = cache.join("lock");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let lock = options
        .open(&lock_path)
        .map_err(|_| error("Could not open CoW cache lock"))?;
    let lock_meta =
        fs::symlink_metadata(&lock_path).map_err(|_| error("Could not open CoW cache lock"))?;
    if is_symlink_or_reparse(&lock_meta) || !lock_meta.is_file() {
        return Err(error("CoW cache lock must be a regular file"));
    }
    lock.try_lock()
        .map_err(|_| error("CoW cache is busy; retry shortly"))?;
    // Probe the actual cache/destination pair; filesystem names alone are insufficient.
    let probe = cache.join(format!("probe-{}", uuid::Uuid::new_v4()));
    let clone = path
        .parent()
        .unwrap()
        .join(format!(".cow-probe-{}", uuid::Uuid::new_v4()));
    fs::write(&probe, b"agentworks reflink probe")
        .map_err(|_| error("Could not create CoW probe"))?;
    let result = clone_file(&probe, &clone);
    let _ = fs::remove_file(&probe);
    let _ = fs::remove_file(&clone);
    if let Err(e) = result {
        if is_unsupported_cow_error(&e) {
            return unsupported(
                settings,
                "source and destination do not support reflinks together",
            );
        }
        return Err(error(
            "CoW probe failed; check permissions and available space",
        ));
    }
    // v1 templates were checked out without global LFS filters and may contain
    // clean pointer files. Retain them, but never seed new checkouts from them.
    let templates = cache.join("v2");
    checked_directory(&templates)?;
    let template = templates.join(commit);
    let template_text = template
        .to_str()
        .ok_or_else(|| error("CoW template path must be UTF-8"))?;
    if fs::symlink_metadata(&template).is_ok_and(|m| is_symlink_or_reparse(&m) || !m.is_dir()) {
        return Err(error("CoW template must be a directory without symlinks"));
    }
    if !template.exists() {
        worktrees::git_checkout(
            app,
            &repo.top,
            &["worktree", "add", "--detach", "--", template_text, commit],
        )
        .await?;
    }
    // A tampered/partial cache is never force-reset or reused.
    if worktrees::git(app, &template, &["rev-parse", "HEAD"]).await? != commit
        || !worktrees::git(
            app,
            &template,
            &["status", "--porcelain", "--untracked-files=all"],
        )
        .await?
        .is_empty()
    {
        return Err(error(
            "CoW template is not clean at the requested commit; inspect the repository's agentworks-cow cache",
        ));
    }
    let path_text = path
        .to_str()
        .ok_or_else(|| error("Worktree path must be UTF-8"))?;
    let mut args = vec!["worktree", "add", "--no-checkout"];
    if new {
        args.extend(["--no-track", "-b", branch]);
    }
    args.extend(["--", path_text, if new { commit } else { branch }]);
    worktrees::git(app, &repo.top, &args).await?;
    let files = worktrees::git_limit(app, &template, &["ls-files", "-z"], 16 * 1024 * 1024).await?;
    for name in files.split('\0').filter(|s| !s.is_empty()) {
        let relative = Path::new(name);
        if !relative
            .components()
            .all(|c| matches!(c, Component::Normal(v) if !v.eq_ignore_ascii_case(".git")))
        {
            return Err(error("Invalid tracked path in CoW template"));
        }
        let source = template.join(relative);
        let target = path.join(relative);
        parents(path, relative)?;
        let meta =
            fs::symlink_metadata(&source).map_err(|_| error("CoW template file is unavailable"))?;
        if meta.file_type().is_symlink() {
            copy_symlink(&source, &target, &meta, "tracked")?;
        } else if meta.is_file() && !is_symlink_or_reparse(&meta) {
            clone_file(&source, &target).map_err(|_| {
                error("Could not reflink tracked file; branch and partial checkout retained")
            })?;
        } else {
            return Err(error("Unsupported tracked file in CoW template"));
        }
        tokio::task::yield_now().await;
    }
    let template_git = worktrees::git(app, &template, &["rev-parse", "--absolute-git-dir"]).await?;
    let target_git = worktrees::git(app, path, &["rev-parse", "--absolute-git-dir"]).await?;
    fs::copy(
        Path::new(&template_git).join("index"),
        Path::new(&target_git).join("index"),
    )
    .map_err(|_| error("Could not initialize CoW worktree index"))?;
    worktrees::git_checkout(app, path, &["update-index", "--really-refresh"]).await?;
    worktrees::git_checkout(app, path, &["reset", "--hard", "--quiet", commit]).await?;
    for name in &settings.share {
        copy_cache(app, &repo.top, path, Path::new(name)).await?;
    }
    Ok(None)
}
fn parents(root: &Path, relative: &Path) -> Result<(), Error> {
    let mut at = root.to_path_buf();
    if let Some(parent) = relative.parent() {
        for part in parent.components() {
            at.push(part);
            checked_directory(&at)?;
        }
    }
    Ok(())
}
async fn copy_cache(
    app: &(impl Context + ?Sized),
    source: &Path,
    target: &Path,
    name: &Path,
) -> Result<(), Error> {
    if !crate::config::relative(name.to_str().unwrap_or_default()) {
        return Err(error("Invalid cache share directory"));
    }
    // Only ignored, untracked directories may be supplied as build caches.
    if !source.join(name).exists() {
        return Ok(());
    }
    if !worktrees::git(app, source, &["ls-files", "--", name.to_str().unwrap()])
        .await?
        .is_empty()
    {
        return Err(error("Shared build directory contains tracked files"));
    }
    worktrees::git(app, source, &["check-ignore", "--", name.to_str().unwrap()]).await?;
    if target.join(name).exists() {
        return Err(error(
            "Shared build directory collides with checkout contents",
        ));
    }
    let mut at = source.to_path_buf();
    for component in name.components() {
        at.push(component);
        let meta = fs::symlink_metadata(&at)
            .map_err(|_| error("Shared build directory is unavailable"))?;
        if !meta.is_dir() || is_symlink_or_reparse(&meta) {
            return Err(error("Shared build directory must not traverse symlinks"));
        }
    }
    let mut pending = vec![name.to_path_buf()];
    while let Some(relative) = pending.pop() {
        let src = source.join(&relative);
        let dst = target.join(&relative);
        let meta = fs::symlink_metadata(&src)
            .map_err(|_| error("Shared build cache changed while copying"))?;
        parents(target, &relative)?;
        if meta.is_dir() && !is_symlink_or_reparse(&meta) {
            checked_directory(&dst)?;
            for entry in
                fs::read_dir(&src).map_err(|_| error("Could not read shared build cache"))?
            {
                let entry = entry.map_err(|_| error("Could not read shared build cache entry"))?;
                pending.push(relative.join(entry.file_name()));
            }
        } else if meta.is_file() && !is_symlink_or_reparse(&meta) {
            clone_file(&src, &dst)
                .map_err(|_| error("Could not reflink build cache; partial checkout retained"))?;
        } else if meta.file_type().is_symlink() {
            copy_symlink(&src, &dst, &meta, "build cache")?;
        } else {
            return Err(error("Shared build cache contains a special file"));
        }
        tokio::task::yield_now().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_cow_errors_are_recognized_per_platform() {
        assert!(is_unsupported_cow_error(&std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported"
        )));
        assert!(!is_unsupported_cow_error(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied"
        )));

        #[cfg(target_os = "linux")]
        for code in [libc::EXDEV, libc::EOPNOTSUPP, libc::ENOTTY, libc::EINVAL] {
            assert!(is_unsupported_cow_error(
                &std::io::Error::from_raw_os_error(code)
            ));
        }

        #[cfg(target_os = "macos")]
        for code in [libc::EXDEV, libc::ENOTSUP, libc::ENOTTY, libc::EINVAL] {
            assert!(is_unsupported_cow_error(
                &std::io::Error::from_raw_os_error(code)
            ));
        }

        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::Foundation::{
                ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER,
                ERROR_NOT_SAME_DEVICE, ERROR_NOT_SUPPORTED,
            };
            for code in [
                ERROR_NOT_SAME_DEVICE,
                ERROR_INVALID_FUNCTION,
                ERROR_NOT_SUPPORTED,
                ERROR_INVALID_PARAMETER,
            ] {
                assert!(is_unsupported_cow_error(
                    &std::io::Error::from_raw_os_error(code as i32)
                ));
            }
            assert!(!is_unsupported_cow_error(
                &std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)
            ));
        }
    }

    #[test]
    fn checked_directory_rejects_files_and_symlinks() {
        let root = std::env::temp_dir().join(format!("cow-unit-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let file = root.join("file");
        fs::write(&file, b"x").unwrap();
        assert!(checked_directory(&file).is_err());

        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            assert!(checked_directory(&link).is_err());
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn copy_symlink_preserves_targets_without_following() {
        let root = std::env::temp_dir().join(format!("cow-sym-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let src = root.join("src-link");
        let dst = root.join("dst-link");
        std::os::unix::fs::symlink("missing-target", &src).unwrap();
        let meta = fs::symlink_metadata(&src).unwrap();
        copy_symlink(&src, &dst, &meta, "tracked").unwrap();
        assert!(fs::symlink_metadata(&dst).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&dst).unwrap(), Path::new("missing-target"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn disable_cow_env_values_match_expected_flags() {
        use crate::config::cow_disabled_value;
        for truthy in ["1", "true", "TRUE", " True "] {
            assert!(cow_disabled_value(Some(truthy)), "{truthy}");
        }
        for falsy in [None, Some(""), Some("0"), Some("false"), Some("no")] {
            assert!(!cow_disabled_value(falsy), "{falsy:?}");
        }
    }
}
