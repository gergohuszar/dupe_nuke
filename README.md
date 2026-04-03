# Duplicate Remover

Exact image duplicate remover written in Rust. It only marks files as duplicates when they match byte-for-byte.

## Architecture

- `src/config.rs`: loads `duplicate-remover.toml` and resolves preferred folders.
- `src/cache.rs`: stores persistent fingerprint and full-hash scan caches.
- `src/duplicate.rs`: discovers image files, groups by size, fingerprints and hashes candidate files in parallel, then verifies hash matches byte-for-byte before marking duplicates.
- `src/tui.rs`: runs a Ratatui interface with scan progress, duplicate review, and deletion.
- `src/main.rs`: parses CLI arguments and launches the TUI.

## Crates

- `ignore`: recursive filesystem walking.
- `rayon`: parallel hashing and metadata loading.
- `blake3`: fast content hashing.
- `bincode`: binary cache persistence.
- `ratatui` + `crossterm`: terminal UI.
- `serde` + `toml`: config parsing.
- `clap`: CLI argument parsing.
- `anyhow`: error handling.

## Config Format

`duplicate-remover.toml`

```toml
scan_roots = [
  "C:/Photos",
  "D:/Archive",
]

dry_run = true

preferred_folders = [
  "C:/Photos/Keep",
  "D:/Archive/Favorites",
]
```

`scan_roots` replaces the old requirement to pass paths on every launch. Relative paths are resolved from the config file directory. `dry_run = true` keeps the review/apply flow in simulation mode until you disable it.

On Windows you can use any of these forms:

```toml
preferred_folders = [
  "C:\\Photos\\Keep",
  'G:\képek\család',
]
```

The loader also accepts common Windows-style backslash paths in double-quoted strings for convenience.

## Detection Flow

1. Discover files with supported image extensions.
2. Group them by file size.
3. Fingerprint only size-collision candidates in parallel.
4. Hash only fingerprint-collision candidates in parallel.
5. Group by `(size, blake3 hash)`.
6. Verify each matching hash group byte-for-byte before treating it as an exact duplicate group.
7. Choose a default keep target:
   - one preferred-folder file wins automatically
   - multiple preferred-folder files require explicit user choice
   - otherwise the first sorted path is kept by default

## Cache

- The tool keeps a persistent scan cache next to the config file, or next to the current working directory when no config file is provided.
- Two binary cache files are used:
  - `duplicate-remover-cache-fingerprint.bin`
  - `duplicate-remover-cache-full-hash.bin`
- The cache is keyed by normalized path, file size, and modified timestamp.
- Existing legacy TOML cache content is migrated on load automatically.
- Only files at or above `256 KB` are cached for fingerprint/full-hash reuse.

## TUI

- Setup view: if no scan path is passed and no effective config exists, the session starts with a config wizard and writes `duplicate-remover.toml`.
- Scan view: progress gauge plus discovery, fingerprinting, hashing, and verification counters.
- Review view: browse duplicate groups, inspect each file, and choose which file to keep.
- Apply view: press `a` to delete every non-kept duplicate after all required choices are resolved.
- Dry-run apply view: press `a` to simulate deletion without removing any files.

## Testing

- Config loading and relative preferred-folder resolution.
- Windows path handling and verbatim path normalization.
- Cache roundtrip and legacy cache loading.
- Cache hit/miss behavior for fingerprint and full-hash stages.
- Preferred-folder selection behavior.
- Multiple preferred-folder collisions requiring user input.
- Same-size but different-content files staying out of duplicate groups.
- Deletion removing only non-kept files.
- Dry-run reporting without removing files.

## Usage

```powershell
cargo run -- --config duplicate-remover.toml
```

Dry run:

```powershell
cargo run -- --dry-run --config duplicate-remover.toml
```

First run without a config file:

```powershell
cargo run
```

This opens the TUI setup wizard, asks for scan paths and dry-run mode, saves `duplicate-remover.toml`, then starts scanning.

Release build:

```powershell
cargo build --release
.\target\release\duplicate_remover.exe --config duplicate-remover.toml
```
