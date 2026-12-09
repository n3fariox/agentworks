//! Versioned ACP boundary shared by the client and native adapters.
//!
//! Application configuration retains its existing internal shape. Wire messages
//! are converted only at the boundary; v2 entity updates keep their IDs and patch
//! semantics rather than being flattened into v1 chunks.
mod agent;
mod client;
mod entities;
pub mod wire;
pub use agent::{AgentConnection, AgentProtocol};
pub use client::{ClientConnection, ClientProtocol};

use agent_client_protocol::Error;
use std::future::Future;

/// A task-blocking request, matching the application's SDK request call sites.
pub struct Request<T>(std::pin::Pin<Box<dyn Future<Output = Result<T, Error>> + Send>>);
impl<T> Request<T> {
    pub(crate) fn new(future: impl Future<Output = Result<T, Error>> + Send + 'static) -> Self {
        Self(Box::pin(future))
    }
    pub fn block_task(self) -> impl Future<Output = Result<T, Error>> + Send {
        self.0
    }
}

#[cfg(test)]
mod tests;
