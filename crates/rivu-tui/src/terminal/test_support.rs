use super::{
    paged::PagedList,
    state::{PlaylistDetail, RecentTracks, TuiState, UiState, View},
    worker::{QueryRequest, QueryResult, ReadKind},
};
use crate::projection::TuiSnapshot;
use ratatui::{Terminal, backend::TestBackend, text::Line, widgets::ListState};
use rivu_presentation::i18n::Localizer;
use rivu_protocol::model::{
    DirectoryRow, LibraryRow, Page, PlaylistEntryRow, PlaylistSummary, QueueRow,
};
use rivu_protocol::response::ViewResponse;
use std::sync::Arc;

pub(super) fn tui_state(state: &TuiSnapshot) -> TuiState {
    TuiState::new(state.clone(), Arc::new(Localizer::for_terminal("en")))
}

#[track_caller]
pub(super) fn recent_tracks(ui: &UiState) -> &RecentTracks {
    let View::Recent(recent) = &ui.view else {
        panic!("expected RecentTracks")
    };
    recent
}

pub(super) fn queue_replace_tui() -> TuiState {
    let mut state = query_snapshot();
    state.queue.total = 2;
    let mut tui = TuiState::new(state, Arc::new(Localizer::for_terminal("en")));
    let mut rows = PagedList::default();
    rows.set_viewport(2);
    rows.insert(
        0,
        2,
        2,
        vec![
            PlaylistSummary {
                id: 1,
                name: "first collection".into(),
                entry_count: 2,
            },
            PlaylistSummary {
                id: 2,
                name: "second collection".into(),
                entry_count: 2,
            },
        ],
    );
    tui.ui.view = View::Playlists(rows);
    tui
}

pub(super) fn terminal_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let mut text = String::new();
    for y in buffer.area.y..buffer.area.bottom() {
        let mut x = buffer.area.x;
        while x < buffer.area.right() {
            let symbol = buffer[(x, y)].symbol();
            text.push_str(symbol);
            x += Line::from(symbol).width().max(1) as u16;
        }
        text.push('\n');
    }
    text
}

pub(super) fn full_track(id: i64) -> rivu_protocol::model::Track {
    rivu_protocol::model::Track {
        id,
        path: "/music/夜航.flac".into(),
        fingerprint: None,
        cue: None,
        title: "夜航 e\u{301}".repeat(12),
        artist: "Artist".repeat(15),
        album: "Album".repeat(15),
        duration: Some(125.0),
        codec: "flac".into(),
        channels: 2,
        sample_rate: 96000,
        bitrate_bps: Some(1200000),
        bitrate_exact: false,
        track_number: Some(3),
        disc_number: Some(1),
        bits_per_sample: Some(24),
        release_date: Some("2026-10".into()),
        replaygain_track_gain: None,
        favorite: true,
        decoder_hint: rivu_format::decoder_hint::DecoderHint::Native,
        missing: true,
        play_count: 0,
        last_played: None,
    }
}

pub(super) fn queue_row(position: usize, id: u64) -> QueueRow {
    QueueRow {
        id,
        position,
        offset: position,
        track: track(7),
    }
}

pub(super) fn load_queue(ui: &mut UiState, state: &TuiSnapshot) {
    drain_visible(ui, state, state.queue.total);
}

fn drain_visible(ui: &mut UiState, state: &TuiSnapshot, total: usize) {
    for _ in 0..16 {
        let Some(request) = ui.query_request(state) else {
            return;
        };
        assert!(ui.apply_query(state, &request, Ok(response(&request, total))));
    }
    panic!("visible requests did not converge");
}

pub(super) fn track(index: usize) -> LibraryRow {
    LibraryRow {
        path: Default::default(),
        id: index as i64,
        title: format!("row-{index}"),
        artist: "artist".into(),
        album: "album".into(),
        duration: None,
        codec: "flac".into(),
        channels: 2,
        sample_rate: 44100,
        bits_per_sample: None,
        cue_number: None,
        bitrate_bps: None,
        bitrate_exact: false,
        favorite: false,
        missing: false,
        play_count: 0,
    }
}

pub(super) fn response(request: &QueryRequest, total: usize) -> QueryResult {
    let indices = request.demand.offset..(request.demand.offset + request.demand.limit).min(total);
    let view = match &request.demand.kind() {
        ReadKind::OtherTracksCount => ViewResponse::OtherTracksCount(total),
        ReadKind::LibrarySelection(track_id) | ReadKind::DirectorySelection { track_id, .. } => {
            ViewResponse::LibraryLocate(rivu_protocol::model::LibraryLocateResult::Located(
                rivu_protocol::model::LibraryLocation {
                    offset: *track_id as usize,
                    total,
                    child: None,
                },
            ))
        }
        ReadKind::Track(_) => panic!("track reads need explicit metadata"),
        ReadKind::PlaylistSummary(playlist_id) => {
            ViewResponse::PlaylistSummary(Some(PlaylistSummary {
                id: *playlist_id,
                name: "collection".into(),
                entry_count: total,
            }))
        }
        ReadKind::Queue => ViewResponse::QueuePage(Page {
            total,
            rows: indices
                .map(|position| queue_row(position, position as u64 + 1000))
                .collect(),
        }),
        ReadKind::QueueSelection(_) => {
            panic!("selection lookups require an explicit position")
        }
        ReadKind::Search(_) | ReadKind::OtherTracks { .. } => ViewResponse::LibraryPage(Page {
            total,
            rows: indices.map(track).collect(),
        }),
        ReadKind::Directory(_) => ViewResponse::DirectoryPage(Page {
            total,
            rows: indices
                .map(|index| DirectoryRow::Track(track(index)))
                .collect(),
        }),
        ReadKind::Playlists => ViewResponse::PlaylistSummaries(Page {
            total,
            rows: indices
                .map(|index| PlaylistSummary {
                    id: index as i64,
                    name: format!("row-{index}"),
                    entry_count: 12,
                })
                .collect(),
        }),
        ReadKind::Playlist(_) => ViewResponse::PlaylistEntries(Page {
            total,
            rows: indices
                .map(|index| PlaylistEntryRow {
                    position: index,
                    offset: index,
                    id: index as i64,
                    track_id: index as i64,
                    title: format!("row-{index}"),
                    artist: "artist".into(),
                    album: "album".into(),
                    duration: None,
                    codec: String::new(),
                    path: Default::default(),
                    channels: 2,
                    sample_rate: 44100,
                    bits_per_sample: None,
                    bitrate_bps: None,
                    bitrate_exact: false,
                    cue_number: None,
                    favorite: false,
                    missing: false,
                })
                .collect(),
        }),
        ReadKind::PlaylistSelection {
            playlist_id,
            entry_id,
        } => ViewResponse::PlaylistEntryLocations(Some(
            rivu_protocol::model::PlaylistEntryLocationBatch {
                playlist_id: *playlist_id,
                total,
                rows: vec![rivu_protocol::model::PlaylistEntryLocationRow {
                    id: *entry_id,
                    track_id: *entry_id,
                    position: *entry_id as usize,
                    offset: *entry_id as usize,
                }],
            },
        )),
    };
    result(request, view)
}

pub(super) fn result(request: &QueryRequest, view: ViewResponse) -> QueryResult {
    QueryResult {
        revisions: request.demand.stamp.revisions(),
        view,
    }
}

pub(super) fn load_visible(ui: &mut UiState, state: &TuiSnapshot) {
    ui.prepare_local_view(state);
    drain_visible(ui, state, 12);
}

pub(super) fn playlist_view(playlist_id: i64) -> View {
    View::PlaylistDetail {
        playlists: (ListState::default(), 1),
        detail: PlaylistDetail {
            playlist_id,
            name: "collection".into(),
            summary_dirty: false,
            failed_summary: None,
            entries: PagedList::default(),
            entry_anchor: None,
            selected_entry_id: None,
        },
    }
}

pub(super) fn query_snapshot() -> TuiSnapshot {
    let mut state = TuiSnapshot::default();
    Arc::make_mut(&mut state.configuration).query_batch_size = 3;
    state.queue.total = 12;
    state.queue.revision = 5;
    state.library.revision = 6;
    state.library.structure_revision = 7;
    state.library.playlist_revision = 8;
    Arc::make_mut(&mut state.library.playlist_entry_revisions).insert(1, 9);
    state
}

pub(super) fn loaded_playlist(state: &TuiSnapshot, id: i64) -> TuiState {
    let mut tui = tui_state(state);
    tui.ui.view = playlist_view(id);
    load_visible(&mut tui.ui, state);
    tui
}

pub(super) fn playlist_title_request() -> (TuiState, TuiSnapshot, QueryRequest) {
    let mut state = query_snapshot();
    let mut tui = loaded_playlist(&state, 1);
    state.library.playlist_revision += 1;
    tui.apply_snapshot(state.clone());
    let title = tui.ui.query_request(&state).unwrap();
    assert_eq!(title.demand.kind(), ReadKind::PlaylistSummary(1));
    (tui, state, title)
}
