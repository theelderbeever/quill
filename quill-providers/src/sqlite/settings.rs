use crate::settings::Params;
use quill_core::path::ConfigPath;
use serde::{Deserialize, Deserializer, de::Error as _};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Clone, Deserialize)]
pub struct SqliteSettings {
    pub path: SqliteDatabase,
    /// Additional database files, each attached under its file stem.
    #[serde(default)]
    pub databases: Vec<ConfigPath>,
    /// How long a statement waits on a locked database before failing.
    #[serde(default = "default_busy_timeout_ms")]
    pub busy_timeout_ms: u64,
    #[serde(default)]
    pub params: Params,
}

impl SqliteSettings {
    pub const fn busy_timeout(&self) -> Duration {
        Duration::from_millis(self.busy_timeout_ms)
    }

    /// Resolve relative paths against `base`, the configuring file's directory.
    pub fn anchor_paths(&mut self, base: &Path) {
        if let SqliteDatabase::File(path) = &mut self.path {
            path.anchor(base);
        }
        for database in &mut self.databases {
            database.anchor(base);
        }
    }
}

/// The main database: a private in-memory database, written `:memory:`, or a file.
///
/// ```
/// use quill_providers::sqlite::SqliteDatabase;
/// use serde::{Deserialize, de::value::{Error, StrDeserializer}};
///
/// let db = SqliteDatabase::deserialize(StrDeserializer::<Error>::new(":memory:"))?;
/// assert_eq!(db, SqliteDatabase::Memory);
/// # Ok::<(), Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqliteDatabase {
    Memory,
    File(ConfigPath),
}

impl SqliteDatabase {
    /// SQLite's name for a private in-memory database.
    pub const MEMORY: &str = ":memory:";

    /// The database as written for display; `None` for a non-UTF-8 path.
    pub fn to_str(&self) -> Option<&str> {
        match self {
            Self::Memory => Some(Self::MEMORY),
            Self::File(path) => path.to_str(),
        }
    }
}

impl<'de> Deserialize<'de> for SqliteDatabase {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let path = PathBuf::deserialize(deserializer)?;
        if path == Path::new(Self::MEMORY) {
            return Ok(Self::Memory);
        }
        ConfigPath::new(path)
            .map(Self::File)
            .map_err(D::Error::custom)
    }
}

/// Long enough to wait out another connection's brief write lock.
const fn default_busy_timeout_ms() -> u64 {
    5000
}
