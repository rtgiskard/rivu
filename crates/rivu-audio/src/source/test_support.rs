use super::*;
use std::io::Write;
use symphonia::core::io::Monitor;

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

// Real fixed-block FLAC frames, without an encoder process or binary fixture.
// Each one-second mono block has its own constant value so seek alignment is
// visible. The declared sample count can deliberately underestimate the data.
pub(crate) fn constant_flac_file(reported_samples: u64, blocks: u8) -> tempfile::NamedTempFile {
    use symphonia::core::checksum::{Crc8Ccitt, Crc16Ansi};

    let mut file = tempfile::NamedTempFile::new().unwrap();
    let mut info = [0; 34];
    info[..2].copy_from_slice(&8000_u16.to_be_bytes());
    info[2..4].copy_from_slice(&8000_u16.to_be_bytes());
    info[10..18].copy_from_slice(&((8000_u64 << 44) | (15 << 36) | reported_samples).to_be_bytes());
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

pub(super) fn flac_comments<'a>(comments: impl ExactSizeIterator<Item = &'a str>) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0_u32.to_le_bytes()); // Empty vendor string.
    payload.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for comment in comments {
        payload.extend_from_slice(&(comment.len() as u32).to_le_bytes());
        payload.extend_from_slice(comment.as_bytes());
    }
    payload
}
