//! Reusable single-line text input for GPUI.
//!
//! The text/IME implementation is adapted from Zed's GPUI input example at
//! <https://github.com/zed-industries/zed/blob/a84689073d296dfd39987bc7dd478e43ef76d83a/crates/gpui/examples/input.rs>.
//! That example and this adaptation are distributed under the Apache License,
//! Version 2.0.
//!
//! Mouse selection remains owned by its originating input outside the textbox
//! until release, window exit, focus loss, or disabling the input.

use std::{borrow::Cow, cell::RefCell, ops::Range, rc::Rc};

use gpui::AccessibleAction;
use gpui::accesskit::{
    ActionData, Node, NodeId, Rect, Role, TextDirection, TextPosition, TextSelection,
};
use gpui::prelude::*;
use gpui::{
    App, ClipboardItem, Context, CursorStyle, DispatchPhase, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, IntoElement, KeyBinding, LayoutId, MouseButton, MouseDownEvent,
    MouseExitEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine,
    SharedString, Style, Subscription, TextRun, UTF16Selection, UnderlineStyle, Window, actions,
    div, fill, point, px, relative, rgb, size,
};
use unicode_segmentation::GraphemeCursor;

const INPUT_LINE_HEIGHT: f32 = 20.;
const INPUT_VERTICAL_PADDING: f32 = 7.;

/// Align a bordered control with a standalone [`Input`] at every UI scale.
/// The existing border stays unscaled; embedded inputs retain their parent geometry.
pub fn input_aligned_control(
    control: gpui::Stateful<gpui::Div>,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let scale = crate::theme::font_size_scale(cx);
    control
        .h_auto()
        .min_h_0()
        .font_size_scale(1.)
        .text_size(gpui::rems(14. * scale / 16.))
        .line_height(gpui::rems(INPUT_LINE_HEIGHT * scale / 16.))
        .py(gpui::rems(INPUT_VERTICAL_PADDING / 16.))
}

actions!(
    input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        SelectHome,
        SelectEnd,
        Paste,
        Cut,
        Copy,
        SubmitInput,
    ]
);

/// Notifications emitted by [`Input`] after editing or programmatic updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// A committed user edit, including same-text replacement.
    Edited,
    /// Tentative IME text is visible.
    Preedit,
    /// The text replaced by preedit was restored.
    CompositionCancelled,
    /// Programmatic replacement via [`Input::set_text`].
    Updated,
    /// The user pressed Enter while this input was focused.
    Submit,
}

impl InputEvent {
    /// Live text observers follow preedit and its cancellation as well as commits.
    pub fn is_user_change(&self) -> bool {
        matches!(
            self,
            Self::Edited | Self::Preedit | Self::CompositionCancelled
        )
    }
}

/// A focused, editable, single-line text field.
///
/// Text offsets used internally are UTF-8 byte offsets, while GPUI's IME
/// protocol is UTF-16 based. Conversion is kept at the handler boundary so
/// editing and grapheme navigation remain safe for all Unicode text.
/// Accessibility exposes the explicit name independently of the placeholder,
/// the current value, and one synthetic text run. Its character positions use
/// Unicode scalar indices (matching the smallest selectable IME text unit),
/// converted to UTF-8 only at the action boundary. Selection preserves marked
/// text; committed replacement emits [`InputEvent::Edited`].
/// Disabled inputs expose their state but reject editing and focus actions.
pub struct Input {
    focus_handle: FocusHandle,
    enabled: bool,
    name: SharedString,
    help: Option<SharedString>,
    accessibility: Rc<RefCell<InputAccessibility>>,
    content: SharedString,
    placeholder: SharedString,
    trailing_space: Pixels,
    trailing_text: Option<SharedString>,
    embedded: bool,
    control_surface: bool,
    scroll_offset: Pixels,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    composition: Option<Composition>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<gpui::Bounds<Pixels>>,
    selection_subscriptions: Option<[Subscription; 2]>,
}

impl EventEmitter<InputEvent> for Input {}

struct Composition {
    content: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
}

impl Input {
    /// Creates an input with an explicit accessible name, initial value and placeholder.
    pub fn new(
        name: impl Into<SharedString>,
        value: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        let value = value.into();
        let content = match single_line_text(&value) {
            Cow::Borrowed(_) => value,
            Cow::Owned(text) => text.into(),
        };
        let end = content.len();
        Self {
            focus_handle: cx.focus_handle().tab_stop(true),
            enabled: true,
            name: name.into(),
            help: None,
            accessibility: Rc::default(),
            content,
            placeholder: placeholder.into(),
            trailing_space: px(7.),
            trailing_text: None,
            embedded: false,
            control_surface: false,
            scroll_offset: px(0.),
            selected_range: end..end,
            selection_reversed: false,
            marked_range: None,
            composition: None,
            last_layout: None,
            last_bounds: None,
            selection_subscriptions: None,
        }
    }

    /// Adds a hover hint and accessible description without changing the name, value or placeholder.
    pub fn with_help(mut self, help: Option<SharedString>) -> Self {
        self.help = help;
        self
    }

    /// Reserve room for an overlaid trailing control without overlapping text.
    pub fn with_trailing_space(mut self, space: Pixels) -> Self {
        self.trailing_space = space;
        self
    }

    /// Match select-trigger colors for an editable combo without changing input geometry.
    pub fn with_control_surface(mut self) -> Self {
        self.control_surface = true;
        self
    }

    /// Fill a containing compound control's allocation without adding a border.
    ///
    /// The parent owns the background, border, and height; the text line is
    /// vertically centered without the standalone input's vertical padding.
    pub fn embedded(mut self) -> Self {
        self.embedded = true;
        self
    }

    pub fn set_trailing_text(&mut self, text: SharedString, cx: &mut Context<Self>) {
        if self.trailing_text.as_ref() != Some(&text) {
            self.trailing_text = Some(text);
            cx.notify();
        }
    }

    /// Installs the key bindings used by every [`Input`] instance.
    pub fn init(cx: &mut App) {
        cx.bind_keys([
            KeyBinding::new("backspace", Backspace, Some("Input")),
            KeyBinding::new("delete", Delete, Some("Input")),
            KeyBinding::new("left", Left, Some("Input")),
            KeyBinding::new("right", Right, Some("Input")),
            KeyBinding::new("shift-left", SelectLeft, Some("Input")),
            KeyBinding::new("shift-right", SelectRight, Some("Input")),
            KeyBinding::new("home", Home, Some("Input")),
            KeyBinding::new("end", End, Some("Input")),
            KeyBinding::new("shift-home", SelectHome, Some("Input")),
            KeyBinding::new("shift-end", SelectEnd, Some("Input")),
            KeyBinding::new("enter", SubmitInput, Some("Input")),
            KeyBinding::new("ctrl-a", SelectAll, Some("Input")),
            KeyBinding::new("ctrl-c", Copy, Some("Input")),
            KeyBinding::new("ctrl-v", Paste, Some("Input")),
            KeyBinding::new("ctrl-x", Cut, Some("Input")),
        ]);
    }

    /// Disabled inputs retain their committed value but reject user focus and editing.
    pub fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        self.focus_handle = self.focus_handle.clone().tab_stop(enabled);
        self.selection_subscriptions = None;
        if !enabled {
            self.dismiss_composition(cx);
        }
        cx.notify();
    }

    /// Returns whether this input currently owns window focus.
    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    pub fn is_composing(&self) -> bool {
        self.marked_range.is_some()
    }

    pub fn focus_and_select_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        self.focus_handle.focus(window, cx);
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx);
    }

    /// Cancel preedit and restore the committed value and selection it replaced.
    pub fn dismiss_composition(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(composition) = self.composition.take() else {
            return false;
        };
        self.content = composition.content;
        self.selected_range = composition.selected_range;
        self.selection_reversed = composition.selection_reversed;
        self.marked_range = None;
        self.last_layout = None;
        self.last_bounds = None;
        cx.emit(InputEvent::CompositionCancelled);
        cx.notify();
        true
    }

    /// Text to persist or compare, excluding a pending IME replacement.
    pub fn committed_text(&self) -> &str {
        self.composition
            .as_ref()
            .map_or(&self.content, |saved| &saved.content)
    }

    /// Returns the current value.
    pub fn text(&self) -> &str {
        &self.content
    }

    /// Synchronize an authoritative value without replacing live IME text.
    /// Cancellation restores this value; committing still uses the visible candidate.
    pub fn sync_text(&mut self, value: impl Into<SharedString>, cx: &mut Context<Self>) {
        let value = Self::normalized(value.into());
        if let Some(saved) = &mut self.composition {
            if saved.content != value {
                let end = value.len();
                saved.content = value;
                saved.selected_range = end..end;
                saved.selection_reversed = false;
            }
        } else {
            self.replace_value(value, cx);
        }
    }

    fn normalized(value: SharedString) -> SharedString {
        match single_line_text(&value) {
            Cow::Borrowed(_) => value,
            Cow::Owned(text) => text.into(),
        }
    }

    /// Replaces the value and places the caret at its end.
    pub fn set_text(&mut self, value: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.replace_value(Self::normalized(value.into()), cx);
    }

    fn replace_value(&mut self, value: SharedString, cx: &mut Context<Self>) {
        if self.content == value && !self.is_composing() {
            return;
        }
        let end = value.len();
        self.content = value;
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.composition = None;
        self.scroll_offset = px(0.);
        self.last_layout = None;
        self.last_bounds = None;
        cx.emit(InputEvent::Updated);
        cx.notify();
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx);
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.end, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if self.selected_range.is_empty() {
            let previous = self.previous_boundary(self.cursor_offset());
            if previous == self.cursor_offset() {
                window.play_system_bell();
                return;
            }
            self.select_to(previous, cx);
        }
        self.replace_selection(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if next == self.cursor_offset() {
                window.play_system_bell();
                return;
            }
            self.select_to(next, cx);
        }
        self.replace_selection(None, "", window, cx);
    }

    fn submit(&mut self, _: &SubmitInput, _: &mut Window, cx: &mut Context<Self>) {
        if self.enabled && !self.is_composing() {
            cx.emit(InputEvent::Submit);
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled {
            return;
        }
        self.focus_handle.focus(window, cx);
        self.selection_subscriptions = Some([
            cx.on_blur(&self.focus_handle, window, |this, _, _| {
                this.selection_subscriptions = None;
            }),
            cx.observe_window_activation(window, |this, window, _| {
                if !window.is_window_active() {
                    this.selection_subscriptions = None;
                }
            }),
        ]);
        let offset = self.index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.select_to(offset, cx);
        } else {
            self.move_to(offset, cx);
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.button != MouseButton::Left || self.selection_subscriptions.is_none() {
            return;
        }
        self.selection_subscriptions = None;
        if self.enabled && self.is_focused(window) {
            self.select_to(self.index_for_mouse_position(event.position), cx);
            cx.stop_propagation();
        }
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selection_subscriptions.is_none() {
            return;
        }
        if !self.enabled || !self.is_focused(window) || !event.dragging() {
            self.selection_subscriptions = None;
            return;
        }
        self.select_to(self.index_for_mouse_position(event.position), cx);
        cx.stop_propagation();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_selection(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_selection(None, "", window, cx);
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        line.closest_index_for_x(position.x - bounds.left() + self.scroll_offset)
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify();
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        GraphemeCursor::new(offset, self.content.len(), true)
            .prev_boundary(&self.content, 0)
            .expect("complete input text provides all grapheme context")
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        GraphemeCursor::new(offset, self.content.len(), true)
            .next_boundary(&self.content, 0)
            .expect("complete input text provides all grapheme context")
            .unwrap_or(self.content.len())
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        utf16_offset_from_utf8(&self.content, offset)
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        utf16_range_from_utf8(&self.content, range)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        utf8_range_from_utf16(&self.content, range)
    }

    fn replace_selection(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled {
            return;
        }
        let new_text = single_line_text(new_text);
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content = replacing_text(&self.content, &range, new_text.as_ref()).into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.composition = None;
        self.last_layout = None;
        self.last_bounds = None;
        cx.emit(InputEvent::Edited);
        cx.notify();
    }

    fn accessible_edit(
        &mut self,
        data: Option<&ActionData>,
        replace_all: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled {
            return;
        }
        let Some(ActionData::Value(value)) = data else {
            return;
        };
        let range = replace_all.then(|| 0..self.offset_to_utf16(self.content.len()));
        // Use the same user-edit path as typing/paste, including marked-text replacement.
        self.replace_selection(range, value, window, cx);
    }

    fn accessible_selection(&mut self, data: Option<&ActionData>, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        let Some(ActionData::SetTextSelection(selection)) = data else {
            return;
        };
        let run_id = self.accessibility.borrow().run_id;
        if Some(selection.anchor.node) != run_id || Some(selection.focus.node) != run_id {
            return;
        }
        let Some(anchor) =
            utf8_offset_from_character(&self.content, selection.anchor.character_index)
        else {
            return;
        };
        let Some(focus) =
            utf8_offset_from_character(&self.content, selection.focus.character_index)
        else {
            return;
        };
        // Selection changes must not commit or cancel an in-progress IME composition.
        self.move_to(anchor, cx);
        self.select_to(focus, cx);
    }
}

fn replacing_text(text: &str, range: &Range<usize>, replacement: &str) -> String {
    let mut result = String::with_capacity(text.len() - range.len() + replacement.len());
    result.push_str(&text[..range.start]);
    result.push_str(replacement);
    result.push_str(&text[range.end..]);
    result
}

fn single_line_text(text: &str) -> Cow<'_, str> {
    fn line_break(ch: char) -> bool {
        matches!(
            ch,
            '\n' | '\r' | '\u{000b}' | '\u{000c}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        )
    }
    if text.contains(line_break) {
        Cow::Owned(
            text.chars()
                .map(|ch| if line_break(ch) { ' ' } else { ch })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

const CARET_WIDTH: f32 = 1.5;

fn scroll_to_caret(previous: Pixels, caret: Pixels, width: Pixels, line_width: Pixels) -> Pixels {
    let visible_width = (width - px(CARET_WIDTH)).max(px(0.));
    let max_scroll = (line_width - visible_width).max(px(0.));
    previous
        .max(caret - visible_width)
        .min(caret)
        .clamp(px(0.), max_scroll)
}

#[derive(Default)]
struct InputAccessibility {
    run_id: Option<NodeId>,
    run: Option<Node>,
}

fn utf8_offset_from_character(text: &str, index: usize) -> Option<usize> {
    text.char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(text.len()))
        .nth(index)
}

fn character_index_from_utf8(text: &str, offset: usize) -> usize {
    text.char_indices()
        .take_while(|(index, _)| *index < offset)
        .count()
}

fn utf8_offset_from_utf16(text: &str, offset: usize) -> usize {
    let mut utf8 = 0;
    let mut utf16 = 0;
    for ch in text.chars() {
        let next = utf16 + ch.len_utf16();
        if next > offset {
            break;
        }
        utf16 = next;
        utf8 += ch.len_utf8();
    }
    utf8
}

fn utf16_offset_from_utf8(text: &str, offset: usize) -> usize {
    let mut utf8 = 0;
    let mut utf16 = 0;
    for ch in text.chars() {
        let next = utf8 + ch.len_utf8();
        if next > offset {
            break;
        }
        utf8 = next;
        utf16 += ch.len_utf16();
    }
    utf16
}

fn utf8_range_from_utf16(text: &str, range: &Range<usize>) -> Range<usize> {
    let start = utf8_offset_from_utf16(text, range.start);
    let end = utf8_offset_from_utf16(text, range.end);
    start.min(end)..start.max(end)
}

fn utf16_range_from_utf8(text: &str, range: &Range<usize>) -> Range<usize> {
    let start = utf16_offset_from_utf8(text, range.start);
    let end = utf16_offset_from_utf8(text, range.end);
    start.min(end)..start.max(end)
}
fn selected_range_after_replacement(
    new_text: &str,
    selected_range_utf16: Option<&Range<usize>>,
    replacement_start: usize,
) -> Range<usize> {
    selected_range_utf16
        .map(|selected| utf8_range_from_utf16(new_text, selected))
        .map(|selected| replacement_start + selected.start..replacement_start + selected.end)
        .unwrap_or_else(|| replacement_start + new_text.len()..replacement_start + new_text.len())
}

impl EntityInputHandler for Input {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.take().is_some() {
            self.composition = None;
            cx.emit(InputEvent::Edited);
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_selection(range_utf16, new_text, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        if self.composition.is_none() {
            self.composition = Some(Composition {
                content: self.content.clone(),
                selected_range: self.selected_range.clone(),
                selection_reversed: self.selection_reversed,
            });
        }
        let new_text = single_line_text(new_text);
        self.content = replacing_text(&self.content, &range, new_text.as_ref()).into();
        self.marked_range = Some(range.start..range.start + new_text.len());
        self.selected_range = selected_range_after_replacement(
            new_text.as_ref(),
            new_selected_range_utf16.as_ref(),
            range.start,
        );
        self.selection_reversed = false;
        self.last_layout = None;
        self.last_bounds = None;
        cx.emit(InputEvent::Preedit);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _: gpui::Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<gpui::Bounds<Pixels>> {
        let line = self.last_layout.as_ref()?;
        let bounds = self.last_bounds?;
        let origin = bounds.left() - self.scroll_offset;
        let range = self.range_from_utf16(&range_utf16);
        Some(gpui::Bounds::from_corners(
            point(origin + line.x_for_index(range.start), bounds.top()),
            point(origin + line.x_for_index(range.end), bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let line = self.last_layout.as_ref()?;
        let utf8_index = line.index_for_x(line_point.x + self.scroll_offset)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

fn character_geometry(content: &str, line: &gpui::LineLayout, scale: f32) -> (Vec<f32>, Vec<f32>) {
    let mut positions = Vec::with_capacity(content.chars().count());
    let mut widths = Vec::with_capacity(positions.capacity());
    let mut glyphs = line.runs.iter().flat_map(|run| &run.glyphs).peekable();
    let mut start = glyphs.peek().map_or(line.width, |glyph| glyph.position.x);
    for (offset, ch) in content.char_indices() {
        let boundary = offset + ch.len_utf8();
        // Match GPUI's first glyph whose byte index is >= the boundary, not
        // an interpolated cluster edge. Increasing boundaries can only discard
        // glyphs, even when RTL shaping leaves their byte indices unordered.
        while glyphs.peek().is_some_and(|glyph| glyph.index < boundary) {
            glyphs.next();
        }
        let end = glyphs.peek().map_or(line.width, |glyph| glyph.position.x);
        positions.push(f32::from(start.min(end)) * scale);
        widths.push(f32::from((end - start).abs()) * scale);
        start = end;
    }
    (positions, widths)
}

struct InputElement {
    input: Entity<Input>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    scroll_offset: Pixels,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl IntoElement for InputElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for InputElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: gpui::Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let theme = crate::theme::palette(cx);
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor_offset = input.cursor_offset();
        let style = window.text_style();
        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), rgb(theme.muted).into())
        } else {
            (content, style.color)
        };
        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let mut marked_runs;
        let runs = if let Some(marked) = input.marked_range.as_ref() {
            marked_runs = [
                TextRun {
                    len: marked.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked.end - marked.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked.end,
                    ..run
                },
            ];
            let mut count = 0;
            for index in 0..marked_runs.len() {
                if marked_runs[index].len > 0 {
                    marked_runs.swap(count, index);
                    count += 1;
                }
            }
            &marked_runs[..count]
        } else {
            std::slice::from_ref(&run)
        };
        let font_size = style.font_size_in_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, runs, None);
        let cursor_pos = line.x_for_index(cursor_offset);
        let scroll_offset = scroll_to_caret(
            input.scroll_offset,
            cursor_pos,
            bounds.size.width,
            if input.content.is_empty() {
                px(0.)
            } else {
                line.width()
            },
        );
        if window.is_a11y_active() {
            let scale = window.scale_factor();
            let mut run = Node::new(Role::TextRun);
            run.set_value(input.content.to_string());
            run.set_text_direction(TextDirection::LeftToRight);
            run.set_character_lengths(
                input
                    .content
                    .chars()
                    .map(|ch| ch.len_utf8() as u8)
                    .collect::<Vec<_>>(),
            );
            let (positions, widths) = character_geometry(&input.content, &line, scale);
            run.set_character_positions(positions);
            run.set_character_widths(widths);
            let origin = bounds.left() - scroll_offset;
            run.set_bounds(Rect {
                x0: f64::from(f32::from(origin) * scale),
                y0: f64::from(f32::from(bounds.top()) * scale),
                x1: f64::from(
                    f32::from(
                        origin
                            + if input.content.is_empty() {
                                px(0.)
                            } else {
                                line.width()
                            },
                    ) * scale,
                ),
                y1: f64::from(f32::from(bounds.bottom()) * scale),
            });
            input.accessibility.borrow_mut().run = Some(run);
        }
        let origin = bounds.left() - scroll_offset;
        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    gpui::Bounds::new(
                        point(origin + cursor_pos, bounds.top()),
                        size(px(CARET_WIDTH), bounds.bottom() - bounds.top()),
                    ),
                    rgb(theme.accent),
                )),
            )
        } else {
            (
                Some(fill(
                    gpui::Bounds::from_corners(
                        point(
                            origin + line.x_for_index(selected_range.start),
                            bounds.top(),
                        ),
                        point(
                            origin + line.x_for_index(selected_range.end),
                            bounds.bottom(),
                        ),
                    ),
                    rgb(theme.accent).alpha(0.28),
                )),
                None,
            )
        };
        PrepaintState {
            line: Some(line),
            scroll_offset,
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: gpui::Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        let enabled = self.input.read(cx).enabled;
        if enabled {
            window.handle_input(
                &focus_handle,
                ElementInputHandler::new(bounds, self.input.clone()),
                cx,
            );
        }
        let line = prepaint.line.take().expect("input text line is prepared");
        let origin = point(bounds.left() - prepaint.scroll_offset, bounds.top());
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            if enabled && let Some(selection) = prepaint.selection.take() {
                window.paint_quad(selection);
            }
            line.paint(
                origin,
                window.line_height(),
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            )
            .ok();
            if enabled
                && focus_handle.is_focused(window)
                && let Some(cursor) = prepaint.cursor.take()
            {
                window.paint_quad(cursor);
            }
        });
        self.input.update(cx, |input, _| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
            input.scroll_offset = prepaint.scroll_offset;
        });
        if !enabled {
            return;
        }

        // Selection belongs to the input where the press began, not the hovered field.
        let input = self.input.downgrade();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture {
                let _ = input.update(cx, |input, cx| input.on_mouse_move(event, window, cx));
            }
        });
        let input = self.input.downgrade();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture {
                let _ = input.update(cx, |input, cx| input.on_mouse_up(event, window, cx));
            }
        });
        let input = self.input.downgrade();
        window.on_mouse_event(move |_: &MouseExitEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture {
                let _ = input.update(cx, |input, _| input.selection_subscriptions = None);
            }
        });
    }
}

impl Render for Input {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::theme::palette(cx);
        let surface = crate::theme::interaction_surface(cx);
        let focused = self.enabled && self.focus_handle.is_focused(window);
        let scale = window.rem_size() / px(16.);
        let typography_scale = crate::theme::font_size_scale(cx);
        let accessibility = self.accessibility.clone();
        let placeholder = self.placeholder.clone();
        let content = self.content.clone();
        let enabled = self.enabled;
        let anchor = if self.selection_reversed {
            self.selected_range.end
        } else {
            self.selected_range.start
        };
        let focus = self.cursor_offset();
        div()
            .id("input")
            .role(Role::TextInput)
            .aria_label(self.name.clone())
            .aria_value(self.content.clone())
            .when_some(self.help.clone(), |view, help| {
                view.aria_description(help.clone())
                    .tooltip(crate::text_tooltip(help))
            })
            .a11y_synthetic_children(move |builder| {
                let mut accessibility = accessibility.borrow_mut();
                let run_id = builder.synthetic_node_id("text");
                accessibility.run_id = Some(run_id);
                if let Some(run) = accessibility.run.take() {
                    builder.push_child(run_id, run);
                    builder.parent_node().set_text_selection(TextSelection {
                        anchor: TextPosition {
                            node: run_id,
                            character_index: character_index_from_utf8(&content, anchor),
                        },
                        focus: TextPosition {
                            node: run_id,
                            character_index: character_index_from_utf8(&content, focus),
                        },
                    });
                }
                let node = builder.parent_node();
                node.set_placeholder(placeholder.to_string());
                if !enabled {
                    node.set_disabled();
                    node.remove_action(AccessibleAction::Focus);
                }
            })
            .when(self.enabled, |view| {
                view.on_a11y_action(AccessibleAction::Focus, {
                    let input = cx.entity().downgrade();
                    move |_, window, cx| {
                        let _ = input.update(cx, |input, cx| {
                            if input.enabled {
                                input.focus_handle.focus(window, cx);
                            }
                        });
                    }
                })
                .on_a11y_action(AccessibleAction::SetValue, {
                    let input = cx.entity().downgrade();
                    move |data, window, cx| {
                        let _ = input.update(cx, |input, cx| {
                            input.accessible_edit(data, true, window, cx)
                        });
                    }
                })
                .on_a11y_action(AccessibleAction::ReplaceSelectedText, {
                    let input = cx.entity().downgrade();
                    move |data, window, cx| {
                        let _ = input.update(cx, |input, cx| {
                            input.accessible_edit(data, false, window, cx)
                        });
                    }
                })
                .on_a11y_action(AccessibleAction::SetTextSelection, {
                    let input = cx.entity().downgrade();
                    move |data, _, cx| {
                        let _ = input.update(cx, |input, cx| input.accessible_selection(data, cx));
                    }
                })
            })
            .flex()
            .key_context("Input")
            .when(self.enabled, |view| {
                view.track_focus(&self.focus_handle(cx)).tab_index(0)
            })
            .cursor(if self.enabled {
                CursorStyle::IBeam
            } else {
                CursorStyle::Arrow
            })
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape"
                    && event.keystroke.modifiers == gpui::Modifiers::default()
                    && this.dismiss_composition(cx)
                {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .when(!self.embedded, |view| {
                view.bg(surface.fill(if self.control_surface {
                    theme.control
                } else {
                    theme.input
                }))
                .border_1()
                .border_color(if focused {
                    rgb(theme.accent)
                } else {
                    rgb(theme.border)
                })
                .rounded(px(if self.control_surface { 2. } else { 4. }) * scale)
                .when(self.control_surface && self.enabled, |view| {
                    view.hover(move |style| style.bg(surface.fill(theme.highlight)))
                })
            })
            .when(self.embedded, |view| {
                view.w_full().h_full().min_w_0().min_h_0()
            })
            .text_color(rgb(theme.text))
            .when(!self.enabled, |view| view.text_color(rgb(theme.disabled)))
            .font_size_scale(typography_scale)
            .line_height(px(INPUT_LINE_HEIGHT) * scale)
            .text_size(px(14.) * scale)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .px(px(7.) * scale)
                    .when(self.embedded, |view| {
                        view.flex().items_center().h_full().min_w_6().px_0()
                    })
                    .when(!self.embedded, |view| {
                        view.h(px(
                            INPUT_LINE_HEIGHT * typography_scale + 2. * INPUT_VERTICAL_PADDING
                        ) * scale)
                            .py(px(INPUT_VERTICAL_PADDING) * scale)
                    })
                    .pr(self.trailing_space * scale)
                    .when(self.embedded, |view| {
                        view.pr_0()
                            .when(self.trailing_text.is_some(), |view| view.pr_1())
                    })
                    .child(InputElement { input: cx.entity() }),
            )
            .when_some(self.trailing_text.clone(), |view, text| {
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .pr(px(7.) * scale)
                        .text_size(px(12.) * scale)
                        .text_color(rgb(theme.muted))
                        .whitespace_nowrap()
                        .when(self.embedded, |view| {
                            view.flex_shrink(1.).min_w_0().truncate().pr_0()
                        })
                        .child(text),
                )
            })
    }
}

impl Focusable for Input {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
#[cfg(test)]
mod tests;
