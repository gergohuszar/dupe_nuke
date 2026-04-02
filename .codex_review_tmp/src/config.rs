use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_CONFIG_FILE: &str = "duplicate-remover.toml";

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct AppConfig {
    #[serde(default)]
    pub preferred_folders: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedConfig {
    preferred_folders: Vec<PathBuf>,
}

impl AppConfig {
    pub fn from_path(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        toml::from_str(&content)
            .with_context(|| format!("failed to parse config file {}", path.display()))
    }

    pub fn resolve(&self, base_dir: &Path) -> ResolvedConfig {
        let mut preferred_folders = self
            .preferred_folders
            .iter()
            .map(|path| normalize_path(base_dir, path))
            .collect::<Vec<_>>();

        preferred_folders.sort();
        preferred_folders.dedup();

        ResolvedConfig { preferred_folders }
    }
}

impl ResolvedConfig {
    pub fn preferred_folders(&self) -> &[PathBuf] {
        &self.preferred_folders
    }

    pub fn is_preferred(&self, path: &Path) -> bool {
        self.preferred_folders.iter().any(|folder| path.starts_with(folder))
    }
}

pub fn load_config(path: Option<&Path>) -> Result<ResolvedConfig> {
    match path {
        Some(path) => {
            let config = AppConfig::from_path(path)?;
            let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
            Ok(config.resolve(base_dir))
        }
        None => {
            let default_path = env::current_dir()
                .context("failed to determine current directory")?
                .join(DEFAULT_CONFIG_FILE);
            if default_path.exists() {
                let config = AppConfig::from_path(&default_path)?;
                let base_dir = default_path.parent().unwrap_or_else(|| Path::new("."));
                Ok(config.resolve(base_dir))
            } else {
                Ok(ResolvedConfig::default())
            }
        }
    }
}

fn normalize_path(base_dir: &Path, path: &Path) -> PathBuf {
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    };

    fs::canonicalize(&candidate).unwrap_or(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolve_relative_preferred_folders_against_config_directory() {
        let temp = tempdir().unwrap();
        let preferred = temp.path().join("keep");
        fs::create_dir_all(&preferred).unwrap();

        let config = AppConfig {
            preferred_folders: vec![PathBuf::from("keep")],
        };
        let resolved = config.resolve(temp.path());

        assert_eq!(resolved.preferred_folders(), &[preferred]);
    }

    #[test]
    fn explicit_config_file_is_loaded() {
        let temp = tempdir().unwrap();
        let keep_dir = temp.path().join("keep");
        fs::create_dir_all(&keep_dir).unwrap();

        let config_path = temp.path().join("duplicate-remover.toml");
        fs::write(&config_path, "preferred_folders = [\"keep\"]\n").unwrap();

        let resolved = load_config(Some(&config_path)).unwrap();

        assert_eq!(resolved.preferred_folders(), &[keep_dir]);
    }
}
