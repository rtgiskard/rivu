use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct ReadState {
    config: Arc<ConfigSettings>,
    revisions: QueryRevisions,
    playlist_entry_revisions: Arc<std::collections::BTreeMap<i64, u64>>,
    metadata_revisions: Arc<rivu_protocol::model::MetadataRevisions>,
}

impl ReadState {
    fn capture_with_config(state: &CoreState, query: &Query, config: Arc<ConfigSettings>) -> Self {
        Self {
            config,
            revisions: state.query_revisions_for(query),
            playlist_entry_revisions: Arc::clone(&state.library.playlist_entry_revisions),
            metadata_revisions: Arc::clone(&state.library.metadata_revisions),
        }
    }

    fn capture(state: &CoreState, query: &Query) -> Self {
        Self::capture_with_config(state, query, Arc::clone(&state.configuration.config))
    }
}

struct ReadView<'a> {
    store: &'a Store,
    state: &'a ReadState,
    maintenance: bool,
}
impl ReadView<'_> {
    fn view_in_snapshot(
        &self,
        query: &Query,
        current: QueryRevisions,
    ) -> Result<ViewResponse, QueryError> {
        if self.maintenance {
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
            Query::PlaylistIdentityPage {
                playlist_id,
                query,
                offset,
                limit,
            } => ViewResponse::PlaylistIdentityPage(self.store.playlist_identity_page(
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
    ReadState::capture_with_config(state, query, Arc::clone(config)).read(store, query, maintenance)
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

    fn wait_for_owner(&self) -> parking_lot::MutexGuard<'_, GateState> {
        let mut gate = self.state.lock();
        while gate.owner_busy {
            self.owner_ready.wait(&mut gate);
        }
        gate
    }

    fn try_acquire(
        self: &Arc<Self>,
        cancelled: impl Fn() -> bool,
    ) -> std::result::Result<ReadLease, AcquireError> {
        if cancelled() {
            return Err(AcquireError::Cancelled);
        }
        let mut gate = self.wait_for_owner();
        if cancelled() {
            return Err(AcquireError::Cancelled);
        }
        if gate.maintenance {
            return Err(AcquireError::Maintenance);
        }
        gate.active = true;
        Ok(ReadLease(Arc::clone(self)))
    }
}

enum AcquireError {
    Cancelled,
    Maintenance,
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

impl ReadConnection {
    fn open_or_get<'a>(
        reader: &'a mut Option<Self>,
        path: &Path,
        revisions: QueryRevisions,
        playlist_entry_revisions: impl FnOnce() -> Arc<std::collections::BTreeMap<i64, u64>>,
    ) -> Result<&'a mut Self> {
        if let Some(connection) = reader {
            return Ok(connection);
        }
        Ok(reader.insert(Self {
            store: Store::open_reader(path)?,
            library_revision: revisions.library,
            duplicate_groups_revision: revisions.duplicate_groups,
            scalar_revisions: scalar_revisions(revisions),
            scalar_playlist_revisions: playlist_entry_revisions(),
        }))
    }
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
        let Ok(_lease) = fence.try_acquire(stopping) else {
            return projections::PreparedProjections::default();
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<projections::PreparedProjections> {
                let connection =
                    ReadConnection::open_or_get(reader, path, demand.revisions, || {
                        Arc::clone(&shared.read().library.playlist_entry_revisions)
                    })?;
                let store = &connection.store;
                let snapshot = store.read_snapshot()?;
                let demand = {
                    let gate = fence.wait_for_owner();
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
        // A failed begin/rollback discards the connection before this physical
        // lease can retire. Successful requests reuse the reader/statements.
        let _lease = match fence.try_acquire(|| request.is_cancelled(fence)) {
            Ok(lease) => lease,
            Err(AcquireError::Cancelled) => return failed(QueryError::Cancelled),
            Err(AcquireError::Maintenance) => {
                return failed(QueryError::Message(
                    "Database maintenance is in progress; retry this read after it finishes".into(),
                ));
            }
        };
        let connection =
            match ReadConnection::open_or_get(reader, path, request.state.revisions, || {
                Arc::clone(&request.state.playlist_entry_revisions)
            }) {
                Ok(connection) => connection,
                Err(error) => {
                    return failed(QueryError::Message(format!(
                        "Opening read connection: {error:#}"
                    )));
                }
            };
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
                        let gate = fence.wait_for_owner();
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
mod tests;
