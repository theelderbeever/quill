//! Connection files. Each file is read on its own; files never overlay.
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Arc,
};

use indexmap::IndexMap;
use quill_core::{metadata::TableRef, path::ConfigPath};
use quill_providers::{
    Connect, ConnectionPool, PoolFuture,
    cassandra::CassandraConnectionPool,
    clickhouse::ClickhouseConnectionPool,
    datafusion::DatafusionConnectionPool,
    mysql::MysqlConnectionPool,
    postgres::PostgresConnectionPool,
    settings::{
        CassandraSettings, ClickhouseSettings, DatafusionSettings, MysqlSettings, PostgresSettings,
        SqliteSettings,
    },
    sqlite::SqliteConnectionPool,
};
use quill_tui::{ConnectionGroup, ConnectionSource, quote};
use serde::Deserialize;

use crate::home::QuillHome;
use quill_core::error::{Error, Result};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectionsToml {
    #[serde(default)]
    connection: IndexMap<String, Connection>,
}

/// One `[connection.<name>]` table.
#[derive(Debug, Clone, Deserialize)]
pub struct Connection {
    /// Saved query directory, relative to the file's directory.
    pub queries: Option<ConfigPath>,
    #[serde(flatten)]
    pub driver: ConnectionSettings,
}

impl Connection {
    /// Resolve relative paths against `base`, the configuring file's directory.
    pub fn anchor_paths(&mut self, base: &Path) {
        if let Some(queries) = &mut self.queries {
            queries.anchor(base);
        }
        self.driver.anchor_paths(base);
    }
}

/// Per-vendor connection definition, selected by the `kind` discriminant.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ConnectionSettings {
    Datafusion(DatafusionSettings),
    Postgres(PostgresSettings),
    Mysql(MysqlSettings),
    Sqlite(SqliteSettings),
    Clickhouse(ClickhouseSettings),
    #[serde(alias = "scylla")]
    Cassandra(CassandraSettings),
}

impl ConnectionSettings {
    /// The `kind` discriminant as written in config.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Datafusion(_) => "datafusion",
            Self::Postgres(_) => "postgres",
            Self::Mysql(_) => "mysql",
            Self::Sqlite(_) => "sqlite",
            Self::Clickhouse(_) => "clickhouse",
            Self::Cassandra(_) => "cassandra",
        }
    }

    /// The `user` discriminant as written in config.
    pub fn user(&self) -> Option<&str> {
        match self {
            Self::Datafusion(_) | Self::Sqlite(_) => None,
            Self::Postgres(settings) => Some(settings.user.as_str()),
            Self::Mysql(settings) => Some(settings.user.as_str()),
            Self::Clickhouse(settings) => settings.user.as_deref(),
            Self::Cassandra(settings) => settings.user.as_deref(),
        }
    }

    /// Where the data lives: the server, the Cassandra nodes, or DataFusion's
    /// object stores.
    pub fn host(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Sqlite(_) => None,
            Self::Postgres(s) => Some(Cow::Owned(format!("{}:{}", s.host, s.port))),
            Self::Mysql(s) => Some(Cow::Owned(format!("{}:{}", s.host, s.port))),
            Self::Clickhouse(s) => Some(Cow::Borrowed(&s.host)),
            Self::Cassandra(s) => listed(s.nodes.iter().map(String::as_str)),
            Self::Datafusion(s) => listed(s.object_stores.iter().map(|o| o.provider.location())),
        }
    }

    /// The database, or its equivalent: Cassandra's keyspace, SQLite's file.
    pub fn database(&self) -> Option<&str> {
        match self {
            Self::Datafusion(_) => None,
            Self::Postgres(s) => Some(&s.database),
            Self::Mysql(s) => Some(&s.database),
            Self::Clickhouse(s) => Some(&s.database),
            Self::Cassandra(s) => s.keyspace.as_deref(),
            Self::Sqlite(s) => s.path.to_str(),
        }
    }

    /// Resolve relative paths against `base`, the configuring file's directory.
    pub fn anchor_paths(&mut self, base: &Path) {
        match self {
            Self::Sqlite(s) => s.anchor_paths(base),
            Self::Datafusion(s) => s.anchor_paths(base),
            Self::Postgres(s) => s.anchor_paths(base),
            Self::Mysql(s) => s.anchor_paths(base),
            Self::Clickhouse(s) => s.anchor_paths(base),
            Self::Cassandra(s) => s.anchor_paths(base),
        }
    }

    pub async fn connect(&self) -> Result<Arc<dyn ConnectionPool>> {
        Ok(match self {
            Self::Datafusion(s) => Arc::new(DatafusionConnectionPool::connect(s).await?),
            Self::Postgres(s) => Arc::new(PostgresConnectionPool::connect(s).await?),
            Self::Mysql(s) => Arc::new(MysqlConnectionPool::connect(s).await?),
            Self::Sqlite(s) => Arc::new(SqliteConnectionPool::connect(s).await?),
            Self::Clickhouse(s) => Arc::new(ClickhouseConnectionPool::connect(s).await?),
            Self::Cassandra(s) => Arc::new(CassandraConnectionPool::connect(s).await?),
        })
    }
}

/// A connection with its query directory resolved against its file.
/// The first of `items`, with a count of the rest; `None` when empty.
pub(crate) fn listed<'a>(
    mut items: impl ExactSizeIterator<Item = &'a str>,
) -> Option<Cow<'a, str>> {
    let rest = items.len().checked_sub(1)?;
    let first = items.next()?;
    Some(match rest {
        0 => Cow::Borrowed(first),
        n => Cow::Owned(format!("{first} +{n}")),
    })
}

pub struct ResolvedConnection {
    settings: ConnectionSettings,
    query_dir: PathBuf,
}

impl ConnectionSource for ResolvedConnection {
    fn user(&self) -> Option<&str> {
        self.settings.user()
    }

    fn kind(&self) -> &'static str {
        self.settings.kind()
    }

    fn host(&self) -> Option<Cow<'_, str>> {
        self.settings.host()
    }

    fn database(&self) -> Option<&str> {
        self.settings.database()
    }

    fn connect(&self) -> PoolFuture<'_, Arc<dyn ConnectionPool>> {
        Box::pin(self.settings.connect())
    }

    fn query_dir(&self) -> &Path {
        &self.query_dir
    }

    /// MySQL quotes with backticks; DataFusion tables may live in any catalog.
    fn table_reference(&self, table: &TableRef) -> String {
        match &self.settings {
            ConnectionSettings::Mysql(_) => {
                format!(
                    "{}.{}",
                    quote(&table.schema.name, '`'),
                    quote(&table.name, '`')
                )
            }
            ConnectionSettings::Datafusion(_) => format!(
                "{}.{}.{}",
                quote(&table.schema.catalog.name, '"'),
                quote(&table.schema.name, '"'),
                quote(&table.name, '"')
            ),
            _ => format!(
                "{}.{}",
                quote(&table.schema.name, '"'),
                quote(&table.name, '"')
            ),
        }
    }
}

/// Connections read from one file.
pub struct ConnectionFile {
    path: PathBuf,
    connections: IndexMap<String, Connection>,
}

impl ConnectionFile {
    /// Parse `path`; `Ok(None)` when it does not exist.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Config(format!("{}: {e}", path.display()))),
        };
        let mut parsed: ConnectionsToml =
            toml::from_str(&text).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
        let path = std::path::absolute(path)
            .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
        // Paths are used, and secrets resolved, after the file's location is forgotten.
        if let Some(dir) = path.parent() {
            for connection in parsed.connection.values_mut() {
                connection.anchor_paths(dir);
            }
        }
        Ok(Some(Self {
            path,
            connections: parsed.connection,
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Resolve query directories. An explicit `queries` is relative to the
    /// file; otherwise home connections use `QUILL_HOME/queries/<name>` and
    /// others `<file dir>/.quill/queries/<name>`.
    pub fn into_group(self, home: &QuillHome) -> ConnectionGroup {
        let dir = self
            .path
            .parent()
            .map_or_else(PathBuf::new, Path::to_path_buf);
        let default_root = if self.path == home.connections() {
            home.queries()
        } else {
            dir.join(".quill/queries")
        };
        let connections = self
            .connections
            .into_iter()
            .map(|(name, connection)| {
                let query_dir = connection
                    .queries
                    .map_or_else(|| default_root.join(&name), |q| q.to_path_buf());
                let source: Box<dyn ConnectionSource> = Box::new(ResolvedConnection {
                    settings: connection.driver,
                    query_dir,
                });
                (name, source)
            })
            .collect();
        ConnectionGroup {
            label: display_path(&self.path),
            connections,
        }
    }
}

/// `path` with the home directory written as `~`.
fn display_path(path: &Path) -> String {
    dirs::home_dir()
        .and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(
            || path.display().to_string(),
            |rest| Path::new("~").join(rest).display().to_string(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(home: &QuillHome, path: &Path) -> ConnectionGroup {
        ConnectionFile::load(path)
            .unwrap()
            .unwrap()
            .into_group(home)
    }

    #[test]
    fn details_show_each_drivers_host_and_database() {
        let toml = r#"
            [connection.pg]
            kind = "postgres"
            host = "db"
            database = "app"
            user = "me"
            [connection.lite]
            kind = "sqlite"
            path = "/tmp/app.db"
            [connection.cass]
            kind = "cassandra"
            nodes = ["a:9042", "b:9042", "c:9042"]
            keyspace = "events"
            [connection.lake]
            kind = "datafusion"
            [[connection.lake.object_stores]]
            kind = "local"
            path = "/data"
        "#;
        let file: ConnectionsToml = toml::from_str(toml).unwrap();
        let details: Vec<_> = file
            .connection
            .values()
            .map(|c| (c.driver.host(), c.driver.database()))
            .collect();
        assert_eq!(
            details,
            [
                (Some("db:5432".into()), Some("app")),
                (None, Some("/tmp/app.db")),
                (Some("a:9042 +2".into()), Some("events")),
                (Some("/data".into()), None),
            ]
        );
    }

    #[test]
    fn resolves_query_directories_by_file_location() {
        let root = tempfile::tempdir().unwrap();
        let home = QuillHome::at(root.path().join("home"));
        std::fs::create_dir_all(home.path()).unwrap();
        std::fs::write(
            home.connections(),
            "[connection.a]\nkind = \"sqlite\"\npath = \":memory:\"\n",
        )
        .unwrap();
        let project = root.path().join("project/.quill.toml");
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        std::fs::write(
            &project,
            "[connection.a]\nkind = \"sqlite\"\npath = \":memory:\"\n\
             [connection.b]\nkind = \"sqlite\"\npath = \":memory:\"\nqueries = \"sql\"\n",
        )
        .unwrap();

        let home_group = group(&home, &home.connections());
        assert_eq!(
            home_group.connections[0].1.query_dir(),
            home.queries().join("a")
        );

        let project_group = group(&home, &project);
        let project_dir = root.path().join("project");
        assert_eq!(
            project_group.connections[0].1.query_dir(),
            project_dir.join(".quill/queries/a")
        );
        assert_eq!(
            project_group.connections[1].1.query_dir(),
            project_dir.join("sql")
        );
        assert_eq!(project_group.connections[1].1.kind(), "sqlite");
    }

    #[test]
    fn rejects_unknown_top_level_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.toml");
        std::fs::write(
            &path,
            "[connection.a]\nkind = \"sqlite\"\npath = \":memory:\"\n\
             [workspace.w]\nconnections = [\"a\"]\n",
        )
        .unwrap();
        let Err(error) = ConnectionFile::load(&path) else {
            panic!("`workspace` must be rejected");
        };
        assert!(
            error.to_string().contains("unknown field `workspace`"),
            "{error}"
        );
    }

    #[test]
    fn repository_dev_config_loads() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.quill.toml");
        let file = ConnectionFile::load(&path).unwrap().unwrap();
        assert!(!file.connections.is_empty());
    }

    #[test]
    fn anchors_every_path_to_the_connection_file() {
        use quill_providers::{datafusion::ObjectStoreProvider, sqlite::SqliteDatabase};
        use serde_secret::{SecretSource, TaggedSecret};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.toml");
        std::fs::write(
            &path,
            r#"
            [connection.pg]
            kind = "postgres"
            host = "db"
            database = "app"
            user = "me"
            password = { file = "~/pg-password" }
            tls = { ca_cert = "certs/ca.pem", identity = { cert = "/abs/c.pem", key = "~/k.pem" } }
            [connection.lite]
            kind = "sqlite"
            path = "app.db"
            databases = ["other.db"]
            [connection.mem]
            kind = "sqlite"
            path = ":memory:"
            [connection.lake]
            kind = "datafusion"
            [[connection.lake.object_stores]]
            kind = "local"
            path = "data"
            "#,
        )
        .unwrap();
        let file = ConnectionFile::load(&path).unwrap().unwrap();
        let home = std::env::home_dir().unwrap();
        let driver = |name: &str| &file.connections[name].driver;

        let ConnectionSettings::Postgres(pg) = driver("pg") else {
            panic!("expected postgres");
        };
        // serde-secret expands `~` itself when the secret is resolved.
        assert!(matches!(
            &pg.password,
            Some(SecretSource::Tagged(TaggedSecret::File(p))) if p == Path::new("~/pg-password")
        ));
        let tls = pg.tls.as_ref().unwrap();
        let identity = tls.identity.as_ref().unwrap();
        assert_eq!(
            &**tls.ca_cert.as_ref().unwrap(),
            dir.path().join("certs/ca.pem")
        );
        assert_eq!(&*identity.cert, Path::new("/abs/c.pem"));
        assert_eq!(&*identity.key, home.join("k.pem"));

        let ConnectionSettings::Sqlite(lite) = driver("lite") else {
            panic!("expected sqlite");
        };
        assert!(matches!(&lite.path, SqliteDatabase::File(p) if **p == dir.path().join("app.db")));
        assert_eq!(&*lite.databases[0], dir.path().join("other.db"));
        let ConnectionSettings::Sqlite(mem) = driver("mem") else {
            panic!("expected sqlite");
        };
        assert_eq!(mem.path, SqliteDatabase::Memory);

        let ConnectionSettings::Datafusion(lake) = driver("lake") else {
            panic!("expected datafusion");
        };
        assert!(matches!(
            &lake.object_stores[0].provider,
            ObjectStoreProvider::Local { path } if **path == dir.path().join("data")
        ));
    }

    #[test]
    fn defers_secrets_and_anchors_files_to_the_connection_file() {
        use serde_secret::{ExposeSecret, SecretSource, TaggedSecret};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pg-password"), "hunter2\n").unwrap();
        let path = dir.path().join("connections.toml");
        std::fs::write(
            &path,
            "[connection.pg]\nkind = \"postgres\"\nhost = \"db\"\ndatabase = \"app\"\n\
             user = \"me\"\npassword = { file = \"pg-password\" }\n\
             [connection.ch]\nkind = \"clickhouse\"\nhost = \"db\"\ndatabase = \"app\"\n\
             user = \"me\"\npassword = { env = \"QUILL_TEST_UNSET_SECRET\" }\n",
        )
        .unwrap();
        // An unresolvable source does not fail loading; it fails only on connect.
        let file = ConnectionFile::load(&path).unwrap().unwrap();
        let ConnectionSettings::Postgres(pg) = &file.connections["pg"].driver else {
            panic!("expected postgres");
        };
        let password = pg.password.clone().unwrap();
        assert!(matches!(
            &password,
            SecretSource::Tagged(TaggedSecret::File(p)) if *p == dir.path().join("pg-password")
        ));
        assert_eq!(password.resolve().unwrap().expose_secret(), "hunter2");
    }

    #[test]
    fn missing_file_is_none() {
        assert!(
            ConnectionFile::load(Path::new("/nonexistent/quill.toml"))
                .unwrap()
                .is_none()
        );
    }
}
