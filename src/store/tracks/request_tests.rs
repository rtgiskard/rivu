use super::*;

#[test]
fn sync_tags_updates_six_fields_and_preserves_track_owned_state() -> Result<()> {
    let store = Store::open(Path::new(":memory:"))?;
    store.conn.execute_batch(
        "INSERT INTO tracks(id,path,title,artist,album,release_date,
        track_number,disc_number,favorite,play_count,last_played,decoder_hint,
        cue_sheet,cue_number,cue_start_frame,cue_end_frame)
        VALUES(1,'/music/image.flac','Old title','Old artist','Old album','1999',1,1,1,7,42,2,
            '/music/album.cue',3,75,4500);",
    )?;
    store.enqueue_tracks(&[1, 1])?;
    let queue = store.queue_ids()?;
    store.set_queue_current(Some(queue[1]))?;
    let state = store.queue_projection()?;
    let playlist = store.create_playlist_with_tracks("Retained", &[1, 1])?;
    let before = store.track(1)?.unwrap();
    let tags = rivu_format::tags::TagValues {
        title: String::new(),
        artist: "New artist".into(),
        album: "New album".into(),
        release_date: Some("2026-11-14".into()),
        track_number: Some(17),
        disc_number: Some(2),
        replaygain_track_gain: None,
    };
    let impact = store.sync_track_tags(1, &tags)?;
    assert!(impact.changed && impact.library && impact.queue && impact.albums && impact.history);
    assert!(!impact.member_facts);
    assert_eq!(impact.playlists, Some(vec![playlist]));
    let after = store.track(1)?.unwrap();
    assert_eq!(
        (&*after.title, &*after.artist, &*after.album),
        ("", "New artist", "New album")
    );
    assert_eq!(after.release_date.as_deref(), Some("2026-11-14"));
    assert_eq!((after.track_number, after.disc_number), (Some(17), Some(2)));
    assert_eq!(
        (
            after.id,
            after.favorite,
            after.play_count,
            after.last_played,
            after.decoder_hint
        ),
        (
            before.id,
            before.favorite,
            before.play_count,
            before.last_played,
            before.decoder_hint
        )
    );
    assert_eq!(after.cue, before.cue);
    assert_eq!(after.path, before.path);
    assert_eq!(store.queue_ids()?, queue);
    assert_eq!(store.queue_projection()?, state);
    assert_eq!(store.playlist_track_ids(playlist, 10)?, [1, 1]);
    assert_eq!(store.sync_track_tags(1, &tags)?, TrackEditImpact::default());
    assert!(store.sync_track_tags(999, &tags).is_err());
    let cleared = rivu_format::tags::TagValues {
        release_date: None,
        track_number: None,
        disc_number: None,
        ..tags.clone()
    };
    store.sync_track_tags(1, &cleared)?;
    let cleared_track = store.track(1)?.unwrap();
    assert_eq!(
        (
            cleared_track.release_date.as_deref(),
            cleared_track.track_number,
            cleared_track.disc_number
        ),
        (None, None, None)
    );
    store.conn.execute_batch(
        "CREATE TEMP TRIGGER reject_tag_sync BEFORE UPDATE ON tracks
        BEGIN SELECT RAISE(ABORT,'reject tags'); END;",
    )?;
    assert!(store.sync_track_tags(1, &tags).is_err());
    assert_eq!(store.track(1)?.unwrap(), cleared_track);
    assert_eq!(store.queue_projection()?, state);
    Ok(())
}

#[test]
fn synchronized_numbers_reorder_library_and_album_representatives() -> Result<()> {
    use rivu_protocol::model::{AlbumSort, LibrarySort};
    let store = Store::open(Path::new(":memory:"))?;
    store.conn.execute_batch(
        "INSERT INTO tracks(id,path,title,album,track_number,disc_number)
        VALUES(1,'/music/one.flac','One','Shared',1,1),(2,'/music/two.flac','Two','Shared',2,1);",
    )?;
    store.enqueue_tracks(&[2])?;
    let order = || -> Result<Vec<i64>> {
        Ok(store
            .library_view_page(None, None, None, LibrarySort::Album, 0, 10)?
            .rows
            .into_iter()
            .map(|row| row.id)
            .collect())
    };
    let representative = || -> Result<i64> {
        Ok(store.albums_page(None, AlbumSort::Title, 0, 1)?.rows[0]
            .representative
            .id)
    };
    assert_eq!(order()?, [1, 2]);
    assert_eq!(representative()?, 1);
    let mut tags = rivu_format::tags::TagValues {
        title: "Two".into(),
        album: "Shared".into(),
        track_number: Some(1),
        disc_number: Some(0),
        ..Default::default()
    };
    let impact = store.sync_track_tags(2, &tags)?;
    assert!(impact.changed && impact.library && impact.albums);
    assert!(!impact.queue && !impact.history && !impact.member_facts);
    assert_eq!(impact.playlists, Some(Vec::new()));
    assert_eq!(order()?, [2, 1]);
    assert_eq!(representative()?, 2);
    tags.track_number = None;
    tags.disc_number = None;
    assert!(store.sync_track_tags(2, &tags)?.albums);
    assert_eq!(order()?, [1, 2]);
    assert_eq!(representative()?, 1);
    tags.track_number = Some(u32::MAX);
    tags.disc_number = Some(u32::MAX);
    store.sync_track_tags(2, &tags)?;
    let track = store.track(2)?.unwrap();
    assert_eq!(
        (track.track_number, track.disc_number),
        (Some(u32::MAX), Some(u32::MAX))
    );
    Ok(())
}

#[test]
fn rewritten_source_updates_fingerprints_and_duplicate_groups() -> Result<()> {
    let store = Store::open(Path::new(":memory:"))?;
    store.conn.execute(
        "INSERT INTO tracks(id,path,fingerprint,probe_version,album)
         VALUES(1,'/one.wav',zeroblob(32),?1,'Album'),(2,'/two.wav',zeroblob(32),?1,'Album')",
        [super::super::scan::PROBE_VERSION],
    )?;
    assert_eq!(store.duplicate_groups_page(0, 10)?.total, 1);
    assert!(store.track(1)?.unwrap().fingerprint.is_some());
    assert!(
        store
            .known_source(Path::new("/one.wav"))?
            .unwrap()
            .media
            .is_some()
    );
    let source = rivu_metadata::WrittenSource {
        fingerprint: [1; 32],
        file_size: 123,
        modified_ns: 456,
    };
    assert_eq!(
        store.update_written_source(1, &source)?.0,
        super::super::CatalogChanges {
            changed: true,
            library: true,
            albums: true,
            duplicate_groups: true,
            duplicate_members: true,
            ..Default::default()
        }
    );
    assert_eq!(
        store.track(1)?.unwrap().fingerprint,
        Some(blake3::Hash::from([1; 32]).to_hex().to_string())
    );
    let known = store.known_source(Path::new("/one.wav"))?.unwrap();
    assert!(known.fingerprint.is_some() && known.media.is_none());
    assert_eq!(store.duplicate_groups_page(0, 10)?.total, 0);
    assert!(!store.update_written_source(2, &source)?.0.albums);
    assert_eq!(store.duplicate_groups_page(0, 10)?.total, 1);
    assert!(store.update_written_source(999, &source).is_err());
    Ok(())
}

#[test]
fn written_source_no_op_preserves_probe_and_cache() -> Result<()> {
    let store = Store::open(Path::new(":memory:"))?;
    store.conn.execute_batch(
        "INSERT INTO tracks(id,path,fingerprint,file_size,modified_ns,probe_version)
         VALUES(1,'/one.wav',zeroblob(32),123,456,2);",
    )?;
    store.track(1)?;
    let mut source = rivu_metadata::WrittenSource {
        fingerprint: [0; 32],
        file_size: 123,
        modified_ns: 456,
    };
    assert_eq!(store.update_written_source(1, &source)?, Default::default());
    assert!(store.track_cache.borrow().entries.contains_key(&1));
    assert_eq!(
        store
            .conn
            .query_row("SELECT probe_version FROM tracks WHERE id=1", [], |row| row
                .get::<_, i64>(0))?,
        2
    );
    for size_changed in [false, true] {
        if size_changed {
            source.file_size += 1;
        } else {
            source.modified_ns += 1;
        }
        assert_eq!(
            store.update_written_source(1, &source)?.0,
            super::super::CatalogChanges {
                changed: true,
                library: size_changed,
                duplicate_members: true,
                ..Default::default()
            }
        );
        assert!(!store.track_cache.borrow().entries.contains_key(&1));
        assert_eq!(
            store.conn.query_row(
                "SELECT file_size,modified_ns FROM tracks WHERE id=1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )?,
            (source.file_size as i64, source.modified_ns),
        );
        assert_eq!(store.update_written_source(1, &source)?, Default::default());
    }
    assert_eq!(
        store
            .conn
            .query_row("SELECT probe_version FROM tracks WHERE id=1", [], |row| row
                .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn no_op_edits_preserve_existing_tracks_but_reject_unknown_ids() -> Result<()> {
    let store = Store::open(Path::new(":memory:"))?;
    store.conn.execute(
        "INSERT INTO tracks(id,path,title,artist,album) VALUES(1,'one','Title','Artist','Album')",
        [],
    )?;
    let original = store.track(1)?.unwrap();
    assert!(!store.edit_track(1, None, None, None, None, None)?.changed);
    assert_eq!(store.track(1)?.unwrap(), original);
    assert!(store.edit_track(999, None, None, None, None, None).is_err());
    assert!(
        store
            .edit_track(999, Some("Title"), None, None, None, None)
            .is_err()
    );
    assert!(
        store
            .edit_track(1, Some(""), Some("Override"), None, None, None)?
            .changed
    );
    let edited = store.track(1)?.unwrap();
    assert_eq!(
        (&*edited.title, &*edited.artist, &*edited.album),
        ("", "Override", "Album")
    );
    assert!(
        !store
            .edit_track(1, Some(""), Some("Override"), None, None, None)?
            .changed
    );
    assert_eq!(store.track(1)?.unwrap(), edited);
    assert!(
        store
            .edit_track(1, None, None, Some("New album"), None, None)?
            .changed
    );
    let edited = store.track(1)?.unwrap();
    assert_eq!(
        (&*edited.title, &*edited.artist, &*edited.album),
        ("", "Override", "New album")
    );
    Ok(())
}

#[test]
fn metadata_effects_distinguish_album_members_representatives_and_unqueued_tracks() -> Result<()> {
    let store = Store::open(Path::new(":memory:"))?;
    store.conn.execute_batch(
        "INSERT INTO tracks(id,path,title,album,track_number) VALUES
         (1,'/album/one.wav','One','Album',1),
         (2,'/album/two.wav','Two','Album',2),
         (3,'/other/three.wav','Three','',NULL);",
    )?;
    store.enqueue_tracks(&[3])?;
    let playlist = store.create_playlist_with_tracks("Members", &[1, 2, 3])?;
    let member = store.edit_track(2, None, None, None, Some(DecoderHint::Native), None)?;
    assert!(member.changed && member.library && !member.queue && !member.albums);
    assert_eq!(member.playlists, Some(Vec::new()));
    let representative = store.edit_track(1, None, None, None, Some(DecoderHint::Native), None)?;
    assert!(representative.library && representative.albums && !representative.queue);
    let display = store.edit_track(2, Some("Retitled"), None, None, None, None)?;
    assert!(display.library && display.albums && !display.queue);
    assert_eq!(display.playlists, Some(vec![playlist]));
    let plain = store.set_favorite(&[3], true)?;
    assert!(plain.changed && plain.queue);
    let album = store.set_favorite(&[2], true)?;
    assert!(album.changed && !album.queue);
    let noop = store.set_favorite(&[2], true)?;
    assert!(!noop.changed && !noop.queue);
    let removal = store.prepare_track_removal(&[2])?;
    let removed = store.remove_prepared_tracks(removal)?;
    assert_eq!(removed.removed, 1);
    assert!(removed.albums && !removed.queue);
    assert_eq!(removed.playlists, [playlist]);
    Ok(())
}

#[test]
fn manual_play_count_preserves_activity_and_checks_sqlite_bounds() -> Result<()> {
    let store = Store::open(Path::new(":memory:"))?;
    store.conn.execute_batch(
        "INSERT INTO tracks(id,path,album,last_played) VALUES (1,'/one.wav','Album',42)",
    )?;
    store.enqueue_tracks(&[1])?;
    let _ = store.track(1)?;
    for count in [7, 0, i64::MAX as u64] {
        let stats = store.set_play_count(1, count)?;
        assert!(stats.changed && stats.queue);
        assert_eq!((stats.play_count, stats.last_played), (count, Some(42)));
        let cached = store.track(1)?.unwrap();
        assert_eq!((cached.play_count, cached.last_played), (count, Some(42)));
        let noop = store.set_play_count(1, count)?;
        assert!(!noop.changed && !noop.queue);
    }
    assert!(store.set_play_count(1, i64::MAX as u64 + 1).is_err());
    assert!(store.set_play_count(999, 0).is_err());
    store.conn.execute_batch("CREATE TEMP TRIGGER reject_count BEFORE UPDATE OF play_count ON tracks BEGIN SELECT RAISE(ABORT,'count rejected'); END")?;
    assert!(store.set_play_count(1, 2).is_err());
    assert_eq!(store.track(1)?.unwrap().play_count, i64::MAX as u64);
    Ok(())
}

#[test]
fn statistics_return_committed_changes_and_queue_effects() -> Result<()> {
    let store = Store::open(Path::new(":memory:"))?;
    store.conn.execute_batch(
        "INSERT INTO tracks(id,path,album,track_number) VALUES
         (1,'/album/one.wav','Album',1),(2,'/album/two.wav','Album',2),
         (3,'/plain/three.wav','',NULL);",
    )?;
    store.enqueue_tracks(&[3])?;
    let first = store.mark_played(1, 42)?.unwrap();
    assert!(first.changed && !first.queue);
    let noop = store.mark_played(1, 42)?.unwrap();
    assert!(!noop.changed && !noop.queue);
    let member = store.mark_played(2, 42)?.unwrap();
    assert!(member.changed && !member.queue);
    let album_count = store.increment_play_count(2)?;
    assert!(album_count.changed && !album_count.queue);
    let queue_count = store.increment_play_count(3)?;
    assert!(queue_count.changed && queue_count.queue);
    let before = store.track(3)?.unwrap();
    store.conn.execute_batch("CREATE TEMP TRIGGER reject_statistics AFTER UPDATE OF play_count,last_played ON tracks BEGIN SELECT RAISE(ABORT,'reject statistics'); END;")?;
    assert!(store.increment_play_count(3).is_err());
    assert!(store.mark_played(3, 99).is_err());
    assert_eq!(store.track(3)?.unwrap(), before);
    let stored: (i64, Option<i64>) = store.conn.query_row(
        "SELECT play_count,last_played FROM tracks WHERE id=3",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(stored, (1, None));
    Ok(())
}

#[test]
fn invalid_track_requests_have_no_effect_and_duplicate_ids_are_accepted() -> Result<()> {
    let store = Store::open(Path::new(":memory:"))?;
    store
        .conn
        .execute_batch("INSERT INTO tracks(id,path) VALUES (1,'one'),(2,'two');")?;
    for ids in [&[1, -1, 1][..], &[2, i64::MAX][..]] {
        assert!(store.set_favorite(ids, true).is_err());
        assert!(store.remove_tracks(ids).is_err());
        assert!(store.source_parameters(&[], ids, None).is_err());
    }
    assert_eq!(store.track_count()?, 2);
    let favorites: i64 =
        store
            .conn
            .query_row("SELECT COUNT(*) FROM tracks WHERE favorite=1", [], |row| {
                row.get(0)
            })?;
    assert_eq!(favorites, 0);
    assert!(store.set_favorite(&[2, 1, 2], true)?.changed);
    assert!(!store.set_favorite(&[2, 1, 2], true)?.changed);
    assert!(!store.set_favorite(&[], false)?.changed);
    assert_eq!(store.library_stats()?.total, 2);
    Ok(())
}

#[test]
fn directory_pages_distinguish_filesystem_root_from_empty_prefix() -> Result<()> {
    use rivu_protocol::model::DirectoryRow;
    let store = Store::open(Path::new(":memory:"))?;
    let empty = store.directory_page(Path::new(""), None, None, None, 0, 10)?;
    assert_eq!(empty.total, 0);
    assert!(empty.rows.is_empty());
    store.conn.execute_batch(
        "INSERT INTO tracks(id,path) VALUES
         (1,'/music/one.wav'),(2,'/z.wav'),(3,'relative/one.wav'),
         (4,'standalone.wav'),(5,'relative0/outside.wav');",
    )?;
    let all = store.directory_page(Path::new(""), None, None, None, 0, 10)?;
    assert_eq!(all.total, 4);
    assert_eq!(
        &all.rows[..3],
        &[
            DirectoryRow::Directory { path: "/".into() },
            DirectoryRow::Directory {
                path: "relative".into(),
            },
            DirectoryRow::Directory {
                path: "relative0".into(),
            },
        ]
    );
    assert!(matches!(&all.rows[3], DirectoryRow::Track(row) if row.id == 4));
    let root = store.directory_page(Path::new("/"), None, None, None, 0, 10)?;
    assert_eq!(root.total, 2);
    assert_eq!(
        root.rows[0],
        DirectoryRow::Directory {
            path: "/music".into(),
        }
    );
    assert!(matches!(&root.rows[1], DirectoryRow::Track(row) if row.id == 2));
    for (path, total) in [("", 4), ("/", 2)] {
        for (offset, limit) in [(0, 0), (total, 10)] {
            let page = store.directory_page(Path::new(path), None, None, None, offset, limit)?;
            assert_eq!(page.total, total);
            assert!(page.rows.is_empty());
        }
    }
    Ok(())
}

#[test]
fn indexed_directory_ranges_preserve_literal_unicode_and_case_boundaries() -> Result<()> {
    use rivu_protocol::model::{DirectoryRow, LibrarySort};
    let store = Store::open(Path::new(":memory:"))?;
    for root in ["/m%_usic", "/音楽🎵", "/a\\b", "/Upper"] {
        let included: i64 = store.conn.query_row(
            "INSERT INTO tracks(path) VALUES(?1) RETURNING id",
            [format!("{root}/one.wav")],
            |row| row.get(0),
        )?;
        for path in [
            format!("{root}0/outside.wav"),
            format!("{root}al/outside.wav"),
        ] {
            store
                .conn
                .execute("INSERT INTO tracks(path) VALUES(?1)", [path])?;
        }
        let path = Path::new(root);
        assert_eq!(
            store.library_root_counts(&[path.to_path_buf()])?[0].total,
            1
        );
        let page = store.library_root_page(path, None, None, None, LibrarySort::Id, 0, 10)?;
        assert_eq!(page.total, 1);
        assert_eq!(
            page.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [included]
        );
        let tree = store.directory_page(path, None, None, None, 0, 10)?;
        assert_eq!(tree.total, 1);
        assert!(matches!(&tree.rows[..], [DirectoryRow::Track(row)] if row.id == included));
        let queue_before = store.queue_projection()?.total;
        store.enqueue_sources(
            &[path.to_path_buf(), path.to_path_buf()],
            &[included, included],
            None,
        )?;
        let queued = store.queue_page(None, queue_before, 10)?;
        assert_eq!(
            queued
                .rows
                .iter()
                .map(|row| row.track.id)
                .collect::<Vec<_>>(),
            [included]
        );
        let playlist = store.create_playlist(root)?;
        store.add_playlist_sources(playlist, &[path.to_path_buf()], &[included], None)?;
        assert_eq!(store.playlist_track_ids(playlist, 10)?, [included]);
    }
    store.conn.execute(
        "INSERT INTO tracks(path) VALUES('/upper/not-capitalized.wav')",
        [],
    )?;
    assert_eq!(
        store.library_root_counts(&[PathBuf::from("/Upper")])?[0].total,
        1
    );
    let playlist = store.create_playlist("All")?;
    store.add_playlist_sources(playlist, &[PathBuf::new(), "/Upper".into()], &[1, 1], None)?;
    assert_eq!(
        store.playlist_track_ids(playlist, 100)?,
        (1..=13).collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn root_aliases_preserve_input_paths_overlap_and_all_track_kinds() -> Result<()> {
    let store = Store::open(Path::new(":memory:"))?;
    let roots = [
        "/music",
        "/music/",
        "/music/disc/..",
        "/music/./disc",
        "/music/disc",
        "/musical",
        "/empty",
        "",
        "/",
    ]
    .map(PathBuf::from);
    let empty = store.library_root_counts(&roots)?;
    assert!(empty.iter().all(|count| count.total == 0));
    assert_eq!(
        empty.iter().map(|count| &count.path).collect::<Vec<_>>(),
        roots.iter().collect::<Vec<_>>()
    );
    store.conn.execute_batch(
        "INSERT INTO tracks(id,path,missing,cue_sheet,cue_number) VALUES
            (1,'/music/one.wav',0,NULL,NULL),
            (2,'/music/disc/image.wav',1,'/music/disc/image.cue',1),
            (3,'/music/disc/image.wav',0,'/music/disc/image.cue',2),
            (4,'/musical/other.wav',0,NULL,NULL);",
    )?;
    let counts = store.library_root_counts(&roots)?;
    assert_eq!(
        counts.iter().map(|count| count.total).collect::<Vec<_>>(),
        vec![3, 3, 3, 2, 2, 1, 0, 4, 4]
    );
    assert_eq!(
        counts.iter().map(|count| &count.path).collect::<Vec<_>>(),
        roots.iter().collect::<Vec<_>>()
    );
    assert!(store.library_root_counts(&[])?.is_empty());
    assert!(
        store
            .library_root_counts(&vec![
                PathBuf::from("/music");
                rivu_protocol::model::MAX_QUERY_ROWS + 1
            ])
            .is_err()
    );
    Ok(())
}

#[test]
fn library_root_stats_share_whole_and_cue_source_size_and_retain_missing_sizes() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .conn
        .execute_batch(
            "INSERT INTO tracks(path,file_size,missing,cue_sheet,cue_number) VALUES
             ('/music/image.flac',1024,0,NULL,NULL),
             ('/music/image.flac',2048,1,'/sheets/album.cue',1),
             ('/music/image.flac',2048,1,'/sheets/album.cue',2);",
        )
        .unwrap();
    let stats = store.library_root_stats(&["/music".into()]).unwrap();
    assert_eq!((stats[0].total, stats[0].file_size), (3, 2048));
}

#[test]
fn library_root_stats_count_cue_tracks_and_unique_source_path_bytes() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    // Entirely catalog-backed: none of these paths need to exist.
    for (path, size, missing) in [
        ("/music/copy-a.flac", 1024, false),
        ("/music/deep/copy-b.flac", 1024, false),
        ("/music/missing.flac", 2048, true),
        ("/music2/outside.flac", 8192, false),
        ("/音楽/夏.flac", 4096, false),
    ] {
        store
            .conn
            .execute(
                "INSERT INTO tracks(path,file_size,missing,fingerprint) VALUES(?1,?2,?3,zeroblob(32))",
                params![path, size, missing],
            )
            .unwrap();
    }
    for (number, sheet) in [
        (1, "/sheets/album.cue"),
        (2, "/sheets/album.cue"),
        (1, "/other/album.cue"),
    ] {
        store
            .conn
            .execute(
                "INSERT INTO tracks(path,file_size,cue_sheet,cue_number,cue_start_frame)
                 VALUES('/music/deep/album.flac',3072,?1,?2,?3)",
                params![sheet, number, number * 75],
            )
            .unwrap();
    }
    let roots = [
        "/music",
        "/music/deep",
        "/music/./deep/..",
        "/music2",
        "/音楽",
        "/empty",
        "/music",
        "/",
        "",
    ]
    .map(PathBuf::from);
    let stats = store.library_root_stats(&roots).unwrap();
    assert_eq!(
        stats.iter().map(|stats| &stats.path).collect::<Vec<_>>(),
        roots.iter().collect::<Vec<_>>()
    );
    assert_eq!(
        stats
            .iter()
            .map(|stats| (stats.total, stats.file_size))
            .collect::<Vec<_>>(),
        [
            (6, 7168),
            (4, 4096),
            (6, 7168),
            (1, 8192),
            (1, 4096),
            (0, 0),
            (6, 7168),
            (8, 19456),
            (8, 19456),
        ]
    );
    assert!(store.library_root_stats(&[]).unwrap().is_empty());
    assert!(
        store
            .library_root_stats(&vec![
                PathBuf::from("/music");
                rivu_protocol::model::MAX_QUERY_ROWS + 1
            ])
            .is_err()
    );
}
