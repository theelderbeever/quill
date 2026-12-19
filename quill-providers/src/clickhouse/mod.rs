//! Native ClickHouse over HTTP. Results arrive as server-formatted text.
mod params;
mod query_log;
mod settings;
mod tsv;
pub use settings::ClickhouseSettings;

use crate::settings::{SettingsError, resolve_optional_secret};
use quill_core::{
    error::{BoxError, Error, Result},
    metadata::{
        CatalogRef, ColumnMetadata, IndexKey, IndexKeySource, IndexMetadata, SchemaRef,
        TableMetadata, TableRef,
    },
    query::{ParameterSpec, QueryExecution, QueryId, QueryRequest, ServerMetrics},
};
use serde_secret::ExposeSecret;

use crate::{
    Capabilities, ConnectionPool, PoolFuture,
    execution::{self, Emitter},
    param::Param,
};
use query_log::QueryLog;

/// ClickHouse has no catalogs; one fixed name keeps databases addressable.
const CATALOG: &str = "clickhouse";

/// Result format: names, then types, then rows, all as escaped text.
const FORMAT: &str = "TabSeparatedWithNamesAndTypes";

/// Native ClickHouse client.
pub struct ClickhouseConnectionPool {
    client: clickhouse::Client,
    query_log: QueryLog,
}

fn driver(error: clickhouse::error::Error) -> Error {
    Error::DriverExecute(error.into())
}

fn query_error(error: clickhouse::error::Error) -> Error {
    Error::QueryExecution(Box::new(error))
}

/// Every row of `query` as optional text cells, for metadata lookups.
pub(super) async fn text_rows(
    query: clickhouse::query::Query,
) -> clickhouse::error::Result<Vec<Vec<Option<String>>>> {
    let mut cursor = query.fetch_bytes("TabSeparated")?;
    let mut lines = tsv::Lines::default();
    let mut rows = Vec::new();
    while let Some(chunk) = cursor.next().await? {
        lines.push(&chunk);
        while let Some(line) = lines.next() {
            rows.push(
                tsv::fields(&line)
                    .into_iter()
                    .map(|f| f.map(|b| String::from_utf8_lossy(&b).into_owned()))
                    .collect(),
            );
        }
    }
    Ok(rows)
}

/// The first cell of each row.
async fn names(query: clickhouse::query::Query) -> Result<Vec<String>> {
    Ok(text_rows(query)
        .await
        .map_err(driver)?
        .into_iter()
        .filter_map(|row| row.into_iter().next().flatten())
        .collect())
}

impl ClickhouseSettings {
    /// An HTTP client honoring a custom CA and client identity.
    async fn client(&self) -> Result<clickhouse::Client, BoxError> {
        if self.user.is_none() && self.password.is_some() {
            return Err(SettingsError::PasswordWithoutUser.into());
        }
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        let endpoint = url::Url::parse(&format!("{scheme}://{}", self.host))?;
        if endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.path() != "/"
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(SettingsError::InvalidHost(self.host.clone()).into());
        }
        let mut client = clickhouse::Client::default();
        if let Some(tls) = &self.tls {
            let mut builder = native_tls::TlsConnector::builder();
            if let Some(ca) = &tls.ca_cert {
                let pem = tokio::fs::read(ca).await?;
                for cert in openssl::x509::X509::stack_from_pem(&pem)? {
                    builder
                        .add_root_certificate(native_tls::Certificate::from_der(&cert.to_der()?)?);
                }
            }
            if let Some(identity) = &tls.identity {
                let cert = tokio::fs::read(&identity.cert).await?;
                let key = serde_secret::SecretString::from(
                    tokio::fs::read_to_string(&identity.key).await?,
                );
                builder.identity(native_tls::Identity::from_pkcs8(
                    &cert,
                    key.expose_secret().as_bytes(),
                )?);
            }
            let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
            http.enforce_http(false);
            let connector = hyper_tls::HttpsConnector::from((
                http,
                tokio_native_tls::TlsConnector::from(builder.build()?),
            ));
            let http =
                hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                    .build(connector);
            client = clickhouse::Client::with_http_client(http);
        }
        client = client
            .with_url(endpoint.as_str())
            .with_database(&self.database);
        if let Some(user) = &self.user {
            client = client.with_user(user);
        }
        if let Some(password) = resolve_optional_secret(self.password.as_ref()).await? {
            client = client.with_password(password.expose_secret());
        }
        for (key, value) in &self.params {
            client = client.with_setting(key, value);
        }
        Ok(client)
    }
}

impl crate::Connect for ClickhouseConnectionPool {
    type Settings = ClickhouseSettings;

    async fn connect(settings: &Self::Settings) -> Result<Self> {
        let connect = async {
            let client = settings.client().await?;
            // Probing the query log also checks the connection.
            let query_log = QueryLog::probe(&client).await?;
            Ok::<_, BoxError>(Self { client, query_log })
        };
        connect.await.map_err(|source| Error::DriverConnect {
            connection: "clickhouse".into(),
            source,
        })
    }
}

impl ClickhouseConnectionPool {
    /// One statement per request; `?` placeholders are bound client-side only
    /// when positional values are given, so literal `?` survives otherwise.
    fn start(&self, request: QueryRequest) -> QueryExecution {
        let client = self.client.clone();
        let id = QueryId::new();
        execution::start_with_id(id, move |sender, control| async move {
            let query_id = Self::server_query_id(id);
            let mut query = if request.bindings.positional.is_empty() {
                client.query_raw(&request.sql)
            } else {
                client.query(&request.sql)
            };
            for param in Param::positional(&request.bindings.positional) {
                query = params::bind(query, &param)?;
            }
            // Server-side `{name:Type}`: the server parses the text as `Type`.
            for (name, input) in &request.bindings.named {
                query = query.param(name, input.text.as_deref());
            }
            let kill = client.clone();
            let killed = query_id.clone();
            control.on_server_cancel(move || {
                tokio::spawn(async move {
                    let _ = kill
                        .query("KILL QUERY WHERE query_id = ? ASYNC")
                        .bind(killed)
                        .execute()
                        .await;
                });
            });
            let mut cursor = query
                .with_setting("query_id", query_id)
                .fetch_bytes(FORMAT)
                .map_err(query_error)?;
            let mut out = Emitter::new(&sender, &control);
            let mut lines = tsv::Lines::default();
            let mut names = None;
            let mut decoder: Option<tsv::Decoder> = None;
            while let Some(chunk) = cursor.next().await.map_err(query_error)? {
                lines.push(&chunk);
                while let Some(line) = lines.next() {
                    if let Some(decoder) = &decoder {
                        out.row(decoder.row(&line)).await?;
                        continue;
                    }
                    match names.take() {
                        None => names = Some(tsv::fields(&line)),
                        Some(names) => {
                            let started = tsv::Decoder::new(names, tsv::fields(&line));
                            out.columns(started.columns()).await?;
                            decoder = Some(started);
                        }
                    }
                }
            }
            if lines.has_remainder() {
                return Err(Error::MissingMetadata("complete ClickHouse result row"));
            }
            let affected = cursor.summary().and_then(|s| s.written_rows());
            match decoder {
                Some(_) => out.complete(None).await,
                None => out.complete(affected).await,
            }
        })
    }
}

impl ConnectionPool for ClickhouseConnectionPool {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            named_parameters: true,
            positional_parameters: true,
        }
    }

    fn execute(&self, request: QueryRequest) -> PoolFuture<'_, QueryExecution> {
        Box::pin(async move { Ok(self.start(request)) })
    }

    /// `{name:Type}` read from the SQL; `?` is not discovered.
    fn describe_parameters<'a>(&'a self, sql: &'a str) -> PoolFuture<'a, Vec<ParameterSpec>> {
        Box::pin(async move { Ok(params::describe(sql)) })
    }

    /// Reads `system.query_log` across replicas when connecting found a usable
    /// cluster, else on the server that answers.
    fn execution_metrics(&self, id: QueryId) -> PoolFuture<'_, Option<ServerMetrics>> {
        Box::pin(self.logged_metrics(id))
    }

    fn list_catalogs(&self) -> PoolFuture<'_, Vec<CatalogRef>> {
        Box::pin(async {
            Ok(vec![CatalogRef {
                name: CATALOG.into(),
            }])
        })
    }

    fn list_schemas<'a>(&'a self, catalog: &'a CatalogRef) -> PoolFuture<'a, Vec<SchemaRef>> {
        Box::pin(async move {
            let query = self
                .client
                .query("SELECT name FROM system.databases ORDER BY name");
            Ok(names(query)
                .await?
                .into_iter()
                .map(|name| SchemaRef {
                    catalog: catalog.clone(),
                    name,
                })
                .collect())
        })
    }

    fn list_tables<'a>(&'a self, schema: &'a SchemaRef) -> PoolFuture<'a, Vec<TableRef>> {
        Box::pin(async move {
            let query = self
                .client
                .query("SELECT name FROM system.tables WHERE database = ? ORDER BY name")
                .bind(&schema.name);
            Ok(names(query)
                .await?
                .into_iter()
                .map(|name| TableRef {
                    schema: schema.clone(),
                    name,
                })
                .collect())
        })
    }

    fn describe_table<'a>(&'a self, table: &'a TableRef) -> PoolFuture<'a, TableMetadata> {
        Box::pin(async move {
            let query = self
                .client
                .query(
                    "SELECT name, type FROM system.columns \
                     WHERE database = ? AND table = ? ORDER BY position",
                )
                .bind(&table.schema.name)
                .bind(&table.name);
            let rows = text_rows(query).await.map_err(driver)?;
            if rows.is_empty() {
                return Err(Error::TableNotFound {
                    schema: table.schema.name.clone(),
                    table: table.name.clone(),
                });
            }
            Ok(TableMetadata {
                table: table.clone(),
                columns: rows
                    .into_iter()
                    .map(|row| {
                        let mut cells = row.into_iter().map(Option::unwrap_or_default);
                        let name = cells.next().unwrap_or_default();
                        let native_type = cells.next().unwrap_or_default();
                        ColumnMetadata {
                            nullable: Some(native_type.starts_with("Nullable(")),
                            name,
                            native_type,
                        }
                    })
                    .collect(),
            })
        })
    }

    /// The primary key, then data-skipping indexes.
    fn list_indexes<'a>(&'a self, table: &'a TableRef) -> PoolFuture<'a, Vec<IndexMetadata>> {
        Box::pin(async move {
            self.describe_table(table).await?;
            let key = |definition: String| IndexKey {
                source: IndexKeySource::Expression(definition.clone()),
                definition,
                ordering: None,
            };
            let primary = self
                .client
                .query(
                    "SELECT primary_key FROM system.tables \
                     WHERE database = ? AND name = ? AND primary_key != ''",
                )
                .bind(&table.schema.name)
                .bind(&table.name);
            let mut indexes: Vec<IndexMetadata> = names(primary)
                .await?
                .into_iter()
                .map(|expression| IndexMetadata {
                    name: "PRIMARY".into(),
                    access_method: "primary".into(),
                    unique: false,
                    primary: true,
                    valid: None,
                    keys: expression.split(", ").map(|k| key(k.to_owned())).collect(),
                    included_columns: Vec::new(),
                    predicate: None,
                })
                .collect();
            let skipping = self
                .client
                .query(
                    "SELECT name, type_full, expr FROM system.data_skipping_indices \
                     WHERE database = ? AND table = ? ORDER BY name",
                )
                .bind(&table.schema.name)
                .bind(&table.name);
            for row in text_rows(skipping).await.map_err(driver)? {
                let mut cells = row.into_iter().map(Option::unwrap_or_default);
                let (name, method, expression) = (
                    cells.next().unwrap_or_default(),
                    cells.next().unwrap_or_default(),
                    cells.next().unwrap_or_default(),
                );
                indexes.push(IndexMetadata {
                    name,
                    access_method: method,
                    unique: false,
                    primary: false,
                    valid: None,
                    keys: vec![key(expression)],
                    included_columns: Vec::new(),
                    predicate: None,
                });
            }
            Ok(indexes)
        })
    }
}
