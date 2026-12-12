//! Coordinates explicit-selection demand, query validity, and the single physical reader.
//!
//! The session token protects track identity; projection generation independently
//! protects query freshness. Neither identity substitutes for the other.
//! A pending refresh is also the one coalesced queued demand while a worker exists.
//! Logical cancellation preserves that demand and never releases the physical gate.

use super::session::{LoadToken, MetadataSession};
use rivu_protocol::query_tracking::{QueryTicket, QueryTracker};
use rivu_protocol::{
    model::Query,
    response::{QueryError, QueryResponse, QueryRevisions, ViewResponse},
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(in crate::gui) struct MetadataReadCoordinator {
    projection: QueryTracker,
    selected: Option<i64>,
    quiet_until: Option<Instant>,
    needs_refresh: bool,
    worker: Option<ReadWorker>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadWorker {
    Quiet(MetadataRead),
    Reading(MetadataRead),
    TimedOut(MetadataRead),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MetadataRead {
    token: LoadToken,
    track_id: i64,
    generation: u64,
}

impl MetadataRead {
    pub(super) fn query(self) -> Query {
        Query::Track {
            track_id: self.track_id,
        }
    }
}

pub(super) struct MetadataReadTask {
    pub(super) read: MetadataRead,
    pub(super) delay: Duration,
    pub(super) ticket: QueryTicket,
}

pub(super) struct ReadEnvironment {
    pub(super) visible: bool,
    pub(super) revisions: QueryRevisions,
}

pub(super) enum ReadCompletion {
    Retired,
    Loaded(bool),
    Failed,
}

impl MetadataReadCoordinator {
    pub(super) fn sync(&mut self, selected: Option<i64>, revisions: QueryRevisions, now: Instant) {
        let changed = self.selected != selected;
        self.selected = selected;
        if let Some(track_id) = selected {
            if self.projection.sync(&Query::Track { track_id }, revisions) || changed {
                self.demand_changed(now);
            }
        } else {
            if changed {
                self.projection.cancel();
            }
            self.needs_refresh = false;
            self.quiet_until = None;
        }
    }

    /// An explicit request also retries an unchanged identity or failed read.
    pub(super) fn request(&mut self, id: i64, revisions: QueryRevisions, now: Instant) {
        self.selected = Some(id);
        if !self
            .projection
            .sync(&Query::Track { track_id: id }, revisions)
        {
            self.projection.cancel();
        }
        self.demand_changed(now);
    }

    fn demand_changed(&mut self, now: Instant) {
        self.quiet_until = Some(now + Duration::from_millis(80));
        self.needs_refresh = true;
    }

    /// Hidden windows stop publishing, not the already submitted physical worker.
    pub(super) fn cancel(&mut self) {
        if self.worker.is_some() {
            self.projection.cancel();
            self.needs_refresh = self.selected.is_some();
        }
    }

    pub(super) fn prepare(
        &mut self,
        session: &mut MetadataSession,
        visible: bool,
        quiet_now: Instant,
        retention_now: Instant,
    ) -> Option<MetadataReadTask> {
        let track_id = self.selected.filter(|&id| session.selected() == Some(id))?;
        if self.needs_refresh {
            session.invalidate_at(retention_now);
        }
        if !visible || !self.needs_refresh || self.worker.is_some() {
            return None;
        }
        let read = MetadataRead {
            token: session.begin_load(track_id),
            track_id,
            generation: self.projection.generation(),
        };
        self.worker = Some(ReadWorker::Quiet(read));
        self.needs_refresh = false;
        Some(MetadataReadTask {
            read,
            delay: self.quiet_until.map_or(Duration::ZERO, |deadline| {
                deadline.saturating_duration_since(quiet_now)
            }),
            ticket: self.projection.ticket(),
        })
    }

    fn current(
        &self,
        read: MetadataRead,
        session: &MetadataSession,
        environment: &ReadEnvironment,
    ) -> bool {
        environment.visible
            && !self.needs_refresh
            && self.selected == Some(read.track_id)
            && session.accepts_load(read.token)
            && self
                .projection
                .accepts(&read.query(), read.generation, environment.revisions)
    }

    /// Called when the quiet timer ends, before any I/O is submitted.
    pub(super) fn submit(
        &mut self,
        read: MetadataRead,
        session: &MetadataSession,
        environment: ReadEnvironment,
    ) -> bool {
        if self.worker != Some(ReadWorker::Quiet(read)) {
            return false;
        }
        if self.current(read, session, &environment) {
            self.worker = Some(ReadWorker::Reading(read));
            return true;
        }
        self.retire();
        false
    }

    fn retire(&mut self) {
        self.worker = None;
        self.needs_refresh = self.selected.is_some();
    }

    /// Logical failure changes only presentation; the submitted reader still owns
    /// its slot until `finish`, even if Retry or another selection arrives.
    pub(super) fn timeout(
        &mut self,
        read: MetadataRead,
        session: &mut MetadataSession,
        environment: ReadEnvironment,
        response: QueryResponse,
    ) -> bool {
        if self.worker != Some(ReadWorker::Reading(read))
            || !self.current(read, session, &environment)
        {
            return false;
        }
        let Err(error) = response.result else {
            return false;
        };
        self.worker = Some(ReadWorker::TimedOut(read));
        session.fail_load(read.token, error.to_string())
    }

    /// Completion alone retires submitted I/O. Inline text is view-owned and is
    /// never read or overwritten by this coordinator.
    pub(super) fn finish(
        &mut self,
        read: MetadataRead,
        session: &mut MetadataSession,
        environment: ReadEnvironment,
        response: QueryResponse,
        unexpected_response: impl FnOnce() -> String,
    ) -> ReadCompletion {
        if self.worker == Some(ReadWorker::TimedOut(read)) {
            self.worker = None;
            return if self.needs_refresh {
                ReadCompletion::Retired
            } else {
                ReadCompletion::Failed
            };
        }
        if self.worker != Some(ReadWorker::Reading(read)) {
            return ReadCompletion::Retired;
        }
        if !self.current(read, session, &environment) {
            self.retire();
            return ReadCompletion::Retired;
        }
        self.worker = None;
        // Transport failures have no payload stamp: Core may report unscoped
        // revisions. Identity and current environment were already admitted above.
        let result = match response.result {
            Ok(result) => result,
            Err(QueryError::RevisionChanged | QueryError::Cancelled) => {
                // Core rejected this snapshot, not the read itself. Wait for a
                // changed projection or an explicit request instead of replaying
                // identical demand against a GUI snapshot that may still lag.
                self.projection.cancel();
                session.retire_load(read.token);
                return ReadCompletion::Retired;
            }
            Err(error) => {
                session.fail_load(read.token, error.to_string());
                return ReadCompletion::Failed;
            }
        };
        let ViewResponse::Track(track) = result else {
            session.fail_load(read.token, unexpected_response());
            return ReadCompletion::Failed;
        };
        if !self
            .projection
            .accepts(&read.query(), read.generation, response.revisions)
        {
            self.projection.cancel();
            session.retire_load(read.token);
            return ReadCompletion::Retired;
        }
        ReadCompletion::Loaded(session.accept_load(read.token, track))
    }
}

#[cfg(test)]
mod tests;
