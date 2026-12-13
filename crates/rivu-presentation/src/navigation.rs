use rivu_format::config::ConfigSettings;
use rivu_protocol::model::{PlaybackState, QueueIdentity, QueueState, RepeatMode};

pub fn confirm_queue_replace(config: &ConfigSettings, queue: &QueueState) -> bool {
    config.confirm_queue_replace && queue.total != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueLocateMiss {
    Filtered,
    Missing,
}

/// Use the occurrence's offset in the queried projection, even for duplicate tracks.
pub fn queue_offset(
    rows: &[QueueIdentity],
    queue_id: u64,
    filtered: bool,
) -> Result<usize, QueueLocateMiss> {
    rows.iter()
        .find(|row| row.id == queue_id)
        .map(|row| row.offset)
        .ok_or(if filtered {
            QueueLocateMiss::Filtered
        } else {
            QueueLocateMiss::Missing
        })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Navigation {
    pub previous: bool,
    pub next: bool,
}

impl Navigation {
    pub fn availability(queue: &QueueState, playback: &PlaybackState) -> Self {
        if queue.total == 0 {
            return Self::default();
        }
        // Only Core knows the shuffle history. Keep unknown directions available.
        Self {
            previous: playback.shuffle || queue.current_position.is_none_or(|index| index > 0),
            next: playback.shuffle
                || playback.repeat == RepeatMode::All
                || queue
                    .current_position
                    .is_none_or(|index| index < queue.total - 1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_at_queue_boundaries() {
        for (total, current_position, shuffle, repeat, previous, next) in [
            (0, None, true, RepeatMode::All, false, false),
            (1, None, false, RepeatMode::Off, true, true),
            (1, Some(0), false, RepeatMode::One, false, false),
            (2, Some(0), false, RepeatMode::All, false, true),
            (2, Some(1), false, RepeatMode::Off, true, false),
            (2, Some(1), false, RepeatMode::All, true, true),
            (1, Some(0), true, RepeatMode::Off, true, true),
        ] {
            let queue = QueueState {
                total,
                current_position,
                ..Default::default()
            };
            let playback = PlaybackState {
                shuffle,
                repeat,
                ..Default::default()
            };
            assert_eq!(
                Navigation::availability(&queue, &playback),
                Navigation { previous, next }
            );
        }
    }
}
