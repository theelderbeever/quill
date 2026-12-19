//! Describe a statement's parameters for the parameter window.
use std::sync::Arc;

use quill_core::query::ParameterSpec;
use quill_providers::ConnectionPool;
use tokio::sync::mpsc::UnboundedSender;

use crate::{connection::ConnectionId, event::Msg};

/// Why the window asked: opening pre-fills it; closing checks the statement
/// still prepares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Prefill,
    Check,
}

pub struct ParamsMsg {
    pub connection: ConnectionId,
    /// The window that asked; answers for a closed window are dropped.
    pub window: u64,
    pub purpose: Purpose,
    pub result: quill_core::error::Result<Vec<ParameterSpec>>,
}

pub fn spawn(
    pool: Arc<dyn ConnectionPool>,
    sql: String,
    connection: ConnectionId,
    window: u64,
    purpose: Purpose,
    messages: UnboundedSender<Msg>,
) {
    tokio::spawn(async move {
        let result = pool.describe_parameters(&sql).await;
        let msg = ParamsMsg {
            connection,
            window,
            purpose,
            result,
        };
        let _ = messages.send(Msg::Params(msg));
    });
}
