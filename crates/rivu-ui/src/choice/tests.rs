use super::*;
use core::prelude::v1::test;

fn with_choice_window(test: impl FnOnce(&Window)) {
    let mut cx = TestAppContext::single();
    let window = cx.add_window(|_, _| PopupChoice {
        choices: ChoiceState::default(),
        committed: Vec::new(),
    });
    cx.update_window(window.into(), |_, window, _| test(window))
        .unwrap();
}

fn navigate(state: &mut ChoiceState<u8>, key: &str, window: &Window) {
    state.key(
        &crate::test_events::key_down(key),
        ChoiceMode::Select,
        false,
        window,
    );
}

#[test]
fn closing_releases_candidates_and_removes_selection() {
    let value = std::rc::Rc::new(());
    let candidate = std::rc::Rc::downgrade(&value);
    let mut state = ChoiceState::default();
    state.open([ChoiceItem::new(value, "candidate")], 0);
    assert!(candidate.upgrade().is_some());
    state.close();
    assert!(candidate.upgrade().is_none());
    assert!(!state.is_open());
    assert_eq!(state.selected_index(), None);
    assert!(state.item(0).is_none());
}

#[test]
fn empty_open_does_not_leave_a_zero_height_popup() {
    with_choice_window(|window| {
        let mut state = ChoiceState::<u8>::default();
        state.open([], 0);
        assert!(!state.is_open());
        assert_eq!(state.selected_index(), None);
        navigate(&mut state, "down", window);
        navigate(&mut state, "up", window);
        state.select_index(usize::MAX);
        assert_eq!(state.selected_index(), None);
        assert!(state.item(0).is_none());
    });
}

#[test]
fn keyboard_selection_wraps_and_clamps() {
    with_choice_window(|window| {
        let mut state = ChoiceState::default();
        state.open(
            [
                ChoiceItem::new(1, "one"),
                ChoiceItem::new(2, "two"),
                ChoiceItem::new(3, "three"),
            ],
            0,
        );
        navigate(&mut state, "up", window);
        assert_eq!(state.selected_index(), Some(2));
        navigate(&mut state, "down", window);
        assert_eq!(state.selected_index(), Some(0));
        state.select_index(usize::MAX);
        assert_eq!(state.selected_index(), Some(2));
    });
}

#[test]
fn selection_consumes_native_click_but_tab_keeps_focus_traversal() {
    for key in [
        "enter", "space", "escape", "up", "down", "pageup", "pagedown",
    ] {
        let disposition = key_action(true, ChoiceMode::Select, false, key);
        assert!(disposition.prevent_default);
        assert!(disposition.stop_propagation);
    }
    let tab = key_action(true, ChoiceMode::Select, false, "tab");
    assert_eq!(tab.action, ChoiceAction::Dismiss);
    assert!(!tab.prevent_default && !tab.stop_propagation);
}

#[test]
fn editable_submission_and_composition_belong_to_input() {
    for key in ["enter", "space"] {
        assert_eq!(
            key_action(true, ChoiceMode::Editable, false, key).action,
            ChoiceAction::None
        );
    }
    for key in ["enter", "escape", "up", "down"] {
        assert_eq!(
            key_action(true, ChoiceMode::Editable, true, key).action,
            ChoiceAction::None
        );
    }
    assert_eq!(
        key_action(false, ChoiceMode::Editable, false, "down").action,
        ChoiceAction::Open
    );
    assert_eq!(
        key_action(true, ChoiceMode::Editable, false, "escape").action,
        ChoiceAction::Dismiss
    );
    let tab = key_action(true, ChoiceMode::Editable, true, "tab");
    assert_eq!(tab.action, ChoiceAction::Dismiss);
    assert!(!tab.stop_propagation && !tab.prevent_default);
}

struct PopupChoice {
    choices: ChoiceState<u8>,
    committed: Vec<u8>,
}

impl PopupChoice {
    fn choose(&mut self, index: usize, _: &mut Window, cx: &mut Context<Self>) {
        self.committed.push(self.choices.item(index).unwrap().value);
        self.choices.close();
        cx.notify();
    }

    fn callback(
        &self,
        index: usize,
    ) -> impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Copy + use<> {
        choice_callback(
            |this| &this.choices,
            Self::choose,
            index,
            self.choices.revision,
        )
    }
}

impl Render for PopupChoice {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().when(self.choices.is_open(), |view| {
            view.child(
                ChoicePopup::new(
                    "popup",
                    "popup-scrollbar",
                    Bounds::new(point(px(0.), px(0.)), size(px(200.), px(20.))),
                )
                .render(
                    self,
                    |this| &this.choices,
                    Self::choose,
                    |this, _, _, _| {
                        this.choices.close();
                        true
                    },
                    window,
                    cx,
                ),
            )
        })
    }
}

fn popup_choice_window(cx: &mut TestAppContext) -> WindowHandle<PopupChoice> {
    cx.update(crate::theme::init_test);
    cx.add_window(|_, _| PopupChoice {
        choices: ChoiceState::default(),
        committed: Vec::new(),
    })
}

#[test]
fn choice_callbacks_commit_only_current_candidate_values() {
    let mut cx = TestAppContext::single();
    let window = popup_choice_window(&mut cx);
    let choice = window.root(&mut cx).unwrap();
    cx.update_window(window.into(), |_, window, cx| {
        choice.update(cx, |this, cx| {
            this.choices.open([ChoiceItem::new(1, "Old")], 0);
            let old = this.callback(0);
            this.choices.close();
            old(this, window, cx);
            assert!(this.committed.is_empty());

            this.choices.open([ChoiceItem::new(2, "Reopened")], 0);
            old(this, window, cx);
            let replaced = this.callback(0);
            this.choices
                .open([ChoiceItem::new(3, "Three"), ChoiceItem::new(4, "Four")], 0);
            replaced(this, window, cx);
            this.callback(2)(this, window, cx);
            assert!(this.committed.is_empty());
            assert_eq!(this.choices.selected_index(), Some(0));

            let current = this.callback(1);
            let navigation = this.choices.key(
                &crate::test_events::key_down("down"),
                ChoiceMode::Select,
                false,
                window,
            );
            assert_eq!(navigation.action, ChoiceAction::Navigated);
            assert_eq!(this.choices.selected_index(), Some(1));
            this.choices.select_index(0);
            current(this, window, cx);
            current(this, window, cx);
            assert_eq!(this.committed, [4]);
            assert!(!this.choices.is_open());

            this.choices.open([ChoiceItem::new(5, "Five")], 0);
            let emptied = this.callback(0);
            this.choices.open([], 0);
            emptied(this, window, cx);
            assert_eq!(this.committed, [4]);
            this.choices.open([ChoiceItem::new(6, "Six")], 0);
            this.callback(0)(this, window, cx);
            assert_eq!(this.committed, [4, 6]);
        });
    })
    .unwrap();
}

#[test]
fn page_navigation_before_repaint_keeps_the_rendered_row_height() {
    let mut cx = TestAppContext::single();
    let window = popup_choice_window(&mut cx);
    let choice = window.root(&mut cx).unwrap();
    for font_size in [11, 18] {
        cx.update(|cx| {
            crate::theme::set_typography(font("sans-serif"), "sans-serif", font_size, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            choice.update(cx, |this, cx| {
                this.choices
                    .open((0..100).map(|i| ChoiceItem::new(i, "Old")), 0);
                cx.notify();
            });
            window.draw(cx).clear(cx);
            let viewport = choice
                .read(cx)
                .choices
                .scroll
                .0
                .borrow()
                .base_handle
                .bounds()
                .size
                .height;
            let page = (f32::from(viewport) / f32::from(single_line_row_height(window, cx))).floor()
                as usize;
            assert!(page > 1 && page < 50);
            for count in [50, 200] {
                choice.update(cx, |this, _| {
                    this.choices
                        .open((0..count).map(|i| ChoiceItem::new(i, "New")), 0);
                    // No frame has measured the replacement count yet.
                    navigate(&mut this.choices, "pagedown", window);
                    assert_eq!(this.choices.selected_index(), Some(page));
                    navigate(&mut this.choices, "pageup", window);
                    assert_eq!(this.choices.selected_index(), Some(0));
                });
            }
        })
        .unwrap();
    }
}

#[test]
fn painted_outside_dismissal_cannot_close_a_replacement_popup() {
    use gpui::InputEvent as _;
    let mut cx = TestAppContext::single();
    let window = popup_choice_window(&mut cx);
    let choice = window.root(&mut cx).unwrap();
    cx.update_window(window.into(), |_, window, cx| {
        for close_first in [false, true] {
            choice.update(cx, |this, cx| {
                this.choices.open([ChoiceItem::new(1, "Old")], 0);
                cx.notify();
            });
            window.draw(cx).clear(cx);
            choice.update(cx, |this, _| {
                if close_first {
                    this.choices.close();
                }
                this.choices.open([ChoiceItem::new(2, "New")], 0);
            });
            let outside = MouseDownEvent {
                position: point(px(400.), px(400.)),
                button: MouseButton::Left,
                ..Default::default()
            };
            window.dispatch_event(outside.clone().to_platform_input(), cx);
            assert!(choice.read(cx).choices.is_open());
            choice.update(cx, |_, cx| cx.notify());
            window.draw(cx).clear(cx);
            window.dispatch_event(outside.to_platform_input(), cx);
            assert!(!choice.read(cx).choices.is_open());
        }
    })
    .unwrap();
}

fn click_first_choice(window: &mut Window, cx: &mut App) {
    let position = point(px(16.), px(40.));
    crate::test_events::click(window, cx, MouseButton::Left, position);
}

#[test]
fn painted_pointer_callbacks_do_not_commit_after_choice_lifecycle_changes() {
    let mut cx = TestAppContext::single();
    let window = popup_choice_window(&mut cx);
    let choice = window.root(&mut cx).unwrap();
    cx.update_window(window.into(), |_, window, cx| {
        for (close_first, replacement) in [
            (true, None),
            (true, Some(2)),
            (false, Some(3)),
            (false, None),
        ] {
            choice.update(cx, |this, cx| {
                this.choices.open([ChoiceItem::new(1, "Old")], 0);
                cx.notify();
            });
            window.draw(cx).clear(cx);
            let before = choice.read(cx).committed.len();
            choice.update(cx, |this, _| {
                if close_first {
                    this.choices.close();
                }
                if let Some(value) = replacement {
                    this.choices.open([ChoiceItem::new(value, "New")], 0);
                } else if !close_first {
                    this.choices.open([], 0);
                }
            });
            // Keep the painted listeners: the owner changed before its next frame.
            click_first_choice(window, cx);
            assert_eq!(choice.read(cx).committed.len(), before);

            choice.update(cx, |_, cx| cx.notify());
            window.draw(cx).clear(cx);
            if let Some(value) = replacement {
                click_first_choice(window, cx);
                assert_eq!(choice.read(cx).committed.len(), before + 1);
                assert_eq!(choice.read(cx).committed.last(), Some(&value));
            }
        }
    })
    .unwrap();
}

#[test]
fn repainted_popup_press_belongs_to_candidate_revision_not_highlight() {
    use gpui::InputEvent as _;
    let mut cx = TestAppContext::single();
    let window = popup_choice_window(&mut cx);
    let choice = window.root(&mut cx).unwrap();
    cx.update_window(window.into(), |_, window, cx| {
        let position = point(px(16.), px(40.));
        // Replacement, close/reopen, and highlight-only repaint retain
        // the same pointer position and row index.
        for (close_first, replace) in [(false, true), (true, true), (false, false)] {
            choice.update(cx, |this, cx| {
                this.choices
                    .open([ChoiceItem::new(1, "Old"), ChoiceItem::new(3, "Other")], 0);
                cx.notify();
            });
            window.draw(cx).clear(cx);
            let before = choice.read(cx).committed.len();
            window.dispatch_event(
                crate::test_events::down(MouseButton::Left, position).to_platform_input(),
                cx,
            );
            choice.update(cx, |this, cx| {
                if close_first {
                    this.choices.close();
                }
                if replace {
                    this.choices.open([ChoiceItem::new(2, "New")], 0);
                } else {
                    this.choices.select_index(1);
                }
                cx.notify();
            });
            window.draw(cx).clear(cx);
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: Some(MouseButton::Left),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                crate::test_events::up(MouseButton::Left, position).to_platform_input(),
                cx,
            );
            if replace {
                assert_eq!(choice.read(cx).committed.len(), before);
                click_first_choice(window, cx);
                assert_eq!(choice.read(cx).committed.len(), before + 1);
                assert_eq!(choice.read(cx).committed.last(), Some(&2));
            } else {
                assert_eq!(choice.read(cx).committed.len(), before + 1);
                assert_eq!(choice.read(cx).committed.last(), Some(&1));
            }
        }
    })
    .unwrap();
}

struct NativeChoice {
    scope: crate::FocusScope,
    choices: ChoiceState<u8>,
    opens: usize,
    committed: Option<usize>,
    dismissed: usize,
    owns_choices: bool,
}

impl Render for NativeChoice {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let trigger = ChoiceSelect::new("trigger", "Choose").build(
            self,
            |this| this.owns_choices.then_some(&mut this.choices),
            cx,
            |this, _, cx| {
                this.opens += 1;
                this.choices
                    .open([ChoiceItem::new(1, "One"), ChoiceItem::new(2, "Two")], 0);
                cx.notify();
            },
            |this, index, _, cx| {
                this.committed = Some(index);
                this.choices.close();
                cx.notify();
            },
            |this, _, cx| {
                this.dismissed += 1;
                this.choices.close();
                cx.notify();
            },
        );
        self.scope
            .surface(div().id("choice-scope"))
            .child(trigger)
            .child(crate::button("next", "Next", cx, |_, _, _| {}))
    }
}

fn native_choice_window(
    cx: &mut TestAppContext,
) -> (WindowHandle<NativeChoice>, crate::FocusScope) {
    cx.update(crate::theme::init_test);
    let scope = cx.update(crate::FocusScope::new);
    let window = cx.add_window({
        let scope = scope.clone();
        move |_, _| NativeChoice {
            scope,
            choices: ChoiceState::default(),
            opens: 0,
            committed: None,
            dismissed: 0,
            owns_choices: true,
        }
    });
    (window, scope)
}

#[test]
fn selecting_on_native_trigger_does_not_reopen_on_key_up() {
    let mut cx = TestAppContext::single();
    let (window, scope) = native_choice_window(&mut cx);
    let handle: AnyWindowHandle = window.into();
    cx.update_window(handle, |_, window, cx| {
        window.draw(cx).clear(cx);
        scope.handle().focus(window, cx);
        scope.advance(false, window, cx);
        window.draw(cx).clear(cx);
    })
    .unwrap();
    for key in ["enter", "down", "enter"] {
        cx.update_window(handle, |_, window, cx| {
            crate::test_events::press(window, cx, key);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.run_until_parked();
    }
    cx.update_window(handle, |root, _, cx| {
        let choice = root.downcast::<NativeChoice>().unwrap();
        let choice = choice.read(cx);
        assert_eq!(choice.opens, 1);
        assert_eq!(choice.committed, Some(1));
        assert!(!choice.choices.is_open());
    })
    .unwrap();
}
#[test]
fn select_binding_routes_owner_dismissal_and_preserves_tab_after_reassignment() {
    for (key, owns_choices) in ["escape", "tab", "shift-tab"]
        .into_iter()
        .flat_map(|key| [true, false].map(|owned| (key, owned)))
    {
        let mut cx = TestAppContext::single();
        let (window, scope) = native_choice_window(&mut cx);
        cx.update_window(window.into(), |root, window, cx| {
            window.draw(cx).clear(cx);
            scope.handle().focus(window, cx);
            scope.advance(false, window, cx);
            let trigger = window.focused(cx).unwrap();
            let choice = root.downcast::<NativeChoice>().unwrap();
            choice.update(cx, |this, cx| {
                this.choices.open([ChoiceItem::new(1, "One")], 0);
                cx.notify();
            });
            window.draw(cx).clear(cx);
            // A rendered trigger must not dismiss another trigger's replacement state.
            choice.update(cx, |this, _| this.owns_choices = owns_choices);
            crate::test_events::press(window, cx, key);
            let owner = choice.read(cx);
            assert_eq!(owner.dismissed, usize::from(owns_choices));
            assert_eq!(owner.opens, 0);
            assert_eq!(owner.committed, None);
            assert_eq!(owner.choices.is_open(), !owns_choices);
            if key == "escape" {
                assert_eq!(window.focused(cx), Some(trigger));
            } else {
                assert_ne!(window.focused(cx), Some(trigger));
            }
        })
        .unwrap();
    }
}
