use anyhow::{Result, ensure};
use std::{fs::File, os::unix::fs::FileExt};

// Lofty replaces everything from the metadata pointer (or declared file size
// for an untagged file) to EOF, even when its reader found no ID3 tag there.
pub(super) fn validate_dsf(file: &File, file_len: u64) -> Result<()> {
    let mut header = [0; 92];
    file.read_exact_at(&mut header, 0)?;
    ensure!(
        &header[28..32] == b"fmt "
            && header[32..40] == 52u64.to_le_bytes()
            && &header[80..84] == b"data",
        "Unsupported DSF chunk layout"
    );
    let size = u64::from_le_bytes(header[12..20].try_into()?);
    let pointer = u64::from_le_bytes(header[20..28].try_into()?);
    let data_size = u64::from_le_bytes(header[84..92].try_into()?);
    let offset = if pointer == 0 { size } else { pointer };
    // DSF chunk sizes include the 12-byte chunk header.
    ensure!(
        size == file_len && pointer < size && offset >= 92 && offset - 80 == data_size,
        "DSF metadata offset does not match the end of the audio data"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{TagEncoding, TagPatch, edit_file, read_tags};
    use rivu_utils::regular_file::RegularFile;
    use std::fs;

    // ID3v2.3 title "Мир" in Windows-1251, marked Latin-1.
    const ID3: &[u8] = b"ID3\x03\0\0\0\0\0\x0eTIT2\0\0\0\x04\0\0\0\xcc\xe8\xf0";

    fn dsf(tag: &[u8]) -> Vec<u8> {
        const END: usize = 92 + 4096;
        let mut bytes = Vec::with_capacity(END + tag.len());
        bytes.extend(b"DSD ");
        bytes.extend(28u64.to_le_bytes());
        bytes.extend(((END + tag.len()) as u64).to_le_bytes());
        let pointer = if tag.is_empty() { 0 } else { END as u64 };
        bytes.extend(pointer.to_le_bytes());
        bytes.extend(b"fmt ");
        bytes.extend(52u64.to_le_bytes());
        for field in [1u32, 0, 1, 1, 2_822_400, 1, 32768, 0, 4096, 0] {
            bytes.extend(field.to_le_bytes());
        }
        bytes.extend(b"data");
        bytes.extend(4108u64.to_le_bytes());
        bytes.resize(END, 0x69);
        bytes.extend(tag);
        bytes
    }

    #[test]
    fn dsf_title_edits_preserve_audio() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.dsf");
        let original = dsf(&[]);
        fs::write(&path, &original).unwrap();
        for title in ["First", "Second", ""] {
            let patch = TagPatch {
                title: Some(title.into()),
                ..Default::default()
            };
            let report = edit_file(&path, &patch).unwrap();
            assert_eq!(
                report.tags.title.as_deref(),
                (!title.is_empty()).then_some(title)
            );
            let edited = fs::read(&path).unwrap();
            assert_eq!(&edited[28..original.len()], &original[28..]);
        }
    }

    #[test]
    fn dsf_edit_refuses_offsets_inside_audio() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.dsf");
        let patch = TagPatch {
            title: Some("New".into()),
            ..Default::default()
        };
        for field in [12, 20] {
            let mut bytes = dsf(&[]);
            let offset = bytes.len() - ID3.len();
            bytes[offset..].copy_from_slice(ID3);
            bytes[field..field + 8].copy_from_slice(&(offset as u64).to_le_bytes());
            fs::write(&path, &bytes).unwrap();
            assert!(edit_file(&path, &patch).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn encoding_override_recovers_dsf_and_dff_titles() {
        let mut dff = b"FRM8".to_vec();
        dff.extend((4 + 12 + 2 + 12 + ID3.len() as u64).to_be_bytes());
        dff.extend(b"DSD DSD ");
        dff.extend(2u64.to_be_bytes());
        dff.extend(b"\x69\x69ID3 ");
        dff.extend((ID3.len() as u64).to_be_bytes());
        dff.extend(ID3);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track");
        for bytes in [dsf(ID3), dff] {
            fs::write(&path, bytes).unwrap();
            let file = RegularFile::open(&path).unwrap();
            let tags = read_tags(&file, TagEncoding::Windows1251).unwrap().unwrap();
            assert_eq!(tags.title.as_deref(), Some("Мир"));
            assert!(read_tags(&file, TagEncoding::Utf8).is_err());
        }
    }
}
