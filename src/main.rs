mod scan;
mod ui;
use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use scan::{Quarantine, ScanOrder, Tree};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

struct App {
    tree: Option<Tree>,
    rescanning: Option<usize>,
    scanning: bool,
    scan_order: ScanOrder,
    quarantine: Quarantine,
    folder: usize,
    selected: usize,
    marked: BTreeSet<usize>,
    moved_during_scan: BTreeSet<PathBuf>,
    allocated: bool,
    review: bool,
    confirm: bool,
    help: bool,
    errors: bool,
    warning_page: usize,
    moved_logical: u64,
    moved_allocated: u64,
    moved_items: usize,
    status: String,
}
impl App {
    fn new() -> Self {
        Self {
            tree: None,
            rescanning: None,
            scanning: false,
            scan_order: ScanOrder::DepthFirst,
            quarantine: Quarantine::default(),
            folder: 0,
            selected: 0,
            marked: BTreeSet::new(),
            moved_during_scan: BTreeSet::new(),
            allocated: false,
            review: false,
            confirm: false,
            help: false,
            errors: false,
            warning_page: 0,
            moved_logical: 0,
            moved_allocated: 0,
            moved_items: 0,
            status: String::new(),
        }
    }
    fn entries(&self) -> Vec<usize> {
        let Some(tree) = &self.tree else {
            return vec![];
        };
        let mut ids: Vec<_> = if self.review {
            self.marked.iter().copied().collect()
        } else {
            tree.nodes[self.folder]
                .children
                .iter()
                .copied()
                .filter(|&i| !tree.nodes[i].removed)
                .collect()
        };
        ids.sort_by(|&a, &b| {
            tree.nodes[b]
                .size(self.allocated)
                .cmp(&tree.nodes[a].size(self.allocated))
                .then_with(|| tree.nodes[a].path.cmp(&tree.nodes[b].path))
        });
        ids
    }
    fn marked(&self, id: usize) -> bool {
        self.tree
            .as_ref()
            .is_some_and(|t| self.marked.iter().any(|&m| t.ancestor(m, id)))
    }
    fn toggle(&mut self, id: usize) {
        let tree = self.tree.as_ref().unwrap();
        if self.marked.remove(&id) {
            return;
        }
        if self.marked.iter().any(|&m| tree.ancestor(m, id)) {
            self.status = "Already covered by a marked parent; unmark that parent first".into();
            return;
        }
        self.marked.retain(|&m| !tree.ancestor(id, m));
        self.marked.insert(id);
    }
    fn toggle_quarantine(&mut self, id: usize) {
        if self.scan_order != ScanOrder::BreadthFirst {
            self.status =
                "Quarantine applies to breadth-first scans; press b after scanning to switch"
                    .into();
            return;
        }
        let node = &self.tree.as_ref().unwrap().nodes[id];
        if !node.directory {
            self.status = "Only folders can be quarantined".into();
            return;
        }
        if self.quarantine.blocked(&node.path) && !self.quarantine.contains(&node.path) {
            self.status = "Covered by a quarantined parent; unquarantine that parent first".into();
            return;
        }
        let blocked = self.quarantine.toggle(&node.path);
        self.status = if blocked {
            "Folder quarantined: pending reads skipped; cached sizes may be incomplete".into()
        } else {
            "Folder unquarantined: rescan with r to read previously skipped contents".into()
        };
    }
    fn queued(&self) -> u64 {
        self.tree.as_ref().map_or(0, |t| {
            self.marked
                .iter()
                .map(|&i| t.nodes[i].size(self.allocated))
                .sum()
        })
    }
    fn append_scan_entries(&mut self, nodes: Vec<scan::Node>) {
        let selected = self.entries().get(self.selected).copied();
        let tree = self.tree.get_or_insert_with(|| Tree {
            nodes: Vec::new(),
            warnings: Vec::new(),
        });
        tree.append_scanned(nodes);
        if let Some(id) = selected
            && let Some(index) = self.entries().iter().position(|&i| i == id)
        {
            self.selected = index;
        }
    }
    fn apply_rescan(&mut self, target: usize, mut fresh: Tree) {
        let selection = self
            .entries()
            .get(self.selected)
            .map(|&id| self.tree.as_ref().unwrap().nodes[id].path.clone());
        let previous_selection = self.selected;
        let tree = self.tree.as_mut().unwrap();
        let affected: BTreeSet<_> = self
            .marked
            .iter()
            .copied()
            .filter(|&id| tree.ancestor(target, id))
            .collect();
        let mut lineage = vec![self.folder];
        while let Some(p) = tree.nodes[*lineage.last().unwrap()].parent {
            lineage.push(p);
        }
        let in_subtree = tree.ancestor(target, self.folder);
        fresh.retain_skipped_cache(tree);
        let remap = tree.replace_subtree(target, fresh);
        if in_subtree {
            self.folder = lineage
                .into_iter()
                .find_map(|id| {
                    if id == target {
                        Some(target)
                    } else {
                        remap.get(&id).copied()
                    }
                })
                .unwrap_or(target);
        }
        let mut dropped = 0;
        self.marked = self
            .marked
            .iter()
            .filter_map(|&id| {
                if !affected.contains(&id) {
                    Some(id)
                } else if let Some(&new_id) = remap.get(&id) {
                    Some(new_id)
                } else {
                    dropped += 1;
                    None
                }
            })
            .collect();
        let entries = self.entries();
        self.selected = selection
            .and_then(|path| {
                entries
                    .iter()
                    .position(|&id| self.tree.as_ref().unwrap().nodes[id].path == path)
            })
            .unwrap_or_else(|| previous_selection.min(entries.len().saturating_sub(1)));
        self.status = if dropped == 0 {
            "Current folder refreshed; queue preserved".into()
        } else {
            format!("Current folder refreshed; {dropped} missing or replaced queue items unmarked")
        };
    }
    fn complete_scan(&mut self, result: Result<Tree>) -> Result<()> {
        self.scanning = false;
        let moved = std::mem::take(&mut self.moved_during_scan);
        let result = result.map(|mut tree| {
            if !moved.is_empty() {
                tree.remove_paths(&moved);
            }
            tree
        });
        if let Some(target) = self.rescanning.take() {
            match result.and_then(|tree| {
                self.tree.as_ref().unwrap().validate(target)?;
                Ok(tree)
            }) {
                Ok(tree) => {
                    self.apply_rescan(target, tree);
                    if self.marked.is_empty() {
                        self.confirm = false;
                    }
                }
                Err(error) => {
                    self.status = format!("Rescan failed; view and queue kept: {error:#}")
                }
            }
        } else {
            let mut tree = result?;
            if let Some(partial) = self.tree.take() {
                tree.warnings.extend(partial.warnings);
            }
            self.status = format!(
                "Scan complete: {} entries, {} warnings",
                tree.nodes.len(),
                tree.warnings.len()
            );
            self.tree = Some(tree);
        }
        Ok(())
    }
    fn reveal_in_finder(&mut self, id: usize) {
        let path = &self.tree.as_ref().unwrap().nodes[id].path;
        self.status = match reveal_in_finder(path) {
            Ok(()) => format!("Revealed in Finder: {}", path.display()),
            Err(error) => format!("Could not open Finder: {error:#}"),
        };
    }
    fn trash(&mut self) {
        let mut context = trash::TrashContext::default();
        #[cfg(target_os = "macos")]
        {
            use trash::macos::{DeleteMethod, TrashContextExtMacos};
            context.set_delete_method(DeleteMethod::NsFileManager);
        }
        self.trash_with(|path| context.delete(path).map_err(Into::into));
    }
    fn confirm_trash(&mut self) {
        if !self.marked.is_empty() {
            self.confirm = true;
            self.review = true;
            self.selected = 0;
        }
    }
    fn trash_with(&mut self, mut move_item: impl FnMut(&std::path::Path) -> Result<()>) {
        let ids: Vec<_> = self.marked.iter().copied().collect();
        let tree = self.tree.as_mut().unwrap();
        let mut failures = Vec::new();
        let mut success = 0;
        for id in ids {
            let node = &tree.nodes[id];
            match tree.validate(id).and_then(|()| move_item(&node.path)) {
                Ok(()) => {
                    self.moved_logical = self.moved_logical.saturating_add(node.logical);
                    self.moved_allocated = self.moved_allocated.saturating_add(node.allocated);
                    self.moved_items += 1;
                    success += 1;
                    if self.scanning {
                        self.moved_during_scan.insert(node.path.clone());
                    }
                    tree.remove(id);
                    self.marked.remove(&id);
                }
                Err(e) => failures.push(format!("{}: {e}", node.path.display())),
            }
        }
        while tree.nodes[self.folder].removed {
            self.folder = tree.nodes[self.folder].parent.unwrap_or(0);
        }
        self.selected = 0;
        self.confirm = false;
        self.status = if failures.is_empty() {
            format!("Moved {success} items to Trash. Empty Trash in Finder to reclaim space.")
        } else {
            format!(
                "Moved {success}; {} failed. Press e for details.",
                failures.len()
            )
        };
        tree.warnings.extend(failures);
    }
}

enum ScanUpdate {
    Entries(Vec<scan::Node>),
    Complete(Result<Tree>),
}
fn start_scan(
    path: PathBuf,
    progress: Arc<AtomicUsize>,
    stream: bool,
    order: ScanOrder,
    quarantine: Quarantine,
) -> mpsc::Receiver<ScanUpdate> {
    progress.store(0, Ordering::Relaxed);
    // Bound queued batches to keep memory and cancellation responsive.
    let (tx, rx) = mpsc::sync_channel(8);
    std::thread::spawn(move || {
        let mut batch = Vec::new();
        let mut last = std::time::Instant::now();
        let result = scan::scan_with_quarantine(&path, progress, order, quarantine, |node| {
            if !stream {
                return;
            }
            let Some(node) = node else {
                if !batch.is_empty() {
                    let _ = tx.send(ScanUpdate::Entries(std::mem::take(&mut batch)));
                }
                last = std::time::Instant::now();
                return;
            };
            batch.push(node.clone());
            if node.parent.is_none()
                || batch.len() >= 512
                || last.elapsed() >= Duration::from_millis(100)
            {
                let _ = tx.send(ScanUpdate::Entries(std::mem::take(&mut batch)));
                last = std::time::Instant::now();
            }
        });
        if !batch.is_empty() {
            let _ = tx.send(ScanUpdate::Entries(batch));
        }
        let _ = tx.send(ScanUpdate::Complete(result));
    });
    rx
}
fn parse_args(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<Option<(PathBuf, ScanOrder)>> {
    let mut path = None;
    let mut order = ScanOrder::DepthFirst;
    let mut literal = false;
    for arg in args {
        if !literal {
            if arg == "--help" || arg == "-h" {
                return Ok(None);
            }
            if arg == "--breadth-first" {
                order = ScanOrder::BreadthFirst;
                continue;
            }
            if arg == "--depth-first" {
                order = ScanOrder::DepthFirst;
                continue;
            }
            if arg == "--" {
                literal = true;
                continue;
            }
            anyhow::ensure!(
                !arg.to_string_lossy().starts_with('-'),
                "Unknown option: {}",
                arg.to_string_lossy()
            );
        }
        anyhow::ensure!(path.is_none(), "Expected one folder argument");
        path = Some(PathBuf::from(arg));
    }
    Ok(path.map(|path| (path, order)))
}
fn main() -> Result<()> {
    let Some((path, order)) = parse_args(std::env::args_os().skip(1))? else {
        println!(
            "Usage: disk-usage-analyzer [--breadth-first | --depth-first] <folder>\n\nDefault: depth-first. Breadth-first lists each depth before descending.\n\n↑/↓ or j/k: select   Enter/→/l: open folder   ←/h/Backspace: parent\nSpace: mark/unmark   v: review queue   d: confirm move to Trash\no: reveal in Finder   a: size mode   r: rescan current folder\nb: switch order for next rescan   x: quarantine folder (breadth-first)   e: errors   ?: help   q: quit\n\nSymlinks are never followed. Trash is not emptied by this app."
        );
        return Ok(());
    };
    // Canonicalize only the input; discovered symlinks remain leaf entries.
    let root = std::fs::canonicalize(path).context("Cannot resolve input folder")?;
    anyhow::ensure!(root.is_dir(), "Input must be a folder");
    anyhow::ensure!(
        std::io::IsTerminal::is_terminal(&std::io::stdout())
            && std::io::IsTerminal::is_terminal(&std::io::stdin()),
        "Run this interactive app in a terminal"
    );
    let progress = Arc::new(AtomicUsize::new(0));
    let mut app = App::new();
    let mut receiver = Some(start_scan(
        root.clone(),
        progress.clone(),
        true,
        order,
        app.quarantine.clone(),
    ));
    app.scanning = true;
    app.scan_order = order;
    let mut terminal = ratatui::init();
    let outcome = run(&mut terminal, &mut app, &root, &progress, &mut receiver);
    ratatui::restore();
    outcome
}
fn run(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    root: &std::path::Path,
    progress: &Arc<AtomicUsize>,
    receiver: &mut Option<mpsc::Receiver<ScanUpdate>>,
) -> Result<()> {
    loop {
        // Limit work per frame so input is serviced even during a fast scan.
        for _ in 0..8 {
            let Some(rx) = receiver.as_ref() else {
                break;
            };
            match rx.try_recv() {
                Ok(ScanUpdate::Entries(nodes)) => app.append_scan_entries(nodes),
                Ok(ScanUpdate::Complete(result)) => {
                    app.complete_scan(result)?;
                    *receiver = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    app.complete_scan(Err(anyhow::anyhow!("Scan worker stopped unexpectedly")))?;
                    *receiver = None;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        terminal.draw(|frame| ui::draw(frame, app, root, progress.load(Ordering::Relaxed)))?;
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if app.confirm {
            match key.code {
                KeyCode::Char('y') => app.trash(),
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => app.confirm = false,
                _ => {}
            }
            continue;
        }
        if app.errors {
            let pages = app
                .tree
                .as_ref()
                .map_or(0, |t| t.warnings.len().saturating_sub(1) / 10);
            match key.code {
                KeyCode::Down | KeyCode::PageDown | KeyCode::Char('j') => {
                    app.warning_page = (app.warning_page + 1).min(pages)
                }
                KeyCode::Up | KeyCode::PageUp | KeyCode::Char('k') => {
                    app.warning_page = app.warning_page.saturating_sub(1)
                }
                _ => app.errors = false,
            }
            continue;
        }
        if app.help {
            app.help = false;
            continue;
        }
        if key.code == KeyCode::Char('q')
            || (key.code == KeyCode::Char('c')
                && key.modifiers.contains(event::KeyModifiers::CONTROL))
        {
            break;
        }
        if key.code == KeyCode::Char('?') {
            app.help = true;
            continue;
        }
        if app.tree.is_none() {
            continue;
        }
        let entries = app.entries();
        app.selected = app.selected.min(entries.len().saturating_sub(1));
        let id = entries.get(app.selected).copied();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                app.selected = (app.selected + 1).min(entries.len().saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => app.selected = app.selected.saturating_sub(1),
            KeyCode::Home => app.selected = 0,
            KeyCode::End => app.selected = entries.len().saturating_sub(1),
            KeyCode::PageDown => {
                app.selected = (app.selected + 15).min(entries.len().saturating_sub(1))
            }
            KeyCode::PageUp => app.selected = app.selected.saturating_sub(15),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(id) = id
                    && app.tree.as_ref().unwrap().nodes[id].directory
                {
                    app.folder = id;
                    app.selected = 0;
                    app.review = false;
                }
            }
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => {
                if app.review {
                    app.review = false;
                } else if let Some(p) = app.tree.as_ref().unwrap().nodes[app.folder].parent {
                    app.folder = p;
                }
                app.selected = 0;
            }
            KeyCode::Char(' ') => {
                if let Some(id) = id {
                    app.toggle(id);
                }
            }
            KeyCode::Char('x') => app.toggle_quarantine(id.unwrap_or(app.folder)),
            KeyCode::Char('o') => app.reveal_in_finder(id.unwrap_or(app.folder)),
            KeyCode::Char('v') => {
                app.review = !app.review;
                app.selected = 0;
            }
            KeyCode::Char('d') => app.confirm_trash(),
            KeyCode::Char('a') => {
                app.allocated = !app.allocated;
                app.selected = 0;
            }
            KeyCode::Char('e') => {
                app.errors = true;
                app.warning_page = 0;
            }
            KeyCode::Char('b') => {
                if app.scanning {
                    app.status = "Finish scanning before switching traversal order".into();
                } else {
                    app.scan_order.toggle();
                    app.status = format!(
                        "Next rescan: {} · press r to refresh this folder",
                        app.scan_order.label()
                    );
                }
            }
            KeyCode::Char('r') if app.scanning => {
                app.status = "A scan is already running; you can keep browsing and marking".into()
            }
            KeyCode::Char('r') => {
                let tree = app.tree.as_ref().unwrap();
                match tree.validate(app.folder) {
                    Ok(()) => {
                        app.rescanning = Some(app.folder);
                        app.scanning = true;
                        app.status = "Rescanning current folder; queue preserved".into();
                        *receiver = Some(start_scan(
                            tree.nodes[app.folder].path.clone(),
                            progress.clone(),
                            false,
                            app.scan_order,
                            app.quarantine.clone(),
                        ));
                    }
                    Err(error) => app.status = format!("Cannot rescan current folder: {error:#}"),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn reveal_in_finder(path: &std::path::Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("/usr/bin/open")
            .arg("-R")
            .arg(path)
            .output()
            .context("Could not launch /usr/bin/open")?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        anyhow::bail!("Finder is only available on macOS")
    }
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queue_collapses_nested_marks_and_totals() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("dir")).unwrap();
        std::fs::write(temp.path().join("dir/file"), b"abc").unwrap();
        let mut app = App::new();
        app.tree = Some(scan::scan(temp.path(), Arc::new(AtomicUsize::new(0))).unwrap());
        let tree = app.tree.as_ref().unwrap();
        let dir = tree
            .nodes
            .iter()
            .position(|n| n.path.ends_with("dir"))
            .unwrap();
        let file = tree
            .nodes
            .iter()
            .position(|n| n.path.ends_with("file"))
            .unwrap();
        app.toggle(file);
        app.toggle(dir);
        assert_eq!(app.marked, BTreeSet::from([dir]));
        assert_eq!(app.queued(), 3);
        app.toggle(file);
        assert_eq!(app.marked.len(), 1);
        app.toggle(dir);
        assert_eq!(app.queued(), 0);
    }
    #[test]
    fn trash_success_updates_totals_but_failure_remains_queued() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("good"), b"12345").unwrap();
        std::fs::write(temp.path().join("bad"), b"abc").unwrap();
        let mut app = App::new();
        app.tree = Some(scan::scan(temp.path(), Arc::new(AtomicUsize::new(0))).unwrap());
        let tree = app.tree.as_ref().unwrap();
        let good = tree
            .nodes
            .iter()
            .position(|n| n.path.ends_with("good"))
            .unwrap();
        let bad = tree
            .nodes
            .iter()
            .position(|n| n.path.ends_with("bad"))
            .unwrap();
        app.toggle(good);
        app.toggle(bad);
        let destination = temp.path().join("mock-trash");
        std::fs::create_dir(&destination).unwrap();
        app.trash_with(|path| {
            if path.ends_with("bad") {
                anyhow::bail!("simulated failure");
            }
            std::fs::rename(path, destination.join(path.file_name().unwrap()))?;
            Ok(())
        });
        assert_eq!(app.marked, BTreeSet::from([bad]));
        assert_eq!(app.queued(), 3);
        assert_eq!(app.moved_logical, 5);
        assert_eq!(app.moved_items, 1);
        assert_eq!(app.tree.as_ref().unwrap().nodes[0].logical, 3);
        assert_eq!(app.tree.as_ref().unwrap().warnings.len(), 1);
    }
    fn scanned(path: &std::path::Path) -> Tree {
        scan::scan(path, Arc::new(AtomicUsize::new(0))).unwrap()
    }
    fn live_id(app: &App, path: &std::path::Path) -> usize {
        app.tree
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .position(|n| !n.removed && n.path == path)
            .unwrap()
    }
    #[test]
    fn rescan_preserves_navigation_queue_and_untouched_sibling() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("a/inner")).unwrap();
        std::fs::write(root.join("a/inner/file"), b"abc").unwrap();
        std::fs::write(root.join("sibling"), b"12345").unwrap();
        let mut app = App::new();
        app.tree = Some(scanned(root));
        let target = live_id(&app, &root.join("a"));
        let file = live_id(&app, &root.join("a/inner/file"));
        let sibling = live_id(&app, &root.join("sibling"));
        app.folder = target;
        app.toggle(file);
        app.toggle(sibling);
        app.rescanning = Some(target);
        app.scanning = true;
        // Navigate and edit the queue while the refresh runs.
        app.folder = live_id(&app, &root.join("a/inner"));
        app.toggle(file);
        app.toggle(file);
        std::fs::write(root.join("a/inner/file"), b"abcdefg").unwrap();
        std::fs::write(root.join("sibling"), b"outside scan changed").unwrap();
        std::fs::write(root.join("a/inner/new"), vec![0; 40]).unwrap();
        app.complete_scan(Ok(scanned(&root.join("a")))).unwrap();
        let tree = app.tree.as_ref().unwrap();
        assert_eq!(tree.nodes[app.folder].path, root.join("a/inner"));
        assert_eq!(
            tree.nodes[app.entries()[app.selected]].path,
            root.join("a/inner/file")
        );
        assert_eq!(tree.nodes[sibling].logical, 5);
        assert_eq!(tree.nodes[0].logical, 52);
        assert_eq!(app.queued(), 12);
        assert_eq!(app.marked.len(), 2);
        assert!(!app.scanning);
        assert_eq!(app.moved_items, 0);
    }
    #[test]
    fn rescan_unmarks_missing_and_replaced_items_and_reuses_slots() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for file in ["kept", "missing", "replaced"] {
            std::fs::write(root.join(file), b"abc").unwrap();
        }
        let mut app = App::new();
        app.tree = Some(scanned(&root));
        for file in ["kept", "missing", "replaced"] {
            let id = live_id(&app, &root.join(file));
            app.toggle(id);
        }
        std::fs::remove_file(root.join("missing")).unwrap();
        std::fs::rename(root.join("replaced"), temp.path().join("old")).unwrap();
        std::fs::write(root.join("replaced"), b"replacement").unwrap();
        app.apply_rescan(0, scanned(&root));
        assert_eq!(app.marked.len(), 1);
        assert!(app.marked.contains(&live_id(&app, &root.join("kept"))));
        assert!(app.status.contains("2 missing or replaced"));
        let count = app.tree.as_ref().unwrap().nodes.len();
        for _ in 0..5 {
            app.apply_rescan(0, scanned(&root));
        }
        assert_eq!(app.tree.as_ref().unwrap().nodes.len(), count);
        assert_eq!(app.queued(), 3);
    }
    #[test]
    fn failed_rescan_keeps_view_and_marks() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"abc").unwrap();
        let mut app = App::new();
        app.tree = Some(scanned(temp.path()));
        app.toggle(1);
        app.rescanning = Some(0);
        app.scanning = true;
        app.complete_scan(Err(anyhow::anyhow!("simulated read error")))
            .unwrap();
        assert_eq!(app.queued(), 3);
        assert_eq!(app.folder, 0);
        assert!(app.status.contains("Rescan failed"));
        assert!(!app.scanning);
    }
    #[test]
    fn streamed_initial_scan_preserves_navigation_marks_and_totals() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("dir")).unwrap();
        std::fs::write(temp.path().join("dir/file"), b"abc").unwrap();
        let mut entries = Vec::new();
        let completed = scan::scan_reporting(temp.path(), Arc::new(AtomicUsize::new(0)), |n| {
            entries.push(n.clone())
        })
        .unwrap();
        let mut app = App::new();
        app.scanning = true;
        app.append_scan_entries(entries[..2].to_vec());
        assert_eq!(app.entries(), vec![1]);
        app.toggle(1);
        app.folder = 1;
        app.append_scan_entries(entries[2..].to_vec());
        assert_eq!(app.folder, 1);
        assert_eq!(app.queued(), 3);
        for (a, b) in app
            .tree
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .zip(&completed.nodes)
        {
            assert_eq!(a.logical, b.logical);
            assert_eq!(a.allocated, b.allocated);
            assert_eq!(a.children, b.children);
        }
        app.complete_scan(Ok(completed)).unwrap();
        assert_eq!(app.folder, 1);
        assert_eq!(app.marked, BTreeSet::from([1]));
        assert_eq!(app.entries(), vec![2]);
    }
    #[test]
    fn trash_during_initial_scan_ignores_late_descendants_and_keeps_failures() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let dir = root.join("dir");
        let kept = root.join("kept");
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested/late"), b"abc").unwrap();
        std::fs::write(&kept, b"12345").unwrap();
        for order in [ScanOrder::DepthFirst, ScanOrder::BreadthFirst] {
            let destination = temp.path().join("mock-trash");
            let mut entries = Vec::new();
            let completed =
                scan::scan_order_reporting(&root, Arc::new(AtomicUsize::new(0)), order, |node| {
                    entries.extend(node.cloned())
                })
                .unwrap();
            let first_descendant = entries
                .iter()
                .position(|n| n.path.starts_with(dir.join("nested")))
                .unwrap();
            let mut app = App::new();
            app.scanning = true;
            app.append_scan_entries(entries[..first_descendant].to_vec());
            let target = live_id(&app, &dir);
            app.toggle(target);
            app.confirm_trash();
            assert!(app.confirm && app.review);
            app.trash_with(|path| std::fs::rename(path, &destination).map_err(Into::into));
            app.append_scan_entries(entries[first_descendant..].to_vec());
            assert_eq!(app.tree.as_ref().unwrap().nodes[0].logical, 5);
            app.toggle(live_id(&app, &kept));
            app.confirm_trash();
            app.trash_with(|_| anyhow::bail!("simulated failure"));
            app.complete_scan(Ok(completed)).unwrap();
            let tree = app.tree.as_ref().unwrap();
            assert_eq!(tree.nodes[0].logical, 5);
            assert!(
                tree.nodes
                    .iter()
                    .filter(|n| n.path.starts_with(&dir))
                    .all(|n| n.removed)
            );
            assert_eq!(tree.warnings.len(), 1);
            assert_eq!(app.queued(), 5);
            assert_eq!(app.moved_items, 1);
            std::fs::rename(destination, &dir).unwrap();
        }
    }
    #[test]
    fn trash_during_rescan_filters_stale_results_and_recycled_slots() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let folder = root.join("folder");
        let stale = folder.join("stale");
        let outside = root.join("outside");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&stale, b"abc").unwrap();
        std::fs::write(&outside, b"12345").unwrap();
        let mut app = App::new();
        app.tree = Some(scanned(&root));
        let target = live_id(&app, &folder);
        app.rescanning = Some(target);
        app.scanning = true;
        app.toggle(live_id(&app, &stale));
        app.toggle(live_id(&app, &outside));
        app.confirm_trash();
        assert!(app.confirm);
        let fresh = scanned(&folder);
        app.trash_with(|path| {
            std::fs::rename(path, temp.path().join(path.file_name().unwrap()))?;
            Ok(())
        });
        app.complete_scan(Ok(fresh)).unwrap();
        assert_eq!(app.moved_logical, 8);
        let tree = app.tree.as_ref().unwrap();
        assert_eq!(tree.nodes[0].children, vec![target]);
        assert_eq!(tree.nodes[0].logical, 0);
        assert!(tree.nodes[target].children.is_empty());
        std::fs::write(folder.join("new"), b"1234").unwrap();
        app.apply_rescan(target, scanned(&folder));
        let tree = app.tree.as_ref().unwrap();
        assert_eq!(tree.nodes[0].children, vec![target]);
        assert_eq!(tree.nodes[0].logical, 4);
        assert!(app.marked.is_empty());
    }
    #[test]
    fn rescan_keeps_marked_parent_and_falls_back_when_entered_child_disappears() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("parent/child")).unwrap();
        std::fs::write(temp.path().join("parent/child/file"), b"abc").unwrap();
        let mut app = App::new();
        app.tree = Some(scanned(temp.path()));
        let parent = live_id(&app, &temp.path().join("parent"));
        app.toggle(parent);
        app.folder = live_id(&app, &temp.path().join("parent/child"));
        std::fs::remove_dir_all(temp.path().join("parent/child")).unwrap();
        app.apply_rescan(parent, scanned(&temp.path().join("parent")));
        assert_eq!(app.folder, parent);
        assert_eq!(app.marked, BTreeSet::from([parent]));
        assert_eq!(app.queued(), 0);
    }
    #[test]
    fn parses_optional_traversal_flags_and_literal_paths() {
        let parse = |args: &[&str]| parse_args(args.iter().map(std::ffi::OsString::from));
        assert_eq!(
            parse(&["folder"]).unwrap(),
            Some((PathBuf::from("folder"), ScanOrder::DepthFirst))
        );
        assert_eq!(
            parse(&["--breadth-first", "folder"]).unwrap(),
            Some((PathBuf::from("folder"), ScanOrder::BreadthFirst))
        );
        assert_eq!(
            parse(&["folder", "--depth-first"]).unwrap(),
            Some((PathBuf::from("folder"), ScanOrder::DepthFirst))
        );
        assert_eq!(
            parse(&["--", "--breadth-first"]).unwrap(),
            Some((PathBuf::from("--breadth-first"), ScanOrder::DepthFirst))
        );
        assert!(parse(&["--unknown", "folder"]).is_err());
        assert!(parse(&["first", "second"]).is_err());
        assert!(parse(&["--help"]).unwrap().is_none());
    }
    #[test]
    fn breadth_first_worker_streams_top_level_and_preserves_marks_across_mode_change() {
        let temp = tempfile::tempdir().unwrap();
        for dir in ["a/nested", "b/nested"] {
            std::fs::create_dir_all(temp.path().join(dir)).unwrap();
        }
        std::fs::write(temp.path().join("a/nested/file"), b"abc").unwrap();
        let rx = start_scan(
            temp.path().to_path_buf(),
            Arc::new(AtomicUsize::new(0)),
            true,
            ScanOrder::BreadthFirst,
            Quarantine::default(),
        );
        let mut app = App::new();
        app.scanning = true;
        let mut first_layer = true;
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                ScanUpdate::Entries(nodes) => {
                    if nodes[0].parent.is_some() && first_layer {
                        assert_eq!(nodes.len(), 2);
                        assert!(nodes.iter().all(|n| n.parent == Some(0)));
                        first_layer = false;
                    }
                    app.append_scan_entries(nodes);
                    if app.marked.is_empty() && app.tree.as_ref().unwrap().nodes.len() > 1 {
                        let dir = live_id(&app, &temp.path().join("a"));
                        app.toggle(dir);
                        app.folder = dir;
                    }
                }
                ScanUpdate::Complete(result) => {
                    app.complete_scan(result).unwrap();
                    break;
                }
            }
        }
        assert!(!first_layer);
        assert_eq!(app.queued(), 3);
        let folder_path = app.tree.as_ref().unwrap().nodes[app.folder].path.clone();
        // Switching traversal changes node IDs, but queue marks and location survive.
        app.apply_rescan(0, scanned(temp.path()));
        assert_eq!(
            app.tree.as_ref().unwrap().nodes[app.folder].path,
            folder_path
        );
        assert_eq!(app.marked, BTreeSet::from([app.folder]));
        assert_eq!(app.queued(), 3);
    }
    #[test]
    fn quarantined_rescan_keeps_cached_descendants_marks_and_sizes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("skip/nested")).unwrap();
        std::fs::write(root.join("skip/nested/file"), b"abc").unwrap();
        std::fs::write(root.join("sibling"), b"12345").unwrap();
        let mut app = App::new();
        app.tree = Some(scanned(root));
        app.scan_order = ScanOrder::BreadthFirst;
        let dir = live_id(&app, &root.join("skip"));
        let file = live_id(&app, &root.join("skip/nested/file"));
        app.toggle(file);
        app.toggle_quarantine(dir);
        assert_eq!(app.marked.len(), 1);
        assert_eq!(app.quarantine.count(), 1);
        std::fs::write(root.join("skip/nested/file"), b"abcdefg").unwrap();
        std::fs::write(root.join("sibling"), b"123456").unwrap();
        let refresh = scan::scan_with_quarantine(
            root,
            Arc::new(AtomicUsize::new(0)),
            app.scan_order,
            app.quarantine.clone(),
            |_| {},
        )
        .unwrap();
        app.folder = live_id(&app, &root.join("skip/nested"));
        app.apply_rescan(0, refresh);
        assert_eq!(
            app.tree.as_ref().unwrap().nodes[app.folder].path,
            root.join("skip/nested")
        );
        assert_eq!(app.queued(), 3); // Cached estimate, deliberately not reread.
        assert_eq!(app.tree.as_ref().unwrap().nodes[0].logical, 9);
        let dir = live_id(&app, &root.join("skip"));
        assert!(app.tree.as_ref().unwrap().nodes[dir].skipped);
        app.toggle_quarantine(dir);
        let refresh = scan::scan_with_quarantine(
            root,
            Arc::new(AtomicUsize::new(0)),
            app.scan_order,
            app.quarantine.clone(),
            |_| {},
        )
        .unwrap();
        app.apply_rescan(0, refresh);
        assert_eq!(app.queued(), 7);
        assert_eq!(app.tree.as_ref().unwrap().nodes[0].logical, 13);
        assert_eq!(app.quarantine.count(), 0);
        assert!(
            app.tree
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .filter(|n| !n.removed)
                .all(|n| !n.skipped)
        );
    }
    #[test]
    fn quarantine_is_independent_of_deletion_and_rejects_files_and_inherited_toggles() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("parent/child")).unwrap();
        std::fs::write(temp.path().join("parent/child/file"), b"abc").unwrap();
        let mut app = App::new();
        app.tree = Some(scanned(temp.path()));
        app.scan_order = ScanOrder::BreadthFirst;
        let parent = live_id(&app, &temp.path().join("parent"));
        let child = live_id(&app, &temp.path().join("parent/child"));
        let file = live_id(&app, &temp.path().join("parent/child/file"));
        app.toggle_quarantine(file);
        assert_eq!(app.quarantine.count(), 0);
        app.toggle_quarantine(parent);
        app.toggle_quarantine(child);
        assert_eq!(app.quarantine.count(), 1);
        assert!(app.marked.is_empty());
        assert_eq!(app.moved_items, 0);
        app.toggle(file);
        assert_eq!(app.queued(), 3);
        app.toggle_quarantine(parent);
        assert_eq!(app.quarantine.count(), 0);
        assert_eq!(app.queued(), 3);
    }
}
