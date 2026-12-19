use std::fmt;

mod metrics;
pub use metrics::{ClientMetrics, DriverHistory, QueryMetrics, ServerMetrics, ServerMetricsError};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// In-process handle for a running query. Stateless to allocate (no shared
/// counter), unique across all engine instances. Not persisted — history
/// records the SQL text and timestamps, not this id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct QueryId(Uuid);

impl QueryId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub const fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    pub const fn as_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Default for QueryId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for QueryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// One parameter as the user entered it: a native type name and text.
/// Providers convert it with the type handling they already use for decoding.
///
/// ```
/// use quill_core::query::ParameterInput;
/// let id = ParameterInput::new(Some("int8"), Some("42"));
/// assert_eq!(id.native_type.as_deref(), Some("int8"));
/// assert!(ParameterInput::null(None).text.is_none());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterInput {
    /// Native type name, e.g. `int8`, `Nullable(DateTime64(3))`, `timeuuid`.
    /// `None` binds as text, or as the driver's untyped default.
    pub native_type: Option<String>,
    /// `None` binds NULL.
    pub text: Option<String>,
}

impl ParameterInput {
    /// A blank type name means no type.
    pub fn new(native_type: Option<&str>, text: Option<&str>) -> Self {
        Self {
            native_type: native_type
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned),
            text: text.map(str::to_owned),
        }
    }

    pub fn null(native_type: Option<&str>) -> Self {
        Self::new(native_type, None)
    }

    pub fn native_type(&self) -> Option<&str> {
        self.native_type.as_deref()
    }
}

/// Both binding styles may coexist. Positional values bind in order, all of
/// them; names are passed unchanged to the native client, without placeholder
/// parsing. Quill never checks either against the statement. Empty bindings
/// represent a parameterless query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bindings {
    pub positional: Vec<ParameterInput>,
    pub named: std::collections::BTreeMap<String, ParameterInput>,
}

impl Bindings {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.positional.is_empty() && self.named.is_empty()
    }
}

/// Where a parameter binds: a 1-based position (`$1`, `?1`) or a name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ParameterKey {
    Position(std::num::NonZeroUsize),
    Name(String),
}

impl ParameterKey {
    /// The key of the zero-based `index`th positional value.
    ///
    /// ```
    /// use quill_core::query::ParameterKey;
    /// assert_eq!(ParameterKey::nth(0).to_string(), "#1");
    /// ```
    pub fn nth(index: usize) -> Self {
        Self::Position(std::num::NonZeroUsize::MIN.saturating_add(index))
    }
}

impl fmt::Display for ParameterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Position(n) => write!(f, "#{n}"),
            Self::Name(name) => write!(f, ":{name}"),
        }
    }
}

/// A parameter the server described, used only to pre-fill input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterSpec {
    pub key: ParameterKey,
    pub native_type: Option<String>,
    /// Display hint only, e.g. the column a Cassandra `?` binds to.
    pub label: Option<String>,
}

/// Owned query input so driver tasks can retain it without cloning.
///
/// ```
/// use quill_core::query::{QueryRequest, ParameterInput};
/// let mut request = QueryRequest::new("SELECT ? + :offset");
/// request.bindings.positional.push(ParameterInput::new(Some("int8"), Some("1")));
/// request
///     .bindings
///     .named
///     .insert("offset".into(), ParameterInput::new(Some("int8"), Some("2")));
/// assert_eq!(request.bindings.positional.len(), 1);
/// assert_eq!(request.bindings.named.len(), 1);
/// ```
pub struct QueryRequest {
    pub sql: String,
    pub bindings: Bindings,
}

impl QueryRequest {
    /// Preserve SQL exactly as supplied, with initially empty bindings.
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            bindings: Bindings::new(),
        }
    }
}

/// Events are ordered: columns, zero or more row batches, then result-set completion.
/// Each result set has a zero-based index, allowing multiple sets per query.
/// A rowless statement emits `ResultSetComplete` without columns or rows.
/// `Complete` terminates successful execution; an error terminates failed execution.
#[derive(Debug)]
pub enum QueryEvent {
    Columns {
        result_set: usize,
        columns: std::sync::Arc<[crate::value::Column]>,
    },
    Rows {
        result_set: usize,
        batch: crate::value::RowBatch,
    },
    ResultSetComplete {
        result_set: usize,
        affected_rows: Option<u64>,
    },
    Complete,
}

/// Owned, incremental results. Errors preserve the native error as their source.
/// Cancellation may close this stream without a terminal event; consult control.
pub type QueryStream = std::pin::Pin<
    Box<dyn futures::Stream<Item = crate::error::Result<QueryEvent>> + Send + 'static>,
>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// An atomic observation of an execution's status and counters.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionSnapshot {
    pub status: ExecutionStatus,
    pub metrics: ClientMetrics,
}

/// Driver control for work spanning submission and streaming.
/// Implementations retain the Tokio task handle and abort local work on cancel.
/// They may additionally request native server cancellation. Cancellation is
/// idempotent; it cannot overwrite an already terminal status. Final snapshots
/// remain readable after cancellation and after the execution is dropped.
pub trait ExecutionControl: Send + Sync {
    /// Stop local work and finalize elapsed time before returning.
    /// This does not guarantee that an already submitted server query stops.
    fn cancel(&self);

    fn snapshot(&self) -> ExecutionSnapshot;
}

/// A driver-owned query lifetime. Dropping it cancels outstanding local work.
/// Clone `control` to observe final status after dropping the execution.
/// Drivers must keep the task alive through streaming, not just submission.
pub struct QueryExecution {
    pub id: QueryId,
    pub events: QueryStream,
    pub control: std::sync::Arc<dyn ExecutionControl>,
}

impl Drop for QueryExecution {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct Control(AtomicUsize);

    impl ExecutionControl for Control {
        fn cancel(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn snapshot(&self) -> ExecutionSnapshot {
            unreachable!("this test only observes drop ownership")
        }
    }

    #[test]
    fn dropping_execution_cancels_even_when_control_is_retained() {
        let control = Arc::new(Control(AtomicUsize::new(0)));
        let execution = QueryExecution {
            id: QueryId::new(),
            events: Box::pin(futures::stream::pending()),
            control: control.clone(),
        };
        drop(execution);
        assert_eq!(control.0.load(Ordering::SeqCst), 1);
    }
}
