use lofty::{
    TextEncoding,
    id3::v2::{Frame, Id3v2Tag},
    tag::{Tag, TagType, items::Timestamp},
};

// Lofty builds generic items into a HashSet of frames. Only break ties for
// repeatable frames from that set; preserve native order for pictures, etc.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum RepeatKey<'a> {
    Name(&'a str),
    Localized([u8; 3], &'a str),
    Date(bool, Timestamp),
}

fn repeat_key<'a>(frame: &'a Frame<'_>, date: Option<Timestamp>) -> Option<RepeatKey<'a>> {
    Some(match frame {
        Frame::UserText(t) => RepeatKey::Name(&t.description),
        Frame::Popularimeter(t) => RepeatKey::Name(&t.email),
        Frame::Comment(t) => RepeatKey::Localized(t.language, &t.description),
        Frame::UnsynchronizedText(t) => RepeatKey::Localized(t.language, &t.description),
        Frame::Timestamp(t) => RepeatKey::Date(Some(t.timestamp) != date, t.timestamp),
        _ => return None,
    })
}

pub(super) fn normalize_id3(tag: Tag) -> Id3v2Tag {
    // Only the winning date field needs its first timestamp kept ahead of duplicates.
    let date = crate::release_date(&tag).and_then(|(rank, value)| {
        let key = crate::DATE_KEYS[rank];
        tag.get_strings(key).nth(1)?;
        Some((key.map_key(TagType::Id3v2)?, value.parse().ok()?))
    });
    let mut frames: Vec<_> = Id3v2Tag::from(tag).into_iter().collect();
    frames.sort_by(|a, b| {
        a.id_str().cmp(b.id_str()).then_with(|| {
            let preferred = date
                .filter(|(id, _)| *id == a.id_str())
                .map(|(_, value)| value);
            repeat_key(a, preferred).cmp(&repeat_key(b, preferred))
        })
    });
    let mut normalized = Id3v2Tag::new();
    for mut frame in frames {
        if frame.id().is_outdated() {
            continue;
        }
        match &mut frame {
            Frame::Text(t) => t.encoding = TextEncoding::UTF8,
            Frame::UserText(t) => t.encoding = TextEncoding::UTF8,
            Frame::Comment(t) => t.encoding = TextEncoding::UTF8,
            Frame::UnsynchronizedText(t) => t.encoding = TextEncoding::UTF8,
            Frame::UserUrl(t) => t.encoding = TextEncoding::UTF8,
            Frame::KeyValue(t) => t.encoding = TextEncoding::UTF8,
            _ => {}
        }
        normalized.insert(frame);
    }
    normalized
}

#[cfg(test)]
mod tests {
    use crate::{TagPatch, edit_file, fixtures::syncsafe};
    use std::{fs, os::unix::fs::MetadataExt};

    #[test]
    fn repeated_id3_frames_keep_values_and_order_across_saves() {
        let fields = [
            (b"COMM", b"\x03engnote\0Comment".as_slice()),
            (b"COMM", b"\x03engsource\0Source"),
            (b"COMM", b"\x03franote\0Commentaire"),
            (b"POPM", b"a@example.org\0\xff\0\0\0\x01"),
            (b"POPM", b"b@example.org\0\x80\0\0\0\x02"),
            (b"TDRC", b"\x032024-03"),
            (b"TDRC", b"\x032020"),
            (b"TXXX", b"\x03REPLAYGAIN_TRACK_GAIN\0-6 dB"),
            (b"TXXX", b"\x03REPLAYGAIN_TRACK_PEAK\0.95"),
            (b"TXXX", b"\x03Z-CUSTOM\0Preserved"),
            (b"USLT", b"\x03engverse\0Lyrics"),
            (b"USLT", b"\x03fraverse\0Paroles"),
        ];
        let mut input = b"ID3\x04\0\0".to_vec();
        input.extend(syncsafe(fields.iter().map(|(_, v)| 10 + v.len()).sum()));
        for (id, payload) in fields {
            input.extend(id);
            input.extend(syncsafe(payload.len()));
            input.extend([0, 0]);
            input.extend(payload);
        }
        let mut audio = [0; 417];
        audio[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        for _ in 0..4 {
            input.extend_from_slice(&audio);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repeated.mp3");
        fs::write(&path, input).unwrap();
        let patch = TagPatch {
            title: Some("Edited".into()),
            ..Default::default()
        };
        let report = edit_file(&path, &patch).unwrap();
        assert!(report.changed());
        assert_eq!(report.tags.release_date.as_deref(), Some("2024-03"));
        let saved = fs::read(&path).unwrap();
        for (_, payload) in fields {
            assert!(saved.windows(payload.len()).any(|bytes| bytes == payload));
        }
        let inode = fs::metadata(&path).unwrap().ino();
        assert!(!edit_file(&path, &patch).unwrap().changed());
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read(&path).unwrap(), saved);
    }
}
