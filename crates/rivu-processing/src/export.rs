use super::render::check_cancel;
use anyhow::{Context, Result, ensure};
use rivu_audio as audio;
use rivu_dsp::equalizer::iir::Equalizer;
use rivu_protocol::model::{AudioExportFormat, AudioExportRequest};
use std::{
    fs,
    io::{BufWriter, Seek, SeekFrom, Write},
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

/// Validate an absolute, unused export path and resolve its parent directory.
pub fn export_destination(destination: &Path) -> Result<PathBuf> {
    ensure!(
        destination.is_absolute(),
        "Export destination must be an absolute path"
    );
    ensure!(
        !destination.try_exists()?,
        "Export destination already exists; choose a new file"
    );
    let parent = fs::canonicalize(
        destination
            .parent()
            .context("Export destination has no parent")?,
    )?;
    ensure!(
        parent.is_dir(),
        "Export destination parent must be a directory"
    );
    Ok(parent.join(
        destination
            .file_name()
            .context("Export destination has no file name")?,
    ))
}

pub(super) fn prepare_encoded_export(
    source: &audio::PcmAudio,
    request: &AudioExportRequest,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64),
) -> Result<(tempfile::NamedTempFile, PathBuf)> {
    prepare_streaming_encoded_export(
        source.sample_rate(),
        source.layout(),
        request,
        cancel,
        |writer| {
            let channels = usize::from(source.channels());
            let total = source.frames();
            let mut position = 0;
            progress(0, total);
            while position < total {
                let block = source.frame_block(position);
                ensure!(
                    !block.is_empty(),
                    "Export PCM ended before its declared frame count"
                );
                writer.write_frames(block)?;
                position += (block.len() / channels) as u64;
                progress(position, total);
            }
            Ok(())
        },
    )
}

enum Sink<'a> {
    Wav(WavWriter<'a>),
    Encoded(audio::AudioEncoder),
}
impl Sink<'_> {
    fn write(&mut self, samples: &[f32]) -> Result<()> {
        match self {
            Self::Wav(writer) => writer.write(samples),
            Self::Encoded(encoder) => encoder.write(samples),
        }
    }
    fn finish(self) -> Result<()> {
        match self {
            Self::Wav(writer) => writer.finish(),
            Self::Encoded(mut encoder) => encoder.finish(),
        }
    }
}

pub(super) struct ExportWriter<'a> {
    sink: Sink<'a>,
    cancel: &'a AtomicBool,
    order: [usize; 32],
    channels: usize,
    reorder: bool,
    eq: Option<Equalizer>,
    converter: Option<audio::ExportConverter>,
    block: Vec<f32>,
    failed: bool,
}
impl ExportWriter<'_> {
    pub(super) fn write_frames(&mut self, samples: &[f32]) -> Result<()> {
        ensure!(!self.failed, "Export writer failed a previous block");
        self.failed = true;
        ensure!(
            samples.len().is_multiple_of(self.channels),
            "Export contains an incomplete interleaved frame"
        );
        for input in samples.chunks(8192 * self.channels) {
            check_cancel(self.cancel)?;
            let samples = if let Some(eq) = &mut self.eq {
                let block = &mut self.block[..input.len()];
                block.copy_from_slice(input);
                eq.process(block)?;
                // EQ channel targets refer to source order; reorder only afterwards.
                if self.reorder {
                    for frame in block.chunks_exact_mut(self.channels) {
                        let mut sorted = [0.0_f32; 32];
                        for (out, &index) in sorted.iter_mut().zip(&self.order[..self.channels]) {
                            *out = frame[index];
                        }
                        frame.copy_from_slice(&sorted[..self.channels]);
                    }
                }
                block
            } else if self.reorder {
                let block = &mut self.block[..input.len()];
                let order = &self.order[..self.channels];
                for (source, target) in input
                    .chunks_exact(self.channels)
                    .zip(block.chunks_exact_mut(self.channels))
                {
                    for (sample, &index) in target.iter_mut().zip(order) {
                        *sample = source[index];
                    }
                }
                block
            } else {
                input
            };
            if let Some(converter) = &mut self.converter {
                self.sink.write(converter.convert(samples)?)?;
            } else {
                self.sink.write(samples)?;
            }
        }
        check_cancel(self.cancel)?;
        self.failed = false;
        Ok(())
    }
    fn finish(mut self) -> Result<()> {
        ensure!(!self.failed, "Cannot publish audio after a failed block");
        if let Some(converter) = &mut self.converter {
            check_cancel(self.cancel)?;
            self.sink.write(converter.finish()?)?;
        }
        check_cancel(self.cancel)?;
        self.sink.finish()
    }
}

pub(super) fn prepare_streaming_encoded_export(
    sample_rate: u32,
    layout: &[audio::Channel],
    request: &AudioExportRequest,
    cancel: &AtomicBool,
    produce: impl FnOnce(&mut ExportWriter<'_>) -> Result<()>,
) -> Result<(tempfile::NamedTempFile, PathBuf)> {
    let destination = request.path.as_path();
    let canonical = export_destination(destination)?;
    ensure!(
        canonical == destination,
        "Export destination parent changed after admission"
    );
    check_cancel(cancel)?;
    ensure!(
        sample_rate > 0 && !layout.is_empty() && layout.len() <= 32,
        "Export requires a nonzero sample rate and a nonempty WAVE speaker layout"
    );
    let options = &request.encoding;
    options.validate()?;
    let input_mask = audio::Channel::validate_unique_layout(layout, "Export")?;
    let mut order = [0; 32];
    for (index, slot) in order[..layout.len()].iter_mut().enumerate() {
        *slot = index;
    }
    order[..layout.len()].sort_unstable_by_key(|&index| layout[index].standard_index());
    let rate = options.sample_rate.unwrap_or(sample_rate);
    let mask = match options.channels {
        Some(1) => 4,
        Some(2) => 3,
        _ => input_mask,
    };
    let channels = mask.count_ones() as u16;
    options.validate_stream(rate, channels)?;
    ensure!(
        rate.checked_mul(u32::from(channels) * 4).is_some(),
        "Export sample rate exceeds the WAVE byte-rate limit"
    );
    let converter = if sample_rate != rate || input_mask != mask {
        Some(audio::ExportConverter::new(
            sample_rate,
            u64::from(input_mask),
            rate,
            u64::from(mask),
        )?)
    } else {
        None
    };
    let eq = request
        .monitor_eq
        .as_ref()
        .map(|eq| Equalizer::new(eq, sample_rate, layout.len()))
        .transpose()?;
    let mut temporary = tempfile::NamedTempFile::new_in(
        canonical
            .parent()
            .context("Export destination has no parent")?,
    )?;
    let sink = if options.format == AudioExportFormat::Wav {
        Sink::Wav(WavWriter::new(
            temporary.as_file_mut(),
            rate,
            channels,
            mask,
            options.pcm_bits,
        )?)
    } else {
        // Give the encoder the already-owned inode via its descriptor.
        let descriptor =
            PathBuf::from(format!("/proc/self/fd/{}", temporary.as_file().as_raw_fd()));
        Sink::Encoded(audio::AudioEncoder::new(
            &descriptor,
            rate,
            u64::from(mask),
            options,
        )?)
    };
    let reorder = order[..layout.len()]
        .iter()
        .enumerate()
        .any(|(i, &index)| i != index);
    let capacity = if reorder || eq.is_some() {
        8192 * layout.len()
    } else {
        0
    };
    let mut writer = ExportWriter {
        sink,
        cancel,
        order,
        channels: layout.len(),
        reorder,
        eq,
        converter,
        block: vec![0.0; capacity],
        failed: false,
    };
    produce(&mut writer)?;
    writer.finish()?;
    check_cancel(cancel)?;
    Ok((temporary, canonical))
}

/// Stream PCM at its final offset and write the complete RIFF header before publication.
struct WavWriter<'a> {
    output: BufWriter<&'a mut fs::File>,
    header: [u8; 68],
    header_len: u32,
    data_len: u32,
    bits: u16,
    noise: audio::PcmDither,
}

impl<'a> WavWriter<'a> {
    fn new(file: &'a mut fs::File, rate: u32, channels: u16, mask: u32, bits: u16) -> Result<Self> {
        // 16-bit mono/stereo can use the compact PCM header if its layout is implicit.
        let extensible = bits != 16 || !matches!(mask, 3 | 4);
        let fmt_len = if extensible { 40_u32 } else { 16 };
        let data_header = 20 + fmt_len as usize;
        let header_len = 28 + fmt_len;
        let mut header = [0; 68];
        let block_align = channels * (bits / 8);
        let format_tag = if extensible { 0xfffe_u16 } else { 1 };
        header[..4].copy_from_slice(b"RIFF");
        header[8..16].copy_from_slice(b"WAVEfmt ");
        header[16..20].copy_from_slice(&fmt_len.to_le_bytes());
        header[20..22].copy_from_slice(&format_tag.to_le_bytes());
        header[22..24].copy_from_slice(&channels.to_le_bytes());
        header[24..28].copy_from_slice(&rate.to_le_bytes());
        header[28..32].copy_from_slice(&(rate * u32::from(block_align)).to_le_bytes());
        header[32..34].copy_from_slice(&block_align.to_le_bytes());
        header[34..36].copy_from_slice(&bits.to_le_bytes());
        if extensible {
            header[36..38].copy_from_slice(&22_u16.to_le_bytes());
            header[38..40].copy_from_slice(&bits.to_le_bytes());
            header[40..44].copy_from_slice(&mask.to_le_bytes());
            // KSDATAFORMAT_SUBTYPE_PCM (1) or IEEE_FLOAT (3).
            let subtype = if bits == 32 { 3 } else { 1 };
            header[44..60].copy_from_slice(&[
                subtype, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113,
            ]);
        }
        header[data_header..data_header + 4].copy_from_slice(b"data");
        file.seek(SeekFrom::Start(u64::from(header_len)))?;
        Ok(Self {
            output: BufWriter::new(file),
            header,
            header_len,
            data_len: 0,
            bits,
            noise: audio::PcmDither::default(),
        })
    }

    fn write(&mut self, samples: &[f32]) -> Result<()> {
        let bytes = u32::from(self.bits / 8);
        // Reserve RIFF overhead and the possible terminal data pad before writing.
        let max_data = (u32::MAX - (self.header_len - 8)) & !1;
        ensure!(
            samples.len() <= ((max_data - self.data_len) / bytes) as usize,
            "Export exceeds the RIFF/WAVE size limit"
        );
        if self.bits == 32 {
            ensure!(
                samples.iter().all(|sample| sample.is_finite()),
                "Export contains a non-finite sample"
            );
            for &sample in samples {
                self.output.write_all(&sample.to_le_bytes())?;
            }
        } else {
            audio::validate_full_scale(samples)?;
            for &sample in samples {
                let sample = self.noise.quantize(sample, self.bits);
                self.output
                    .write_all(&sample.to_le_bytes()[..bytes as usize])?;
            }
        }
        self.data_len += samples.len() as u32 * bytes;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        let padding = self.data_len & 1;
        if padding != 0 {
            self.output.write_all(&[0])?;
        }
        self.output.flush()?;
        let riff_len = self.header_len - 8 + self.data_len + padding;
        let end = self.header_len as usize;
        self.header[4..8].copy_from_slice(&riff_len.to_le_bytes());
        self.header[end - 4..end].copy_from_slice(&self.data_len.to_le_bytes());
        self.output.get_mut().write_all_at(&self.header[..end], 0)?;
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn wav_request(path: &Path, pcm_bits: u16) -> AudioExportRequest {
    AudioExportRequest {
        source: rivu_protocol::model::AudioExportSource::Original { track_id: 1 },
        path: path.to_owned(),
        monitor_eq: None,
        encoding: rivu_protocol::model::AudioExportEncoding {
            pcm_bits,
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    use std::sync::atomic::Ordering;

    #[test]
    fn streaming_blocks_reorder_speakers_without_changing_frames() {
        use audio::Channel::{FrontLeft, FrontRight, TopRearRight};

        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("stream.wav");
        let cancel = AtomicBool::new(false);
        let (temporary, canonical) = prepare_streaming_encoded_export(
            48_000,
            &[TopRearRight, FrontRight, FrontLeft],
            &request(&destination, 32),
            &cancel,
            |writer| {
                writer.write_frames(&[])?;
                writer.write_frames(&[3.0, 2.0, 1.0])?;
                writer.write_frames(&[6.0, 5.0, 4.0, 9.0, 8.0, 7.0])
            },
        )
        .unwrap();
        assert_eq!(canonical, destination);
        assert!(!destination.exists());
        let mut reader = hound::WavReader::open(temporary.path()).unwrap();
        assert_eq!(reader.spec().sample_rate, 48_000);
        assert_eq!(reader.spec().channels, 3);
        assert_eq!(reader.spec().bits_per_sample, 32);
        assert_eq!(reader.spec().sample_format, hound::SampleFormat::Float);
        assert_eq!(reader.duration(), 3);
        assert_eq!(
            reader
                .samples::<f32>()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0]
        );
        let bytes = fs::read(temporary.path()).unwrap();
        assert_eq!(&bytes[40..44], &((1_u32 << 17) | 3).to_le_bytes());
    }

    #[test]
    fn streaming_failures_remove_unpublished_files() {
        use audio::Channel::{FrontLeft, FrontRight};

        #[track_caller]
        fn assert_failed(
            destination: &Path,
            cancel: &AtomicBool,
            produce: impl FnOnce(&mut ExportWriter<'_>) -> Result<()>,
        ) {
            assert!(
                prepare_streaming_encoded_export(
                    48_000,
                    &[FrontLeft, FrontRight],
                    &request(destination, 32),
                    cancel,
                    produce,
                )
                .is_err()
            );
            assert_eq!(
                fs::read_dir(destination.parent().unwrap()).unwrap().count(),
                0
            );
        }

        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("failed.wav");
        let cancel = AtomicBool::new(false);
        for samples in [&[0.0][..], &[0.0, f32::NAN], &[f32::INFINITY, 0.0]] {
            assert_failed(&destination, &cancel, |writer| writer.write_frames(samples));
        }
        // A producer cannot accidentally hide a failed write and publish its prefix.
        assert_failed(&destination, &cancel, |writer| {
            writer.write_frames(&[0.0, 0.0])?;
            assert!(writer.write_frames(&[f32::NAN, 0.0]).is_err());
            Ok(())
        });
        assert_failed(&destination, &cancel, |writer| {
            writer.write_frames(&[0.0, 0.0])?;
            bail!("deterministic producer failure")
        });
        assert_failed(&destination, &cancel, |writer| {
            writer.write_frames(&[0.0, 0.0])?;
            cancel.store(true, Ordering::Release);
            Ok(())
        });
    }

    #[test]
    fn invalid_stream_formats_never_invoke_the_producer() {
        use audio::Channel::{FrontLeft, FrontRight};

        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("invalid.wav");
        let cancel = AtomicBool::new(false);
        for (rate, layout) in [
            (0, &[FrontLeft][..]),
            (48_000, &[]),
            (48_000, &[FrontLeft, FrontLeft]),
            (u32::MAX, &[FrontLeft, FrontRight]),
        ] {
            let result = prepare_streaming_encoded_export(
                rate,
                layout,
                &request(&destination, 32),
                &cancel,
                |_| panic!("invalid stream reached producer"),
            );
            assert!(result.is_err());
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        }
    }

    use super::wav_request as request;

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn resampled_wav_finalization_preserves_empty_and_short_sources() {
        // The WAV path needs only the runtime resampler, not any optional encoder.
        if audio::ExportConverter::new(44_100, 4, 48_000, 4).is_err() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("resampled.wav");
        let cancel = AtomicBool::new(false);
        for (input_rate, output_rate) in [(44_100, 48_000), (48_000, 44_100)] {
            let mut request = request(&destination, 32);
            request.encoding.sample_rate = Some(output_rate);
            for frames in [0, 1, 8193] {
                let source = vec![0.125; frames];
                let (temporary, _) = prepare_streaming_encoded_export(
                    input_rate,
                    &[audio::Channel::FrontCenter],
                    &request,
                    &cancel,
                    |writer| writer.write_frames(&source),
                )
                .unwrap();
                let mut reader = hound::WavReader::open(temporary.path()).unwrap();
                let target =
                    (frames as u64 * u64::from(output_rate)).div_ceil(u64::from(input_rate));
                assert_eq!(u64::from(reader.duration()), target);
                assert_eq!(reader.spec().sample_rate, output_rate);
                let samples = reader
                    .samples::<f32>()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                assert_eq!(samples.is_empty(), frames == 0);
                assert!(samples.iter().all(|sample| (sample - 0.125).abs() < 1e-5));
                assert!(!destination.exists());
            }
        }
    }

    #[test]
    fn pcm24_wav_aligns_data_without_counting_padding_as_pcm() {
        use audio::Channel::{FrontCenter, FrontLeft, FrontRight};

        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("pcm24.wav");
        let cancel = AtomicBool::new(false);
        for layout in [
            &[FrontCenter][..],
            &[FrontLeft, FrontRight],
            &[FrontLeft, FrontRight, FrontCenter],
        ] {
            for frames in [0, 1, 2, 48_001] {
                let samples = vec![0.0; frames * layout.len()];
                let request = request(&destination, 24);
                let (temporary, _) =
                    prepare_streaming_encoded_export(48_000, layout, &request, &cancel, |writer| {
                        writer.write_frames(&samples)
                    })
                    .unwrap();
                let bytes = fs::read(temporary.path()).unwrap();
                let size = |offset| {
                    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize
                };
                assert_eq!(size(4) + 8, bytes.len());
                let data = 20 + size(16);
                assert_eq!(&bytes[data..data + 4], b"data");
                let pcm_bytes = samples.len() * 3;
                assert_eq!(size(data + 4), pcm_bytes);
                assert_eq!(bytes.len(), data + 8 + pcm_bytes + (pcm_bytes & 1));
                if pcm_bytes & 1 != 0 {
                    assert_eq!(bytes.last(), Some(&0));
                }
                let reader = hound::WavReader::open(temporary.path()).unwrap();
                assert_eq!(reader.duration(), frames as u32);
            }
        }
    }

    #[test]
    fn integer_wav_dither_is_block_invariant_and_rejects_overload() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("integer.wav");
        let cancel = AtomicBool::new(false);
        let source = vec![0.00001_f32; 32771];
        for bits in [16, 24] {
            let request = request(&destination, bits);
            let render = |chunks: usize| {
                let (temporary, _) = prepare_streaming_encoded_export(
                    48_000,
                    &[audio::Channel::FrontCenter],
                    &request,
                    &cancel,
                    |writer| {
                        for chunk in source.chunks(chunks) {
                            writer.write_frames(chunk)?;
                        }
                        Ok(())
                    },
                )
                .unwrap();
                let mut reader = hound::WavReader::open(temporary.path()).unwrap();
                assert_eq!(reader.spec().bits_per_sample, bits);
                assert_eq!(reader.duration(), source.len() as u32);
                reader
                    .samples::<i32>()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            };
            let one = render(source.len());
            assert_eq!(one, render(37));
            let scale = (1_u32 << (bits - 1)) as f64;
            assert!(
                one.iter()
                    .zip(&source)
                    .all(|(&q, &s)| (f64::from(q) / scale - f64::from(s)).abs() <= 1.5 / scale)
            );
            let mean = one
                .iter()
                .map(|&q| f64::from(q) / scale - f64::from(source[0]))
                .sum::<f64>()
                / one.len() as f64;
            assert!(mean.abs() < 0.02 / scale);
            assert!(
                prepare_streaming_encoded_export(
                    48_000,
                    &[audio::Channel::FrontCenter],
                    &request,
                    &cancel,
                    |writer| writer.write_frames(&[1.25])
                )
                .is_err()
            );
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn integer_export_saturates_up_to_full_scale_and_rejects_beyond() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("peak.wav");
        let request = request(&destination, 16);
        let cancel = AtomicBool::new(false);
        // A 24-bit source peak lies between the highest 16-bit code and full scale.
        let peak_24 = 8_388_607.0_f32 / 8_388_608.0;
        let source: Vec<f32> = [peak_24, 1.0, -1.0].repeat(1024);
        let export = |samples: &[f32]| {
            prepare_streaming_encoded_export(
                48_000,
                &[audio::Channel::FrontCenter],
                &request,
                &cancel,
                |writer| writer.write_frames(samples),
            )
        };
        let (temporary, _) = export(&source).unwrap();
        let samples = hound::WavReader::open(temporary.path())
            .unwrap()
            .samples::<i16>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        for &[peak, full, negative] in samples.as_chunks::<3>().0 {
            assert_eq!([peak, full], [i16::MAX; 2]);
            assert!(negative <= i16::MIN + 1);
        }
        drop(temporary);
        assert!(export(&[1.0 + f32::EPSILON]).is_err());
        assert!(export(&[-1.0 - f32::EPSILON]).is_err());
    }

    #[test]
    fn integer_mono_nonstandard_speaker_is_not_relabelled() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("lfe.wav");
        let request = request(&destination, 16);
        let (temporary, _) = prepare_streaming_encoded_export(
            48_000,
            &[audio::Channel::Lfe],
            &request,
            &AtomicBool::new(false),
            |writer| writer.write_frames(&[0.125; 4097]),
        )
        .unwrap();
        let bytes = fs::read(temporary.path()).unwrap();
        assert_eq!(&bytes[40..44], &8_u32.to_le_bytes());
        let mut reader = hound::WavReader::open(temporary.path()).unwrap();
        assert_eq!(reader.duration(), 4097);
        assert!(
            reader
                .samples::<i16>()
                .all(|s| (s.unwrap() - 4096).abs() <= 1)
        );
    }

    #[test]
    fn monitor_snapshot_is_applied_exactly_once_and_float_peaks_survive() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("eq.wav");
        let mut request = request(&destination, 32);
        let eq = rivu_dsp::equalizer::config::EqualizerConfig {
            enabled: true,
            output_gain_db: 6.0,
            ..Default::default()
        };
        request.monitor_eq = Some(eq.clone());
        let input = [0.75; 400];
        let mut expected = input;
        Equalizer::new(&eq, 48_000, 1)
            .unwrap()
            .process(&mut expected)
            .unwrap();
        let (temporary, _) = prepare_streaming_encoded_export(
            48_000,
            &[audio::Channel::FrontCenter],
            &request,
            &AtomicBool::new(false),
            |writer| {
                for chunk in input.chunks(31) {
                    writer.write_frames(chunk)?;
                }
                Ok(())
            },
        )
        .unwrap();
        let mut reader = hound::WavReader::open(temporary.path()).unwrap();
        let actual = reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(actual, expected);
        assert!(actual.iter().any(|s| *s > 1.0));
    }

    #[test]
    fn codec_constraints_require_explicit_conversion_before_production() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("encoded.opus");
        let mut request = request(&destination, 32);
        request.encoding.format = AudioExportFormat::Opus;
        let error = prepare_streaming_encoded_export(
            44_100,
            &[audio::Channel::FrontCenter],
            &request,
            &AtomicBool::new(false),
            |_| panic!("invalid conversion reached producer"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("explicitly select 48000"));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

#[cfg(all(test, feature = "ffmpeg"))]
#[test]
fn encoded_export_cancellation_discards_every_unpublished_file() {
    use std::sync::atomic::Ordering;
    for format in [
        AudioExportFormat::Flac,
        AudioExportFormat::Opus,
        AudioExportFormat::Mp3,
    ] {
        if !audio::export_encoder_available(format) {
            continue;
        }
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("cancelled.audio");
        let mut request = wav_request(&destination, 24);
        request.encoding.format = format;
        let cancel = AtomicBool::new(false);
        let mut wrote = false;
        let error = prepare_streaming_encoded_export(
            48_000,
            &[audio::Channel::FrontCenter],
            &request,
            &cancel,
            |writer| {
                writer.write_frames(&[0.125; 8192])?;
                wrote = true;
                cancel.store(true, Ordering::Release);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            wrote,
            "{format:?} failed before the post-write cancellation"
        );
        assert_eq!(error.to_string(), "Processing cancelled", "{format:?}");
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
