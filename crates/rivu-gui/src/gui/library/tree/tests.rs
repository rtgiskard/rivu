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
    let node = super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/a/selected")));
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
    let leaf =
        super::super::LibraryNode::Directory(std::sync::Arc::from(Path::new("/music/sub/leaf")));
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
