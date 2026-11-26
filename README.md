# Disk Usage Analyzer

A fast, interactive Rust terminal app for macOS to scan folders, visualize disk usage with a size-sorted list and colored treemap, and safely move reviewed batches of files and folders to Trash.

![Disk usage analyzer interface](screenshot.png)

## Features

- **Streaming, non-blocking scans** — browse, reveal in Finder, and move reviewed items to Trash while scanning or rescanning is still in progress.
- **List + treemap view** — color-coded rectangular treemap alongside a size-sorted directory listing (built with [Ratatui](https://docs.rs/ratatui/latest/ratatui/)).
- **Safe two-step Trash queue** — mark files and folders across any number of directories, review the full queue, and confirm before anything moves. Never empties Trash or falls back to permanent deletion.
- **Depth-first and breadth-first traversal** — default parallel depth-first scanning via [jwalk](https://docs.rs/jwalk/latest/jwalk/), or layer-by-layer breadth-first scanning with live folder quarantine to skip slow subtrees.
- **In-place subtree rescans** — refresh the current folder without losing your place, selection, or queued marks.
- **Apparent & allocated sizes** — toggle between logical file sizes and on-disk allocated blocks at any time.
- **Native macOS integration** — moves items via `NSFileManager` (no Finder scripting or Automation permissions required) and reveals items directly in Finder.

## Quick Start

Requires **macOS** and **Rust / Cargo** supporting the **2024 edition**.

```sh
# Scan a folder (depth-first by default)
cargo run --release -- "$HOME/Downloads"

# Scan breadth-first (show each depth level before descending)
cargo run --release -- --breadth-first "$HOME/Downloads"

# Or build once and run the binary directly
cargo build --release
./target/release/disk-usage-analyzer "$HOME"
```

### CLI Usage

```text
disk-usage-analyzer [--breadth-first | --depth-first] <folder>
```

- Pass exactly one folder path (quote paths containing spaces; use `--` before paths starting with `-`).
- The input path is resolved to an absolute directory first.
- Hidden files are included, and packages such as `.app` bundles are browsable as folders.
- Discovered symlinks are never followed; they appear as leaf entries marked with `@` and can be trashed themselves.

## Keybindings

| Key | Action |
| --- | --- |
| `↑` / `↓` or `k` / `j` | Move selection |
| `Home` / `End` / `PageUp` / `PageDown` | Jump through the list |
| `Enter` / `→` / `l` | Open selected folder |
| `←` / `Backspace` / `h` | Go to parent folder (within scan root) or exit queue review |
| `Space` | Mark or unmark selected item for Trash |
| `v` | Toggle full Trash queue review across all folders |
| `d` | Open Trash confirmation dialog for the queue |
| `y` / `n` / `Esc` | Confirm or cancel the Trash dialog |
| `o` | Reveal selected item in Finder (or current folder if empty) |
| `a` | Toggle apparent bytes vs. allocated bytes |
| `r` | Rescan the current folder in place |
| `b` | Toggle depth-first / breadth-first for the next rescan |
| `x` | Toggle quarantine on a folder (breadth-first mode) |
| `e` | View scan and Trash errors (`↑` / `↓` to paginate) |
| `?` | Show in-app help |
| `q` / `Ctrl-C` | Quit |

## How It Works

### Treemap

The treemap displays the current folder's immediate children (or the Trash queue in review mode), color-matched to the list:

- **Red** highlights marked items.
- **White border** marks the currently selected item.
- Very small rectangles are automatically grouped together.
- Requires a terminal at least **90 columns wide**; narrower windows show the list only.

### Trash Queue & Safety

- **No double counting**: marking a directory covers all of its descendants and replaces any existing child marks. The scan root itself cannot be marked.
- **Two-step confirmation**: press `d` to review the queue and `y` to move it to Trash. This also works during scans and rescans. If you move a folder mid-scan, the moved totals reflect the bytes counted in the view at the time of the move.
- **Identity checks**: before moving an item, both the item and its scanned ancestors are verified against their recorded device and inode. Filesystem changes can still race with a move; rescan if another app is actively reorganizing the folder.
- **Graceful failures**: failed moves remain in the queue and are logged under `e`. Successful moves update totals and the session's moved-byte counter.
- **Native macOS Trash**: uses `NSFileManager` through the [trash](https://docs.rs/trash/latest/trash/macos/index.html) crate, avoiding AppleScript and Automation prompts. On some macOS versions this API does not populate Finder's **Put Back** action, though items can still be restored by dragging them out of Trash.

### Live Rescans

Pressing `r` refreshes only the current folder and its descendants while updating ancestor totals:

- The existing view stays interactive during the rescan — you can keep navigating, revealing items in Finder, and editing the queue.
- Selection is preserved if the item still exists; if the current folder disappears, the view falls back to its nearest surviving ancestor within the refreshed subtree.
- Marks outside the rescanned subtree are untouched; marks inside it are preserved when the path and device/inode still match, and missing or replaced items are automatically unmarked with a status notice.
- If a rescan fails, the existing tree and queue remain intact.

### Traversal Modes & Quarantine

- **Depth-first** (default) enumerates directories and metadata in parallel via `jwalk`, finishing individual branches quickly.
- **Breadth-first** (`--breadth-first`) reads directories in parallel bounded batches one depth level at a time, giving an earlier top-level overview at the cost of a wider pending frontier.
- Both modes use identical size accounting. Press `b` (when idle) to switch the mode for subsequent `r` rescans.
- **Quarantine** (`x` in breadth-first mode) is a session-only scan exclusion, separate from Trash marks:
  - Skips pending reads of the folder and its descendants during the current scan and later rescans (in-flight OS directory reads may still complete).
  - Quarantined folders stay visible with `[Q]`; other skipped folders show `[skipped]`, and `~` indicates partial or cached sizes.
  - Already-scanned descendants and their queue marks are retained across rescans.
  - Press `x` again to unquarantine (an inherited quarantine must be removed on its parent), then `r` to rescan.
  - Quarantines never move files, do not apply to depth-first scans, and do not persist across restarts. Note that displayed totals reflect only scanned or cached bytes, so a marked folder with skipped descendants may contain more data than shown.

### Size Accounting & macOS Notes

- **Apparent size** sums logical file lengths. **Allocated size** sums Unix `st_blocks × 512`, including directory metadata.
- Both are estimates: hard links are counted per entry, and APFS clones, compression, snapshots, and shared blocks mean totals do not predict exact free space reclaimed. Moving items to Trash also keeps their bytes on disk until Trash is emptied in Finder.
- **Permissions**: unreadable entries record warnings (press `e` to inspect) and leave totals incomplete. Scanning protected folders may require granting your terminal access under **System Settings → Privacy & Security**.
- **Cloud files**: the scanner only enumerates directories and reads metadata; cloud placeholders are never opened or downloaded.
- **Memory & performance**: the completed tree lives in memory so navigation never re-reads the filesystem; memory usage scales with entry count. Release builds enable thin LTO and symbol stripping.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

The test suite covers hidden files, recursive totals, symlink loops, replaced ancestors, overlapping marks, partial move failures, UI rendering across terminal sizes, streaming totals, live rescans, traversal order parity, CLI flags, and quarantine behavior. All Trash move tests use a temporary mock Trash and never touch your system Trash.

## License

Licensed under the [MIT License](LICENSE).
