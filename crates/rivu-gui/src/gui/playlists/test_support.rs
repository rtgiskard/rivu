use super::*;
use crate::gui::{
    WindowView,
    layout::persistence::{LayoutPersistence, LoadedLayouts},
};
use crate::test_support::{ConfigFixture, CoreRuntime};
use gpui::{AnyWindowHandle, TestAppContext};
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
    let runtime = CoreRuntime::start(directory.path(), &path).unwrap();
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
pub(super) fn summaries(runtime: &CoreRuntime, limit: usize) -> Page<PlaylistSummary> {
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
pub(super) fn entries(
    runtime: &CoreRuntime,
    playlist_id: i64,
    limit: usize,
) -> Page<PlaylistEntryRow> {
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
pub(super) fn add_tracks(runtime: &CoreRuntime, track_ids: Vec<i64>) {
    assert!(
        futures::executor::block_on(runtime.handle.request_command(Command::AddPlaylist {
            playlist_id: 1,
            track_ids,
        }))
        .is_success()
    );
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
