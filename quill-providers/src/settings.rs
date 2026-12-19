use std::{collections::BTreeMap, path::Path};

use quill_core::path::ConfigPath;
use serde::Deserialize;
use serde_secret::{ResolveError, SecretSource, SecretString, TaggedSecret};

/// Optional TLS certificates. Postgres selects transport and verification with
/// its separate `sslmode` setting. For other providers, presence enables verified
/// TLS and absence selects plaintext. System trust roots are used unless
/// `ca_cert` supplies a PEM CA bundle.
///
/// ```
/// use quill_providers::settings::TlsSettings;
///
/// let tls = TlsSettings { ca_cert: None, identity: None };
/// assert!(tls.identity.is_none());
/// ```
#[derive(Debug, Clone, Deserialize)]
pub struct TlsSettings {
    /// PEM CA bundle used to verify the server.
    pub ca_cert: Option<ConfigPath>,
    /// Client identity for mutual TLS.
    pub identity: Option<TlsIdentity>,
}

/// A PEM client certificate chain and its matching PEM private key.
/// Keeping them together prevents configuring only half of an identity.
#[derive(Debug, Clone, Deserialize)]
pub struct TlsIdentity {
    pub cert: ConfigPath,
    /// Path only; private key contents must be handled as secrets by drivers.
    pub key: ConfigPath,
}

impl TlsSettings {
    /// Resolve relative paths against `base`, the configuring file's directory.
    pub fn anchor_paths(&mut self, base: &Path) {
        if let Some(ca_cert) = &mut self.ca_cert {
            ca_cert.anchor(base);
        }
        if let Some(identity) = &mut self.identity {
            identity.cert.anchor(base);
            identity.key.anchor(base);
        }
    }
}

/// Free-form driver parameters. Each spec carries one of these as an
/// escape hatch for vendor-specific knobs that don't deserve typed
/// fields (sslmode, application_name, charset, memory_limit, ...).
/// Drivers consume the keys they recognize and pass the rest through.
pub type Params = BTreeMap<String, String>;

/// A connection's settings cannot be used as written.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{0} connection parameters are not yet supported")]
    UnsupportedParams(&'static str),
    #[error("ClickHouse password requires a user")]
    PasswordWithoutUser,
    #[error("ClickHouse host `{0}` must contain only a hostname and optional port")]
    InvalidHost(String),
    #[error("Cassandra authentication requires both user and password")]
    IncompleteCredentials,
    #[error("SQLite database `{0}` has no file name")]
    NoFileName(String),
    #[error("SQLite path must be valid UTF-8")]
    NonUtf8Path,
    #[error("duplicate object store authority `{0}`")]
    DuplicateObjectStore(String),
    #[error("table path `{0}` must belong to its parent object store")]
    TableOutsideStore(String),
    #[error("duplicate table name `{0}`")]
    DuplicateTable(String),
    #[error("secret could not be resolved")]
    Secret(#[from] ResolveError),
    #[error("secret resolution task failed")]
    SecretTask(#[from] tokio::task::JoinError),
}

/// Join a relative `file` source onto `base`, the directory of the file that
/// configured it, so resolution does not depend on the working directory.
/// `~` paths are left for serde-secret to expand at resolution.
///
/// ```
/// use std::path::Path;
/// use quill_providers::settings::anchor_secret;
/// use serde_secret::{SecretSource, TaggedSecret};
///
/// let mut source = SecretSource::Tagged(TaggedSecret::File("db".into()));
/// anchor_secret(&mut source, Path::new("/etc/quill"));
/// assert!(matches!(&source, SecretSource::Tagged(TaggedSecret::File(p)) if p == Path::new("/etc/quill/db")));
///
/// let mut home = SecretSource::Tagged(TaggedSecret::File("~/db".into()));
/// anchor_secret(&mut home, Path::new("/etc/quill"));
/// assert!(matches!(&home, SecretSource::Tagged(TaggedSecret::File(p)) if p == Path::new("~/db")));
/// ```
pub fn anchor_secret(source: &mut SecretSource, base: &Path) {
    if let SecretSource::Tagged(TaggedSecret::File(path)) = source
        && !path.starts_with("~")
    {
        *path = base.join(&*path);
    }
}

/// Resolve a secret where it is needed. External sources run off the async
/// runtime because a command may wait on an unlock prompt.
pub(crate) async fn resolve_secret(source: &SecretSource) -> Result<SecretString, SettingsError> {
    match source {
        SecretSource::Literal(secret) => Ok(secret.clone()),
        SecretSource::Tagged(tagged) => {
            let tagged = tagged.clone();
            Ok(tokio::task::spawn_blocking(move || tagged.resolve()).await??)
        }
    }
}

pub(crate) async fn resolve_optional_secret(
    source: Option<&SecretSource>,
) -> Result<Option<SecretString>, SettingsError> {
    match source {
        Some(source) => Ok(Some(resolve_secret(source).await?)),
        None => Ok(None),
    }
}

pub use crate::postgres::PostgresSettings;

pub use crate::mysql::MysqlSettings;

pub use crate::sqlite::SqliteSettings;

pub use crate::clickhouse::ClickhouseSettings;

pub use crate::cassandra::CassandraSettings;

pub use crate::datafusion::DatafusionSettings;
