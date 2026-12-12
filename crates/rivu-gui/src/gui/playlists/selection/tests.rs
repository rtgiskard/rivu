#[test]
fn selection_releases_high_water_capacity_and_preserves_toggle_owners() {
    let mut selection = super::EntrySelection::default();
    for id in 0..4096 {
        selection.select(identity(id, id as usize), true);
    }
    selection.selected.reserve(4096);
    selection.select(identity(4096, 4096), true);
    assert!(selection.selected.capacity() >= 8192);
    selection.select(identity(9, 9), false);
    assert_eq!(selection.len(), 1);
    assert!(selection.selected.capacity() <= 64);
    selection.select(identity(9, 9), true);
    assert_eq!(selection.len(), 0);
    assert_eq!(selection.active, Some(identity(9, 9)));
    assert_eq!(selection.anchor, Some(identity(9, 9)));
    for id in 0..4096 {
        selection.select(identity(id, id as usize), true);
    }
    selection.reconcile(vec![identity(9, 9)]);
    assert_eq!(selection.len(), 1);
    assert!(selection.selected.capacity() <= 64);
    selection.clear();
    assert_eq!(selection.len(), 0);
    assert!(selection.selected.capacity() <= 64);
}

use super::{
    EntryIdentity, EntryNavigationEffect, EntryNavigationJob, EntryNavigationRange,
    EntryNavigationScope, EntryRangePages, EntrySelection, EntryTarget, PlaylistSelectionRequest,
    entry_identity,
};
use rivu_protocol::{
    model::{MAX_QUERY_ROWS, Page, PlaylistEntryRow},
    response::{QueryError, QueryResponse, QueryRevisions, ViewResponse},
};

#[gpui::test]
fn location_refresh_reports_foreign_chunk_and_preserves_selection(cx: &mut gpui::TestAppContext) {
    use super::super::content_menu_keyboard_tests::{fixture, select_source_entry};
    use rivu_protocol::model::PlaylistEntryLocationBatch;

    let (_dir, runtime, _save, app, _window) = fixture(cx);
    let entry = select_source_entry(&app, &runtime, cx);
    let owner = app.read_with(cx, |app, _| app.playlists.clone());
    let batch = |playlist_id| {
        ViewResponse::PlaylistEntryLocations(Some(PlaylistEntryLocationBatch {
            playlist_id,
            total: 50,
            rows: vec![identity(entry, 49)],
        }))
    };
    let expected = owner.update(cx, |owner, cx| {
        let scope = owner.playlist_navigation_scope().unwrap();
        let selection = owner.browser.playlist_selection_mut();
        let original = selection.active.unwrap();
        let stale = selection.generation;
        selection.invalidate();
        let current = selection.generation;
        let expected = owner.i18n.text("gl-playlist-selection-response").to_owned();
        let foreign = super::merge_entry_locations(1, None, batch(2), &owner.i18n);
        owner.finish_entry_reconcile(scope, stale, foreign, cx);
        assert!(owner.browser.playlists().track_selection.error.is_none());

        let partial = super::merge_entry_locations(1, None, batch(1), &owner.i18n).unwrap();
        let foreign = super::merge_entry_locations(1, partial, batch(2), &owner.i18n);
        owner.finish_entry_reconcile(scope, current, foreign, cx);
        let selection = &owner.browser.playlists().track_selection;
        assert_eq!(selection.active, Some(original));
        assert!(selection.contains(entry));
        assert_eq!(selection.error.as_deref(), Some(expected.as_str()));
        expected
    });
    app.read_with(cx, |app, _| {
        assert_eq!(app.error.as_deref(), Some(expected.as_str()))
    });
    owner.update(cx, |owner, cx| {
        let scope = owner.playlist_navigation_scope().unwrap();
        let selection = owner.browser.playlist_selection_mut();
        selection.invalidate();
        let current = selection.generation;
        let ids = (0..=MAX_QUERY_ROWS as i64).collect::<Vec<_>>();
        let collect = |first, second| {
            let mut replies = [first, second].into_iter();
            futures::executor::block_on(super::collect_entry_locations(
                &ids,
                1,
                &owner.i18n,
                async |_| Ok(replies.next().unwrap()),
            ))
        };
        let empty = || ViewResponse::PlaylistEntryLocations(None);
        assert_eq!(
            collect(empty(), batch(1)).unwrap().unwrap().rows,
            [identity(entry, 49)]
        );
        assert!(collect(empty(), batch(2)).is_err());
        let all_empty = collect(empty(), empty());
        let missing = collect(batch(1), empty());
        owner.finish_entry_reconcile(scope, current, missing, cx);
        assert!(owner.browser.playlists().track_selection.contains(entry));
        owner.browser.playlist_selection_mut().invalidate();
        let generation = owner.browser.playlists().track_selection.generation;
        owner.finish_entry_reconcile(scope, generation, all_empty, cx);
        assert_eq!(owner.browser.playlists().selected_entry(), None);
        assert!(!owner.browser.playlists().track_selection.contains(entry));
    });
}

#[test]
fn repeated_tracks_remain_independent_ordered_occurrences() {
    let mut selection = EntrySelection::default();
    let first = EntryIdentity {
        id: 91,
        track_id: 7,
        position: 0,
        offset: 0,
    };
    let second = EntryIdentity {
        id: 12,
        track_id: 7,
        position: 1,
        offset: 1,
    };
    let third = EntryIdentity {
        id: 53,
        track_id: 3,
        position: 2,
        offset: 2,
    };
    selection.select(third, false);
    selection.select(first, true);
    selection.select(second, true);
    assert_eq!(selection.ordered_ids(), [91, 12, 53]);
    assert_eq!(
        selection
            .ordered()
            .iter()
            .map(|row| row.track_id)
            .collect::<Vec<_>>(),
        [7, 7, 3]
    );

    selection.select(first, true);
    assert!(!selection.contains(first.id));
    assert!(selection.contains(second.id));
    assert_eq!(selection.ordered_ids(), [12, 53]);

    selection.reconcile(vec![third, second]);
    assert_eq!(selection.ordered_ids(), [12, 53]);
}

fn navigate(
    selection: &mut EntrySelection,
    scope: EntryNavigationScope,
    total: usize,
    down: bool,
    shift: bool,
    multi: bool,
) -> bool {
    let Some(prepared) = selection.prepare_request(
        scope,
        total,
        PlaylistSelectionRequest::Navigate { down, shift, multi },
        None,
    ) else {
        return false;
    };
    let EntryTarget::Offset(offset) = prepared.target else {
        panic!("navigation prepares an offset")
    };
    let mut intents = crate::gui::coordination::manual_actions::ManualIntents::default();
    // Match the root boundary: freeze intent before cancellation, then dispatch.
    selection.cancel_manual();
    selection.begin_navigation(
        intents.begin(),
        prepared.scope,
        offset,
        prepared.shift,
        prepared.multi,
        prepared.all,
    );
    true
}

#[test]
fn navigation_after_ready_or_range_uses_desired_row_before_root_cancellation() {
    let scope = navigation_scope();
    for shift in [false, true] {
        let mut selection = EntrySelection::default();
        selection.select(identity(0, 0), false);
        assert!(navigate(&mut selection, scope, 20, true, shift, false));
        let first = selection.take_navigation().unwrap();
        assert!(matches!(
            selection.finish_navigation(
                false,
                "unexpected",
                first,
                Some(scope),
                navigation_response(first, 20)
            ),
            EntryNavigationEffect::Selected { .. }
        ));
        // Ready is not committed yet; Shift also has range work outstanding.
        assert_eq!(selection.active, Some(identity(0, 0)));
        assert!(selection.navigation.is_none());
        assert!(navigate(&mut selection, scope, 20, true, shift, true));
        let latest = selection.take_navigation().unwrap();
        assert_eq!(latest.offset, 2);
        assert_eq!(latest.shift, shift);
        assert!(latest.multi);
        assert_eq!(selection.anchor, Some(identity(0, 0)));
        assert_eq!(selection.len(), 1);
    }
}

#[test]
fn edges_and_select_all_supersede_pending_range_without_releasing_worker() {
    use crate::gui::coordination::manual_actions::ManualIntents;
    let scope = navigation_scope();
    for (request, expected, all) in [
        (PlaylistSelectionRequest::Edge { last: true }, 19, false),
        (PlaylistSelectionRequest::Edge { last: false }, 0, false),
        (PlaylistSelectionRequest::All, 0, true),
    ] {
        let mut intents = ManualIntents::default();
        let mut selection = EntrySelection::default();
        selection.select(identity(3, 3), false);
        let old = intents.begin();
        assert!(
            selection
                .begin_selection(old, scope, identity(8, 8), true, false)
                .is_none()
        );
        let running = selection.take_range().unwrap();
        let prepared = selection.prepare_request(scope, 20, request, None).unwrap();
        let EntryTarget::Offset(offset) = prepared.target else {
            panic!("edges and select-all prepare an offset")
        };
        assert_eq!(offset, expected);
        assert_eq!(prepared.all, all);
        selection.cancel_manual();
        let latest = intents.begin();
        selection.begin_navigation(
            latest,
            prepared.scope,
            offset,
            prepared.shift,
            prepared.multi,
            prepared.all,
        );
        assert!(selection.take_navigation().is_none());
        assert!(!selection.finish_read(old, running.commit.generation));
        assert_eq!(selection.anchor, Some(identity(3, 3)));
        selection.release_range_worker(running.commit.generation);
        let job = selection.take_navigation().unwrap();
        assert_eq!(job.offset, expected);
        assert_eq!(job.all, all);
        assert!(selection.take_navigation().is_none());
    }
}

#[test]
fn navigation_boundary_does_not_cancel_the_current_prepared_target() {
    let scope = navigation_scope();
    let mut selection = EntrySelection::default();
    selection.select(identity(18, 18), false);
    assert!(navigate(&mut selection, scope, 20, true, true, false));
    let running = selection.take_navigation().unwrap();
    assert!(!navigate(&mut selection, scope, 20, true, false, false));
    assert_eq!(selection.navigation_in_flight, Some(running));
    assert_eq!(selection.navigation, Some(running));
    assert_eq!(selection.anchor, Some(identity(18, 18)));
}

#[test]
fn superseded_range_cannot_finish_latest_selection_or_release_its_gate() {
    let mut selection = EntrySelection::default();
    let mut intents = crate::gui::coordination::manual_actions::ManualIntents::default();
    let scope = navigation_scope();
    selection.select(identity(1, 0), false);
    let old = intents.begin();
    assert!(
        selection
            .begin_selection(old, scope, identity(2, 1), true, false)
            .is_none()
    );
    let running = selection.take_range().unwrap();
    selection.cancel();
    let latest = intents.begin();
    selection.begin_navigation(latest, scope, 2, false, false, false);
    assert!(selection.take_navigation().is_none());
    assert!(!selection.finish_read(old, running.commit.generation));
    assert!(selection.busy);
    assert!(selection.contains(1));
    assert_eq!(selection.intent, Some(latest));
    selection.release_range_worker(running.commit.generation);
    assert_eq!(selection.take_navigation().unwrap().offset, 2);
}

#[test]
fn navigation_timeout_stops_loading_but_holds_gate_until_final_completion() {
    let mut selection = EntrySelection::default();
    let scope = navigation_scope();
    assert!(navigate(&mut selection, scope, 10, true, false, false));
    let running = selection.take_navigation().unwrap();
    assert!(selection.timeout(running.generation, "timeout".into()));
    assert!(!selection.busy);
    assert!(selection.error.is_some());
    assert_eq!(selection.navigation_in_flight, Some(running));
    selection.select(identity(1, 0), false);
    assert!(navigate(&mut selection, scope, 10, true, false, false));
    let latest = selection.navigation.unwrap();
    assert!(!selection.timeout(running.generation, "obsolete timeout".into()));
    assert!(selection.take_navigation().is_none());
    assert_eq!(
        selection.finish_navigation(
            false,
            "unexpected",
            running,
            Some(scope),
            QueryResponse {
                revisions: scope.revisions(),
                result: Err(QueryError::Message("timeout".into())),
            },
        ),
        EntryNavigationEffect::None
    );
    assert!(selection.busy);
    assert!(selection.error.is_none());
    assert_eq!(selection.take_navigation(), Some(latest));
}

#[test]
fn range_timeout_preserves_selection_and_blocks_latest_until_retirement() {
    let mut selection = EntrySelection::default();
    let mut intents = crate::gui::coordination::manual_actions::ManualIntents::default();
    let scope = navigation_scope();
    selection.select(identity(1, 0), false);
    let intent = intents.begin();
    assert!(
        selection
            .begin_selection(intent, scope, identity(2, 1), true, false)
            .is_none()
    );
    let running = selection.take_range().unwrap();
    let generation = running.commit.generation;
    assert!(selection.timeout(generation, "timeout".into()));
    assert!(!selection.busy);
    assert!(selection.contains(1));
    assert!(selection.error.is_some());
    assert_eq!(selection.range_in_flight, Some(generation));
    selection.begin_navigation(intents.begin(), scope, 3, false, false, false);
    assert!(!selection.timeout(generation, "obsolete".into()));
    assert!(!selection.finish_read(intent, generation));
    assert!(selection.take_navigation().is_none());
    selection.release_range_worker(generation);
    assert!(selection.busy);
    assert!(selection.error.is_none());
    assert_eq!(selection.take_navigation().unwrap().offset, 3);
}

#[test]
fn refresh_timeout_retains_gate_and_coalesces_replacement_refresh() {
    let mut selection = EntrySelection::default();
    selection.select(identity(1, 0), false);
    selection.request_refresh();
    let (_, generation, _) = selection.prepare_refresh().unwrap();
    assert!(selection.timeout(generation, "timeout".into()));
    assert!(!selection.busy);
    assert!(selection.refresh_in_flight);
    assert!(selection.error.is_some());
    selection.request_refresh();
    selection.request_refresh();
    assert!(!selection.timeout(generation, "obsolete".into()));
    assert!(selection.prepare_refresh().is_none());
    assert!(selection.retire_refresh());
    let (_, latest, _) = selection.prepare_refresh().unwrap();
    assert_ne!(generation, latest);
    assert!(selection.refresh_in_flight);
    assert!(selection.prepare_refresh().is_none());
}

fn identity(id: i64, position: usize) -> EntryIdentity {
    EntryIdentity {
        id,
        track_id: id + 100,
        position,
        offset: position,
    }
}
#[test]
fn entry_projection_changes_queue_one_refresh_without_releasing_the_running_worker() {
    let mut selection = EntrySelection::default();
    let mut first = identity(1, 0);
    first.track_id = 100;
    let mut duplicate = identity(2, 1);
    duplicate.track_id = 100;
    selection.select(first, false);
    selection.select(duplicate, true);
    let revisions = QueryRevisions::default();
    assert!(selection.sync_projection(5, None, revisions));
    let (ids, old_generation, ticket) = selection.prepare_refresh().unwrap();
    assert_eq!(ids.len(), 2);
    for query in ["first", "second", "latest"] {
        assert!(selection.sync_projection(5, Some(query.into()), revisions));
        assert!(selection.prepare_refresh().is_none());
        assert!(selection.refresh_in_flight);
        assert!(!selection.current(old_generation));
    }
    assert!(!ticket.is_current());
    assert!(selection.retire_refresh());
    let (ids, generation, _) = selection.prepare_refresh().unwrap();
    assert_eq!(ids.len(), 2);
    assert_ne!(generation, old_generation);
    assert!(!selection.retire_refresh());
    assert!(selection.prepare_refresh().is_none());
    selection.request_refresh();
    selection.clear();
    assert!(selection.prepare_refresh().is_none());
}

fn page(offset: usize, count: usize, total: usize) -> Page<PlaylistEntryRow> {
    Page {
        total,
        rows: (offset..offset + count)
            .map(|position| {
                super::test_rows::entry(position as i64, position as i64 + 100, position)
            })
            .collect(),
    }
}
fn navigation_scope() -> EntryNavigationScope {
    EntryNavigationScope {
        playlist_id: 9,
        revision: 12,
        metadata: 6,
        bitrate: 0,
    }
}
fn navigation_response(job: EntryNavigationJob, total: usize) -> QueryResponse {
    QueryResponse {
        revisions: job.scope.revisions(),
        result: Ok(ViewResponse::PlaylistEntries(page(job.offset, 1, total))),
    }
}
fn navigation_error(message: &str) -> QueryResponse {
    QueryResponse {
        revisions: QueryRevisions::default(),
        result: Err(QueryError::Message(message.into())),
    }
}

#[test]
fn bitrate_navigation_retries_latest_payload_without_losing_selection() {
    let scope = navigation_scope();
    let current = EntryNavigationScope {
        bitrate: 1,
        ..scope
    };
    let mut selection = EntrySelection::default();
    selection.select(identity(0, 0), false);
    assert!(navigate(&mut selection, scope, 20, true, false, false));
    let old = selection.take_navigation().unwrap();
    assert!(selection.take_navigation().is_none());
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            old,
            Some(current),
            navigation_response(old, 20),
        ),
        EntryNavigationEffect::None,
    );
    assert_eq!(selection.active, Some(identity(0, 0)));
    assert!(selection.contains(0));
    let retry = selection.take_navigation().unwrap();
    assert_eq!(retry.scope, current);
    assert!(selection.take_navigation().is_none());
    assert!(matches!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            retry,
            Some(current),
            navigation_response(retry, 20),
        ),
        EntryNavigationEffect::Selected { target, .. } if target == identity(1, 1)
    ));
}

#[test]
fn filtered_range_keeps_original_positions_and_matching_offsets() {
    let mut result = page(0, 3, 3);
    for (row, position) in result.rows.iter_mut().zip([4, 40, 400]) {
        row.position = position;
    }
    let mut range = EntryRangePages::new(0, 3);
    assert!(range.accept(result));
    assert_eq!(
        range
            .identities
            .iter()
            .map(|row| (row.position, row.offset))
            .collect::<Vec<_>>(),
        [(4, 0), (40, 1), (400, 2)]
    );
}

#[test]
fn shift_navigation_rejects_a_row_at_an_unrequested_offset() {
    let scope = navigation_scope();
    let mut selection = EntrySelection::default();
    let anchor = identity(4, 4);
    selection.select(anchor, false);
    assert!(navigate(&mut selection, scope, 10, true, true, false));
    let job = selection.take_navigation().unwrap();
    let mut response = navigation_response(job, 10);
    let Ok(ViewResponse::PlaylistEntries(page)) = &mut response.result else {
        unreachable!()
    };
    page.rows[0].offset = 8;
    assert!(matches!(
        selection.finish_navigation(false, "unexpected", job, Some(scope), response),
        EntryNavigationEffect::Failed(_)
    ));
    assert_eq!(selection.active, Some(anchor));
    assert!(selection.contains(anchor.id));
    assert_eq!(selection.len(), 1);
    assert!(selection.ordered_ids().is_empty());
}

#[test]
fn filtered_navigation_advances_by_matching_offset_not_occurrence_position() {
    let scope = navigation_scope();
    let mut owner = super::super::model::PlaylistBrowser::default();
    owner.prepare_entries(scope.playlist_id, std::time::Instant::now());
    owner.search_entries(Some("needle".into()));
    let query = owner.entries().query.is_some();
    let selection = &mut owner.track_selection;
    selection.select(
        EntryIdentity {
            id: 5,
            track_id: 105,
            position: 400,
            offset: 1,
        },
        false,
    );
    assert!(navigate(selection, scope, 3, true, false, false));
    let job = selection.take_navigation().unwrap();
    assert_eq!(job.offset, 2);
    let mut response = navigation_response(job, 3);
    let target = match &mut response.result {
        Ok(ViewResponse::PlaylistEntries(page)) => {
            page.rows[0].position = 900;
            entry_identity(&page.rows[0])
        }
        _ => unreachable!(),
    };
    assert_eq!(
        selection.finish_navigation(query, "unexpected", job, Some(scope), response,),
        EntryNavigationEffect::Selected {
            target,
            range: None
        }
    );
    selection.select(target, false);
    assert_eq!(selection.active.unwrap().position, 900);
    assert_eq!(selection.active.unwrap().offset, 2);
    assert_eq!(selection.ordered_ids(), vec![target.id]);
    assert!(selection.ready());
}

#[test]
fn metadata_only_navigation_change_retries_without_losing_selection_or_readiness() {
    use crate::gui::coordination::manual_actions::ManualIntents;
    let scope = navigation_scope();
    let changed = EntryNavigationScope {
        metadata: scope.metadata + 1,
        ..scope
    };
    for (shift, multi) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut selection = EntrySelection::default();
        let mut intents = ManualIntents::default();
        selection.select(identity(9, 9), false);
        selection.select(identity(0, 0), true);
        assert!(navigate(&mut selection, scope, 20, true, shift, multi));
        let intent = intents.begin();
        selection.intent = Some(intent);
        let stale = selection.take_navigation().unwrap();
        assert_eq!(
            selection.finish_navigation(
                false,
                "Unexpected playlist navigation response",
                stale,
                Some(changed),
                navigation_response(stale, 20)
            ),
            EntryNavigationEffect::None
        );
        assert_eq!(selection.intent, Some(intent));
        assert!(intents.current(intent));
        assert!(selection.current(stale.generation));
        assert_eq!(selection.active, Some(identity(0, 0)));
        assert_eq!(selection.anchor, Some(identity(0, 0)));
        assert!(selection.contains(0) && selection.contains(9));
        assert!(selection.busy);
        assert!(selection.error.is_none());
        let retry = selection.take_navigation().unwrap();
        assert_eq!(
            retry,
            EntryNavigationJob {
                scope: changed,
                ..stale
            }
        );
        assert!(selection.take_navigation().is_none());
        let target = identity(1, 1);
        assert_eq!(
            selection.finish_navigation(
                false,
                "Unexpected playlist navigation response",
                retry,
                Some(changed),
                navigation_response(retry, 20)
            ),
            EntryNavigationEffect::Selected {
                target,
                range: shift.then_some(EntryNavigationRange {
                    start: 0,
                    end: 2,
                    anchor: identity(0, 0),
                    additive: multi,
                }),
            }
        );
        if shift {
            assert!(selection.complete_range(
                retry.generation,
                Some(identity(0, 0)),
                target,
                vec![identity(0, 0), target],
                multi,
            ));
        } else {
            selection.select(target, multi);
        }
        assert_eq!(
            selection.ordered_ids(),
            match (shift, multi) {
                (false, false) => vec![1],
                (true, false) => vec![0, 1],
                (_, true) => vec![0, 1, 9],
            }
        );
        assert_eq!(selection.active, Some(target));
        assert!(selection.ready());
        assert!(navigate(&mut selection, changed, 20, true, false, false));
        assert_eq!(selection.take_navigation().unwrap().offset, 2);
    }
}

#[test]
fn metadata_only_change_preserves_newer_navigation_target_intent_and_worker_gate() {
    use crate::gui::coordination::manual_actions::ManualIntents;
    let scope = navigation_scope();
    let changed = EntryNavigationScope {
        metadata: scope.metadata + 1,
        ..scope
    };
    let mut selection = EntrySelection::default();
    let mut intents = ManualIntents::default();
    selection.select(identity(0, 0), false);
    assert!(navigate(&mut selection, scope, 20, true, false, false));
    selection.intent = Some(intents.begin());
    let stale = selection.take_navigation().unwrap();
    assert!(navigate(&mut selection, changed, 20, true, true, true));
    let intent = intents.begin();
    selection.intent = Some(intent);
    let generation = selection.generation;
    assert_eq!(selection.navigation_in_flight, Some(stale));
    assert!(selection.take_navigation().is_none());
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            stale,
            Some(changed),
            navigation_error("obsolete worker")
        ),
        EntryNavigationEffect::None
    );
    assert_eq!(selection.intent, Some(intent));
    assert!(intents.current(intent));
    assert!(selection.current(generation));
    assert!(selection.error.is_none());
    let latest = selection.take_navigation().unwrap();
    assert_eq!(latest.scope, changed);
    assert_eq!(latest.offset, 2);
    assert!(latest.shift && latest.multi);
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            latest,
            Some(changed),
            navigation_response(latest, 20)
        ),
        EntryNavigationEffect::Selected {
            target: identity(2, 2),
            range: Some(EntryNavigationRange {
                start: 0,
                end: 3,
                anchor: identity(0, 0),
                additive: true,
            }),
        }
    );
}

#[test]
fn navigation_burst_dispatches_only_first_and_latest_target() {
    let scope = navigation_scope();
    let mut selection = EntrySelection::default();
    selection.select(identity(0, 0), false);
    assert!(navigate(&mut selection, scope, 1_000, true, false, false));
    let first = selection.take_navigation().unwrap();
    assert_eq!(first.offset, 1);
    for _ in 0..254 {
        assert!(navigate(&mut selection, scope, 1_000, true, false, false));
        assert!(selection.take_navigation().is_none());
    }
    assert_eq!(selection.active, Some(identity(0, 0)));
    assert_eq!(selection.anchor, Some(identity(0, 0)));
    assert_eq!(selection.len(), 1);
    assert!(selection.ordered_ids().is_empty());
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            first,
            Some(scope),
            navigation_response(first, 1_000)
        ),
        EntryNavigationEffect::None
    );
    assert_eq!(selection.active, Some(identity(0, 0)));
    assert!(selection.error.is_none());
    let latest = selection.take_navigation().unwrap();
    assert_eq!(latest.offset, 255);
    assert!(selection.take_navigation().is_none());
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            latest,
            Some(scope),
            navigation_response(latest, 1_000)
        ),
        EntryNavigationEffect::Selected {
            target: identity(255, 255),
            range: None,
        }
    );
    assert_eq!(selection.active, Some(identity(0, 0)));
    assert_eq!(selection.anchor, Some(identity(0, 0)));
    assert!(selection.contains(0));
    assert!(!selection.contains(255));
    selection.cancel();
    assert_eq!(selection.ordered_ids(), vec![0]);
    selection.select(identity(255, 255), false);
    assert!(selection.ready());
    assert_eq!(selection.ordered_ids(), vec![255]);
    assert!(selection.take_navigation().is_none());
}

#[test]
fn navigation_boundaries_do_not_dispatch_duplicate_queries() {
    let scope = navigation_scope();
    let mut selection = EntrySelection::default();
    assert!(!navigate(&mut selection, scope, 0, true, false, false));
    assert!(selection.take_navigation().is_none());
    assert!(navigate(&mut selection, scope, 3, true, false, false));
    let first = selection.take_navigation().unwrap();
    assert_eq!(first.offset, 0);
    selection.finish_navigation(
        false,
        "Unexpected playlist navigation response",
        first,
        Some(scope),
        navigation_response(first, 3),
    );
    selection.select(identity(0, 0), false);
    let generation = selection.generation;
    for _ in 0..100 {
        assert!(!navigate(&mut selection, scope, 3, false, true, true));
        assert!(selection.take_navigation().is_none());
    }
    assert_eq!(selection.generation, generation);
    assert_eq!(selection.ordered_ids(), vec![0]);
    assert!(navigate(&mut selection, scope, 3, true, false, false));
    let first = selection.take_navigation().unwrap();
    assert!(navigate(&mut selection, scope, 3, true, false, false));
    for _ in 0..100 {
        assert!(!navigate(&mut selection, scope, 3, true, true, true));
        assert!(selection.take_navigation().is_none());
    }
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            first,
            Some(scope),
            navigation_response(first, 3)
        ),
        EntryNavigationEffect::None
    );
    let last = selection.take_navigation().unwrap();
    assert_eq!(last.offset, 2);
    for _ in 0..100 {
        assert!(!navigate(&mut selection, scope, 3, true, false, false));
        assert!(selection.take_navigation().is_none());
    }
    selection.finish_navigation(
        false,
        "Unexpected playlist navigation response",
        last,
        Some(scope),
        navigation_response(last, 3),
    );
    selection.select(identity(2, 2), false);
    assert_eq!(selection.ordered_ids(), vec![2]);
    assert!(!navigate(&mut selection, scope, 3, true, false, false));
    assert!(selection.take_navigation().is_none());
    selection.clear();
    assert!(navigate(&mut selection, scope, 3, false, false, false));
    assert_eq!(selection.take_navigation().unwrap().offset, 2);
}

#[test]
fn navigation_uses_latest_modifiers_and_preserves_shift_anchor_and_additive_selection() {
    let scope = navigation_scope();
    for (shift, multi) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut selection = EntrySelection::default();
        selection.select(identity(9, 9), false);
        selection.select(identity(2, 2), true);
        assert!(navigate(&mut selection, scope, 20, true, !shift, !multi));
        let first = selection.take_navigation().unwrap();
        assert!(navigate(&mut selection, scope, 20, true, shift, multi));
        assert_eq!(
            selection.finish_navigation(
                false,
                "Unexpected playlist navigation response",
                first,
                Some(scope),
                navigation_error("superseded")
            ),
            EntryNavigationEffect::None
        );
        assert!(selection.error.is_none());
        let latest = selection.take_navigation().unwrap();
        let effect = selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            latest,
            Some(scope),
            navigation_response(latest, 20),
        );
        let target = identity(4, 4);
        if shift {
            let range = EntryNavigationRange {
                start: 2,
                end: 5,
                anchor: identity(2, 2),
                additive: multi,
            };
            assert_eq!(
                effect,
                EntryNavigationEffect::Selected {
                    target,
                    range: Some(range),
                }
            );
            assert_eq!(selection.active, Some(identity(2, 2)));
            assert_eq!(selection.len(), 2);
            assert!(selection.busy);
            assert!(selection.complete_range(
                selection.generation,
                Some(identity(2, 2)),
                target,
                vec![identity(2, 2), identity(3, 3), target],
                multi,
            ));
            assert_eq!(
                selection.ordered_ids(),
                if multi {
                    vec![2, 3, 4, 9]
                } else {
                    vec![2, 3, 4]
                }
            );
            assert_eq!(selection.anchor, Some(identity(2, 2)));
        } else {
            assert_eq!(
                effect,
                EntryNavigationEffect::Selected {
                    target,
                    range: None
                }
            );
            assert_eq!(selection.active, Some(identity(2, 2)));
            selection.select(target, false);
            assert_eq!(selection.ordered_ids(), vec![4]);
            assert_eq!(selection.anchor, Some(target));
        }
        assert_eq!(selection.active, Some(target));
        assert!(selection.ready());
        assert!(selection.take_navigation().is_none());
    }
}

#[test]
fn cancelled_navigation_releases_worker_without_replacing_newer_selection() {
    let scope = navigation_scope();
    let mut selection = EntrySelection::default();
    selection.select(identity(0, 0), false);
    assert!(navigate(&mut selection, scope, 10, true, false, false));
    let old = selection.take_navigation().unwrap();
    selection.cancel();
    assert!(navigate(&mut selection, scope, 10, true, true, true));
    let generation = selection.generation;
    assert!(selection.take_navigation().is_none());
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            old,
            Some(scope),
            navigation_response(old, 10)
        ),
        EntryNavigationEffect::None
    );
    assert!(selection.current(generation));
    assert_eq!(selection.active, Some(identity(0, 0)));
    let next = selection.take_navigation().unwrap();
    assert!(next.shift && next.multi);
    assert_eq!(next.offset, 1);
}

#[test]
fn owner_filter_change_discards_late_navigation_and_releases_worker() {
    let scope = navigation_scope();
    for failed in [false, true] {
        let mut owner = super::super::model::PlaylistBrowser::default();
        owner.prepare_entries(scope.playlist_id, std::time::Instant::now());
        owner.track_selection.select(identity(0, 0), false);
        assert!(navigate(
            &mut owner.track_selection,
            scope,
            10,
            true,
            false,
            false
        ));
        let old = owner.track_selection.take_navigation().unwrap();
        owner.search_entries(Some("needle".into()));
        assert!(owner.track_selection.active.is_none());
        assert!(owner.track_selection.ordered_ids().is_empty());
        assert!(owner.track_selection.take_navigation().is_none());
        let response = if failed {
            navigation_error("late pre-filter failure")
        } else {
            navigation_response(old, 10)
        };
        let query = owner.entries().query.is_some();
        assert_eq!(
            owner.track_selection.finish_navigation(
                query,
                "unexpected",
                old,
                Some(scope),
                response
            ),
            EntryNavigationEffect::None
        );
        assert!(owner.track_selection.active.is_none());
        assert!(owner.track_selection.ordered_ids().is_empty());
        assert!(owner.track_selection.error.is_none());
        assert!(owner.track_selection.ready());
        assert!(navigate(
            &mut owner.track_selection,
            scope,
            3,
            true,
            false,
            false
        ));
        let latest = owner.track_selection.take_navigation().unwrap();
        assert_eq!(latest.offset, 0);
        let query = owner.entries().query.is_some();
        assert!(matches!(
            owner.track_selection.finish_navigation(
                query,
                "unexpected",
                latest,
                Some(scope),
                navigation_response(latest, 3),
            ),
            EntryNavigationEffect::Selected { target, range: None } if target.offset == 0
        ));
    }
}

#[test]
fn range_and_navigation_share_one_worker_even_after_cancellation() {
    use super::{EntryCommit, EntryRangeRequest};
    use crate::gui::coordination::manual_actions::ManualIntents;
    let scope = navigation_scope();
    let mut intents = ManualIntents::default();
    let mut selection = EntrySelection::default();
    selection.select(identity(0, 0), false);
    assert!(navigate(&mut selection, scope, 10, true, false, false));
    let old = selection.take_navigation().unwrap();
    selection.cancel();
    let intent = intents.begin();
    let generation = selection.generation;
    selection.range_request = Some(EntryRangeRequest {
        intent,
        start: 0,
        end: 5,
        commit: EntryCommit {
            scope,
            generation,
            target: identity(4, 4),
            anchor: Some(identity(0, 0)),
            rows: None,
            multi: false,
            scroll: true,
        },
    });
    assert!(selection.take_range().is_none());
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            old,
            Some(scope),
            navigation_response(old, 10)
        ),
        EntryNavigationEffect::None
    );
    let range = selection.take_range().unwrap();
    assert_eq!(range.commit.target, identity(4, 4));
    selection.cancel();
    assert!(navigate(&mut selection, scope, 10, true, false, false));
    assert!(selection.take_navigation().is_none());
    assert_eq!(selection.active, Some(identity(0, 0)));
    selection.release_range_worker(generation);
    assert!(selection.take_navigation().is_some());
    assert_eq!(selection.anchor, Some(identity(0, 0)));
}

#[test]
fn select_all_navigation_establishes_first_occurrence_before_atomic_range_publication() {
    let scope = navigation_scope();
    let mut selection = EntrySelection::default();
    let mut intents = crate::gui::coordination::manual_actions::ManualIntents::default();
    assert!(!selection.can_select_all(0));
    assert!(selection.can_select_all(5));
    selection.begin_navigation(intents.begin(), scope, 0, false, false, true);
    assert!(selection.can_select_all(5));
    let job = selection.take_navigation().unwrap();
    assert_eq!(job.offset, 0);
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            job,
            Some(scope),
            navigation_response(job, 5)
        ),
        EntryNavigationEffect::Selected {
            target: identity(0, 0),
            range: Some(EntryNavigationRange {
                start: 0,
                end: 5,
                anchor: identity(0, 0),
                additive: false,
            }),
        }
    );
    assert_eq!(selection.len(), 0);
    assert!(selection.busy);
    assert!(selection.complete_range(
        selection.generation,
        Some(identity(0, 0)),
        identity(0, 0),
        (0..5).map(|index| identity(index as i64, index)).collect(),
        false,
    ));
    assert_eq!(selection.ordered_ids(), vec![0, 1, 2, 3, 4]);
    assert_eq!(selection.active, Some(identity(0, 0)));
    assert_eq!(selection.anchor, Some(identity(0, 0)));
    assert!(selection.ready());
}

#[test]
fn cancel_switch_back_and_revision_changes_keep_physical_navigation_gate_until_completion() {
    for transition in 0..5 {
        let mut scope = navigation_scope();
        let mut selection = EntrySelection::default();
        selection.select(identity(0, 0), false);
        assert!(navigate(&mut selection, scope, 10, true, false, false));
        let old = selection.take_navigation().unwrap();
        assert!(navigate(&mut selection, scope, 10, true, false, false));
        let base = match transition {
            0 => {
                selection.cancel();
                selection.select(identity(4, 4), false);
                identity(4, 4)
            }
            1 => {
                selection.clear();
                let other = EntryNavigationScope {
                    playlist_id: 10,
                    ..scope
                };
                assert!(navigate(&mut selection, other, 10, true, false, false));
                assert!(selection.take_navigation().is_none());
                selection.clear();
                selection.select(identity(4, 4), false);
                identity(4, 4)
            }
            2..=3 => {
                selection.invalidate();
                assert!(selection.busy);
                match transition {
                    2 => scope.revision += 1,
                    _ => scope.metadata += 1,
                }
                selection.reconcile(vec![identity(0, 3)]);
                identity(0, 3)
            }
            _ => {
                selection.clear();
                scope.playlist_id = 10;
                selection.select(identity(4, 4), false);
                identity(4, 4)
            }
        };
        assert!(selection.navigation.is_none());
        assert_eq!(selection.navigation_in_flight, Some(old));
        assert!(navigate(&mut selection, scope, 10, true, false, false));
        assert!(selection.take_navigation().is_none());
        assert_eq!(
            selection.finish_navigation(
                false,
                "Unexpected playlist navigation response",
                old,
                Some(scope),
                navigation_error("old worker")
            ),
            EntryNavigationEffect::None
        );
        assert!(selection.error.is_none());
        assert_eq!(selection.active, Some(base));
        let latest = selection.take_navigation().unwrap();
        assert_eq!(latest.scope, scope);
        assert_eq!(latest.offset, base.position + 1);
        assert!(selection.take_navigation().is_none());
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            latest,
            Some(scope),
            navigation_response(latest, 10),
        );
        selection.select(
            identity((base.position + 1) as i64, base.position + 1),
            false,
        );
        assert_eq!(selection.ordered_ids(), vec![(base.position + 1) as i64]);
        assert!(selection.ready());
        assert!(selection.navigation_in_flight.is_none());
    }
}

#[test]
fn changed_navigation_scope_discards_error_and_invalidates_latest_intent() {
    let scope = navigation_scope();
    let mut selection = EntrySelection::default();
    selection.select(identity(0, 0), false);
    assert!(navigate(&mut selection, scope, 10, true, false, false));
    let job = selection.take_navigation().unwrap();
    let changed = EntryNavigationScope {
        revision: scope.revision + 1,
        ..scope
    };
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            job,
            Some(changed),
            navigation_error("stale")
        ),
        EntryNavigationEffect::None
    );
    assert!(selection.navigation.is_none());
    assert!(selection.take_navigation().is_none());
    assert!(selection.error.is_none());
    assert_eq!(selection.active, Some(identity(0, 0)));
    assert!(selection.busy);
    selection.reconcile(vec![identity(0, 2)]);
    assert_eq!(selection.ordered_ids(), vec![0]);
}

#[test]
fn repeated_navigation_failures_require_explicit_retry_and_preserve_unselected_anchor() {
    let scope = navigation_scope();
    let mut selection = EntrySelection::default();
    selection.select(identity(7, 18), false);
    selection.select(identity(8, 19), true);
    selection.select(identity(8, 19), true);
    for scoped in [false, true, false] {
        assert!(navigate(&mut selection, scope, 30, true, false, false));
        let job = selection.take_navigation().unwrap();
        let mut response = if scoped {
            navigation_response(job, 30)
        } else {
            navigation_error("unavailable")
        };
        response.result = Err(QueryError::Message("unavailable".into()));
        assert_eq!(
            selection.finish_navigation(
                false,
                "Unexpected playlist navigation response",
                job,
                Some(scope),
                response
            ),
            EntryNavigationEffect::Failed("unavailable".into())
        );
        assert!(!selection.busy);
        assert!(!selection.ready());
        assert!(selection.navigation.is_none());
        assert!(selection.navigation_in_flight.is_none());
        assert_eq!(selection.active, Some(identity(8, 19)));
        assert_eq!(selection.anchor, Some(identity(8, 19)));
        assert!(selection.contains(7));
        assert!(!selection.contains(8));
        assert!(selection.ordered_ids().is_empty());
        for _ in 0..100 {
            assert!(!navigate(&mut selection, scope, 30, true, false, false));
            assert!(selection.take_navigation().is_none());
        }
        let mut ids = selection.ids();
        ids.sort_unstable();
        assert_eq!(ids, vec![7, 8]);
        selection.invalidate();
        assert_eq!(selection.active, Some(identity(8, 19)));
        selection.reconcile(vec![identity(7, 18), identity(8, 19)]);
        assert!(selection.ready());
        assert_eq!(selection.ordered_ids(), vec![7]);
    }
    assert!(navigate(&mut selection, scope, 30, true, false, false));
    let job = selection.take_navigation().unwrap();
    selection.finish_navigation(
        false,
        "Unexpected playlist navigation response",
        job,
        Some(scope),
        navigation_response(job, 30),
    );
    selection.select(identity(20, 20), false);
    assert_eq!(selection.ordered_ids(), vec![20]);
    assert!(selection.ready());
}

#[test]
fn failed_navigation_without_identities_retries_to_ready_empty_and_can_navigate_again() {
    let scope = navigation_scope();
    let mut selection = EntrySelection::default();
    assert!(navigate(&mut selection, scope, 3, true, false, false));
    let job = selection.take_navigation().unwrap();
    assert_eq!(
        selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            job,
            Some(scope),
            navigation_error("unavailable")
        ),
        EntryNavigationEffect::Failed("unavailable".into())
    );
    selection.invalidate();
    assert!(selection.ids().is_empty());
    assert!(selection.ready());
    assert!(navigate(&mut selection, scope, 3, true, false, false));
    let job = selection.take_navigation().unwrap();
    selection.finish_navigation(
        false,
        "Unexpected playlist navigation response",
        job,
        Some(scope),
        navigation_response(job, 3),
    );
    selection.select(identity(0, 0), false);
    assert_eq!(selection.ordered_ids(), vec![0]);
    assert!(selection.ready());
}

#[test]
fn rejected_navigation_read_settles_only_its_current_intent() {
    let mut selection = EntrySelection::default();
    let mut intents = crate::gui::coordination::manual_actions::ManualIntents::default();
    let scope = navigation_scope();
    let old = intents.begin();
    selection.begin_navigation(old, scope, 0, false, false, false);
    let generation = selection.generation;
    let latest = intents.begin();
    selection.begin_navigation(latest, scope, 1, false, false, false);
    assert!(!selection.finish_read(old, generation));
    assert!(selection.busy);
    assert!(selection.finish_read(latest, selection.generation));
    assert!(!selection.busy);
}

#[test]
fn navigation_success_with_stale_revisions_never_publishes_target() {
    let scope = navigation_scope();
    for stale_domain in 0..6 {
        let mut selection = EntrySelection::default();
        selection.select(identity(0, 0), false);
        assert!(navigate(&mut selection, scope, 10, true, false, false));
        let job = selection.take_navigation().unwrap();
        let mut response = navigation_response(job, 10);
        match stale_domain {
            0 => response.revisions.playlist_entries = None,
            1 => {
                response
                    .revisions
                    .playlist_entries
                    .as_mut()
                    .unwrap()
                    .playlist_id += 1
            }
            2 => {
                response
                    .revisions
                    .playlist_entries
                    .as_mut()
                    .unwrap()
                    .revision += 1
            }
            3 => response.revisions.playlist_metadata = None,
            4 => {
                response
                    .revisions
                    .playlist_metadata
                    .as_mut()
                    .unwrap()
                    .playlist_id += 1
            }
            _ => {
                response
                    .revisions
                    .playlist_metadata
                    .as_mut()
                    .unwrap()
                    .revision += 1
            }
        }
        assert_eq!(
            selection.finish_navigation(
                false,
                "Unexpected playlist navigation response",
                job,
                Some(scope),
                response
            ),
            EntryNavigationEffect::Retired
        );
        assert!(selection.error.is_none());
        assert_eq!(selection.active, Some(identity(0, 0)));
        assert_eq!(selection.len(), 1);
        assert!(!selection.busy);
        assert!(selection.retired);
        assert!(selection.take_navigation().is_none());
        selection.invalidate();
        selection.reconcile(vec![identity(0, 2)]);
        assert_eq!(selection.ordered_ids(), vec![0]);
        assert!(selection.ready());
    }
}

#[test]
fn revision_query_error_and_unexpected_navigation_payload_enable_retry_without_reloading() {
    let scope = navigation_scope();
    for unexpected_payload in [false, true] {
        let mut selection = EntrySelection::default();
        selection.select(identity(0, 0), false);
        assert!(navigate(&mut selection, scope, 10, true, false, false));
        let job = selection.take_navigation().unwrap();
        let mut response = navigation_response(job, 10);
        if unexpected_payload {
            response.result = Ok(ViewResponse::Track(None));
        } else {
            response.revisions = QueryRevisions::default();
            response.result = Err(QueryError::RevisionChanged);
        }
        let effect = selection.finish_navigation(
            false,
            "Unexpected playlist navigation response",
            job,
            Some(scope),
            response,
        );
        if unexpected_payload {
            assert!(matches!(effect, EntryNavigationEffect::Failed(_)));
            assert!(selection.error.is_some());
        } else {
            assert_eq!(effect, EntryNavigationEffect::Retired);
            assert!(selection.error.is_none());
            assert!(selection.retired);
        }
        assert!(!selection.busy);
        assert!(selection.navigation.is_none());
        assert_eq!(selection.active, Some(identity(0, 0)));
        assert!(!navigate(&mut selection, scope, 10, true, false, false));
        assert!(selection.take_navigation().is_none());
    }
}
#[test]
fn retired_selection_waits_for_refresh_and_keeps_physical_range_gate() {
    let mut selection = EntrySelection::default();
    selection.select(identity(1, 2), false);
    selection.range_in_flight = Some(selection.generation);
    let old = selection.generation;
    selection.retire();
    assert!(!selection.ready());
    assert!(!selection.busy);
    assert!(selection.error.is_none());
    assert_eq!(selection.active, Some(identity(1, 2)));
    assert!(selection.prepare_refresh().is_none());
    selection.request_refresh();
    let (_, next, _) = selection.prepare_refresh().unwrap();
    assert_ne!(old, next);
    assert!(selection.take_range().is_none());
    assert_eq!(selection.range_in_flight, Some(old));
    selection.release_range_worker(old);
    selection.reconcile(vec![identity(1, 3)]);
    assert!(!selection.retire_refresh());
    assert!(selection.ready());
    assert_eq!(selection.active, Some(identity(1, 3)));
}

#[test]
fn full_rows_require_scoped_metadata_and_occurrences_not_catalog() {
    use rivu_protocol::response::{
        PlaylistEntryRevision, QueryResponse, QueryRevisions, ViewResponse,
    };
    let current = QueryRevisions {
        library: 6,
        playlist: 8,
        playlist_metadata: Some(PlaylistEntryRevision {
            playlist_id: 9,
            revision: 6,
        }),
        playlist_entries: Some(PlaylistEntryRevision {
            playlist_id: 9,
            revision: 12,
        }),
        ..Default::default()
    };
    for revisions in [
        QueryRevisions {
            playlist_metadata: Some(PlaylistEntryRevision {
                playlist_id: 9,
                revision: 7,
            }),
            ..current
        },
        QueryRevisions {
            playlist_entries: None,
            ..current
        },
        QueryRevisions {
            playlist_entries: Some(PlaylistEntryRevision {
                playlist_id: 10,
                revision: 12,
            }),
            ..current
        },
        QueryRevisions {
            playlist_entries: Some(PlaylistEntryRevision {
                playlist_id: 9,
                revision: 13,
            }),
            ..current
        },
    ] {
        let response = QueryResponse {
            revisions,
            result: Ok(ViewResponse::PlaylistEntries(page(0, 1, 1))),
        };
        assert!(
            super::entry_query_result(response, navigation_scope(), false)
                .unwrap()
                .is_none()
        );
    }
    let response = QueryResponse {
        revisions: current,
        result: Ok(ViewResponse::PlaylistEntries(page(0, 1, 1))),
    };
    let Some(ViewResponse::PlaylistEntries(page)) =
        super::entry_query_result(response, navigation_scope(), false).unwrap()
    else {
        panic!("current payload rejected");
    };
    assert_eq!(page.rows[0].id, 0);
    let renamed = QueryRevisions {
        playlist: 9,
        library: 7,
        ..current
    };
    assert!(
        super::entry_query_result(
            QueryResponse {
                revisions: renamed,
                result: Ok(ViewResponse::PlaylistEntries(super::Page {
                    total: 0,
                    rows: Vec::new()
                })),
            },
            navigation_scope(),
            false
        )
        .unwrap()
        .is_some()
    );
    let metadata_only = QueryRevisions {
        playlist_metadata: Some(PlaylistEntryRevision {
            playlist_id: 9,
            revision: 7,
        }),
        ..current
    };
    for filtered in [false, true] {
        assert_eq!(
            super::entry_query_result(
                QueryResponse {
                    revisions: metadata_only,
                    result: Ok(ViewResponse::PlaylistEntryLocations(None)),
                },
                navigation_scope(),
                filtered
            )
            .unwrap()
            .is_some(),
            !filtered
        );
    }
}

#[test]
fn control_toggle_keeps_active_and_anchor_separate_from_group_actions() {
    let mut selection = EntrySelection::default();
    selection.select(identity(9, 8), false);
    selection.select(identity(2, 1), true);
    assert_eq!(selection.ordered_ids(), vec![2, 9]);
    selection.select(identity(2, 1), true);
    assert_eq!(selection.ordered_ids(), vec![9]);
    assert_eq!(selection.active, Some(identity(2, 1)));
    assert_eq!(selection.anchor, Some(identity(2, 1)));
    assert_eq!(selection.ids().len(), 2);
}

#[test]
fn inclusive_crosspage_range_replaces_then_adds_without_moving_anchor() {
    let mut selection = EntrySelection::default();
    let anchor = identity(100, MAX_QUERY_ROWS - 1);
    let target = identity(102, MAX_QUERY_ROWS + 1);
    selection.select(anchor, false);
    let rows = vec![anchor, identity(101, MAX_QUERY_ROWS), target];
    assert!(selection.complete_range(selection.generation, Some(anchor), target, rows, false));
    assert_eq!(selection.ordered_ids(), vec![100, 101, 102]);
    assert_eq!(selection.active, Some(target));
    assert_eq!(selection.anchor, Some(anchor));
    let next = identity(1, 0);
    assert!(selection.complete_range(selection.generation, Some(anchor), next, vec![next], true));
    assert_eq!(selection.ordered_ids(), vec![1, 100, 101, 102]);
    assert_eq!(selection.anchor, Some(anchor));
    assert_eq!(selection.active, Some(next));
}

#[test]
fn range_pages_bound_metadata_and_publish_complete_absolute_identities() {
    let start = MAX_QUERY_ROWS - 1;
    let end = start + MAX_QUERY_ROWS * 2 + 1;
    let mut pages = EntryRangePages::new(start, end);
    let mut calls = 0;
    while let Some((offset, limit)) = pages.next() {
        assert!(limit <= MAX_QUERY_ROWS);
        assert!(pages.accept(page(offset, limit, end)));
        calls += 1;
    }
    assert_eq!(calls, 3);
    assert_eq!(pages.identities.len(), end - start);
    assert_eq!(pages.identities.first().unwrap().position, start);
    assert_eq!(pages.identities.last().unwrap().position, end - 1);
    let mut selection = EntrySelection::default();
    let active = *pages.identities.last().unwrap();
    assert!(selection.complete_range(selection.generation, None, active, pages.identities, false));
    assert_eq!(selection.len(), end - start);
    assert_eq!(selection.ordered().len(), end - start);
}

#[test]
fn incomplete_range_accumulator_keeps_old_selection_until_reconciliation() {
    let mut selection = EntrySelection::default();
    selection.select(identity(7, 20), false);
    selection.busy = true;
    let mut pages = EntryRangePages::new(0, MAX_QUERY_ROWS + 1);
    assert!(pages.accept(page(0, MAX_QUERY_ROWS, MAX_QUERY_ROWS + 1)));
    assert!(!pages.accept(page(MAX_QUERY_ROWS, 0, MAX_QUERY_ROWS + 1)));
    selection.fail("range failed".into());
    assert_eq!(selection.len(), 1);
    assert!(selection.ordered_ids().is_empty());
    selection.invalidate();
    selection.reconcile(vec![identity(7, 18)]);
    assert_eq!(selection.ordered_ids(), vec![7]);
    assert_eq!(selection.active, Some(identity(7, 18)));
}

#[test]
fn superseded_range_navigation_revision_and_switch_results_never_publish() {
    let mut selection = EntrySelection::default();
    selection.select(identity(7, 20), false);
    assert!(navigate(
        &mut selection,
        navigation_scope(),
        100,
        true,
        false,
        false
    ));
    let old = selection.generation;
    selection.select(identity(8, 21), false);
    assert!(!selection.complete_range(old, None, identity(9, 22), vec![identity(9, 22)], false));
    assert_eq!(selection.ordered_ids(), vec![8]);
    let old = selection.generation;
    selection.invalidate();
    assert!(!selection.complete_range(old, None, identity(9, 22), vec![identity(9, 22)], false));
    selection.reconcile(vec![identity(8, 3)]);
    let old = selection.generation;
    selection.clear();
    selection.select(identity(10, 0), false);
    assert!(!selection.complete_range(old, None, identity(8, 3), vec![identity(8, 3)], false));
    assert_eq!(selection.ordered_ids(), vec![10]);
    assert!(selection.navigation.is_none());
}

#[test]
fn refresh_relocates_compact_ids_removes_missing_and_keeps_source_order() {
    let mut selection = EntrySelection::default();
    selection.select(identity(9, 200_000), false);
    selection.select(identity(2, 5), true);
    selection.select(identity(3, 4), true);
    selection.invalidate();
    assert!(selection.ordered_ids().is_empty());
    selection.reconcile(vec![identity(9, 0), identity(3, 10)]);
    assert_eq!(selection.ordered_ids(), vec![9, 3]);
    assert!(!selection.contains(2));
    assert_eq!(selection.active, Some(identity(3, 10)));
    assert_eq!(selection.anchor, Some(identity(3, 10)));
}

#[test]
fn malformed_range_page_does_not_advance_or_publish() {
    let mut pages = EntryRangePages::new(10, 20);
    assert!(!pages.accept(page(10, 5, 19)));
    assert!(!pages.accept(page(10, 11, 30)));
    let mut shifted = page(10, 5, 30);
    shifted.rows[3].offset = 14;
    assert!(!pages.accept(shifted));
    assert_eq!(pages.next(), Some((10, 10)));
    assert!(pages.identities.is_empty());
}
