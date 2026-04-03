use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use duplicate_remover::config::{load_config, normalize_runtime_path};
use duplicate_remover::tui;

#[derive(Debug, Parser)]
#[command(
    author,
    version,
    about = "Exact image duplicate remover with a terminal review UI"
)]
struct Cli {
    #[arg(value_name = "PATH", default_value = ".", num_args = 1..)]
    roots: Vec<PathBuf>,

    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    #[arg(long)]
    dry_run: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let roots = resolve_roots(&cli.roots)?;
    let config = load_config(cli.config.as_deref())?;
    let cache_path = resolve_cache_path(cli.config.as_deref())?;
    tui::run(roots, config, cache_path, cli.dry_run)
}

fn resolve_roots(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut resolved = Vec::with_capacity(roots.len());
    for root in roots {
        let canonical = fs::canonicalize(root)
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

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn resolve_cache_path(config_path: Option<&Path>) -> Result<PathBuf> {
    let base_dir = match config_path {
        Some(path) => path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        None => std::env::current_dir().context("failed to determine current directory")?,
    };

    Ok(base_dir.join("duplicate-remover-cache.toml"))
}
