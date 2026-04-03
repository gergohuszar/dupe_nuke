# Repository Guidelines

## Project Structure & Module Organization

This repository is a single Rust crate for exact image duplicate detection with a terminal UI. Main code lives in `src/`:

- `main.rs`: CLI entrypoint and startup wiring.
- `lib.rs`: crate module exports.
- `config.rs`: config parsing and path normalization.
- `cache.rs`: persistent fingerprint/full-hash cache handling.
- `duplicate.rs`: scan, grouping, hashing, and deletion logic.
- `tui.rs`: Ratatui review/apply workflow.

Top-level files:

- `duplicate-remover.toml`: example runtime config.
- `README.md`: usage and architecture notes.
- `target/`: Cargo build artifacts; do not commit generated output.

## Build, Test, and Development Commands

Use standard Cargo commands from the repository root:

- `cargo build`: build the debug binary.
- `cargo build --release`: build an optimized executable in `target/release/`.
- `cargo test`: run all unit tests embedded in `src/*.rs`.
- `cargo fmt --check`: verify Rust formatting.
- `cargo clippy --all-targets --all-features`: catch style and correctness issues before review.
- `cargo run -- --config duplicate-remover.toml C:\Photos`: run the app against a scan root.

## Coding Style & Naming Conventions

Follow default Rust style: 4-space indentation, `snake_case` for functions/modules, `PascalCase` for types, and small focused functions. Keep modules aligned with current responsibilities instead of creating generic utility files. Prefer `anyhow::Result` for fallible app flow and add tests alongside the module they cover.

## Testing Guidelines

Tests are module-local under `#[cfg(test)]` blocks in `config.rs`, `cache.rs`, `duplicate.rs`, and `tui.rs`. Name tests after observable behavior, for example `prefers_configured_folder_without_prompting`. Cover both success paths and deletion/config edge cases. Run `cargo test` before opening a PR; run `cargo test duplicate::` when iterating on scan logic.

## Commit & Pull Request Guidelines

Current history uses short, imperative commit subjects such as `init` and `add cache`. Keep commits focused and use concise lowercase summaries. Pull requests should describe the behavior change, note any config or deletion-risk implications, and include terminal screenshots when the TUI changes. Confirm `cargo fmt --check`, `cargo test`, and `cargo clippy --all-targets --all-features` pass locally.
