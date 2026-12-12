use image::ImageEncoder;

use super::*;

#[test]
fn encoded_session_limit_admits_large_small_canvas_before_thumbnail_reuse() {
    let directory = tempfile::tempdir().unwrap();
    let bytes = super::super::tests::large_encoded_bmp();
    let hash = blake3::hash(&bytes);
    let path = rivu_metadata::artwork::cache_paths::original_path(directory.path(), hash, "bmp");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    let admitted = rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES;
    let lower = 8 * 1024 * 1024;
    let budget = Budget::new(2);
    assert!(load(&path, lower, budget, 256).is_err());
    // The encoded limit admits the file, but its 1.22 MiB canvas exceeds a
    // 1 MiB retained budget: the two limits are independent.
    assert!(load(&path, admitted, Budget::new(1), 256).is_err());
    let first = load(&path, admitted, budget, 256).unwrap().image;
    assert_eq!(size(&first), (256, 128));
    let thumbnail = thumbnail_path(&path, hash, 256).unwrap();
    assert!(thumbnail.is_file());
    assert_eq!(&first.as_bytes(0).unwrap()[..4], &[40, 30, 210, 255]);
    assert!(load(&path, lower, budget, 256).is_err());
    let shared = load(&path, admitted, budget, 256).unwrap().image;
    assert!(Arc::ptr_eq(&first, &shared));
    drop(first);
    drop(shared);
    // With no live display result, the next load uses the admitted disk tier.
    let cached = load(&path, admitted, budget, 256).unwrap().image;
    assert_eq!(size(&cached), (256, 128));
    assert_eq!(&cached.as_bytes(0).unwrap()[..4], &[40, 30, 210, 255]);
    assert!(load(&path, lower, budget, 256).is_err());
}

fn png(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
    let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba(pixel));
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            pixels.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )
        .unwrap();
    bytes
}

fn size(image: &RenderImage) -> (u32, u32) {
    let size = image.size(0);
    (size.width.into(), size.height.into())
}

/// Release the only live display image, then reload the 256 tier from disk
/// and require pixels identical to the dropped one.
fn reload_from_disk(path: &Path, image: Arc<RenderImage>) -> Arc<RenderImage> {
    let expected_pixels = image.as_bytes(0).unwrap().to_vec();
    let released = Arc::downgrade(&image);
    drop(image);
    assert!(released.upgrade().is_none());
    let cached = load(
        path,
        rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
        Budget::default(),
        256,
    )
    .unwrap()
    .image;
    assert_eq!(cached.as_bytes(0).unwrap(), expected_pixels);
    cached
}

#[test]
fn static_thumbnails_are_lossless_webp_with_correct_channels_alpha_and_aspect() {
    let directory = tempfile::tempdir().unwrap();
    let bytes = png(800, 400, [240, 12, 20, 96]);
    let hash = blake3::hash(&bytes);
    let path = rivu_metadata::artwork::cache_paths::original_path(directory.path(), hash, "png");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, &bytes).unwrap();
    let loaded = load(
        &path,
        rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
        Budget::default(),
        256,
    )
    .unwrap();
    assert!(!loaded.animated);
    assert_eq!(loaded.source_dimensions, (800, 400));
    let image = loaded.image;
    assert_eq!(size(&image), (256, 128));
    let pixel = &image.as_bytes(0).unwrap()[..4];
    assert_eq!(
        pixel,
        &[20, 12, 240, 96],
        "must preserve straight-alpha BGRA"
    );
    let thumbnail = thumbnail_path(&path, hash, 256).unwrap();
    let encoded = fs::read(&thumbnail).unwrap();
    assert_eq!(&encoded[8..12], b"WEBP");
    assert!(encoded.windows(4).any(|bytes| bytes == b"VP8L"));
    assert!(!encoded.windows(4).any(|bytes| bytes == b"VP8 "));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(size(&reload_from_disk(&path, image)), (256, 128));
}

#[test]
fn source_dimensions_keep_exact_orientation_on_decode_shared_and_disk_tiers() {
    let directory = tempfile::tempdir().unwrap();
    let pixels = image::RgbaImage::from_pixel(800, 201, image::Rgba([117, 23, 45, 255]));
    let mut bytes = Vec::new();
    let mut encoder = image::codecs::png::PngEncoder::new(&mut bytes);
    // Little-endian TIFF with one SHORT orientation tag: rotate 90 degrees.
    encoder
        .set_exif_metadata(vec![
            b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0,
            0,
        ])
        .unwrap();
    encoder
        .write_image(pixels.as_raw(), 800, 201, image::ExtendedColorType::Rgba8)
        .unwrap();
    let hash = blake3::hash(&bytes);
    let path = rivu_metadata::artwork::cache_paths::original_path(directory.path(), hash, "png");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    let mut workspace = Workspace::default();
    let load_tier = |workspace: &mut Workspace| {
        load_in_workspace(
            workspace,
            &path,
            rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
            Budget::default(),
            256,
        )
        .unwrap()
    };
    let first = load_tier(&mut workspace);
    assert_eq!(first.source_dimensions, (201, 800));
    assert_eq!(size(&first.image), (64, 256));
    let shared = load_tier(&mut workspace);
    assert_eq!(shared.source_dimensions, (201, 800));
    assert!(Arc::ptr_eq(&first.image, &shared.image));
    drop(first);
    drop(shared);
    assert!(thumbnail_path(&path, hash, 256).unwrap().is_file());
    let cached = load_tier(&mut workspace);
    assert_eq!(cached.source_dimensions, (201, 800));
    assert_eq!(size(&cached.image), (64, 256));
}

#[test]
fn noninteger_triangle_sampling_keeps_neighboring_contributions_on_both_axes() {
    for vertical in [false, true] {
        let (width, height) = if vertical { (1, 257) } else { (257, 1) };
        let mut pixels = image::RgbaImage::from_pixel(width, height, image::Rgba([0, 0, 0, 255]));
        let (x, y) = if vertical { (0, 9) } else { (9, 0) };
        pixels.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
        let view = image::ImageBuffer::from_raw(width, height, pixels.as_raw().as_slice()).unwrap();
        let (width, height) = if vertical { (1, 243) } else { (243, 1) };
        let resized = resize_bgra_to_rgba(view, width, height, &mut ResizeWorkspace::default());
        let (x, y) = if vertical { (0, 8) } else { (8, 0) };
        // Pixel 9 contributes ~49% of the normalized Triangle support.
        // Rounding the support down to two taps would discard it entirely.
        assert_eq!(resized.get_pixel(x, y).0, [125, 125, 125, 255]);
    }
}

#[test]
fn transparent_hidden_blue_never_tints_visible_red_during_filtering() {
    let pixels = [0, 0, 255, 255, 255, 0, 0, 0]; // BGRA red / invisible blue.
    let view = image::ImageBuffer::from_raw(2, 1, pixels.as_slice()).unwrap();
    let resized = resize_bgra_to_rgba(view, 1, 1, &mut ResizeWorkspace::default());
    assert_eq!(resized.get_pixel(0, 0).0, [255, 0, 0, 128]);

    // Low-alpha colors keep precision rather than rounding premultiplied
    // channels to zero before the filter has integrated them.
    let pixels = [0, 0, 128, 1, 255, 0, 0, 0];
    let view = image::ImageBuffer::from_raw(2, 1, pixels.as_slice()).unwrap();
    let resized = resize_bgra_to_rgba(view, 1, 1, &mut ResizeWorkspace::default());
    assert_eq!(resized.get_pixel(0, 0).0[2], 0);
    assert!(resized.get_pixel(0, 0).0[0].abs_diff(128) <= 1);
}

#[test]
fn transparent_color_boundaries_survive_webp_encoding_and_disk_hits() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("alpha-edge.png");
    let pixels = image::RgbaImage::from_fn(512, 64, |x, _| {
        image::Rgba(if x < 256 {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 0]
        })
    });
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(pixels.as_raw(), 512, 64, image::ExtendedColorType::Rgba8)
        .unwrap();
    fs::write(&path, &bytes).unwrap();
    let image = load(
        &path,
        rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
        Budget::default(),
        256,
    )
    .unwrap()
    .image;
    let mut edge_pixels = 0;
    for pixel in image.as_bytes(0).unwrap().as_chunks::<4>().0 {
        if pixel[3] != 0 && pixel[3] != 255 {
            edge_pixels += 1;
            assert!(
                pixel[2] > 200 && pixel[0] < 40,
                "colored transparent edge: {pixel:?}"
            );
        }
    }
    assert!(edge_pixels > 0);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(size(&reload_from_disk(&path, image)), (256, 32));
}

#[test]
fn small_originals_are_never_upscaled_or_written_as_redundant_tiers() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("source.png");
    fs::write(&path, png(120, 80, [200, 10, 20, 128])).unwrap();
    for tier in [256, 400, 1024, u32::MAX] {
        let loaded = load(
            &path,
            rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
            Budget::default(),
            tier,
        )
        .unwrap();
        assert!(!loaded.animated);
        assert_eq!(loaded.source_dimensions, (120, 80));
        let image = loaded.image;
        assert_eq!(size(&image), (120, 80));
        assert_eq!(&image.as_bytes(0).unwrap()[..4], &[20, 10, 200, 128]);
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn each_source_has_only_useful_discrete_files_and_content_changes_get_new_keys() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("source.png");
    let bytes = png(800, 400, [240, 12, 20, 255]);
    fs::write(&path, &bytes).unwrap();
    for (tier, expected) in [(256, (256, 128)), (400, (400, 200)), (1024, (800, 400))] {
        assert_eq!(
            size(
                &load(
                    &path,
                    rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
                    Budget::default(),
                    tier
                )
                .unwrap()
                .image
            ),
            expected
        );
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 3);
    let hex = blake3::hash(&bytes).to_hex();
    for tier in [256, 400] {
        assert!(
            directory
                .path()
                .join(format!("{}-{tier}.webp", &hex[2..32]))
                .is_file()
        );
    }
    let replacement = png(800, 400, [12, 20, 240, 255]);
    fs::write(&path, &replacement).unwrap();
    let image = load(
        &path,
        rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
        Budget::default(),
        256,
    )
    .unwrap()
    .image;
    assert!(image.as_bytes(0).unwrap()[0] > 220);
    assert_ne!(
        thumbnail_path(&path, blake3::hash(&bytes), 256),
        thumbnail_path(&path, blake3::hash(&replacement), 256)
    );
}

#[test]
fn animations_keep_frames_delays_and_never_create_thumbnail_files() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("source.gif");
    fs::write(&path, super::super::tests::gif()).unwrap();
    let loaded = load(
        &path,
        rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
        Budget::default(),
        256,
    )
    .unwrap();
    assert!(loaded.animated);
    let image = loaded.image;
    assert_eq!(image.frame_count(), 2);
    assert_eq!(image.delay(0).numer_denom_ms(), (70, 1));
    assert_eq!(image.delay(1).numer_denom_ms(), (130, 1));
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn one_frame_animation_formats_report_original_policy_without_frame_count_inference() {
    let directory = tempfile::tempdir().unwrap();
    let mut gif = Vec::new();
    image::codecs::gif::GifEncoder::new(&mut gif)
        .encode_frame(image::Frame::new(image::RgbaImage::from_pixel(
            2,
            2,
            image::Rgba([240, 10, 20, 255]),
        )))
        .unwrap();
    let mut webp = super::super::tests::webp();
    let second_frame = webp
        .windows(4)
        .enumerate()
        .filter_map(|(offset, bytes)| (bytes == b"ANMF").then_some(offset))
        .nth(1)
        .unwrap();
    webp.truncate(second_frame);
    let riff_size = (webp.len() - 8) as u32;
    webp[4..8].copy_from_slice(&riff_size.to_le_bytes());
    for (name, bytes) in [("single.gif", gif), ("single.webp", webp)] {
        let path = directory.path().join(name);
        fs::write(&path, bytes).unwrap();
        let loaded = load(
            &path,
            rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
            Budget::default(),
            256,
        )
        .unwrap();
        assert!(loaded.animated);
        assert_eq!(loaded.source_dimensions, (2, 2));
        assert_eq!(loaded.image.frame_count(), 1);
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
}

#[test]
fn damaged_or_removed_thumbnails_regenerate_but_never_bypass_source_limits() {
    let directory = tempfile::tempdir().unwrap();
    let bytes = png(800, 400, [220, 22, 35, 255]);
    let hash = blake3::hash(&bytes);
    let path = rivu_metadata::artwork::cache_paths::original_path(directory.path(), hash, "png");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, &bytes).unwrap();
    let thumbnail = thumbnail_path(&path, hash, 256).unwrap();
    for damaged in [true, false] {
        load(
            &path,
            rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
            Budget::default(),
            256,
        )
        .unwrap();
        if damaged {
            fs::write(&thumbnail, b"partial webp").unwrap();
        } else {
            fs::remove_file(&thumbnail).unwrap();
        }
        assert_eq!(
            size(
                &load(
                    &path,
                    rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
                    Budget::default(),
                    256
                )
                .unwrap()
                .image
            ),
            (256, 128)
        );
    }
    // The cached 256px file would fit, but the 800px source must still pass
    // the unchanged input admission policy before any thumbnail is read.
    assert!(
        load(
            &path,
            rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES,
            Budget {
                max_side: 512,
                ..Budget::default()
            },
            256
        )
        .is_err()
    );
}

#[test]
fn same_content_shares_live_images_without_retaining_original_pixels() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("source.png");
    let other_path = directory.path().join("same-content.png");
    let bytes = png(800, 400, [210, 30, 40, 255]);
    fs::write(&path, &bytes).unwrap();
    fs::write(&other_path, &bytes).unwrap();
    let max_bytes = rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES;
    let original = load(&path, max_bytes, Budget::default(), u32::MAX)
        .unwrap()
        .image;
    let image = load(&path, max_bytes, Budget::default(), 256)
        .unwrap()
        .image;
    let repeated = load(&other_path, max_bytes, Budget::default(), 256)
        .unwrap()
        .image;
    assert!(Arc::ptr_eq(&image, &repeated));
    let larger = load(&other_path, max_bytes, Budget::default(), 400)
        .unwrap()
        .image;
    assert_eq!(size(&larger), (400, 200));
    assert_eq!(&larger.as_bytes(0).unwrap()[..4], &[40, 30, 210, 255]);
    let shared_original = load(&other_path, max_bytes, Budget::default(), u32::MAX)
        .unwrap()
        .image;
    assert!(Arc::ptr_eq(&original, &shared_original));
    let weak_original = Arc::downgrade(&original);
    drop(original);
    drop(shared_original);
    assert!(weak_original.upgrade().is_none());
    assert_eq!(&image.as_bytes(0).unwrap()[..4], &[40, 30, 210, 255]);
    let weak = Arc::downgrade(&image);
    drop(image);
    drop(repeated);
    assert!(weak.upgrade().is_none());
}

#[test]
fn different_sources_wait_before_reading_and_keep_independent_display_pixels() {
    use std::{future::Future, task::Context};

    let directory = tempfile::tempdir().unwrap();
    let first_path = directory.path().join("first.png");
    let second_path = directory.path().join("second.png");
    fs::write(&first_path, png(800, 400, [211, 31, 41, 255])).unwrap();
    let max_bytes = rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES;
    let workspace = DecodeWorkspace::default();
    let mut first_guard = futures_lite::future::block_on(workspace.acquire());
    let (loaded, image) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let first = first_guard
            .load(&first_path, max_bytes, Budget::default(), 256)
            .unwrap()
            .image;
        loaded.send(first).unwrap();
        released.recv().unwrap();
        drop(first_guard);
    });
    let mut next = Box::pin(async {
        let mut workspace = workspace.acquire().await;
        workspace.load(&second_path, max_bytes, Budget::default(), 256)
    });
    let mut context = Context::from_waker(futures::task::noop_waker_ref());
    assert!(next.as_mut().poll(&mut context).is_pending());
    let first = image.recv().unwrap();
    assert!(next.as_mut().poll(&mut context).is_pending());
    // This file did not exist when the wait began: pre-reading would fail.
    fs::write(&second_path, png(400, 800, [12, 34, 220, 96])).unwrap();
    release.send(()).unwrap();
    let second = futures_lite::future::block_on(next).unwrap().image;
    worker.join().unwrap();
    assert_eq!(size(&first), (256, 128));
    assert_eq!(size(&second), (128, 256));
    assert_eq!(&first.as_bytes(0).unwrap()[..4], &[41, 31, 211, 255]);
    assert_eq!(&second.as_bytes(0).unwrap()[..4], &[220, 34, 12, 96]);
}

#[test]
fn cancelling_an_awakened_waiter_never_starts_it_or_blocks_the_next_source() {
    use std::{
        future::Future,
        sync::atomic::{AtomicBool, Ordering},
        task::Context,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("next.png");
    fs::write(&path, png(400, 800, [11, 22, 33, 255])).unwrap();
    let max_bytes = rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES;
    let workspace = DecodeWorkspace::default();
    let held = futures_lite::future::block_on(workspace.acquire());
    let started = AtomicBool::new(false);
    let mut cancelled = Box::pin(async {
        let mut workspace = workspace.acquire().await;
        started.store(true, Ordering::SeqCst);
        workspace.load(&path, max_bytes, Budget::default(), 256)
    });
    let mut next = Box::pin(async {
        let mut workspace = workspace.acquire().await;
        workspace.load(&path, max_bytes, Budget::default(), 256)
    });
    let mut context = Context::from_waker(futures::task::noop_waker_ref());
    assert!(cancelled.as_mut().poll(&mut context).is_pending());
    assert!(next.as_mut().poll(&mut context).is_pending());
    // Drop after a wake but before another poll, the delicate handoff case.
    drop(held);
    drop(cancelled);
    let image = futures_lite::future::block_on(next).unwrap().image;
    assert!(!started.load(Ordering::SeqCst));
    assert_eq!(size(&image), (128, 256));
    assert_eq!(&image.as_bytes(0).unwrap()[..4], &[33, 22, 11, 255]);
}

#[test]
fn source_read_and_decode_errors_leave_the_workspace_usable_without_stale_pixels() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("source.png");
    let broken = directory.path().join("broken.png");
    fs::write(&path, png(800, 400, [230, 10, 20, 128])).unwrap();
    fs::write(&broken, b"not an image").unwrap();
    let max_bytes = rivu_metadata::artwork::DEFAULT_MAX_IMAGE_BYTES;
    let first = load(&path, max_bytes, Budget::default(), 256)
        .unwrap()
        .image;
    assert!(load(&path, 1, Budget::default(), 256).is_err());
    assert!(load(&broken, max_bytes, Budget::default(), 256).is_err());
    fs::write(&path, png(300, 900, [12, 34, 210, 64])).unwrap();
    let second = load(&path, max_bytes, Budget::default(), 256)
        .unwrap()
        .image;
    assert_eq!(size(&second), (85, 256));
    assert_eq!(&second.as_bytes(0).unwrap()[..4], &[210, 34, 12, 64]);
    assert_eq!(size(&first), (256, 128));
    assert_eq!(&first.as_bytes(0).unwrap()[..4], &[20, 10, 230, 128]);
}
