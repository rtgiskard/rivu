//! Immutable, budgeted interleaved PCM. Slices retain their backing allocation.

use super::Channel;
use anyhow::{Context, Result, bail};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
};

const CHUNK_FRAMES: usize = 4096;
const SPILL_BYTES: u64 = 16 * 1024 * 1024;
const DISK_HEADROOM: u64 = 256 * 1024 * 1024;
const DISK_CHECK_STRIDE: u64 = 16 * 1024 * 1024;
static NEXT_STORAGE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub struct PcmBudget {
    limit: u64,
    used: AtomicU64,
    spill_directory: Option<PathBuf>,
}

impl PcmBudget {
    pub fn new(limit: u64) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicU64::new(0),
            spill_directory: None,
        })
    }

    pub fn with_spill_directory(limit: u64, directory: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicU64::new(0),
            spill_directory: Some(directory),
        })
    }

    pub fn used_bytes(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    fn reserve(self: &Arc<Self>, bytes: u64) -> Result<Reservation> {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|next| *next <= self.limit)
            })
            .map_err(|_| {
                anyhow::anyhow!("PCM memory budget exceeded (limit {} bytes)", self.limit)
            })?;
        Ok(Reservation {
            budget: Arc::clone(self),
            bytes,
        })
    }
}

#[derive(Debug)]
struct Reservation {
    budget: Arc<PcmBudget>,
    bytes: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[derive(Debug)]
struct Chunk {
    samples: Box<[f32]>,
    _reservation: Reservation,
}

#[derive(Debug)]
enum Backing {
    Memory(Vec<Chunk>),
    File(memmap2::Mmap),
}

#[derive(Debug)]
struct Storage {
    id: u64,
    backing: Backing,
    layout: Arc<[Channel]>,
    _directory: Reservation,
}

/// Cloning and slicing share storage; neither duplicates PCM nor releases its charge.
#[derive(Clone)]
pub struct PcmAudio {
    storage: Arc<Storage>,
    rate: u32,
    start: u64,
    frames: u64,
}

impl std::fmt::Debug for PcmAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PcmAudio")
            .field("sample_rate", &self.rate)
            .field("layout", &self.storage.layout)
            .field("start", &self.start)
            .field("frames", &self.frames)
            .field("retained_bytes", &self.retained_bytes())
            .finish()
    }
}

impl PcmAudio {
    pub(crate) fn identity(&self) -> super::SourceIdentity {
        super::SourceIdentity::Pcm {
            storage: self.storage.id,
            start: self.start,
            frames: self.frames,
        }
    }
    pub fn sample_rate(&self) -> u32 {
        self.rate
    }
    pub fn channels(&self) -> u16 {
        self.storage.layout.len() as u16
    }
    /// Speaker order of every interleaved frame, shared by clones and slices.
    pub fn layout(&self) -> &Arc<[Channel]> {
        &self.storage.layout
    }
    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn retained_bytes(&self) -> u64 {
        self.storage._directory.bytes
            + match &self.storage.backing {
                Backing::Memory(chunks) => {
                    chunks.iter().map(|chunk| chunk._reservation.bytes).sum()
                }
                Backing::File(_) => 0u64,
            }
    }

    pub fn is_file_backed(&self) -> bool {
        matches!(self.storage.backing, Backing::File(_))
    }

    /// Borrows contiguous complete frames from `start`, bounded by this PCM view.
    /// Returns an empty slice at or beyond the end; block lengths may vary.
    pub fn frame_block(&self, start: u64) -> &[f32] {
        if start >= self.frames {
            return &[];
        }
        let channels = self.storage.layout.len();
        let sample = (self.start + start) as usize * channels;
        let block = self.storage_block(sample, CHUNK_FRAMES * channels);
        &block[..block.len().min((self.frames - start) as usize * channels)]
    }

    fn storage_block(&self, sample: usize, chunk_samples: usize) -> &[f32] {
        match &self.storage.backing {
            Backing::Memory(chunks) => {
                &chunks[sample / chunk_samples].samples[sample % chunk_samples..]
            }
            Backing::File(map) => {
                let samples: &[f32] = bytemuck::cast_slice(map.as_ref());
                &samples[sample..samples.len().min(sample + chunk_samples)]
            }
        }
    }

    /// Copies complete frames into caller-owned storage, without allocating.
    pub fn read_frames(&self, start: u64, output: &mut [f32]) -> usize {
        let channels = self.storage.layout.len();
        let count = (output.len() / channels).min(self.frames.saturating_sub(start) as usize);
        if count == 0 {
            return 0;
        }
        let mut sample = (self.start + start) as usize * channels;
        let chunk_samples = CHUNK_FRAMES * channels;
        let mut written = 0;
        let count_samples = count * channels;
        while written < count_samples {
            let block = self.storage_block(sample, chunk_samples);
            let take = (count_samples - written).min(block.len());
            output[written..written + take].copy_from_slice(&block[..take]);
            sample += take;
            written += take;
        }
        count
    }

    pub fn slice_frames(&self, start: u64, frames: u64) -> Result<Self> {
        if start
            .checked_add(frames)
            .is_none_or(|end| end > self.frames)
        {
            bail!("PCM slice exceeds its source frames");
        }
        Ok(Self {
            storage: Arc::clone(&self.storage),
            rate: self.rate,
            start: self.start + start,
            frames,
        })
    }
}

fn available_disk_bytes(file: &File) -> Result<u64> {
    let stats = rustix::fs::fstatvfs(file).context("Checking free space for processing PCM")?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

fn disk_write_allowance(available: u64, required: u64) -> Result<u64> {
    let writable = available.saturating_sub(DISK_HEADROOM);
    if writable < required {
        bail!(
            "Insufficient disk space for processing PCM ({available} bytes available, {required} bytes to write, {DISK_HEADROOM} bytes reserved)"
        );
    }
    Ok(writable.min(DISK_CHECK_STRIDE))
}

struct SpillFile {
    writer: BufWriter<File>,
    allowance: u64,
}

impl SpillFile {
    fn write_checked(
        &mut self,
        mut bytes: &[u8],
        mut free_space: impl FnMut(&File) -> Result<u64>,
    ) -> Result<()> {
        while !bytes.is_empty() {
            if self.allowance == 0 {
                // Include earlier buffered writes in the filesystem's reported usage.
                self.writer.flush()?;
                self.allowance =
                    disk_write_allowance(free_space(self.writer.get_ref())?, bytes.len() as u64)?;
            }
            let count = bytes.len().min(self.allowance as usize);
            self.writer.write_all(&bytes[..count])?;
            self.allowance -= count as u64;
            bytes = &bytes[count..];
        }
        Ok(())
    }
}

pub struct PcmBuilder {
    budget: Arc<PcmBudget>,
    chunks: Vec<Chunk>,
    file: Option<SpillFile>,
    directory: Reservation,
    rate: u32,
    layout: Arc<[Channel]>,
    frames: u64,
    filled: usize,
    failed: bool,
}

impl PcmBuilder {
    pub fn new(rate: u32, layout: Arc<[Channel]>, budget: Arc<PcmBudget>) -> Result<Self> {
        Self::with_expected_frames(rate, layout, budget, None)
    }

    pub fn with_expected_frames(
        rate: u32,
        layout: Arc<[Channel]>,
        budget: Arc<PcmBudget>,
        frames: Option<u64>,
    ) -> Result<Self> {
        if rate == 0 || layout.is_empty() {
            bail!("PCM requires a nonzero sample rate and a nonempty speaker layout");
        }
        for (index, channel) in layout.iter().enumerate() {
            if layout[..index].contains(channel) {
                bail!("PCM has a duplicate speaker: {channel:?}");
            }
        }
        // Conservatively charge this small shared layout with each storage owner.
        let directory = budget.reserve(
            (std::mem::size_of::<Storage>()
                + 2 * std::mem::size_of::<usize>()
                + std::mem::size_of_val(layout.as_ref())) as u64,
        )?;
        let mut builder = Self {
            budget,
            chunks: Vec::new(),
            file: None,
            directory,
            rate,
            layout,
            frames: 0,
            filled: 0,
            failed: false,
        };
        builder.spill_if_large(frames.unwrap_or(0))?;
        Ok(builder)
    }

    fn spill_if_large(&mut self, frames: u64) -> Result<()> {
        if self.file.is_some() || frames <= SPILL_BYTES / (4 * self.layout.len() as u64) {
            return Ok(());
        }
        let Some(directory) = &self.budget.spill_directory else {
            return Ok(());
        };
        let expected_bytes = frames
            .checked_mul(4 * self.layout.len() as u64)
            .context("Processing PCM byte count overflows")?;
        let file = tempfile::tempfile_in(directory).context("Creating temporary processing PCM")?;
        let mut file = SpillFile {
            allowance: disk_write_allowance(available_disk_bytes(&file)?, expected_bytes)?,
            writer: BufWriter::new(file),
        };
        let count = self.chunks.len();
        for (index, chunk) in self.chunks.iter().enumerate() {
            let samples = if index + 1 == count {
                &chunk.samples[..self.filled]
            } else {
                &chunk.samples
            };
            file.write_checked(bytemuck::cast_slice(samples), available_disk_bytes)
                .context("Moving processing PCM to disk")?;
        }
        let directory_bytes = (self.chunks.capacity() * std::mem::size_of::<Chunk>()) as u64;
        self.chunks = Vec::new();
        self.directory.bytes -= directory_bytes;
        self.budget
            .used
            .fetch_sub(directory_bytes, Ordering::AcqRel);
        self.file = Some(file);
        Ok(())
    }

    pub fn push(&mut self, samples: &[f32]) -> Result<()> {
        if self.failed {
            bail!("PCM builder failed a previous admission");
        }
        let channels = self.layout.len();
        if !samples.len().is_multiple_of(channels) {
            bail!("PCM contains an incomplete interleaved frame");
        }
        if samples.iter().any(|sample| !sample.is_finite()) {
            bail!("PCM contains a non-finite sample");
        }
        let next_frames = self
            .frames
            .checked_add((samples.len() / channels) as u64)
            .context("PCM frame count overflows")?;
        self.failed = true;
        self.spill_if_large(next_frames)?;
        if let Some(file) = &mut self.file {
            file.write_checked(bytemuck::cast_slice(samples), available_disk_bytes)
                .context("Writing processing PCM")?;
            self.frames = next_frames;
            self.failed = false;
            return Ok(());
        }
        let capacity = CHUNK_FRAMES * channels;
        let mut remaining = samples;
        while !remaining.is_empty() {
            if self.chunks.is_empty() || self.filled == capacity {
                if self.chunks.len() == self.chunks.capacity() {
                    let old = self.chunks.capacity();
                    let additional = old.max(4);
                    let mut reservation = self
                        .budget
                        .reserve((additional * std::mem::size_of::<Chunk>()) as u64)?;
                    self.chunks
                        .try_reserve_exact(additional)
                        .context("Allocating PCM chunk directory")?;
                    self.directory.bytes += reservation.bytes;
                    reservation.bytes = 0;
                }
                let reservation = self
                    .budget
                    .reserve((capacity * std::mem::size_of::<f32>()) as u64)?;
                self.chunks.push(Chunk {
                    samples: vec![0.0; capacity].into_boxed_slice(),
                    _reservation: reservation,
                });
                self.filled = 0;
            }
            let take = remaining.len().min(capacity - self.filled);
            self.chunks.last_mut().unwrap().samples[self.filled..self.filled + take]
                .copy_from_slice(&remaining[..take]);
            self.filled += take;
            remaining = &remaining[take..];
        }
        self.frames = next_frames;
        self.failed = false;
        Ok(())
    }

    pub fn finish(self) -> Result<PcmAudio> {
        if self.failed {
            bail!("Cannot publish PCM after failed admission");
        }
        Ok(PcmAudio {
            storage: Arc::new(Storage {
                id: NEXT_STORAGE_ID
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                    .map_err(|_| anyhow::anyhow!("PCM content identity exhausted"))?,
                backing: match self.file {
                    Some(mut file) if self.frames != 0 => {
                        file.writer.flush().context("Flushing processing PCM")?;
                        // This anonymous file has one writer. Finishing consumes that writer,
                        // and the immutable mapping keeps the inode alive for every slice.
                        Backing::File(
                            unsafe { memmap2::Mmap::map(file.writer.get_ref()) }
                                .context("Mapping processing PCM")?,
                        )
                    }
                    _ => Backing::Memory(self.chunks),
                },
                layout: self.layout,
                _directory: self.directory,
            }),
            rate: self.rate,
            start: 0,
            frames: self.frames,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo() -> Arc<[Channel]> {
        Arc::from([Channel::FrontLeft, Channel::FrontRight])
    }

    fn mono() -> Arc<[Channel]> {
        Arc::from([Channel::FrontCenter])
    }

    #[test]
    fn spill_preserves_threshold_samples_and_slice_lifetime() {
        let directory = tempfile::tempdir().unwrap();
        let budget = PcmBudget::with_spill_directory(2 * SPILL_BYTES, directory.path().into());
        let mut builder = PcmBuilder::new(48_000, stereo(), budget.clone()).unwrap();
        let base_charge = budget.used_bytes();
        let block = [0.25; 2 * CHUNK_FRAMES];
        let frames = SPILL_BYTES / 8;
        for _ in 0..frames / CHUNK_FRAMES as u64 {
            builder.push(&block).unwrap();
        }
        assert!(builder.file.is_none());
        builder.push(&[-0.75, 0.5]).unwrap();
        let pcm = builder.finish().unwrap();
        assert!(pcm.is_file_backed());
        assert_eq!(budget.used_bytes(), base_charge);
        let tail = pcm.slice_frames(frames - 1, 2).unwrap();
        drop(pcm);
        let mut samples = [0.0; 4];
        assert_eq!(tail.read_frames(0, &mut samples), 2);
        assert_eq!(samples, [0.25, 0.25, -0.75, 0.5]);
        assert!(directory.path().read_dir().unwrap().next().is_none());
        drop(tail);
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn estimated_large_pcm_writes_from_first_block() {
        let directory = tempfile::tempdir().unwrap();
        let budget = PcmBudget::with_spill_directory(4096, directory.path().into());
        let mut builder =
            PcmBuilder::with_expected_frames(48_000, mono(), budget, Some(SPILL_BYTES / 4 + 1))
                .unwrap();
        builder.push(&[-0.5, 0.25]).unwrap();
        let pcm = builder.finish().unwrap();
        assert!(pcm.is_file_backed());
        assert_eq!(pcm.frame_block(0), &[-0.5, 0.25]);
    }

    #[test]
    fn insufficient_space_rejects_estimate_before_first_push() {
        let directory = tempfile::tempdir().unwrap();
        let budget = PcmBudget::with_spill_directory(4096, directory.path().into());
        let result =
            PcmBuilder::with_expected_frames(48_000, mono(), budget.clone(), Some(u64::MAX / 4));
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("Insufficient disk space")
        );
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn spill_rechecks_at_stride_across_separate_writes() {
        let mut file = SpillFile {
            writer: BufWriter::new(tempfile::tempfile().unwrap()),
            allowance: disk_write_allowance(DISK_HEADROOM + DISK_CHECK_STRIDE, DISK_CHECK_STRIDE)
                .unwrap(),
        };
        let block = [0; 16 * 1024];
        for _ in 0..DISK_CHECK_STRIDE / block.len() as u64 - 1 {
            file.write_checked(&block, |_| panic!("unexpected space check"))
                .unwrap();
        }
        let result = file.write_checked(&[0; 16 * 1024 + 1], |file| {
            assert_eq!(file.metadata()?.len(), DISK_CHECK_STRIDE);
            Ok(DISK_HEADROOM)
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Insufficient disk space")
        );
        assert_eq!(
            file.writer.get_ref().metadata().unwrap().len(),
            DISK_CHECK_STRIDE
        );
    }

    #[test]
    fn speaker_layout_survives_slicing_memory_decode_and_render_format() {
        use Channel::*;
        for speakers in [
            vec![FrontLeft, FrontRight, FrontCenter, Lfe, SideLeft, SideRight],
            vec![SideRight, FrontCenter, FrontLeft, Lfe, SideLeft, FrontRight],
        ] {
            let layout: Arc<[Channel]> = speakers.into();
            let budget = PcmBudget::new(256 * 1024);
            let mut builder =
                PcmBuilder::new(48_000, Arc::clone(&layout), Arc::clone(&budget)).unwrap();
            let samples: Vec<_> = (0..3)
                .flat_map(|frame| {
                    layout
                        .iter()
                        .map(move |channel| (frame * 100 + channel.standard_index()) as f32)
                })
                .collect();
            builder.push(&samples).unwrap();
            let pcm = builder.finish().unwrap();
            let slice = pcm.slice_frames(1, 2).unwrap();
            let alias = slice.clone();
            assert!(Arc::ptr_eq(pcm.layout(), &layout));
            assert!(Arc::ptr_eq(alias.layout(), pcm.layout()));
            let retained = budget.used_bytes();
            let source = crate::source::Source::from_pcm(alias.clone(), 0.0).unwrap();
            assert_eq!(source.layout(), layout.as_ref());
            assert_eq!(source.info().channels, 6);
            let mut renderer =
                crate::SourceRenderer::from_pcm(alias.clone(), alias.identity()).unwrap();
            assert_eq!(renderer.format().channels(), 6);
            assert!(Arc::ptr_eq(&renderer.format().layout, &layout));
            let cancel = std::sync::atomic::AtomicBool::new(false);
            assert_eq!(
                renderer.next_block(&cancel).unwrap().unwrap(),
                &samples[6..]
            );
            assert!(renderer.next_block(&cancel).unwrap().is_none());
            let rendered = crate::SourceRenderer::from_pcm(alias, slice.identity())
                .unwrap()
                .render_pcm(PcmBudget::new(0), &cancel)
                .unwrap();
            assert!(Arc::ptr_eq(rendered.layout(), &layout));
            assert_eq!(rendered.identity(), slice.identity());
            assert_eq!(budget.used_bytes(), retained);
            let device = [FrontLeft, FrontRight, FrontCenter, Lfe, SideLeft, SideRight];
            let mapping = crate::channels::mapping(rendered.layout(), &device).unwrap();
            for (speaker, index) in device.iter().zip(mapping) {
                assert_eq!(layout[index.unwrap()], *speaker);
            }
        }
    }

    #[test]
    fn aliases_and_cross_chunk_slices_retain_the_budget() {
        let budget = PcmBudget::new(128 * 1024);
        let mut builder = PcmBuilder::new(48000, stereo(), Arc::clone(&budget)).unwrap();
        let samples: Vec<_> = (0..10000).map(|i| i as f32).collect();
        builder.push(&samples[..200]).unwrap();
        builder.push(&samples[200..]).unwrap();
        let pcm = builder.finish().unwrap();
        let retained = budget.used_bytes();
        assert_eq!(pcm.retained_bytes(), retained);
        assert!(retained >= (samples.len() * std::mem::size_of::<f32>()) as u64);
        assert!(pcm.slice_frames(5000, 1).is_err());
        assert!(pcm.slice_frames(u64::MAX, 1).is_err());
        let slice = pcm.slice_frames(4088, 24).unwrap();
        let alias = slice.slice_frames(2, 20).unwrap();
        drop(pcm);
        drop(slice);
        assert_eq!(budget.used_bytes(), retained);
        let mut output = [f32::NAN; 43];
        assert_eq!(alias.read_frames(0, &mut output), 20);
        assert_eq!(&output[..40], &samples[8180..8220]);
        assert!(output[40..].iter().all(|sample| sample.is_nan()));
        assert_eq!(alias.read_frames(20, &mut output), 0);
        assert_eq!(alias.read_frames(u64::MAX, &mut output), 0);
        let mut partial = [f32::NAN; 3];
        assert_eq!(alias.read_frames(19, &mut partial), 1);
        assert_eq!(&partial[..2], &samples[8218..8220]);
        assert!(partial[2].is_nan());
        drop(alias);
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn invalid_pcm_does_not_consume_capacity_or_poison_the_builder() {
        let budget = PcmBudget::new(128 * 1024);
        assert!(PcmBuilder::new(0, stereo(), Arc::clone(&budget)).is_err());
        assert!(PcmBuilder::new(8000, Arc::from([]), Arc::clone(&budget)).is_err());
        assert!(
            PcmBuilder::new(
                8000,
                Arc::from([Channel::FrontLeft, Channel::FrontLeft]),
                Arc::clone(&budget),
            )
            .is_err()
        );
        assert_eq!(budget.used_bytes(), 0);
        let mut builder = PcmBuilder::new(8000, stereo(), Arc::clone(&budget)).unwrap();
        let reserved = budget.used_bytes();
        assert!(builder.push(&[0.0]).is_err());
        assert!(builder.push(&[f32::NAN, 0.0]).is_err());
        assert!(builder.push(&[0.0, f32::INFINITY]).is_err());
        assert_eq!(budget.used_bytes(), reserved);
        builder.push(&[1.25, -2.5]).unwrap();
        let pcm = builder.finish().unwrap();
        let mut samples = [0.0; 2];
        assert_eq!(pcm.read_frames(0, &mut samples), 1);
        assert_eq!(samples, [1.25, -2.5]);
        drop(pcm);
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn memory_source_seek_is_frame_exact_and_keeps_storage_alive() {
        use crate::source::{DecodeStep, Source};
        let budget = PcmBudget::new(128 * 1024);
        let mut builder = PcmBuilder::new(8000, stereo(), Arc::clone(&budget)).unwrap();
        let samples: Vec<_> = (0..10000).map(|i| i as f32).collect();
        builder.push(&samples).unwrap();
        let pcm = builder.finish().unwrap();
        let mut source = Source::from_pcm(pcm, 0.0).unwrap();
        assert!(source.poll_open().unwrap());
        for target in [4095_u64, 12, 5000, 0] {
            source.seek(target as f64 / 8000.0).unwrap();
            for invalid in [f64::NAN, f64::INFINITY, -1.0] {
                assert!(source.seek(invalid).is_err());
            }
            let mut no_work = 0;
            assert!(matches!(
                source.next_frames_with_budget(&mut no_work).unwrap(),
                DecodeStep::Yield
            ));
            let mut cursor = target;
            loop {
                let mut work = 1;
                match source.next_frames_with_budget(&mut work).unwrap() {
                    DecodeStep::Frames(span) => {
                        let count = (span.samples.len() / 2) as u64;
                        assert!(count > 0);
                        assert_eq!(
                            span.samples,
                            &samples[cursor as usize * 2..(cursor + count) as usize * 2]
                        );
                        assert_eq!(span.position, cursor - target);
                        assert_eq!(span.media_start, cursor as f64 / 8000.0);
                        assert_eq!(span.discontinuity, cursor == target);
                        assert_eq!(work, 0);
                        cursor += count;
                    }
                    DecodeStep::Eof => {
                        assert_eq!(cursor, 5000);
                        break;
                    }
                    DecodeStep::Yield => panic!("memory block must be available immediately"),
                }
            }
        }
        assert!(budget.used_bytes() > 0);
        drop(source);
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn render_reads_pcm_without_opening_the_metadata_path() {
        let directory = tempfile::tempdir().unwrap();
        let budget = PcmBudget::new(128 * 1024);
        let mut builder = PcmBuilder::new(8000, mono(), Arc::clone(&budget)).unwrap();
        builder.push(&[0.25; 800]).unwrap();
        let mut snapshot = crate::AudioRenderSnapshot::original(
            directory.path().join("metadata-only.wav"),
            Some(crate::PlaybackRange {
                start_seconds: 100.0,
                end_seconds: Some(101.0),
            }),
            rivu_format::decoder_hint::DecoderHint::Native,
            rivu_format::config::VisualizationSignal::Before,
            Arc::new(rivu_dsp::equalizer::config::EqualizerConfig::default()),
        );
        snapshot.pcm = Some(builder.finish().unwrap());
        let frame = crate::render::collect_stream(
            &snapshot,
            1,
            false,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(frame.duration, Some(0.1));
        assert_eq!(frame.samples, vec![0.25; 800]);
        drop(snapshot);
        assert_eq!(budget.used_bytes(), 0);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn content_identity_distinguishes_slices_and_released_storage() {
        let budget = PcmBudget::new(128 * 1024);
        let old = {
            let mut builder = PcmBuilder::new(8000, mono(), Arc::clone(&budget)).unwrap();
            builder.push(&[0.25, 0.75]).unwrap();
            let pcm = builder.finish().unwrap();
            assert_eq!(pcm.identity(), pcm.clone().identity());
            assert_eq!(pcm.identity(), pcm.slice_frames(0, 2).unwrap().identity());
            assert_ne!(
                pcm.slice_frames(0, 1).unwrap().identity(),
                pcm.slice_frames(1, 1).unwrap().identity()
            );
            pcm.identity()
        };
        assert_eq!(budget.used_bytes(), 0);
        let mut builder = PcmBuilder::new(8000, mono(), budget).unwrap();
        builder.push(&[0.25, 0.75]).unwrap();
        assert_ne!(old, builder.finish().unwrap().identity());
    }

    #[test]
    fn failed_partial_push_cannot_publish_a_truncated_result() {
        let budget = PcmBudget::new(20 * 1024);
        let mut builder = PcmBuilder::new(8000, mono(), Arc::clone(&budget)).unwrap();
        assert!(builder.push(&[1.0; 5000]).is_err());
        assert!(builder.push(&[]).is_err());
        assert!(builder.finish().is_err());
        assert_eq!(budget.used_bytes(), 0);
    }
}
