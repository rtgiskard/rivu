use super::*;
use rivu_protocol::model::{LibraryRow, Page};
use std::collections::HashSet;

fn revisions(library: u64, structure: u64) -> QueryRevisions {
    QueryRevisions {
        library,
        structure,
        ..Default::default()
    }
}

fn range_stamp(revisions: QueryRevisions) -> QueryStamp {
    Query::DirectoryPage {
        path: Default::default(),
        query: None,
        favorite: None,
        missing: None,
        offset: 0,
        limit: 0,
    }
    .stamp(revisions)
}

fn publish_row(library: &mut LibraryBrowser, endpoint: LibraryNode, index: usize) {
    let scope = Scope::capture(library, revisions(7, 3));
    library.publish_selection(LibraryCommit {
        scope,
        endpoint,
        index,
        selected: None,
        multi: false,
        scroll: false,
    });
}

fn scope() -> Scope {
    Scope {
        stamp: range_stamp(revisions(7, 3)),
        projection: Projection::Flat {
            query: Some("filtered".into()),
            favorite: Some(true),
            missing: None,
            sort: LibrarySort::Album,
            revision: 0,
            total: 10_000,
        },
    }
}

fn row(id: i64) -> LibraryRow {
    LibraryRow {
        favorite: true,
        ..crate::test_support::library_row(id)
    }
}

#[test]
fn deferred_navigation_retains_its_manual_intent_when_its_child_page_loads() {
    let cancellations: [Option<fn(&mut LibraryBrowser)>; 3] = [
        None,
        Some(LibraryBrowser::cancel_navigation),
        Some(LibraryBrowser::cancel_manual_selection),
    ];
    for cancellation in cancellations {
        let mut library = LibraryBrowser::default();
        let forest = TreeBranch::default();
        library.prepare_directory(forest.clone(), 0, 256, 1);
        library.accept_directory(
            &forest,
            1,
            Page {
                total: 1,
                rows: vec![DirectoryRow::Directory {
                    path: "/music".into(),
                }],
            },
            std::time::Instant::now(),
        );
        let crate::gui::library::tree::TreeItem::Entry(root) = library.tree.item(0).unwrap() else {
            panic!("loaded root directory");
        };
        let branch = root.branch.unwrap();
        let original = LibraryNode::Directory(Arc::from(branch.path()));
        library.select_node(&original, false);
        library.tree.focus_selection(&original, 0);
        assert!(library.expand_directory(&branch, true));
        library.prepare_directory(branch.clone(), 0, 256, 2);
        let mut intents = crate::gui::coordination::manual_actions::ManualIntents::default();
        let id = intents.begin();
        assert!(library.navigate_tree_row(1).is_none());
        library.defer_manual_navigation(id);
        if let Some(cancel) = cancellation {
            cancel(&mut library);
        }
        let projection = library.tree.projection_revision();
        library.accept_directory(
            &branch,
            2,
            Page {
                total: 2,
                rows: vec![DirectoryRow::Track(row(7)), DirectoryRow::Track(row(8))],
            },
            std::time::Instant::now(),
        );
        assert_ne!(library.tree.projection_revision(), projection);
        assert_eq!(library.selected_nodes(), &HashSet::from([original]));
        assert_eq!(library.tree.selected_index(), Some(0));
        if cancellation.is_some() {
            assert_eq!(library.tree.ready_selection(), None);
        }
        assert_eq!(
            library.take_ready_manual_navigation(),
            cancellation.is_none().then_some((id, 1)),
        );
        assert_eq!(library.take_ready_manual_navigation(), None);
    }
}

fn grouped(
    total: usize,
    page_size: usize,
) -> (LibraryBrowser, TreeBranch, Vec<std::path::PathBuf>) {
    let mut library = LibraryBrowser::default();
    library.toggle_view();
    let roots = vec![std::path::PathBuf::from("/music")];
    let forest = TreeBranch::default();
    library.prepare_directory(forest.clone(), 0, page_size, 1);
    library.accept_directory(
        &forest,
        1,
        Page {
            total: 1,
            rows: vec![DirectoryRow::Directory {
                path: roots[0].clone(),
            }],
        },
        std::time::Instant::now(),
    );
    let crate::gui::library::tree::TreeItem::Entry(entry) = library.tree.item(0).unwrap() else {
        panic!("root header");
    };
    let branch = entry.branch.unwrap();
    load_group(&mut library, &branch, 0, total, page_size, 2);
    (library, branch, roots)
}

fn load_group(
    library: &mut LibraryBrowser,
    branch: &TreeBranch,
    offset: usize,
    total: usize,
    size: usize,
    generation: u64,
) {
    library.prepare_directory(branch.clone(), offset, size, generation);
    library.accept_directory(
        branch,
        generation,
        Page {
            total,
            rows: (offset..(offset + size).min(total))
                .map(|id| DirectoryRow::Track(row(id as i64)))
                .collect(),
        },
        std::time::Instant::now(),
    );
}
#[test]
fn retained_row_click_rejects_rebuilt_coordinates_with_same_row_count() {
    let (mut library, branch, roots) = grouped(4, 4);
    let revisions = revisions(7, 3);
    let rendered = Scope::capture(&library, revisions);
    assert!(library.admits_row(&rendered, 2, revisions));
    publish_row(&mut library, LibraryNode::Track(0), 1);
    library.expand_directory(&branch, false);
    library.expand_directory(&branch, true);
    assert_eq!(library.tree.row_count(), rendered.total());
    assert!(!library.admits_row(&rendered, 2, revisions));
    assert_eq!(library.selected(), &HashSet::from([0]));
    let fresh = Scope::capture(&library, revisions);
    assert!(library.admits_row(&fresh, 2, revisions));
    publish_row(&mut library, LibraryNode::Track(0), 1);
    library
        .start_range_selection(&LibraryNode::Track(2), 3, false, revisions, 4)
        .unwrap();
    loop {
        match library.advance_range(revisions, &roots).unwrap() {
            RangeStep::Query { token, slice } => {
                let Query::LibraryRootPage {
                    path,
                    offset,
                    limit,
                    ..
                } = library.range_query(token, &slice)
                else {
                    panic!("grouped selection recursively pages a root");
                };
                assert_eq!(path, branch.path());
                assert!(offset < 3 && offset + limit <= 3);
                library
                    .complete_range(
                        token,
                        &slice,
                        QueryResponse {
                            revisions,
                            result: Ok(ViewResponse::LibraryPage(Page {
                                total: 4,
                                rows: (offset..offset + limit).map(|id| row(id as i64)).collect(),
                            })),
                        },
                        revisions,
                    )
                    .unwrap();
            }
            RangeStep::Selected(commit) => {
                assert!(library.admits_row(&commit.scope, commit.index, revisions));
                library.publish_selection(commit);
                break;
            }
            RangeStep::Idle => panic!("fresh shift range must converge"),
        }
    }
    assert_eq!(library.selected(), &HashSet::from([0, 1, 2]));
    assert_eq!(library.tree.selected_index(), Some(3));
}

#[test]
fn directory_click_rebases_own_expansion_but_rejects_later_changes() {
    let (mut library, branch, _) = grouped(4, 4);
    let revisions = revisions(7, 3);
    let rendered = Scope::capture(&library, revisions);
    assert!(library.admits_row(&rendered, 0, revisions));
    library.expand_directory(&branch, false);
    assert!(!library.admits_row(&rendered, 0, revisions));
    let admitted = Scope::capture(&library, revisions);
    let endpoint = LibraryNode::Directory(Arc::from(branch.path()));
    assert!(library.admits_row(&admitted, 0, revisions));
    library.publish_selection(LibraryCommit {
        scope: admitted.clone(),
        endpoint: endpoint.clone(),
        index: 0,
        selected: None,
        multi: false,
        scroll: false,
    });
    assert!(library.selected_nodes().contains(&endpoint));
    assert_eq!(library.tree.selected_index(), Some(0));
    library.expand_directory(&branch, true);
    assert!(!library.admits_row(&admitted, 0, revisions));
}

#[test]
fn bitrate_refresh_keeps_click_anchor_for_fresh_range_rows() {
    for flat in [false, true] {
        let baseline = revisions(7, 3);
        let mut library = LibraryBrowser::default();
        if flat {
            library.toggle_view();
        }
        assert!(library.sync_projection(baseline, std::time::Instant::now()));
        let roots = vec![std::path::PathBuf::from("/music")];
        let forest = TreeBranch::default();
        library.prepare_directory(forest.clone(), 0, 4, 1);
        library.accept_directory(
            &forest,
            1,
            Page {
                total: 1,
                rows: vec![DirectoryRow::Directory {
                    path: roots[0].clone(),
                }],
            },
            std::time::Instant::now(),
        );
        let crate::gui::library::tree::TreeItem::Entry(entry) = library.tree.item(0).unwrap()
        else {
            panic!("root header");
        };
        let branch = entry.branch.unwrap();
        if !flat {
            library.expand_directory(&branch, true);
        }
        load_group(&mut library, &branch, 0, 4, 4, 2);
        publish_row(&mut library, LibraryNode::Track(0), 1);
        let old_scope = Scope::capture(&library, baseline);
        let geometry = library.tree.row_count();
        let projection = library.tree.projection_revision();
        let latest = QueryRevisions {
            bitrate: baseline.bitrate + 1,
            ..baseline
        };

        assert!(library.sync_projection(latest, std::time::Instant::now()));
        assert_eq!(library.selected(), &HashSet::from([0]));
        assert_eq!(library.tree.row_count(), geometry);
        assert_eq!(library.tree.projection_revision(), projection);
        assert!(library.tree.cached_row(&branch, 0).is_none());
        assert!(!old_scope.matches(&library, latest));
        load_group(&mut library, &branch, 0, 4, 4, 3);

        for (id, expected) in [
            (3, HashSet::from([0, 1, 2, 3])),
            (2, HashSet::from([0, 1, 2])),
        ] {
            library
                .start_range_selection(&LibraryNode::Track(id), id as usize + 1, false, latest, 4)
                .unwrap();
            let RangeStep::Selected(commit) = library.advance_range(latest, &roots).unwrap() else {
                panic!("fresh cached rows complete the range");
            };
            library.publish_selection(commit);
            assert_eq!(library.selected(), &expected, "flat={flat}");
            assert_eq!(library.range_selection.anchor.as_ref().unwrap().index, 1);
        }
    }
}

#[test]
fn coordinate_change_retires_click_anchor() {
    let (mut library, branch, _) = grouped(4, 4);
    publish_row(&mut library, LibraryNode::Track(0), 1);
    let old_scope = Scope::capture(&library, revisions(7, 3));
    let geometry = library.tree.row_count();
    library.expand_directory(&branch, false);
    assert_ne!(library.tree.row_count(), geometry);
    assert!(!old_scope.matches(&library, revisions(7, 3)));
    assert!(library.range_selection.anchor.is_none());
    let scope = Scope::capture(&library, revisions(7, 3));
    assert_eq!(library.range_selection.interval(&scope, 0), 0..1);
}

#[test]
fn navigation_tracks_prepared_and_uncached_targets_until_commit_or_cancel() {
    let (mut library, branch, _) = grouped(20, 2);
    publish_row(&mut library, LibraryNode::Track(0), 1);
    assert_eq!(library.navigate_tree_row(2), Some(LibraryNode::Track(1)));
    assert_eq!(library.tree.selected_index(), Some(1));
    assert_eq!(library.manual_navigation_index(), Some(2));
    // Preparation precedes the root's cancellation of the previous action.
    let next = library.manual_navigation_index().unwrap() + 1;
    library.cancel_manual_selection();
    assert!(library.navigate_tree_row(next).is_none());
    let mut intents = crate::gui::coordination::manual_actions::ManualIntents::default();
    library.defer_manual_navigation(intents.begin());
    let next = library.manual_navigation_index().unwrap() + 1;
    library.cancel_manual_selection();
    assert!(library.navigate_tree_row(next).is_none());
    let latest = intents.begin();
    library.defer_manual_navigation(latest);
    assert_eq!(next, 4);
    load_group(&mut library, &branch, 2, 20, 2, 3);
    assert_eq!(library.take_ready_manual_navigation(), Some((latest, 4)));
    assert_eq!(library.tree.selected_index(), Some(1));
    publish_row(&mut library, LibraryNode::Track(3), 4);
    assert_eq!(library.manual_navigation_index(), Some(4));
    assert!(library.navigate_tree_row(5).is_none());
    library.cancel_manual_selection();
    assert_eq!(library.manual_navigation_index(), Some(4));
    assert!(library.take_ready_manual_navigation().is_none());
}

#[test]
fn cancelled_owner_range_releases_its_batch_before_loading_the_replacement() {
    let (mut library, branch, roots) = grouped(100, 20);
    publish_row(&mut library, LibraryNode::Track(1), 2);
    library
        .start_range_selection(&LibraryNode::Track(30), 31, false, revisions(7, 3), 20)
        .unwrap();
    let RangeStep::Query { token, slice } = library.advance_range(revisions(7, 3), &roots).unwrap()
    else {
        panic!("uncached range needs a batch")
    };
    library.prepare_query("replacement".into());
    let forest = TreeBranch::default();
    library.prepare_directory(forest.clone(), 0, 20, 3);
    library.accept_directory(
        &forest,
        3,
        Page {
            total: 1,
            rows: vec![DirectoryRow::Directory {
                path: roots[0].clone(),
            }],
        },
        std::time::Instant::now(),
    );
    load_group(&mut library, &branch, 0, 100, 20, 4);
    library
        .start_range_selection(&LibraryNode::Track(50), 51, false, revisions(7, 3), 20)
        .unwrap();
    assert!(matches!(
        library.advance_range(revisions(7, 3), &roots).unwrap(),
        RangeStep::Idle
    ));
    library
        .complete_range(
            token,
            &slice,
            QueryResponse {
                revisions: revisions(7, 3),
                result: Ok(ViewResponse::LibraryPage(Page {
                    total: 100,
                    rows: (slice.offset..slice.offset + slice.len)
                        .map(|id| row(id as i64))
                        .collect(),
                })),
            },
            revisions(7, 3),
        )
        .unwrap();
    assert_eq!(library.selected(), &HashSet::from([1]));
    let RangeStep::Query { token, slice } = library.advance_range(revisions(7, 3), &roots).unwrap()
    else {
        panic!("replacement starts after old batch")
    };
    let query = library.range_query(token, &slice);
    assert!(
        matches!(query, Query::LibraryRootPage { path, query: Some(query), offset: 50, limit: 1, .. }
        if path == branch.path() && query == "replacement")
    );
    library
        .complete_range(
            token,
            &slice,
            QueryResponse {
                revisions: revisions(7, 3),
                result: Ok(ViewResponse::LibraryPage(Page {
                    total: 100,
                    rows: vec![row(50)],
                })),
            },
            revisions(7, 3),
        )
        .unwrap();
    let RangeStep::Selected(commit) = library.advance_range(revisions(7, 3), &roots).unwrap()
    else {
        panic!("range ready")
    };
    assert_eq!(commit.endpoint, LibraryNode::Track(50));
    assert_eq!(library.selected(), &HashSet::from([1]));
    library.publish_selection(commit);
    assert_eq!(library.selected(), &HashSet::from([50]));
}

#[test]
fn owner_range_selection_keeps_evicted_identities_and_rejects_changed_scope() {
    let (mut library, branch, roots) = grouped(1000, 20);
    load_group(&mut library, &branch, 20, 1000, 20, 3);
    publish_row(&mut library, LibraryNode::Track(1), 2);
    library
        .start_range_selection(&LibraryNode::Track(21), 22, false, revisions(7, 3), 20)
        .unwrap();
    let RangeStep::Selected(commit) = library.advance_range(revisions(7, 3), &roots).unwrap()
    else {
        panic!("range ready")
    };
    assert_eq!(commit.endpoint, LibraryNode::Track(21));
    assert_eq!(library.selected(), &HashSet::from([1]));
    library.publish_selection(commit);
    for offset in (100..500).step_by(20) {
        load_group(&mut library, &branch, offset, 1000, 20, offset as u64);
    }
    assert!(library.tree.cached_row(&branch, 1).is_none());
    assert_eq!(library.selected(), &(1..=21).collect::<HashSet<_>>());
    library
        .start_range_selection(&LibraryNode::Track(50), 51, false, revisions(7, 3), 20)
        .unwrap();
    assert!(matches!(
        library.advance_range(revisions(8, 3), &roots).unwrap(),
        RangeStep::Idle
    ));
    assert!(!library.range_pending());
    assert_eq!(library.selected(), &(1..=21).collect::<HashSet<_>>());
}

#[test]
fn transfer_order_survives_uncached_range_loading_and_payload_eviction() {
    for flat in [false, true] {
        let mut library = LibraryBrowser::default();
        if flat {
            library.toggle_view();
        }
        let roots = vec![std::path::PathBuf::from("/music")];
        let forest = TreeBranch::default();
        library.prepare_directory(forest.clone(), 0, 2, 1);
        library.accept_directory(
            &forest,
            1,
            super::super::tree::forest_page(&roots, false, 0, 2),
            std::time::Instant::now(),
        );
        let super::super::tree::TreeItem::Entry(root) = library.tree.item(0).unwrap() else {
            panic!("root header");
        };
        let branch = root.branch.unwrap();
        if !flat {
            library.expand_directory(&branch, true);
        }
        // IDs deliberately run opposite to display order.
        let track_id = |offset: usize| 10_000 - offset as i64;
        let load = |library: &mut LibraryBrowser, offset: usize, generation: u64| {
            library.prepare_directory(branch.clone(), offset, 2, generation);
            library.accept_directory(
                &branch,
                generation,
                Page {
                    total: 1000,
                    rows: (offset..offset + 2)
                        .map(|index| DirectoryRow::Track(row(track_id(index))))
                        .collect(),
                },
                std::time::Instant::now(),
            );
        };
        load(&mut library, 0, 2);
        load(&mut library, 30, 3);
        publish_row(&mut library, LibraryNode::Track(track_id(0)), 1);
        library
            .start_range_selection(
                &LibraryNode::Track(track_id(31)),
                32,
                false,
                revisions(7, 3),
                2,
            )
            .unwrap();
        loop {
            match library.advance_range(revisions(7, 3), &roots).unwrap() {
                RangeStep::Query { token, slice } => {
                    let rows =
                        (slice.offset..slice.offset + slice.len).map(|index| row(track_id(index)));
                    let result = if flat {
                        ViewResponse::LibraryPage(Page {
                            total: 1000,
                            rows: rows.collect(),
                        })
                    } else {
                        ViewResponse::DirectoryPage(Page {
                            total: 1000,
                            rows: rows.map(DirectoryRow::Track).collect(),
                        })
                    };
                    library
                        .complete_range(
                            token,
                            &slice,
                            QueryResponse {
                                revisions: revisions(7, 3),
                                result: Ok(result),
                            },
                            revisions(7, 3),
                        )
                        .unwrap();
                }
                RangeStep::Selected(commit) => {
                    library.publish_selection(commit);
                    break;
                }
                RangeStep::Idle => panic!("range must finish"),
            }
        }
        assert!(library.tree.cached_row(&branch, 10).is_none());
        let nodes = library.drag_nodes(&LibraryNode::Track(track_id(31)));
        let expected = (0..32).map(track_id).collect::<Vec<_>>();
        assert_eq!(library.drag_track_ids(&nodes), expected, "flat={flat}");
        load(&mut library, 10, 4);
        assert_eq!(library.drag_track_ids(&nodes), expected);
        for offset in (40..100).step_by(2) {
            load(&mut library, offset, offset as u64);
        }
        assert!(library.tree.cached_row(&branch, 0).is_none());
        assert!(library.tree.cached_row(&branch, 30).is_none());
        assert_eq!(library.drag_track_ids(&nodes), expected);
        library.select_node(&LibraryNode::Track(track_id(10)), true);
        let nodes = library.drag_nodes(&LibraryNode::Track(track_id(31)));
        assert_eq!(
            library.drag_track_ids(&nodes),
            expected
                .into_iter()
                .filter(|id| *id != track_id(10))
                .collect::<Vec<_>>()
        );
    }
}
#[test]
fn grouped_shift_range_includes_headers_across_pages_and_overlapping_roots() {
    let (mut library, root, mut roots) = grouped(3, 2);
    roots.push("/music/sub".into());
    let forest = TreeBranch::default();
    library.prepare_directory(forest.clone(), 0, 2, 3);
    library.accept_directory(
        &forest,
        3,
        Page {
            total: 2,
            rows: roots
                .iter()
                .map(|path| DirectoryRow::Directory { path: path.clone() })
                .collect(),
        },
        std::time::Instant::now(),
    );
    let crate::gui::library::tree::TreeItem::Entry(entry) = library.tree.item(4).unwrap() else {
        panic!("second root header");
    };
    let overlapping = entry.branch.unwrap();
    library.prepare_directory(overlapping.clone(), 0, 2, 4);
    library.accept_directory(
        &overlapping,
        4,
        Page {
            total: 3,
            rows: vec![DirectoryRow::Track(row(1)), DirectoryRow::Track(row(2))],
        },
        std::time::Instant::now(),
    );
    assert_eq!(library.tree.row_count(), 8);
    let header = LibraryNode::Directory(Arc::from(roots[0].as_path()));
    publish_row(&mut library, header, 0);
    library
        .start_range_selection(&LibraryNode::Track(3), 7, false, revisions(7, 3), 2)
        .unwrap();
    loop {
        match library.advance_range(revisions(7, 3), &roots).unwrap() {
            RangeStep::Query { token, slice } => {
                let query = library.range_query(token, &slice);
                let Query::LibraryRootPage {
                    path,
                    offset,
                    limit,
                    ..
                } = query
                else {
                    panic!("grouped selection recursively pages a root");
                };
                assert_eq!((offset, limit), (2, 1));
                let id = if path == root.path() { 2 } else { 3 };
                library
                    .complete_range(
                        token,
                        &slice,
                        QueryResponse {
                            revisions: revisions(7, 3),
                            result: Ok(ViewResponse::LibraryPage(Page {
                                total: 3,
                                rows: vec![row(id)],
                            })),
                        },
                        revisions(7, 3),
                    )
                    .unwrap();
            }
            RangeStep::Selected(commit) => {
                assert_eq!(commit.endpoint, LibraryNode::Track(3));
                library.publish_selection(commit);
                break;
            }
            _ => panic!("range must converge"),
        }
    }
    assert_eq!(library.selected(), &HashSet::from([0, 1, 2, 3]));
    assert_eq!(
        library.selected_nodes(),
        &roots
            .iter()
            .map(|path| LibraryNode::Directory(Arc::from(path.as_path())))
            .collect()
    );
    library.expand_directory(&root, false);
    assert!(library.tree.expanded(&overlapping));
}

#[test]
fn evicted_forest_ranges_preserve_root_order_and_optional_last_other_without_queries() {
    for other_tracks in [false, true] {
        let mut library = LibraryBrowser::default();
        let roots: Vec<_> = (0..34)
            .map(|index| std::path::PathBuf::from(format!("/root/{index}")))
            .collect();
        let forest = TreeBranch::default();
        let total = roots.len() + usize::from(other_tracks);
        for offset in (0..total).step_by(2) {
            let generation = offset as u64 + 1;
            library.prepare_directory(forest.clone(), offset, 2, generation);
            library.accept_directory(
                &forest,
                generation,
                super::super::tree::forest_page(&roots, other_tracks, offset, 2),
                std::time::Instant::now(),
            );
        }
        assert!(library.tree.cached_row(&forest, 0).is_none());
        let first = LibraryNode::Directory(Arc::from(roots[0].as_path()));
        publish_row(&mut library, first, 0);
        let endpoint = if other_tracks {
            LibraryNode::OtherTracks
        } else {
            LibraryNode::Directory(Arc::from(roots.last().unwrap().as_path()))
        };
        assert!(
            library
                .start_range_selection(&endpoint, total - 1, false, revisions(7, 3), 2)
                .unwrap()
        );
        let RangeStep::Selected(commit) = library.advance_range(revisions(7, 3), &roots).unwrap()
        else {
            panic!("forest headers are reconstructed locally, not queried");
        };
        library.publish_selection(commit);
        let mut expected: HashSet<_> = roots
            .iter()
            .map(|path| LibraryNode::Directory(Arc::from(path.as_path())))
            .collect();
        if other_tracks {
            expected.insert(LibraryNode::OtherTracks);
        }
        assert_eq!(library.selected_nodes(), &expected);
        assert_eq!(library.tree.selected_index(), Some(total - 1));
    }
}

fn job(start: usize, end: usize, additive: bool) -> RangeJob {
    RangeJob {
        token: 1,
        scope: scope(),
        slices: VecDeque::from([Slice {
            source: Source::Flat(TreeBranch::default()),
            offset: start,
            len: end - start,
            total: 10_000,
            check: None,
        }]),
        selected: HashMap::new(),
        endpoint: LibraryNode::Track(end as i64 - 1),
        endpoint_index: end - 1,
        additive,
        batch_size: 2,
    }
}

#[test]
fn tree_range_search_favorites_and_missing_share_query_batches() {
    use rivu::test_support::catalog::CatalogFixture;
    use std::path::Path;

    let store = CatalogFixture::open(Path::new(":memory:")).unwrap();
    store
        .seed_tracks(
            "/music".into(),
            (0..6)
                .map(|index| (format!("/music/{index}.wav").into(), index.to_string()))
                .collect(),
        )
        .unwrap();
    let favorites: Vec<_> = [1, 3, 5]
        .into_iter()
        .map(|index| {
            store
                .track_id(Path::new(&format!("/music/{index}.wav")))
                .unwrap()
                .unwrap()
        })
        .collect();
    store.set_favorite(&favorites, true).unwrap();
    store
        .mark_absent(
            [0, 1, 3]
                .into_iter()
                .map(|index| format!("/music/{index}.wav").into())
                .collect(),
        )
        .unwrap();
    let mut tree = crate::gui::library::DirectoryTree::default();
    let forest = TreeBranch::default();
    tree.begin(forest.clone(), 0, 1);
    tree.accept(
        &forest,
        1,
        Page {
            total: 1,
            rows: vec![DirectoryRow::Directory {
                path: "/music".into(),
            }],
        },
        std::time::Instant::now(),
    );
    let Some(crate::gui::library::tree::TreeItem::Entry(entry)) = tree.item(0) else {
        panic!("expected library root")
    };
    let branch = entry.branch.unwrap();
    for (query, missing, expected) in [
        (None, None, favorites.clone()),
        (None, Some(true), vec![favorites[0], favorites[1]]),
        (None, Some(false), vec![favorites[2]]),
        (Some("3"), Some(true), vec![favorites[1]]),
        (Some("5"), None, vec![favorites[2]]),
    ] {
        let mut job = RangeJob {
            token: 1,
            scope: Scope {
                stamp: range_stamp(revisions(7, 3)),
                projection: Projection::Tree {
                    query: query.map(str::to_owned),
                    favorite: Some(true),
                    missing,
                    sort: LibrarySort::Album,
                    revision: tree.projection_revision(),
                    total: expected.len(),
                },
            },
            slices: VecDeque::from([Slice {
                source: Source::Tree(branch.clone()),
                offset: 0,
                len: expected.len(),
                total: expected.len(),
                check: None,
            }]),
            selected: HashMap::new(),
            endpoint: LibraryNode::Track(*expected.last().unwrap()),
            endpoint_index: expected.len() - 1,
            additive: false,
            batch_size: 1,
        };
        while let Some(slice) = job.next() {
            let Query::DirectoryPage {
                path,
                query,
                favorite,
                missing,
                offset,
                limit,
            } = job.query(&slice)
            else {
                panic!("expected directory range query")
            };
            let page = store
                .directory_page(&path, query.as_deref(), favorite, missing, offset, limit)
                .unwrap();
            job.accept(
                &slice,
                QueryResponse {
                    revisions: revisions(7, 3),
                    result: Ok(ViewResponse::DirectoryPage(page)),
                },
            )
            .unwrap();
        }
        assert_eq!(
            job.selected.into_keys().collect::<HashSet<_>>(),
            expected.into_iter().map(LibraryNode::Track).collect()
        );
    }
}

#[test]
fn tree_filter_changes_cancel_old_range_and_use_the_frozen_query() {
    use crate::gui::library::tree::TreeItem;
    for change_search in [true, false] {
        let mut library = LibraryBrowser::default();
        library.toggle_favorites();
        library.toggle_missing();
        library.refresh_filter(std::time::Instant::now());
        library.refresh_search("needle".into());
        let forest = TreeBranch::default();
        library.prepare_directory(forest.clone(), 0, 2, 1);
        library.accept_directory(
            &forest,
            1,
            Page {
                total: 1,
                rows: vec![DirectoryRow::Directory {
                    path: "/music".into(),
                }],
            },
            std::time::Instant::now(),
        );
        let Some(TreeItem::Entry(entry)) = library.tree().item(0) else {
            panic!("expected configured root")
        };
        let branch = entry.branch.unwrap();
        library.expand_directory(&branch, true);
        library.prepare_directory(branch.clone(), 0, 2, 2);
        library.accept_directory(
            &branch,
            2,
            Page {
                total: 4,
                rows: vec![DirectoryRow::Track(row(0)), DirectoryRow::Track(row(1))],
            },
            std::time::Instant::now(),
        );
        publish_row(&mut library, LibraryNode::Track(0), 1);
        library
            .start_range_selection(&LibraryNode::Track(3), 4, false, revisions(7, 3), 2)
            .unwrap();
        let RangeStep::Query { token, slice } = library
            .advance_range(revisions(7, 3), &["/music".into()])
            .unwrap()
        else {
            panic!("uncached filtered rows require a range query")
        };
        let query = library.range_query(token, &slice);
        assert!(matches!(
            query,
            Query::DirectoryPage {
                query: Some(query), favorite: Some(true), missing: Some(true), offset: 2, limit: 2, ..
            } if query == "needle"
        ));
        let scope = Scope::capture(&library, revisions(7, 3));
        let mut other_query = scope.clone();
        let Projection::Tree { query, .. } = &mut other_query.projection else {
            unreachable!()
        };
        *query = Some("other".into());
        assert!(!other_query.matches(&library, revisions(7, 3)));
        let mut other_missing = scope.clone();
        let Projection::Tree { missing, .. } = &mut other_missing.projection else {
            unreachable!()
        };
        *missing = None;
        assert!(!other_missing.matches(&library, revisions(7, 3)));
        assert!(!scope.matches(&library, revisions(8, 3)));
        assert!(!scope.matches(&library, revisions(7, 4)));
        if change_search {
            library.refresh_search("replacement".into());
        } else {
            library.toggle_missing();
            library.refresh_filter(std::time::Instant::now());
            assert_eq!(library.buffer().missing, None);
            library.toggle_missing();
            library.refresh_filter(std::time::Instant::now());
            assert_eq!(library.buffer().missing, Some(true));
        }
        assert!(library.tree_active());
        assert!(!scope.matches(&library, revisions(7, 3)));
        assert!(!library.range_pending());
        library
            .complete_range(
                token,
                &slice,
                QueryResponse {
                    revisions: revisions(7, 3),
                    result: Ok(ViewResponse::DirectoryPage(Page {
                        total: 4,
                        rows: vec![DirectoryRow::Track(row(2)), DirectoryRow::Track(row(3))],
                    })),
                },
                revisions(7, 3),
            )
            .unwrap();
        if change_search {
            assert!(library.selected().is_empty());
        } else {
            assert_eq!(library.selected(), &HashSet::from([0]));
        }
        assert!(library.range_selection.anchor.is_none());
        assert!(library.range_selection.active.is_none());
        library.refresh_search(String::new());
        assert!(library.tree_active());
        assert_eq!(library.buffer().query, None);
    }
}

#[test]
fn range_endpoints_reverse_and_repeated_shift_keep_click_anchor() {
    let scope = scope();
    let mut selection = LibrarySelection::default();
    assert_eq!(selection.interval(&scope, 8), 8..9);
    selection.anchor = Some(Anchor {
        index: 4,
        scope: scope.clone(),
    });
    assert_eq!(selection.interval(&scope, 8), 4..9);
    assert_eq!(selection.interval(&scope, 1), 1..5);
    assert_eq!(selection.interval(&scope, 6), 4..7);
    assert_eq!(selection.anchor.as_ref().unwrap().index, 4);
    let mut changed = scope.clone();
    changed.stamp = range_stamp(revisions(8, 3));
    assert_eq!(selection.interval(&changed, 9), 9..10);
}

#[test]
fn range_accumulates_exact_absolute_interval_across_many_batches() {
    let mut job = job(4001, 4042, false);
    let mut batches = 0;
    while let Some(slice) = job.next() {
        let rows = (slice.offset..slice.offset + slice.len)
            .map(|id| row(id as i64))
            .collect();
        job.accept(
            &slice,
            QueryResponse {
                revisions: revisions(7, 3),
                result: Ok(ViewResponse::LibraryPage(Page {
                    total: 10_000,
                    rows,
                })),
            },
        )
        .unwrap();
        batches += 1;
        assert!(batches <= 21, "bounded range batches must converge");
    }
    assert_eq!(
        job.selected.into_keys().collect::<HashSet<_>>(),
        (4001..4042).map(LibraryNode::Track).collect()
    );
}

#[test]
fn stale_revision_and_short_batch_never_complete_selection() {
    let mut job = job(2, 8, false);
    let slice = job.next().unwrap();
    let response = |library, rows| QueryResponse {
        revisions: revisions(library, 3),
        result: Ok(ViewResponse::LibraryPage(Page {
            total: 10_000,
            rows,
        })),
    };
    assert!(
        job.accept(&slice, response(8, vec![row(2), row(3)]))
            .is_err()
    );
    assert!(job.selected.is_empty());
    assert!(job.accept(&slice, response(7, vec![row(2)])).is_err());
    assert!(job.selected.is_empty());
    assert_eq!(job.next().unwrap().offset, 2);
}

#[test]
fn sparse_tree_range_crosses_evicted_batches_and_deduplicates_overlapping_roots() {
    use crate::gui::library::tree::{DirectoryTree, TreeItem};
    use std::path::Path;
    let mut tree = DirectoryTree::default();
    tree.configure_page_size(2);
    let forest = TreeBranch::default();
    tree.begin(forest.clone(), 0, 1);
    assert!(tree.accept(
        &forest,
        1,
        Page {
            total: 2,
            rows: vec![
                DirectoryRow::Directory {
                    path: "/music".into()
                },
                DirectoryRow::Directory {
                    path: "/music/sub".into()
                },
            ]
        },
        std::time::Instant::now(),
    ));
    let occurrence = |tree: &DirectoryTree, index| match tree.item(index).unwrap() {
        TreeItem::Entry(row) => row.branch.unwrap(),
        TreeItem::Placeholder { .. } => panic!("expected loaded directory occurrence"),
    };
    let root = occurrence(&tree, 0);
    let overlapping = occurrence(&tree, 1);
    tree.expand(&root);
    tree.begin(root.clone(), 0, 2);
    assert!(tree.accept(
        &root,
        2,
        Page {
            total: 40,
            rows: vec![
                DirectoryRow::Directory {
                    path: "/music/sub".into()
                },
                DirectoryRow::Track(row(101)),
            ]
        },
        std::time::Instant::now(),
    ));
    let nested = occurrence(&tree, 1);
    tree.expand(&nested);
    tree.begin(nested.clone(), 0, 3);
    assert!(tree.accept(
        &nested,
        3,
        Page {
            total: 40,
            rows: vec![DirectoryRow::Track(row(200)), DirectoryRow::Track(row(201)),]
        },
        std::time::Instant::now(),
    ));
    tree.expand(&overlapping);
    tree.begin(overlapping.clone(), 0, 4);
    assert!(tree.accept(
        &overlapping,
        4,
        Page {
            total: 40,
            rows: vec![DirectoryRow::Track(row(200)), DirectoryRow::Track(row(201)),]
        },
        std::time::Instant::now(),
    ));
    for offset in (2..40).step_by(2) {
        tree.begin(root.clone(), offset, offset as u64 + 10);
        assert!(tree.accept(
            &root,
            offset as u64 + 10,
            Page {
                total: 40,
                rows: vec![
                    DirectoryRow::Track(row(100 + offset as i64)),
                    DirectoryRow::Track(row(101 + offset as i64)),
                ]
            },
            std::time::Instant::now(),
        ));
    }
    assert!(tree.cached_row(&nested, 0).is_none());
    assert!(tree.cached_row(&root, 2).is_none());
    let mut job = RangeJob {
        token: 1,
        scope: Scope {
            stamp: range_stamp(revisions(7, 3)),
            projection: Projection::Tree {
                query: None,
                favorite: None,
                missing: None,
                sort: LibrarySort::Album,
                revision: tree.projection_revision(),
                total: tree.row_count(),
            },
        },
        slices: tree
            .range_spans(0..tree.row_count())
            .unwrap()
            .into_iter()
            .map(|span| Slice::tree(span, None))
            .collect(),
        selected: HashMap::new(),
        endpoint: LibraryNode::Track(239),
        endpoint_index: tree.row_count() - 1,
        additive: false,
        batch_size: 2,
    };
    while let Some(slice) = job.next() {
        let Source::Tree(branch) = &slice.source else {
            panic!("tree projection source")
        };
        let rows = if branch.is_forest() {
            ["/music", "/music/sub"][slice.offset..slice.offset + slice.len]
                .iter()
                .map(|path| DirectoryRow::Directory {
                    path: (*path).into(),
                })
                .collect()
        } else {
            assert!(
                matches!(job.query(&slice), Query::DirectoryPage { path, offset, limit, .. }
                if path == branch.path() && offset == slice.offset && limit == slice.len)
            );
            (slice.offset..slice.offset + slice.len)
                .map(|index| {
                    if branch.path() == Path::new("/music") && index == 0 {
                        DirectoryRow::Directory {
                            path: "/music/sub".into(),
                        }
                    } else {
                        DirectoryRow::Track(row(if branch.path() == Path::new("/music") {
                            100 + index as i64
                        } else {
                            200 + index as i64
                        }))
                    }
                })
                .collect()
        };
        job.accept(
            &slice,
            QueryResponse {
                revisions: revisions(7, 3),
                result: Ok(ViewResponse::DirectoryPage(Page {
                    total: slice.total,
                    rows,
                })),
            },
        )
        .unwrap();
    }
    assert_eq!(job.selected.len(), 81);
    assert!(job.selected.contains_key(&LibraryNode::Track(101)));
    assert!(job.selected.contains_key(&LibraryNode::Track(239)));
}

#[test]
fn retained_tree_ancestor_validation_rejects_relocated_identity() {
    use crate::gui::library::tree::{DirectoryTree, TreeItem};
    let mut tree = DirectoryTree::default();
    let forest = TreeBranch::default();
    tree.begin(forest.clone(), 0, 1);
    assert!(tree.accept(
        &forest,
        1,
        Page {
            total: 1,
            rows: vec![DirectoryRow::Directory { path: "/a".into() },]
        },
        std::time::Instant::now(),
    ));
    let TreeItem::Entry(visible) = tree.item(0).unwrap() else {
        panic!("root occurrence")
    };
    let expected = visible.branch.unwrap();
    let slice = Slice {
        source: Source::Tree(forest),
        offset: 0,
        len: 1,
        total: 1,
        check: Some(expected),
    };
    let mut job = RangeJob {
        token: 1,
        scope: Scope {
            stamp: range_stamp(revisions(7, 3)),
            projection: Projection::Tree {
                query: None,
                favorite: None,
                missing: None,
                sort: LibrarySort::Album,
                revision: tree.projection_revision(),
                total: 1,
            },
        },
        slices: VecDeque::from([slice.clone()]),
        selected: HashMap::new(),
        endpoint: LibraryNode::Directory(Arc::from(std::path::Path::new("/a"))),
        endpoint_index: 0,
        additive: false,
        batch_size: 2,
    };
    assert!(
        job.accept(
            &slice,
            QueryResponse {
                revisions: revisions(7, 3),
                result: Ok(ViewResponse::DirectoryPage(Page {
                    total: 1,
                    rows: vec![DirectoryRow::Directory { path: "/b".into() },]
                }))
            }
        )
        .is_err()
    );
    assert!(job.selected.is_empty());
    assert!(job.next().is_some());
}

#[test]
fn range_freshness_ignores_unrelated_publications() {
    let (mut library, _, roots) = grouped(100, 20);
    publish_row(&mut library, LibraryNode::Track(1), 2);
    library
        .start_range_selection(&LibraryNode::Track(30), 31, false, revisions(7, 3), 20)
        .unwrap();
    let RangeStep::Query { token, slice } = library.advance_range(revisions(7, 3), &roots).unwrap()
    else {
        panic!("uncached range needs a batch")
    };
    let mut current = revisions(7, 3);
    current.playlist = 17;
    current.queue = 19;
    current.duplicate_groups = 23;
    current.duplicate_members = 29;
    library
        .complete_range(
            token,
            &slice,
            QueryResponse {
                revisions: current,
                result: Ok(ViewResponse::LibraryPage(Page {
                    total: 100,
                    rows: (slice.offset..slice.offset + slice.len)
                        .map(|id| row(id as i64))
                        .collect(),
                })),
            },
            current,
        )
        .unwrap();
    assert!(library.range_pending());
    assert_eq!(library.selected(), &HashSet::from([1]));
}

#[test]
fn failed_range_waits_for_an_explicit_selection_retry() {
    let (mut library, _, roots) = grouped(100, 20);
    publish_row(&mut library, LibraryNode::Track(1), 2);
    library
        .start_range_selection(&LibraryNode::Track(30), 31, false, revisions(7, 3), 20)
        .unwrap();
    let RangeStep::Query { token, slice } = library.advance_range(revisions(7, 3), &roots).unwrap()
    else {
        panic!("uncached range needs a batch")
    };
    assert!(
        library
            .complete_range(
                token,
                &slice,
                QueryResponse {
                    revisions: revisions(7, 3),
                    result: Err(rivu_protocol::response::QueryError::Message(
                        "read failed".into()
                    )),
                },
                revisions(7, 3),
            )
            .is_err()
    );
    assert!(!library.range_pending());
    assert!(library.range_selection.active.is_none());
    assert_eq!(library.selected(), &HashSet::from([1]));
    assert!(matches!(
        library.advance_range(revisions(7, 3), &roots).unwrap(),
        RangeStep::Idle
    ));
    library
        .start_range_selection(&LibraryNode::Track(30), 31, false, revisions(7, 3), 20)
        .unwrap();
    assert!(matches!(
        library.advance_range(revisions(7, 3), &roots).unwrap(),
        RangeStep::Query { .. }
    ));
}

#[test]
fn range_timeout_stops_loading_but_holds_batch_until_physical_completion() {
    let (mut library, _, roots) = grouped(100, 20);
    publish_row(&mut library, LibraryNode::Track(1), 2);
    library
        .start_range_selection(&LibraryNode::Track(30), 31, false, revisions(7, 3), 20)
        .unwrap();
    let RangeStep::Query { token, slice } = library.advance_range(revisions(7, 3), &roots).unwrap()
    else {
        panic!("uncached range needs a batch")
    };
    assert!(
        library
            .publish_range(
                token,
                &slice,
                QueryResponse {
                    revisions: revisions(7, 3),
                    result: Err(rivu_protocol::response::QueryError::Message(
                        "timeout".into()
                    )),
                },
                revisions(7, 3)
            )
            .is_err()
    );
    assert!(!library.range_pending());
    assert_eq!(library.range_selection.active, Some(token));
    library
        .start_range_selection(&LibraryNode::Track(40), 41, false, revisions(7, 3), 20)
        .unwrap();
    assert!(matches!(
        library.advance_range(revisions(7, 3), &roots).unwrap(),
        RangeStep::Idle
    ));
    library
        .complete_range(
            token,
            &slice,
            QueryResponse {
                revisions: revisions(7, 3),
                result: Err(rivu_protocol::response::QueryError::Message(
                    "late timeout".into(),
                )),
            },
            revisions(7, 3),
        )
        .unwrap();
    assert_eq!(library.selected(), &HashSet::from([1]));
    assert!(matches!(
        library.advance_range(revisions(7, 3), &roots).unwrap(),
        RangeStep::Query { .. }
    ));
}
