# Duplicate Remover

Exact image duplicate remover written in Rust. It only marks files as duplicates when they match byte-for-byte.

## Architecture

- `src/config.rs`: loads `duplicate-remover.toml` and resolves preferred folders.
- `src/duplicate.rs`: discovers image files, groups by size, hashes candidate files in parallel, then verifies hash matches byte-for-byte before marking duplicates.
- `src/tui.rs`: runs a Ratatui interface with scan progress, duplicate review, and deletion.
- `src/main.rs`: parses CLI arguments and launches the TUI.

## Crates

- `ignore`: recursive filesystem walking.
- `rayon`: parallel hashing and metadata loading.
- `blake3`: fast content hashing.
- `ratatui` + `crossterm`: terminal UI.
- `serde` + `toml`: config parsing.
- `clap`: CLI argument parsing.
- `anyhow`: error handling.

## Config Format

`duplicate-remover.toml`

```toml
preferred_folders = [
  "C:/Photos/Keep",
  "D:/Archive/Favorites",
]
```

Relative paths are resolved from the config file directory.

## Detection Flow

1. Discover files with supported image extensions.
2. Group them by file size.
3. Hash only size-collision candidates in parallel.
4. Group by `(size, blake3 hash)`.
5. Verify each matching hash group byte-for-byte before treating it as an exact duplicate group.
6. Choose a default keep target:
   - one preferred-folder file wins automatically
   - multiple preferred-folder files require explicit user choice
   - otherwise the first sorted path is kept by default

## TUI

- Scan view: progress gauge plus discovery, hashing, and verification counters.
- Review view: browse duplicate groups, inspect each file, and choose which file to keep.
- Apply view: press `a` to delete every non-kept duplicate after all required choices are resolved.

## Testing

- Config loading and relative preferred-folder resolution.
- Preferred-folder selection behavior.
- Multiple preferred-folder collisions requiring user input.
- Same-size but different-content files staying out of duplicate groups.
- Deletion removing only non-kept files.

## Usage

```powershell
cargo run -- --config duplicate-remover.toml C:\Photos
```
