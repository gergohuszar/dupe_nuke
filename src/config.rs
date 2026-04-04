use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_CONFIG_FILE: &str = "duplicate-remover.toml";

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct AppConfig {
    #[serde(default, alias = "roots")]
    pub scan_roots: Vec<PathBuf>,
    #[serde(default)]
    pub preferred_folders: Vec<PathBuf>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_true")]
    pub byte_by_byte: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedConfig {
    scan_roots: Vec<PathBuf>,
    preferred_folders: Vec<PathBuf>,
    dry_run: bool,
    byte_by_byte: bool,
}

impl AppConfig {
    pub fn from_path(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        parse_config(&content, path)
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create config directory {}", parent.display())
                })?;
            }
        }

        let content =
            toml::to_string_pretty(self).context("failed to serialize config file content")?;
        fs::write(path, content)
            .with_context(|| format!("failed to write config file {}", path.display()))
    }

    pub fn resolve(&self, base_dir: &Path) -> Result<ResolvedConfig> {
        let scan_roots = resolve_scan_roots(base_dir, &self.scan_roots)?;
        let mut preferred_folders = self
            .preferred_folders
            .iter()
            .map(|path| normalize_path(base_dir, path))
            .collect::<Vec<_>>();

        preferred_folders.sort();
        preferred_folders.dedup();

        Ok(ResolvedConfig {
            scan_roots,
            preferred_folders,
            dry_run: self.dry_run,
            byte_by_byte: self.byte_by_byte,
        })
    }
}

impl ResolvedConfig {
    pub fn new(scan_roots: Vec<PathBuf>, preferred_folders: Vec<PathBuf>, dry_run: bool) -> Self {
        let mut scan_roots = scan_roots;
        scan_roots.sort();
        scan_roots.dedup();

        let mut preferred_folders = preferred_folders;
        preferred_folders.sort();
        preferred_folders.dedup();

        Self {
            scan_roots,
            preferred_folders,
            dry_run,
            byte_by_byte: true,
        }
    }

    pub fn byte_by_byte(&self) -> bool {
        self.byte_by_byte
    }

    pub fn scan_roots(&self) -> &[PathBuf] {
        &self.scan_roots
    }

    pub fn preferred_folders(&self) -> &[PathBuf] {
        &self.preferred_folders
    }

    pub fn dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn is_preferred(&self, path: &Path) -> bool {
        let path = normalize_runtime_path(path);
        let Some(parent) = path.parent() else {
            return false;
        };
        self.preferred_folders.iter().any(|folder| parent == folder)
    }
}

pub fn default_config_path() -> Result<PathBuf> {
    env::current_dir()
        .context("failed to determine current directory")
        .map(|dir| dir.join(DEFAULT_CONFIG_FILE))
}

pub fn load_config(path: Option<&Path>) -> Result<Option<ResolvedConfig>> {
    match path {
        Some(path) => {
            let config = AppConfig::from_path(path)?;
            let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
            Ok(Some(config.resolve(base_dir)?))
        }
        None => {
            let default_path = default_config_path()?;
            if default_path.exists() {
                let config = AppConfig::from_path(&default_path)?;
                let base_dir = default_path.parent().unwrap_or_else(|| Path::new("."));
                Ok(Some(config.resolve(base_dir)?))
            } else {
                Ok(None)
            }
        }
    }
}

const ALL_CONFIG_KEYS: &[&str] = &["scan_roots", "preferred_folders", "dry_run", "byte_by_byte"];

pub fn missing_config_keys(path: &Path) -> Vec<&'static str> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(_) => return ALL_CONFIG_KEYS.to_vec(),
    };
    let table: toml::Table = match content.parse() {
        Ok(table) => table,
        Err(_) => return ALL_CONFIG_KEYS.to_vec(),
    };
    ALL_CONFIG_KEYS
        .iter()
        .filter(|key| !table.contains_key(**key) && !(**key == "scan_roots" && table.contains_key("roots")))
        .copied()
        .collect()
}

pub fn resolve_scan_roots(base_dir: &Path, roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut resolved = Vec::with_capacity(roots.len());
    for root in roots {
        let candidate = if root.is_absolute() {
            root.to_path_buf()
        } else {
            base_dir.join(root)
        };

        let canonical = fs::canonicalize(&candidate)
            .with_context(|| format!("failed to resolve scan root {}", root.display()))?;
        let canonical = normalize_runtime_path(&canonical);
        if !canonical.is_dir() {
            anyhow::bail!("scan root is not a directory: {}", display_path(root));
        }
        resolved.push(canonical);
    }

    resolved.sort();
    resolved.dedup();
    Ok(resolved)
}

fn normalize_path(base_dir: &Path, path: &Path) -> PathBuf {
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    };

    clean_path(fs::canonicalize(&candidate).unwrap_or(candidate))
}

pub fn normalize_runtime_path(path: &Path) -> PathBuf {
    clean_path(path.to_path_buf())
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn parse_config(content: &str, path: &Path) -> Result<AppConfig> {
    match toml::from_str(content) {
        Ok(config) => Ok(config),
        Err(primary_error) => {
            let relaxed_content = escape_backslashes_in_basic_strings(content);
            if relaxed_content == content {
                Err(primary_error)
                    .with_context(|| format!("failed to parse config file {}", path.display()))
            } else {
                toml::from_str(&relaxed_content)
                    .with_context(|| format!("failed to parse config file {}", path.display()))
            }
        }
    }
}

fn escape_backslashes_in_basic_strings(content: &str) -> String {
    let mut escaped = String::with_capacity(content.len());
    let mut in_basic_string = false;

    for ch in content.chars() {
        match ch {
            '"' => {
                in_basic_string = !in_basic_string;
                escaped.push(ch);
            }
            '\\' if in_basic_string => {
                escaped.push('\\');
                escaped.push('\\');
            }
            _ => escaped.push(ch),
        }
    }

    escaped
}

#[cfg(windows)]
fn clean_path(path: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(drive) => {
                let mut cleaned = PathBuf::from(format!("{}:\\", drive as char));
                for component in components {
                    cleaned.push(component.as_os_str());
                }
                cleaned
            }
            Prefix::VerbatimUNC(server, share) => {
                let mut cleaned = PathBuf::from(format!(
                    r"\\{}\{}",
                    server.to_string_lossy(),
                    share.to_string_lossy()
                ));
                for component in components {
                    cleaned.push(component.as_os_str());
                }
                cleaned
            }
            _ => path,
        },
        _ => path,
    }
}

#[cfg(not(windows))]
fn clean_path(path: PathBuf) -> PathBuf {
    path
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
            scan_roots: Vec::new(),
            preferred_folders: vec![PathBuf::from("keep")],
            dry_run: false,
            ..Default::default()
        };
        let resolved = config.resolve(temp.path()).unwrap();

        assert_eq!(resolved.preferred_folders(), &[preferred]);
    }

    #[test]
    fn explicit_config_file_is_loaded() {
        let temp = tempdir().unwrap();
        let keep_dir = temp.path().join("keep");
        fs::create_dir_all(&keep_dir).unwrap();

        let config_path = temp.path().join("duplicate-remover.toml");
        fs::write(
            &config_path,
            "scan_roots = [\"scan\"]\npreferred_folders = [\"keep\"]\ndry_run = true\n",
        )
        .unwrap();
        fs::create_dir_all(temp.path().join("scan")).unwrap();

        let resolved = load_config(Some(&config_path)).unwrap().unwrap();

        assert_eq!(resolved.preferred_folders(), &[keep_dir]);
        assert_eq!(resolved.scan_roots(), &[temp.path().join("scan")]);
        assert!(resolved.dry_run());
    }

    #[test]
    #[cfg(windows)]
    fn windows_backslash_paths_in_basic_strings_are_accepted() {
        let temp = tempdir().unwrap();
        let keep_dir = temp.path().join("keep");
        fs::create_dir_all(&keep_dir).unwrap();

        let config_path = temp.path().join("duplicate-remover.toml");
        let windows_path = keep_dir.to_string_lossy().replace('/', "\\");
        let content = format!("preferred_folders = [\n  \"{}\"\n]\n", windows_path);
        fs::write(&config_path, content).unwrap();

        let resolved = load_config(Some(&config_path)).unwrap().unwrap();

        assert_eq!(resolved.preferred_folders(), &[keep_dir]);
    }

    #[test]
    #[cfg(windows)]
    fn preferred_check_handles_verbatim_runtime_paths() {
        let config = ResolvedConfig::new(
            Vec::new(),
            vec![PathBuf::from(r"C:\Users\huszi\Pictures\keep")],
            false,
        );

        assert!(config.is_preferred(Path::new(r"\\?\C:\Users\huszi\Pictures\keep\image.jpg")));
    }

    #[test]
    fn resolve_relative_scan_roots_against_config_directory() {
        let temp = tempdir().unwrap();
        let scan_root = temp.path().join("scan");
        fs::create_dir_all(&scan_root).unwrap();

        let config = AppConfig {
            scan_roots: vec![PathBuf::from("scan")],
            preferred_folders: Vec::new(),
            dry_run: false,
            ..Default::default()
        };

        let resolved = config.resolve(temp.path()).unwrap();

        assert_eq!(resolved.scan_roots(), &[scan_root]);
    }

    #[test]
    fn missing_default_config_returns_none() {
        let temp = tempdir().unwrap();
        let original_dir = env::current_dir().unwrap();
        env::set_current_dir(temp.path()).unwrap();

        let loaded = load_config(None).unwrap();

        env::set_current_dir(original_dir).unwrap();

        assert!(loaded.is_none());
    }

    #[test]
    fn save_to_path_roundtrips_new_fields() {
        let temp = tempdir().unwrap();
        let scan_root = temp.path().join("scan");
        fs::create_dir_all(&scan_root).unwrap();
        let config_path = temp.path().join("duplicate-remover.toml");

        let config = AppConfig {
            scan_roots: vec![PathBuf::from("scan")],
            preferred_folders: vec![PathBuf::from("keep")],
            dry_run: true,
            ..Default::default()
        };

        config.save_to_path(&config_path).unwrap();
        let resolved = load_config(Some(&config_path)).unwrap().unwrap();

        assert_eq!(resolved.scan_roots(), &[scan_root]);
        assert_eq!(resolved.preferred_folders(), &[temp.path().join("keep")]);
        assert!(resolved.dry_run());
    }
}
