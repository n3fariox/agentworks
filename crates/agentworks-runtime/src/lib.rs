//! Provider launch configuration, ACP discovery, and SSH worker execution.
pub mod acp;
pub mod log;
pub mod mcp_relay;

pub mod metrics;
pub mod provider;
pub mod remote;
pub mod worker;

use agentworks_terminal as terminal;
use agentworks_workspace::{cleanup as worktree_cleanup, directories, worktrees};

pub mod async_tasks;
pub mod model_providers;
pub mod subagents;

pub mod codex_auth;

pub mod antigravity;
pub mod hermes;
