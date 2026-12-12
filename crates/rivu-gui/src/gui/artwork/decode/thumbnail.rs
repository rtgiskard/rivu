mod vertical;

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    sync::{Arc, Weak},
};

use futures::lock::{Mutex, OwnedMutexGuard};
use gpui::{ImageCacheError, RenderImage};
use image::{ImageDecoder, ImageFormat, ImageReader, codecs::webp::WebPDecoder};

use rivu_metadata::artwork::cache_paths::thumbnail_path;

use super::{Budget, decode, limit_error, preflight_webp, to_bgra};

// A disposable tier is at most 1024px; its file-safety cap is not the source's
// configurable encoded admission limit.
const MAX_THUMBNAIL_BYTES: usize = 8 * 1024 * 1024;

const RETAINED_ENCODED_BYTES: usize = 2 * 1024 * 1024;
const RETAINED_RESIZE_SIDE: usize = 4096;

type SourceKey = (blake3::Hash, usize, Budget);

#[derive(Default)]
struct Source {
    info: Option<SourceInfo>,
    rendered: HashMap<u32, Weak<RenderImage>>,
}

#[derive(Default)]
struct ResizeWorkspace {
    taps: Vec<f32>,
    spans: Vec<(usize, usize, usize)>,
    weights: Vec<f32>,
    row: Vec<[f32; 4]>,
}

#[derive(Default)]
struct Workspace {
    input: Vec<u8>,
    thumbnail: Vec<u8>,
    encoded: Vec<u8>,
    resize: ResizeWorkspace,
    sources: HashMap<SourceKey, Source>,
}

fn recycle<T>(buffer: &mut Vec<T>, max_capacity: usize) {
    if buffer.capacity() > max_capacity {
        *buffer = Vec::new();
    } else {
        buffer.clear();
    }
}

impl Workspace {
    fn recycle(&mut self) {
        recycle(&mut self.input, RETAINED_ENCODED_BYTES);
        recycle(&mut self.thumbnail, RETAINED_ENCODED_BYTES);
        recycle(&mut self.encoded, RETAINED_ENCODED_BYTES);
        recycle(&mut self.resize.taps, RETAINED_RESIZE_SIDE);
        recycle(&mut self.resize.spans, RETAINED_RESIZE_SIDE);
        // For downsampling, all horizontal supports together cover at most
        // 2 * source_width + 2 * target_width weights.
        recycle(&mut self.resize.weights, 4 * RETAINED_RESIZE_SIDE);
        recycle(&mut self.resize.row, RETAINED_RESIZE_SIDE);
    }
}

/// One reusable decode seat, shared by every window of its owning application.
/// Explicit ownership also keeps independent virtual test executors isolated.
#[derive(Clone, Default)]
pub(in crate::gui::artwork) struct DecodeWorkspace(Arc<Mutex<Workspace>>);

impl DecodeWorkspace {
    /// Acquire before any source or thumbnail I/O. Waiting only registers a
    /// waker; dropping the wait removes it without starting synchronous work.
    pub(in crate::gui::artwork) async fn acquire(&self) -> WorkspaceGuard {
        WorkspaceGuard {
            workspace: Arc::clone(&self.0).lock_owned().await,
        }
    }
}

/// Move this guard with synchronous work; cancellation must not release its
/// buffers or seat while that work is still running. Display pixels never live
/// in the reusable buffers.
pub(in crate::gui::artwork) struct WorkspaceGuard {
    workspace: OwnedMutexGuard<Workspace>,
}

impl WorkspaceGuard {
    pub(in crate::gui::artwork) fn load(
        &mut self,
        path: &Path,
        max_encoded_bytes: usize,
        budget: Budget,
        tier: u32,
    ) -> Result<super::DecodedArtwork, ImageCacheError> {
        let result = load_in_workspace(&mut self.workspace, path, max_encoded_bytes, budget, tier);
        self.workspace.recycle();
        result
    }
}

impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        // Also recover scratch capacity if a codec or caller unwinds.
        self.workspace.recycle();
    }
}

#[derive(Clone, Copy)]
struct SourceInfo {
    dimensions: (u32, u32),
    animated: bool,
}

impl SourceInfo {
    fn longest(self) -> u32 {
        self.dimensions.0.max(self.dimensions.1)
    }

    fn from_decoder(decoder: &mut impl ImageDecoder, animated: bool) -> image::ImageResult<Self> {
        let (width, height) = decoder.dimensions();
        let dimensions = if !animated
            && matches!(
                decoder.orientation()?,
                image::metadata::Orientation::Rotate90
                    | image::metadata::Orientation::Rotate270
                    | image::metadata::Orientation::Rotate90FlipH
                    | image::metadata::Orientation::Rotate270FlipH
            ) {
            (height, width)
        } else {
            (width, height)
        };
        Ok(Self {
            dimensions,
            animated,
        })
    }
}

fn read_bounded(path: &Path, max_bytes: usize, bytes: &mut Vec<u8>) -> Result<(), ImageCacheError> {
    // Bound the read even if a file was changed outside the artwork manager.
    bytes.clear();
    File::open(path)?
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(bytes)?;
    if bytes.len() > max_bytes {
        return Err(limit_error().into());
    }
    Ok(())
}

fn inspect(bytes: &[u8], budget: Budget) -> image::ImageResult<SourceInfo> {
    let format = image::guess_format(bytes)?;
    if format == ImageFormat::WebP {
        // A cached thumbnail must never bypass the original's admission checks.
        preflight_webp(bytes, budget)?;
        let mut decoder = WebPDecoder::new(std::io::Cursor::new(bytes))?;
        budget.configure(&mut decoder)?;
        let animated = decoder.has_animation();
        return SourceInfo::from_decoder(&mut decoder, animated);
    }
    let mut reader = ImageReader::with_format(std::io::Cursor::new(bytes), format);
    reader.limits(budget.limits());
    let mut decoder = reader.into_decoder()?;
    budget.configure(&mut decoder)?;
    // GIF keeps its original path, including one-frame GIFs.
    SourceInfo::from_decoder(&mut decoder, format == ImageFormat::Gif)
}

fn cached(path: &Path, budget: Budget, tier: u32, bytes: &mut Vec<u8>) -> Option<Arc<RenderImage>> {
    // NotFound also covers manual cleanup between path construction and open.
    // Corrupt disposable thumbnails are regenerated from the admitted source.
    read_bounded(path, MAX_THUMBNAIL_BYTES, bytes).ok()?;
    let info = inspect(bytes, budget).ok()?;
    if info.animated || info.longest() != tier {
        return None;
    }
    let frames = decode(bytes, budget).ok()?;
    (frames.len() == 1).then(|| Arc::new(RenderImage::new(frames)))
}

fn publish(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("Thumbnail has no directory"))?;
    fs::create_dir_all(parent)?;
    // No partial filename is ever visible to readers or cache maintenance.
    // A concurrent process may publish equivalent bytes; replacement is atomic.
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn dimensions(width: u32, height: u32, side: u32) -> (u32, u32) {
    let longest = width.max(height);
    let scale = |dimension: u32| {
        ((u64::from(dimension) * u64::from(side) + u64::from(longest) / 2) / u64::from(longest))
            .max(1) as u32
    };
    (scale(width), scale(height))
}

/// Triangle support and pixel-center convention match image's separable filter.
struct TriangleAxis {
    length: usize,
    ratio: f32,
    support: f32,
}

impl TriangleAxis {
    fn new(source: u32, target: u32) -> Self {
        let ratio = source as f32 / target as f32;
        Self {
            length: source as usize,
            ratio,
            support: ratio.max(1.0),
        }
    }

    fn max_taps(&self) -> usize {
        ((self.support * 2.0).ceil() as usize + 1).min(self.length)
    }

    fn weights(&self, position: usize, weights: &mut Vec<f32>) -> usize {
        let center = (position as f32 + 0.5) * self.ratio;
        let start =
            ((center - self.support).floor() as i64).clamp(0, self.length as i64 - 1) as usize;
        let end = ((center + self.support).ceil() as i64)
            .clamp(start as i64 + 1, self.length as i64) as usize;
        let center = center - 0.5;
        weights.clear();
        let mut sum = 0.0;
        for pixel in start..end {
            let distance = ((pixel as f32 - center) / self.support).abs();
            let weight = if distance < 1.0 { 1.0 - distance } else { 0.0 };
            weights.push(weight);
            sum += weight;
        }
        for weight in weights {
            *weight /= sum;
        }
        start
    }
}

fn resize_bgra_to_rgba(
    view: image::ImageBuffer<image::Rgba<u8>, &[u8]>,
    width: u32,
    height: u32,
    scratch: &mut ResizeWorkspace,
) -> image::RgbaImage {
    let horizontal = TriangleAxis::new(view.width(), width);
    let vertical = TriangleAxis::new(view.height(), height);
    let source_width = view.width() as usize;
    let source = view.as_raw().as_chunks::<4>().0;
    let alpha = source.iter().any(|pixel| pixel[3] != 255);
    let accumulate = vertical::accumulator(alpha);
    let ResizeWorkspace {
        taps,
        spans,
        weights,
        row,
    } = scratch;
    taps.clear();
    spans.clear();
    weights.clear();
    taps.reserve_exact(horizontal.max_taps().max(vertical.max_taps()));
    spans.reserve_exact(width as usize);
    weights.reserve_exact(width as usize * horizontal.max_taps());
    for x in 0..width as usize {
        let start = horizontal.weights(x, taps);
        spans.push((start, weights.len(), taps.len()));
        weights.extend_from_slice(taps);
    }

    // Retain only one source-width f32 row, not source_width * target_height.
    // Each pixel keeps the existing vertical-then-horizontal accumulation order.
    row.reserve_exact(source_width.saturating_sub(row.len()));
    row.resize(source_width, [0.0; 4]);
    let mut output = image::RgbaImage::new(width, height);
    for (y, destination) in output
        .as_mut()
        .chunks_exact_mut(width as usize * 4)
        .enumerate()
    {
        let start = vertical.weights(y, taps);
        row.fill([0.0; 4]);
        for (source_row, &weight) in source[start * source_width..]
            .chunks_exact(source_width)
            .zip(taps.iter())
        {
            accumulate(row, source_row, weight);
        }
        for (destination, &(start, offset, length)) in destination
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(spans.iter())
        {
            let mut pixel = [0.0_f32; 4];
            for (source, &weight) in row[start..start + length]
                .iter()
                .zip(&weights[offset..offset + length])
            {
                for channel in 0..4 {
                    pixel[channel] += source[channel] * weight;
                }
            }
            pixel.swap(0, 2);
            if alpha {
                // Preserve the u16 filter rounding before unpremultiplication,
                // but write 8-bit channels directly instead of retaining a u16 image.
                let alpha = pixel[3].clamp(0.0, 65535.0).round() as u32;
                let alpha8 = ((alpha + 128) / 257) as u8;
                if alpha8 == 0 {
                    destination.fill(0);
                } else {
                    for channel in 0..3 {
                        let value = pixel[channel].clamp(0.0, 65535.0).round() as u32;
                        destination[channel] = ((value * 255 + alpha / 2) / alpha).min(255) as u8;
                    }
                    destination[3] = alpha8;
                }
            } else {
                for channel in 0..4 {
                    destination[channel] = pixel[channel].clamp(0.0, 255.0).round() as u8;
                }
            }
        }
    }
    output
}

#[cfg(test)]
pub(super) fn load(
    path: &Path,
    max_encoded_bytes: usize,
    budget: Budget,
    tier: u32,
) -> Result<super::DecodedArtwork, ImageCacheError> {
    thread_local! {
        static WORKSPACE: DecodeWorkspace = DecodeWorkspace::default();
    }
    WORKSPACE.with(|workspace| {
        let mut workspace = futures_lite::future::block_on(workspace.acquire());
        workspace.load(path, max_encoded_bytes, budget, tier)
    })
}

fn load_in_workspace(
    workspace: &mut Workspace,
    path: &Path,
    max_encoded_bytes: usize,
    budget: Budget,
    tier: u32,
) -> Result<super::DecodedArtwork, ImageCacheError> {
    let Workspace {
        input,
        thumbnail,
        encoded,
        resize,
        sources,
    } = workspace;
    read_bounded(path, max_encoded_bytes, input)?;
    let hash = blake3::hash(input);
    // Preserve sharing for live display images, but never keep full-size source
    // pixels alive solely for thumbnails. Idle workspaces retain scratch only.
    sources.retain(|_, source| {
        source.rendered.retain(|_, image| image.strong_count() != 0);
        !source.rendered.is_empty()
    });
    let source = sources
        .entry((hash, max_encoded_bytes, budget))
        .or_default();
    let info = match source.info {
        Some(info) => info,
        None => {
            let info = inspect(input, budget)?;
            source.info = Some(info);
            info
        }
    };
    let decoded = |image| super::DecodedArtwork {
        image,
        animated: info.animated,
        source_dimensions: info.dimensions,
    };
    // Do not upscale or create several equivalent files for a small source.
    let tier = if info.animated || tier >= info.longest() {
        u32::MAX
    } else {
        tier
    };
    if let Some(image) = source.rendered.get(&tier).and_then(Weak::upgrade) {
        return Ok(decoded(image));
    }
    let path = (tier != u32::MAX)
        .then(|| thumbnail_path(path, hash, tier))
        .flatten();
    if let Some(image) = path
        .as_deref()
        .and_then(|path| cached(path, budget, tier, thumbnail))
    {
        source.rendered.insert(tier, Arc::downgrade(&image));
        return Ok(decoded(image));
    }
    let original = match source.rendered.get(&u32::MAX).and_then(Weak::upgrade) {
        Some(image) => image,
        None => Arc::new(RenderImage::new(decode(input, budget)?)),
    };
    if tier == u32::MAX {
        source.rendered.insert(tier, Arc::downgrade(&original));
        return Ok(decoded(original));
    }
    let size = original.size(0);
    let (width, height) = (u32::from(size.width), u32::from(size.height));
    let (width, height) = dimensions(width, height, tier);
    // Borrow source BGRA; alpha-aware filtering never mutates shared pixels.
    let view = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(
        u32::from(size.width),
        u32::from(size.height),
        original.as_bytes(0).expect("admitted cover has a frame"),
    )
    .expect("admitted cover has complete pixels");
    let pixels = resize_bgra_to_rgba(view, width, height, resize);
    let mut frame = image::Frame::new(pixels);
    if let Some(path) = path {
        encoded.clear();
        image::codecs::webp::WebPEncoder::new_lossless(&mut *encoded).encode(
            frame.buffer().as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )?;
        // Disk caching is best effort; a read-only/full cache must not hide art.
        if let Err(error) = publish(&path, encoded) {
            tracing::warn!(?error, "artwork_thumbnail_cache_write_failed");
        }
    }
    to_bgra(&mut frame);
    let image = Arc::new(RenderImage::new(vec![frame]));
    source.rendered.insert(tier, Arc::downgrade(&image));
    Ok(decoded(image))
}

#[cfg(test)]
mod tests;
