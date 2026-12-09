//! Agentworks' own minimal coding-agent harness, in the vein of Freehand and
//! mini-harness: a short prompt, the shell as the main tool, append-only
//! history and a per-call meter. Models are reached through Rig, behind
//! [`provider::ModelPort`].
pub mod acp;
pub mod agent;
pub mod context;
pub mod history;
pub mod mcp;
pub mod project;
pub mod provider;
pub mod quota;
pub mod tasks;
pub mod tools;
