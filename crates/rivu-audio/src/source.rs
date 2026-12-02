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
    os::unix::fs::MetadataExt,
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
    SourceIdentity::File {
        device: metadata.dev(),
        inode: metadata.ino(),
        len: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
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
            if !range.start_seconds.is_finite()
                || range.start_seconds < 0.0
                || range
                    .end_seconds
                    .is_some_and(|end| !end.is_finite() || end <= range.start_seconds)
            {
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
            && (!range.start_seconds.is_finite()
                || range.start_seconds < 0.0
                || range
                    .end_seconds
                    .is_some_and(|end| !end.is_finite() || end < range.start_seconds))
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
        let mut emitted_frames = 0_u64;
        let mut emit_pcm = |frame: u64,
                            samples: &[f32],
                            mappings: &mut std::collections::VecDeque<(u64, f64)>,
                            anchor: &mut (u64, f64)|
         -> Result<u64> {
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
        let processed = snapshot.signal == rivu_format::config::VisualizationSignal::After;
        let mut equalizer = processed
            .then(|| {
                rivu_dsp::equalizer::iir::Equalizer::new(&snapshot.equalizer, sample_rate, channels)
            })
            .transpose()?;
        let mut skip = graph.as_ref().map_or_else(
            || context.map_or(0, |context| context.0),
            super::GraphRunner::latency_frames,
        );
        let mut remaining = context.and_then(|context| context.1);
        let mut input_frames = 0_u64;
        let mut published_frames = 0_u64;
        let mut pending = Vec::new();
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
                if graph.is_none()
                    && equalizer
                        .as_ref()
                        .is_none_or(rivu_dsp::equalizer::iir::Equalizer::is_bypassed)
                {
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
                    published_frames += (block.len() / channels) as u64;
                    continue;
                }
                pending.clear();
                pending.extend_from_slice(block);
                if processed && let Some(graph) = &mut graph {
                    graph.process_interleaved(&mut pending)?;
                }
                let range = super::timeline::published_range(
                    pending.len() / channels,
                    &mut skip,
                    &mut remaining,
                );
                pending.copy_within(range.start * channels..range.end * channels, 0);
                pending.truncate(range.len() * channels);
                if let Some(equalizer) = &mut equalizer {
                    equalizer.process(&mut pending)?;
                }
                end_frames = end_frames.max(emit_pcm(
                    published_frames,
                    &pending,
                    &mut mappings,
                    &mut media_anchor,
                )?);
                published_frames += (pending.len() / channels) as u64;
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
                pending.resize(super::graph::GRAPH_BLOCK_FRAMES * channels, 0.0);
                let produced = graph.finish_interleaved(&mut pending)?;
                if produced == 0 {
                    bail!("Active graph ended before its captured source timeline");
                }
                pending.truncate(produced * channels);
                let range = super::timeline::published_range(produced, &mut skip, &mut remaining);
                let frames = range.len();
                pending.copy_within(range.start * channels..range.end * channels, 0);
                pending.truncate(frames * channels);
                equalizer
                    .as_mut()
                    .expect("processed scan EQ")
                    .process(&mut pending)?;
                end_frames = end_frames.max(emit_pcm(
                    published_frames,
                    &pending,
                    &mut mappings,
                    &mut media_anchor,
                )?);
                published_frames += frames as u64;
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
pub(super) mod tests {
    use super::*;
    use rivu_format::tags::TagEncoding;
    use rivu_metadata::read_tags;
    use std::io::Write;
    use symphonia::core::{checksum::Crc32, io::Monitor};

    fn snapshot(
        path: &Path,
        range: Option<crate::PlaybackRange>,
        hint: DecoderHint,
    ) -> crate::AudioRenderSnapshot {
        crate::AudioRenderSnapshot::original(
            path.to_owned(),
            range,
            hint,
            rivu_format::config::VisualizationSignal::Before,
            Arc::default(),
        )
    }

    // Finite file inputs only: allow even a one-byte packet for each unit of
    // decode work, replay from origin for a seek, and several setup rounds.
    #[track_caller]
    pub(crate) fn finish_fixture_open(source: &mut Source) {
        let SourceIdentity::File { len, .. } = source.identity() else {
            panic!("expected file fixture")
        };
        let rounds = 8 + 2 * len.div_ceil(DECODE_WORK_BUDGET as u64);
        for _ in 0..rounds {
            if source.poll_open().unwrap() {
                return;
            }
        }
        panic!(
            "{} {}: range {}..{:?}, seek {:?}/{:?}, last span {}, still opening after {rounds} rounds",
            source.info.title,
            source.probe_backend,
            source.range_start,
            source.range_end,
            source.pending_seek,
            source.seek_target,
            source.frame_start
        );
    }
    #[cfg(feature = "midi")]
    #[test]
    fn midi_probe_and_intake_use_the_admitted_file_after_path_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("admitted.mid");
        std::fs::write(&path, midi::fixture::held_note()).unwrap();
        let probe_descriptor = File::open(&path).unwrap();
        let intake_descriptor = RegularFile::open(&path).unwrap();
        std::fs::rename(&path, directory.path().join("original.mid")).unwrap();
        std::fs::write(&path, b"not MIDI").unwrap();
        let identity = source_identity(intake_descriptor.as_file()).unwrap();
        let info = probe_file(&path, probe_descriptor, false).unwrap();
        assert_eq!(info.duration, Some(2.0));
        assert_eq!((info.sample_rate, info.channels), (0, 0));
        let input = FileInput::read_file(intake_descriptor, DecoderHint::Native, None).unwrap();
        let FileKind::Midi(sequence) = input.0 else {
            panic!("admitted MIDI descriptor was not recognized")
        };
        assert_eq!(sequence.identity, identity);
        let info = sequence.info(&path);
        assert_eq!(info.duration, Some(2.0));
        assert_eq!((info.sample_rate, info.channels), (48_000, 2));
    }

    #[cfg(feature = "midi")]
    #[test]
    fn midi_live_and_finite_render_share_pcm_cue_and_fixed_tail() {
        let bytes = midi::fixture::held_note();
        let open = |selection| {
            midi::fixture::audio_source(&bytes)
                .prime(selection, None)
                .unwrap()
        };
        let mut live = open(SourceSelection::default());
        let identity = live.identity();
        assert_eq!(live.info().duration, Some(2.0));
        assert_eq!((live.info().channels, live.info().sample_rate), (2, 48_000));
        let expected = decode_remaining(&mut live);
        assert_eq!(
            expected.len(),
            96_000 * 2,
            "one second through EOT plus exactly one second of tail"
        );
        let cancelled = AtomicBool::new(false);
        let mut finite = open(SourceSelection::default());
        let rendered = finite
            .collect_pcm(
                Path::new("fixture.mid"),
                None,
                DecoderHint::Native,
                &cancelled,
            )
            .unwrap();
        assert_eq!(rendered.samples, expected);
        assert_eq!(rendered.duration, Some(2.0));
        assert_eq!(rendered.source_identity, Some(identity));

        let start = 12_013;
        let end = 42_017;
        let selection = SourceSelection {
            range: Some(crate::PlaybackRange {
                start_seconds: start as f64 / 48_000.0,
                end_seconds: Some(end as f64 / 48_000.0),
            }),
            start: 0.0,
        };
        let mut cue = open(selection);
        let duration = end as f64 / 48_000.0 - start as f64 / 48_000.0;
        assert_eq!(cue.info().duration, Some(duration));
        assert_eq!(decode_remaining(&mut cue), expected[start * 2..end * 2]);
        cue.seek(0.0).unwrap();
        let rendered = cue
            .collect_pcm(
                Path::new("fixture.mid"),
                None,
                DecoderHint::Native,
                &cancelled,
            )
            .unwrap();
        assert_eq!(rendered.samples, expected[start * 2..end * 2]);
        assert_eq!(rendered.duration, Some(duration));
        cue.seek(duration).unwrap();
        assert!(decode_remaining(&mut cue).is_empty());
    }

    #[cfg(feature = "midi")]
    #[test]
    fn midi_source_seek_uses_synthesized_cursor_and_preserves_eof() {
        let bytes = midi::fixture::held_note();
        let mut baseline = midi::fixture::audio_source(&bytes);
        let expected = decode_remaining(&mut baseline);
        let mut source = midi::fixture::audio_source(&bytes)
            .prime(SourceSelection::default(), None)
            .unwrap();
        // The primed PCM is not consumed, but the synth has already advanced.
        // A seek into that unread fragment must replay from a clean DSP state.
        for frame in [503, 30_017, 4_019, 48_023, 96_000, 120_000, 12_029, 0] {
            source.seek(frame as f64 / 48_000.0).unwrap();
            assert_eq!(
                decode_remaining(&mut source),
                expected[(frame.min(96_000)) * 2..]
            );
            let mut budget = DECODE_WORK_BUDGET;
            assert!(matches!(
                source.next_frames_with_budget(&mut budget).unwrap(),
                DecodeStep::Eof
            ));
        }
    }

    #[test]
    fn retained_pcm_alias_reads_original_samples_after_lazy_buffer_creation() {
        let budget = super::super::PcmBudget::new(64 * 1024);
        let mut builder = super::super::PcmBuilder::new(
            48_000,
            Arc::from([Channel::FrontLeft, Channel::FrontRight]),
            budget,
        )
        .unwrap();
        builder.push(&[0.25; 64]).unwrap();
        let pcm = builder.finish().unwrap();
        let mut source = Source::from_pcm(pcm, 0.0).unwrap();
        assert_eq!(source.replaygain_track_peak(), None);
        let mut work = DECODE_WORK_BUDGET;
        assert!(matches!(
            source.next_frames_with_cancel(None, &mut work).unwrap(),
            DecodeStep::Frames(_)
        ));
        assert_eq!(source.decoded_samples(), &[0.25; 64]);
    }

    #[track_caller]
    fn open_selected(
        path: &Path,
        hint: DecoderHint,
        ffmpeg_enabled: bool,
        range: Option<crate::PlaybackRange>,
    ) -> Source {
        Source::open_with_cancel(
            path,
            PROBE_BUFFER_LEN,
            hint,
            ffmpeg_enabled,
            SourceMetadata::PlaybackPeak,
            SourceSelection { range, start: 0.0 },
            None,
        )
        .unwrap()
    }

    #[test]
    fn cancelled_probe_rejects_before_opening_and_can_be_retried() {
        let file = opening_prefix_file(DECODE_WORK_BUDGET * 3 + 1, true);
        let cancelled = AtomicBool::new(true);
        assert!(probe_with_cancel(file.path(), false, &cancelled).is_err());
        cancelled.store(false, Ordering::Release);
        let info = probe_with_cancel(file.path(), false, &cancelled).unwrap();
        assert_eq!((info.sample_rate, info.channels), (8000, 1));
        assert_eq!(probe(file.path(), false).unwrap().sample_rate, 8000);
    }

    fn open_prefix(
        hint: DecoderHint,
        packets: usize,
        selected_pcm: bool,
    ) -> (tempfile::NamedTempFile, Source) {
        let file = opening_prefix_file(packets, selected_pcm);
        let source = Source::begin_open(
            file.path(),
            PROBE_BUFFER_LEN,
            hint,
            hint == DecoderHint::Ffmpeg,
            SourceSelection::default(),
        )
        .unwrap();
        (file, source)
    }
    #[test]
    fn opening_rounds_keep_real_packet_progress_and_the_first_pcm() {
        let (_file, mut source) =
            open_prefix(DecoderHint::Native, DECODE_WORK_BUDGET * 3 + 1, true);
        for _ in 0..3 {
            assert!(!source.poll_open().unwrap());
        }
        assert!(source.poll_open().unwrap());
        assert!(
            source.poll_open().unwrap(),
            "completion must not consume primed PCM"
        );
        assert_eq!(source.info.sample_rate, 8000);
        assert_eq!(source.info.channels, 1);
        assert_eq!(decode_remaining(&mut source), [0.5, -0.5]);
    }

    #[test]
    fn opening_an_empty_selected_stream_fails_after_finite_prefix_rounds() {
        let (_file, mut source) = open_prefix(DecoderHint::Native, DECODE_WORK_BUDGET * 2, false);
        assert!(!source.poll_open().unwrap());
        assert!(!source.poll_open().unwrap());
        assert!(is_source_failure(&source.poll_open().unwrap_err()));
    }

    #[test]
    fn native_demux_failures_remain_source_failures_after_opening() {
        for failure in [
            SymphoniaError::IoError(std::io::Error::from_raw_os_error(libc::EIO)),
            SymphoniaError::DecodeError("invalid packet"),
        ] {
            let file = opening_prefix_file(0, true);
            let mut source =
                Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
            let mut failure = Some(failure);
            let mut budget = DECODE_WORK_BUDGET;
            let error = source
                .read_next_with_reader(None, &mut budget, |_| Err(failure.take().unwrap()))
                .unwrap_err()
                .context("Refilling active playback");
            assert!(is_source_failure(&error));
            assert!(!source.complete_stream);
        }
    }

    #[test]
    fn opus_packet_corruption_is_distinct_from_backend_argument_errors() {
        let mut decoder = opus::Decoder::new(48_000, opus::Channels::Mono).unwrap();
        let error = decoder
            .decode_float(&[0xff], &mut [0.0; 5760], false)
            .unwrap_err();
        assert_eq!(error.code(), opus::ErrorCode::InvalidPacket);
        assert!(is_source_failure(&anyhow!(error).context("Decoding Opus")));
        let error = match opus::Decoder::new(1, opus::Channels::Mono) {
            Ok(_) => panic!("invalid decoder rate was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.code(), opus::ErrorCode::BadArg);
        assert!(!is_source_failure(
            &anyhow!(error).context("Creating decoder")
        ));
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn ffmpeg_opening_rounds_preserve_the_first_selected_pcm() {
        let (_file, mut source) =
            open_prefix(DecoderHint::Ffmpeg, DECODE_WORK_BUDGET * 3 + 1, true);
        let mut rounds = 0;
        while !source.poll_open().unwrap() {
            rounds += 1;
            assert!(rounds <= 8, "opening must retain decoder progress");
        }
        assert!(rounds >= 3, "the real prefix must cross work rounds");
        assert_eq!(source.info.sample_rate, 8000);
        assert_eq!(source.info.channels, 1);
        assert_eq!(decode_remaining(&mut source), [0.5, -0.5]);
    }

    fn id3_frame_file(frame_id: &[u8; 4], payload: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        file.write_all(b"ID3\x03\0\0").unwrap();
        let size = payload.len() + 10;
        for shift in [21, 14, 7, 0] {
            file.write_all(&[((size >> shift) & 0x7f) as u8]).unwrap();
        }
        file.write_all(frame_id).unwrap();
        file.write_all(&(payload.len() as u32).to_be_bytes())
            .unwrap();
        file.write_all(&[0, 0]).unwrap();
        file.write_all(payload).unwrap();
        file.write_all(b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x02\0\0\0\0\x40").unwrap();
        file
    }

    #[test]
    fn native_metadata_budget_limits_text_fanout_without_failing_audio() {
        let file = id3_frame_file(b"TIT2", &vec![0; 256 * 1024]);
        assert_eq!(probe(file.path(), false).unwrap().sample_rate, 8_000);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert_eq!(decode_remaining(&mut source), [0.5]);
    }

    #[test]
    fn native_metadata_budget_limits_nested_chapters_without_failing_audio() {
        let mut payload = Vec::new();
        for _ in 0..64 {
            let mut chapter = b"chapter\0".to_vec();
            chapter.extend_from_slice(&[0; 16]);
            chapter.extend_from_slice(&payload);
            payload = b"CHAP".to_vec();
            payload.extend_from_slice(&(chapter.len() as u32).to_be_bytes());
            payload.extend_from_slice(&[0, 0]);
            payload.extend_from_slice(&chapter);
        }
        let file = id3_frame_file(b"CHAP", &payload[10..]);
        assert_eq!(probe(file.path(), false).unwrap().sample_rate, 8_000);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert_eq!(decode_remaining(&mut source), [0.5]);
    }

    #[test]
    fn native_interleave_reuses_storage_and_replaces_previous_packet() {
        use symphonia::core::audio::{AudioBuffer, AudioSpec};
        let mut audio = AudioBuffer::<i16>::new(AudioSpec::new(48_000, Channels::Discrete(2)), 3);
        audio.resize(1, &[16_384, -16_384]);
        audio.resize(3, &[8_192, -8_192]);
        let mut output = Vec::with_capacity(32);
        let allocation = output.as_ptr();
        interleave_audio(
            GenericAudioBufferRef::S16(&audio),
            0..audio.frames(),
            &mut output,
        )
        .unwrap();
        assert_eq!(output, [0.5, -0.5, 0.25, -0.25, 0.25, -0.25]);
        audio.resize(1, &[0, 0]);
        interleave_audio(
            GenericAudioBufferRef::S16(&audio),
            0..audio.frames(),
            &mut output,
        )
        .unwrap();
        assert_eq!(output, [0.5, -0.5]);
        audio.clear();
        interleave_audio(
            GenericAudioBufferRef::S16(&audio),
            0..audio.frames(),
            &mut output,
        )
        .unwrap();
        assert!(output.is_empty());
        assert_eq!(output.as_ptr(), allocation);
    }

    #[test]
    fn native_vorbis_bitrate_includes_suppressed_primer() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(include_bytes!("../tests/fixtures/vorbis-bitrate.ogg"))
            .unwrap();
        let open =
            || Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        let mut inspected = open();
        let format = inspected.format.as_mut().unwrap();
        format
            .seek(
                SeekMode::Accurate,
                SeekTo::Timestamp {
                    ts: symphonia::core::units::Timestamp::ZERO,
                    track_id: inspected.track,
                },
            )
            .unwrap();
        let mut bytes = 0_u64;
        let mut encoded = 0_u64;
        let mut primer = 0_u64;
        while let Some(packet) = format.next_packet().unwrap() {
            if packet.track_id != inspected.track {
                continue;
            }
            bytes += packet.data.len() as u64;
            encoded += packet.dur.get() + packet.trim_start.get() + packet.trim_end.get();
            primer += packet.trim_start.get();
        }
        assert!(primer > 0, "fixture must declare an overlap primer");
        let rate = u64::from(inspected.info.sample_rate);
        let expected = (bytes * 8 * rate + encoded / 2) / encoded;
        let mut source = open();
        let pcm = decode_remaining(&mut source);
        assert!(pcm.iter().any(|sample| sample.abs() > 0.01));
        assert_eq!(source.completed_bitrate(), Some(expected));
        source.seek(0.0).unwrap();
        decode_remaining(&mut source);
        assert_eq!(source.completed_bitrate(), None);
    }

    // A real, seekable Ogg/Opus file without external tools or binary fixtures.
    fn opus_file() -> tempfile::NamedTempFile {
        opus_file_with_mapping(false)
    }

    fn ogg_page(file: &mut File, sequence: u32, flags: u8, granule: u64, packets: &[&[u8]]) {
        let mut page = Vec::new();
        page.extend_from_slice(b"OggS\0");
        page.push(flags);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&1_u32.to_le_bytes());
        page.extend_from_slice(&sequence.to_le_bytes());
        page.extend_from_slice(&[0; 4]);
        let segments = packets
            .iter()
            .map(|packet| packet.len() / 255 + 1)
            .sum::<usize>();
        page.push(segments as u8);
        for packet in packets {
            page.extend(std::iter::repeat_n(255, packet.len() / 255));
            page.push((packet.len() % 255) as u8);
        }
        for packet in packets {
            page.extend_from_slice(packet);
        }
        let mut crc = Crc32::new(0);
        crc.process_buf_bytes(&page);
        page[22..26].copy_from_slice(&crc.crc().to_le_bytes());
        file.write_all(&page).unwrap();
    }

    fn opus_file_with_mapping(mapped: bool) -> tempfile::NamedTempFile {
        let mut file = tempfile::Builder::new().suffix(".opus").tempfile().unwrap();
        let mut encoder =
            opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Audio).unwrap();
        let preskip = encoder.get_lookahead().unwrap() as u16;
        let mut header = vec![0_u8; 19];
        header[..8].copy_from_slice(b"OpusHead");
        header[8] = 1;
        header[9] = 1;
        header[10..12].copy_from_slice(&preskip.to_le_bytes());
        header[12..16].copy_from_slice(&48_000_u32.to_le_bytes());
        if mapped {
            // Family 1 with one uncoupled mono stream is valid Opus, but needs
            // the FFmpeg backend rather than the native family-0 decoder.
            header[18] = 1;
            header.extend_from_slice(&[1, 0, 0]);
        }
        ogg_page(file.as_file_mut(), 0, 2, 0, &[&header]);
        ogg_page(file.as_file_mut(), 1, 0, 0, &[b"OpusTags\0\0\0\0\0\0\0\0"]);
        let total = 96_000 + usize::from(preskip);
        let packets = total.div_ceil(960);
        let mut encoded = [0_u8; 4000];
        // Nonperiodic input gives cross-correlation a unique sample alignment,
        // unlike a tone whose adjacent periods can look almost identical.
        let mut noise = 0x1234_5678_u32;
        for index in 0..packets {
            let input: [f32; 960] = std::array::from_fn(|offset| {
                let sample = index * 960 + offset;
                if sample >= 96_000 {
                    0.0
                } else {
                    noise ^= noise << 13;
                    noise ^= noise >> 17;
                    noise ^= noise << 5;
                    noise as i32 as f32 / i32::MAX as f32 * 0.5
                }
            });
            let count = encoder.encode_float(&input, &mut encoded).unwrap();
            ogg_page(
                file.as_file_mut(),
                index as u32 + 2,
                if index + 1 == packets { 4 } else { 0 },
                ((index + 1) * 960).min(total) as u64,
                &[&encoded[..count]],
            );
        }
        file
    }

    #[test]
    fn native_seek_duration_hint_cannot_precede_positive_origin() {
        let first = 688.0 / 48_000.0;
        for end in [None, Some(0.0), Some(100.0 / 48_000.0), Some(first)] {
            for anchor in [-0.08, 0.0, first, 1200.0 / 48_000.0] {
                let actual = native_seek_anchor(anchor, first, end, 48_000);
                assert!(actual >= first, "{anchor:?}, {end:?}");
                if end.is_some() {
                    assert_eq!(actual, first);
                }
            }
        }
    }

    #[test]
    fn opus_positive_origin_single_eos_page_repeated_seeks_preserve_pcm_and_timestamps() {
        let mut file = tempfile::Builder::new().suffix(".opus").tempfile().unwrap();
        let mut header = b"OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0".to_vec();
        assert_eq!(header.len(), 19);
        // 312 samples of pre-skip; the EOS granule puts encoded origin at 688
        // and presented PCM at 1000..1648, not at media time zero.
        header[10..12].copy_from_slice(&312_u16.to_le_bytes());
        ogg_page(file.as_file_mut(), 0, 2, 0, &[&header]);
        ogg_page(file.as_file_mut(), 1, 0, 0, &[b"OpusTags\0\0\0\0\0\0\0\0"]);
        let mut encoder =
            opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Audio).unwrap();
        let mut decoder = opus::Decoder::new(48_000, opus::Channels::Mono).unwrap();
        let mut packets = Vec::new();
        let mut expected = Vec::new();
        let mut noise = 0x1234_5678_u32;
        for index in 0..2 {
            let input: [f32; 480] = std::array::from_fn(|_| {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                noise as i32 as f32 / i32::MAX as f32 * 0.5
            });
            let mut encoded = [0_u8; 4000];
            let count = encoder.encode_float(&input, &mut encoded).unwrap();
            let packet = encoded[..count].to_vec();
            let mut decoded = [0.0_f32; 480];
            assert_eq!(
                decoder.decode_float(&packet, &mut decoded, false).unwrap(),
                480
            );
            expected.extend_from_slice(&decoded[if index == 0 { 312 } else { 0 }..]);
            packets.push(packet);
        }
        ogg_page(file.as_file_mut(), 2, 4, 1960, &[&packets[0], &packets[1]]);

        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        let (initial, spans) = capture_spans(&mut source);
        assert_eq!(initial, expected);
        assert_eq!(initial.len(), 648);
        assert_eq!(
            spans.iter().map(|span| span.frames).collect::<Vec<_>>(),
            [168, 480]
        );
        // Symphonia truncates 688/48000 to integer nanoseconds before Source
        // adds sample-exact leading trim and seek discard offsets.
        let encoded_origin = (688_u64 * 1_000_000_000 / 48_000) as f64 * 1e-9;
        for (span, sample) in spans.iter().zip([1000, 1168]) {
            let expected_start = encoded_origin + f64::from(sample - 688) / 48_000.0;
            assert!((span.media_start - expected_start).abs() < 1e-12);
        }
        for target in [0, 0, 688, 999, 1000, 1001, 1168, 1647, 1648, 1800, 1100, 0] {
            source.seek(f64::from(target) / 48_000.0).unwrap();
            let (actual, spans) = capture_spans(&mut source);
            let offset = (target.max(1000) - 1000).min(648) as usize;
            assert_eq!(actual, expected[offset..], "seek sample {target}");
            let mut count = 0;
            for span in spans {
                assert_eq!(span.position, count as u64);
                assert_eq!(span.discontinuity, count == 0);
                let sample = 1000 + offset + count;
                let expected_start = encoded_origin + (sample - 688) as f64 / 48_000.0;
                assert!((span.media_start - expected_start).abs() < 1e-12);
                count += span.frames;
            }
            assert_eq!(count, 648 - offset, "seek sample {target}");
            assert!(source.next_frames().unwrap().is_none());
        }
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn automatic_fallback_preserves_selected_pcm_and_initial_position() {
        let file = opus_file_with_mapping(true);
        let mut reference =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Ffmpeg, true).unwrap();
        let expected = decode_remaining(&mut reference);
        for start in [0.0, 0.125] {
            let mut source = Source::begin_open(
                file.path(),
                PROBE_BUFFER_LEN,
                DecoderHint::Auto,
                true,
                SourceSelection {
                    range: Some(crate::PlaybackRange {
                        start_seconds: 0.4,
                        end_seconds: Some(1.6),
                    }),
                    start,
                },
            )
            .unwrap();
            finish_fixture_open(&mut source);
            assert!(source.uses_ffmpeg());
            assert!((source.info().duration.unwrap() - 1.2).abs() < 1e-9);
            let (samples, timestamp) = source.next_frames().unwrap().unwrap();
            assert!((timestamp - start).abs() < 1e-9);
            let mut actual = samples.to_vec();
            actual.extend(decode_remaining(&mut source));
            let first = ((0.4 + start) * 48_000.0).round() as usize;
            assert_eq!(actual, expected[first..76_800]);
            assert_eq!(source.completed_bitrate(), None);
        }
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn active_render_pins_auto_fallback_decoder() {
        let file = opus_file_with_mapping(true);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Auto, true).unwrap();
        assert!(source.uses_ffmpeg());
        let snapshot = crate::AudioRenderSnapshot::active(
            &source,
            file.path().to_owned(),
            None,
            rivu_format::config::VisualizationSignal::Before,
            Arc::default(),
        );
        let expected = decode_remaining(&mut source);
        assert!(!expected.is_empty());
        let cancelled = AtomicBool::new(false);
        let rendered = crate::render::collect_stream(&snapshot, 2, true, &cancelled).unwrap();
        assert_eq!(rendered.samples, expected);
        assert_eq!(rendered.source_identity, Some(source.identity()));

        let error = crate::render::collect_stream(&snapshot, 2, false, &cancelled).unwrap_err();
        assert!(format!("{error:#}").contains("FFmpeg extension is disabled"));
    }

    #[test]
    fn completed_duration_requires_uninterrupted_origin_traversal() {
        let file = opus_file();
        let mut hints = vec![DecoderHint::Native];
        if cfg!(feature = "ffmpeg") {
            hints.push(DecoderHint::Ffmpeg);
        }
        for hint in hints {
            for seek in [None, Some(0.0), Some(0.1)] {
                let mut source = Source::open(file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
                source.info.duration = None;
                assert_eq!(source.completed_duration(), None);
                if let Some(target) = seek {
                    source.seek(target).unwrap();
                }
                let samples = decode_remaining(&mut source);
                if seek.is_none() {
                    assert_eq!(
                        source.completed_duration(),
                        Some(
                            samples.len() as f64
                                / source.layout.len() as f64
                                / f64::from(source.info.sample_rate)
                        )
                    );
                } else {
                    assert_eq!(source.completed_duration(), None);
                }
            }
        }
    }

    #[test]
    fn native_complete_stream_upgrades_estimate_from_only_encoded_audio_payload() {
        let file = opus_file();
        // Independently inspect this deterministic fixture's one-packet pages:
        // exclude OpusHead/OpusTags and all Ogg framing bytes.
        let bytes = std::fs::read(file.path()).unwrap();
        let mut offset = 0;
        let mut audio_bytes = 0_u64;
        let mut audio_packets = 0_u64;
        while offset < bytes.len() {
            assert_eq!(&bytes[offset..offset + 4], b"OggS");
            let segments = bytes[offset + 26] as usize;
            let payload = bytes[offset + 27..offset + 27 + segments]
                .iter()
                .map(|size| usize::from(*size))
                .sum::<usize>();
            let sequence = u32::from_le_bytes(bytes[offset + 18..offset + 22].try_into().unwrap());
            if sequence >= 2 {
                audio_bytes += payload as u64;
                audio_packets += 1;
            }
            offset += 27 + segments + payload;
        }
        let expected = (audio_bytes * 8 * 48_000 + audio_packets * 960 / 2) / (audio_packets * 960);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        source.info.bitrate_bps = Some(128_000); // A cached scan estimate.
        source.info.bitrate_exact = false;
        assert_eq!(
            source.completed_bitrate(),
            None,
            "primed prefix is not complete"
        );
        assert_eq!(decode_remaining(&mut source).len(), 96_000);
        assert_eq!(source.completed_bitrate(), Some(expected));
        assert_ne!(expected, 128_000);
        assert!(
            !source.info.bitrate_exact,
            "only the completion consumer upgrades metadata"
        );
    }

    fn silent_mpeg_frame(index: u8) -> Vec<u8> {
        let kbps = [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ][index as usize];
        let mut frame = vec![0; 144 * kbps * 1000 / 44_100];
        frame[..4].copy_from_slice(&[0xff, 0xfb, index << 4, 0]);
        // Zero side information/main data describes valid silent granules.
        frame
    }

    fn native_mpeg_file(bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::Builder::new().suffix(".mp3").tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file
    }

    #[test]
    fn native_unmarked_vbr_counts_frames_despite_excessive_demux_trim() {
        let mut bytes = Vec::new();
        for index in std::iter::repeat_n(14, 20).chain(std::iter::repeat_n(1, 80)) {
            bytes.extend_from_slice(&silent_mpeg_frame(index));
        }
        let file = native_mpeg_file(&bytes);
        // Exercise the actual demuxer's bad estimate, not a fabricated trim:
        // its high-rate prefix causes trim requests larger than whole frames.
        let stream = MediaSourceStream::new(
            Box::new(File::open(file.path()).unwrap()),
            MediaSourceStreamOptions::default(),
        );
        let mut format = get_probe()
            .probe(
                &Hint::new(),
                stream,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .unwrap();
        let mut excessive_trim = false;
        while let Some(packet) = format.next_packet().unwrap() {
            excessive_trim |= packet.trim_end.get() > 1152;
        }
        assert!(
            excessive_trim,
            "fixture must exercise uncapped estimated trim"
        );
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert_eq!(source.info.bitrate_bps, Some(320_000));
        assert_eq!(
            source.expected_samples, None,
            "estimated MPEG counts are not authority"
        );
        decode_remaining(&mut source);
        let samples = 100 * 1152;
        let expected = (bytes.len() as u64 * 8 * 44_100 + samples / 2) / samples;
        assert_eq!(source.completed_bitrate(), Some(expected));
        assert_ne!(expected, 320_000);
    }

    #[test]
    fn native_mpeg_summary_authority_survives_truncated_scan_estimate() {
        for id in [b"Xing", b"Info"] {
            let mut tag = silent_mpeg_frame(11);
            let audio = silent_mpeg_frame(11).repeat(8);
            tag[36..40].copy_from_slice(id);
            tag[40..44].copy_from_slice(&3_u32.to_be_bytes());
            tag[44..48].copy_from_slice(&8_u32.to_be_bytes());
            let size = (tag.len() + audio.len()) as u32;
            tag[48..52].copy_from_slice(&size.to_be_bytes());
            tag.extend_from_slice(&audio);
            for (truncate, declared_bytes, extra_byte) in [
                (false, true, false),
                (true, true, false),
                (true, false, false),
                (false, true, true),
            ] {
                let mut bytes = tag.clone();
                if !declared_bytes {
                    bytes[40..44].copy_from_slice(&1_u32.to_be_bytes());
                }
                if truncate {
                    bytes.truncate(bytes.len() - 200);
                }
                if extra_byte {
                    bytes.push(0);
                }
                let file = native_mpeg_file(&bytes);
                let mut source =
                    Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false)
                        .unwrap();
                assert_eq!(source.expected_samples, Some(8 * 1152));
                if (truncate || extra_byte) && declared_bytes {
                    assert_eq!(source.info.bitrate_bps, None);
                }
                decode_remaining(&mut source);
                let expected = if truncate || extra_byte {
                    None
                } else {
                    let samples = 8 * 1152;
                    Some((audio.len() as u64 * 8 * 44_100 + samples / 2) / samples)
                };
                assert_eq!(
                    source.completed_bitrate(),
                    expected,
                    "{id:?}, truncated={truncate}"
                );
            }
        }
    }

    #[test]
    fn native_vbri_skipped_audio_frame_is_not_complete_measurement() {
        let mut bytes = silent_mpeg_frame(9).repeat(3);
        let size = bytes.len() as u32;
        bytes[36..40].copy_from_slice(b"VBRI");
        bytes[40..42].copy_from_slice(&1_u16.to_be_bytes());
        bytes[46..50].copy_from_slice(&size.to_be_bytes());
        bytes[50..54].copy_from_slice(&3_u32.to_be_bytes());
        bytes[54..56].copy_from_slice(&1_u16.to_be_bytes());
        bytes[56..58].copy_from_slice(&1_u16.to_be_bytes());
        bytes[58..60].copy_from_slice(&4_u16.to_be_bytes());
        bytes[60..62].copy_from_slice(&3_u16.to_be_bytes());
        bytes[62..66].copy_from_slice(&size.to_be_bytes());
        let file = native_mpeg_file(&bytes);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert_eq!(source.expected_samples, Some(3 * 1152));
        // Symphonia currently consumes the VBRI-bearing first audio frame as a
        // tag. Do not pretend its bytes/samples were successfully decoded.
        assert_eq!(decode_remaining(&mut source).len(), 2 * 1152 * 2);
        assert_eq!(source.completed_bitrate(), None);
    }

    #[test]
    fn seeking_ranges_and_failed_decode_never_publish_complete_statistics() {
        let file = opus_file();
        for seek in [0.0, 0.5] {
            let mut source =
                Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
            source.seek(seek).unwrap();
            decode_remaining(&mut source);
            assert_eq!(source.completed_bitrate(), None);
        }
        for end in [None, Some(0.5)] {
            let mut source = open_selected(
                file.path(),
                DecoderHint::Native,
                false,
                Some(crate::PlaybackRange {
                    start_seconds: 0.0,
                    end_seconds: end,
                }),
            );
            decode_remaining(&mut source);
            assert_eq!(source.completed_bitrate(), None);
        }
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        let mut budget = 64;
        assert!(
            source
                .read_next_with_reader(None, &mut budget, |format| {
                    let mut packet = format.next_packet()?.unwrap();
                    packet.data = Box::from([0xff]); // Opus code 3 without its frame-count byte.
                    Ok(Some(packet))
                })
                .is_err()
        );
        decode_remaining(&mut source);
        assert_eq!(source.completed_bitrate(), None);
    }

    #[test]
    fn native_other_stream_packets_do_not_change_selected_audio_average() {
        let file = pcm_file();
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        let mut injected = false;
        loop {
            let mut budget = 64;
            let step = source
                .read_next_with_reader(None, &mut budget, |format| {
                    if !injected {
                        injected = true;
                        return Ok(Some(symphonia::core::packet::Packet::new(
                            u32::MAX,
                            symphonia::core::units::Timestamp::ZERO,
                            symphonia::core::units::Duration::new(1),
                            vec![0; 100_000],
                        )));
                    }
                    format.next_packet()
                })
                .unwrap();
            if step == DecodeStep::Eof {
                break;
            }
        }
        assert_eq!(source.completed_bitrate(), Some(705_600));
    }

    #[track_caller]
    fn decode_remaining(source: &mut Source) -> Vec<f32> {
        let mut samples = Vec::new();
        while let Some((frames, _)) = source.next_frames().unwrap() {
            samples.extend_from_slice(frames);
        }
        samples
    }

    #[test]
    fn opus_seek_discards_whole_preroll_packets_without_reusing_pcm() {
        let file = opus_file();
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Auto, false).unwrap();
        let reference = decode_remaining(&mut source);
        assert_eq!(reference.len(), 96_000);
        for target in [1.0, 0.0, 0.005, 0.01, 1.137] {
            source.seek(target).unwrap();
            let actual = decode_remaining(&mut source);
            let offset = (target * 48_000.0).round() as usize;
            assert_eq!(actual.len(), reference.len() - offset);
            // Resetting Opus and decoding preroll does not reproduce every
            // adaptive decoder state from uninterrupted playback. Compare
            // temporal alignment, not a pinned signal-error tolerance.
            // Include the entire 80 ms preroll in the candidate range so that
            // an early packet prefix cannot masquerade as the requested audio.
            let window = &actual[..960];
            let first = offset.saturating_sub(3840);
            let last = (offset + 3840).min(reference.len() - window.len());
            let best = (first..=last)
                .map(|candidate| {
                    let (dot, power) = window
                        .iter()
                        .zip(&reference[candidate..candidate + window.len()])
                        .fold((0.0_f64, 0.0_f64), |(dot, power), (actual, expected)| {
                            let expected = f64::from(*expected);
                            (
                                dot + f64::from(*actual) * expected,
                                power + expected * expected,
                            )
                        });
                    // The actual window's norm is constant across candidates.
                    (candidate, dot / power.sqrt())
                })
                .max_by(|(_, left), (_, right)| left.total_cmp(right))
                .unwrap()
                .0;
            assert_eq!(
                best, offset,
                "Seek must start at the requested sample for {target}s"
            );
        }
    }

    #[test]
    fn seek_to_explicit_segment_end_is_exhausted_and_can_seek_back() {
        let file = opus_file();
        let duration = probe(file.path(), false).unwrap().duration.unwrap();
        let mut source = open_selected(
            file.path(),
            DecoderHint::Auto,
            false,
            Some(crate::PlaybackRange {
                start_seconds: 0.0,
                end_seconds: Some(duration),
            }),
        );
        for target in [duration, duration + 1.0] {
            source.seek(target).unwrap();
            assert!(source.next_frames().unwrap().is_none());
            assert!(source.next_frames().unwrap().is_none());
            source.seek(0.0).unwrap();
            assert_eq!(decode_remaining(&mut source).len(), 96_000);
        }
    }

    // Real fixed-block FLAC frames, without an encoder process or binary fixture.
    // Each one-second mono block has its own constant value so seek alignment is
    // visible. The declared sample count can deliberately underestimate the data.
    pub(crate) fn constant_flac_file(reported_samples: u64, blocks: u8) -> tempfile::NamedTempFile {
        use symphonia::core::checksum::{Crc8Ccitt, Crc16Ansi};

        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut info = [0; 34];
        info[..2].copy_from_slice(&8000_u16.to_be_bytes());
        info[2..4].copy_from_slice(&8000_u16.to_be_bytes());
        info[10..18]
            .copy_from_slice(&((8000_u64 << 44) | (15 << 36) | reported_samples).to_be_bytes());
        file.write_all(b"fLaC\x80\0\0\x22").unwrap();
        file.write_all(&info).unwrap();
        for number in 0..blocks {
            // Fixed blocking, explicit 16-bit block length, 8 kHz, mono, 16 bits.
            let mut frame = vec![0xff, 0xf8, 0x74, 0x08, number];
            frame.extend_from_slice(&7999_u16.to_be_bytes());
            let mut crc8 = Crc8Ccitt::new(0);
            crc8.process_buf_bytes(&frame);
            frame.push(crc8.crc());
            frame.push(0); // Constant subframe, no wasted bits.
            frame.extend_from_slice(&(i16::from(number) * 1000 - 5000).to_be_bytes());
            let mut crc16 = Crc16Ansi::new(0);
            crc16.process_buf_bytes(&frame);
            frame.extend_from_slice(&crc16.crc().to_be_bytes());
            file.write_all(&frame).unwrap();
        }
        file
    }

    pub(crate) fn tagged_flac_file(title: &str) -> tempfile::NamedTempFile {
        let audio = constant_flac_file(8000, 1);
        let bytes = std::fs::read(audio.path()).unwrap();
        let comments = [
            format!("TITLE={title}"),
            "ARTIST=演奏者".to_owned(),
            "ALBUM=Album".to_owned(),
            "TRACKNUMBER=3/12".to_owned(),
            "DISCNUMBER=2/4".to_owned(),
            "DATE=2024-09".to_owned(),
            "REPLAYGAIN_TRACK_PEAK=0.8".to_owned(),
        ];
        let payload = flac_comments(comments.iter().map(String::as_str));
        let mut file = tempfile::Builder::new().suffix(".flac").tempfile().unwrap();
        file.write_all(b"fLaC\0\0\0\x22").unwrap();
        file.write_all(&bytes[8..42]).unwrap();
        file.write_all(&[0x84]).unwrap(); // Final block: Vorbis comments.
        file.write_all(&(payload.len() as u32).to_be_bytes()[1..])
            .unwrap();
        file.write_all(&payload).unwrap();
        file.write_all(&bytes[42..]).unwrap();
        file
    }

    fn flac_comments<'a>(comments: impl ExactSizeIterator<Item = &'a str>) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0_u32.to_le_bytes()); // Empty vendor string.
        payload.extend_from_slice(&(comments.len() as u32).to_le_bytes());
        for comment in comments {
            payload.extend_from_slice(&(comment.len() as u32).to_le_bytes());
            payload.extend_from_slice(comment.as_bytes());
        }
        payload
    }

    #[test]
    fn mono_flac_preserves_declared_position() {
        let audio = constant_flac_file(8000, 1);
        let bytes = std::fs::read(audio.path()).unwrap();
        let mut source =
            Source::open(audio.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert_eq!(source.layout(), [Channel::FrontCenter]);
        let samples = decode_remaining(&mut source);
        assert_eq!(samples, vec![-5000.0 / 32768.0; 8000]);

        for (mask, expected) in [
            ("0X0001", Channel::FrontLeft),
            ("0x8", Channel::Lfe),
            ("0x3", Channel::FrontCenter),
        ] {
            let comment = format!("waveformatextensible_channel_mask={mask}");
            // Exhaust the ordinary metadata item budget before the explicit FL mask.
            let mut comments = if expected == Channel::FrontLeft {
                vec!["COMMENT=x"; 4096]
            } else {
                Vec::new()
            };
            comments.push(&comment);
            let payload = flac_comments(comments.into_iter());
            let mut block = vec![0x84]; // Final FLAC metadata block.
            block.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
            block.extend_from_slice(&payload);

            let mut flac = tempfile::Builder::new().suffix(".flac").tempfile().unwrap();
            flac.write_all(b"fLaC\0\0\0\x22").unwrap();
            flac.write_all(&bytes[8..42]).unwrap();
            flac.write_all(&block).unwrap();
            flac.write_all(&bytes[42..]).unwrap();

            let mut ogg = tempfile::Builder::new().suffix(".oga").tempfile().unwrap();
            let mut identification = b"\x7fFLAC\x01\x00\x00\x01fLaC\0\0\0\x22".to_vec();
            identification.extend_from_slice(&bytes[8..42]);
            ogg_page(ogg.as_file_mut(), 0, 2, 0, &[&identification]);
            ogg_page(ogg.as_file_mut(), 1, 0, 0, &[&block]);
            ogg_page(ogg.as_file_mut(), 2, 4, 8000, &[&bytes[42..]]);

            let mut mkv = tempfile::Builder::new().suffix(".mka").tempfile().unwrap();
            let mut private = bytes[..42].to_vec();
            private[4] = 0; // A comment block follows STREAMINFO.
            private.extend_from_slice(&block);
            mkv.write_all(&matroska_flac_fixture(&private, &bytes[42..]))
                .unwrap();

            for file in [&flac, &ogg, &mkv] {
                let mut source =
                    Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false)
                        .unwrap();
                assert_eq!(source.layout(), [expected]);
                assert_eq!(decode_remaining(&mut source), samples);
            }
        }
    }

    #[test]
    fn mono_iso_media_preserves_declared_position() {
        // 160 samples of the FFmpeg sine source at 8 kHz. The MP4 carries a
        // FLAC LFE mask in dfLa, and the MOV carries a front-left chan bitmap.
        for (bytes, suffix, expected) in [
            (
                include_bytes!("../tests/fixtures/mono-lfe-flac.mp4").as_slice(),
                ".mp4",
                Channel::Lfe,
            ),
            (
                include_bytes!("../tests/fixtures/mono-left-pcm.mov").as_slice(),
                ".mov",
                Channel::FrontLeft,
            ),
        ] {
            let mut file = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
            file.write_all(bytes).unwrap();
            let mut source =
                Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
            assert_eq!(source.layout(), [expected]);
            assert_eq!(decode_remaining(&mut source).len(), 160);
        }
    }

    #[test]
    fn mono_mov_rejects_unsupported_explicit_position() {
        let mut bytes = include_bytes!("../tests/fixtures/mono-left-pcm.mov").to_vec();
        let chan = bytes.windows(4).position(|bytes| bytes == b"chan").unwrap();
        // Core Audio bitmap bit 21 names top side left, which Rivu cannot route.
        bytes[chan + 12..chan + 16].copy_from_slice(&(1_u32 << 21).to_be_bytes());
        let mut file = tempfile::Builder::new().suffix(".mov").tempfile().unwrap();
        file.write_all(&bytes).unwrap();
        let error = Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false)
            .err()
            .expect("unsupported explicit speaker position must fail");
        assert!(
            error.chain().any(|cause| cause
                .to_string()
                .contains("unsupported or unspecified speaker position")),
            "{error:#}"
        );
    }

    fn matroska_flac_fixture(codec_private: &[u8], frame: &[u8]) -> Vec<u8> {
        fn element(id: u32, payload: &[u8]) -> Vec<u8> {
            let id_bytes = id.to_be_bytes();
            let mut bytes = id_bytes[(id.leading_zeros() / 8) as usize..].to_vec();
            bytes.extend_from_slice(&((1_u64 << 56) | payload.len() as u64).to_be_bytes());
            bytes.extend_from_slice(payload);
            bytes
        }

        let mut header = element(0x4282, b"matroska");
        header.extend(element(0x4287, &[4])); // DocTypeVersion.
        header.extend(element(0x4285, &[2])); // DocTypeReadVersion.
        let mut file = element(0x1a45_dfa3, &header);

        let mut audio = element(0xb5, &8000_f64.to_be_bytes());
        audio.extend(element(0x9f, &[1])); // Channels.
        audio.extend(element(0x6264, &[16])); // BitDepth.
        let mut track = element(0xd7, &[1]); // TrackNumber.
        track.extend(element(0x73c5, &[1])); // TrackUID.
        track.extend(element(0x83, &[2])); // Audio track.
        track.extend(element(0x86, b"A_FLAC"));
        track.extend(element(0x63a2, codec_private));
        track.extend(element(0xe1, &audio));

        let mut block = vec![0x81, 0, 0, 0x80]; // Track 1, time zero, keyframe.
        block.extend_from_slice(frame);
        let mut cluster = element(0xe7, &[0]); // Cluster timestamp.
        cluster.extend(element(0xa3, &block));
        let mut info = element(0x002a_d7b1, &1_000_000_u32.to_be_bytes());
        info.extend(element(0x4d80, b"rivu-test")); // MuxingApp.
        info.extend(element(0x5741, b"rivu-test")); // WritingApp.
        let mut segment = element(0x1549_a966, &info);
        segment.extend(element(0x1654_ae6b, &element(0xae, &track)));
        segment.extend(element(0x1f43_b675, &cluster));
        file.extend(element(0x1853_8067, &segment));
        file
    }

    fn assert_tagged_flac_info(info: &MediaInfo, title: &str) {
        assert_eq!(info.title, title);
        assert_eq!(info.artist, "演奏者");
        assert_eq!(info.album, "Album");
        assert_eq!(info.track_number, Some(3));
        assert_eq!(info.disc_number, Some(2));
        assert_eq!(info.release_date.as_deref(), Some("2024-09"));
        assert_eq!(info.sample_rate, 8000);
        assert_eq!(info.channels, 1);
        assert_eq!(info.bits_per_sample, Some(16));
        assert_eq!(info.duration, Some(1.0));
    }

    #[test]
    fn lofty_tags_match_across_decoders_without_changing_audio_facts() {
        let file = tagged_flac_file("Tagged title");
        for hint in [DecoderHint::Native, DecoderHint::Auto, DecoderHint::Ffmpeg] {
            if hint == DecoderHint::Ffmpeg && !cfg!(feature = "ffmpeg") {
                continue;
            }
            let mut source = Source::open(file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
            assert_tagged_flac_info(source.info(), "Tagged title");
            assert_eq!(source.replaygain_track_peak(), Some(0.8));
            assert_eq!(decode_remaining(&mut source), vec![-5000.0 / 32768.0; 8000]);
            source.seek(0.0).unwrap();
            assert_eq!(source.replaygain_track_peak(), Some(0.8));
            assert_eq!(decode_remaining(&mut source), vec![-5000.0 / 32768.0; 8000]);
        }
    }

    #[test]
    fn unsupported_descriptive_tags_do_not_fall_back_to_decoder_metadata() {
        use crate::test_support::matroska_element as element;

        let mut file = opening_prefix_file(0, true);
        let mut bytes = std::fs::read(file.path()).unwrap();
        let header_len = u64::from_be_bytes(bytes[4..12].try_into().unwrap()) & ((1_u64 << 56) - 1);
        let segment_size = 12 + header_len as usize + 4;
        let mut simple = element(&[0x45, 0xa3], b"TITLE");
        simple.extend(element(&[0x44, 0x87], b"Decoder-only title"));
        let mut tag = element(&[0x63, 0xc0], &[]);
        tag.extend(element(&[0x67, 0xc8], &simple));
        let tags = element(&[0x12, 0x54, 0xc3, 0x67], &element(&[0x73, 0x73], &tag));
        bytes.splice(segment_size + 8..segment_size + 8, tags);
        let size = (1_u64 << 56) | (bytes.len() - segment_size - 8) as u64;
        bytes[segment_size..segment_size + 8].copy_from_slice(&size.to_be_bytes());
        file.rewind().unwrap();
        file.write_all(&bytes).unwrap();

        let source_file = RegularFile::open(file.path()).unwrap();
        assert_eq!(
            read_tags(&source_file, TagEncoding::Declared).unwrap(),
            None
        );
        let expected_title = file.path().file_stem().unwrap().to_string_lossy();
        for hint in [DecoderHint::Native, DecoderHint::Auto, DecoderHint::Ffmpeg] {
            if hint == DecoderHint::Ffmpeg && !cfg!(feature = "ffmpeg") {
                continue;
            }
            let mut source = Source::open(
                file.path(),
                PROBE_BUFFER_LEN,
                hint,
                cfg!(feature = "ffmpeg"),
            )
            .unwrap();
            assert_eq!(source.info().title, expected_title);
            assert!(source.info().artist.is_empty());
            assert!(source.info().album.is_empty());
            assert_eq!(source.info().sample_rate, 8000);
            assert_eq!(decode_remaining(&mut source), [0.5, -0.5]);
        }
    }

    #[test]
    fn playback_and_pcm_opens_bypass_descriptive_metadata_for_all_decoders() {
        let file = tagged_flac_file("Library owns this title");
        let expected_title = file.path().file_stem().unwrap().to_string_lossy();
        for hint in [DecoderHint::Native, DecoderHint::Auto, DecoderHint::Ffmpeg] {
            if hint == DecoderHint::Ffmpeg && !cfg!(feature = "ffmpeg") {
                continue;
            }
            let sources = [
                Source::begin_open(
                    file.path(),
                    PROBE_BUFFER_LEN,
                    hint,
                    cfg!(feature = "ffmpeg"),
                    SourceSelection::default(),
                )
                .unwrap(),
                Source::open_with_cancel(
                    file.path(),
                    PROBE_BUFFER_LEN,
                    hint,
                    cfg!(feature = "ffmpeg"),
                    SourceMetadata::PlaybackPeak,
                    SourceSelection::default(),
                    None,
                )
                .unwrap(),
                Source::open_file_with_cancel(
                    file.path(),
                    RegularFile::open(file.path()).unwrap(),
                    PROBE_BUFFER_LEN,
                    hint,
                    cfg!(feature = "ffmpeg"),
                    SourceMetadata::PcmOnly,
                    SourceSelection::default(),
                    None,
                )
                .unwrap(),
            ];
            for (mut source, expected_peak) in sources.into_iter().zip([Some(0.8), Some(0.8), None])
            {
                finish_fixture_open(&mut source);
                assert_eq!(source.info().title, expected_title);
                assert!(source.info().artist.is_empty());
                assert!(source.info().album.is_empty());
                assert_eq!(source.replaygain_track_peak(), expected_peak);
                assert_eq!(decode_remaining(&mut source), vec![-5000.0 / 32768.0; 8000]);
            }
        }
    }

    #[test]
    fn probing_tags_uses_and_rewinds_the_already_opened_object() {
        let original = tagged_flac_file("Original title");
        let replacement = tagged_flac_file("Replacement title");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audio.flac");
        let next = directory.path().join("next.flac");
        std::fs::copy(original.path(), &path).unwrap();
        let mut file = File::open(&path).unwrap();
        file.seek(std::io::SeekFrom::Start(42)).unwrap();
        std::fs::copy(replacement.path(), &next).unwrap();
        std::fs::rename(next, &path).unwrap();
        let info = probe_file(&path, file, false).unwrap();
        assert_tagged_flac_info(&info, "Original title");
        assert_tagged_flac_info(&probe(&path, false).unwrap(), "Replacement title");
    }

    #[test]
    fn native_flac_physical_end_seeks_reach_eof_and_can_seek_back() {
        let file = constant_flac_file(96_000, 12);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert_eq!(source.info().duration, Some(12.0));
        let reference = decode_remaining(&mut source);
        assert_eq!(reference.len(), 96_000);
        for target in [12.0, 13.0] {
            source.seek(target).unwrap();
            assert!(source.next_frames().unwrap().is_none());
            assert!(source.next_frames().unwrap().is_none());
            assert_eq!(source.completed_bitrate(), None);
            for restart in [0.0, 5.25, 12.0 - 1.0 / 8000.0] {
                source.seek(restart).unwrap();
                let offset = (restart * 8000.0).round() as usize;
                assert_eq!(decode_remaining(&mut source), reference[offset..]);
            }
        }
    }

    #[test]
    fn native_flac_underestimated_duration_keeps_seek_and_cue_samples() {
        let file = constant_flac_file(64_000, 12);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert_eq!(source.info().duration, Some(8.0));
        let reference = decode_remaining(&mut source);
        assert_eq!(reference.len(), 96_000);
        for target in [7.5, 8.0, 9.25, 12.0, 13.0] {
            source.seek(target).unwrap();
            let offset = ((target * 8000.0).round() as usize).min(reference.len());
            assert_eq!(decode_remaining(&mut source), reference[offset..]);
        }
        for end_seconds in [Some(11.0), None] {
            let mut source = open_selected(
                file.path(),
                DecoderHint::Native,
                false,
                Some(crate::PlaybackRange {
                    start_seconds: 9.0,
                    end_seconds,
                }),
            );
            let end = (end_seconds.unwrap_or(12.0) * 8000.0) as usize;
            assert_eq!(decode_remaining(&mut source), reference[72_000..end]);
            source.seek(end_seconds.unwrap_or(12.0) - 9.0).unwrap();
            assert!(source.next_frames().unwrap().is_none());
            source.seek(0.5).unwrap();
            assert_eq!(decode_remaining(&mut source), reference[76_000..end]);
        }
    }

    #[test]
    fn native_flac_end_seek_does_not_hide_truncated_audio() {
        let file = constant_flac_file(96_000, 11);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        // The advertised final sample is absent, not merely an exclusive endpoint.
        assert!(source.seek(12.0).is_err());
    }

    #[test]
    fn rejected_seek_preserves_decoder_traversal_and_completion_statistics() {
        let file = constant_flac_file(96_000, 12);
        for hint in [DecoderHint::Native, DecoderHint::Ffmpeg] {
            if hint == DecoderHint::Ffmpeg && !cfg!(feature = "ffmpeg") {
                continue;
            }
            let mut reference = Source::open(file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
            let expected = decode_remaining(&mut reference);
            let expected_bitrate = reference.completed_bitrate();
            let mut source = Source::open(file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
            for target in [f64::NAN, f64::INFINITY, -1.0, 1e300, i64::MAX as f64, 1e16] {
                assert!(source.seek(target).unwrap_err().is::<crate::SeekRejected>());
                assert!(source.complete_stream);
                assert!(source.pending_seek.is_none());
                assert!(source.seek_target.is_none());
            }
            assert_eq!(decode_remaining(&mut source), expected);
            assert_eq!(source.completed_bitrate(), expected_bitrate);
        }
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn empty_ffmpeg_opening_fails_without_an_unbounded_prime() {
        let (_file, mut source) =
            open_prefix(DecoderHint::Ffmpeg, DECODE_WORK_BUDGET * 3 + 1, false);
        for _ in 0..8 {
            match source.poll_open() {
                Ok(false) => {}
                Ok(true) => panic!("an empty selected stream must not finish opening"),
                Err(_) => return,
            }
        }
        panic!("finite packet input must reach its opening failure");
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn ffmpeg_exhausted_initial_selection_keeps_valid_source_and_seek_back() {
        let file = pcm_file();
        let mut reference =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Ffmpeg, true).unwrap();
        let expected = decode_remaining(&mut reference);
        for range in [
            None,
            Some(crate::PlaybackRange {
                start_seconds: 0.5,
                end_seconds: None,
            }),
            Some(crate::PlaybackRange {
                start_seconds: 0.5,
                end_seconds: Some(1.5),
            }),
        ] {
            let mut source = Source::begin_open(
                file.path(),
                PROBE_BUFFER_LEN,
                DecoderHint::Ffmpeg,
                true,
                SourceSelection {
                    range,
                    start: 100.0,
                },
            )
            .unwrap();
            finish_fixture_open(&mut source);
            assert!(source.next_frames().unwrap().is_none());
            assert_eq!(source.completed_bitrate(), None);
            source.seek(0.25).unwrap();
            let first = if range.is_some() { 33_075 } else { 11_025 };
            let end = range
                .and_then(|range| range.end_seconds)
                .map_or(expected.len(), |end| (end * 44_100.0) as usize);
            assert_eq!(decode_remaining(&mut source), expected[first..end]);
        }
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn ffmpeg_initial_seek_preserves_unknown_and_underestimated_source_duration() {
        for reported in [0, 64_000, 96_000] {
            let file = constant_flac_file(reported, 12);
            let mut reference =
                Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Ffmpeg, true).unwrap();
            let expected = decode_remaining(&mut reference);
            assert_eq!(expected.len(), 96_000);
            assert_eq!(reference.completed_duration(), Some(12.0));
            for start in [9.25, 100.0] {
                let mut source = Source::begin_open(
                    file.path(),
                    PROBE_BUFFER_LEN,
                    DecoderHint::Ffmpeg,
                    true,
                    SourceSelection { range: None, start },
                )
                .unwrap();
                finish_fixture_open(&mut source);
                let offset = ((start * 8000.0) as usize).min(expected.len());
                assert_eq!(decode_remaining(&mut source), expected[offset..]);
                assert_eq!(source.completed_duration(), None);
                source.seek(0.0).unwrap();
                assert_eq!(decode_remaining(&mut source), expected);
                assert_eq!(source.completed_duration(), None);
            }
        }
    }

    fn pcm_file() -> tempfile::NamedTempFile {
        crate::test_support::i16_wav_file(
            "",
            1,
            44_100,
            (0..88_200).map(|index| ((index * 37) % 32_768) as i16 - 16_384),
        )
    }

    fn assert_incremental_pcm_start(hint: DecoderHint, ffmpeg_enabled: bool) {
        let file = pcm_file();
        let mut reference =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        let expected = decode_remaining(&mut reference);
        let mut source = Source::begin_open(
            file.path(),
            PROBE_BUFFER_LEN,
            hint,
            ffmpeg_enabled,
            SourceSelection::default(),
        )
        .unwrap();
        finish_fixture_open(&mut source);
        assert_eq!(
            decode_remaining(&mut source),
            expected,
            "first-frame PCM must not be lost"
        );

        for (range, start, first, end) in [
            (None, 0.2, 8_820, 88_200),
            (Some((0.0, 1.6)), 0.0, 0, 70_560),
            (Some((0.4, 1.6)), 0.2, 26_460, 70_560),
            (Some((0.4, 1.6)), 1.2, 70_560, 70_560),
            (Some((0.4, 1.6)), 1.3, 70_560, 70_560),
        ] {
            let mut source = Source::begin_open(
                file.path(),
                PROBE_BUFFER_LEN,
                hint,
                ffmpeg_enabled,
                SourceSelection {
                    range: range.map(|(start_seconds, end_seconds)| crate::PlaybackRange {
                        start_seconds,
                        end_seconds: Some(end_seconds),
                    }),
                    start,
                },
            )
            .unwrap();
            finish_fixture_open(&mut source);
            if first != end {
                let (samples, timestamp) = source.next_frames().unwrap().unwrap();
                assert!((timestamp - start).abs() < 1e-9);
                let mut actual = samples.to_vec();
                actual.extend(decode_remaining(&mut source));
                assert_eq!(actual, expected[first..end]);
            } else {
                assert!(source.next_frames().unwrap().is_none());
            }
            assert_eq!(source.completed_bitrate(), None);
        }
    }

    #[test]
    fn incremental_native_open_preserves_pcm_range_and_start_seek() {
        assert_incremental_pcm_start(DecoderHint::Native, false);
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn incremental_ffmpeg_open_preserves_pcm_range_and_start_seek() {
        assert_incremental_pcm_start(DecoderHint::Ffmpeg, true);
    }

    #[test]
    fn stereo_ranges_preserve_channel_pairs_and_sample_accurate_seek_timestamps() {
        let rate = 8_000;
        let samples = (1..=8_192_i16).flat_map(|value| [value, -value]);
        let file = crate::test_support::i16_wav_file("", 2, rate, samples.clone());
        let expected: Vec<_> = samples.map(|sample| f32::from(sample) / 32_768.0).collect();
        for hint in [
            DecoderHint::Native,
            #[cfg(feature = "ffmpeg")]
            DecoderHint::Ffmpeg,
        ] {
            for (start, end) in [(257, 6_147), (4_095, 4_096)] {
                let mut source = open_selected(
                    file.path(),
                    hint,
                    true,
                    Some(crate::PlaybackRange {
                        start_seconds: start as f64 / f64::from(rate),
                        end_seconds: Some(end as f64 / f64::from(rate)),
                    }),
                );
                for offset in [0, 1, end - start, 0] {
                    source.seek(offset as f64 / f64::from(rate)).unwrap();
                    let mut consumed = 0;
                    let expected = &expected[(start + offset) * 2..end * 2];
                    while let Some((samples, timestamp)) = source.next_frames().unwrap() {
                        assert_eq!(samples.len() % 2, 0);
                        assert!(!samples.is_empty());
                        let time = (offset + consumed / 2) as f64 / f64::from(rate);
                        assert!((timestamp - time).abs() < 1e-9);
                        assert_eq!(samples, &expected[consumed..consumed + samples.len()]);
                        consumed += samples.len();
                    }
                    assert_eq!(consumed, expected.len());
                    assert_eq!(source.completed_bitrate(), None);
                }
            }
        }
    }

    #[test]
    fn audio_entries_reject_writerless_fifo_and_fifo_symlink() {
        if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let fifo = directory.path().join("audio.wav");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is a live NUL-terminated path; mkfifo retains no pointer.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let alias = directory.path().join("alias.wav");
        std::os::unix::fs::symlink(&fifo, &alias).unwrap();
        let cancelled = AtomicBool::new(false);
        for path in [&fifo, &alias] {
            use std::os::unix::fs::OpenOptionsExt;
            let descriptor = File::options()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
                .unwrap();
            assert!(is_source_failure(
                &probe_file(path, descriptor, false).unwrap_err()
            ));
            for enabled in [false, true] {
                for hint in [DecoderHint::Auto, DecoderHint::Native, DecoderHint::Ffmpeg] {
                    if hint == DecoderHint::Ffmpeg && (!enabled || !cfg!(feature = "ffmpeg")) {
                        continue;
                    }
                    assert!(Source::open(path, PROBE_BUFFER_LEN, hint, enabled).is_err());
                    crate::render::collect_stream(
                        &snapshot(path, None, hint),
                        2,
                        enabled,
                        &cancelled,
                    )
                    .unwrap_err();
                }
                assert!(probe(path, enabled).is_err());
                assert!(probe_details(path, enabled, false).is_err());
            }
            #[cfg(feature = "ffmpeg")]
            {
                assert!(probe_details(path, true, true).is_err());
            }
        }
    }

    #[test]
    fn regular_symlink_preserves_native_ffmpeg_and_rendered_source() {
        let file = pcm_file();
        let directory = tempfile::tempdir().unwrap();
        let alias = directory.path().join("Logical title.wav");
        std::os::unix::fs::symlink(file.path(), &alias).unwrap();
        let identity = crate::source_identity(file.as_file()).unwrap();
        let mut reference =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        let expected = decode_remaining(&mut reference);
        let cancelled = AtomicBool::new(false);
        for enabled in [false, true] {
            for hint in [DecoderHint::Auto, DecoderHint::Native, DecoderHint::Ffmpeg] {
                if hint == DecoderHint::Ffmpeg && (!enabled || !cfg!(feature = "ffmpeg")) {
                    continue;
                }
                let mut source = Source::open(&alias, PROBE_BUFFER_LEN, hint, enabled).unwrap();
                if hint != DecoderHint::Ffmpeg {
                    assert_eq!(source.info().title, "Logical title");
                }
                assert_eq!(source.identity(), identity);
                assert_eq!(decode_remaining(&mut source), expected);
                let frame = crate::render::collect_stream(
                    &snapshot(&alias, None, hint),
                    2,
                    enabled,
                    &cancelled,
                )
                .unwrap();
                assert_eq!(frame.source_identity, Some(identity));
                assert_eq!(frame.samples, expected);
                assert_eq!(frame.duration, Some(2.0));
            }
        }
    }

    #[test]
    fn missing_or_underestimated_metadata_does_not_limit_seek_cue_or_completed_render() {
        let file = pcm_file();
        let cancelled = AtomicBool::new(false);
        for (hint, duration) in [
            (DecoderHint::Auto, None),
            (DecoderHint::Native, Some(0.25)),
            (DecoderHint::Ffmpeg, Some(0.25)),
        ] {
            if hint == DecoderHint::Ffmpeg && !cfg!(feature = "ffmpeg") {
                continue;
            }
            let enabled = hint != DecoderHint::Auto;
            let mut source = Source::open(file.path(), PROBE_BUFFER_LEN, hint, enabled).unwrap();
            source.info.duration = duration;
            if duration.is_none() {
                assert!(!source.next_frames().unwrap().unwrap().0.is_empty());
            }
            source.seek(1.0).unwrap();
            let mut count = 0;
            while let Some((samples, timestamp)) = source.next_frames().unwrap() {
                assert!((timestamp - (1.0 + count as f64 / 44_100.0)).abs() < 1e-9);
                count += samples.len();
            }
            assert_eq!(count, 44_100);
            source.seek(0.0).unwrap();
            let frame = source
                .collect_pcm(file.path(), None, hint, &cancelled)
                .unwrap();
            assert_eq!(frame.duration, Some(2.0));
            assert_eq!(frame.samples.len(), 88_200);
            assert!(frame.samples.iter().any(|sample| sample.abs() >= 0.49));
            let mut source = Source::open_input_unprimed(
                file.path(),
                FileInput::read_path(file.path(), hint, None).unwrap(),
                PROBE_BUFFER_LEN,
                hint,
                enabled,
                SourceMetadata::Descriptive,
                None,
            )
            .unwrap();
            source.info.duration = duration;
            source
                .select(
                    SourceSelection {
                        range: Some(crate::PlaybackRange {
                            start_seconds: 0.5,
                            end_seconds: Some(1.5),
                        }),
                        start: 0.0,
                    },
                    None,
                )
                .unwrap();
            finish_fixture_open(&mut source);
            assert_eq!(decode_remaining(&mut source).len(), 44_100);
        }
    }

    #[test]
    fn native_skipped_packets_yield_without_cancellation_or_eof() {
        let file = pcm_file();
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        source.seek(0.0).unwrap();
        let mut budget = 7;
        let mut packets = 0;
        let step = source
            .read_next_with_reader(None, &mut budget, |format| {
                let mut packet = format.next_packet()?.expect("fixture has more packets");
                packet.track_id = packet.track_id.wrapping_add(1);
                packets += 1;
                Ok(Some(packet))
            })
            .unwrap();
        assert_eq!(step, DecodeStep::Yield);
        assert_eq!(packets, 7);
        assert_eq!(budget, 0);
        assert!(!source.exhausted);
        source.seek(0.0).unwrap();
        let cancelled = AtomicBool::new(false);
        let frame = source
            .collect_pcm(file.path(), None, DecoderHint::Native, &cancelled)
            .unwrap();
        assert_eq!(frame.duration, Some(2.0));
    }

    fn variable_adts_file() -> tempfile::NamedTempFile {
        let mut file = tempfile::Builder::new().suffix(".aac").tempfile().unwrap();
        // A zero-band mono SCE followed by ID_END is valid AAC-LC silence.
        // Padding the first hundred frames biases ADTS's sampled bitrate:
        // those frames occupy all four sample points, followed by a long tail
        // of small frames that the estimate never inspects.
        for index in 0..1100 {
            let length = if index < 100 { 2000_usize } else { 11 };
            let header = [
                0xff,
                0xf1,
                0x50,
                0x40 | ((length >> 11) as u8),
                (length >> 3) as u8,
                ((length & 7) as u8) << 5 | 0x1f,
                0xfc,
            ];
            file.write_all(&header).unwrap();
            file.write_all(&[0, 0, 0, 7]).unwrap();
            file.write_all(&vec![0; length - 11]).unwrap();
        }
        file
    }

    #[test]
    fn sampled_adts_duration_never_truncates_decoding_or_full_render() {
        let file = variable_adts_file();
        let actual_frames = 1100 * 1024;
        let actual_duration = actual_frames as f64 / 44_100.0;
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert!(source.info.duration.unwrap() < actual_duration / 2.0);
        assert_eq!(decode_remaining(&mut source).len(), actual_frames);
        let cancelled = AtomicBool::new(false);
        let rendered = crate::render::collect_stream(
            &snapshot(file.path(), None, DecoderHint::Native),
            2,
            false,
            &cancelled,
        )
        .unwrap();
        assert_eq!(rendered.duration, Some(actual_duration));
        assert_eq!(rendered.samples.len(), actual_frames);
        let mut source = open_selected(
            file.path(),
            DecoderHint::Native,
            false,
            Some(crate::PlaybackRange {
                start_seconds: 3.0,
                end_seconds: Some(4.0),
            }),
        );
        assert_eq!(decode_remaining(&mut source).len(), 44_100);
        source.seek(0.5).unwrap();
        assert_eq!(decode_remaining(&mut source).len(), 22_050);
        let details = probe_details(file.path(), false, false).unwrap();
        assert!(matches!(details.decoder_backend, AudioBackend::Native));
        assert!(details.info.duration.unwrap() < actual_duration / 2.0);
    }

    fn aac_packet_file(element: u8) -> tempfile::NamedTempFile {
        let mut file = tempfile::Builder::new().suffix(".aac").tempfile().unwrap();
        // MPEG-4 ADTS, AAC-LC, 44.1 kHz mono, 16-byte frames. The raw AAC
        // element is deliberately unsupported or truncated, not a probe error.
        for _ in 0..8 {
            file.write_all(&[0xff, 0xf1, 0x50, 0x40, 0x02, 0x1f, 0xfc])
                .unwrap();
            file.write_all(&[element, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        }
        file
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn deferred_decoder_fallback_keeps_the_first_lofty_snapshot() {
        let audio = aac_packet_file(0x40);
        let mut file = tempfile::Builder::new().suffix(".aac").tempfile().unwrap();
        let mut frames = Vec::new();
        for (id, text) in [
            (b"TIT2", "First title"),
            (b"TPE1", "First artist"),
            (b"TALB", "First album"),
            (b"TRCK", "3/12"),
            (b"TPOS", "2/4"),
            (b"TYER", "2024"),
        ] {
            frames.extend_from_slice(id);
            frames.extend_from_slice(&((text.len() + 1) as u32).to_be_bytes());
            frames.extend_from_slice(&[0, 0, 0]); // Flags, then Latin-1 encoding.
            frames.extend_from_slice(text.as_bytes());
        }
        let size = frames.len();
        file.write_all(b"ID3\x03\0\0").unwrap();
        file.write_all(&[
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ])
        .unwrap();
        file.write_all(&frames).unwrap();
        file.write_all(&std::fs::read(audio.path()).unwrap())
            .unwrap();
        let mut source = Source::open_input_unprimed(
            file.path(),
            FileInput::read_path(file.path(), DecoderHint::Auto, None).unwrap(),
            PROBE_BUFFER_LEN,
            DecoderHint::Auto,
            true,
            SourceMetadata::Descriptive,
            None,
        )
        .unwrap();
        source.select(SourceSelection::default(), None).unwrap();
        assert_eq!(source.info().title, "First title");
        assert!(!source.uses_ffmpeg());
        // Keep the audio unchanged but make any repeated metadata pass visible.
        file.seek(std::io::SeekFrom::Start(21)).unwrap();
        file.write_all(b"Other title").unwrap();
        assert!(!source.poll_open().unwrap());
        assert!(source.uses_ffmpeg());
        assert_eq!(source.info().title, "First title");
        assert_eq!(source.info().artist, "First artist");
        assert_eq!(source.info().album, "First album");
        assert_eq!(source.info().track_number, Some(3));
        assert_eq!(source.info().disc_number, Some(2));
        assert_eq!(source.info().release_date.as_deref(), Some("2024"));
    }

    #[test]
    fn opening_fallback_only_follows_native_unsupported_errors() {
        let unsupported = aac_packet_file(0x40); // ID_CCE, unsupported by native AAC.
        let mut native = Source::begin_open(
            unsupported.path(),
            PROBE_BUFFER_LEN,
            DecoderHint::Native,
            true,
            SourceSelection::default(),
        )
        .unwrap();
        assert!(native.poll_open().unwrap_err().is::<UnsupportedNative>());

        let mut automatic = Source::begin_open(
            unsupported.path(),
            PROBE_BUFFER_LEN,
            DecoderHint::Auto,
            true,
            SourceSelection {
                range: Some(crate::PlaybackRange {
                    start_seconds: 0.0,
                    end_seconds: Some(0.1),
                }),
                start: 0.0,
            },
        )
        .unwrap();
        assert!(!automatic.uses_ffmpeg());
        #[cfg(feature = "ffmpeg")]
        {
            assert!(!automatic.poll_open().unwrap());
            assert!(automatic.uses_ffmpeg());
            assert_eq!(automatic.info().duration, Some(0.1));
        }
        #[cfg(not(feature = "ffmpeg"))]
        {
            assert!(automatic.poll_open().is_err());
            assert!(!automatic.uses_ffmpeg());
        }

        let corrupt = aac_packet_file(0);
        let mut source = Source::begin_open(
            corrupt.path(),
            PROBE_BUFFER_LEN,
            DecoderHint::Auto,
            true,
            SourceSelection::default(),
        )
        .unwrap();
        assert!(!source.poll_open().unwrap_err().is::<UnsupportedNative>());
        assert!(!source.uses_ffmpeg());

        let mut source = Source::begin_open(
            unsupported.path(),
            PROBE_BUFFER_LEN,
            DecoderHint::Auto,
            true,
            SourceSelection::default(),
        )
        .unwrap();
        let cancelled = AtomicBool::new(true);
        assert!(source.poll_open_with_cancel(Some(&cancelled)).is_err());
        assert!(!source.uses_ffmpeg());
        #[cfg(feature = "ffmpeg")]
        {
            // Cancellation did not consume the native packet or initiate fallback.
            assert!(!source.poll_open().unwrap());
            assert!(source.uses_ffmpeg());
        }
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn opening_fallback_keeps_the_opened_object_after_path_replacement() {
        let unsupported = aac_packet_file(0x40);
        let replacement = opus_file();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.aac");
        let next = directory.path().join("replacement.opus");
        std::fs::copy(unsupported.path(), &path).unwrap();
        let file = RegularFile::open(&path).unwrap();
        std::fs::copy(replacement.path(), &next).unwrap();
        std::fs::rename(next, &path).unwrap();
        // Replacing the pathname also updates the unlinked original's ctime.
        let original = crate::source_identity(file.as_file()).unwrap();
        let replacement = crate::source_identity(&File::open(&path).unwrap()).unwrap();
        assert_ne!(original, replacement);
        let mut source = Source::open_input_unprimed(
            &path,
            FileInput::read_file(file, DecoderHint::Auto, None).unwrap(),
            PROBE_BUFFER_LEN,
            DecoderHint::Auto,
            true,
            SourceMetadata::Descriptive,
            None,
        )
        .unwrap();
        assert!(!source.poll_open().unwrap());
        assert!(source.uses_ffmpeg());
        assert_eq!(source.identity(), original);
    }

    #[test]
    fn decoder_hints_respect_global_disable_and_keep_native_runtime_cold() {
        if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
            return;
        }

        let file = pcm_file();
        let cancelled = AtomicBool::new(false);
        assert!(!crate::ffmpeg::load_attempted());
        assert!(Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Ffmpeg, false).is_err());
        assert!(
            crate::render::collect_stream(
                &snapshot(file.path(), None, DecoderHint::Ffmpeg),
                2,
                false,
                &cancelled
            )
            .is_err()
        );
        assert!(!crate::ffmpeg::load_attempted());

        let mut reference =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        let expected = decode_remaining(&mut reference);
        let mut native =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, true).unwrap();
        assert!(!native.uses_ffmpeg());
        assert!(matches!(native.probe_backend, AudioBackend::Native));
        assert_eq!(decode_remaining(&mut native), expected);
        native.seek(0.0).unwrap();
        assert!(!native.uses_ffmpeg());
        assert_eq!(decode_remaining(&mut native), expected);
        let rendered = crate::render::collect_stream(
            &snapshot(file.path(), None, DecoderHint::Native),
            2,
            true,
            &cancelled,
        )
        .unwrap();
        assert!(rendered.duration.is_some());

        let mut unsupported = tempfile::NamedTempFile::new().unwrap();
        unsupported.write_all(&[0; 4096]).unwrap();
        let error = Source::open(
            unsupported.path(),
            PROBE_BUFFER_LEN,
            DecoderHint::Native,
            true,
        )
        .err()
        .expect("Native must reject an unsupported container without falling back");
        assert!(error.downcast_ref::<UnsupportedNative>().is_some());
        assert!(!crate::ffmpeg::load_attempted());
    }

    #[cfg(not(feature = "ffmpeg"))]
    #[test]
    fn forced_ffmpeg_without_extension_does_not_fall_back_to_native_pcm() {
        let file = pcm_file();
        Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Ffmpeg, true)
            .err()
            .expect("Forced FFmpeg must fail when the extension is not compiled");
        let cancelled = AtomicBool::new(false);
        crate::render::collect_stream(
            &snapshot(file.path(), None, DecoderHint::Ffmpeg),
            2,
            true,
            &cancelled,
        )
        .unwrap_err();
    }

    #[test]
    fn mono_wave_preserves_declared_position() {
        use std::io::Write as _;

        for (channel_mask, expected) in [
            (None, Channel::FrontCenter),
            (Some(0_u32), Channel::FrontCenter),
            (Some(1), Channel::FrontLeft),
        ] {
            let extensible = channel_mask.is_some();
            let fmt_size = if extensible { 40_u32 } else { 16_u32 };
            let mut file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
            file.write_all(b"RIFF").unwrap();
            file.write_all(&(22 + fmt_size).to_le_bytes()).unwrap();
            file.write_all(b"WAVEfmt ").unwrap();
            file.write_all(&fmt_size.to_le_bytes()).unwrap();
            let tag = if extensible { 0xfffe_u16 } else { 1 };
            file.write_all(&tag.to_le_bytes()).unwrap();
            file.write_all(&[1, 0, 0x80, 0x3e, 0, 0, 0, 0x7d, 0, 0, 2, 0, 16, 0])
                .unwrap();
            if let Some(channel_mask) = channel_mask {
                file.write_all(&[22, 0, 16, 0]).unwrap(); // Extension size and valid bits.
                file.write_all(&channel_mask.to_le_bytes()).unwrap();
                file.write_all(&[
                    1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b,
                    0x71, // PCM GUID.
                ])
                .unwrap();
            }
            file.write_all(b"data\x02\0\0\0\0\x40").unwrap();
            let mut source =
                Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
            assert_eq!(decode_remaining(&mut source), [0.5]);
            assert_eq!(source.layout(), [expected]);
        }
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn lazy_wave_probe_preserves_native_pcm() {
        if rivu_utils::test_support::run_in_subprocess(std::time::Duration::from_secs(10)) {
            return;
        }

        let file = pcm_file();
        assert!(!crate::ffmpeg::load_attempted());
        let cold = probe_details(file.path(), true, false).unwrap();
        assert!(matches!(cold.probe_backend, AudioBackend::Native));
        assert!(matches!(cold.decoder_backend, AudioBackend::Native));
        assert!(!crate::ffmpeg::load_attempted());

        let mut reference =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Auto, false).unwrap();
        let expected = decode_remaining(&mut reference);
        let enhanced = probe_details(file.path(), true, true).unwrap();
        assert!(crate::ffmpeg::load_attempted());
        assert!(matches!(enhanced.probe_backend, AudioBackend::Ffmpeg));
        assert!(matches!(enhanced.decoder_backend, AudioBackend::Native));

        let mut forced_native =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, true).unwrap();
        assert!(matches!(forced_native.probe_backend, AudioBackend::Native));
        assert!(!forced_native.uses_ffmpeg());
        assert_eq!(decode_remaining(&mut forced_native), expected);

        let mut ready =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Auto, true).unwrap();
        assert!(!ready.uses_ffmpeg());
        assert_eq!(decode_remaining(&mut ready), expected);
        let disabled = probe_details(file.path(), false, false).unwrap();
        assert!(matches!(disabled.probe_backend, AudioBackend::Native));
        assert!(matches!(disabled.decoder_backend, AudioBackend::Native));
    }

    #[cfg(feature = "ffmpeg")]
    fn assert_ffmpeg_pcm(source: &mut Source, expected: &[f32], start_seconds: f64) {
        let rate = source.info().sample_rate as f64;
        let channels = source.layout().len();
        let mut consumed = 0;
        while let Some((samples, timestamp)) = source.next_frames().unwrap() {
            assert!(!samples.is_empty());
            assert_eq!(samples.len() % channels, 0);
            let expected_timestamp = start_seconds + (consumed / channels) as f64 / rate;
            assert!((timestamp - expected_timestamp).abs() < 1e-9);
            assert_eq!(samples, &expected[consumed..consumed + samples.len()]);
            consumed += samples.len();
        }
        assert_eq!(consumed, expected.len());
        assert!(source.next_frames().unwrap().is_none());
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn forced_ffmpeg_render_matches_native_pcm_cue_samples() {
        let file = pcm_file();
        let cancelled = AtomicBool::new(false);
        for range in [
            None,
            Some(crate::PlaybackRange {
                start_seconds: 30.0 / 75.0,
                end_seconds: Some(80.0 / 75.0),
            }),
        ] {
            let native = crate::render::collect_stream(
                &snapshot(file.path(), range, DecoderHint::Native),
                2,
                true,
                &cancelled,
            )
            .unwrap();
            let forced = crate::render::collect_stream(
                &snapshot(file.path(), range, DecoderHint::Ffmpeg),
                2,
                true,
                &cancelled,
            )
            .unwrap();
            assert!(crate::ffmpeg::load_attempted());
            assert!(forced.duration.is_some());
            assert_eq!(forced.samples, native.samples);
        }
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn ffmpeg_preserves_primed_pcm_packet_timestamps_and_seek_after_eof() {
        let file = pcm_file();
        let mut native =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Auto, false).unwrap();
        let reference = decode_remaining(&mut native);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Ffmpeg, true).unwrap();
        assert!(source.uses_ffmpeg());
        assert!(matches!(source.probe_backend, AudioBackend::Ffmpeg));
        assert!(crate::ffmpeg::load_attempted());
        assert_ffmpeg_pcm(&mut source, &reference, 0.0);
        source.seek(0.2).unwrap();
        assert!(source.uses_ffmpeg());
        assert_ffmpeg_pcm(&mut source, &reference[8_820..], 0.2);
        source.seek(0.0).unwrap();
        assert!(source.uses_ffmpeg());
        assert_ffmpeg_pcm(&mut source, &reference, 0.0);
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn ffmpeg_cue_trims_primed_pcm_and_seeks_with_segment_relative_timestamps() {
        let file = pcm_file();
        let mut native =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Auto, false).unwrap();
        let reference = decode_remaining(&mut native);
        for (start_frame, end_frame) in [(0, Some(30)), (30, Some(31)), (30, Some(80)), (80, None)]
        {
            let start = start_frame * 588;
            let end = end_frame.map_or(reference.len(), |frame| frame * 588);
            let mut source = open_selected(
                file.path(),
                DecoderHint::Ffmpeg,
                true,
                Some(crate::PlaybackRange {
                    start_seconds: start_frame as f64 / 75.0,
                    end_seconds: end_frame.map(|frame| frame as f64 / 75.0),
                }),
            );
            assert!(source.uses_ffmpeg());
            assert_ffmpeg_pcm(&mut source, &reference[start..end], 0.0);
            let offset = (end - start) / 2;
            let target = offset as f64 / 44_100.0;
            source.seek(target).unwrap();
            assert_ffmpeg_pcm(&mut source, &reference[start + offset..end], target);
            source.seek(source.info().duration.unwrap()).unwrap();
            assert!(source.next_frames().unwrap().is_none());
            source.seek(0.0).unwrap();
            assert_ffmpeg_pcm(&mut source, &reference[start..end], 0.0);
        }
    }

    #[test]
    fn rendered_covers_the_full_file_and_exact_cue_boundaries() {
        let file = pcm_file();
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Auto, false).unwrap();
        let reference = decode_remaining(&mut source);
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        for (start, end) in [
            (0_usize, None),
            (30, Some(80_usize)),
            (80, None),
            (30, Some(31)),
        ] {
            let range = (start != 0 || end.is_some()).then_some(crate::PlaybackRange {
                start_seconds: start as f64 / 75.0,
                end_seconds: end.map(|end| end as f64 / 75.0),
            });
            let samples = &reference[start * 588..end.map_or(reference.len(), |end| end * 588)];
            let actual = crate::render::collect_stream(
                &snapshot(file.path(), range, DecoderHint::Auto),
                2,
                false,
                &cancelled,
            )
            .unwrap();
            assert_eq!(actual.samples, samples, "CUE range {start}..{end:?}");
            assert!(actual.duration.is_some());
        }
    }

    #[test]
    fn render_preserves_all_channels_and_does_not_pad_short_clips() {
        let frames: [[i16; 2]; 6] = [
            [8192, -8192],
            [0, 16384],
            [-24576, 0],
            [0, 0],
            [4096, -4096],
            [0, i16::MIN],
        ];
        let file = crate::test_support::i16_wav_file("", 2, 48_000, frames.into_iter().flatten());
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let rendered = crate::render::collect_stream(
            &snapshot(file.path(), None, DecoderHint::Auto),
            2,
            false,
            &cancelled,
        )
        .unwrap();
        assert_eq!(
            rendered.samples,
            frames
                .into_iter()
                .flatten()
                .map(|sample| sample as f32 / 32768.0)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn decoded_float_pcm_clears_invalid_samples_before_consumers() {
        let samples = [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1.5,
            -2.0,
            0.125,
            f64::MAX,
        ];
        const REPEATS: usize = 2048;
        for bits in [32_u16, 64] {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            let stride = bits / 8;
            let bytes = (samples.len() * REPEATS) as u32 * u32::from(stride);
            file.write_all(b"RIFF").unwrap();
            file.write_all(&(36 + bytes).to_le_bytes()).unwrap();
            file.write_all(b"WAVEfmt \x10\0\0\0\x03\0\x01\0").unwrap();
            file.write_all(&48_000_u32.to_le_bytes()).unwrap();
            file.write_all(&(48_000 * u32::from(stride)).to_le_bytes())
                .unwrap();
            file.write_all(&stride.to_le_bytes()).unwrap();
            file.write_all(&bits.to_le_bytes()).unwrap();
            file.write_all(b"data").unwrap();
            file.write_all(&bytes.to_le_bytes()).unwrap();
            for sample in samples.into_iter().cycle().take(samples.len() * REPEATS) {
                if bits == 32 {
                    file.write_all(&(sample as f32).to_le_bytes()).unwrap();
                } else {
                    file.write_all(&sample.to_le_bytes()).unwrap();
                }
            }
            for hint in [
                DecoderHint::Native,
                #[cfg(feature = "ffmpeg")]
                DecoderHint::Ffmpeg,
            ] {
                let mut source = Source::open(file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
                assert_eq!(
                    decode_remaining(&mut source),
                    [0.0, 0.0, 0.0, 1.5, -2.0, 0.125, 0.0].repeat(REPEATS),
                    "{bits}-bit {hint:?} PCM must be finite before any consumer"
                );
            }
        }
    }

    #[test]
    fn render_preserves_float_samples_above_full_scale() {
        let samples = [0.25_f32, -1.0, 1.5, -2.0, f32::NAN, f32::INFINITY];
        let file = crate::test_support::float_wav_file("", 1, 48_000, samples);
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let rendered = crate::render::collect_stream(
            &snapshot(file.path(), None, DecoderHint::Auto),
            2,
            false,
            &cancelled,
        )
        .unwrap();
        assert_eq!(rendered.samples, [0.25, -1.0, 1.5, -2.0, 0.0, 0.0]);
    }

    #[test]
    fn rendered_cancellation_precedes_opening_the_file() {
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let error = crate::render::collect_stream(
            &snapshot(Path::new(""), None, DecoderHint::Auto),
            2,
            false,
            &cancelled,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Audio render cancelled");
    }

    #[test]
    fn cancellation_bounds_native_skips_empty_opus_and_seek_preroll() {
        let pcm = pcm_file();
        let opus = opus_file();
        for mode in 0..3 {
            let path = if mode == 0 { pcm.path() } else { opus.path() };
            let mut source =
                Source::open(path, PROBE_BUFFER_LEN, DecoderHint::Auto, false).unwrap();
            source.seek(0.0).unwrap();
            if mode == 2 {
                source.seek_target = Some(1.9);
            }
            let cancelled = AtomicBool::new(false);
            let mut packets = 0;
            source
                .read_next_with_reader(Some(&cancelled), &mut 64, |format| {
                    let mut packet = format.next_packet()?.expect("fixture has more packets");
                    packets += 1;
                    if mode == 0 {
                        packet.track_id = packet.track_id.wrapping_add(1);
                    }
                    if mode == 1 {
                        packet.trim_start = symphonia::core::units::Duration::new(960);
                        packet.dur = symphonia::core::units::Duration::ZERO;
                    }
                    if packets == 3 {
                        cancelled.store(true, Ordering::Relaxed);
                    }
                    Ok(Some(packet))
                })
                .unwrap_err();
            assert_eq!(packets, 3, "mode {mode} must stop inside the packet loop");
            assert!(!source.exhausted, "cancellation is not EOF");
            cancelled.store(false, Ordering::Relaxed);
            source.seek(0.0).unwrap();
            assert!(source.next_frames().unwrap().is_some());
        }
    }

    #[test]
    fn manual_scan_without_duration_uses_real_pcm_and_finishes_at_eof() {
        let file = pcm_file();
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Auto, false).unwrap();
        source.info.duration = None;
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let frame = source
            .collect_pcm(file.path(), None, DecoderHint::Auto, &cancelled)
            .unwrap();
        assert_eq!(frame.duration, Some(2.0));
        assert_eq!(frame.samples.len(), 88_200);
        assert!(frame.samples.iter().any(|sample| sample.abs() >= 0.49));
    }

    #[test]
    fn known_and_unknown_cue_durations_decode_the_same_contiguous_timeline() {
        let file = pcm_file();
        let cue = crate::PlaybackRange {
            start_seconds: 30.0 / 75.0,
            end_seconds: Some(80.0 / 75.0),
        };
        for range in [None, Some(cue)] {
            for unknown in [false, true] {
                let mut source = open_selected(file.path(), DecoderHint::Auto, false, range);
                let expected_duration = source.info.duration.unwrap();
                if unknown {
                    source.info.duration = None;
                }
                let rate = source.info.sample_rate;
                let channels = source.layout.len();
                let mut count = 0;
                while let Some((samples, timestamp)) = source.next_frames().unwrap() {
                    assert!((timestamp - count as f64 / f64::from(rate)).abs() < 1e-9);
                    count += samples.len() / channels;
                }
                assert!((count as f64 / f64::from(rate) - expected_duration).abs() < 1e-9);
            }
        }
    }

    const TIMING_HINTS: &[DecoderHint] = &[
        DecoderHint::Native,
        #[cfg(feature = "ffmpeg")]
        DecoderHint::Ffmpeg,
    ];

    const VORBIS_FIXTURES: &[(&[u8], bool)] = &[
        (include_bytes!("../tests/fixtures/vorbis-start.mka"), false),
        (include_bytes!("../tests/fixtures/vorbis-end.mka"), false),
        (
            include_bytes!("../tests/fixtures/vorbis-start-gap.mka"),
            true,
        ),
        (include_bytes!("../tests/fixtures/vorbis-end-gap.mka"), true),
    ];

    #[derive(Debug)]
    struct CapturedSpan {
        position: u64,
        media_start: f64,
        discontinuity: bool,
        frames: usize,
    }

    fn capture_spans(source: &mut Source) -> (Vec<f32>, Vec<CapturedSpan>) {
        let channels = source.layout.len();
        let mut pcm = Vec::new();
        let mut spans = Vec::new();
        loop {
            let mut budget = DECODE_WORK_BUDGET;
            match source.next_frames_with_budget(&mut budget).unwrap() {
                DecodeStep::Frames(span) => {
                    spans.push(CapturedSpan {
                        position: span.position,
                        media_start: span.media_start,
                        discontinuity: span.discontinuity,
                        frames: span.samples.len() / channels,
                    });
                    pcm.extend_from_slice(span.samples);
                }
                DecodeStep::Yield => (),
                DecodeStep::Eof => break,
            }
        }
        (pcm, spans)
    }

    #[test]
    fn source_normalizes_rounding_but_marks_real_gaps_and_counts_pcm_frames() {
        let file = pcm_file();
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        source.info.sample_rate = 48_000;
        source.layout = Arc::from([Channel::FrontLeft, Channel::FrontRight]);
        source.timestamp_tick = 0.001;
        source.reset_traversal();
        for (index, (timestamp, expected, discontinuity)) in [
            (0.0004, 0.0, true),
            (0.0104, 0.01, false),
            (0.07, 0.07, true),
            (0.0798, 0.08, false),
            (0.081, 0.081, true),
        ]
        .into_iter()
        .enumerate()
        {
            source.frames.resize(480 * 2, 0.25);
            assert!(source.retain_pcm(timestamp));
            source.ready = true;
            let DecodeStep::Frames(span) = source.next_frames_with_budget(&mut 1).unwrap() else {
                panic!("primed normalized span must be delivered");
            };
            assert_eq!(span.samples.len(), 960);
            assert_eq!(span.position, index as u64 * 480);
            assert_eq!(span.discontinuity, discontinuity);
            assert!((span.media_start - expected).abs() < 1e-12);
        }
        assert_eq!(source.delivered_frames, 2400);
    }

    #[test]
    fn vorbis_timestamps_preserve_pcm_through_seek_and_range_end() {
        for &hint in TIMING_HINTS {
            let mut reference = Vec::new();
            for &(bytes, has_gap) in VORBIS_FIXTURES {
                let mut file = tempfile::NamedTempFile::new().unwrap();
                file.write_all(bytes).unwrap();
                let mut source = Source::open(file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
                assert_eq!((source.info.sample_rate, source.layout.len()), (48_000, 1));
                // Opening and repeated completion polls must not deliver PCM.
                assert!(source.poll_open().unwrap());
                assert!(source.poll_open().unwrap());
                assert_eq!(source.delivered_frames, 0);
                assert!(source.seek(f64::INFINITY).is_err());
                let (original, spans) = capture_spans(&mut source);
                assert_eq!(original.len(), 18_944);
                let mut position = 0;
                for span in &spans {
                    assert_eq!(span.position, position);
                    let gap = has_gap && position >= 12_480;
                    let start = position as f64 / 48_000.0 + if gap { 0.1 } else { 0.0 };
                    assert!(
                        (span.media_start - start).abs() < 1e-9,
                        "{hint:?}: {span:?}"
                    );
                    assert_eq!(
                        span.discontinuity,
                        position == 0 || has_gap && position == 12_480
                    );
                    position += span.frames as u64;
                }
                for length in [128, 576, 1024] {
                    assert!(spans.iter().any(|span| span.frames == length));
                }
                if reference.is_empty() {
                    reference = original.clone();
                } else {
                    assert_eq!(original, reference, "timestamps cannot change PCM");
                }
                // EOF, a retained startup prefix, and repeated zero seeks all
                // preserve the actual first 128-frame output and total count.
                for _ in 0..3 {
                    source.seek(0.0).unwrap();
                    let first = loop {
                        let mut budget = DECODE_WORK_BUDGET;
                        match source.next_frames_with_budget(&mut budget).unwrap() {
                            DecodeStep::Frames(span) => {
                                assert_eq!(span.position, 0);
                                assert!(span.discontinuity);
                                assert_eq!(span.samples, &original[..128]);
                                break span.samples.len();
                            }
                            DecodeStep::Yield => (),
                            DecodeStep::Eof => panic!("zero seek lost the first PCM"),
                        }
                    };
                    assert_eq!(first, 128);
                    assert!(source.seek(f64::INFINITY).is_err());
                    let (tail, tail_spans) = capture_spans(&mut source);
                    assert_eq!(tail_spans[0].position, 128);
                    assert!(!tail_spans[0].discontinuity);
                    assert_eq!(tail, original[128..]);
                }
                source.seek(0.05).unwrap();
                let (tail, spans) = capture_spans(&mut source);
                assert_eq!(tail, original[2400..]);
                assert_eq!(spans[0].position, 0);
                assert!(spans[0].discontinuity);
                assert!((spans[0].media_start - 0.05).abs() < 1e-9);
                for (start_seconds, first) in [(0.0, 0), (0.05, 2400)] {
                    let mut source = open_selected(
                        file.path(),
                        hint,
                        true,
                        Some(crate::PlaybackRange {
                            start_seconds,
                            end_seconds: Some(0.1),
                        }),
                    );
                    let (selected, spans) = capture_spans(&mut source);
                    assert_eq!(selected, original[first..4800]);
                    assert_eq!(spans[0].position, 0);
                    assert!(spans[0].discontinuity);
                    assert!(spans[0].media_start.abs() < 1e-9);
                }
            }
        }
    }

    #[test]
    fn late_vorbis_opening_matches_origin_decode_and_latest_seek() {
        // Existing end-stamped packets followed by repeated long blocks: late
        // seeks cannot infer the convention from that steady-size tail alone.
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(include_bytes!("../tests/fixtures/vorbis-end-long.mka"))
            .unwrap();
        for &hint in TIMING_HINTS {
            let mut reference = Source::open(file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
            let original = decode_remaining(&mut reference);
            for (range, start, end) in [
                (None, 6.0, original.len()),
                (
                    Some(crate::PlaybackRange {
                        start_seconds: 6.0,
                        end_seconds: Some(6.05),
                    }),
                    0.0,
                    290_400,
                ),
            ] {
                let mut source = Source::begin_open(
                    file.path(),
                    PROBE_BUFFER_LEN,
                    hint,
                    true,
                    SourceSelection { range, start },
                )
                .unwrap();
                finish_fixture_open(&mut source);
                let (actual, spans) = capture_spans(&mut source);
                assert!(actual == original[288_000..end], "{hint:?}: {range:?}");
                assert!((spans[0].media_start - start).abs() < 1e-8);
            }

            let mut source = Source::begin_open(
                file.path(),
                PROBE_BUFFER_LEN,
                hint,
                true,
                SourceSelection {
                    range: None,
                    start: 6.0,
                },
            )
            .unwrap();
            source.seek(5.0).unwrap();
            assert!(
                source
                    .poll_open_with_cancel(Some(&AtomicBool::new(true)))
                    .is_err()
            );
            source.seek(7.0).unwrap();
            finish_fixture_open(&mut source);
            assert!(decode_remaining(&mut source) == original[336_000..]);
        }
    }

    // Repackage the embedded packets only; no encoder/CLI is needed. Cues are
    // omitted because rebuilding element sizes invalidates their byte offsets.
    fn vorbis_excerpt(bytes: &[u8], decoded_blocks: usize, padding_ns: Option<i64>) -> Vec<u8> {
        fn children(mut bytes: &[u8]) -> Vec<(u32, &[u8])> {
            let mut result = Vec::new();
            while !bytes.is_empty() {
                let id_len = bytes[0].leading_zeros() as usize + 1;
                assert!(id_len <= 4);
                let id = bytes[..id_len]
                    .iter()
                    .fold(0_u32, |id, byte| (id << 8) | u32::from(*byte));
                bytes = &bytes[id_len..];
                let size_len = bytes[0].leading_zeros() as usize + 1;
                assert!(size_len <= 8);
                let raw_size = bytes[..size_len]
                    .iter()
                    .fold(0_u64, |size, byte| (size << 8) | u64::from(*byte));
                let mask = (1_u64 << (7 * size_len)) - 1;
                bytes = &bytes[size_len..];
                let size = if raw_size & mask == mask {
                    bytes.len()
                } else {
                    (raw_size & mask) as usize
                };
                result.push((id, &bytes[..size]));
                bytes = &bytes[size..];
            }
            result
        }
        fn element(id: u32, payload: &[u8]) -> Vec<u8> {
            let id_bytes = id.to_be_bytes();
            let first = (id.leading_zeros() / 8) as usize;
            let mut bytes = id_bytes[first..].to_vec();
            bytes.extend_from_slice(&((1_u64 << 56) | payload.len() as u64).to_be_bytes());
            bytes.extend_from_slice(payload);
            bytes
        }
        let mut output = Vec::new();
        for (id, payload) in children(bytes) {
            if id != 0x1853_8067 {
                output.extend(element(id, payload));
                continue;
            }
            let mut segment = Vec::new();
            let mut packets = 0;
            for (id, payload) in children(payload) {
                if id == 0x1c53_bb6b || id == 0x114d_9b74 {
                    continue;
                }
                if id != 0x1f43_b675 {
                    segment.extend(element(id, payload));
                    continue;
                }
                if packets > decoded_blocks {
                    continue;
                }
                let mut cluster = Vec::new();
                for (id, payload) in children(payload) {
                    if id == 0xa3
                        && let Some(padding_ns) = padding_ns
                        && packets == if padding_ns < 0 { 0 } else { decoded_blocks }
                    {
                        let mut block = payload.to_vec();
                        // The fixtures use one-byte track numbers. SimpleBlock's
                        // keyframe/discardable bits are reserved on a Block.
                        block[3] &= 0x0e;
                        let mut group = element(0xa1, &block);
                        group.extend(element(0x75a2, &padding_ns.to_be_bytes()));
                        cluster.extend(element(0xa0, &group));
                    } else {
                        cluster.extend(element(id, payload));
                    }
                }
                segment.extend(element(id, &cluster));
                packets += 1;
            }
            output.extend(element(id, &segment));
        }
        output
    }

    #[test]
    fn short_vorbis_eof_and_padding_keep_exact_pcm_on_repeated_seeks() {
        for &hint in TIMING_HINTS {
            for &(bytes, _) in &VORBIS_FIXTURES[..2] {
                for (blocks, padding, count) in [(1, None, 128), (36, Some(2_666_667), 18_816)] {
                    let mut file = tempfile::NamedTempFile::new().unwrap();
                    file.write_all(&vorbis_excerpt(bytes, blocks, padding))
                        .unwrap();
                    let mut source =
                        Source::open(file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
                    let (reference, spans) = capture_spans(&mut source);
                    assert_eq!(reference.len(), count, "{hint:?}, blocks={blocks}");
                    assert_eq!(spans[0].position, 0);
                    assert!(spans[0].discontinuity);
                    for _ in 0..3 {
                        source.seek(0.0).unwrap();
                        let (replayed, spans) = capture_spans(&mut source);
                        assert_eq!(replayed, reference);
                        assert_eq!(spans[0].position, 0);
                        assert!(spans[0].discontinuity);
                        assert!(spans[1..].iter().all(|span| !span.discontinuity));
                    }
                    if padding.is_some() {
                        let mut full_file = tempfile::NamedTempFile::new().unwrap();
                        full_file.write_all(bytes).unwrap();
                        let mut full =
                            Source::open(full_file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
                        assert_eq!(reference, capture_spans(&mut full).0[..count]);
                    }
                }
            }
        }
    }

    #[test]
    fn matroska_vorbis_primer_statistics_do_not_change_timing() {
        for padding in [None, Some(-2_666_667)] {
            let bytes = vorbis_excerpt(
                include_bytes!("../tests/fixtures/vorbis-end.mka"),
                3,
                padding,
            );
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(&bytes).unwrap();
            let mut source =
                Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
            let (pcm, spans) = capture_spans(&mut source);
            assert_eq!(pcm.len(), 832);
            assert_eq!(spans[0].media_start, 0.0);
            assert!((spans[1].media_start - 128.0 / 48_000.0).abs() < 1e-9);
            assert!(!spans[1].discontinuity);
            assert!((spans[2].media_start - 256.0 / 48_000.0).abs() < 1e-9);
            assert!(!spans[2].discontinuity);

            let stream = MediaSourceStream::new(
                Box::new(File::open(file.path()).unwrap()),
                MediaSourceStreamOptions::default(),
            );
            let mut format = get_probe()
                .probe(
                    &Hint::new(),
                    stream,
                    FormatOptions::default(),
                    MetadataOptions::default(),
                )
                .unwrap();
            let params = format.tracks()[0]
                .codec_params
                .as_ref()
                .unwrap()
                .audio()
                .unwrap();
            let mut decoder = get_codecs()
                .make_audio_decoder(params, &AudioDecoderOptions::default().gapless(false))
                .unwrap();
            let mut encoded = 0_u64;
            let mut payload = 0_u64;
            while let Some(mut packet) = format.next_packet().unwrap() {
                packet.trim_start = symphonia::core::units::Duration::ZERO;
                packet.trim_end = symphonia::core::units::Duration::ZERO;
                encoded += decoder.decode(&packet).unwrap().frames() as u64;
                payload += packet.data.len() as u64;
            }
            assert_eq!(encoded, 960);
            assert_eq!(
                source.completed_bitrate(),
                Some((payload * 8 * 48_000 + encoded / 2) / encoded)
            );
            source.seek(0.0).unwrap();
            assert_eq!(capture_spans(&mut source).0, pcm);
        }
    }

    // FFmpeg-generated 440 Hz AAC, 48 kHz, 0.2 s, Matroska's 1 ms timestamps.
    // Embedded so this regression needs the decoder runtime, not an ffmpeg CLI.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn ffmpeg_quantized_timestamps_preserve_contiguous_pcm() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(include_bytes!("../tests/fixtures/quantized-aac.mka"))
            .unwrap();
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Ffmpeg, true).unwrap();
        let rate = source.info.sample_rate;
        let channels = source.layout.len();
        let mut end = 0.0;
        let mut packet = 0;
        while let Some((samples, timestamp)) = source.next_frames().unwrap() {
            assert!(
                (timestamp - end).abs() < 1e-9,
                "quantized packets remain contiguous"
            );
            end = timestamp + (samples.len() / channels) as f64 / f64::from(rate);
            packet += 1;
        }
        assert!(packet > 3);
        assert!(end >= 0.2);
    }

    // FFmpeg-generated 1 kHz AAC-LC, 44.1 kHz mono, 0.3 s (13230 frames) with
    // 10 ms fades; the edit list declares 1024 priming and 82 padding frames.
    const AAC_M4A: &[u8] = include_bytes!("../tests/fixtures/aac-edit.m4a");

    #[test]
    fn native_aac_short_edit_ignores_damaged_hidden_tail_and_seeks_back() {
        // Locate only this fixture's ordinary 32-bit atoms, not byte patterns
        // which could accidentally match compressed audio or metadata values.
        fn child(bytes: &[u8], parent: std::ops::Range<usize>, kind: &[u8; 4]) -> usize {
            let mut offset = parent.start;
            while offset < parent.end {
                let size =
                    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
                assert!(size >= 8 && offset + size <= parent.end);
                if &bytes[offset + 4..offset + 8] == kind {
                    return offset;
                }
                offset += size;
            }
            panic!("missing fixture atom {kind:?}");
        }
        fn payload(bytes: &[u8], atom: usize) -> std::ops::Range<usize> {
            let size = u32::from_be_bytes(bytes[atom..atom + 4].try_into().unwrap()) as usize;
            atom + 8..atom + size
        }
        let mut bytes = AAC_M4A.to_vec();
        let moov = child(&bytes, 0..bytes.len(), b"moov");
        let trak = child(&bytes, payload(&bytes, moov), b"trak");
        let edts = child(&bytes, payload(&bytes, trak), b"edts");
        let elst = child(&bytes, payload(&bytes, edts), b"elst");
        assert_eq!(&bytes[elst + 8..elst + 16], &[0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(&bytes[elst + 20..elst + 24], &1024_u32.to_be_bytes());
        let mdia = child(&bytes, payload(&bytes, trak), b"mdia");
        let minf = child(&bytes, payload(&bytes, mdia), b"minf");
        let stbl = child(&bytes, payload(&bytes, minf), b"stbl");
        let stsz = child(&bytes, payload(&bytes, stbl), b"stsz");
        let stco = child(&bytes, payload(&bytes, stbl), b"stco");
        assert_eq!(&bytes[stsz + 12..stsz + 20], &[0, 0, 0, 0, 0, 0, 0, 14]);
        assert_eq!(&bytes[stco + 12..stco + 16], &1_u32.to_be_bytes());
        let audio_start =
            u32::from_be_bytes(bytes[stco + 16..stco + 20].try_into().unwrap()) as usize;
        let packet_sizes: Vec<_> = bytes[stsz + 20..stsz + 20 + 14 * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&size| u32::from_be_bytes(size) as usize)
            .collect();
        // 1024 priming + 2500 presented frames require four complete AAC
        // packets. The fourth crosses the edit end; all ten later packets
        // must remain unread and undecoded, even though stbl advertises them.
        let encoded_bytes = packet_sizes[..4].iter().sum::<usize>();
        let hidden_start = audio_start + encoded_bytes;
        let audio_end = audio_start + packet_sizes.iter().sum::<usize>();
        bytes[hidden_start..audio_end].fill(0);
        let mut damaged_full = tempfile::NamedTempFile::new().unwrap();
        damaged_full.write_all(&bytes).unwrap();
        let mut full = Source::open(
            damaged_full.path(),
            PROBE_BUFFER_LEN,
            DecoderHint::Native,
            false,
        )
        .unwrap();
        let failure = (|| -> Result<()> {
            while full.next_frames()?.is_some() {}
            Ok(())
        })();
        assert!(
            failure.is_err(),
            "the visible damaged suffix must fail decoding"
        );

        // Movie and media timescales are both 44100 in this fixture. Preserve
        // media_time (encoder delay), changing only the single edit's length.
        let mvhd = child(&bytes, payload(&bytes, moov), b"mvhd");
        assert_eq!(&bytes[mvhd + 20..mvhd + 24], &44_100_u32.to_be_bytes());
        bytes[elst + 16..elst + 20].copy_from_slice(&2500_u32.to_be_bytes());
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        let mut original = tempfile::NamedTempFile::new().unwrap();
        original.write_all(AAC_M4A).unwrap();
        let mut reference = Source::open(
            original.path(),
            PROBE_BUFFER_LEN,
            DecoderHint::Native,
            false,
        )
        .unwrap();
        let reference = decode_remaining(&mut reference);
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert_eq!(decode_remaining(&mut source), reference[..2500]);
        assert!(source.next_frames().unwrap().is_none());
        assert_eq!(source.completed_duration(), Some(2500.0 / 44_100.0));
        // Full encoded packet durations, not 2500 presented PCM frames and
        // not the original file's fourteen packets, define the denominator.
        let encoded_frames = 4 * 1024;
        let expected_bitrate =
            (encoded_bytes as u64 * 8 * 44_100 + encoded_frames / 2) / encoded_frames;
        assert_eq!(source.completed_bitrate(), Some(expected_bitrate));
        for frame in [0, 441, 2000, 0, 441] {
            source.seek(frame as f64 / 44_100.0).unwrap();
            let replayed = decode_remaining(&mut source);
            assert_eq!(replayed.len(), 2500 - frame);
            let deviation = replayed
                .iter()
                .zip(&reference[frame..2500])
                .fold(0.0_f32, |max, (a, b)| max.max((a - b).abs()));
            assert!(deviation < 2e-3, "seek to {frame} deviates by {deviation}");
            assert!(source.next_frames().unwrap().is_none());
            assert_eq!(source.completed_bitrate(), None);
        }
    }

    // A lapped-transform decoder reset loses the preceding packet's overlap,
    // which near the start lies in the encoder delay. Matroska seeks are
    // checked only near the start, beyond its Segment timestamp quantization.
    #[test]
    fn native_aac_seek_matches_continuous_decode() {
        for (bytes, frames) in [
            (AAC_M4A, [0, 441, 4410].as_slice()),
            (
                include_bytes!("../tests/fixtures/aac-delay.mka").as_slice(),
                [0, 441].as_slice(),
            ),
        ] {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(bytes).unwrap();
            let open =
                || Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
            let reference = decode_remaining(&mut open());
            for &frame in frames {
                let mut source = open();
                source.seek(frame as f64 / 44_100.0).unwrap();
                let tail = decode_remaining(&mut source);
                assert_eq!(tail.len(), reference.len() - frame);
                // Not bit-exact: a reset keeps the noise-substitution generator's
                // state. A missing overlap deviates by about 0.4.
                let deviation = tail
                    .iter()
                    .zip(&reference[frame..])
                    .fold(0.0_f32, |max, (a, b)| max.max((a - b).abs()));
                assert!(deviation < 2e-3, "seek to {frame} deviates by {deviation}");
            }
        }
    }

    // FFmpeg-generated 1 kHz Opus, 48 kHz mono, 0.3 s. The media edit already
    // removes the 312-frame pre-skip from timestamps and duration.
    #[test]
    fn native_opus_mp4_presents_the_edited_timeline() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(include_bytes!("../tests/fixtures/opus-edit.mp4"))
            .unwrap();
        let open =
            || Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        let mut source = open();
        assert!((source.info().duration.unwrap() - 0.3).abs() < 1e-9);
        let frames = decode_remaining(&mut source).len();
        assert_eq!(frames, 14_400);
        let mut source = open();
        source.seek(0.1).unwrap();
        assert_eq!(decode_remaining(&mut source).len(), frames - 4_800);
    }

    // AAC_M4A's audio in two tracks without edit lists. iTunSMPB describes a
    // file's only audio track, so the priming stays; the shortened final
    // sample still removes the 82 padding frames.
    #[test]
    fn itunes_gapless_tag_is_ignored_among_several_audio_tracks() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(include_bytes!("../tests/fixtures/aac-smpb-two.m4a"))
            .unwrap();
        let mut source =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
        assert_eq!(decode_remaining(&mut source).len(), 14 * 1024 - 82);
    }

    // AAC_M4A's audio again: with an iTunSMPB tag in place of the edit list,
    // and in Matroska, whose CodecDelay declares the priming frames while
    // nothing declares the 82 padding frames.
    #[test]
    fn native_aac_presents_the_declared_timeline() {
        for (bytes, frames, duration) in [
            (AAC_M4A, 13_230, Some(0.3)),
            (
                include_bytes!("../tests/fixtures/aac-smpb.m4a").as_slice(),
                13_230,
                Some(0.3),
            ),
            (
                include_bytes!("../tests/fixtures/aac-delay.mka").as_slice(),
                13_312,
                None,
            ),
        ] {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(bytes).unwrap();
            let mut source =
                Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Native, false).unwrap();
            if let Some(duration) = duration {
                assert!((source.info().duration.unwrap() - duration).abs() < 1e-9);
            }
            let pcm = decode_remaining(&mut source);
            assert_eq!(pcm.len(), frames);
            // Presented priming would shift the tone by 1024 frames; a single
            // frame of misalignment is already 0.05 RMS.
            let error = ((441..12_789)
                .map(|frame| {
                    let tone =
                        0.5 * (std::f64::consts::TAU * 1000.0 * frame as f64 / 44_100.0).sin();
                    (f64::from(pcm[frame]) - tone).powi(2)
                })
                .sum::<f64>()
                / 12_348.0)
                .sqrt();
            assert!(error < 0.03, "decoded tone deviates by {error} RMS");
        }
    }

    #[test]
    fn cue_ranges_crop_pcm_and_seek_relative_to_track() {
        let file = pcm_file();
        let mut full =
            Source::open(file.path(), PROBE_BUFFER_LEN, DecoderHint::Auto, false).unwrap();
        assert_eq!(full.info().bitrate_bps, Some(705_600));
        assert_eq!(full.info().bits_per_sample, Some(16));
        let reference = decode_remaining(&mut full);
        for (start_frame, end_frame) in [(0_u64, Some(30_u64)), (30, Some(80)), (80, None)] {
            let start = (start_frame * 588) as usize;
            let end = end_frame.map_or(reference.len(), |frame| (frame * 588) as usize);
            let mut source = open_selected(
                file.path(),
                DecoderHint::Auto,
                false,
                Some(crate::PlaybackRange {
                    start_seconds: start_frame as f64 / 75.0,
                    end_seconds: end_frame.map(|frame| frame as f64 / 75.0),
                }),
            );
            assert!(
                (source.info().duration.unwrap() - (end - start) as f64 / 44_100.0).abs() < 1e-9
            );
            assert_eq!(decode_remaining(&mut source), reference[start..end]);
            for target in [0.2, source.info().duration.unwrap(), 0.0] {
                source.seek(target).unwrap();
                if target == source.info().duration.unwrap() {
                    assert!(source.next_frames().unwrap().is_none());
                    continue;
                }
                let (first, timestamp) = source.next_frames().unwrap().unwrap();
                assert!(!first.is_empty());
                assert!((timestamp - target).abs() < 1e-9);
                let mut samples = first.to_vec();
                samples.extend(decode_remaining(&mut source));
                let offset = (target * 44_100.0).round() as usize;
                assert_eq!(samples, reference[start + offset..end]);
            }
        }
    }

    #[test]
    fn matroska_opus_padding_and_zero_seek_preserve_the_audible_timeline() {
        // 100ms at 48kHz, with 312 leading and 648 trailing discarded samples.
        // The final BlockDuration is the already-trimmed 7ms presentation span.
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(include_bytes!("../tests/fixtures/opus-padding.mka"))
            .unwrap();
        for hint in [DecoderHint::Native, DecoderHint::Ffmpeg] {
            if hint == DecoderHint::Ffmpeg
                && (!cfg!(feature = "ffmpeg") || crate::ffmpeg_status().is_err())
            {
                continue;
            }
            let mut source = Source::open(file.path(), PROBE_BUFFER_LEN, hint, true).unwrap();
            assert_eq!(
                decode_remaining(&mut source).len(),
                4800,
                "{hint:?} complete decode"
            );
            let mut source = open_selected(
                file.path(),
                hint,
                true,
                Some(crate::PlaybackRange {
                    start_seconds: 0.0,
                    end_seconds: Some(0.1),
                }),
            );
            for target in [0.0, 0.05, 0.0] {
                source.seek(target).unwrap();
                let mut count = 0;
                loop {
                    let mut budget = DECODE_WORK_BUDGET;
                    match source.next_frames_with_budget(&mut budget).unwrap() {
                        DecodeStep::Frames(span) => {
                            assert_eq!(span.discontinuity, count == 0, "{hint:?} at {target}");
                            assert!(
                                (span.media_start - target - count as f64 / 48_000.0).abs()
                                    < 0.5 / 48_000.0
                            );
                            count += span.samples.len();
                        }
                        DecodeStep::Yield => (),
                        DecodeStep::Eof => break,
                    }
                }
                assert_eq!(
                    count,
                    ((0.1 - target) * 48_000.0).round() as usize,
                    "{hint:?} seek {target}"
                );
            }
        }
    }

    #[test]
    fn cue_opus_preroll_and_end_remain_inside_the_segment() {
        let file = opus_file();
        let mut source = open_selected(
            file.path(),
            DecoderHint::Auto,
            false,
            Some(crate::PlaybackRange {
                start_seconds: 1.0,
                end_seconds: Some(1.5),
            }),
        );
        assert_eq!(source.info().duration, Some(0.5));
        assert_eq!(source.info().bitrate_bps, None);
        assert_eq!(source.info().bits_per_sample, None);
        assert_eq!(decode_remaining(&mut source).len(), 24_000);
        source.seek(0.25).unwrap();
        assert_eq!(decode_remaining(&mut source).len(), 12_000);
        source.seek(0.5).unwrap();
        assert!(source.next_frames().unwrap().is_none());
    }

    #[test]
    fn opus_headers_preserve_mono_stereo_channels() {
        for channels in [1, 2] {
            for mp4 in [false, true] {
                let mut header = vec![0; 19];
                header[..8].copy_from_slice(b"OpusHead");
                header[8] = if mp4 { 0 } else { 1 };
                header[9] = channels;
                header[10..12].copy_from_slice(&if mp4 {
                    312u16.to_be_bytes()
                } else {
                    312u16.to_le_bytes()
                });
                let mut params = AudioCodecParameters::new();
                params
                    .for_codec(CODEC_ID_OPUS)
                    .with_extra_data(header.into_boxed_slice());
                let Decode::Opus(opus) = decoder(&params).unwrap() else {
                    panic!("Opus")
                };
                assert_eq!(opus.channels, usize::from(channels));
            }
        }
    }

    #[test]
    fn packet_trims_use_the_container_time_base() {
        assert_eq!(
            trim_sample_count(TimeBase::try_new(1, 1000).unwrap(), 10, 48_000).unwrap(),
            480
        );
        assert_eq!(
            trim_sample_count(TimeBase::try_new(1, 48_000).unwrap(), 10, 48_000).unwrap(),
            10
        );
    }
    #[test]
    fn unsupported_opus_mapping_is_not_a_corrupt_header() {
        let mut header = vec![0; 27];
        header[..8].copy_from_slice(b"OpusHead");
        header[8] = 1;
        header[9] = 6;
        header[18] = 1;
        header[19] = 4;
        header[20] = 2;
        header[21..].copy_from_slice(&[0, 4, 1, 2, 3, 5]);
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_OPUS)
            .with_extra_data(header.clone().into_boxed_slice());
        assert!(decoder(&params).err().unwrap().is::<UnsupportedNative>());

        // Family zero cannot describe six channels, so retrying another
        // decoder must not turn a malformed native stream into "unsupported".
        header[18] = 0;
        params.with_extra_data(header.into_boxed_slice());
        assert!(!decoder(&params).err().unwrap().is::<UnsupportedNative>());
    }
}
