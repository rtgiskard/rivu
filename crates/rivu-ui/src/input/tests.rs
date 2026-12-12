use gpui::InputEvent;

use super::*;

struct InputDialog {
    input: gpui::Entity<Input>,
    escapes: std::rc::Rc<std::cell::Cell<usize>>,
}

impl Render for InputDialog {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let escapes = self.escapes.clone();
        div()
            .size_full()
            .child(self.input.clone())
            .on_key_down(move |event, _, _| {
                if event.keystroke.key == "escape" {
                    escapes.set(escapes.get() + 1);
                }
            })
    }
}

struct SelectionInputs {
    input: Entity<Input>,
    other: Entity<Input>,
}

impl Render for SelectionInputs {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_start()
            .child(div().w(px(160.)).child(self.input.clone()))
            .child(div().w(px(160.)).child(self.other.clone()))
    }
}

fn selection_fixture(
    cx: &mut gpui::TestAppContext,
) -> (Entity<Input>, Entity<Input>, gpui::AnyWindowHandle) {
    let input = cx.update(|cx| cx.new(|cx| Input::new("First field", "a中😀z", "", cx)));
    let other = cx.update(|cx| cx.new(|cx| Input::new("Other field", "untouched", "", cx)));
    let window = cx.add_window({
        let input = input.clone();
        let other = other.clone();
        move |_, _| SelectionInputs { input, other }
    });
    let handle = window.into();
    // GPUI test windows start inactive; blur notifications need an active frame.
    cx.update_window(handle, |_, window, _| window.activate_window())
        .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        assert!(window.is_window_active());
        window.draw(cx).clear(cx);
    })
    .unwrap();
    (input, other, handle)
}

#[gpui::test]
fn input_help_is_a_description_not_its_name_or_value(cx: &mut gpui::TestAppContext) {
    cx.update(crate::theme::init_test);
    let handle = cx.add_window(|_, _| gpui::Empty);
    let input = cx
        .new(|cx| Input::new("Reduction attack", "12", "", cx).with_help(Some("0…2000 ms".into())));
    cx.update_window(handle.into(), |_, window, cx| {
        input.update(cx, |input, cx| {
            let element = input.render(window, cx).into_element();
            let mut node = Node::new(element.a11y_role().unwrap());
            element.write_a11y_info(&mut node);
            assert_eq!(node.role(), Role::TextInput);
            assert_eq!(node.label(), Some("Reduction attack"));
            assert_eq!(node.value(), Some("12"));
            assert_eq!(node.description(), Some("0…2000 ms"));
        });
    })
    .unwrap();
}

#[test]
fn live_font_size_keeps_shaped_input_inside_content_height() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, _, handle) = selection_fixture(&mut cx);
    for font_size in [11, 18, 8] {
        cx.update(|cx| {
            crate::theme::set_typography(gpui::font("sans-serif"), "sans-serif", font_size, cx)
        });
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.draw(cx).clear(cx);
            let field = input.read(cx);
            let line = field.last_layout.as_ref().unwrap();
            assert!(field.last_bounds.unwrap().size.height >= line.ascent + line.descent);
        })
        .unwrap();
    }
}

fn dispatch_pointer(
    cx: &mut gpui::TestAppContext,
    handle: gpui::AnyWindowHandle,
    event: impl gpui::InputEvent,
) {
    cx.update_window(handle, |_, window, cx| {
        window.draw(cx).clear(cx);
        window.dispatch_event(event.to_platform_input(), cx);
    })
    .unwrap();
}

#[test]
fn disabled_inputs_reject_pointer_tab_and_accessible_focus() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, other, handle) = selection_fixture(&mut cx);
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| input.set_enabled(false, cx));
        let focus = other.read(cx).focus_handle.clone();
        focus.focus(window, cx);
        input.update(cx, |input, cx| {
            let selected = input.selected_range.clone();
            input.focus_and_select_all(window, cx);
            assert_eq!(input.selected_range, selected);
            assert!(!input.is_focused(window));
        });
        assert!(other.read(cx).is_focused(window));
        window.draw(cx).clear(cx);
    })
    .unwrap();
    let position = input.read_with(&cx, |input, _| input.last_bounds.unwrap().center());
    dispatch_pointer(
        &mut cx,
        handle,
        crate::test_events::down(MouseButton::Left, position),
    );
    dispatch_pointer(
        &mut cx,
        handle,
        crate::test_events::up(MouseButton::Left, position),
    );
    cx.update_window(handle, |_, window, cx| {
        assert!(!input.read(cx).is_focused(window));
        let focus = other.read(cx).focus_handle.clone();
        focus.focus(window, cx);
        window.focus_next(cx);
        assert!(other.read(cx).is_focused(window));
        window.focus_prev(cx);
        assert!(other.read(cx).is_focused(window));
        window.draw(cx).clear(cx);
        window.dispatch_keystroke(gpui::Keystroke::parse("x").unwrap(), cx);
        input.update(cx, |input, cx| {
            let element = input.render(window, cx).into_element();
            let mut node = Node::new(Role::TextInput);
            element.write_a11y_info(&mut node);
            assert!(!node.supports_action(AccessibleAction::Focus));
            assert!(!node.supports_action(AccessibleAction::SetValue));
            drop(element);
            assert_eq!(input.text(), "a中😀z");
        });
    })
    .unwrap();
    assert_eq!(
        other.read_with(&cx, |input, _| input.text().to_owned()),
        "untouchedx"
    );
}

#[test]
fn clipboard_line_endings_never_enter_single_line_values() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, _, handle) = selection_fixture(&mut cx);
    cx.update_window(handle, |_, window, cx| {
        for (text, expected) in [
            ("中\rvalue", "中 value"),
            ("中\nvalue", "中 value"),
            ("中\r\nvalue", "中  value"),
        ] {
            cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
            input.update(cx, |input, cx| {
                input.focus_and_select_all(window, cx);
                input.paste(&Paste, window, cx);
                assert_eq!(input.text(), expected);
                assert_eq!(input.selected_range, expected.len()..expected.len());
            });
        }
    })
    .unwrap();
}

#[test]
fn every_value_entry_normalizes_line_breaks_and_keeps_utf16_selection() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let value = "中\r\n😀\u{2028}e\u{301}";
    let expected = "中  😀 e\u{301}";
    let initialized = cx.update(|cx| cx.new(|cx| Input::new("Initial", value, "", cx)));
    cx.read(|cx| {
        assert_eq!(initialized.read(cx).text(), expected);
        assert_eq!(
            initialized.read(cx).selected_range,
            expected.len()..expected.len()
        );
    });
    let (input, _, handle) = selection_fixture(&mut cx);
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| {
            input.set_text(value, cx);
            assert_eq!(input.text(), expected);
            assert_eq!(input.selected_range, expected.len()..expected.len());
            input.set_text("a中😀z", cx);
            input.replace_text_in_range(Some(1..4), "Ω\n😀", window, cx);
            assert_eq!(input.text(), "aΩ 😀z");
            assert_eq!(
                input.selected_text_range(false, window, cx).unwrap().range,
                5..5
            );
            input.focus_and_select_all(window, cx);
            EntityInputHandler::paste(
                input,
                ClipboardItem::new_string("😀\r\n中\u{0085}Ω\u{000b}e\u{000c}f\u{2029}z".into()),
                window,
                cx,
            );
            assert_eq!(input.text(), "😀  中 Ω e f z");
            input.set_text("a中😀z", cx);
            input.replace_and_mark_text_in_range(
                Some(1..4),
                "😀\u{2028}中",
                Some(2..4),
                window,
                cx,
            );
            assert_eq!(input.text(), "a😀 中z");
            assert_eq!(input.marked_text_range(window, cx), Some(1..5));
            assert_eq!(input.selected_range, 5..9);
            assert_eq!(
                input.selected_text_range(false, window, cx).unwrap().range,
                3..5
            );
        });
    })
    .unwrap();
}

#[test]
fn cancelling_repeated_and_empty_preedit_restores_replaced_text_and_selection() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, _, handle) = selection_fixture(&mut cx);
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| {
            input.move_to(8, cx);
            input.select_to(1, cx);
            assert!(input.selection_reversed);
            input.replace_and_mark_text_in_range(Some(1..4), "候", Some(1..1), window, cx);
            assert_eq!(input.text(), "a候z");
            input.replace_and_mark_text_in_range(None, "😀e\u{301}", Some(2..4), window, cx);
            assert_eq!(input.text(), "a😀e\u{301}z");
            assert_eq!(input.selected_range, 5..8);
            input.replace_and_mark_text_in_range(None, "", Some(0..0), window, cx);
            assert_eq!(input.text(), "az");
            assert!(input.is_composing());
            assert!(input.dismiss_composition(cx));
            assert_eq!(input.text(), "a中😀z");
            assert_eq!(input.selected_range, 1..8);
            assert!(input.selection_reversed);
            assert!(!input.dismiss_composition(cx));
        });
    })
    .unwrap();
}

#[test]
fn disabling_replacement_preedit_restores_committed_text_before_reenabling() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, _, handle) = selection_fixture(&mut cx);
    input.update(&mut cx, |input, cx| input.set_text("4", cx));
    let committed = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let committed = committed.clone();
        cx.subscribe(&input, move |input, event, cx| {
            if matches!(
                event,
                super::InputEvent::Changed {
                    user: true,
                    composing: false
                }
            ) {
                committed
                    .borrow_mut()
                    .push(input.read(cx).text().to_owned());
            }
        })
    });
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| {
            input.move_to(1, cx);
            input.select_to(0, cx);
            input.replace_and_mark_text_in_range(None, "12", Some(2..2), window, cx);
            assert_eq!(input.text(), "12");
            assert!(input.is_composing());
        });
    })
    .unwrap();
    assert!(committed.borrow().is_empty());
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| {
            input.set_enabled(false, cx);
            assert_eq!(input.text(), "4");
            assert_eq!(input.selected_range, 0..1);
            assert!(input.selection_reversed);
            assert!(!input.is_composing());
            input.replace_text_in_range(None, "12", window, cx);
            input.unmark_text(window, cx);
            assert_eq!(input.text(), "4");
        });
    })
    .unwrap();
    input.update(&mut cx, |input, cx| {
        input.set_enabled(true, cx);
        assert_eq!(input.text(), "4");
        assert_eq!(input.selected_range, 0..1);
        assert!(input.selection_reversed);
        assert!(!input.is_composing());
        assert!(!input.dismiss_composition(cx));
        input.set_text("4", cx);
    });
    assert_eq!(*committed.borrow(), vec!["4".to_owned()]);
}

#[test]
fn unchanged_commits_notify_and_preedit_enter_never_submits() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, _, handle) = selection_fixture(&mut cx);
    input.update(&mut cx, |input, cx| input.set_text("0", cx));
    let edits = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let edits = edits.clone();
        cx.subscribe(&input, move |_, event, _| {
            edits.borrow_mut().push(event.clone())
        })
    });
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(Some(0..1), "0", Some(1..1), window, cx);
            input.submit(&SubmitInput, window, cx);
            input.replace_text_in_range(None, "0", window, cx);
            assert!(!input.is_composing());
            assert!(!input.dismiss_composition(cx));
            input.submit(&SubmitInput, window, cx);
            input.replace_and_mark_text_in_range(Some(0..1), "0", Some(1..1), window, cx);
            input.unmark_text(window, cx);
            input.unmark_text(window, cx);
            assert!(!input.dismiss_composition(cx));
            input.replace_and_mark_text_in_range(Some(0..1), "0", Some(1..1), window, cx);
            input.set_text("0", cx);
            assert!(!input.is_composing());
            assert!(!input.dismiss_composition(cx));
        });
    })
    .unwrap();
    assert_eq!(
        *edits.borrow(),
        vec![
            super::InputEvent::Changed {
                user: true,
                composing: true
            },
            super::InputEvent::Changed {
                user: true,
                composing: false
            },
            super::InputEvent::Submit,
            super::InputEvent::Changed {
                user: true,
                composing: true
            },
            super::InputEvent::Changed {
                user: true,
                composing: false
            },
            super::InputEvent::Changed {
                user: true,
                composing: true
            },
            super::InputEvent::Changed {
                user: false,
                composing: false
            },
        ]
    );
}

#[test]
fn replacements_discard_stale_pointer_geometry_until_next_draw() {
    for marked in [false, true] {
        let mut cx = gpui::TestAppContext::single();
        cx.update(crate::theme::init_test);
        let (input, _, handle) = selection_fixture(&mut cx);
        cx.update_window(handle, |_, window, cx| {
            input.update(cx, |input, cx| input.set_text("abcdef", cx));
            window.draw(cx).clear(cx);
            let position = {
                let field = input.read(cx);
                let bounds = field.last_bounds.unwrap();
                point(bounds.right() - px(1.), bounds.center().y)
            };
            input.update(cx, |input, cx| {
                if marked {
                    input.replace_and_mark_text_in_range(Some(0..6), "中", Some(1..1), window, cx);
                } else {
                    input.replace_selection(Some(0..6), "中", window, cx);
                }
                assert_eq!(input.content.as_ref(), "中");
            });
            // Keep the old painted hitboxes: dispatch_pointer would draw first.
            crate::test_events::click(window, cx, MouseButton::Left, position);
            input.update(cx, |input, cx| {
                assert_eq!(input.selected_range, 0..0);
                input.replace_selection(None, "x", window, cx);
                assert_eq!(input.content.as_ref(), if marked { "x" } else { "x中" });
                assert_eq!(input.selected_range, 1..1);
            });
            window.draw(cx).clear(cx);
            let position = {
                let field = input.read(cx);
                let bounds = field.last_bounds.unwrap();
                point(bounds.right() - px(1.), bounds.center().y)
            };
            crate::test_events::click(window, cx, MouseButton::Left, position);
            input.update(cx, |input, cx| {
                let end = input.content.len();
                assert_eq!(input.selected_range, end..end);
                input.replace_selection(None, "!", window, cx);
                assert_eq!(input.content.as_ref(), if marked { "x!" } else { "x中!" });
                let end = input.content.len();
                assert_eq!(input.selected_range, end..end);
            });
        })
        .unwrap();
    }
}

#[test]
fn mouse_selection_tracks_outside_motion_and_final_release_without_touching_other_inputs() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, other, handle) = selection_fixture(&mut cx);
    let (start, outside, over_other) = cx.update(|cx| {
        let field = input.read(cx);
        let bounds = field.last_bounds.unwrap();
        let other_bounds = other.read(cx).last_bounds.unwrap();
        (
            point(bounds.left(), bounds.center().y),
            point(bounds.right() + px(80.), bounds.center().y),
            other_bounds.center(),
        )
    });
    dispatch_pointer(
        &mut cx,
        handle,
        crate::test_events::down(MouseButton::Left, start),
    );
    dispatch_pointer(
        &mut cx,
        handle,
        MouseMoveEvent {
            position: outside,
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        },
    );
    cx.update(|cx| {
        assert_eq!(input.read(cx).selected_range, 0..9);
        assert!(input.read(cx).selection_subscriptions.is_some());
        assert_eq!(other.read(cx).selected_range, 9..9);
    });
    dispatch_pointer(
        &mut cx,
        handle,
        MouseMoveEvent {
            position: over_other,
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        },
    );
    dispatch_pointer(
        &mut cx,
        handle,
        crate::test_events::up(MouseButton::Right, outside),
    );
    cx.update(|cx| assert!(input.read(cx).selection_subscriptions.is_some()));
    // No intervening move: the release position itself must update the endpoint.
    let release = point(start.x - px(80.), start.y);
    dispatch_pointer(
        &mut cx,
        handle,
        crate::test_events::up(MouseButton::Left, release),
    );
    dispatch_pointer(
        &mut cx,
        handle,
        MouseMoveEvent {
            position: outside,
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        },
    );
    cx.update(|cx| {
        assert_eq!(input.read(cx).selected_range, 0..0);
        assert!(input.read(cx).selection_subscriptions.is_none());
        assert_eq!(other.read(cx).selected_range, 9..9);
        assert!(other.read(cx).selection_subscriptions.is_none());
    });
}

#[test]
fn mouse_selection_cancels_on_missing_button_window_exit_blur_and_disable() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, other, handle) = selection_fixture(&mut cx);
    let (start, outside) = cx.update(|cx| {
        let bounds = input.read(cx).last_bounds.unwrap();
        (
            point(bounds.left(), bounds.center().y),
            point(bounds.right() + px(80.), bounds.center().y),
        )
    });
    for cancellation in [
        "missing-button",
        "right-only",
        "window-exit",
        "blur",
        "disable",
    ] {
        dispatch_pointer(
            &mut cx,
            handle,
            crate::test_events::down(MouseButton::Left, start),
        );
        cx.update(|cx| assert!(input.read(cx).selection_subscriptions.is_some()));
        match cancellation {
            "missing-button" | "right-only" => dispatch_pointer(
                &mut cx,
                handle,
                MouseMoveEvent {
                    position: outside,
                    pressed_button: (cancellation == "right-only").then_some(MouseButton::Right),
                    ..Default::default()
                },
            ),
            "window-exit" => dispatch_pointer(
                &mut cx,
                handle,
                MouseExitEvent {
                    position: outside,
                    pressed_button: Some(MouseButton::Left),
                    ..Default::default()
                },
            ),
            "blur" => {
                cx.update_window(handle, |_, window, cx| {
                    let focus = other.read(cx).focus_handle.clone();
                    focus.focus(window, cx);
                    // GPUI dispatches focus observers when a frame commits its focus path.
                    window.draw(cx).clear(cx);
                })
                .unwrap();
            }
            "disable" => {
                input.update(&mut cx, |this, cx| this.set_enabled(false, cx));
            }
            _ => unreachable!(),
        }
        cx.update(|cx| {
            assert!(
                input.read(cx).selection_subscriptions.is_none(),
                "{cancellation}"
            );
        });
        cx.update_window(handle, |_, window, cx| {
            input.update(cx, |this, cx| {
                this.set_enabled(true, cx);
                this.focus_handle.focus(window, cx);
            });
        })
        .unwrap();
        // Regaining focus/enabled state cannot revive the cancelled press.
        dispatch_pointer(
            &mut cx,
            handle,
            MouseMoveEvent {
                position: outside,
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            },
        );
        dispatch_pointer(
            &mut cx,
            handle,
            crate::test_events::up(MouseButton::Left, outside),
        );
        cx.update(|cx| {
            assert_eq!(input.read(cx).selected_range, 0..0, "{cancellation}");
            assert!(input.read(cx).selection_subscriptions.is_none());
            assert_eq!(other.read(cx).selected_range, 9..9);
        });
    }
}

#[test]
fn navigation_and_deletion_preserve_extended_graphemes_and_scalar_selections() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, _, handle) = selection_fixture(&mut cx);
    let graphemes = [
        "a",
        "e\u{301}",
        "🇦🇧",
        "🇨🇩",
        "🇪",
        "👩🏽‍💻",
        "क्‍ष",
        "각",
        "\u{600}ب",
        "z",
    ];
    let text = graphemes.concat();
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |input, cx| {
            let mut start = 0;
            for grapheme in graphemes {
                let end = start + grapheme.len();
                let start_utf16 = text[..start].encode_utf16().count();
                let end_utf16 = text[..end].encode_utf16().count();
                input.set_text(text.clone(), cx);
                // IME and accessibility may place the caret at scalar boundaries
                // inside a grapheme; navigation must still use the whole string.
                for (inside, _) in grapheme.char_indices() {
                    let offset_utf16 = text[..start + inside].encode_utf16().count();
                    input.replace_text_in_range(Some(offset_utf16..offset_utf16), "", window, cx);
                    input.right(&Right, window, cx);
                    assert_eq!(
                        input.selected_text_range(false, window, cx).unwrap().range,
                        end_utf16..end_utf16,
                        "right within {grapheme:?}"
                    );
                }
                for inside in grapheme
                    .char_indices()
                    .map(|(index, _)| index)
                    .skip(1)
                    .chain(std::iter::once(grapheme.len()))
                {
                    let offset_utf16 = text[..start + inside].encode_utf16().count();
                    input.replace_text_in_range(Some(offset_utf16..offset_utf16), "", window, cx);
                    input.left(&Left, window, cx);
                    assert_eq!(
                        input.selected_text_range(false, window, cx).unwrap().range,
                        start_utf16..start_utf16,
                        "left within {grapheme:?}"
                    );
                }
                let without_grapheme = format!("{}{}", &text[..start], &text[end..]);
                input.move_to(end, cx);
                input.backspace(&Backspace, window, cx);
                assert_eq!(input.text(), without_grapheme, "backspace {grapheme:?}");
                input.set_text(text.clone(), cx);
                input.move_to(start, cx);
                input.delete(&Delete, window, cx);
                assert_eq!(input.text(), without_grapheme, "delete {grapheme:?}");
                start = end;
            }
            input.set_text("", cx);
            input.left(&Left, window, cx);
            input.right(&Right, window, cx);
            assert_eq!(
                input.selected_text_range(false, window, cx).unwrap().range,
                0..0
            );
        });
    })
    .unwrap();
}

#[test]
fn preedit_at_edges_and_empty_composition_keep_display_and_marked_ranges() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let input = cx.update(|cx| cx.new(|cx| Input::new("Draft", "", "Type here", cx)));
    let window = cx.add_window({
        let input = input.clone();
        move |_, _| InputDialog {
            input,
            escapes: Default::default(),
        }
    });
    let handle = window.into();
    for (range, preedit, display, marked) in [
        (0..0, "候", "候a中😀z", 0..1),
        (1..4, "候", "a候z", 1..2),
        (5..5, "候", "a中😀z候", 5..6),
        (0..5, "候", "候", 0..1),
        (0..5, "", "Type here", 0..0),
    ] {
        cx.update_window(handle, |_, window, cx| {
            input.update(cx, |input, cx| {
                input.set_text("a中😀z", cx);
                input.replace_and_mark_text_in_range(Some(range), preedit, None, window, cx);
                assert_eq!(input.marked_text_range(window, cx), Some(marked));
            });
            window.draw(cx).clear(cx);
            assert_eq!(input.read(cx).last_layout.as_ref().unwrap().text, display);
            input.update(cx, |input, cx| {
                assert!(input.dismiss_composition(cx));
                assert_eq!(input.text(), "a中😀z");
                assert_eq!(input.marked_text_range(window, cx), None);
            });
            window.draw(cx).clear(cx);
            assert_eq!(input.read(cx).last_layout.as_ref().unwrap().text, "a中😀z");
        })
        .unwrap();
    }
}

#[test]
fn endpoint_selection_preserves_anchor_across_direction_changes() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    cx.update(Input::init);
    let input = cx.update(|cx| cx.new(|cx| Input::new("Dialog field", "a中😀z", "", cx)));
    let window = cx.add_window({
        let input = input.clone();
        move |_, _| InputDialog {
            input,
            escapes: Default::default(),
        }
    });
    let handle = window.into();
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |this, cx| {
            this.focus_handle.focus(window, cx);
            this.move_to(4, cx);
        });
    })
    .unwrap();

    for (key, range, reversed) in [
        ("shift-home", 0..4, true),
        ("shift-home", 0..4, true),
        ("shift-end", 4..9, false),
        ("shift-home", 0..4, true),
        ("end", 9..9, false),
        ("shift-home", 0..9, true),
        ("home", 0..0, false),
        ("shift-end", 0..9, false),
        ("shift-home", 0..0, false),
    ] {
        cx.update_window(handle, |_, window, cx| {
            window.draw(cx).clear(cx);
            window.dispatch_event(crate::test_events::key_down(key).to_platform_input(), cx);
            let field = input.read(cx);
            assert_eq!(field.selected_range, range, "{key}");
            assert_eq!(field.selection_reversed, reversed, "{key}");
            assert_eq!(field.content.as_ref(), "a中😀z");
        })
        .unwrap();
    }
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |this, cx| {
            this.set_text("", cx);
            this.select_end(&SelectEnd, window, cx);
            this.select_home(&SelectHome, window, cx);
            assert_eq!(this.selected_range, 0..0);
            this.set_text("locked", cx);
            this.set_enabled(false, cx);
            this.select_home(&SelectHome, window, cx);
            assert_eq!(this.selected_range, 6..6);
        });
    })
    .unwrap();
}

#[test]
fn escape_cancels_ime_preedit_without_dismissing_parent_dialog() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let input = cx.update(|cx| cx.new(|cx| Input::new("Dialog field", "kept", "", cx)));
    let escapes = std::rc::Rc::new(std::cell::Cell::new(0));
    let window = cx.add_window({
        let input = input.clone();
        let escapes = escapes.clone();
        move |_, _| InputDialog { input, escapes }
    });
    let handle = window.into();
    cx.update_window(handle, |_, window, cx| {
        input.update(cx, |this, cx| {
            this.focus_handle.focus(window, cx);
            this.replace_and_mark_text_in_range(None, "中", Some(1..1), window, cx);
        });
        window.draw(cx).clear(cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            crate::test_events::key_down("escape").to_platform_input(),
            cx,
        );
    })
    .unwrap();
    assert_eq!(escapes.get(), 0);
    cx.update(|cx| {
        assert_eq!(input.read(cx).content.as_ref(), "kept");
        assert!(!input.read(cx).is_composing());
    });
    cx.update_window(handle, |_, window, cx| {
        window.draw(cx).clear(cx);
        window.dispatch_event(
            crate::test_events::key_down("escape").to_platform_input(),
            cx,
        );
    })
    .unwrap();
    assert_eq!(escapes.get(), 1);
}

#[test]
fn caret_scrolls_to_both_edges_without_moving_a_visible_caret() {
    let width = px(101.5);
    let line = px(300.);
    assert_eq!(scroll_to_caret(px(0.), px(300.), width, line), px(200.));
    assert_eq!(scroll_to_caret(px(200.), px(0.), width, line), px(0.));
    assert_eq!(scroll_to_caret(px(100.), px(150.), width, line), px(100.));
    assert_eq!(scroll_to_caret(px(100.), px(90.), width, line), px(90.));
    assert_eq!(scroll_to_caret(px(0.), px(101.), width, line), px(1.));
}

#[test]
fn caret_scroll_clamps_after_resize_or_text_shrink() {
    assert_eq!(
        scroll_to_caret(px(200.), px(300.), px(401.5), px(300.)),
        px(0.)
    );
    assert_eq!(
        scroll_to_caret(px(200.), px(20.), px(101.5), px(20.)),
        px(0.)
    );
    assert_eq!(scroll_to_caret(px(200.), px(0.), px(101.5), px(0.)), px(0.));
    assert_eq!(scroll_to_caret(px(0.), px(20.), px(0.), px(20.)), px(20.));
}

#[test]
fn ime_ranges_convert_at_unicode_boundaries() {
    assert_eq!(utf8_range_from_utf16("😀中", &(2..3)), 4..7);
    assert_eq!(utf8_range_from_utf16("😀中", &(1..3)), 0..7);
    assert_eq!(utf16_range_from_utf8("😀中", &(4..7)), 2..3);
}

#[test]
fn ime_selected_range_is_relative_to_replacement_start() {
    assert_eq!(
        selected_range_after_replacement("😀a", Some(&(2..3)), 5),
        9..10
    );
}

#[test]
fn accessible_geometry_preserves_clusters_rtl_and_marked_run_boundaries() {
    type GlyphRun<'a> = &'a [(usize, f32)];
    let cases: &[(&str, &[GlyphRun<'_>])] = &[
        ("", &[]),
        // Multibyte scalars, combining marks and a ligature cluster gap.
        (
            "a中😀e\u{301}fi",
            &[&[(0, 0.), (1, 5.), (4, 12.), (8, 20.), (8, 20.), (11, 25.)]],
        ),
        // Descending and mixed visual order must keep GPUI's first match.
        ("אבג", &[&[(4, 0.), (2, 7.), (0, 14.)]]),
        ("aאבz", &[&[(0, 0.), (3, 5.), (1, 12.), (5, 19.)]]),
        // IME decoration and font fallback can split a cluster across runs.
        (
            "e\u{301}中😀",
            &[&[(0, 0.)], &[], &[(0, 0.), (3, 8.)], &[(6, 17.)]],
        ),
    ];
    for &(content, runs) in cases {
        let line = gpui::LineLayout {
            width: px(30.),
            len: content.len(),
            runs: runs
                .iter()
                .map(|glyphs| gpui::ShapedRun {
                    font_id: gpui::FontId(0),
                    glyphs: glyphs
                        .iter()
                        .map(|&(index, x)| gpui::ShapedGlyph {
                            id: gpui::GlyphId(0),
                            position: point(px(x), px(0.)),
                            index,
                            is_emoji: false,
                        })
                        .collect(),
                })
                .collect(),
            ..Default::default()
        };
        for scale in [1., 1.5, 2.] {
            let expected: (Vec<_>, Vec<_>) = content
                .char_indices()
                .map(|(offset, ch)| {
                    let start = line.x_for_index(offset);
                    let end = line.x_for_index(offset + ch.len_utf8());
                    (
                        f32::from(start.min(end)) * scale,
                        f32::from((end - start).abs()) * scale,
                    )
                })
                .unzip();
            assert_eq!(
                character_geometry(content, &line, scale),
                expected,
                "{content:?}"
            );
        }
    }
}

#[test]
fn accessible_character_positions_round_trip_utf8_and_reject_invalid_indices() {
    let text = "a中😀e\u{301}";
    for (index, byte) in [0, 1, 4, 8, 9, 11].into_iter().enumerate() {
        assert_eq!(utf8_offset_from_character(text, index), Some(byte));
        assert_eq!(character_index_from_utf8(text, byte), index);
    }
    assert_eq!(utf8_offset_from_character(text, 6), None);
    assert_eq!(utf8_offset_from_character("", 0), Some(0));
    assert_eq!(utf8_offset_from_character("", 1), None);
}

#[test]
fn accessible_selection_and_replacement_use_the_user_edit_path() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, _, window) = selection_fixture(&mut cx);
    let edits = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        cx.subscribe(&input, {
            let edits = edits.clone();
            move |_, event, _| edits.borrow_mut().push(event.clone())
        })
    });
    cx.update_window(window, |_, window, cx| {
        input.update(cx, |input, cx| {
            let run = NodeId(42);
            input.accessibility.borrow_mut().run_id = Some(run);
            let selection = ActionData::SetTextSelection(TextSelection {
                anchor: TextPosition {
                    node: run,
                    character_index: 3,
                },
                focus: TextPosition {
                    node: run,
                    character_index: 1,
                },
            });
            input.accessible_selection(Some(&selection), cx);
            assert_eq!(input.selected_range, 1..8);
            assert!(input.selection_reversed);
            let foreign = ActionData::SetTextSelection(TextSelection {
                anchor: TextPosition {
                    node: NodeId(43),
                    character_index: 0,
                },
                focus: TextPosition {
                    node: run,
                    character_index: 0,
                },
            });
            input.accessible_selection(Some(&foreign), cx);
            assert_eq!(input.selected_range, 1..8);
            let invalid = ActionData::SetTextSelection(TextSelection {
                anchor: TextPosition {
                    node: run,
                    character_index: 0,
                },
                focus: TextPosition {
                    node: run,
                    character_index: 99,
                },
            });
            input.accessible_selection(Some(&invalid), cx);
            assert_eq!(input.selected_range, 1..8);
            input.accessible_edit(Some(&ActionData::Value("Ω".into())), false, window, cx);
            assert_eq!(input.text(), "aΩz");
            assert_eq!(input.selected_range, 3..3);
        });
    })
    .unwrap();
    assert_eq!(
        *edits.borrow(),
        vec![super::InputEvent::Changed {
            user: true,
            composing: false
        }]
    );
}

#[test]
fn accessible_actions_preserve_composition_and_reject_disabled_edits() {
    let mut cx = gpui::TestAppContext::single();
    cx.update(crate::theme::init_test);
    let (input, _, window) = selection_fixture(&mut cx);
    cx.update_window(window, |_, window, cx| {
        input.update(cx, |input, cx| {
            let run = NodeId(42);
            input.accessibility.borrow_mut().run_id = Some(run);
            input.replace_and_mark_text_in_range(None, "候", Some(1..1), window, cx);
            let marked = input.marked_range.clone();
            let selection = ActionData::SetTextSelection(TextSelection {
                anchor: TextPosition {
                    node: run,
                    character_index: 0,
                },
                focus: TextPosition {
                    node: run,
                    character_index: 1,
                },
            });
            input.accessible_selection(Some(&selection), cx);
            assert_eq!(input.marked_range, marked);
            input.accessible_edit(Some(&ActionData::Value("補".into())), false, window, cx);
            assert_eq!(input.text(), "a中😀z補");
            assert!(!input.is_composing());
            input.accessible_edit(Some(&ActionData::Value("😀\n中".into())), true, window, cx);
            assert_eq!(input.text(), "😀 中");
            input.set_enabled(false, cx);
            let selection_before = input.selected_range.clone();
            input.accessible_selection(Some(&selection), cx);
            input.accessible_edit(Some(&ActionData::Value("ignored".into())), true, window, cx);
            input.accessible_edit(
                Some(&ActionData::Value("ignored".into())),
                false,
                window,
                cx,
            );
            assert_eq!(input.text(), "😀 中");
            assert_eq!(input.selected_range, selection_before);
        });
    })
    .unwrap();
}
