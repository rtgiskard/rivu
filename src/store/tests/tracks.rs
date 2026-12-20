use super::*;
use crate::store::tracks::TrackEditImpact;

#[test]
fn replaygain_database_edit_validates_values_clears_and_preserves_other_metadata() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store.conn.execute_batch("INSERT INTO tracks(id,path,title,album,play_count,favorite) VALUES(1,'one','Title','Album',7,1)").unwrap();
    let original = store.track(1).unwrap().unwrap();
    let impact = store.set_replaygain(1, Some(-9.5)).unwrap();
    assert!(impact.changed && impact.library && impact.albums);
    assert!(!impact.counts && !impact.queue && !impact.history && !impact.member_facts);
    let mut expected = original.clone();
    expected.replaygain_track_gain = Some(-9.5);
    assert_eq!(store.track(1).unwrap().unwrap(), expected);
    assert!(!store.set_replaygain(1, Some(-9.5)).unwrap().changed);
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(store.set_replaygain(1, Some(invalid)).is_err());
    }
    assert!(store.set_replaygain(1, Some(3.0)).unwrap().changed);
    assert_eq!(
        store.track(1).unwrap().unwrap().replaygain_track_gain,
        Some(3.0)
    );
    assert!(store.set_replaygain(1, None).unwrap().changed);
    assert_eq!(store.track(1).unwrap().unwrap(), original);
    assert!(store.set_replaygain(99, None).is_err());
}

#[test]
fn verified_tag_sync_replaces_replaygain_atomically() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .conn
        .execute_batch("INSERT INTO tracks(id,path,title) VALUES(1,'one','Title')")
        .unwrap();
    let tags = rivu_format::tags::TagValues {
        title: "Title".into(),
        replaygain_track_gain: Some(-8.0),
        ..Default::default()
    };
    let impact = store.sync_track_tags(1, &tags).unwrap();
    assert!(impact.changed && impact.library);
    let track = store.track(1).unwrap().unwrap();
    assert_eq!(track.replaygain_track_gain, tags.replaygain_track_gain);
    assert!(!store.sync_track_tags(1, &tags).unwrap().changed);
    store
        .sync_track_tags(
            1,
            &rivu_format::tags::TagValues {
                title: "Title".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let track = store.track(1).unwrap().unwrap();
    assert_eq!(track.replaygain_track_gain, None);
}

#[test]
fn track_edit_history_impact_uses_effective_title_and_persisted_membership() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .conn
        .execute_batch(
            "INSERT INTO tracks(id,path,title) VALUES (1,'one','Title'),(2,'two','Title');
         UPDATE tracks SET last_played=123 WHERE id=1;",
        )
        .unwrap();
    for (title, artist, album, hint) in [
        (Some("Title"), None, None, None),
        (Some("Title"), Some("Artist"), None, None),
        (None, None, Some("Album"), None),
        (None, None, None, Some(DecoderHint::Native)),
    ] {
        assert!(
            !store
                .edit_track(1, title, artist, album, hint, None)
                .unwrap()
                .history
        );
    }
    assert!(
        store
            .edit_track(1, Some("Changed"), None, None, None, None)
            .unwrap()
            .history
    );
    assert!(
        !store
            .edit_track(1, Some("Changed"), None, None, None, None)
            .unwrap()
            .history
    );
    assert!(
        !store
            .edit_track(2, Some("Changed"), None, None, None, None)
            .unwrap()
            .history
    );
}

#[test]
fn both_deletion_selections_report_only_real_history_membership() {
    for missing in [false, true] {
        for played in [false, true] {
            let store = Store::open(Path::new(":memory:")).unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO tracks(id,path,missing,last_played) VALUES(1,'one',1,?1)",
                    [played.then_some(123)],
                )
                .unwrap();
            let impact = if missing {
                store.remove_missing_tracks().unwrap()
            } else {
                store
                    .remove_prepared_tracks(store.prepare_track_removal(&[1]).unwrap())
                    .unwrap()
            };
            assert_eq!(impact.history, played);
            assert_eq!(impact.tracks, Some(vec![1]));
            assert_eq!(impact.removed, 1);
        }
    }
}

#[test]
fn favorite_scope_overflow_still_updates_tracks_and_reports_queue_impact() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let count = rivu_protocol::model::MAX_METADATA_SCOPES as i64 + 1;
    store
        .conn
        .execute(
            "WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id<?1)
         INSERT INTO tracks(id,path) SELECT id,CAST(id AS TEXT) FROM ids",
            [count],
        )
        .unwrap();
    store.enqueue_tracks(&[count]).unwrap();
    let ids = (1..=count).collect::<Vec<_>>();
    let impact = store.set_favorite(&ids, true).unwrap();
    assert!(impact.changed && impact.queue && impact.tracks.is_none());
    assert!(store.track(count).unwrap().unwrap().favorite);
    let unchanged = store.set_favorite(&ids, true).unwrap();
    assert!(!unchanged.changed && !unchanged.queue);
    assert_eq!(unchanged.tracks, Some(Vec::new()));
    assert_eq!(unchanged.playlists, Some(Vec::new()));
    assert!(store.set_favorite(&[count, count + 1], true).is_err());
}

#[test]
fn deletion_metadata_track_scopes_are_bounded_without_losing_deletions() {
    let bound = rivu_protocol::model::MAX_METADATA_SCOPES;
    for missing in [false, true] {
        for count in [bound, bound + 1] {
            let store = Store::open(Path::new(":memory:")).unwrap();
            store.conn.execute(
                "WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id<?1)
                 INSERT INTO tracks(id,path,missing) SELECT id,CAST(id AS TEXT),1 FROM ids",
                [count as i64],
            ).unwrap();
            let ids = (1..=count as i64).collect::<Vec<_>>();
            let impact = if missing {
                store.remove_missing_tracks().unwrap()
            } else {
                store
                    .remove_prepared_tracks(store.prepare_track_removal(&ids).unwrap())
                    .unwrap()
            };
            assert_eq!(impact.removed, count);
            if count == bound {
                assert_eq!(impact.tracks, Some(ids));
            } else {
                assert!(impact.tracks.is_none());
            }
            assert_eq!(store.track_count().unwrap(), 0);
        }
    }
}

#[test]
fn playback_precision_upgrade_is_source_conditional_and_idempotent() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("precision.db");
    let store = Store::open(&database).unwrap();
    let mut record = rec("/music/source.flac", "source", "Source", 10.0);
    record.media.bitrate_bps = Some(128_000);
    store.apply_scan(&scan(vec![record.clone()])).unwrap();
    let track = all_tracks(&store).remove(0);
    store.enqueue_tracks(&[track.id]).unwrap();
    let source = store.playback_source(&track).unwrap().unwrap();
    assert!(!store.upgrade_bitrate(&source, 192_000, false).unwrap());
    assert!(!store.upgrade_bitrate(&source, 0, true).unwrap());
    let before = store.queue_projection().unwrap();
    // Precision itself is content, even when the numerical value is unchanged.
    assert!(store.upgrade_bitrate(&source, 128_000, true).unwrap());
    let exact = store.track(track.id).unwrap().unwrap();
    assert!(exact.bitrate_exact);
    assert!(
        store.queue_page(None, 0, 10).unwrap().rows[0]
            .track
            .bitrate_exact
    );
    assert!(
        store
            .library_view_page(
                None,
                None,
                None,
                rivu_protocol::model::LibrarySort::Id,
                0,
                10
            )
            .unwrap()
            .rows[0]
            .bitrate_exact
    );
    assert!(
        store
            .known_source(&record.path)
            .unwrap()
            .unwrap()
            .media
            .unwrap()
            .bitrate_exact
    );
    let revision = store.queue_projection().unwrap();
    assert_eq!(revision, before);
    assert!(!store.upgrade_bitrate(&source, 256_000, true).unwrap());
    assert!(!store.upgrade_bitrate(&source, 256_000, false).unwrap());
    assert_eq!(store.queue_projection().unwrap(), revision);
    assert!(store.playback_source(&exact).unwrap().is_none());

    // Ordinary and forced probes can both arrive after the playback result.
    for bitrate in [Some(96_000), None] {
        record.media.bitrate_bps = bitrate;
        assert!(
            !store
                .apply_scan(&scan(vec![record.clone()]))
                .unwrap()
                .changed
        );
        assert_eq!(store.track(track.id).unwrap().unwrap(), exact);
        assert_eq!(store.queue_projection().unwrap(), revision);
    }
    drop(store);
    let store = Store::open(&database).unwrap();
    assert!(store.track(track.id).unwrap().unwrap().bitrate_exact);
    record.fingerprint = Some(blake3::hash(b"replacement"));
    record.modified_ns += 1;
    record.media.bitrate_bps = Some(64_000);
    assert!(
        store
            .apply_scan(&scan(vec![record.clone()]))
            .unwrap()
            .changed
    );
    let replacement = store.track(track.id).unwrap().unwrap();
    assert_eq!(replacement.bitrate_bps, Some(64_000));
    assert!(!replacement.bitrate_exact);
    assert!(!store.upgrade_bitrate(&source, 128_000, true).unwrap());
    record.media.bitrate_exact = true;
    assert!(store.apply_scan(&scan(vec![record])).unwrap().changed);
    assert!(store.track(track.id).unwrap().unwrap().bitrate_exact);
}

#[test]
fn playback_precision_fill_and_cue_guard_preserve_source_identity() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let mut record = rec("/music/source.flac", "source", "Source", 10.0);
    record.fingerprint = None;
    store.apply_scan(&scan(vec![record.clone()])).unwrap();
    let track = all_tracks(&store).remove(0);
    let source = store.playback_source(&track).unwrap().unwrap();
    assert!(store.upgrade_bitrate(&source, 128_000, false).unwrap());
    assert!(!store.upgrade_bitrate(&source, 192_000, false).unwrap());
    assert!(store.upgrade_bitrate(&source, 192_000, true).unwrap());
    assert!(
        !store
            .apply_scan(&scan(vec![record.clone()]))
            .unwrap()
            .changed
    );
    record.modified_ns += 1;
    store.apply_scan(&scan(vec![record])).unwrap();
    assert_eq!(store.track(track.id).unwrap().unwrap().bitrate_bps, None);
    assert!(!store.upgrade_bitrate(&source, 192_000, true).unwrap());

    let mut cue = segment("/music/album.cue", 1, 0, Some(750));
    cue.source = std::sync::Arc::new(rec("/music/cue.flac", "cue", "Cue", 10.0));
    cue.duration = Some(10.0);
    store
        .apply_scan(&ScanResult {
            segments: vec![cue.clone()],
            ..scan(Vec::new())
        })
        .unwrap();
    let id = store
        .track_id_for_identity(crate::store::TrackIdentity::Cue(
            Path::new("/music/album.cue"),
            1,
        ))
        .unwrap()
        .unwrap();
    let source = store
        .playback_source(&store.track(id).unwrap().unwrap())
        .unwrap()
        .unwrap();
    assert!(store.upgrade_bitrate(&source, 128_000, true).unwrap());
    let mut changed = segment("/music/album.cue", 1, 0, Some(700));
    changed.source = cue.source;
    changed.duration = cue.duration;
    store
        .apply_scan(&ScanResult {
            segments: vec![changed],
            ..scan(Vec::new())
        })
        .unwrap();
    assert!(!store.track(id).unwrap().unwrap().bitrate_exact);
    assert!(!store.upgrade_bitrate(&source, 192_000, true).unwrap());
}

#[test]
fn decoder_hint_persists_without_overwriting_track_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("decoder-hint.db");
    let store = Store::open(&path).unwrap();
    store
        .apply_scan(&scan(vec![
            rec("/music/native.wav", "native", "Native", 10.),
            rec("/music/ffmpeg.wav", "ffmpeg", "FFmpeg", 20.),
        ]))
        .unwrap();
    let mut expected = all_tracks(&store);
    assert!(
        expected
            .iter()
            .all(|track| track.decoder_hint == DecoderHint::Auto)
    );
    let native = expected[0].id;
    let ffmpeg = expected[1].id;
    store.set_favorite(&[native], true).unwrap();
    store
        .edit_track(native, Some("Custom"), None, None, None, None)
        .unwrap();
    store.mark_played(native, 42).unwrap();
    store.increment_play_count(native).unwrap();
    expected[0] = store.track(native).unwrap().unwrap(); // populate the cache
    store.enqueue_tracks(&[native, native, ffmpeg]).unwrap();
    let queue_before_hint = store.queue_projection().unwrap();
    let page_before_hint = store.queue_page(None, 0, 10).unwrap();
    store
        .edit_track(native, None, None, None, Some(DecoderHint::Native), None)
        .unwrap();
    store
        .edit_track(ffmpeg, None, None, None, Some(DecoderHint::Ffmpeg), None)
        .unwrap();
    expected[0].decoder_hint = DecoderHint::Native;
    expected[1].decoder_hint = DecoderHint::Ffmpeg;
    assert_eq!(store.queue_projection().unwrap(), queue_before_hint);
    assert_eq!(store.queue_page(None, 0, 10).unwrap(), page_before_hint);
    assert!(
        !store
            .edit_track(native, None, None, None, Some(DecoderHint::Native), None)
            .unwrap()
            .changed
    );
    assert_eq!(store.track(native).unwrap().unwrap(), expected[0]);
    assert!(
        store
            .edit_track(
                999,
                Some("Missing"),
                None,
                None,
                Some(DecoderHint::Native),
                None
            )
            .is_err()
    );
    assert_eq!(all_tracks(&store), expected);
    assert!(
        store
            .conn
            .execute("UPDATE tracks SET decoder_hint=3 WHERE id=?1", [native])
            .is_err()
    );
    assert!(
        store
            .conn
            .execute("UPDATE tracks SET decoder_hint=NULL WHERE id=?1", [native])
            .is_err()
    );
    drop(store);
    let reopened = Store::open(&path).unwrap();
    assert_eq!(all_tracks(&reopened), expected);
    reopened
        .edit_track(native, None, None, None, Some(DecoderHint::Auto), None)
        .unwrap();
    assert_eq!(
        reopened.track(native).unwrap().unwrap().decoder_hint,
        DecoderHint::Auto
    );
}

#[test]
fn metadata_patch_omitting_hint_preserves_concurrent_preference() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("metadata-patch.db");
    let store = Store::open(&path).unwrap();
    store
        .apply_scan(&scan(vec![rec("/music/a.wav", "a", "Raw", 10.)]))
        .unwrap();
    let baseline = all_tracks(&store)[0].clone();
    let concurrent = Store::open(&path).unwrap();
    concurrent
        .edit_track(
            baseline.id,
            None,
            None,
            None,
            Some(DecoderHint::Ffmpeg),
            None,
        )
        .unwrap();
    store
        .edit_track(baseline.id, Some("Edited"), None, None, None, None)
        .unwrap();
    let saved = store.track(baseline.id).unwrap().unwrap();
    assert_eq!(saved.title, "Edited");
    assert_eq!(saved.decoder_hint, DecoderHint::Ffmpeg);
    assert_eq!(saved.artist, baseline.artist);
    assert_eq!(saved.album, baseline.album);
}

#[test]
fn combined_metadata_patch_commits_or_fails_as_one_update() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .apply_scan(&scan(vec![rec("/music/a.wav", "a", "Raw", 10.)]))
        .unwrap();
    let id = all_tracks(&store)[0].id;
    store.set_favorite(&[id], true).unwrap();
    store.mark_played(id, 42).unwrap();
    store.increment_play_count(id).unwrap();
    let before = store.track(id).unwrap().unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER reject_decoder_hint BEFORE UPDATE OF decoder_hint ON tracks
         WHEN NEW.decoder_hint=2 BEGIN SELECT RAISE(ABORT,'rejected hint'); END;",
        )
        .unwrap();
    assert!(
        store
            .edit_track(
                id,
                Some("Edited"),
                Some("Artist"),
                Some("Album"),
                Some(DecoderHint::Ffmpeg),
                None
            )
            .is_err()
    );
    assert_eq!(store.track(id).unwrap().unwrap(), before);
    store
        .conn
        .execute_batch("DROP TRIGGER reject_decoder_hint")
        .unwrap();
    store
        .edit_track(
            id,
            Some("Edited"),
            Some("Artist"),
            Some("Album"),
            Some(DecoderHint::Ffmpeg),
            None,
        )
        .unwrap();
    let mut expected = before;
    expected.title = "Edited".into();
    expected.artist = "Artist".into();
    expected.album = "Album".into();
    expected.decoder_hint = DecoderHint::Ffmpeg;
    assert_eq!(store.track(id).unwrap().unwrap(), expected);
    assert!(
        store
            .edit_track(
                id + 1,
                Some("Missing"),
                Some("Artist"),
                Some("Album"),
                Some(DecoderHint::Native),
                None
            )
            .is_err()
    );
    assert_eq!(all_tracks(&store), vec![expected]);
}

#[test]
fn recent_tracks_merge_replays_without_losing_counts() {
    let (directory, s) = db();
    let p = directory.path().join("library.db");
    s.apply_scan(&scan(vec![
        rec("/music/a.mp3", "a", "A", 600.),
        rec("/music/b.mp3", "b", "B", 100.),
    ]))
    .unwrap();
    let tracks = all_tracks(&s);
    let (a, b) = (tracks[0].id, tracks[1].id);
    s.mark_played(a, 10).unwrap();
    s.increment_play_count(a).unwrap();
    s.mark_played(b, 20).unwrap();
    s.mark_played(a, 30).unwrap();
    s.increment_play_count(a).unwrap();
    drop(s);
    let s = Store::open(&p).unwrap();
    assert_eq!(all_tracks(&s)[0].play_count, 2);
    assert_eq!(all_tracks(&s)[1].play_count, 0);
    assert_eq!(
        s.history(10)
            .unwrap()
            .iter()
            .map(|entry| (entry.track_id, entry.played_at))
            .collect::<Vec<_>>(),
        vec![(a, 30), (b, 20)]
    );
    s.remove_tracks(&[a]).unwrap();
    assert_eq!(
        s.history(10)
            .unwrap()
            .iter()
            .map(|entry| entry.track_id)
            .collect::<Vec<_>>(),
        vec![b]
    );
}

#[test]
fn rescans_replace_edited_and_unedited_metadata() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let mut record = rec("/music/a.mp3", "same", "Raw title", 100.);
    record.media.artist = "Raw artist".into();
    record.media.album = "Raw album".into();
    store.apply_scan(&scan(vec![record.clone()])).unwrap();
    let id = all_tracks(&store)[0].id;
    // Prime the cache before editing and scanning.
    assert_eq!(store.track(id).unwrap().unwrap().artist, "Raw artist");
    store
        .edit_track(id, Some("Edited title"), None, None, None, None)
        .unwrap();
    let edited = store.track(id).unwrap().unwrap();
    assert_eq!(edited.title, "Edited title");
    assert_eq!(edited.artist, "Raw artist");
    assert_eq!(edited.album, "Raw album");
    record.media.title = "Rescanned title".into();
    record.media.artist = "Rescanned artist".into();
    record.media.album = "Rescanned album".into();
    store.apply_scan(&scan(vec![record.clone()])).unwrap();
    let track = store.track(id).unwrap().unwrap();
    assert_eq!(track.title, "Rescanned title");
    assert_eq!(track.artist, "Rescanned artist");
    assert_eq!(track.album, "Rescanned album");

    // Empty text updates the current value, but does not pin it across scans.
    store
        .edit_track(id, None, Some(""), None, None, None)
        .unwrap();
    let edited = store.track(id).unwrap().unwrap();
    assert_eq!(edited.title, "Rescanned title");
    assert_eq!(edited.artist, "");
    assert_eq!(edited.album, "Rescanned album");
    record.media.artist = "Another artist".into();
    record.media.album = "Another album".into();
    store.apply_scan(&scan(vec![record])).unwrap();
    let track = store.track(id).unwrap().unwrap();
    assert_eq!(track.title, "Rescanned title");
    assert_eq!(track.artist, "Another artist");
    assert_eq!(track.album, "Another album");
}

#[test]
fn metadata_refresh_preserves_favorites_and_unknown_values() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let mut record = rec("/music/tagged.wav", "hash", "A", 10.);
    record.media.bitrate_bps = Some(1_536_000);
    record.media.bits_per_sample = Some(16);
    record.media.track_number = Some(2);
    record.media.disc_number = Some(1);
    record.media.release_date = Some("2024-03".into());
    store.apply_scan(&scan(vec![record.clone()])).unwrap();
    let id = all_tracks(&store)[0].id;
    store.set_favorite(&[id, id], true).unwrap();
    store.mark_played(id, 42).unwrap();
    store.increment_play_count(id).unwrap();
    record.media.track_number = Some(3);
    record.media.bitrate_bps = None;
    record.fingerprint = Some(blake3::hash(b"replacement"));
    store.apply_scan(&scan(vec![record])).unwrap();
    let track = all_tracks(&store).remove(0);
    assert!(track.favorite);
    assert_eq!(
        (track.track_number, track.disc_number, track.bits_per_sample),
        (Some(3), Some(1), Some(16))
    );
    assert_eq!(track.release_date.as_deref(), Some("2024-03"));
    assert_eq!(track.bitrate_bps, None);
    assert_eq!((track.play_count, track.last_played), (1, Some(42)));
    assert!(store.set_favorite(&[id, 999], false).is_err());
    assert!(all_tracks(&store)[0].favorite);
    assert_eq!(
        store.stored_scan_files(&[PathBuf::from("/")]).unwrap()[0]
            .media
            .as_ref()
            .unwrap()
            .track_number,
        Some(3)
    );
}

#[test]
fn release_date_patch_sets_clears_and_omits_without_queue_or_user_state_changes() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    let mut record = rec("/music/a.mp3", "same", "Raw title", 100.);
    record.media.album = "Album".into();
    record.media.release_date = Some("2000".into());
    store.apply_scan(&scan(vec![record.clone()])).unwrap();
    let id = all_tracks(&store)[0].id;
    store.enqueue_tracks(&[id, id]).unwrap();
    store
        .set_queue_current(Some(store.queue_ids().unwrap()[0]))
        .unwrap();
    let queue = store.queue_projection().unwrap();
    let page = store.queue_page(None, 0, 10).unwrap();
    let playlist = store.create_playlist_with_tracks("Dates", &[id]).unwrap();
    assert_eq!(
        store.track(id).unwrap().unwrap().release_date.as_deref(),
        Some("2000")
    );

    for (date, expected) in [("2024-03", Some("2024-03")), ("", None)] {
        let impact = store
            .edit_track(id, None, None, None, None, Some(date))
            .unwrap();
        assert!(impact.changed && impact.library && impact.albums);
        assert!(!impact.queue && !impact.member_facts && !impact.history);
        assert_eq!(impact.playlists, Some(Vec::new()));
        assert_eq!(
            store.track(id).unwrap().unwrap().release_date.as_deref(),
            expected
        );
        assert_eq!(store.queue_projection().unwrap(), queue);
        assert_eq!(store.queue_page(None, 0, 10).unwrap(), page);
        assert_eq!(store.playlist_track_ids(playlist, 10).unwrap(), vec![id]);
        assert_eq!(
            store
                .edit_track(id, None, None, None, None, Some(date))
                .unwrap(),
            TrackEditImpact::default()
        );
        assert_eq!(
            store.edit_track(id, None, None, None, None, None).unwrap(),
            TrackEditImpact::default()
        );
    }
    let persisted: Option<String> = store
        .conn
        .query_row("SELECT release_date FROM tracks WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(persisted, None);
    record.media.release_date = Some("1999".into());
    let impact = store.apply_scan(&scan(vec![record])).unwrap();
    assert!(impact.library && impact.albums && !impact.queue_row_values);
    assert_eq!(
        store.track(id).unwrap().unwrap().release_date.as_deref(),
        Some("1999")
    );
    assert_eq!(store.queue_page(None, 0, 10).unwrap(), page);
}
