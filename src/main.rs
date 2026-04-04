use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use duplicate_remover::config::{default_config_path, load_config, missing_config_keys, resolve_scan_roots};
use duplicate_remover::tui;

#[derive(Debug, Parser)]
#[command(
    author,
    version,
    about = "Exact image duplicate remover with a terminal review UI"
)]
struct Cli {
    #[arg(value_name = "PATH")]
    roots: Vec<PathBuf>,

    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    #[arg(long)]
    dry_run: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = resolve_config_path(cli.config.as_deref())?;
    let mut config = load_config(cli.config.as_deref())?.unwrap_or_default();

    let missing = missing_config_keys(&config_path);
    if cli.roots.is_empty() && (config.scan_roots().is_empty() || !missing.is_empty()) {
        config = tui::run_setup_wizard(config_path.clone(), &config, &missing)?;
    }

    let roots = if cli.roots.is_empty() {
        config.scan_roots().to_vec()
    } else {
        resolve_cli_roots(&cli.roots)?
    };
    if roots.is_empty() {
        anyhow::bail!("no scan roots configured");
    }

    let cache_path = resolve_cache_path(&config_path)?;
    let dry_run = cli.dry_run || config.dry_run();
    tui::run(roots, config, cache_path, dry_run)
}

fn resolve_cli_roots(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let base_dir = std::env::current_dir().context("failed to determine current directory")?;
    resolve_scan_roots(&base_dir, roots)
}

fn resolve_config_path(path: Option<&Path>) -> Result<PathBuf> {
    match path {
        Some(path) => Ok(path.to_path_buf()),
        None => default_config_path(),
    }
}

fn resolve_cache_path(config_path: &Path) -> Result<PathBuf> {
    let base_dir = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(base_dir.join("duplicate-remover-cache.toml"))
}
