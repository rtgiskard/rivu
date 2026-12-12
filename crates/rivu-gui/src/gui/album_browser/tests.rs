use super::{AlbumCover, AlbumCovers, anchored_index};
use crate::gui::artwork::{ArtworkImageRegistry, ArtworkLoader, owned_artwork_source};
use rivu_metadata::artwork::{ArtworkIdentity, ArtworkManager, test_support::tagged_wav};
use rivu_protocol::model::ArtworkSource;

fn cover_source(path: std::path::PathBuf) -> ArtworkSource {
    ArtworkSource {
        id: 1,
        path,
        fingerprint: None,
    }
}

#[gpui::test]
fn stats_refresh_retains_cover_demand_and_in_flight_completion(cx: &mut gpui::TestAppContext) {
    use rivu_protocol::{
        model::{AlbumKey, AlbumSummary, Page},
        response::{QueryResponse, QueryRevisions, ViewResponse},
    };

    for positive in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cover.wav");
        if positive {
            tagged_wav(&path);
        }
        let manager = ArtworkManager::new(directory.path());
        let images = ArtworkImageRegistry::default();
        let mut model = super::AlbumModel::default();
        let revisions = QueryRevisions::default();
        let now = cx.update(|cx| cx.background_executor().now());
        model.sync(true, revisions, 2, now);
        let cards = model.prepare().unwrap();
        let card = AlbumSummary {
            key: AlbumKey {
                directory: directory.path().to_owned(),
                title: "Album".into(),
            },
            artist: "Artist".into(),
            track_count: 1,
            representative: cover_source(path),
        };
        model.complete_page(
            &cards.query,
            cards.generation,
            QueryResponse {
                revisions,
                result: Ok(ViewResponse::Albums(Page {
                    total: 1,
                    rows: vec![card.clone()],
                })),
            },
            revisions,
            "wrong response",
            now,
        );
        model.retire_worker();
        let mut covers = AlbumCovers::default();
        let mut loader = ArtworkLoader::default();
        let active = cx.update(|cx| {
            let source = |index| model.albums().get(index).map(|album| &album.representative);
            covers.sync(0..1, source, &manager, &images, cx);
            covers.prepare(source, &manager, &mut loader, cx).0.unwrap()
        });
        let sources = covers.sources.clone();
        let current = QueryRevisions {
            library: 1,
            ..revisions
        };
        assert!(!model.albums_need_refresh(current));
        let change = model.sync(true, current, 2, now);
        assert!(!change.data.any());
        assert!(!change.visibility && !change.demand);
        assert_eq!(model.albums().get(0), Some(&card));
        assert!(model.prepare().is_none());
        assert_eq!(covers.sources, sources);
        assert!(covers.pending.is_empty());
        assert!(loader.prepare(owned_artwork_source(&active)).is_none());
        let loaded = manager.load(owned_artwork_source(&active));
        assert_eq!(loaded.is_some(), positive);
        assert!(loader.finish(owned_artwork_source(&active)).is_some());
        cx.update(|cx| {
            let source = |index| model.albums().get(index).map(|album| &album.representative);
            assert_eq!(
                covers.complete(&active, loaded.as_ref(), source, cx),
                positive
            );
            assert!(!covers.sync(0..1, source, &manager, &images, cx));
            assert!(
                covers
                    .prepare(source, &manager, &mut loader, cx)
                    .0
                    .is_none()
            );
            assert_eq!(covers.views[&0].view.has_artwork(), positive);
            assert_eq!(covers.views[&0].negative.is_some(), !positive);
            covers.clear(cx);
            assert!(covers.views.is_empty());
            assert!(covers.sources.is_empty());
            assert!(covers.pending.is_empty());
        });
    }
}

#[gpui::test]
fn removed_presentation_releases_cover_demand(cx: &mut gpui::TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cover.wav");
    tagged_wav(&path);
    let source = cover_source(path);
    let manager = ArtworkManager::new(directory.path());
    let loaded = manager.load(owned_artwork_source(&source)).unwrap();
    let mut covers = AlbumCovers::default();
    cx.update(|cx| {
        let images = ArtworkImageRegistry::default();
        covers.sync(0..1, |_| Some(&source), &manager, &images, cx);
        assert!(covers.views[&0].view.has_artwork());
        // Failed/retired pages remove display rows without changing the viewport.
        covers.sync(0..1, |_| None, &manager, &images, cx);
        assert!(covers.views.is_empty());
        assert!(covers.sources.is_empty());
        assert!(covers.pending.is_empty());
    });
    drop(loaded);
}

#[gpui::test]
fn pending_album_tracks_expose_failure_copy_and_retry(cx: &mut gpui::TestAppContext) {
    use crate::gui::feature::FeatureContext;
    use crate::test_support::CoreRuntime;
    use gpui::{prelude::*, *};
    use rivu_protocol::response::{QueryError, QueryResponse};

    struct LoadingTrack(Entity<super::AlbumBrowser>);

    impl Render for LoadingTrack {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.0.update(cx, |browser, cx| {
                browser.track_loading_row(0, px(24.), cx).w(px(240.))
            })
        }
    }

    cx.executor().allow_parking();
    cx.update(|cx| {
        crate::gui::appearance::theme::set_theme(rivu_presentation::theme::Theme::default(), cx);
        crate::gui::appearance::fonts::publish(&gpui::font("sans-serif"), 12, cx);
        rivu_ui::input::Input::init(cx);
    });
    let directory = tempfile::tempdir().unwrap();
    let runtime = CoreRuntime::start_quiet(directory.path());
    let context = FeatureContext::for_test(runtime.handle.clone());
    let default_artwork = cx.new(|cx| super::DefaultArtwork::new(&context.i18n, cx));
    let browser = cx.new(|cx| {
        super::AlbumBrowser::new(
            1,
            context,
            std::sync::Arc::new(ArtworkManager::new(directory.path())),
            default_artwork,
            ArtworkImageRegistry::default(),
            cx,
        )
    });
    let revisions = runtime.handle.gui_snapshot().query_revisions(None);
    let pending = browser.update(cx, |browser, cx| {
        let now = cx.background_executor().now();
        browser.model.sync(true, revisions, 2, now);
        browser.model.select(
            Some(rivu_protocol::model::AlbumKey {
                directory: directory.path().join("album"),
                title: "Album".into(),
            }),
            now,
        );
        browser.model.prepare().unwrap()
    });
    let window = cx.add_window(|_, _| LoadingTrack(browser.clone()));
    let handle = window.into();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
        .unwrap();

    let error = "Album page failed: Unicode 路径\nFull diagnostic";
    browser.update(cx, |browser, cx| {
        browser.model.timeout(
            &pending.query,
            pending.generation,
            QueryResponse {
                revisions,
                result: Err(QueryError::Message(error.into())),
            },
            revisions,
            cx.background_executor().now(),
        );
    });
    cx.update_window(handle, |_, window, cx| {
        window.draw(cx).clear(cx);
        window.focus_next(cx);
    })
    .unwrap();
    for retry in [false, true] {
        cx.update_window(handle, |_, window, cx| {
            window.draw(cx).clear(cx);
            let keystroke = Keystroke::parse("enter").unwrap();
            window.dispatch_event(
                KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
            window.focus_next(cx);
        })
        .unwrap();
        assert_eq!(
            browser.read_with(cx, |browser, _| browser.model.tracks().error(0).is_none()),
            retry,
        );
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(error),
        );
    }
    // Retry must leave the expired physical worker in charge of retirement.
    browser.update(cx, |browser, _| assert!(browser.model.prepare().is_none()));
    cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
        .unwrap();
}

#[gpui::test]
fn positive_cover_completion_survives_shared_cache_pressure(cx: &mut gpui::TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cover.wav");
    tagged_wav(&path);
    let manager = ArtworkManager::new(directory.path());
    let mut source = cover_source(path);
    let mut held = Vec::new();
    for id in 1..=64 {
        source.id = id;
        held.push(manager.load(owned_artwork_source(&source)).unwrap());
    }
    source.id = 65;
    // The worker's result must stay leased while the GUI callback is queued.
    let completed = manager.load(owned_artwork_source(&source)).unwrap();
    let mut pressure = source.clone();
    pressure.id = 66;
    drop(manager.load(owned_artwork_source(&pressure)));

    let mut cover = AlbumCover::new(ArtworkImageRegistry::default());
    cx.update(|cx| {
        assert!(cover.complete(&source, Some(&source), Some(&completed), cx));
        assert!(cover.view.has_artwork());
        assert!(cover.negative.is_none());
    });
    drop(completed);
    drop(held);
    for id in 67..140 {
        pressure.id = id;
        drop(manager.load(owned_artwork_source(&pressure)));
    }
    assert!(
        manager
            .cached_result(owned_artwork_source(&source))
            .is_some()
    );
    cx.update(|cx| {
        assert_eq!(cover.sync(&source, &manager, cx), (false, false));
        assert!(cover.view.has_artwork());
    });
}

#[gpui::test]
fn shared_completions_reach_waiting_cards_without_new_loads(cx: &mut gpui::TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cover.wav");
    tagged_wav(&path);
    let first = cover_source(path.clone());
    let mut second = cover_source(path);
    second.id += 1;
    let mut negative = cover_source(directory.path().join("missing.wav"));
    negative.id += 2;
    let sources = [first, second, negative];
    let manager = ArtworkManager::new(directory.path());
    let mut covers = AlbumCovers::default();
    let mut loader = ArtworkLoader::default();
    cx.update(|cx| {
        covers.sync(
            0..sources.len(),
            |index| sources.get(index),
            &manager,
            &ArtworkImageRegistry::default(),
            cx,
        );
    });
    let active = cx
        .update(|cx| {
            covers
                .prepare(|index| sources.get(index), &manager, &mut loader, cx)
                .0
        })
        .unwrap();
    // Another consumer finishes both waiting sources while this panel loads A.
    let external = manager.load(owned_artwork_source(&sources[1])).unwrap();
    assert!(manager.load(owned_artwork_source(&sources[2])).is_none());
    let completed = manager.load(owned_artwork_source(&active)).unwrap();
    assert!(loader.finish(owned_artwork_source(&active)).is_some());
    cx.update(|cx| {
        covers.complete(&active, Some(&completed), |index| sources.get(index), cx);
        let (next, changed) = covers.prepare(|index| sources.get(index), &manager, &mut loader, cx);
        assert!(next.is_none());
        assert!(changed);
        assert!(covers.views[&0].view.has_artwork());
        assert!(covers.views[&1].view.has_artwork());
        assert!(!covers.views[&2].view.has_artwork());
        assert!(
            covers.views[&2]
                .negative
                .as_ref()
                .unwrap()
                .matches(owned_artwork_source(&sources[2]))
        );
    });
    drop(external);
    let mut pressure = sources[2].clone();
    for id in 10..106 {
        pressure.id = id;
        drop(manager.load(owned_artwork_source(&pressure)));
    }
    assert!(
        manager
            .cached_result(owned_artwork_source(&sources[2]))
            .is_none()
    );
    cx.update(|cx| {
        covers.sync(
            0..sources.len(),
            |index| sources.get(index),
            &manager,
            &ArtworkImageRegistry::default(),
            cx,
        );
        assert!(
            covers
                .prepare(|index| sources.get(index), &manager, &mut loader, cx)
                .0
                .is_none()
        );
        assert!(covers.views[&1].view.has_artwork());
        assert!(
            covers.views[&2]
                .negative
                .as_ref()
                .unwrap()
                .matches(owned_artwork_source(&sources[2]))
        );
    });
}

#[gpui::test]
fn completed_negative_covers_beyond_shared_capacity_converge(cx: &mut gpui::TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let manager = ArtworkManager::new(directory.path());
    let sources: Vec<_> = (1..=96)
        .map(|id| {
            let mut source = cover_source(directory.path().join(format!("missing-{id}.wav")));
            source.id = id;
            source
        })
        .collect();
    let mut covers = AlbumCovers::default();
    let mut loader = ArtworkLoader::default();
    cx.update(|cx| {
        covers.sync(
            0..sources.len(),
            |index| sources.get(index),
            &manager,
            &ArtworkImageRegistry::default(),
            cx,
        );
    });
    for source in &sources {
        let next = cx
            .update(|cx| {
                covers
                    .prepare(|index| sources.get(index), &manager, &mut loader, cx)
                    .0
            })
            .unwrap();
        assert!(
            ArtworkIdentity::new(owned_artwork_source(source)).matches(owned_artwork_source(&next))
        );
        assert!(
            cx.update(|cx| covers
                .prepare(|index| sources.get(index), &manager, &mut loader, cx)
                .0)
                .is_none()
        );
        let completed = manager.load(owned_artwork_source(&next));
        assert!(completed.is_none());
        assert_eq!(
            manager.cached_result(owned_artwork_source(source)),
            Some(None)
        );
        assert!(loader.finish(owned_artwork_source(&next)).is_some());
        cx.update(|cx| {
            covers.complete(&next, completed.as_ref(), |index| sources.get(index), cx);
        });
    }
    assert!(
        manager
            .cached_result(owned_artwork_source(&sources[0]))
            .is_none()
    );
    assert!(
        cx.update(|cx| covers
            .prepare(|index| sources.get(index), &manager, &mut loader, cx)
            .0)
            .is_none()
    );
    for (index, source) in sources.iter().enumerate() {
        let cover = covers.views.get_mut(&index).unwrap();
        cx.update(|cx| {
            assert_eq!(cover.sync(source, &manager, cx), (false, false));
            assert!(!cover.view.has_artwork());
        });
    }
}

#[gpui::test]
fn obsolete_or_relocated_negative_completion_cannot_claim_current_demand(
    cx: &mut gpui::TestAppContext,
) {
    let directory = tempfile::tempdir().unwrap();
    let manager = ArtworkManager::new(directory.path());
    let source = cover_source(directory.path().join("missing.wav"));
    let negative = manager.load(owned_artwork_source(&source));
    assert!(negative.is_none());
    assert_eq!(
        manager.cached_result(owned_artwork_source(&source)),
        Some(None)
    );
    let mut current = source.clone();
    current.path = directory.path().join("available.wav");
    tagged_wav(&current.path);
    let mut cover = AlbumCover::new(ArtworkImageRegistry::default());
    let mut replaced = source.clone();
    replaced.fingerprint = Some("replacement".into());
    cx.update(|cx| {
        assert!(!cover.complete(&source, None, negative.as_ref(), cx));
        assert!(cover.negative.is_none());
        assert!(!cover.complete(&source, Some(&replaced), negative.as_ref(), cx));
        assert!(cover.negative.is_none());
        assert!(!cover.complete(&source, Some(&current), negative.as_ref(), cx));
        assert!(cover.negative.is_none());
        cover.complete(&source, Some(&source), negative.as_ref(), cx);
    });
    cx.update(|cx| assert!(cover.sync(&current, &manager, cx).1));
    let recovered = manager.load(owned_artwork_source(&current)).unwrap();
    cx.update(|cx| {
        assert!(cover.complete(&current, Some(&current), Some(&recovered), cx));
        assert!(cover.view.has_artwork());
        assert!(cover.negative.is_none());
    });
}

#[gpui::test]
fn one_source_completion_publishes_to_every_current_card(cx: &mut gpui::TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cover.wav");
    tagged_wav(&path);
    let first = cover_source(path);
    let mut second = cover_source(directory.path().join("missing.wav"));
    second.id = first.id + 1;
    let sources = [first.clone(), second.clone(), first.clone()];
    let manager = ArtworkManager::new(directory.path());
    let mut covers = AlbumCovers::default();
    let mut loader = ArtworkLoader::default();
    cx.update(|cx| {
        covers.sync(
            0..sources.len(),
            |index| sources.get(index),
            &manager,
            &ArtworkImageRegistry::default(),
            cx,
        );
    });
    let next = cx
        .update(|cx| {
            covers
                .prepare(|index| sources.get(index), &manager, &mut loader, cx)
                .0
        })
        .unwrap();
    assert!(
        ArtworkIdentity::new(owned_artwork_source(&first)).matches(owned_artwork_source(&next))
    );
    let completed = manager.load(owned_artwork_source(&next)).unwrap();
    assert!(loader.finish(owned_artwork_source(&next)).is_some());
    cx.update(|cx| {
        assert!(covers.complete(&next, Some(&completed), |index| sources.get(index), cx));
        assert!(covers.views[&0].view.has_artwork());
        assert!(!covers.views[&1].view.has_artwork());
        assert!(covers.views[&2].view.has_artwork());
    });
    let next = cx
        .update(|cx| {
            covers
                .prepare(|index| sources.get(index), &manager, &mut loader, cx)
                .0
        })
        .unwrap();
    assert!(
        ArtworkIdentity::new(owned_artwork_source(&second)).matches(owned_artwork_source(&next))
    );
    let completed = manager.load(owned_artwork_source(&next));
    assert!(loader.finish(owned_artwork_source(&next)).is_some());
    cx.update(|cx| {
        covers.complete(&next, completed.as_ref(), |index| sources.get(index), cx);
    });
    assert!(
        cx.update(|cx| covers
            .prepare(|index| sources.get(index), &manager, &mut loader, cx)
            .0)
            .is_none()
    );
}

#[gpui::test]
fn changed_viewport_waits_for_retirement_and_rejects_old_source(cx: &mut gpui::TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let old = cover_source(directory.path().join("missing.wav"));
    let mut discarded = old.clone();
    discarded.id += 1;
    let previous = [old.clone(), discarded];
    let mut current = old.clone();
    current.path = directory.path().join("available.wav");
    tagged_wav(&current.path);
    let manager = ArtworkManager::new(directory.path());
    let mut covers = AlbumCovers::default();
    let mut loader = ArtworkLoader::default();
    cx.update(|cx| {
        covers.sync(
            0..2,
            |index| previous.get(index),
            &manager,
            &ArtworkImageRegistry::default(),
            cx,
        );
    });
    let active = cx
        .update(|cx| {
            covers
                .prepare(|index| previous.get(index), &manager, &mut loader, cx)
                .0
        })
        .unwrap();
    assert!(
        ArtworkIdentity::new(owned_artwork_source(&old)).matches(owned_artwork_source(&active))
    );
    // A page can arrive for the latest viewport while the old load is physical.
    cx.update(|cx| {
        covers.sync(
            2..3,
            |_| None,
            &manager,
            &ArtworkImageRegistry::default(),
            cx,
        );
    });
    assert!(
        cx.update(|cx| covers.prepare(|_| None, &manager, &mut loader, cx).0)
            .is_none()
    );
    let latest = |index| (index == 2).then_some(&current);
    cx.update(|cx| {
        covers.sync(2..3, latest, &manager, &ArtworkImageRegistry::default(), cx);
    });
    assert!(
        cx.update(|cx| covers.prepare(latest, &manager, &mut loader, cx).0)
            .is_none()
    );
    let negative = manager.load(owned_artwork_source(&active));
    assert!(negative.is_none());
    assert!(loader.finish(owned_artwork_source(&active)).is_some());
    cx.update(|cx| {
        assert!(!covers.complete(&active, negative.as_ref(), latest, cx));
        assert!(covers.views[&2].negative.is_none());
        assert!(!covers.views[&2].view.has_artwork());
    });
    let next = cx
        .update(|cx| covers.prepare(latest, &manager, &mut loader, cx).0)
        .unwrap();
    assert!(
        ArtworkIdentity::new(owned_artwork_source(&current)).matches(owned_artwork_source(&next))
    );
    let completed = manager.load(owned_artwork_source(&next)).unwrap();
    assert!(loader.finish(owned_artwork_source(&next)).is_some());
    cx.update(|cx| {
        assert!(covers.complete(&next, Some(&completed), latest, cx));
        assert!(covers.views[&2].view.has_artwork());
    });
    assert!(
        cx.update(|cx| covers.prepare(latest, &manager, &mut loader, cx).0)
            .is_none()
    );
}

#[test]
fn reflow_retains_anchor_until_user_scrolls() {
    let anchor = anchored_index(Some(8), 2, 3, 24);
    assert_eq!(anchor, 8);
    let anchor = anchored_index(Some(anchor), 2, 4, 24);
    assert_eq!(anchor, 8);
    assert_eq!(anchored_index(Some(anchor), 3, 4, 24), 12);
    assert_eq!(anchored_index(Some(22), 7, 3, 10), 9);
}
