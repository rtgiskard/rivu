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
mod tests;
