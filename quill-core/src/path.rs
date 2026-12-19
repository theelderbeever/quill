//! Filesystem paths written in configuration files.
use std::{
    ops::Deref,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Deserializer, de::Error as _};

/// A configured path whose leading `~` component has been expanded to the
/// home directory. `~user` is not expanded.
///
/// Relative paths stay relative until [`anchor`](Self::anchor) joins them onto
/// the directory of the file that configured them.
///
/// ```
/// use std::path::Path;
/// use quill_core::path::ConfigPath;
///
/// let mut path = ConfigPath::new("certs/ca.pem")?;
/// path.anchor(Path::new("/etc/quill"));
/// assert_eq!(&*path, Path::new("/etc/quill/certs/ca.pem"));
///
/// let mut absolute = ConfigPath::new("/run/ca.pem")?;
/// absolute.anchor(Path::new("/etc/quill"));
/// assert_eq!(&*absolute, Path::new("/run/ca.pem"));
///
/// let home = ConfigPath::new("~/ca.pem")?;
/// assert!(home.is_absolute());
/// # Ok::<(), quill_core::path::HomeDirUnknown>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPath(PathBuf);

/// A path starts with `~`, but the home directory could not be determined.
#[derive(Debug, thiserror::Error)]
#[error("cannot expand `~` in `{}`: home directory is unknown", .0.display())]
pub struct HomeDirUnknown(PathBuf);

impl ConfigPath {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, HomeDirUnknown> {
        let path = path.into();
        // `strip_prefix` matches whole components, so `~user` is left alone.
        let Ok(rest) = path.strip_prefix("~") else {
            return Ok(Self(path));
        };
        match std::env::home_dir().filter(|home| !home.as_os_str().is_empty()) {
            Some(home) => Ok(Self(home.join(rest))),
            None => Err(HomeDirUnknown(path)),
        }
    }

    /// Join a relative path onto `base`; absolute paths are unchanged.
    pub fn anchor(&mut self, base: &Path) {
        if self.0.is_relative() {
            self.0 = base.join(&self.0);
        }
    }
}

impl Deref for ConfigPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for ConfigPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ConfigPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(PathBuf::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_only_a_leading_tilde_component() {
        let home = std::env::home_dir().unwrap();
        let expand = |p: &str| ConfigPath::new(p).unwrap().0;
        assert_eq!(expand("~"), home);
        assert_eq!(expand("~/a/b"), home.join("a/b"));
        assert_eq!(expand("~user/a"), Path::new("~user/a"));
        assert_eq!(expand("a/~/b"), Path::new("a/~/b"));
        assert_eq!(expand("rel"), Path::new("rel"));
    }

    #[test]
    fn deserializes_with_expansion() {
        #[derive(Deserialize)]
        struct Config {
            path: ConfigPath,
        }
        let config: Config = toml::from_str(r#"path = "~/x""#).unwrap();
        assert_eq!(&*config.path, std::env::home_dir().unwrap().join("x"));
    }
}
