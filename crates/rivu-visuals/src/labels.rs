//! Host-localized strings, named `{placeholder}` templates, and shared text painting.
use gpui::{
    App, Bounds, Pixels, Point, SharedString, TextAlign, Window, fill, point, px, rgb, size,
};

#[derive(Clone, Debug, Default)]
pub struct VisualLabels {
    pub density_title: SharedString,
    pub spatial_title: SharedString,
    pub mid: SharedString,
    pub side: SharedString,
    pub oscilloscope_scale: SharedString,
    pub no_spectrum: SharedString,
    pub no_spectrogram: SharedString,
    pub visual_error: SharedString,
    pub waveform_error: SharedString,
    pub density_range: SharedString,
    pub power_range: SharedString,
    pub stereo_readout: SharedString,
}

impl VisualLabels {
    pub fn visual_error(&self, error: &str) -> String {
        self.visual_error.replace("{error}", error)
    }

    pub fn waveform_error(&self, error: &str) -> String {
        self.waveform_error.replace("{error}", error)
    }

    pub fn range(&self, density: bool, range: f32) -> String {
        let template = if density {
            &self.density_range
        } else {
            &self.power_range
        };
        template.replace("{range}", &format!("{range:.0}"))
    }

    pub fn stereo_readout(&self, correlation: &str, balance: &str, side: &str) -> String {
        self.stereo_readout
            .replace("{correlation}", correlation)
            .replace("{balance}", balance)
            .replace("{side}", side)
    }
}

pub(super) fn paint_guide_label(
    text: &'static str,
    anchor: Point<Pixels>,
    alignment: f32,
    bounds: Bounds<Pixels>,
    background: u32,
    window: &mut Window,
    cx: &mut App,
) {
    let mut style = window.text_style();
    style.color = rgb(0xb1bbc5).alpha(0.72).into();
    let run = style.to_run(text.len());
    let line = window
        .text_system()
        .shape_line(text.into(), px(10.), &[run], None);
    let x = (anchor.x - line.width() * alignment).clamp(
        bounds.left() + px(5.),
        (bounds.right() - line.width() - px(5.)).max(bounds.left() + px(5.)),
    );
    let origin = point(x, anchor.y);
    let backplate = Bounds::new(
        point(origin.x - px(2.), origin.y),
        size(line.width() + px(4.), px(14.)),
    );
    if backplate.left() < bounds.left()
        || backplate.right() > bounds.right()
        || backplate.top() < bounds.top()
        || backplate.bottom() > bounds.bottom()
    {
        return;
    }
    window.paint_quad(fill(backplate, rgb(background).alpha(0.48)));
    if let Err(error) = line.paint(origin, px(14.), TextAlign::Left, None, window, cx) {
        eprintln!("rivu visualization label: {error}");
    }
}

pub(super) fn paint_label(
    text: SharedString,
    origin: Point<Pixels>,
    color: u32,
    window: &mut Window,
    cx: &mut App,
) {
    let mut style = window.text_style();
    style.color = rgb(color).into();
    let run = style.to_run(text.len());
    let line = window
        .text_system()
        .shape_line(text, px(10.0), &[run], None);
    if let Err(error) = line.paint(origin, px(14.0), TextAlign::Left, None, window, cx) {
        eprintln!("rivu visualization label: {error}");
    }
}

pub(super) fn paint_aligned_label(
    text: SharedString,
    anchor: Point<Pixels>,
    alignment: f32,
    window: &mut Window,
    cx: &mut App,
) {
    let mut style = window.text_style();
    style.color = rgb(0xb1bbc5).into();
    let run = style.to_run(text.len());
    let line = window
        .text_system()
        .shape_line(text, px(10.0), &[run], None);
    let origin = point(anchor.x - line.width() * alignment, anchor.y);
    if let Err(error) = line.paint(origin, px(14.0), TextAlign::Left, None, window, cx) {
        eprintln!("rivu visualization label: {error}");
    }
}
