use super::{QueueBrowser, QueueIdentity};
use rivu_protocol::{
    model::{Page, Query, QueueRow},
    response::QueryRevisions,
};
use std::time::Instant;

#[test]
fn obsolete_pages_wait_for_retry_or_freshness_and_physical_completion() {
    use rivu_protocol::response::{QueryError, QueryResponse, ViewResponse};
    for error in [QueryError::RevisionChanged, QueryError::Cancelled] {
        for explicit in [false, true] {
            let mut queue = queue(7);
            let (old, generation) = queue.demand_page(0..2, 20).unwrap();
            queue.accept_page(
                &old,
                generation,
                QueryResponse {
                    revisions: Default::default(),
                    result: Err(error.clone()),
                },
                || "wrong response".into(),
            );
            assert!(queue.rows.retired());
            assert!(queue.rows.error(0).is_none());
            for _ in 0..3 {
                assert!(!queue.sync(revisions(7), 200_000, Instant::now()));
                assert!(queue.demand_page(0..2, 20).is_none());
            }
            let current = if explicit {
                queue.retry_page(revisions(7), 200_000, Instant::now());
                revisions(7)
            } else {
                queue.sync(revisions(8), 200_000, Instant::now());
                revisions(8)
            };
            assert!(queue.demand_page(0..2, 20).is_none());
            queue.retire_page_worker();
            let (next, next_generation) = queue.demand_page(0..2, 20).unwrap();
            queue.accept_page(
                &old,
                generation,
                QueryResponse {
                    revisions: current,
                    result: Err(error.clone()),
                },
                || "wrong response".into(),
            );
            assert!(!queue.rows.retired());
            queue.accept_page(
                &next,
                next_generation,
                QueryResponse {
                    revisions: current,
                    result: Ok(ViewResponse::QueuePage(Page {
                        total: 1,
                        rows: vec![row(1, 0)],
                    })),
                },
                || "wrong response".into(),
            );
            queue.retire_page_worker();
            assert_eq!(queue.rows.get(0).unwrap().id, 1);
            assert!(queue.demand_page(0..1, 20).is_none());
        }
    }
}

#[test]
fn retired_reconciliation_keeps_identity_but_releases_only_at_completion() {
    for explicit in [false, true] {
        let mut queue = queue(7);
        queue.select(identity(1, 3), false);
        queue.sync(revisions(8), 20, Instant::now());
        let old = queue.take_reconcile_job().unwrap();
        queue.retire_reconcile(&old, revisions(8));
        assert!(!queue.busy);
        assert!(!queue.ready());
        assert!(queue.selection_error.is_none());
        assert!(queue.selected.contains_key(&1));
        for _ in 0..3 {
            queue.sync(revisions(8), 20, Instant::now());
            assert!(queue.take_reconcile_job().is_none());
        }
        let current = if explicit {
            assert!(queue.retry_selection(revisions(8), 20, Instant::now()));
            revisions(8)
        } else {
            queue.sync(revisions(9), 20, Instant::now());
            revisions(9)
        };
        assert!(queue.take_reconcile_job().is_none());
        queue.release_reconcile_worker(old.generation);
        let next = queue.take_reconcile_job().unwrap();
        queue.retire_reconcile(&old, current);
        assert!(!queue.selection_retired);
        assert!(queue.finish_reconcile(&next, current, Ok(vec![identity(1, 4)])));
        queue.release_reconcile_worker(next.generation);
        assert!(queue.ready());
        assert_eq!(queue.active(), Some(identity(1, 4)));
    }
}

#[test]
fn selection_releases_high_water_capacity_without_losing_owners() {
    let mut selection = queue(1);
    let identity = |id| QueueIdentity {
        id,
        track_id: 1,
        position: id as usize,
        offset: id as usize,
    };
    for id in 0..4096 {
        selection.select(identity(id), true);
    }
    // An additive select into a map with spare room must not shrink it.
    selection.selected.reserve(64);
    let capacity = selection.selected.capacity();
    selection.select(identity(4096), true);
    assert!(selection.selected.capacity() >= capacity);
    selection.select(identity(9), false);
    assert_eq!(selection.selected.len(), 1);
    assert!(selection.selected.capacity() <= 64);
    assert_eq!(selection.active, Some(identity(9)));
    assert_eq!(selection.anchor, Some(identity(9)));
    for id in 0..4096 {
        selection.select(identity(id), true);
    }
    selection.reconcile(vec![identity(9)]);
    assert!(selection.selected.capacity() <= 64);
    selection.clear();
    assert!(selection.selected.is_empty());
    assert!(selection.selected.capacity() <= 64);
}

/// A structural queue change, which advances both queue tokens.
fn revisions(queue: u64) -> QueryRevisions {
    QueryRevisions {
        queue,
        queue_structure: queue,
        ..QueryRevisions::default()
    }
}
fn queue(revision: u64) -> QueueBrowser {
    let mut queue = QueueBrowser::default();
    queue.sync(revisions(revision), 200_000, Instant::now());
    queue
}
fn row(id: u64, position: usize) -> QueueRow {
    QueueRow {
        id,
        position,
        offset: position,
        track: crate::test_support::library_row(1),
    }
}
fn identity(id: u64, position: usize) -> QueueIdentity {
    QueueIdentity {
        id,
        track_id: 1,
        position,
        offset: position,
    }
}
#[test]
fn operation_snapshot_preserves_occurrences_and_rejects_stale_sources() {
    let mut queue = queue(7);
    queue.rows.begin(0, 20);
    queue.rows.accept(Page {
        total: 3,
        rows: vec![row(10, 0), row(11, 1), row(12, 2)],
    });
    let now = Instant::now();
    queue.select(identity(12, 2), false);
    queue.select(identity(10, 0), true);
    let frozen = queue.operation_rows(identity(12, 2), now);
    assert_eq!(frozen, [identity(10, 0), identity(12, 2)]);
    assert_eq!(
        frozen.iter().map(|row| row.track_id).collect::<Vec<_>>(),
        [1, 1]
    );
    assert_eq!(
        queue.operation_rows(identity(11, 1), now),
        [identity(11, 1)]
    );
    assert_eq!(queue.ordered_ids(), [10, 12]);
    assert!(queue.operation_rows(identity(11, 0), now).is_empty());
    queue.change_search(Some("different projection".into()));
    assert!(queue.operation_rows(identity(12, 2), now).is_empty());
    assert_eq!(frozen, [identity(10, 0), identity(12, 2)]);
}
#[test]
fn retained_queue_rows_never_authorize_old_positional_operations() {
    let mut queue = queue(7);
    queue.rows.begin(0, 20);
    queue.rows.accept(Page {
        total: 3,
        rows: vec![row(10, 0), row(11, 1), row(12, 2)],
    });
    let now = Instant::now();
    assert!(queue.sync(revisions(8), 3, now));
    assert!(queue.rows.get(1).is_none());
    assert!(queue.rows.position(|row| row.id == 11).is_none());
    assert!(queue.operation_rows(identity(11, 1), now).is_empty());
    // Retained payload survives until the retention deadline, then disappears.
    let deadline = queue.rows.refresh_deadline().unwrap();
    let before = deadline - std::time::Duration::from_nanos(1);
    assert_eq!(queue.rows.display(1, before).unwrap().id, 11);
    assert!(!queue.rows.expire(before));
    assert!(queue.operation_rows(identity(11, 1), before).is_empty());
    assert!(queue.rows.expire(deadline));
    assert!(queue.rows.display(1, deadline).is_none());
}

#[test]
fn equal_queue_refresh_restores_action_authority() {
    let mut queue = queue(7);
    queue.rows.begin(0, 20);
    queue.rows.accept(Page {
        total: 1,
        rows: vec![row(10, 0)],
    });
    assert!(queue.sync(revisions(8), 1, Instant::now()));
    let (query, generation) = queue.demand_page(0..1, 20).unwrap();
    queue.accept_page(
        &query,
        generation,
        rivu_protocol::response::QueryResponse {
            revisions: revisions(8),
            result: Ok(rivu_protocol::response::ViewResponse::QueuePage(Page {
                total: 1,
                rows: vec![row(10, 0)],
            })),
        },
        || "unexpected".into(),
    );
    assert_eq!(
        queue.operation_rows(identity(10, 0), Instant::now()),
        [identity(10, 0)]
    );
}

#[test]
fn row_value_refresh_keeps_operation_rows_until_structure_changes() {
    use rivu_protocol::response::{QueryResponse, ViewResponse};
    let mut queue = queue(7);
    queue.page_size = 20;
    queue.rows.begin(0, 20);
    queue.rows.accept(Page {
        total: 3,
        rows: vec![row(10, 0), row(11, 1), row(12, 2)],
    });
    queue.select(identity(12, 2), false);
    queue.select(identity(10, 0), true);
    let group = [identity(10, 0), identity(12, 2)];
    let now = Instant::now();
    // A favorite or play count edit advances queue content only.
    let content = QueryRevisions {
        queue: 8,
        ..revisions(7)
    };
    assert!(queue.sync(content, 3, now));
    // Retained rows keep their positions before the page reloads...
    assert!(queue.rows.get(1).is_none());
    assert_eq!(queue.positioned(1, now).map(|row| row.id), Some(11));
    assert_eq!(
        queue.operation_rows(identity(11, 1), now),
        [identity(11, 1)]
    );
    assert_eq!(queue.operation_rows(identity(12, 2), now), group);
    // ...and after it reloads under a new page generation.
    let (query, generation) = queue.demand_page(0..3, 20).unwrap();
    queue.accept_page(
        &query,
        generation,
        QueryResponse {
            revisions: content,
            result: Ok(ViewResponse::QueuePage(Page {
                total: 3,
                rows: vec![row(10, 0), row(11, 1), row(12, 2)],
            })),
        },
        || "unexpected".into(),
    );
    assert_eq!(
        queue.operation_rows(identity(11, 1), now),
        [identity(11, 1)]
    );
    assert_eq!(queue.operation_rows(identity(12, 2), now), group);
    // A structural change retires positions; its retained rows keep
    // tainting a following row-value refresh.
    assert!(queue.sync(revisions(9), 3, now));
    assert!(queue.positioned(1, now).is_none());
    assert!(queue.operation_rows(identity(11, 1), now).is_empty());
    let content = QueryRevisions {
        queue: 10,
        ..revisions(9)
    };
    assert!(queue.sync(content, 3, now));
    assert!(queue.positioned(1, now).is_none());
    assert!(queue.operation_rows(identity(11, 1), now).is_empty());
}

#[test]
fn bitrate_revision_retires_payload_preserving_identity_geometry_and_worker() {
    let mut queue = queue(7);
    queue.rows.begin(0, 20);
    queue.rows.accept(Page {
        total: 200_000,
        rows: vec![row(10, 0), row(11, 1)],
    });
    queue.select(identity(11, 1), false);
    let (old_query, old_generation) = queue.demand_page(40..50, 20).unwrap();
    let mut latest = revisions(7);
    latest.bitrate = 1;
    assert!(queue.sync(latest, 200_000, Instant::now()));
    assert_eq!(queue.rows.total(), Some(200_000));
    assert_eq!(queue.rows.visible(), 40..50);
    assert_eq!(queue.ordered_ids(), vec![11]);
    assert_eq!(queue.anchor, Some(identity(11, 1)));
    assert!(queue.ready());
    assert!(queue.rows.get(0).is_none());
    assert!(queue.page_worker);
    assert!(queue.demand_page(40..50, 20).is_none());
    queue.retire_page_worker();
    queue.accept_page(
        &old_query,
        old_generation,
        rivu_protocol::response::QueryResponse {
            revisions: revisions(7),
            result: Ok(rivu_protocol::response::ViewResponse::QueuePage(Page {
                total: 200_000,
                rows: vec![row(12, 40)],
            })),
        },
        || unreachable!(),
    );
    assert!(queue.rows.get(40).is_none());
    assert!(queue.demand_page(40..50, 20).is_some());
}

#[test]
fn stale_bitrate_page_parks_until_retry_or_new_revision_then_accepts_current_payload() {
    for explicit in [false, true] {
        let mut queue = queue(7);
        let mut latest = revisions(7);
        latest.bitrate = 1;
        queue.sync(latest, 200_000, Instant::now());
        let (query, generation) = queue.demand_page(0..2, 20).unwrap();
        let response = |revisions, row| rivu_protocol::response::QueryResponse {
            revisions,
            result: Ok(rivu_protocol::response::ViewResponse::QueuePage(Page {
                total: 200_000,
                rows: vec![row],
            })),
        };
        queue.accept_page(
            &query,
            generation,
            response(revisions(7), row(10, 0)),
            || unreachable!(),
        );
        assert!(queue.rows.get(0).is_none());
        assert!(queue.rows.error(0).is_none());
        queue.retire_page_worker();
        for _ in 0..3 {
            assert!(!queue.sync(latest, 200_000, Instant::now()));
            assert!(queue.demand_page(0..2, 20).is_none());
        }
        if explicit {
            queue.retry_page(latest, 200_000, Instant::now());
        } else {
            latest.bitrate += 1;
            assert!(queue.sync(latest, 200_000, Instant::now()));
        }
        let (next_query, next_generation) = queue.demand_page(0..2, 20).unwrap();
        queue.accept_page(
            &query,
            generation,
            response(latest, row(10, 0)),
            || unreachable!(),
        );
        assert!(
            queue.rows.get(0).is_none(),
            "old completion cannot fill replacement demand"
        );
        let mut current = row(10, 0);
        current.track.bitrate_bps = Some(192_000);
        current.track.bitrate_exact = true;
        queue.accept_page(
            &next_query,
            next_generation,
            response(latest, current),
            || unreachable!(),
        );
        queue.retire_page_worker();
        queue.accept_page(
            &query,
            generation,
            response(revisions(7), row(10, 0)),
            || unreachable!(),
        );
        let loaded = queue.rows.get(0).unwrap();
        assert_eq!(loaded.track.bitrate_bps, Some(192_000));
        assert!(loaded.track.bitrate_exact);
    }
}

#[test]
fn hidden_filtered_bitrate_reload_keeps_count_and_demand_without_starting_worker() {
    let mut queue = queue(7);
    queue.change_search(Some("needle".into()));
    let baseline = QueryRevisions {
        library: 7,
        ..revisions(7)
    };
    queue.sync(baseline, 200_000, Instant::now());
    queue.rows.demand(40..50, 20);
    queue.rows.begin(40, 20);
    queue.rows.accept(Page {
        total: 100,
        rows: vec![row(10, 40)],
    });
    queue.select(identity(10, 40), false);
    queue.sync(baseline.with_bitrate_revision(1), 200_000, Instant::now());
    assert_eq!(queue.rows.total(), Some(100));
    assert_eq!(queue.rows.visible(), 40..50);
    assert!(queue.rows.get(40).is_none());
    assert_eq!(queue.ordered_ids(), vec![10]);
    assert!(queue.ready());
    assert!(!queue.page_worker);
}

#[test]
fn timeout_page_publishes_failure_without_releasing_replacement_gate() {
    let mut queue = queue(7);
    let (request, generation) = queue.demand_page(0..10, 20).unwrap();
    queue.accept_page(
        &request,
        generation,
        rivu_protocol::response::QueryResponse {
            revisions: revisions(7),
            result: Err(rivu_protocol::response::QueryError::Message(
                "timeout".into(),
            )),
        },
        || unreachable!(),
    );
    assert!(queue.page_worker);
    assert!(queue.rows.error(0).is_some());
    queue.change_search(Some("one".into()));
    queue.sync(revisions(7), 200_000, Instant::now());
    assert!(queue.demand_page(0..10, 20).is_none());
    queue.change_search(Some("latest".into()));
    queue.sync(revisions(7), 200_000, Instant::now());
    assert!(queue.demand_page(0..10, 20).is_none());
    queue.retire_page_worker();
    let (latest, _) = queue.demand_page(0..10, 20).unwrap();
    assert!(matches!(latest, Query::QueuePage { query: Some(query), .. } if query == "latest"));
    queue.accept_page(
        &request,
        generation,
        rivu_protocol::response::QueryResponse {
            revisions: revisions(7),
            result: Err(rivu_protocol::response::QueryError::Message(
                "obsolete".into(),
            )),
        },
        || unreachable!(),
    );
    assert!(queue.rows.error(0).is_none());
    assert!(queue.page_worker);
}

#[test]
fn filtered_queue_demands_matching_pages_and_keeps_occurrence_identity() {
    let mut queue = queue(7);
    let mut source = row(20, 400);
    source.offset = 1;
    let identity = QueueIdentity::from(&source);
    assert_eq!((identity.position, identity.offset), (400, 1));
    queue.query = Some("needle".into());
    assert!(queue.sync(revisions(7), 200_000, Instant::now()));
    assert_eq!(queue.rows.total(), None);
    let (query, _) = queue.demand_page(0..3, 20).unwrap();
    assert!(
        matches!(query, rivu_protocol::model::Query::QueuePage { query: Some(query), offset: 0, .. } if query == "needle")
    );
    queue.select(identity, false);
    assert_eq!(queue.ordered_ids(), [20]);
    assert_eq!(queue.active().unwrap().position, 400);
    assert_eq!(queue.active().unwrap().offset, 1);
}

#[test]
fn playing_locate_reveals_exact_duplicate_occurrence_without_selecting() {
    let mut queue = queue(7);
    queue.select(identity(10, 4), false);
    let selected = queue.ordered();
    let anchor = queue.anchor;
    let active = queue.active;
    let generation = queue.projection.generation();
    let request = queue.locate.begin(11, None, revisions(7));
    assert!(queue.locate.current(request, revisions(7), Some(11)));
    queue.locate.resolve(request, revisions(7), 199_999);
    let reveal = queue.locate.reveal.unwrap();
    assert_eq!(reveal.request.id, 11);
    assert_eq!(reveal.position, 199_999);
    assert!(reveal.scroll);
    assert_eq!(queue.ordered(), selected);
    assert_eq!(queue.anchor, anchor);
    assert_eq!(queue.active, active);
    assert_eq!(queue.projection.generation(), generation);
    assert!(queue.ready());
}

#[test]
fn playing_locate_rejects_replaced_targets_and_revisions_with_one_worker() {
    let mut queue = queue(7);
    let old = queue.locate.begin(10, None, revisions(7));
    assert_eq!(queue.locate.take_job().map(|job| job.request), Some(old));
    let latest = queue.locate.begin(11, None, revisions(7));
    assert!(queue.locate.take_job().is_none());
    assert!(!queue.locate.current(old, revisions(7), Some(10)));
    assert!(!queue.locate.current(latest, revisions(7), Some(10)));
    assert!(!queue.locate.current(latest, revisions(7), None));
    assert!(!queue.locate.current(latest, revisions(8), Some(11)));
    queue.locate.resolve(old, revisions(7), 3);
    assert!(queue.locate.reveal.is_none());
    queue.locate.release_worker(old);
    assert_eq!(queue.locate.take_job().map(|job| job.request), Some(latest));
    assert!(queue.locate.take_job().is_none());
    queue.locate.invalidate();
    assert!(!queue.locate.current(latest, revisions(7), Some(11)));
    assert_eq!(queue.locate.worker, Some(latest));
    queue.locate.release_worker(latest);
    assert!(queue.locate.take_job().is_none());
}

#[test]
fn playing_locate_receipts_reject_same_occurrence_retries_and_late_workers() {
    let mut queue = queue(7);
    let old = queue.locate.begin(11, Some("needle".into()), revisions(7));
    let job = queue.locate.take_job().unwrap();
    assert_eq!(job.request, old);
    assert!(matches!(
        job.query,
        Query::QueueEntryLocations { query: Some(query), queue_ids }
            if query == "needle" && queue_ids == [11]
    ));
    let ticket = queue.locate.projection.ticket();
    let retry = queue.locate.begin(11, Some("needle".into()), revisions(7));
    assert!(!ticket.is_current());
    assert!(!queue.locate.current(old, revisions(7), Some(11)));
    assert!(queue.locate.current(retry, revisions(7), Some(11)));
    queue.locate.resolve(old, revisions(7), 3);
    assert!(queue.locate.reveal.is_none());
    assert!(queue.locate.take_job().is_none());
    // Logical timeout cancels demand, not the still-running old worker.
    queue.locate.invalidate();
    assert_eq!(queue.locate.worker, Some(old));
    assert!(!queue.locate.current(retry, revisions(7), Some(11)));
    let latest = queue.locate.begin(11, Some("needle".into()), revisions(7));
    assert!(queue.locate.take_job().is_none());
    queue.locate.release_worker(old);
    assert_eq!(queue.locate.take_job().unwrap().request, latest);
    queue.locate.release_worker(old);
    assert_eq!(queue.locate.worker, Some(latest));
    queue.locate.resolve(retry, revisions(7), 4);
    assert!(queue.locate.reveal.is_none());
    queue.locate.resolve(latest, revisions(7), 5);
    assert_eq!(queue.locate.reveal.unwrap().position, 5);
}

#[test]
fn playing_locate_filter_change_cancels_before_sync_and_rejects_old_revisions() {
    let mut queue = queue(7);
    let old = queue.locate.begin(11, None, revisions(7));
    queue.locate.take_job().unwrap();
    let ticket = queue.locate.projection.ticket();
    queue.change_search(Some("needle".into()));
    assert!(!ticket.is_current());
    assert!(!queue.locate.current(old, revisions(7), Some(11)));
    assert_eq!(queue.locate.worker, Some(old));
    let filtered = queue.locate.begin(11, queue.query.clone(), revisions(7));
    let changed_library = QueryRevisions {
        library: 1,
        ..revisions(7)
    };
    assert!(queue.locate.current(filtered, changed_library, Some(11)));
    let changed_queue = revisions(8);
    assert!(!queue.locate.current(filtered, changed_queue, Some(11)));
    queue.locate.resolve(filtered, changed_queue, 3);
    assert!(queue.locate.reveal.is_none());
    queue.locate.release_worker(old);
    let job = queue.locate.take_job().unwrap();
    assert_eq!(job.request, filtered);
    assert!(matches!(
        job.query,
        Query::QueueEntryLocations { query: Some(query), queue_ids }
            if query == "needle" && queue_ids == [11]
    ));
}

#[test]
fn occurrence_selection_survives_eviction_and_relocates_without_track_deduplication() {
    let mut queue = queue(0);
    queue.select(identity(10, 199_999), false);
    queue.select(identity(11, 3), true);
    queue.rows.refresh_at(Instant::now());
    assert_eq!(
        queue.ordered().iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![11, 10]
    );
    queue.busy = true;
    assert!(queue.ordered().is_empty());
    queue.reconcile(vec![identity(10, 0), identity(11, 1)]);
    assert_eq!(queue.len(), 2);
    assert_eq!(queue.active(), Some(identity(11, 1)));
    queue.reconcile(vec![identity(10, 0)]);
    assert_eq!(queue.anchor, None);
    assert_eq!(queue.active(), Some(identity(10, 0)));
}
#[test]
fn selection_changes_cancel_pending_navigation_and_range_results() {
    let mut queue = queue(7);
    let stamp = queue.selection_query().stamp(revisions(7));
    let generation = queue.projection.generation();
    queue.select(identity(1, 0), false);
    assert!(!queue.current(generation, stamp));
    assert!(!queue.current(
        queue.projection.generation(),
        queue.selection_query().stamp(revisions(8))
    ));
    queue.busy = true;
    queue.navigation = Some(199_999);
    queue.clear();
    assert!(queue.ready());
    assert_eq!(queue.navigation, None);
    assert_eq!(queue.len(), 0);
}
#[test]
fn range_commit_replaces_or_extends_occurrences_and_rejects_stale_completion() {
    let mut queue = queue(0);
    queue.select(identity(1, 0), false);
    let generation = queue.projection.generation();
    let stamp = queue.selection_query().stamp(revisions(0));
    let anchor = identity(2, 199_997);
    let range = vec![anchor, identity(3, 199_998), identity(4, 199_999)];
    let target = identity(4, 199_999);
    assert!(queue.complete_range(generation, stamp, anchor, target, range.clone(), true));
    assert_eq!(queue.len(), 4);
    assert_eq!(queue.anchor, Some(anchor));
    assert_eq!(queue.active(), Some(target));
    assert!(queue.complete_range(generation, stamp, anchor, target, range, false));
    assert_eq!(queue.len(), 3);
    assert!(!queue.contains(&1));
    queue.select(identity(3, 199_998), true);
    assert!(!queue.contains(&3));
    assert_eq!(queue.anchor, Some(identity(3, 199_998)));
    assert!(!queue.complete_range(
        generation,
        stamp,
        anchor,
        target,
        vec![identity(1, 0)],
        false
    ));
    assert!(!queue.complete_range(
        queue.projection.generation(),
        queue.selection_query().stamp(revisions(1)),
        anchor,
        target,
        vec![identity(1, 0)],
        false
    ));
    assert_eq!(queue.len(), 2);
    // Relocating the deselected anchor must not reselect it.
    queue.reconcile(vec![identity(2, 0), identity(3, 1), identity(4, 2)]);
    assert_eq!(queue.len(), 2);
    assert_eq!(queue.anchor, Some(identity(3, 1)));
    assert!(!queue.contains(&3));
}

#[test]
fn cancelled_worker_retains_gate_and_selection_until_latest_job_can_start() {
    use super::QueueTarget;
    use crate::gui::coordination::manual_actions::ManualIntents;
    let mut intents = ManualIntents::default();
    let mut queue = queue(0);
    queue.select(identity(1, 0), false);
    let old = intents.begin();
    queue.begin_navigation(old, revisions(0), 1, false);
    let running = queue.take_job().unwrap();
    queue.cancel();
    let latest = intents.begin();
    queue.begin_navigation(latest, revisions(0), 8, false);
    assert!(queue.take_job().is_none());
    assert!(!queue.current(running.generation, running.stamp));
    assert!(!queue.finish_selection(&running, Some(&"obsolete".to_owned())));
    assert!(queue.busy);
    assert!(queue.selection_error.is_none());
    assert!(queue.contains(&1));
    queue.release_worker(running.generation);
    let next = queue.take_job().unwrap();
    assert_eq!(next.intent, latest);
    assert!(matches!(next.target, QueueTarget::Offset(8)));
    assert!(queue.take_job().is_none());
    assert!(queue.finish_selection(&next, None));
    assert_eq!(queue.active(), Some(identity(1, 0)));
}

#[test]
fn ready_queue_navigation_keeps_desired_offset_until_commit_or_cancellation() {
    use crate::gui::coordination::manual_actions::ManualIntents;
    let mut intents = ManualIntents::default();
    let mut queue = queue(0);
    queue.select(identity(1, 0), false);
    queue.begin_navigation(intents.begin(), revisions(0), 8, false);
    let job = queue.take_job().unwrap();
    queue.release_worker(job.generation);
    assert!(queue.finish_selection(&job, None));
    assert_eq!(queue.active(), Some(identity(1, 0)));
    assert_eq!(queue.navigation, Some(8));
    let next = queue.navigation.unwrap() + 1;
    queue.cancel_manual();
    queue.begin_navigation(intents.begin(), revisions(0), next, false);
    let next = queue.take_job().unwrap();
    assert!(matches!(next.target, super::QueueTarget::Offset(9)));
    assert!(!queue.finish_selection(&job, Some(&"late failure".to_owned())));
    assert_eq!(queue.navigation, Some(9));
    assert!(queue.finish_selection(&next, Some(&"offline".to_owned())));
    assert_eq!(queue.navigation, None);
    assert_eq!(queue.active(), Some(identity(1, 0)));
}

#[test]
fn row_value_changes_keep_inflight_filtered_selection_until_match_inputs_change() {
    use crate::gui::coordination::manual_actions::ManualIntents;
    let mut intents = ManualIntents::default();
    let mut queue = queue(0);
    queue.change_search(Some("needle".into()));
    queue.sync(revisions(0), 200_000, Instant::now());
    queue.select(identity(1, 0), false);
    let intent = intents.begin();
    queue.begin_navigation(intent, revisions(0), 8, true);
    let job = queue.take_job().unwrap();
    // A play count edit advances queue content only.
    let content = QueryRevisions {
        queue: 1,
        ..revisions(0)
    };
    assert!(queue.sync(content, 200_000, Instant::now()));
    assert_eq!(queue.manual, Some(intent));
    assert!(queue.current(job.generation, job.stamp));
    assert!(queue.finish_selection(&job, None));
    queue.release_worker(job.generation);
    let intent = intents.begin();
    queue.begin_navigation(intent, content, 9, true);
    let job = queue.take_job().unwrap();
    queue.sync(
        QueryRevisions {
            queue: 2,
            queue_filter: 1,
            ..content
        },
        200_000,
        Instant::now(),
    );
    assert_eq!(queue.manual, None);
    assert!(!queue.finish_selection(&job, None));
}
#[test]
fn unrelated_publications_preserve_pages_failures_selection_and_playing_locate() {
    let mut queue = queue(7);
    queue.rows.begin(0, 20);
    queue.rows.accept(Page {
        total: 200_000,
        rows: (0..20)
            .map(|position| row(position as u64, position))
            .collect(),
    });
    queue.select(identity(10, 10), false);
    let selected_generation = queue.projection.generation();
    let page_generation = queue.page_projection.generation();
    let locate = queue.locate.begin(11, None, revisions(7));
    queue.rows.begin(20, 20);
    queue.rows.fail("offline".into());
    let mut unrelated = revisions(7);
    unrelated.library = 11;
    unrelated.structure = 12;
    unrelated.playlist = 13;
    unrelated.duplicate_groups = 14;
    unrelated.duplicate_members = 15;
    assert!(!queue.sync(unrelated, 200_000, Instant::now()));
    assert_eq!(queue.rows.get(10).unwrap().id, 10);
    assert!(queue.rows.error(20).is_some());
    assert_eq!(queue.ordered_ids(), vec![10]);
    assert!(queue.current(
        selected_generation,
        queue.selection_query().stamp(unrelated)
    ));
    assert!(
        queue
            .page_projection
            .accepts(&queue.query(), page_generation, unrelated)
    );
    assert!(queue.locate.current(locate, unrelated, Some(11)));
    assert!(queue.reconcile_pending.is_none());
}

#[test]
fn unfiltered_snapshot_total_survives_invalidation_and_boundary_changes() {
    let mut queue = queue(7);
    assert!(queue.sync(revisions(8), 0, Instant::now()));
    assert_eq!(queue.rows.total(), Some(0));
    assert_eq!(queue.rows.len(), 0);
    assert!(queue.demand_page(0..1, 20).is_none());
    assert!(!queue.page_worker);
    assert!(!queue.sync(revisions(8), 0, Instant::now()));
    queue.cancel_page_demand();
    assert!(queue.demand_page(0..1, 40).is_none());
    assert_eq!(queue.rows.total(), Some(0));
    assert!(!queue.page_worker);

    assert!(queue.sync(revisions(9), 1, Instant::now()));
    assert_eq!(queue.rows.total(), Some(1));
    let (query, _) = queue.demand_page(0..1, 40).unwrap();
    assert!(matches!(
        query,
        Query::QueuePage {
            query: None,
            offset: 0,
            limit: 40
        }
    ));
}

#[test]
fn filtered_empty_survives_hide_and_resize_without_using_snapshot_total() {
    let mut queue = queue(7);
    queue.query = Some("needle".into());
    queue.sync(revisions(7), 200_000, Instant::now());
    queue.demand_page(0..1, 20).unwrap();
    queue.page_worker = false;
    queue.rows.accept(Page {
        total: 0,
        rows: vec![],
    });
    queue.cancel_page_demand();
    assert!(!queue.sync(revisions(7), 200_000, Instant::now()));
    assert!(queue.demand_page(0..1, 40).is_none());
    assert_eq!(queue.rows.total(), Some(0));
    assert!(!queue.page_worker);
}

#[test]
fn filtered_refresh_preserves_viewport_and_reloads_empty_results() {
    let refreshed = revisions(8);
    for total in [0, 100] {
        let mut queue = queue(7);
        queue.query = Some("Track".into());
        queue.sync(revisions(7), 200_000, Instant::now());
        queue.rows.begin(80, 20);
        queue.rows.accept(Page {
            total,
            rows: if total == 0 {
                vec![]
            } else {
                (80..100)
                    .map(|position| row(position as u64, position))
                    .collect()
            },
        });
        if total > 0 {
            queue.rows.demand(80..90, 20);
        }
        assert!(queue.sync(refreshed, 200_000, Instant::now()));
        assert_eq!(queue.rows.total(), None);
        if total == 0 {
            let (query, generation) = queue.demand_page(queue.rows.visible(), 20).unwrap();
            assert!(queue.page_projection.accepts(&query, generation, refreshed));
            queue.page_worker = false;
            queue.rows.accept(Page {
                total: 1,
                rows: vec![row(10, 0)],
            });
            assert_eq!(queue.rows.total(), Some(1));
            assert_eq!(queue.rows.get(0).unwrap().id, 10);
        } else {
            assert_eq!(queue.rows.len(), 100);
            assert_eq!(queue.rows.visible(), 80..90);
            assert!(queue.rows.get(80).is_none());
            assert_eq!(queue.rows.demand(queue.rows.visible(), 20), Some(80));
        }
    }
}

#[test]
fn page_failure_waits_for_explicit_retry() {
    let mut queue = queue(7);
    queue.rows.set_total(20);
    let (query, generation) = queue.demand_page(0..10, 20).unwrap();
    assert!(
        queue
            .page_projection
            .accepts(&query, generation, revisions(7))
    );
    queue.retire_page_worker();
    queue.accept_page(
        &query,
        generation,
        rivu_protocol::response::QueryResponse {
            revisions: revisions(7),
            result: Err(rivu_protocol::response::QueryError::Message(
                "offline".into(),
            )),
        },
        || unreachable!(),
    );
    for _ in 0..3 {
        assert!(!queue.sync(revisions(7), 20, Instant::now()));
        assert!(queue.demand_page(0..10, 20).is_none());
    }
    assert!(queue.rows.error(0).is_some());
    assert_eq!(
        queue.retry_page(revisions(7), 20, Instant::now()),
        queue.rows.visible()
    );
    assert!(queue.demand_page(0..10, 20).is_some());
}

#[test]
fn hidden_queue_changes_coalesce_relocation_without_releasing_its_worker() {
    let mut queue = queue(7);
    queue.select(identity(10, 199_999), false);
    queue.select(identity(11, 3), true);
    assert!(queue.sync(revisions(8), 10, Instant::now()));
    assert!(!queue.page_worker);
    assert!(queue.busy);
    let old = queue.take_reconcile_job().unwrap();
    assert!(queue.sync(revisions(9), 10, Instant::now()));
    assert!(!queue.reconcile_current(&old, revisions(8)));
    assert!(queue.take_reconcile_job().is_none());
    assert!(queue.take_job().is_none());
    assert_eq!(queue.selected.len(), 2);
    queue.release_reconcile_worker(old.generation);
    let latest = queue.take_reconcile_job().unwrap();
    assert!(queue.reconcile_current(&latest, revisions(9)));
    assert_eq!(latest.ids.len(), 2);
    queue.release_reconcile_worker(latest.generation);
    assert!(queue.finish_reconcile(&latest, revisions(9), Err("offline".into())));
    assert!(!queue.sync(revisions(9), 10, Instant::now()));
    assert!(queue.take_reconcile_job().is_none());
    assert_eq!(queue.selected.len(), 2);
    assert!(queue.retry_selection(revisions(9), 10, Instant::now()));
    let retry = queue.take_reconcile_job().unwrap();
    assert!(queue.finish_reconcile(
        &retry,
        revisions(9),
        Ok(vec![identity(10, 0), identity(11, 1)]),
    ));
    queue.release_reconcile_worker(retry.generation);
    assert_eq!(queue.ordered_ids(), vec![10, 11]);
}
#[test]
fn resize_and_cancellation_keep_the_page_worker_until_completion() {
    for cancel in [false, true] {
        let mut queue = queue(7);
        queue.select(identity(10, 199_999), false);
        let selection_generation = queue.projection.generation();
        let locate = queue.locate.begin(11, None, revisions(7));
        let (old, generation) = queue.demand_page(0..10, 20).unwrap();
        assert!(queue.page_worker);
        if cancel {
            queue.cancel();
            assert!(queue.page_worker);
            assert!(queue.sync(revisions(8), 200_000, Instant::now()));
        }
        assert!(queue.demand_page(0..10, 40).is_none());
        assert!(
            !queue
                .page_projection
                .accepts(&old, generation, revisions(7))
        );
        if !cancel {
            assert!(queue.current(
                selection_generation,
                queue.selection_query().stamp(revisions(7))
            ));
            assert_eq!(queue.ordered_ids(), vec![10]);
            assert!(queue.locate.current(locate, revisions(7), Some(11)));
            assert!(queue.reconcile_pending.is_none());
        }
        assert!(queue.page_worker);
        queue.retire_page_worker();
        let (latest, generation) = queue.demand_page(0..10, 40).unwrap();
        assert!(queue.page_projection.accepts(
            &latest,
            generation,
            revisions(if cancel { 8 } else { 7 })
        ));
        assert!(queue.demand_page(40..50, 40).is_none());
    }
}

#[test]
fn reconcile_failure_parks_positions_and_retry_rejects_late_completion() {
    let mut queue = queue(7);
    queue.select(identity(10, 100), false);
    queue.sync(revisions(8), 200, Instant::now());
    let old = queue.take_reconcile_job().unwrap();
    assert!(queue.finish_reconcile(&old, revisions(8), Err("offline".into())));
    assert!(queue.selection_error.is_some());
    assert!(queue.contains(&10));
    assert_eq!(queue.anchor, Some(identity(10, 100)));
    queue.cancel_manual();
    assert!(!queue.ready());
    assert!(queue.identity(10).is_none());
    assert!(queue.active().is_none());
    assert!(queue.ordered().is_empty());
    let intent = crate::gui::coordination::manual_actions::ManualIntents::default().begin();
    assert!(
        queue
            .begin_selection(intent, revisions(8), identity(11, 4), true, false)
            .is_none()
    );
    assert!(queue.pending.is_none());
    assert!(!queue.sync(revisions(8), 200, Instant::now()));
    assert!(queue.take_reconcile_job().is_none());
    assert!(queue.retry_selection(revisions(8), 200, Instant::now()));
    assert!(queue.take_reconcile_job().is_none());
    assert!(!queue.finish_reconcile(&old, revisions(8), Ok(vec![identity(10, 100)])));
    assert!(!queue.ready());
    queue.release_reconcile_worker(old.generation);
    let retry = queue.take_reconcile_job().unwrap();
    assert!(queue.finish_reconcile(&retry, revisions(8), Ok(vec![identity(10, 2)])));
    assert_eq!(queue.active(), Some(identity(10, 2)));
    assert!(queue.selection_error.is_none());
    queue.release_reconcile_worker(retry.generation);
    assert!(!queue.finish_reconcile(&old, revisions(8), Ok(vec![identity(10, 100)])));
    assert_eq!(queue.active(), Some(identity(10, 2)));
    assert!(
        queue
            .begin_selection(intent, revisions(8), identity(11, 4), true, false)
            .is_none()
    );
    let range = queue.take_job().unwrap();
    assert_eq!(range.anchor, Some(identity(10, 2)));
}

#[test]
fn manual_range_failure_restores_valid_old_selection() {
    let mut queue = queue(7);
    queue.select(identity(10, 2), false);
    let intent = crate::gui::coordination::manual_actions::ManualIntents::default().begin();
    assert!(
        queue
            .begin_selection(intent, revisions(7), identity(11, 4), true, false)
            .is_none()
    );
    let job = queue.take_job().unwrap();
    assert!(queue.finish_selection(&job, Some(&"offline".to_owned())));
    queue.cancel_manual();
    assert!(queue.ready());
    assert_eq!(queue.active(), Some(identity(10, 2)));
    queue.release_worker(job.generation);
}
#[test]
fn cancelling_replacement_does_not_validate_retained_positions() {
    let mut queue = queue(7);
    queue.select(identity(10, 100), false);
    queue.sync(revisions(8), 200, Instant::now());
    let old = queue.take_reconcile_job().unwrap();
    assert!(queue.finish_reconcile(&old, revisions(8), Err("offline".into())));
    let intent = crate::gui::coordination::manual_actions::ManualIntents::default().begin();
    let replacement = queue
        .begin_selection(intent, revisions(8), identity(11, 4), false, false)
        .unwrap();
    queue.cancel_manual();
    assert!(!queue.ready());
    assert!(queue.active().is_none());
    assert!(queue.ordered_ids().is_empty());
    assert!(queue.selection_error.is_some());
    assert!(!queue.current(replacement.generation, replacement.stamp));
    assert!(
        queue
            .begin_selection(intent, revisions(8), identity(12, 6), true, false)
            .is_none()
    );
    queue.release_reconcile_worker(old.generation);
    assert!(queue.retry_selection(revisions(8), 200, Instant::now()));
    let retry = queue.take_reconcile_job().unwrap();
    assert!(queue.finish_reconcile(&retry, revisions(8), Ok(vec![identity(10, 2)])));
    queue.release_reconcile_worker(retry.generation);
    assert_eq!(queue.active(), Some(identity(10, 2)));
}
