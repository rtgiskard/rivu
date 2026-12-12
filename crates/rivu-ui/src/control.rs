use crate::overlay::{text_tooltip, truncated_label};
use gpui::{
    Context, Div, ElementId, Role, SharedString, Stateful, Toggled, Window, div, prelude::*, rgb,
};

/// Background material for controls hosted on solid or textured surfaces.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum SurfaceStyle {
    #[default]
    Opaque,
    Translucent(f32),
}

impl SurfaceStyle {
    pub const fn is_translucent(self) -> bool {
        matches!(self, Self::Translucent(_))
    }

    /// Textured interaction backgrounds scale their opaque baseline by the supplied strength.
    pub fn fill(self, color: u32) -> gpui::Rgba {
        rgb(color).alpha(self.background_multiplier())
    }

    fn background_multiplier(self) -> f32 {
        match self {
            Self::Opaque => 1.,
            Self::Translucent(strength) => strength,
        }
    }

    /// Borders keep their existing subdued material treatment, independently of fills.
    fn border(self, color: u32) -> gpui::Rgba {
        rgb(color).alpha(if self.is_translucent() { 0.3 } else { 1. })
    }
}

/// Keep keyboard, pointer, and GPUI's accessible Click on the same action path.
pub fn activate_control<T: 'static>(
    control: Stateful<Div>,
    cx: &mut Context<T>,
    action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    control.on_click(cx.listener(move |this, _, window, cx| {
        action(this, window, cx);
        cx.stop_propagation();
    }))
}

/// Selected appearance only; callers supply role-specific selected/toggled semantics.
pub fn active_control(
    theme: &'static rivu_format::palette::Palette,
    control: Stateful<Div>,
    active: bool,
    surface: SurfaceStyle,
) -> Stateful<Div> {
    control.when(active, |view| {
        view.bg(surface.fill(theme.selected))
            .text_color(rgb(theme.accent))
            .group_hover("control", move |style| {
                style.bg(surface.fill(theme.selected_hover))
            })
    })
}

/// Shared geometry and interaction surface for buttons and select triggers.
/// Variants replace the shared group's hover material; focus retains its own border.
fn control_surface(
    theme: &'static rivu_format::palette::Palette,
    id: impl Into<ElementId>,
    surface: SurfaceStyle,
) -> Stateful<Div> {
    control_base(theme, id, surface).group_hover("control", move |style| {
        style.bg(surface.fill(theme.highlight))
    })
}

fn control_base(
    theme: &'static rivu_format::palette::Palette,
    id: impl Into<ElementId>,
    surface: SurfaceStyle,
) -> Stateful<Div> {
    div()
        .id(id)
        .group("control")
        .tab_index(0)
        .focus_visible(|style| style.border_color(rgb(theme.accent)))
        .flex()
        .items_center()
        .min_w_0()
        .px_2()
        .py_1()
        .rounded_sm()
        .min_h_8()
        .text_sm()
        .text_color(rgb(theme.text))
        .cursor_pointer()
        .bg(surface.fill(theme.control))
        .border_1()
        .border_color(surface.border(theme.border))
}

/// Reusable visual button primitive. It has no application-specific behavior.
pub fn button_style(
    theme: &'static rivu_format::palette::Palette,
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    surface: SurfaceStyle,
) -> Stateful<Div> {
    let label = label.into();
    text_button_surface(theme, id, label, None, surface)
}

fn text_button_surface(
    theme: &'static rivu_format::palette::Palette,
    id: impl Into<ElementId>,
    label: SharedString,
    hint: Option<SharedString>,
    surface: SurfaceStyle,
) -> Stateful<Div> {
    let complete_label = hint.is_none();
    control_surface(theme, id, surface)
        .role(Role::Button)
        .aria_label(label.clone())
        .justify_center()
        .max_w_full()
        .when_some(hint.filter(|hint| !hint.is_empty()), |control, hint| {
            control.tooltip(text_tooltip(hint))
        })
        .child(div().min_w_0().truncate().child(if complete_label {
            truncated_label("label", label).into_any_element()
        } else {
            label.into_any_element()
        }))
}

/// Text button with shared application event handling.
pub fn button<T: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &mut Context<T>,
    action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    button_on_surface(id, label, SurfaceStyle::Opaque, cx, action)
}

/// Text button hosted on an explicitly chosen background material.
pub fn button_on_surface<T: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    surface: SurfaceStyle,
    cx: &mut Context<T>,
    action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    let theme = crate::theme::palette(cx);
    activate_control(button_style(theme, id, label, surface), cx, action)
}

/// Text button on an explicit surface, with distinct accessible label and tooltip.
pub fn button_with_hint<T: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    hint: impl Into<SharedString>,
    surface: SurfaceStyle,
    cx: &mut Context<T>,
    action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    let theme = crate::theme::palette(cx);
    activate_control(
        text_button_surface(theme, id, label.into(), Some(hint.into()), surface),
        cx,
        action,
    )
}

/// Sortable list header control with shared active-direction styling.
pub fn sortable_header<T: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    descending: bool,
    width: Option<gpui::Pixels>,
    cx: &mut Context<T>,
    action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    let theme = crate::theme::palette(cx);
    let surface = crate::theme::interaction_surface(cx);
    let label = label.into();
    let mut control = div()
        .id(id)
        .role(Role::ColumnHeader)
        .aria_label(label.clone())
        .a11y_synthetic_children(move |builder| {
            if active {
                builder.parent_node().set_sort_direction(if descending {
                    gpui::accesskit::SortDirection::Descending
                } else {
                    gpui::accesskit::SortDirection::Ascending
                });
            }
        })
        .tab_index(0)
        .focus(|style| style.border_color(rgb(theme.accent)))
        .flex()
        .items_center()
        .gap_1()
        .h_full()
        .min_w_0()
        .overflow_hidden()
        .border_1()
        .border_color(gpui::transparent_black())
        .text_xs()
        .text_color(rgb(if active { theme.accent } else { theme.muted }))
        .cursor_pointer()
        .hover(move |style| {
            style
                .bg(surface.fill(theme.highlight))
                .text_color(rgb(theme.text))
        })
        .on_click(cx.listener(move |this, _, window, cx| {
            action(this, window, cx);
            cx.stop_propagation();
        }))
        .child(div().min_w_0().truncate().child(label))
        .when(active, |control| {
            control.child(
                div()
                    .flex_shrink_0()
                    .font_family(crate::theme::icon_family(cx))
                    .font_size_scale(1.)
                    .child(if descending { "󰁅" } else { "󰁝" }),
            )
        });
    if let Some(width) = width {
        control = control.w(width).flex_shrink_0();
    } else {
        control = control.flex_1().min_w_0();
    }
    control
}

/// Natural icon-button height, including scaled glyph, padding and border.
pub fn icon_button_height(window: &Window, cx: &gpui::App) -> gpui::Pixels {
    let rem = window.rem_size();
    (rem * 2.).max((rem * crate::theme::font_size_scale(cx)).round() + rem + gpui::px(2.))
}

fn icon_button_surface(
    theme: &'static rivu_format::palette::Palette,
    id: impl Into<ElementId>,
    icon: impl Into<SharedString>,
    hint: impl Into<SharedString>,
    cx: &gpui::App,
    surface: SurfaceStyle,
) -> Stateful<Div> {
    let hint = hint.into();
    let font_scale = crate::theme::font_size_scale(cx);
    let glyph = self::icon(icon, cx)
        .font_size_scale(font_scale)
        .size(gpui::rems(font_scale))
        .flex()
        .items_center()
        .justify_center();
    control_base(theme, id, surface)
        .role(Role::Button)
        .aria_label(hint.clone())
        .child(glyph)
        .w_auto()
        .h_auto()
        .min_w_8()
        .min_h_8()
        .text_size(gpui::rems(1.))
        .line_height(gpui::relative(1.))
        .p_2()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .tooltip(text_tooltip(hint))
}

/// Material shared by every icon button in a group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconButtonStyle {
    Surface,
    Quiet,
    Bare,
    /// The enclosing row action surface owns all background states.
    RowAction,
}

/// Natural icon-button padding and minimum hit area, independent of glyph size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconButtonDensity {
    Regular,
    Compact,
}

#[derive(Clone, Copy)]
enum IconButtonSemantics {
    Action,
    Toggled(bool),
    Switch(bool),
}

/// A controlled icon action. Its owner supplies all business state and callbacks.
pub struct IconButton {
    id: ElementId,
    icon: SharedString,
    hint: SharedString,
    enabled: bool,
    selected: bool,
    selected_fill: bool,
    semantics: IconButtonSemantics,
    surface: SurfaceStyle,
}

impl IconButton {
    pub fn new(
        id: impl Into<ElementId>,
        icon: impl Into<SharedString>,
        hint: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            icon: icon.into(),
            hint: hint.into(),
            enabled: true,
            selected: false,
            selected_fill: true,
            semantics: IconButtonSemantics::Action,
            surface: SurfaceStyle::Opaque,
        }
    }

    pub fn surface(mut self, surface: SurfaceStyle) -> Self {
        self.surface = surface;
        self
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Appearance only; does not imply selected or toggled accessibility semantics.
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// Keep selected accent glyphs without selected background material when false.
    pub fn selected_fill(mut self, selected_fill: bool) -> Self {
        self.selected_fill = selected_fill;
        self
    }

    /// A toggle button, such as Favorite; remains a Button, not a Switch.
    pub fn toggled(mut self, toggled: bool) -> Self {
        self.semantics = IconButtonSemantics::Toggled(toggled);
        self.selected = toggled;
        self
    }

    /// A boolean setting with Switch semantics and matching selected appearance.
    pub fn switch(mut self, on: bool) -> Self {
        self.semantics = IconButtonSemantics::Switch(on);
        self.selected = on;
        self
    }

    /// Build a standalone item with the same styling and behavior as a group item.
    pub fn build<T: 'static>(
        self,
        style: IconButtonStyle,
        density: IconButtonDensity,
        cx: &mut Context<T>,
        action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Stateful<Div> {
        self.build_with(style, density, cx, action, |control| control)
    }

    /// Customize geometry, focus tracking or emphasis before disabled barriers apply.
    pub fn build_with<T: 'static>(
        self,
        style: IconButtonStyle,
        density: IconButtonDensity,
        cx: &mut Context<T>,
        action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
        customize: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
    ) -> Stateful<Div> {
        let theme = crate::theme::palette(cx);
        let mut control =
            icon_button_surface(theme, self.id, self.icon, self.hint, cx, self.surface);
        let selected_fill =
            self.selected && self.selected_fill && style != IconButtonStyle::RowAction;
        if density == IconButtonDensity::Compact {
            control = control.px_1().py_2().min_w_6().min_h_8();
        }
        if style != IconButtonStyle::Surface {
            control = control
                .border_color(gpui::transparent_black())
                .bg(rgb(theme.panel).alpha(0.0))
                .text_color(rgb(theme.secondary));
        }
        if style == IconButtonStyle::RowAction {
            control = control.h_full().min_h_0().py_0();
        }
        if let IconButtonSemantics::Toggled(on) | IconButtonSemantics::Switch(on) = self.semantics {
            control = control.aria_toggled(if on { Toggled::True } else { Toggled::False });
            if matches!(self.semantics, IconButtonSemantics::Switch(_)) {
                control = control.role(Role::Switch);
            }
        }
        if selected_fill {
            control = control.bg(self.surface.fill(theme.selected));
        }
        if self.selected {
            control = control.text_color(rgb(theme.accent));
        }
        if self.enabled {
            let surface = self.surface;
            control = control.group_hover("control", move |hover| {
                if selected_fill {
                    hover.bg(surface.fill(theme.selected_hover))
                } else if matches!(style, IconButtonStyle::Bare | IconButtonStyle::RowAction) {
                    hover
                        .bg(gpui::transparent_black())
                        .text_color(rgb(theme.accent))
                } else {
                    hover.bg(surface.fill(theme.highlight))
                }
            });
            control = activate_control(control, cx, action);
        }
        let control = customize(control);
        if self.enabled {
            control
        } else {
            let background = if selected_fill {
                self.surface.fill(theme.selected)
            } else if style == IconButtonStyle::Surface {
                self.surface.fill(theme.control)
            } else {
                gpui::transparent_black().into()
            };
            let border = if style == IconButtonStyle::Surface {
                self.surface.border(theme.structure_border).into()
            } else {
                gpui::transparent_black()
            };
            disable_control_interaction(
                control
                    .text_color(rgb(theme.disabled))
                    .border_color(border)
                    .focus_visible(move |style| style.border_color(border))
                    .bg(background)
                    .group_hover("control", move |style| {
                        style.bg(background).text_color(rgb(theme.disabled))
                    }),
            )
        }
    }
}

/// A layout of centrally constructed icon controls, without business state or
/// positioning/visibility policy. Convert to a Div before applying a hover shell.
pub struct IconButtonGroup {
    surface: Div,
    style: IconButtonStyle,
    density: IconButtonDensity,
    material: SurfaceStyle,
}

impl IconButtonGroup {
    pub fn new(style: IconButtonStyle, density: IconButtonDensity) -> Self {
        Self {
            surface: div()
                .flex()
                .items_center()
                .min_w_0()
                .gap_0()
                .flex_shrink_0()
                .when(style == IconButtonStyle::RowAction, |group| group.h_full())
                .when(density == IconButtonDensity::Regular, |group| group.gap_1()),
            style,
            density,
            material: SurfaceStyle::Opaque,
        }
    }

    pub fn surface(mut self, surface: SurfaceStyle) -> Self {
        self.material = surface;
        self
    }

    /// Wrap within the parent's width without shrinking individual hit areas.
    pub fn wrap(mut self) -> Self {
        self.surface = self.surface.flex_wrap().max_w_full().flex_shrink(1.);
        self
    }

    pub fn button<T: 'static>(
        self,
        item: IconButton,
        cx: &mut Context<T>,
        action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Self {
        self.button_with(item, cx, action, |control| control)
    }

    /// Preserve item-specific event handlers or primary/secondary emphasis while
    /// sharing construction. Disabled interaction barriers are applied afterward.
    pub fn button_with<T: 'static>(
        mut self,
        item: IconButton,
        cx: &mut Context<T>,
        action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
        customize: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
    ) -> Self {
        self.surface = self.surface.child(item.surface(self.material).build_with(
            self.style,
            self.density,
            cx,
            action,
            customize,
        ));
        self
    }

    pub fn into_div(self) -> Div {
        self.surface
    }
}

/// Unavailable actions retain owner guards and suppress all native activation paths.
pub fn disabled_control(
    theme: &'static rivu_format::palette::Palette,
    control: Stateful<Div>,
    disabled: bool,
) -> Stateful<Div> {
    control.when(disabled, |mut view| {
        // Disabling changes the border tone, not the host surface's opacity.
        let border_alpha = view.style().border_color.map_or(1., |color| color.a);
        disable_control_interaction(
            view.text_color(rgb(theme.disabled))
                .border_color(rgb(theme.structure_border).alpha(border_alpha))
                .group_hover("control", |style| style),
        )
    })
}

// GPUI dispatches native mouse clicks in Bubble without checking prevent_default.
// Keep the capture barrier even after a press began while enabled. Window-owned
// gestures must observe release in ancestor Capture and finalize after child handlers.
fn disable_control_interaction(control: Stateful<Div>) -> Stateful<Div> {
    control
        .cursor_default()
        .tab_stop(false)
        .a11y_synthetic_children(|builder| {
            let node = builder.parent_node();
            node.set_disabled();
            node.remove_action(gpui::AccessibleAction::Click);
            node.remove_action(gpui::AccessibleAction::Focus);
        })
        .capture_key_down(|event, window, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                window.prevent_default();
                cx.stop_propagation();
            }
        })
        .capture_key_up(|event, window, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                window.prevent_default();
                cx.stop_propagation();
            }
        })
        .capture_any_mouse_down(|_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .capture_any_mouse_up(|_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
}

/// Destructive text remains visible on hover; keep the shared focus treatment.
pub fn danger_control(
    theme: &'static rivu_format::palette::Palette,
    control: Stateful<Div>,
) -> Stateful<Div> {
    control
        .text_color(rgb(theme.error))
        .border_color(rgb(theme.error))
}

/// Shared trigger for settings and other anchored dropdowns.
pub fn dropdown_trigger(
    theme: &'static rivu_format::palette::Palette,
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    expanded: bool,
    surface: SurfaceStyle,
    cx: &gpui::App,
) -> Stateful<Div> {
    dropdown_trigger_surface(theme, id, label.into(), expanded, None, surface, cx)
}

/// Explicit trigger information is exposed as an accessible description and takes
/// priority over truncated-label completion on hover.
pub fn dropdown_trigger_with_hint(
    theme: &'static rivu_format::palette::Palette,
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    expanded: bool,
    hint: impl Into<SharedString>,
    surface: SurfaceStyle,
    cx: &gpui::App,
) -> Stateful<Div> {
    dropdown_trigger_surface(
        theme,
        id,
        label.into(),
        expanded,
        Some(hint.into()),
        surface,
        cx,
    )
}

fn dropdown_trigger_surface(
    theme: &'static rivu_format::palette::Palette,
    id: impl Into<ElementId>,
    label: SharedString,
    expanded: bool,
    hint: Option<SharedString>,
    surface: SurfaceStyle,
    cx: &gpui::App,
) -> Stateful<Div> {
    let complete_label = hint.is_none();
    control_surface(theme, id, surface)
        .role(Role::Button)
        .aria_label(label.clone())
        .aria_value(label.clone())
        .aria_expanded(expanded)
        .w_full()
        .gap_2()
        .when_some(hint.filter(|hint| !hint.is_empty()), |control, hint| {
            control
                .aria_description(hint.clone())
                .tooltip(text_tooltip(hint))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(if complete_label {
                    truncated_label("label", label).into_any_element()
                } else {
                    label.into_any_element()
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_color(rgb(theme.muted))
                .font_family(crate::theme::icon_family(cx))
                .font_size_scale(1.)
                .text_size(gpui::rems(0.875))
                .child("󰅀"),
        )
}

/// Decorative Nerd Font glyph; the owning control supplies its accessible name.
/// Size is inherited so callers can use the normal GPUI text-size builders.
pub fn icon(glyph: impl Into<SharedString>, cx: &gpui::App) -> Div {
    div()
        .font_family(crate::theme::icon_family(cx))
        .font_size_scale(1.)
        .flex_shrink_0()
        .child(glyph.into())
}

/// Controlled labeled checkbox. The owner commits the requested next value.
/// Its hit area uses normal control sizing; disabled controls never request changes.
/// The owner notifies after accepting a change, like every controlled button.
pub fn checkbox<T: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    checked: bool,
    enabled: bool,
    surface: SurfaceStyle,
    cx: &mut Context<T>,
    on_change: impl Fn(&mut T, bool, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    let theme = crate::theme::palette(cx);
    let label = label.into();
    let control = control_surface(theme, id, surface)
        .role(Role::CheckBox)
        .aria_label(label.clone())
        .aria_toggled(if checked {
            Toggled::True
        } else {
            Toggled::False
        })
        .gap_2()
        .child(icon(if checked { "󰄲" } else { "󰄱" }, cx))
        .child(label);
    let control = activate_control(control, cx, move |this, _, cx| {
        if enabled {
            on_change(this, !checked, cx);
        }
    });
    disabled_control(theme, control, !enabled)
}

#[cfg(test)]
mod tests;
