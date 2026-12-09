//! Read-only comparisons with verified commit IDs and literal pathspecs.
use crate::{Error, fail, git as git_context, paths::canonicalize};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path as FsPath, PathBuf},
};
const LIST_LIMIT: u64 = 128 * 1024;
const NUMSTAT_LIMIT: u64 = 256 * 1024;
const PATCH_LIMIT: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
struct FileStat {
    added: u64,
    removed: u64,
    binary: bool,
}

#[derive(Deserialize, Serialize, Default)]
pub struct Request {
    #[serde(default)]
    pub mode: String,
    pub base: Option<String>,
    pub commit: Option<String>,
    pub file: Option<String>,
}

async fn run(cwd: &FsPath, root: &FsPath, args: &[&str], limit: u64) -> Result<String, String> {
    let result = git_context::git_bounded_raw(cwd, root, args, limit)
        .await
        .map_err(str::to_owned)?;
    if result.0 {
        Ok(result.1)
    } else {
        Err("Git comparison unavailable; check the revision and repository".into())
    }
}
fn valid_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.starts_with('-')
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
}
async fn resolve(cwd: &FsPath, root: &FsPath, value: &str) -> Result<String, String> {
    if !valid_ref(value) {
        return Err(
            "Revision must be 1–256 characters, without whitespace or a leading option".into(),
        );
    }
    run(
        cwd,
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{value}^{{commit}}"),
        ],
        1024,
    )
    .await
    .map(|value| value.trim_end().to_owned())
}
async fn resolve_head_or_empty(
    cwd: &FsPath,
    root: &FsPath,
) -> Result<(Option<String>, bool), String> {
    if let Ok(head) = resolve(cwd, root, "HEAD").await {
        return Ok((Some(head), false));
    }
    // Allow an unborn branch (HEAD points to a branch ref without commits) while rejecting broken HEAD.
    let head_ref = git_context::git_bounded_raw(
        cwd,
        root,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        1024,
    )
    .await
    .map_err(str::to_owned)?;
    let sym = git_context::git_bounded_raw(cwd, root, &["symbolic-ref", "--quiet", "HEAD"], 1024)
        .await
        .map_err(str::to_owned)?;
    if !sym.0 || head_ref.0 {
        return Err("Git comparison unavailable; check the revision and repository".into());
    }
    Ok((None, true))
}
fn paths(value: &str) -> Vec<&str> {
    value.split('\0').filter(|p| !p.is_empty()).collect()
}
type NumstatResult<'a> = (Vec<&'a str>, u64, u64, BTreeMap<&'a str, FileStat>);

fn parse_numstat(value: &str) -> Result<NumstatResult<'_>, String> {
    let mut files = Vec::new();
    let mut total_added: u64 = 0;
    let mut total_removed: u64 = 0;
    let mut by_file: BTreeMap<&str, FileStat> = BTreeMap::new();
    for entry in value.split('\0').filter(|entry| !entry.is_empty()) {
        let mut parts = entry.splitn(3, '\t');
        let (Some(added_raw), Some(removed_raw), Some(path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Err("Git comparison unavailable; unexpected diff stats output".into());
        };
        if path.is_empty() {
            return Err("Git comparison unavailable; unexpected diff stats output".into());
        }
        let stat = if added_raw == "-" || removed_raw == "-" {
            FileStat {
                added: 0,
                removed: 0,
                binary: true,
            }
        } else {
            let added = added_raw.parse::<u64>().map_err(|_| {
                "Git comparison unavailable; unexpected diff stats output".to_owned()
            })?;
            let removed = removed_raw.parse::<u64>().map_err(|_| {
                "Git comparison unavailable; unexpected diff stats output".to_owned()
            })?;
            total_added = total_added.saturating_add(added);
            total_removed = total_removed.saturating_add(removed);
            FileStat {
                added,
                removed,
                binary: false,
            }
        };
        files.push(path);
        let slot = by_file.entry(path).or_default();
        slot.added = slot.added.saturating_add(stat.added);
        slot.removed = slot.removed.saturating_add(stat.removed);
        slot.binary |= stat.binary;
    }
    Ok((files, total_added, total_removed, by_file))
}
async fn auxiliary(cwd: &FsPath, root: &FsPath, args: &[&str]) -> Value {
    match run(cwd, root, args, LIST_LIMIT).await {
        Ok(value) => {
            let files = paths(&value);
            json!({"files":files.iter().take(2000).collect::<Vec<_>>(), "unavailable":if files.len()>2000 { Some("Only the first 2000 paths are shown") } else { None }})
        }
        Err(message) => json!({"files":[],"unavailable":message}),
    }
}
async fn working_changes(cwd: &FsPath, root: &FsPath, staged: bool) -> Value {
    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--ignore-submodules=all",
        "--numstat",
        "-z",
    ];
    if staged {
        args.push("--cached");
    }
    args.push("--");
    let result = run(cwd, root, &args, NUMSTAT_LIMIT).await;
    match result
        .as_deref()
        .map_err(Clone::clone)
        .and_then(parse_numstat)
    {
        Ok((files, added, removed, stats)) => json!({
            "files":files.iter().take(2000).collect::<Vec<_>>(),
            "stats":{"added":added,"removed":removed,"files":stats},
            "unavailable":if files.len()>2000 { Some("Only the first 2000 paths are shown") } else { None },
        }),
        Err(message) => json!({"files":[],"unavailable":message}),
    }
}

pub async fn compare(cwd: &FsPath, root: &FsPath, req: &Request) -> Result<Value, String> {
    let mode = if req.mode.is_empty() {
        "unstaged"
    } else {
        &req.mode
    };
    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--ignore-submodules=all",
    ];
    let mut from = None;
    let mut to = None;
    let mut rev_from = None;
    let mut rev_to = None;
    let mut merge_base = None;
    let mut resolved_base = None;
    let mut root_commit = false;
    let mut commit_title = None;
    match mode {
        "unstaged" => {}
        "staged" => {
            args.push("--cached");
            let (head, unborn) = resolve_head_or_empty(cwd, root).await?;
            from = head;
            root_commit = unborn;
        }
        "combined" => {
            let (head, unborn) = resolve_head_or_empty(cwd, root).await?;
            let base_tree = match head {
                Some(id) => id,
                None => run(cwd, root, &["hash-object", "-t", "tree", "--stdin"], 1024)
                    .await?
                    .trim_end()
                    .to_owned(),
            };
            root_commit = unborn;
            from = Some(base_tree.clone());
            rev_from = Some(base_tree);
        }
        "branch" => {
            let base = resolve(cwd, root, req.base.as_deref().unwrap_or("main")).await?;
            let head = resolve(cwd, root, "HEAD").await?;
            let common = run(cwd, root, &["merge-base", &base, &head], 1024)
                .await?
                .trim_end()
                .to_owned();
            resolved_base = Some(base);
            merge_base = Some(common.clone());
            from = Some(common.clone());
            to = Some(head.clone());
            rev_from = Some(common);
            rev_to = Some(head);
        }
        "commit" => {
            let commit = resolve(cwd, root, req.commit.as_deref().unwrap_or("HEAD")).await?;
            commit_title = run(
                cwd,
                root,
                &["show", "-s", "--format=%s", &commit, "--"],
                LIST_LIMIT,
            )
            .await
            .ok()
            .map(|value| value.trim_end().to_owned());
            // A merge commit is compared to its first parent; an initial commit to the empty tree.
            let parents = run(
                cwd,
                root,
                &["rev-list", "--parents", "--max-count=1", &commit, "--"],
                LIST_LIMIT,
            )
            .await?;
            from = parents.split_whitespace().nth(1).map(str::to_owned);
            root_commit = from.is_none();
            to = Some(commit.clone());
            rev_from = from.clone();
            rev_to = Some(commit);
        }
        _ => return Err("Unknown diff mode".into()),
    }
    if root_commit && mode == "commit" {
        args = vec![
            "diff-tree",
            "--root",
            "--no-commit-id",
            "-r",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=all",
        ];
    }
    if let Some(value) = &rev_from {
        args.push(value);
    }
    if let Some(value) = &rev_to {
        args.push(value);
    }
    let mut list_args = args.clone();
    list_args.extend(["--numstat", "-z", "--"]);
    let list = run(cwd, root, &list_args, NUMSTAT_LIMIT).await?;
    let (files, total_added, total_removed, file_stats) = parse_numstat(&list)?;
    if files.len() > 2000 {
        return Err("Comparison exceeds the 2000-file inspection limit".into());
    }
    let mut patch = None;
    let mut patch_unavailable = None;
    if let Some(file) = &req.file {
        if !files.contains(&file.as_str()) {
            return Err("Selected file is not in this comparison; refresh the file list".into());
        }
        let mut patch_args = args.clone();
        patch_args.extend(["--patch", "--unified=3", "--", file]);
        // Literal pathspec prevents special file names from widening a selected file request.
        patch_args.insert(0, "--literal-pathspecs");
        match run(cwd, root, &patch_args, PATCH_LIMIT).await {
            Ok(value) => patch = Some(value),
            Err(message) => patch_unavailable = Some(message),
        }
    }
    let unstaged = working_changes(cwd, root, false).await;
    let staged = working_changes(cwd, root, true).await;
    let untracked = auxiliary(
        cwd,
        root,
        &["ls-files", "--others", "--exclude-standard", "-z", "--"],
    )
    .await;
    let refs = run(
        cwd,
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads",
            "refs/remotes",
        ],
        LIST_LIMIT,
    )
    .await;
    let recent = run(
        cwd,
        root,
        &["log", "--max-count=10", "--format=%H%x00%s", "HEAD", "--"],
        LIST_LIMIT,
    )
    .await
    .unwrap_or_default();
    let commits: Vec<Value> = recent
        .lines()
        .filter_map(|line| {
            let (id, title) = line.split_once('\0')?;
            Some(json!({"id":id,"title":title}))
        })
        .collect();
    let handling = match mode {
        "unstaged" => {
            "Unstaged compares the index to the worktree. Staged and untracked files are listed separately and excluded. Renames appear as deletion/addition. Submodule contents are excluded."
        }
        "staged" => {
            "Staged compares HEAD (or the empty tree before the first commit) to the index. Unstaged and untracked files are listed separately and excluded. Renames appear as deletion/addition. Submodule contents are excluded."
        }
        "combined" => {
            "Combined compares HEAD (or the empty tree before the first commit) to the worktree, including both staged and unstaged changes. Untracked files are listed separately and excluded. Renames appear as deletion/addition. Submodule contents are excluded."
        }
        _ => {
            "Branch and commit views compare committed trees. Staged, unstaged and untracked files are excluded. Renames appear as deletion/addition. Submodule contents are excluded."
        }
    };
    Ok(
        json!({"mode":mode,"base":req.base,"from":from,"to":to,"mergeBase":merge_base,"resolvedBase":resolved_base,
        "commitTitle":commit_title,"commits":commits,"rootCommit":root_commit,"files":files,"stats":{"added":total_added,"removed":total_removed,"files":file_stats},
        "file":req.file,"patch":patch,"patchUnavailable":patch_unavailable,
        "patchLimitBytes":PATCH_LIMIT,"unstaged":unstaged,"staged":staged,"untracked":untracked,
        "bases":refs.unwrap_or_default().lines().take(500).collect::<Vec<_>>(),
        "handling":handling}),
    )
}

fn containing_root<'a>(roots: &'a [PathBuf], path: &FsPath) -> Option<&'a PathBuf> {
    roots
        .iter()
        .filter(|r| path.starts_with(r))
        .min_by_key(|r| r.components().count())
}

async fn canonicalize_async(path: PathBuf) -> Result<PathBuf, std::io::Error> {
    tokio::task::spawn_blocking(move || canonicalize(&path))
        .await
        .map_err(|_| std::io::Error::other("Path canonicalization failed"))?
}

/// Runs repository context inspection and diff comparison for `saved_cwd`
/// on the host that owns the filesystem, enforcing `roots` containment.
pub async fn session_diff(
    roots: &[PathBuf],
    saved_cwd: &FsPath,
    req: &Request,
) -> Result<Value, Error> {
    let canonical_cwd = canonicalize_async(saved_cwd.to_path_buf()).await.ok();
    let path = canonical_cwd.as_deref().unwrap_or(saved_cwd);
    let root = containing_root(roots, path).ok_or_else(|| {
        fail(
            StatusCode::FORBIDDEN,
            "Project must be inside an allowed root directory",
        )
    })?;
    let context = git_context::inspect(saved_cwd, root).await;
    if context["status"] != "git" {
        return Ok(json!({
            "context": context,
            "unavailable": "Diff requires an available Git worktree",
        }));
    }
    let cwd = canonical_cwd
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "Session directory is unavailable"))?;
    let root = containing_root(roots, &cwd).ok_or_else(|| {
        fail(
            StatusCode::FORBIDDEN,
            "Session directory is outside allowed roots",
        )
    })?;
    let worktree_raw = context["worktreeRoot"]
        .as_str()
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "Worktree is unavailable"))?;
    let worktree = canonicalize_async(PathBuf::from(worktree_raw))
        .await
        .map_err(|_| fail(StatusCode::BAD_REQUEST, "Worktree is unavailable"))?;
    if !worktree.starts_with(root) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "Git worktree is outside allowed roots",
        ));
    }
    // Run from the worktree root so nested sessions see the entire worktree.
    let mut value = compare(&worktree, root, req)
        .await
        .map_err(|message| fail(StatusCode::BAD_REQUEST, message))?;
    value["context"] = context;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refs_reject_options_and_controls() {
        for value in ["", "--output=/tmp/file", "main\nHEAD", "a b", "\0"] {
            assert!(!valid_ref(value));
        }
        for value in ["HEAD", "origin/main", "HEAD~2", "feature/diff"] {
            assert!(valid_ref(value));
        }
    }

    #[test]
    fn parses_numstat_with_special_paths_binaries_and_duplicates() {
        let input = "12\t3\tsrc/app.rs\0-\t-\tassets/logo.png\x000\t0\tempty.txt\x004\t1\tline\nbreak.txt\x001\t2\twith\ttab.txt\x000\t0\tconflict.txt\x005\t0\tconflict.txt\0";
        let (files, added, removed, by_file) = parse_numstat(input).unwrap();
        assert_eq!(
            files,
            vec![
                "src/app.rs",
                "assets/logo.png",
                "empty.txt",
                "line\nbreak.txt",
                "with\ttab.txt",
                "conflict.txt",
                "conflict.txt",
            ]
        );
        assert_eq!(added, 22);
        assert_eq!(removed, 6);
        assert_eq!(
            by_file["src/app.rs"],
            FileStat {
                added: 12,
                removed: 3,
                binary: false
            }
        );
        assert_eq!(
            by_file["assets/logo.png"],
            FileStat {
                added: 0,
                removed: 0,
                binary: true
            }
        );
        assert_eq!(
            by_file["empty.txt"],
            FileStat {
                added: 0,
                removed: 0,
                binary: false
            }
        );
        assert_eq!(
            by_file["line\nbreak.txt"],
            FileStat {
                added: 4,
                removed: 1,
                binary: false
            }
        );
        assert_eq!(
            by_file["with\ttab.txt"],
            FileStat {
                added: 1,
                removed: 2,
                binary: false
            }
        );
        assert_eq!(
            by_file["conflict.txt"],
            FileStat {
                added: 5,
                removed: 0,
                binary: false
            }
        );
        assert_eq!(parse_numstat("").unwrap(), (vec![], 0, 0, BTreeMap::new()));
        assert!(parse_numstat("bad\tentry\0").is_err());
        assert!(parse_numstat("1\t2\t\0").is_err());
        assert!(parse_numstat("abc\t2\tfile.txt\0").is_err());
    }
}
