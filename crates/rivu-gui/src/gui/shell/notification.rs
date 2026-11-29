use super::*;
use rivu_ui::{IconButton, IconButtonDensity, IconButtonStyle, row};

impl WindowView {
    pub(super) fn footer_notification(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let error = self
            .error
            .as_ref()
            .filter(|error| {
                !self.shell.is_open(Surface::Layouts)
                    || self.workspace.save_error.as_ref() != Some(*error)
            })
            .or(self.state.system.last_error.as_ref());
        let is_error = error.is_some();
        let message: SharedString = match error {
            Some(error) => error.clone().into(),
            None if self.state.system.scanning
                && self.state.system.scan_owner
                    != Some(rivu_protocol::model::MediaTaskOwner::Library) =>
            {
                self.state.system.scan_message.clone().into()
            }
            None => return None,
        };
        let theme = rivu_ui::theme::palette(cx);
        let hover_fill = appearance::material::surface(cx)
            .fill(theme.text)
            .opacity(0.08);
        let copied_message = message.clone();
        let display_message = if message.contains(['\r', '\n']) {
            message.replace(['\r', '\n'], " ").into()
        } else {
            message
        };
        let mut buttons = row().h_full().flex_shrink_0().gap_0().ml_4().child(
            IconButton::new(
                if is_error {
                    "copy-error"
                } else {
                    "copy-scan-message"
                },
                "",
                self.tr("shell-copy-message"),
            )
            .surface(if is_error {
                rivu_ui::SurfaceStyle::Opaque
            } else {
                appearance::material::surface(cx)
            })
            .build_with(
                IconButtonStyle::Quiet,
                IconButtonDensity::Compact,
                cx,
                move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copied_message.to_string()));
                },
                |control| {
                    control
                        .h_full()
                        .min_h_0()
                        .py_0()
                        .group_hover("control", move |style| style.bg(hover_fill))
                },
            ),
        );
        if is_error {
            buttons = buttons.child(
                IconButton::new("dismiss-error", "", self.tr("shell-dismiss-message")).build_with(
                    IconButtonStyle::Quiet,
                    IconButtonDensity::Compact,
                    cx,
                    |this, _, cx| {
                        this.error = None;
                        this.send(Command::DismissError, cx);
                    },
                    |control| {
                        control
                            .h_full()
                            .min_h_0()
                            .py_0()
                            .group_hover("control", move |style| style.bg(hover_fill))
                    },
                ),
            );
        }
        Some(
            row()
                .flex_initial()
                .min_w_0()
                .h_full()
                .px_1()
                .gap_0()
                .text_xs()
                .text_color(rgb(theme.text))
                .when(is_error, |notification| {
                    notification.bg(rgb(theme.error_bg)
                        .alpha(crate::gui::appearance::material::plot_background_alpha(cx)))
                })
                .child(
                    div()
                        .id("footer-notification-text")
                        .flex_initial()
                        .min_w_0()
                        .truncate()
                        .child(rivu_ui::truncated_label(
                            "footer-notification-label",
                            display_message,
                        )),
                )
                .child(buttons)
                .into_any_element(),
        )
    }
}
