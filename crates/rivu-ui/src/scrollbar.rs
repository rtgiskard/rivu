use std::rc::Rc;

use gpui::{
    App, Bounds, DispatchPhase, Element, ElementId, Entity, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    MouseExitEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollWheelEvent, Style, Subscription,
    UniformListScrollHandle, Window, div, fill, linear_color_stop, linear_gradient, point,
    prelude::*, px, relative, rgb, size,
};

const SLOT_WIDTH: f32 = 12.;
const THUMB_WIDTH: f32 = 6.;
const IDLE_THUMB_WIDTH: f32 = 2.;
const MIN_THUMB_HEIGHT: f32 = 24.;

#[derive(Clone)]
enum ScrollSource {
    List(UniformListScrollHandle),
    Area(Rc<gpui::ScrollHandle>),
    HorizontalArea(Rc<gpui::ScrollHandle>),
}

impl ScrollSource {
    fn handle(&self) -> gpui::ScrollHandle {
        match self {
            Self::List(scroll) => scroll.0.borrow().base_handle.clone(),
            Self::Area(scroll) | Self::HorizontalArea(scroll) => scroll.as_ref().clone(),
        }
    }

    fn horizontal(&self) -> bool {
        matches!(self, Self::HorizontalArea(_))
    }

    // Normalize the scrolling axis to Y for the shared thumb geometry and gestures.
    fn orient(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        if self.horizontal() {
            Bounds::new(
                point(bounds.origin.y, bounds.origin.x),
                size(bounds.size.height, bounds.size.width),
            )
        } else {
            bounds
        }
    }

    fn along(&self, value: gpui::Point<Pixels>) -> Pixels {
        if self.horizontal() { value.x } else { value.y }
    }

    fn offset(&self) -> Pixels {
        self.along(self.handle().offset())
    }

    fn same_handle(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::List(a), Self::List(b)) => Rc::ptr_eq(&a.0, &b.0),
            (Self::Area(a), Self::Area(b)) | (Self::HorizontalArea(a), Self::HorizontalArea(b)) => {
                Rc::ptr_eq(a, b)
            }
            _ => false,
        }
    }
}

/// Attach a viewport to the caller-owned stable handle and add its scrollbar.
/// The host retains scroll state and decides when its viewport is input-active.
pub fn scrollable_area(
    id: impl Into<ElementId>,
    viewport: gpui::Stateful<gpui::Div>,
    scroll: &Rc<gpui::ScrollHandle>,
    surface: crate::SurfaceStyle,
) -> impl IntoElement {
    scrollable(
        id,
        viewport
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(scroll),
        ScrollSource::Area(scroll.clone()),
        None,
        surface,
    )
}

/// Add a horizontal scrollbar beneath a content-height viewport.
pub fn horizontally_scrollable_area(
    id: impl Into<ElementId>,
    viewport: gpui::Stateful<gpui::Div>,
    scroll: &Rc<gpui::ScrollHandle>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .flex_col()
        .min_w_0()
        .flex_shrink_0()
        .child(viewport.min_w_0().overflow_x_scroll().track_scroll(scroll))
        .child(Scrollbar {
            scroll: ScrollSource::HorizontalArea(scroll.clone()),
            edge_fade: None,
        })
}

pub(super) fn scrollable_list(
    id: impl Into<ElementId>,
    child: impl IntoElement,
    scroll: &UniformListScrollHandle,
    edge_fade_color: Option<u32>,
    surface: crate::SurfaceStyle,
) -> impl IntoElement {
    scrollable(
        id,
        child,
        ScrollSource::List(scroll.clone()),
        edge_fade_color,
        surface,
    )
}

fn scrollable(
    id: impl Into<ElementId>,
    child: impl IntoElement,
    scroll: ScrollSource,
    edge_fade_color: Option<u32>,
    surface: crate::SurfaceStyle,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .size_full()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
                .overflow_hidden()
                .child(child),
        )
        // Keep this after the list: its prepaint reads this frame's list metrics,
        // including wheel offsets, deferred scroll requests and shrink clamping.
        .child(Scrollbar {
            scroll,
            edge_fade: Some((edge_fade_color, surface)),
        })
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    track: Bounds<Pixels>,
    viewport: Bounds<Pixels>,
    content_height: Pixels,
    max_offset: Pixels,
}

impl Geometry {
    fn read(track: Bounds<Pixels>, scroll: &ScrollSource) -> Self {
        let handle = scroll.handle();
        let track = scroll.orient(track);
        let viewport = scroll.orient(handle.bounds());
        let max_offset = scroll.along(handle.max_offset()).max(px(0.));
        Self {
            track,
            viewport,
            content_height: viewport.size.height + max_offset,
            max_offset,
        }
    }

    fn thumb_height(self) -> Option<Pixels> {
        if self.max_offset <= px(0.)
            || self.viewport.size.height <= px(0.)
            || self.track.size.height <= px(0.)
            || self.content_height <= px(0.)
        {
            return None;
        }
        Some(
            (self.track.size.height * (self.viewport.size.height / self.content_height)).clamp(
                px(MIN_THUMB_HEIGHT).min(self.track.size.height),
                self.track.size.height,
            ),
        )
    }

    fn thumb(self, offset: Pixels) -> Option<Bounds<Pixels>> {
        let height = self.thumb_height()?;
        let travel = self.track.size.height - height;
        let progress = (-offset).clamp(px(0.), self.max_offset) / self.max_offset;
        Some(Bounds::new(
            point(
                self.track.left() + (self.track.size.width - px(THUMB_WIDTH)) / 2.,
                self.track.top() + travel * progress,
            ),
            size(px(THUMB_WIDTH), height),
        ))
    }

    fn offset_for_pointer(self, y: Pixels, grab_offset: Pixels) -> Pixels {
        let travel = self.track.size.height - self.thumb_height().unwrap_or(px(0.));
        if travel <= px(0.) {
            return px(0.);
        }
        let progress = (y - self.track.top() - grab_offset).clamp(px(0.), travel) / travel;
        -(self.max_offset * progress)
    }
}

// Paint after the list has resolved scrolling, without a hitbox or an offscreen
// content texture. The endpoint follows the host surface's transparency.
fn paint_scroll_edges(color: gpui::Rgba, geometry: Geometry, offset: Pixels, window: &mut Window) {
    let viewport = geometry.viewport;
    let height = (window.rem_size() * 0.75).min(viewport.size.height / 4.);
    if geometry.max_offset <= px(0.) || height <= px(0.) || viewport.size.width <= px(0.) {
        return;
    }
    let scrolled = (-offset).clamp(px(0.), geometry.max_offset);
    for (distance, y, angle) in [
        (scrolled, viewport.top(), 180.),
        (
            geometry.max_offset - scrolled,
            viewport.bottom() - height,
            0.,
        ),
    ] {
        let opacity = (distance / height).clamp(0., 1.);
        if opacity > 0. {
            window.paint_quad(fill(
                Bounds::new(point(viewport.left(), y), size(viewport.size.width, height)),
                linear_gradient(
                    angle,
                    linear_color_stop(color.alpha(color.a * opacity), 0.),
                    linear_color_stop(color.alpha(0.), 1.),
                ),
            ));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Gesture {
    grab_offset: Option<Pixels>,
}

struct ScrollbarState {
    scroll: ScrollSource,
    geometry: Geometry,
    hovered: bool,
    // An owned press survives geometry invalidation so its release cannot reach
    // a row. A missing grab offset cancels movement until that release.
    gesture: Option<Gesture>,
    _activation: Subscription,
}

impl ScrollbarState {
    fn update_geometry(&mut self, geometry: Geometry) {
        if self.geometry != geometry {
            self.geometry = geometry;
            self.cancel_motion();
        }
    }

    fn cancel_motion(&mut self) {
        if let Some(gesture) = self.gesture.as_mut() {
            gesture.grab_offset = None;
        }
    }

    fn set_offset(&self, y: Pixels) -> bool {
        let handle = self.scroll.handle();
        let mut offset = handle.offset();
        let value = y.clamp(-self.geometry.max_offset, px(0.));
        if self.scroll.along(offset) == value {
            return false;
        }
        if self.scroll.horizontal() {
            offset.x = value;
        } else {
            offset.y = value;
        }
        handle.set_offset(offset);
        true
    }

    fn begin(&mut self, y: Pixels) -> bool {
        let offset = self.scroll.offset();
        let Some(thumb) = self.geometry.thumb(offset) else {
            return false;
        };
        let grab_offset = if y >= thumb.top() && y <= thumb.bottom() {
            y - thumb.top()
        } else {
            let center = thumb.size.height / 2.;
            self.set_offset(self.geometry.offset_for_pointer(y, center));
            center
        };
        self.gesture = Some(Gesture {
            grab_offset: Some(grab_offset),
        });
        true
    }

    fn move_pointer(&mut self, y: Pixels, left_pressed: bool) -> (bool, bool) {
        let Some(gesture) = self.gesture else {
            return (false, false);
        };
        let changed = if !left_pressed {
            self.gesture = None;
            true
        } else {
            gesture.grab_offset.is_some_and(|grab_offset| {
                self.set_offset(self.geometry.offset_for_pointer(y, grab_offset))
            })
        };
        (true, changed)
    }

    fn release(&mut self) -> bool {
        self.gesture.take().is_some()
    }
}

struct Scrollbar {
    scroll: ScrollSource,
    edge_fade: Option<(Option<u32>, crate::SurfaceStyle)>,
}

struct FrameState {
    state: Entity<ScrollbarState>,
    hitbox: Option<Hitbox>,
}

impl IntoElement for Scrollbar {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Scrollbar {
    type RequestLayoutState = ();
    type PrepaintState = FrameState;

    fn id(&self) -> Option<ElementId> {
        Some(
            if self.scroll.horizontal() {
                "horizontal-scrollbar"
            } else {
                "vertical-scrollbar"
            }
            .into(),
        )
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let size = if self.scroll.horizontal() {
            size(relative(1.).into(), px(SLOT_WIDTH).into())
        } else {
            size(px(SLOT_WIDTH).into(), relative(1.).into())
        };
        let style = Style {
            size,
            flex_shrink: 0.,
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> FrameState {
        let geometry = Geometry::read(bounds, &self.scroll);
        let view = window.current_view();
        let state = window.with_element_state::<Entity<ScrollbarState>, _>(
            id.expect("scrollbar has a stable element id"),
            |state, window| {
                let state = state.unwrap_or_else(|| {
                    cx.new(|cx: &mut gpui::Context<ScrollbarState>| ScrollbarState {
                        scroll: self.scroll.clone(),
                        geometry,
                        hovered: false,
                        gesture: None,
                        _activation: cx.observe_window_activation(
                            window,
                            move |state, window, cx| {
                                if !window.is_window_active() {
                                    let changed = state.gesture.is_some() || state.hovered;
                                    state.gesture = None;
                                    state.hovered = false;
                                    if changed {
                                        App::notify(cx, view);
                                    }
                                }
                            },
                        ),
                    })
                });
                state.update(cx, |retained, _| {
                    if !retained.scroll.same_handle(&self.scroll) {
                        retained.scroll = self.scroll.clone();
                        retained.cancel_motion();
                    }
                    retained.update_geometry(geometry);
                    // UniformList already clamps before laying out its rows.
                    // Retain the same invariant for empty lists as well.
                    let offset = self.scroll.offset();
                    retained.set_offset(offset);
                });
                (state.clone(), state)
            },
        );
        FrameState {
            state,
            hitbox: (!self.scroll.horizontal() || geometry.max_offset > px(0.))
                .then(|| window.insert_hitbox(bounds, HitboxBehavior::BlockMouse)),
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        frame: &mut FrameState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = crate::theme::palette(cx);
        let hovered = frame
            .hitbox
            .as_ref()
            .is_some_and(|hitbox| hitbox.is_hovered(window));
        frame.state.update(cx, |state, _| state.hovered = hovered);
        {
            let state = frame.state.read(cx);
            let offset = self.scroll.offset();
            if let Some((color, surface)) = self.edge_fade {
                paint_scroll_edges(
                    surface.fill(color.unwrap_or(theme.panel)),
                    state.geometry,
                    offset,
                    window,
                );
            }
            if let Some(mut thumb) = state.geometry.thumb(offset) {
                let expanded = state.gesture.is_some() || state.hovered;
                let width = px(if expanded {
                    THUMB_WIDTH
                } else {
                    IDLE_THUMB_WIDTH
                });
                thumb.origin.x += (thumb.size.width - width) / 2.;
                thumb.size.width = width;
                let color = if expanded {
                    rgb(theme.accent).alpha(0.85)
                } else {
                    rgb(theme.muted).alpha(0.22)
                };
                window.paint_quad(fill(self.scroll.orient(thumb), color).corner_radii(width / 2.));
            }
        }

        // The scrollbar and viewport share a rendering view. Invalidate that view so
        // changed offsets also lay out the rows, without refreshing unrelated panels.
        let view = window.current_view();
        let state = frame.state.clone();
        let hitbox = frame.hitbox.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture
                && hitbox
                    .as_ref()
                    .is_some_and(|hitbox| hitbox.is_hovered(window))
            {
                if event.button == MouseButton::Left
                    && state.update(cx, |state, _| {
                        state.begin(state.scroll.along(event.position))
                    })
                {
                    App::notify(cx, view);
                }
                window.prevent_default();
                cx.stop_propagation();
            }
        });

        let state = frame.state.clone();
        let hitbox = frame.hitbox.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture {
                return;
            }
            let (changed, owned) = state.update(cx, |state, _| {
                let hovered = hitbox
                    .as_ref()
                    .is_some_and(|hitbox| hitbox.is_hovered(window));
                let hover_changed = hovered != state.hovered;
                state.hovered = hovered;
                let (owned, changed) =
                    state.move_pointer(state.scroll.along(event.position), event.dragging());
                (hover_changed || changed, owned)
            });
            if changed {
                App::notify(cx, view);
            }
            if owned {
                cx.stop_propagation();
            }
        });

        let state = frame.state.clone();
        let hitbox = frame.hitbox.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture {
                let owned = event.button == MouseButton::Left
                    && state.update(cx, |state, _| state.release());
                if owned {
                    App::notify(cx, view);
                }
                if owned
                    || hitbox
                        .as_ref()
                        .is_some_and(|hitbox| hitbox.is_hovered(window))
                {
                    cx.stop_propagation();
                }
            }
        });

        let state = frame.state.clone();
        window.on_mouse_event(move |_: &MouseExitEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture {
                let changed = state.update(cx, |state, _| {
                    let owned = state.gesture.take().is_some();
                    let changed = state.hovered || owned;
                    state.hovered = false;
                    changed
                });
                if changed {
                    App::notify(cx, view);
                }
            }
        });

        let state = frame.state.clone();
        let hitbox = frame.hitbox.clone();
        window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble
                && hitbox
                    .as_ref()
                    .is_some_and(|hitbox| hitbox.should_handle_scroll(window))
            {
                let state = state.read(cx);
                let delta = event.delta.pixel_delta(window.line_height());
                let delta = if state.scroll.horizontal() && delta.x != px(0.) {
                    delta.x
                } else {
                    delta.y
                };
                let offset = state.scroll.offset();
                if state.set_offset(offset + delta) {
                    App::notify(cx, view);
                }
                cx.stop_propagation();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(viewport: f32, content: f32) -> Geometry {
        Geometry {
            track: Bounds::new(point(px(100.), px(10.)), size(px(SLOT_WIDTH), px(viewport))),
            viewport: Bounds::new(point(px(0.), px(10.)), size(px(100.), px(viewport))),
            content_height: px(content),
            max_offset: px((content - viewport).max(0.)),
        }
    }

    fn state(geometry: Geometry) -> ScrollbarState {
        ScrollbarState {
            scroll: ScrollSource::List(UniformListScrollHandle::new()),
            geometry,
            hovered: false,
            gesture: None,
            _activation: Subscription::new(|| {}),
        }
    }

    #[test]
    fn thumb_is_proportional_bounded_and_hidden_without_overflow() {
        assert!(geometry(100., 100.).thumb(px(0.)).is_none());
        assert!(geometry(100., 0.).thumb(px(0.)).is_none());
        assert!(geometry(0., 100.).thumb(px(0.)).is_none());
        assert_eq!(geometry(100., 200.).thumb_height(), Some(px(50.)));
        assert_eq!(geometry(10., 100.).thumb_height(), Some(px(10.)));
    }

    #[test]
    fn thumb_and_pointer_mapping_clamp_at_both_ends() {
        let metrics = geometry(100., 1_000.);
        let top = metrics.thumb(px(50.)).unwrap();
        let bottom = metrics.thumb(px(-2_000.)).unwrap();
        assert_eq!(top.top(), metrics.track.top());
        assert_eq!(bottom.bottom(), metrics.track.bottom());
        assert_eq!(metrics.offset_for_pointer(px(-100.), px(12.)), px(0.));
        assert_eq!(metrics.offset_for_pointer(px(500.), px(12.)), px(-900.));
        assert_eq!(metrics.offset_for_pointer(px(60.), px(12.)), px(-450.));
        assert_eq!(
            geometry(10., 100.).offset_for_pointer(px(30.), px(5.)),
            px(0.)
        );
    }

    #[test]
    fn track_jump_and_drag_preserve_grab_offset_and_capture_release() {
        let mut state = state(geometry(100., 1_000.));
        state.begin(px(60.));
        assert_eq!(state.scroll.handle().offset().y, px(-450.));
        assert_eq!(state.move_pointer(px(500.), true), (true, true));
        assert_eq!(state.scroll.handle().offset().y, px(-900.));
        assert_eq!(state.move_pointer(px(-100.), true), (true, true));
        assert_eq!(state.scroll.handle().offset().y, px(0.));
        assert!(state.release());
        assert_eq!(state.move_pointer(px(60.), true), (false, false));
        state.begin(px(15.));
        assert_eq!(state.gesture.unwrap().grab_offset, Some(px(5.)));
        assert_eq!(state.move_pointer(px(53.), true), (true, true));
        assert_eq!(state.move_pointer(px(53.), true), (true, false));
        assert_eq!(state.scroll.handle().offset().y, px(-450.));
    }

    #[test]
    fn geometry_changes_cancel_motion_but_still_consume_release() {
        let mut state = state(geometry(100., 1_000.));
        state.begin(px(15.));
        state.update_geometry(geometry(80., 1_000.));
        assert_eq!(state.gesture.unwrap().grab_offset, None);
        assert_eq!(state.move_pointer(px(60.), true), (true, false));
        assert_eq!(state.scroll.handle().offset().y, px(0.));
        assert!(state.release());

        state.begin(px(15.));
        state.update_geometry(geometry(80., 20.));
        state.set_offset(px(-900.));
        assert_eq!(state.scroll.handle().offset().y, px(0.));
        assert!(state.release());
        state.begin(px(15.));
        assert!(state.gesture.is_none());
    }

    struct ScrollFixture {
        scroll: UniformListScrollHandle,
    }

    impl gpui::Render for ScrollFixture {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            div().w(px(200.)).h(px(200.)).child(
                crate::VirtualList::new("rows", 100, &self.scroll, |range, _, _| {
                    range
                        .map(|index| div().id(index).h(px(20.)))
                        .collect::<Vec<_>>()
                })
                .size_full()
                .scrollbar("scroll", crate::SurfaceStyle::Opaque),
            )
        }
    }

    #[test]
    fn scrollbar_cancels_drag_on_window_exit_and_deactivation() {
        use gpui::{InputEvent, TestAppContext};

        for deactivate in [false, true] {
            let mut cx = TestAppContext::single();
            cx.update(crate::theme::init_test);
            let scroll = UniformListScrollHandle::new();
            let window = cx.add_window({
                let scroll = scroll.clone();
                move |_, _| ScrollFixture { scroll }
            });
            let other = cx.add_window(|_, _| ScrollFixture {
                scroll: UniformListScrollHandle::new(),
            });
            let handle = window.into();
            cx.update_window(handle, |_, window, cx| {
                window.activate_window();
                window.draw(cx).clear(cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(handle, |_, window, cx| {
                window.simulate_mouse_move(point(px(194.), px(10.)), cx);
                window.dispatch_event(
                    crate::test_events::down(MouseButton::Left, point(px(194.), px(10.)))
                        .to_platform_input(),
                    cx,
                );
                window.dispatch_event(
                    MouseMoveEvent {
                        position: point(px(194.), px(50.)),
                        pressed_button: Some(MouseButton::Left),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();
            let offset = scroll.0.borrow().base_handle.offset();
            assert!(offset.y < px(0.), "the initial drag must scroll");
            if deactivate {
                cx.update_window(other.into(), |_, window, _| window.activate_window())
                    .unwrap();
                cx.run_until_parked();
                // Reactivate without painting an inactive frame: cancellation is event-driven.
                cx.update_window(handle, |_, window, _| window.activate_window())
                    .unwrap();
                cx.run_until_parked();
            } else {
                cx.update_window(handle, |_, window, cx| {
                    window.dispatch_event(
                        gpui::MouseExitEvent {
                            position: point(px(400.), px(50.)),
                            pressed_button: Some(MouseButton::Left),
                            ..Default::default()
                        }
                        .to_platform_input(),
                        cx,
                    );
                })
                .unwrap();
            }
            cx.update_window(handle, |_, window, cx| {
                window.dispatch_event(
                    MouseMoveEvent {
                        position: point(px(100.), px(150.)),
                        pressed_button: Some(MouseButton::Left),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();
            assert_eq!(
                scroll.0.borrow().base_handle.offset(),
                offset,
                "cancelled drag revived: deactivate={deactivate}"
            );
            cx.update_window(handle, |_, window, cx| {
                window.dispatch_event(
                    crate::test_events::up(MouseButton::Left, point(px(100.), px(150.)))
                        .to_platform_input(),
                    cx,
                );
                window.simulate_mouse_move(point(px(194.), px(50.)), cx);
                window.dispatch_event(
                    crate::test_events::down(MouseButton::Left, point(px(194.), px(50.)))
                        .to_platform_input(),
                    cx,
                );
                window.dispatch_event(
                    MouseMoveEvent {
                        position: point(px(194.), px(80.)),
                        pressed_button: Some(MouseButton::Left),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();
            assert!(
                scroll.0.borrow().base_handle.offset().y < offset.y,
                "a new drag must still scroll"
            );
        }
    }
}
