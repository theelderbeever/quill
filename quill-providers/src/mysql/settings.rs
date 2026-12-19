use std::path::Path;

use crate::settings::{Params, TlsSettings, anchor_secret};
use serde::Deserialize;
use serde_secret::SecretSource;

#[derive(Debug, Clone, Deserialize)]
pub struct MysqlSettings {
    /// Enables TLS when present.
    pub tls: Option<TlsSettings>,
    pub host: String,
    #[serde(default = "default_mysql_port")]
    pub port: u16,
    pub database: String,
    pub user: String,
    #[serde(default)]
    pub password: Option<SecretSource>,
    #[serde(default)]
    pub params: Params,
}

impl MysqlSettings {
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

const fn default_mysql_port() -> u16 {
    3306
}
