use super::*;
use gpui::{Element, FocusHandle, InputEvent, Render, TestAppContext};

#[gpui::test]
fn interaction_strength_scales_control_fills_without_changing_borders(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::theme::init_test(cx);
        let theme = crate::theme::palette(cx);
        for (surface, alpha, border_alpha) in [
            (SurfaceStyle::Opaque, 1., 1.),
            (SurfaceStyle::Translucent(0.), 0., 0.3),
            (SurfaceStyle::Translucent(0.28), 0.28, 0.3),
            (SurfaceStyle::Translucent(0.63), 0.63, 0.3),
            (SurfaceStyle::Translucent(1.), 1., 0.3),
        ] {
            let mut control = control_surface(theme, "strength-control", surface);
            let mut expected = div()
                .bg(rgb(theme.control).alpha(alpha))
                .border_color(rgb(theme.border).alpha(border_alpha));
            assert_eq!(control.style().background, expected.style().background);
            assert_eq!(control.style().border_color, expected.style().border_color);
            let mut selected = active_control(theme, control, true, surface);
            let mut expected_selected = div().bg(rgb(theme.selected).alpha(alpha));
            assert_eq!(
                selected.style().background,
                expected_selected.style().background
            );
            assert_eq!(selected.style().border_color, expected.style().border_color);
        }
    });
}

const TOOLTIP_LABEL: &str = "A sufficiently descriptive label";

struct TooltipControl {
    kind: &'static str,
    width: f32,
    bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
}

impl Render for TooltipControl {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::theme::palette(cx);
        let control = match self.kind {
            "button" => button("control", TOOLTIP_LABEL, cx, |_, _, _| {}),
            "hint" => button_with_hint(
                "control",
                TOOLTIP_LABEL,
                "Additional explanation",
                SurfaceStyle::Opaque,
                cx,
                |_, _, _| {},
            ),
            "empty-hint" => button_with_hint(
                "control",
                TOOLTIP_LABEL,
                "",
                SurfaceStyle::Opaque,
                cx,
                |_, _, _| {},
            ),
            "icon" => IconButton::new("control", "♥", "Favorite").build(
                IconButtonStyle::Surface,
                IconButtonDensity::Compact,
                cx,
                |_, _, _| {},
            ),
            "menu" => crate::menu::menu_item("control", TOOLTIP_LABEL, cx, |_, _, _| {}),
            "back" => crate::menu::menu_back("control", "Back", cx, |_, _, _| {}),
            "multiline" => crate::layout::status_message(
                "control",
                theme,
                "First line\nSecond line",
                crate::layout::StatusKind::Info,
            ),
            "choice" => {
                crate::row::dropdown_row(theme, "control", false, TOOLTIP_LABEL, gpui::px(32.), cx)
            }
            "trigger" => dropdown_trigger(
                theme,
                "control",
                TOOLTIP_LABEL,
                false,
                SurfaceStyle::Opaque,
                cx,
            ),
            "trigger-hint" => dropdown_trigger_with_hint(
                theme,
                "control",
                TOOLTIP_LABEL,
                false,
                "Trigger explanation",
                SurfaceStyle::Opaque,
                cx,
            ),
            "trigger-empty-hint" => dropdown_trigger_with_hint(
                theme,
                "control",
                TOOLTIP_LABEL,
                false,
                "",
                SurfaceStyle::Opaque,
                cx,
            ),
            "select-hint" => crate::ChoiceSelect::new("control", TOOLTIP_LABEL)
                .with_hint("Select explanation")
                .build::<_, ()>(
                    self,
                    |_| None,
                    cx,
                    |_, _, _| {},
                    |_, _, _, _| {},
                    |_, _, _| {},
                ),
            _ => unreachable!(),
        };
        let bounds = self.bounds.clone();
        div()
            .size_full()
            .font(crate::theme::font(cx).clone())
            .child(control.w(gpui::px(self.width)))
            .on_children_prepainted(move |children, _, _| bounds.set(children[0]))
    }
}

#[gpui::test]
fn tooltip_hover_distinguishes_truncation_from_additional_information(cx: &mut TestAppContext) {
    cx.update(crate::theme::init_test);
    for (kind, width, expected) in [
        ("button", 400., None),
        ("button", 80., Some(TOOLTIP_LABEL)),
        ("menu", 400., None),
        ("menu", 80., Some(TOOLTIP_LABEL)),
        ("choice", 400., None),
        ("choice", 80., Some(TOOLTIP_LABEL)),
        ("trigger", 400., None),
        ("trigger", 80., Some(TOOLTIP_LABEL)),
        ("trigger-hint", 80., Some("Trigger explanation")),
        ("trigger-empty-hint", 80., None),
        ("select-hint", 80., Some("Select explanation")),
        ("hint", 400., Some("Additional explanation")),
        ("hint", 80., Some("Additional explanation")),
        ("empty-hint", 80., None),
        ("icon", 80., Some("Favorite")),
        ("back", 80., Some("Back")),
        ("multiline", 400., None),
    ] {
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed = seen.clone();
        let subscription = cx.update(|cx| {
            cx.observe_new::<crate::overlay::ButtonTooltip>(move |tooltip, _, _| {
                observed.borrow_mut().push(tooltip.text.clone());
            })
        });
        let bounds = std::rc::Rc::new(std::cell::Cell::new(gpui::Bounds::default()));
        let window = cx.add_window(|_, _| TooltipControl {
            kind,
            width,
            bounds: bounds.clone(),
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            let bounds = bounds.get();
            // Start inside the visible text, not the trailing empty row area.
            let x = if kind == "button" || kind == "hint" || kind == "empty-hint" || kind == "icon"
            {
                bounds.center().x
            } else {
                bounds.left() + gpui::px(12.)
            };
            window.dispatch_event(
                gpui::MouseMoveEvent {
                    position: gpui::point(
                        x,
                        if kind == "multiline" {
                            bounds.top() + gpui::px(6.)
                        } else {
                            bounds.center().y
                        },
                    ),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        let seen = seen.borrow();
        if let Some(expected) = expected {
            assert!(!seen.is_empty(), "kind={kind}, width={width}");
            assert!(
                seen.iter().all(|text| text.as_ref() == expected),
                "kind={kind}, width={width}: {seen:?}"
            );
        } else {
            assert!(seen.is_empty(), "kind={kind}, width={width}: {seen:?}");
        }
        drop(subscription);
    }
}

struct Controls {
    focus: FocusHandle,
    disabled: bool,
    grouped: bool,
    clicks: usize,
    releases: Vec<usize>,
}

impl Render for Controls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::theme::palette(cx);
        let control = if self.grouped {
            IconButtonGroup::new(IconButtonStyle::Quiet, IconButtonDensity::Compact)
                .surface(SurfaceStyle::Translucent(0.28))
                .button_with(
                    IconButton::new("action", "♥", "Favorite")
                        .toggled(true)
                        .enabled(!self.disabled),
                    cx,
                    |this, _, cx| {
                        this.clicks += 1;
                        cx.notify();
                    },
                    |control| control.track_focus(&self.focus),
                )
                .into_div()
                .into_any_element()
        } else {
            disabled_control(
                theme,
                button("action", "Apply", cx, |this, _, cx| {
                    this.clicks += 1;
                    cx.notify();
                })
                .track_focus(&self.focus)
                .w(gpui::px(160.)),
                self.disabled,
            )
            .into_any_element()
        };
        div()
            .id("window-owner")
            .size_full()
            .capture_any_mouse_up(cx.listener(|_, event: &gpui::MouseUpEvent, window, cx| {
                if event.button == gpui::MouseButton::Left {
                    let entity = cx.entity().downgrade();
                    window.defer(cx, move |_, cx| {
                        let _ = entity.update(cx, |this, _| this.releases.push(this.clicks));
                    });
                }
            }))
            .child(control)
    }
}

#[gpui::test]
fn disabled_controls_block_pointer_and_native_keyboard_clicks(cx: &mut TestAppContext) {
    cx.update(crate::theme::init_test);
    assert_disabled_controls(cx, false);
    assert_disabled_controls(cx, true);
}

fn assert_disabled_controls(cx: &mut TestAppContext, grouped: bool) {
    let focus = cx.update(|cx| cx.focus_handle());
    let window = cx.add_window(|_, _| Controls {
        focus: focus.clone(),
        disabled: true,
        grouped,
        clicks: 0,
        releases: Vec::new(),
    });
    let controls = window.root(cx).unwrap();
    let handle = window.into();
    for (disabled, expected) in [(true, 0), (false, 3), (true, 3)] {
        controls.update(cx, |this, cx| {
            this.disabled = disabled;
            cx.notify();
        });
        cx.update_window(handle, |_, window, cx| window.focus(&focus, cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.draw(cx).clear(cx);
            let position = gpui::point(gpui::px(12.), gpui::px(12.));
            crate::test_events::click(window, cx, gpui::MouseButton::Left, position);
        })
        .unwrap();
        for key in ["enter", "space"] {
            cx.update_window(handle, |_, window, cx| {
                window.draw(cx).clear(cx);
                crate::test_events::press(window, cx, key);
            })
            .unwrap();
            cx.run_until_parked();
        }
        assert_eq!(controls.read_with(cx, |this, _| this.clicks), expected);
    }
}

fn activation_edge(input: &str, pressed: bool) -> gpui::PlatformInput {
    if input == "pointer" {
        let position = gpui::point(gpui::px(12.), gpui::px(12.));
        if pressed {
            crate::test_events::down(gpui::MouseButton::Left, position).to_platform_input()
        } else {
            crate::test_events::up(gpui::MouseButton::Left, position).to_platform_input()
        }
    } else {
        if pressed {
            crate::test_events::key_down(input).to_platform_input()
        } else {
            crate::test_events::key_up(input).to_platform_input()
        }
    }
}

#[gpui::test]
fn disabling_pressed_controls_cancels_pointer_and_keyboard_activation(cx: &mut TestAppContext) {
    cx.update(crate::theme::init_test);
    for grouped in [false, true] {
        for input in ["pointer", "enter", "space"] {
            let focus = cx.update(|cx| cx.focus_handle());
            let window = cx.add_window(|_, _| Controls {
                focus: focus.clone(),
                disabled: false,
                grouped,
                clicks: 0,
                releases: Vec::new(),
            });
            let controls = window.root(cx).unwrap();
            cx.update_window(window.into(), |_, window, cx| {
                window.focus(&focus, cx);
                window.draw(cx).clear(cx);
                window.dispatch_event(activation_edge(input, true), cx);
            })
            .unwrap();
            controls.update(cx, |this, cx| {
                this.disabled = true;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_event(activation_edge(input, false), cx);
            })
            .unwrap();
            cx.run_until_parked();
            controls.read_with(cx, |this, _| {
                assert_eq!(this.clicks, 0, "grouped={grouped}, input={input}");
                if input == "pointer" {
                    assert_eq!(
                        this.releases,
                        [0],
                        "window release survives disabled capture"
                    );
                }
            });
        }
    }
}

#[gpui::test]
fn disabled_controls_preserve_deferred_window_release(cx: &mut TestAppContext) {
    cx.update(crate::theme::init_test);
    for grouped in [false, true] {
        let window = cx.add_window(|_, cx| Controls {
            focus: cx.focus_handle(),
            disabled: true,
            grouped,
            clicks: 0,
            releases: Vec::new(),
        });
        let controls = window.root(cx).unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            // An existing window gesture began outside the unavailable button.
            window.dispatch_event(
                crate::test_events::down(
                    gpui::MouseButton::Left,
                    gpui::point(gpui::px(200.), gpui::px(12.)),
                )
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(activation_edge("pointer", false), cx);
            // The accessibility Click fallback synthesizes the same down/up pair.
            window.dispatch_event(activation_edge("pointer", true), cx);
            window.dispatch_event(activation_edge("pointer", false), cx);
        })
        .unwrap();
        cx.run_until_parked();
        controls.read_with(cx, |this, _| {
            assert_eq!(this.clicks, 0);
            assert_eq!(this.releases, [0, 0]);
        });
        controls.update(cx, |this, cx| {
            this.disabled = false;
            cx.notify();
        });
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            // Enabled child activation still precedes deferred owner finalization.
            window.dispatch_event(activation_edge("pointer", true), cx);
            window.dispatch_event(activation_edge("pointer", false), cx);
        })
        .unwrap();
        cx.run_until_parked();
        controls.read_with(cx, |this, _| {
            assert_eq!(this.clicks, 1);
            assert_eq!(
                this.releases,
                [0, 0, 1],
                "finalization runs once, after the child action"
            );
        });
    }
}

#[gpui::test]
fn grouped_icons_preserve_boolean_semantics_when_disabled(cx: &mut TestAppContext) {
    cx.update(crate::theme::init_test);
    let entity = cx.new(|cx| Controls {
        focus: cx.focus_handle(),
        disabled: false,
        grouped: true,
        clicks: 0,
        releases: Vec::new(),
    });
    entity.update(cx, |_, cx| {
        for enabled in [true, false] {
            for on in [true, false] {
                for switch in [true, false] {
                    let item = IconButton::new("boolean", "♥", "Host-owned state").enabled(enabled);
                    let item = if switch {
                        item.switch(on)
                    } else {
                        item.toggled(on)
                    };
                    let control = item.build(
                        IconButtonStyle::Quiet,
                        IconButtonDensity::Compact,
                        cx,
                        |_, _, _| {},
                    );
                    let mut node = gpui::accesskit::Node::new(control.a11y_role().unwrap());
                    control.write_a11y_info(&mut node);
                    assert_eq!(
                        node.role(),
                        if switch { Role::Switch } else { Role::Button }
                    );
                    assert_eq!(node.label(), Some("Host-owned state"));
                    assert_eq!(
                        node.toggled(),
                        Some(if on { Toggled::True } else { Toggled::False })
                    );
                    assert_eq!(node.is_selected(), None);
                    assert_eq!(node.supports_action(gpui::AccessibleAction::Click), enabled);
                }
            }
        }
        let control = IconButton::new("selected-action", "+", "Selected appearance")
            .selected(true)
            .build(
                IconButtonStyle::Bare,
                IconButtonDensity::Regular,
                cx,
                |_, _, _| {},
            );
        let mut node = gpui::accesskit::Node::new(control.a11y_role().unwrap());
        control.write_a11y_info(&mut node);
        assert_eq!(node.role(), Role::Button);
        assert_eq!(node.toggled(), None);
        assert_eq!(node.is_selected(), None);
    });
}

struct GroupFocus {
    before: FocusHandle,
    external: Option<FocusHandle>,
    enabled: bool,
    activated: usize,
}

impl Render for GroupFocus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .child(button("before", "Before", cx, |_, _, _| {}).track_focus(&self.before))
            .child(
                IconButtonGroup::new(IconButtonStyle::Bare, IconButtonDensity::Compact)
                    .button_with(
                        IconButton::new("favorite", "♥", "Favorite")
                            .toggled(true)
                            .enabled(self.enabled),
                        cx,
                        |this, _, _| this.activated = 1,
                        |control| {
                            if let Some(focus) = &self.external {
                                control.track_focus(focus)
                            } else {
                                control
                            }
                        },
                    )
                    .into_div(),
            )
            .child(button("after", "After", cx, |this, _, _| {
                this.activated = 2
            }))
    }
}

#[gpui::test]
fn disabled_group_items_are_skipped_by_tab_navigation(cx: &mut TestAppContext) {
    assert_group_tab_navigation(cx, None);
}

#[gpui::test]
fn disabled_group_external_focus_restores_original_tab_policy(cx: &mut TestAppContext) {
    for tab_stop in [true, false] {
        assert_group_tab_navigation(cx, Some(tab_stop));
    }
}

fn assert_group_tab_navigation(cx: &mut TestAppContext, external_tab_stop: Option<bool>) {
    cx.update(crate::theme::init_test);
    let window = cx.add_window(|_, cx| GroupFocus {
        before: cx.focus_handle().tab_stop(true),
        external: external_tab_stop.map(|tab_stop| cx.focus_handle().tab_stop(tab_stop)),
        enabled: false,
        activated: 0,
    });
    let root = window.root(cx).unwrap();
    let before = root.read_with(cx, |this, _| this.before.clone());
    let external = root.read_with(cx, |this, _| this.external.clone());
    for enabled in [false, true, false] {
        window
            .update(cx, |this, _, cx| {
                this.enabled = enabled;
                this.activated = 0;
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            window.focus(&before, cx);
            if let Some(focus) = &external {
                assert_eq!(focus.tab_stop, external_tab_stop.unwrap());
                assert_eq!(
                    focus.downgrade().upgrade().unwrap().tab_stop,
                    external_tab_stop.unwrap(),
                    "rendering must not change the external handle's shared policy"
                );
            }
            window.focus_next(cx);
            crate::test_events::press(window, cx, "enter");
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            root.read_with(cx, |this, _| this.activated),
            if enabled && external_tab_stop.unwrap_or(true) {
                1
            } else {
                2
            }
        );
    }
}

#[gpui::test]
fn icon_names_and_boolean_roles_are_not_visual_glyphs(cx: &mut TestAppContext) {
    cx.update(crate::theme::init_test);
    let entity = cx.new(|cx| Controls {
        focus: cx.focus_handle(),
        disabled: false,
        grouped: false,
        clicks: 0,
        releases: Vec::new(),
    });
    entity.update(cx, |_, cx| {
        let icon = IconButton::new("save", "󰆓", "Save changes").build(
            IconButtonStyle::Surface,
            IconButtonDensity::Regular,
            cx,
            |_, _, _| {},
        );
        let mut node = gpui::accesskit::Node::new(icon.a11y_role().unwrap());
        icon.write_a11y_info(&mut node);
        assert_eq!(node.role(), Role::Button);
        assert_eq!(node.label(), Some("Save changes"));
        assert!(node.supports_action(gpui::AccessibleAction::Click));

        let toggle = IconButton::new("enabled", "󰄲", "Enabled")
            .switch(true)
            .build(
                IconButtonStyle::Surface,
                IconButtonDensity::Regular,
                cx,
                |_, _, _| {},
            );
        let mut node = gpui::accesskit::Node::new(toggle.a11y_role().unwrap());
        toggle.write_a11y_info(&mut node);
        assert_eq!(node.role(), Role::Switch);
        assert_eq!(node.toggled(), Some(Toggled::True));
        assert_eq!(node.is_selected(), None);

        let check = checkbox(
            "check",
            "Keep enabled",
            false,
            true,
            SurfaceStyle::Translucent(0.28),
            cx,
            |_, _, _| {},
        );
        let mut node = gpui::accesskit::Node::new(check.a11y_role().unwrap());
        check.write_a11y_info(&mut node);
        assert_eq!(node.role(), Role::CheckBox);
        assert_eq!(node.label(), Some("Keep enabled"));
        assert_eq!(node.toggled(), Some(Toggled::False));
        assert!(node.supports_action(gpui::AccessibleAction::Click));

        for (indicator, role) in [
            (crate::surface::MenuIndicator::Check, Role::MenuItemCheckBox),
            (crate::surface::MenuIndicator::Radio, Role::MenuItemRadio),
        ] {
            let item = crate::surface::checked_menu_item(
                "menu-choice",
                "Choose item",
                true,
                indicator,
                cx,
                |_, _, _| {},
            );
            let mut node = gpui::accesskit::Node::new(item.a11y_role().unwrap());
            item.write_a11y_info(&mut node);
            assert_eq!(node.role(), role);
            assert_eq!(node.label(), Some("Choose item"));
            assert_eq!(node.toggled(), Some(Toggled::True));
            assert!(node.supports_action(gpui::AccessibleAction::Click));
        }
    });
}

type MeasuredBounds = std::rc::Rc<std::cell::Cell<[gpui::Bounds<gpui::Pixels>; 4]>>;

fn measure_width(control: Stateful<Div>, index: usize, bounds: MeasuredBounds) -> Stateful<Div> {
    control.relative().child(
        gpui::canvas(
            move |value, _, _| {
                let mut measured = bounds.get();
                // Absolute children cover the padding box, excluding the 1px border.
                measured[index] = gpui::Bounds::new(
                    value.origin - gpui::point(gpui::px(1.), gpui::px(1.)),
                    gpui::size(
                        value.size.width + gpui::px(2.),
                        value.size.height + gpui::px(2.),
                    ),
                );
                bounds.set(measured);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full(),
    )
}

struct IconWidths {
    bounds: MeasuredBounds,
    width: f32,
}

impl Render for IconWidths {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut group =
            IconButtonGroup::new(IconButtonStyle::Surface, IconButtonDensity::Regular).wrap();
        for (index, glyph) in ["", "󰑖", "♥"].into_iter().enumerate() {
            let bounds = self.bounds.clone();
            group = group.button_with(
                IconButton::new(("width-action", index), glyph, "Action").enabled(index != 2),
                cx,
                |_, _, _| {},
                move |control| measure_width(control, index, bounds),
            );
        }
        let bounds = self.bounds.clone();
        crate::column().w(gpui::px(self.width)).child(
            group.into_div().self_start().relative().child(
                gpui::canvas(
                    move |value, _, _| {
                        let mut measured = bounds.get();
                        measured[3] = value;
                        bounds.set(measured);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            ),
        )
    }
}

#[gpui::test]
fn wrapping_group_reflows_without_compressing_buttons(cx: &mut TestAppContext) {
    cx.update(crate::theme::init_test);
    let bounds = MeasuredBounds::default();
    let window = cx.add_window({
        let bounds = bounds.clone();
        move |_, _| IconWidths {
            bounds,
            width: 400.,
        }
    });
    let mut original = None;
    for width in [400., 80., 400.] {
        window
            .update(cx, |this, _, cx| {
                this.width = width;
                cx.notify();
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        let measured = bounds.get();
        assert!(measured[3].size.width <= gpui::px(width));
        assert_eq!(measured[0].origin.y == measured[2].origin.y, width == 400.);
        if let Some(original) = original {
            for item in &measured[..3] {
                assert_eq!(item.size, original);
            }
        }
        original = Some(measured[0].size);
    }
}

#[gpui::test]
fn text_buttons_keep_content_width_and_bound_long_labels(cx: &mut TestAppContext) {
    struct TextWidths(MeasuredBounds);
    impl Render for TextWidths {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            crate::column().w(gpui::px(120.)).children(
                [
                    "Go",
                    "保存更改 / Save changes with a deliberately long action label",
                ]
                .into_iter()
                .enumerate()
                .map(|(index, label)| {
                    measure_width(
                        button(("text-width", index), label, cx, |_, _, _| {}).self_start(),
                        index,
                        self.0.clone(),
                    )
                }),
            )
        }
    }
    cx.update(crate::theme::init_test);
    let bounds = MeasuredBounds::default();
    let window = cx.add_window({
        let bounds = bounds.clone();
        move |_, _| TextWidths(bounds)
    });
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
    })
    .unwrap();
    let [short, long, ..] = bounds.get();
    assert!(short.size.width < long.size.width);
    assert_eq!(long.size.width, gpui::px(120.));
    assert_eq!(short.size.height, long.size.height);
}
