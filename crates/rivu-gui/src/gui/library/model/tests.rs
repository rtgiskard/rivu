use super::*;
#[test]
fn retained_counts_expire_without_authorizing_new_count_reads() {
    use std::time::Duration;
    let start = Instant::now();
    let roots = vec![std::path::PathBuf::from("/music")];
    let mut library = LibraryBrowser::default();
    let mut revisions = QueryRevisions::default();
    library.refresh_search("needle".into());
    load_root_totals(&mut library, &roots, revisions);
    let request = library
        .prepare_search_counts(&roots, revisions, start)
        .1
        .unwrap();
    let old = request.clone();
    assert!(library.accept_search_counts(
        request,
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 2))
    ));
    revisions.structure += 1;
    library.sync_search_counts(&roots, revisions, start);
    assert_eq!(library.root_count(&roots[0]), None);
    assert_eq!(
        library.root_count_display_at(&roots[0], start + Duration::from_millis(199)),
        Some(3)
    );
    assert!(
        library
            .prepare_search_counts(&roots, revisions, start)
            .1
            .is_some()
    );
    let (generation, offsets) = library.begin_root_counts(&roots, revisions.structure, start);
    assert_eq!(offsets, Some(0));
    let ticket = library.root_count_ticket();
    revisions.counts += 1;
    library.sync_search_counts(&roots, revisions, start + Duration::from_millis(150));
    assert!(!library.publish_search_counts(
        &old,
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 99))
    ));
    assert!(!library.expire_refresh(start + Duration::from_millis(199)));
    assert!(library.expire_refresh(start + Duration::from_millis(200)));
    assert_eq!(
        library.root_count_display_at(&roots[0], start + Duration::from_millis(200)),
        None
    );
    assert_eq!(
        library.search_count_parts(start + Duration::from_millis(200)),
        (None, None)
    );
    assert!(library.counts_current(generation, &roots, revisions.structure));
    assert!(ticket.is_current());
    assert_eq!(library.counts.pending, Some(0));
}

#[test]
fn partial_root_counts_after_expiry_cannot_reopen_the_stale_window() {
    let roots = (0..=rivu_protocol::model::MAX_QUERY_ROWS)
        .map(|index| std::path::PathBuf::from(format!("/music/{index}")))
        .collect::<Vec<_>>();
    let mut library = LibraryBrowser::default();
    let start = Instant::now();
    let deadline = start + rivu_presentation::refresh::REFRESH_RETENTION;
    for revision in [0, 2] {
        loop {
            let (generation, offsets) = library.begin_root_counts(&roots, revision, Instant::now());
            let Some(offset) = offsets else { break };
            library.accept_root_counts(
                generation,
                offset,
                roots[offset..(offset + rivu_protocol::model::MAX_QUERY_ROWS).min(roots.len())]
                    .iter()
                    .map(|path| rivu_protocol::model::LibraryRootCount {
                        path: path.clone(),
                        total: 3,
                    })
                    .collect(),
            );
        }
        if revision == 0 {
            library.sync_root_counts(&roots, 1, start);
            assert!(library.expire_refresh(deadline));
            let (generation, offsets) = library.begin_root_counts(&roots, 1, Instant::now());
            assert_eq!(offsets, Some(0));
            library.accept_root_counts(
                generation,
                0,
                roots[..rivu_protocol::model::MAX_QUERY_ROWS]
                    .iter()
                    .map(|path| rivu_protocol::model::LibraryRootCount {
                        path: path.clone(),
                        total: 4,
                    })
                    .collect(),
            );
            assert_eq!(library.root_count_display_at(&roots[0], deadline), Some(4));
            library.sync_root_counts(&roots, 2, deadline);
            assert_eq!(library.counts.retention.deadline(), None);
            assert!(library.counts.retained.is_empty());
            assert_eq!(library.root_count_display_at(&roots[0], deadline), None);
        }
    }
    library.sync_root_counts(&roots, 3, deadline);
    assert_eq!(
        library.counts.retention.deadline(),
        Some(deadline + rivu_presentation::refresh::REFRESH_RETENTION)
    );
    assert_eq!(library.root_count_display_at(&roots[0], deadline), Some(3));
}

#[test]
fn equal_refreshed_counts_clear_retention_and_settle() {
    let roots = vec![std::path::PathBuf::from("/music")];
    let mut library = LibraryBrowser::default();
    let mut revisions = QueryRevisions::default();
    library.refresh_search("needle".into());
    load_root_totals(&mut library, &roots, revisions);
    let now = Instant::now();
    let request = library
        .prepare_search_counts(&roots, revisions, now)
        .1
        .unwrap();
    assert!(library.accept_search_counts(
        request,
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 2))
    ));
    revisions.counts += 1;
    library.sync_search_counts(&roots, revisions, now);
    let request = library
        .prepare_search_counts(&roots, revisions, now)
        .1
        .unwrap();
    assert_eq!(library.search_count_parts(now), (Some(2), Some(3)));
    assert!(library.accept_search_counts(
        request,
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 2))
    ));
    assert_eq!(library.root_count_label(&roots[0], now), "2 / 3");
    assert!(library.refresh_deadline().is_none());
    assert!(
        library
            .prepare_search_counts(&roots, revisions, now)
            .1
            .is_none()
    );
}

fn load_root_totals(
    library: &mut LibraryBrowser,
    roots: &[std::path::PathBuf],
    revisions: QueryRevisions,
) {
    let (generation, offsets) =
        library.begin_root_counts(roots, revisions.structure, Instant::now());
    if let Some(offset) = offsets {
        library.accept_root_counts(
            generation,
            offset,
            roots
                .iter()
                .map(|path| rivu_protocol::model::LibraryRootCount {
                    path: path.clone(),
                    total: 3,
                })
                .collect(),
        );
    }
    load_other_total(library, roots, revisions, Some(0));
}

#[test]
fn filtered_counts_survive_failed_root_totals_until_explicit_retry() {
    for filter in 0..3 {
        let mut library = LibraryBrowser::default();
        let roots = vec![std::path::PathBuf::from("/music")];
        let revisions = QueryRevisions::default();
        match filter {
            0 => {
                library.refresh_search("needle".into());
            }
            1 => library.buffer.favorite = Some(true),
            _ => library.buffer.missing = Some(true),
        }
        let request = library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .unwrap();
        assert_eq!(library.root_count_label(&roots[0], Instant::now()), "- / -");
        load_other_total(&mut library, &roots, revisions, Some(0));
        assert!(library.accept_search_counts(
            request,
            &roots,
            revisions,
            Ok(search_count_result(&roots[0], 1))
        ));
        assert_eq!(library.root_count_label(&roots[0], Instant::now()), "1 / -");
        let (generation, offsets) =
            library.begin_root_counts(&roots, revisions.structure, Instant::now());
        library.fail_root_counts(generation, offsets.unwrap());
        assert_eq!(library.search_count_parts(Instant::now()), (Some(1), None));
        assert_eq!(library.root_count_label(&roots[0], Instant::now()), "1 / -");
        assert!(library.root_count_failed(&roots[0]));
        assert!(!library.root_count_failed(std::path::Path::new("/unrelated")));
        assert!(
            library
                .begin_root_counts(&roots, revisions.structure, Instant::now())
                .1
                .is_none()
        );
        library.retry_root_counts();
        load_root_totals(&mut library, &roots, revisions);
        assert!(
            library
                .prepare_search_counts(&roots, revisions, Instant::now())
                .1
                .is_none()
        );
        assert_eq!(library.root_count_label(&roots[0], Instant::now()), "1 / 3");
        assert!(!library.root_count_failed(&roots[0]));
        assert_eq!(library.search_counts(Instant::now()), Some((1, 3)));
    }
}

#[test]
fn late_totals_and_superseded_filter_results_cannot_publish() {
    let mut library = LibraryBrowser::default();
    let roots = vec![std::path::PathBuf::from("/music")];
    let mut revisions = QueryRevisions::default();
    assert!(
        library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .is_none()
    );
    assert!(!library.search_counts_pending());
    let (old_generation, offsets) =
        library.begin_root_counts(&roots, revisions.structure, Instant::now());
    let old_other = library.prepare_other_count().unwrap();
    library.refresh_search("needle".into());
    let old = library
        .prepare_search_counts(&roots, revisions, Instant::now())
        .1
        .unwrap();
    library.refresh_search("changed".into());
    revisions.structure += 1;
    assert!(
        library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .is_none()
    );
    assert!(library.prepare_other_count().is_none());
    assert!(!library.publish_other_count(
        &old_other,
        &roots,
        revisions,
        &other_response(revisions, Some(99)),
        Instant::now(),
    ));
    library.retire_other_count(&old_other);
    library.accept_root_counts(
        old_generation,
        offsets.unwrap(),
        vec![rivu_protocol::model::LibraryRootCount {
            path: roots[0].clone(),
            total: 99,
        }],
    );
    assert!(!library.accept_search_counts(
        old,
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 99))
    ));
    assert_eq!(library.search_count_parts(Instant::now()), (None, None));
    load_root_totals(&mut library, &roots, revisions);
    let request = library
        .prepare_search_counts(&roots, revisions, Instant::now())
        .1
        .unwrap();
    assert_eq!(library.search_count_parts(Instant::now()), (None, Some(3)));
    assert_eq!(library.root_count_label(&roots[0], Instant::now()), "- / 3");
    assert_eq!(request.scope.query.as_deref(), Some("changed"));
}
fn load_other_total(
    library: &mut LibraryBrowser,
    roots: &[std::path::PathBuf],
    revisions: QueryRevisions,
    total: Option<usize>,
) {
    library.sync_search_counts(roots, revisions, Instant::now());
    if let Some(request) = library.prepare_other_count() {
        assert!(library.publish_other_count(
            &request,
            roots,
            revisions,
            &other_response(revisions, total),
            Instant::now(),
        ));
        library.retire_other_count(&request);
    }
}

fn other_response(revisions: QueryRevisions, total: Option<usize>) -> QueryResponse {
    QueryResponse {
        revisions,
        result: total
            .map(ViewResponse::OtherTracksCount)
            .ok_or_else(|| QueryError::Message("Other Tracks total unavailable".into())),
    }
}

fn search_count_result(root: &std::path::Path, matched: usize) -> SearchCountResult {
    SearchCountResult {
        matched,
        roots: [(root.to_path_buf(), matched)].into_iter().collect(),
        other_matched: 0,
    }
}

#[test]
fn count_totals_follow_structure_while_sort_and_filter_reuse_membership() {
    let mut library = LibraryBrowser::default();
    let roots = vec![std::path::PathBuf::from("/music")];
    let mut revisions = QueryRevisions::default();
    let (generation, offsets) =
        library.begin_root_counts(&roots, revisions.structure, Instant::now());
    library.accept_root_counts(
        generation,
        offsets.unwrap(),
        vec![rivu_protocol::model::LibraryRootCount {
            path: roots[0].clone(),
            total: 4,
        }],
    );
    assert!(
        library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .is_none()
    );
    load_other_total(&mut library, &roots, revisions, Some(0));
    assert_eq!(library.search_counts(Instant::now()), Some((4, 4)));
    library.refresh_search("needle".into());
    let request = library
        .prepare_search_counts(&roots, revisions, Instant::now())
        .1
        .unwrap();
    library.buffer.sort = LibrarySort::MostPlayed;
    revisions.library += 1;
    revisions.bitrate += 1;
    assert!(
        !library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .0
    );
    assert!(request.ticket.is_current());
    assert_eq!(library.search_count_parts(Instant::now()), (None, Some(4)));
    assert!(library.accept_search_counts(
        request,
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 1))
    ));
    library.buffer.sort = LibrarySort::Album;
    assert!(
        !library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .0
    );
    assert_eq!(library.search_counts(Instant::now()), Some((1, 4)));
    revisions.structure += 1;
    let now = Instant::now();
    library.sync_search_counts(&roots, revisions, now);
    assert!(
        library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .is_some()
    );
    assert!(library.counts.totals.is_empty());
    assert_eq!(library.search_count_parts(now), (Some(1), None));
}

#[test]
fn newer_structure_totals_do_not_pair_with_retained_matches() {
    let mut library = LibraryBrowser::default();
    let roots = vec![std::path::PathBuf::from("/music")];
    let mut revisions = QueryRevisions::default();
    library.refresh_search("needle".into());
    let load_root = |library: &mut LibraryBrowser, revisions: QueryRevisions, total| {
        let (generation, offset) =
            library.begin_root_counts(&roots, revisions.structure, Instant::now());
        library.accept_root_counts(
            generation,
            offset.unwrap(),
            vec![rivu_protocol::model::LibraryRootCount {
                path: roots[0].clone(),
                total,
            }],
        );
    };
    load_root(&mut library, revisions, 10);
    load_other_total(&mut library, &roots, revisions, Some(4));
    let read = library
        .prepare_search_counts(&roots, revisions, Instant::now())
        .1
        .unwrap();
    assert!(library.accept_search_counts(
        read,
        &roots,
        revisions,
        Ok(SearchCountResult {
            matched: 11,
            roots: [(roots[0].clone(), 8)].into_iter().collect(),
            other_matched: 3,
        }),
    ));
    assert_eq!(
        library.search_count_parts(Instant::now()),
        (Some(11), Some(14))
    );

    revisions.structure += 1;
    let now = Instant::now();
    library.sync_search_counts(&roots, revisions, now);
    let read = library
        .prepare_search_counts(&roots, revisions, Instant::now())
        .1
        .unwrap();
    assert_eq!(library.search_count_parts(now), (Some(11), None));
    load_root(&mut library, revisions, 2);
    assert_eq!(library.root_count_label(&roots[0], now), "- / 2");
    assert_eq!(library.other_count_label(now), "3 / -");
    load_other_total(&mut library, &roots, revisions, Some(1));
    assert_eq!(library.other_count_label(now), "- / 1");
    assert_eq!(library.search_count_parts(now), (None, Some(3)));

    assert!(library.accept_search_counts(
        read,
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 1)),
    ));
    assert_eq!(
        library.search_count_parts(Instant::now()),
        (Some(1), Some(3))
    );
    assert_eq!(library.root_count_label(&roots[0], Instant::now()), "1 / 2");
    assert_eq!(library.other_count_label(Instant::now()), "0 / 1");
}

#[test]
fn search_count_timeout_keeps_worker_until_latest_demand_can_run() {
    let mut library = LibraryBrowser::default();
    let roots = vec![std::path::PathBuf::from("/music")];
    let revisions = QueryRevisions::default();
    library.refresh_search("needle".into());
    load_root_totals(&mut library, &roots, revisions);
    let old = library
        .prepare_search_counts(&roots, revisions, Instant::now())
        .1
        .unwrap();
    assert!(library.publish_search_counts(&old, &roots, revisions, Err(CountBlock::Failed)));
    assert!(library.search_counts_pending());
    assert!(
        library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .is_none()
    );
    for query in ["one", "latest"] {
        library.refresh_search(query.into());
        assert!(
            library
                .prepare_search_counts(&roots, revisions, Instant::now())
                .1
                .is_none()
        );
    }
    assert!(!library.publish_search_counts(&old, &roots, revisions, Err(CountBlock::Failed)));
    assert!(!library.accept_search_counts(
        old,
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 99))
    ));
    let latest = library
        .prepare_search_counts(&roots, revisions, Instant::now())
        .1
        .unwrap();
    assert!(library.accept_search_counts(
        latest,
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 2))
    ));
    assert_eq!(library.search_counts(Instant::now()), Some((2, 3)));
    assert!(!library.search_counts_pending());
}

#[test]
fn search_counts_changed_demand_rejects_old_completion_and_releases_worker() {
    // Completion must also reject changes not yet reconciled by viewport demand.
    for reconcile in [false, true] {
        for change in 0..6 {
            let mut library = LibraryBrowser::default();
            let mut roots = vec![std::path::PathBuf::from("/music")];
            let mut revisions = QueryRevisions::default();
            library.refresh_search("initial".into());
            let (changed, request) =
                library.prepare_search_counts(&roots, revisions, Instant::now());
            assert!(changed);
            let request = request.unwrap();
            assert!(library.search_counts_pending());
            match change {
                0 => roots[0] = "/other".into(),
                1 => library.refresh_search("needle".into()),
                2 => library.toggle_favorites(),
                3 => {
                    library.toggle_missing();
                    library.refresh_filter(Instant::now());
                }
                4 => revisions.counts += 1,
                5 => revisions.structure += 1,
                _ => unreachable!(),
            }
            if reconcile {
                let (changed, replacement) =
                    library.prepare_search_counts(&roots, revisions, Instant::now());
                assert!(changed);
                assert!(replacement.is_none());
                assert!(!request.ticket.is_current());
                assert!(library.search_counts_pending());
            }
            let stale = search_count_result(&request.scope.roots[0], 99);
            assert!(!library.accept_search_counts(request, &roots, revisions, Ok(stale)));
            assert!(!library.search_counts_pending());
            load_root_totals(&mut library, &roots, revisions);
            assert_eq!(library.search_counts(Instant::now()), None);
            assert!(!library.root_count_failed(&roots[0]));
            let (_, current) = library.prepare_search_counts(&roots, revisions, Instant::now());
            assert!(library.accept_search_counts(
                current.unwrap(),
                &roots,
                revisions,
                Ok(search_count_result(&roots[0], 2)),
            ));
            assert_eq!(library.search_counts(Instant::now()), Some((2, 3)));
            assert!(!library.search_counts_pending());
            assert!(
                library
                    .prepare_search_counts(&roots, revisions, Instant::now())
                    .1
                    .is_none()
            );
        }
    }
}

#[test]
fn search_counts_hidden_cancellation_keeps_worker_until_completion_then_resumes() {
    for failed_completion in [false, true] {
        let mut library = LibraryBrowser::default();
        let roots = vec![std::path::PathBuf::from("/music")];
        let revisions = QueryRevisions::default();
        library.refresh_search("needle".into());
        load_root_totals(&mut library, &roots, revisions);
        let (_, request) = library.prepare_search_counts(&roots, revisions, Instant::now());
        let request = request.unwrap();
        library.cancel_pending_reads();
        assert!(!request.ticket.is_current());
        assert!(library.search_counts_pending());
        // Revealing before physical completion cannot submit another worker.
        assert!(
            library
                .prepare_search_counts(&roots, revisions, Instant::now())
                .1
                .is_none()
        );
        let result = (!failed_completion)
            .then(|| search_count_result(&roots[0], 99))
            .ok_or(CountBlock::Failed);
        assert!(!library.accept_search_counts(request, &roots, revisions, result));
        assert!(!library.search_counts_pending());
        assert_eq!(library.search_counts(Instant::now()), None);
        assert!(!library.root_count_failed(&roots[0]));
        let (_, request) = library.prepare_search_counts(&roots, revisions, Instant::now());
        assert!(library.accept_search_counts(
            request.unwrap(),
            &roots,
            revisions,
            Ok(search_count_result(&roots[0], 1)),
        ));
        library.cancel_pending_reads();
        assert_eq!(library.search_counts(Instant::now()), Some((1, 3)));
        assert!(
            library
                .prepare_search_counts(&roots, revisions, Instant::now())
                .1
                .is_none()
        );
    }
}

#[test]
fn search_counts_failure_requires_retry_or_changed_demand() {
    let mut library = LibraryBrowser::default();
    let roots = vec![std::path::PathBuf::from("/music")];
    let revisions = QueryRevisions::default();
    library.refresh_search("needle".into());
    load_root_totals(&mut library, &roots, revisions);
    let (_, request) = library.prepare_search_counts(&roots, revisions, Instant::now());
    assert!(library.accept_search_counts(
        request.unwrap(),
        &roots,
        revisions,
        Err(CountBlock::Failed),
    ));
    assert!(!library.search_counts_pending());
    assert_eq!(library.search_counts(Instant::now()), None);
    assert_eq!(library.search_count_parts(Instant::now()), (None, Some(3)));
    assert_eq!(library.root_count_label(&roots[0], Instant::now()), "- / 3");
    assert!(library.root_count_failed(&roots[0]));
    library.cancel_pending_reads();
    assert!(
        library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .is_none()
    );
    assert!(library.root_count_failed(&roots[0]));
    library.retry_root_counts();
    assert!(!library.root_count_failed(&roots[0]));
    let (_, request) = library.prepare_search_counts(&roots, revisions, Instant::now());
    // Retrying again while pending cannot release the worker slot.
    library.retry_root_counts();
    assert!(
        library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .is_none()
    );
    assert!(library.accept_search_counts(
        request.unwrap(),
        &roots,
        revisions,
        Err(CountBlock::Failed),
    ));
    library.refresh_search("other".into());
    let (changed, request) = library.prepare_search_counts(&roots, revisions, Instant::now());
    assert!(changed);
    assert!(!library.root_count_failed(&roots[0]));
    assert!(library.accept_search_counts(
        request.unwrap(),
        &roots,
        revisions,
        Ok(search_count_result(&roots[0], 0)),
    ));
    assert_eq!(library.search_counts(Instant::now()), Some((0, 3)));
    // An accepted payload is invalidated together with its per-root counts.
    library.refresh_search("third".into());
    let (changed, request) = library.prepare_search_counts(&roots, revisions, Instant::now());
    assert!(changed);
    assert!(request.is_some());
    assert_eq!(library.search_count_parts(Instant::now()), (None, Some(3)));
}

#[test]
fn other_counts_failure_requires_explicit_retry_then_recovers_with_or_without_roots() {
    for roots in [vec![], vec![std::path::PathBuf::from("/music")]] {
        for filtered in [false, true] {
            let mut library = LibraryBrowser::default();
            let revisions = QueryRevisions::default();
            if filtered {
                library.refresh_search("needle".into());
            }
            library.sync_search_counts(&roots, revisions, Instant::now());
            load_other_total(&mut library, &roots, revisions, None);
            assert!(library.other_count_failed());
            assert_eq!(library.search_count_parts(Instant::now()), (None, None));
            if filtered {
                let request = library
                    .prepare_search_counts(&roots, revisions, Instant::now())
                    .1
                    .unwrap();
                assert!(library.accept_search_counts(
                    request,
                    &roots,
                    revisions,
                    Ok(SearchCountResult {
                        matched: 2,
                        roots: Default::default(),
                        other_matched: 2,
                    })
                ));
                assert_eq!(library.other_count_label(Instant::now()), "2 / -");
            }
            assert!(library.prepare_other_count().is_none());
            library.retry_root_counts();
            assert!(!library.other_count_failed());
            let read = library.prepare_other_count().unwrap();
            library.retry_root_counts();
            assert!(library.prepare_other_count().is_none());
            assert!(library.publish_other_count(
                &read,
                &roots,
                revisions,
                &other_response(revisions, Some(3)),
                Instant::now(),
            ));
            library.retire_other_count(&read);
            assert_eq!(
                library.other_count_label(Instant::now()),
                if filtered { "2 / 3" } else { "3" }
            );
            assert!(!library.other_count_failed());
            assert!(!library.search_counts_pending());
            assert!(
                library
                    .prepare_search_counts(&roots, revisions, Instant::now())
                    .1
                    .is_none()
            );
        }
    }
}

#[test]
fn other_membership_preserves_filtered_zero_and_removes_the_last_item_asynchronously() {
    for roots in [vec![], vec![std::path::PathBuf::from("/music")]] {
        for grouped in [false, true] {
            let mut library = LibraryBrowser::default();
            if grouped {
                library.toggle_view();
            }
            library.refresh_search("needle".into());
            let mut revisions = QueryRevisions::default();
            let (_, request) = library.prepare_search_counts(&roots, revisions, Instant::now());
            assert!(!library.other_tracks_empty());
            assert_eq!(library.tree.root_total(), Some(roots.len() + 1));
            assert!(library.accept_search_counts(
                request.unwrap(),
                &roots,
                revisions,
                Ok(SearchCountResult {
                    matched: 0,
                    roots: Default::default(),
                    other_matched: 0,
                }),
            ));
            assert_eq!(library.other_count_label(Instant::now()), "0 / -");
            load_other_total(&mut library, &roots, revisions, Some(3));
            assert_eq!(library.other_count_label(Instant::now()), "0 / 3");
            assert!(!library.other_tracks_empty());
            assert_eq!(library.tree.root_total(), Some(roots.len() + 1));
            library.select_node(&LibraryNode::Track(41), false);
            library.select_node(&LibraryNode::OtherTracks, true);

            revisions.structure += 1;
            library.sync_search_counts(&roots, revisions, Instant::now());
            assert!(!library.other_tracks_empty());
            load_other_total(&mut library, &roots, revisions, Some(0));
            assert!(library.other_tracks_empty());
            assert_eq!(library.tree.root_total(), Some(roots.len()));
            assert!(!library.selected_nodes().contains(&LibraryNode::OtherTracks));
            assert!(library.selected().contains(&41));
            if roots.is_empty() {
                assert_eq!(library.tree.row_count(), 0);
                assert!(library.demand_directories(0..1).is_empty());
            }

            // Filter-only changes cannot turn an authoritative zero into unknown.
            library.refresh_search("another".into());
            let (_, request) = library.prepare_search_counts(&roots, revisions, Instant::now());
            assert!(library.other_tracks_empty());
            assert_eq!(library.tree.root_total(), Some(roots.len()));
            if let Some(request) = request {
                assert!(!roots.is_empty());
                assert!(library.accept_search_counts(
                    request,
                    &roots,
                    revisions,
                    Err(CountBlock::Failed),
                ));
            } else {
                assert!(roots.is_empty());
                assert_eq!(
                    library.search_count_parts(Instant::now()),
                    (Some(0), Some(0))
                );
            }
            assert!(library.other_tracks_empty());

            revisions.structure += 1;
            library.sync_search_counts(&roots, revisions, Instant::now());
            assert!(!library.other_tracks_empty());
            load_other_total(&mut library, &roots, revisions, Some(1));
            assert_eq!(library.tree.root_total(), Some(roots.len() + 1));
            assert!(!library.other_tracks_empty());
        }
    }
}

#[test]
fn ahead_other_total_waits_for_structure_or_explicit_retry() {
    for retry in [false, true] {
        let roots = [];
        let mut library = LibraryBrowser::default();
        let mut revisions = QueryRevisions::default();
        library.sync_search_counts(&roots, revisions, Instant::now());
        let read = library.prepare_other_count().unwrap();
        let ahead = other_response(
            QueryRevisions {
                structure: 1,
                ..revisions
            },
            Some(0),
        );
        assert!(!library.publish_other_count(&read, &roots, revisions, &ahead, Instant::now()));
        assert!(library.other_count_retired());
        assert!(!library.other_count_failed());
        assert_eq!(library.tree().root_total(), Some(1));
        assert_eq!(library.search_count_parts(Instant::now()), (None, None));
        assert!(library.count_reads_pending());
        assert!(library.prepare_other_count().is_none());
        if !retry {
            library.retire_other_count(&read);
            assert!(!library.count_reads_pending());
        }

        // More viewport demand and unrelated revisions must not resubmit it.
        revisions.counts += 1;
        library.sync_search_counts(&roots, revisions, Instant::now());
        assert!(library.prepare_other_count().is_none());
        if retry {
            library.retry_root_counts();
            assert!(library.prepare_other_count().is_none());
            library.retire_other_count(&read);
            assert!(!library.count_reads_pending());
        } else {
            revisions.structure += 1;
            library.sync_search_counts(&roots, revisions, Instant::now());
        }
        assert!(!library.other_count_retired());
        let current = library.prepare_other_count().unwrap();
        assert!(!library.publish_other_count(&read, &roots, revisions, &ahead, Instant::now()));
        assert!(library.publish_other_count(
            &current,
            &roots,
            revisions,
            &other_response(revisions, Some(2)),
            Instant::now(),
        ));
        library.retire_other_count(&current);
        assert_eq!(
            library.search_count_parts(Instant::now()),
            (Some(2), Some(2))
        );
        assert!(library.prepare_other_count().is_none());
    }
}

#[test]
fn empty_library_resolves_filtered_caption_after_matching_count_failure() {
    let mut library = LibraryBrowser::default();
    let roots = [];
    let mut revisions = QueryRevisions::default();
    library.refresh_search("needle".into());
    let read = library
        .prepare_search_counts(&roots, revisions, Instant::now())
        .1
        .unwrap();
    assert!(library.accept_search_counts(read, &roots, revisions, Err(CountBlock::Failed)));
    assert!(library.other_count_failed());
    assert_eq!(library.search_count_parts(Instant::now()), (None, None));
    load_other_total(&mut library, &roots, revisions, Some(0));
    assert_eq!(
        library.search_count_parts(Instant::now()),
        (Some(0), Some(0))
    );
    assert_eq!(library.tree().row_count(), 0);
    library.refresh_search("another filter".into());
    assert!(
        library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .is_none()
    );
    assert_eq!(
        library.search_count_parts(Instant::now()),
        (Some(0), Some(0))
    );

    revisions.structure += 1;
    assert!(
        library
            .prepare_search_counts(&roots, revisions, Instant::now())
            .1
            .is_some()
    );
    assert_eq!(library.search_count_parts(Instant::now()), (None, None));
}

#[test]
fn initially_empty_other_counts_remove_the_no_root_placeholder_without_redemand() {
    for grouped in [false, true] {
        let mut library = LibraryBrowser::default();
        if grouped {
            library.toggle_view();
        }
        let revisions = QueryRevisions::default();
        assert!(
            library
                .prepare_search_counts(&[], revisions, Instant::now())
                .1
                .is_none()
        );
        assert_eq!(library.tree.root_total(), Some(1));
        load_other_total(&mut library, &[], revisions, Some(0));
        assert_eq!(library.tree.root_total(), Some(0));
        assert_eq!(library.tree.row_count(), 0);
        assert!(library.demand_directories(0..1).is_empty());
        assert!(
            library
                .prepare_search_counts(&[], revisions, Instant::now())
                .1
                .is_none()
        );
        assert_eq!(library.tree.row_count(), 0);
    }
}

#[test]
fn library_locate_expands_ancestry_without_changing_selected_identities() {
    use rivu_protocol::model::LibraryLocation;
    let mut library = LibraryBrowser::default();
    let folder = LibraryNode::Directory(std::sync::Arc::from(std::path::Path::new("/music/other")));
    library.select_node(&LibraryNode::Track(41), false);
    library.select_node(&folder, true);
    let selected = library.selected().clone();
    let nodes = library.selected_nodes().clone();
    let roots = vec!["/music".into(), "/music/Album".into()];
    let (branch, offset) = library
        .reveal_playing(
            Some(0),
            &roots,
            &[
                LibraryLocation {
                    offset: 4,
                    total: 100,
                    child: Some("/music/Album".into()),
                },
                LibraryLocation {
                    offset: 79,
                    total: 80,
                    child: None,
                },
            ],
        )
        .unwrap();
    assert_eq!(offset, 79);
    assert_eq!(branch.path(), std::path::Path::new("/music/Album"));
    assert_eq!(library.tree().location_index(&branch, offset), Some(85));
    assert_eq!(library.selected(), &selected);
    assert_eq!(library.selected_nodes(), &nodes);
    library.clear_locate_filters();
    assert_eq!(library.selected(), &selected);
    assert_eq!(library.selected_nodes(), &nodes);
}

#[test]
fn accepted_tree_page_locates_selected_track_without_viewport_repair() {
    let mut library = LibraryBrowser::default();
    library.select_node(&LibraryNode::Track(41), false);
    let forest = TreeBranch::default();
    library.prepare_directory(forest.clone(), 0, 20, 1);
    library.accept_directory(
        &forest,
        1,
        Page {
            total: 1,
            rows: vec![DirectoryRow::Track(rivu_protocol::model::LibraryRow {
                id: 41,
                path: Default::default(),
                title: "selected".into(),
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
            })],
        },
        Instant::now(),
    );
    assert_eq!(library.tree().selected_index(), Some(0));
    library.refresh_tree(10);
    assert!(library.selected().contains(&41));
}

#[test]
fn drag_source_resolves_current_mixed_selection_without_duplicates() {
    let mut library = LibraryBrowser::default();
    let folder = LibraryNode::Directory(std::sync::Arc::from(std::path::Path::new("/music/album")));
    library.select_node(&folder, false);
    library.select_node(&LibraryNode::Track(1), true);
    library.select_node(&LibraryNode::Track(2), true);
    for source in [&folder, &LibraryNode::Track(1)] {
        let nodes = library.drag_nodes(source);
        assert_eq!(nodes.len(), 3);
        assert_eq!(
            nodes.into_iter().collect::<HashSet<_>>(),
            HashSet::from([folder.clone(), LibraryNode::Track(1), LibraryNode::Track(2)])
        );
    }
    assert_eq!(
        library.drag_nodes(&LibraryNode::Track(3)),
        [LibraryNode::Track(3)]
    );
    library.select_node(&LibraryNode::Track(2), false);
    assert_eq!(
        library.drag_nodes(&LibraryNode::Track(1)),
        [LibraryNode::Track(1)]
    );
    assert_eq!(
        library.drag_nodes(&LibraryNode::Track(2)),
        [LibraryNode::Track(2)]
    );
    library.clear_selection();
    assert_eq!(library.drag_nodes(&folder), [folder]);
}

#[test]
fn filter_and_view_changes_cancel_deferred_navigation_without_losing_identity() {
    let mut library = LibraryBrowser::default();
    library.select_node(&LibraryNode::Track(41), false);
    library.tree.defer_selection(0);
    library.toggle_missing();
    library.refresh_filter(Instant::now());
    assert_eq!(library.tree.ready_selection(), None);
    assert!(library.tree_active());
    assert_eq!(library.buffer().missing, Some(true));
    assert!(library.selected().contains(&41));
    library.tree.defer_selection(0);
    library.toggle_view();
    assert_eq!(library.tree.ready_selection(), None);
    assert!(!library.tree_active());
    assert_eq!(library.buffer().missing, Some(true));
    library.toggle_view();
    assert!(library.tree_active());
    library.clear_selection();
    assert!(library.selected().is_empty());
}

#[test]
fn search_changes_and_clear_keep_view_and_reject_old_directory_requests() {
    for tree_active in [true, false] {
        let mut library = LibraryBrowser::default();
        if !tree_active {
            library.toggle_view();
        }
        library.toggle_favorites();
        library.select_node(&LibraryNode::Track(41), false);
        let branch = TreeBranch::default();
        for (index, query) in ["first", "second", ""].into_iter().enumerate() {
            library.select_node(&LibraryNode::Track(41), false);
            let previous_query = library.buffer().query.clone();
            let generation = index as u64 + 1;
            library.prepare_directory(branch.clone(), 0, 20, generation);
            assert!(library.directory_request_pending(
                &branch,
                generation,
                previous_query.as_deref(),
                Some(true),
                tree_active,
                None,
            ));
            library.tree.defer_selection(0);
            library.refresh_search(query.into());
            assert_eq!(library.tree_active(), tree_active);
            assert_eq!(library.tree.ready_selection(), None);
            assert!(library.selected().is_empty());
            assert!(library.selected_nodes().is_empty());
            assert!(!library.directory_request_pending(
                &branch,
                generation,
                previous_query.as_deref(),
                Some(true),
                tree_active,
                None,
            ));
            let expected = (!query.is_empty()).then_some(query);
            assert_eq!(library.buffer().query.as_deref(), expected);
            library.prepare_directory(branch.clone(), 0, 20, generation + 10);
            assert!(library.directory_request_pending(
                &branch,
                generation + 10,
                expected,
                Some(true),
                tree_active,
                None,
            ));
            assert!(!library.directory_request_pending(
                &branch,
                generation + 10,
                expected,
                None,
                tree_active,
                None,
            ));
            assert_eq!(library.buffer().query.as_deref(), expected);
            assert_eq!(library.buffer().favorite, Some(true));
        }
        library.toggle_missing();
        library.refresh_filter(Instant::now());
        library.prepare_query(String::new());
        assert_eq!(library.tree_active(), tree_active);
        assert_eq!(library.buffer().missing, Some(true));
    }
}

#[test]
fn missing_changes_preserve_views_roots_counts_and_reject_late_pages() {
    for tree_active in [true, false] {
        let mut library = LibraryBrowser::default();
        if !tree_active {
            library.toggle_view();
        }
        library.toggle_favorites();
        library.refresh_search("needle".into());
        library.select_node(&LibraryNode::Track(41), false);
        let roots = vec![std::path::PathBuf::from("/music")];
        let (count_generation, _) = library.begin_root_counts(&roots, 7, Instant::now());
        library.accept_root_counts(
            count_generation,
            0,
            vec![rivu_protocol::model::LibraryRootCount {
                path: roots[0].clone(),
                total: 9,
            }],
        );
        let forest = TreeBranch::default();
        for (generation, missing) in [(1, Some(true)), (2, None), (3, Some(true))] {
            library.prepare_directory(forest.clone(), 0, 20, generation);
            let previous_missing = library.buffer().missing;
            library.toggle_missing();
            library.refresh_filter(Instant::now());
            assert_eq!(library.tree_active(), tree_active);
            assert_eq!(library.buffer().query.as_deref(), Some("needle"));
            assert_eq!(library.buffer().favorite, Some(true));
            assert_eq!(library.buffer().missing, missing);
            assert_eq!(library.root_count(&roots[0]), Some(9));
            assert!(library.counts_current(count_generation, &roots, 7));
            assert!(!library.directory_request_pending(
                &forest,
                generation,
                Some("needle"),
                Some(true),
                tree_active,
                previous_missing,
            ));
            library.accept_directory(
                &forest,
                generation,
                Page {
                    total: 0,
                    rows: vec![],
                },
                Instant::now(),
            );
            let current = generation + 10;
            library.prepare_directory(forest.clone(), 0, 20, current);
            assert!(library.directory_request_pending(
                &forest,
                current,
                Some("needle"),
                Some(true),
                tree_active,
                missing,
            ));
            assert!(!library.directory_request_pending(
                &forest,
                current,
                Some("needle"),
                Some(true),
                tree_active,
                previous_missing,
            ));
            library.fail_directory(&forest, generation);
            library.accept_directory(
                &forest,
                generation,
                Page {
                    total: 0,
                    rows: vec![],
                },
                Instant::now(),
            );
            assert!(library.directory_request_pending(
                &forest,
                current,
                Some("needle"),
                Some(true),
                tree_active,
                missing,
            ));
            library.accept_directory(
                &forest,
                current,
                Page {
                    total: 1,
                    rows: vec![DirectoryRow::Directory {
                        path: roots[0].clone(),
                    }],
                },
                Instant::now(),
            );
            let Some(crate::gui::library::tree::TreeItem::Entry(entry)) = library.tree().item(0)
            else {
                panic!("expected configured root");
            };
            assert!(matches!(
                &entry.row,
                DirectoryRow::Directory { path } if path == &roots[0]
            ));
            let root = entry.branch.unwrap();
            library.expand_directory(&root, true);
            library.prepare_directory(root.clone(), 0, 20, current + 100);
            library.accept_directory(
                &root,
                current + 100,
                Page {
                    total: 0,
                    rows: vec![],
                },
                Instant::now(),
            );
            assert_eq!(library.tree().row_count(), 1);
            assert_eq!(
                library.tree().status(&root),
                crate::gui::library::BranchStatus::Empty
            );
            assert_eq!(library.root_count(&roots[0]), Some(9));
            assert!(library.selected().contains(&41));
        }
    }
}

#[test]
fn root_counts_are_batched_unknown_retryable_and_revision_bound() {
    let mut library = LibraryBrowser::default();
    let roots: Vec<_> = (0..rivu_protocol::model::MAX_QUERY_ROWS + 1)
        .map(|index| std::path::PathBuf::from(format!("/root/{index}")))
        .collect();
    let (generation, batches) = library.begin_root_counts(&roots, 7, Instant::now());
    assert_eq!(batches, Some(0));
    assert_eq!(library.root_count(&roots[0]), None);
    library.accept_root_counts(
        generation,
        0,
        roots[..rivu_protocol::model::MAX_QUERY_ROWS]
            .iter()
            .map(|path| rivu_protocol::model::LibraryRootCount {
                path: path.clone(),
                total: 0,
            })
            .collect(),
    );
    assert_eq!(library.root_count(&roots[0]), Some(0));
    assert_eq!(
        library.begin_root_counts(&roots, 7, Instant::now()).1,
        Some(rivu_protocol::model::MAX_QUERY_ROWS)
    );
    library.fail_root_counts(generation, rivu_protocol::model::MAX_QUERY_ROWS);
    assert!(!library.root_count_failed(&roots[0]));
    assert!(library.root_count_failed(roots.last().unwrap()));
    assert!(!library.root_count_failed(std::path::Path::new("/other")));
    assert_eq!(library.root_count(roots.last().unwrap()), None);
    assert!(
        library
            .begin_root_counts(&roots, 7, Instant::now())
            .1
            .is_none()
    );
    assert!(library.root_counts_settled());
    assert!(library.root_count_failed(roots.last().unwrap()));
    library.retry_root_counts();
    assert!(!library.root_counts_settled());
    assert_eq!(
        library.begin_root_counts(&roots, 7, Instant::now()).1,
        Some(rivu_protocol::model::MAX_QUERY_ROWS)
    );
    assert!(!library.root_count_failed(roots.last().unwrap()));
    assert!(
        library
            .begin_root_counts(&roots, 7, Instant::now())
            .1
            .is_none()
    );
    library.accept_root_counts(
        generation,
        rivu_protocol::model::MAX_QUERY_ROWS,
        vec![rivu_protocol::model::LibraryRootCount {
            path: roots.last().unwrap().clone(),
            total: 2,
        }],
    );
    assert_eq!(library.root_count(roots.last().unwrap()), Some(2));
    assert!(
        library
            .begin_root_counts(&roots, 7, Instant::now())
            .1
            .is_none()
    );
    assert!(library.root_counts_settled());
    library.refresh_search("needle".into());
    assert_eq!(library.root_count(&roots[0]), Some(0));
    let (scanned, _) = library.begin_root_counts(&roots, 8, Instant::now());
    assert_ne!(generation, scanned);
    assert!(!library.counts_current(generation, &roots, 8));
    library.accept_root_counts(
        generation,
        0,
        vec![rivu_protocol::model::LibraryRootCount {
            path: roots[0].clone(),
            total: 99,
        }],
    );
    assert_eq!(library.root_count(&roots[0]), None);
    library.accept_root_counts(
        scanned,
        0,
        vec![rivu_protocol::model::LibraryRootCount {
            path: roots[0].clone(),
            total: 3,
        }],
    );
    assert_eq!(library.root_count(&roots[0]), Some(3));
    library.roots_changed();
    assert!(!library.root_counts_settled());
    assert!(!library.counts_current(scanned, &roots, 8));
    assert_eq!(library.root_count(&roots[0]), None);
    let empty = library.begin_root_counts(&[], 8, Instant::now());
    assert!(empty.1.is_none());
    assert!(library.root_counts_settled());
}

#[test]
fn replacing_roots_rejects_in_flight_counts_at_the_same_structure_revision() {
    let mut library = LibraryBrowser::default();
    let roots = vec![std::path::PathBuf::from("/music")];
    let (generation, batches) = library.begin_root_counts(&roots, 7, Instant::now());
    assert_eq!(batches, Some(0));
    library.accept_root_counts(
        generation,
        0,
        vec![rivu_protocol::model::LibraryRootCount {
            path: roots[0].clone(),
            total: 4,
        }],
    );
    assert_eq!(library.root_count(&roots[0]), Some(4));

    let replacement = vec![std::path::PathBuf::from("/other")];
    assert!(!library.counts_current(generation, &replacement, 7));
    let (next, batches) = library.begin_root_counts(&replacement, 7, Instant::now());
    assert_ne!(next, generation);
    assert_eq!(batches, Some(0));
    library.fail_root_counts(generation, 0);
    library.accept_root_counts(
        generation,
        0,
        vec![rivu_protocol::model::LibraryRootCount {
            path: roots[0].clone(),
            total: 99,
        }],
    );
    assert!(!library.root_count_failed(&replacement[0]));
    assert_eq!(library.root_count(&roots[0]), None);
    assert!(
        library
            .begin_root_counts(&replacement, 7, Instant::now())
            .1
            .is_none()
    );
    library.accept_root_counts(
        next,
        0,
        vec![rivu_protocol::model::LibraryRootCount {
            path: replacement[0].clone(),
            total: 6,
        }],
    );
    assert_eq!(library.root_count(&replacement[0]), Some(6));
}

#[test]
fn replacing_roots_rejects_old_forest_and_group_pages() {
    use crate::gui::library::tree::TreeItem;
    let mut library = LibraryBrowser::default();
    library.toggle_view();
    let forest = TreeBranch::default();
    library.prepare_directory(forest.clone(), 0, 2, 1);
    library.accept_directory(
        &forest,
        1,
        Page {
            total: 1,
            rows: vec![DirectoryRow::Directory {
                path: "/old".into(),
            }],
        },
        Instant::now(),
    );
    let TreeItem::Entry(entry) = library.tree.item(0).unwrap() else {
        panic!("root header")
    };
    let old_root = entry.branch.unwrap();
    library.prepare_directory(old_root.clone(), 0, 2, 2);
    library.roots_changed();
    library.prepare_directory(forest.clone(), 0, 2, 3);
    library.accept_directory(
        &forest,
        1,
        Page {
            total: 0,
            rows: vec![],
        },
        Instant::now(),
    );
    assert!(library.directory_request_pending(&forest, 3, None, None, false, None));
    library.accept_directory(
        &forest,
        3,
        Page {
            total: 1,
            rows: vec![DirectoryRow::Directory {
                path: "/new".into(),
            }],
        },
        Instant::now(),
    );
    library.accept_directory(
        &old_root,
        2,
        Page {
            total: 0,
            rows: vec![],
        },
        Instant::now(),
    );
    let TreeItem::Entry(entry) = library.tree.item(0).unwrap() else {
        panic!("current root header")
    };
    assert!(
        matches!(entry.row, DirectoryRow::Directory { path } if path == std::path::Path::new("/new"))
    );
    assert_eq!(library.tree.row_count(), 2);
    assert!(!library.directory_request_pending(&old_root, 2, None, None, false, None));
}

#[test]
fn replacing_large_selection_releases_capacity_and_preserves_additive_semantics() {
    let mut library = LibraryBrowser::default();
    let range = (0..512).flat_map(|id| {
        [
            LibraryNode::Track(id),
            LibraryNode::Directory(std::sync::Arc::from(std::path::Path::new(&format!(
                "/music/{id}"
            )))),
        ]
    });
    merge_selection(
        &mut library.selected,
        &mut library.selected_nodes,
        range,
        false,
    );
    library.remember_selection();
    assert_eq!(library.selected.len(), 512);
    assert_eq!(library.selected_nodes.len(), 512);
    library.select_node(&LibraryNode::Track(7), false);
    assert_eq!(library.selected, HashSet::from([7]));
    assert!(library.selected_nodes.is_empty());
    assert!(library.selected.capacity() <= 64);
    assert!(library.selected_nodes.capacity() <= 64);
    library.select_node(&LibraryNode::OtherTracks, true);
    library.select_node(&LibraryNode::Track(8), true);
    assert_eq!(library.selected, HashSet::from([7, 8]));
    assert_eq!(
        library.selected_nodes,
        HashSet::from([LibraryNode::OtherTracks])
    );
    library.select_node(&LibraryNode::Track(7), true);
    assert_eq!(library.selected, HashSet::from([8]));
    library.clear_selection();
    assert!(library.selected.is_empty());
    assert!(library.selected_nodes.is_empty());
}
