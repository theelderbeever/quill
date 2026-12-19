use std::path::Path;

use crate::settings::{Params, TlsSettings, anchor_secret};
use serde::Deserialize;
use serde_secret::SecretSource;

/// Cassandra or a CQL-compatible cluster such as ScyllaDB. `nodes` are contact points in
/// `host` or `host:port` form (port defaults to 9042 at connect time).
/// `keyspace` is the Cassandra analog of a database/schema.
#[derive(Debug, Clone, Deserialize)]
pub struct CassandraSettings {
    /// Enables TLS when present.
    pub tls: Option<TlsSettings>,
    pub nodes: Vec<String>,
    pub keyspace: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<SecretSource>,
    /// Local datacenter name for DC-aware load balancing.
    #[serde(default)]
    pub datacenter: Option<String>,
    #[serde(default)]
    pub params: Params,
}

impl CassandraSettings {
    /// Resolve relative paths against `base`, the configuring file's directory.
    pub fn anchor_paths(&mut self, base: &Path) {
        if let Some(tls) = &mut self.tls {
            tls.anchor_paths(base);
        }
        if let Some(password) = &mut self.password {
            anchor_secret(password, base);
        }
    }
}
