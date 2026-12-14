use super::*;
use crate::gui::{
    ContentMenuRequest, WindowView,
    layout::persistence::{LayoutPersistence, LoadedLayouts},
};
use crate::test_support::{ConfigFixture, CoreRuntime};
use gpui::{
    AnyWindowHandle, InputEvent, KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext,
    VisualTestContext, px,
};
use rivu_protocol::model::{Page, PlaylistEntryRow, PlaylistSummary, Query};
use rivu_protocol::response::ViewResponse;

pub(super) fn fixture(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    CoreRuntime,
    LayoutPersistence,
    Entity<WindowView>,
    AnyWindowHandle,
) {
    cx.executor().allow_parking();
    cx.update(rivu_ui::input::Input::init);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    rivu_format::config::Config {
        volume: 0.0,
        ffmpeg_enabled: false,
        mpris_enabled: false,
        ..Default::default()
    }
    .save_fixture(&path)
    .unwrap();
    rivu::test_support::catalog::seed_playlist_targets(directory.path(), 72).unwrap();
    let runtime = crate::test_support::CoreRuntime::start(directory.path(), &path).unwrap();
    // Startup initially publishes only configuration. Wait for the real
    // catalog before constructing menu state and its enabled tab stops.
    assert_eq!(summaries(&runtime, 1).total, 72);
    let save = LayoutPersistence::new(LoadedLayouts::load(directory.path().join("layouts.json")));
    let handle = runtime.handle.clone();
    let save_handle = save.handle();
    let artwork = Arc::new(rivu_metadata::artwork::ArtworkManager::new(
        directory.path(),
    ));
    let window = cx.update(|cx| {
        cx.open_window(
            gpui::WindowOptions {
                show: false,
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    let mut app = WindowView::new(
                        handle,
                        save_handle,
                        artwork,
                        Default::default(),
                        Arc::new(rivu_presentation::i18n::Localizer::new("en")),
                        window,
                        cx,
                    );
                    // Drive snapshots explicitly: the real core thread must not wake GPUI's
                    // single-threaded deterministic scheduler.
                    app.handle.set_wakeup(|| {});
                    // Supply deterministic sparse pages, without racing real catalog reads.
                    app.window_visible = false;
                    app.reconcile_feature_demand(cx);
                    app
                })
            },
        )
        .unwrap()
    });
    let app = window.root(cx).unwrap();
    (directory, runtime, save, app, window.into())
}

#[track_caller]
fn summaries(runtime: &CoreRuntime, limit: usize) -> Page<PlaylistSummary> {
    let ViewResponse::PlaylistSummaries(page) = runtime
        .handle
        .query(Query::PlaylistSummaries {
            query: None,
            offset: 0,
            limit,
        })
        .result
        .unwrap()
    else {
        panic!("expected playlist summaries");
    };
    page
}

#[track_caller]
fn entries(runtime: &CoreRuntime, playlist_id: i64, limit: usize) -> Page<PlaylistEntryRow> {
    let ViewResponse::PlaylistEntries(page) = runtime
        .handle
        .query(Query::PlaylistEntries {
            playlist_id,
            query: None,
            offset: 0,
            limit,
        })
        .result
        .unwrap()
    else {
        panic!("expected playlist entries");
    };
    page
}

#[track_caller]
fn add_tracks(runtime: &CoreRuntime, track_ids: Vec<i64>) {
    assert!(
        futures::executor::block_on(runtime.handle.request_command(Command::AddPlaylist {
            playlist_id: 1,
            track_ids,
        }))
        .is_success()
    );
}

// The fixture starts muted. Acknowledging this volume command fences earlier commands on the same queue.
#[track_caller]
fn sync_commands_with_muted_volume(runtime: &CoreRuntime) {
    let ack = futures::executor::block_on(
        runtime
            .handle
            .request_command(Command::Volume { value: 0.0 }),
    );
    assert!(ack.is_success(), "{:?}", ack.error());
}

#[track_caller]
fn assert_destination(runtime: &CoreRuntime, playlist_id: i64) {
    let page = entries(runtime, playlist_id, 10);
    assert_eq!(page.total, 1);
    assert_eq!(page.rows[0].track_id, 1);
}

fn page(
    app: &Entity<WindowView>,
    offset: usize,
    loaded: usize,
    total: usize,
    cx: &mut TestAppContext,
) {
    app.update(cx, |app, cx| {
        app.playlists.update(cx, |playlists, cx| {
            playlists
                .browser
                .playlists
                .prepare_page(false, offset, loaded);
            playlists.browser.playlists.accept_summaries(Page {
                total,
                rows: (offset..offset + loaded)
                    .map(|index| PlaylistSummary {
                        id: index as i64 + 1,
                        name: format!("Target {:03}", index + 1),
                        entry_count: 0,
                    })
                    .collect(),
            });
            cx.notify();
        });
        cx.notify();
    });
}

fn draw(handle: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        // Test windows have no platform frame loop to deliver deferred focus.
        window.simulate_next_frame(cx);
        window.refresh();
        window.draw(cx).clear(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn key(handle: AnyWindowHandle, key: &str, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        let keystroke = Keystroke::parse(key).unwrap();
        window.dispatch_event(
            KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            }
            .to_platform_input(),
            cx,
        );
        // Native menu controls activate on release, after a matching key down.
        window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
    })
    .unwrap();
    draw(handle, cx);
}

fn open_targets(app: &Entity<WindowView>, handle: AnyWindowHandle, cx: &mut TestAppContext) {
    app.update(cx, |app, cx| {
        app.open_content_menu(
            ContentMenuRequest {
                source: TrackSource::Tracks(vec![1]),
                position: gpui::point(px(10.), px(10.)),
                play: None,
            },
            cx,
        );
    });
    draw(handle, cx);
    key(handle, "down", cx);
    key(handle, "down", cx);
    key(handle, "enter", cx);
    assert!(app.read_with(cx, |app, _| {
        app.content_menu
            .as_ref()
            .is_some_and(|menu| menu.playlist_picker_open())
    }));
}

#[gpui::test]
fn content_playlist_keyboard_reaches_targets_beyond_three_screens(cx: &mut TestAppContext) {
    let (_directory, runtime, _save, app, handle) = fixture(cx);
    page(&app, 0, 72, 72, cx);
    open_targets(&app, handle, cx);
    // Menus enter on the scope anchor, then New playlist. Arrows must walk
    // logical rows, not the currently rendered native tab stops.
    key(handle, "down", cx);
    for _ in 0..72 {
        key(handle, "down", cx);
    }
    assert!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("content-playlist-target-72")
            .is_some(),
        "the last logical target must be scrolled into the rendered viewport"
    );
    key(handle, "enter", cx);
    assert!(app.read_with(cx, |app, _| app.content_menu.is_none()));
    sync_commands_with_muted_volume(&runtime);
    let page = summaries(&runtime, 100);
    assert_eq!(page.total, 72);
    for target in page.rows {
        assert_eq!(target.entry_count, usize::from(target.id == 72));
    }
    assert_destination(&runtime, 72);
}

#[gpui::test]
fn content_playlist_unloaded_target_cannot_submit_and_back_restores_trigger(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, _save, app, handle) = fixture(cx);
    page(&app, 0, 12, 72, cx);
    open_targets(&app, handle, cx);
    key(handle, "down", cx);
    key(handle, "down", cx);
    key(handle, "end", cx);
    key(handle, "enter", cx);
    assert!(app.read_with(cx, |app, _| app.content_menu.is_some()));
    let unchanged = summaries(&runtime, 100);
    assert!(unchanged.rows.iter().all(|target| target.entry_count == 0));
    page(&app, 60, 12, 72, cx);
    draw(handle, cx);
    key(handle, "down", cx);
    key(handle, "enter", cx);
    assert!(app.read_with(cx, |app, _| {
        app.content_menu
            .as_ref()
            .is_some_and(|menu| !menu.playlist_picker_open())
    }));
    // Back restores the Playlist trigger, not the first Queue command.
    key(handle, "enter", cx);
    assert!(app.read_with(cx, |app, _| {
        app.content_menu
            .as_ref()
            .is_some_and(|menu| menu.playlist_picker_open())
    }));
    key(handle, "down", cx);
    key(handle, "enter", cx);
    assert!(app.read_with(cx, |app, cx| app.playlists.read(cx).editor_open()));
}

#[gpui::test]
fn content_playlist_home_end_and_page_keys_scroll_logical_targets(cx: &mut TestAppContext) {
    let (_directory, runtime, _save, app, handle) = fixture(cx);
    page(&app, 0, 72, 72, cx);
    open_targets(&app, handle, cx);
    key(handle, "down", cx);
    key(handle, "down", cx);
    key(handle, "end", cx);
    let last_at_end = VisualTestContext::from_window(handle, cx)
        .debug_bounds("content-playlist-target-72")
        .expect("End must reveal the last target");
    key(handle, "pageup", cx);
    // A fractional viewport can retain the last row's edge after one page.
    // Assert actual scrolling rather than depending on full-row clipping.
    assert!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("content-playlist-target-72")
            .is_none_or(|bounds| bounds.origin.y > last_at_end.origin.y)
    );
    key(handle, "pagedown", cx);
    assert_eq!(
        VisualTestContext::from_window(handle, cx).debug_bounds("content-playlist-target-72"),
        Some(last_at_end),
        "PageDown must restore the last target's viewport position"
    );
    key(handle, "home", cx);
    assert!(
        VisualTestContext::from_window(handle, cx)
            .debug_bounds("content-playlist-target-1")
            .is_some()
    );
    key(handle, "enter", cx);
    sync_commands_with_muted_volume(&runtime);
    assert_destination(&runtime, 1);
}

#[gpui::test]
fn content_playlist_changed_record_cannot_submit_the_old_index(cx: &mut TestAppContext) {
    let (_directory, runtime, _save, app, handle) = fixture(cx);
    page(&app, 0, 12, 12, cx);
    open_targets(&app, handle, cx);
    key(handle, "down", cx);
    key(handle, "down", cx);
    app.update(cx, |app, cx| {
        app.playlists.update(cx, |playlists, cx| {
            playlists.browser.playlists.prepare_page(false, 0, 12);
            playlists.browser.playlists.accept_summaries(Page {
                total: 12,
                rows: (2..=12)
                    .chain(std::iter::once(1))
                    .map(|id| PlaylistSummary {
                        id,
                        name: format!("Target {id:03}"),
                        entry_count: 0,
                    })
                    .collect(),
            });
            cx.notify();
        });
        cx.notify();
    });
    draw(handle, cx);
    key(handle, "enter", cx);
    assert!(app.read_with(cx, |app, _| app.content_menu.is_some()));
    let unchanged = summaries(&runtime, 100);
    assert!(unchanged.rows.iter().all(|target| target.entry_count == 0));
    // Explicitly selecting the replacement makes its own stable ID eligible.
    key(handle, "home", cx);
    key(handle, "enter", cx);
    sync_commands_with_muted_volume(&runtime);
    assert_destination(&runtime, 2);
}

fn open_row_menu(app: &Entity<WindowView>, id: i64, cx: &mut impl gpui::AppContext) {
    app.update(cx, |app, cx| {
        app.playlists.update(cx, |playlists, cx| {
            playlists.playlist_action = Some(PlaylistAction::Menu(
                PlaylistTarget {
                    id,
                    name: format!("Target {id}"),
                    focus: cx.focus_handle(),
                },
                gpui::point(px(10.), px(10.)),
            ));
            cx.notify();
        });
        cx.notify();
    });
}

fn replace_and_click_row(
    app: &Entity<WindowView>,
    handle: AnyWindowHandle,
    id: i64,
    position: gpui::Point<gpui::Pixels>,
    cx: &mut TestAppContext,
) {
    // Test mode draws dirty windows at effect flush. Replace and dispatch
    // atomically so both mouse events still traverse the previous frame.
    cx.update_window(handle, |_, window, cx| {
        open_row_menu(app, id, cx);
        dispatch_click(window, position, cx);
    })
    .unwrap();
}

fn click_row(
    handle: AnyWindowHandle,
    position: gpui::Point<gpui::Pixels>,
    cx: &mut TestAppContext,
) {
    cx.update_window(handle, |_, window, cx| {
        dispatch_click(window, position, cx);
    })
    .unwrap();
}

fn dispatch_click(window: &mut Window, position: gpui::Point<gpui::Pixels>, cx: &mut gpui::App) {
    window.dispatch_event(
        gpui::MouseDownEvent {
            button: gpui::MouseButton::Left,
            position,
            click_count: 1,
            ..Default::default()
        }
        .to_platform_input(),
        cx,
    );
    window.dispatch_event(
        gpui::MouseUpEvent {
            button: gpui::MouseButton::Left,
            position,
            click_count: 1,
            ..Default::default()
        }
        .to_platform_input(),
        cx,
    );
}

fn rendered_center(
    handle: AnyWindowHandle,
    id: &'static str,
    cx: &mut TestAppContext,
) -> gpui::Point<gpui::Pixels> {
    draw(handle, cx);
    VisualTestContext::from_window(handle, cx)
        .debug_bounds(id)
        .unwrap()
        .center()
}

fn open_delete_confirmation(
    handle: AnyWindowHandle,
    cx: &mut TestAppContext,
) -> gpui::Point<gpui::Pixels> {
    let delete = rendered_center(handle, "playlist-row-delete", cx);
    click_row(handle, delete, cx);
    rendered_center(handle, "playlist-action-confirm", cx)
}

#[gpui::test]
fn playlist_append_rejects_a_changed_rendered_revision(cx: &mut TestAppContext) {
    let (_directory, runtime, _save, app, handle) = fixture(cx);
    let append_position = |cx: &mut TestAppContext| {
        open_row_menu(&app, 1, cx);
        rendered_center(handle, "playlist-row-queue", cx)
    };
    let stale_append = append_position(cx);
    add_tracks(&runtime, vec![1, 1]);
    // The Core changes after rendering, without a new GUI frame.
    click_row(handle, stale_append, cx);
    app.read_with(cx, |app, cx| {
        assert!(app.playlists.read(cx).playlist_action.is_none());
        assert_eq!(app.error.as_deref(), Some("Source changed. Try again."));
    });
    let queue_total = || {
        sync_commands_with_muted_volume(&runtime);
        runtime.handle.gui_snapshot().queue.total
    };
    assert_eq!(queue_total(), 0);

    let current_append = append_position(cx);
    click_row(handle, current_append, cx);
    assert_eq!(queue_total(), 2);
}

#[gpui::test]
fn playlist_old_play_mouse_frame_cannot_consume_replacement_menu(cx: &mut TestAppContext) {
    let (_directory, _runtime, _save, app, handle) = fixture(cx);
    open_row_menu(&app, 1, cx);
    let play = rendered_center(handle, "playlist-row-play", cx);
    replace_and_click_row(&app, handle, 2, play, cx);
    app.read_with(cx, |app, cx| {
        assert!(matches!(&app.playlists.read(cx).playlist_action,
            Some(PlaylistAction::Menu(target, _)) if target.id == 2 && target.name == "Target 2"));
    });
    replace_and_click_row(&app, handle, 2, gpui::point(px(900.), px(650.)), cx);
    assert!(app.read_with(cx, |app, cx| {
        app.playlists.read(cx).playlist_action.is_some()
    }));
    let play = rendered_center(handle, "playlist-row-play", cx);
    click_row(handle, play, cx);
    assert!(app.read_with(cx, |app, cx| {
        app.playlists.read(cx).playlist_action.is_none()
    }));
}

#[gpui::test]
fn playlist_old_delete_confirmation_cannot_delete_reopened_target(cx: &mut TestAppContext) {
    let (_directory, runtime, _save, app, handle) = fixture(cx);
    app.update(cx, |app, cx| {
        app.playlists.update(cx, |playlists, cx| {
            playlists.browser.playlists.select(1, "Target 1".into(), 0);
            playlists
                .browser
                .playlists
                .prepare_entries(1, cx.background_executor().now());
        });
    });
    open_row_menu(&app, 1, cx);
    let confirm = open_delete_confirmation(handle, cx);
    // Reopening the same ID is a different instance, not a continuation.
    replace_and_click_row(&app, handle, 1, confirm, cx);
    assert!(app.read_with(cx, |app, cx| matches!(
        app.playlists.read(cx).playlist_action,
        Some(PlaylistAction::Menu(..))
    )));
    sync_commands_with_muted_volume(&runtime);
    let page = summaries(&runtime, 100);
    assert_eq!(page.total, 72);
    let confirm = open_delete_confirmation(handle, cx);
    click_row(handle, confirm, cx);
    sync_commands_with_muted_volume(&runtime);
    let page = summaries(&runtime, 100);
    assert_eq!(page.total, 71);
    assert!(page.rows.iter().all(|row| row.id != 1));
    app.update(cx, |app, cx| app.refresh(cx));
    app.read_with(cx, |app, cx| {
        assert_eq!(app.playlists.read(cx).browser.playlists().selected(), None);
    });
}

pub(super) fn select_source_entry(
    app: &Entity<WindowView>,
    runtime: &CoreRuntime,
    cx: &mut TestAppContext,
) -> i64 {
    add_tracks(runtime, vec![1]);
    let page = entries(runtime, 1, 20);
    let entry = page.rows[0].id;
    app.update(cx, |app, cx| {
        app.playlists.update(cx, |playlists, cx| {
            playlists.refresh(cx);
            playlists.browser.playlists.select(1, "Target 1".into(), 0);
            playlists
                .browser
                .playlists
                .prepare_entries(1, cx.background_executor().now());
            playlists.browser.playlists.prepare_page(true, 0, 20);
            playlists.browser.playlists.accept_entries(page);
            playlists.browser.playlists.select_entry(entry, 0);
            playlists
                .browser
                .sync_entry_projection(playlists.state.query_revisions(Some(1)));
            cx.notify();
        });
        cx.notify();
    });
    entry
}

#[gpui::test]
fn playlist_owner_expires_both_retained_pages_without_render_or_completion(
    cx: &mut TestAppContext,
) {
    let (_directory, runtime, _save, app, _window) = fixture(cx);
    let entry = select_source_entry(&app, &runtime, cx);
    page(&app, 0, 2, 72, cx);
    app.update(cx, |app, cx| {
        app.playlists.update(cx, |playlists, cx| {
            let now = cx.background_executor().now();
            playlists.browser.playlists.invalidate_summaries(now);
            playlists.browser.playlists.prepare_entries(1, now);
            playlists.schedule_refresh_wake(cx);
            let browser = playlists.browser.playlists();
            assert!(browser.summaries().rows.display(0, now).is_some());
            assert!(browser.entries().rows.display(0, now).is_some());
            playlists.select_playlist_container(2, "Target 2".into(), 1, cx);
            assert_eq!(playlists.browser.playlists().selected(), Some(1));
        });
    });
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    app.read_with(cx, |app, cx| {
        let now = cx.background_executor().now();
        let playlists = app.playlists.read(cx).browser.playlists();
        assert!(playlists.summaries().rows.display(0, now).is_none());
        assert!(playlists.entries().rows.display(0, now).is_none());
        assert_eq!(playlists.refresh_deadline(), None);
        assert_eq!(playlists.selected(), Some(1));
        assert_eq!(playlists.selected_entry(), Some(entry));
    });
}

#[gpui::test]
fn rejected_playlist_deletion_keeps_selected_playlist_and_entry(cx: &mut TestAppContext) {
    let (_directory, mut runtime, _save, app, handle) = fixture(cx);
    let entry = select_source_entry(&app, &runtime, cx);
    open_row_menu(&app, 1, cx);
    let confirm = open_delete_confirmation(handle, cx);
    runtime.disconnect_frontend();
    click_row(handle, confirm, cx);
    app.read_with(cx, |app, cx| {
        assert!(app.error.is_some());
        let playlists = app.playlists.read(cx).browser.playlists();
        assert_eq!(playlists.selected(), Some(1));
        assert_eq!(playlists.entries().playlist_id, Some(1));
        assert_eq!(playlists.selected_entry(), Some(entry));
        assert_eq!(playlists.entries().rows.get(0).unwrap().id, entry);
    });
}

struct PlaylistWindow(Entity<Playlists>);

impl Render for PlaylistWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0
            .update(cx, |playlists, cx| playlists.render_panel(1, window, cx))
    }
}

#[gpui::test]
fn stale_playlist_remove_reports_failure_without_removing_entry(cx: &mut TestAppContext) {
    let (_directory, runtime, _save, app, handle) = fixture(cx);
    let entry = select_source_entry(&app, &runtime, cx);
    let owner = app.read_with(cx, |app, _| app.playlists.clone());
    cx.update_window(handle, |_, window, cx| {
        window.replace_root(cx, |_, cx| {
            cx.observe(&owner, |_, _, cx| cx.notify()).detach();
            PlaylistWindow(owner)
        });
    })
    .unwrap();
    let remove = rendered_center(handle, "playlist-entry-remove", cx);
    add_tracks(&runtime, vec![1]);
    click_row(handle, remove, cx);
    assert!(app.read_with(cx, |app, _| app.error.is_some()));
    sync_commands_with_muted_volume(&runtime);
    let page = entries(&runtime, 1, 20);
    assert_eq!(page.total, 2);
    assert_eq!(page.rows[0].id, entry);
}

#[gpui::test]
fn playlist_add_current_without_a_track_is_skipped_by_menu_keyboard(cx: &mut TestAppContext) {
    let (_directory, _runtime, _save, app, handle) = fixture(cx);
    app.update(cx, |app, cx| {
        app.playlists.update(cx, |playlists, cx| {
            assert!(playlists.state.current_track().is_none());
            playlists.playlist_action = Some(PlaylistAction::Menu(
                PlaylistTarget {
                    id: 1,
                    name: "Target".into(),
                    focus: cx.focus_handle(),
                },
                gpui::point(px(10.), px(10.)),
            ));
            cx.notify();
        });
        cx.notify();
    });
    draw(handle, cx);
    key(handle, "down", cx);
    key(handle, "down", cx);
    key(handle, "down", cx);
    key(handle, "down", cx);
    key(handle, "enter", cx);
    assert!(app.read_with(cx, |app, cx| app.playlists.read(cx).editor_open()));
}

#[gpui::test]
fn playlist_row_deduplicate_preserves_first_identity_and_closes_menu(cx: &mut TestAppContext) {
    let (_directory, runtime, _save, app, handle) = fixture(cx);
    add_tracks(&runtime, vec![1, 1, 1]);
    let before = entries(&runtime, 1, 10).rows;
    assert_eq!(before.len(), 3);
    app.update(cx, |app, cx| {
        app.playlists.update(cx, |playlists, cx| {
            playlists.refresh(cx);
            playlists.playlist_action = Some(PlaylistAction::Menu(
                PlaylistTarget {
                    id: 1,
                    name: "Target".into(),
                    focus: cx.focus_handle(),
                },
                gpui::point(px(10.), px(10.)),
            ));
            cx.notify();
        });
        cx.notify();
    });
    draw(handle, cx);
    key(handle, "down", cx);
    key(handle, "down", cx);
    key(handle, "down", cx);
    key(handle, "enter", cx);
    assert!(app.read_with(cx, |app, cx| {
        app.playlists.read(cx).playlist_action.is_none()
    }));
    sync_commands_with_muted_volume(&runtime);
    let after = entries(&runtime, 1, 10).rows;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, before[0].id);
    assert_eq!(after[0].position, 0);
}
