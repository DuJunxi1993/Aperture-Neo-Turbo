//! Lazy file-tree view for egui.
//!
//! 3 fixed roots: Favorites (from settings), Recent (from settings),
//! This PC (drives). Each folder is a `TreeNode`; subfolders are
//! loaded on demand via `enumerate_subdirs`.

use std::path::{Path, PathBuf};
use std::time::SystemTime;
use parking_lot::Mutex;

/// Order subfolders are listed in, under every expanded directory of the
/// "This PC" tree. Favorites / Recent keep their own (user-curated) order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FolderSort {
    /// A→Z by folder name. The historical default.
    #[default]
    Name,
    /// Newest creation time first.
    Created,
    /// Newest modification time first.
    Modified,
}

impl FolderSort {
    /// Cycle order for the header button: Name → Created → Modified → Name.
    pub fn next(self) -> Self {
        match self {
            Self::Name => Self::Created,
            Self::Created => Self::Modified,
            Self::Modified => Self::Name,
        }
    }

    /// Stable identifier used for persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Created => "created",
            Self::Modified => "modified",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "created" => Self::Created,
            "modified" => Self::Modified,
            _ => Self::Name,
        }
    }
}

/// One node in the tree. `children` is `None` until the first expand
/// (we don't want to walk deep trees eagerly on a large disk).
#[derive(Debug, Clone)]
pub struct TreeNode {
    pub path: PathBuf,
    pub display_name: String,
    pub is_dir: bool,
    pub children: Option<Vec<TreeNode>>,
    pub loading: bool,
    /// Cached rendered text width (logical px) — debug/trace value.
    /// No longer drives the panel width (rows clip instead), but kept
    /// here so the struct shape is unchanged for git-blame stability.
    pub text_w: f32,
    /// Set on the frame where the user first hovered this row (and the
    /// text overflows the row). Cleared when hover ends after a brief
    /// grace window so the scroll position has time to reset before
    /// the next hover. Drives the hover-scroll animation in
    /// `draw_tree_node` (frame-rate independent: the animation reads
    /// `Instant::now() - hover_started_at` instead of an integrated dt).
    pub hover_started_at: Option<std::time::Instant>,
}

impl TreeNode {
    pub fn root(path: PathBuf, display_name: impl Into<String>) -> Self {
        Self {
            path,
            display_name: display_name.into(),
            is_dir: true,
            children: Some(Vec::new()),
            loading: false,
            text_w: 0.0,
            hover_started_at: None,
        }
    }
}

/// Shared state for the file tree. Owned by MainWindow, accessed by the
/// draw function in `window.rs`.
pub struct FileTree {
    pub state: Mutex<TreeTreeState>,
}

pub struct TreeTreeState {
    /// Fixed roots (Favorites, Recent, This PC).
    pub roots: Vec<TreeNode>,
    /// Currently expanded paths per root (for restore on redraw).
    /// Index 0 = Favorites, 1 = Recent, 2 = This PC. Roots themselves use
    /// the empty path as their key (all start expanded).
    pub expanded: [std::collections::HashSet<PathBuf>; 3],
    /// When set, scroll the This PC tree to this node on the next draw
    /// (and highlight it), then clear.
    pub reveal_target: Option<PathBuf>,
    /// When set, scroll the Recent list to this entry on the next draw,
    /// then clear (used when a This PC collapse hides the current folder).
    pub recent_scroll_target: Option<PathBuf>,
    /// One-shot request to scroll the tree back to the top.
    pub scroll_to_top: bool,
    /// Set when a directory header is expanded; the next draw tick
    /// measures the expanded subtree and either scrolls to align the
    /// header with the viewport top (if the subtree overflows) or leaves
    /// the scroll alone (if the subtree fits).
    pub pending_expand_scroll: Option<PathBuf>,
    /// Rect of a header to evaluate next frame for the
    /// pending_expand_scroll decision. Filled during the draw that
    /// expanded the node, consumed by the next draw.
    pub pending_expand_rect: Option<egui::Rect>,
    /// Height (logical px) of the subtree rooted at pending_expand_scroll.
    /// Filled during the draw that expanded the node, consumed by the
    /// next draw.
    pub pending_expand_subtree_h: f32,
    /// Current vertical scroll offset (logical px) of the tree
    /// ScrollArea. Written by the wheel branch in window_event;
    /// applied by the ScrollArea builder via vertical_scroll_offset.
    pub scroll_offset_y: f32,
    /// Current horizontal scroll offset (logical px) of the tree
    /// ScrollArea. Mirrors `scroll_offset_y` for the new both-axis
    /// ScrollArea used by the depth-chain tree (see `TREE_MAIN_CHAIN_FRAC`).
    /// Saved on the frame after draw, applied next frame via
    /// `horizontal_scroll_offset` so the wheel branch (which only
    /// sees vertical delta) and the drag-handler can leave it alone.
    pub scroll_offset_x: f32,
    /// Order subfolders are enumerated in. Applies to every real directory
    /// under "This PC"; changing it invalidates the loaded children so the
    /// next draw re-enumerates them in the new order.
    pub sort: FolderSort,
}

impl FileTree {
    pub fn new() -> Self {
        let mut state = TreeTreeState {
            roots: Vec::new(),
            expanded: [Default::default(), Default::default(), Default::default()],
            reveal_target: None,
            recent_scroll_target: None,
            scroll_to_top: false,
            scroll_offset_y: 0.0,
            scroll_offset_x: 0.0,
            pending_expand_scroll: None,
            pending_expand_rect: None,
            pending_expand_subtree_h: 0.0,
            sort: FolderSort::default(),
        };
        // All roots start expanded (empty path = the root's own key).
        for set in &mut state.expanded {
            set.insert(PathBuf::new());
        }

        // Favorites - load from settings if available
        let mut fav = TreeNode::root(PathBuf::from(""), "★ Favorites");
        fav.display_name = "Favorites".into();
        // Try to load favorite folders from settings (lazy)
        fav.loading = true;
        state.roots.push(fav);

        // Recent - load from settings if available
        let mut recent = TreeNode::root(PathBuf::from(""), "Recent");
        recent.display_name = "Recent".into();
        recent.loading = true;
        state.roots.push(recent);

        // This PC - enumerate drives
        let mut pc = TreeNode::root(PathBuf::from(""), "This PC");
        pc.children = Some(Self::enumerate_drives());
        state.roots.push(pc);

        Self { state: Mutex::new(state) }
    }

    /// Current subfolder sort order.
    pub fn sort(&self) -> FolderSort {
        self.state.lock().sort
    }

    /// Change the sort order and invalidate every already-enumerated directory
    /// so the next draw re-lists its children in the new order. The expansion
    /// set is untouched, so the tree keeps its shape and simply reloads the
    /// expanded branches.
    ///
    /// Callers that need the highlighted folder to stay on screen must follow
    /// this with [`Self::reveal`] — re-ordering moves that row, and the sticky
    /// scroll offset still points at where it used to be.
    pub fn set_sort(&self, sort: FolderSort) {
        let mut state = self.state.lock();
        if state.sort == sort {
            return;
        }
        state.sort = sort;
        for root in &mut state.roots {
            Self::invalidate_children(root);
        }
        // The pending expand-alignment was measured against the OLD subtree
        // layout. Letting it fire after the reload would scroll to a stale
        // rect and fight the reveal that keeps the current folder visible.
        state.pending_expand_scroll = None;
        state.pending_expand_rect = None;
        state.pending_expand_subtree_h = 0.0;
    }

    /// Reset `children` to "not loaded" so `draw_tree_node` re-enumerates the
    /// directory on the next frame. Only real directories (non-empty path)
    /// with children are touched; Favorites / Recent leaf entries keep their
    /// settings-driven contents.
    fn invalidate_children(node: &mut TreeNode) {
        if let Some(children) = node.children.as_mut() {
            for child in children.iter_mut() {
                Self::invalidate_children(child);
            }
        }
        if node.path.as_os_str().is_empty() {
            return;
        }
        if node.children.as_ref().map_or(false, |c| !c.is_empty()) {
            node.children = Some(Vec::new());
            node.loading = false;
        }
    }

    /// Subdirectories of `dir`, in the tree's current sort order.
    ///
    /// Reuses `enumerate_subdirs` so folder cycling and the tree itself can
    /// never disagree about ordering, hidden entries, or reparse points.
    pub fn sorted_sibling_dirs(&self, dir: &Path) -> Vec<PathBuf> {
        let sort = self.sort();
        enumerate_subdirs(dir, sort)
            .into_iter()
            .map(|n| n.path)
            .collect()
    }

    /// Rebuild the "Recent" root's children from the settings list.
    pub fn refresh_recent(&self, folders: &[PathBuf]) {
        let mut state = self.state.lock();
        if let Some(recent) = state.roots.get_mut(1) {
            recent.children = Some(Self::leaf_nodes(folders));
            // The virtual roots start as `loading = true`; nothing else clears
            // it for them, so a spinner keyed off it would spin forever.
            recent.loading = false;
        }
    }

    /// Rebuild the "Favorites" root's children from the settings list.
    pub fn refresh_favorites(&self, folders: &[PathBuf]) {
        let mut state = self.state.lock();
        if let Some(fav) = state.roots.get_mut(0) {
            fav.children = Some(Self::leaf_nodes(folders));
            fav.loading = false;
        }
    }

    fn leaf_nodes(folders: &[PathBuf]) -> Vec<TreeNode> {
        folders
            .iter()
            .map(|f| TreeNode {
                path: f.clone(),
                display_name: f
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| f.to_string_lossy().into_owned()),
                is_dir: true,
                children: Some(Vec::new()),
                loading: false,
                text_w: 0.0,
                hover_started_at: None,
            })
            .collect()
    }

    /// Reveal a path inside the This PC tree: expand every ancestor level
    /// and flag the node so the next draw scrolls it into view.
    pub fn reveal(&self, path: &Path) {
        let mut state = self.state.lock();
        // Insert every ancestor prefix (drive root … parent) into the
        // This PC expansion set.
        let mut prefix: Vec<PathBuf> = Vec::new();
        for comp in path.ancestors().skip(1) {
            if comp.as_os_str().is_empty() {
                continue;
            }
            prefix.push(comp.to_path_buf());
        }
        // ancestors() yields longest → shortest; insert all.
        for p in &prefix {
            state.expanded[2].insert(p.clone());
        }
        state.reveal_target = Some(path.to_path_buf());
    }

    /// Lazy: enumerate subdirectories under `path` and replace the node's
    /// `children` with the result. Also loads roots on first access.
    pub fn load_children(node: &mut TreeNode, sort: FolderSort) {
        if !node.is_dir {
            return;
        }
        // Virtual roots (Favorites / Recent / This PC with empty path)
        // load their special content instead of filesystem subdirs.
        if node.path.as_os_str().is_empty() {
            // Mark as loaded so we don't re-trigger on every paint.
            node.loading = false;
            return;
        }
        let children = enumerate_subdirs(&node.path, sort);
        node.children = Some(children);
    }

    fn enumerate_drives() -> Vec<TreeNode> {
        // Enumerate Windows drive letters A:..Z:, showing each drive's
        // volume label when one exists (e.g. "C: 本地磁盘" or "D: 数据").
        let mut out = Vec::new();
        for letter in b'A'..=b'Z' {
            let path = PathBuf::from(format!("{}:\\", letter as char));
            if path.exists() {
                let label = volume_label(&path);
                let display = match label {
                    Some(l) if !l.is_empty() => format!("{}: {}", letter as char, l),
                    _ => format!("{}:", letter as char),
                };
                let mut node = TreeNode::root(path.clone(), display);
                node.children = Some(Vec::new());
                out.push(node);
            }
        }
        out
    }
}

/// Read a drive's volume label via Win32 `GetVolumeInformationW`. Returns
/// `None` if the label can't be read (e.g. the drive is a CD/removable
/// without a filesystem label or access is denied).
fn volume_label(root: &Path) -> Option<String> {
    use windows::Win32::Storage::FileSystem::GetVolumeInformationW;
    use windows::core::PCWSTR;

    let root_wide: Vec<u16> = root.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    if root_wide.is_empty() { return None; }

    // Max volume label is 32 chars; 261 = MAX_PATH+1 headroom.
    let mut label_buf = vec![0u16; 261];
    unsafe {
        let result = GetVolumeInformationW(
            PCWSTR(root_wide.as_ptr()),
            Some(&mut label_buf),
            None,
            None,
            None,
            None,
        );
        if result.is_ok() {
            let len = label_buf.iter().position(|&c| c == 0).unwrap_or(0);
            let label = String::from_utf16_lossy(&label_buf[..len]);
            return Some(label);
        }
    }
    None
}

fn enumerate_subdirs(dir: &Path, sort: FolderSort) -> Vec<TreeNode> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    // (node, created, modified) — timestamps are only read for the two
    // time-based orders, so the default name sort costs no extra stat.
    let need_times = sort != FolderSort::Name;
    let mut out: Vec<(TreeNode, Option<SystemTime>, Option<SystemTime>)> = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        let Ok(ft) = ent.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        // Skip reparse points (junctions, symlinks). Windows ships several
        // that point back up the tree — `C:\Users\All Users` →
        // `C:\ProgramData`, `C:\Documents and Settings` → `C:\Users` — so
        // following them is how a tree walk can loop. `reveal` expands every
        // ancestor, so a cycle would make the recursive draw never terminate.
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if ent
                .metadata()
                .map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
                .unwrap_or(false)
            {
                continue;
            }
        }
        // Skip hidden (`.` prefix on Unix; on Windows, check the
        // `hidden` attribute via metadata).
        let name = match ent.file_name().into_string() {
            Ok(s) => s,
            Err(_) => continue,
        };
        if name.starts_with('.') {
            continue;
        }
        let (created, modified) = if need_times {
            match ent.metadata() {
                Ok(m) => (m.created().ok(), m.modified().ok()),
                Err(_) => (None, None),
            }
        } else {
            (None, None)
        };
        out.push((
            TreeNode {
                path: path.clone(),
                display_name: name,
                is_dir: true,
                children: Some(Vec::new()),
                loading: false,
                text_w: 0.0,
                hover_started_at: None,
            },
            created,
            modified,
        ));
    }
    // Newest first for the time-based orders; folders whose timestamp can't
    // be read sort last. Name is always the tie-breaker so the order is
    // stable across re-enumerations.
    match sort {
        FolderSort::Name => out.sort_by(|a, b| a.0.display_name.cmp(&b.0.display_name)),
        FolderSort::Created => out.sort_by(|a, b| {
            b.1.cmp(&a.1).then_with(|| a.0.display_name.cmp(&b.0.display_name))
        }),
        FolderSort::Modified => out.sort_by(|a, b| {
            b.2.cmp(&a.2).then_with(|| a.0.display_name.cmp(&b.0.display_name))
        }),
    }
    out.into_iter().map(|(n, _, _)| n).collect()
}
