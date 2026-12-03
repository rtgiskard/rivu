pub enum AuditionCommand {
    Pause(bool),
    Seek { seconds: f64, revision: u64 },
    Stop,
    Restart(u64),
    Speed(f64),
}

pub enum AuditionEvent {
    Started(Option<f64>),
    Position { revision: u64, seconds: f64 },
    Ended,
    Failed(String),
}

#[derive(Clone, Copy, Debug)]
pub struct Playback {
    ready: bool,
    paused: bool,
    duration: Option<f64>,
    position: f64,
    revision: u64,
    speed: f64,
    repeat: bool,
    generation: u64,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            ready: false,
            paused: false,
            duration: None,
            position: 0.0,
            revision: 0,
            speed: 1.0,
            repeat: false,
            generation: 1,
        }
    }
}

impl Playback {
    pub fn ready(&self) -> bool {
        self.ready
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn duration(&self) -> Option<f64> {
        self.duration
    }

    pub fn position(&self) -> f64 {
        self.position
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    pub fn repeat(&self) -> bool {
        self.repeat
    }

    pub fn toggle_repeat(&mut self) {
        self.repeat = !self.repeat;
    }

    pub fn restart<E>(&mut self, load: impl FnOnce(u64) -> Result<(), E>) -> Result<bool, E> {
        if !self.repeat {
            return Ok(false);
        }
        let generation = self.generation.wrapping_add(1);
        load(generation)?;
        *self = Self {
            generation,
            speed: self.speed,
            repeat: self.repeat,
            ..Self::default()
        };
        Ok(true)
    }

    pub fn started(&mut self, duration: Option<f64>) {
        self.duration = duration.filter(|seconds| seconds.is_finite() && *seconds > 0.0);
        self.ready = true;
    }

    pub fn update_position(&mut self, revision: u64, seconds: f64) -> bool {
        if revision != self.revision || self.position == seconds {
            return false;
        }
        self.position = seconds;
        true
    }

    pub fn toggle<E>(&mut self, send: impl FnOnce(bool) -> Result<bool, E>) -> Result<bool, E> {
        let paused = !self.paused;
        if !self.ready || !send(paused)? {
            return Ok(false);
        }
        self.paused = paused;
        Ok(true)
    }

    pub fn seek<E>(
        &mut self,
        seconds: f64,
        send: impl FnOnce(f64, u64) -> Result<bool, E>,
    ) -> Result<bool, E> {
        let seconds = seconds.clamp(0.0, self.duration.unwrap_or(f64::INFINITY));
        let revision = self.revision.wrapping_add(1);
        if !self.ready || !send(seconds, revision)? {
            return Ok(false);
        }
        self.revision = revision;
        self.position = seconds;
        Ok(true)
    }

    pub fn adjust_speed<E>(
        &mut self,
        delta: f64,
        send: impl FnOnce(f64) -> Result<bool, E>,
    ) -> Result<bool, E> {
        let speed = rivu_format::playback_speed::adjust(self.speed, delta);
        if !self.ready || speed == self.speed || !send(speed)? {
            return Ok(false);
        }
        self.speed = speed;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_or_failed_commands_leave_playback_state_and_seek_revision_intact() {
        let mut playback = Playback::default();
        playback.started(Some(30.0));
        assert_eq!(
            playback.toggle(|_| Err("pause failed")),
            Err("pause failed")
        );
        assert!(!playback.paused());
        assert_eq!(
            playback.adjust_speed(0.05, |_| Err("speed failed")),
            Err("speed failed")
        );
        assert_eq!(playback.speed(), 1.0);
        assert_eq!(playback.seek::<()>(10.0, |_, _| Ok(false)), Ok(false));
        assert_eq!(
            playback.seek(20.0, |_, _| Err("seek failed")),
            Err("seek failed")
        );
        assert!(playback.update_position(0, 3.0));
        assert_eq!(
            playback.seek::<()>(40.0, |seconds, revision| Ok(
                seconds == 30.0 && revision == 1
            )),
            Ok(true)
        );
        assert!(!playback.update_position(0, 4.0));
        assert_eq!(playback.position(), 30.0);
    }
}

#[cfg(test)]
mod repeat_tests {
    use super::Playback;

    #[test]
    fn repeat_restarts_from_zero_and_keeps_speed_until_disabled() {
        let mut playback = Playback::default();
        playback.started(Some(30.0));
        assert_eq!(playback.restart::<()>(|_| unreachable!()), Ok(false));
        assert_eq!(playback.adjust_speed::<()>(0.05, |_| Ok(true)), Ok(true));
        assert_eq!(playback.seek::<()>(30.0, |_, _| Ok(true)), Ok(true));
        playback.toggle_repeat();
        assert_eq!(playback.restart(|_| Err("load failed")), Err("load failed"));
        assert_eq!(playback.position(), 30.0);
        assert_eq!(
            playback.restart(|generation| (generation == 2).then_some(()).ok_or(())),
            Ok(true)
        );
        assert_eq!(playback.position(), 0.0);
        assert!(!playback.ready());
        assert_eq!(playback.speed(), 1.05);
        assert!(playback.repeat());
        assert!(!playback.update_position(1, 30.0));
        playback.started(Some(30.0));
        playback.toggle_repeat();
        assert_eq!(playback.restart::<()>(|_| unreachable!()), Ok(false));
    }
}
