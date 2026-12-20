use super::super::test_support::{catalog_database, edit_title, fixture, record_for_known_file};
use super::*;
use rivu_protocol::query_tracking::QueryEpoch;

fn database(directory: &tempfile::TempDir) -> PathBuf {
    directory.path().join("library.db")
}

fn start_worker(directory: &tempfile::TempDir, shared: &Arc<RwLock<CoreState>>) -> ReadQueries {
    ReadQueries::start(database(directory), Arc::clone(shared)).unwrap()
}

fn submit(reads: &ReadQueries, state: &CoreState, query: Query) -> oneshot::Receiver<CoreResponse> {
    let (reply, receiver) = oneshot::channel();
    reads.submit(query, None, state, reply);
    receiver
}

fn wait_for_reader(fence: &ReadFence) -> parking_lot::MutexGuard<'_, GateState> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let gate = fence.state.lock();
        if fence.owner_ready.notify_one() {
            return gate;
        }
        drop(gate);
        assert!(Instant::now() < deadline, "read did not wait for owner");
        thread::yield_now();
    }
}

fn response(receiver: oneshot::Receiver<CoreResponse>) -> QueryResponse {
    let response = futures::executor::block_on(rivu_protocol::transport::timeout(
        Duration::from_secs(5),
        receiver,
    ))
    .unwrap()
    .unwrap();
    let CoreResponse::Query(response) = response else {
        panic!("expected query response")
    };
    response
}

#[test]
fn stale_history_demand_preserves_valid_totals() {
    let (directory, _store) = catalog_database(Some(10.0));
    let shared = Arc::new(RwLock::new(CoreState::default()));
    let path = database(&directory);
    let fence = Arc::new(ReadFence::default());
    let mut reader = None;
    let mut demand = projections::ProjectionDemand {
        track_total: true,
        history: true,
        playlist_total: false,
        revisions: shared.read().query_revisions(),
    };
    demand.revisions.library = demand.revisions.library.wrapping_sub(1);
    let prepared = ReadQueries::recover_pinned(&path, &mut reader, &shared, &fence, demand);
    assert_eq!(prepared.library_total.unwrap().unwrap(), 4);
    assert!(prepared.history.is_none());
}

#[test]
fn shutdown_cancels_queries_and_projection_recovery_with_open_receivers() {
    let (directory, _store) = catalog_database(Some(10.0));
    let shared = Arc::new(RwLock::new(CoreState::default()));
    let reads = start_worker(&directory, &shared);
    let transition = reads.fence.transition();
    let requests = reads.requests.clone();
    let receiver = submit(&reads, &shared.read(), Query::Track { track_id: 1 });
    let (recovered, mut recovery) = oneshot::channel();
    assert!(reads.recover(
        projections::ProjectionDemand {
            track_total: true,
            playlist_total: false,
            history: false,
            revisions: shared.read().query_revisions(),
        },
        recovered,
    ));
    let closing = thread::spawn(move || drop(reads));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !requests.is_closed() && Instant::now() < deadline {
        thread::yield_now();
    }
    transition.finish(false);
    assert!(requests.is_closed());
    assert!(matches!(
        response(receiver).result,
        Err(QueryError::Cancelled)
    ));
    closing.join().unwrap();
    assert!(
        recovery
            .try_recv()
            .unwrap()
            .unwrap()
            .library_total
            .is_none()
    );
}

fn read_request(
    state: &CoreState,
    query: Query,
    ticket: Option<QueryTicket>,
) -> (ReadRequest, oneshot::Receiver<CoreResponse>) {
    let (reply, receiver) = oneshot::channel();
    let request = ReadRequest {
        state: ReadState::capture(state, &query),
        query,
        ticket,
        reply,
    };
    (request, receiver)
}

fn read_connection(store: Store, state: &CoreState) -> ReadConnection {
    ReadConnection {
        store,
        library_revision: state.library.revision,
        duplicate_groups_revision: state.library.duplicate_groups_revision,
        scalar_revisions: scalar_revisions(state.query_revisions()),
        scalar_playlist_revisions: Arc::clone(&state.library.playlist_entry_revisions),
    }
}

// Drive the worker's synchronous path with one reusable connection and fence.
struct TestReader {
    connection: Option<ReadConnection>,
    fence: Arc<ReadFence>,
    shared: Arc<RwLock<CoreState>>,
    path: PathBuf,
}

impl TestReader {
    fn new(directory: &tempfile::TempDir, shared: &Arc<RwLock<CoreState>>) -> Self {
        Self {
            connection: None,
            fence: Arc::default(),
            shared: Arc::clone(shared),
            path: database(directory),
        }
    }

    fn open(&mut self, state: &CoreState) {
        let store = Store::open_reader(&self.path).unwrap();
        self.connection = Some(read_connection(store, state));
    }

    fn store(&self) -> &Store {
        &self.connection.as_ref().unwrap().store
    }

    fn read(&mut self, query: Query) -> QueryResponse {
        let (request, _receiver) = read_request(&self.shared.read(), query, None);
        self.execute(&request)
    }

    fn read_at(&mut self, state: &CoreState, query: Query) -> QueryResponse {
        let (request, _receiver) = read_request(state, query, None);
        self.execute(&request)
    }

    fn execute(&mut self, request: &ReadRequest) -> QueryResponse {
        ReadQueries::execute(
            &self.path,
            &mut self.connection,
            &self.shared,
            &self.fence,
            request,
        )
    }
}

#[test]
fn root_and_other_count_reads_accept_payload_changes_but_reject_changed_membership() {
    use rivu_protocol::model::ConfigMutation;

    let (directory, mut core) = fixture();
    let root = directory.path().to_path_buf();
    core.mutate_config(ConfigMutation::RemoveLibraryRoot(root.clone()))
        .unwrap();
    core.publish();
    let mut reader = TestReader::new(&directory, &core.shared);
    let query = Query::LibraryMatchCounts {
        roots: vec![root.clone()],
        query: Some("Track 1".into()),
        favorite: Some(true),
        missing: None,
        include_other: true,
    };
    let captured = core.shared.read().clone();
    let stats = core.store.increment_play_count(1).unwrap();
    core.update_track_stats(1, stats);
    core.publish();
    let assert_totals = |response: QueryResponse, root, outside| {
        let Ok(ViewResponse::LibraryMatchCounts { roots, other }) = response.result else {
            panic!("expected grouped counts: {:?}", response.result);
        };
        assert_eq!(
            roots.iter().map(|count| count.total).collect::<Vec<_>>(),
            [root]
        );
        assert_eq!(other, Some(outside));
    };
    assert_totals(reader.read_at(&captured, query.clone()), 0, 0);

    core.command(Command::SetFavorite {
        track_ids: vec![1],
        favorite: true,
    })
    .unwrap();
    core.publish();
    let before_roots = core.shared.read().clone();
    let obsolete = reader.read_at(&captured, query.clone());
    assert!(matches!(obsolete.result, Err(QueryError::RevisionChanged)));
    assert_totals(reader.read(query.clone()), 1, 1);

    core.mutate_config(ConfigMutation::AddLibraryRoot(root))
        .unwrap();
    core.publish();
    let obsolete = reader.read_at(&before_roots, query.clone());
    assert!(matches!(obsolete.result, Err(QueryError::RevisionChanged)));
    assert_totals(reader.read(query), 1, 0);
}

#[test]
fn playback_rows_refresh_without_recounting_catalog_membership() {
    use rivu_protocol::model::{AlbumKey, AlbumSort, LibrarySort};

    let (directory, mut core) = fixture();
    core.edit_track(
        1,
        None,
        Some("Needle".into()),
        Some("Album".into()),
        None,
        None,
    )
    .unwrap();
    let mut config = core.preferences.checkpoint();
    config.library_roots.clear();
    core.preferences.accept(config.into_validated().unwrap());
    core.publish();
    let mut reader = TestReader::new(&directory, &core.shared);
    let album_tracks = |limit| Query::AlbumTracks {
        key: AlbumKey {
            directory: directory.path().to_path_buf(),
            title: "Album".into(),
        },
        query: Some("Needle".into()),
        offset: 0,
        limit,
    };
    let queries = [
        Query::LibraryPage {
            query: Some("Needle".into()),
            favorite: None,
            missing: None,
            sort: LibrarySort::Id,
            offset: 0,
            limit: 0,
        },
        Query::LibraryMatchCounts {
            roots: Vec::new(),
            query: Some("Needle".into()),
            favorite: None,
            missing: None,
            include_other: true,
        },
        Query::DirectoryPage {
            path: directory.path().to_path_buf(),
            query: Some("Needle".into()),
            favorite: None,
            missing: None,
            offset: 0,
            limit: 0,
        },
        Query::Albums {
            query: Some("Needle".into()),
            sort: AlbumSort::Title,
            offset: 0,
            limit: 0,
        },
        album_tracks(0),
    ];
    let total = |response: QueryResponse| match response.result.unwrap() {
        ViewResponse::LibraryPage(page) | ViewResponse::AlbumTracks(page) => page.total,
        ViewResponse::DirectoryPage(page) => page.total,
        ViewResponse::Albums(page) => page.total,
        ViewResponse::LibraryMatchCounts {
            other: Some(total), ..
        } => total,
        other => panic!("unexpected count response: {other:?}"),
    };
    for query in &queries {
        assert_eq!(total(reader.read(query.clone())), 1, "{query:?}");
    }
    let reads = reader.store().scalar_count_reads();
    assert!(reads > 0);
    let before = core.state.library.clone();
    for play_count in [false, true] {
        let prior_revision = core.state.library.revision;
        let stats = if play_count {
            core.store.increment_play_count(1).unwrap()
        } else {
            core.store.mark_played(1, 42).unwrap().unwrap()
        };
        core.update_track_stats(1, stats);
        core.publish();
        assert_ne!(core.state.library.revision, prior_revision);
        assert_eq!(core.state.library.album_revision, before.album_revision);
        assert_eq!(core.state.library.count_revision, before.count_revision);
        for query in &queries {
            assert_eq!(total(reader.read(query.clone())), 1);
        }
        assert_eq!(reader.store().scalar_count_reads(), reads);
        let detail = reader.read(Query::Track { track_id: 1 });
        assert!(matches!(detail.result, Ok(ViewResponse::Track(Some(track)))
            if track.last_played == Some(42) && track.play_count == u64::from(play_count)));
        let members = reader.read(album_tracks(1));
        assert!(matches!(members.result, Ok(ViewResponse::AlbumTracks(page))
            if page.rows[0].play_count == u64::from(play_count)));
    }
    core.edit_track(1, None, Some("Changed".into()), None, None, None)
        .unwrap();
    core.publish();
    for query in &queries {
        assert_eq!(total(reader.read(query.clone())), 0);
    }
}

#[test]
fn unchanged_tags_publish_written_source_fingerprint_and_size_to_readers() {
    let (directory, mut core) = fixture();
    core.edit_track(1, None, None, Some("First album".into()), None, None)
        .unwrap();
    core.edit_track(2, None, None, Some("Second album".into()), None, None)
        .unwrap();
    core.publish();
    let mut reader = TestReader::new(&directory, &core.shared);
    let query = Query::Track { track_id: 2 };
    let before = core.shared.read().clone();
    let old = reader.read(query.clone());
    let albums_query = Query::Albums {
        query: None,
        sort: rivu_protocol::model::AlbumSort::Title,
        offset: 0,
        limit: 10,
    };
    let old_albums = reader.read(albums_query.clone());
    let Ok(ViewResponse::Albums(page)) = &old_albums.result else {
        panic!("expected album summaries");
    };
    assert_eq!(page.rows[1].representative.id, 2);
    assert_eq!(page.rows[1].representative.fingerprint, None);
    let Ok(ViewResponse::Track(Some(old_track))) = &old.result else {
        panic!("expected original track");
    };
    let roots = Query::LibraryRootStats {
        roots: vec![directory.path().to_path_buf()],
    };
    let original_stats = reader.read(roots.clone());
    assert!(
        matches!(original_stats.result, Ok(ViewResponse::LibraryRootStats(stats))
        if stats[0].file_size == 4)
    );
    let tags = rivu_format::tags::TagValues {
        title: old_track.title.clone(),
        artist: old_track.artist.clone(),
        album: old_track.album.clone(),
        track_number: old_track.track_number,
        disc_number: old_track.disc_number,
        release_date: old_track.release_date.clone(),
        ..Default::default()
    };
    let source = rivu_metadata::WrittenSource {
        fingerprint: *blake3::hash(b"saved source with identical tags").as_bytes(),
        file_size: 17,
        modified_ns: 2,
    };
    let (changes, ids) = core.store.update_written_source(2, &source).unwrap();
    assert!(changes.library);
    assert!(!changes.counts);
    assert!(!core.store.sync_track_tags(2, &tags).unwrap().changed);
    core.accept_catalog_facts(changes, Some(&ids), None);
    core.publish();
    let stale = reader.read_at(&before, query.clone());
    assert!(matches!(stale.result, Err(QueryError::RevisionChanged)));
    let current = reader.read(query.clone());
    assert_ne!(query.stamp(old.revisions), query.stamp(current.revisions));
    assert!(
        matches!(current.result, Ok(ViewResponse::Track(Some(track)))
        if track.fingerprint.as_deref() == Some(blake3::Hash::from(source.fingerprint).to_hex().as_str())
            && track.title == tags.title && track.artist == tags.artist && track.album == tags.album
            && track.track_number == tags.track_number && track.disc_number == tags.disc_number
            && track.release_date == tags.release_date)
    );
    let stale_albums = reader.read_at(&before, albums_query.clone());
    assert!(matches!(
        stale_albums.result,
        Err(QueryError::RevisionChanged)
    ));
    let current_albums = reader.read(albums_query);
    assert!(
        matches!(current_albums.result, Ok(ViewResponse::Albums(page))
        if page.rows[0].representative.fingerprint.is_none()
            && page.rows[1].representative.id == 2
            && page.rows[1].representative.fingerprint.as_deref()
                == Some(blake3::Hash::from(source.fingerprint).to_hex().as_str()))
    );
    let current_stats = reader.read(roots);
    assert!(
        matches!(current_stats.result, Ok(ViewResponse::LibraryRootStats(stats))
        if stats[0].file_size == 20)
    );
}

#[test]
fn bitrate_commits_refresh_payload_stamps_without_changing_query_shape() {
    let (directory, mut core) = fixture();
    core.publish();
    let mut reader = TestReader::new(&directory, &core.shared);
    let query = Query::Track { track_id: 1 };
    let before = core.shared.read().clone();
    reader.open(&before);
    let old_response = reader.read(query.clone());
    assert!(
        matches!(&old_response.result, Ok(ViewResponse::Track(Some(track))) if track.bitrate_bps.is_none())
    );
    let source = core
        .store
        .playback_source(&core.store.track(1).unwrap().unwrap())
        .unwrap()
        .unwrap();
    for (bps, exact) in [(96_000, false), (192_000, true)] {
        assert!(core.store.upgrade_bitrate(&source, bps, exact).unwrap());
        core.state.library.bitrate_revision = core.state.library.bitrate_revision.wrapping_add(1);
        core.publish();
    }
    let stale = reader.read_at(&before, query.clone());
    assert!(matches!(stale.result, Err(QueryError::RevisionChanged)));
    let scalar = reader.read_at(&before, Query::LibraryStats);
    assert!(matches!(scalar.result, Ok(ViewResponse::LibraryStats(_))));
    // Background readers retain no Track payloads between accepted snapshots.
    let current = reader.read(query.clone());
    assert_ne!(
        query.stamp(old_response.revisions),
        query.stamp(current.revisions)
    );
    assert!(
        matches!(current.result, Ok(ViewResponse::Track(Some(track))) if (track.bitrate_bps, track.bitrate_exact) == (Some(192_000), true))
    );
    let state = core.shared.read();
    assert_eq!(state.library.revision, before.library.revision);
    assert_eq!(
        state.library.structure_revision,
        before.library.structure_revision
    );
    assert_eq!(state.library.album_revision, before.library.album_revision);
    assert_eq!(state.queue, before.queue);
    assert_ne!(
        query.stamp(old_response.revisions),
        query.stamp(state.query_revisions_for(&query))
    );
}

#[test]
fn filtered_queue_reads_and_continuations_follow_only_queue_inputs() {
    use rivu_protocol::model::QueueIdentity;

    let (directory, mut core) = fixture();
    let queue_id = core.store.queued_track(4).unwrap().unwrap();
    core.command(Command::RemoveQueue { queue_id }).unwrap();
    core.publish();
    let mut reader = TestReader::new(&directory, &core.shared);
    let queue_page = |limit| Query::QueuePage {
        query: Some("track".into()),
        offset: 0,
        limit,
    };
    let queue_batch = |after, limit, expected| Query::QueueBatch {
        query: Some("track".into()),
        after,
        limit,
        expected,
    };
    let identity_page = |limit| Query::QueueIdentityPage {
        query: Some("track".into()),
        offset: 0,
        limit,
    };
    for (coordinates_changed, display_changed, total_delta, command) in [
        (false, false, 0, edit_title(4, "Unqueued edit")),
        (
            false,
            false,
            0,
            Command::EditTrack {
                track_id: 1,
                title: None,
                artist: None,
                album: None,
                decoder_hint: Some(rivu_format::decoder_hint::DecoderHint::Native),
                release_date: None,
            },
        ),
        (true, true, -2, edit_title(2, "Outside filter")),
        (
            false,
            true,
            0,
            Command::SetFavorite {
                track_ids: vec![1],
                favorite: true,
            },
        ),
        (
            false,
            true,
            0,
            Command::SetPlayCount {
                track_id: 1,
                play_count: 17,
            },
        ),
        (true, true, 1, Command::Enqueue { track_ids: vec![3] }),
    ] {
        let before = core.shared.read().clone();
        let ViewResponse::QueuePage(page) = reader.read(queue_page(10)).result.unwrap() else {
            panic!("expected queue page")
        };
        let ViewResponse::QueueBatch(first) =
            reader.read(queue_batch(None, 1, None)).result.unwrap()
        else {
            panic!("expected queue batch")
        };
        let after = Some(first.next.expect("multiple matching occurrences"));
        let continuation = queue_batch(after, 10, None);
        let ViewResponse::QueueIdentityPage(first_ids) =
            reader.read(identity_page(1)).result.unwrap()
        else {
            panic!("expected identity page")
        };
        let identities: Vec<_> = page.rows.iter().map(QueueIdentity::from).collect();
        let assert_unchanged = |response: QueryResponse| match response.result.unwrap() {
            ViewResponse::QueuePage(current) if current.rows.is_empty() => {
                assert_eq!(current.total, page.total);
            }
            ViewResponse::QueuePage(current) => assert_eq!(current, page),
            ViewResponse::QueueIdentityPage(current) => {
                assert_eq!(current.total, page.total);
                assert_eq!(current.rows, identities);
            }
            ViewResponse::QueueEntryLocations(current) => assert_eq!(current, identities),
            ViewResponse::QueueIdentityBatch(current) => {
                assert_eq!(current.rows, identities[1..]);
                assert!(current.next.is_none());
            }
            ViewResponse::QueueBatch(current) => {
                assert_eq!(current.rows, page.rows[1..]);
                assert!(current.next.is_none());
            }
            other => panic!("unexpected response: {other:?}"),
        };
        let count_reads = reader.store().scalar_count_reads();
        core.command(command).unwrap();
        core.publish();
        for query in [
            queue_page(10),
            queue_page(0),
            identity_page(10),
            Query::QueueIdentityBatch {
                query: Some("track".into()),
                after: first_ids.next.expect("multiple matching occurrences"),
                limit: 10,
            },
            Query::QueueEntryLocations {
                query: Some("track".into()),
                queue_ids: page.rows.iter().map(|row| row.id).collect(),
            },
            queue_batch(after, 10, Some(before.query_revisions_for(&continuation))),
        ] {
            let response = reader.read_at(&before, query.clone());
            let current = reader.read(query.clone());
            let full_page = matches!(query, Query::QueuePage { limit: 1.., .. });
            let full_batch = matches!(query, Query::QueueBatch { .. });
            let stale = coordinates_changed || (display_changed && (full_page || full_batch));
            if stale {
                assert!(matches!(response.result, Err(QueryError::RevisionChanged)));
                match current.result {
                    Err(QueryError::RevisionChanged) => {
                        assert!(full_batch || matches!(query, Query::QueueIdentityBatch { .. }));
                    }
                    Ok(ViewResponse::QueuePage(current)) => {
                        assert_eq!(
                            current.total,
                            page.total.checked_add_signed(total_delta).unwrap()
                        );
                        if full_page {
                            assert_ne!(current.rows, page.rows);
                        }
                    }
                    Ok(
                        ViewResponse::QueueIdentityPage(_) | ViewResponse::QueueEntryLocations(_),
                    ) => {}
                    other => panic!("unexpected response: {other:?}"),
                }
            } else {
                assert_unchanged(response);
                assert_unchanged(current);
            }
        }
        // Without an expected baseline, the cursor itself still fences real changes.
        let continued = reader.read(continuation);
        if display_changed {
            assert!(matches!(continued.result, Err(QueryError::RevisionChanged)));
        } else {
            assert_unchanged(continued);
        }
        assert_eq!(
            reader.store().scalar_count_reads(),
            count_reads + usize::from(coordinates_changed),
        );
    }
}

fn favorite_query() -> Query {
    Query::LibraryPage {
        query: None,
        favorite: Some(true),
        missing: None,
        sort: Default::default(),
        offset: 0,
        limit: 0,
    }
}

fn assert_counts(reader: &mut TestReader, favorites: usize, duplicates: usize) {
    assert!(matches!(
        reader.read(favorite_query()).result,
        Ok(ViewResponse::LibraryPage(page)) if page.total == favorites
    ));
    assert!(matches!(
        reader.read(Query::DuplicateGroups { offset: 0, limit: 0 }).result,
        Ok(ViewResponse::DuplicateGroups(page)) if page.total == duplicates
    ));
}

fn set_fingerprints(core: &mut Core, track_ids: &[i64], fingerprint: Option<&str>) {
    let records = track_ids
        .iter()
        .map(|&id| {
            let track = core.track(id).unwrap();
            let mut record = record_for_known_file(core, track.path);
            record.fingerprint = fingerprint.map(|hash| blake3::Hash::from_hex(hash).unwrap());
            Arc::new(record)
        })
        .collect();
    let impacts = core
        .store
        .apply_scan(&ScanResult {
            records,
            ..Default::default()
        })
        .unwrap();
    core.apply_catalog_changes(impacts).unwrap();
    core.publish();
}

#[test]
fn abandoned_queued_read_is_cancelled_before_database_admission() {
    let (directory, _store) = catalog_database(Some(10.0));
    let shared = Arc::new(RwLock::new(CoreState::default()));
    let (request, receiver) = read_request(&shared.read(), Query::Track { track_id: 1 }, None);
    drop(receiver);
    let mut reader = TestReader::new(&directory, &shared);
    // Opening this path would fail, so Cancelled proves the read was pruned
    // before opening a connection, not merely before decoding the row.
    let rejected = ReadQueries::execute(
        &directory.path().join("does-not-exist.db"),
        &mut reader.connection,
        &reader.shared,
        &reader.fence,
        &request,
    );
    assert!(matches!(rejected.result, Err(QueryError::Cancelled)));
    let accepted = reader.read(Query::Track { track_id: 2 });
    assert!(matches!(accepted.result, Ok(ViewResponse::Track(Some(track))) if track.id == 2));
}

#[test]
fn queued_read_rechecks_receiver_and_ticket_after_owner_transition() {
    for cancel_ticket in [false, true] {
        let (directory, _store) = catalog_database(Some(10.0));
        let shared = Arc::new(RwLock::new(CoreState::default()));
        let mut reader = TestReader::new(&directory, &shared);
        let fence = Arc::clone(&reader.fence);
        let transition = fence.transition();
        let mut epoch = QueryEpoch::default();
        let (request, receiver) = read_request(
            &shared.read(),
            Query::Track { track_id: 1 },
            cancel_ticket.then(|| epoch.ticket()),
        );
        let missing_path = directory.path().join("does-not-exist.db");
        let worker = thread::spawn(move || {
            let rejected = ReadQueries::execute(
                &missing_path,
                &mut reader.connection,
                &reader.shared,
                &reader.fence,
                &request,
            );
            (rejected, reader)
        });
        // Observe the real condvar waiter while retaining the gate, so
        // cancellation necessarily occurs after the first admission check.
        let gate = wait_for_reader(&fence);
        if cancel_ticket {
            epoch.cancel();
        } else {
            drop(receiver);
        }
        drop(gate);
        transition.finish(false);
        let (rejected, mut reader) = worker.join().unwrap();
        assert!(matches!(rejected.result, Err(QueryError::Cancelled)));
        let accepted = reader.read(Query::Track { track_id: 2 });
        assert!(matches!(accepted.result, Ok(ViewResponse::Track(Some(track))) if track.id == 2));
    }
}

#[test]
fn old_snapshot_counts_are_not_reused_after_domain_changes_or_rejected_reads() {
    let (directory, mut core) = fixture();
    let mut reader = TestReader::new(&directory, &core.shared);
    let before = core.shared.read().clone();
    reader.open(&before);
    let snapshot = reader.store().read_snapshot().unwrap();
    core.command(Command::SetFavorite {
        track_ids: vec![1],
        favorite: true,
    })
    .unwrap();
    let fingerprint = blake3::hash(b"duplicate count domain").to_hex().to_string();
    set_fingerprints(&mut core, &[1, 2], Some(&fingerprint));
    // Fill both slots from the older SQL snapshot after the new revisions
    // are already published. The next accepted read must replace them.
    assert_eq!(
        snapshot
            .library_view_page(
                None,
                Some(true),
                None,
                rivu_protocol::model::LibrarySort::Id,
                0,
                0,
            )
            .unwrap()
            .total,
        0
    );
    assert_eq!(snapshot.duplicate_groups_page(0, 0).unwrap().total, 0);
    snapshot.finish().unwrap();
    let rejected = reader.read_at(&before, favorite_query());
    assert!(matches!(rejected.result, Err(QueryError::RevisionChanged)));
    assert_counts(&mut reader, 1, 1);
    core.command(Command::CreatePlaylist {
        name: "Unrelated count domain".into(),
    })
    .unwrap();
    core.publish();
    assert_counts(&mut reader, 1, 1);
    core.command(Command::SetFavorite {
        track_ids: vec![1],
        favorite: false,
    })
    .unwrap();
    core.publish();
    assert_counts(&mut reader, 0, 1);
    set_fingerprints(&mut core, &[2], None);
    assert_counts(&mut reader, 0, 0);
}

#[test]
fn scalar_totals_follow_metadata_membership_and_playlist_lifetime_revisions() {
    let (directory, mut core) = fixture();
    core.command(Command::CreatePlaylistWithTracks {
        name: "Scalar totals".into(),
        track_ids: vec![1],
    })
    .unwrap();
    core.publish();
    let mut reader = TestReader::new(&directory, &core.shared);
    let queries = [
        Query::QueuePage {
            query: Some("scalar needle".into()),
            offset: 0,
            limit: 0,
        },
        Query::PlaylistEntries {
            playlist_id: 1,
            query: Some("scalar needle".into()),
            offset: 0,
            limit: 0,
        },
        Query::PlaylistIdentityPage {
            playlist_id: 1,
            query: Some("scalar needle".into()),
            offset: 0,
            limit: 0,
        },
    ];
    let total = |response: QueryResponse| match response.result.unwrap() {
        ViewResponse::QueuePage(page) => page.total,
        ViewResponse::PlaylistEntries(page) => page.total,
        ViewResponse::PlaylistIdentityPage(page) => page.total,
        other => panic!("unexpected response: {other:?}"),
    };
    for query in &queries {
        assert_eq!(total(reader.read(query.clone())), 0);
    }
    let old = core.shared.read().clone();
    core.command(edit_title(1, "scalar needle")).unwrap();
    core.publish();
    // Rejection must not move count ownership to an unaccepted request.
    let stale = reader.read_at(&old, queries[1].clone());
    assert!(matches!(stale.result, Err(QueryError::RevisionChanged)));
    for query in &queries {
        assert_eq!(total(reader.read(query.clone())), 1);
    }
    core.command(edit_title(2, "scalar needle")).unwrap();
    core.command(Command::AddPlaylist {
        playlist_id: 1,
        track_ids: vec![2],
    })
    .unwrap();
    core.publish();
    assert_eq!(total(reader.read(queries[0].clone())), 3);
    assert_eq!(total(reader.read(queries[1].clone())), 2);
    assert_eq!(total(reader.read(queries[2].clone())), 2);
    core.command(Command::DeletePlaylist { playlist_id: 1 })
        .unwrap();
    core.publish();
    assert!(reader.read(queries[1].clone()).result.is_err());
    assert!(reader.read(queries[2].clone()).result.is_err());
}

#[test]
fn queued_read_during_commit_publication_gap_rejects_old_revision() {
    let (directory, mut core) = fixture();
    core.publish();
    let before = core.shared.read().clone();
    let reads = start_worker(&directory, &core.shared);
    let transition = reads.fence.transition();
    core.command(edit_title(1, "Committed after capture"))
        .unwrap();
    assert_eq!(
        core.store.track(1).unwrap().unwrap().title,
        "Committed after capture"
    );
    let query = Query::Track { track_id: 1 };
    let pending = submit(&reads, &before, query.clone());
    // Observe the reader actually waiting on the owner gate during the
    // commit/publication gap, not merely not having run yet.
    drop(wait_for_reader(&reads.fence));
    core.publish();
    transition.finish(false);
    let rejected = response(pending);
    assert_eq!(rejected.revisions, before.query_revisions_for(&query));
    assert!(matches!(rejected.result, Err(QueryError::RevisionChanged)));

    let current = core.shared.read().clone();
    let accepted = response(submit(&reads, &current, query.clone()));
    assert_eq!(accepted.revisions, current.query_revisions_for(&query));
    assert!(
        matches!(accepted.result, Ok(ViewResponse::Track(Some(track))) if track.title == "Committed after capture")
    );
}

#[test]
fn pinned_sql_snapshot_remains_consistent_across_committed_write() {
    let (directory, store) = catalog_database(Some(10.0));
    let path = database(&directory);
    let snapshot = Store::open_read_snapshot(&path).unwrap();
    let state = CoreState::default();
    let query = Query::Track { track_id: 1 };
    let read =
        |store: &Store| read_snapshot(store, &state, &query, false, &state.configuration.config);
    let before = read(&snapshot);
    assert!(
        matches!(&before.result, Ok(ViewResponse::Track(Some(track))) if track.title == "Track 1")
    );
    store
        .edit_track(1, Some("New committed title"), None, None, None, None)
        .unwrap();
    assert_eq!(
        store.track(1).unwrap().unwrap().title,
        "New committed title"
    );
    let pinned = read(&snapshot);
    assert_eq!(pinned.revisions, before.revisions);
    assert!(
        matches!(pinned.result, Ok(ViewResponse::Track(Some(track))) if track.title == "Track 1")
    );
    drop(snapshot);
    let fresh = Store::open_read_snapshot(&path).unwrap();
    assert!(matches!(read(&fresh).result,
        Ok(ViewResponse::Track(Some(track))) if track.title == "New committed title"));
}

#[test]
fn maintenance_waits_for_physical_snapshot_retirement() {
    let (directory, _store) = catalog_database(Some(10.0));
    let shared = Arc::new(RwLock::new(CoreState::default()));
    let path = database(&directory);
    let reader = Store::open_reader(&path).unwrap();
    let fence = Arc::new(ReadFence::default());
    fence.state.lock().active = true;
    let lease = ReadLease(fence.clone());
    let snapshot = reader.read_snapshot().unwrap();
    assert!(snapshot.track(1).unwrap().is_some());
    let transition = fence.transition();
    let mut idle = std::pin::pin!(fence.idle());
    let waker = futures::task::noop_waker();
    let mut context = std::task::Context::from_waker(&waker);
    assert!(idle.as_mut().poll(&mut context).is_pending());
    // Logical maintenance admission cannot release a live SQLite snapshot.
    assert!(snapshot.track(1).unwrap().is_some());
    snapshot.finish().unwrap();
    assert!(idle.as_mut().poll(&mut context).is_pending());
    drop(lease);
    assert!(idle.as_mut().poll(&mut context).is_ready());
    transition.finish(true);
    let (request, _receiver) = read_request(&shared.read(), Query::Track { track_id: 1 }, None);
    let mut reader = Some(read_connection(reader, &shared.read()));
    let rejected = ReadQueries::execute(&path, &mut reader, &shared, &fence, &request);
    assert!(matches!(rejected.result, Err(QueryError::Message(_))));
}

#[test]
fn unscoped_entry_lookup_rejects_captured_revision_after_move_or_removal() {
    let (directory, mut core) = fixture();
    core.command(Command::CreatePlaylistWithTracks {
        name: "Entries".into(),
        track_ids: vec![1, 2, 3],
    })
    .unwrap();
    core.publish();
    let entry_id = core
        .store
        .playlist_entries_page(1, None, 0, 1)
        .unwrap()
        .rows[0]
        .id;
    let query = Query::PlaylistEntry { entry_id };
    let reads = start_worker(&directory, &core.shared);
    for command in [
        Command::MovePlaylistEntries {
            playlist_id: 1,
            entry_ids: vec![entry_id],
            before_entry_id: None,
            after: false,
            expected_revision: core.state.library.playlist_entry_revisions[&1],
        },
        Command::RemovePlaylistEntry { entry_id },
    ] {
        let captured = core.shared.read().clone();
        assert!(
            captured
                .query_revisions_for(&query)
                .playlist_entries
                .is_none()
        );
        let transition = reads.fence.transition();
        let pending = submit(&reads, &captured, query.clone());
        core.command(command).unwrap();
        core.publish();
        transition.finish(false);
        let rejected = response(pending);
        assert_eq!(rejected.revisions, captured.query_revisions_for(&query));
        assert!(matches!(rejected.result, Err(QueryError::RevisionChanged)));
    }

    let current = core.shared.read().clone();
    let missing = response(submit(&reads, &current, query.clone()));
    assert_eq!(missing.revisions, current.query_revisions_for(&query));
    assert!(matches!(
        missing.result,
        Ok(ViewResponse::PlaylistEntry(None))
    ));
}
