use rivu_ui::StatusKind;

use super::{Busy, DuplicateReview, Member, ReviewFeedback, TaskReadOutcome};
use rivu_protocol::{
    model::{Command, DuplicateMember, Page, RelocationPhase, RelocationTaskStatus, Track},
    response::{QueryResponse, QueryRevisions, TaskLookup, TaskOutcome, ViewResponse},
};
use std::time::Instant;

#[test]
fn retained_pager_cannot_rebind_to_another_group_or_review() {
    let revisions = QueryRevisions::default();
    let mut review = review();
    let epoch = review.epoch;
    let generation = review.members_projection.generation();
    assert!(review.select_group("replacement", revisions, Instant::now()));
    assert!(!review.change_page(false, epoch, generation, 8, revisions, Instant::now()));
    assert_eq!(review.fingerprint.as_deref(), Some("replacement"));
    assert_eq!(review.members_offset, 0);
    load_members(&mut review, revisions);

    let generation = review.members_projection.generation();
    assert!(review.change_page(false, epoch, generation, 8, revisions, Instant::now()));
    assert_eq!(review.members_offset, 8);
    assert!(!review.change_page(false, epoch, generation, 16, revisions, Instant::now()));
    assert_eq!(review.members_offset, 8);

    let generation = review.members_projection.generation();
    review.close();
    review.open(revisions, Instant::now());
    load_groups(&mut review, revisions);
    assert!(review.select_group("replacement", revisions, Instant::now()));
    assert!(!review.change_page(false, epoch, generation, 8, revisions, Instant::now()));
    assert_eq!(review.members_offset, 0);
    load_members(&mut review, revisions);
    let current_epoch = review.epoch;
    let generation = review.members_projection.generation();
    assert!(review.change_page(
        false,
        current_epoch,
        generation,
        8,
        revisions,
        Instant::now()
    ));
    assert_eq!(review.members_offset, 8);
}

#[test]
fn retained_group_pager_cannot_advance_a_refreshed_projection() {
    let mut review = review();
    let revisions = QueryRevisions::default();
    let epoch = review.epoch;
    let generation = review.groups_projection.generation();
    let changed = QueryRevisions {
        duplicate_groups: 1,
        ..revisions
    };
    review.sync_queries(changed, Instant::now());
    assert!(!review.change_page(true, epoch, generation, 12, changed, Instant::now()));
    assert_eq!(review.groups_offset, 0);
    let current_generation = review.groups_projection.generation();
    assert!(!review.change_page(true, epoch, current_generation, 12, changed, Instant::now()));
    load_groups(&mut review, changed);
    let generation = review.groups_projection.generation();
    assert!(review.change_page(true, epoch, generation, 12, changed, Instant::now()));
    assert_eq!(review.groups_offset, 12);
}

#[test]
fn obsolete_review_reads_park_quietly_and_reopen_for_retry_or_revision() {
    use rivu_protocol::response::QueryError;
    for members in [false, true] {
        for explicit in [false, true] {
            for error in [QueryError::RevisionChanged, QueryError::Cancelled] {
                let mut review = review();
                let revisions = QueryRevisions::default();
                let old = if members {
                    review.request_members("fingerprint".into(), 0, revisions, Instant::now());
                    let (read, _) = review.begin_members().unwrap();
                    review.members_worker_finished();
                    assert!(review.accept_members(
                        read.epoch,
                        &read.query,
                        read.generation,
                        (
                            QueryResponse {
                                revisions,
                                result: Err(error.clone())
                            },
                            Vec::new(),
                            Vec::new(),
                        ),
                        revisions,
                        Instant::now(),
                    ));
                    read
                } else {
                    review.request_groups(0, revisions, Instant::now());
                    let read = review.begin_groups().unwrap();
                    review.groups_worker_finished();
                    assert!(review.accept_groups(
                        read.epoch,
                        &read.query,
                        read.generation,
                        QueryResponse {
                            revisions,
                            result: Err(error.clone())
                        },
                        revisions,
                        Instant::now(),
                    ));
                    read
                };
                assert!(review.feedback.is_none());
                assert!(!old.ticket.is_current());
                for _ in 0..3 {
                    assert!(!review.sync_queries(revisions, Instant::now()));
                    assert!(review.begin_groups().is_none());
                    assert!(review.begin_members().is_none());
                }
                let current = if explicit {
                    if members {
                        review.request_members("fingerprint".into(), 0, revisions, Instant::now());
                    } else {
                        review.request_groups(0, revisions, Instant::now());
                    }
                    revisions
                } else {
                    let current = QueryRevisions {
                        duplicate_groups: 1,
                        duplicate_members: 1,
                        ..revisions
                    };
                    review.sync_queries(current, Instant::now());
                    current
                };
                if members {
                    let (next, _) = review.begin_members().unwrap();
                    assert!(!review.accept_members(
                        old.epoch,
                        &old.query,
                        old.generation,
                        (
                            QueryResponse {
                                revisions,
                                result: Err(error.clone())
                            },
                            Vec::new(),
                            Vec::new()
                        ),
                        current,
                        Instant::now(),
                    ));
                    review.members_worker_finished();
                    assert!(review.accept_members(
                        next.epoch,
                        &next.query,
                        next.generation,
                        (
                            QueryResponse {
                                revisions: current,
                                result: Ok(ViewResponse::DuplicateReviewMembers {
                                    page: Page {
                                        total: 0,
                                        rows: Vec::new()
                                    },
                                    selected: Vec::new()
                                })
                            },
                            Vec::new(),
                            Vec::new(),
                        ),
                        current,
                        Instant::now(),
                    ));
                    assert!(review.members_current);
                } else {
                    let next = review.begin_groups().unwrap();
                    assert!(!review.accept_groups(
                        old.epoch,
                        &old.query,
                        old.generation,
                        QueryResponse {
                            revisions,
                            result: Err(error.clone())
                        },
                        current,
                        Instant::now(),
                    ));
                    review.groups_worker_finished();
                    assert!(review.accept_groups(
                        next.epoch,
                        &next.query,
                        next.generation,
                        QueryResponse {
                            revisions: current,
                            result: Ok(ViewResponse::DuplicateGroups(Page {
                                total: 0,
                                rows: Vec::new()
                            }))
                        },
                        current,
                        Instant::now(),
                    ));
                    assert_eq!(review.groups.as_ref().unwrap().total, 0);
                }
                assert!(review.feedback.is_none());
            }
        }
    }
}

#[test]
fn bitrate_change_reloads_only_members_preserving_choices_counts_and_worker_gates() {
    let mut review = ready_review();
    review.request_groups(12, QueryRevisions::default(), Instant::now());
    review.request_members(
        "fingerprint".into(),
        8,
        QueryRevisions::default(),
        Instant::now(),
    );
    review.groups = Some(Page {
        total: 24,
        rows: Vec::new(),
    });
    review.members_total = 32;
    let groups = review.begin_groups().unwrap();
    let (members, _) = review.begin_members().unwrap();
    let revisions = QueryRevisions {
        bitrate: 1,
        ..Default::default()
    };
    review.sync_queries(revisions, Instant::now());
    review.sync_queries(revisions, Instant::now());
    assert!(review.members.is_empty());
    assert!(review.source.is_none());
    assert!(review.target.is_none());
    assert_eq!(review.selection_ids(), (Some(1), Some(2)));
    assert_eq!(review.groups.as_ref().unwrap().total, 24);
    assert_eq!(review.groups_offset, 12);
    assert_eq!(review.members_offset, 8);
    assert_eq!(review.members_total, 32);
    assert_eq!(review.groups_projection.generation(), groups.generation);
    assert!(!review.groups_dirty);
    assert!(review.groups_pending);
    assert!(review.begin_members().is_none());
    assert!(!review.can_relocate());
    let response = QueryResponse {
        revisions: QueryRevisions::default(),
        result: Ok(ViewResponse::DuplicateReviewMembers {
            page: Page {
                total: 32,
                rows: vec![member(1, true).value],
            },
            selected: Vec::new(),
        }),
    };
    review.members_worker_finished();
    assert!(!review.accept_members(
        members.epoch,
        &members.query,
        members.generation,
        (response, vec![Some(false)], Vec::new()),
        revisions,
        Instant::now(),
    ));
    assert!(review.members.is_empty());
    assert_eq!(review.selection_ids(), (Some(1), Some(2)));
    let (retry, ids) = review.begin_members().unwrap();
    assert_ne!(retry.generation, members.generation);
    assert_eq!(ids, vec![1, 2]);
    assert!(review.groups_pending);
}

#[test]
fn combined_payload_and_reference_refresh_retires_choices_until_reloaded() {
    let mut review = ready_review();
    review.request_members(
        "fingerprint".into(),
        0,
        QueryRevisions::default(),
        Instant::now(),
    );
    let (read, _) = review.begin_members().unwrap();
    assert!(review.sync_queries(
        QueryRevisions {
            bitrate: 1,
            queue: 1,
            duplicate_members: 1,
            ..Default::default()
        },
        Instant::now()
    ));
    assert!(review.source.is_none() && review.target.is_none());
    assert_eq!(review.selection_ids(), (Some(1), Some(2)));
    assert!(!review.can_relocate());
    assert!(review.members_pending);
    assert!(review.begin_members().is_none());
    review.members_worker_finished();
    let (next, selected) = review.begin_members().unwrap();
    assert_ne!(next.generation, read.generation);
    assert_eq!(selected, vec![1, 2]);
}

#[test]
fn duplicate_selection_timeout_disables_actions_and_cannot_restore_old_selection() {
    let revisions = QueryRevisions::default();
    let mut review = ready_review();
    review.request_members("fingerprint".into(), 8, revisions, Instant::now());
    let (read, selected_ids) = review.begin_members().unwrap();
    assert_eq!(selected_ids, vec![1, 2]);
    // The page and off-page selection lookup share one owner and physical
    // gate; a timeout in either query invalidates the entire publication.
    assert!(review.timeout_members(
        read.epoch,
        &read.query,
        read.generation,
        timeout_response(),
        revisions,
    ));
    assert!(!review.members_loading);
    assert!(!review.members_current);
    assert!(!review.can_relocate());
    assert!(review.submit(true).is_none());
    review.request_members("new group".into(), 0, revisions, Instant::now());
    review.feedback = Some(ReviewFeedback::ReadFailed("new selection error".into()));
    assert!(review.begin_members().is_none());
    review.members_worker_finished();
    assert!(review.source.is_none());
    assert!(review.target.is_none());
    assert!(review.members.is_empty());
    assert!(matches!(
        &review.feedback,
        Some(ReviewFeedback::ReadFailed(error)) if error == "new selection error"
    ));
    let (latest, selected_ids) = review.begin_members().unwrap();
    assert_ne!(latest.generation, read.generation);
    assert!(selected_ids.is_empty());
}

fn timeout_response() -> QueryResponse {
    QueryResponse {
        revisions: QueryRevisions::default(),
        result: Err(rivu_protocol::response::QueryError::Message(
            "timed out".into(),
        )),
    }
}

#[gpui::test]
fn superseded_review_reads_handoff_during_debounce_but_stop_on_dismiss(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::AppContext as _;

    let directory = tempfile::tempdir().unwrap();
    let runtime = crate::test_support::CoreRuntime::start_quiet(directory.path());
    let context = super::FeatureContext::for_test(runtime.handle.clone());
    let owner = cx.new(|cx| super::Duplicates::new(context, cx));
    owner.update(cx, |this, cx| {
        this.open(cx);
        this.request_duplicate_members("first".into(), 0, cx);
    });
    cx.run_until_parked();
    owner.update(cx, |this, cx| {
        this.request_duplicate_groups(12, cx);
        this.request_duplicate_members("next".into(), 0, cx);
        let review = &this.duplicate_review;
        assert!(review.groups_dirty && review.members_dirty);
    });
    cx.executor().advance_clock(super::DUPLICATE_DEBOUNCE);
    cx.run_until_parked();
    owner.update(cx, |this, cx| {
        let review = &this.duplicate_review;
        assert_eq!(review.groups_offset, 12);
        assert_eq!(review.fingerprint.as_deref(), Some("next"));
        assert!(review.groups_loading && !review.groups_dirty);
        assert!(review.members_loading && !review.members_dirty);
        this.dismiss(cx);
    });
    cx.executor().advance_clock(super::DUPLICATE_DEBOUNCE);
    cx.run_until_parked();
    owner.update(cx, |this, _| {
        let review = &this.duplicate_review;
        assert!(!review.groups_pending && !review.members_pending);
        assert!(!review.groups_loading && !review.members_loading);
        assert!(review.visible_feedback().is_none());
    });
}

#[test]
fn duplicate_timeout_stops_loading_without_releasing_either_read_gate() {
    let revisions = QueryRevisions {
        duplicate_groups: 9,
        duplicate_members: 11,
        ..Default::default()
    };
    let mut review = review();
    let (groups, members) = start_reads(&mut review, revisions);
    // Timeout responses do not carry the query's revision stamp. Ownership
    // comes from the captured read and the current GUI snapshot instead.
    assert!(review.timeout_groups(
        groups.epoch,
        &groups.query,
        groups.generation,
        timeout_response(),
        revisions,
    ));
    assert!(review.timeout_members(
        members.epoch,
        &members.query,
        members.generation,
        timeout_response(),
        revisions,
    ));
    assert!(!review.groups_loading);
    assert!(!review.members_loading);
    assert!(review.groups_failed);
    assert!(review.members_failed);
    assert!(!review.members_current);
    review.request_groups(12, revisions, Instant::now());
    review.request_members("latest".into(), 8, revisions, Instant::now());
    review.feedback = Some(ReviewFeedback::ReadFailed("newer error".into()));
    assert!(review.begin_groups().is_none());
    assert!(review.begin_members().is_none());
    review.groups_worker_finished();
    review.members_worker_finished();
    assert!(matches!(
        &review.feedback,
        Some(ReviewFeedback::ReadFailed(error)) if error == "newer error"
    ));
    assert!(review.groups.is_none());
    assert!(review.members.is_empty());
    let latest_groups = review.begin_groups().unwrap();
    let (latest_members, _) = review.begin_members().unwrap();
    assert_ne!(latest_groups.generation, groups.generation);
    assert_ne!(latest_members.generation, members.generation);
}

#[test]
fn obsolete_duplicate_timeout_preserves_new_demand_and_feedback() {
    let revisions = QueryRevisions::default();
    let mut review = review();
    let (groups, members) = start_reads(&mut review, revisions);
    review.close();
    review.open(revisions, Instant::now());
    review.request_members("latest".into(), 0, revisions, Instant::now());
    review.feedback = Some(ReviewFeedback::ReadFailed("newer error".into()));
    assert!(!review.timeout_groups(
        groups.epoch,
        &groups.query,
        groups.generation,
        timeout_response(),
        revisions,
    ));
    assert!(!review.timeout_members(
        members.epoch,
        &members.query,
        members.generation,
        timeout_response(),
        revisions,
    ));
    assert!(!review.groups_failed);
    assert!(!review.members_failed);
    assert!(review.groups_dirty);
    assert!(review.members_dirty);
    assert!(review.begin_groups().is_none());
    assert!(review.begin_members().is_none());
    review.groups_worker_finished();
    review.members_worker_finished();
    assert!(matches!(
        &review.feedback,
        Some(ReviewFeedback::ReadFailed(error)) if error == "newer error"
    ));
    assert!(review.begin_groups().is_some());
    assert!(review.begin_members().is_some());
}

#[test]
fn action_failure_takes_priority_over_stale_query_error() {
    let (mut review, epoch) = active_relocation(7);
    review.groups_error = Some(ReviewFeedback::Localized(
        "gl-duplicate-response",
        StatusKind::Error,
    ));
    assert!(review.accept_ack(epoch, false, &ack(false, None)));
    assert!(matches!(
        review.visible_feedback(),
        Some(ReviewFeedback::Text(message, StatusKind::Error)) if message == "action failed"
    ));
}

#[test]
fn active_task_errors_take_priority_over_query_errors_until_completion() {
    let mut review = ready_review();
    let revisions = QueryRevisions::default();
    review.request_groups(0, revisions, Instant::now());
    let groups = review.begin_groups().unwrap();
    review.confirm(true);
    let (epoch, _) = review.submit(false).unwrap();
    assert!(review.accept_ack(epoch, false, &ack(true, Some(7))));
    assert!(review.timeout_groups(
        groups.epoch,
        &groups.query,
        groups.generation,
        timeout_response(),
        revisions,
    ));
    let epoch = review.begin_task_read(7).unwrap();
    assert!(review.timeout_task_read(epoch, 7, "task timed out"));
    assert!(matches!(
        review.visible_feedback(),
        Some(ReviewFeedback::ReadFailed(message)) if message == "task timed out"
    ));
    review.accept_cancel(7, Err(anyhow::anyhow!("cancel failed")));
    assert!(matches!(
        review.visible_feedback(),
        Some(ReviewFeedback::Text(message, StatusKind::Error)) if message == "cancel failed"
    ));
    review.accept_cancel(7, Ok(()));
    assert!(matches!(
        review.visible_feedback(),
        Some(ReviewFeedback::ReadFailed(message)) if message == "task timed out"
    ));
    assert!(review.accept_task(&task(7, RelocationPhase::Completed)));
    assert!(matches!(
        review.visible_feedback(),
        Some(ReviewFeedback::Text(message, StatusKind::Error)) if message == "timed out"
    ));
}

#[test]
fn retained_timeout_reports_once_and_late_success_only_retires() {
    let mut review = ready_review();
    review.busy = Some(Busy::Relocating(7));
    let epoch = review.begin_task_read(7).unwrap();
    assert!(review.timeout_task_read(epoch, 7, "timed out"));
    assert_eq!(review.task_id(), Some(7));
    assert_eq!(review.cancellable_task(), Some(7));
    assert!(review.task_query_pending);
    assert!(matches!(
        &review.feedback,
        Some(ReviewFeedback::ReadFailed(_))
    ));
    review.busy = Some(Busy::Relocating(8));
    review.feedback = Some(ReviewFeedback::ReadFailed("newer error".into()));
    assert!(review.begin_task_read(8).is_none());
    assert!(matches!(
        review.accept_task_read(epoch, 7, task_response(7, RelocationPhase::Completed), true),
        TaskReadOutcome::Ignored
    ));
    assert_eq!(review.task_id(), Some(8));
    assert!(matches!(
        &review.feedback,
        Some(ReviewFeedback::ReadFailed(error)) if error == "newer error"
    ));
    assert_eq!(review.begin_task_read(8), Some(epoch));
    review.close();
    review.open(QueryRevisions::default(), Instant::now());
    review.busy = Some(Busy::Relocating(9));
    review.feedback = Some(ReviewFeedback::ReadFailed("latest error".into()));
    assert!(!review.timeout_task_read(epoch, 8, "timed out"));
    assert!(matches!(
        review.accept_task_read(epoch, 8, task_response(8, RelocationPhase::Completed), true),
        TaskReadOutcome::Ignored
    ));
    assert_eq!(review.task_id(), Some(9));
    assert!(matches!(
        &review.feedback,
        Some(ReviewFeedback::ReadFailed(error)) if error == "latest error"
    ));
    assert!(review.begin_task_read(9).is_some());
}

#[gpui::test]
fn retained_read_completion_hands_off_only_superseded_open_demand(cx: &mut gpui::TestAppContext) {
    use gpui::AppContext as _;

    let directory = tempfile::tempdir().unwrap();
    let runtime = crate::test_support::CoreRuntime::start_quiet(directory.path());
    let context = super::FeatureContext::for_test(runtime.handle.clone());
    for (reopen, closed, failed) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (false, false, true),
    ] {
        let owner = cx.new(|cx| super::Duplicates::new(context.clone(), cx));
        owner.update(cx, |this, cx| {
            this.duplicate_review = ready_review();
            this.duplicate_review.busy = Some(Busy::Relocating(7));
            let epoch = this.duplicate_review.begin_task_read(7).unwrap();
            if reopen {
                this.duplicate_review.close();
                this.duplicate_review
                    .open(QueryRevisions::default(), cx.background_executor().now());
                this.duplicate_review.busy = Some(Busy::Relocating(8));
                // Demand arrives while the old physical query owns the gate.
                this.request_retained_relocation(8, cx);
                assert!(this.duplicate_review.task_query_pending);
            }
            if closed {
                this.duplicate_review.close();
            }
            let response = if failed {
                Err(anyhow::anyhow!("read failed"))
            } else {
                task_response(7, RelocationPhase::Verifying)
            };
            this.finish_retained_relocation(epoch, 7, response, false, cx);
            assert_eq!(this.duplicate_review.task_query_pending, reopen && !closed);
            if reopen && !closed {
                assert_eq!(this.duplicate_review.task_id(), Some(8));
                // The real completion consumer already reserved the new read;
                // another demand cannot create a second physical worker.
                assert!(this.duplicate_review.begin_task_read(8).is_none());
            }
        });
    }
}

fn review() -> DuplicateReview {
    let mut review = DuplicateReview {
        open: true,
        epoch: 4,
        fingerprint: Some("fingerprint".into()),
        ..Default::default()
    };
    review.sync_queries(QueryRevisions::default(), Instant::now());
    review.groups_dirty = false;
    review.members_dirty = false;
    review.members_current = true;
    review
}

fn load_groups(review: &mut DuplicateReview, revisions: QueryRevisions) {
    let read = review.begin_groups().unwrap();
    review.groups_worker_finished();
    assert!(review.accept_groups(
        read.epoch,
        &read.query,
        read.generation,
        QueryResponse {
            revisions,
            result: Ok(ViewResponse::DuplicateGroups(Page {
                total: 24,
                rows: Vec::new()
            })),
        },
        revisions,
        Instant::now(),
    ));
}

fn load_members(review: &mut DuplicateReview, revisions: QueryRevisions) {
    let (read, _) = review.begin_members().unwrap();
    review.members_worker_finished();
    assert!(review.accept_members(
        read.epoch,
        &read.query,
        read.generation,
        (
            QueryResponse {
                revisions,
                result: Ok(ViewResponse::DuplicateReviewMembers {
                    page: Page {
                        total: 24,
                        rows: Vec::new()
                    },
                    selected: Vec::new(),
                }),
            },
            Vec::new(),
            Vec::new(),
        ),
        revisions,
        Instant::now(),
    ));
}

fn member(id: i64, missing: bool) -> Member {
    Member {
        value: DuplicateMember {
            track: Track {
                id,
                path: format!("/music/{id}.wav").into(),
                fingerprint: Some("fingerprint".into()),
                cue: None,
                title: String::new(),
                artist: String::new(),
                album: String::new(),
                duration: None,
                codec: String::new(),
                channels: 0,
                sample_rate: 0,
                bitrate_bps: None,
                bitrate_exact: false,
                track_number: None,
                disc_number: None,
                bits_per_sample: None,
                release_date: None,
                replaygain_track_gain: None,
                favorite: false,
                decoder_hint: Default::default(),
                missing,
                play_count: 0,
                last_played: None,
            },
            file_size: 100,
            modified_ns: 1,
            playlist_references: 0,
            queue_references: 0,
            independent: false,
        },
        exists: Some(!missing),
    }
}

#[test]
fn refresh_and_close_reopen_reject_old_results_without_releasing_workers() {
    let mut review = review();
    let revisions = QueryRevisions::default();
    let (groups, members) = start_reads(&mut review, revisions);
    assert!(review.accepts_groups(groups.epoch, &groups.query, groups.generation, revisions));
    assert!(review.accepts_members(members.epoch, &members.query, members.generation, revisions));
    assert!(review.reset(revisions, Instant::now()));
    assert!(review.groups_loading);
    assert!(review.members_loading);
    assert!(!review.accepts_groups(groups.epoch, &groups.query, groups.generation, revisions));
    assert!(!review.accepts_members(members.epoch, &members.query, members.generation, revisions));
    assert_eq!(review.close(), None);
    assert_eq!(review.open(revisions, Instant::now()), None);
    review.request_members("fingerprint".into(), 0, revisions, Instant::now());
    assert!(!review.accepts_groups(
        groups.epoch,
        &groups.query,
        review.groups_projection.generation(),
        revisions
    ));
    assert!(!review.accepts_members(
        members.epoch,
        &members.query,
        review.members_projection.generation(),
        revisions
    ));
    assert!(review.begin_groups().is_none());
    assert!(review.begin_members().is_none());
    review.groups_worker_finished();
    review.members_worker_finished();
    assert!(review.begin_groups().is_some());
    assert!(review.begin_members().is_some());
}

#[test]
fn group_validity_is_independent_of_metadata_and_member_reference_refreshes() {
    for revisions in [
        QueryRevisions {
            library: 1,
            ..Default::default()
        },
        QueryRevisions {
            duplicate_members: 1,
            ..Default::default()
        },
        QueryRevisions {
            queue: 1,
            ..Default::default()
        },
    ] {
        let mut review = review();
        review.groups = Some(Page {
            total: 1,
            rows: Vec::new(),
        });
        let groups_generation = review.groups_projection.generation();
        let groups_query = review.groups_query();
        assert!(review.sync_queries(revisions, Instant::now()));
        assert!(review.groups.is_some());
        assert!(!review.groups_dirty);
        assert!(review.members_dirty);
        assert!(review.accepts_groups(4, &groups_query, groups_generation, revisions));
    }
}

#[test]
fn reference_refresh_preserves_choices_but_rechecks_target_state() {
    let mut review = review();
    let source = member(1, true);
    let mut target = member(2, false);
    review.source = Some(source.value.clone());
    review.target = Some(target.value.clone());
    review.confirming = true;
    review.members_current = true;
    assert!(review.can_relocate());
    assert!(review.sync_queries(
        QueryRevisions {
            duplicate_members: 1,
            queue: 1,
            ..Default::default()
        },
        Instant::now()
    ));
    assert_eq!(review.source.as_ref().unwrap().track.id, 1);
    assert_eq!(review.target.as_ref().unwrap().track.id, 2);
    assert!(!review.can_relocate());
    review.members = vec![source];
    target.value.playlist_references = 1;
    target.value.queue_references = 2;
    review.reconcile_selection(&[target]);
    assert_eq!(review.source.as_ref().unwrap().track.id, 1);
    let target = review.target.as_ref().unwrap();
    assert_eq!(target.track.id, 2);
    assert_eq!(target.playlist_references, 1);
    assert_eq!(target.queue_references, 2);
    assert!(!review.can_relocate());
    assert!(!review.confirming);
    let target = member(2, false);
    review.reconcile_selection(&[target]);
    assert_eq!(review.target.as_ref().unwrap().track.id, 2);
    assert!(review.can_relocate());
}

#[test]
fn accepted_facts_clear_ineligible_absent_or_unknown_selections() {
    for invalid in [
        None,
        Some(Member {
            exists: None,
            ..member(1, true)
        }),
        Some(Member {
            exists: Some(true),
            ..member(1, true)
        }),
        Some(member(1, false)),
        Some({
            let mut member = member(1, true);
            member.value.independent = true;
            member
        }),
    ] {
        let mut review = review();
        review.source = Some(member(1, true).value);
        review.target = Some(member(2, false).value);
        review.members = vec![member(2, false)];
        review.reconcile_selection(&invalid.into_iter().collect::<Vec<_>>());
        assert!(review.source.is_none());
        assert_eq!(review.target.as_ref().unwrap().track.id, 2);
    }
    let mut review = review();
    review.source = Some(member(1, true).value);
    review.target = Some(member(2, false).value);
    let mut target = member(2, false);
    target.value.independent = true;
    review.members = vec![member(1, true), target];
    review.reconcile_selection(&[]);
    assert!(review.source.is_some());
    assert!(review.target.is_none());
}

#[test]
fn unchanged_reconciliation_does_not_retry_failed_pages() {
    let mut review = review();
    review.groups_failed = true;
    review.members_failed = true;
    assert!(!review.sync_queries(QueryRevisions::default(), Instant::now()));
    assert!(review.groups_failed);
    assert!(review.members_failed);
    assert!(!review.groups_dirty);
    assert!(!review.members_dirty);
}

fn start_reads(
    review: &mut DuplicateReview,
    revisions: QueryRevisions,
) -> (super::ReviewRead, super::ReviewRead) {
    review.request_groups(0, revisions, Instant::now());
    review.request_members("fingerprint".into(), 0, revisions, Instant::now());
    let groups = review.begin_groups().unwrap();
    let (members, _) = review.begin_members().unwrap();
    (groups, members)
}

#[track_caller]
fn active_relocation(id: u64) -> (DuplicateReview, u64) {
    let mut review = ready_review();
    review.confirm(true);
    let (epoch, _) = review.submit(false).unwrap();
    assert!(review.accept_ack(epoch, false, &ack(true, Some(id))));
    (review, epoch)
}

fn ready_review() -> DuplicateReview {
    let mut review = review();
    review.members = vec![member(1, true), member(2, false)];
    review.members_current = true;
    assert!(review.select_member(1, true));
    assert!(review.select_member(2, false));
    review
}

fn ack(ok: bool, relocation_id: Option<u64>) -> crate::frontend::CommandDelivery {
    use crate::frontend::{CommandDelivery, CommandObservation};
    use rivu_protocol::wire::{CommandOutcome, CommandOutput, CommandReceipt, CommandReply};

    let outcome = if ok {
        CommandOutcome::Succeeded(
            relocation_id.map_or(CommandOutput::None, CommandOutput::Relocation),
        )
    } else {
        CommandOutcome::Failed {
            error: "action failed".into(),
            source_tags: None,
        }
    };
    CommandDelivery {
        result: Ok(CommandReply::Receipt(CommandReceipt {
            revision: 0,
            outcome,
        })),
        observation: CommandObservation::Refreshed,
    }
}

fn task(id: u64, phase: RelocationPhase) -> RelocationTaskStatus {
    RelocationTaskStatus {
        id,
        source_id: 1,
        target_id: 2,
        phase,
        error: None,
    }
}

fn task_response(id: u64, phase: RelocationPhase) -> anyhow::Result<TaskLookup> {
    Ok(TaskLookup::Found(TaskOutcome::Relocation(task(id, phase))))
}

#[test]
fn submission_requires_current_confirmed_choices_and_serializes_actions() {
    let mut review = ready_review();
    assert!(review.submit(false).is_none());
    assert!(review.confirm(true));
    review.sync_queries(
        QueryRevisions {
            duplicate_members: 1,
            ..Default::default()
        },
        Instant::now(),
    );
    assert!(review.submit(false).is_none());
    assert!(review.submit(true).is_none());
    review.members = vec![member(1, true), member(2, false)];
    review.reconcile_selection(&[]);
    assert!(review.confirm(true));
    let (epoch, command) = review.submit(false).unwrap();
    assert_eq!(epoch, review.epoch);
    assert!(matches!(
        command,
        Command::RelocateTrack {
            source_id: 1,
            target_id: 2
        }
    ));
    assert!(review.busy == Some(Busy::Starting));
    assert!(!review.confirming);
    assert!(review.submit(true).is_none());
    assert!(!review.select_member(2, false));
    assert!(!review.reset(QueryRevisions::default(), Instant::now()));
}

#[test]
fn late_start_ack_is_rejected_without_touching_the_reopened_review() {
    let mut review = ready_review();
    review.confirm(true);
    let (epoch, _) = review.submit(false).unwrap();
    // Starting has no Core task ID yet: the async host must cancel the ID
    // from an acknowledgement rejected below, even if the entity was dropped.
    assert_eq!(review.close(), None);
    review.open(QueryRevisions::default(), Instant::now());
    let late_ack = ack(true, Some(7));
    assert!(!review.accept_ack(epoch, false, &late_ack));
    assert!(review.busy.is_none());
    assert!(review.feedback.is_none());
    assert!(!review.accept_task(&task(7, RelocationPhase::Completed)));
}

#[test]
fn accepted_ack_cancellation_and_terminal_status_keep_core_task_identity() {
    let (mut review, _) = active_relocation(7);
    assert_eq!(review.cancellable_task(), Some(7));
    review.accept_cancel(7, Err(anyhow::anyhow!("send failed")));
    assert_eq!(review.cancellable_task(), Some(7));
    assert!(matches!(
        review.visible_feedback(),
        Some(ReviewFeedback::Text(message, StatusKind::Error)) if message == "send failed"
    ));
    review.accept_cancel(7, Ok(()));
    assert!(review.visible_feedback().is_none());
    assert!(review.busy == Some(Busy::Cancelling(7)));
    assert_eq!(review.cancellable_task(), None);
    assert!(!review.accept_task(&task(8, RelocationPhase::Completed)));
    assert!(!review.accept_task(&task(7, RelocationPhase::Verifying)));
    // Cancellation is an intent, not a terminal fact: Core may finish first.
    assert!(review.accept_task(&task(7, RelocationPhase::Completed)));
    assert!(review.busy.is_none());
    assert!(!review.accept_task(&task(7, RelocationPhase::Cancelled)));
}

#[test]
fn committed_relocation_refresh_failure_warns_in_existing_feedback() {
    let (mut review, _) = active_relocation(7);
    let mut completed = task(7, RelocationPhase::Completed);
    completed.error = Some("Relocation committed; refreshing views failed: unavailable".into());
    assert!(review.accept_task(&completed));
    assert!(review.busy.is_none());
    let revisions = QueryRevisions::default();
    let (groups, members) = start_reads(&mut review, revisions);
    assert!(review.timeout_groups(
        groups.epoch,
        &groups.query,
        groups.generation,
        timeout_response(),
        revisions,
    ));
    assert!(review.timeout_members(
        members.epoch,
        &members.query,
        members.generation,
        timeout_response(),
        revisions,
    ));
    review.members_worker_finished();
    review.groups_worker_finished();
    let now = Instant::now();
    review.request_members("fingerprint".into(), 0, revisions, now);
    load_member_pair(&mut review, revisions, now);
    assert!(matches!(
        review.visible_feedback(),
        Some(ReviewFeedback::Text(_, StatusKind::Error))
    ));
    review.request_groups(0, revisions, now);
    load_groups(&mut review, revisions);
    assert!(matches!(
        review.visible_feedback(),
        Some(ReviewFeedback::Text(detail, StatusKind::Info))
            if detail.contains(completed.error.as_deref().unwrap())
    ));
}

#[test]
fn close_and_replace_return_only_known_core_tasks_for_cancellation() {
    for replacing in [false, true] {
        for cancelling in [false, true] {
            let (mut review, epoch) = active_relocation(7);
            if cancelling {
                review.accept_cancel(7, Ok(()));
            }
            let cancel = if replacing {
                review.open(QueryRevisions::default(), Instant::now())
            } else {
                review.close()
            };
            assert_eq!(cancel, Some(7));
            assert_ne!(review.epoch, epoch);
            assert!(review.busy.is_none());
            assert_eq!(review.open, replacing);
        }
    }
}

#[test]
fn ack_failure_missing_task_and_keep_refresh_release_only_their_gates() {
    for ok in [false, true] {
        let mut review = ready_review();
        review.confirm(true);
        let (epoch, _) = review.submit(false).unwrap();
        assert!(review.accept_ack(epoch, false, &ack(ok, None)));
        assert!(review.busy.is_none());
    }
    let mut review = ready_review();
    let (epoch, command) = review.submit(true).unwrap();
    assert!(matches!(
        command,
        Command::KeepTrackIndependent { track_id: 2 }
    ));
    assert!(review.accept_ack(epoch, true, &ack(true, None)));
    assert!(review.busy == Some(Busy::Keeping));
    review.request_groups(0, QueryRevisions::default(), Instant::now());
    assert!(review.begin_groups().is_none());
    review.finish_ack_refresh();
    assert!(review.busy.is_none());
    assert!(review.begin_groups().is_some());
}

#[gpui::test]
fn unavailable_observation_finishes_without_rearming_cached_members(cx: &mut gpui::TestAppContext) {
    use crate::frontend::{CommandDelivery, CommandObservation};
    use gpui::AppContext as _;

    let directory = tempfile::tempdir().unwrap();
    let mut runtime = crate::test_support::CoreRuntime::start_quiet(directory.path());
    let context = super::FeatureContext::for_test(runtime.handle.clone());
    runtime.disconnect_frontend();
    for independent in [false, true] {
        for replaced in [false, true] {
            let owner = cx.new(|cx| super::Duplicates::new(context.clone(), cx));
            owner.update(cx, |this, cx| {
                this.duplicate_review = ready_review();
                this.duplicate_review.confirm(true);
                let (epoch, _) = this.duplicate_review.submit(independent).unwrap();
                if replaced {
                    this.duplicate_review.close();
                    this.duplicate_review = ready_review();
                    this.duplicate_review.epoch = epoch.wrapping_add(1);
                    this.duplicate_review.busy = Some(Busy::Keeping);
                }
                assert!(!this.finish_duplicate_action(
                    epoch,
                    independent,
                    CommandDelivery {
                        result: ack(true, (!independent).then_some(7)).result,
                        observation: CommandObservation::Unavailable("read failed".into()),
                    },
                    cx,
                ));
                if replaced {
                    assert!(this.duplicate_review.busy == Some(Busy::Keeping));
                    assert!(this.duplicate_review.members_current);
                    assert!(this.duplicate_review.feedback.is_none());
                } else {
                    assert!(this.duplicate_review.busy.is_none());
                    assert!(!this.duplicate_review.members_current);
                    assert!(this.duplicate_review.task_id().is_none());
                    assert!(this.duplicate_review.submit(true).is_none());
                    if independent {
                        assert!(matches!(
                            this.duplicate_review.feedback,
                            Some(ReviewFeedback::Localized(
                                "gl-kept-independent",
                                StatusKind::Success
                            ))
                        ));
                    }
                }
                let generation = this.duplicate_review.members_projection.generation();
                this.sync_duplicate_review(cx);
                this.submit_duplicate_action(true, cx);
                assert_eq!(
                    this.duplicate_review.members_projection.generation(),
                    generation
                );
                assert!(!this.duplicate_review.groups_pending);
                assert!(!this.duplicate_review.members_pending);
                assert!(!this.duplicate_review.task_query_pending);
            });
        }
    }
}

#[test]
fn retained_read_gate_survives_reopen_and_old_result_cannot_finish_new_task() {
    let (mut review, epoch) = active_relocation(7);
    assert_eq!(review.begin_task_read(7), Some(epoch));
    assert!(review.begin_task_read(7).is_none());
    review.close();
    review.open(QueryRevisions::default(), Instant::now());
    review.members = vec![member(1, true), member(2, false)];
    review.members_current = true;
    review.select_member(1, true);
    review.select_member(2, false);
    review.confirm(true);
    let (new_epoch, _) = review.submit(false).unwrap();
    review.accept_ack(new_epoch, false, &ack(true, Some(8)));
    assert!(review.begin_task_read(8).is_none());
    assert!(matches!(
        review.accept_task_read(
            epoch,
            7,
            task_response(7, RelocationPhase::Completed),
            false
        ),
        TaskReadOutcome::Ignored
    ));
    assert_eq!(review.task_id(), Some(8));
    assert_eq!(review.begin_task_read(8), Some(new_epoch));
    assert!(matches!(
        review.accept_task_read(
            new_epoch,
            8,
            task_response(8, RelocationPhase::Cancelled),
            false
        ),
        TaskReadOutcome::Finished
    ));
    assert!(review.busy.is_none());
    assert!(!review.task_query_pending);
}

#[test]
fn expired_result_only_retires_the_review_and_task_that_requested_it() {
    for reopen in [false, true] {
        let mut review = ready_review();
        review.busy = Some(Busy::Relocating(7));
        let epoch = review.begin_task_read(7).unwrap();
        let current_id = if reopen {
            review.close();
            review.open(QueryRevisions::default(), Instant::now());
            7
        } else {
            8
        };
        review.busy = Some(Busy::Relocating(current_id));
        assert!(matches!(
            review.accept_task_read(epoch, 7, Ok(TaskLookup::UnknownOrExpired), false),
            TaskReadOutcome::Ignored
        ));
        assert!(review.feedback.is_none());
        assert_eq!(review.cancellable_task(), Some(current_id));
        assert_eq!(review.begin_task_read(current_id), Some(review.epoch));
    }
}

#[test]
fn expired_task_releases_review_and_requires_fresh_choices_before_retry() {
    for cancelling in [false, true] {
        let (mut review, epoch) = active_relocation(7);
        if cancelling {
            review.accept_cancel(7, Ok(()));
        }
        assert_eq!(review.begin_task_read(7), Some(epoch));
        assert!(matches!(
            review.accept_task_read(epoch, 7, Ok(TaskLookup::UnknownOrExpired), false),
            TaskReadOutcome::Finished
        ));
        assert!(matches!(
            review.feedback,
            Some(ReviewFeedback::Localized(
                "gl-verification-unknown-or-expired",
                StatusKind::Info
            ))
        ));
        assert!(review.busy.is_none());
        assert!(!review.task_query_pending);
        assert!(review.begin_task_read(7).is_none());
        assert!(!review.confirm(true));
        assert!(review.submit(true).is_none());
        assert!(review.begin_groups().is_some());
        assert_eq!(review.close(), None);
    }
}

#[test]
fn grouped_review_keeps_off_page_selection() {
    let mut review = ready_review();
    let revisions = QueryRevisions::default();
    review.request_members("fingerprint".into(), 0, revisions, Instant::now());
    let (read, selected_ids) = review.begin_members().unwrap();
    assert_eq!(selected_ids, vec![1, 2]);
    review.members_worker_finished();
    let response = QueryResponse {
        revisions,
        result: Ok(ViewResponse::DuplicateReviewMembers {
            page: Page {
                total: 2,
                rows: vec![member(1, true).value],
            },
            selected: vec![member(2, false).value],
        }),
    };
    assert!(review.accept_members(
        read.epoch,
        &read.query,
        read.generation,
        (response, vec![Some(false)], vec![Some(true)]),
        revisions,
        Instant::now(),
    ));
    assert_eq!(review.members.len(), 1);
    assert_eq!(review.selection_ids(), (Some(1), Some(2)));
    assert!(review.can_relocate());
}

#[test]
fn accepted_pages_rewind_empty_offsets_and_reconcile_member_choices() {
    let mut review = ready_review();
    let revisions = QueryRevisions::default();
    review.request_groups(12, revisions, Instant::now());
    let read = review.begin_groups().unwrap();
    review.groups_worker_finished();
    let response = QueryResponse {
        revisions,
        result: Ok(ViewResponse::DuplicateGroups(Page {
            total: 1,
            rows: Vec::new(),
        })),
    };
    assert!(!review.accept_groups(
        read.epoch,
        &read.query,
        read.generation,
        response,
        revisions,
        Instant::now(),
    ));
    assert_eq!(review.groups_offset, 0);
    assert!(review.begin_groups().is_some());
    review.request_members("fingerprint".into(), 0, revisions, Instant::now());
    let (read, _) = review.begin_members().unwrap();
    review.members_worker_finished();
    let response = QueryResponse {
        revisions,
        result: Ok(ViewResponse::DuplicateReviewMembers {
            page: Page {
                total: 2,
                rows: vec![member(1, true).value, member(2, false).value],
            },
            selected: Vec::new(),
        }),
    };
    assert!(review.accept_members(
        read.epoch,
        &read.query,
        read.generation,
        (response, vec![Some(false), Some(true)], Vec::new()),
        revisions,
        Instant::now(),
    ));
    assert_eq!(review.members_total, 2);
    assert!(review.can_relocate());
    assert!(!review.members_loading);
}

#[test]
fn failed_task_reads_keep_close_cancellation_and_reject_late_completion() {
    for timeout in [false, true] {
        let mut review = ready_review();
        review.request_groups(0, QueryRevisions::default(), Instant::now());
        assert!(review.begin_groups().is_some());
        review.confirm(true);
        let (epoch, _) = review.submit(false).unwrap();
        review.accept_ack(epoch, false, &ack(true, Some(7)));
        let epoch = review.begin_task_read(7).unwrap();
        if timeout {
            assert!(review.timeout_task_read(epoch, 7, "timed out"));
        } else {
            assert!(matches!(
                review.accept_task_read(epoch, 7, Err(anyhow::anyhow!("read failed")), false),
                TaskReadOutcome::Failed
            ));
        }
        assert_eq!(review.task_id(), Some(7));
        assert_eq!(review.cancellable_task(), Some(7));
        assert_eq!(review.task_query_pending, timeout);
        assert!(review.groups_loading);
        assert!(matches!(
            &review.feedback,
            Some(ReviewFeedback::ReadFailed(_))
        ));
        assert!(review.begin_task_read(7).is_none());
        assert_eq!(review.close(), Some(7));
        assert!(matches!(
            review.accept_task_read(
                epoch,
                7,
                task_response(7, RelocationPhase::Completed),
                false
            ),
            TaskReadOutcome::Ignored
        ));
        assert!(!review.open);
        assert!(review.busy.is_none());
    }
}
#[test]
fn duplicate_retention_expires_hung_readers_without_extending_or_authorizing_actions() {
    use std::time::{Duration, Instant};

    let mut review = ready_review();
    review.groups = Some(Page {
        total: 24,
        rows: Vec::new(),
    });
    review.members_total = 2;
    let start = Instant::now();
    let old_groups = review.groups_projection.ticket();
    let old_members = review.members_projection.ticket();
    let revisions = QueryRevisions {
        duplicate_groups: 1,
        duplicate_members: 1,
        ..Default::default()
    };
    review.sync_queries(revisions, start);
    assert!(!old_groups.is_current());
    assert!(!old_members.is_current());
    assert!(!review.select_group("fingerprint", revisions, start));
    assert!(!review.select_member(1, true));
    assert!(review.submit(false).is_none());
    let groups = review.begin_groups().unwrap();
    let (members, _) = review.begin_members().unwrap();
    let deadline = review.deadline();
    review.sync_queries(
        QueryRevisions {
            duplicate_groups: 2,
            duplicate_members: 2,
            ..revisions
        },
        start + Duration::from_millis(150),
    );
    assert_eq!(review.deadline(), deadline);
    let deadline = deadline.unwrap();
    let before = deadline - Duration::from_nanos(1);
    assert!(review.groups_pending && review.members_pending);
    assert!(!groups.ticket.is_current() && !members.ticket.is_current());
    assert!(review.visible_groups(before).is_some());
    assert_eq!(review.visible_members(before).len(), 2);
    assert!(review.visible_groups(deadline).is_none());
    assert!(review.visible_members(deadline).is_empty());
    assert!(review.expire(deadline));
    assert!(review.groups.is_none() && review.members.is_empty());
    assert!(review.source.is_none() && review.target.is_none());
    assert_eq!(review.selection_ids(), (Some(1), Some(2)));
    assert!(review.groups_pending && review.members_pending);
    assert!(!review.expire(start + Duration::from_secs(1)));
    assert!(!review.change_page(
        true,
        review.epoch,
        review.groups_projection.generation(),
        12,
        revisions,
        Instant::now(),
    ));
}

#[test]
fn equal_duplicate_pages_reuse_display_and_restore_fresh_actions() {
    let mut review = ready_review();
    review.members_total = 2;
    let allocation = review.members.as_ptr();
    let revisions = QueryRevisions::default();
    review.request_members("fingerprint".into(), 0, revisions, Instant::now());
    let before = review.members_retention.deadline().unwrap() - std::time::Duration::from_nanos(1);
    load_member_pair(&mut review, revisions, before);
    assert_eq!(review.members.as_ptr(), allocation);
    assert!(review.members_current);
    assert!(review.select_member(1, true));
    assert!(review.can_relocate());
    assert!(review.members_retention.deadline().is_none());
}

fn load_member_pair(review: &mut DuplicateReview, revisions: QueryRevisions, now: Instant) {
    let (read, _) = review.begin_members().unwrap();
    review.members_worker_finished();
    assert!(review.accept_members(
        read.epoch,
        &read.query,
        read.generation,
        (
            QueryResponse {
                revisions,
                result: Ok(ViewResponse::DuplicateReviewMembers {
                    page: Page {
                        total: 2,
                        rows: vec![member(1, true).value, member(2, false).value]
                    },
                    selected: Vec::new(),
                }),
            },
            vec![Some(false), Some(true)],
            Vec::new(),
        ),
        revisions,
        now,
    ));
}

#[test]
fn duplicate_identity_changes_hard_reset_instead_of_retaining_old_rows() {
    let mut review = ready_review();
    review.groups = Some(Page {
        total: 24,
        rows: Vec::new(),
    });
    review.request_groups(12, QueryRevisions::default(), Instant::now());
    assert!(review.groups.is_none());
    assert!(review.groups_retention.deadline().is_none());
    review.request_members(
        "other group".into(),
        0,
        QueryRevisions::default(),
        Instant::now(),
    );
    assert!(review.members.is_empty());
    assert!(review.source.is_none() && review.target.is_none());
    assert!(review.members_retention.deadline().is_none());
}

#[test]
fn duplicate_expiry_rearms_the_remaining_earliest_cache_deadline() {
    use std::time::{Duration, Instant};

    let mut review = ready_review();
    review.groups = Some(Page {
        total: 1,
        rows: Vec::new(),
    });
    let start = Instant::now();
    review.groups_retention.begin(start);
    review
        .members_retention
        .begin(start + Duration::from_millis(50));
    let first = start + rivu_presentation::refresh::REFRESH_RETENTION;
    let next = first + Duration::from_millis(50);
    assert_eq!(review.deadline(), Some(first));
    assert!(review.expire(first));
    assert!(review.groups.is_none());
    assert_eq!(review.members.len(), 2);
    assert_eq!(review.deadline(), Some(next));
    assert!(review.expire(next));
    assert!(review.members.is_empty());
    assert!(review.deadline().is_none());
}

#[gpui::test]
fn duplicate_retention_wake_prunes_both_pages_on_executor_time(cx: &mut gpui::TestAppContext) {
    use gpui::AppContext as _;
    use rivu_presentation::refresh::REFRESH_RETENTION;
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let runtime = crate::test_support::CoreRuntime::start_quiet(directory.path());
    let context = super::FeatureContext::for_test(runtime.handle.clone());
    let owner = cx.new(|cx| super::Duplicates::new(context, cx));
    let gap = Duration::from_millis(50);
    owner.update(cx, |this, cx| {
        this.duplicate_review = ready_review();
        let review = &mut this.duplicate_review;
        review.groups = Some(Page {
            total: 1,
            rows: Vec::new(),
        });
        let now = cx.background_executor().now();
        review.request_groups(0, QueryRevisions::default(), now);
        this.schedule_duplicate_expiry(cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(gap);
    owner.update(cx, |this, cx| {
        this.duplicate_review.request_members(
            "fingerprint".into(),
            0,
            QueryRevisions::default(),
            cx.background_executor().now(),
        );
        this.schedule_duplicate_expiry(cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(REFRESH_RETENTION - gap);
    cx.run_until_parked();
    owner.update(cx, |this, cx| {
        assert!(this.duplicate_review.groups.is_none());
        assert_eq!(
            this.duplicate_review
                .visible_members(cx.background_executor().now())
                .len(),
            2
        );
    });
    cx.executor().advance_clock(gap);
    cx.run_until_parked();
    owner.update(cx, |this, _| {
        assert!(this.duplicate_review.members.is_empty());
        assert!(this.duplicate_review.deadline().is_none());
    });
}

#[test]
fn retrying_members_clears_timeout_and_restores_actions_only_after_success() {
    let revisions = QueryRevisions::default();
    let mut review = ready_review();
    let now = Instant::now();
    review.request_members("fingerprint".into(), 0, revisions, now);
    let (read, _) = review.begin_members().unwrap();
    assert!(review.timeout_members(
        read.epoch,
        &read.query,
        read.generation,
        timeout_response(),
        revisions,
    ));
    assert!(review.members_failed);
    assert!(review.visible_feedback().is_some());
    assert!(!review.can_relocate());

    review.request_members("fingerprint".into(), 0, revisions, now);
    assert!(review.visible_feedback().is_none());
    assert!(!review.can_relocate());
    assert!(review.begin_members().is_none());
    review.members_worker_finished();
    load_member_pair(&mut review, revisions, now);
    assert!(!review.members_failed);
    assert!(review.visible_feedback().is_none());
    assert!(review.can_relocate());
}

#[test]
fn group_refresh_clears_only_its_own_failure() {
    let mut revisions = QueryRevisions::default();
    let mut review = review();
    let now = Instant::now();
    review.request_groups(0, revisions, now);
    let read = review.begin_groups().unwrap();
    assert!(review.timeout_groups(
        read.epoch,
        &read.query,
        read.generation,
        timeout_response(),
        revisions,
    ));
    review.groups_worker_finished();
    revisions.library += 1;
    assert!(review.sync_queries(revisions, now));
    assert!(review.groups_failed);
    assert!(review.visible_feedback().is_some());
    revisions.duplicate_groups += 1;
    assert!(review.sync_queries(revisions, now));
    assert!(!review.groups_failed);
    assert!(review.visible_feedback().is_none());
}

#[test]
fn group_reload_preserves_relocation_feedback() {
    let (mut review, _) = active_relocation(7);
    assert!(review.accept_task(&task(7, RelocationPhase::Completed)));
    let revisions = QueryRevisions {
        duplicate_groups: 1,
        ..Default::default()
    };
    assert!(review.sync_queries(revisions, Instant::now()));
    load_groups(&mut review, revisions);
    assert!(matches!(
        review.feedback,
        Some(ReviewFeedback::Localized(
            "gl-relocation-completed",
            StatusKind::Success
        ))
    ));
}
