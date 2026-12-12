use super::*;
use crate::gui::playlists::selection::test_rows::{entry, summary};
use rivu_protocol::model::LibrarySnapshot;
use std::sync::Arc;

#[test]
fn playlist_refresh_deadlines_expire_independently_without_positional_authority() {
    let mut browser = PlaylistModel::default();
    browser.select_playlist(1, "one".into(), 0, Instant::now());
    browser.playlists.prepare_page(false, 0, 20);
    browser.playlists.accept_summaries(Page {
        total: 1,
        rows: vec![summary(1, 1)],
    });
    browser.playlists.prepare_page(true, 0, 20);
    browser.playlists.accept_entries(Page {
        total: 1,
        rows: vec![entry(10, 1, 0)],
    });
    browser.playlists.select_entry(10, 0);
    let generation = browser.playlists.entry_generation();
    let source = crate::gui::playlists::selection::entry_identity(
        browser.playlists.entries().rows.get(0).unwrap(),
    );
    let now = Instant::now();
    browser.playlists.summaries.rows.refresh_at(now);
    browser
        .playlists
        .entries
        .rows
        .refresh_at(now + Duration::from_millis(50));
    let summaries_deadline = browser.playlists.summaries.rows.refresh_deadline().unwrap();
    let entries_deadline = browser.playlists.entries.rows.refresh_deadline().unwrap();
    browser
        .playlists
        .summaries
        .rows
        .refresh_at(now + Duration::from_millis(100));
    assert_eq!(
        browser.playlists.refresh_deadline(),
        Some(summaries_deadline)
    );
    let before = summaries_deadline - Duration::from_nanos(1);
    assert!(!browser.playlists.expire(before));
    assert!(
        browser
            .playlists
            .summaries()
            .rows
            .display(0, before)
            .is_some()
    );
    assert!(
        browser
            .playlists
            .entries()
            .rows
            .display(0, before)
            .is_some()
    );
    assert!(browser.playlists.summaries().rows.get(0).is_none());
    assert!(browser.playlists.entries().rows.get(0).is_none());
    assert!(
        browser
            .playlists
            .operation_rows(1, generation, source)
            .is_empty()
    );
    assert_eq!(browser.playlists.selected(), Some(1));
    assert_eq!(browser.playlists.selected_entry(), Some(10));
    assert_eq!(browser.playlists.entry_generation(), generation);

    assert!(browser.playlists.expire(summaries_deadline));
    assert!(
        browser
            .playlists
            .summaries()
            .rows
            .display(0, summaries_deadline)
            .is_none()
    );
    assert!(
        browser
            .playlists
            .entries()
            .rows
            .display(0, summaries_deadline)
            .is_some()
    );
    assert_eq!(browser.playlists.refresh_deadline(), Some(entries_deadline));
    assert!(browser.playlists.expire(entries_deadline));
    assert!(
        browser
            .playlists
            .entries()
            .rows
            .display(0, entries_deadline)
            .is_none()
    );
    assert_eq!(browser.playlists.refresh_deadline(), None);
    assert!(!browser.playlists.expire(entries_deadline));
}

#[test]
fn equal_playlist_refresh_restores_current_rows() {
    let now = Instant::now();
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    browser.select_playlist(1, "playlist 1".into(), 0, now);
    for kind in [ViewRequestKind::Summaries, ViewRequestKind::Entries] {
        let response = || QueryResponse {
            revisions,
            result: Ok(match kind {
                ViewRequestKind::Summaries => ViewResponse::PlaylistSummaries(Page {
                    total: 1,
                    rows: vec![summary(1, 1)],
                }),
                ViewRequestKind::Entries => ViewResponse::PlaylistEntries(Page {
                    total: 1,
                    rows: vec![entry(10, 1, 0)],
                }),
                ViewRequestKind::Selection => unreachable!(),
            }),
        };
        let prepared = if kind == ViewRequestKind::Summaries {
            browser.request_playlist_summaries(0, 20, revisions)
        } else {
            browser.request_playlist_entries(1, 0, 20, revisions, now)
        };
        let (read, _) = prepared.into_read().unwrap();
        browser.complete_playlist_read(&read, revisions, response());
        browser.refresh_playlists(
            now,
            PlaylistRefresh {
                summaries: kind == ViewRequestKind::Summaries,
                entries: kind == ViewRequestKind::Entries,
                entry_payload_only: true,
            },
        );
        if kind == ViewRequestKind::Summaries {
            assert!(browser.playlists.summaries().rows.get(0).is_none());
            assert!(browser.playlists.summaries().rows.display(0, now).is_some());
        } else {
            assert!(browser.playlists.entries().rows.get(0).is_none());
            assert!(browser.playlists.entries().rows.display(0, now).is_some());
        }
        let prepared = if kind == ViewRequestKind::Summaries {
            browser.request_playlist_summaries(0, 20, revisions)
        } else {
            browser.request_playlist_entries(1, 0, 20, revisions, now)
        };
        let (read, _) = prepared.into_read().unwrap();
        browser.complete_playlist_read(&read, revisions, response());
        if kind == ViewRequestKind::Summaries {
            assert_eq!(browser.playlists.summaries().rows.get(0).unwrap().id, 1);
        } else {
            assert_eq!(browser.playlists.entries().rows.get(0).unwrap().id, 10);
        }
        assert_eq!(browser.playlists.refresh_deadline(), None);
    }
}

#[test]
fn playlist_identity_changes_clear_retained_display_and_deadlines() {
    let now = Instant::now();
    let mut browser = PlaylistModel::default();
    browser.select_playlist(1, "one".into(), 0, now);
    browser.playlists.prepare_page(true, 0, 20);
    browser.playlists.accept_entries(Page {
        total: 1,
        rows: vec![entry(10, 1, 0)],
    });
    browser.playlists.prepare_entries(1, now);
    assert!(browser.playlists.entries().rows.display(0, now).is_some());
    browser.search_playlist_entries(Some("new filter".into()));
    assert!(browser.playlists.entries().rows.display(0, now).is_none());
    assert_eq!(browser.playlists.refresh_deadline(), None);

    browser.playlists.prepare_page(false, 0, 20);
    browser.playlists.accept_summaries(Page {
        total: 1,
        rows: vec![summary(1, 1)],
    });
    browser.playlists.invalidate_summaries(now);
    assert!(browser.playlists.summaries().rows.display(0, now).is_some());
    browser.search_playlists(Some("another catalog".into()));
    assert!(browser.playlists.summaries().rows.display(0, now).is_none());
    assert_eq!(browser.playlists.selected(), None);
    assert_eq!(browser.playlists.refresh_deadline(), None);
}

#[test]
fn bitrate_revision_retains_identity_counts_viewport_catalog_and_worker() {
    let mut browser = PlaylistModel::default();
    let previous = LibrarySnapshot::default();
    let latest = LibrarySnapshot {
        bitrate_revision: 1,
        ..previous.clone()
    };
    let queue = rivu_protocol::model::QueueState::default();
    let revisions = previous.query_revisions(&queue, Some(1));
    let current = latest.query_revisions(&queue, Some(1));
    browser.select_playlist(1, "one".into(), 0, Instant::now());
    browser.playlists.prepare_page(false, 0, 20);
    browser.playlists.accept_summaries(Page {
        total: 1,
        rows: vec![summary(1, 100)],
    });
    browser.playlists.prepare_page(true, 0, 20);
    browser.playlists.accept_entries(Page {
        total: 100,
        rows: vec![entry(10, 1, 0), entry(11, 1, 1)],
    });
    browser.sync_entry_projection(revisions);
    browser.playlists.select_entry(10, 0);
    let (old, _) = browser
        .demand_playlist_entries(40..50, 20, revisions)
        .into_read()
        .unwrap();
    let generation = browser.playlists.selection_generation();
    let changes = browser.playlists.refresh_changes(&previous, &latest);
    assert!(!changes.summaries);
    assert!(changes.entries);
    assert!(changes.entry_payload_only);
    assert!(!browser.sync_entry_projection(current));
    browser.refresh_playlists(Instant::now(), changes);
    assert_eq!(browser.playlists.selected_entry(), Some(10));
    assert_eq!(browser.playlists.selection_generation(), generation);
    assert!(browser.playlists.entry_ready());
    assert_eq!(browser.playlists.entries().rows.total(), Some(100));
    assert_eq!(browser.playlists.entries().rows.visible(), 40..50);
    assert_eq!(browser.playlists.selected_total(), Some(100));
    assert!(browser.playlists.summaries().rows.get(0).is_some());
    assert!(browser.playlists.entries().rows.get(0).is_none());
    assert!(
        browser
            .requests
            .slot(ViewRequestKind::Entries)
            .worker_active
    );
    assert!(
        browser
            .requests
            .slot(ViewRequestKind::Entries)
            .pending_generation()
            .is_none()
    );
    assert!(
        browser
            .demand_playlist_entries(40..50, 20, current)
            .into_read()
            .is_none()
    );
    browser.complete_playlist_read(
        &old,
        current,
        QueryResponse {
            revisions,
            result: Ok(ViewResponse::PlaylistEntries(Page {
                total: 100,
                rows: vec![entry(12, 1, 40)],
            })),
        },
    );
    assert!(browser.playlists.entries().rows.get(40).is_none());
    let (replacement, _) = browser
        .queued_playlist_read(ViewRequestKind::Entries, true, current)
        .into_read()
        .unwrap();
    assert_ne!(replacement.generation, old.generation);
}

#[test]
fn playlist_payload_rejects_stale_bitrate_and_accepts_current_reply() {
    let mut browser = PlaylistModel::default();
    browser.select_playlist(1, "one".into(), 0, Instant::now());
    let revisions = QueryRevisions {
        bitrate: 1,
        ..QueryRevisions::default()
    };
    let (read, _) = browser
        .request_playlist_entries(1, 0, 20, revisions, Instant::now())
        .into_read()
        .unwrap();
    browser.complete_playlist_read(
        &read,
        revisions,
        QueryResponse {
            revisions: QueryRevisions::default(),
            result: Ok(ViewResponse::PlaylistEntries(Page {
                total: 100,
                rows: vec![entry(10, 1, 0)],
            })),
        },
    );
    assert!(browser.playlists.entries().rows.get(0).is_none());
    assert!(
        !browser
            .requests
            .slot(ViewRequestKind::Entries)
            .worker_active
    );
    assert!(
        browser
            .demand_playlist_entries(0..1, 20, revisions)
            .into_read()
            .is_none()
    );
    let (read, _) = browser
        .request_playlist_entries(1, 0, 20, revisions, Instant::now())
        .into_read()
        .unwrap();
    let mut row = entry(10, 1, 0);
    row.bitrate_bps = Some(192_000);
    row.bitrate_exact = true;
    browser.complete_playlist_read(
        &read,
        revisions,
        QueryResponse {
            revisions,
            result: Ok(ViewResponse::PlaylistEntries(Page {
                total: 100,
                rows: vec![row],
            })),
        },
    );
    let loaded = browser.playlists.entries().rows.get(0).unwrap();
    assert_eq!(loaded.bitrate_bps, Some(192_000));
    assert!(loaded.bitrate_exact);
}

fn lookup_error(revisions: QueryRevisions, message: &str) -> QueryResponse {
    QueryResponse {
        revisions,
        result: Err(rivu_protocol::response::QueryError::Message(message.into())),
    }
}

fn lookup_success(revisions: QueryRevisions, id: i64, count: usize) -> QueryResponse {
    QueryResponse {
        revisions,
        result: Ok(ViewResponse::PlaylistSummary(Some(summary(id, count)))),
    }
}

#[test]
fn failed_summary_parks_until_explicit_retry_and_recovers_in_place() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    browser.select_playlist(41, "one".into(), 0, Instant::now());
    let (read, _) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    assert_eq!(
        browser.complete_playlist_read(&read, revisions, lookup_error(revisions, "offline")),
        Some("offline".into())
    );
    let (key, _) = browser.playlist_lookup_failure().unwrap();
    for _ in 0..3 {
        assert!(
            browser
                .prepare_playlist_lookup(revisions)
                .into_read()
                .is_none()
        );
        assert!(!browser.view_pending(ViewRequestKind::Selection));
    }
    browser.search_playlist_entries(Some("song".into()));
    browser.playlist_selection_mut().cancel_manual();
    browser.configure_page_size(40);
    browser.cancel_window_reads();
    assert_eq!(
        browser.playlist_lookup_failure().map(|(key, _)| key),
        Some(key)
    );
    let (retry, _) = browser
        .retry_playlist_lookup(key, revisions)
        .into_read()
        .unwrap();
    assert_ne!(retry.generation, read.generation);
    assert_eq!(browser.playlist_lookup_failure(), None);
    assert!(
        browser
            .prepare_playlist_lookup(revisions)
            .into_read()
            .is_none()
    );
    assert!(
        browser
            .retry_playlist_lookup(key, revisions)
            .into_read()
            .is_none()
    );
    browser.complete_playlist_read(&retry, revisions, lookup_success(revisions, 41, 7));
    assert_eq!(browser.playlists.selected(), Some(41));
    assert_eq!(browser.playlists.selected_total(), Some(7));
    assert_eq!(browser.playlist_lookup_failure(), None);
    assert!(!browser.view_pending(ViewRequestKind::Selection));
}

#[test]
fn timed_out_summary_retry_waits_for_original_worker_and_ignores_late_results() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    browser.select_playlist(41, "one".into(), 0, Instant::now());
    let (old, _) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    browser.timeout_playlist_read(&old, revisions, lookup_error(revisions, "timeout"));
    let key = browser.playlist_lookup_failure().unwrap().0;
    assert!(
        browser
            .prepare_playlist_lookup(revisions)
            .into_read()
            .is_none()
    );
    let queued = browser.retry_playlist_lookup(key, revisions);
    let generation = queued.pending_generation().unwrap();
    assert!(queued.into_read().is_none());
    assert_ne!(generation, old.generation);
    assert_eq!(browser.playlist_lookup_failure(), None);
    assert_eq!(
        browser.timeout_playlist_read(&old, revisions, lookup_error(revisions, "late timeout")),
        None
    );
    assert!(browser.view_loading(ViewRequestKind::Selection, generation));
    assert_eq!(
        browser.complete_playlist_read(&old, revisions, lookup_success(revisions, 41, 99)),
        None
    );
    assert_eq!(browser.playlists.selected_total(), None);
    assert!(browser.view_loading(ViewRequestKind::Selection, generation));
    let (retry, _) = browser
        .queued_playlist_read(ViewRequestKind::Selection, true, revisions)
        .into_read()
        .unwrap();
    assert_eq!(retry.generation, generation);
    browser.complete_playlist_read(&retry, revisions, lookup_success(revisions, 41, 3));
    assert_eq!(browser.playlists.selected_total(), Some(3));
    assert!(!browser.view_pending(ViewRequestKind::Selection));
}

#[test]
fn summary_revision_rejects_old_retry_and_old_timeout_cannot_replace_new_failure() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    browser.select_playlist(41, "one".into(), 0, Instant::now());
    let (old, _) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    browser.timeout_playlist_read(&old, revisions, lookup_error(revisions, "old timeout"));
    let old_key = browser.playlist_lookup_failure().unwrap().0;
    let current = QueryRevisions {
        playlist: 1,
        ..revisions
    };
    browser.refresh_playlists(
        Instant::now(),
        PlaylistRefresh {
            summaries: true,
            entries: false,
            entry_payload_only: false,
        },
    );
    assert_eq!(browser.playlist_lookup_failure(), None);
    let obsolete_retry = browser.retry_playlist_lookup(old_key, current);
    assert!(obsolete_retry.into_read().is_none());
    let queued = browser.prepare_playlist_lookup(current);
    let generation = queued.pending_generation().unwrap();
    assert!(queued.into_read().is_none());
    browser.complete_playlist_read(&old, current, lookup_error(revisions, "old final"));
    assert!(browser.view_loading(ViewRequestKind::Selection, generation));
    let (new, _) = browser
        .queued_playlist_read(ViewRequestKind::Selection, true, current)
        .into_read()
        .unwrap();
    browser.timeout_playlist_read(&new, current, lookup_error(current, "new timeout"));
    let new_key = browser.playlist_lookup_failure().unwrap().0;
    assert_ne!(old_key, new_key);
    browser.timeout_playlist_read(&old, current, lookup_error(revisions, "obsolete"));
    assert_eq!(
        browser.playlist_lookup_failure(),
        Some((new_key, "new timeout"))
    );
    assert!(
        browser
            .retry_playlist_lookup(old_key, current)
            .into_read()
            .is_none()
    );
    assert!(!browser.view_pending(ViewRequestKind::Selection));
    assert!(
        browser
            .prepare_playlist_lookup(current)
            .into_read()
            .is_none()
    );
}

#[test]
fn current_catalog_page_restores_summary_without_cancelling_retry() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    browser.select_playlist(41, "one".into(), 0, Instant::now());
    let (read, _) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    browser.complete_playlist_read(&read, revisions, lookup_error(revisions, "offline"));
    browser.playlists.prepare_page(false, 0, 20);
    browser.accept_playlist_summaries(
        Page {
            total: 1,
            rows: vec![summary(41, 5)],
        },
        revisions,
    );
    assert_eq!(browser.playlists.selected_total(), Some(5));
    assert_eq!(browser.playlist_lookup_failure(), None);
    assert!(
        browser
            .prepare_playlist_lookup(revisions)
            .into_read()
            .is_none()
    );

    browser.cancel_playlist_read(ViewRequestKind::Selection);
    let (read, _) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    browser.complete_playlist_read(&read, revisions, lookup_error(revisions, "offline"));
    let key = browser.playlist_lookup_failure().unwrap().0;
    let (retry, _) = browser
        .retry_playlist_lookup(key, revisions)
        .into_read()
        .unwrap();
    browser.playlists.prepare_page(false, 0, 20);
    browser.accept_playlist_summaries(
        Page {
            total: 1,
            rows: vec![summary(41, 8)],
        },
        revisions,
    );
    assert_eq!(browser.playlists.selected_total(), Some(8));
    assert!(browser.playlist_read_current(&retry, revisions));
    browser.complete_playlist_read(&retry, revisions, lookup_success(revisions, 41, 8));
    assert_eq!(browser.playlists.selected_total(), Some(8));
}

#[test]
fn catalog_revision_makes_count_unknown_until_selected_summary_is_current() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    browser.select_playlist(41, "one".into(), 0, Instant::now());
    browser.accept_playlist_lookup(41, Some(summary(41, 0)));
    assert_eq!(browser.playlists.selected_total(), Some(0));
    browser.refresh_playlists(
        Instant::now(),
        PlaylistRefresh {
            summaries: true,
            entries: false,
            entry_payload_only: false,
        },
    );
    assert_eq!(browser.playlists.selected_total(), None);
    browser.playlists.prepare_page(false, 0, 20);
    browser.accept_playlist_summaries(
        Page {
            total: 2,
            rows: vec![summary(1, 4)],
        },
        revisions,
    );
    assert_eq!(browser.playlists.selected_total(), None);
    let (read, _) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    browser.complete_playlist_read(&read, revisions, lookup_error(revisions, "offline"));
    assert_eq!(browser.playlists.selected_total(), None);
    let failure = browser.playlist_lookup_failure().unwrap().0;
    browser.playlists.prepare_page(false, 0, 20);
    browser.accept_playlist_summaries(
        Page {
            total: 2,
            rows: vec![summary(1, 4)],
        },
        revisions,
    );
    assert_eq!(browser.playlists.selected_total(), None);
    assert_eq!(
        browser.playlist_lookup_failure(),
        Some((failure, "offline"))
    );
    browser.playlists.prepare_page(false, 0, 20);
    browser.accept_playlist_summaries(
        Page {
            total: 2,
            rows: vec![summary(41, 9)],
        },
        revisions,
    );
    assert_eq!(browser.playlists.selected_total(), Some(9));
    assert_eq!(browser.playlist_lookup_failure(), None);
}

#[test]
fn selection_cancellation_change_and_removal_clear_summary_failure() {
    for action in 0..3 {
        let mut browser = PlaylistModel::default();
        let revisions = QueryRevisions::default();
        browser.select_playlist(41, "one".into(), 0, Instant::now());
        let (read, _) = browser
            .prepare_playlist_lookup(revisions)
            .into_read()
            .unwrap();
        browser.complete_playlist_read(&read, revisions, lookup_error(revisions, "offline"));
        let key = browser.playlist_lookup_failure().unwrap().0;
        match action {
            0 => browser.cancel_playlist_read(ViewRequestKind::Selection),
            1 => {
                browser.select_playlist(42, "two".into(), 1, Instant::now());
            }
            _ => browser.remove_playlist_selection(),
        }
        assert_eq!(browser.playlist_lookup_failure(), None);
        assert!(
            browser
                .retry_playlist_lookup(key, revisions)
                .into_read()
                .is_none()
        );
        if action != 2 {
            assert!(
                browser
                    .prepare_playlist_lookup(revisions)
                    .into_read()
                    .is_some()
            );
        }
    }
}

#[test]
fn view_timeout_publishes_once_and_retains_every_lane_until_retirement() {
    for kind in [
        ViewRequestKind::Summaries,
        ViewRequestKind::Entries,
        ViewRequestKind::Selection,
    ] {
        let mut browser = PlaylistModel::default();
        let revisions = QueryRevisions::default();
        browser.select_playlist(1, "one".into(), 0, Instant::now());
        let prepared = match kind {
            ViewRequestKind::Summaries => browser.request_playlist_summaries(0, 20, revisions),
            ViewRequestKind::Entries => {
                browser.request_playlist_entries(1, 0, 20, revisions, Instant::now())
            }
            ViewRequestKind::Selection => browser.prepare_playlist_lookup(revisions),
        };
        let (read, _) = prepared.into_read().unwrap();
        let timeout = || QueryResponse {
            revisions,
            result: Err(rivu_protocol::response::QueryError::Message(
                "timeout".into(),
            )),
        };
        assert_eq!(
            browser.timeout_playlist_read(&read, revisions, timeout()),
            Some("timeout".into())
        );
        assert!(!browser.view_pending(kind));
        assert!(browser.requests.slot(kind).worker_active);
        let late = match kind {
            ViewRequestKind::Summaries => ViewResponse::PlaylistSummaries(Page {
                total: 1,
                rows: vec![summary(1, 99)],
            }),
            ViewRequestKind::Entries => ViewResponse::PlaylistEntries(Page {
                total: 1,
                rows: vec![entry(10, 1, 0)],
            }),
            ViewRequestKind::Selection => ViewResponse::PlaylistSummary(Some(summary(1, 99))),
        };
        assert_eq!(
            browser.complete_playlist_read(
                &read,
                revisions,
                QueryResponse {
                    revisions,
                    result: Ok(late),
                }
            ),
            None
        );
        assert!(!browser.requests.slot(kind).worker_active);
        assert!(!browser.view_pending(kind));
        match kind {
            ViewRequestKind::Summaries => {
                assert!(browser.playlists.summaries().rows.error(0).is_some())
            }
            ViewRequestKind::Entries => {
                assert!(browser.playlists.entries().rows.error(0).is_some())
            }
            ViewRequestKind::Selection => {
                assert_eq!(browser.playlists.selected(), Some(1));
                assert_eq!(browser.playlists.selected_total(), None);
                assert!(browser.playlist_lookup_failure().is_some());
            }
        }
    }
}

#[test]
fn obsolete_view_timeout_and_final_return_preserve_latest_queued_demand() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    browser.select_playlist(1, "one".into(), 0, Instant::now());
    let (read, _) = browser
        .request_playlist_entries(1, 0, 20, revisions, Instant::now())
        .into_read()
        .unwrap();
    let timeout = || QueryResponse {
        revisions,
        result: Err(rivu_protocol::response::QueryError::Message(
            "timeout".into(),
        )),
    };
    assert_eq!(
        browser.timeout_playlist_read(&read, revisions, timeout()),
        Some("timeout".into())
    );
    browser.search_playlist_entries(Some("latest".into()));
    let queued = browser.request_playlist_entries(1, 0, 20, revisions, Instant::now());
    let generation = queued.pending_generation().unwrap();
    assert!(queued.into_read().is_none());
    assert_eq!(
        browser.timeout_playlist_read(&read, revisions, timeout()),
        None
    );
    assert!(browser.view_loading(ViewRequestKind::Entries, generation));
    assert_eq!(browser.playlists.entries().rows.error(0), None);
    assert_eq!(
        browser.complete_playlist_read(&read, revisions, timeout()),
        None
    );
    assert!(browser.view_loading(ViewRequestKind::Entries, generation));
    assert_eq!(browser.playlists.entries().rows.error(0), None);
    let (latest, _) = browser
        .queued_playlist_read(ViewRequestKind::Entries, true, revisions)
        .into_read()
        .unwrap();
    assert_eq!(latest.generation, generation);
    assert_eq!(browser.playlists.entries().query.as_deref(), Some("latest"));
}

#[test]
fn search_replacement_keeps_worker_and_rejects_old_completion() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    browser.select_playlist(1, "one".into(), 0, Instant::now());
    let (old, _) = browser
        .request_playlist_entries(1, 0, 20, revisions, Instant::now())
        .into_read()
        .unwrap();
    browser.search_playlist_entries(Some("new".into()));
    assert!(
        browser
            .requests
            .slot(ViewRequestKind::Entries)
            .worker_active
    );
    let queued = browser.request_playlist_entries(1, 0, 20, revisions, Instant::now());
    assert_eq!(queued.kind(), ViewRequestKind::Entries);
    let queued_generation = queued
        .pending_generation()
        .expect("queued loading generation");
    assert!(queued.into_read().is_none());
    assert_ne!(queued_generation, old.generation);
    let still_queued = browser.demand_playlist_entries(0..1, 20, revisions);
    assert_eq!(still_queued.pending_generation(), Some(queued_generation));
    assert!(still_queued.into_read().is_none());
    browser.complete_playlist_read(
        &old,
        revisions,
        QueryResponse {
            revisions,
            result: Ok(ViewResponse::PlaylistEntries(rivu_protocol::model::Page {
                total: 0,
                rows: Vec::new(),
            })),
        },
    );
    assert!(browser.view_pending(ViewRequestKind::Entries));
    assert_eq!(browser.playlists.entries().rows.total(), None);
    let (replacement, _) = browser
        .queued_playlist_read(ViewRequestKind::Entries, true, revisions)
        .into_read()
        .unwrap();
    assert_eq!(replacement.generation, queued_generation);
    browser.complete_playlist_read(
        &replacement,
        revisions,
        QueryResponse {
            revisions,
            result: Ok(ViewResponse::PlaylistEntries(rivu_protocol::model::Page {
                total: 0,
                rows: Vec::new(),
            })),
        },
    );
    assert!(!browser.view_pending(ViewRequestKind::Entries));
    assert_eq!(browser.playlists.entries().rows.total(), Some(0));
    assert_eq!(browser.playlists.selected(), Some(1));
}

#[test]
fn page_resize_preserves_lookup_and_stale_completion_releases_page_reservation() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions {
        playlist_metadata: Some(rivu_protocol::response::PlaylistEntryRevision {
            playlist_id: 1,
            revision: 1,
        }),
        ..Default::default()
    };
    browser.select_playlist(1, "one".into(), 0, Instant::now());
    let (lookup, _) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    let (page, _) = browser
        .request_playlist_entries(1, 0, 20, revisions, Instant::now())
        .into_read()
        .unwrap();
    browser.configure_page_size(40);
    assert!(browser.playlist_read_current(&lookup, revisions));
    assert!(
        browser
            .requests
            .slot(ViewRequestKind::Entries)
            .worker_active
    );
    browser.abandon_playlist_read(&page);
    assert_eq!(browser.playlists.selected(), Some(1));
    let (page, _) = browser
        .demand_playlist_entries(0..1, 40, revisions)
        .into_read()
        .unwrap();
    let changed = QueryRevisions {
        playlist_metadata: Some(rivu_protocol::response::PlaylistEntryRevision {
            playlist_id: 1,
            revision: 2,
        }),
        ..revisions
    };
    browser.complete_playlist_read(
        &page,
        changed,
        QueryResponse {
            revisions,
            result: Ok(ViewResponse::PlaylistEntries(Page {
                total: 100,
                rows: vec![entry(10, 1, 0)],
            })),
        },
    );
    assert!(browser.playlists.entries().rows.get(0).is_none());
    assert_eq!(browser.playlists.entries().rows.total(), None);
    assert!(!browser.view_pending(ViewRequestKind::Entries));
    assert!(
        !browser
            .requests
            .slot(ViewRequestKind::Entries)
            .worker_active
    );
    assert!(
        browser
            .demand_playlist_entries(0..1, 40, changed)
            .into_read()
            .is_some()
    );
    assert!(browser.playlist_read_current(&lookup, changed));
}
#[test]
fn queued_playlist_demand_uses_elapsed_latest_deadline() {
    let start = Instant::now();
    let kind = ViewRequestKind::Entries;
    let query = |offset| Query::PlaylistEntries {
        query: None,
        playlist_id: 1,
        offset,
        limit: 20,
    };
    let revisions = Default::default();
    let mut requests = ViewRequests::default();
    let (first, ticket) = requests
        .prepare_view(kind, query(0), false, revisions, 1, start)
        .into_read()
        .unwrap();
    assert_eq!(first.delay, Duration::from_millis(80));
    let queued = requests.prepare_view(
        kind,
        query(20),
        false,
        revisions,
        1,
        start + Duration::from_millis(10),
    );
    let generation = queued.pending_generation().unwrap();
    assert!(queued.into_read().is_none());
    assert!(!ticket.is_current());
    // An elapsed deadline cannot release the physical gate or replace intent.
    assert!(
        requests
            .slot_mut(kind)
            .take_read(kind, revisions, start + Duration::from_millis(100))
            .into_read()
            .is_none()
    );
    assert!(requests.slot_mut(kind).release_worker());
    let (read, ticket) = requests
        .slot_mut(kind)
        .take_read(kind, revisions, start + Duration::from_millis(100))
        .into_read()
        .unwrap();
    assert_eq!(read.query, query(20));
    assert_eq!(read.generation, generation);
    assert!(ticket.is_current());
    assert_eq!(read.delay, Duration::ZERO);
}

#[test]
fn playlist_replacement_and_hidden_reopen_preserve_remaining_quiet_interval() {
    let start = Instant::now();
    let kind = ViewRequestKind::Summaries;
    let query = |offset| Query::PlaylistSummaries {
        query: None,
        offset,
        limit: 20,
    };
    let revisions = Default::default();
    let mut requests = ViewRequests::default();
    let (_, retired) = requests
        .prepare_view(kind, query(0), false, revisions, 0, start)
        .into_read()
        .unwrap();
    assert!(
        requests
            .prepare_view(
                kind,
                query(20),
                false,
                revisions,
                0,
                start + Duration::from_millis(20),
            )
            .into_read()
            .is_none()
    );
    assert!(!retired.is_current());
    assert!(requests.slot_mut(kind).release_worker());
    let (read, _) = requests
        .slot_mut(kind)
        .take_read(kind, revisions, start + Duration::from_millis(50))
        .into_read()
        .unwrap();
    assert_eq!(read.delay, Duration::from_millis(50));
    // Hiding cancels publication, never the occupied gate or deadline.
    requests.slot_mut(kind).cancel();
    assert!(requests.slot(kind).worker_active);
    assert!(requests.slot_mut(kind).release_worker());
    let (read, _) = requests
        .prepare_view(
            kind,
            query(20),
            false,
            revisions,
            0,
            start + Duration::from_millis(60),
        )
        .into_read()
        .unwrap();
    assert_eq!(read.delay, Duration::from_millis(40));
    requests.slot_mut(kind).cancel();
    assert!(requests.slot_mut(kind).release_worker());
    let (read, _) = requests
        .prepare_view(
            kind,
            query(20),
            false,
            revisions,
            0,
            start + Duration::from_millis(150),
        )
        .into_read()
        .unwrap();
    assert_eq!(read.delay, Duration::ZERO);
}

#[test]
fn playlist_freshness_and_identity_changes_establish_new_quiet_deadlines() {
    let start = Instant::now();
    let kind = ViewRequestKind::Entries;
    let query = Query::PlaylistEntries {
        query: None,
        playlist_id: 1,
        offset: 0,
        limit: 20,
    };
    let mut requests = ViewRequests::default();
    let revisions = Default::default();
    requests
        .prepare_view(kind, query.clone(), false, revisions, 1, start)
        .into_read()
        .unwrap();
    assert!(requests.slot_mut(kind).release_worker());
    let revisions = QueryRevisions {
        library: 1,
        ..revisions
    };
    let (read, _) = requests
        .prepare_view(
            kind,
            query.clone(),
            false,
            revisions,
            1,
            start + Duration::from_millis(100),
        )
        .into_read()
        .unwrap();
    assert_eq!(read.delay, Duration::from_millis(80));
    assert!(requests.slot_mut(kind).release_worker());
    let (read, _) = requests
        .prepare_view(
            kind,
            query,
            false,
            revisions,
            2,
            start + Duration::from_millis(200),
        )
        .into_read()
        .unwrap();
    assert_eq!(read.delay, Duration::from_millis(80));
}

#[test]
fn same_query_offset_and_aba_intents_revoke_busy_worker_tickets() {
    let kind = ViewRequestKind::Summaries;
    let start = Instant::now();
    let revisions = QueryRevisions::default();
    let query = |offset| Query::PlaylistSummaries {
        query: None,
        offset,
        limit: 20,
    };
    let mut requests = ViewRequests::default();
    let (old, ticket) = requests
        .prepare_view(kind, query(0), false, revisions, 0, start)
        .into_read()
        .unwrap();
    let mut previous = old.generation;
    for offset in [0, 20, 0] {
        let queued = requests.prepare_view(kind, query(offset), false, revisions, 0, start);
        let generation = queued.pending_generation().unwrap();
        assert_ne!(generation, previous);
        assert!(queued.into_read().is_none());
        assert!(!ticket.is_current());
        assert!(!requests.slot(kind).accepts(&old, revisions, 0));
        previous = generation;
    }
    assert!(requests.slot_mut(kind).release_worker());
    let (latest, _) = requests
        .slot_mut(kind)
        .take_read(kind, revisions, start)
        .into_read()
        .unwrap();
    assert_eq!(latest.generation, previous);
    assert_eq!(latest.query, query(0));
}

#[test]
fn queued_dispatch_rechecks_freshness_without_renewing_unchanged_intent() {
    let kind = ViewRequestKind::Entries;
    let start = Instant::now();
    let revisions = QueryRevisions::default();
    let query = |offset| Query::PlaylistEntries {
        playlist_id: 1,
        query: None,
        offset,
        limit: 20,
    };
    let mut requests = ViewRequests::default();
    requests
        .prepare_view(kind, query(0), false, revisions, 1, start)
        .into_read()
        .unwrap();
    let queued = requests.prepare_view(kind, query(20), false, revisions, 1, start);
    let generation = queued.pending_generation().unwrap();
    assert!(queued.into_read().is_none());
    assert!(requests.slot_mut(kind).release_worker());
    let current = QueryRevisions {
        library: 1,
        ..revisions
    };
    let (read, ticket) = requests
        .slot_mut(kind)
        .take_read(kind, current, start + Duration::from_millis(100))
        .into_read()
        .unwrap();
    assert_ne!(read.generation, generation);
    assert_eq!(read.delay, Duration::from_millis(80));
    assert!(ticket.is_current());
    assert!(requests.slot(kind).accepts(&read, current, 1));
    assert!(!requests.slot(kind).accepts(&read, revisions, 1));

    // The selection baseline follows the same refreshed intent, so render
    // cannot replace a just-dispatched lookup with another logical request.
    let mut browser = PlaylistModel::default();
    browser.select_playlist(1, "one".into(), 0, Instant::now());
    let (old, _) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    browser.cancel_playlist_read(ViewRequestKind::Selection);
    let queued = browser.prepare_playlist_lookup(revisions);
    assert!(queued.into_read().is_none());
    browser.complete_playlist_read(&old, revisions, lookup_success(revisions, 1, 99));
    let current = QueryRevisions {
        playlist: 1,
        ..revisions
    };
    let (lookup, ticket) = browser
        .queued_playlist_read(ViewRequestKind::Selection, true, current)
        .into_read()
        .unwrap();
    let retained = browser.prepare_playlist_lookup(current);
    assert_eq!(retained.pending_generation(), Some(lookup.generation));
    assert!(retained.into_read().is_none());
    assert!(ticket.is_current());
    assert!(browser.playlist_read_current(&lookup, current));
}

#[test]
fn debounced_search_does_not_add_a_second_quiet_interval() {
    for kind in [ViewRequestKind::Summaries, ViewRequestKind::Entries] {
        let mut model = PlaylistModel::default();
        let query = Some("needle".to_owned());
        let request = if kind == ViewRequestKind::Summaries {
            model.search_playlists(query.clone());
            Query::PlaylistSummaries {
                query,
                offset: 0,
                limit: 20,
            }
        } else {
            model.select_playlist(1, "one".into(), 0, Instant::now());
            model.search_playlist_entries(query.clone());
            Query::PlaylistEntries {
                playlist_id: 1,
                query,
                offset: 0,
                limit: 20,
            }
        };
        let (read, _) = model
            .requests
            .prepare_view(
                kind,
                request,
                false,
                QueryRevisions::default(),
                0,
                Instant::now(),
            )
            .into_read()
            .unwrap();
        assert_eq!(read.delay, Duration::ZERO);
    }
}

#[test]
fn playlist_query_owners_separate_metadata_catalog_and_occurrences() {
    use rivu_protocol::model::Query;
    let mut library = LibrarySnapshot::default();
    Arc::make_mut(&mut library.playlist_entry_revisions).insert(1, 0);
    let summaries = Query::PlaylistSummaries {
        query: None,
        offset: 0,
        limit: 20,
    };
    let entries = Query::PlaylistEntries {
        query: None,
        playlist_id: 1,
        offset: 0,
        limit: 20,
    };
    let compact = Query::PlaylistEntryLocations {
        query: None,
        playlist_id: 1,
        entry_ids: vec![3],
    };
    let queue = rivu_protocol::model::QueueState::default();
    let before = library.query_revisions(&queue, Some(1));
    library.revision += 1;
    let metadata = library.query_revisions(&queue, Some(1));
    assert_eq!(summaries.stamp(before), summaries.stamp(metadata));
    assert_ne!(entries.stamp(before), entries.stamp(metadata));
    assert_eq!(compact.stamp(before), compact.stamp(metadata));
    library.playlist_revision += 1;
    let renamed = library.query_revisions(&queue, Some(1));
    assert_ne!(summaries.stamp(metadata), summaries.stamp(renamed));
    assert_eq!(entries.stamp(metadata), entries.stamp(renamed));
    assert_eq!(compact.stamp(metadata), compact.stamp(renamed));
    Arc::make_mut(&mut library.playlist_entry_revisions).remove(&1);
    let deleted = library.query_revisions(&queue, Some(1));
    assert_ne!(compact.stamp(renamed), compact.stamp(deleted));
}

#[test]
fn empty_playlist_completion_ends_loading_and_failed_refresh_stays_retryable() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    let kind = ViewRequestKind::Entries;
    let empty = || QueryResponse {
        revisions,
        result: Ok(ViewResponse::PlaylistEntries(rivu_protocol::model::Page {
            total: 0,
            rows: Vec::new(),
        })),
    };
    browser.select_playlist(41, "empty".into(), 0, Instant::now());
    let (read, _) = browser
        .request_playlist_entries(41, 0, 20, revisions, Instant::now())
        .into_read()
        .unwrap();
    assert_eq!(browser.playlists.entries().rows.len(), 1);
    assert!(browser.view_pending(kind));

    assert_eq!(
        browser.complete_playlist_read(&read, revisions, empty()),
        None
    );
    assert_eq!(browser.playlists.selected(), Some(41));
    assert!(browser.playlists.entries().rows.is_empty());
    assert!(!browser.view_pending(kind));
    let loaded = browser.demand_playlist_entries(0..1, 20, revisions);
    assert_eq!(loaded.pending_generation(), None);
    assert!(loaded.into_read().is_none());

    browser.refresh_playlists(
        Instant::now(),
        PlaylistRefresh {
            summaries: false,
            entries: true,
            entry_payload_only: false,
        },
    );
    let (read, _) = browser
        .demand_playlist_entries(0..1, 20, revisions)
        .into_read()
        .unwrap();
    assert!(browser.view_pending(kind));
    assert_eq!(
        browser.complete_playlist_read(
            &read,
            revisions,
            QueryResponse {
                // Transport failures lack the playlist-local revision scope.
                revisions: QueryRevisions::default(),
                result: Err(rivu_protocol::response::QueryError::Message(
                    "unavailable".into()
                )),
            }
        ),
        Some("unavailable".into())
    );
    assert_eq!(browser.playlists.entries().rows.total(), None);
    assert_eq!(browser.playlists.entries().rows.len(), 1);
    assert!(!browser.view_pending(kind));
    assert_eq!(
        browser.playlists.entries().rows.error(0),
        Some("unavailable")
    );

    let (read, _) = browser
        .retry_playlist_entries(20, revisions)
        .into_read()
        .unwrap();
    assert!(browser.view_pending(kind));
    assert_eq!(browser.playlists.entries().rows.error(0), None);
    assert_eq!(
        browser.complete_playlist_read(&read, revisions, empty()),
        None
    );
    assert!(browser.playlists.entries().rows.is_empty());
    assert!(!browser.view_pending(kind));
}

#[test]
fn empty_catalog_releases_selected_playlist_and_pending_entry_requests() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    browser.select_playlist(41, "deleted".into(), 0, Instant::now());
    let (lookup, _) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    let (entries, _) = browser
        .request_playlist_entries(41, 0, 20, revisions, Instant::now())
        .into_read()
        .unwrap();
    let (catalog, _) = browser
        .request_playlist_summaries(0, 20, revisions)
        .into_read()
        .unwrap();
    browser.complete_playlist_read(&catalog, revisions, lookup_error(revisions, "unavailable"));
    assert!(!browser.view_pending(ViewRequestKind::Summaries));
    assert_eq!(
        browser.playlists.summaries().rows.error(0),
        Some("unavailable")
    );
    assert_eq!(browser.playlists.selected(), Some(41));
    let (retry, _) = browser
        .retry_playlist_summaries(20, revisions)
        .into_read()
        .unwrap();
    browser.complete_playlist_read(
        &retry,
        revisions,
        QueryResponse {
            revisions,
            result: Ok(ViewResponse::PlaylistSummaries(Page {
                total: 0,
                rows: Vec::new(),
            })),
        },
    );
    assert_eq!(browser.playlists.selected(), None);
    assert_eq!(browser.playlists.entries().playlist_id, None);
    assert!(browser.playlists.entries().rows.is_empty());
    assert!(browser.playlists.summaries().rows.is_empty());
    for kind in [
        ViewRequestKind::Summaries,
        ViewRequestKind::Selection,
        ViewRequestKind::Entries,
    ] {
        assert!(!browser.view_pending(kind));
    }
    assert!(!browser.playlist_read_current(&lookup, revisions));
    assert!(!browser.playlist_read_current(&entries, revisions));
    assert!(
        browser
            .requests
            .slot(ViewRequestKind::Selection)
            .worker_active
    );
    assert!(
        browser
            .requests
            .slot(ViewRequestKind::Entries)
            .worker_active
    );
    assert_eq!(browser.playlists.demand_page(true, 0..1, 20), None);
}

#[test]
fn clearing_selection_releases_entry_owner_and_outstanding_requests() {
    let mut browser = PlaylistModel::default();
    let revisions = QueryRevisions::default();
    let absent = browser.demand_playlist_entries(0..1, 20, revisions);
    assert_eq!(absent.pending_generation(), None);
    assert!(absent.into_read().is_none());
    let catalog = browser.demand_playlist_summaries(0..1, 20, revisions);
    let catalog_generation = catalog.pending_generation().unwrap();
    let (catalog, catalog_ticket) = catalog.into_read().unwrap();
    browser.select_playlist(41, "selected".into(), 0, Instant::now());
    let (lookup, lookup_ticket) = browser
        .prepare_playlist_lookup(revisions)
        .into_read()
        .unwrap();
    let (entries, entries_ticket) = browser
        .request_playlist_entries(41, 0, 20, revisions, Instant::now())
        .into_read()
        .unwrap();
    browser.remove_playlist_selection();
    assert_eq!(browser.playlists.selected(), None);
    assert_eq!(browser.playlists.entries().playlist_id, None);
    assert!(browser.playlists.entries().rows.is_empty());
    for kind in [ViewRequestKind::Selection, ViewRequestKind::Entries] {
        assert!(!browser.view_pending(kind));
        assert!(browser.requests.slot(kind).worker_active);
    }
    assert!(!lookup_ticket.is_current());
    assert!(!entries_ticket.is_current());
    assert!(!browser.playlist_read_current(&lookup, revisions));
    assert!(!browser.playlist_read_current(&entries, revisions));
    // The catalog owner is not the entry owner: its ticket and generation survive.
    assert!(catalog_ticket.is_current());
    assert!(browser.playlist_read_current(&catalog, revisions));
    let retained = browser.demand_playlist_summaries(0..1, 20, revisions);
    assert_eq!(retained.kind(), ViewRequestKind::Summaries);
    assert_eq!(retained.pending_generation(), Some(catalog_generation));
    assert!(retained.into_read().is_none());
}

fn automatic_request(
    browser: &mut PlaylistModel,
    kind: ViewRequestKind,
    revisions: QueryRevisions,
) -> ViewRequest {
    match kind {
        ViewRequestKind::Summaries => browser.demand_playlist_summaries(0..1, 20, revisions),
        ViewRequestKind::Entries => browser.demand_playlist_entries(0..1, 20, revisions),
        ViewRequestKind::Selection => browser.prepare_playlist_lookup(revisions),
    }
}

#[test]
fn structured_retirement_parks_only_rejected_demand_until_its_stamp_changes() {
    for kind in [
        ViewRequestKind::Summaries,
        ViewRequestKind::Entries,
        ViewRequestKind::Selection,
    ] {
        for error in [QueryError::RevisionChanged, QueryError::Cancelled] {
            let mut browser = PlaylistModel::default();
            let revisions = QueryRevisions::default();
            browser.select_playlist(1, "one".into(), 0, Instant::now());
            let (read, ticket) = automatic_request(&mut browser, kind, revisions)
                .into_read()
                .unwrap();
            let other = if kind == ViewRequestKind::Summaries {
                ViewRequestKind::Entries
            } else {
                ViewRequestKind::Summaries
            };
            let (other_read, other_ticket) = automatic_request(&mut browser, other, revisions)
                .into_read()
                .unwrap();
            assert_eq!(
                browser.complete_playlist_read(
                    &read,
                    revisions,
                    QueryResponse {
                        revisions,
                        result: Err(error),
                    },
                ),
                None
            );
            assert!(!ticket.is_current());
            assert!(!browser.view_pending(kind));
            assert_eq!(browser.playlist_lookup_failure(), None);
            assert_eq!(browser.playlists.summaries().rows.error(0), None);
            assert_eq!(browser.playlists.entries().rows.error(0), None);
            for _ in 0..3 {
                let parked = automatic_request(&mut browser, kind, revisions);
                assert_eq!(parked.pending_generation(), None);
                assert!(parked.into_read().is_none());
            }
            assert!(other_ticket.is_current());
            assert!(browser.playlist_read_current(&other_read, revisions));
            let current = QueryRevisions {
                library: 1,
                playlist: 1,
                ..revisions
            };
            assert!(
                automatic_request(&mut browser, kind, current)
                    .into_read()
                    .is_some()
            );
        }
    }
}

#[test]
fn unexpected_payload_is_terminal_for_each_kind_and_existing_retry_recovers() {
    for kind in [
        ViewRequestKind::Summaries,
        ViewRequestKind::Entries,
        ViewRequestKind::Selection,
    ] {
        let mut browser = PlaylistModel::default();
        let revisions = QueryRevisions {
            library: 7,
            playlist: 7,
            ..Default::default()
        };
        browser.select_playlist(1, "one".into(), 0, Instant::now());
        let (read, _) = automatic_request(&mut browser, kind, revisions)
            .into_read()
            .unwrap();
        let message = browser
            .complete_playlist_read(
                &read,
                revisions,
                QueryResponse {
                    // An abnormal variant has no usable payload stamp.
                    revisions: QueryRevisions::default(),
                    result: Ok(ViewResponse::Track(None)),
                },
            )
            .expect("unexpected payload must fail");
        assert!(!browser.view_pending(kind));
        assert!(
            automatic_request(&mut browser, kind, revisions)
                .into_read()
                .is_none()
        );
        let retry = match kind {
            ViewRequestKind::Summaries => {
                assert_eq!(
                    browser.playlists.summaries().rows.error(0),
                    Some(message.as_str())
                );
                browser.retry_playlist_summaries(20, revisions)
            }
            ViewRequestKind::Entries => {
                assert_eq!(
                    browser.playlists.entries().rows.error(0),
                    Some(message.as_str())
                );
                browser.retry_playlist_entries(20, revisions)
            }
            ViewRequestKind::Selection => {
                let (key, error) = browser.playlist_lookup_failure().unwrap();
                assert_eq!(error, message);
                browser.retry_playlist_lookup(key, revisions)
            }
        };
        let (retry, _) = retry.into_read().unwrap();
        let result = match kind {
            ViewRequestKind::Summaries => ViewResponse::PlaylistSummaries(Page {
                total: 1,
                rows: vec![summary(1, 0)],
            }),
            ViewRequestKind::Entries => ViewResponse::PlaylistEntries(Page {
                total: 0,
                rows: Vec::new(),
            }),
            ViewRequestKind::Selection => ViewResponse::PlaylistSummary(Some(summary(1, 0))),
        };
        assert_eq!(
            browser.complete_playlist_read(
                &retry,
                revisions,
                QueryResponse {
                    revisions,
                    result: Ok(result)
                },
            ),
            None
        );
        assert!(!browser.view_pending(kind));
        assert_eq!(browser.playlist_lookup_failure(), None);
    }
}
