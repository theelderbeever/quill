use std::{collections::BTreeMap, path::Path};

use quill_core::path::ConfigPath;
use serde::Deserialize;
use serde_secret::SecretSource;

use crate::settings::{SettingsError, anchor_secret, resolve_secret};
use url::Url;

/// An embedded query session with object stores and named file tables.
///
/// Example application configuration:
/// ```toml
/// [connection.files]
/// kind = "datafusion"
/// retained_metrics = 256
///
/// [[connection.files.object_stores]]
/// kind = "local"
/// path = "./analytics"
///
/// tables = [
///     { name = "events", format = "parquet", path = "events/" }
/// ]
///
/// [[connection.files.object_stores]]
/// kind = "aws"
/// url = "s3://analytics"
/// from_env = true
/// region = "us-east-1"
///
/// tables = [
///     { name = "events", format = "parquet", path = "events/" }
/// ]
/// ```
#[derive(Debug, Clone, Deserialize)]
pub struct DatafusionSettings {
    #[serde(default)]
    pub object_stores: Vec<ObjectStoreSettings>,
    /// Completed executions whose plan metrics remain available to
    /// `execution_metrics`; least recently used entries are evicted first.
    #[serde(default = "DatafusionSettings::default_retained_metrics")]
    pub retained_metrics: u64,
}

impl DatafusionSettings {
    /// Executions whose plan metrics are kept when unconfigured.
    pub const DEFAULT_RETAINED_METRICS: u64 = 256;

    const fn default_retained_metrics() -> u64 {
        Self::DEFAULT_RETAINED_METRICS
    }

    /// Resolve relative paths against `base`, the configuring file's directory.
    pub fn anchor_paths(&mut self, base: &Path) {
        for store in &mut self.object_stores {
            store.anchor_paths(base);
        }
    }
}

/// A store with named tables. Typed fields override `options`, which override
/// environment configuration when `from_env = true`.
#[derive(Debug, Clone, Deserialize)]
pub struct ObjectStoreSettings {
    #[serde(flatten)]
    pub provider: ObjectStoreProvider,
    #[serde(default)]
    pub options: BTreeMap<String, SecretSource>,
    #[serde(default)]
    pub tables: Vec<FileTableSettings>,
}

/// Provider-specific connection parameters. Local paths are filesystem paths,
/// not URLs. Cloud URLs identify a bucket/container without a directory prefix.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ObjectStoreProvider {
    Local {
        path: ConfigPath,
    },
    Aws {
        url: Url,
        #[serde(default)]
        from_env: bool,
        region: Option<String>,
        endpoint: Option<String>,
        access_key_id: Option<SecretSource>,
        secret_access_key: Option<SecretSource>,
        session_token: Option<SecretSource>,
        allow_http: Option<bool>,
    },
    Azure {
        url: Url,
        #[serde(default)]
        from_env: bool,
        account: Option<String>,
        access_key: Option<SecretSource>,
        sas_token: Option<SecretSource>,
        allow_http: Option<bool>,
    },
    Gcp {
        url: Url,
        #[serde(default)]
        from_env: bool,
        service_account_path: Option<ConfigPath>,
        service_account_key: Option<SecretSource>,
    },
}

impl ObjectStoreProvider {
    /// The store's URL, or its directory for a local store.
    ///
    /// ```
    /// # use quill_core::path::ConfigPath;
    /// # use quill_providers::datafusion::ObjectStoreProvider;
    /// let local = ObjectStoreProvider::Local { path: ConfigPath::new("/data")? };
    /// assert_eq!(local.location(), "/data");
    /// # Ok::<(), quill_core::path::HomeDirUnknown>(())
    /// ```
    pub fn location(&self) -> &str {
        match self {
            Self::Local { path } => path.to_str().unwrap_or_default(),
            Self::Aws { url, .. } | Self::Azure { url, .. } | Self::Gcp { url, .. } => url.as_str(),
        }
    }
}

impl ObjectStoreSettings {
    fn anchor_paths(&mut self, base: &Path) {
        let provider = match &mut self.provider {
            ObjectStoreProvider::Local { path } => {
                path.anchor(base);
                vec![]
            }
            ObjectStoreProvider::Aws {
                access_key_id,
                secret_access_key,
                session_token,
                ..
            } => vec![access_key_id, secret_access_key, session_token],
            ObjectStoreProvider::Azure {
                access_key,
                sas_token,
                ..
            } => vec![access_key, sas_token],
            ObjectStoreProvider::Gcp {
                service_account_path,
                service_account_key,
                ..
            } => {
                if let Some(path) = service_account_path {
                    path.anchor(base);
                }
                vec![service_account_key]
            }
        };
        for source in provider
            .into_iter()
            .flatten()
            .chain(self.options.values_mut())
        {
            anchor_secret(source, base);
        }
    }

    pub(super) async fn build(
        &self,
    ) -> std::result::Result<
        (Url, std::sync::Arc<dyn object_store::ObjectStore>),
        ObjectStoreBuildError,
    > {
        use serde_secret::ExposeSecret;
        match &self.provider {
            ObjectStoreProvider::Local { path } => {
                if !(self.options.is_empty()) {
                    return Err(ObjectStoreBuildError::InvalidConfiguration(
                        "local stores do not accept provider options",
                    ));
                }
                let path = std::fs::canonicalize(&**path)?;
                if !(path.is_dir()) {
                    return Err(ObjectStoreBuildError::InvalidConfiguration(
                        "local store path must be a directory",
                    ));
                }
                let url = Url::from_directory_path(path).map_err(|_| {
                    ObjectStoreBuildError::InvalidConfiguration("invalid local directory")
                })?;
                Ok((
                    url,
                    std::sync::Arc::new(object_store::local::LocalFileSystem::new()),
                ))
            }
            ObjectStoreProvider::Aws {
                url,
                from_env,
                region,
                endpoint,
                access_key_id,
                secret_access_key,
                session_token,
                allow_http,
            } => {
                if !(url.path().trim_matches('/').is_empty()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.username().is_empty()
                    && url.password().is_none())
                {
                    return Err(ObjectStoreBuildError::InvalidConfiguration(
                        "cloud store URL must contain only a scheme and authority",
                    ));
                }
                if !(matches!(url.scheme(), "s3" | "s3a")) {
                    return Err(ObjectStoreBuildError::InvalidConfiguration(
                        "URL scheme does not match provider",
                    ));
                }
                let mut builder = if *from_env {
                    object_store::aws::AmazonS3Builder::from_env()
                } else {
                    object_store::aws::AmazonS3Builder::new()
                };
                for (key, value) in &self.options {
                    builder = builder
                        .with_config(key.parse()?, resolve_secret(value).await?.expose_secret());
                }
                if let Some(value) = region {
                    builder = builder.with_config("aws_region".parse()?, value.to_string());
                }
                if let Some(value) = endpoint {
                    builder = builder.with_config("aws_endpoint".parse()?, value.to_string());
                }
                if let Some(value) = access_key_id {
                    let value = resolve_secret(value).await?;
                    builder =
                        builder.with_config("aws_access_key_id".parse()?, value.expose_secret());
                }
                if let Some(value) = secret_access_key {
                    let value = resolve_secret(value).await?;
                    builder = builder
                        .with_config("aws_secret_access_key".parse()?, value.expose_secret());
                }
                if let Some(value) = session_token {
                    let value = resolve_secret(value).await?;
                    builder =
                        builder.with_config("aws_session_token".parse()?, value.expose_secret());
                }
                if let Some(value) = allow_http {
                    builder = builder.with_config("aws_allow_http".parse()?, value.to_string());
                }
                let store = builder.with_url(url.as_str()).build()?;
                Ok((url.clone(), std::sync::Arc::new(store)))
            }
            ObjectStoreProvider::Azure {
                url,
                from_env,
                account,
                access_key,
                sas_token,
                allow_http,
            } => {
                if !(url.path().trim_matches('/').is_empty()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.username().is_empty()
                    && url.password().is_none())
                {
                    return Err(ObjectStoreBuildError::InvalidConfiguration(
                        "cloud store URL must contain only a scheme and authority",
                    ));
                }
                if !(matches!(url.scheme(), "az" | "azure" | "abfs" | "abfss")) {
                    return Err(ObjectStoreBuildError::InvalidConfiguration(
                        "URL scheme does not match provider",
                    ));
                }
                let mut builder = if *from_env {
                    object_store::azure::MicrosoftAzureBuilder::from_env()
                } else {
                    object_store::azure::MicrosoftAzureBuilder::new()
                };
                for (key, value) in &self.options {
                    builder = builder
                        .with_config(key.parse()?, resolve_secret(value).await?.expose_secret());
                }
                if let Some(value) = account {
                    builder = builder
                        .with_config("azure_storage_account_name".parse()?, value.to_string());
                }
                if let Some(value) = access_key {
                    let value = resolve_secret(value).await?;
                    builder = builder
                        .with_config("azure_storage_account_key".parse()?, value.expose_secret());
                }
                if let Some(value) = sas_token {
                    let value = resolve_secret(value).await?;
                    builder = builder
                        .with_config("azure_storage_sas_key".parse()?, value.expose_secret());
                }
                if let Some(value) = allow_http {
                    builder = builder.with_config("azure_allow_http".parse()?, value.to_string());
                }
                let store = builder.with_url(url.as_str()).build()?;
                Ok((url.clone(), std::sync::Arc::new(store)))
            }
            ObjectStoreProvider::Gcp {
                url,
                from_env,
                service_account_path,
                service_account_key,
            } => {
                if !(url.path().trim_matches('/').is_empty()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.username().is_empty()
                    && url.password().is_none())
                {
                    return Err(ObjectStoreBuildError::InvalidConfiguration(
                        "cloud store URL must contain only a scheme and authority",
                    ));
                }
                if !(url.scheme() == "gs") {
                    return Err(ObjectStoreBuildError::InvalidConfiguration(
                        "URL scheme does not match provider",
                    ));
                }
                let mut builder = if *from_env {
                    object_store::gcp::GoogleCloudStorageBuilder::from_env()
                } else {
                    object_store::gcp::GoogleCloudStorageBuilder::new()
                };
                for (key, value) in &self.options {
                    builder = builder
                        .with_config(key.parse()?, resolve_secret(value).await?.expose_secret());
                }
                if let Some(path) = service_account_path {
                    let path = path
                        .to_str()
                        .ok_or(ObjectStoreBuildError::InvalidConfiguration(
                            "service account path must be valid UTF-8",
                        ))?;
                    builder = builder.with_config("google_service_account_path".parse()?, path);
                }
                if let Some(value) = service_account_key {
                    let value = resolve_secret(value).await?;
                    builder = builder
                        .with_config("google_service_account_key".parse()?, value.expose_secret());
                }
                let store = builder.with_url(url.as_str()).build()?;
                Ok((url.clone(), std::sync::Arc::new(store)))
            }
        }
    }
}

/// A named table within its parent object store.
/// Paths are relative to the store root; directory paths end with a slash.
#[derive(Debug, Clone, Deserialize)]
pub struct FileTableSettings {
    pub name: String,
    pub path: String,
    #[serde(flatten)]
    pub format: FileFormat,
}

/// File encoding and its read options. JSON is newline-delimited JSON.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "format", rename_all = "lowercase")]
pub enum FileFormat {
    Parquet,
    Csv { has_header: bool },
    Json,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_provider_fields_and_nested_tables()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let config: DatafusionSettings = toml::from_str(
            r#"
            [[object_stores]]
            kind = "aws"
            url = "s3://analytics"
            from_env = true
            region = "us-east-1"
            secret_access_key = "test-secret"
            options = { aws_region = "us-west-2" }
            tables = [{ name = "events", format = "parquet", path = "events/" }]
        "#,
        )?;
        let store = &config.object_stores[0];
        assert!(
            matches!(&store.provider, ObjectStoreProvider::Aws { from_env: true, region: Some(region), .. } if region == "us-east-1")
        );
        assert_eq!(store.tables[0].name, "events");
        assert!(!format!("{store:?}").contains("test-secret"));
        Ok(())
    }

    #[tokio::test]
    async fn anchors_and_resolves_store_secrets()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use serde_secret::ExposeSecret;

        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("key"), "from-file\n")?;
        std::fs::write(dir.path().join("region"), "us-west-2")?;
        let mut config: DatafusionSettings = toml::from_str(
            r#"
            [[object_stores]]
            kind = "aws"
            url = "s3://analytics"
            secret_access_key = { file = "key" }
            options = { aws_region = { file = "region" } }
        "#,
        )?;
        config.anchor_paths(dir.path());
        let store = &config.object_stores[0];
        let ObjectStoreProvider::Aws {
            secret_access_key: Some(key),
            ..
        } = &store.provider
        else {
            panic!("expected aws secret");
        };
        assert_eq!(resolve_secret(key).await?.expose_secret(), "from-file");
        assert_eq!(
            resolve_secret(&store.options["aws_region"])
                .await?
                .expose_secret(),
            "us-west-2"
        );
        Ok(())
    }

    #[tokio::test]
    async fn rejects_unknown_provider_options()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let store: ObjectStoreSettings = toml::from_str(
            r#"
            kind = "aws"
            url = "s3://analytics"
            options = { typo_region = "us-east-1" }
        "#,
        )?;
        assert!(store.build().await.is_err());
        Ok(())
    }
}

/// Failures establishing a configured object store.
#[derive(Debug, thiserror::Error)]
pub enum ObjectStoreBuildError {
    #[error("invalid object store configuration: {0}")]
    InvalidConfiguration(&'static str),
    #[error("object store directory access failed")]
    Io(#[from] std::io::Error),
    #[error("object store configuration or construction failed")]
    Store(#[from] object_store::Error),
    #[error(transparent)]
    Settings(#[from] SettingsError),
}
