use super::*;
use crate::{
    gui::layout::persistence::{LayoutPersistence, LoadedLayouts},
    test_support::{CoreRuntime, save_quiet_config},
};
use core::prelude::v1::test;
use rivu_protocol::{
    model::{AlbumKey, Query},
    response::ViewResponse,
};
use std::sync::Arc;

struct Fixture {
    app: Entity<WindowView>,
    window: AnyWindowHandle,
    _save: LayoutPersistence,
    runtime: CoreRuntime,
    _directory: tempfile::TempDir,
    album: AlbumKey,
    other: AlbumKey,
    ids: [i64; 4],
}

fn fixture(cx: &mut TestAppContext) -> Fixture {
    cx.executor().allow_parking();
    cx.update(rivu_ui::input::Input::init);
    let directory = tempfile::tempdir().unwrap();
    let config = save_quiet_config(directory.path());
    let album = AlbumKey {
        directory: directory.path().join("album"),
        title: "Album".into(),
    };
    let other = AlbumKey {
        directory: directory.path().join("other"),
        title: album.title.clone(),
    };
    let paths = [
        album.directory.join("one.wav"),
        album.directory.join("two.wav"),
        album.directory.join("three.wav"),
        other.directory.join("outside.wav"),
    ];
    let catalog =
        rivu::test_support::catalog::CatalogFixture::open(&directory.path().join("library.db"))
            .unwrap();
    catalog
        .seed_tracks(
            directory.path().to_owned(),
            paths
                .iter()
                .map(|path| (path.clone(), "Track".into()))
                .collect(),
        )
        .unwrap();
    let ids = paths.map(|path| catalog.track_id(&path).unwrap().unwrap());
    drop(catalog);
    let runtime = CoreRuntime::start(directory.path(), &config).unwrap();
    // Album order must differ from insertion order for the playlist check.
    for (track_id, title) in ids.into_iter().zip(["B", "C", "A", "Outside"]) {
        let ack = futures::executor::block_on(runtime.handle.request_command(Command::EditTrack {
            track_id,
            title: Some(title.into()),
            artist: None,
            album: Some(album.title.clone()),
            decoder_hint: None,
            release_date: None,
        }));
        assert!(ack.is_success(), "{:?}", ack.error());
    }
    let ack =
        futures::executor::block_on(runtime.handle.request_command(Command::CreatePlaylist {
            name: "Target".into(),
        }));
    assert!(ack.is_success(), "{:?}", ack.error());
    let save = LayoutPersistence::new(LoadedLayouts::load(directory.path().join("layouts.json")));
    let save_handle = save.handle();
    let handle = runtime.handle.clone();
    let artwork = Arc::new(rivu_metadata::artwork::ArtworkManager::new(
        directory.path(),
    ));
    let window = cx.add_window(move |window, cx| {
        let mut app = WindowView::new(
            handle,
            save_handle,
            artwork,
            Default::default(),
            Arc::new(rivu_presentation::i18n::Localizer::new("en")),
            window,
            cx,
        );
        // Keep real Core wakeups off GPUI's deterministic scheduler.
        app.handle.set_wakeup(|| {});
        app.window_visible = false;
        app.reconcile_feature_demand(cx);
        app
    });
    let app = window.root(cx).unwrap();
    Fixture {
        _directory: directory,
        runtime,
        _save: save,
        app,
        window: window.into(),
        album,
        other,
        ids,
    }
}

fn open_album(app: &mut WindowView, album: &AlbumKey, cx: &mut Context<WindowView>) {
    app.refresh(cx);
    app.open_content_menu(
        ContentMenuRequest {
            source: TrackSource::Album {
                key: album.clone(),
                revision: app.state.library.album_revision,
            },
            position: point(px(10.), px(10.)),
            play: Some(Command::PlayAlbum { key: album.clone() }),
        },
        cx,
    );
    let menu = app.content_menu.as_ref().unwrap();
    assert_eq!(menu.page, ContentMenuPage::Actions);
    assert!(matches!(&menu.source, TrackSource::Album { key, .. } if key == album));
    assert_eq!(app.content_favorite_actions(cx), (true, true));
}

fn command_fence(runtime: &CoreRuntime) {
    // Commands and queries have independent queues. Observe a harmless
    // command after the action before asserting its real catalog effects.
    let ack = futures::executor::block_on(
        runtime
            .handle
            .request_command(Command::Volume { value: 0.0 }),
    );
    assert!(ack.is_success(), "{:?}", ack.error());
}

fn favorites(runtime: &CoreRuntime, album: &AlbumKey) -> Vec<bool> {
    command_fence(runtime);
    let ViewResponse::AlbumTracks(page) = runtime
        .handle
        .query(Query::AlbumTracks {
            key: album.clone(),
            query: None,
            offset: 0,
            limit: rivu_protocol::model::MAX_QUERY_ROWS,
        })
        .result
        .unwrap()
    else {
        panic!("expected album tracks");
    };
    assert_eq!(page.total, page.rows.len());
    page.rows.into_iter().map(|row| row.favorite).collect()
}

fn queued_tracks(runtime: &CoreRuntime) -> Vec<i64> {
    command_fence(runtime);
    let ViewResponse::QueuePage(page) = runtime
        .handle
        .query(Query::QueuePage {
            query: None,
            offset: 0,
            limit: rivu_protocol::model::MAX_QUERY_ROWS,
        })
        .result
        .unwrap()
    else {
        panic!("expected queue page");
    };
    assert_eq!(page.total, page.rows.len());
    page.rows.into_iter().map(|row| row.track.id).collect()
}

struct MenuWindow(Entity<WindowView>);

impl Render for MenuWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().relative().size_full().child(
            self.0
                .update(cx, |app, cx| app.content_menu_overlay(window, cx)),
        )
    }
}

fn overlay_fixture(cx: &mut TestAppContext) -> Fixture {
    let fixture = fixture(cx);
    let app = fixture.app.clone();
    cx.update_window(fixture.window, |_, window, cx| {
        window.replace_root(cx, |_, cx| {
            cx.observe(&app, |_, _, cx| cx.notify()).detach();
            MenuWindow(app)
        });
    })
    .unwrap();
    fixture
}

fn dispatch_menu_click(window: &mut Window, cx: &mut App, position: Point<Pixels>) {
    window.dispatch_event(
        MouseDownEvent {
            button: MouseButton::Left,
            position,
            click_count: 1,
            ..Default::default()
        }
        .to_platform_input(),
        cx,
    );
    window.dispatch_event(
        MouseUpEvent {
            button: MouseButton::Left,
            position,
            click_count: 1,
            ..Default::default()
        }
        .to_platform_input(),
        cx,
    );
}

fn change_and_click_menu(
    fixture: &Fixture,
    position: Point<Pixels>,
    change: impl FnOnce(&mut WindowView, &mut Context<WindowView>),
    cx: &mut TestAppContext,
) {
    // GPUI test mode draws dirty windows at effect flush. Keep mutation and
    // input within this update so the event actually uses the old frame.
    cx.update_window(fixture.window, |_, window, cx| {
        fixture.app.update(cx, change);
        dispatch_menu_click(window, cx, position);
    })
    .unwrap();
}

fn draw_menu(fixture: &Fixture, cx: &mut TestAppContext) {
    cx.run_until_parked();
    cx.update_window(fixture.window, |_, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    })
    .unwrap();
}

fn click_menu(fixture: &Fixture, position: Point<Pixels>, cx: &mut TestAppContext) {
    cx.update_window(fixture.window, |_, window, cx| {
        dispatch_menu_click(window, cx, position);
    })
    .unwrap();
}

fn menu_point(fixture: &Fixture, selector: &'static str, cx: &mut TestAppContext) -> Point<Pixels> {
    VisualTestContext::from_window(fixture.window, cx)
        .debug_bounds(selector)
        .expect("rendered menu control")
        .center()
}

fn open_removable(fixture: &Fixture, cx: &mut TestAppContext) {
    fixture.app.update(cx, |app, cx| {
        app.open_object_menu(
            ContentMenuRequest {
                source: TrackSource::Tracks(vec![fixture.ids[0]]),
                position: point(px(10.), px(10.)),
                play: None,
            },
            ContentGuard::None,
            Some(Command::RemoveTracks {
                track_ids: vec![fixture.ids[0]],
            }),
            None,
            None,
            cx,
        );
    });
}

#[gpui::test]
fn replaced_content_menu_rejects_old_mouse_frame_and_accepts_fresh_queue(cx: &mut TestAppContext) {
    let fixture = overlay_fixture(cx);
    fixture
        .app
        .update(cx, |app, cx| open_album(app, &fixture.album, cx));
    draw_menu(&fixture, cx);
    let queue = menu_point(&fixture, "content-queue", cx);
    change_and_click_menu(
        &fixture,
        queue,
        |app, cx| open_album(app, &fixture.other, cx),
        cx,
    );
    fixture.app.read_with(cx, |app, _| {
        assert!(matches!(&app.content_menu.as_ref().unwrap().source,
            TrackSource::Album { key, .. } if key == &fixture.other));
    });
    change_and_click_menu(
        &fixture,
        point(px(900.), px(650.)),
        |app, cx| {
            open_album(app, &fixture.other, cx);
        },
        cx,
    );
    assert!(
        fixture
            .app
            .read_with(cx, |app, _| app.content_menu.is_some())
    );
    draw_menu(&fixture, cx);
    let queue = menu_point(&fixture, "content-queue", cx);
    click_menu(&fixture, queue, cx);
    assert!(
        fixture
            .app
            .read_with(cx, |app, _| app.content_menu.is_none())
    );
    assert_eq!(queued_tracks(&fixture.runtime), [fixture.ids[3]]);
}

#[gpui::test]
fn replaced_content_confirmation_rejects_old_mouse_and_fresh_remove_still_works(
    cx: &mut TestAppContext,
) {
    let fixture = overlay_fixture(cx);
    open_removable(&fixture, cx);
    draw_menu(&fixture, cx);
    let remove = menu_point(&fixture, "content-remove", cx);
    click_menu(&fixture, remove, cx);
    draw_menu(&fixture, cx);
    let confirm = menu_point(&fixture, "content-confirm-remove", cx);
    // Even within one instance, Selection and LibraryRoot are distinct
    // confirmation pages. Keep the Selection frame while changing target.
    change_and_click_menu(
        &fixture,
        confirm,
        |app, cx| {
            app.set_content_menu_page(
                ContentMenuPage::ConfirmRemove(RemoveTarget::LibraryRoot),
                cx,
            );
        },
        cx,
    );
    assert!(fixture.app.read_with(cx, |app, _| {
        app.content_menu.as_ref().unwrap().page
            == ContentMenuPage::ConfirmRemove(RemoveTarget::LibraryRoot)
    }));
    assert_eq!(favorites(&fixture.runtime, &fixture.album).len(), 3);
    change_and_click_menu(
        &fixture,
        confirm,
        |app, cx| {
            app.open_object_menu(
                ContentMenuRequest {
                    source: TrackSource::Tracks(vec![fixture.ids[0]]),
                    position: point(px(10.), px(10.)),
                    play: None,
                },
                ContentGuard::None,
                Some(Command::RemoveTracks {
                    track_ids: vec![fixture.ids[0]],
                }),
                None,
                None,
                cx,
            );
        },
        cx,
    );
    fixture.app.read_with(cx, |app, _| {
        assert_eq!(
            app.content_menu.as_ref().unwrap().page,
            ContentMenuPage::Actions
        );
    });
    assert_eq!(favorites(&fixture.runtime, &fixture.album).len(), 3);
    draw_menu(&fixture, cx);
    let remove = menu_point(&fixture, "content-remove", cx);
    let queue = menu_point(&fixture, "content-queue", cx);
    cx.update_window(fixture.window, |_, window, cx| {
        dispatch_menu_click(window, cx, remove);
        // The retained main-page frame cannot enqueue from confirmation.
        dispatch_menu_click(window, cx, queue);
    })
    .unwrap();
    assert!(fixture.app.read_with(cx, |app, _| {
        app.content_menu.as_ref().unwrap().page
            == ContentMenuPage::ConfirmRemove(RemoveTarget::Selection)
    }));
    draw_menu(&fixture, cx);
    let confirm = menu_point(&fixture, "content-confirm-remove", cx);
    click_menu(&fixture, confirm, cx);
    assert!(
        fixture
            .app
            .read_with(cx, |app, _| app.content_menu.is_none())
    );
    assert_eq!(favorites(&fixture.runtime, &fixture.album).len(), 2);
}

#[gpui::test]
fn album_drop_rejects_stale_origin_and_transfers_current_full_album(cx: &mut TestAppContext) {
    let fixture = fixture(cx);
    let queue_len = || queued_tracks(&fixture.runtime).len();
    let revision = fixture.app.update(cx, |app, cx| {
        app.refresh(cx);
        app.state.library.album_revision
    });
    let ack =
        futures::executor::block_on(fixture.runtime.handle.request_command(Command::EditTrack {
            track_id: fixture.ids[0],
            title: Some("Changed during drag".into()),
            artist: None,
            album: None,
            decoder_hint: None,
            release_date: None,
        }));
    assert!(ack.is_success(), "{:?}", ack.error());
    fixture.app.update(cx, |app, cx| {
        app.refresh(cx);
        assert_ne!(app.state.library.album_revision, revision);
        app.drop_content(
            TrackSource::Album {
                key: fixture.album.clone(),
                revision,
            },
            DragDestination::Queue,
            cx,
        );
    });
    assert_eq!(queue_len(), 0);
    fixture.app.update(cx, |app, cx| {
        app.refresh(cx);
        app.drop_content(
            TrackSource::Album {
                key: fixture.album.clone(),
                revision: app.state.library.album_revision,
            },
            DragDestination::Queue,
            cx,
        );
    });
    assert_eq!(queue_len(), 3);
}

#[gpui::test]
fn album_favorites_dispatch_directly_and_preserve_full_album_scope(cx: &mut TestAppContext) {
    let fixture = fixture(cx);
    for favorite in [true, false] {
        fixture.app.update(cx, |app, cx| {
            open_album(app, &fixture.album, cx);
            app.content_action(ContentAction::Favorite(favorite), cx);
            assert!(app.content_menu.is_none());
        });
        command_fence(&fixture.runtime);
        assert_eq!(favorites(&fixture.runtime, &fixture.album), [favorite; 3]);
        assert_eq!(favorites(&fixture.runtime, &fixture.other), [false]);
    }
}

fn open_album_name(fixture: &Fixture, cx: &mut TestAppContext) -> Entity<playlists::Playlists> {
    let (owner, revision) = fixture.app.update(cx, |app, cx| {
        open_album(app, &fixture.album, cx);
        app.set_content_menu_page(ContentMenuPage::Playlists, cx);
        app.content_action(ContentAction::CreatePlaylist(fixture.window), cx);
        assert!(app.content_menu.is_none());
        (app.playlists.clone(), app.state.library.album_revision)
    });
    owner.read_with(cx, |owner, _| {
        assert_eq!(
            owner.staged_create_album(),
            Some((&fixture.album, revision))
        );
    });
    owner
}

fn playlist_id(runtime: &CoreRuntime, name: &str) -> Option<i64> {
    let ViewResponse::PlaylistSummaries(page) = runtime
        .handle
        .query(Query::PlaylistSummaries {
            query: None,
            offset: 0,
            limit: 10,
        })
        .result
        .unwrap()
    else {
        panic!("expected playlist summaries");
    };
    page.rows
        .iter()
        .find(|row| row.name == name)
        .map(|row| row.id)
}

#[gpui::test]
async fn album_name_dialog_stages_immediately_and_submits_the_full_album(cx: &mut TestAppContext) {
    let fixture = fixture(cx);
    let owner = open_album_name(&fixture, cx);
    assert_eq!(playlist_id(&fixture.runtime, "From Album"), None);
    owner.update(cx, |owner, cx| owner.submit_test_name("From Album", cx));
    cx.condition(&owner, |owner, _| !owner.editor_open()).await;
    let ViewResponse::PlaylistEntries(page) = fixture
        .runtime
        .handle
        .query(Query::PlaylistEntries {
            playlist_id: playlist_id(&fixture.runtime, "From Album").unwrap(),
            query: None,
            offset: 0,
            limit: 10,
        })
        .result
        .unwrap()
    else {
        panic!("expected playlist entries");
    };
    let [b, c, a, _outside] = fixture.ids;
    assert_eq!(
        page.rows.iter().map(|row| row.track_id).collect::<Vec<_>>(),
        [a, b, c]
    );
}

const RESELECT_ALBUM: &str = "Library changed. Reselect the album and try again.";

fn change_album(fixture: &Fixture) {
    let ack =
        futures::executor::block_on(fixture.runtime.handle.request_command(Command::EditTrack {
            track_id: fixture.ids[0],
            title: None,
            artist: None,
            album: Some("Changed".into()),
            decoder_hint: None,
            release_date: None,
        }));
    assert!(ack.is_success(), "{:?}", ack.error());
}

#[gpui::test]
async fn stale_album_name_submit_keeps_the_name_and_prompts_reselection(cx: &mut TestAppContext) {
    let fixture = fixture(cx);
    let owner = open_album_name(&fixture, cx);
    change_album(&fixture);
    owner.update(cx, |owner, cx| {
        owner.submit_test_name(" Keep this name ", cx)
    });
    cx.condition(&owner, |owner, cx| owner.test_name_error(cx).is_some())
        .await;
    owner.read_with(cx, |owner, cx| {
        assert_eq!(
            owner.test_name_error(cx),
            Some((" Keep this name ", RESELECT_ALBUM))
        );
    });
    assert_eq!(playlist_id(&fixture.runtime, "Keep this name"), None);
}

#[gpui::test]
fn stale_album_favorite_action_rejects_without_mutating(cx: &mut TestAppContext) {
    let fixture = fixture(cx);
    fixture
        .app
        .update(cx, |app, cx| open_album(app, &fixture.album, cx));
    change_album(&fixture);
    fixture.app.update(cx, |app, cx| {
        app.content_action(ContentAction::Favorite(true), cx);
        assert!(app.content_menu.is_none());
    });
    command_fence(&fixture.runtime);
    assert_eq!(
        fixture
            .runtime
            .handle
            .gui_snapshot()
            .system
            .last_error
            .as_deref(),
        Some(RESELECT_ALBUM)
    );
    assert_eq!(favorites(&fixture.runtime, &fixture.album), [false; 2]);
    assert_eq!(favorites(&fixture.runtime, &fixture.other), [false]);
}
