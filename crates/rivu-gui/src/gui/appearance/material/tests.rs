use super::*;
use core::prelude::v1::test;

#[test]
fn every_material_restores_its_own_persisted_and_preview_parameters() {
    let mut preferences = MaterialPreferences::default();
    for (index, material) in MaterialPreset::ALL.into_iter().enumerate() {
        assert_eq!(material.spec().id, material);
        let mut parameters = MaterialParameters::preset(material);
        parameters.panel_alpha = (index + 1) as f32 / 100.;
        preferences.presets.insert(material, parameters);
    }
    let mut session = MaterialSession::from_preferences(&preferences);
    for material in MaterialPreset::ALL {
        session.apply(MaterialIntent::Select(material));
        assert_eq!(session.settings, preferences.presets[&material]);
        if material.is_texture() {
            assert!(session.apply(MaterialIntent::Set {
                material,
                parameter: MaterialParameter::Alpha,
                value: 0.9,
            }));
        }
    }
    for material in MaterialPreset::ALL {
        session.apply(MaterialIntent::Select(material));
        let expected = if material.is_texture() {
            0.9
        } else {
            preferences.presets[&material].panel_alpha
        };
        assert_eq!(session.settings.panel_alpha, expected);
        if material.is_texture() {
            assert!(!session.apply(MaterialIntent::Select(material)));
            assert_eq!(session.settings.panel_alpha, expected);
            session.apply(MaterialIntent::Reset(material));
            assert_eq!(session.settings, MaterialParameters::preset(material));
        }
    }
}

#[gpui::test]
fn missing_or_disabled_material_session_never_paints_domain_default(cx: &mut gpui::TestAppContext) {
    use crate::gui::{appearance::ambient::Atmosphere, artwork::ArtworkImageRegistry};
    use rivu_metadata::artwork::ArtworkManager;
    use std::sync::Arc;

    std::fs::create_dir_all(".cache").unwrap();
    let directory = tempfile::tempdir_in(".cache").unwrap();
    let manager = Arc::new(ArtworkManager::new(directory.path()));
    let atmosphere = cx.new(|_| Atmosphere::new(manager, ArtworkImageRegistry::default()));
    let default_artwork = cx.new(|cx| {
        crate::gui::artwork::DefaultArtwork::new(&rivu_presentation::i18n::Localizer::new("en"), cx)
    });
    let window = cx.add_empty_window();
    window.update(|window, cx| {
        let theme = rivu_presentation::theme::palette(rivu_presentation::theme::Theme::RivuDark);
        assert_eq!(MaterialPreset::current(cx), None);
        let frame = MaterialFrame::sample(&atmosphere, &default_artwork, window, cx);
        assert!(frame.backdrop(theme).is_none());
        cx.default_global::<MaterialSession>();
        assert_eq!(MaterialPreset::current(cx), None);
        for material in MaterialPreset::ALL {
            cx.default_global::<MaterialSession>()
                .apply(MaterialIntent::Select(material));
            let frame = MaterialFrame::sample(&atmosphere, &default_artwork, window, cx);
            assert_eq!(frame.material, None);
            assert!(!frame.motion);
            assert!(frame.previous.is_none());
            assert!(frame.current.is_none());
            assert!(frame.surface.is_none());
            assert!(frame.backdrop(theme).is_none());
            let mut panel = div()
                .id("disabled-material")
                .border_color(rgb(theme.accent));
            let border = panel.style().border_color;
            let mut panel = frame.panel(panel, PanelKind::Transport.key(), theme, 1.);
            assert_eq!(panel.style().border_color, border);
        }
        cx.default_global::<MaterialSession>()
            .apply(MaterialIntent::Select(MaterialPreset::Satin));
        cx.default_global::<MaterialSession>()
            .apply(MaterialIntent::SetEnabled(true));
        assert_eq!(MaterialPreset::current(cx), Some(MaterialPreset::Satin));
    });
}

#[test]
fn disabled_session_preserves_selected_overrides_when_enabling_effects() {
    let mut preferences = MaterialPreferences {
        selected: MaterialPreset::Satin,
        enabled: false,
        ..Default::default()
    };
    let mut satin = MaterialParameters::preset(MaterialPreset::Satin);
    satin.panel_alpha = 0.37;
    preferences.presets.insert(MaterialPreset::Satin, satin);
    let mut session = MaterialSession::from_preferences(&preferences);
    assert_eq!(session.material, MaterialPreset::Satin);
    assert!(!session.enabled);
    assert_eq!(session.settings.panel_alpha, 0.37);
    assert!(session.apply(MaterialIntent::SetEnabled(true)));
    session
        .change(MaterialIntent::SetEnabled(true))
        .apply_to(&mut preferences);
    session.reconcile(&preferences);
    assert!(session.enabled);
    assert_eq!(session.material, MaterialPreset::Satin);
    assert_eq!(session.settings.panel_alpha, 0.37);
}

#[test]
fn persisted_material_initialization_and_pending_preview_reconcile() {
    let mut preferences = MaterialPreferences::default();
    MaterialChange::Select(MaterialPreset::StillWater).apply_to(&mut preferences);
    MaterialChange::SetEnabled(false).apply_to(&mut preferences);
    MaterialChange::SetParameter {
        preset: MaterialPreset::StillWater,
        parameter: rivu_format::config::material::MaterialParameter::Wave,
        value: 9.,
    }
    .apply_to(&mut preferences);
    let mut session = MaterialSession::from_preferences(&preferences);
    assert_eq!(session.material, MaterialPreset::StillWater);
    assert!(!session.enabled);
    assert_eq!(session.settings.wave, 9.);
    for (parameter, value) in [
        (MaterialParameter::Wave, 9.5),
        (MaterialParameter::Speed, 0.8),
    ] {
        let intent = MaterialIntent::Set {
            material: MaterialPreset::StillWater,
            parameter,
            value,
        };
        assert!(session.apply(intent));
        session.begin_save();
        session.change(intent).apply_to(&mut preferences);
    }
    let preview = session.settings;
    session.reconcile(&MaterialPreferences::default());
    assert_eq!(session.settings, preview);
    session.finish_save(&MaterialPreferences::default());
    assert_eq!(session.settings, preview);
    session.finish_save(&preferences);
    assert_eq!(session.settings, preview);
    assert_eq!(
        MaterialSession::from_preferences(&preferences).settings,
        preview
    );
}

#[test]
fn interaction_strength_previews_persists_reconciles_and_restores_globally() {
    let mut preferences = MaterialPreferences {
        interaction_background_strength: 0.63,
        ..Default::default()
    };
    let mut session = MaterialSession::from_preferences(&preferences);
    assert_eq!(session.interaction_background_strength, 0.63);
    let previous = session.snapshot();
    assert!(session.apply(MaterialIntent::SetInteractionBackgroundStrength(0.41)));
    session.restore(previous);
    assert_eq!(session.interaction_background_strength, 0.63);

    for strength in [0., 1., 0.41] {
        let intent = MaterialIntent::SetInteractionBackgroundStrength(strength);
        assert!(session.apply(intent));
        assert!(!session.apply(intent));
        session.begin_save();
        session.change(intent).apply_to(&mut preferences);
        assert_eq!(preferences.interaction_background_strength, strength);
        session.reconcile(&MaterialPreferences::default());
        assert_eq!(session.interaction_background_strength, strength);
        session.finish_save(&preferences);
        assert_eq!(session.interaction_background_strength, strength);
    }
    for material in MaterialPreset::ALL {
        session.apply(MaterialIntent::Select(material));
        session.apply(MaterialIntent::Reset(material));
        assert_eq!(session.interaction_background_strength, 0.41);
        assert!(!session.modified());
    }
    assert_eq!(
        MaterialSession::from_preferences(&preferences).interaction_background_strength,
        0.41
    );
    session.reconcile(&MaterialPreferences::default());
    assert_eq!(session.interaction_background_strength, 0.28);
}

#[test]
fn interaction_strength_rejects_invalid_preview_values() {
    let mut session = MaterialSession::default();
    for strength in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
        assert!(!session.apply(MaterialIntent::SetInteractionBackgroundStrength(strength)));
        assert_eq!(session.interaction_background_strength, 0.28);
    }
}

#[test]
fn registered_artwork_panel_receives_playback_stage_treatment() {
    let theme = rivu_presentation::theme::palette(rivu_presentation::theme::Theme::RivuDark);
    let frame = MaterialFrame {
        material: Some(MaterialPreset::Stage),
        settings: MaterialParameters::preset(MaterialPreset::Stage),
        motion: false,
        previous: None,
        current: None,
        weight: 1.,
        texture_fallback: None,
        cover_blur: None,
        surface: None,
        fallback: None,
    };
    let panel = |kind: PanelKind| frame.panel(div().id(kind.key()), kind.key(), theme, 1.);
    let mut artwork = panel(PanelKind::Artwork);
    let mut transport = panel(PanelKind::Transport);
    let mut library = panel(PanelKind::Library);
    let mut expected = div().border_color(rgb(theme.accent).alpha(0.42));
    assert_eq!(artwork.style().border_color, expected.style().border_color);
    assert_eq!(artwork.style().border_color, transport.style().border_color);
    assert_ne!(artwork.style().border_color, library.style().border_color);
}

#[gpui::test]
fn material_surface_mapping_preserves_row_rendering_contract(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        assert_eq!(super::surface(cx), rivu_ui::SurfaceStyle::Opaque);
        for strength in [0., 0.28, 0.63, 1.] {
            cx.default_global::<MaterialSession>()
                .apply(MaterialIntent::SetInteractionBackgroundStrength(strength));
            for enabled in [false, true, false] {
                cx.default_global::<MaterialSession>()
                    .apply(MaterialIntent::SetEnabled(enabled));
                for material in MaterialPreset::ALL {
                    cx.default_global::<MaterialSession>()
                        .apply(MaterialIntent::Select(material));
                    let surface = super::surface(cx);
                    assert_eq!(
                        surface,
                        if enabled {
                            rivu_ui::SurfaceStyle::Translucent(strength)
                        } else {
                            rivu_ui::SurfaceStyle::Opaque
                        }
                    );
                }
            }
        }
    });
}

#[gpui::test]
fn material_motion_follows_visibility_not_focus(cx: &mut gpui::TestAppContext) {
    let window = cx.add_empty_window();
    window.simulate_visibility_change(WindowVisibility::Visible);
    window.update(|window, _| window.activate_window());
    window.run_until_parked();
    let animated: Vec<_> = window.update(|window, cx| {
        MaterialPreset::ALL
            .into_iter()
            .filter(|material| material.motion(1., window, cx))
            .collect()
    });
    assert!(animated.contains(&MaterialPreset::Sheen));
    assert!(animated.contains(&MaterialPreset::StillWater));
    window.deactivate_window();
    window.run_until_parked();
    window.update(|window, cx| {
        assert!(!window.is_window_active());
        for material in &animated {
            assert!(material.motion(1., window, cx), "{material:?}");
        }
    });
    window.simulate_visibility_change(WindowVisibility::Hidden);
    window.run_until_parked();
    window.update(|window, cx| {
        for material in &animated {
            assert!(!material.motion(1., window, cx), "{material:?}");
        }
    });
    window.simulate_visibility_change(WindowVisibility::Visible);
    window.run_until_parked();
    window.update(|window, cx| {
        for material in &animated {
            assert!(material.motion(1., window, cx), "{material:?}");
            for speed in [0., -1., f32::NAN, f32::INFINITY] {
                assert!(!material.motion(speed, window, cx), "{material:?}: {speed}");
            }
        }
        cx.set_reduce_motion(true);
        for material in &animated {
            assert!(!material.motion(1., window, cx), "{material:?}");
        }
    });
}

#[test]
fn requested_backdrop_radius_resolves_at_the_physical_backend_boundary() {
    let mut settings = MaterialParameters::preset(MaterialPreset::Frost);
    settings.backdrop_blur = 32.;
    for scale in [1., 1.25, 2., 3.] {
        assert_eq!(settings.effective_backdrop_blur(scale) * scale, 32.);
    }
    settings.backdrop_blur = 4.;
    assert_eq!(settings.effective_backdrop_blur(2.), 4.);
    assert_eq!(settings.effective_backdrop_blur(f32::NAN), 0.);
}

#[test]
fn direct_parameter_values_validate_finite_bounds_and_disabled_values() {
    let mut session = MaterialSession::default();
    session.apply(MaterialIntent::Select(MaterialPreset::Grain));
    for parameter in MaterialParameter::ALL {
        let baseline = session.settings;
        let (min, max) = parameter.bounds();
        for value in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            min - 1.,
            max + 1.,
        ] {
            assert!(!session.apply(MaterialIntent::Set {
                material: MaterialPreset::Grain,
                parameter,
                value,
            }));
            assert_eq!(session.settings, baseline);
        }
        for value in [min, max, 0.] {
            session.apply(MaterialIntent::Set {
                material: MaterialPreset::Grain,
                parameter,
                value,
            });
            assert_eq!(parameter.value(session.settings), value);
            assert!(!session.apply(MaterialIntent::Set {
                material: MaterialPreset::Grain,
                parameter,
                value,
            }));
        }
    }
    for value in [1., 2.5] {
        assert!(!session.apply(MaterialIntent::Set {
            material: MaterialPreset::Grain,
            parameter: MaterialParameter::Steps,
            value,
        }));
    }
    assert!(session.apply(MaterialIntent::Set {
        material: MaterialPreset::Grain,
        parameter: MaterialParameter::Steps,
        value: 2.,
    }));
    let baseline = session.settings;
    assert!(!session.apply(MaterialIntent::Set {
        material: MaterialPreset::Dissolve,
        parameter: MaterialParameter::Alpha,
        value: 0.5,
    }));
    assert_eq!(session.settings, baseline);
    session.apply(MaterialIntent::Select(MaterialPreset::Satin));
    assert!(!session.apply(MaterialIntent::Set {
        material: MaterialPreset::Satin,
        parameter: MaterialParameter::Alpha,
        value: 0.5,
    }));
}

#[test]
fn resets_restore_cache_and_transition_settings_and_skip_unchanged_sessions() {
    let mut session = MaterialSession::default();
    assert!(!session.apply(MaterialIntent::Select(MaterialPreset::Satin)));
    for (material, parameter) in [
        (MaterialPreset::EdgeFade, MaterialParameter::EdgeFade),
        (MaterialPreset::Dissolve, MaterialParameter::Transition),
    ] {
        assert!(session.apply(MaterialIntent::Select(material)));
        let defaults = session.settings;
        assert!(!session.apply(MaterialIntent::Reset(material)));
        assert!(session.apply(MaterialIntent::Set {
            material,
            parameter,
            value: 0.,
        }));
        assert_ne!(session.settings, defaults);
        assert!(session.apply(MaterialIntent::Reset(material)));
        assert_eq!(session.settings, defaults);
        assert!(!session.apply(MaterialIntent::Select(material)));
        assert!(session.apply(MaterialIntent::Set {
            material,
            parameter,
            value: parameter.bounds().1,
        }));
        let edited = session.settings;
        assert!(!session.apply(MaterialIntent::Select(material)));
        assert_eq!(session.settings, edited);
        assert!(session.apply(MaterialIntent::Select(MaterialPreset::Satin)));
        assert!(session.apply(MaterialIntent::Select(material)));
        assert_eq!(session.settings, edited);
        assert!(session.apply(MaterialIntent::Reset(material)));
        assert_eq!(session.settings, defaults);
    }
}

#[test]
fn procedural_edits_normalize_units_and_restore_unmodified_status() {
    for material in MaterialPreset::ALL
        .into_iter()
        .filter(|material| material.is_procedural_water())
    {
        let mut session = MaterialSession::default();
        session.apply(MaterialIntent::Select(material));
        let baseline = session.settings;
        assert!(!session.modified());
        for parameter in MaterialParameter::ALL
            .into_iter()
            .filter(|parameter| !parameter.relevant(material))
        {
            assert!(!session.apply(MaterialIntent::Set {
                material,
                parameter,
                value: parameter.bounds().1,
            }));
            assert_eq!(session.settings, baseline);
        }
        session.apply(MaterialIntent::Set {
            material,
            parameter: MaterialParameter::Wave,
            value: 12.,
        });
        assert!(session.modified());
        session.apply(MaterialIntent::Set {
            material,
            parameter: MaterialParameter::Wave,
            value: baseline.wave,
        });
        assert!(!session.modified());
        let mut settings = baseline;
        assert!(settings.cg_water_motion(true));
        assert!(!settings.cg_water_motion(false));
        settings.wave = 0.;
        assert!(!settings.cg_water_motion(true));
        settings.wave = 16.;
        settings.speed = 0.;
        assert!(!settings.cg_water_motion(true));
        let params = settings.cg_water_params(material, 0.25, true);
        assert_eq!(params.amplitude, 1.);
        assert_eq!(params.phase, 0.25);
        assert!(params.light_mode);
        settings.wave = -1.;
        settings.highlight = 2.;
        let params = settings.cg_water_params(material, 0., false);
        assert_eq!(params.amplitude, 0.);
        assert_eq!(params.highlight, 1.);
        settings.wave = f32::NAN;
        settings.highlight = f32::INFINITY;
        let params = settings.cg_water_params(material, 0., false);
        assert_eq!(params.amplitude, 0.);
        assert_eq!(params.highlight, 0.);
    }
}

#[gpui::test]
fn sampled_frames_preserve_real_transitions_and_default_unusable_covers(
    cx: &mut gpui::TestAppContext,
) {
    use crate::gui::{appearance::ambient::Atmosphere, artwork::ArtworkImageRegistry};
    use rivu_metadata::artwork::ArtworkManager;
    use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};
    struct Scene {
        atmosphere: Entity<Atmosphere>,
        default_artwork: Entity<crate::gui::artwork::DefaultArtwork>,
        observed: Rc<RefCell<Option<MaterialFrame>>>,
    }
    fn composition(frame: &MaterialFrame) -> Div {
        let theme = rivu_presentation::theme::palette(rivu_presentation::theme::Theme::RivuDark);
        div()
            .size_full()
            .children(frame.backdrop(theme))
            .child(frame.panel(
                div().id("material-transport").size_full(),
                "transport",
                theme,
                1.,
            ))
            .child(frame.panel(
                div().id("material-album").size_full(),
                PanelKind::Artwork.key(),
                theme,
                1.,
            ))
    }
    impl Render for Scene {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let frame = MaterialFrame::sample(&self.atmosphere, &self.default_artwork, window, cx);
            let composition = composition(&frame);
            *self.observed.borrow_mut() = Some(frame);
            composition
        }
    }
    std::fs::create_dir_all(".cache").unwrap();
    let directory = tempfile::tempdir_in(".cache").unwrap();
    let manager = Arc::new(ArtworkManager::new(directory.path()));
    let tracks: [_; 2] = std::array::from_fn(|index| {
        let mut track = rivu_protocol::test_support::artwork_track(
            directory.path().join(format!("frame-{index}.wav")),
        );
        track.id = index as i64 + 1;
        super::super::ambient::color_cover(&track.path, [51, 161][index]);
        manager.load(crate::artwork_source(&track)).unwrap();
        track
    });
    let mut missing =
        rivu_protocol::test_support::artwork_track(directory.path().join("missing.wav"));
    missing.id = 3;
    assert!(manager.load(crate::artwork_source(&missing)).is_none());
    let mut rejected =
        rivu_protocol::test_support::artwork_track(directory.path().join("rejected.wav"));
    rejected.id = 4;
    rivu_metadata::artwork::test_support::pictures_wav(
        &rejected.path,
        3,
        &[(b"not an image", 12, 3)],
    );
    assert!(manager.load(crate::artwork_source(&rejected)).is_none());
    let mut corrupt =
        rivu_protocol::test_support::artwork_track(directory.path().join("corrupt.wav"));
    corrupt.id = 5;
    let bytes = crate::gui::artwork::test_support::gif_with_corrupt_second_frame();
    rivu_metadata::artwork::test_support::pictures_wav(
        &corrupt.path,
        3,
        &[(&bytes, bytes.len(), 3)],
    );
    manager.load(crate::artwork_source(&corrupt)).unwrap();
    let atmosphere = cx.new(|_| Atmosphere::new(manager, ArtworkImageRegistry::default()));
    let default_artwork = cx.new(|cx| {
        crate::gui::artwork::DefaultArtwork::new(&rivu_presentation::i18n::Localizer::new("en"), cx)
    });
    let window = cx.add_empty_window();
    window.update(|window, cx| {
        window.activate_window();
        cx.default_global::<MaterialSession>()
            .apply(MaterialIntent::SetEnabled(true));
        cx.default_global::<MaterialSession>()
            .apply(MaterialIntent::Select(MaterialPreset::Dissolve));
        atmosphere.update(cx, |owner, cx| {
            owner.sync(
                Some(&tracks[0]),
                MaterialPreset::Dissolve,
                1.,
                true,
                true,
                cx,
            );
        });
    });
    window.run_until_parked();
    let observed = Rc::new(RefCell::new(None));
    let draw = |window: &mut gpui::VisualTestContext| {
        window.draw(point(px(0.), px(0.)), size(px(64.), px(64.)), |_, cx| {
            cx.new(|_| Scene {
                atmosphere: atmosphere.clone(),
                default_artwork: default_artwork.clone(),
                observed: observed.clone(),
            })
            .into_any_element()
        });
    };
    draw(window);
    {
        let sampled = observed.borrow();
        let pending = sampled.as_ref().unwrap();
        assert!(pending.surface.is_some());
        assert!(pending.current.is_none() && pending.previous.is_none());
    }
    window.update(|_, cx| {
        default_artwork
            .read(cx)
            .clone()
            .assert_composed_cover(cx, false);
    });
    window.run_until_parked();
    draw(window);
    window.update(|_, cx| {
        atmosphere.update(cx, |owner, cx| {
            owner.sync(
                Some(&tracks[1]),
                MaterialPreset::Dissolve,
                1.,
                true,
                true,
                cx,
            )
        })
    });
    draw(window);
    window.run_until_parked();
    draw(window);
    let duration = MaterialParameters::preset(MaterialPreset::Dissolve).transition_seconds;
    window
        .executor()
        .advance_clock(Duration::from_secs_f32(duration * 0.5));
    draw(window);
    let accepted = observed.borrow_mut().take().unwrap();
    assert_eq!(accepted.material, Some(MaterialPreset::Dissolve));
    let previous = accepted.previous.as_ref().unwrap().clone();
    let current = accepted.current.as_ref().unwrap().clone();
    assert_eq!(&previous.as_bytes(0).unwrap()[..4], &[0, 0, 51, 255]);
    assert_eq!(&current.as_bytes(0).unwrap()[..4], &[0, 0, 161, 255]);
    assert!((accepted.weight - 0.5).abs() < 0.0001);

    // Complete the owner transition while retaining the previously accepted
    // frame. Retirement must not rewrite the sources or phase a consumer
    // already received, nor let a later material identity leak into it.
    window
        .executor()
        .advance_clock(Duration::from_secs_f32(duration));
    draw(window);
    {
        let observed = observed.borrow();
        let completed = observed.as_ref().unwrap();
        assert!(completed.previous.is_none());
        assert!(Arc::ptr_eq(completed.current.as_ref().unwrap(), &current));
        assert_eq!(completed.weight, 1.);
    }
    window.update(|_, cx| {
        cx.default_global::<MaterialSession>()
            .apply(MaterialIntent::Select(MaterialPreset::Storybook));
        atmosphere.update(cx, |owner, cx| {
            owner.sync(
                Some(&tracks[1]),
                MaterialPreset::Storybook,
                0.,
                true,
                true,
                cx,
            );
        });
    });
    draw(window);
    assert_eq!(
        observed.borrow().as_ref().unwrap().material,
        Some(MaterialPreset::Storybook)
    );
    assert_eq!(accepted.material, Some(MaterialPreset::Dissolve));
    assert!(Arc::ptr_eq(accepted.previous.as_ref().unwrap(), &previous));
    assert!(Arc::ptr_eq(accepted.current.as_ref().unwrap(), &current));
    assert!((accepted.weight - 0.5).abs() < 0.0001);
    // Exercise root and both playback consumers of the retained snapshot
    // after the live owner has retired its predecessor and changed identity.
    window.draw(point(px(0.), px(0.)), size(px(64.), px(64.)), |_, _| {
        composition(&accepted).into_any_element()
    });

    for target in [Some(&missing), Some(&rejected), Some(&corrupt), None] {
        window.update(|_, cx| {
            default_artwork.update(cx, |fallback, cx| {
                *fallback = crate::gui::artwork::DefaultArtwork::new(
                    &rivu_presentation::i18n::Localizer::new("en"),
                    cx,
                );
            });
            atmosphere.update(cx, |owner, cx| {
                owner.sync(target, MaterialPreset::Storybook, 0., true, true, cx)
            });
        });
        for _ in 0..3 {
            draw(window);
            window.run_until_parked();
        }
        window.update(|_, cx| {
            default_artwork
                .read(cx)
                .clone()
                .assert_composed_cover(cx, true);
        });
        let observed = observed.borrow();
        let frame = observed.as_ref().unwrap();
        assert!(frame.previous.is_none());
        assert!(frame.current.is_none());
        assert_eq!(frame.weight, 1.);
    }
}
