use super::{resolve_key, with_terminal};
use anyhow::{Context, Result, bail, ensure};
use async_signal::{Signal, Signals};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures::{FutureExt, Stream, StreamExt, select_biased};
use ratatui::{Frame, layout::Rect, style::Style, text::Span};
use rivu_format::playback_speed;
use rivu_presentation::{
    audition::{AuditionCommand, AuditionEvent, Playback},
    i18n::Localizer,
    keyboard::{Action, Context as KeyboardContext, SEEK_STEP_SECONDS},
    time::TimeLabel,
};
use rivu_protocol::model::PlaybackStatus;
use rivu_utils::terminal::terminal_text;
use std::{
    io::{self, IsTerminal},
    os::fd::AsRawFd,
    path::Path,
};

/// Play one file in a foreground terminal, with optional repeat until the user quits.
pub fn run_audition<S, C>(
    path: &Path,
    language: &str,
    start: impl FnOnce() -> Result<(S, C)>,
) -> Result<()>
where
    S: Stream<Item = AuditionEvent>,
    C: Fn(AuditionCommand) -> Result<bool>,
{
    let stdin = io::stdin();
    let stdout = io::stdout();
    ensure!(
        stdin.is_terminal()
            && stdout.is_terminal()
            && foreground(stdin.as_raw_fd())
            && foreground(stdout.as_raw_fd()),
        "File audition requires a foreground interactive terminal"
    );
    let mut signals = Signals::new([
        Signal::Int,
        Signal::Term,
        Signal::Hup,
        Signal::Quit,
        Signal::Tstp,
    ])
    .context("register terminal shutdown signals")?;
    let (events, submit) = start()?;
    futures::pin_mut!(events);
    let i18n = Localizer::for_terminal(language);
    let filename = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    let filename = terminal_text(&filename);
    let mut audition = Audition::new(&i18n);

    with_terminal(|terminal| {
        terminal.draw(|frame| audition.draw(frame, &filename))?;
        let mut input = EventStream::new();
        async_io::block_on(async {
            loop {
                let redraw = select_biased! {
                    signal = signals.next().fuse() => {
                        signal.context("Terminal signal stream closed")??;
                        return Ok(());
                    }
                    event = events.next().fuse() => match event.context("Audio worker stopped before playback completed")? {
                        AuditionEvent::Ended => {
                            if !audition.playback.restart(|generation| {
                                ensure!(submit(AuditionCommand::Restart(generation))?, "Could not restart playback");
                                Ok::<_, anyhow::Error>(())
                            })? {
                                return Ok(());
                            }
                            audition.refresh_line()
                        }
                        AuditionEvent::Failed(message) => bail!("{filename}: {message}"),
                        event => audition.update(event),
                    },
                    event = input.next().fuse() => match event.context("Terminal input closed")?? {
                        Event::Resize(..) => true,
                        Event::Key(key) if key.kind != KeyEventKind::Release => {
                            let action = resolve_key(key, KeyboardContext::TuiOther);
                            if action == Some(Action::Close)
                                || (key.code == KeyCode::Char('q') && key.modifiers == KeyModifiers::NONE)
                            {
                                return Ok(());
                            }
                            match action {
                                Some(Action::Toggle | Action::Repeat) if key.kind != KeyEventKind::Press => false,
                                Some(action) => audition.control(action, &submit)?,
                                None => false,
                            }
                        }
                        _ => false,
                    },
                };
                if redraw {
                    terminal.draw(|frame| audition.draw(frame, &filename))?;
                }
            }
        })
    })
}

fn foreground(fd: std::os::fd::RawFd) -> bool {
    // SAFETY: These queries do not change terminal state and fd is open.
    unsafe { libc::tcgetpgrp(fd) == libc::getpgrp() }
}

struct Audition<'a> {
    playback: Playback,
    i18n: &'a Localizer,
    area: Rect,
    line: Option<PlaybackLine<'a>>,
}

impl<'a> Audition<'a> {
    fn new(i18n: &'a Localizer) -> Self {
        Self {
            playback: Playback::default(),
            i18n,
            area: Rect::default(),
            line: None,
        }
    }

    fn update(&mut self, event: AuditionEvent) -> bool {
        let changed = match event {
            AuditionEvent::Started(duration) => {
                self.playback.started(duration);
                true
            }
            AuditionEvent::Position { revision, seconds } => {
                self.playback.update_position(revision, seconds)
            }
            _ => false,
        };
        changed && self.refresh_line()
    }

    fn control(
        &mut self,
        action: Action,
        submit: impl FnOnce(AuditionCommand) -> Result<bool>,
    ) -> Result<bool> {
        let changed = match action {
            Action::Repeat => {
                self.playback.toggle_repeat();
                Ok(true)
            }
            Action::Toggle => self
                .playback
                .toggle(|paused| submit(AuditionCommand::Pause(paused))),
            Action::SeekBackward | Action::SeekForward => {
                let offset = if action == Action::SeekBackward {
                    -SEEK_STEP_SECONDS
                } else {
                    SEEK_STEP_SECONDS
                };
                self.playback
                    .seek(self.playback.position() + offset, |seconds, revision| {
                        submit(AuditionCommand::Seek { seconds, revision })
                    })
            }
            Action::SpeedDown | Action::SpeedUp => {
                let delta = if action == Action::SpeedDown {
                    -playback_speed::STEP
                } else {
                    playback_speed::STEP
                };
                self.playback
                    .adjust_speed(delta, |speed| submit(AuditionCommand::Speed(speed)))
            }
            _ => Ok(false),
        }?;
        Ok(changed && self.refresh_line())
    }

    fn refresh_line(&mut self) -> bool {
        let line = PlaybackLine::new(&self.playback, self.area, self.i18n);
        if self.line == line {
            return false;
        }
        self.line = line;
        true
    }

    fn draw(&mut self, frame: &mut Frame<'_>, filename: &str) {
        let area = frame.area();
        if self.area != area {
            self.area = area;
            self.refresh_line();
        }
        if let Some(line) = &self.line {
            line.draw(frame, filename);
        }
    }
}

#[derive(PartialEq)]
struct PlaybackLine<'a> {
    elapsed: Option<TimeLabel>,
    duration: Option<TimeLabel>,
    speed: f64,
    repeat_width: u16,
    time_width: u16,
    name_width: u16,
    status: Option<&'a str>,
    bar_width: u16,
    filled: u16,
}

impl<'a> PlaybackLine<'a> {
    fn new(playback: &Playback, area: Rect, i18n: &'a Localizer) -> Option<Self> {
        if area.is_empty() {
            return None;
        }
        let status = if !playback.ready() {
            i18n.text("shell-loading")
        } else if playback.paused() {
            i18n.playback_status(PlaybackStatus::Paused)
        } else {
            i18n.playback_status(PlaybackStatus::Playing)
        };
        let position = playback.position();
        let total = playback.duration();
        let elapsed = TimeLabel::from_seconds(position);
        // Reserve the repeat marker first, then drop duration, elapsed time,
        // and finally speed as the terminal gets narrower.
        const SPEED_WIDTH: u16 = 7; // "(1.00×)" at supported speeds.
        const REPEAT_WIDTH: u16 = 2; // " ↻"
        let repeat = playback.repeat();
        let clock_width = area
            .width
            .saturating_sub(if repeat { REPEAT_WIDTH } else { 0 });
        let compact_width = elapsed.width() + 1 + SPEED_WIDTH;
        let duration = total
            .map(TimeLabel::from_seconds)
            .filter(|duration| compact_width + 3 + duration.width() <= clock_width);
        let elapsed = (compact_width <= clock_width).then_some(elapsed);
        let time_width = if let Some(duration) = duration {
            compact_width + 3 + duration.width()
        } else if elapsed.is_some() {
            compact_width
        } else if !repeat || clock_width >= SPEED_WIDTH {
            SPEED_WIDTH
        } else {
            0
        };
        let repeat_width = if repeat && time_width > 0 {
            REPEAT_WIDTH
        } else {
            u16::from(repeat)
        };
        let leading = area.width.saturating_sub(time_width + repeat_width + 2);
        let status_width = Span::raw(status).width() as u16;
        let status = (leading > status_width + 2).then_some(status);
        let left = if status.is_some() {
            leading - status_width - 2
        } else {
            leading
        };
        let (bar_width, filled) = match total {
            Some(total) if left >= 10 => {
                let width = (left / 2).min(24);
                let filled = (f64::from(width) * (position / total).clamp(0.0, 1.0)).round() as u16;
                (width, filled)
            }
            _ => (0, 0),
        };
        let name_width = left.saturating_sub(if bar_width > 0 { bar_width + 2 } else { 0 });
        Some(Self {
            elapsed,
            duration,
            speed: playback.speed(),
            repeat_width,
            time_width,
            name_width,
            status,
            bar_width,
            filled,
        })
    }

    fn draw(&self, frame: &mut Frame<'_>, filename: &str) {
        let area = frame.area();
        let speed = self.speed;
        let buffer = frame.buffer_mut();
        let style = Style::default();
        let time_x = area.right() - (self.time_width + self.repeat_width).min(area.width);
        if self.time_width > 0 {
            let timing = match (self.elapsed, self.duration) {
                (Some(elapsed), Some(duration)) => format!("{elapsed} / {duration} ({speed:.2}×)"),
                (Some(elapsed), None) => format!("{elapsed} ({speed:.2}×)"),
                (None, _) => format!("({speed:.2}×)"),
            };
            buffer.set_stringn(time_x, area.y, timing, usize::from(self.time_width), style);
        }
        if self.repeat_width > 0 {
            buffer.set_string(area.right() - 1, area.y, "↻", style);
        }
        let (name_end, _) = buffer.set_stringn(
            area.x,
            area.y,
            filename,
            usize::from(self.name_width),
            style,
        );
        if let Some(status) = self.status {
            buffer.set_string(name_end + 2, area.y, status, style);
        }
        if self.bar_width > 0 {
            let bar_x = time_x - 2 - self.bar_width;
            for cell in 0..self.bar_width {
                buffer[(bar_x + cell, area.y)].set_symbol(if cell < self.filled {
                    "━"
                } else {
                    "─"
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn older_progress_and_rejected_seeks_cannot_undo_repeated_seeks() -> Result<()> {
        let i18n = Localizer::for_terminal("en");
        let mut audition = Audition::new(&i18n);
        audition.playback.started(None);
        audition.playback.update_position(0, 12.0);
        let mut issued = Vec::new();
        let mut send = |command| {
            let AuditionCommand::Seek { seconds, revision } = command else {
                unreachable!();
            };
            issued.push((seconds, revision));
            Ok(true)
        };
        audition.control(Action::SeekForward, &mut send)?;
        audition.update(AuditionEvent::Position {
            revision: 0,
            seconds: 13.0,
        });
        audition.control(Action::SeekForward, &mut send)?;
        let seek_position = |revision| AuditionEvent::Position {
            revision,
            seconds: 16.0,
        };
        audition.update(seek_position(1));
        audition.control(Action::SeekBackward, &mut send)?;
        audition.update(seek_position(2));
        assert_eq!(audition.playback.position(), 17.0);
        audition.update(seek_position(3));
        assert_eq!(issued, [(17.0, 1), (22.0, 2), (17.0, 3)]);
        assert_eq!(audition.playback.position(), 16.0);
        Ok(())
    }

    #[test]
    fn progress_redraws_only_when_the_visible_clock_or_bar_changes() -> Result<()> {
        let i18n = Localizer::for_terminal("en");
        let mut audition = Audition::new(&i18n);
        audition.playback.started(Some(10.0));
        let mut wide = Terminal::new(TestBackend::new(80, 1))?;
        wide.draw(|frame| audition.draw(frame, "track.wav"))?;
        let progress = |seconds| AuditionEvent::Position {
            revision: 0,
            seconds,
        };
        assert!(!audition.update(progress(0.125)));
        assert!(audition.update(progress(0.25)));
        assert!(!audition.update(progress(0.375)));

        let mut narrow = Terminal::new(TestBackend::new(14, 1))?;
        narrow.draw(|frame| audition.draw(frame, "track.wav"))?;
        assert!(!audition.update(progress(0.875)));
        assert!(audition.update(progress(1.125)));
        assert!(!audition.update(progress(1.375)));
        audition.control(Action::SeekForward, |command| {
            let AuditionCommand::Seek { seconds, .. } = command else {
                unreachable!();
            };
            assert_eq!(seconds, 6.375);
            Ok(true)
        })?;
        Ok(())
    }

    #[test]
    fn narrow_view_keeps_the_clock_and_speed_on_one_row() -> Result<()> {
        let mut terminal = Terminal::new(TestBackend::new(14, 2))?;
        let i18n = Localizer::for_terminal("en");
        let mut audition = Audition::new(&i18n);
        let frame = terminal.draw(|frame| audition.draw(frame, "a long filename.wav"))?;
        let row = |y| {
            (0..14)
                .map(|x| frame.buffer[(x, y)].symbol())
                .collect::<String>()
        };
        assert_eq!(row(0).trim(), "0:00 (1.00×)");
        assert!(row(1).trim().is_empty());
        Ok(())
    }

    #[test]
    fn repeat_marker_survives_narrow_terminal_widths() -> Result<()> {
        let i18n = Localizer::for_terminal("en");
        let mut audition = Audition::new(&i18n);
        audition.playback.started(Some(90.0));
        audition.control(Action::Repeat, |_| unreachable!())?;
        for (width, expected) in [(14, "0:00 (1.00×) ↻"), (9, "(1.00×) ↻"), (1, "↻")] {
            let mut terminal = Terminal::new(TestBackend::new(width, 1))?;
            let frame = terminal.draw(|frame| audition.draw(frame, "track.wav"))?;
            let row = (0..width)
                .map(|x| frame.buffer[(x, 0)].symbol())
                .collect::<String>();
            assert_eq!(row, expected);
        }
        Ok(())
    }
}
