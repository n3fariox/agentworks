//! Filesystem policy, Git worktree discovery, and preparation.
use crate::{Error, cleanup::Owned, fail};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    path::{Component, Path as FsPath, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    #[default]
    Directory,
    NewWorktree,
    ExistingWorktree,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Policy {
    pub default_mode: Mode,
    pub require_worktree: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Workspace {
    pub mode: Mode,
    pub branch: Option<String>,
    pub base_ref: Option<String>,
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequest>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PullRequest {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub number: u64,
    pub head_sha: String,
}
fn bad(message: impl Into<String>) -> Error {
    fail(StatusCode::BAD_REQUEST, message)
}
fn conflict(message: impl Into<String>) -> Error {
    fail(StatusCode::CONFLICT, message)
}

/// Filesystem policy shared by the server and the remote worker.
pub trait Context: Sync {
    fn git_settings(&self) -> crate::config::Settings {
        crate::config::Settings::default()
    }
    fn cow_disabled(&self) -> bool {
        false
    }
    fn roots(&self) -> Vec<PathBuf>;
    fn checked(&self, path: &str) -> Result<PathBuf, Error>;
    /// Reserve a creation durably before any filesystem mutation.
    fn arm(&self, key: Option<&str>) -> Result<(), Error>;
    /// Remove host-specific secrets before reporting Git diagnostics.
    fn safe_error(&self, message: &str) -> String;
}
pub fn allowed(app: &(impl Context + ?Sized), path: &FsPath) -> Result<PathBuf, Error> {
    app.roots()
        .into_iter()
        .filter(|r| path.starts_with(r))
        .min_by_key(|r| r.components().count())
        .ok_or_else(|| {
            fail(
                StatusCode::FORBIDDEN,
                "Git workspace must be inside an allowed root directory",
            )
        })
}
pub(crate) async fn git(
    app: &(impl Context + ?Sized),
    cwd: &FsPath,
    args: &[&str],
) -> Result<String, Error> {
    git_limit(app, cwd, args, 256 * 1024).await
}
pub(crate) async fn git_limit(
    app: &(impl Context + ?Sized),
    cwd: &FsPath,
    args: &[&str],
    limit: u64,
) -> Result<String, Error> {
    git_within(app, cwd, args, limit, Duration::from_secs(10)).await
}
/// How long a step that writes a checkout may take; large repositories need
/// well over the usual Git deadline.
pub(crate) const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(600);
/// Runs a Git command that writes a checkout, under `CHECKOUT_TIMEOUT`.
pub(crate) async fn git_checkout(
    app: &(impl Context + ?Sized),
    cwd: &FsPath,
    args: &[&str],
) -> Result<String, Error> {
    git_within(app, cwd, args, 256 * 1024, CHECKOUT_TIMEOUT).await
}
/// Checks Git's branch namespace before reserving a session. A branch conflicts
/// if it already exists, is an existing branch's parent, or has existing child
/// refs below it.
async fn branch_ref_conflicts(
    app: &(impl Context + ?Sized),
    repo: &FsPath,
    branch: &str,
) -> Result<bool, Error> {
    let requested = format!("refs/heads/{branch}");
    let refs = git(
        app,
        repo,
        &["for-each-ref", "--format=%(refname)", &requested],
    )
    .await?;
    if refs.lines().any(|name| {
        name == requested
            || name
                .strip_prefix(&requested)
                .is_some_and(|rest| rest.starts_with('/'))
    }) {
        return Ok(true);
    }

    let mut ancestor = requested.as_str();
    while let Some((parent, _)) = ancestor.rsplit_once('/') {
        if parent == "refs/heads" {
            break;
        }
        let refs = git(app, repo, &["for-each-ref", "--format=%(refname)", parent]).await?;
        if refs.lines().any(|name| name == parent) {
            return Ok(true);
        }
        ancestor = parent;
    }
    Ok(false)
}
async fn git_within(
    app: &(impl Context + ?Sized),
    cwd: &FsPath,
    args: &[&str],
    limit: u64,
    timeout: Duration,
) -> Result<String, Error> {
    let root = allowed(app, cwd)?;
    let (ok, out, err, _) =
        tokio::time::timeout(timeout, crate::git::git_bounded(cwd, &root, args, limit))
            .await
            .map_err(|_| {
                conflict(
                    "Git operation timed out; inspect retained branch and files before retrying",
                )
            })?
            .map_err(conflict)?;
    if !ok {
        return Err(bad(format!(
            "Git operation failed: {}",
            app.safe_error(&err).chars().take(2000).collect::<String>()
        )));
    }
    Ok(out)
}
pub(crate) struct Repository {
    pub top: PathBuf,
    /// Main checkout root; new worktrees live beside each other under it even
    /// when created from a linked worktree.
    pub main_top: PathBuf,
    pub common: PathBuf,
    pub linked: bool,
}
pub(crate) async fn repository(
    app: &(impl Context + ?Sized),
    cwd: &FsPath,
) -> Result<Repository, Error> {
    let top = git(app, cwd, &["rev-parse", "--show-toplevel"]).await?;
    let top = app.checked(&top)?;
    let dir = git(app, cwd, &["rev-parse", "--absolute-git-dir"]).await?;
    let common = git(
        app,
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    let dir = crate::paths::canonicalize(dir).map_err(|_| bad("Git directory is unavailable"))?;
    let common = crate::paths::canonicalize(common)
        .map_err(|_| bad("Git common directory is unavailable"))?;
    allowed(app, &dir)?;
    allowed(app, &common)?;
    let main_top = common
        .file_name()
        .filter(|name| *name == ".git")
        .and(common.parent())
        .filter(|parent| allowed(app, parent).is_ok())
        .map_or_else(|| top.clone(), FsPath::to_path_buf);
    Ok(Repository {
        top,
        main_top,
        linked: dir != common,
        common,
    })
}

pub async fn list_in(
    app: &(impl Context + ?Sized),
    cwd: &FsPath,
) -> Result<serde_json::Value, Error> {
    let cache_root = repository(app, cwd).await?.common.join("agentworks-cow");
    let output = git(app, cwd, &["worktree", "list", "--porcelain", "-z"]).await?;
    let mut worktrees = Vec::new();
    for (index, record) in output.split("\0\0").filter(|r| !r.is_empty()).enumerate() {
        let mut path = None;
        let mut branch = None;
        let mut commit = None;
        let mut locked = false;
        let mut prunable = false;
        for field in record.split('\0') {
            if let Some(v) = field.strip_prefix("worktree ") {
                path = Some(v);
            }
            if let Some(v) = field.strip_prefix("branch ") {
                branch = Some(v.strip_prefix("refs/heads/").unwrap_or(v));
            }
            if let Some(v) = field.strip_prefix("HEAD ") {
                commit = Some(v);
            }
            locked |= field == "locked" || field.starts_with("locked ");
            prunable |= field == "prunable" || field.starts_with("prunable ");
        }
        if let Some(path) = path {
            if FsPath::new(path).starts_with(&cache_root) {
                continue;
            }
            // Missing/prunable paths cannot be safely canonicalized and are omitted.
            if let Ok(path) = app.checked(path) {
                worktrees.push(json!({"path":path,"branch":branch,"commit":commit,"isMain":index==0,"locked":locked,"prunable":prunable}));
            }
        }
    }
    Ok(json!({"worktrees":worktrees}))
}

// Resolve an absent destination through existing ancestors. Reject traversal and symlinks;
// never reuse even an empty existing destination. OS-user filesystem races remain possible.
pub(crate) fn destination(app: &(impl Context + ?Sized), path: &FsPath) -> Result<PathBuf, Error> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(bad(
            "Worktree destination must be an absolute path without traversal",
        ));
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(fail(
                    StatusCode::FORBIDDEN,
                    "Worktree destination must not traverse symlinks",
                ));
            }
            Ok(_) if current == path => {
                return Err(conflict(
                    "Worktree destination already exists; choose a new path",
                ));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(bad("Worktree destination parent is not a directory"));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(bad("Worktree destination is unavailable")),
        }
    }
    allowed(app, path)?;
    Ok(path.to_owned())
}

pub async fn prepare_in(
    app: &(impl Context + ?Sized),
    workspace: Option<&Workspace>,
    policy: Policy,
    external: bool,
    source: PathBuf,
    creation_key: Option<&str>,
) -> Result<(PathBuf, Option<Owned>), Error> {
    prepare_with(
        app,
        workspace,
        policy,
        external,
        source,
        creation_key,
        false,
    )
    .await
}
/// Like `prepare_in`, but a new worktree is only validated and its destination
/// reserved: the returned ownership is `pending` until `populate_owned` fills it.
pub async fn reserve_in(
    app: &(impl Context + ?Sized),
    workspace: Option<&Workspace>,
    policy: Policy,
    external: bool,
    source: PathBuf,
    creation_key: Option<&str>,
) -> Result<(PathBuf, Option<Owned>), Error> {
    prepare_with(app, workspace, policy, external, source, creation_key, true).await
}
async fn prepare_with(
    app: &(impl Context + ?Sized),
    workspace: Option<&Workspace>,
    policy: Policy,
    external: bool,
    source: PathBuf,
    creation_key: Option<&str>,
    defer: bool,
) -> Result<(PathBuf, Option<Owned>), Error> {
    // Histories are loaded in their actual supplied provider cwd, never in a new worktree.
    let mode = if external {
        Mode::Directory
    } else {
        workspace.map(|w| w.mode).unwrap_or(policy.default_mode)
    };
    if mode != Mode::NewWorktree
        && workspace
            .is_some_and(|w| w.branch.is_some() || w.base_ref.is_some() || w.pull_request.is_some())
    {
        return Err(bad("branch and baseRef only apply to newWorktree"));
    }
    if mode == Mode::Directory && workspace.is_some_and(|w| w.path.is_some()) {
        return Err(bad("path only applies to worktree modes"));
    }
    let mut owned = None;
    let cwd = match mode {
        Mode::Directory => source,
        Mode::ExistingWorktree => {
            let repo = repository(app, &source).await?;
            if !repo.linked {
                return Err(bad(
                    "Choose an existing linked Git worktree; the main checkout is not isolated",
                ));
            }
            if let Some(path) = workspace.and_then(|w| w.path.as_deref()) {
                let selected = app.checked(path)?;
                if !source.starts_with(&selected)
                    || repository(app, &selected).await?.top != repo.top
                {
                    return Err(bad(
                        "Existing worktree path must contain cwd in the same worktree",
                    ));
                }
            }
            source
        }
        Mode::NewWorktree => {
            let repo = repository(app, &source).await?;
            let config = crate::config::parse(&crate::config::read(app, &repo.main_top)?)?;
            let settings = app.git_settings().resolve(&config);
            let unique = format!("session-{}", uuid::Uuid::new_v4());
            let branch = workspace
                .and_then(|w| w.branch.clone())
                .unwrap_or_else(|| format!("agentworks/{unique}"));
            if branch.is_empty()
                || branch.len() > 256
                || branch.starts_with('-')
                || branch.chars().any(char::is_control)
            {
                return Err(bad("Invalid worktree branch name"));
            }
            // check-ref-format (without --branch) never expands @{-1} into an existing branch.
            git(
                app,
                &repo.top,
                &["check-ref-format", &format!("refs/heads/{branch}")],
            )
            .await?;
            if branch_ref_conflicts(app, &repo.top, &branch).await? {
                return Err(bad(
                    "Branch already exists or conflicts with an existing branch",
                ));
            }
            let base = workspace
                .and_then(|w| w.base_ref.as_deref())
                .unwrap_or("HEAD");
            if base.is_empty()
                || base.len() > 256
                || base.starts_with('-')
                || base.chars().any(char::is_control)
            {
                return Err(bad("Invalid worktree base ref"));
            }
            if let Some(pr) = workspace.and_then(|w| w.pull_request.as_ref()) {
                if pr.number == 0
                    || pr.number > i32::MAX as u64
                    || !matches!(pr.head_sha.len(), 40 | 64)
                    || !pr.head_sha.bytes().all(|b| b.is_ascii_hexdigit())
                    || base != pr.head_sha
                {
                    return Err(bad(
                        "Invalid PR checkout or base ref; refresh the GitHub view",
                    ));
                }
                let info = crate::git::inspect(&repo.top, &allowed(app, &repo.top)?).await;
                let origin = info["origin"].as_str().and_then(|origin| {
                    let (host, path) = if let Some(rest) = origin
                        .strip_prefix("https://")
                        .or_else(|| origin.strip_prefix("ssh://"))
                    {
                        rest.split_once('/')
                    } else {
                        origin.split_once(':')
                    }?;
                    Some(
                        format!(
                            "{}/{}",
                            host.rsplit('@').next()?,
                            path.trim_end_matches('/')
                                .strip_suffix(".git")
                                .unwrap_or(path.trim_end_matches('/'))
                        )
                        .to_ascii_lowercase(),
                    )
                });
                if origin.as_deref()
                    != Some(
                        format!("{}/{}/{}", pr.host, pr.owner, pr.repo)
                            .to_ascii_lowercase()
                            .as_str(),
                    )
                {
                    return Err(bad(
                        "Choose a project/source directory whose origin matches this PR repository",
                    ));
                }
                if let Some(path) = workspace.and_then(|w| w.path.as_ref()) {
                    destination(app, &PathBuf::from(path))?;
                }
                if git(
                    app,
                    &repo.top,
                    &["cat-file", "-e", &format!("{}^{{commit}}", pr.head_sha)],
                )
                .await
                .is_err()
                {
                    app.arm(creation_key)?;
                    git(
                        app,
                        &repo.top,
                        &[
                            "fetch",
                            "--no-tags",
                            "--no-recurse-submodules",
                            "--no-write-fetch-head",
                            "origin",
                            &format!("refs/pull/{}/head", pr.number),
                        ],
                    )
                    .await?;
                }
            }
            let commit = git(
                app,
                &repo.top,
                &[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{base}^{{commit}}"),
                ],
            )
            .await?;
            let path = workspace
                .and_then(|w| w.path.as_ref())
                .map(PathBuf::from)
                .unwrap_or_else(|| repo.main_top.join(".worktrees").join(&unique));
            let path = destination(app, &path)?;
            let parent = path
                .parent()
                .ok_or_else(|| bad("Invalid worktree destination"))?;
            app.arm(creation_key)?;
            std::fs::create_dir_all(parent)
                .map_err(|_| bad("Could not create worktree parent directory"))?;
            // Recheck ancestors immediately before Git mutation, and canonical roots after it.
            destination(app, &path)?;
            let path_str = path
                .to_str()
                .ok_or_else(|| bad("Worktree path must be UTF-8"))?;
            // Exclusively reserve an absent destination; Git may fill only this new empty
            // directory, never an empty directory created earlier by somebody else.
            std::fs::create_dir(&path).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    conflict("Worktree destination already exists; choose a new path")
                } else {
                    bad("Could not reserve worktree destination directory")
                }
            })?;
            let cwd = app.checked(path_str)?;
            // Only checkouts created here are owned; selected/directory worktrees never are.
            let mut created = Owned {
                path: cwd.clone(),
                branch,
                common_dir: repo.common.clone(),
                main_top: repo.main_top.clone(),
                base_commit: commit,
                removed: None,
                hooks: (settings.run_hooks
                    && (!config.hooks.enter.is_empty() || !config.hooks.exit.is_empty()))
                .then_some(crate::hooks::State {
                    definitions: config.hooks,
                    ..Default::default()
                }),
                population: None,
                settings: Some(settings),
                pending: Some(repo.top.clone()),
            };
            if !defer {
                populate_owned(app, &mut created).await?;
            }
            owned = Some(created);
            cwd
        }
    };
    // A reserved checkout is linked once populated; until then Git would find the main one.
    let reserved = owned.as_ref().is_some_and(|o| o.pending.is_some());
    if policy.require_worktree && !reserved && !repository(app, &cwd).await?.linked {
        return Err(bad(
            "Project policy requires the final cwd to be a linked Git worktree",
        ));
    }
    // Includes directory mode and imports: all launches recheck effective roots at execution.
    let cwd = app.checked(
        cwd.to_str()
            .ok_or_else(|| bad("Working directory must be UTF-8"))?,
    )?;
    Ok((cwd, owned))
}

/// Fills a checkout reserved by `reserve_in`, then records how it was populated.
/// A failure leaves the destination and any branch in place for inspection.
/// Safe to call again after a failure or restart: it proceeds only while the
/// destination is still empty and the branch does not exist, so Git had
/// changed nothing; otherwise it refuses and names what is left.
pub async fn populate_owned(app: &(impl Context + ?Sized), owned: &mut Owned) -> Result<(), Error> {
    let Some(top) = owned.pending.clone() else {
        return Ok(());
    };
    let top = app.checked(
        top.to_str()
            .ok_or_else(|| bad("Repository path must be UTF-8"))?,
    )?;
    let repo = Repository {
        top,
        main_top: owned.main_top.clone(),
        common: owned.common_dir.clone(),
        linked: false,
    };
    allowed(app, &repo.common)?;
    let left = |what: &str| {
        conflict(format!(
            "Worktree creation stopped partway: {what}. {} and branch {} were left as they are; remove them, or delete this session and start a new one",
            crate::paths::display(&owned.path),
            owned.branch
        ))
    };
    // Git may fill only the empty directory reserved for this session.
    let untouched = std::fs::symlink_metadata(&owned.path)
        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        && std::fs::read_dir(&owned.path).is_ok_and(|mut entries| entries.next().is_none());
    if !untouched {
        return Err(left("the reserved directory is no longer empty"));
    }
    if branch_ref_conflicts(app, &repo.top, &owned.branch).await? {
        return Err(left(
            "its branch already exists or conflicts with another branch",
        ));
    }
    let settings = owned.settings.clone().unwrap_or_default();
    let population = populate(app, &repo, &owned.path, &owned.base_commit, &owned.branch, true, &settings).await
        .map_err(|(code, message)| (code, format!("{message}. Destination {} and any branch/files are retained; Resume session retries only if Git changed neither", crate::paths::display(&owned.path))))?;
    let path = owned
        .path
        .to_str()
        .ok_or_else(|| bad("Worktree path must be UTF-8"))?;
    owned.path = app.checked(path)?;
    owned.population = Some(population);
    owned.pending = None;
    Ok(())
}

pub(crate) async fn populate(
    app: &(impl Context + ?Sized),
    repo: &Repository,
    path: &FsPath,
    commit: &str,
    branch: &str,
    new: bool,
    settings: &crate::config::Settings,
) -> Result<String, Error> {
    match crate::cow::populate(app, repo, path, commit, branch, new, settings).await? {
        None => Ok("cow".into()),
        Some(reason) => {
            let text = path
                .to_str()
                .ok_or_else(|| bad("Worktree path must be UTF-8"))?;
            let mut args = vec!["worktree", "add"];
            if new {
                args.extend(["--no-track", "-b", branch]);
            }
            args.extend(["--", text, if new { commit } else { branch }]);
            git_checkout(app, &repo.top, &args).await?;
            Ok(
                match init_submodules(app, repo, path, settings.local_submodules).await {
                    Ok(()) => reason,
                    Err((_, message)) => format!(
                        "{reason}; submodules not initialized: {}",
                        message.chars().take(300).collect::<String>()
                    ),
                },
            )
        }
    }
}

/// Git leaves submodules empty in a new worktree. The checkout already exists by
/// now and cannot be recreated by a retry, so callers report a failed clone
/// (network, credentials) instead of losing the session to it.
async fn init_submodules(
    app: &(impl Context + ?Sized),
    repo: &Repository,
    path: &FsPath,
    local: bool,
) -> Result<(), Error> {
    if !path.join(".gitmodules").is_file() {
        return Ok(());
    }
    if local {
        clone_local_submodules(app, repo, path).await?;
    }
    // Fetches only what the local copies lacked, and initializes nested submodules.
    git_checkout(app, path, &["submodule", "update", "--init", "--recursive"])
        .await
        .map(drop)
}

/// Clones each top-level submodule from the main checkout's copy instead of its
/// remote. The URL override applies to this one command, so shared config keeps
/// the real URL; `origin` is pointed back at it before anything else fetches.
/// A copy without the recorded commit is fetched normally afterwards.
async fn clone_local_submodules(
    app: &(impl Context + ?Sized),
    repo: &Repository,
    path: &FsPath,
) -> Result<(), Error> {
    let modules = repo.common.join("modules");
    // Exits 1 when no submodule has a path, which leaves nothing to do here.
    let Ok(listing) = git(
        app,
        path,
        &[
            "config",
            "--file",
            ".gitmodules",
            "-z",
            "--get-regexp",
            r"^submodule\..*\.path$",
        ],
    )
    .await
    else {
        return Ok(());
    };
    for entry in listing.split('\0').filter(|e| !e.is_empty()) {
        let Some((key, subpath)) = entry.split_once('\n') else {
            continue;
        };
        let Some(name) = key
            .strip_prefix("submodule.")
            .and_then(|k| k.strip_suffix(".path"))
        else {
            continue;
        };
        let source = modules.join(name);
        // The main checkout never initialized it, or the name escapes its modules directory.
        let Ok(url) = git(
            app,
            path,
            &["config", "--get", &format!("submodule.{name}.url")],
        )
        .await
        else {
            continue;
        };
        if !source.is_dir()
            || !source.starts_with(&modules)
            || !FsPath::new(name)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            || allowed(app, &source).is_err()
        {
            continue;
        }
        let Some(source) = source.to_str() else {
            continue;
        };
        let checkout = path.join(subpath);
        if checkout.join(".git").exists() {
            continue;
        }
        // A failure here is retried from the real remote by the caller.
        let _ = git_checkout(
            app,
            path,
            &[
                "-c",
                "protocol.file.allow=always",
                "-c",
                &format!("submodule.{name}.url={source}"),
                "submodule",
                "update",
                "--init",
                "--",
                subpath,
            ],
        )
        .await;
        if checkout.join(".git").exists() {
            git(app, &checkout, &["remote", "set-url", "origin", &url])
                .await
                .map_err(|(code, message)| {
                    (
                        code,
                        format!(
                            "{subpath} was cloned from the main checkout but its origin still points there: {message}"
                        ),
                    )
                })?;
        }
    }
    Ok(())
}

pub async fn configuration_in(
    app: &(impl Context + ?Sized),
    cwd: &FsPath,
    text: Option<&str>,
    fingerprint: Option<&str>,
) -> Result<serde_json::Value, Error> {
    let repo = repository(app, cwd).await?;
    if let Some(text) = text {
        crate::config::write(
            app,
            &repo.main_top,
            text,
            fingerprint.ok_or_else(|| bad("Supply the configuration fingerprint before saving"))?,
        )?;
    }
    let text = crate::config::read(app, &repo.main_top)?;
    let config = crate::config::parse(&text)?;
    Ok(
        json!({"repository":repo.main_top,"path":repo.main_top.join(crate::config::CONFIG_PATH),"fingerprint":crate::sha256::hex(text.as_bytes()),"text":text,"git":config,"effective":app.git_settings().resolve(&config)}),
    )
}
