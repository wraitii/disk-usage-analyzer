use anyhow::{Context, Result};
use jwalk::{WalkDirGeneric, rayon::prelude::*};
use std::os::unix::fs::MetadataExt;
use std::{
    collections::{BTreeSet, HashMap},
    fs::Metadata,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Clone, Default)]
pub struct Quarantine(Arc<Mutex<BTreeSet<PathBuf>>>);
impl Quarantine {
    pub fn blocked(&self, path: &Path) -> bool {
        self.0
            .lock()
            .unwrap()
            .iter()
            .any(|folder| path.starts_with(folder))
    }
    pub fn contains(&self, path: &Path) -> bool {
        self.0.lock().unwrap().contains(path)
    }
    pub fn toggle(&self, path: &Path) -> bool {
        let mut folders = self.0.lock().unwrap();
        if folders.remove(path) {
            false
        } else {
            folders.insert(path.to_path_buf());
            true
        }
    }
    pub fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScanOrder {
    #[default]
    DepthFirst,
    BreadthFirst,
}
impl ScanOrder {
    pub fn label(self) -> &'static str {
        match self {
            Self::DepthFirst => "depth-first",
            Self::BreadthFirst => "breadth-first",
        }
    }
    pub fn toggle(&mut self) {
        *self = match self {
            Self::DepthFirst => Self::BreadthFirst,
            Self::BreadthFirst => Self::DepthFirst,
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub device: u64,
    pub inode: u64,
}
impl Identity {
    pub fn of(m: &Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct Node {
    pub path: PathBuf,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub directory: bool,
    pub symlink: bool,
    pub logical: u64,
    pub allocated: u64,
    pub identity: Option<Identity>,
    pub removed: bool,
    pub skipped: bool,
}
impl Node {
    pub fn size(&self, allocated: bool) -> u64 {
        if allocated {
            self.allocated
        } else {
            self.logical
        }
    }
}
pub struct Tree {
    pub nodes: Vec<Node>,
    pub warnings: Vec<String>,
}

#[cfg(test)]
pub fn scan(root: &Path, progress: Arc<AtomicUsize>) -> Result<Tree> {
    scan_reporting(root, progress, |_| {})
}

#[cfg(test)]
pub fn scan_reporting(
    root: &Path,
    progress: Arc<AtomicUsize>,
    mut report: impl FnMut(&Node),
) -> Result<Tree> {
    scan_order_reporting(root, progress, ScanOrder::DepthFirst, |node| {
        if let Some(node) = node {
            report(node);
        }
    })
}

// None flushes a batch at a breadth-first layer boundary.
#[cfg(test)]
pub fn scan_order_reporting(
    root: &Path,
    progress: Arc<AtomicUsize>,
    order: ScanOrder,
    report: impl FnMut(Option<&Node>),
) -> Result<Tree> {
    scan_with_quarantine(root, progress, order, Quarantine::default(), report)
}

pub fn scan_with_quarantine(
    root: &Path,
    progress: Arc<AtomicUsize>,
    order: ScanOrder,
    quarantine: Quarantine,
    mut report: impl FnMut(Option<&Node>),
) -> Result<Tree> {
    if order == ScanOrder::BreadthFirst {
        return scan_breadth_first(root, progress, quarantine, report);
    }
    let root_meta = std::fs::symlink_metadata(root)
        .with_context(|| format!("Cannot read {}", root.display()))?;
    anyhow::ensure!(root_meta.is_dir(), "Choose a directory to scan");
    let mut tree = Tree {
        nodes: Vec::new(),
        warnings: Vec::new(),
    };
    let mut stack = Vec::<usize>::new();
    let walker = WalkDirGeneric::<((), Option<Metadata>)>::new(root)
        .skip_hidden(false)
        .follow_links(false)
        .process_read_dir(|_, _, _, entries| {
            for entry in entries.iter_mut().flatten() {
                entry.client_state = std::fs::symlink_metadata(entry.path()).ok();
            }
        });
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tree.warnings.push(e.to_string());
                continue;
            }
        };
        if let Some(error) = entry
            .read_children
            .as_ref()
            .and_then(|children| children.error())
        {
            tree.warnings.push(error.to_string());
        }
        let metadata = if entry.depth == 0 {
            Some(root_meta.clone())
        } else {
            entry.client_state.clone()
        };
        if metadata.is_none() {
            tree.warnings
                .push(format!("Cannot read metadata: {}", entry.path().display()));
        }
        stack.truncate(entry.depth);
        let parent = stack.last().copied();
        let directory = entry.file_type.is_dir();
        let id = tree.nodes.len();
        tree.nodes.push(Node {
            path: entry.path(),
            parent,
            children: Vec::new(),
            directory,
            symlink: entry.file_type.is_symlink(),
            logical: metadata
                .as_ref()
                .map_or(0, |m| if directory { 0 } else { m.len() }),
            allocated: metadata
                .as_ref()
                .map_or(0, |m| m.blocks().saturating_mul(512)),
            identity: metadata.as_ref().map(Identity::of),
            removed: false,
            skipped: false,
        });
        report(Some(&tree.nodes[id]));
        if let Some(parent) = parent {
            tree.nodes[parent].children.push(id);
        }
        if directory {
            stack.push(id);
        }
        progress.fetch_add(1, Ordering::Relaxed);
    }
    anyhow::ensure!(!tree.nodes.is_empty(), "No entries found");
    aggregate(&mut tree);
    Ok(tree)
}

fn aggregate(tree: &mut Tree) {
    for id in (1..tree.nodes.len()).rev() {
        if let Some(parent) = tree.nodes[id].parent {
            tree.nodes[parent].logical = tree.nodes[parent]
                .logical
                .saturating_add(tree.nodes[id].logical);
            tree.nodes[parent].allocated = tree.nodes[parent]
                .allocated
                .saturating_add(tree.nodes[id].allocated);
        }
    }
}
fn metadata_node(path: PathBuf, parent: Option<usize>, m: Metadata) -> Node {
    Node {
        path,
        parent,
        children: Vec::new(),
        directory: m.is_dir(),
        symlink: m.file_type().is_symlink(),
        logical: if m.is_dir() { 0 } else { m.len() },
        allocated: m.blocks().saturating_mul(512),
        identity: Some(Identity::of(&m)),
        removed: false,
        skipped: false,
    }
}
struct DirectoryRead {
    entries: Vec<std::result::Result<Node, String>>,
    skipped: bool,
}
fn read_children(parent: usize, node: &Node, quarantine: &Quarantine) -> DirectoryRead {
    let failure = |message| DirectoryRead {
        entries: vec![Err(message)],
        skipped: false,
    };
    if quarantine.blocked(&node.path) {
        return DirectoryRead {
            entries: Vec::new(),
            skipped: true,
        };
    }
    // Recheck the parent before opening it; never descend through a replaced symlink.
    match std::fs::symlink_metadata(&node.path) {
        Ok(m) if m.is_dir() && Some(Identity::of(&m)) == node.identity => {}
        Ok(_) => {
            return failure(format!(
                "Directory changed during scan: {}",
                node.path.display()
            ));
        }
        Err(e) => return failure(format!("{}: {e}", node.path.display())),
    }
    let entries = match std::fs::read_dir(&node.path) {
        Ok(entries) => entries,
        Err(e) => return failure(format!("{}: {e}", node.path.display())),
    };
    let mut skipped = false;
    let entries = entries
        .take_while(|_| {
            skipped = quarantine.blocked(&node.path);
            !skipped
        })
        .map(|entry| {
            let entry = entry.map_err(|e| format!("{}: {e}", node.path.display()))?;
            let path = entry.path();
            let metadata =
                std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(metadata_node(path, Some(parent), metadata))
        })
        .collect();
    // Remember interruption even if the UI unquarantines before this result is consumed.
    DirectoryRead { entries, skipped }
}
fn scan_breadth_first(
    root: &Path,
    progress: Arc<AtomicUsize>,
    quarantine: Quarantine,
    mut report: impl FnMut(Option<&Node>),
) -> Result<Tree> {
    let metadata = std::fs::symlink_metadata(root)
        .with_context(|| format!("Cannot read {}", root.display()))?;
    anyhow::ensure!(metadata.is_dir(), "Choose a directory to scan");
    let mut tree = Tree {
        nodes: vec![metadata_node(root.to_path_buf(), None, metadata)],
        warnings: Vec::new(),
    };
    report(Some(&tree.nodes[0]));
    progress.fetch_add(1, Ordering::Relaxed);
    let mut frontier = vec![0];
    while !frontier.is_empty() {
        let mut next = Vec::new();
        // Parallel directory reads with bounded result batches, preserving depth order.
        for chunk in frontier.chunks(32) {
            let results: Vec<_> = chunk
                .par_iter()
                .map(|&id| (id, read_children(id, &tree.nodes[id], &quarantine)))
                .collect();
            for (parent, read) in results {
                if read.skipped || quarantine.blocked(&tree.nodes[parent].path) {
                    tree.nodes[parent].skipped = true;
                    continue;
                }
                for entry in read.entries {
                    match entry {
                        Ok(node) => {
                            let id = tree.nodes.len();
                            tree.nodes[node.parent.unwrap()].children.push(id);
                            if node.directory {
                                next.push(id);
                            }
                            tree.nodes.push(node);
                            report(Some(&tree.nodes[id]));
                            progress.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(error) => tree.warnings.push(error),
                    }
                }
            }
        }
        // Make all entries at this depth visible before reading the next one.
        report(None);
        frontier = next;
    }
    aggregate(&mut tree);
    Ok(tree)
}

impl Tree {
    pub fn retain_skipped_cache(&mut self, previous: &Tree) {
        let old: HashMap<_, _> = previous
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| !n.removed)
            .map(|(id, n)| (n.path.clone(), id))
            .collect();
        let count = self.nodes.len();
        for id in 0..count {
            if !self.nodes[id].skipped || !self.nodes[id].children.is_empty() {
                continue;
            }
            let Some(&old_id) = old.get(&self.nodes[id].path) else {
                continue;
            };
            if self.nodes[id].identity != previous.nodes[old_id].identity {
                continue;
            }
            let old_logical = self.nodes[id].logical;
            let old_allocated = self.nodes[id].allocated;
            let mut remap = HashMap::from([(old_id, id)]);
            let mut pending = previous.nodes[old_id].children.clone();
            let mut copied = Vec::new();
            while let Some(old_child) = pending.pop() {
                if previous.nodes[old_child].removed {
                    continue;
                }
                let new_id = self.nodes.len() + copied.len();
                remap.insert(old_child, new_id);
                pending.extend_from_slice(&previous.nodes[old_child].children);
                copied.push((old_child, previous.nodes[old_child].clone()));
            }
            self.nodes[id].children = previous.nodes[old_id]
                .children
                .iter()
                .filter_map(|i| remap.get(i).copied())
                .collect();
            self.nodes[id].logical = previous.nodes[old_id].logical;
            self.nodes[id].allocated = previous.nodes[old_id].allocated;
            for (_, mut node) in copied {
                node.parent = node.parent.map(|p| remap[&p]);
                node.children = node
                    .children
                    .iter()
                    .filter_map(|i| remap.get(i).copied())
                    .collect();
                self.nodes.push(node);
            }
            let mut parent = self.nodes[id].parent;
            while let Some(p) = parent {
                self.nodes[p].logical = self.nodes[p]
                    .logical
                    .saturating_sub(old_logical)
                    .saturating_add(self.nodes[id].logical);
                self.nodes[p].allocated = self.nodes[p]
                    .allocated
                    .saturating_sub(old_allocated)
                    .saturating_add(self.nodes[id].allocated);
                parent = self.nodes[p].parent;
            }
        }
    }
    pub fn append_scanned(&mut self, nodes: Vec<Node>) {
        for mut node in nodes {
            let id = self.nodes.len();
            node.children.clear();
            if node.parent.is_some_and(|p| self.nodes[p].removed) {
                // Keep the worker's IDs aligned even for entries arriving after a move.
                node.removed = true;
                self.nodes.push(node);
                continue;
            }
            let logical = node.logical;
            let allocated = node.allocated;
            let mut parent = node.parent;
            if let Some(p) = parent {
                self.nodes[p].children.push(id);
            }
            while let Some(p) = parent {
                self.nodes[p].logical = self.nodes[p].logical.saturating_add(logical);
                self.nodes[p].allocated = self.nodes[p].allocated.saturating_add(allocated);
                parent = self.nodes[p].parent;
            }
            self.nodes.push(node);
        }
    }
    pub fn ancestor(&self, ancestor: usize, mut node: usize) -> bool {
        loop {
            if node == ancestor {
                return true;
            }
            match self.nodes[node].parent {
                Some(p) => node = p,
                None => return false,
            }
        }
    }
    /// Replace one subtree, keeping unrelated IDs stable and recycling retired slots.
    /// Only map marks onto entries with the same path AND filesystem identity.
    pub fn replace_subtree(&mut self, target: usize, fresh: Tree) -> HashMap<usize, usize> {
        let old_logical = self.nodes[target].logical;
        let old_allocated = self.nodes[target].allocated;
        let parent = self.nodes[target].parent;
        let mut old = HashMap::new();
        let mut pending = vec![target];
        while let Some(id) = pending.pop() {
            let node = &mut self.nodes[id];
            old.insert(node.path.clone(), (id, node.identity));
            pending.append(&mut node.children);
            if id != target {
                node.removed = true;
            }
        }
        let mut free: Vec<_> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.removed)
            .map(|(i, _)| i)
            .collect();
        let mut next = self.nodes.len();
        let mut ids = vec![target];
        for _ in 1..fresh.nodes.len() {
            ids.push(free.pop().unwrap_or_else(|| {
                let id = next;
                next += 1;
                id
            }));
        }
        let mut remap = HashMap::new();
        for (index, mut node) in fresh.nodes.into_iter().enumerate() {
            let id = ids[index];
            if !node.removed
                && let Some(&(old_id, identity)) = old.get(&node.path)
                && identity.is_some()
                && identity == node.identity
            {
                remap.insert(old_id, id);
            }
            node.parent = if index == 0 {
                parent
            } else {
                node.parent.map(|p| ids[p])
            };
            node.children = node.children.into_iter().map(|i| ids[i]).collect();
            if id == self.nodes.len() {
                self.nodes.push(node);
            } else {
                self.nodes[id] = node;
            }
        }
        let new_logical = self.nodes[target].logical;
        let new_allocated = self.nodes[target].allocated;
        let mut ancestor = parent;
        while let Some(id) = ancestor {
            let node = &mut self.nodes[id];
            node.logical = node
                .logical
                .saturating_sub(old_logical)
                .saturating_add(new_logical);
            node.allocated = node
                .allocated
                .saturating_sub(old_allocated)
                .saturating_add(new_allocated);
            ancestor = node.parent;
        }
        self.warnings.extend(fresh.warnings);
        remap
    }
    pub fn remove(&mut self, id: usize) {
        let logical = self.nodes[id].logical;
        let allocated = self.nodes[id].allocated;
        let mut parent = self.nodes[id].parent;
        if let Some(p) = parent {
            self.nodes[p].children.retain(|&child| child != id);
        }
        while let Some(p) = parent {
            self.nodes[p].logical = self.nodes[p].logical.saturating_sub(logical);
            self.nodes[p].allocated = self.nodes[p].allocated.saturating_sub(allocated);
            parent = self.nodes[p].parent;
        }
        let mut pending = vec![id];
        while let Some(i) = pending.pop() {
            self.nodes[i].removed = true;
            pending.extend_from_slice(&self.nodes[i].children);
        }
    }
    pub fn remove_paths(&mut self, paths: &BTreeSet<PathBuf>) {
        for id in 0..self.nodes.len() {
            if !self.nodes[id].removed && paths.contains(&self.nodes[id].path) {
                self.remove(id);
            }
        }
    }
    // Check every scanned ancestor, preventing a replaced directory/symlink from redirecting Trash.
    pub fn validate(&self, id: usize) -> Result<()> {
        let mut current = Some(id);
        while let Some(i) = current {
            let node = &self.nodes[i];
            anyhow::ensure!(!node.removed, "{} was moved to Trash", node.path.display());
            let metadata = std::fs::symlink_metadata(&node.path)?;
            anyhow::ensure!(
                Some(Identity::of(&metadata)) == node.identity,
                "{} changed since scanning; rescan first",
                node.path.display()
            );
            current = node.parent;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aggregates_hidden_files_and_does_not_follow_links() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("nested")).unwrap();
        std::fs::write(temp.path().join("nested/file"), [0; 17]).unwrap();
        std::fs::write(temp.path().join(".hidden"), [0; 3]).unwrap();
        std::os::unix::fs::symlink(temp.path(), temp.path().join("loop")).unwrap();
        let mut tree = scan(temp.path(), Arc::new(AtomicUsize::new(0))).unwrap();
        assert_eq!(tree.nodes.len(), 5);
        let nested = tree
            .nodes
            .iter()
            .position(|n| n.path.ends_with("nested"))
            .unwrap();
        assert_eq!(tree.nodes[nested].logical, 17);
        let before = tree.nodes[0].logical;
        tree.remove(nested);
        assert_eq!(tree.nodes[0].logical, before - 17);
        assert!(
            tree.nodes
                .iter()
                .filter(|n| n.path.ends_with("file"))
                .all(|n| n.removed)
        );
    }
    #[test]
    fn rejects_replaced_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("folder");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("file"), b"abc").unwrap();
        let tree = scan(temp.path(), Arc::new(AtomicUsize::new(0))).unwrap();
        let file = tree
            .nodes
            .iter()
            .position(|n| n.path.ends_with("file"))
            .unwrap();
        tree.validate(file).unwrap();
        std::fs::rename(&dir, temp.path().join("old")).unwrap();
        std::os::unix::fs::symlink(temp.path().join("old"), &dir).unwrap();
        assert!(tree.validate(file).is_err());
    }
    #[test]
    fn breadth_first_is_level_ordered_and_matches_depth_first() {
        let temp = tempfile::tempdir().unwrap();
        // More than one parallel directory batch, with deeper descendants.
        for i in 0..40 {
            let dir = temp.path().join(format!("dir-{i}/nested"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("file"), vec![0; i + 1]).unwrap();
        }
        std::fs::write(temp.path().join(".hidden"), b"abc").unwrap();
        std::os::unix::fs::symlink(temp.path(), temp.path().join("loop")).unwrap();
        let dfs = scan(temp.path(), Arc::new(AtomicUsize::new(0))).unwrap();
        let progress = Arc::new(AtomicUsize::new(0));
        let mut depths = Vec::new();
        let mut partial = Tree {
            nodes: Vec::new(),
            warnings: Vec::new(),
        };
        let mut boundaries = 0;
        let bfs = scan_order_reporting(
            temp.path(),
            progress.clone(),
            ScanOrder::BreadthFirst,
            |node| {
                if let Some(node) = node {
                    depths.push(
                        node.path
                            .strip_prefix(temp.path())
                            .unwrap()
                            .components()
                            .count(),
                    );
                    partial.append_scanned(vec![node.clone()]);
                } else {
                    boundaries += 1;
                }
            },
        )
        .unwrap();
        assert!(depths.windows(2).all(|d| d[0] <= d[1]));
        assert_eq!(boundaries, 3);
        assert_eq!(progress.load(Ordering::Relaxed), bfs.nodes.len());
        assert_eq!(dfs.nodes.len(), 123);
        assert_eq!(bfs.nodes.len(), dfs.nodes.len());
        let sizes = |t: &Tree| {
            t.nodes
                .iter()
                .map(|n| (n.path.clone(), (n.logical, n.allocated, n.symlink)))
                .collect::<HashMap<_, _>>()
        };
        assert_eq!(sizes(&bfs), sizes(&dfs));
        assert_eq!(sizes(&bfs), sizes(&partial));
        for (a, b) in bfs.nodes.iter().zip(&partial.nodes) {
            assert_eq!(a.children, b.children);
        }
        assert!(bfs.warnings.is_empty());
    }
    #[test]
    fn breadth_first_rejects_replaced_directory_and_symlink_root() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let node = metadata_node(
            folder.clone(),
            None,
            std::fs::symlink_metadata(&folder).unwrap(),
        );
        std::fs::rename(&folder, temp.path().join("old")).unwrap();
        std::os::unix::fs::symlink(temp.path().join("old"), &folder).unwrap();
        assert!(
            read_children(0, &node, &Quarantine::default())
                .entries
                .iter()
                .all(Result::is_err)
        );
        assert!(
            scan_order_reporting(
                &folder,
                Arc::new(AtomicUsize::new(0)),
                ScanOrder::BreadthFirst,
                |_| {}
            )
            .is_err()
        );
    }
    #[test]
    fn live_quarantine_skips_descendants_without_matching_similar_names() {
        let temp = tempfile::tempdir().unwrap();
        let skipped = temp.path().join("skip");
        std::fs::create_dir_all(skipped.join("deep")).unwrap();
        std::fs::create_dir(temp.path().join("skip-other")).unwrap();
        std::fs::write(skipped.join("deep/hidden"), b"abc").unwrap();
        std::fs::write(temp.path().join("skip-other/kept"), b"12345").unwrap();
        let quarantine = Quarantine::default();
        let shared = quarantine.clone();
        let tree = scan_with_quarantine(
            temp.path(),
            Arc::new(AtomicUsize::new(0)),
            ScanOrder::BreadthFirst,
            shared,
            |node| {
                // Toggle only after this pending folder appears in the live stream.
                if node.is_some_and(|n| n.path == skipped) {
                    quarantine.toggle(&skipped);
                }
            },
        )
        .unwrap();
        let node = tree.nodes.iter().find(|n| n.path == skipped).unwrap();
        assert!(node.skipped);
        assert!(node.children.is_empty());
        assert_eq!(node.logical, 0);
        assert!(!tree.nodes.iter().any(|n| n.path.ends_with("hidden")));
        assert!(tree.nodes.iter().any(|n| n.path.ends_with("kept")));
        assert_eq!(tree.nodes[0].logical, 5);
        assert_eq!(quarantine.count(), 1);
        assert!(!quarantine.toggle(&skipped));
        let restored = scan_with_quarantine(
            temp.path(),
            Arc::new(AtomicUsize::new(0)),
            ScanOrder::BreadthFirst,
            quarantine,
            |_| {},
        )
        .unwrap();
        assert_eq!(restored.nodes[0].logical, 8);
        assert!(restored.nodes.iter().all(|n| !n.skipped));
    }
    #[test]
    fn quarantining_scan_root_returns_only_root_metadata() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"abc").unwrap();
        let quarantine = Quarantine::default();
        quarantine.toggle(temp.path());
        let tree = scan_with_quarantine(
            temp.path(),
            Arc::new(AtomicUsize::new(0)),
            ScanOrder::BreadthFirst,
            quarantine,
            |_| {},
        )
        .unwrap();
        assert_eq!(tree.nodes.len(), 1);
        assert!(tree.nodes[0].skipped);
        assert_eq!(tree.nodes[0].logical, 0);
    }
    #[test]
    fn skipped_read_remains_flagged_after_unquarantining() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"abc").unwrap();
        let node = metadata_node(
            temp.path().to_path_buf(),
            None,
            std::fs::symlink_metadata(temp.path()).unwrap(),
        );
        let quarantine = Quarantine::default();
        quarantine.toggle(temp.path());
        let read = read_children(0, &node, &quarantine);
        quarantine.toggle(temp.path());
        assert!(read.skipped);
        assert!(read.entries.is_empty());
        assert!(!quarantine.blocked(temp.path()));
    }
}
