use image::{DynamicImage, Frame, ImageFormat};
use std::io::Cursor;

/// Valid 800x400 BMP with a legal gap before its pixels, not trailing junk.
/// Large encoded size must not be confused with decoded pixel/workspace size.
pub(super) fn large_encoded_bmp() -> Vec<u8> {
    let pixels = image::RgbImage::from_pixel(800, 400, image::Rgb([210, 30, 40]));
    let mut encoded = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(pixels)
        .write_to(&mut encoded, ImageFormat::Bmp)
        .unwrap();
    let mut bytes = encoded.into_inner();
    let offset = u32::from_le_bytes(bytes[10..14].try_into().unwrap()) as usize;
    let padding = 9 * 1024 * 1024 - bytes.len();
    bytes.splice(offset..offset, std::iter::repeat_n(0, padding));
    let length = bytes.len() as u32;
    bytes[2..6].copy_from_slice(&length.to_le_bytes());
    bytes[10..14].copy_from_slice(&((offset + padding) as u32).to_le_bytes());
    bytes
}

pub(super) fn pixels(red: bool) -> image::RgbaImage {
    image::RgbaImage::from_pixel(
        2,
        2,
        image::Rgba(if red {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        }),
    )
}

pub(super) fn gif() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
        for (red, delay) in [(true, 70), (false, 130)] {
            encoder
                .encode_frame(Frame::from_parts(
                    pixels(red),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(delay, 1),
                ))
                .unwrap();
        }
    }
    bytes
}

fn chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    output.extend_from_slice(kind);
    output.extend_from_slice(&(data.len() as u32).to_le_bytes());
    output.extend_from_slice(data);
    if !data.len().is_multiple_of(2) {
        output.push(0);
    }
}

pub(super) fn webp() -> Vec<u8> {
    // Lossless still frames wrapped in the standard animation container;
    // no external encoder or large binary fixture is needed.
    let mut body = b"WEBP".to_vec();
    chunk(&mut body, b"VP8X", &[0x12, 0, 0, 0, 1, 0, 0, 1, 0, 0]);
    chunk(&mut body, b"ANIM", &[0; 6]);
    for (red, delay) in [(true, 70u8), (false, 130)] {
        let mut still = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut still)
            .encode(pixels(red).as_raw(), 2, 2, image::ExtendedColorType::Rgba8)
            .unwrap();
        let mut frame = vec![0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, delay, 0, 0, 2];
        frame.extend_from_slice(&still[12..]);
        chunk(&mut body, b"ANMF", &frame);
    }
    let mut output = b"RIFF".to_vec();
    output.extend_from_slice(&(body.len() as u32).to_le_bytes());
    output.extend_from_slice(&body);
    output
}

/// Valid first frame, corrupt second-frame LZW code size. Metadata admission
/// validates only the first frame, so this is admitted there but rejected here.
pub(in crate::gui) fn gif_with_corrupt_second_frame() -> Vec<u8> {
    let mut bytes = gif();
    let frames = bytes
        .iter()
        .enumerate()
        .filter_map(|(index, &byte)| (byte == 0x2c).then_some(index))
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 2);
    let second = frames[1];
    let packed = bytes[second + 9];
    let palette = if packed & 0x80 != 0 {
        3 * (1usize << ((packed & 7) + 1))
    } else {
        0
    };
    bytes[second + 10 + palette] = 0xff;
    bytes
}
