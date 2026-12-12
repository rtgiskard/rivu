//! Speaker positions, lossless device mapping, and logical analysis downmix.

use anyhow::{Result, bail};

macro_rules! define_channels {
    ($($variant:ident = $index:literal => $short:literal),+ $(,)?) => {
        #[repr(u8)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Channel {
            $($variant = $index,)+
        }

        impl Channel {
            /// All standard speakers in `standard_index` order (`0..18`).
            pub const ALL: [Self; 18] = [$(Self::$variant,)+];

            /// Speaker abbreviation shared by source diagnostics and output negotiation.
            pub(crate) fn short_name(self) -> &'static str {
                match self {
                    $(Self::$variant => $short,)+
                }
            }
        }
    };
}

define_channels! {
    FrontLeft = 0 => "FL",
    FrontRight = 1 => "FR",
    FrontCenter = 2 => "FC",
    Lfe = 3 => "LFE",
    RearLeft = 4 => "RL",
    RearRight = 5 => "RR",
    FrontLeftCenter = 6 => "FLC",
    FrontRightCenter = 7 => "FRC",
    RearCenter = 8 => "RC",
    SideLeft = 9 => "SL",
    SideRight = 10 => "SR",
    TopCenter = 11 => "TC",
    TopFrontLeft = 12 => "TFL",
    TopFrontCenter = 13 => "TFC",
    TopFrontRight = 14 => "TFR",
    TopRearLeft = 15 => "TRL",
    TopRearCenter = 16 => "TRC",
    TopRearRight = 17 => "TRR",
}

impl Channel {
    /// WAVE speaker-mask bit index, also shared by FFmpeg's first 18 AVChannel IDs.
    pub fn standard_index(self) -> u32 {
        u32::from(self as u8)
    }

    /// Resolves a standard speaker bit without guessing from the channel count.
    pub fn from_standard_index(index: u32) -> Option<Self> {
        Self::ALL.get(index as usize).copied()
    }

    /// Reject duplicate speakers and return the combined WAVE speaker bitmask.
    pub fn validate_unique_layout(layout: &[Self], context: &str) -> Result<u32> {
        let mut mask = 0_u32;
        for &channel in layout {
            let bit = 1_u32 << channel.standard_index();
            if mask & bit != 0 {
                bail!("{context} has a duplicate speaker: {channel:?}");
            }
            mask |= bit;
        }
        Ok(mask)
    }
}

pub(super) fn mapping(source: &[Channel], device: &[Channel]) -> Result<Vec<Option<usize>>> {
    if source.is_empty() || device.is_empty() {
        bail!("Empty source or device speaker layout");
    }
    Channel::validate_unique_layout(source, "Source")?;
    Channel::validate_unique_layout(device, "Device")?;
    // Preserve the established mono-on-stereo behavior, explicitly duplicating
    // a single center signal. No multichannel signal is ever downmixed here.
    if source == [Channel::FrontCenter]
        && (device == [Channel::FrontLeft, Channel::FrontRight]
            || device == [Channel::FrontRight, Channel::FrontLeft])
    {
        return Ok(vec![Some(0), Some(0)]);
    }
    for channel in source {
        if !device.contains(channel) {
            bail!(
                "Device layout {device:?} lacks source speaker {channel:?} (source {source:?}); refusing downmix"
            );
        }
    }
    Ok(device
        .iter()
        .map(|channel| source.iter().position(|s| s == channel))
        .collect())
}

// Test observers fold native PCM on the reader side; playback preserves speakers.
#[cfg(test)]
pub(super) fn analysis_weights(layout: &[Channel]) -> Vec<[f32; 2]> {
    rivu_dsp::channels::analysis_weights(layout.iter().map(|channel| channel.standard_index()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Channel::*;

    #[test]
    fn standard_speaker_bits_round_trip_without_count_inference() {
        for index in 0..18 {
            let speaker = Channel::from_standard_index(index).unwrap();
            assert_eq!(speaker.standard_index(), index);
        }
        assert_eq!(Channel::from_standard_index(18), None);
        assert_eq!(Channel::from_standard_index(u32::MAX), None);
    }

    #[test]
    fn analysis_downmix_is_normalized_and_independent_of_speaker_mapping() {
        let layout = [FrontLeft, FrontRight, FrontCenter, Lfe, SideLeft, SideRight];
        let weights = analysis_weights(&layout);
        assert_eq!(weights[0], [0.25, 0.0]);
        assert_eq!(weights[1], [0.0, 0.25]);
        assert_eq!(weights[2], [0.25, 0.25]);
        assert_eq!(weights[3], [0.25, 0.25]);
        assert_eq!(weights[4], [0.25, 0.0]);
        assert_eq!(weights[5], [0.0, 0.25]);
        assert!(mapping(&layout, &[FrontLeft, FrontRight]).is_err());
        assert_eq!(analysis_weights(&[FrontCenter]), [[1.0, 1.0]]);
        assert_eq!(analysis_weights(&[FrontLeft]), [[1.0, 0.0]]);
        assert!(analysis_weights(&[]).is_empty());
    }

    #[test]
    fn mapping_preserves_every_speaker_and_never_guesses_from_count() {
        for source in [
            vec![FrontLeft, FrontRight, FrontCenter, Lfe, RearLeft, RearRight],
            vec![
                FrontLeft,
                FrontRight,
                FrontCenter,
                Lfe,
                RearCenter,
                SideLeft,
                SideRight,
            ],
            vec![
                FrontLeft,
                FrontRight,
                FrontCenter,
                Lfe,
                RearLeft,
                RearRight,
                SideLeft,
                SideRight,
            ],
        ] {
            let mut device = source.clone();
            device.rotate_left(2);
            let map = mapping(&source, &device).unwrap();
            for (destination, index) in map.iter().enumerate() {
                assert_eq!(source[index.unwrap()], device[destination]);
            }
        }
        assert!(
            mapping(
                &[
                    FrontLeft,
                    FrontRight,
                    FrontCenter,
                    Lfe,
                    RearCenter,
                    SideLeft,
                    SideRight
                ],
                &[
                    FrontLeft,
                    FrontRight,
                    FrontCenter,
                    Lfe,
                    RearLeft,
                    RearRight,
                    TopCenter
                ]
            )
            .is_err()
        );
        assert!(mapping(&[FrontLeft, FrontRight, Lfe], &[FrontLeft, FrontRight]).is_err());
        assert_eq!(
            mapping(&[FrontCenter], &[FrontLeft, FrontRight]).unwrap(),
            [Some(0), Some(0)]
        );
        assert_eq!(
            mapping(&[FrontCenter], &[FrontRight, FrontLeft]).unwrap(),
            [Some(0), Some(0)]
        );
    }
}
