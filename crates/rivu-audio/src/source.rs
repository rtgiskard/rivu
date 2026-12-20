//! Container probing, decoding, seeking, and packet-accurate native-channel samples.

mod file_loader;
#[cfg(feature = "midi")]
mod midi;
mod vorbis_timing;

pub(super) use file_loader::{FileLoad, FileLoader};
use vorbis_timing::VorbisTiming;

use super::{
    BYTES_PER_MEBIBYTE, Channel, MediaInfo,
    bitrate::{self, PacketStats},
};
use anyhow::{Context, Result, anyhow, bail};
use rivu_format::decoder_hint::DecoderHint;
use rivu_metadata::{Tags, read_playback_peak, read_playback_tags};
use rivu_protocol::audio::SourceIdentity;
use rivu_utils::regular_file::RegularFile;
use std::{
    fs::File,
    io::Seek,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::{
    core::{
        audio::{
            Audio, AudioSlice, ChannelLabel, Channels, GenericAudioBufferRef, Position,
            conv::FromSample, sample::Sample,
        },
        codecs::{
            CodecParameters,
            audio::{
                AudioCodecParameters, AudioDecoder, AudioDecoderOptions, CODEC_ID_NULL_AUDIO,
                well_known::{CODEC_ID_OPUS, CODEC_ID_VORBIS},
            },
        },
        formats::{
            FormatOptions, FormatReader, SeekMode, SeekTo, Track, TrackType, probe::Hint,
            well_known::FORMAT_ID_WAVE,
        },
        io::{MediaSourceStream, MediaSourceStreamOptions},
        meta::MetadataOptions,
        units::{Time, TimeBase},
    },
    default::{get_codecs, get_probe},
};

const PROBE_BUFFER_LEN: usize = 2 * BYTES_PER_MEBIBYTE;
pub(super) const DECODE_WORK_BUDGET: usize = 64;
// These bound this crate's PCM conversion, not allocations/work inside a codec.
// Retain larger legal codec blocks in the decoder and expose finite fragments.
const PCM_CHUNK_BYTES: usize = 256 * 1024;
const PCM_CHUNK_FRAMES: usize = 16_384;

pub(super) fn pcm_chunk_frames(channels: usize) -> Result<usize> {
    let frame_bytes = channels
        .checked_mul(std::mem::size_of::<f32>())
        .filter(|bytes| *bytes != 0 && *bytes <= PCM_CHUNK_BYTES)
        .context("Decoded PCM frame exceeds conversion byte budget")?;
    Ok(PCM_CHUNK_FRAMES.min(PCM_CHUNK_BYTES / frame_bytes))
}

pub(super) fn reserve_pcm(output: &mut Vec<f32>, frames: usize, channels: usize) -> Result<usize> {
    let samples = frames
        .checked_mul(channels)
        .filter(|samples| *samples <= PCM_CHUNK_BYTES / std::mem::size_of::<f32>())
        .context("Decoded PCM fragment exceeds conversion byte budget")?;
    output.clear();
    output
        .try_reserve_exact(samples)
        .context("Allocating PCM conversion fragment")?;
    Ok(samples)
}

/// Share one admission budget across probing and all later metadata revisions.
/// Native audio reads never retain embedded pictures.
fn metadata_budget() -> symphonia_metadata::budget::MetadataBudget {
    use symphonia::core::common::Limit;
    symphonia_metadata::budget::MetadataBudget::new(
        MetadataOptions::default().limit_visual_bytes(Limit::Maximum(0)),
    )
}

/// Capture the content version of an already admitted ordinary file.
pub fn source_identity(file: &File) -> Result<SourceIdentity> {
    let metadata = file.metadata().map_err(source_io_error)?;
    if !metadata.is_file() {
        return Err(anyhow!("Audio source is not an ordinary file").context(SourceFailure));
    }
    Ok(source_identity_from_metadata(&metadata))
}

/// Convert an existing metadata snapshot without opening or refreshing a path.
pub fn source_identity_from_metadata(metadata: &std::fs::Metadata) -> SourceIdentity {
    let stamp = rivu_utils::regular_file::FileStamp::from_metadata(metadata);
    SourceIdentity::File {
        device: stamp.device,
        inode: stamp.inode,
        len: stamp.len,
        modified: stamp.modified,
        changed: stamp.changed,
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum DecodeStep<T> {
    Frames(T),
    Yield,
    Eof,
}

/// One admitted PCM span. Position counts PCM frames, independent of media PTS.
#[derive(Debug, PartialEq)]
pub(super) struct PcmSpan<'a> {
    pub(super) samples: &'a [f32],
    pub(super) media_start: f64,
    pub(super) position: u64,
    pub(super) discontinuity: bool,
}

/// Backend timing for one converted codec-block fragment, before normalization.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FrameTiming {
    pub(super) timestamp: f64,
    pub(super) represented: u64,
    pub(super) trim: f64,
    pub(super) offset: usize,
}

fn native_error(error: SymphoniaError) -> anyhow::Error {
    match error {
        SymphoniaError::Unsupported(message) => anyhow!(UnsupportedNative(message.to_string())),
        error => error.into(),
    }
}

#[derive(Debug)]
pub(super) struct SourceFailure;

impl std::fmt::Display for SourceFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Audio source failed")
    }
}

impl std::error::Error for SourceFailure {}

fn is_source_io_error(error: &std::io::Error) -> bool {
    // Only failures attributable to the selected file. Transient, resource,
    // argument and unknown statuses are engine failures and must not skip.
    match error.raw_os_error() {
        Some(code) => matches!(
            code,
            libc::ENOENT
                | libc::EACCES
                | libc::EPERM
                | libc::EIO
                | libc::ENXIO
                | libc::ENODEV
                | libc::ESTALE
                | libc::EISDIR
                | libc::ELOOP
                | libc::ENAMETOOLONG
                | libc::ENOTDIR
        ),
        None => matches!(
            error.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::PermissionDenied
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::InvalidData
                // Regular-file admission rejects non-regular objects with this kind.
                | std::io::ErrorKind::InvalidInput
        ),
    }
}

pub(super) fn source_io_error(error: std::io::Error) -> anyhow::Error {
    if is_source_io_error(&error) {
        anyhow::Error::new(error).context(SourceFailure)
    } else {
        error.into()
    }
}

pub(super) fn is_source_failure(error: &anyhow::Error) -> bool {
    if error.is::<SourceFailure>() || error.is::<UnsupportedNative>() {
        return true;
    }
    if let Some(error) = error.downcast_ref::<SymphoniaError>() {
        return match error {
            SymphoniaError::IoError(error) => is_source_io_error(error),
            SymphoniaError::DecodeError(_)
            | SymphoniaError::SeekError(_)
            | SymphoniaError::Unsupported(_)
            | SymphoniaError::LimitError(_)
            // Unhandled demuxer resets, e.g. chained Ogg physical streams.
            | SymphoniaError::ResetRequired => true,
            _ => false,
        };
    }
    error
        .downcast_ref::<opus::Error>()
        .is_some_and(|error| error.code() == opus::ErrorCode::InvalidPacket)
}

pub(super) fn check_cancelled(cancelled: Option<&AtomicBool>) -> Result<()> {
    if cancelled.is_some_and(|cancelled| cancelled.load(Ordering::Relaxed)) {
        bail!("Audio render cancelled");
    }
    Ok(())
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioBackend {
    Native,
    Ffmpeg,
}

impl std::fmt::Display for AudioBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Native => "native",
            Self::Ffmpeg => "ffmpeg",
        })
    }
}

pub struct ProbeResult {
    pub info: MediaInfo,
    pub probe_backend: AudioBackend,
    pub decoder_backend: AudioBackend,
    /// Native WAVE admission that did not run the enabled FFmpeg inspection.
    pub native_wave_without_ffmpeg_inspection: bool,
}

pub fn probe(path: &Path, ffmpeg_enabled: bool) -> Result<MediaInfo> {
    probe_path(path, ffmpeg_enabled, None).map(|result| result.info)
}

/// Probe metadata while observing job cancellation between decoder work rounds.
pub fn probe_with_cancel(
    path: &Path,
    ffmpeg_enabled: bool,
    cancelled: &AtomicBool,
) -> Result<MediaInfo> {
    probe_path(path, ffmpeg_enabled, Some(cancelled)).map(|result| result.info)
}

/// Probe the already opened object without looking up its original path again.
pub fn probe_file(path: &Path, file: File, ffmpeg_enabled: bool) -> Result<MediaInfo> {
    let file = RegularFile::from_file(file).map_err(source_io_error)?;
    probe_regular_file_details(path, file, ffmpeg_enabled).map(|result| result.info)
}

/// Probe an admitted descriptor from byte zero and report both backends.
pub fn probe_regular_file_details(
    path: &Path,
    file: RegularFile,
    ffmpeg_enabled: bool,
) -> Result<ProbeResult> {
    file.as_file()
        .rewind()
        .context("Rewinding audio source for probing")?;
    probe_open_file(path, file, ffmpeg_enabled, None)
}

pub fn probe_details(path: &Path, ffmpeg_enabled: bool, enhanced: bool) -> Result<ProbeResult> {
    if enhanced {
        super::ffmpeg::ensure_loaded().context("FFmpeg enhanced probing is unavailable")?;
    }
    probe_path(path, ffmpeg_enabled || enhanced, None)
}

fn probe_path(
    path: &Path,
    ffmpeg_enabled: bool,
    cancelled: Option<&AtomicBool>,
) -> Result<ProbeResult> {
    check_cancelled(cancelled)?;
    let file = RegularFile::open(path).map_err(source_io_error)?;
    probe_open_file(path, file, ffmpeg_enabled, cancelled)
}

fn probe_open_file(
    path: &Path,
    file: RegularFile,
    ffmpeg_enabled: bool,
    cancelled: Option<&AtomicBool>,
) -> Result<ProbeResult> {
    #[cfg(feature = "midi")]
    if midi::recognizes(file.as_file()).map_err(source_io_error)? {
        return Ok(ProbeResult {
            probe_backend: AudioBackend::Native,
            decoder_backend: AudioBackend::Native,
            native_wave_without_ffmpeg_inspection: false,
            info: midi::probe(file, path, cancelled)?,
        });
    }
    let source = Source::open_encoded_unprimed(
        path,
        file,
        PROBE_BUFFER_LEN,
        DecoderHint::Auto,
        ffmpeg_enabled,
        SourceMetadata::Descriptive,
        cancelled,
    )?
    .prime(SourceSelection::default(), cancelled)?;
    let decoder_backend = if source.uses_ffmpeg() {
        AudioBackend::Ffmpeg
    } else {
        AudioBackend::Native
    };
    let native_wave_without_ffmpeg_inspection =
        matches!(source.probe_backend, AudioBackend::Native)
            && source
                .format
                .as_ref()
                .is_some_and(|format| format.format_info().format == FORMAT_ID_WAVE);
    Ok(ProbeResult {
        probe_backend: source.probe_backend,
        decoder_backend,
        native_wave_without_ffmpeg_inspection,
        info: source.info,
    })
}

fn seconds(time: Time) -> f64 {
    time.as_secs_f64()
}
fn trim_sample_count(base: TimeBase, ticks: u64, rate: u32) -> Option<u64> {
    let scaled = u128::from(ticks) * u128::from(base.numer.get()) * u128::from(rate);
    let denominator = u128::from(base.denom.get());
    u64::try_from((scaled + denominator / 2) / denominator).ok()
}

/// Whether packet durations count PCM frames exactly, which only a
/// sample-period time base guarantees.
fn counts_frames(base: TimeBase, rate: u32) -> bool {
    base.numer.get() == 1 && base.denom.get() == rate
}

fn decoded_span(
    frames: usize,
    leading: u64,
    trailing: u64,
    valid: Option<u64>,
) -> std::ops::Range<usize> {
    let start = usize::try_from(leading).unwrap_or(usize::MAX).min(frames);
    let mut end = frames
        - usize::try_from(trailing)
            .unwrap_or(usize::MAX)
            .min(frames - start);
    if let Some(valid) = valid {
        end = end.min(start.saturating_add(usize::try_from(valid).unwrap_or(usize::MAX)));
    }
    start..end
}

fn duration(track: &Track, rate: u32) -> Option<f64> {
    if let (Some(duration), Some(base)) = (track.duration, track.time_base) {
        return base.calc_duration(duration).map(seconds);
    }
    track.num_frames.map(|frames| frames as f64 / rate as f64)
}

fn native_seek_anchor(anchor: f64, first: f64, end: Option<f64>, rate: u32) -> f64 {
    let anchor = match end.filter(|end| anchor >= *end) {
        Some(end) => (end - 1.0 / f64::from(rate)).max(0.0),
        None => anchor,
    };
    // A duration estimate is not authority to seek below the encoded origin.
    anchor.max(first)
}

fn pcm_bitrate(params: &AudioCodecParameters) -> Option<u64> {
    use symphonia::core::codecs::audio::well_known as codec;

    // Encoded sample width, not decoded precision (e.g. G.711 decodes to 16 bits).
    // Symphonia 0.6 has no compressed-stream bitrate in AudioCodecParameters.
    let bits = match params.codec {
        codec::CODEC_ID_PCM_S8
        | codec::CODEC_ID_PCM_U8
        | codec::CODEC_ID_PCM_ALAW
        | codec::CODEC_ID_PCM_MULAW => 8_u64,
        codec::CODEC_ID_PCM_S16LE
        | codec::CODEC_ID_PCM_S16BE
        | codec::CODEC_ID_PCM_U16LE
        | codec::CODEC_ID_PCM_U16BE => 16,
        codec::CODEC_ID_PCM_S24LE
        | codec::CODEC_ID_PCM_S24BE
        | codec::CODEC_ID_PCM_U24LE
        | codec::CODEC_ID_PCM_U24BE => 24,
        codec::CODEC_ID_PCM_S32LE
        | codec::CODEC_ID_PCM_S32BE
        | codec::CODEC_ID_PCM_U32LE
        | codec::CODEC_ID_PCM_U32BE
        | codec::CODEC_ID_PCM_F32LE
        | codec::CODEC_ID_PCM_F32BE => 32,
        codec::CODEC_ID_PCM_F64LE | codec::CODEC_ID_PCM_F64BE => 64,
        _ => return None,
    };
    bits.checked_mul(u64::from(params.sample_rate?))?
        .checked_mul(params.channels.as_ref()?.count() as u64)
        .filter(|bitrate| *bitrate > 0)
}

fn source_bits_per_sample(params: &AudioCodecParameters) -> Option<u32> {
    use symphonia::core::codecs::audio::well_known as codec;

    let lossless = matches!(
        params.codec,
        codec::CODEC_ID_FLAC
            | codec::CODEC_ID_ALAC
            | codec::CODEC_ID_WAVPACK
            | codec::CODEC_ID_MONKEYS_AUDIO
            | codec::CODEC_ID_TTA
    );
    if pcm_bitrate(params).is_some() || lossless {
        params.bits_per_sample.filter(|bits| *bits > 0)
    } else {
        None
    }
}

struct OpusDecoder {
    decoder: opus::Decoder,
    samples: Vec<f32>,
    channels: usize,
}
enum Decode {
    Native(Box<dyn AudioDecoder>),
    Opus(OpusDecoder),
    Ffmpeg(Box<super::ffmpeg::Decoder>),
    Memory {
        pcm: super::PcmAudio,
        // Empty before the first read or after a seek; end is the next read position.
        block: Range<u64>,
    },
    #[cfg(feature = "midi")]
    Midi(Box<midi::MidiSource>),
}

impl Decode {
    fn samples<'a>(&'a self, buffer: &'a [f32]) -> &'a [f32] {
        match self {
            Self::Memory { pcm, block } if !block.is_empty() => pcm.frame_block(block.start),
            Self::Memory { .. } => &[],
            _ => buffer,
        }
    }
}

fn decoder(params: &AudioCodecParameters) -> Result<Decode> {
    if params.codec != CODEC_ID_OPUS {
        return Ok(Decode::Native(get_codecs().make_audio_decoder(
            params,
            &AudioDecoderOptions::default().gapless(params.codec != CODEC_ID_VORBIS),
        )?));
    }
    let head = params
        .extra_data
        .as_deref()
        .context("Opus stream has no identification header")
        .context(SourceFailure)?;
    if head.len() < 19 || &head[..8] != b"OpusHead" {
        return Err(anyhow!("Invalid Opus identification header").context(SourceFailure));
    }
    let channels = head[9] as usize;
    if channels == 0 || (head[18] == 0 && channels > 2) {
        return Err(
            anyhow!("Invalid Opus channel count for its mapping family").context(SourceFailure)
        );
    }
    if head[18] != 0 {
        return Err(anyhow!(UnsupportedNative(
            "Native Opus supports mono/stereo mapping family 0".into()
        )));
    }
    // MP4 dOps uses big-endian fields and version 0; Ogg/Matroska OpusHead
    // uses little-endian fields and version 1.
    let be = head[8] == 0;
    let gain = if be {
        i16::from_be_bytes([head[16], head[17]])
    } else {
        i16::from_le_bytes([head[16], head[17]])
    };
    let mut decoder = opus::Decoder::new(
        48_000,
        if channels == 1 {
            opus::Channels::Mono
        } else {
            opus::Channels::Stereo
        },
    )?;
    decoder.set_gain(gain as i32)?;
    Ok(Decode::Opus(OpusDecoder {
        decoder,
        samples: vec![0.0; 5760 * channels],
        channels,
    }))
}

#[derive(Debug)]
struct UnsupportedNative(String);
impl std::fmt::Display for UnsupportedNative {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UnsupportedNative {}

/// The kept `offset..end` frames of the decoder's last buffer. `start` is
/// the media time of that buffer's first frame, kept or not.
struct NativePcm {
    start: f64,
    offset: usize,
    end: usize,
}

/// Configure the selected timeline before the first finite decoding round.
#[derive(Clone, Copy, Default)]
pub(super) struct SourceSelection {
    pub(super) range: Option<super::PlaybackRange>,
    pub(super) start: f64,
}

#[derive(Clone, Copy)]
pub(super) enum SourceMetadata {
    PcmOnly,
    PlaybackPeak,
    Descriptive,
}

/// Intake does not initialize any decoder (including the shared MIDI bank).
/// Transfer the admitted descriptor or the sequence and identity read from it.
pub(super) struct FileInput(FileKind);

enum FileKind {
    Encoded(RegularFile),
    #[cfg(feature = "midi")]
    Midi(midi::Sequence),
}

impl FileInput {
    pub(super) fn read_path(
        path: &Path,
        decoder_hint: DecoderHint,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        let file = RegularFile::open(path).map_err(source_io_error)?;
        Self::read_file(file, decoder_hint, cancelled)
    }

    fn read_file(
        file: RegularFile,
        decoder_hint: DecoderHint,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        #[cfg(feature = "midi")]
        if midi::recognizes(file.as_file()).map_err(source_io_error)? {
            check_cancelled(cancelled)?;
            if decoder_hint == DecoderHint::Ffmpeg {
                return Err(anyhow!("MIDI requires the native synthesizer, not FFmpeg")
                    .context(SourceFailure));
            }
            let sequence = midi::Sequence::read(file, cancelled)?;
            check_cancelled(cancelled)?;
            return Ok(Self(FileKind::Midi(sequence)));
        }
        #[cfg(not(feature = "midi"))]
        let _ = decoder_hint;
        Ok(Self(FileKind::Encoded(file)))
    }
}

pub(super) struct Source {
    identity: SourceIdentity,
    format: Option<Box<dyn FormatReader>>,
    metadata_budget: symphonia_metadata::budget::MetadataBudget,
    track: u32,
    decode: Decode,
    time_base: TimeBase,
    timestamp_tick: f64,
    frames: Vec<f32>,
    frame_start: f64,
    next_media_start: Option<f64>,
    delivered_frames: u64,
    frame_discontinuity: bool,
    discontinuity_pending: bool,
    native_pcm: Option<NativePcm>,
    // Suppress the first Vorbis overlap block after opening or decoder reset.
    vorbis_primer_pending: bool,
    ffmpeg_pending: Option<(Vec<f32>, f64)>,
    vorbis_timing: Option<VorbisTiming>,
    layout: Arc<[Channel]>,
    info: MediaInfo,
    replaygain_track_peak: Option<f64>,
    probe_backend: AudioBackend,
    range_start: f64,
    range_end: Option<f64>,
    seek_target: Option<f64>,
    // Relative target waiting for origin PCM/timing validation.
    pending_seek: Option<f64>,
    ready: bool,
    exhausted: bool,
    decoded_pcm: bool,
    packet_stats: PacketStats,
    complete_stream: bool,
    expected_samples: Option<u64>,
    mpeg_packets: bool,
    // Seconds decoded and discarded before a seek target after a decoder reset.
    native_preroll: f64,
    opening_fallback: Option<(PathBuf, RegularFile, SourceSelection)>,
}
impl Source {
    pub(super) fn from_pcm(pcm: super::PcmAudio, start: f64) -> Result<Self> {
        super::validate_seek_position(start)?;
        let rate = pcm.sample_rate();
        let channels = pcm.channels();
        let layout = Arc::clone(pcm.layout());
        let identity = pcm.identity();
        let info = MediaInfo {
            duration: Some(pcm.frames() as f64 / f64::from(rate)),
            sample_rate: rate,
            channels,
            bits_per_sample: Some(32),
            bitrate_bps: Some(u64::from(rate) * u64::from(channels) * 32),
            bitrate_exact: true,
            codec: "PCM f32".into(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            track_number: None,
            disc_number: None,
            release_date: None,
            replaygain_track_gain: None,
        };
        let position = ((start * f64::from(rate)).round() as u64).min(pcm.frames());
        Ok(Self::from_generated(
            identity,
            layout,
            info,
            Decode::Memory {
                pcm,
                block: position..position,
            },
            start,
        ))
    }

    fn from_generated(
        identity: SourceIdentity,
        layout: Arc<[Channel]>,
        info: MediaInfo,
        decode: Decode,
        start: f64,
    ) -> Self {
        let rate = info.sample_rate;
        Self {
            identity,
            format: None,
            metadata_budget: metadata_budget(),
            track: 0,
            decode,
            time_base: TimeBase::try_new(1, rate).unwrap(),
            timestamp_tick: 1.0 / f64::from(rate),
            frames: Vec::new(),
            frame_start: start,
            next_media_start: None,
            delivered_frames: 0,
            frame_discontinuity: false,
            discontinuity_pending: true,
            native_pcm: None,
            vorbis_primer_pending: false,
            ffmpeg_pending: None,
            vorbis_timing: None,
            layout,
            info,
            replaygain_track_peak: None,
            probe_backend: AudioBackend::Native,
            range_start: 0.0,
            range_end: None,
            seek_target: None,
            pending_seek: None,
            ready: false,
            exhausted: false,
            decoded_pcm: true,
            packet_stats: PacketStats::new(),
            complete_stream: false,
            expected_samples: None,
            mpeg_packets: false,
            native_preroll: 0.0,
            opening_fallback: None,
        }
    }

    #[cfg(feature = "midi")]
    fn from_midi(identity: SourceIdentity, info: MediaInfo, midi: midi::MidiSource) -> Self {
        let frames = midi.frames();
        let mut source = Self::from_generated(
            identity,
            Arc::from([Channel::FrontLeft, Channel::FrontRight]),
            info,
            Decode::Midi(Box::new(midi)),
            0.0,
        );
        source.expected_samples = Some(frames);
        source
    }

    #[cfg(all(test, feature = "midi"))]
    pub(super) fn stalled_midi_for_test(path: &Path) -> (Self, crossbeam_channel::Sender<()>) {
        let file = RegularFile::open(path).unwrap();
        let sequence = midi::Sequence::read(file, None).unwrap();
        let identity = sequence.identity;
        let info = sequence.info(path);
        let (midi, release) = midi::MidiSource::stalled_for_test(sequence);
        (Self::from_midi(identity, info, midi), release)
    }

    pub(super) fn pcm(&self) -> Option<&super::PcmAudio> {
        match &self.decode {
            Decode::Memory { pcm, .. } => Some(pcm),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn open(
        path: &Path,
        buffer_len: usize,
        decoder_hint: DecoderHint,
        ffmpeg_enabled: bool,
    ) -> Result<Self> {
        Self::open_with_cancel(
            path,
            buffer_len,
            decoder_hint,
            ffmpeg_enabled,
            SourceMetadata::Descriptive,
            SourceSelection::default(),
            None,
        )
    }

    /// Begin opening synchronously for tests exercising decoder work rounds.
    #[cfg(test)]
    pub(super) fn begin_open(
        path: &Path,
        buffer_len: usize,
        decoder_hint: DecoderHint,
        ffmpeg_enabled: bool,
        selection: SourceSelection,
    ) -> Result<Self> {
        Self::begin_open_from_input(
            path,
            FileInput::read_path(path, decoder_hint, None)?,
            buffer_len,
            decoder_hint,
            ffmpeg_enabled,
            selection,
        )
    }

    /// Begin decoding the admitted input; origin validation may defer positioning.
    pub(super) fn begin_open_from_input(
        path: &Path,
        input: FileInput,
        buffer_len: usize,
        decoder_hint: DecoderHint,
        ffmpeg_enabled: bool,
        selection: SourceSelection,
    ) -> Result<Self> {
        let mut source = Self::open_input_unprimed(
            path,
            input,
            buffer_len,
            decoder_hint,
            ffmpeg_enabled,
            SourceMetadata::PlaybackPeak,
            None,
        )?;
        source.select(selection, None)?;
        Ok(source)
    }

    #[cfg(test)]
    fn open_with_cancel(
        path: &Path,
        buffer_len: usize,
        decoder_hint: DecoderHint,
        ffmpeg_enabled: bool,
        metadata: SourceMetadata,
        selection: SourceSelection,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        Self::open_file_with_cancel(
            path,
            RegularFile::open(path).map_err(source_io_error)?,
            buffer_len,
            decoder_hint,
            ffmpeg_enabled,
            metadata,
            selection,
            cancelled,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_file_with_cancel(
        path: &Path,
        file: RegularFile,
        buffer_len: usize,
        decoder_hint: DecoderHint,
        ffmpeg_enabled: bool,
        metadata: SourceMetadata,
        selection: SourceSelection,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        let input = FileInput::read_file(file, decoder_hint, cancelled)?;
        let source = Self::open_input_unprimed(
            path,
            input,
            buffer_len,
            decoder_hint,
            ffmpeg_enabled,
            metadata,
            cancelled,
        )?;
        source.prime(selection, cancelled)
    }

    fn prime(mut self, selection: SourceSelection, cancelled: Option<&AtomicBool>) -> Result<Self> {
        self.select(selection, cancelled)?;
        while !self.poll_open_with_cancel(cancelled)? {
            if let Some(ready) = self.opening_wait() {
                if cancelled.is_some() {
                    // Offline callers have an AtomicBool, not a cancellation
                    // receiver. Bound their wait without polling playback.
                    let _ = ready.recv_timeout(std::time::Duration::from_millis(20));
                } else {
                    let _ = ready.recv();
                }
            }
        }
        Ok(self)
    }

    fn open_input_unprimed(
        path: &Path,
        input: FileInput,
        buffer_len: usize,
        decoder_hint: DecoderHint,
        ffmpeg_enabled: bool,
        metadata: SourceMetadata,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        match input.0 {
            FileKind::Encoded(file) => Self::open_encoded_unprimed(
                path,
                file,
                buffer_len,
                decoder_hint,
                ffmpeg_enabled,
                metadata,
                cancelled,
            ),
            #[cfg(feature = "midi")]
            FileKind::Midi(sequence) => {
                let info = sequence.info(path);
                Ok(Self::from_midi(
                    sequence.identity,
                    info,
                    midi::MidiSource::new(sequence),
                ))
            }
        }
    }

    fn open_encoded_unprimed(
        path: &Path,
        file: RegularFile,
        buffer_len: usize,
        decoder_hint: DecoderHint,
        ffmpeg_enabled: bool,
        metadata: SourceMetadata,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        let (tags, peak) = if matches!(metadata, SourceMetadata::PcmOnly) {
            (Tags::default(), None)
        } else {
            // The runtime peak belongs to the admitted file. Core owns
            // descriptive metadata during playback.
            let result = if matches!(metadata, SourceMetadata::PlaybackPeak) {
                read_playback_peak(&file).map(|peak| (Tags::default(), peak))
            } else {
                read_playback_tags(&file).map(Option::unwrap_or_default)
            };
            let (tags, peak) = result.unwrap_or_else(|error| {
                tracing::warn!(path = %path.display(), error = %error, "Source tags unavailable");
                (Tags::default(), None)
            });
            file.as_file()
                .rewind()
                .map_err(source_io_error)
                .context("Rewinding audio source after metadata")?;
            (tags, peak)
        };
        check_cancelled(cancelled)?;
        match decoder_hint {
            DecoderHint::Auto => (),
            DecoderHint::Native => {
                let mut source = Self::open_native(path, buffer_len, file, cancelled)?;
                source.info.apply_tags(tags, path);
                source.replaygain_track_peak = peak;
                return Ok(source);
            }
            DecoderHint::Ffmpeg => {
                if !ffmpeg_enabled {
                    return Err(anyhow!(
                        "This track requires FFmpeg, but the FFmpeg extension is disabled"
                    )
                    .context(SourceFailure));
                }
                return Self::from_ffmpeg(
                    super::ffmpeg::Decoder::from_file(path, file, tags, cancelled)?,
                    peak,
                );
            }
        }
        let input = if ffmpeg_enabled {
            super::ffmpeg::inspect_wave(path, &file)?
        } else {
            None
        };
        if input.as_ref().is_some_and(|input| !input.is_pcm()) {
            drop(file);
            return Self::from_ffmpeg(
                super::ffmpeg::Decoder::from_input(input.unwrap(), tags, cancelled)?,
                peak,
            );
        }
        // Native probing consumes its descriptor even when it rejects the codec.
        // Retain this exact object for Auto fallback, not its mutable pathname.
        let fallback = if ffmpeg_enabled {
            Some(
                file.try_clone()
                    .map_err(source_io_error)
                    .context("Retaining audio source for FFmpeg fallback")?,
            )
        } else {
            None
        };
        match Self::open_native(path, buffer_len, file, cancelled) {
            Ok(mut source) => {
                if input.is_some() {
                    source.probe_backend = AudioBackend::Ffmpeg;
                }
                // Descriptive tags live in MediaInfo; materialize fallback tags only
                // if a deferred decoder failure actually needs FFmpeg.
                source.opening_fallback =
                    fallback.map(|file| (path.to_owned(), file, SourceSelection::default()));
                source.info.apply_tags(tags, path);
                source.replaygain_track_peak = peak;
                Ok(source)
            }
            Err(native_error)
                if ffmpeg_enabled && native_error.downcast_ref::<UnsupportedNative>().is_some() =>
            {
                let decoded = match input {
                    Some(input) => super::ffmpeg::Decoder::from_input(input, tags, cancelled),
                    None => {
                        super::ffmpeg::Decoder::from_file(path, fallback.unwrap(), tags, cancelled)
                    }
                };
                decoded.and_then(|decode| Self::from_ffmpeg(decode, peak)).with_context(|| format!("Native decoder rejected the audio ({native_error:#}); FFmpeg extension failed"))
            }
            Err(error) => Err(error),
        }
    }

    fn from_ffmpeg(decode: super::ffmpeg::Decoder, peak: Option<f64>) -> Result<Self> {
        let info = decode.info().clone();
        let layout = Arc::from(decode.layout());
        let time_base = decode.time_base()?;
        let timestamp_tick = f64::from(time_base.numer.get()) / f64::from(time_base.denom.get());
        let vorbis_timing = decode
            .vorbis_timing()
            .map(|(rate, origin)| VorbisTiming::with_origin(timestamp_tick, rate, origin));
        // Container duration is only an estimate, never a decoder EOF.
        Ok(Self {
            identity: decode.identity(),
            format: None,
            metadata_budget: metadata_budget(),
            track: 0,
            decode: Decode::Ffmpeg(Box::new(decode)),
            time_base,
            timestamp_tick,
            frames: Vec::new(),
            frame_start: 0.0,
            next_media_start: Some(0.0),
            delivered_frames: 0,
            frame_discontinuity: false,
            discontinuity_pending: true,
            native_pcm: None,
            vorbis_primer_pending: false,
            ffmpeg_pending: None,
            vorbis_timing,
            layout,
            info,
            replaygain_track_peak: peak,
            probe_backend: AudioBackend::Ffmpeg,
            range_start: 0.0,
            range_end: None,
            seek_target: None,
            pending_seek: None,
            ready: false,
            exhausted: false,
            decoded_pcm: false,
            packet_stats: PacketStats::new(),
            complete_stream: true,
            expected_samples: None,
            mpeg_packets: false,
            native_preroll: 0.0,
            opening_fallback: None,
        })
    }

    fn open_native(
        path: &Path,
        buffer_len: usize,
        file: RegularFile,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        let identity = crate::source_identity(file.as_file())?;
        let mut hint = Hint::new();
        if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
            hint.with_extension(extension);
        }
        let mut stream = MediaSourceStream::new(
            Box::new(file.into_file()),
            MediaSourceStreamOptions { buffer_len },
        );
        let compressed_summary = bitrate::probe(&mut stream, cancelled)?;
        let mut metadata_budget = metadata_budget();
        let format = match metadata_budget.with(|| {
            get_probe().probe(
                &hint,
                stream,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
        }) {
            Ok(format) => format,
            Err(SymphoniaError::Unsupported(error)) => {
                return Err(anyhow!(UnsupportedNative(error.to_string())));
            }
            Err(error) => return Err(error.into()),
        };
        let default = format.default_track(TrackType::Audio);
        let candidates = default.into_iter().chain(
            format
                .tracks()
                .iter()
                .filter(|track| default.is_none_or(|default| track.id != default.id)),
        );
        let container = format.format_info().short_name;
        let mut chosen = None;
        let mut errors = Vec::new();
        let mut invalid = None;
        for track in candidates {
            let Some(params) = track.codec_params.as_ref().and_then(CodecParameters::audio) else {
                continue;
            };
            if params.codec == CODEC_ID_NULL_AUDIO {
                continue;
            }
            match decoder(params) {
                Ok(decode) => {
                    chosen = Some((track.id, params.clone(), track.time_base, decode));
                    break;
                }
                Err(error)
                    if error.is::<UnsupportedNative>()
                        || error.downcast_ref::<SymphoniaError>().is_some_and(|error| {
                            matches!(error, SymphoniaError::Unsupported(_))
                        }) =>
                {
                    errors.push(format!("{:?}: {error}", params.codec));
                }
                Err(error) => {
                    invalid.get_or_insert_with(|| {
                        error.context(format!("Opening {:?} audio", params.codec))
                    });
                }
            }
        }
        let (track, params, track_time_base, decode) = chosen.ok_or_else(|| {
            invalid.unwrap_or_else(|| {
                anyhow!(UnsupportedNative(if errors.is_empty() {
                    "Container has no supported native audio track".into()
                } else {
                    format!("No supported native audio decoder: {}", errors.join("; "))
                }))
            })
        })?;
        let is_opus = params.codec == CODEC_ID_OPUS;
        let rate = if is_opus {
            48_000
        } else {
            params
                .sample_rate
                .context("Audio track has no sample rate")
                .context(SourceFailure)?
        };
        if rate == 0 {
            return Err(anyhow!("Audio track has zero sample rate").context(SourceFailure));
        }
        let codec = if is_opus {
            "Opus".into()
        } else {
            get_codecs()
                .get_audio_decoder(params.codec)
                .map(|codec| codec.codec.info.short_name.to_uppercase())
                .unwrap_or_else(|| format!("{:?}", params.codec))
        };
        let media_duration = format
            .tracks()
            .iter()
            .find(|candidate| candidate.id == track)
            .and_then(|track| duration(track, rate))
            .or_else(|| {
                let info = format.media_info();
                info.time_base?.calc_duration(info.duration?).map(seconds)
            });
        let compressed_summary = compressed_summary.filter(|summary| summary.codec == params.codec);
        let mpeg_packets = params.codec == symphonia::core::codecs::audio::well_known::CODEC_ID_MP3;
        // A reset lapped-transform decoder lacks the preceding packet's overlap:
        // decode two packets ahead of a seek target and discard them.
        let native_preroll = if mpeg_packets {
            2.0 * 1152.0
        } else if params.codec == symphonia::core::codecs::audio::well_known::CODEC_ID_AAC {
            2.0 * 1024.0
        } else {
            0.0
        } / f64::from(rate);
        // Only exact codec/container sample counts, never estimated durations.
        let expected_samples = if pcm_bitrate(&params).is_some()
            || params.codec == symphonia::core::codecs::audio::well_known::CODEC_ID_FLAC
        {
            format
                .tracks()
                .iter()
                .find(|candidate| candidate.id == track)
                .and_then(|track| track.num_frames)
                .filter(|samples| *samples > 0)
        } else if mpeg_packets {
            compressed_summary
                .as_ref()
                .and_then(|summary| summary.expected_samples)
        } else {
            None
        };
        let mut packet_stats = PacketStats::new();
        if compressed_summary
            .as_ref()
            .is_some_and(|summary| !summary.completion_valid)
        {
            packet_stats.invalidate();
        }
        let info = MediaInfo {
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration: media_duration,
            bitrate_bps: pcm_bitrate(&params).or_else(|| {
                if params.codec == symphonia::core::codecs::audio::well_known::CODEC_ID_VORBIS {
                    return params
                        .extra_data
                        .as_deref()
                        .and_then(bitrate::vorbis_nominal);
                }
                compressed_summary
                    .as_ref()
                    .and_then(|summary| summary.bitrate)
            }),
            bitrate_exact: pcm_bitrate(&params).is_some(),
            track_number: None,
            disc_number: None,
            bits_per_sample: source_bits_per_sample(&params),
            release_date: None,
            replaygain_track_gain: None,
            codec,
            channels: params
                .channels
                .map_or(0, |channels| channels.count() as u16),
            sample_rate: rate,
        };
        let time_base = track_time_base.unwrap_or_else(|| TimeBase::try_new(1, rate).unwrap());
        // Matroska emits nanosecond packets for exact trim, but timestamps
        // still have the Segment's declared quantization granularity.
        let timestamp_base = if container == "matroska" {
            format.media_info().time_base.unwrap_or(time_base)
        } else {
            time_base
        };
        let timestamp_tick =
            f64::from(timestamp_base.numer.get()) / f64::from(timestamp_base.denom.get());
        let vorbis_timing = (params.codec == CODEC_ID_VORBIS && container == "matroska")
            .then(|| VorbisTiming::new(timestamp_tick, rate));
        Ok(Self {
            identity,
            time_base,
            timestamp_tick,
            format: Some(format),
            metadata_budget,
            track,
            decode,
            frames: Vec::with_capacity(8192),
            frame_start: 0.0,
            next_media_start: Some(0.0),
            delivered_frames: 0,
            frame_discontinuity: false,
            discontinuity_pending: true,
            native_pcm: None,
            vorbis_primer_pending: params.codec == CODEC_ID_VORBIS,
            ffmpeg_pending: None,
            vorbis_timing,
            layout: Arc::from([]),
            info,
            replaygain_track_peak: None,
            probe_backend: AudioBackend::Native,
            range_start: 0.0,
            range_end: None,
            seek_target: None,
            pending_seek: None,
            ready: false,
            exhausted: false,
            decoded_pcm: false,
            packet_stats,
            complete_stream: true,
            expected_samples,
            mpeg_packets,
            native_preroll,
            opening_fallback: None,
        })
    }
    pub(super) fn replaygain_track_peak(&self) -> Option<f64> {
        self.replaygain_track_peak
    }

    fn select(&mut self, selection: SourceSelection, cancelled: Option<&AtomicBool>) -> Result<()> {
        check_cancelled(cancelled)?;
        super::validate_seek_position(selection.start)?;
        if let Some(range) = selection.range {
            if !range.is_valid_segment() {
                bail!("Invalid audio segment bounds");
            }
            self.complete_stream = false;
            self.packet_stats.invalidate();
            self.range_start = range.start_seconds;
            self.range_end = range.end_seconds;
            #[cfg(feature = "midi")]
            if let Decode::Midi(midi) = &self.decode {
                let end = midi.frames() as f64 / f64::from(midi::RATE);
                self.range_end = Some(self.range_end.unwrap_or(end).min(end));
            }
            self.info.duration = self
                .range_end
                .or(self.info.duration)
                .map(|end| (end - range.start_seconds).max(0.0));
        }
        if let Some((_, _, opening_selection)) = &mut self.opening_fallback {
            *opening_selection = selection;
        }
        let target = self.range_start + selection.start;
        self.validate_seek(selection.start)?;
        if target > self.seek_preroll() {
            self.seek_with_cancel(selection.start, cancelled)?;
        } else if selection.range.is_some() || target > 0.0 {
            // Origin-reaching preroll uses this fresh traversal directly. Only
            // sample admission needs the lower bound, not a seek/reset/reopen.
            self.complete_stream = false;
            self.packet_stats.invalidate();
            self.seek_target = Some(target);
        }
        Ok(())
    }

    fn seek_preroll(&self) -> f64 {
        match self.decode {
            #[cfg(feature = "ffmpeg")]
            Decode::Ffmpeg(_) => super::ffmpeg::SEEK_PREROLL_SECONDS,
            #[cfg(not(feature = "ffmpeg"))]
            Decode::Ffmpeg(_) => {
                unreachable!("FFmpeg decoder cannot be opened without the ffmpeg feature")
            }
            Decode::Opus(_) => 0.08,
            Decode::Native(_) if self.vorbis_timing.is_some() => 2.0,
            Decode::Native(_) => self.native_preroll,
            Decode::Memory { .. } => 0.0,
            #[cfg(feature = "midi")]
            Decode::Midi(_) => 0.0,
        }
    }

    fn validate_seek(&self, target: f64) -> Result<()> {
        super::validate_seek_position(target)?;
        let absolute = self.range_start + target;
        super::validate_seek_position(absolute)?;
        match &self.decode {
            #[cfg(feature = "ffmpeg")]
            Decode::Ffmpeg(decoder) => decoder.validate_seek(absolute)?,
            #[cfg(not(feature = "ffmpeg"))]
            Decode::Ffmpeg(_) => unreachable!("FFmpeg decoder is not compiled"),
            _ => {
                let time = Time::try_from_secs_f64(absolute).ok_or(super::SeekRejected)?;
                self.time_base
                    .calc_timestamp(time)
                    .ok_or(super::SeekRejected)?;
            }
        }
        Ok(())
    }

    pub(super) fn seek(&mut self, target: f64) -> Result<()> {
        self.seek_with_cancel(target, None)
    }

    fn seek_with_cancel(&mut self, target: f64, cancelled: Option<&AtomicBool>) -> Result<()> {
        check_cancelled(cancelled)?;
        self.validate_seek(target)?;
        #[cfg(feature = "midi")]
        if let Decode::Midi(midi) = &mut self.decode {
            let target = self.range_start + target;
            let frame = (target * f64::from(midi::RATE)).round() as u64;
            let exhausted =
                target >= self.range_end.unwrap_or(f64::INFINITY) || frame >= midi.frames();
            if !exhausted {
                midi.prepare_seek(frame)?;
            }
            self.reset_traversal();
            self.frames.clear();
            self.ready = false;
            self.seek_target = Some(target);
            self.exhausted = exhausted;
            return Ok(());
        }
        if let Decode::Memory { pcm, block } = &mut self.decode {
            let position =
                ((target * f64::from(pcm.sample_rate())).round() as u64).min(pcm.frames());
            *block = position..position;
            self.reset_traversal();
            self.ready = false;
            self.exhausted = false;
            return Ok(());
        }
        self.complete_stream = false;
        self.packet_stats.invalidate();
        if let Some((_, _, selection)) = &mut self.opening_fallback {
            selection.start = target;
        }
        let ffmpeg_duration = match &self.decode {
            Decode::Ffmpeg(decoder) => decoder
                .info()
                .duration
                .filter(|end| end.is_finite() && *end > 0.0),
            _ => None,
        };
        if self
            .vorbis_timing
            .as_ref()
            .is_some_and(|timing| !timing.is_resolved())
            || (!self.decoded_pcm && ffmpeg_duration.is_some())
        {
            self.pending_seek = Some(target);
            self.seek_target = None;
            self.ready = false;
            return Ok(());
        }
        if self
            .range_end
            .is_some_and(|end| self.range_start + target >= end && self.decoded_pcm)
        {
            self.reset_traversal();
            self.frames.clear();
            self.ready = false;
            self.seek_target = None;
            self.exhausted = true;
            return Ok(());
        }
        let preroll = self.seek_preroll();
        let target = self.range_start + target;
        // An opening at/beyond the segment end must still validate real PCM
        // without exposing it. Anchor inside the segment once for either backend.
        let anchor = self.range_end.map_or(target, |end| {
            target.min((end - 1.0 / f64::from(self.info.sample_rate)).max(0.0))
        });
        if let Decode::Ffmpeg(decoder) = &mut self.decode {
            // Use the whole-source hint only as a soft positioning anchor.
            // Unknown durations start at origin; the original target still
            // controls discard, so neither case can truncate later PCM.
            let anchor = ffmpeg_duration.map_or(0.0, |end| {
                anchor.min((end - 1.0 / f64::from(self.info.sample_rate.max(1))).max(0.0))
            });
            if ffmpeg_duration.is_some() || self.decoded_pcm {
                decoder.seek(anchor, cancelled)?;
            }
            self.reset_traversal();
            self.frames.clear();
            self.ready = false;
            self.seek_target = Some(target);
            self.exhausted = false;
            return Ok(());
        }
        let preroll = anchor - preroll;
        let format = self
            .format
            .as_mut()
            .context("Native source has no format reader")?;
        // A demuxer seeks to a packet containing the anchor, but the endpoint
        // itself has no packet (notably in native FLAC). Keep the anchor inside
        // the reported span; the original target below still controls discard.
        // A short duration hint therefore never hides later samples or proves EOF.
        // Read the encoded origin and duration from the same authoritative track;
        // decoder preroll cannot precede that origin, regardless of its sign.
        let track = format
            .tracks()
            .iter()
            .find(|track| track.id == self.track)
            .context("Native source track disappeared")?;
        let first_ts = track.start_ts;
        let first = track
            .time_base
            .unwrap_or(self.time_base)
            .calc_time(first_ts)
            .map(seconds)
            .context("Invalid native track start timestamp")?;
        let end = duration(track, self.info.sample_rate);
        let anchor = native_seek_anchor(preroll, first, end, self.info.sample_rate);
        // Name the first packet by its timestamp: a time converts to one by
        // rounding down, which would precede it.
        let to = if anchor <= first {
            SeekTo::Timestamp {
                ts: first_ts,
                track_id: self.track,
            }
        } else {
            SeekTo::Time {
                time: Time::try_from_secs_f64(anchor).context("Invalid seek anchor")?,
                track_id: Some(self.track),
            }
        };
        self.metadata_budget
            .with(|| format.seek(SeekMode::Accurate, to))?;
        check_cancelled(cancelled)?;
        match &mut self.decode {
            Decode::Native(decoder) => decoder.reset(),
            Decode::Opus(opus) => {
                opus.decoder.reset_state()?;
            }
            Decode::Ffmpeg(_) | Decode::Memory { .. } => unreachable!(),
            #[cfg(feature = "midi")]
            Decode::Midi(_) => unreachable!(),
        }
        self.reset_traversal();
        self.frames.clear();
        self.ready = false;
        self.seek_target = Some(target);
        self.exhausted = false;
        Ok(())
    }

    fn reset_traversal(&mut self) {
        self.ffmpeg_pending = None;
        self.native_pcm = None;
        if let Decode::Native(decoder) = &self.decode {
            self.vorbis_primer_pending = decoder.codec_params().codec == CODEC_ID_VORBIS;
        }
        if let Some(timing) = &mut self.vorbis_timing {
            timing.seek();
        }
        self.next_media_start = Some(0.0);
        self.delivered_frames = 0;
        self.discontinuity_pending = true;
    }
    pub(super) fn info(&self) -> &MediaInfo {
        &self.info
    }

    pub(super) fn completed_duration(&self) -> Option<f64> {
        (self.complete_stream && self.exhausted && self.delivered_frames > 0)
            .then(|| self.delivered_frames as f64 / f64::from(self.info.sample_rate))
    }

    /// Available only after actual demux/decoder EOF, never segment exhaustion.
    pub(super) fn completed_bitrate(&self) -> Option<u64> {
        if !self.complete_stream {
            return None;
        }
        match &self.decode {
            Decode::Ffmpeg(decoder) => decoder.completed_bitrate(),
            _ => self.packet_stats.bitrate(1, self.info.sample_rate),
        }
    }

    pub(super) fn layout(&self) -> &[Channel] {
        &self.layout
    }

    pub(super) fn shared_layout(&self) -> Arc<[Channel]> {
        Arc::clone(&self.layout)
    }

    pub(super) fn decoded_samples(&self) -> &[f32] {
        self.decode.samples(&self.frames)
    }

    /// Returns normalized media alignment and explicit source continuity.
    /// Priming preserves the first span without counting it as delivered.
    pub(super) fn next_frames_with_budget(
        &mut self,
        budget: &mut usize,
    ) -> Result<DecodeStep<PcmSpan<'_>>> {
        self.next_frames_with_cancel(None, budget)
    }

    pub(super) fn next_frames_with_cancel(
        &mut self,
        cancelled: Option<&AtomicBool>,
        budget: &mut usize,
    ) -> Result<DecodeStep<PcmSpan<'_>>> {
        check_cancelled(cancelled)?;
        if *budget == 0 {
            return Ok(DecodeStep::Yield);
        }
        if self.ready {
            *budget -= 1;
            self.ready = false;
        } else {
            match self.read_next(cancelled, budget)? {
                DecodeStep::Frames(()) => (),
                DecodeStep::Yield => return Ok(DecodeStep::Yield),
                DecodeStep::Eof => return Ok(DecodeStep::Eof),
            }
        }
        let position = self.delivered_frames;
        let samples = self.decode.samples(&self.frames);
        self.delivered_frames += (samples.len() / self.layout.len()) as u64;
        Ok(DecodeStep::Frames(PcmSpan {
            samples,
            media_start: self.frame_start,
            position,
            discontinuity: self.frame_discontinuity,
        }))
    }

    // Full-file test consumers deliberately drain successive finite rounds.
    #[cfg(test)]
    fn next_frames(&mut self) -> Result<Option<(&[f32], f64)>> {
        loop {
            let mut budget = DECODE_WORK_BUDGET;
            match self.next_frames_with_budget(&mut budget)? {
                DecodeStep::Frames(_) => break,
                DecodeStep::Yield => (),
                DecodeStep::Eof => return Ok(None),
            }
        }
        Ok(Some((self.decoded_samples(), self.frame_start)))
    }

    /// One finite opening round, preserving the first selected span for refill.
    /// An exhausted selection succeeds only after the decoder has produced PCM.
    pub(super) fn poll_open(&mut self) -> Result<bool> {
        self.poll_open_with_cancel(None)
    }

    pub(super) fn opening_wait(&self) -> Option<&crossbeam_channel::Receiver<()>> {
        #[cfg(feature = "midi")]
        if let Decode::Midi(midi) = &self.decode {
            return midi.opening_wait();
        }
        None
    }

    pub(super) fn disable_opening_fallback(&mut self) {
        self.opening_fallback = None;
    }

    fn poll_open_with_cancel(&mut self, cancelled: Option<&AtomicBool>) -> Result<bool> {
        if self.ready {
            return Ok(true);
        }
        #[cfg(feature = "midi")]
        if let Decode::Midi(midi) = &mut self.decode {
            check_cancelled(cancelled)?;
            if !midi.poll_open()? {
                return Ok(false);
            }
        }
        let mut budget = DECODE_WORK_BUDGET;
        let step = match self.read_next(cancelled, &mut budget) {
            Err(error) if error.is::<UnsupportedNative>() && self.opening_fallback.is_some() => {
                let (path, file, selection) = self.opening_fallback.take().unwrap();
                let tags = Tags {
                    title: Some(self.info.title.clone()),
                    artist: Some(self.info.artist.clone()),
                    album: Some(self.info.album.clone()),
                    track_number: self.info.track_number,
                    disc_number: self.info.disc_number,
                    release_date: self.info.release_date.clone(),
                    replaygain_track_gain: self.info.replaygain_track_gain,
                };
                let mut source = Self::from_ffmpeg(
                    super::ffmpeg::Decoder::from_file(&path, file, tags, cancelled)?,
                    self.replaygain_track_peak,
                )
                .with_context(|| {
                    format!(
                        "Native decoder rejected the audio ({error:#}); FFmpeg extension failed"
                    )
                })?;
                source.select(selection, cancelled)?;
                *self = source;
                return Ok(false);
            }
            result => result?,
        };
        // Establish real origin PCM (and any timing convention) before seeking,
        // without publishing that prefix as part of the deferred selection.
        if self.decoded_pcm
            && let Some(target) = self.pending_seek.take()
        {
            self.seek_with_cancel(target, cancelled)?;
            return Ok(false);
        }
        match step {
            DecodeStep::Frames(()) => {
                self.ready = true;
                self.opening_fallback = None;
                Ok(true)
            }
            DecodeStep::Yield => Ok(false),
            // A valid source can have no remaining selected PCM, but container
            // layout metadata alone must not admit an empty or invalid stream.
            DecodeStep::Eof if !self.complete_stream && self.decoded_pcm => {
                self.opening_fallback = None;
                Ok(true)
            }
            DecodeStep::Eof => {
                Err(anyhow!("Audio track contains no decodable samples").context(SourceFailure))
            }
        }
    }

    pub(super) fn identity(&self) -> SourceIdentity {
        self.identity
    }

    pub(super) fn uses_ffmpeg(&self) -> bool {
        matches!(self.decode, Decode::Ffmpeg(_))
    }

    /// Adjacent quantized packet timestamps can differ by one container tick.
    /// Sample-accurate timelines retain the half-sample coverage threshold.
    pub(super) fn timestamp_tolerance(&self) -> f64 {
        if self.timestamp_tick > f64::from(self.info.sample_rate).recip() {
            self.timestamp_tick
        } else {
            0.0
        }
    }

    #[cfg(test)]
    fn collect_pcm(
        &mut self,
        path: &Path,
        range: Option<super::PlaybackRange>,
        decoder_hint: DecoderHint,
        cancelled: &AtomicBool,
    ) -> Result<super::render::CollectedPcm> {
        let snapshot = super::AudioRenderSnapshot::original(
            path.to_owned(),
            range,
            decoder_hint,
            rivu_format::config::VisualizationSignal::Before,
            std::sync::Arc::default(),
        );
        let mut collected = super::render::CollectedPcm::default();
        self.render_processed(&snapshot, cancelled, None, None, |event| {
            collected.emit(event)
        })?;
        Ok(collected)
    }

    pub(super) fn render_processed(
        &mut self,
        snapshot: &super::AudioRenderSnapshot,
        cancelled: &AtomicBool,
        mut graph: Option<super::GraphRunner>,
        context: Option<(usize, Option<u64>)>,
        mut emit: impl FnMut(super::RenderEvent<'_>) -> Result<()>,
    ) -> Result<()> {
        let sample_rate = self.info.sample_rate;
        let channels = self.layout.len();
        if let Some(range) = snapshot.read_range
            && !range.is_valid_read_range()
        {
            bail!("Invalid selected-source read range");
        }
        let exact_duration = context
            .and_then(|context| context.1)
            .map(|frames| frames as f64 / f64::from(sample_rate))
            .or_else(|| match &self.decode {
                Decode::Memory { pcm, .. } => Some(pcm.frames() as f64 / f64::from(sample_rate)),
                _ if !self.mpeg_packets => self.expected_samples.map(|frames| {
                    let end = frames as f64 / f64::from(sample_rate);
                    (self.range_end.unwrap_or(end).min(end) - self.range_start).max(0.0)
                }),
                _ => None,
            });
        // Unknown or estimated source duration requires EOF: an early range read
        // must not fabricate the selected source's full duration from a hint.
        let stop_frame = snapshot
            .read_range
            .and_then(|range| range.end_seconds)
            .filter(|_| exact_duration.is_some())
            .map(|end| (end * f64::from(sample_rate)).round() as u64);
        emit(super::RenderEvent::Start(super::RenderFormat {
            source_identity: self.identity(),
            sample_rate,
            layout: self.shared_layout(),
            duration: exact_duration.or(self.info.duration),
        }))?;
        let processed = snapshot.signal == rivu_format::config::VisualizationSignal::After;
        let mut equalizer = processed
            .then(|| {
                rivu_dsp::equalizer::iir::Equalizer::new(&snapshot.equalizer, sample_rate, channels)
            })
            .transpose()?
            .filter(|equalizer| !equalizer.is_bypassed());
        let mut pending = Vec::new();
        let mut emitted_frames = 0_u64;
        let mut emit_pcm = |frame: u64,
                            samples: &[f32],
                            mappings: &mut std::collections::VecDeque<(u64, f64)>,
                            anchor: &mut (u64, f64)|
         -> Result<u64> {
            let samples = if let Some(equalizer) = &mut equalizer {
                pending.clear();
                pending.extend_from_slice(samples);
                equalizer.process(&mut pending)?;
                &pending
            } else {
                samples
            };
            let mut offset = 0;
            let count = samples.len() / channels;
            let mut end_frames = 0;
            while offset < count {
                let position = frame + offset as u64;
                let (start, length) = super::timeline::mapped_span(
                    mappings,
                    anchor,
                    position,
                    count - offset,
                    sample_rate,
                );
                let block = &samples[offset * channels..(offset + length) * channels];
                let (first, end) = snapshot.read_range.map_or((0, length), |range| {
                    let first = ((range.start_seconds - start) * f64::from(sample_rate))
                        .round()
                        .max(0.0)
                        .min(length as f64) as usize;
                    let end = range.end_seconds.map_or(length, |end| {
                        ((end - start) * f64::from(sample_rate))
                            .round()
                            .max(0.0)
                            .min(length as f64) as usize
                    });
                    (first, end)
                });
                if first < end {
                    emit(super::RenderEvent::Pcm {
                        media_start: start + first as f64 / f64::from(sample_rate),
                        media_step: f64::from(sample_rate).recip(),
                        samples: &block[first * channels..end * channels],
                    })?;
                    emitted_frames += (end - first) as u64;
                }
                end_frames = end_frames.max(
                    ((start * f64::from(sample_rate)).round() + length as f64).max(0.0) as u64,
                );
                offset += length;
            }
            Ok(end_frames)
        };
        let mut skip = graph.as_ref().map_or_else(
            || context.map_or(0, |context| context.0),
            super::GraphRunner::latency_frames,
        );
        let mut remaining = context.and_then(|context| context.1);
        let mut input_frames = 0_u64;
        let mut published_frames = 0_u64;
        // Round decoded timestamps to PCM frames before adding decoded lengths.
        let mut end_frames = 0_u64;
        let lead = context.map_or(0, |context| context.0) as u64;
        let mut mappings = std::collections::VecDeque::new();
        let mut media_anchor = (0_u64, 0.0_f64);
        // Completing a captured timeline does not require upstream EOF or its tail.
        while remaining != Some(0) && stop_frame.is_none_or(|end| end_frames < end) {
            let mut budget = DECODE_WORK_BUDGET;
            let span = match self.next_frames_with_cancel(Some(cancelled), &mut budget)? {
                DecodeStep::Frames(span) => span,
                DecodeStep::Yield => continue,
                DecodeStep::Eof => break,
            };
            let samples = span.samples;
            let start_seconds = span.media_start;
            if !samples.len().is_multiple_of(channels) {
                bail!("Rendered PCM contains an incomplete frame");
            }
            super::timeline::record_mapping(
                &mut mappings,
                media_anchor,
                input_frames,
                samples.len() / channels,
                lead,
                start_seconds,
                sample_rate,
            );
            input_frames += (samples.len() / channels) as u64;
            for block in samples.chunks(super::graph::GRAPH_BLOCK_FRAMES * channels) {
                if remaining == Some(0) || stop_frame.is_some_and(|end| end_frames >= end) {
                    break;
                }
                check_cancelled(Some(cancelled))?;
                let block = if processed && let Some(graph) = &mut graph {
                    graph.process_block(block)?
                } else {
                    block
                };
                let range = super::timeline::published_range(
                    block.len() / channels,
                    &mut skip,
                    &mut remaining,
                );
                let block = &block[range.start * channels..range.end * channels];
                end_frames = end_frames.max(emit_pcm(
                    published_frames,
                    block,
                    &mut mappings,
                    &mut media_anchor,
                )?);
                published_frames += range.len() as u64;
            }
        }
        if processed
            && stop_frame.is_none_or(|end| end_frames < end)
            && let Some(graph) = &mut graph
        {
            let mut remaining =
                Some(remaining.unwrap_or(input_frames.saturating_sub(published_frames)));
            while remaining != Some(0) && stop_frame.is_none_or(|end| end_frames < end) {
                check_cancelled(Some(cancelled))?;
                let block = graph.finish_block()?;
                if block.is_empty() {
                    bail!("Active graph ended before its captured source timeline");
                }
                let range = super::timeline::published_range(
                    block.len() / channels,
                    &mut skip,
                    &mut remaining,
                );
                let block = &block[range.start * channels..range.end * channels];
                end_frames = end_frames.max(emit_pcm(
                    published_frames,
                    block,
                    &mut mappings,
                    &mut media_anchor,
                )?);
                published_frames += range.len() as u64;
            }
        }
        check_cancelled(Some(cancelled))?;
        emit(super::RenderEvent::Complete {
            frames: emitted_frames,
            duration: if stop_frame.is_some_and(|end| end_frames >= end) {
                exact_duration.expect("early stop requires exact source duration")
            } else {
                end_frames as f64 / f64::from(sample_rate)
            },
        })?;
        Ok(())
    }

    // Both backends supply codec-trimmed interleaved PCM and an absolute timestamp.
    // Empty PCM means keep decoding unless the explicit segment end was reached;
    // it is neither decoder EOF nor a reason to reset the caller's work budget.
    fn retain_pcm(&mut self, mut packet_start: f64) -> bool {
        let channels = self.layout.len();
        if self.frames.is_empty() {
            return false;
        }
        self.decoded_pcm = true;
        // Normalize only timestamp rounding, never real missing/overlapping PCM.
        // Keep this judgement here for every backend and every consumer.
        if let Some(expected) = self.next_media_start {
            let tolerance = self
                .timestamp_tolerance()
                .max(0.5 / f64::from(self.info.sample_rate));
            if (packet_start - expected).abs() <= tolerance + 1e-9 {
                packet_start = expected;
            } else {
                self.discontinuity_pending = true;
            }
        }
        self.next_media_start = Some(
            packet_start + (self.frames.len() / channels) as f64 / f64::from(self.info.sample_rate),
        );
        if let Some(end) = self.range_end {
            let remaining =
                ((end - packet_start).max(0.0) * self.info.sample_rate as f64).round() as usize;
            self.exhausted = remaining <= self.frames.len() / channels;
            self.frames.truncate(remaining.saturating_mul(channels));
        }
        // Neither PCM ahead of a seek target nor encoder delay, which Matroska
        // places before media time zero, is presented.
        let floor = self.seek_target.unwrap_or(0.0);
        let discard = (((floor - packet_start).max(0.0) * self.info.sample_rate as f64).round()
            as usize)
            .saturating_mul(channels);
        if discard >= self.frames.len() {
            return false;
        }
        if discard != 0 {
            self.frames.copy_within(discard.., 0);
            self.frames.truncate(self.frames.len() - discard);
            packet_start += (discard / channels) as f64 / self.info.sample_rate as f64;
        }
        self.seek_target = None;
        self.frame_start = packet_start - self.range_start;
        self.frame_discontinuity = self.discontinuity_pending;
        self.discontinuity_pending = false;
        true
    }

    fn read_ffmpeg_next(
        &mut self,
        cancelled: Option<&AtomicBool>,
        budget: &mut usize,
    ) -> Result<DecodeStep<()>> {
        loop {
            check_cancelled(cancelled)?;
            if *budget == 0 {
                return Ok(DecodeStep::Yield);
            }
            self.frames.clear();
            if let Some(timing) = &mut self.vorbis_timing
                && let Some(start) = timing.copy_ready(&mut self.frames, self.layout.len())?
            {
                *budget -= 1;
                if self.retain_pcm(start) {
                    return Ok(DecodeStep::Frames(()));
                }
                if self.exhausted {
                    return Ok(DecodeStep::Eof);
                }
                continue;
            }
            if let Some((pcm, start)) = self.ffmpeg_pending.take() {
                self.frames = pcm;
                *budget -= 1;
                if self.retain_pcm(start) {
                    return Ok(DecodeStep::Frames(()));
                }
                if self.exhausted {
                    return Ok(DecodeStep::Eof);
                }
                continue;
            }
            let decoded = match &mut self.decode {
                Decode::Ffmpeg(decoder) => decoder.next_frames(&mut self.frames, cancelled, budget),
                _ => unreachable!(),
            };
            let decoded_timing = match decoded {
                Ok(DecodeStep::Frames(timing)) => timing,
                Ok(DecodeStep::Yield) => return Ok(DecodeStep::Yield),
                Ok(DecodeStep::Eof) => {
                    if let Some(timing) = &mut self.vorbis_timing {
                        timing.finish();
                        if timing.ready() {
                            continue;
                        }
                    }
                    self.frames.clear();
                    self.exhausted = true;
                    return Ok(DecodeStep::Eof);
                }
                Err(error) => {
                    self.frames.clear();
                    return Err(error);
                }
            };
            // FFmpeg learns output rate/layout from the first decoded frame,
            // not from potentially incomplete codec parameters at open time.
            if self.layout.is_empty() {
                let Decode::Ffmpeg(decoder) = &self.decode else {
                    unreachable!()
                };
                self.layout = Arc::from(decoder.layout());
                self.info.channels = decoder.info().channels;
                self.info.sample_rate = decoder.info().sample_rate;
            }
            // Validate backend output before applying the shared frame-based crop.
            let channels = self.layout.len();
            if channels == 0 || !self.frames.len().is_multiple_of(channels) {
                bail!("FFmpeg decoder returned incomplete interleaved frames");
            }
            let trim = decoded_timing.trim
                + decoded_timing.offset as f64 / f64::from(self.info.sample_rate);
            let start = if let Some(timing) = &mut self.vorbis_timing {
                if decoded_timing.offset == 0 {
                    timing.packet(
                        decoded_timing.timestamp,
                        decoded_timing.represented,
                        trim,
                        self.frames.len(),
                    )
                } else {
                    timing.continuation(
                        decoded_timing.timestamp,
                        decoded_timing.represented,
                        trim,
                        self.frames.len(),
                    )
                }
            } else {
                Some(decoded_timing.timestamp + trim)
            };
            let Some(packet_start) = start else {
                self.vorbis_timing.as_mut().unwrap().buffer(
                    decoded_timing.timestamp,
                    decoded_timing.represented,
                    trim,
                    &self.frames,
                )?;
                continue;
            };
            if self.vorbis_timing.as_ref().is_some_and(VorbisTiming::ready) {
                self.ffmpeg_pending = Some((std::mem::take(&mut self.frames), packet_start));
                continue;
            }
            if self.retain_pcm(packet_start) {
                return Ok(DecodeStep::Frames(()));
            }
            if self.exhausted {
                return Ok(DecodeStep::Eof);
            }
        }
    }

    fn copy_native_pcm(&mut self) -> Result<Option<f64>> {
        let Some(pending) = &mut self.native_pcm else {
            return Ok(None);
        };
        let Decode::Native(decoder) = &self.decode else {
            unreachable!()
        };
        let audio = decoder.last_decoded();
        let channels = self.layout.len();
        let count = (pending.end - pending.offset).min(pcm_chunk_frames(channels)?);
        let end = pending.offset + count;
        let timestamp = pending.start + pending.offset as f64 / f64::from(self.info.sample_rate);
        interleave_audio(audio, pending.offset..end, &mut self.frames)?;
        pending.offset = end;
        if end == pending.end {
            self.native_pcm = None;
        }
        Ok(Some(timestamp))
    }

    fn read_next(
        &mut self,
        cancelled: Option<&AtomicBool>,
        budget: &mut usize,
    ) -> Result<DecodeStep<()>> {
        self.read_next_with_reader(cancelled, budget, |format| format.next_packet())
    }

    fn read_next_with_reader(
        &mut self,
        cancelled: Option<&AtomicBool>,
        budget: &mut usize,
        read: impl FnMut(
            &mut dyn FormatReader,
        )
            -> symphonia::core::errors::Result<Option<symphonia::core::packet::Packet>>,
    ) -> Result<DecodeStep<()>> {
        let result = self.read_next_inner(cancelled, budget, read);
        if result.is_err() {
            self.complete_stream = false;
            self.packet_stats.invalidate();
        }
        result
    }

    fn read_next_inner(
        &mut self,
        cancelled: Option<&AtomicBool>,
        budget: &mut usize,
        mut read: impl FnMut(
            &mut dyn FormatReader,
        )
            -> symphonia::core::errors::Result<Option<symphonia::core::packet::Packet>>,
    ) -> Result<DecodeStep<()>> {
        check_cancelled(cancelled)?;
        if self.exhausted {
            return Ok(DecodeStep::Eof);
        }
        #[cfg(feature = "midi")]
        if matches!(self.decode, Decode::Midi(_)) {
            let discard_before =
                (self.seek_target.unwrap_or(0.0) * f64::from(midi::RATE)).round() as u64;
            while *budget > 0 {
                check_cancelled(cancelled)?;
                *budget -= 1;
                let Decode::Midi(midi) = &mut self.decode else {
                    unreachable!()
                };
                match midi.next(&mut self.frames, discard_before) {
                    midi::Step::Pcm(start) => {
                        self.seek_target = None;
                        if self.retain_pcm(start as f64 / f64::from(midi::RATE)) {
                            return Ok(DecodeStep::Frames(()));
                        }
                        if self.exhausted {
                            return Ok(DecodeStep::Eof);
                        }
                    }
                    midi::Step::Progress => (),
                    midi::Step::Eof => {
                        self.exhausted = true;
                        return Ok(DecodeStep::Eof);
                    }
                }
            }
            return Ok(DecodeStep::Yield);
        }
        if let Decode::Memory { pcm, block } = &mut self.decode {
            if *budget == 0 {
                return Ok(DecodeStep::Yield);
            }
            *budget -= 1;
            let start = block.end;
            let count = pcm.frame_block(start).len() / usize::from(pcm.channels());
            *block = start..start + count as u64;
            self.frame_start = start as f64 / f64::from(pcm.sample_rate());
            self.frame_discontinuity = self.discontinuity_pending;
            self.discontinuity_pending = false;
            if count == 0 {
                self.exhausted = true;
                return Ok(DecodeStep::Eof);
            }
            return Ok(DecodeStep::Frames(()));
        }
        if matches!(self.decode, Decode::Ffmpeg(_)) {
            return self.read_ffmpeg_next(cancelled, budget);
        }
        loop {
            check_cancelled(cancelled)?;
            if *budget == 0 {
                return Ok(DecodeStep::Yield);
            }
            *budget -= 1;
            // Seeking can discard whole packets (including Opus preroll).
            // Never append the next packet onto samples already discarded.
            self.frames.clear();
            if let Some(timing) = &mut self.vorbis_timing
                && let Some(start) = timing.copy_ready(&mut self.frames, self.layout.len())?
            {
                if self.retain_pcm(start) {
                    return Ok(DecodeStep::Frames(()));
                }
                if self.exhausted {
                    return Ok(DecodeStep::Eof);
                }
                continue;
            }
            if let Some(start) = self.copy_native_pcm()? {
                if self.retain_pcm(start) {
                    return Ok(DecodeStep::Frames(()));
                }
                if self.exhausted {
                    return Ok(DecodeStep::Eof);
                }
                continue;
            }
            let format = self
                .format
                .as_mut()
                .context("Native source has no format reader")?;
            let packet = self.metadata_budget.with(|| read(format.as_mut()));
            check_cancelled(cancelled)?;
            let Some(mut packet) = packet? else {
                if let Some(timing) = &mut self.vorbis_timing {
                    timing.finish();
                    if timing.ready() {
                        continue;
                    }
                }
                self.exhausted = true;
                self.packet_stats.finish(self.expected_samples);
                return Ok(DecodeStep::Eof);
            };
            if packet.track_id != self.track {
                continue;
            }
            let mut packet_start = seconds(
                self.time_base
                    .calc_time(packet.pts)
                    .context("Packet timestamp out of range")
                    .context(SourceFailure)?,
            );
            let leading = trim_sample_count(
                self.time_base,
                packet.trim_start.get(),
                self.info.sample_rate,
            )
            .context("Packet leading trim out of range")
            .context(SourceFailure)?;
            let trailing =
                trim_sample_count(self.time_base, packet.trim_end.get(), self.info.sample_rate)
                    .context("Packet trailing trim out of range")
                    .context(SourceFailure)?;
            let valid =
                counts_frames(self.time_base, self.info.sample_rate).then_some(packet.dur.get());
            let encoded_samples = match &mut self.decode {
                Decode::Native(decoder) => {
                    // Containers signal encoder delay and padding as packet
                    // trims in their own time base, and only some codecs
                    // apply them. Decode whole packets and crop PCM frames
                    // here, for every codec alike.
                    packet.trim_start = symphonia::core::units::Duration::ZERO;
                    packet.trim_end = symphonia::core::units::Duration::ZERO;
                    let audio = decoder.decode(&packet).map_err(native_error)?;
                    if audio.spec().rate() != self.info.sample_rate {
                        return Err(anyhow!(
                            "Sample rate changes within this track are unsupported"
                        )
                        .context(SourceFailure));
                    }
                    update_layout(audio.spec().channels(), &mut self.layout)?;
                    self.info.channels = self.layout.len() as u16;
                    let frames = audio.frames();
                    // Decode the primer without implicit gapless suppression so its actual
                    // encoded length remains available independently of container trims.
                    let primer = std::mem::take(&mut self.vorbis_primer_pending);
                    let span = if primer {
                        0..0
                    } else {
                        decoded_span(frames, leading, trailing, valid)
                    };
                    let (offset, end) = (span.start, span.end);
                    let represented = if self.mpeg_packets {
                        bitrate::mpeg_packet_samples(&packet.data, self.info.sample_rate)
                    } else {
                        Some(frames as u64)
                    };
                    // Timestamp convention detection uses a zero-output primer anchor,
                    // not the encoded duration used for bitrate statistics.
                    let timing_frames = if primer { 0 } else { frames as u64 };
                    let trim = offset as f64 / f64::from(self.info.sample_rate);
                    let start = if let Some(timing) = &mut self.vorbis_timing {
                        timing.packet(
                            packet_start,
                            timing_frames,
                            trim,
                            (end - offset) * self.layout.len(),
                        )
                    } else {
                        Some(packet_start + trim)
                    };
                    if let Some(start) = start {
                        self.native_pcm = Some(NativePcm {
                            start: start - trim,
                            offset,
                            end,
                        });
                    } else {
                        interleave_audio(audio, offset..end, &mut self.frames)?;
                        self.vorbis_timing.as_mut().unwrap().buffer(
                            packet_start,
                            timing_frames,
                            trim,
                            &self.frames,
                        )?;
                        self.frames.clear();
                    }
                    represented
                }
                Decode::Opus(opus) => {
                    let count =
                        opus.decoder
                            .decode_float(&packet.data, &mut opus.samples, false)?;
                    let span = decoded_span(count, leading, trailing, valid);
                    let (leading, end) = (span.start, span.end);
                    self.frames.extend(
                        opus.samples[leading * opus.channels..end * opus.channels]
                            .iter()
                            .copied()
                            .map(finite_sample),
                    );
                    if self.layout.is_empty() {
                        self.layout = if opus.channels == 1 {
                            Arc::from([Channel::FrontCenter])
                        } else {
                            Arc::from([Channel::FrontLeft, Channel::FrontRight])
                        };
                    }
                    self.info.channels = opus.channels as u16;
                    packet_start += leading as f64 / 48_000.0;
                    Some(count as u64)
                }
                Decode::Ffmpeg(_) | Decode::Memory { .. } => unreachable!(),
                #[cfg(feature = "midi")]
                Decode::Midi(_) => unreachable!(),
            };
            match encoded_samples {
                Some(samples) => self.packet_stats.add(packet.data.len() as u64, samples),
                None => self.packet_stats.invalidate(),
            }
            if self.vorbis_timing.as_ref().is_some_and(VorbisTiming::ready) {
                continue;
            }
            if let Some(start) = self.copy_native_pcm()? {
                packet_start = start;
            }
            if self.retain_pcm(packet_start) {
                return Ok(DecodeStep::Frames(()));
            }
            if self.exhausted {
                return Ok(DecodeStep::Eof);
            }
        }
    }
}

fn update_layout(channels: &Channels, layout: &mut Arc<[Channel]>) -> Result<()> {
    let count = channels.count();
    if count == 0 {
        return Err(anyhow!("Decoded audio has no channels").context(SourceFailure));
    }
    let initial = layout.is_empty();
    if !initial && layout.len() != count {
        return Err(
            anyhow!("Channel layout changes within this track are unsupported")
                .context(SourceFailure),
        );
    }
    let mut initial_layout = initial.then(|| Vec::with_capacity(count));
    for index in 0..count {
        let position = match channels {
            Channels::Positioned(positions) => positions.iter().nth(index),
            Channels::Custom(labels) => match labels[index] {
                ChannelLabel::Positioned(position) => Some(position),
                _ => None,
            },
            Channels::Discrete(1) => Some(Position::FRONT_CENTER),
            Channels::Discrete(2) => Some(if index == 0 {
                Position::FRONT_LEFT
            } else {
                Position::FRONT_RIGHT
            }),
            _ => None,
        };
        let channel = position
            .filter(|position| position.bits().count_ones() == 1)
            .and_then(|position| Channel::from_standard_index(position.bits().trailing_zeros()))
            .context("Audio has an unsupported or unspecified speaker position; refusing to guess its routing")
            .context(SourceFailure)?;
        if initial {
            initial_layout.as_mut().unwrap().push(channel);
        } else if layout[index] != channel {
            return Err(
                anyhow!("Channel layout changes within this track are unsupported")
                    .context(SourceFailure),
            );
        }
    }
    if let Some(initial_layout) = initial_layout {
        *layout = initial_layout.into();
    }
    Ok(())
}

/// Decoder conversions clear invalid PCM before analysis and output.
/// Preserve every finite f32 value, including peaks above nominal full scale.
pub(super) fn finite_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

fn interleave_samples<S: Sample>(
    audio: AudioSlice<'_, S>,
    output: &mut Vec<f32>,
    convert: impl Fn(S) -> f32,
) -> Result<()> {
    reserve_pcm(output, audio.frames(), audio.spec().channels().count())?;
    output.extend(audio.iter_interleaved().map(convert));
    Ok(())
}

fn interleave_audio(
    audio: GenericAudioBufferRef<'_>,
    range: std::ops::Range<usize>,
    output: &mut Vec<f32>,
) -> Result<()> {
    match audio {
        GenericAudioBufferRef::U8(audio) => {
            interleave_samples(audio.slice(range), output, f32::from_sample)
        }
        GenericAudioBufferRef::U16(audio) => {
            interleave_samples(audio.slice(range), output, f32::from_sample)
        }
        GenericAudioBufferRef::U24(audio) => {
            interleave_samples(audio.slice(range), output, f32::from_sample)
        }
        GenericAudioBufferRef::U32(audio) => {
            interleave_samples(audio.slice(range), output, f32::from_sample)
        }
        GenericAudioBufferRef::S8(audio) => {
            interleave_samples(audio.slice(range), output, f32::from_sample)
        }
        GenericAudioBufferRef::S16(audio) => {
            interleave_samples(audio.slice(range), output, f32::from_sample)
        }
        GenericAudioBufferRef::S24(audio) => {
            interleave_samples(audio.slice(range), output, f32::from_sample)
        }
        GenericAudioBufferRef::S32(audio) => {
            interleave_samples(audio.slice(range), output, f32::from_sample)
        }
        GenericAudioBufferRef::F32(audio) => {
            interleave_samples(audio.slice(range), output, finite_sample)
        }
        GenericAudioBufferRef::F64(audio) => {
            interleave_samples(audio.slice(range), output, |sample| {
                finite_sample(f32::from_sample(sample))
            })
        }
    }
}

/// A real Matroska packet prefix on an unselected audio track. The selected
/// track's first PCM is deliberately beyond several opening work rounds.
#[cfg(test)]
pub(super) fn opening_prefix_file(
    prefix_packets: usize,
    selected_samples: bool,
) -> tempfile::NamedTempFile {
    use crate::test_support::matroska_element as element;
    use std::io::Write;

    fn track(number: u8) -> Vec<u8> {
        let mut entry = element(&[0xd7], &[number]);
        entry.extend(element(&[0x73, 0xc5], &[number]));
        entry.extend(element(&[0x83], &[2]));
        entry.extend(element(&[0x88], &[u8::from(number == 1)]));
        entry.extend(element(&[0x86], b"A_PCM/INT/LIT"));
        // The seek tests address samples inside a block. Give the demuxer the
        // real block span instead of an unknown (zero-duration) SimpleBlock.
        let duration_ns: u32 = if number == 1 { 250_000 } else { 125_000 };
        entry.extend(element(&[0x23, 0xe3, 0x83], &duration_ns.to_be_bytes()));
        let mut audio = element(&[0xb5], &8000_f64.to_be_bytes());
        audio.extend(element(&[0x9f], &[1]));
        audio.extend(element(&[0x62, 0x64], &[16]));
        entry.extend(element(&[0xe1], &audio));
        element(&[0xae], &entry)
    }

    let mut header = element(&[0x42, 0x82], b"matroska");
    header.extend(element(&[0x42, 0x87], &[4]));
    header.extend(element(&[0x42, 0x85], &[2]));
    let mut bytes = element(&[0x1a, 0x45, 0xdf, 0xa3], &header);
    let mut info = element(&[0x2a, 0xd7, 0xb1], &1_000_000_u32.to_be_bytes());
    info.extend(element(&[0x4d, 0x80], b"rivu regression"));
    info.extend(element(&[0x57, 0x41], b"rivu regression"));
    let mut segment = element(&[0x15, 0x49, 0xa9, 0x66], &info);
    let mut tracks = track(1);
    tracks.extend(track(2));
    segment.extend(element(&[0x16, 0x54, 0xae, 0x6b], &tracks));
    let mut cluster = element(&[0xe7], &[0]);
    for _ in 0..prefix_packets {
        cluster.extend(element(&[0xa3], &[0x82, 0, 0, 0x80, 0, 0]));
    }
    if selected_samples {
        cluster.extend(element(&[0xa3], &[0x81, 0, 0, 0x80, 0, 0x40, 0, 0xc0]));
    }
    segment.extend(element(&[0x1f, 0x43, 0xb6, 0x75], &cluster));
    bytes.extend(element(&[0x18, 0x53, 0x80, 0x67], &segment));
    let mut file = tempfile::Builder::new().suffix(".mka").tempfile().unwrap();
    file.write_all(&bytes).unwrap();
    file
}

#[cfg(test)]
pub(super) mod test_support;
#[cfg(test)]
mod tests;
