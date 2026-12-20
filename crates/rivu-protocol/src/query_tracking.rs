//! Query identity, freshness, and owner-scoped cancellation across consumers and Core.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// One consumer's reusable read generation, independent of every other owner.
#[derive(Debug, Default)]
pub struct QueryEpoch {
    generation: u64,
    shared: Option<Arc<QueryEpochState>>,
}

#[derive(Debug)]
struct QueryEpochState {
    generation: AtomicU64,
    changed: event_listener::Event,
}

impl QueryEpoch {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn cancel(&mut self) {
        self.advance();
    }

    pub fn advance(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(shared) = &self.shared {
            shared.generation.store(self.generation, Ordering::Release);
            shared.changed.notify(usize::MAX);
        }
    }

    /// Allocate once on first submission; later tickets only clone the Arc.
    pub fn ticket(&mut self) -> QueryTicket {
        let shared = self.shared.get_or_insert_with(|| {
            Arc::new(QueryEpochState {
                generation: AtomicU64::new(self.generation),
                changed: event_listener::Event::new(),
            })
        });
        QueryTicket {
            shared: Arc::clone(shared),
            generation: self.generation,
        }
    }
}

impl Drop for QueryEpoch {
    fn drop(&mut self) {
        self.advance();
    }
}

#[derive(Clone, Debug)]
pub struct QueryTicket {
    shared: Arc<QueryEpochState>,
    generation: u64,
}

impl QueryTicket {
    pub fn is_current(&self) -> bool {
        self.shared.generation.load(Ordering::Acquire) == self.generation
    }

    /// Wake when this owner retires the ticket, without a polling task.
    pub async fn cancelled(&self) {
        loop {
            let changed = self.shared.changed.listen();
            if !self.is_current() {
                return;
            }
            changed.await;
        }
    }
}

/// Value receipt for a submission to its issuing tracker.
/// A receipt covers identity and freshness; page demand stays with the consumer.
/// It must not be compared or accepted across different tracker owners.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuerySubmission {
    generation: u64,
}

/// Owns query identity and freshness, never payload or business operations.
/// Page demand and the physical in-flight worker gate stay with the consumer.
#[derive(Debug, Default)]
pub struct QueryTracker {
    identity: Option<crate::model::Query>,
    stamp: Option<crate::model::QueryStamp>,
    generation: QueryEpoch,
}

impl QueryTracker {
    /// Inspect the current query's revision dependencies without rebuilding its identity.
    /// An owner with no query has no revision dependencies yet.
    pub fn revision_impact(
        &self,
        revisions: crate::response::QueryRevisions,
    ) -> crate::model::QueryImpact {
        match (&self.identity, self.stamp) {
            (Some(query), Some(stamp)) => stamp.impact(query.stamp(revisions)),
            _ => crate::model::QueryImpact::default(),
        }
    }

    /// Inspect invalidation facts without changing authority or worker ownership.
    pub fn impact(
        &self,
        query: &crate::model::Query,
        revisions: crate::response::QueryRevisions,
    ) -> crate::model::QueryImpact {
        if !self.matches_identity(query) {
            return crate::model::QueryImpact {
                identity_changed: true,
                payload_changed: false,
                coordinates_changed: true,
            };
        }
        self.stamp
            .expect("a tracked identity has a stamp")
            .impact(query.stamp(revisions))
    }

    pub fn sync(
        &mut self,
        query: &crate::model::Query,
        revisions: crate::response::QueryRevisions,
    ) -> bool {
        let stamp = query.stamp(revisions);
        let identity_changed = !self.matches_identity(query);
        if !identity_changed && self.stamp == Some(stamp) {
            return false;
        }
        if identity_changed {
            self.identity = Some(query.clone());
        }
        self.stamp = Some(stamp);
        self.cancel();
        true
    }

    /// Synchronize demand and capture a value receipt; only identity changes clone the query.
    pub fn submit(
        &mut self,
        query: &crate::model::Query,
        revisions: crate::response::QueryRevisions,
    ) -> QuerySubmission {
        self.sync(query, revisions);
        QuerySubmission {
            generation: self.generation.generation(),
        }
    }

    /// Accept only the issuing tracker's current demand and response version.
    pub fn accepts_submission(
        &self,
        submission: QuerySubmission,
        revisions: crate::response::QueryRevisions,
    ) -> bool {
        submission.generation == self.generation.generation()
            && self
                .identity
                .as_ref()
                .is_some_and(|query| self.stamp == Some(query.stamp(revisions)))
    }

    /// Check a borrowed identity and its captured stamp without rebuilding a request.
    pub fn accepts_stamp(
        &self,
        identity: crate::model::QueryIdentity<'_>,
        generation: u64,
        stamp: crate::model::QueryStamp,
    ) -> bool {
        generation == self.generation()
            && self.stamp == Some(stamp)
            && self
                .identity
                .as_ref()
                .is_some_and(|query| query.identity() == identity)
    }

    pub fn generation(&self) -> u64 {
        self.generation.generation()
    }

    pub fn stamp(&self) -> Option<crate::model::QueryStamp> {
        self.stamp
    }

    pub fn matches_identity(&self, query: &crate::model::Query) -> bool {
        self.identity
            .as_ref()
            .is_some_and(|current| current.identity() == query.identity())
    }

    /// Retiring submissions does not invalidate a still-current cached payload.
    pub fn cancel(&mut self) {
        self.generation.cancel();
    }

    pub fn ticket(&mut self) -> QueryTicket {
        self.generation.ticket()
    }

    pub fn accepts(
        &self,
        query: &crate::model::Query,
        generation: u64,
        revisions: crate::response::QueryRevisions,
    ) -> bool {
        self.accepts_stamp(query.identity(), generation, query.stamp(revisions))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impact_distinguishes_identity_payload_and_coordinates_without_retiring_reads() {
        use crate::{model::Query, response::QueryRevisions};
        let mut tracker = QueryTracker::default();
        let query = Query::QueuePage {
            query: None,
            offset: 0,
            limit: 2,
        };
        let initial = QueryRevisions::default();
        assert!(!tracker.revision_impact(initial).rows_changed());
        let first = tracker.impact(&query, initial);
        assert!(first.identity_changed && first.coordinates_changed && first.rows_changed());
        tracker.sync(&query, initial);
        let ticket = tracker.ticket();
        let generation = tracker.generation();
        let payload = initial.with_bitrate_revision(1);
        let change = tracker.impact(&query, payload);
        assert_eq!(change, tracker.revision_impact(payload));
        assert!(change.payload_changed && change.rows_changed());
        assert!(!change.identity_changed && !change.coordinates_changed);
        assert!(ticket.is_current());
        assert_eq!(tracker.generation(), generation);
        assert!(tracker.sync(&query, payload));
        assert!(!ticket.is_current());
        assert_eq!(
            tracker.impact(&query, payload),
            crate::model::QueryImpact::default()
        );
        let next_page = Query::QueuePage {
            query: None,
            offset: 2,
            limit: 4,
        };
        assert!(!tracker.impact(&next_page, payload).rows_changed());
        let unrelated = QueryRevisions {
            library: 1,
            ..payload
        };
        assert!(!tracker.impact(&query, unrelated).rows_changed());
        let content = QueryRevisions {
            queue: 1,
            ..payload
        };
        let change = tracker.impact(&query, content);
        assert!(change.payload_changed && !change.coordinates_changed);
        let related = QueryRevisions {
            queue_structure: 1,
            ..content
        };
        assert!(tracker.impact(&query, related).coordinates_changed);
        let filtered = Query::QueuePage {
            query: Some("needle".into()),
            offset: 0,
            limit: 2,
        };
        let identity = tracker.impact(&filtered, payload);
        assert!(
            identity.identity_changed && identity.coordinates_changed && identity.rows_changed()
        );
    }

    #[test]
    fn queue_count_then_rows_switches_submission_authority() {
        use crate::{model::Query, response::QueryRevisions};
        let mut tracker = QueryTracker::default();
        let revisions = QueryRevisions {
            queue: 1,
            bitrate: 2,
            ..Default::default()
        };
        let count = Query::QueuePage {
            query: None,
            offset: 0,
            limit: 0,
        };
        let rows = Query::QueuePage {
            query: None,
            offset: 0,
            limit: 20,
        };
        let count_submission = tracker.submit(&count, revisions);
        assert!(tracker.accepts_submission(count_submission, revisions));
        assert!(tracker.impact(&rows, revisions).identity_changed);

        let rows_submission = tracker.submit(&rows, revisions);
        assert!(!tracker.accepts_submission(count_submission, revisions));
        assert!(tracker.accepts_submission(rows_submission, revisions));

        let next_page = Query::QueuePage {
            query: None,
            offset: 20,
            limit: 40,
        };
        assert!(!tracker.sync(&next_page, revisions));
        assert!(tracker.accepts_submission(rows_submission, revisions));
    }

    #[test]
    fn cancellation_wakes_all_ticket_waiters_but_not_another_owner() {
        use std::sync::atomic::AtomicUsize;
        use std::task::{Context, Poll};

        #[derive(Default)]
        struct WakeCount(AtomicUsize);
        impl futures::task::ArcWake for WakeCount {
            fn wake_by_ref(waker: &Arc<Self>) {
                waker.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let mut owner = QueryEpoch::default();
        let mut independent = QueryEpoch::default();
        // A ticket issued after an advance but before sharing still tracks that generation.
        owner.advance();
        let ticket = owner.ticket();
        let independent_ticket = independent.ticket();
        assert!(ticket.is_current());
        let wakes = Arc::new(WakeCount::default());
        let untouched = Arc::new(WakeCount::default());
        let waker = futures::task::waker(Arc::clone(&wakes));
        let other_waker = futures::task::waker(Arc::clone(&untouched));
        let mut context = Context::from_waker(&waker);
        let mut other_context = Context::from_waker(&other_waker);
        let mut first = Box::pin(ticket.cancelled());
        let mut second = Box::pin(ticket.cancelled());
        let mut other = Box::pin(independent_ticket.cancelled());
        assert!(first.as_mut().poll(&mut context).is_pending());
        assert!(second.as_mut().poll(&mut context).is_pending());
        assert!(other.as_mut().poll(&mut other_context).is_pending());
        owner.cancel();
        assert!(!ticket.is_current());
        assert!(independent_ticket.is_current());
        assert!(wakes.0.load(Ordering::Relaxed) >= 2);
        assert_eq!(untouched.0.load(Ordering::Relaxed), 0);
        assert_eq!(first.as_mut().poll(&mut context), Poll::Ready(()));
        assert_eq!(second.as_mut().poll(&mut context), Poll::Ready(()));
        assert!(other.as_mut().poll(&mut other_context).is_pending());

        // Retirement remains sticky for listeners installed after the event.
        assert!(
            Box::pin(ticket.cancelled())
                .as_mut()
                .poll(&mut context)
                .is_ready()
        );
        let replacement = owner.ticket();
        assert!(replacement.is_current());
        let mut next = Box::pin(replacement.cancelled());
        assert!(next.as_mut().poll(&mut context).is_pending());
        drop(owner);
        assert!(!replacement.is_current());
        assert!(next.as_mut().poll(&mut context).is_ready());
    }

    #[test]
    fn identity_changes_and_cancellation_retire_previous_submissions() {
        let mut tracker = QueryTracker::default();
        let revisions = crate::response::QueryRevisions::default();
        let original = crate::model::Query::Track { track_id: 1 };
        let replacement = crate::model::Query::Track { track_id: 2 };

        let first = tracker.submit(&original, revisions);
        assert!(tracker.accepts_submission(first, revisions));
        let changed = tracker.submit(&replacement, revisions);
        assert!(!tracker.accepts_submission(first, revisions));
        assert!(tracker.accepts_submission(changed, revisions));

        tracker.cancel();
        assert!(!tracker.accepts_submission(changed, revisions));
        let resubmitted = tracker.submit(&replacement, revisions);
        assert!(!tracker.accepts_submission(changed, revisions));
        assert!(tracker.accepts_submission(resubmitted, revisions));
    }

    #[test]
    fn submissions_select_relevant_response_revisions() {
        let mut tracker = QueryTracker::default();
        let query = crate::model::Query::LibraryStats;
        let revisions = crate::response::QueryRevisions {
            library: 10,
            ..Default::default()
        };
        let first = tracker.submit(&query, revisions);
        let unrelated_change = crate::response::QueryRevisions {
            structure: 20,
            ..revisions
        };
        assert!(tracker.accepts_submission(first, unrelated_change));
        let unchanged = tracker.submit(&query, unrelated_change);
        assert!(tracker.accepts_submission(first, revisions));
        assert!(tracker.accepts_submission(unchanged, unrelated_change));

        let relevant_change = crate::response::QueryRevisions {
            library: 11,
            ..unrelated_change
        };
        assert!(!tracker.accepts_submission(first, relevant_change));
        let refreshed = tracker.submit(&query, relevant_change);
        assert!(!tracker.accepts_submission(first, revisions));
        assert!(!tracker.accepts_submission(unchanged, relevant_change));
        assert!(!tracker.accepts_submission(refreshed, revisions));
        assert!(tracker.accepts_submission(refreshed, relevant_change));
    }

    #[test]
    fn queue_selection_rejects_foreign_filters_stale_generations_and_changed_ranks() {
        use crate::{
            model::{Query, QueryIdentity},
            response::QueryRevisions,
        };
        let mut tracker = QueryTracker::default();
        let filter = Some("song".to_owned());
        let query = Query::QueueIdentityPage {
            query: filter.clone(),
            offset: 0,
            limit: 1,
        };
        let revisions = QueryRevisions {
            queue_structure: 3,
            queue_filter: 5,
            ..Default::default()
        };
        tracker.sync(&query, revisions);
        let generation = tracker.generation();
        let stamp = query.stamp(revisions);
        let identity = QueryIdentity::QueueIdentityPage(&filter);
        assert!(tracker.accepts_stamp(identity, generation, stamp));
        assert!(!tracker.accepts_stamp(
            QueryIdentity::QueueEntryLocations(&[], &filter),
            generation,
            stamp
        ));
        assert!(!tracker.accepts_stamp(
            QueryIdentity::QueueIdentityPage(&Some("live".into())),
            generation,
            stamp
        ));
        for changed in [
            QueryRevisions {
                queue_filter: 6,
                ..revisions
            },
            QueryRevisions {
                queue_structure: 4,
                ..revisions
            },
        ] {
            assert!(!tracker.accepts_stamp(identity, generation, query.stamp(changed)));
        }
        tracker.cancel();
        assert!(!tracker.accepts_stamp(identity, generation, stamp));
    }

    #[test]
    fn page_offsets_do_not_retire_owner_submissions() {
        let mut tracker = QueryTracker::default();
        let revisions = crate::response::QueryRevisions::default();
        let first_page = crate::model::Query::PlaylistSummaries {
            query: Some("favorites".into()),
            offset: 0,
            limit: 25,
        };
        let next_page = crate::model::Query::PlaylistSummaries {
            query: Some("favorites".into()),
            offset: 25,
            limit: 25,
        };

        let first = tracker.submit(&first_page, revisions);
        let next = tracker.submit(&next_page, revisions);
        assert!(tracker.accepts_submission(first, revisions));
        assert!(tracker.accepts_submission(next, revisions));
        let repeated = tracker.submit(&first_page, revisions);
        assert!(tracker.accepts_submission(first, revisions));
        assert!(tracker.accepts_submission(next, revisions));
        assert!(tracker.accepts_submission(repeated, revisions));
    }
}
