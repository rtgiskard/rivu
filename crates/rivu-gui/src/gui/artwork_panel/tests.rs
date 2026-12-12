use super::*;
use std::time::Duration;

fn runtime(manager: Arc<ArtworkManager>, cx: &mut gpui::TestAppContext) -> Entity<ArtworkRuntime> {
    cx.update(|cx| {
        let default = cx.new(|cx| DefaultArtwork::new(&Localizer::new("en"), cx));
        cx.new(|cx| {
            ArtworkRuntime::new(
                manager,
                default,
                ArtworkImageRegistry::default(),
                cx.new(|_| AnimationFrames::default()),
            )
        })
    })
}

fn panel_demand(
    node_id: u64,
    panel_id: u64,
    show_tab_bar: bool,
    options: ArtworkOptions,
) -> super::super::workspace::WorkspacePanels {
    use super::super::layout::{Layout, Node, Panel};

    let mut panels = super::super::workspace::WorkspacePanels::default();
    panels.reconcile(&Layout {
        root: Some(Node::Tabs {
            id: node_id,
            active: panel_id,
            panels: vec![Panel {
                id: panel_id,
                kind: "artwork".into(),
                show_tab_bar,
                audio_visualizer: None,
                artwork: Some(options),
            }],
        }),
        next_id: node_id.max(panel_id) + 1,
        locked: true,
    });
    panels
}

#[gpui::test]
fn hidden_image_release_preserves_panel_and_rotation_on_reveal(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        crate::gui::appearance::theme::set_theme(rivu_presentation::theme::Theme::default(), cx);
        crate::gui::appearance::fonts::publish(&gpui::font("sans-serif"), 12, cx);
    });

    let directory = tempfile::tempdir().unwrap();
    let track = rivu_protocol::test_support::artwork_track(directory.path().join("track.wav"));
    let manager = Arc::new(ArtworkManager::new(directory.path()));
    assert!(manager.load(crate::artwork_source(&track)).is_none());
    let config = ConfigSettings::default();
    let panels = panel_demand(
        1,
        2,
        false,
        ArtworkOptions {
            mode: ArtworkMode::Rotating,
            ..(&config).into()
        },
    );
    let owner = runtime(manager, cx);
    owner.update(cx, |owner, cx| {
        owner.sync(
            Some(&track),
            PlaybackStatus::Paused,
            &config,
            &panels,
            true,
            cx,
        );
        owner.instances.get_mut(&2).unwrap().rotation.angle = 0.75;
    });
    let window = cx.open_window(size(px(320.), px(320.)), {
        let owner = owner.clone();
        move |_, cx| ArtworkPanel::new(2, owner, cx)
    });
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
        owner.update(cx, |owner, cx| {
            owner.sync(
                Some(&track),
                PlaybackStatus::Paused,
                &config,
                &panels,
                false,
                cx,
            );
            owner.release_all_images(window, cx);
            owner.sync(
                Some(&track),
                PlaybackStatus::Paused,
                &config,
                &panels,
                true,
                cx,
            );
            let instance = &owner.instances[&2];
            assert!(instance.visible);
            assert!(instance.panel.as_ref().unwrap().upgrade().is_some());
            assert_angle(&instance.rotation, 0.75);
        });
        window.draw(cx).clear(cx);
    })
    .unwrap();
}

#[gpui::test]
fn panel_composes_a_default_cover_after_terminal_decode_failure(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        crate::gui::appearance::theme::set_theme(rivu_presentation::theme::Theme::default(), cx);
        crate::gui::appearance::fonts::publish(&gpui::font("sans-serif"), 12, cx);
    });
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("broken-animation.wav");
    let bytes = crate::gui::artwork::gif_with_corrupt_second_frame();
    rivu_metadata::artwork::test_support::pictures_wav(&path, 3, &[(&bytes, bytes.len(), 3)]);
    let track = rivu_protocol::test_support::artwork_track(path);
    let manager = Arc::new(ArtworkManager::new(directory.path()));
    manager.load(crate::artwork_source(&track)).unwrap();
    let owner = runtime(manager, cx);
    let config = ConfigSettings::default();
    let panels = panel_demand(
        1,
        2,
        false,
        ArtworkOptions {
            style: ArtworkStyle::Plain,
            ..(&config).into()
        },
    );
    owner.update(cx, |owner, cx| {
        owner.sync(
            Some(&track),
            PlaybackStatus::Paused,
            &config,
            &panels,
            true,
            cx,
        )
    });
    let handle = cx
        .open_window(size(px(320.), px(320.)), {
            let owner = owner.clone();
            move |_, cx| ArtworkPanel::new(2, owner, cx)
        })
        .into();
    cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        owner.update(cx, |owner, cx| {
            assert!(owner.view.decode_failed(cx));
            // Pending artwork also has a placeholder. A fresh cache isolates
            // fallback selection on this terminal frame.
            owner.default_artwork = cx.new(|cx| DefaultArtwork::new(&Localizer::new("en"), cx));
            cx.notify();
        });
        window.draw(cx).clear(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.draw(cx).clear(cx);
        owner
            .read(cx)
            .default_artwork
            .read(cx)
            .clone()
            .assert_composed_cover(cx, true);
    })
    .unwrap();
}

/// Evict `evicted`'s cached lookup by filling the manager with misses.
fn evict_by_pressure(
    manager: &ArtworkManager,
    evicted: &Track,
    ids: std::ops::Range<i64>,
    root: &std::path::Path,
) {
    for id in ids {
        let mut pressure = evicted.clone();
        pressure.id = id;
        pressure.path = root.join("pressure").join(format!("{id}.wav"));
        assert!(manager.load(crate::artwork_source(&pressure)).is_none());
    }
    assert!(
        manager
            .cached_result(crate::artwork_source(evicted))
            .is_none()
    );
}

#[gpui::test]
fn relocation_replaces_display_without_resetting_rotation(cx: &mut gpui::TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let [before, after] = crate::test_support::relocation_artwork_paths(directory.path());
    let original = rivu_protocol::test_support::artwork_track(before);
    let mut relocated = original.clone();
    relocated.path = after;
    let manager = Arc::new(ArtworkManager::new(directory.path()));
    let old = manager.load(crate::artwork_source(&original)).unwrap();
    let new = manager.load(crate::artwork_source(&relocated)).unwrap();
    assert_ne!(old, new);
    let config = ConfigSettings::default();
    let panels = panel_demand(
        1,
        2,
        false,
        ArtworkOptions {
            mode: ArtworkMode::Rotating,
            ..(&config).into()
        },
    );
    let sync = |owner: &mut ArtworkRuntime,
                track: &Track,
                visible: bool,
                cx: &mut Context<ArtworkRuntime>| {
        owner.sync(
            Some(track),
            PlaybackStatus::Paused,
            &config,
            &panels,
            visible,
            cx,
        );
    };
    let owner = runtime(manager, cx);
    owner.update(cx, |owner, cx| {
        sync(owner, &original, true, cx);
        assert!(!owner.view.replace(Some(old.clone()), cx));
        owner.instances.get_mut(&2).unwrap().rotation.angle = 0.75;
        sync(owner, &relocated, true, cx);
        assert!(!owner.view.replace(Some(new), cx));
        assert_eq!(owner.instances[&2].rotation.angle, 0.75);
        assert!(
            !rivu_metadata::artwork::ArtworkIdentity::new(crate::artwork_source(&original))
                .matches(crate::artwork_source(owner.track.as_ref().unwrap()))
        );
    });
    owner.update(cx, |owner, cx| {
        sync(owner, &relocated, false, cx);
        assert!(!owner.view.has_artwork());
    });
    cx.run_until_parked();
    owner.update(cx, |owner, cx| {
        evict_by_pressure(&owner.manager, &relocated, 100..170, directory.path());
        sync(owner, &relocated, true, cx);
        assert!(!owner.view.has_artwork());
        assert!(
            owner
                .loader
                .prepare(crate::artwork_source(&relocated))
                .is_none()
        );
        // Hide while the physical worker remains active, then change demand.
        sync(owner, &relocated, false, cx);
    });
    let mut missing = relocated.clone();
    missing.path = directory.path().join("missing/track.wav");
    owner.update(cx, |owner, cx| sync(owner, &missing, false, cx));
    cx.run_until_parked();
    owner.update(cx, |owner, cx| {
        assert!(
            owner
                .manager
                .cached_result(crate::artwork_source(&relocated))
                .is_some()
        );
        assert!(
            owner
                .manager
                .cached_result(crate::artwork_source(&missing))
                .is_none()
        );
        assert!(!owner.view.has_artwork());
        sync(owner, &missing, true, cx);
    });
    cx.run_until_parked();
    owner.update(cx, |owner, cx| {
        assert_eq!(
            owner.manager.cached_result(crate::artwork_source(&missing)),
            Some(None)
        );
        sync(owner, &missing, false, cx);
        sync(owner, &missing, true, cx);
        assert!(!owner.view.has_artwork());
        assert!(
            owner
                .loader
                .prepare(crate::artwork_source(&missing))
                .is_none()
        );
        evict_by_pressure(&owner.manager, &missing, 200..270, directory.path());
        std::fs::create_dir_all(missing.path.parent().unwrap()).unwrap();
        rivu_metadata::artwork::test_support::tagged_wav(&missing.path);
        sync(owner, &missing, true, cx);
    });
    cx.run_until_parked();
    owner.update(cx, |owner, cx| {
        // Eviction does not turn unchanged visible demand into another probe.
        assert!(
            owner
                .manager
                .cached_result(crate::artwork_source(&missing))
                .is_none()
        );
        assert!(!owner.view.has_artwork());
        sync(owner, &missing, false, cx);
        sync(owner, &missing, true, cx);
    });
    cx.run_until_parked();
    owner.update(cx, |owner, _| {
        assert!(owner.view.has_artwork());
    });
}

#[gpui::test]
fn repaired_path_retries_lookup_without_resetting_the_panel_rotation(
    cx: &mut gpui::TestAppContext,
) {
    let directory = tempfile::tempdir().unwrap();
    let manager = Arc::new(ArtworkManager::new(directory.path()));
    let original = rivu_protocol::test_support::artwork_track(directory.path().join("missing.wav"));
    assert!(manager.load(crate::artwork_source(&original)).is_none());
    let mut repaired = original.clone();
    repaired.path = directory.path().join("repaired.wav");
    rivu_metadata::artwork::test_support::tagged_wav(&repaired.path);
    let config = ConfigSettings::default();
    let panels = panel_demand(
        10,
        1,
        true,
        ArtworkOptions {
            mode: ArtworkMode::Rotating,
            style: ArtworkStyle::Plain,
            ..(&config).into()
        },
    );
    let artwork = runtime(manager.clone(), cx);
    artwork.update(cx, |this, cx| {
        this.sync(
            Some(&original),
            PlaybackStatus::Playing,
            &config,
            &panels,
            true,
            cx,
        );
        this.instances.get_mut(&1).unwrap().rotation.angle = 0.75;
        let frame_generation = this.frame_generation;
        this.sync(
            Some(&repaired),
            PlaybackStatus::Playing,
            &config,
            &panels,
            true,
            cx,
        );
        assert_eq!(this.track.as_ref().unwrap().path, repaired.path);
        assert_angle(&this.instances.get(&1).unwrap().rotation, 0.75);
        assert_eq!(this.frame_generation, frame_generation.wrapping_add(1));
    });
    cx.run_until_parked();
    artwork.update(cx, |this, cx| {
        let expected = manager.cached(crate::artwork_source(&repaired)).unwrap();
        assert!(!this.view.replace(Some(expected), cx));
        assert_angle(&this.instances.get(&1).unwrap().rotation, 0.75);
    });
}

fn rotating() -> RotationSettings {
    RotationSettings {
        mode: ArtworkMode::Rotating,
        period_seconds: 20.,
        direction: ArtworkDirection::Clockwise,
    }
}

fn assert_angle(rotation: &Rotation, expected: f64) {
    assert!((rotation.angle - expected).abs() < 1e-10);
}

#[test]
fn cover_decode_demand_preserves_short_edge_density() {
    for aspect in [2., 0.5] {
        assert_eq!(
            artwork_decode_side(px(512.), ArtworkStyle::Plain, Some(aspect)),
            px(1024.)
        );
        assert_eq!(
            artwork_decode_side(px(512.), ArtworkStyle::Vinyl, Some(aspect)),
            px(1024.)
        );
        assert_eq!(
            artwork_decode_side(px(512.), ArtworkStyle::Card, Some(aspect)),
            px(512.)
        );
    }
    assert_eq!(
        artwork_decode_side(px(512.), ArtworkStyle::Plain, Some(1.)),
        px(512.)
    );
    assert_eq!(
        artwork_decode_side(px(512.), ArtworkStyle::Plain, None),
        px(512.)
    );
}

#[test]
fn unchanged_sync_does_not_advance_between_animation_frames() {
    let start = Instant::now();
    let mut rotation = Rotation::new();
    rotation.sync(start, rotating(), true, true);
    rotation.advance(start);
    for millis in [50, 100, 200, 500, 999] {
        assert!(!rotation.sync(
            start + Duration::from_millis(millis),
            rotating(),
            true,
            false,
        ));
        assert_angle(&rotation, 0.);
    }
    rotation.advance(start + Duration::from_secs(1));
    assert_angle(&rotation, std::f64::consts::TAU / 20.);
}

#[test]
fn suspension_resumes_without_elapsed_catchup() {
    let start = Instant::now();
    let mut rotation = Rotation::new();
    rotation.sync(start, rotating(), true, true);
    rotation.advance(start);
    rotation.sync(start + Duration::from_secs(5), rotating(), false, false);
    assert_angle(&rotation, std::f64::consts::FRAC_PI_2);
    rotation.sync(start + Duration::from_secs(100), rotating(), true, false);
    rotation.advance(start + Duration::from_secs(100));
    assert_angle(&rotation, std::f64::consts::FRAC_PI_2);
    rotation.advance(start + Duration::from_secs(105));
    assert_angle(&rotation, std::f64::consts::PI);
}

#[test]
fn static_stop_and_track_switch_reset_upright() {
    let start = Instant::now();
    for (settings, reset) in [
        (
            RotationSettings {
                mode: ArtworkMode::Static,
                ..rotating()
            },
            false,
        ),
        (rotating(), true),
    ] {
        let mut rotation = Rotation::new();
        rotation.sync(start, rotating(), true, true);
        rotation.advance(start);
        rotation.advance(start + Duration::from_secs(5));
        rotation.sync(start + Duration::from_secs(5), settings, false, reset);
        assert_angle(&rotation, 0.);
        rotation.advance(start + Duration::from_secs(100));
        assert_angle(&rotation, 0.);
    }
}

#[test]
fn speed_and_direction_preserve_angle_and_use_new_rate() {
    let start = Instant::now();
    let mut rotation = Rotation::new();
    rotation.sync(start, rotating(), true, true);
    rotation.advance(start);
    rotation.advance(start + Duration::from_secs(5));
    let next = RotationSettings {
        period_seconds: 40.,
        direction: ArtworkDirection::Counterclockwise,
        ..rotating()
    };
    rotation.sync(start + Duration::from_secs(5), next, true, false);
    assert_angle(&rotation, std::f64::consts::FRAC_PI_2);
    rotation.advance(start + Duration::from_secs(5));
    rotation.advance(start + Duration::from_secs(10));
    assert_angle(&rotation, std::f64::consts::FRAC_PI_4);
}

#[test]
fn long_rotation_wraps() {
    let start = Instant::now();
    let mut rotation = Rotation::new();
    rotation.sync(start, rotating(), true, true);
    rotation.advance(start);
    rotation.advance(start + Duration::from_secs(45));
    assert_angle(&rotation, std::f64::consts::FRAC_PI_2);
}

#[test]
fn styled_artwork_stays_bounded_and_concentric_at_fractional_scale() {
    let bounds = Bounds {
        origin: point(px(10.25), px(20.25)),
        size: size(px(997.5), px(601.25)),
    };
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let center = bounds
            .center()
            .map(|coordinate| (f32::from(coordinate) * scale).round());
        for style in [
            ArtworkStyle::Plain,
            ArtworkStyle::Vinyl,
            ArtworkStyle::Glass,
            ArtworkStyle::Halo,
            ArtworkStyle::Metal,
            ArtworkStyle::Card,
            ArtworkStyle::Duotone,
        ] {
            let circle = artwork_bounds(bounds, style, scale);
            assert!(circle.size.width >= px(0.0));
            assert!(circle.size.width <= bounds.size.height);
            assert_eq!(circle.size.width, circle.size.height);
            let actual = circle
                .center()
                .map(|coordinate| f32::from(coordinate) * scale);
            assert!((actual.x - center.x).abs() < 0.001);
            assert!((actual.y - center.y).abs() < 0.001);
        }
    }
}

#[test]
fn card_preserves_inner_square_and_bounds_every_rotated_corner() {
    for (width, height) in [(32., 96.), (400., 200.), (200., 400.), (997.5, 601.25)] {
        let bounds = Bounds {
            origin: point(px(10.25), px(20.25)),
            size: size(px(width), px(height)),
        };
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let card = artwork_bounds(bounds, ArtworkStyle::Card, scale);
            for step in 0..32 {
                let angle = step as f32 * std::f32::consts::TAU / 32.;
                let extent = card.size.width * (angle.cos().abs() + angle.sin().abs()) / 2.;
                let center = card.center();
                assert!(center.x - extent >= bounds.origin.x);
                assert!(center.y - extent >= bounds.origin.y);
                assert!(center.x + extent <= bounds.origin.x + bounds.size.width);
                assert!(center.y + extent <= bounds.origin.y + bounds.size.height);
            }
        }
    }
}
