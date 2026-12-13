//! Collection operations shared by the graphical and terminal clients.
use rivu_protocol::model::{AlbumKey, Command, DirectoryRow, Page};
use std::path::PathBuf;

pub enum PlaylistNameAction {
    Create { track_ids: Vec<i64> },
    CreateFromAlbum { key: AlbumKey, revision: u64 },
    Rename { playlist_id: i64 },
    SaveQueue,
}

impl PlaylistNameAction {
    /// Keep the draft intact for a retry if the command fails.
    pub fn command(&self, draft: &str) -> Option<Command> {
        let name = draft.trim();
        if name.is_empty() {
            return None;
        }
        let name = name.to_owned();
        Some(match self {
            Self::Create { track_ids } if track_ids.is_empty() => Command::CreatePlaylist { name },
            Self::Create { track_ids } => Command::CreatePlaylistWithTracks {
                name,
                track_ids: track_ids.clone(),
            },
            Self::CreateFromAlbum { key, revision } => Command::CreatePlaylistFromAlbum {
                key: key.clone(),
                revision: *revision,
                name,
            },
            Self::Rename { playlist_id } => Command::RenamePlaylist {
                playlist_id: *playlist_id,
                name,
            },
            Self::SaveQueue => Command::CreatePlaylistFromQueue { name },
        })
    }
}

/// The optional Other Tracks row follows the configured roots in their display order.
pub fn forest_page(
    roots: &[PathBuf],
    other_tracks: bool,
    offset: usize,
    limit: usize,
) -> Page<DirectoryRow> {
    let end = offset.saturating_add(limit);
    let count = roots.len();
    let rows = roots[offset.min(count)..end.min(count)]
        .iter()
        .cloned()
        .map(|path| DirectoryRow::Directory { path })
        .chain(
            (other_tracks && (offset..end).contains(&count)).then_some(DirectoryRow::OtherTracks),
        )
        .collect();
    Page {
        total: count + usize::from(other_tracks),
        rows,
    }
}
