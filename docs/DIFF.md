# Session diff viewer (D-01)

Open **Diff** in a session's action bar. The Diff tab shows the saved session directory, actual Git worktree, branch and inspected HEAD. Nested session directories inspect the entire worktree. Opening and closing the view preserves the conversation, draft and connection.

- **Current changes** shows separate collapsible **Unstaged** and **Staged** sections in the file sidebar. Select a file in either section to inspect its patch: unstaged compares the index with working files (`git diff`), while staged compares HEAD with the index (`git diff --cached`). A file changed in both places appears in both sections, with separate selection highlights and line statistics. Before the first commit, staged changes compare against the empty tree. Untracked paths are listed in their own section; their contents are excluded.
- **Branch against base** offers up to 10 local/remote branch choices and a manual revision option. It resolves the selected base and HEAD to commits, computes their merge base, and compares that tree with HEAD. Uncommitted changes are excluded from this comparison and listed separately in the sidebar. Selecting a staged or unstaged path switches to Current changes. The display includes the resolved base, merge base and compared HEAD IDs.
- **Specific commit** offers the 10 most recent commits plus manual revision entry, and displays the selected commit's title beneath the selector. It compares the resolved commit with its first parent. An initial commit is compared with the empty tree. Merge commits show changes against their first parent.

On desktop, Diff fills the session canvas in place of the chat rather than squeezing into the Files column. Close it (or press Escape) to return to the mounted chat. On phones, Back also returns to chat. Switching to Files restores the normal beside-chat panel.

Changed files are grouped into collapsible folders, with the selected file marked. Single-child directory chains are compacted into one row. Long names stay on one line; deeply nested or wide trees scroll horizontally inside the file list (swipe on mobile), without widening the page. Choose a changed file to load its patch. Each selection refreshes the comparison and returns its own file list and resolved IDs, so the patch and comparison label describe the same committed trees even if a branch moved since the previous request. Current changes (unstaged, staged, and combined) are live inspections, not an atomic filesystem snapshot; refresh after concurrent edits. The context HEAD is explicitly labeled as the value at context inspection.

Renames appear as deletion/addition. Submodule contents are excluded. Binary changes show Git's binary summary, without binary contents. Non-UTF-8 patch output, oversized output and Git failures show an explicit unavailable message. Arbitrary file downloads are outside this viewer's scope.

## Bounds and protections

The read-only endpoint is `GET /api/sessions/{id}/diff`, with `mode=unstaged|staged|combined|branch|commit`, optional `base`, `commit`, and optional exact `file`. Revisions are argv arguments, reject options/whitespace/control characters and are limited to 256 bytes; Git verifies them as commits before comparison. Files must belong to the freshly computed comparison, and selection uses literal pathspecs. No shell is used.

The endpoint reuses current allowed-root/worktree checks and the existing Git environment filtering, disabled optional locks, hooks and fsmonitor protections. External diff and textconv helpers, color and recursive submodule inspection are disabled explicitly. No Git mutations occur.

The entire request, including workspace inspection, has a ten-second limit. Individual stdout/stderr streams are bounded. Primary file statistics are limited to 256 KiB and 2000 paths; over-limit comparisons fail explicitly. Auxiliary staged, unstaged and untracked lists show an explicit unavailable/truncation notice. Patches are limited to 256 KiB and retain whitespace exactly; an oversized patch is omitted with an explanation. Ref suggestions are bounded by 128 KiB/500 entries. A failed suggestion list does not prevent a typed revision.

## Verification

Build the binary with the assigned offline Cargo environment, then run:

```
node_modules/.bin/playwright test tests/diff.spec.mjs
```

The fixture owns only `127.0.0.1:4421` and temporary repositories, SQLite database, catalog and demo state. It tests nested linked worktrees, diverged/selected bases, root/merge/detached commits, staged/unstaged separation, literal unusual filenames, exact patch preservation, binary/large output, configured helper suppression, unchanged index bytes, invalid refs, symlink/current-root checks, a timed-out Git process, and desktop/mobile view behavior. It makes no provider/model calls.
