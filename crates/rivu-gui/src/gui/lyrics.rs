//! Local, window-scoped lyrics, with no dependency on the playback worker.
use super::{appearance::material, feature::FeatureContext, playback::seekable_duration};
use crate::projection::GuiSnapshot;
use gpui::{prelude::*, *};
use rivu_protocol::model::{Command, PlaybackStatus};
use rivu_utils::regular_file::RegularFile;
use std::{
    cell::{Cell, RefCell},
    io::{self, Read},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Instant,
};

const MAX_BYTES: usize = 256 * 1024;
const MAX_CUES: usize = 4096;
const FOLLOW_SECONDS: f32 = 0.28;

struct Cue {
    start_ms: Option<u64>,
    text: SharedString,
}

struct Document {
    cues: Vec<Cue>,
    timed: bool,
}

impl Document {
    fn current(&self, position: f64) -> Option<usize> {
        self.timed
            .then(|| {
                self.cues
                    .partition_point(|cue| cue.start_ms.unwrap() as f64 / 1000. <= position)
                    .checked_sub(1)
            })
            .flatten()
    }
}

fn timestamp(tag: &str) -> Option<u64> {
    let (minutes, seconds) = tag.split_once(':')?;
    let (seconds, fraction) = seconds.split_once(['.', ':']).unwrap_or((seconds, ""));
    fn digits(value: &str) -> Option<u64> {
        (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
            .then(|| value.parse().ok())
            .flatten()
    }
    let seconds = digits(seconds)?;
    if seconds >= 60 || fraction.len() > 3 {
        return None;
    }
    let millis = if fraction.is_empty() {
        0
    } else {
        digits(fraction)? * [100, 10, 1][fraction.len() - 1]
    };
    digits(minutes)?
        .checked_mul(60_000)?
        .checked_add(seconds * 1000 + millis)
}

fn parse(input: &str) -> io::Result<Option<Document>> {
    let mut timed = Vec::new();
    let mut plain = Vec::new();
    let mut offset: i64 = 0;
    let mut expanded_bytes = 0;
    for line in input.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if let Some(tag) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
            && let Some((name, value)) = tag.split_once(':')
            && matches!(
                name.to_ascii_lowercase().as_str(),
                "ar" | "al" | "ti" | "au" | "by" | "re" | "ve" | "length" | "offset"
            )
        {
            if name.eq_ignore_ascii_case("offset") {
                offset = value.trim().parse().unwrap_or(offset);
            }
            continue;
        }
        let mut text = line;
        let first = timed.len();
        while let Some((tag, rest)) = text.strip_prefix('[').and_then(|s| s.split_once(']')) {
            let Some(start) = timestamp(tag) else { break };
            timed.push((start, ""));
            if timed.len() > MAX_CUES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "too many lyric cues",
                ));
            }
            text = rest;
        }
        if first != timed.len() {
            let text = text.trim_start();
            expanded_bytes += text.len() * (timed.len() - first);
            if expanded_bytes > MAX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expanded lyrics exceed 256 KiB",
                ));
            }
            for (_, cue) in &mut timed[first..] {
                *cue = text;
            }
        } else if !line.is_empty() {
            plain.push(line);
        }
    }
    if timed.iter().all(|(_, text)| text.is_empty()) {
        if plain.len() > MAX_CUES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many lyric lines",
            ));
        }
        return Ok((!plain.is_empty()).then(|| Document {
            timed: false,
            cues: plain
                .into_iter()
                .map(|text| Cue {
                    start_ms: None,
                    text: SharedString::new(text),
                })
                .collect(),
        }));
    }
    timed.sort_by_key(|(start, _)| *start);
    let mut cues = Vec::new();
    let mut groups = timed.chunk_by(|a, b| a.0 == b.0);
    for group in &mut groups {
        // A positive LRC offset advances both highlighting and seek targets.
        let start = group[0].0.saturating_add_signed(offset.saturating_neg());
        let text = if group.len() == 1 {
            SharedString::new(group[0].1)
        } else {
            group
                .iter()
                .filter_map(|(_, text)| (!text.is_empty()).then_some(*text))
                .collect::<Vec<_>>()
                .join("\n")
                .into()
        };
        cues.push(Cue {
            start_ms: Some(start),
            text,
        });
    }
    Ok(Some(Document { cues, timed: true }))
}

fn read_sidecar(path: &Path) -> io::Result<Option<Document>> {
    let file = match RegularFile::open(path) {
        Ok(file) => file.into_file(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut text = String::new();
    let size = file.take(MAX_BYTES as u64 + 1).read_to_string(&mut text)?;
    if size > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "lyric file exceeds 256 KiB",
        ));
    }
    parse(&text)
}

fn read(source: &Path) -> anyhow::Result<Option<Document>> {
    let sidecar = source.with_extension("lrc");
    let sidecar_error = if sidecar == source {
        None
    } else {
        match read_sidecar(&sidecar) {
            Ok(Some(doc)) => return Ok(Some(doc)),
            Ok(None) => None,
            Err(error) => Some(error),
        }
    };
    let embedded = (|| {
        let file = RegularFile::open(source)?;
        let text = rivu_metadata::read_lyrics(&file, MAX_BYTES)?;
        text.as_deref()
            .map_or(Ok(None), parse)
            .map_err(anyhow::Error::from)
    })();
    match (embedded, sidecar_error) {
        (Ok(Some(doc)), _) => Ok(Some(doc)),
        (_, Some(error)) => Err(error.into()),
        (result, None) => result,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SeekTarget {
    queue_id: u64,
    generation: u64,
}

impl SeekTarget {
    fn from_snapshot(snapshot: &GuiSnapshot) -> Option<Self> {
        seekable_duration(&snapshot.playback)?;
        Some(Self {
            queue_id: snapshot.queue.current_id?,
            generation: snapshot.source_generation,
        })
    }
}

#[derive(Default)]
enum Status {
    #[default]
    Empty,
    Loading,
    Loaded(Arc<Document>),
    Failed(anyhow::Error),
}

pub(super) struct Lyrics {
    context: FeatureContext,
    source: Option<(i64, PathBuf)>,
    revision: u64,
    reading: bool,
    status: Status,
    position: f64,
    current: Option<usize>,
    seek: Option<SeekTarget>,
    clock: (u64, u64),
}

impl Lyrics {
    pub(super) fn new(context: FeatureContext) -> Self {
        Self {
            context,
            source: None,
            revision: 0,
            reading: false,
            status: Status::Empty,
            position: 0.,
            current: None,
            seek: None,
            clock: (0, 0),
        }
    }

    pub(super) fn has_source(&self) -> bool {
        self.source.is_some()
    }

    pub(super) fn sync(&mut self, visible: bool, snapshot: &GuiSnapshot, cx: &mut Context<Self>) {
        let track = snapshot.current_track().filter(|track| {
            visible && snapshot.playback.status != PlaybackStatus::Stopped && track.cue.is_none()
        });
        let changed = match (&self.source, track) {
            (Some((id, path)), Some(track)) => *id != track.id || *path != track.path,
            (None, None) => false,
            _ => true,
        };
        let seek = track.and_then(|_| SeekTarget::from_snapshot(snapshot));
        self.position = snapshot.playback.position;
        if changed {
            self.source = track.map(|track| (track.id, track.path.clone()));
            self.revision = self.revision.wrapping_add(1);
            self.status = if self.source.is_some() {
                Status::Loading
            } else {
                Status::Empty
            };
            self.start_read(cx);
        }
        let current = self.active_cue();
        let clock = (snapshot.source_generation, snapshot.playback.seek_revision);
        if changed || current != self.current || seek != self.seek || clock != self.clock {
            self.current = current;
            self.seek = seek;
            self.clock = clock;
            cx.notify();
        }
    }

    fn active_cue(&self) -> Option<usize> {
        match &self.status {
            Status::Loaded(doc) => doc.current(self.position),
            _ => None,
        }
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        if matches!(self.status, Status::Failed(_)) {
            self.status = Status::Loading;
            self.start_read(cx);
            cx.notify();
        }
    }

    fn start_read(&mut self, cx: &mut Context<Self>) {
        if self.reading || !matches!(self.status, Status::Loading) {
            return;
        }
        let Some((_, source)) = &self.source else {
            return;
        };
        let source = source.clone();
        self.reading = true;
        let revision = self.revision;
        let read = cx.background_executor().spawn(async move { read(&source) });
        cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                this.reading = false;
                if this.revision == revision {
                    this.status = match result {
                        Ok(Some(doc)) => Status::Loaded(Arc::new(doc)),
                        Ok(None) => Status::Empty,
                        Err(error) => Status::Failed(error),
                    };
                    this.current = this.active_cue();
                    cx.notify();
                } else {
                    this.start_read(cx);
                }
            });
        })
        .detach();
    }
}

#[derive(Default)]
struct Geometry {
    width: Pixels,
    font: Option<Font>,
    rem: Pixels,
    centers: Vec<Pixels>,
    heights: Vec<Pixels>,
    end: Pixels,
}

fn lyric_row(text: SharedString) -> Div {
    div()
        .w_full()
        .max_w_full()
        .px_3()
        .py_1()
        .text_center()
        .text_lg()
        .whitespace_normal()
        .child(text)
}

impl Geometry {
    fn update(&mut self, doc: &Document, width: Pixels, window: &mut Window, cx: &mut App) -> bool {
        let font = window.text_style().font();
        let rem = window.rem_size();
        if self.width == width && self.font.as_ref() == Some(&font) && self.rem == rem {
            return false;
        }
        self.width = width;
        self.font = Some(font);
        self.rem = rem;
        self.centers.clear();
        self.heights.clear();
        let mut y = px(0.);
        for cue in &doc.cues {
            let height = lyric_row(cue.text.clone())
                .into_any_element()
                .layout_as_root(available_width(width), window, cx)
                .height;
            self.centers.push(y + height / 2.);
            self.heights.push(height);
            y += height;
        }
        self.end = y;
        true
    }
}

fn available_width(width: Pixels) -> Size<AvailableSpace> {
    size(AvailableSpace::Definite(width), AvailableSpace::MinContent)
}

#[derive(Clone, Copy)]
struct FollowTarget {
    line: usize,
    clock: (u64, u64),
    height: Pixels,
    top: Pixels,
}

#[derive(Default)]
struct FollowScroll {
    target: Option<FollowTarget>,
    motion: Option<(Pixels, Instant)>,
}

impl FollowScroll {
    fn top(
        &mut self,
        target: FollowTarget,
        last: Pixels,
        reflow: bool,
        now: Instant,
    ) -> (Pixels, bool) {
        let previous = self.target.replace(target);
        if reflow
            || previous
                .is_none_or(|prior| prior.clock != target.clock || prior.height != target.height)
        {
            self.motion = None;
        } else if let Some(prior) = previous
            && prior.line != target.line
        {
            self.motion =
                (target.line == prior.line + 1 && last != target.top).then_some((last, now));
        }
        if let Some((start, since)) = self.motion {
            let t = now.duration_since(since).as_secs_f32() / FOLLOW_SECONDS;
            if t < 1. {
                // Quintic smoothstep starts and settles without a velocity or acceleration jump.
                let eased = t * t * t * (t * (6. * t - 15.) + 10.);
                return (start + (target.top - start) * eased, true);
            }
            self.motion = None;
        }
        (target.top, false)
    }
}

#[derive(Default)]
struct ReadingPosition {
    top: Rc<Cell<Pixels>>,
    manual_for: Option<i64>,
}

impl ReadingPosition {
    fn scroll(&mut self, track: i64, dy: Pixels) {
        self.manual_for = Some(track);
        self.top.set(self.top.get() - dy);
    }

    fn load(&mut self, track: i64) {
        if self.manual_for != Some(track) {
            self.manual_for = None;
            self.top.set(px(0.));
        }
    }
}

pub(super) struct LyricsView {
    owner: Entity<Lyrics>,
    _subscription: Subscription,
    document: Option<Arc<Document>>,
    geometry: Rc<RefCell<Geometry>>,
    position: ReadingPosition,
    follow: Rc<RefCell<FollowScroll>>,
    seek_error: Option<SharedString>,
}

impl LyricsView {
    pub(super) fn new(owner: Entity<Lyrics>, cx: &mut Context<Self>) -> Self {
        Self {
            _subscription: cx.observe(&owner, |_, _, cx| cx.notify()),
            owner,
            document: None,
            geometry: Default::default(),
            position: Default::default(),
            follow: Default::default(),
            seek_error: None,
        }
    }

    fn seek(&mut self, target: SeekTarget, start: u64, cx: &mut Context<Self>) {
        let context = &self.owner.read(cx).context;
        if SeekTarget::from_snapshot(&context.snapshot()) == Some(target)
            && let Err(error) = context.handle().send(Command::SeekQueue {
                queue_id: target.queue_id,
                seconds: start as f64 / 1000.,
            })
        {
            self.seek_error = Some(format!("{error:#}").into());
            cx.notify();
        }
    }
}

impl Render for LyricsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.owner.read(cx);
        let theme = rivu_ui::theme::palette(cx);
        let mut root = div()
            .id("lyrics")
            .relative()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col();
        let Status::Loaded(doc) = &model.status else {
            self.document = None;
            let label = model.context.tr(match model.status {
                Status::Empty => "lyrics-empty",
                Status::Loading => "lyrics-loading",
                Status::Failed(_) => "lyrics-load-failed",
                Status::Loaded(_) => unreachable!(),
            });
            let mut body = div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .px_3()
                .text_sm()
                .text_center()
                .text_color(rgb(theme.muted))
                .child(label);
            if let Status::Failed(error) = &model.status {
                let reason = error.to_string();
                let retry = model.context.tr("gl-retry-loading");
                body = body.child(reason).child(
                    rivu_ui::button_style(theme, "retry-lyrics", retry, material::surface(cx))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.owner.update(cx, |owner, cx| owner.retry(cx));
                        })),
                );
            }
            return root.child(body);
        };
        let track = model
            .source
            .as_ref()
            .expect("loaded lyrics have a source")
            .0;
        if !self
            .document
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, doc))
        {
            self.document = Some(doc.clone());
            self.geometry = Default::default();
            self.follow = Default::default();
            self.position.load(track);
            self.seek_error = None;
        }
        let doc = doc.clone();
        let current = model.current;
        let seek = model.seek;
        let clock = model.clock;
        let follow = self.follow.clone();
        let back = model.context.tr("lyrics-follow");
        let geometry = self.geometry.clone();
        let last_top = self.position.top.clone();
        let manual = self.position.manual_for.is_some();
        let view = cx.entity().downgrade();
        let timed = doc.timed;
        if let Some(error) = &self.seek_error {
            root = root.child(
                div()
                    .px_3()
                    .text_sm()
                    .text_color(rgb(theme.muted))
                    .child(error.clone()),
            );
        }
        let viewport = div()
            .id("lyrics-viewport")
            .w_full()
            .min_h_0()
            .flex_1()
            .overflow_hidden()
            .on_scroll_wheel(
                cx.listener(move |this, event: &ScrollWheelEvent, window, cx| {
                    let dy = match event.delta {
                        ScrollDelta::Pixels(delta) => delta.y,
                        ScrollDelta::Lines(delta) => window.rem_size() * (delta.y * 2.),
                    };
                    if dy != px(0.) {
                        this.position.scroll(track, dy);
                        *this.follow.borrow_mut() = FollowScroll::default();
                        cx.stop_propagation();
                        cx.notify();
                    }
                }),
            )
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let mut rows = Vec::new();
                        let height = bounds.size.height;
                        let width = bounds.size.width;
                        if height <= px(0.) || width <= px(0.) {
                            return rows;
                        }
                        let mut geometry = geometry.borrow_mut();
                        let reflow = geometry.update(&doc, width, window, cx);
                        let half = height / 2.;
                        let top = if timed {
                            if manual {
                                last_top.get().clamp(
                                    (geometry.centers[0] - half).min(px(0.)),
                                    (geometry.centers[geometry.centers.len() - 1] - half)
                                        .max(geometry.end - height),
                                )
                            } else {
                                let line = current.unwrap_or(0);
                                let target = FollowTarget {
                                    line,
                                    clock,
                                    height,
                                    top: geometry.centers[line] - half,
                                };
                                let (top, moving) = follow.borrow_mut().top(
                                    target,
                                    last_top.get(),
                                    reflow,
                                    cx.background_executor().now(),
                                );
                                if moving {
                                    let view = view.clone();
                                    window.on_next_frame(move |_, cx| {
                                        let _ = view.update(cx, |_, cx| cx.notify());
                                    });
                                }
                                top
                            }
                        } else {
                            last_top
                                .get()
                                .clamp(px(0.), (geometry.end - height).max(px(0.)))
                        };
                        last_top.set(top);
                        let first = geometry.centers.partition_point(|center| *center < top);
                        let first = first.saturating_sub(1);
                        let fade = lyric_edge_fade(timed, height, window);
                        window.prepaint_group_edge_fade(bounds, fade, |window| {
                            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                                for (index, center) in
                                    geometry.centers.iter().copied().enumerate().skip(first)
                                {
                                    let row_height = geometry.heights[index];
                                    let y = center - row_height / 2. - top;
                                    if y >= height {
                                        break;
                                    }
                                    if y + row_height <= px(0.) {
                                        continue;
                                    }
                                    let active = Some(index) == current;
                                    let cue = &doc.cues[index];
                                    let color = rgb(if timed && !active {
                                        theme.muted
                                    } else {
                                        theme.text
                                    });
                                    let blurred = timed && !active;
                                    let origin = point(bounds.origin.x, bounds.origin.y + y);
                                    let space = available_width(width);
                                    let mut element = lyric_row(cue.text.clone())
                                        .text_color(color.alpha(if blurred { 0.92 } else { 1. }))
                                        .id(index);
                                    if let (Some(target), Some(start)) = (seek, cue.start_ms)
                                        && !cue.text.is_empty()
                                    {
                                        let view = view.clone();
                                        element = element
                                            .role(Role::Button)
                                            .aria_label(cue.text.clone())
                                            .tab_index(0)
                                            .cursor_pointer()
                                            .focus_visible(|style| {
                                                style.text_color(rgb(theme.accent))
                                            })
                                            .on_click(move |_, _, cx| {
                                                let _ = view.update(cx, |this, cx| {
                                                    this.seek(target, start, cx)
                                                });
                                                cx.stop_propagation();
                                            });
                                    }
                                    let mut element = element.into_any_element();
                                    element.prepaint_as_root(origin, space, window, cx);
                                    if blurred && !cue.text.is_empty() {
                                        // Sample neighboring glyph positions without filtering the panel
                                        // background or adding hit targets for the extra samples.
                                        let distance =
                                            ((center - top - half).abs() / half).clamp(0., 1.);
                                        let radius = window.rem_size() * (0.04 + 0.04 * distance);
                                        for offset in [
                                            point(-radius, px(0.)),
                                            point(radius, px(0.)),
                                            point(px(0.), -radius),
                                            point(px(0.), radius),
                                        ] {
                                            let mut sample = lyric_row(cue.text.clone())
                                                .text_color(color.alpha(0.09))
                                                .into_any_element();
                                            sample.prepaint_as_root(
                                                origin + offset,
                                                space,
                                                window,
                                                cx,
                                            );
                                            rows.push(sample);
                                        }
                                    }
                                    rows.push(element);
                                }
                            })
                        });
                        rows
                    },
                    move |bounds, mut rows, window, cx| {
                        let fade = lyric_edge_fade(timed, bounds.size.height, window);
                        window.with_group_edge_fade(bounds, fade, |window| {
                            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                                for row in &mut rows {
                                    row.paint(window, cx);
                                }
                            });
                        });
                    },
                )
                .size_full(),
            );
        root.child(viewport).when(timed && manual, |root| {
            root.child(
                div().absolute().right_2().bottom_2().child(
                    rivu_ui::IconButton::new("lyrics-follow", "", back)
                        .surface(material::surface(cx))
                        .build_with(
                            rivu_ui::IconButtonStyle::Bare,
                            rivu_ui::IconButtonDensity::Compact,
                            cx,
                            |this, _, cx| {
                                this.position.manual_for = None;
                                cx.notify();
                            },
                            |control| {
                                control
                                    .text_color(rgb(theme.muted).alpha(0.4))
                                    .group_hover("control", |style| {
                                        style.bg(transparent_black()).text_color(rgb(theme.text))
                                    })
                                    .focus_visible(|style| style.text_color(rgb(theme.text)))
                            },
                        ),
                ),
            )
        })
    }
}

fn lyric_edge_fade(timed: bool, height: Pixels, window: &Window) -> Option<Pixels> {
    // GPUI's isolated alpha-mask operation requires the WGPU renderer.
    (timed && !cfg!(any(target_os = "macos", target_os = "ios")))
        .then(|| (window.rem_size() * 16.).min(height * 0.37))
}

#[cfg(test)]
mod tests {
    use super::{FollowScroll, FollowTarget, ReadingPosition, parse};
    use gpui::px;
    use std::time::{Duration, Instant};

    #[test]
    fn browsing_accumulates_before_paint_and_survives_only_same_track_reloads() {
        let mut position = ReadingPosition::default();
        position.top.set(px(80.));
        position.scroll(1, px(-20.));
        position.scroll(1, px(-10.));
        position.load(1);
        assert_eq!(position.top.get(), px(110.));
        assert_eq!(position.manual_for, Some(1));
        position.load(2);
        assert_eq!(position.top.get(), px(0.));
        assert_eq!(position.manual_for, None);
    }

    #[test]
    fn offset_shifts_highlight_and_seek_together() {
        for (offset, start) in [("+500", 9500), ("-500", 10500), ("+11000", 0)] {
            let doc = parse(&format!("[offset:{offset}]\n[00:10.00]Test"))
                .unwrap()
                .unwrap();
            assert_eq!(doc.cues[0].start_ms, Some(start));
            assert_eq!(doc.current(start as f64 / 1000.), Some(0));
            if start > 0 {
                assert_eq!(doc.current((start - 1) as f64 / 1000.), None);
            }
        }
    }

    #[test]
    fn follow_scroll_animates_adjacent_lines_but_not_seeks_or_reflow() {
        let mut follow = FollowScroll::default();
        let now = Instant::now();
        let mut target = FollowTarget {
            line: 4,
            clock: (1, 0),
            height: px(200.),
            top: px(30.),
        };
        assert_eq!(follow.top(target, px(0.), true, now), (px(30.), false));
        target.line += 1;
        target.top = px(90.);
        assert_eq!(follow.top(target, px(30.), false, now), (px(30.), true));
        let (between, moving) =
            follow.top(target, px(30.), false, now + Duration::from_millis(140));
        assert!(moving && (between - px(60.)).abs() < px(0.01));
        assert_eq!(
            follow.top(target, between, false, now + Duration::from_millis(280)),
            (px(90.), false)
        );
        target.line += 1;
        target.top = px(130.);
        target.clock.1 += 1;
        assert_eq!(follow.top(target, px(90.), false, now), (px(130.), false));
        target.line += 1;
        target.height = px(300.);
        target.top = px(120.);
        assert_eq!(follow.top(target, px(130.), false, now), (px(120.), false));
    }

    #[test]
    fn timed_lyrics_follow_backwards_seeks_and_group_duplicate_timestamps() {
        let doc = parse("[00:10.5]Second\n[00:02.34][00:16]First\n[00:02.340]Translation\n[offset:+100]\n[00:23.000]").unwrap().unwrap();
        assert_eq!(doc.current(2.239), None);
        assert_eq!(doc.current(2.24), Some(0));
        assert_eq!(doc.cues[0].text.as_ref(), "First\nTranslation");
        assert_eq!(doc.current(16.), Some(2));
        assert_eq!(doc.current(7.), Some(0));
        assert!(doc.cues[doc.current(30.).unwrap()].text.is_empty());
    }

    #[test]
    fn untimed_lyrics_remain_readable_without_a_playback_cursor() {
        let doc = parse("\u{feff}[ti:Example]\r\nRead this\r\n[Aside]\n")
            .unwrap()
            .unwrap();
        assert!(!doc.timed);
        assert_eq!(doc.cues[1].text.as_ref(), "[Aside]");
        assert_eq!(doc.current(40.), None);
        assert!(parse("[ar:Example]\n").unwrap().is_none());
    }

    #[test]
    fn repeated_timestamps_cannot_expand_lyrics_past_the_text_limit() {
        let input = format!("{}{}", "[00:03]".repeat(300), "a".repeat(1024));
        assert!(parse(&input).is_err());
        assert!(parse("[00:00]\n[00:10]").unwrap().is_none());
    }

    #[test]
    fn usable_sidecar_overrides_embedded_lyrics_and_empty_or_broken_sidecar_falls_back() {
        use std::fs;

        // A small FLAC with STREAMINFO and a Vorbis comment. No decoding is needed.
        let comment = b"LYRICS=[00:03.00]Embedded";
        let mut flac = b"fLaC\0\0\0\x22".to_vec();
        let mut stream_info = [0; 34];
        stream_info[..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
        stream_info[10..18].copy_from_slice(&((44100u64 << 44) | (15 << 36) | 1).to_be_bytes());
        flac.extend(stream_info);
        flac.extend([0x84, 0, 0, (12 + comment.len()) as u8]);
        flac.extend(0u32.to_le_bytes()); // vendor length
        flac.extend(1u32.to_le_bytes()); // comment count
        flac.extend((comment.len() as u32).to_le_bytes());
        flac.extend(comment);

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("track.flac");
        let sidecar = source.with_extension("lrc");
        fs::write(&source, flac).unwrap();
        let assert_lyrics = |expected: &str, timed| {
            let doc = super::read(&source).unwrap().unwrap();
            assert_eq!(doc.cues[0].text.as_ref(), expected);
            assert_eq!(doc.current(3.), timed);
        };
        assert_lyrics("Embedded", Some(0));
        fs::write(&sidecar, "Override").unwrap();
        assert_lyrics("Override", None);
        for contents in [&b"[00:00]\n"[..], &[0xff]] {
            fs::write(&sidecar, contents).unwrap();
            assert_lyrics("Embedded", Some(0));
        }
        fs::remove_file(&source).unwrap();
        let Err(error) = super::read(&source) else {
            panic!("a corrupt sidecar without an embedded fallback must report an error");
        };
        assert!(
            error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::InvalidData)
        );
    }
}
