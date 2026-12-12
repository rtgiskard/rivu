use crate::{
    focus::dropdown_key,
    list::VirtualList,
    menu::POPOVER_MAX_REMS,
    row::{DROPDOWN_ROW_REMS, dropdown_row, single_line_row_height},
    surface::Popover,
    theme::palette,
};
use gpui::{prelude::*, *};
use std::cell::Cell;

/// A candidate shown by a dropdown or autocomplete popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceItem<T> {
    pub value: T,
    pub label: SharedString,
}

impl<T> ChoiceItem<T> {
    pub fn new(value: T, label: impl Into<SharedString>) -> Self {
        Self {
            value,
            label: label.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoiceMode {
    Select,
    Editable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoiceAction {
    None,
    Open,
    Navigated,
    Commit(usize),
    Dismiss,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChoiceDisposition {
    pub action: ChoiceAction,
    pub stop_propagation: bool,
    pub prevent_default: bool,
}

impl ChoiceDisposition {
    pub fn apply(self, window: &mut Window, cx: &mut App) -> ChoiceAction {
        if self.prevent_default {
            // Handle in capture, before GPUI arms its native keyboard click.
            // Preventing this event's default does not clear an already-armed click.
            window.prevent_default();
        }
        if self.stop_propagation {
            cx.stop_propagation();
        }
        self.action
    }
}

fn key_action(open: bool, mode: ChoiceMode, composing: bool, key: &str) -> ChoiceDisposition {
    let action = if open && key == "tab" {
        ChoiceAction::Dismiss
    } else if composing {
        ChoiceAction::None
    } else if !open {
        if mode == ChoiceMode::Editable && matches!(key, "up" | "down") {
            ChoiceAction::Open
        } else {
            ChoiceAction::None
        }
    } else {
        match key {
            "tab" | "escape" => ChoiceAction::Dismiss,
            "up" | "down" | "pageup" | "pagedown" => ChoiceAction::Navigated,
            "enter" | "space" if mode == ChoiceMode::Select => ChoiceAction::Commit(0),
            _ => ChoiceAction::None,
        }
    };
    let handled = action != ChoiceAction::None && key != "tab";
    ChoiceDisposition {
        action,
        stop_propagation: handled,
        prevent_default: handled && mode == ChoiceMode::Select,
    }
}

/// Candidate and scroll state only. Owners retain filtering, values and commit policy.
pub struct ChoiceState<T> {
    items: Vec<ChoiceItem<T>>,
    selected: usize,
    open: bool,
    scroll: UniformListScrollHandle,
    revision: u64,
    // The popup sets its explicit row height while rendering. It is independent
    // of candidate count, unlike the scroll handle's measured total contents.
    row_height: Cell<Option<Pixels>>,
}

impl<T> Default for ChoiceState<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            selected: 0,
            open: false,
            scroll: UniformListScrollHandle::new(),
            revision: 0,
            row_height: Cell::new(None),
        }
    }
}

impl<T> ChoiceState<T> {
    pub fn open(&mut self, items: impl IntoIterator<Item = ChoiceItem<T>>, selected: usize) {
        self.revision = self.revision.wrapping_add(1);
        self.items = items.into_iter().collect();
        self.open = !self.items.is_empty();
        self.select_index(selected);
    }

    pub fn close(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.open = false;
        self.selected = 0;
        self.items.clear();
    }
    pub fn is_open(&self) -> bool {
        self.open
    }
    pub fn selected_index(&self) -> Option<usize> {
        (!self.items.is_empty()).then_some(self.selected)
    }
    pub fn item(&self, index: usize) -> Option<&ChoiceItem<T>> {
        self.items.get(index)
    }

    fn is_current(&self, revision: u64) -> bool {
        self.revision == revision && self.is_open()
    }

    fn accepts(&self, index: usize, revision: u64) -> bool {
        self.is_current(revision) && self.item(index).is_some()
    }

    pub fn select_index(&mut self, index: usize) {
        self.selected = index.min(self.items.len().saturating_sub(1));
        self.scroll_selected();
    }

    fn move_next(&mut self) {
        let count = self.items.len();
        if count > 0 {
            self.selected = (self.selected + 1) % count;
        }
    }

    fn move_previous(&mut self) {
        let count = self.items.len();
        if count > 0 {
            self.selected = self.selected.checked_sub(1).unwrap_or(count - 1);
        }
    }

    fn scroll_selected(&self) {
        if let Some(index) = self.selected_index() {
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
    }

    pub fn key(
        &mut self,
        event: &KeyDownEvent,
        mode: ChoiceMode,
        composing: bool,
        window: &Window,
    ) -> ChoiceDisposition {
        let Some(key) = dropdown_key(event) else {
            return key_action(false, ChoiceMode::Select, false, "");
        };
        let mut disposition = key_action(self.is_open(), mode, composing, key);
        match disposition.action {
            ChoiceAction::Navigated => {
                match key {
                    "up" => self.move_previous(),
                    "down" => self.move_next(),
                    "pageup" | "pagedown" => {
                        if let Some(index) = self.selected_index() {
                            let height = self.scroll.0.borrow().base_handle.bounds().size.height;
                            let row_height =
                                self.row_height.get().map(f32::from).unwrap_or_else(|| {
                                    DROPDOWN_ROW_REMS * f32::from(window.rem_size())
                                });
                            let visible =
                                ((f32::from(height) / row_height).floor() as usize).max(1);
                            self.selected = (if key == "pagedown" {
                                index.saturating_add(visible)
                            } else {
                                index.saturating_sub(visible)
                            })
                            .min(self.items.len().saturating_sub(1));
                        }
                    }
                    _ => unreachable!(),
                }
                self.scroll_selected();
            }
            ChoiceAction::Commit(_) => {
                disposition.action = self
                    .selected_index()
                    .map_or(ChoiceAction::None, ChoiceAction::Commit);
            }
            _ => {}
        }
        disposition
    }
}

fn choice_callback<Owner: 'static, Value: 'static>(
    state: fn(&Owner) -> &ChoiceState<Value>,
    choose: fn(&mut Owner, usize, &mut Window, &mut Context<Owner>),
    index: usize,
    revision: u64,
) -> impl Fn(&mut Owner, &mut Window, &mut Context<Owner>) + Copy {
    move |owner, window, cx| {
        if state(owner).accepts(index, revision) {
            choose(owner, index, window, cx);
        }
    }
}

/// Select-only trigger binding over the owner's existing candidate state.
/// Editable text, composition, candidate creation and accepted values remain owner policy.
/// The accessor returns `Some` only while these candidates belong to this trigger.
pub struct ChoiceSelect {
    id: ElementId,
    label: SharedString,
    hint: Option<SharedString>,
    surface: crate::SurfaceStyle,
}

impl ChoiceSelect {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            hint: None,
            surface: crate::SurfaceStyle::Opaque,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn surface(mut self, surface: crate::SurfaceStyle) -> Self {
        self.surface = surface;
        self
    }

    pub fn build<Owner: 'static, Value: 'static>(
        self,
        owner: &mut Owner,
        state: impl Fn(&mut Owner) -> Option<&mut ChoiceState<Value>> + 'static,
        cx: &mut Context<Owner>,
        toggle: impl Fn(&mut Owner, &mut Window, &mut Context<Owner>) + 'static,
        choose: impl Fn(&mut Owner, usize, &mut Window, &mut Context<Owner>) + 'static,
        dismiss: impl Fn(&mut Owner, &mut Window, &mut Context<Owner>) + 'static,
    ) -> Stateful<Div> {
        let expanded = state(owner).is_some_and(|choices| choices.is_open());
        let trigger = match self.hint {
            Some(hint) => crate::dropdown_trigger_with_hint(
                palette(cx),
                self.id,
                self.label,
                expanded,
                hint,
                self.surface,
                cx,
            ),
            None => crate::dropdown_trigger(
                palette(cx),
                self.id,
                self.label,
                expanded,
                self.surface,
                cx,
            ),
        }
        .role(Role::ComboBox)
        .capture_key_down(cx.listener(move |owner, event, window, cx| {
            let Some(choices) = state(owner) else {
                return;
            };
            match choices
                .key(event, ChoiceMode::Select, false, window)
                .apply(window, cx)
            {
                ChoiceAction::Commit(index) => choose(owner, index, window, cx),
                ChoiceAction::Dismiss => dismiss(owner, window, cx),
                ChoiceAction::Navigated => cx.notify(),
                _ => {}
            }
        }));
        crate::activate_control(trigger, cx, toggle)
    }
}

/// Anchored, viewport-bounded candidate popup. Outside pointer events request dismissal;
/// the owner can reject it (for example over an editable anchor) without changing focus.
pub struct ChoicePopup {
    id: ElementId,
    scrollbar_id: ElementId,
    anchor: Bounds<Pixels>,
}

impl ChoicePopup {
    pub fn new(
        id: impl Into<ElementId>,
        scrollbar_id: impl Into<ElementId>,
        anchor: Bounds<Pixels>,
    ) -> Self {
        Self {
            id: id.into(),
            scrollbar_id: scrollbar_id.into(),
            anchor,
        }
    }

    pub fn render<Owner: 'static, Value: 'static>(
        self,
        owner: &Owner,
        state: fn(&Owner) -> &ChoiceState<Value>,
        choose: fn(&mut Owner, usize, &mut Window, &mut Context<Owner>),
        dismiss: fn(&mut Owner, &MouseDownEvent, &mut Window, &mut Context<Owner>) -> bool,
        window: &Window,
        cx: &mut Context<Owner>,
    ) -> AnyElement {
        let choices = state(owner);
        let count = choices.items.len();
        let selected = choices.selected_index();
        let revision = choices.revision;
        let row_height = single_line_row_height(window, cx);
        choices.row_height.set(Some(row_height));
        let height = (count as f32 * f32::from(row_height))
            .min(f32::from(window.rem_size()) * POPOVER_MAX_REMS)
            .min(f32::from(window.viewport_size().height) * 0.45);
        let list = VirtualList::new(
            self.id.clone(),
            count,
            &choices.scroll,
            cx.processor(move |owner, range: std::ops::Range<usize>, _window, cx| {
                let choices = state(owner);
                // The list calls this later for measurement and prepaint. Never combine
                // a popup's captured revision/geometry with replacement candidates.
                if !choices.is_current(revision) {
                    return Vec::new();
                }
                range
                    .filter_map(|index| {
                        let item = choices.item(index)?;
                        let label = item.label.clone();
                        let hint = label.clone();
                        let choose = choice_callback(state, choose, index, revision);
                        Some(
                            dropdown_row(
                                palette(cx),
                                ("choice", index),
                                selected == Some(index),
                                label,
                                row_height,
                                cx,
                            )
                            .role(Role::ListBoxOption)
                            .aria_label(hint.clone())
                            .aria_selected(selected == Some(index))
                            .aria_position_in_set(index + 1)
                            .aria_size_of_set(count)
                            .on_a11y_action(AccessibleAction::Click, {
                                let owner = cx.entity().downgrade();
                                move |_, window, cx| {
                                    let _ = owner.update(cx, |owner, cx| {
                                        choose(owner, window, cx);
                                    });
                                }
                            })
                            .on_click(
                                cx.listener(move |owner, _, window, cx| choose(owner, window, cx)),
                            ),
                        )
                    })
                    .collect()
            }),
        )
        .h_full()
        .w_full()
        .edge_fade_color(palette(cx).control)
        .scrollbar(
            self.scrollbar_id,
            crate::SurfaceStyle::Translucent(crate::theme::floating_background_opacity(cx)),
        );
        deferred(
            anchored()
                .position(self.anchor.bottom_left())
                .snap_to_window()
                .child(
                    Popover::choices(
                        cx,
                        self.id,
                        self.anchor.size.width.min(window.viewport_size().width),
                    )
                    .max_h(window.viewport_size().height)
                    .overflow_hidden()
                    .on_mouse_down_out(cx.listener(move |owner, event, window, cx| {
                        if state(owner).is_current(revision) && dismiss(owner, event, window, cx) {
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            // Retained row press state belongs to this candidate set,
                            // not to a replacement row at the same list index.
                            .id(("choice-revision", revision))
                            .h(px(height))
                            .w_full()
                            .child(list),
                    ),
                ),
        )
        .with_priority(2)
        .into_any_element()
    }
}

#[cfg(test)]
mod tests;
