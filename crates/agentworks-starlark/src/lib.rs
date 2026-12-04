//! Embedded Starlark progress parsers, message formatters and experimental workflows.

pub mod engine;
pub mod progress;
pub mod worker;
pub mod workflow;

/// Source of the bundled Bazel progress parser, seeded by the application.
pub const BAZEL_PROGRESS_SCRIPT: &str = include_str!("../scripts/bazel_progress.star");

/// Source of the bundled inbox message formatter.
pub const INBOX_MESSAGE_SCRIPT: &str = include_str!("../scripts/inbox_message.star");

/// Source of the bundled tool card header script.
pub const TOOL_HEADER_SCRIPT: &str = include_str!("../scripts/tool_header.star");

/// Editable automation recipe, using only public Starlark primitives.
pub const GITHUB_REVIEW_SCRIPT: &str = include_str!("../scripts/github_review.star");
/// The template before push events. Form-generated files saved from it are
/// still recognised as generated, so the form can upgrade them.
pub const GITHUB_REVIEW_SCRIPT_V1: &str = include_str!("../scripts/github_review_v1.star");

/// Time-based PR status sweep, configured and imported through Automations.
pub const PR_STATUS_DAILY_SCRIPT: &str = include_str!("../scripts/pr_status_daily.star");
