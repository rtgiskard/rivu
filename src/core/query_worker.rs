use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct ReadState {
    config: Arc<ConfigSettings>,
    revisions: QueryRevisions,
    playlist_entry_revisions: Arc<std::collections::BTreeMap<i64, u64>>,
    metadata_revisions: Arc<rivu_protocol::model::MetadataRevisions>,
}

impl ReadState {
    fn capture(state: &CoreState, query: &Query) -> Self {
        Self {
            config: Arc::clone(&state.configuration.config),
            revisions: state.query_revisions_for(query),
            playlist_entry_revisions: Arc::clone(&state.library.playlist_entry_revisions),
            metadata_revisions: Arc::clone(&state.library.metadata_revisions),
        }
    }
}

struct ReadView<'a> {
    store: &'a Store,
    state: &'a ReadState,
    maintenance: bool,
}
impl ReadView<'_> {
    fn database_maintenance_active(&self) -> bool {
        self.maintenance
    }
    fn view_in_snapshot(
        &self,
        query: &Query,
        current: QueryRevisions,
    ) -> Result<ViewResponse, QueryError> {
        if self.database_maintenance_active() {
            return Err(QueryError::Message(
                "Database maintenance is in progress; retry this read after it finishes".into(),
            ));
        }
        let current_stamp = query.stamp(current);
        let expected = match query {
            Query::TrackBatch { expected, .. }
            | Query::PlaylistSummaryBatch { expected, .. }
            | Query::PlaylistEntryBatch { expected, .. }
            | Query::QueueBatch { expected, .. } => *expected,
            _ => None,
        };
        if let Some(mut expected) = expected {
            if let Query::PlaylistEntryBatch { after, .. } = query
                && expected.playlist_entries.is_none()
                && after.is_none()
            {
                // A non-scoped baseline can begin, never continue, a traversal.
                if expected.library != current.library {
                    return Err(QueryError::RevisionChanged);
                }
                expected.playlist_metadata = current.playlist_metadata;
                expected.playlist_entries = current.playlist_entries;
            }
            if query.stamp(expected) != query.stamp(current) {
                return Err(QueryError::RevisionChanged);
            }
        }
        Ok(match query {
            Query::Albums {
                query,
                sort,
                offset,
                limit,
            } => ViewResponse::Albums(self.store.albums_page(
                query.as_deref(),
                *sort,
                *offset,
                *limit,
            )?),
            Query::AlbumTracks {
                key,
                query,
                offset,
                limit,
            } => ViewResponse::AlbumTracks(self.store.album_tracks_page(
                key,
                query.as_deref(),
                *offset,
                *limit,
            )?),
            Query::DuplicateGroups { offset, limit } => {
                ViewResponse::DuplicateGroups(self.store.duplicate_groups_page(*offset, *limit)?)
            }
            Query::DuplicateMembers {
                fingerprint,
                offset,
                limit,
            } => ViewResponse::DuplicateMembers(self.store.duplicate_members_page(
                fingerprint,
                *offset,
                *limit,
            )?),
            Query::DuplicateReviewMembers {
                fingerprint,
                offset,
                limit,
                selected_ids,
            } => {
                if selected_ids.len() > 2 {
                    return Err(QueryError::Message(
                        "Duplicate review accepts at most two selections".into(),
                    ));
                }
                let page = self
                    .store
                    .duplicate_members_page(fingerprint, *offset, *limit)?;
                let mut outside = [0; 2];
                let mut len = 0;
                for &id in selected_ids {
                    if !page.rows.iter().any(|member| member.track.id == id) {
                        outside[len] = id;
                        len += 1;
                    }
                }
                let selected = self
                    .store
                    .duplicate_member_selection(fingerprint, &outside[..len])?;
                ViewResponse::DuplicateReviewMembers { page, selected }
            }
            Query::QueuePage {
                query,
                offset,
                limit,
            } => {
                ViewResponse::QueuePage(self.store.queue_page(query.as_deref(), *offset, *limit)?)
            }
            Query::QueueBatch {
                query,
                after,
                limit,
                ..
            } => ViewResponse::QueueBatch(self.store.queue_batch(
                query.as_deref(),
                *after,
                *limit,
                current_stamp,
            )?),
            Query::QueueIdentityPage {
                query,
                offset,
                limit,
            } => ViewResponse::QueueIdentityPage(self.store.queue_identity_page(
                query.as_deref(),
                *offset,
                *limit,
                current_stamp,
            )?),
            Query::QueueIdentityBatch {
                query,
                after,
                limit,
            } => ViewResponse::QueueIdentityBatch(self.store.queue_identity_batch(
                query.as_deref(),
                *after,
                *limit,
                current_stamp,
            )?),
            Query::QueueEntryLocations { query, queue_ids } => ViewResponse::QueueEntryLocations(
                self.store
                    .queue_entry_locations(query.as_deref(), queue_ids)?,
            ),
            Query::OtherTracksPage { limit: 0, .. } | Query::LibraryRootPage { limit: 0, .. } => {
                return Err(QueryError::Message(
                    "Library page limit must be positive; use LibraryMatchCounts for counts".into(),
                ));
            }
            Query::OtherTracksPage {
                query,
                favorite,
                missing,
                sort,
                offset,
                limit,
            } => ViewResponse::LibraryPage(self.store.other_tracks_page(
                &self.state.config.library_roots,
                query.as_deref(),
                *favorite,
                *missing,
                *sort,
                *offset,
                *limit,
            )?),
            Query::OtherTracksCount => {
                ViewResponse::OtherTracksCount(self.store.other_tracks_match_count(
                    &self.state.config.library_roots,
                    None,
                    None,
                    None,
                )?)
            }
            Query::OtherTracksLocate {
                track_id,
                query,
                favorite,
                missing,
                sort,
            } => ViewResponse::LibraryLocate(self.store.other_tracks_location(
                &self.state.config.library_roots,
                *track_id,
                query.as_deref(),
                *favorite,
                *missing,
                *sort,
            )?),
            Query::LibraryPage {
                query,
                favorite,
                missing,
                sort,
                offset,
                limit,
            } => ViewResponse::LibraryPage(self.store.library_view_page(
                query.as_deref(),
                *favorite,
                *missing,
                *sort,
                *offset,
                *limit,
            )?),
            Query::LibraryRootPage {
                path,
                query,
                favorite,
                missing,
                sort,
                offset,
                limit,
            } => ViewResponse::LibraryPage(self.store.library_root_page(
                path,
                query.as_deref(),
                *favorite,
                *missing,
                *sort,
                *offset,
                *limit,
            )?),
            Query::LibraryRootCounts { roots } => {
                ViewResponse::LibraryRootCounts(self.store.library_root_counts(roots)?)
            }
            Query::LibraryMatchCounts {
                roots,
                query,
                favorite,
                missing,
                include_other,
            } => {
                let roots = self.store.library_root_match_counts(
                    roots,
                    query.as_deref(),
                    *favorite,
                    *missing,
                )?;
                let other = include_other
                    .then(|| {
                        self.store.other_tracks_match_count(
                            &self.state.config.library_roots,
                            query.as_deref(),
                            *favorite,
                            *missing,
                        )
                    })
                    .transpose()?;
                ViewResponse::LibraryMatchCounts { roots, other }
            }
            Query::LibraryRootStats { roots } => {
                ViewResponse::LibraryRootStats(self.store.library_root_stats(roots)?)
            }
            Query::LibraryLocate {
                track_id,
                path,
                tree,
                query,
                favorite,
                missing,
                sort,
            } => ViewResponse::LibraryLocate(self.store.library_location(
                *track_id,
                path,
                *tree,
                query.as_deref(),
                *favorite,
                *missing,
                *sort,
            )?),
            Query::DirectoryPage {
                path,
                query,
                favorite,
                missing,
                offset,
                limit,
            } => ViewResponse::DirectoryPage(self.store.directory_page(
                path,
                query.as_deref(),
                *favorite,
                *missing,
                *offset,
                *limit,
            )?),
            Query::PlaylistSummary { playlist_id } => {
                ViewResponse::PlaylistSummary(self.store.playlist_summary(*playlist_id)?)
            }
            Query::PlaylistSummaries {
                query,
                offset,
                limit,
            } => ViewResponse::PlaylistSummaries(self.store.playlist_summary_page(
                query.as_deref(),
                *offset,
                *limit,
            )?),
            Query::PlaylistEntries {
                playlist_id,
                query,
                offset,
                limit,
            } => ViewResponse::PlaylistEntries(self.store.playlist_entries_page(
                *playlist_id,
                query.as_deref(),
                *offset,
                *limit,
            )?),
            Query::Track { track_id } => ViewResponse::Track(self.store.track(*track_id)?),
            Query::PlaylistEntry { entry_id } => {
                ViewResponse::PlaylistEntry(self.store.playlist_entry(*entry_id)?)
            }
            Query::PlaylistEntryLocations {
                playlist_id,
                query,
                entry_ids,
            } => ViewResponse::PlaylistEntryLocations(self.store.playlist_entry_locations(
                *playlist_id,
                query.as_deref(),
                entry_ids,
            )?),
            Query::LibraryStats => ViewResponse::LibraryStats(self.store.library_stats()?),
            Query::TrackBatch {
                query,
                favorite,
                missing,
                after,
                limit,
                ..
            } => ViewResponse::TrackBatch(self.store.track_batch(
                query.as_deref(),
                *favorite,
                *missing,
                *after,
                *limit,
            )?),
            Query::PlaylistSummaryBatch {
                query,
                after,
                limit,
                ..
            } => ViewResponse::PlaylistSummaryBatch(self.store.playlist_summary_batch(
                query.as_deref(),
                *after,
                *limit,
            )?),
            Query::PlaylistEntryBatch {
                playlist_id,
                query,
                after,
                limit,
                ..
            } => ViewResponse::PlaylistEntryBatch(self.store.playlist_entry_batch(
                *playlist_id,
                query.as_deref(),
                *after,
                *limit,
                current_stamp,
            )?),
        })
    }
}

pub(super) fn read_snapshot(
    store: &Store,
    state: &CoreState,
    query: &Query,
    maintenance: bool,
    config: &Arc<ConfigSettings>,
) -> QueryResponse {
    ReadState {
        config: Arc::clone(config),
        revisions: state.query_revisions_for(query),
        playlist_entry_revisions: Arc::clone(&state.library.playlist_entry_revisions),
        metadata_revisions: Arc::clone(&state.library.metadata_revisions),
    }
    .read(store, query, maintenance)
}

impl ReadState {
    fn read(&self, store: &Store, query: &Query, maintenance: bool) -> QueryResponse {
        let mut revisions = self.revisions;
        let result = ReadView {
            store,
            state: self,
            maintenance,
        }
        .view_in_snapshot(query, revisions);
        if let Ok(ViewResponse::PlaylistEntry(Some(entry))) = &result {
            revisions.playlist_entries =
                self.playlist_entry_revisions
                    .get(&entry.playlist_id)
                    .map(|&revision| rivu_protocol::response::PlaylistEntryRevision {
                        playlist_id: entry.playlist_id,
                        revision,
                    });
        }
        QueryResponse { revisions, result }
    }
}

#[derive(Default)]
struct GateState {
    owner_busy: bool,
    maintenance: bool,
    active: bool,
}

#[derive(Default)]
pub(super) struct ReadFence {
    state: Mutex<GateState>,
    owner_ready: parking_lot::Condvar,
    retired: Event,
    stopping: AtomicBool,
}

impl ReadFence {
    pub(super) fn transition(self: &Arc<Self>) -> OwnerTransition {
        self.state.lock().owner_busy = true;
        OwnerTransition {
            fence: Arc::clone(self),
            finished: false,
        }
    }

    pub(super) async fn idle(&self) {
        loop {
            let retired = self.retired.listen();
            if !self.state.lock().active {
                return;
            }
            retired.await;
        }
    }
}

pub(super) struct OwnerTransition {
    fence: Arc<ReadFence>,
    finished: bool,
}
impl OwnerTransition {
    pub(super) fn finish(mut self, maintenance: bool) {
        let mut state = self.fence.state.lock();
        state.maintenance = maintenance;
        state.owner_busy = false;
        self.finished = true;
        self.fence.owner_ready.notify_all();
    }
}
impl Drop for OwnerTransition {
    fn drop(&mut self) {
        if !self.finished {
            let mut state = self.fence.state.lock();
            state.maintenance = true;
            state.owner_busy = false;
            self.fence.owner_ready.notify_all();
        }
    }
}

struct ReadLease(Arc<ReadFence>);
impl Drop for ReadLease {
    fn drop(&mut self) {
        self.0.state.lock().active = false;
        self.0.retired.notify(usize::MAX);
    }
}

struct ReadRequest {
    query: Query,
    ticket: Option<QueryTicket>,
    state: ReadState,
    reply: oneshot::Sender<CoreResponse>,
}

impl ReadRequest {
    fn is_cancelled(&self, fence: &ReadFence) -> bool {
        fence.stopping.load(Ordering::Acquire)
            || self.reply.is_canceled()
            || self
                .ticket
                .as_ref()
                .is_some_and(|ticket| !ticket.is_current())
    }
}

struct ReadConnection {
    store: Store,
    library_revision: u64,
    duplicate_groups_revision: u64,
    // Library count inputs, queue structure and queue search inputs.
    scalar_revisions: (u64, u64, u64),
    scalar_playlist_revisions: Arc<std::collections::BTreeMap<i64, u64>>,
}

fn scalar_revisions(revisions: QueryRevisions) -> (u64, u64, u64) {
    (
        revisions.counts,
        revisions.queue_structure,
        revisions.queue_filter,
    )
}

#[expect(
    clippy::large_enum_variant,
    reason = "The bounded queue keeps ordinary reads inline instead of allocating for every query."
)]
enum ReadWork {
    Query(ReadRequest),
    Recover {
        demand: projections::ProjectionDemand,
        completion: oneshot::Sender<projections::PreparedProjections>,
    },
}

/// One independent SQLite owner, with bounded admission and one live snapshot.
/// It never occupies a long-job blocking permit or the control owner.
pub(super) struct ReadQueries {
    requests: mpsc::Sender<ReadWork>,
    worker: Option<JoinHandle<()>>,
    pub(super) fence: Arc<ReadFence>,
}

impl ReadQueries {
    pub(super) fn start(path: PathBuf, shared: Arc<RwLock<CoreState>>) -> Result<Self> {
        let (requests, receiver) = mpsc::bounded::<ReadWork>(64);
        let fence = Arc::new(ReadFence::default());
        let worker_fence = Arc::clone(&fence);
        let worker = thread::Builder::new()
            .name("rivu-queries".into())
            .spawn(move || {
                let mut reader = None;
                while let Ok(work) = receiver.recv_blocking() {
                    let request = match work {
                        ReadWork::Query(request) => request,
                        ReadWork::Recover { demand, completion } => {
                            let prepared =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    Self::recover_pinned(
                                        &path,
                                        &mut reader,
                                        &shared,
                                        &worker_fence,
                                        demand,
                                    )
                                }))
                                .unwrap_or_default();
                            // Delivery never blocks the reader's physical retirement.
                            let _ = completion.send(prepared);
                            continue;
                        }
                    };
                    let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Self::execute(&path, &mut reader, &shared, &worker_fence, &request)
                    }))
                    .unwrap_or_else(|_| QueryResponse {
                        revisions: request.state.revisions,
                        result: Err(QueryError::Message("Read worker panicked".into())),
                    });
                    let _ = request.reply.send(CoreResponse::Query(response));
                }
            })?;
        Ok(Self {
            requests,
            worker: Some(worker),
            fence,
        })
    }

    pub(super) fn recover(
        &self,
        demand: projections::ProjectionDemand,
        completion: oneshot::Sender<projections::PreparedProjections>,
    ) -> bool {
        self.requests
            .try_send(ReadWork::Recover { demand, completion })
            .is_ok()
    }

    fn recover_pinned(
        path: &Path,
        reader: &mut Option<ReadConnection>,
        shared: &RwLock<CoreState>,
        fence: &Arc<ReadFence>,
        demand: projections::ProjectionDemand,
    ) -> projections::PreparedProjections {
        let stopping = || fence.stopping.load(Ordering::Acquire);
        if stopping() {
            return projections::PreparedProjections::default();
        }
        {
            let mut gate = fence.state.lock();
            while gate.owner_busy {
                fence.owner_ready.wait(&mut gate);
            }
            if stopping() || gate.maintenance {
                return projections::PreparedProjections::default();
            }
            gate.active = true;
        }
        let _lease = ReadLease(Arc::clone(fence));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<projections::PreparedProjections> {
                if reader.is_none() {
                    *reader = Some(ReadConnection {
                        store: Store::open_reader(path)?,
                        library_revision: demand.revisions.library,
                        duplicate_groups_revision: demand.revisions.duplicate_groups,
                        scalar_revisions: scalar_revisions(demand.revisions),
                        scalar_playlist_revisions: Arc::clone(
                            &shared.read().library.playlist_entry_revisions,
                        ),
                    });
                }
                let store = &reader.as_ref().expect("reader opened").store;
                let snapshot = store.read_snapshot()?;
                let demand = {
                    let mut gate = fence.state.lock();
                    while gate.owner_busy {
                        fence.owner_ready.wait(&mut gate);
                    }
                    (!stopping() && !gate.maintenance)
                        .then(|| demand.matching_revisions(shared.read().query_revisions()))
                };
                let prepared =
                    demand.map_or_else(projections::PreparedProjections::default, |demand| {
                        store.with_read_cancellation(stopping, || {
                            projections::PreparedProjections::read(&snapshot, demand)
                        })
                    });
                snapshot.finish()?;
                Ok(if stopping() {
                    projections::PreparedProjections::default()
                } else {
                    prepared
                })
            },
        ));
        match result {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(_)) | Err(_) => {
                drop(reader.take());
                projections::PreparedProjections::default()
            }
        }
    }

    fn execute(
        path: &Path,
        reader: &mut Option<ReadConnection>,
        shared: &RwLock<CoreState>,
        fence: &Arc<ReadFence>,
        request: &ReadRequest,
    ) -> QueryResponse {
        let revisions = request.state.revisions;
        let failed = |error| QueryResponse {
            revisions,
            result: Err(error),
        };
        if request.is_cancelled(fence) {
            return failed(QueryError::Cancelled);
        }
        {
            let mut gate = fence.state.lock();
            while gate.owner_busy {
                fence.owner_ready.wait(&mut gate);
            }
            if request.is_cancelled(fence) {
                return failed(QueryError::Cancelled);
            }
            if gate.maintenance {
                return failed(QueryError::Message(
                    "Database maintenance is in progress; retry this read after it finishes".into(),
                ));
            }
            gate.active = true;
        }
        // A failed begin/rollback discards the connection before this physical
        // lease can retire. Successful requests reuse the reader/statements.
        let _lease = ReadLease(Arc::clone(fence));
        if reader.is_none() {
            match Store::open_reader(path) {
                Ok(store) => {
                    *reader = Some(ReadConnection {
                        store,
                        library_revision: request.state.revisions.library,
                        duplicate_groups_revision: request.state.revisions.duplicate_groups,
                        scalar_revisions: scalar_revisions(request.state.revisions),
                        scalar_playlist_revisions: Arc::clone(
                            &request.state.playlist_entry_revisions,
                        ),
                    })
                }
                Err(error) => {
                    return failed(QueryError::Message(format!(
                        "Opening read connection: {error:#}"
                    )));
                }
            }
        }
        let connection = reader.as_mut().expect("reader opened");
        let result = Self::read_pinned(connection, shared, fence, request);
        match result {
            Ok(response) => response,
            Err(error) => {
                drop(reader.take());
                failed(QueryError::Message(format!(
                    "Read snapshot failed: {error:#}"
                )))
            }
        }
    }

    fn read_pinned(
        connection: &mut ReadConnection,
        shared: &RwLock<CoreState>,
        fence: &Arc<ReadFence>,
        request: &ReadRequest,
    ) -> Result<QueryResponse> {
        let snapshot = connection.store.read_snapshot()?;
        let revisions = request.state.revisions;
        let failed = |error| QueryResponse {
            revisions,
            result: Err(error),
        };
        let response = connection.store.with_read_cancellation(
            || request.is_cancelled(fence),
            || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    {
                        let mut gate = fence.state.lock();
                        while gate.owner_busy {
                            fence.owner_ready.wait(&mut gate);
                        }
                        if request.is_cancelled(fence) {
                            return failed(QueryError::Cancelled);
                        }
                        // SQL is pinned before this version check. No I/O holds the gate,
                        // and the owner cannot begin a commit/publication transition here.
                        let published = shared.read();
                        // An entry-ID lookup has no owning-playlist stamp until resolved.
                        // Copy-on-write map identity covers movement and deletion in O(1).
                        let entry_map_changed =
                            matches!(&request.query, Query::PlaylistEntry { .. })
                                && !Arc::ptr_eq(
                                    &published.library.playlist_entry_revisions,
                                    &request.state.playlist_entry_revisions,
                                );
                        if gate.maintenance
                            || entry_map_changed
                            || request
                                .query
                                .stamp(published.query_revisions_for(&request.query))
                                != request.query.stamp(revisions)
                        {
                            return failed(QueryError::RevisionChanged);
                        }
                    }
                    // Only accepted snapshots can change cache ownership. A rejected
                    // version cannot tag old cached totals as belonging to a newer one.
                    let scalar_revisions = scalar_revisions(revisions);
                    snapshot.invalidate_catalog_caches(
                        crate::store::CatalogChanges {
                            library: connection.library_revision != revisions.library,
                            counts: connection.scalar_revisions.0 != scalar_revisions.0,
                            queue_structure: connection.scalar_revisions.1 != scalar_revisions.1,
                            queue_filter: connection.scalar_revisions.2 != scalar_revisions.2,
                            duplicate_groups: connection.duplicate_groups_revision
                                != revisions.duplicate_groups,
                            ..Default::default()
                        },
                        false,
                    );
                    connection.library_revision = revisions.library;
                    connection.duplicate_groups_revision = revisions.duplicate_groups;
                    connection.scalar_revisions = scalar_revisions;
                    snapshot.invalidate_playlist_count_revisions(
                        &connection.scalar_playlist_revisions,
                        &request.state.playlist_entry_revisions,
                        &request.state.metadata_revisions,
                        revisions.library,
                    );
                    connection.scalar_playlist_revisions =
                        Arc::clone(&request.state.playlist_entry_revisions);
                    // Later writes cannot change this accepted WAL snapshot/version.
                    request.state.read(&snapshot, &request.query, false)
                }))
                .unwrap_or_else(|_| failed(QueryError::Message("Read worker panicked".into())))
            },
        );
        let response = if request.is_cancelled(fence) {
            failed(QueryError::Cancelled)
        } else {
            response
        };
        // Logical cancellation/error/panic still physically retires the snapshot.
        snapshot.finish()?;
        Ok(response)
    }

    pub(super) fn submit(
        &self,
        query: Query,
        ticket: Option<QueryTicket>,
        state: &CoreState,
        reply: oneshot::Sender<CoreResponse>,
    ) {
        let request = ReadRequest {
            state: ReadState::capture(state, &query),
            query,
            ticket,
            reply,
        };
        if let Err(error) = self.requests.try_send(ReadWork::Query(request)) {
            let ReadWork::Query(request) = error.into_inner() else {
                unreachable!()
            };
            let response = QueryResponse {
                revisions: request.state.revisions,
                result: Err(QueryError::Message("Read queue is full or stopped".into())),
            };
            let _ = request.reply.send(CoreResponse::Query(response));
        }
    }
}

impl Drop for ReadQueries {
    fn drop(&mut self) {
        // Client sockets may still be open while Core joins this worker.
        self.fence.stopping.store(true, Ordering::Release);
        self.requests.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivu_protocol::query_tracking::QueryEpoch;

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
        let (directory, core) = super::super::tests::fixture();
        let path = directory.path().join("library.db");
        let fence = Arc::new(ReadFence::default());
        let mut reader = None;
        let mut demand = projections::ProjectionDemand {
            track_total: true,
            history: true,
            playlist_total: false,
            revisions: core.shared.read().query_revisions(),
        };
        demand.revisions.library = demand.revisions.library.wrapping_sub(1);
        let prepared =
            ReadQueries::recover_pinned(&path, &mut reader, &core.shared, &fence, demand);
        assert_eq!(
            prepared.library_total.unwrap().unwrap(),
            core.state.library.track_total
        );
        assert!(prepared.history.is_none());
    }

    #[test]
    fn shutdown_cancels_queries_and_projection_recovery_with_open_receivers() {
        let (directory, core) = super::super::tests::fixture();
        let reads = ReadQueries::start(
            directory.path().join("library.db"),
            Arc::clone(&core.shared),
        )
        .unwrap();
        let transition = reads.fence.transition();
        let requests = reads.requests.clone();
        let (reply, receiver) = oneshot::channel();
        reads.submit(
            Query::Track { track_id: 1 },
            None,
            &core.shared.read(),
            reply,
        );
        let (recovered, mut recovery) = oneshot::channel();
        assert!(reads.recover(
            projections::ProjectionDemand {
                track_total: true,
                playlist_total: false,
                history: false,
                revisions: core.shared.read().query_revisions(),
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

    fn execute_read(
        core: &Core,
        path: &Path,
        reader: &mut Option<ReadConnection>,
        fence: &Arc<ReadFence>,
        query: Query,
    ) -> QueryResponse {
        let state = ReadState::capture(&core.shared.read(), &query);
        execute_read_at(core, path, reader, fence, state, query)
    }

    fn execute_read_at(
        core: &Core,
        path: &Path,
        reader: &mut Option<ReadConnection>,
        fence: &Arc<ReadFence>,
        state: ReadState,
        query: Query,
    ) -> QueryResponse {
        let (reply, _receiver) = oneshot::channel();
        let request = ReadRequest {
            state,
            query,
            ticket: None,
            reply,
        };
        ReadQueries::execute(path, reader, &core.shared, fence, &request)
    }

    #[test]
    fn root_and_other_count_reads_accept_payload_changes_but_reject_changed_membership() {
        use rivu_protocol::model::ConfigMutation;

        let (directory, mut core) = super::super::tests::fixture();
        let root = directory.path().to_path_buf();
        core.mutate_config(ConfigMutation::RemoveLibraryRoot(root.clone()))
            .unwrap();
        core.publish();
        let path = root.join("library.db");
        let fence = Arc::new(ReadFence::default());
        let mut reader = None;
        let query = Query::LibraryMatchCounts {
            roots: vec![root.clone()],
            query: Some("Track 1".into()),
            favorite: Some(true),
            missing: None,
            include_other: true,
        };
        let captured = core.shared.read().clone();
        let stats = core.store.increment_play_count(1).unwrap();
        core.update_track_stats(1, stats).unwrap();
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
        assert_totals(
            execute_read_at(
                &core,
                &path,
                &mut reader,
                &fence,
                ReadState::capture(&captured, &query),
                query.clone(),
            ),
            0,
            0,
        );

        core.command(Command::SetFavorite {
            track_ids: vec![1],
            favorite: true,
        })
        .unwrap();
        core.publish();
        let before_roots = core.shared.read().clone();
        let obsolete = execute_read_at(
            &core,
            &path,
            &mut reader,
            &fence,
            ReadState::capture(&captured, &query),
            query.clone(),
        );
        assert!(matches!(obsolete.result, Err(QueryError::RevisionChanged)));
        assert_totals(
            execute_read(&core, &path, &mut reader, &fence, query.clone()),
            1,
            1,
        );

        core.mutate_config(ConfigMutation::AddLibraryRoot(root))
            .unwrap();
        core.publish();
        let obsolete = execute_read_at(
            &core,
            &path,
            &mut reader,
            &fence,
            ReadState::capture(&before_roots, &query),
            query.clone(),
        );
        assert!(matches!(obsolete.result, Err(QueryError::RevisionChanged)));
        assert_totals(execute_read(&core, &path, &mut reader, &fence, query), 1, 0);
    }

    #[test]
    fn playback_rows_refresh_without_recounting_catalog_membership() {
        use rivu_protocol::model::{AlbumKey, AlbumSort, LibrarySort};

        let (directory, mut core) = super::super::tests::fixture();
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
        let path = directory.path().join("library.db");
        let fence = Arc::new(ReadFence::default());
        let mut reader = None;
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
            Query::AlbumTracks {
                key: AlbumKey {
                    directory: directory.path().to_path_buf(),
                    title: "Album".into(),
                },
                query: Some("Needle".into()),
                offset: 0,
                limit: 0,
            },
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
            assert_eq!(
                total(execute_read(
                    &core,
                    &path,
                    &mut reader,
                    &fence,
                    query.clone()
                )),
                1,
                "{query:?}"
            );
        }
        let reads = reader.as_ref().unwrap().store.scalar_count_reads();
        assert!(reads > 0);
        let before = core.state.library.clone();
        for play_count in [false, true] {
            let prior_revision = core.state.library.revision;
            let stats = if play_count {
                core.store.increment_play_count(1).unwrap()
            } else {
                core.store.mark_played(1, 42).unwrap().unwrap()
            };
            core.update_track_stats(1, stats).unwrap();
            core.publish();
            assert_ne!(core.state.library.revision, prior_revision);
            assert_eq!(core.state.library.album_revision, before.album_revision);
            assert_eq!(core.state.library.count_revision, before.count_revision);
            for query in &queries {
                assert_eq!(
                    total(execute_read(
                        &core,
                        &path,
                        &mut reader,
                        &fence,
                        query.clone()
                    )),
                    1
                );
            }
            assert_eq!(reader.as_ref().unwrap().store.scalar_count_reads(), reads);
            let detail = execute_read(
                &core,
                &path,
                &mut reader,
                &fence,
                Query::Track { track_id: 1 },
            );
            assert!(matches!(detail.result, Ok(ViewResponse::Track(Some(track)))
                if track.last_played == Some(42) && track.play_count == u64::from(play_count)));
            let members = execute_read(
                &core,
                &path,
                &mut reader,
                &fence,
                Query::AlbumTracks {
                    key: AlbumKey {
                        directory: directory.path().to_path_buf(),
                        title: "Album".into(),
                    },
                    query: Some("Needle".into()),
                    offset: 0,
                    limit: 1,
                },
            );
            assert!(matches!(members.result, Ok(ViewResponse::AlbumTracks(page))
                if page.rows[0].play_count == u64::from(play_count)));
        }
        core.edit_track(1, None, Some("Changed".into()), None, None, None)
            .unwrap();
        core.publish();
        for query in &queries {
            assert_eq!(
                total(execute_read(
                    &core,
                    &path,
                    &mut reader,
                    &fence,
                    query.clone()
                )),
                0
            );
        }
    }

    #[test]
    fn unchanged_tags_publish_written_source_fingerprint_and_size_to_readers() {
        let (directory, mut core) = super::super::tests::fixture();
        core.edit_track(1, None, None, Some("First album".into()), None, None)
            .unwrap();
        core.edit_track(2, None, None, Some("Second album".into()), None, None)
            .unwrap();
        core.publish();
        let path = directory.path().join("library.db");
        let fence = Arc::new(ReadFence::default());
        let mut reader = None;
        let query = Query::Track { track_id: 2 };
        let before = core.shared.read().clone();
        let old = execute_read(&core, &path, &mut reader, &fence, query.clone());
        let albums_query = Query::Albums {
            query: None,
            sort: rivu_protocol::model::AlbumSort::Title,
            offset: 0,
            limit: 10,
        };
        let old_albums = execute_read(&core, &path, &mut reader, &fence, albums_query.clone());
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
        let original_stats = execute_read(&core, &path, &mut reader, &fence, roots.clone());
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
        let stale = execute_read_at(
            &core,
            &path,
            &mut reader,
            &fence,
            ReadState::capture(&before, &query),
            query.clone(),
        );
        assert!(matches!(stale.result, Err(QueryError::RevisionChanged)));
        let current = execute_read(&core, &path, &mut reader, &fence, query.clone());
        assert_ne!(query.stamp(old.revisions), query.stamp(current.revisions));
        assert!(
            matches!(current.result, Ok(ViewResponse::Track(Some(track)))
            if track.fingerprint.as_deref() == Some(blake3::Hash::from(source.fingerprint).to_hex().as_str())
                && track.title == tags.title && track.artist == tags.artist && track.album == tags.album
                && track.track_number == tags.track_number && track.disc_number == tags.disc_number
                && track.release_date == tags.release_date)
        );
        let stale_albums = execute_read_at(
            &core,
            &path,
            &mut reader,
            &fence,
            ReadState::capture(&before, &albums_query),
            albums_query.clone(),
        );
        assert!(matches!(
            stale_albums.result,
            Err(QueryError::RevisionChanged)
        ));
        let current_albums = execute_read(&core, &path, &mut reader, &fence, albums_query);
        assert!(
            matches!(current_albums.result, Ok(ViewResponse::Albums(page))
            if page.rows[0].representative.fingerprint.is_none()
                && page.rows[1].representative.id == 2
                && page.rows[1].representative.fingerprint.as_deref()
                    == Some(blake3::Hash::from(source.fingerprint).to_hex().as_str()))
        );
        let current_stats = execute_read(&core, &path, &mut reader, &fence, roots);
        assert!(
            matches!(current_stats.result, Ok(ViewResponse::LibraryRootStats(stats))
            if stats[0].file_size == 20)
        );
    }

    #[test]
    fn bitrate_commits_refresh_payload_stamps_without_changing_query_shape() {
        let (directory, mut core) = super::super::tests::fixture();
        core.publish();
        let path = directory.path().join("library.db");
        let query = Query::Track { track_id: 1 };
        let before = core.shared.read().clone();
        let store = Store::open_reader(&path).unwrap();
        let mut reader = Some(ReadConnection {
            store,
            library_revision: before.library.revision,
            duplicate_groups_revision: before.library.duplicate_groups_revision,
            scalar_revisions: scalar_revisions(before.query_revisions()),
            scalar_playlist_revisions: Arc::clone(&before.library.playlist_entry_revisions),
        });
        let fence = Arc::new(ReadFence::default());
        let old_response = execute_read(&core, &path, &mut reader, &fence, query.clone());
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
            core.state.library.bitrate_revision =
                core.state.library.bitrate_revision.wrapping_add(1);
            core.publish();
        }
        let stale = execute_read_at(
            &core,
            &path,
            &mut reader,
            &fence,
            ReadState::capture(&before, &query),
            query.clone(),
        );
        assert!(matches!(stale.result, Err(QueryError::RevisionChanged)));
        let statistics = Query::LibraryStats;
        let scalar = execute_read_at(
            &core,
            &path,
            &mut reader,
            &fence,
            ReadState::capture(&before, &statistics),
            statistics,
        );
        assert!(matches!(scalar.result, Ok(ViewResponse::LibraryStats(_))));
        // Background readers retain no Track payloads between accepted snapshots.
        let current = execute_read(&core, &path, &mut reader, &fence, query.clone());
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

        let (directory, mut core) = super::super::tests::fixture();
        let queue_id = core.store.queued_track(4).unwrap().unwrap();
        core.command(Command::RemoveQueue { queue_id }).unwrap();
        core.publish();
        let path = directory.path().join("library.db");
        let fence = Arc::new(ReadFence::default());
        let mut reader = None;
        let page_query = Query::QueuePage {
            query: Some("track".into()),
            offset: 0,
            limit: 10,
        };
        let count_query = Query::QueuePage {
            query: Some("track".into()),
            offset: 0,
            limit: 0,
        };
        for (coordinates_changed, display_changed, total_delta, command) in [
            (
                false,
                false,
                0,
                Command::EditTrack {
                    track_id: 4,
                    title: Some("Unqueued edit".into()),
                    artist: None,
                    album: None,
                    decoder_hint: None,
                    release_date: None,
                },
            ),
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
            (
                true,
                true,
                -2,
                Command::EditTrack {
                    track_id: 2,
                    title: Some("Outside filter".into()),
                    artist: None,
                    album: None,
                    decoder_hint: None,
                    release_date: None,
                },
            ),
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
            let ViewResponse::QueuePage(page) =
                execute_read(&core, &path, &mut reader, &fence, page_query.clone())
                    .result
                    .unwrap()
            else {
                panic!("expected queue page")
            };
            let ViewResponse::QueueBatch(first) = execute_read(
                &core,
                &path,
                &mut reader,
                &fence,
                Query::QueueBatch {
                    query: Some("track".into()),
                    after: None,
                    limit: 1,
                    expected: None,
                },
            )
            .result
            .unwrap() else {
                panic!("expected queue batch")
            };
            let after = Some(first.next.expect("multiple matching occurrences"));
            let continuation = Query::QueueBatch {
                query: Some("track".into()),
                after,
                limit: 10,
                expected: None,
            };
            let ViewResponse::QueueIdentityPage(first_ids) = execute_read(
                &core,
                &path,
                &mut reader,
                &fence,
                Query::QueueIdentityPage {
                    query: Some("track".into()),
                    offset: 0,
                    limit: 1,
                },
            )
            .result
            .unwrap() else {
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
            let count_reads = reader.as_ref().unwrap().store.scalar_count_reads();
            core.command(command).unwrap();
            core.publish();
            for query in [
                page_query.clone(),
                count_query.clone(),
                Query::QueueIdentityPage {
                    query: Some("track".into()),
                    offset: 0,
                    limit: 10,
                },
                Query::QueueIdentityBatch {
                    query: Some("track".into()),
                    after: first_ids.next.expect("multiple matching occurrences"),
                    limit: 10,
                },
                Query::QueueEntryLocations {
                    query: Some("track".into()),
                    queue_ids: page.rows.iter().map(|row| row.id).collect(),
                },
                Query::QueueBatch {
                    query: Some("track".into()),
                    after,
                    limit: 10,
                    expected: Some(before.query_revisions_for(&continuation)),
                },
            ] {
                let response = execute_read_at(
                    &core,
                    &path,
                    &mut reader,
                    &fence,
                    ReadState::capture(&before, &query),
                    query.clone(),
                );
                let current = execute_read(&core, &path, &mut reader, &fence, query.clone());
                let full_page = matches!(query, Query::QueuePage { limit: 1.., .. });
                let full_batch = matches!(query, Query::QueueBatch { .. });
                let stale = coordinates_changed || (display_changed && (full_page || full_batch));
                if stale {
                    assert!(matches!(response.result, Err(QueryError::RevisionChanged)));
                    match current.result {
                        Err(QueryError::RevisionChanged) => {
                            assert!(
                                full_batch || matches!(query, Query::QueueIdentityBatch { .. })
                            );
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
                            ViewResponse::QueueIdentityPage(_)
                            | ViewResponse::QueueEntryLocations(_),
                        ) => {}
                        other => panic!("unexpected response: {other:?}"),
                    }
                } else {
                    assert_unchanged(response);
                    assert_unchanged(current);
                }
            }
            // Without an expected baseline, the cursor itself still fences real changes.
            let continued = execute_read(&core, &path, &mut reader, &fence, continuation);
            if display_changed {
                assert!(matches!(continued.result, Err(QueryError::RevisionChanged)));
            } else {
                assert_unchanged(continued);
            }
            assert_eq!(
                reader.as_ref().unwrap().store.scalar_count_reads(),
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

    fn assert_counts(
        core: &Core,
        path: &Path,
        reader: &mut Option<ReadConnection>,
        fence: &Arc<ReadFence>,
        favorites: usize,
        duplicates: usize,
    ) {
        assert!(matches!(
            execute_read(core, path, reader, fence, favorite_query()).result,
            Ok(ViewResponse::LibraryPage(page)) if page.total == favorites
        ));
        assert!(matches!(
            execute_read(core, path, reader, fence, Query::DuplicateGroups { offset: 0, limit: 0 }).result,
            Ok(ViewResponse::DuplicateGroups(page)) if page.total == duplicates
        ));
    }

    fn set_fingerprints(core: &mut Core, track_ids: &[i64], fingerprint: Option<&str>) {
        let records = track_ids
            .iter()
            .map(|&id| {
                let track = core.track(id).unwrap();
                let mut record = super::super::tests::record_for_known_file(core, track.path);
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
        let (directory, core) = super::super::tests::fixture();
        let query = Query::Track { track_id: 1 };
        let (reply, receiver) = oneshot::channel();
        let request = ReadRequest {
            state: ReadState::capture(&core.shared.read(), &query),
            query,
            ticket: None,
            reply,
        };
        drop(receiver);
        let mut reader = None;
        let fence = Arc::new(ReadFence::default());
        // Opening this path would fail, so Cancelled proves the read was pruned
        // before opening a connection, not merely before decoding the row.
        let rejected = ReadQueries::execute(
            &directory.path().join("does-not-exist.db"),
            &mut reader,
            &core.shared,
            &fence,
            &request,
        );
        assert!(matches!(rejected.result, Err(QueryError::Cancelled)));
        let accepted = execute_read(
            &core,
            &directory.path().join("library.db"),
            &mut reader,
            &fence,
            Query::Track { track_id: 2 },
        );
        assert!(matches!(accepted.result, Ok(ViewResponse::Track(Some(track))) if track.id == 2));
    }

    #[test]
    fn queued_read_rechecks_receiver_and_ticket_after_owner_transition() {
        for cancel_ticket in [false, true] {
            let (directory, core) = super::super::tests::fixture();
            let fence = Arc::new(ReadFence::default());
            let transition = fence.transition();
            let mut epoch = QueryEpoch::default();
            let (reply, receiver) = oneshot::channel();
            let query = Query::Track { track_id: 1 };
            let request = ReadRequest {
                state: ReadState::capture(&core.shared.read(), &query),
                query,
                ticket: cancel_ticket.then(|| epoch.ticket()),
                reply,
            };
            let shared = Arc::clone(&core.shared);
            let worker_fence = Arc::clone(&fence);
            let missing_path = directory.path().join("does-not-exist.db");
            let worker = thread::spawn(move || {
                let mut reader = None;
                let rejected = ReadQueries::execute(
                    &missing_path,
                    &mut reader,
                    &shared,
                    &worker_fence,
                    &request,
                );
                (rejected, reader)
            });
            // Observe the real condvar waiter while retaining the gate, so
            // cancellation necessarily occurs after the first admission check.
            let deadline = Instant::now() + Duration::from_secs(5);
            let gate = loop {
                let gate = fence.state.lock();
                if fence.owner_ready.notify_one() {
                    break gate;
                }
                drop(gate);
                assert!(Instant::now() < deadline, "read did not wait for owner");
                thread::yield_now();
            };
            if cancel_ticket {
                epoch.cancel();
            } else {
                drop(receiver);
            }
            drop(gate);
            transition.finish(false);
            let (rejected, mut reader) = worker.join().unwrap();
            assert!(matches!(rejected.result, Err(QueryError::Cancelled)));
            let accepted = execute_read(
                &core,
                &directory.path().join("library.db"),
                &mut reader,
                &fence,
                Query::Track { track_id: 2 },
            );
            assert!(
                matches!(accepted.result, Ok(ViewResponse::Track(Some(track))) if track.id == 2)
            );
        }
    }

    #[test]
    fn old_snapshot_counts_are_not_reused_after_domain_changes_or_rejected_reads() {
        let (directory, mut core) = super::super::tests::fixture();
        let path = directory.path().join("library.db");
        let before = core.shared.read().clone();
        let connection = ReadConnection {
            store: Store::open_reader(&path).unwrap(),
            library_revision: before.library.revision,
            duplicate_groups_revision: before.library.duplicate_groups_revision,
            scalar_revisions: scalar_revisions(before.query_revisions()),
            scalar_playlist_revisions: Arc::clone(&before.library.playlist_entry_revisions),
        };
        let snapshot = connection.store.read_snapshot().unwrap();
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
        let fence = Arc::new(ReadFence::default());
        let mut reader = Some(connection);
        let query = favorite_query();
        let rejected = execute_read_at(
            &core,
            &path,
            &mut reader,
            &fence,
            ReadState::capture(&before, &query),
            query,
        );
        assert!(matches!(rejected.result, Err(QueryError::RevisionChanged)));
        assert_counts(&core, &path, &mut reader, &fence, 1, 1);
        core.command(Command::CreatePlaylist {
            name: "Unrelated count domain".into(),
        })
        .unwrap();
        core.publish();
        assert_counts(&core, &path, &mut reader, &fence, 1, 1);
        core.command(Command::SetFavorite {
            track_ids: vec![1],
            favorite: false,
        })
        .unwrap();
        core.publish();
        assert_counts(&core, &path, &mut reader, &fence, 0, 1);
        set_fingerprints(&mut core, &[2], None);
        assert_counts(&core, &path, &mut reader, &fence, 0, 0);
    }

    #[test]
    fn scalar_totals_follow_metadata_membership_and_playlist_lifetime_revisions() {
        let (directory, mut core) = super::super::tests::fixture();
        let path = directory.path().join("library.db");
        core.command(Command::CreatePlaylistWithTracks {
            name: "Scalar totals".into(),
            track_ids: vec![1],
        })
        .unwrap();
        core.publish();
        let fence = Arc::new(ReadFence::default());
        let mut reader = None;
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
        ];
        let total = |response: QueryResponse| match response.result.unwrap() {
            ViewResponse::QueuePage(page) => page.total,
            ViewResponse::PlaylistEntries(page) => page.total,
            other => panic!("unexpected response: {other:?}"),
        };
        for query in &queries {
            assert_eq!(
                total(execute_read(
                    &core,
                    &path,
                    &mut reader,
                    &fence,
                    query.clone()
                )),
                0
            );
        }
        let old = core.shared.read().clone();
        core.command(Command::EditTrack {
            track_id: 1,
            title: Some("scalar needle".into()),
            artist: None,
            album: None,
            decoder_hint: None,
            release_date: None,
        })
        .unwrap();
        core.publish();
        // Rejection must not move count ownership to an unaccepted request.
        let stale = execute_read_at(
            &core,
            &path,
            &mut reader,
            &fence,
            ReadState::capture(&old, &queries[1]),
            queries[1].clone(),
        );
        assert!(matches!(stale.result, Err(QueryError::RevisionChanged)));
        for query in &queries {
            assert_eq!(
                total(execute_read(
                    &core,
                    &path,
                    &mut reader,
                    &fence,
                    query.clone()
                )),
                1
            );
        }
        core.command(Command::EditTrack {
            track_id: 2,
            title: Some("scalar needle".into()),
            artist: None,
            album: None,
            decoder_hint: None,
            release_date: None,
        })
        .unwrap();
        core.command(Command::AddPlaylist {
            playlist_id: 1,
            track_ids: vec![2],
        })
        .unwrap();
        core.publish();
        assert_eq!(
            total(execute_read(
                &core,
                &path,
                &mut reader,
                &fence,
                queries[0].clone()
            )),
            3
        );
        assert_eq!(
            total(execute_read(
                &core,
                &path,
                &mut reader,
                &fence,
                queries[1].clone()
            )),
            2
        );
        core.command(Command::DeletePlaylist { playlist_id: 1 })
            .unwrap();
        core.publish();
        assert!(
            execute_read(&core, &path, &mut reader, &fence, queries[1].clone())
                .result
                .is_err()
        );
    }

    #[test]
    fn queued_read_during_commit_publication_gap_rejects_old_revision() {
        let (directory, mut core) = super::super::tests::fixture();
        core.publish();
        let before = core.shared.read().clone();
        let reads =
            ReadQueries::start(directory.path().join("library.db"), core.shared.clone()).unwrap();
        let transition = reads.fence.transition();
        core.command(Command::EditTrack {
            track_id: 1,
            title: Some("Committed after capture".into()),
            artist: None,
            album: None,
            decoder_hint: None,
            release_date: None,
        })
        .unwrap();
        assert_eq!(
            core.store.track(1).unwrap().unwrap().title,
            "Committed after capture"
        );
        let (reply, pending) = oneshot::channel();
        reads.submit(Query::Track { track_id: 1 }, None, &before, reply);
        // Observe the reader actually waiting on the owner gate during the
        // commit/publication gap, not merely not having run yet.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let gate = reads.fence.state.lock();
            if reads.fence.owner_ready.notify_one() {
                break;
            }
            drop(gate);
            assert!(Instant::now() < deadline, "read did not wait for owner");
            thread::yield_now();
        }
        core.publish();
        transition.finish(false);
        let rejected = response(pending);
        assert_eq!(
            rejected.revisions,
            before.query_revisions_for(&Query::Track { track_id: 1 })
        );
        assert!(matches!(rejected.result, Err(QueryError::RevisionChanged)));

        let current = core.shared.read().clone();
        let (reply, pending) = oneshot::channel();
        reads.submit(Query::Track { track_id: 1 }, None, &current, reply);
        let accepted = response(pending);
        assert_eq!(
            accepted.revisions,
            current.query_revisions_for(&Query::Track { track_id: 1 })
        );
        assert!(
            matches!(accepted.result, Ok(ViewResponse::Track(Some(track))) if track.title == "Committed after capture")
        );
    }

    #[test]
    fn pinned_sql_snapshot_remains_consistent_across_committed_write() {
        let (directory, core) = super::super::tests::fixture();
        let path = directory.path().join("library.db");
        let snapshot = Store::open_read_snapshot(&path).unwrap();
        let state = core.shared.read().clone();
        let query = Query::Track { track_id: 1 };
        let before = read_snapshot(
            &snapshot,
            &state,
            &query,
            false,
            &state.configuration.config,
        );
        assert!(
            matches!(&before.result, Ok(ViewResponse::Track(Some(track))) if track.title == "Track 1")
        );
        core.store
            .edit_track(1, Some("New committed title"), None, None, None, None)
            .unwrap();
        assert_eq!(
            core.store.track(1).unwrap().unwrap().title,
            "New committed title"
        );
        let pinned = read_snapshot(
            &snapshot,
            &state,
            &query,
            false,
            &state.configuration.config,
        );
        assert_eq!(pinned.revisions, before.revisions);
        assert!(
            matches!(pinned.result, Ok(ViewResponse::Track(Some(track))) if track.title == "Track 1")
        );
        drop(snapshot);
        let fresh = Store::open_read_snapshot(&path).unwrap();
        assert!(
            matches!(read_snapshot(&fresh, &state, &query, false, &state.configuration.config).result,
            Ok(ViewResponse::Track(Some(track))) if track.title == "New committed title")
        );
    }

    #[test]
    fn maintenance_waits_for_physical_snapshot_retirement() {
        let (directory, core) = super::super::tests::fixture();
        let path = directory.path().join("library.db");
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
        let (reply, _receiver) = oneshot::channel();
        let request = ReadRequest {
            query: Query::Track { track_id: 1 },
            ticket: None,
            state: ReadState::capture(&core.shared.read(), &Query::Track { track_id: 1 }),
            reply,
        };
        let mut reader = Some(ReadConnection {
            store: reader,
            library_revision: core.state.library.revision,
            duplicate_groups_revision: core.state.library.duplicate_groups_revision,
            scalar_revisions: scalar_revisions(core.state.query_revisions()),
            scalar_playlist_revisions: Arc::clone(&core.state.library.playlist_entry_revisions),
        });
        let rejected = ReadQueries::execute(&path, &mut reader, &core.shared, &fence, &request);
        assert!(matches!(rejected.result, Err(QueryError::Message(_))));
    }

    #[test]
    fn unscoped_entry_lookup_rejects_captured_revision_after_move_or_removal() {
        let (directory, mut core) = super::super::tests::fixture();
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
        let reads =
            ReadQueries::start(directory.path().join("library.db"), core.shared.clone()).unwrap();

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
            let (reply, pending) = oneshot::channel();
            reads.submit(query.clone(), None, &captured, reply);
            core.command(command).unwrap();
            core.publish();
            transition.finish(false);
            let rejected = response(pending);
            assert_eq!(rejected.revisions, captured.query_revisions_for(&query));
            assert!(matches!(rejected.result, Err(QueryError::RevisionChanged)));
        }

        let current = core.shared.read().clone();
        let (reply, pending) = oneshot::channel();
        reads.submit(query.clone(), None, &current, reply);
        let missing = response(pending);
        assert_eq!(missing.revisions, current.query_revisions_for(&query));
        assert!(matches!(
            missing.result,
            Ok(ViewResponse::PlaylistEntry(None))
        ));
    }
}
