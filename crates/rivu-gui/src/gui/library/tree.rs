use gpui::UniformListScrollHandle;
use rivu_presentation::refresh::RefreshDeadline;
use rivu_protocol::model::{DirectoryRow, Page};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    time::Instant,
};

// Payloads and failed-page markers share one LRU bound: sixteen pages or
// visible demand plus unverified ancestry. Expansion identities are independent.
const MAX_CACHED_PAGES: usize = 16;

pub(super) fn forest_page(
    roots: &[PathBuf],
    other_tracks: bool,
    offset: usize,
    limit: usize,
) -> Page<DirectoryRow> {
    Page {
        total: roots.len() + usize::from(other_tracks),
        rows: roots
            .iter()
            .map(|path| DirectoryRow::Directory { path: path.clone() })
            .chain(other_tracks.then_some(DirectoryRow::OtherTracks))
            .skip(offset)
            .take(limit)
            .collect(),
    }
}

/// A directory occurrence belongs to one configured root, even when roots overlap.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::gui) struct TreeBranch {
    root: Option<usize>,
    path: Option<PathBuf>,
    other_tracks: bool,
}

impl TreeBranch {
    pub(in crate::gui) fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("only directory branches have a path")
    }

    pub(in crate::gui) fn is_forest(&self) -> bool {
        self.root.is_none() && !self.other_tracks
    }

    pub(in crate::gui) fn is_other_tracks(&self) -> bool {
        self.other_tracks
    }

    fn child_row(&self, index: usize, row: &DirectoryRow) -> Option<Self> {
        match row {
            DirectoryRow::OtherTracks => Some(Self {
                root: None,
                path: None,
                other_tracks: true,
            }),
            DirectoryRow::Directory { path } => Some(self.child(index, path)),
            DirectoryRow::Track(_) => None,
        }
    }

    fn row(&self) -> DirectoryRow {
        if self.other_tracks {
            DirectoryRow::OtherTracks
        } else {
            DirectoryRow::Directory {
                path: self.path().to_path_buf(),
            }
        }
    }

    fn node(&self) -> super::LibraryNode {
        if self.other_tracks {
            super::LibraryNode::OtherTracks
        } else {
            super::LibraryNode::Directory(std::sync::Arc::from(self.path()))
        }
    }

    fn child(&self, index: usize, path: &Path) -> Self {
        Self {
            root: Some(self.root.unwrap_or(index)),
            path: Some(path.to_path_buf()),
            other_tracks: false,
        }
    }
}

#[derive(Clone, Debug)]
pub(in crate::gui) struct VisibleDirectoryRow {
    pub(in crate::gui) row: DirectoryRow,
    pub(in crate::gui) depth: usize,
    pub(in crate::gui) expanded: bool,
    pub(in crate::gui) status: BranchStatus,
    pub(in crate::gui) branch: Option<TreeBranch>,
}

#[derive(Clone, Debug)]
pub(in crate::gui) enum TreeItem {
    Entry(VisibleDirectoryRow),
    Placeholder {
        branch: TreeBranch,
        offset: usize,
        depth: usize,
        status: BranchStatus,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::gui) enum BranchStatus {
    Unloaded,
    Loading,
    Ready,
    Empty,
    Error,
    Retired,
}

struct Branch {
    // Bidirectional positional anchor: parent.children[index] == this path.
    // Detached/collapsed roots have no parent; descendant choices retain theirs.
    parent: Option<(TreeBranch, usize)>,
    total: Option<usize>,
    // Geometry survives DATA invalidation; only total is an authoritative count.
    layout_len: usize,
    expanded: bool,
    pending: Option<(usize, u64)>,
    retired: bool,
    // Only expanded children need positional anchors. They remain renderable
    // when their parent's payload page is evicted.
    children: BTreeMap<usize, TreeBranch>,
    // Retain geometry across revisions, but never expose an unverified
    // directory identity from an old positional anchor.
    stale_children: HashSet<usize>,
}

impl Default for Branch {
    fn default() -> Self {
        Self {
            parent: None,
            total: None,
            layout_len: 1,
            expanded: false,
            pending: None,
            retired: false,
            children: BTreeMap::new(),
            stale_children: HashSet::new(),
        }
    }
}

impl Branch {
    fn reclaim_stale_capacity(&mut self) {
        if self.stale_children.capacity() > 64.max(self.stale_children.len().saturating_mul(4)) {
            self.stale_children
                .shrink_to(self.stale_children.len().saturating_mul(2));
        }
    }
}

struct CachedPage {
    rows: Vec<DirectoryRow>,
    failed: bool,
    // Directory identities remain usable while gap-retired tracks reload.
    stale_tracks: bool,
    stale: bool,
    retained: bool,
    touched: u64,
    total: usize,
}

#[derive(PartialEq, Eq, Hash)]
enum RowIdentity<'a> {
    OtherTracks,
    Directory(&'a Path),
    Track(i64),
}

impl<'a> From<&'a DirectoryRow> for RowIdentity<'a> {
    fn from(row: &'a DirectoryRow) -> Self {
        match row {
            DirectoryRow::OtherTracks => Self::OtherTracks,
            DirectoryRow::Directory { path } => Self::Directory(path),
            DirectoryRow::Track(track) => Self::Track(track.id),
        }
    }
}

impl<'a> From<&'a super::LibraryNode> for RowIdentity<'a> {
    fn from(node: &'a super::LibraryNode) -> Self {
        match node {
            super::LibraryNode::OtherTracks => Self::OtherTracks,
            super::LibraryNode::Directory(path) => Self::Directory(path),
            super::LibraryNode::Track(id) => Self::Track(*id),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Segment {
    start: usize,
    len: usize,
    branch: TreeBranch,
    offset: usize,
    depth: usize,
}

/// Sparse preorder tree: segments describe logical ranges, never one object
/// per database row. Only the viewport's payload pages occupy the bounded LRU.
pub(in crate::gui) struct DirectoryTree {
    branches: HashMap<TreeBranch, Branch>,
    pages: HashMap<(TreeBranch, usize), CachedPage>,
    segments: Vec<Segment>,
    demanded: HashSet<(TreeBranch, usize)>,
    page_size: usize,
    clock: u64,
    row_count: usize,
    navigation_target: Option<(TreeBranch, usize)>,
    selected_locations: HashMap<(super::LibraryNode, TreeBranch), usize>,
    focused: Option<(super::LibraryNode, TreeBranch)>,
    projection_revision: u64,
    retention: RefreshDeadline,
    pub(in crate::gui) scroll: UniformListScrollHandle,
    grouped: bool,
    saved_expansions: [HashSet<TreeBranch>; 2],
    grouped_roots: HashSet<TreeBranch>,
}

impl CachedPage {
    fn visible(&self, retained: bool) -> bool {
        !self.failed && ((!self.stale && !self.stale_tracks) || (self.retained && retained))
    }

    fn authoritative(&self, rows: &[DirectoryRow]) -> bool {
        !self.failed
            && !self.stale
            && (!self.stale_tracks || !rows.iter().any(|row| matches!(row, DirectoryRow::Track(_))))
    }
}

impl Default for DirectoryTree {
    fn default() -> Self {
        let mut tree = Self {
            branches: HashMap::new(),
            pages: HashMap::new(),
            segments: Vec::new(),
            demanded: HashSet::new(),
            page_size: 256,
            clock: 0,
            row_count: 1,
            navigation_target: None,
            selected_locations: HashMap::new(),
            focused: None,
            projection_revision: 0,
            retention: RefreshDeadline::default(),
            scroll: UniformListScrollHandle::new(),
            grouped: false,
            saved_expansions: Default::default(),
            grouped_roots: HashSet::new(),
        };
        // Measurement needs an actual placeholder to demand the first forest page.
        tree.refresh_visible();
        tree
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::gui) struct TreeRangeSpan {
    pub(in crate::gui) branch: TreeBranch,
    pub(in crate::gui) offset: usize,
    pub(in crate::gui) len: usize,
    pub(in crate::gui) total: usize,
}

impl DirectoryTree {
    pub(in crate::gui) fn set_grouped(&mut self, grouped: bool) {
        if self.grouped == grouped {
            return;
        }
        self.saved_expansions[self.grouped as usize] = self
            .branches
            .iter()
            .filter(|(_, branch)| branch.expanded)
            .map(|(key, _)| key.clone())
            .collect();
        self.grouped = grouped;
        self.branches.clear();
        self.selected_locations = HashMap::new();
        for key in std::mem::take(&mut self.saved_expansions[grouped as usize]) {
            self.branches.insert(
                key,
                Branch {
                    expanded: true,
                    ..Default::default()
                },
            );
        }
        self.invalidate();
    }

    pub(in crate::gui) fn configure_page_size(&mut self, size: usize) -> bool {
        let size = size.max(1);
        if self.page_size == size {
            return false;
        }
        self.page_size = size;
        self.pages.clear();
        self.retention.clear();
        self.demanded.clear();
        self.cancel_pending();
        true
    }

    pub(in crate::gui) fn begin(&mut self, key: TreeBranch, offset: usize, generation: u64) {
        if let Some(page) = self.pages.get_mut(&(key.clone(), offset)) {
            page.failed = false;
        }
        let branch = self.branches.entry(key).or_default();
        branch.pending = Some((offset, generation));
    }

    pub(in crate::gui) fn retry(&mut self, key: &TreeBranch) {
        if let Some(branch) = self.branches.get_mut(key) {
            branch.retired = false;
        }
        self.pages
            .retain(|(candidate, _), page| candidate != key || !page.failed);
        self.reclaim_branches();
    }

    pub(in crate::gui) fn request_pending(&self, key: &TreeBranch, generation: u64) -> bool {
        self.branches
            .get(key)
            .is_some_and(|branch| branch.pending.is_some_and(|(_, token)| token == generation))
    }

    pub(in crate::gui) fn cancel_request(&mut self, key: &TreeBranch, generation: u64) {
        if let Some(branch) = self.branches.get_mut(key)
            && branch.pending.is_some_and(|(_, token)| token == generation)
        {
            branch.pending = None;
            self.reclaim_branches();
        }
    }
    pub(super) fn retire_request(&mut self, key: &TreeBranch, generation: u64) {
        if let Some(branch) = self.branches.get_mut(key)
            && branch.pending.is_some_and(|(_, token)| token == generation)
        {
            branch.pending = None;
            branch.retired = true;
        }
    }

    pub(in crate::gui) fn cancel_pending(&mut self) {
        for branch in self.branches.values_mut() {
            branch.pending = None;
        }
        self.reclaim_branches();
    }

    pub(in crate::gui) fn accept(
        &mut self,
        key: &TreeBranch,
        generation: u64,
        page: Page<DirectoryRow>,
        now: Instant,
    ) -> bool {
        let Some(branch) = self.branches.get_mut(key) else {
            return false;
        };
        let Some((offset, token)) = branch.pending else {
            return false;
        };
        if token != generation {
            return false;
        }
        let display_changed = self.pages.get(&(key.clone(), offset)).is_none_or(|cached| {
            !cached.visible(self.retention.visible(now))
                || cached.total != page.total
                || cached.rows != page.rows
        });
        branch.pending = None;
        branch.total = Some(page.total);
        let mut topology_changed = branch.layout_len != page.total;
        branch.layout_len = page.total;
        let end = offset.saturating_add(self.page_size);
        let mut children = std::mem::take(&mut branch.children);
        children.retain(|index, child| {
            if *index < page.total && (offset..end).contains(index) {
                let matches = match page.rows.get(*index - offset) {
                    Some(DirectoryRow::OtherTracks) => child.is_other_tracks(),
                    Some(DirectoryRow::Directory { path }) => child.path.as_ref() == Some(path),
                    _ => false,
                };
                if matches && self.expanded(child) {
                    return true;
                }
            }
            if *index >= page.total || (offset..end).contains(index) {
                topology_changed = true;
                if let Some(branch) = self.branches.get_mut(child) {
                    branch.parent = None;
                }
                false
            } else {
                true
            }
        });
        let branch = self.branches.get_mut(key).expect("request branch exists");
        branch
            .stale_children
            .retain(|index| children.contains_key(index) && !(offset..end).contains(index));
        branch.reclaim_stale_capacity();
        branch.children = children;
        for (index, row) in page.rows.iter().enumerate() {
            if offset + index >= page.total {
                break;
            }
            if let Some(child) = key.child_row(offset + index, row) {
                if self.grouped && key.is_forest() && self.grouped_roots.insert(child.clone()) {
                    self.branches.entry(child.clone()).or_default().expanded = true;
                }
                if self.expanded(&child)
                    && self.branches[key].children.get(&(offset + index)) != Some(&child)
                {
                    topology_changed = true;
                    self.attach(key, offset + index, &child);
                }
            }
        }
        if !self.selected_locations.is_empty() {
            let mut locations = HashMap::with_capacity(page.rows.len());
            for (position, row) in page.rows.iter().enumerate() {
                locations
                    .entry(RowIdentity::from(row))
                    .or_insert(offset + position);
            }
            self.selected_locations.retain(|(node, candidate), index| {
                if candidate != key {
                    return true;
                }
                if let Some(position) = locations.get(&RowIdentity::from(node)) {
                    *index = *position;
                    true
                } else {
                    *index < page.total && (*index < offset || *index >= end)
                }
            });
        }
        self.pages
            .retain(|(candidate, start), _| candidate != key || *start < page.total);
        self.clock += 1;
        if display_changed {
            self.pages.insert(
                (key.clone(), offset),
                CachedPage {
                    rows: page.rows,
                    failed: false,
                    stale_tracks: false,
                    stale: false,
                    retained: false,
                    total: page.total,
                    touched: self.clock,
                },
            );
        } else if let Some(cached) = self.pages.get_mut(&(key.clone(), offset)) {
            cached.stale = false;
            cached.stale_tracks = false;
            cached.retained = false;
            cached.touched = self.clock;
        }
        self.evict();
        if topology_changed {
            self.refresh_visible();
        }
        true
    }

    pub(in crate::gui) fn fail(&mut self, key: &TreeBranch, generation: u64) {
        let Some(branch) = self.branches.get_mut(key) else {
            return;
        };
        let Some((offset, token)) = branch.pending else {
            return;
        };
        if token != generation {
            return;
        }
        branch.pending = None;
        self.clock += 1;
        self.pages
            .entry((key.clone(), offset))
            .and_modify(|page| {
                page.failed = true;
                page.rows.clear();
                page.retained = false;
                page.touched = self.clock;
            })
            .or_insert(CachedPage {
                rows: Vec::new(),
                failed: true,
                stale_tracks: false,
                stale: false,
                retained: false,
                total: 0,
                touched: self.clock,
            });
        self.evict();
    }

    fn evict(&mut self) {
        let mut removed = false;
        while self.pages.len() > MAX_CACHED_PAGES.max(self.demanded.len()) {
            let key = self
                .pages
                .iter()
                .filter(|(key, _)| !self.demanded.contains(*key))
                .min_by_key(|(_, page)| page.touched)
                .or_else(|| self.pages.iter().min_by_key(|(_, page)| page.touched))
                .map(|(key, _)| key.clone());
            if let Some(key) = key {
                self.pages.remove(&key);
                removed = true;
            }
        }
        if removed {
            self.reclaim_branches();
        }
        self.settle_refresh();
    }

    /// Bookkeeping follows live state and the bounded page cache, not visit history.
    /// Hidden expanded descendants retain their ancestry for collapse/reopen.
    fn reclaim_branches(&mut self) {
        // Borrow live identities; clone only the branches that will be removed.
        let mut retained = HashSet::new();
        let mut retain_ancestry = |mut key| {
            while retained.insert(key) {
                let Some((parent, _)) = self
                    .branches
                    .get(key)
                    .and_then(|branch| branch.parent.as_ref())
                else {
                    break;
                };
                key = parent;
            }
        };
        for (key, branch) in &self.branches {
            if key.is_forest() || branch.expanded || branch.pending.is_some() {
                retain_ancestry(key);
            }
        }
        for (key, _) in self.pages.keys() {
            retain_ancestry(key);
        }
        for (key, _) in &self.demanded {
            retain_ancestry(key);
        }
        for (_, key) in self.selected_locations.keys() {
            retain_ancestry(key);
        }
        if let Some((_, key)) = &self.focused {
            retain_ancestry(key);
        }
        if let Some((key, _)) = &self.navigation_target {
            retain_ancestry(key);
        }
        let removed = self
            .branches
            .keys()
            .filter(|key| !retained.contains(key))
            .cloned()
            .collect::<Vec<_>>();
        for key in removed {
            self.detach(&key);
            self.branches.remove(&key);
        }
        if self.branches.capacity() > 64.max(self.branches.len().saturating_mul(4)) {
            self.branches
                .shrink_to(self.branches.len().saturating_mul(2));
        }
        if self.pages.capacity() > MAX_CACHED_PAGES.max(self.pages.len().saturating_mul(4)) {
            self.pages.shrink_to(self.pages.len().saturating_mul(2));
        }
        if self.selected_locations.capacity()
            > 64.max(self.selected_locations.len().saturating_mul(4))
        {
            self.selected_locations
                .shrink_to(self.selected_locations.len().saturating_mul(2));
        }
    }

    pub(in crate::gui) fn root_total(&self) -> Option<usize> {
        self.branches
            .get(&TreeBranch::default())
            .and_then(|branch| branch.total)
    }

    /// Display-only: retained root geometry while refreshed forest rows remain visible.
    pub(super) fn display_root_total(&self, now: Instant) -> Option<usize> {
        let forest = TreeBranch::default();
        let branch = self.branches.get(&forest)?;
        branch.total.or_else(|| {
            (self.retention.visible(now)
                && self
                    .pages
                    .iter()
                    .any(|((key, _), page)| key == &forest && page.retained && page.stale))
            .then_some(branch.layout_len)
        })
    }

    /// Only the optional tail changes; keep physical-root pages and expansions.
    pub(super) fn sync_forest(
        &mut self,
        roots: &[PathBuf],
        other_tracks: bool,
        now: Instant,
    ) -> bool {
        let total = roots.len() + usize::from(other_tracks);
        if self.root_total() == Some(total) {
            return false;
        }
        let forest = TreeBranch::default();
        let offset = roots.len() / self.page_size * self.page_size;
        self.begin(forest.clone(), offset, 0);
        self.accept(
            &forest,
            0,
            forest_page(roots, other_tracks, offset, self.page_size),
            now,
        );
        if !other_tracks {
            let other = forest
                .child_row(roots.len(), &DirectoryRow::OtherTracks)
                .unwrap();
            if let Some(branch) = self.branches.get_mut(&other) {
                branch.pending = None;
            }
            self.pages.retain(|(candidate, _), _| candidate != &other);
            self.demanded.retain(|(candidate, _)| candidate != &other);
            self.selected_locations
                .retain(|(_, branch), _| branch != &other);
            if self
                .navigation_target
                .as_ref()
                .is_some_and(|(branch, index)| {
                    branch == &other || (branch.is_forest() && *index >= total)
                })
            {
                self.navigation_target = None;
            }
            if self
                .focused
                .as_ref()
                .is_some_and(|key| !self.selected_locations.contains_key(key))
            {
                self.focused = None;
            }
        }
        true
    }

    pub(in crate::gui) fn clear(&mut self) {
        self.branches.clear();
        self.saved_expansions = Default::default();
        self.grouped_roots = HashSet::new();
        self.selected_locations = HashMap::new();
        self.invalidate();
    }

    /// Retire track authority immediately, preserving display until its fixed deadline.
    pub(super) fn invalidate_payloads_at(&mut self, now: Instant) -> bool {
        self.expire_refresh(now);
        let mut changed = false;
        self.pages.retain(|_, page| !page.failed);
        for branch in self.branches.values_mut() {
            branch.retired = false;
            branch.pending = None;
        }
        for page in self.pages.values_mut() {
            if !page.stale_tracks
                && page
                    .rows
                    .iter()
                    .any(|row| matches!(row, DirectoryRow::Track(_)))
            {
                page.stale_tracks = true;
                page.failed = false;
                changed = true;
                if !page.stale {
                    self.retention.begin(now);
                    page.retained = self.retention.visible(now);
                }
            }
        }
        changed
    }

    /// Same-query revisions retire all positional authority without blanking rows.
    pub(super) fn refresh(&mut self, now: Instant) {
        self.expire_refresh(now);
        self.projection_revision = self.projection_revision.wrapping_add(1);
        self.pages.retain(|_, page| !page.failed);
        for page in self.pages.values_mut() {
            if !page.stale && !page.stale_tracks && !page.rows.is_empty() {
                self.retention.begin(now);
                page.retained = self.retention.visible(now);
            }
            page.stale = true;
            if !self.retention.visible(now) {
                page.rows.clear();
            }
        }
        self.retire_geometry();
    }

    pub(super) fn refresh_deadline(&self) -> Option<Instant> {
        self.retention
            .deadline()
            .filter(|_| self.pages.values().any(|page| page.retained))
    }

    fn settle_refresh(&mut self) {
        if !self
            .pages
            .values()
            .any(|page| page.stale || page.stale_tracks)
        {
            self.retention.clear();
        }
    }

    pub(super) fn expire_refresh(&mut self, now: Instant) -> bool {
        if !self.retention.expire(now) {
            return false;
        }
        let mut changed = false;
        for page in self.pages.values_mut() {
            if page.retained {
                if page.stale {
                    changed |= !page.rows.is_empty();
                    page.rows.clear();
                } else if page.stale_tracks {
                    // Keep mixed-page directory slots at their original offsets.
                    changed |= page
                        .rows
                        .iter()
                        .any(|row| matches!(row, DirectoryRow::Track(_)));
                }
                page.retained = false;
            }
        }
        changed
    }

    /// Release revision-specific payloads and tokens, retaining nonempty geometry.
    pub(in crate::gui) fn invalidate(&mut self) {
        self.projection_revision = self.projection_revision.wrapping_add(1);
        self.pages.clear();
        self.retention.clear();
        self.retire_geometry();
    }

    fn retire_geometry(&mut self) {
        self.demanded = HashSet::new();
        self.navigation_target = None;
        self.focused = None;
        for branch in self.branches.values_mut() {
            branch.pending = None;
            branch.retired = false;
            branch.total = None;
            branch.layout_len = branch.layout_len.max(1);
            branch.stale_children = branch.children.keys().copied().collect();
        }
        self.reclaim_branches();
        self.refresh_visible();
    }

    fn detach(&mut self, child: &TreeBranch) {
        let parent = self
            .branches
            .get_mut(child)
            .and_then(|branch| branch.parent.take());
        if let Some((parent, index)) = parent
            && let Some(branch) = self.branches.get_mut(&parent)
        {
            branch.children.remove(&index);
            branch.stale_children.remove(&index);
            branch.reclaim_stale_capacity();
        }
    }

    fn attach(&mut self, parent: &TreeBranch, index: usize, child: &TreeBranch) {
        self.detach(child);
        let displaced = self
            .branches
            .get(parent)
            .and_then(|branch| branch.children.get(&index))
            .cloned();
        if let Some(displaced) = displaced {
            self.detach(&displaced);
        }
        let branch = self.branches.entry(parent.clone()).or_default();
        branch.children.insert(index, child.clone());
        branch.stale_children.remove(&index);
        branch.reclaim_stale_capacity();
        self.branches.entry(child.clone()).or_default().parent = Some((parent.clone(), index));
    }

    pub(in crate::gui) fn expand(&mut self, key: &TreeBranch) {
        self.projection_revision = self.projection_revision.wrapping_add(1);
        self.branches.entry(key.clone()).or_default().expanded = true;
        let location = self.pages.iter().find_map(|((parent, offset), page)| {
            if page.stale {
                return None;
            }
            page.rows.iter().enumerate().find_map(|(index, row)| {
                (parent.child_row(offset + index, row).as_ref() == Some(key))
                    .then(|| (parent.clone(), offset + index))
            })
        });
        if let Some((parent, index)) = location {
            self.attach(&parent, index, key);
        }
        self.refresh_visible();
    }

    pub(in crate::gui) fn collapse(&mut self, key: &TreeBranch) {
        self.projection_revision = self.projection_revision.wrapping_add(1);
        if let Some(branch) = self.branches.get_mut(key) {
            branch.expanded = false;
        }
        let in_subtree = |candidate: &TreeBranch| {
            candidate == key
                || (candidate.root == key.root
                    && match (&candidate.path, &key.path) {
                        (Some(candidate), Some(key)) => candidate.starts_with(key),
                        _ => false,
                    })
        };
        for (candidate, branch) in &mut self.branches {
            if in_subtree(candidate) {
                branch.pending = None;
            }
        }
        self.detach(key);
        self.demanded
            .retain(|(candidate, _)| !in_subtree(candidate));
        self.pages
            .retain(|(candidate, _), _| !in_subtree(candidate));
        self.navigation_target = None;
        if self
            .focused
            .as_ref()
            .is_some_and(|(_, source)| in_subtree(source))
        {
            self.focused = None;
        }
        self.reclaim_branches();
        self.refresh_visible();
    }

    pub(in crate::gui) fn expanded(&self, key: &TreeBranch) -> bool {
        self.branches.get(key).is_some_and(|branch| branch.expanded)
    }

    pub(in crate::gui) fn status(&self, key: &TreeBranch) -> BranchStatus {
        let Some(branch) = self.branches.get(key) else {
            return BranchStatus::Unloaded;
        };
        if branch.pending.is_some() {
            BranchStatus::Loading
        } else if branch.retired {
            BranchStatus::Retired
        } else if branch.total == Some(0) {
            BranchStatus::Empty
        } else if self
            .pages
            .iter()
            .any(|((candidate, _), page)| candidate == key && page.failed)
        {
            BranchStatus::Error
        } else if branch.total.is_some() {
            BranchStatus::Ready
        } else {
            BranchStatus::Unloaded
        }
    }

    fn refresh_visible(&mut self) {
        let mut segments = Vec::new();
        let mut start = 0;
        self.flatten(
            &TreeBranch::default(),
            0,
            &mut start,
            &mut HashSet::new(),
            &mut segments,
        );
        if self.segments != segments {
            self.projection_revision = self.projection_revision.wrapping_add(1);
        }
        self.segments = segments;
        self.row_count = start;
    }

    fn flatten(
        &self,
        key: &TreeBranch,
        depth: usize,
        start: &mut usize,
        visited: &mut HashSet<TreeBranch>,
        segments: &mut Vec<Segment>,
    ) {
        if !visited.insert(key.clone()) {
            return;
        }
        let branch = self.branches.get(key);
        let total = branch.map_or(1, |branch| branch.layout_len);
        let mut offset = 0;
        if let Some(branch) = branch {
            for (index, child) in &branch.children {
                if *index >= total || !self.expanded(child) {
                    continue;
                }
                let len = index + 1 - offset;
                segments.push(Segment {
                    start: *start,
                    len,
                    branch: key.clone(),
                    offset,
                    depth,
                });
                *start += len;
                self.flatten(child, depth + 1, start, visited, segments);
                offset = index + 1;
            }
        }
        if offset < total {
            segments.push(Segment {
                start: *start,
                len: total - offset,
                branch: key.clone(),
                offset,
                depth,
            });
            *start += total - offset;
        }
    }

    pub(in crate::gui) fn projection_revision(&self) -> u64 {
        self.projection_revision
    }
    pub(in crate::gui) fn row_count(&self) -> usize {
        self.row_count
    }

    fn segment(&self, index: usize) -> Option<&Segment> {
        let position = self
            .segments
            .partition_point(|segment| segment.start + segment.len <= index);
        self.segments
            .get(position)
            .filter(|segment| index >= segment.start)
    }

    /// Logical sibling counts survive eviction of viewport payload pages.
    pub(super) fn visit_guides(&self, index: usize, mut visit: impl FnMut(usize, bool, bool)) {
        let Some(segment) = self.segment(index) else {
            return;
        };
        let mut key = &segment.branch;
        let mut offset = segment.offset + index - segment.start;
        for depth in (1..=segment.depth).rev() {
            let Some(branch) = self.branches.get(key) else {
                break;
            };
            let continues = offset + 1 < branch.layout_len;
            visit(depth - 1, continues, depth == segment.depth);
            let Some((parent, position)) = &branch.parent else {
                break;
            };
            key = parent;
            offset = *position;
        }
    }

    fn visit_stale_ancestors(&self, key: &TreeBranch, mut visit: impl FnMut(&TreeBranch, usize)) {
        let mut child = key;
        for _ in 0..self.branches.len() {
            let Some((parent, index)) = self
                .branches
                .get(child)
                .and_then(|branch| branch.parent.as_ref())
            else {
                break;
            };
            let Some(branch) = self.branches.get(parent) else {
                break;
            };
            if branch.stale_children.contains(index) {
                visit(parent, index / self.page_size * self.page_size);
            }
            child = parent;
        }
    }

    #[cfg(test)]
    pub(in crate::gui) fn cached_row(
        &self,
        branch: &TreeBranch,
        index: usize,
    ) -> Option<&DirectoryRow> {
        self.cached_rows(branch, index..index + 1)?.first()
    }

    pub(in crate::gui) fn cached_rows(
        &self,
        branch: &TreeBranch,
        range: Range<usize>,
    ) -> Option<&[DirectoryRow]> {
        self.pages.iter().find_map(|((candidate, start), page)| {
            if candidate == branch && range.start >= *start {
                let rows = page.rows.get(range.start - start..range.end - start)?;
                page.authoritative(rows).then_some(rows)
            } else {
                None
            }
        })
    }

    pub(in crate::gui) fn item(&self, index: usize) -> Option<TreeItem> {
        self.item_at(index, None)
    }

    pub(super) fn display_item(&self, index: usize, now: Instant) -> Option<TreeItem> {
        self.item_at(index, Some(now))
    }

    fn item_at(&self, index: usize, display: Option<Instant>) -> Option<TreeItem> {
        let segment = self.segment(index)?;
        let child_index = segment.offset + index - segment.start;
        let offset = child_index / self.page_size * self.page_size;
        let cached = self.pages.get(&(segment.branch.clone(), offset));
        let row = cached
            .and_then(|page| {
                page.rows
                    .get(child_index - offset)
                    .filter(|row| match display {
                        Some(now) => {
                            !page.failed
                                && (page.authoritative(std::slice::from_ref(*row))
                                    || (page.retained && self.retention.visible(now)))
                        }
                        None => page.authoritative(std::slice::from_ref(*row)),
                    })
            })
            .cloned()
            .or_else(|| {
                let branch = self.branches.get(&segment.branch)?;
                if branch.stale_children.contains(&child_index) {
                    return None;
                }
                branch.children.get(&child_index).map(TreeBranch::row)
            });
        if let Some(row) = row {
            let branch = segment.branch.child_row(child_index, &row);
            let (expanded, status) = branch
                .as_ref()
                .map(|key| (self.expanded(key), self.status(key)))
                .unwrap_or((false, BranchStatus::Ready));
            Some(TreeItem::Entry(VisibleDirectoryRow {
                row,
                depth: segment.depth,
                expanded,
                status,
                branch,
            }))
        } else {
            let mut ancestor_failure = None;
            self.visit_stale_ancestors(&segment.branch, |parent, offset| {
                if self.status(parent) == BranchStatus::Retired {
                    ancestor_failure = Some((parent.clone(), offset, BranchStatus::Retired));
                    return;
                }
                if self
                    .pages
                    .get(&(parent.clone(), offset))
                    .is_some_and(|page| page.failed)
                {
                    ancestor_failure = Some((parent.clone(), offset, BranchStatus::Error));
                }
            });
            if let Some((branch, offset, status)) = ancestor_failure {
                return Some(TreeItem::Placeholder {
                    branch,
                    offset,
                    depth: segment.depth,
                    status,
                });
            }
            let status = if cached.is_some_and(|page| page.failed) {
                BranchStatus::Error
            } else if self.status(&segment.branch) == BranchStatus::Retired {
                BranchStatus::Retired
            } else if self
                .branches
                .get(&segment.branch)
                .is_some_and(|branch| branch.pending.is_some())
            {
                BranchStatus::Loading
            } else {
                BranchStatus::Unloaded
            };
            Some(TreeItem::Placeholder {
                branch: segment.branch.clone(),
                offset,
                depth: segment.depth,
                status,
            })
        }
    }

    pub(super) fn row_matches(&self, index: usize, node: &super::LibraryNode) -> bool {
        matches!(self.item(index), Some(TreeItem::Entry(entry))
            if RowIdentity::from(&entry.row) == RowIdentity::from(node))
    }

    /// Compact query intervals, independent of the bounded payload cache.
    pub(in crate::gui) fn range_spans(&self, range: Range<usize>) -> Option<Vec<TreeRangeSpan>> {
        if range.start >= range.end || range.end > self.row_count {
            return None;
        }
        let mut spans = Vec::new();
        for segment in &self.segments {
            let start = range.start.max(segment.start);
            let end = range.end.min(segment.start + segment.len);
            if start >= end {
                continue;
            }
            let total = self.branches.get(&segment.branch)?.total?;
            spans.push(TreeRangeSpan {
                branch: segment.branch.clone(),
                offset: segment.offset + start - segment.start,
                len: end - start,
                total,
            });
        }
        Some(spans)
    }

    /// Revalidate retained expanded identities before using their frozen geometry.
    pub(in crate::gui) fn range_checks(
        &self,
        range: Range<usize>,
    ) -> Option<Vec<(TreeRangeSpan, TreeBranch)>> {
        let mut checks = BTreeMap::new();
        for segment in &self.segments {
            if range.start >= segment.start + segment.len || range.end <= segment.start {
                continue;
            }
            let mut child = &segment.branch;
            for _ in 0..self.branches.len() {
                let Some((parent, index)) = self
                    .branches
                    .get(child)
                    .and_then(|branch| branch.parent.as_ref())
                else {
                    break;
                };
                if let Some(branch) = self.branches.get(parent)
                    && branch.stale_children.contains(index)
                {
                    let total = branch.total?;
                    checks.insert(
                        (parent.clone(), *index),
                        (
                            TreeRangeSpan {
                                branch: parent.clone(),
                                offset: *index,
                                len: 1,
                                total,
                            },
                            child.clone(),
                        ),
                    );
                }
                child = parent;
            }
        }
        Some(checks.into_values().collect())
    }

    /// Demand viewport pages only, at most one active query per occurrence.
    pub(in crate::gui) fn requests_for_range(
        &mut self,
        range: Range<usize>,
    ) -> Vec<(TreeBranch, usize)> {
        self.clock += 1;
        let mut demanded = HashSet::new();
        let first = self
            .segments
            .partition_point(|segment| segment.start + segment.len <= range.start);
        for segment in self.segments[first..]
            .iter()
            .take_while(|segment| segment.start < range.end)
        {
            let start = range.start.max(segment.start);
            let end = range.end.min(segment.start + segment.len);
            if start >= end {
                continue;
            }
            let first = (segment.offset + start - segment.start) / self.page_size * self.page_size;
            let last = (segment.offset + end - segment.start - 1) / self.page_size * self.page_size;
            for offset in (first..=last).step_by(self.page_size) {
                demanded.insert((segment.branch.clone(), offset));
            }
            self.visit_stale_ancestors(&segment.branch, |parent, offset| {
                demanded.insert((parent.clone(), offset));
            });
        }
        let demand_changed = self.demanded != demanded;
        self.demanded = demanded;
        let mut keys = self.demanded.iter().collect::<Vec<_>>();
        keys.sort();
        let mut requested = None;
        let requests = keys
            .into_iter()
            .filter(|(key, offset)| {
                if let Some(page) = self.pages.get_mut(&(key.clone(), *offset)) {
                    page.touched = self.clock;
                    if (!page.stale && !page.stale_tracks) || page.failed {
                        return false;
                    }
                }
                if requested == Some(key)
                    || self
                        .branches
                        .get(key)
                        .is_some_and(|branch| branch.pending.is_some() || branch.retired)
                {
                    return false;
                }
                requested = Some(key);
                true
            })
            .cloned()
            .collect();
        self.evict();
        if demand_changed {
            self.reclaim_branches();
        }
        requests
    }

    pub(super) fn remember_range(
        &mut self,
        rows: HashMap<super::LibraryNode, (TreeBranch, usize)>,
    ) {
        self.selected_locations.extend(
            rows.into_iter()
                .map(|(node, (branch, index))| ((node, branch), index)),
        );
    }

    pub(in crate::gui) fn remember_selection(
        &mut self,
        nodes: &HashSet<super::LibraryNode>,
        tracks: &HashSet<i64>,
    ) {
        let selected = |node: &super::LibraryNode| {
            nodes.contains(node)
                || matches!(node, super::LibraryNode::Track(id) if tracks.contains(id))
        };
        self.selected_locations
            .retain(|(node, _), _| selected(node));
        if self
            .focused
            .as_ref()
            .is_some_and(|key| !self.selected_locations.contains_key(key))
        {
            self.focused = None;
        }
        for ((key, offset), page) in &self.pages {
            if page.stale {
                continue;
            }
            for (index, row) in page.rows.iter().enumerate() {
                if !page.authoritative(std::slice::from_ref(row)) {
                    continue;
                }
                let node = match row {
                    DirectoryRow::OtherTracks => super::LibraryNode::OtherTracks,
                    DirectoryRow::Directory { path } => {
                        super::LibraryNode::Directory(std::sync::Arc::from(path.as_path()))
                    }
                    DirectoryRow::Track(track) => super::LibraryNode::Track(track.id),
                };
                if selected(&node) {
                    self.selected_locations
                        .insert((node, key.clone()), offset + index);
                }
            }
        }
        for (parent, branch) in &self.branches {
            for (index, key) in &branch.children {
                if branch.stale_children.contains(index) {
                    continue;
                }
                let node = key.node();
                if selected(&node) {
                    self.selected_locations
                        .insert((node, parent.clone()), *index);
                }
            }
        }
        self.reclaim_branches();
    }

    /// Install query-verified positional anchors without touching selection/focus.
    /// Only one ancestry chain is retained; payloads still use the bounded page LRU.
    pub(in crate::gui) fn reveal_playing(
        &mut self,
        root_index: Option<usize>,
        roots: &[PathBuf],
        other_tracks: bool,
        locations: &[rivu_protocol::model::LibraryLocation],
    ) -> Option<(TreeBranch, usize)> {
        let (root_index, row) = if let Some(index) = root_index {
            (
                index,
                DirectoryRow::Directory {
                    path: roots.get(index)?.clone(),
                },
            )
        } else {
            (roots.len(), DirectoryRow::OtherTracks)
        };
        let forest = TreeBranch::default();
        let entry = self.branches.entry(forest.clone()).or_default();
        let total =
            roots.len() + usize::from(other_tracks || matches!(row, DirectoryRow::OtherTracks));
        entry.total = Some(total);
        entry.layout_len = total;
        let mut branch = forest.child_row(root_index, &row)?;
        self.attach(&forest, root_index, &branch);
        for location in locations {
            let entry = self.branches.entry(branch.clone()).or_default();
            entry.expanded = true;
            entry.total = Some(location.total);
            entry.layout_len = location.total;
            if let Some(path) = &location.child {
                let child = branch.child(location.offset, path);
                self.attach(&branch, location.offset, &child);
                branch = child;
            }
        }
        self.refresh_visible();
        let offset = locations.last()?.offset;
        self.location_index(&branch, offset)?;
        Some((branch, offset))
    }

    pub(in crate::gui) fn location_index(&self, key: &TreeBranch, index: usize) -> Option<usize> {
        self.segments
            .iter()
            .find(|segment| {
                segment.branch == *key
                    && index >= segment.offset
                    && index < segment.offset + segment.len
            })
            .map(|segment| segment.start + index - segment.offset)
    }

    /// Resolve action ordering in one pass, independently of keyboard focus.
    pub(super) fn first_indices(&self) -> HashMap<&super::LibraryNode, usize> {
        let mut indices = HashMap::with_capacity(self.selected_locations.len());
        for ((node, branch), offset) in &self.selected_locations {
            if let Some(index) = self.location_index(branch, *offset) {
                indices
                    .entry(node)
                    .and_modify(|first: &mut usize| *first = (*first).min(index))
                    .or_insert(index);
            }
        }
        indices
    }

    /// Keep the clicked occurrence distinct from the deduplicated action selection.
    pub(in crate::gui) fn focus_selection(&mut self, node: &super::LibraryNode, index: usize) {
        let Some(segment) = self.segment(index) else {
            self.focused = None;
            return;
        };
        let source = segment.branch.clone();
        let offset = segment.offset + index - segment.start;
        self.selected_locations
            .insert((node.clone(), source.clone()), offset);
        self.focused = Some((node.clone(), source));
    }

    pub(in crate::gui) fn selected_index(&self) -> Option<usize> {
        self.focused
            .as_ref()
            .and_then(|key| {
                self.selected_locations
                    .get(key)
                    .and_then(|index| self.location_index(&key.1, *index))
            })
            .or_else(|| {
                self.selected_locations
                    .iter()
                    .filter_map(|((_, key), index)| self.location_index(key, *index))
                    .min()
            })
    }

    pub(in crate::gui) fn parent_index(&self, index: usize) -> Option<usize> {
        let depth = self.segment(index)?.depth;
        self.segments
            .iter()
            .rev()
            .find(|segment| segment.start < index && segment.depth < depth)
            .map(|segment| segment.start + segment.len - 1)
    }

    pub(in crate::gui) fn cancel_navigation(&mut self) {
        if self.navigation_target.take().is_some() {
            self.reclaim_branches();
        }
    }

    pub(in crate::gui) fn defer_selection(&mut self, index: usize) {
        self.navigation_target = self.segment(index).map(|segment| {
            (
                segment.branch.clone(),
                segment.offset + index - segment.start,
            )
        });
    }

    pub(in crate::gui) fn ready_selection(&mut self) -> Option<usize> {
        let (key, child_index) = self.navigation_target.as_ref()?;
        let index = self.location_index(key, *child_index)?;
        if matches!(self.item(index), Some(TreeItem::Entry(_))) {
            self.navigation_target = None;
            self.reclaim_branches();
            Some(index)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refresh_retains_display_until_deadline_but_not_authority_or_late_results() {
        use std::time::Duration;
        let start = Instant::now();
        let mut tree = DirectoryTree::default();
        let forest = branch("");
        accept(&mut tree, &forest, 0, 1, &["/a", "/b"], 2);
        tree.refresh(start);
        let deadline = tree.refresh_deadline().unwrap();
        let before = deadline - Duration::from_nanos(1);
        tree.refresh(start + Duration::from_millis(150));
        assert_eq!(tree.refresh_deadline(), Some(deadline));
        assert!(matches!(
            tree.display_item(0, before),
            Some(TreeItem::Entry(_))
        ));
        assert!(matches!(tree.item(0), Some(TreeItem::Placeholder { .. })));
        assert_eq!(tree.root_total(), None);
        assert_eq!(
            tree.display_root_total(before),
            Some(2),
            "the header keeps the retained count instead of flashing Loading"
        );
        assert_eq!(tree.display_root_total(deadline), None);
        assert!(!tree.row_matches(
            0,
            &super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/a")))
        ));
        assert!(tree.cached_rows(&forest, 0..1).is_none());
        assert!(tree.range_spans(0..1).is_none());
        tree.defer_selection(0);
        assert!(tree.ready_selection().is_none());
        assert_eq!(tree.requests_for_range(0..2), vec![(forest.clone(), 0)]);
        assert!(!tree.accept(&forest, 1, page(&["/late"], 1), start));
        tree.begin(forest.clone(), 0, 2);
        assert!(!tree.expire_refresh(before));
        assert!(matches!(
            tree.display_item(0, deadline),
            Some(TreeItem::Placeholder { .. })
        ));
        assert!(tree.expire_refresh(deadline));
        assert!(
            tree.request_pending(&forest, 2),
            "expiry must not cancel the fresh query"
        );
        assert_eq!(tree.row_count(), 2);
        assert!(tree.refresh_deadline().is_none());
        assert!(tree.accept(
            &forest,
            2,
            page(&["/new"], 1),
            start + Duration::from_millis(250)
        ));
        assert_eq!(tree.row_count(), 1);
        assert!(matches!(tree.item(0), Some(TreeItem::Entry(_))));
    }

    #[test]
    fn refresh_compares_content_order_and_count_and_moves_the_new_page() {
        use std::time::Duration;
        let start = Instant::now();
        let forest = branch("");
        let mut tree = DirectoryTree::default();
        accept(&mut tree, &forest, 0, 1, &["/a", "/b"], 2);
        for (index, (paths, total, changed)) in [
            (vec!["/a", "/b"], 2, false),
            (vec!["/a", "/new"], 2, true),
            (vec!["/new", "/a"], 2, true),
            (vec!["/new"], 1, true),
            (vec![], 0, true),
        ]
        .into_iter()
        .enumerate()
        {
            let now = start + Duration::from_secs(index as u64);
            tree.refresh(now);
            let previous = tree.pages[&(forest.clone(), 0)].rows.as_ptr();
            let page = page(&paths, total);
            let pointer = page.rows.as_ptr();
            tree.begin(forest.clone(), 0, index as u64 + 2);
            assert!(tree.accept(
                &forest,
                index as u64 + 2,
                page,
                now + Duration::from_millis(100)
            ));
            assert_eq!(
                tree.pages[&(forest.clone(), 0)].rows.as_ptr(),
                if changed { pointer } else { previous }
            );
            assert!(tree.refresh_deadline().is_none());
            assert_eq!(tree.row_count(), total);
        }
    }

    #[test]
    fn fresh_pages_join_the_original_episode_without_extending_it() {
        use std::time::Duration;
        let start = Instant::now();
        let forest = branch("");
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        accept(&mut tree, &forest, 0, 1, &["/a"], 2);
        accept(&mut tree, &forest, 1, 2, &["/b"], 2);
        tree.refresh(start);
        tree.begin(forest.clone(), 0, 3);
        assert!(tree.accept(
            &forest,
            3,
            page(&["/a"], 2),
            start + Duration::from_millis(100)
        ));
        tree.refresh(start + Duration::from_millis(150));
        assert_eq!(
            tree.refresh_deadline(),
            Some(start + Duration::from_millis(200))
        );
        assert!(tree.expire_refresh(start + Duration::from_millis(200)));
        for index in 0..2 {
            assert!(matches!(
                tree.display_item(index, start + Duration::from_millis(200)),
                Some(TreeItem::Placeholder { .. })
            ));
        }
        tree.refresh(start + Duration::from_secs(1));
        assert!(
            tree.refresh_deadline().is_none(),
            "expired pages must not revive"
        );
        tree.begin(forest.clone(), 0, 4);
        assert!(tree.accept(
            &forest,
            4,
            page(&["/fresh"], 2),
            start + Duration::from_secs(1)
        ));
        assert!(matches!(
            tree.display_item(0, start + Duration::from_secs(1)),
            Some(TreeItem::Entry(_))
        ));
        tree.refresh(start + Duration::from_secs(1));
        assert!(tree.refresh_deadline().is_none());
        assert!(tree.pages.values().all(|page| page.rows.is_empty()));
        for (offset, token) in [(0, 5), (1, 6)] {
            tree.begin(forest.clone(), offset, token);
            assert!(tree.accept(
                &forest,
                token,
                page(&["/fresh"], 2),
                start + Duration::from_secs(1)
            ));
        }
        tree.refresh(start + Duration::from_secs(1));
        assert_eq!(
            tree.refresh_deadline(),
            Some(start + Duration::from_secs(1) + rivu_presentation::refresh::REFRESH_RETENTION)
        );
    }

    fn bitrate_track(id: i64) -> DirectoryRow {
        DirectoryRow::Track(rivu_protocol::model::LibraryRow {
            path: format!("/a/{id}.flac").into(),
            title: format!("Track {id}"),
            codec: "flac".into(),
            channels: 2,
            sample_rate: 44_100,
            ..crate::test_support::library_row(id)
        })
    }

    #[test]
    fn bitrate_change_reloads_track_pages_preserving_mixed_rows_and_geometry() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(2);
        let forest = branch("");
        let root = branch("/a");
        accept(&mut tree, &forest, 0, 1, &["/a"], 1);
        tree.expand(&root);
        tree.begin(root.clone(), 0, 2);
        assert!(tree.accept(
            &root,
            2,
            Page {
                total: 2,
                rows: vec![
                    DirectoryRow::Directory {
                        path: "/a/child".into()
                    },
                    bitrate_track(7)
                ],
            },
            Instant::now(),
        ));
        let selected = super::super::LibraryNode::Track(7);
        tree.focus_selection(&selected, 2);
        let projection = tree.projection_revision();
        let start = Instant::now();
        assert!(tree.invalidate_payloads_at(start));
        let deadline = tree.refresh_deadline().unwrap();
        assert!(!tree.invalidate_payloads_at(start + std::time::Duration::from_millis(150)));
        assert!(matches!(
            tree.display_item(2, deadline - std::time::Duration::from_nanos(1)),
            Some(TreeItem::Entry(_))
        ));
        assert!(matches!(
            tree.display_item(2, deadline),
            Some(TreeItem::Placeholder { .. })
        ));
        assert_eq!(tree.root_total(), Some(1));
        assert_eq!(tree.branches[&root].total, Some(2));
        assert_eq!(tree.row_count(), 3);
        assert_eq!(tree.projection_revision(), projection);
        assert!(tree.expanded(&root));
        assert_eq!(tree.selected_index(), Some(2));
        assert!(matches!(tree.item(0), Some(TreeItem::Entry(_))));
        assert!(matches!(tree.item(1), Some(TreeItem::Entry(_))));
        assert!(matches!(tree.item(2), Some(TreeItem::Placeholder { .. })));
        assert!(tree.cached_row(&root, 0).is_some());
        assert!(tree.cached_row(&root, 1).is_none());
        assert_eq!(tree.requests_for_range(0..3), vec![(root.clone(), 0)]);
        assert!(tree.expire_refresh(deadline));
        assert!(matches!(tree.item(1), Some(TreeItem::Entry(_))));
        tree.begin(root.clone(), 0, 3);
        assert!(tree.requests_for_range(0..3).is_empty());
        assert!(tree.accept(
            &root,
            3,
            Page {
                total: 2,
                rows: vec![
                    DirectoryRow::Directory {
                        path: "/a/child".into()
                    },
                    bitrate_track(7)
                ],
            },
            Instant::now(),
        ));
        assert!(tree.cached_row(&root, 1).is_some());
        assert_eq!(tree.selected_index(), Some(2));
        assert!(tree.requests_for_range(0..3).is_empty());
    }

    #[test]
    fn reveal_uses_zero_based_roots_and_keeps_other_at_the_optional_tail() {
        let mut tree = DirectoryTree::default();
        let roots = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        let locations = [rivu_protocol::model::LibraryLocation {
            offset: 0,
            total: 1,
            child: None,
        }];
        let (first, offset) = tree
            .reveal_playing(Some(0), &roots, false, &locations)
            .unwrap();
        assert_eq!(first.root, Some(0));
        assert_eq!(first.path(), Path::new("/a"));
        assert_eq!(tree.location_index(&first, offset), Some(1));
        assert_eq!(tree.root_total(), Some(2));
        let (second, offset) = tree
            .reveal_playing(Some(1), &roots, false, &locations)
            .unwrap();
        assert_eq!(second.root, Some(1));
        assert_eq!(second.path(), Path::new("/b"));
        assert_eq!(tree.location_index(&second, offset), Some(3));
        let (other, offset) = tree.reveal_playing(None, &roots, true, &locations).unwrap();
        assert!(other.is_other_tracks());
        assert_eq!(tree.location_index(&other, offset), Some(5));
        assert_eq!(tree.root_total(), Some(3));

        let mut without_roots = DirectoryTree::default();
        let (other, offset) = without_roots
            .reveal_playing(None, &[], true, &locations)
            .unwrap();
        assert!(other.is_other_tracks());
        assert_eq!(without_roots.location_index(&other, offset), Some(1));
        assert_eq!(without_roots.root_total(), Some(1));
    }

    #[test]
    fn forest_tail_changes_preserve_root_pages_focus_and_cancel_removed_other_demand() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(2);
        let roots = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        let forest = TreeBranch::default();
        tree.begin(forest.clone(), 0, 1);
        tree.accept(&forest, 1, forest_page(&roots, true, 0, 2), Instant::now());
        assert!(tree.sync_forest(&roots, false, Instant::now()));
        assert!(tree.cached_rows(&forest, 0..2).is_some());
        assert_eq!(tree.root_total(), Some(2));
        assert!(tree.sync_forest(&roots, true, Instant::now()));
        let TreeItem::Entry(entry) = tree.item(2).unwrap() else {
            panic!("Other follows the last root across a page boundary");
        };
        let other = entry.branch.unwrap();
        tree.expand(&other);
        tree.begin(other.clone(), 0, 2);
        let selected = super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/b")));
        tree.focus_selection(&selected, 1);
        assert!(tree.sync_forest(&roots, false, Instant::now()));
        assert!(!tree.request_pending(&other, 2));
        assert_eq!(tree.selected_index(), Some(1));
        assert_eq!(tree.row_count(), 2);
        assert!(tree.cached_rows(&forest, 0..2).is_some());
        assert!(!tree.accept(&other, 2, page(&[], 0), Instant::now()));
        assert!(!tree.sync_forest(&roots, false, Instant::now()));
    }

    fn branch(path: &str) -> TreeBranch {
        if path.is_empty() {
            TreeBranch::default()
        } else {
            TreeBranch {
                root: Some(if path == "/b" || path.starts_with("/b/") {
                    1
                } else {
                    0
                }),
                path: Some(path.into()),
                other_tracks: false,
            }
        }
    }

    fn page(paths: &[&str], total: usize) -> Page<DirectoryRow> {
        Page {
            total,
            rows: paths
                .iter()
                .map(|path| DirectoryRow::Directory {
                    path: (*path).into(),
                })
                .collect(),
        }
    }

    fn accept(
        tree: &mut DirectoryTree,
        key: &TreeBranch,
        offset: usize,
        generation: u64,
        paths: &[&str],
        total: usize,
    ) {
        tree.begin(key.clone(), offset, generation);
        assert!(tree.accept(key, generation, page(paths, total), Instant::now()));
    }

    #[test]
    fn content_only_accept_keeps_segments_and_revalidates_expanded_anchors() {
        let mut tree = DirectoryTree::default();
        let forest = branch("");
        let a = branch("/a");
        accept(&mut tree, &forest, 0, 1, &["/a", "/b"], 2);
        tree.expand(&a);
        tree.refresh(Instant::now());
        let revision = tree.projection_revision();
        assert!(tree.branches[&forest].stale_children.contains(&0));
        accept(&mut tree, &forest, 0, 2, &["/a", "/c"], 2);
        assert_eq!(tree.projection_revision(), revision);
        assert!(tree.branches[&forest].stale_children.is_empty());
        assert_eq!(tree.location_index(&a, 0), Some(1));
        assert_eq!(tree.cached_row(&forest, 1), Some(&branch("/c").row()));
    }

    #[test]
    fn viewport_demand_respects_expanded_segment_boundaries_and_empty_ranges() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        let forest = branch("");
        let a = branch("/a");
        let b = branch("/b");
        accept(&mut tree, &forest, 0, 1, &["/a"], 2);
        accept(&mut tree, &forest, 1, 2, &["/b"], 2);
        tree.expand(&a);
        accept(&mut tree, &a, 0, 3, &["/a/first"], 2);
        tree.expand(&b);
        accept(&mut tree, &b, 0, 4, &["/b/first"], 2);

        assert_eq!(tree.requests_for_range(2..3), vec![(a.clone(), 1)]);
        assert!(tree.requests_for_range(3..4).is_empty());
        assert_eq!(tree.requests_for_range(2..5), vec![(a, 1)]);
        assert_eq!(tree.requests_for_range(5..6), vec![(b, 1)]);
        assert!(tree.requests_for_range(6..7).is_empty());
        assert!(tree.requests_for_range(2..2).is_empty());
        assert!(tree.requests_for_range(0..0).is_empty());
    }

    #[test]
    fn cancelled_directory_read_preserves_rows_and_can_be_demanded_again() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(2);
        let forest = branch("");
        accept(&mut tree, &forest, 0, 1, &["/a", "/b"], 4);
        tree.begin(forest.clone(), 2, 2);
        tree.cancel_request(&forest, 2);
        assert_eq!(tree.row_count(), 4);
        assert_eq!(tree.requests_for_range(0..2), Vec::new());
        assert_eq!(tree.requests_for_range(2..4), vec![(forest.clone(), 2)]);
        assert!(!tree.accept(&forest, 2, page(&["/old", "/stale"], 4), Instant::now()));

        tree.begin(forest.clone(), 2, 3);
        tree.cancel_request(&forest, 2);
        assert!(tree.accept(&forest, 3, page(&["/c", "/d"], 4), Instant::now()));
        assert!(tree.requests_for_range(0..4).is_empty());

        tree.begin(forest.clone(), 2, 4);
        tree.fail(&forest, 4);
        tree.begin(branch("/a"), 0, 5);
        let revision = tree.projection_revision();
        tree.cancel_pending();
        assert_eq!(tree.root_total(), Some(4));
        assert_eq!(tree.status(&forest), BranchStatus::Error);
        assert_eq!(tree.projection_revision(), revision);
        assert!(tree.requests_for_range(0..4).is_empty());
        assert!(!tree.accept(&branch("/a"), 5, page(&["/a/stale"], 1), Instant::now()));
    }

    #[test]
    fn page_resize_preserves_current_counts_ancestry_and_focused_identity() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(2);
        let forest = branch("");
        let root = branch("/a");
        let nested = branch("/a/nested");
        let empty = branch("/b");
        accept(&mut tree, &forest, 0, 1, &["/a", "/b"], 2);
        tree.expand(&root);
        accept(&mut tree, &root, 0, 2, &["/a/nested"], 4);
        tree.expand(&nested);
        accept(&mut tree, &nested, 0, 3, &["/a/nested/leaf"], 1);
        tree.expand(&empty);
        accept(&mut tree, &empty, 0, 4, &[], 0);
        let selected =
            super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/a/nested/leaf")));
        tree.focus_selection(&selected, 2);
        tree.begin(root.clone(), 2, 5);
        tree.fail(&root, 5);
        tree.begin(forest.clone(), 0, 6);
        let revision = tree.projection_revision();

        assert!(tree.configure_page_size(3));
        assert_eq!(tree.projection_revision(), revision);
        assert_eq!(tree.root_total(), Some(2));
        assert_eq!(tree.row_count(), 7);
        assert_eq!(tree.selected_index(), Some(2));
        assert!(tree.focused.is_some());
        assert!(tree.pages.is_empty());
        assert_eq!(tree.status(&root), BranchStatus::Ready);
        assert_eq!(tree.status(&empty), BranchStatus::Empty);
        assert!(tree.expanded(&root));
        assert!(tree.expanded(&nested));
        assert!(tree.expanded(&empty));
        assert_eq!(tree.parent_index(2), Some(1));
        assert!(matches!(tree.item(0), Some(TreeItem::Entry(_))));
        assert!(matches!(tree.item(1), Some(TreeItem::Entry(_))));
        assert_eq!(tree.requests_for_range(2..3), vec![(nested, 0)]);
        assert!(!tree.accept(&forest, 6, page(&["/stale"], 1), Instant::now()));
        assert!(!tree.configure_page_size(3));
    }

    #[test]
    fn grouped_projection_preserves_independent_choices_and_never_reuses_tree_children() {
        let mut tree = DirectoryTree::default();
        let forest = branch("");
        let a = branch("/a");
        let b = branch("/b");
        let nested = branch("/a/album");
        accept(&mut tree, &forest, 0, 1, &["/a", "/b"], 2);
        tree.expand(&a);
        accept(&mut tree, &a, 0, 2, &["/a/album"], 1);
        tree.expand(&nested);
        tree.set_grouped(true);
        accept(&mut tree, &forest, 0, 3, &["/a", "/b"], 2);
        assert!(tree.expanded(&a));
        assert!(tree.expanded(&b));
        assert!(!tree.expanded(&nested));
        tree.collapse(&a);
        tree.invalidate();
        accept(&mut tree, &forest, 0, 4, &["/a", "/b"], 2);
        assert!(!tree.expanded(&a));
        assert!(tree.expanded(&b));
        tree.set_grouped(false);
        accept(&mut tree, &forest, 0, 5, &["/a", "/b"], 2);
        assert!(tree.expanded(&a));
        assert!(tree.expanded(&nested));
        assert!(!tree.expanded(&b));
        tree.set_grouped(true);
        accept(&mut tree, &forest, 0, 6, &["/a", "/b"], 2);
        assert!(!tree.expanded(&a));
        assert!(tree.expanded(&b));
        tree.clear();
        accept(&mut tree, &forest, 0, 7, &[], 0);
        assert_eq!(tree.row_count(), 0);
        assert!(tree.pages.len() <= MAX_CACHED_PAGES);
    }

    #[test]
    fn first_request_initializes_placeholder_and_empty_forest_reloads_after_invalidation() {
        let mut tree = DirectoryTree::default();
        let forest = branch("");
        assert_eq!(tree.row_count(), 1);
        assert!(matches!(
            tree.item(0),
            Some(TreeItem::Placeholder {
                offset: 0,
                status: BranchStatus::Unloaded,
                ..
            })
        ));
        assert_eq!(tree.requests_for_range(0..1), vec![(branch(""), 0)]);
        tree.begin(forest.clone(), 0, 1);
        assert!(matches!(tree.item(0), Some(TreeItem::Placeholder {
            branch: key, offset: 0, depth: 0, status: BranchStatus::Loading,
        }) if key == forest));
        assert!(tree.requests_for_range(0..1).is_empty());
        assert!(tree.accept(&forest, 1, page(&[], 0), Instant::now()));
        assert_eq!(tree.row_count(), 0);
        assert_eq!(tree.status(&forest), BranchStatus::Empty);
        assert!(tree.item(0).is_none());
        assert!(tree.configure_page_size(1));
        assert_eq!(tree.root_total(), Some(0));
        assert_eq!(tree.status(&forest), BranchStatus::Empty);
        assert_eq!(tree.row_count(), 0);
        assert!(tree.requests_for_range(0..1).is_empty());

        let revision = tree.projection_revision();
        tree.begin(forest.clone(), 0, 2);
        tree.fail(&forest, 2);
        assert_eq!(tree.row_count(), 0);
        assert!(tree.item(0).is_none());
        assert_eq!(tree.projection_revision(), revision);

        tree.invalidate();
        assert_eq!(tree.row_count(), 1);
        assert!(matches!(
            tree.item(0),
            Some(TreeItem::Placeholder {
                status: BranchStatus::Unloaded,
                ..
            })
        ));
        assert_eq!(tree.requests_for_range(0..1), vec![(forest.clone(), 0)]);
        tree.begin(forest.clone(), 0, 3);
        assert!(matches!(
            tree.item(0),
            Some(TreeItem::Placeholder {
                status: BranchStatus::Loading,
                ..
            })
        ));
        assert!(tree.accept(&forest, 3, page(&["/a"], 1), Instant::now()));
        assert!(matches!(tree.item(0), Some(TreeItem::Entry(_))));
        assert!(tree.requests_for_range(0..1).is_empty());
        tree.clear();
        assert_eq!(tree.row_count(), 1);
        assert_eq!(tree.requests_for_range(0..1), vec![(forest, 0)]);
    }

    #[test]
    fn request_status_retry_and_generation_preserve_selection_and_navigation_projection() {
        for empty in [false, true] {
            let mut tree = DirectoryTree::default();
            let forest = branch("");
            let root = branch("/a");
            accept(&mut tree, &forest, 0, 1, &["/a"], 1);
            tree.expand(&root);
            let node = super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/a")));
            tree.focus_selection(&node, 0);
            tree.defer_selection(1);
            let revision = tree.projection_revision();

            tree.begin(root.clone(), 0, 2);
            assert_eq!(tree.status(&root), BranchStatus::Loading);
            assert!(matches!(
                tree.item(0),
                Some(TreeItem::Entry(VisibleDirectoryRow {
                    status: BranchStatus::Loading,
                    ..
                }))
            ));
            assert!(matches!(
                tree.item(1),
                Some(TreeItem::Placeholder {
                    status: BranchStatus::Loading,
                    ..
                })
            ));
            tree.fail(&root, 1);
            assert!(tree.request_pending(&root, 2));
            tree.fail(&root, 2);
            assert_eq!(tree.status(&root), BranchStatus::Error);
            assert!(matches!(
                tree.item(0),
                Some(TreeItem::Entry(VisibleDirectoryRow {
                    status: BranchStatus::Error,
                    ..
                }))
            ));
            assert!(matches!(
                tree.item(1),
                Some(TreeItem::Placeholder {
                    status: BranchStatus::Error,
                    ..
                })
            ));
            assert!(tree.requests_for_range(1..2).is_empty());
            assert_eq!(tree.ready_selection(), None);

            tree.retry(&root);
            assert_eq!(tree.requests_for_range(1..2), vec![(root.clone(), 0)]);
            tree.begin(root.clone(), 0, 3);
            assert!(!tree.accept(&root, 2, page(&["/a/stale"], 1), Instant::now()));
            assert_eq!(tree.status(&root), BranchStatus::Loading);
            assert_eq!(tree.row_count(), 2);
            assert_eq!(tree.selected_index(), Some(0));
            assert_eq!(tree.parent_index(1), Some(0));
            assert_eq!(tree.projection_revision(), revision);
            let paths: &[&str] = if empty { &[] } else { &["/a/target"] };
            assert!(tree.accept(&root, 3, page(paths, paths.len()), Instant::now()));
            let status = if empty {
                BranchStatus::Empty
            } else {
                BranchStatus::Ready
            };
            assert_eq!(tree.status(&root), status);
            assert!(matches!(tree.item(0), Some(TreeItem::Entry(row)) if row.status == status));
            assert_eq!(tree.row_count(), 1 + paths.len());
            assert_eq!(tree.selected_index(), Some(0));
            assert_eq!(tree.ready_selection(), if empty { None } else { Some(1) });
        }
    }

    #[test]
    fn nested_revision_retry_relocation_and_collapse_keep_correct_ancestry() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        accept(&mut tree, &branch(""), 0, 1, &["/a"], 1);
        tree.expand(&branch("/a"));
        accept(&mut tree, &branch("/a"), 0, 2, &["/a/b"], 3);
        tree.expand(&branch("/a/b"));
        accept(&mut tree, &branch("/a/b"), 0, 3, &["/a/b/leaf"], 2);
        tree.invalidate();
        assert_eq!(
            tree.requests_for_range(3..4),
            vec![(branch(""), 0), (branch("/a"), 0), (branch("/a/b"), 1)]
        );
        tree.begin(branch("/a"), 0, 4);
        tree.fail(&branch("/a"), 4);
        assert!(matches!(tree.item(3), Some(TreeItem::Placeholder {
            branch: key, offset: 0, status: BranchStatus::Error, ..
        }) if key == branch("/a")));
        assert!(!tree.requests_for_range(3..4).contains(&(branch("/a"), 0)));
        tree.retry(&branch("/a"));
        assert!(tree.requests_for_range(3..4).contains(&(branch("/a"), 0)));
        accept(&mut tree, &branch("/a"), 1, 5, &["/a/b"], 3);
        tree.invalidate();
        assert_eq!(
            tree.requests_for_range(4..5),
            vec![(branch(""), 0), (branch("/a"), 1), (branch("/a/b"), 1)]
        );
        tree.collapse(&branch("/a/b"));
        assert_eq!(tree.row_count(), 4);
        accept(&mut tree, &branch("/a"), 1, 6, &["/a/b"], 3);
        tree.expand(&branch("/a/b"));
        assert_eq!(tree.status(&branch("/a/b")), BranchStatus::Unloaded);
        assert_eq!(tree.row_count(), 5);
        accept(&mut tree, &branch("/a/b"), 0, 8, &["/a/b/leaf"], 2);
        assert_eq!(tree.row_count(), 6);
        accept(&mut tree, &branch("/a"), 0, 7, &["/a/other"], 1);
        tree.invalidate();
        assert_eq!(tree.row_count(), 2);
        tree.clear();
        assert_eq!(tree.row_count(), 1);
        assert!(!tree.expanded(&branch("/a/b")));
    }

    #[test]
    fn invalidated_empty_branches_reload_on_visibility_and_settle_without_requerying() {
        for collapsed in [false, true] {
            let mut tree = DirectoryTree::default();
            let forest = branch("");
            let root = branch("/a");
            accept(&mut tree, &forest, 0, 1, &["/a"], 1);
            tree.expand(&root);
            accept(&mut tree, &root, 0, 2, &[], 0);
            if collapsed {
                tree.collapse(&root);
            }

            assert!(tree.configure_page_size(1));
            assert_eq!(
                tree.status(&root),
                if collapsed {
                    BranchStatus::Unloaded
                } else {
                    BranchStatus::Empty
                }
            );
            assert_eq!(tree.row_count(), 1);
            assert_eq!(tree.requests_for_range(0..1), vec![(forest.clone(), 0)]);

            tree.invalidate();
            accept(&mut tree, &forest, 0, 3, &["/a"], 1);
            assert_eq!(tree.status(&root), BranchStatus::Unloaded);
            assert_eq!(tree.expanded(&root), !collapsed);
            if collapsed {
                assert!(tree.requests_for_range(0..tree.row_count()).is_empty());
                tree.expand(&root);
            }
            assert_eq!(
                tree.requests_for_range(0..tree.row_count()),
                vec![(root.clone(), 0)]
            );
            accept(&mut tree, &root, 0, 4, &[], 0);
            assert_eq!(tree.status(&root), BranchStatus::Empty);
            assert_eq!(tree.row_count(), 1);
            assert!(tree.requests_for_range(0..tree.row_count()).is_empty());

            tree.invalidate();
            accept(&mut tree, &forest, 0, 5, &["/a"], 1);
            assert_eq!(
                tree.requests_for_range(0..tree.row_count()),
                vec![(root.clone(), 0)]
            );
            accept(&mut tree, &root, 0, 6, &["/a/new-album"], 1);
            assert!(tree.expanded(&root));
            assert!(matches!(tree.item(1), Some(TreeItem::Entry(row))
                if matches!(&row.row, DirectoryRow::Directory { path } if path == Path::new("/a/new-album"))));
            assert!(tree.requests_for_range(0..tree.row_count()).is_empty());
        }
    }

    #[test]
    fn logical_rows_survive_many_batches_and_payloads_are_bounded() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        for offset in 0..40 {
            assert_eq!(
                tree.requests_for_range(offset..offset + 1),
                vec![(branch(""), offset)]
            );
            accept(
                &mut tree,
                &branch(""),
                offset,
                offset as u64 + 1,
                &[&format!("/directory-{offset}")],
                40,
            );
            assert_eq!(tree.row_count(), 40);
            assert!(tree.pages.len() <= MAX_CACHED_PAGES);
        }
        assert!(matches!(tree.item(0), Some(TreeItem::Placeholder { .. })));
        assert_eq!(tree.requests_for_range(0..1), vec![(branch(""), 0)]);
    }

    #[test]
    fn expanded_anchor_survives_eviction_and_collapse_reexpansion() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        accept(&mut tree, &branch(""), 0, 1, &["/a"], 40);
        tree.expand(&branch("/a"));
        accept(&mut tree, &branch("/a"), 0, 2, &["/a/b"], 1);
        tree.expand(&branch("/a/b"));
        for offset in 1..40 {
            accept(
                &mut tree,
                &branch(""),
                offset,
                offset as u64 + 2,
                &[&format!("/other-{offset}")],
                40,
            );
        }
        assert!(matches!(tree.item(0), Some(TreeItem::Entry(_))));
        tree.collapse(&branch("/a"));
        assert_eq!(tree.row_count(), 40);
        accept(&mut tree, &branch(""), 0, 100, &["/a"], 40);
        tree.expand(&branch("/a"));
        accept(&mut tree, &branch("/a"), 0, 101, &["/a/b"], 1);
        assert!(tree.expanded(&branch("/a/b")));
        assert_eq!(tree.row_count(), 42);
    }

    #[test]
    fn stale_failed_and_collapsed_responses_do_not_retry_or_apply() {
        let mut tree = DirectoryTree::default();
        tree.begin(branch(""), 0, 1);
        tree.begin(branch(""), 0, 2);
        assert!(!tree.accept(&branch(""), 1, page(&["/stale"], 1), Instant::now()));
        tree.fail(&branch(""), 2);
        assert!(tree.requests_for_range(0..1).is_empty());
        accept(&mut tree, &branch(""), 0, 3, &["/a"], 1);
        tree.expand(&branch("/a"));
        tree.begin(branch("/a"), 0, 4);
        tree.collapse(&branch("/a"));
        assert!(!tree.accept(&branch("/a"), 4, page(&["/a/stale"], 1), Instant::now()));
        tree.invalidate();
        assert!(!tree.accept(&branch(""), 3, page(&["/stale"], 1), Instant::now()));
        assert!(!tree.expanded(&branch("/a")));
    }

    #[test]
    fn revision_reattaches_expanded_paths_at_their_new_positions() {
        let mut tree = DirectoryTree::default();
        accept(&mut tree, &branch(""), 0, 1, &["/a"], 1);
        tree.expand(&branch("/a"));
        accept(&mut tree, &branch("/a"), 0, 2, &["/a/x", "/a/y"], 2);
        tree.expand(&branch("/a/x"));
        tree.invalidate();
        accept(&mut tree, &branch("/a"), 0, 3, &["/a/y", "/a/x"], 2);
        assert_eq!(tree.row_count(), 4);
        assert!(
            matches!(tree.item(3), Some(TreeItem::Placeholder { branch: key, .. }) if key == branch("/a/x"))
        );
    }

    #[test]
    fn selected_identity_retains_keyboard_position_after_eviction() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        accept(&mut tree, &branch(""), 0, 1, &["/selected"], 40);
        let nodes = HashSet::from([super::super::LibraryNode::Directory(std::sync::Arc::from(
            Path::new("/selected"),
        ))]);
        tree.remember_selection(&nodes, &HashSet::new());
        for offset in 1..40 {
            accept(
                &mut tree,
                &branch(""),
                offset,
                offset as u64 + 1,
                &[&format!("/other-{offset}")],
                40,
            );
        }
        tree.remember_selection(&nodes, &HashSet::new());
        assert_eq!(tree.selected_index(), Some(0));
        assert!(matches!(tree.item(0), Some(TreeItem::Placeholder { .. })));
        assert!(tree.pages.len() <= MAX_CACHED_PAGES);
    }

    #[test]
    fn page_refresh_relocates_selected_identities_without_erasing_other_pages_or_roots() {
        use crate::gui::library::LibraryNode;

        let mut tree = DirectoryTree::default();
        tree.configure_page_size(2);
        let root = branch("/a");
        let other = branch("/b");
        let directory = |path: &str| LibraryNode::Directory(std::sync::Arc::from(Path::new(path)));
        let moved = directory("/a/moved");
        let removed = directory("/a/removed");
        let outside = directory("/a/outside");
        let truncated = directory("/a/truncated");
        tree.selected_locations = HashMap::from([
            ((moved.clone(), root.clone()), 900),
            ((LibraryNode::Track(7), root.clone()), 0),
            ((removed, root.clone()), 10),
            ((outside.clone(), root.clone()), 2),
            ((truncated, root.clone()), 999),
            ((moved.clone(), other.clone()), 10),
        ]);
        tree.begin(root.clone(), 10, 1);
        assert!(tree.accept(
            &root,
            1,
            Page {
                total: 20,
                rows: vec![
                    DirectoryRow::Track(rivu_protocol::model::LibraryRow {
                        id: 7,
                        path: Default::default(),
                        title: "Selected track".into(),
                        artist: String::new(),
                        album: String::new(),
                        duration: None,
                        codec: String::new(),
                        bitrate_bps: None,
                        bitrate_exact: false,
                        channels: 0,
                        sample_rate: 0,
                        bits_per_sample: None,
                        cue_number: None,
                        favorite: false,
                        missing: false,
                        play_count: 0,
                    }),
                    DirectoryRow::Directory {
                        path: "/a/moved".into(),
                    },
                ],
            },
            Instant::now(),
        ));
        assert_eq!(
            tree.selected_locations,
            HashMap::from([
                ((moved.clone(), root.clone()), 11),
                ((LibraryNode::Track(7), root.clone()), 10),
                ((outside, root), 2),
                ((moved, other), 10),
            ])
        );
    }

    #[test]
    fn measurement_row_reads_do_not_replace_far_viewport_demand() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        for offset in 0..40 {
            assert_eq!(
                tree.requests_for_range(offset..offset + 1),
                vec![(branch(""), offset)]
            );
            accept(
                &mut tree,
                &branch(""),
                offset,
                offset as u64 + 1,
                &[&format!("/row-{offset}")],
                40,
            );
        }
        for _ in 0..4 {
            assert!(matches!(tree.item(0), Some(TreeItem::Placeholder { .. })));
        }
        assert_eq!(tree.demanded, HashSet::from([(branch(""), 39)]));
        assert!(tree.requests_for_range(39..40).is_empty());
        assert!(!tree.pages.contains_key(&(branch(""), 0)));
    }

    #[test]
    fn revision_preserves_deep_geometry_and_selected_position_until_revalidated() {
        let mut tree = DirectoryTree::default();
        accept(&mut tree, &branch(""), 0, 1, &["/a", "/b"], 2);
        tree.expand(&branch("/a"));
        accept(&mut tree, &branch("/a"), 0, 2, &["/a/nested"], 1000);
        tree.expand(&branch("/a/nested"));
        accept(
            &mut tree,
            &branch("/a/nested"),
            0,
            3,
            &["/a/nested/leaf"],
            20,
        );
        let node =
            super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/a/selected")));
        tree.selected_locations.insert((node, branch("/a")), 500);
        assert_eq!(tree.row_count(), 1022);
        assert_eq!(tree.selected_index(), Some(521));
        tree.invalidate();
        assert_eq!(tree.root_total(), None);
        for key in [branch(""), branch("/a"), branch("/a/nested")] {
            assert_eq!(tree.status(&key), BranchStatus::Unloaded);
        }
        assert!(tree.range_spans(0..tree.row_count()).is_none());
        assert_eq!(tree.row_count(), 1022);
        assert_eq!(tree.selected_index(), Some(521));
        assert_eq!(
            tree.requests_for_range(5..6),
            vec![(branch(""), 0), (branch("/a"), 0), (branch("/a/nested"), 0)]
        );
        accept(&mut tree, &branch(""), 0, 4, &["/a", "/b"], 2);
        assert_eq!(tree.selected_index(), Some(521));
        accept(&mut tree, &branch("/a"), 256, 5, &[], 10);
        assert_eq!(tree.row_count(), 32);
        assert_eq!(tree.selected_index(), None);
    }

    #[test]
    fn refreshed_expanded_identity_moves_without_duplicate_old_anchor() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        accept(&mut tree, &branch(""), 0, 1, &["/a"], 1);
        tree.expand(&branch("/a"));
        accept(&mut tree, &branch("/a"), 0, 2, &["/a/x"], 3);
        tree.expand(&branch("/a/x"));
        accept(&mut tree, &branch("/a/x"), 0, 3, &["/a/x/child"], 100);
        tree.invalidate();
        accept(&mut tree, &branch("/a"), 1, 4, &["/a/x"], 3);
        assert_eq!(tree.row_count(), 104);
        assert_eq!(
            tree.branches[&branch("/a")].children,
            BTreeMap::from([(1, branch("/a/x"))])
        );
        assert!(matches!(tree.item(1), Some(TreeItem::Placeholder { .. })));
        assert!(
            matches!(tree.item(2), Some(TreeItem::Entry(VisibleDirectoryRow {
            row: DirectoryRow::Directory { path }, ..
        })) if path == Path::new("/a/x"))
        );
    }

    #[test]
    fn deferred_navigation_tracks_branch_offset_when_sibling_load_changes_preorder() {
        let mut tree = DirectoryTree::default();
        accept(&mut tree, &branch(""), 0, 1, &["/a", "/b"], 2);
        tree.expand(&branch("/a"));
        tree.expand(&branch("/b"));
        tree.defer_selection(3);
        accept(
            &mut tree,
            &branch("/a"),
            0,
            2,
            &["/a/0", "/a/1", "/a/2"],
            100,
        );
        assert!(matches!(tree.item(3), Some(TreeItem::Entry(_))));
        assert_eq!(tree.ready_selection(), None);
        accept(&mut tree, &branch("/b"), 0, 3, &["/b/target"], 1);
        assert_eq!(tree.ready_selection(), Some(102));
    }

    #[test]
    fn overlapping_roots_have_independent_expansion_requests_and_collapse() {
        let mut tree = DirectoryTree::default();
        accept(
            &mut tree,
            &branch(""),
            0,
            1,
            &["/music", "/music/sub", "/other/sub", "/empty"],
            4,
        );
        let root = TreeBranch::default().child(0, Path::new("/music"));
        let overlap = TreeBranch::default().child(1, Path::new("/music/sub"));
        let nested = root.child(0, Path::new("/music/sub"));
        let empty = TreeBranch::default().child(3, Path::new("/empty"));
        tree.expand(&root);
        accept(&mut tree, &root, 0, 2, &["/music/sub"], 1);
        tree.expand(&nested);
        tree.expand(&overlap);
        tree.expand(&empty);
        tree.begin(nested.clone(), 0, 3);
        tree.begin(overlap.clone(), 0, 4);
        assert!(tree.request_pending(&nested, 3));
        assert!(tree.request_pending(&overlap, 4));
        assert!(tree.accept(&nested, 3, page(&["/music/sub/first"], 1), Instant::now()));
        assert!(tree.accept(&overlap, 4, page(&["/music/sub/second"], 1), Instant::now()));
        accept(&mut tree, &empty, 0, 5, &[], 0);
        assert_eq!(tree.root_total(), Some(4));
        assert_eq!(tree.row_count(), 7);
        tree.collapse(&root);
        assert_eq!(tree.row_count(), 5);
        assert!(tree.expanded(&overlap));
        assert!(
            matches!(tree.item(2), Some(TreeItem::Entry(VisibleDirectoryRow {
            row: DirectoryRow::Directory { path }, depth: 1, ..
        })) if path == Path::new("/music/sub/second"))
        );
        assert!(matches!(
            tree.item(4),
            Some(TreeItem::Entry(VisibleDirectoryRow {
                status: BranchStatus::Empty,
                ..
            }))
        ));
        tree.invalidate();
        assert!(!tree.accept(&nested, 3, page(&["/stale"], 1), Instant::now()));
        assert!(!tree.accept(&overlap, 4, page(&["/stale"], 1), Instant::now()));
        tree.begin(overlap.clone(), 0, 6);
        tree.fail(&overlap, 6);
        tree.retry(&overlap);
        assert!(tree.requests_for_range(2..3).contains(&(overlap, 0)));
    }

    #[test]
    fn sparse_preorder_range_plan_crosses_evicted_pages_and_expanded_branches() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        accept(&mut tree, &branch(""), 0, 1, &["/a"], 1);
        tree.expand(&branch("/a"));
        accept(&mut tree, &branch("/a"), 0, 2, &["/a/nested"], 40);
        tree.expand(&branch("/a/nested"));
        accept(
            &mut tree,
            &branch("/a/nested"),
            0,
            3,
            &["/a/nested/entry"],
            20,
        );
        for offset in 1..40 {
            accept(
                &mut tree,
                &branch("/a"),
                offset,
                offset as u64 + 4,
                &[&format!("/a/entry-{offset}")],
                40,
            );
        }
        assert!(tree.pages.len() <= MAX_CACHED_PAGES);
        let spans = tree.range_spans(0..61).unwrap();
        assert_eq!(
            spans,
            vec![
                TreeRangeSpan {
                    branch: branch(""),
                    offset: 0,
                    len: 1,
                    total: 1
                },
                TreeRangeSpan {
                    branch: branch("/a"),
                    offset: 0,
                    len: 1,
                    total: 40
                },
                TreeRangeSpan {
                    branch: branch("/a/nested"),
                    offset: 0,
                    len: 20,
                    total: 20
                },
                TreeRangeSpan {
                    branch: branch("/a"),
                    offset: 1,
                    len: 39,
                    total: 40
                },
            ]
        );
        assert!(tree.range_checks(0..61).unwrap().is_empty());
        let revision = tree.projection_revision();
        tree.invalidate();
        assert_ne!(tree.projection_revision(), revision);
        assert_eq!(tree.row_count(), 61);
        assert!(tree.range_spans(0..61).is_none());
        assert!(tree.range_checks(0..61).is_none());
        // A descendant may refresh before its stale ancestors. Its current count
        // cannot authorize selection through an unverified retained position.
        accept(
            &mut tree,
            &branch("/a/nested"),
            19,
            52,
            &["/a/nested/entry-19"],
            20,
        );
        assert!(tree.range_spans(2..22).is_some());
        assert!(tree.range_checks(2..22).is_none());
        // Fresh ancestor counts still require checking the retained identities.
        accept(&mut tree, &branch(""), 1, 50, &[], 1);
        accept(&mut tree, &branch("/a"), 39, 51, &["/a/entry-39"], 40);
        assert_eq!(tree.range_spans(0..61).unwrap(), spans);
        assert_eq!(tree.range_checks(0..61).unwrap().len(), 2);
        tree.collapse(&branch("/a/nested"));
        assert!(tree.range_spans(0..61).is_none());
    }

    #[test]
    fn focused_overlapping_occurrence_drives_keyboard_parent_and_survives_other_root_collapse() {
        let mut tree = DirectoryTree::default();
        let forest = TreeBranch::default();
        accept(&mut tree, &forest, 0, 1, &["/music", "/music/sub"], 2);
        let root = forest.child(0, Path::new("/music"));
        let overlap = forest.child(1, Path::new("/music/sub"));
        let nested = root.child(0, Path::new("/music/sub"));
        tree.expand(&root);
        accept(&mut tree, &root, 0, 2, &["/music/sub"], 1);
        tree.expand(&nested);
        accept(&mut tree, &nested, 0, 3, &["/music/sub/leaf"], 1);
        tree.expand(&overlap);
        accept(&mut tree, &overlap, 0, 4, &["/music/sub/leaf"], 1);
        let directory =
            super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/music/sub")));
        let leaf = super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new(
            "/music/sub/leaf",
        )));
        let nodes = HashSet::from([directory.clone(), leaf.clone()]);
        tree.remember_selection(&nodes, &HashSet::new());
        tree.focus_selection(&directory, 3);
        assert_eq!(tree.selected_index(), Some(3));
        assert_eq!(tree.first_indices().get(&directory).copied(), Some(1));
        assert_eq!(tree.parent_index(tree.selected_index().unwrap()), None);
        tree.focus_selection(&leaf, 4);
        assert_eq!(tree.selected_index(), Some(4));
        assert_eq!(tree.first_indices().get(&leaf).copied(), Some(2));
        assert_eq!(tree.parent_index(tree.selected_index().unwrap()), Some(3));
        tree.collapse(&root);
        assert_eq!(tree.selected_index(), Some(2));
        assert_eq!(tree.parent_index(tree.selected_index().unwrap()), Some(1));
        assert!(tree.focused.is_some());
        tree.invalidate();
        assert!(tree.focused.is_none());
        accept(&mut tree, &forest, 0, 5, &["/music", "/music/sub"], 2);
        accept(
            &mut tree,
            &overlap,
            0,
            6,
            &["/music/sub/new", "/music/sub/leaf"],
            2,
        );
        tree.focus_selection(&leaf, 3);
        assert_eq!(tree.selected_index(), Some(3));
        assert_eq!(tree.parent_index(tree.selected_index().unwrap()), Some(1));
        tree.collapse(&overlap);
        assert!(tree.focused.is_none());
        assert_eq!(tree.selected_index(), Some(1));
        tree.remember_selection(&HashSet::new(), &HashSet::new());
        assert_eq!(tree.selected_index(), None);
    }

    #[test]
    fn branch_lifecycle_collapsed_visits_release_bookkeeping_and_reject_late_responses() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        let forest = branch("");
        let root = branch("/a");
        accept(&mut tree, &forest, 0, 1, &["/a"], 1);
        tree.expand(&root);
        for index in 0..128 {
            let path = format!("/a/visited-{index}");
            let child = branch(&path);
            let generation = 10 + index as u64 * 3;
            accept(&mut tree, &root, index, generation, &[&path], 128);
            tree.expand(&child);
            accept(&mut tree, &child, 0, generation + 1, &[], 0);
            tree.begin(child.clone(), 0, generation + 2);
            tree.collapse(&child);

            assert!(!tree.branches.contains_key(&child));
            assert_eq!(tree.branches.len(), 2);
            assert!(!tree.request_pending(&child, generation + 2));
            assert!(!tree.accept(&child, generation + 2, page(&["/stale"], 1), Instant::now()));
            tree.fail(&child, generation + 2);
            assert!(!tree.branches.contains_key(&child));
            assert!(tree.pages.len() <= MAX_CACHED_PAGES);
            assert_eq!(tree.row_count(), 129);
        }

        let child = branch("/a/visited-127");
        tree.expand(&child);
        tree.begin(child.clone(), 0, 1_000);
        assert!(!tree.accept(&child, 393, page(&["/stale"], 1), Instant::now()));
        tree.fail(&child, 393);
        tree.cancel_request(&child, 393);
        assert!(tree.request_pending(&child, 1_000));
        assert!(tree.accept(
            &child,
            1_000,
            page(&["/a/visited-127/current"], 1),
            Instant::now()
        ));
        assert!(matches!(tree.item(129), Some(TreeItem::Entry(row))
            if matches!(row.row, DirectoryRow::Directory { ref path }
                if path == Path::new("/a/visited-127/current"))));
    }

    #[test]
    fn branch_lifecycle_pending_and_cached_results_outlive_viewport_but_not_their_owners() {
        let mut tree = DirectoryTree::default();
        let pending = branch("/pending");
        tree.begin(pending.clone(), 0, 1);
        assert!(tree.requests_for_range(0..0).is_empty());
        assert!(tree.request_pending(&pending, 1));

        for index in 0..40 {
            let key = branch(&format!("/visited-{index}"));
            tree.begin(key.clone(), 0, index + 10);
            if index % 2 == 0 {
                tree.fail(&key, index + 10);
            } else {
                assert!(tree.accept(&key, index + 10, page(&[], 0), Instant::now()));
            }
            assert!(tree.request_pending(&pending, 1));
            assert!(tree.branches.len() <= MAX_CACHED_PAGES + 1);
        }
        let evicted = branch("/visited-0");
        assert!(!tree.branches.contains_key(&evicted));
        assert!(!tree.accept(&evicted, 10, page(&["/stale"], 1), Instant::now()));
        tree.fail(&evicted, 10);
        assert!(!tree.branches.contains_key(&evicted));
        assert!(tree.accept(&pending, 1, page(&[], 0), Instant::now()));

        let failed = branch("/failed");
        tree.begin(failed.clone(), 0, 100);
        tree.fail(&failed, 100);
        assert_eq!(tree.status(&failed), BranchStatus::Error);
        tree.retry(&failed);
        assert!(!tree.branches.contains_key(&failed));
        tree.begin(failed.clone(), 0, 101);
        tree.cancel_request(&failed, 100);
        assert!(tree.request_pending(&failed, 101));
        tree.cancel_request(&failed, 101);
        assert!(!tree.branches.contains_key(&failed));

        tree.invalidate();
        assert!(tree.branches.is_empty());
        for index in 0..512 {
            tree.begin(branch(&format!("/pending-{index}")), 0, index + 1_000);
        }
        tree.cancel_pending();
        assert!(tree.branches.is_empty());
        assert!(tree.branches.capacity() <= 64);
        assert!(!tree.accept(&branch("/pending-0"), 1_000, page(&[], 0), Instant::now()));
    }

    #[test]
    fn branch_lifecycle_hidden_expansions_keep_ancestors_and_restore_after_eviction() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        let forest = branch("");
        let root = branch("/a");
        let nested = branch("/a/nested");
        let other = branch("/b");
        accept(&mut tree, &forest, 0, 1, &["/a"], 40);
        accept(&mut tree, &forest, 1, 2, &["/b"], 40);
        tree.expand(&root);
        accept(&mut tree, &root, 0, 3, &["/a/nested"], 1);
        tree.expand(&nested);
        accept(&mut tree, &nested, 0, 4, &["/a/nested/leaf"], 2);
        tree.expand(&other);
        accept(&mut tree, &other, 0, 5, &["/b/selected"], 1);
        let selected =
            super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/b/selected")));
        tree.focus_selection(&selected, 5);
        tree.begin(nested.clone(), 1, 6);
        tree.collapse(&root);
        assert!(!tree.request_pending(&nested, 6));
        assert!(!tree.accept(&nested, 6, page(&["/stale"], 2), Instant::now()));
        for index in 2..40 {
            accept(
                &mut tree,
                &forest,
                index,
                index as u64 + 10,
                &[&format!("/other-{index}")],
                40,
            );
        }
        assert_eq!(tree.branches.len(), 4);
        assert!(tree.branches.contains_key(&root));
        assert!(!tree.expanded(&root));
        assert!(tree.expanded(&nested));
        assert_eq!(tree.selected_index(), Some(2));
        assert_eq!(tree.parent_index(2), Some(1));
        assert!(tree.focused.is_some());

        tree.invalidate();
        accept(&mut tree, &forest, 0, 100, &["/a"], 40);
        tree.expand(&root);
        assert!(tree.expanded(&nested));
        assert_eq!(tree.row_count(), 44);
        assert_eq!(tree.selected_index(), Some(5));
        assert_eq!(tree.parent_index(2), Some(1));
        tree.collapse(&nested);
        tree.collapse(&root);
        assert!(!tree.branches.contains_key(&nested));
        assert!(!tree.branches.contains_key(&root));
        assert_eq!(tree.selected_index(), Some(2));
    }

    #[test]
    fn branch_lifecycle_selection_owns_hidden_geometry_until_deselected() {
        let mut tree = DirectoryTree::default();
        let forest = branch("");
        let root = branch("/a");
        let other = branch("/b");
        accept(&mut tree, &forest, 0, 1, &["/a", "/b"], 2);
        tree.expand(&root);
        accept(&mut tree, &root, 0, 2, &["/a/selected"], 1);
        tree.expand(&other);
        accept(&mut tree, &other, 0, 3, &["/b/focused"], 1);
        let selected =
            super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/a/selected")));
        let focused =
            super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/b/focused")));
        tree.remember_selection(
            &HashSet::from([selected.clone(), focused.clone()]),
            &HashSet::new(),
        );
        tree.focus_selection(&focused, 3);
        tree.collapse(&root);
        assert!(tree.branches.contains_key(&root));
        assert_eq!(tree.first_indices().get(&selected), None);
        assert_eq!(tree.selected_index(), Some(2));
        assert!(tree.focused.is_some());
        tree.expand(&root);
        assert_eq!(tree.first_indices().get(&selected).copied(), Some(1));
        assert_eq!(tree.selected_index(), Some(3));
        tree.collapse(&root);
        tree.remember_selection(&HashSet::from([focused]), &HashSet::new());
        assert!(!tree.branches.contains_key(&root));
        assert_eq!(tree.selected_index(), Some(2));
        assert!(tree.focused.is_some());
    }
    #[test]
    fn viewport_and_selection_peaks_release_sparse_capacity() {
        let mut tree = DirectoryTree::default();
        tree.configure_page_size(1);
        let forest = branch("");
        accept(&mut tree, &forest, 0, 1, &["/root-0"], 128);
        tree.requests_for_range(0..128);
        for index in 0..128 {
            let path = format!("/root-{index}");
            accept(&mut tree, &forest, index, index as u64 + 2, &[&path], 128);
            let node = super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new(&path)));
            tree.focus_selection(&node, index);
        }
        assert_eq!(tree.pages.len(), 128);
        assert_eq!(tree.selected_locations.len(), 128);
        tree.remember_selection(&HashSet::new(), &HashSet::new());
        assert_eq!(tree.selected_index(), None);
        assert!(tree.selected_locations.capacity() <= 64);
        tree.requests_for_range(0..1);
        assert_eq!(tree.pages.len(), MAX_CACHED_PAGES);
        assert!(tree.pages.capacity() <= MAX_CACHED_PAGES * 4);
        assert!(matches!(tree.item(0), Some(TreeItem::Entry(_))));
        tree.invalidate();
        assert!(tree.pages.is_empty());
        assert!(tree.pages.capacity() <= MAX_CACHED_PAGES);
        assert_eq!(tree.demanded.capacity(), 0);
        assert_eq!(tree.row_count(), 128);
        assert_eq!(tree.requests_for_range(127..128), vec![(forest, 127)]);
    }

    #[test]
    fn verified_or_collapsed_ancestry_releases_stale_position_capacity() {
        for collapse in [false, true] {
            let mut tree = DirectoryTree::default();
            let forest = branch("");
            let root = branch("/a");
            accept(&mut tree, &forest, 0, 1, &["/a"], 1);
            tree.expand(&root);
            let paths = (0..128)
                .map(|index| format!("/a/{index}"))
                .collect::<Vec<_>>();
            let rows = paths.iter().map(String::as_str).collect::<Vec<_>>();
            accept(&mut tree, &root, 0, 2, &rows, 128);
            for path in &paths {
                tree.expand(&branch(path));
            }
            tree.invalidate();
            assert_eq!(tree.branches[&root].stale_children.len(), 128);
            if collapse {
                for path in &paths {
                    tree.collapse(&branch(path));
                }
            } else {
                accept(&mut tree, &root, 0, 3, &[], 0);
            }
            assert!(tree.branches[&root].stale_children.is_empty());
            assert!(tree.branches[&root].stale_children.capacity() <= 64);
            assert!(tree.branches[&root].children.is_empty());
            assert_eq!(tree.row_count(), if collapse { 129 } else { 1 });
        }
    }
}
