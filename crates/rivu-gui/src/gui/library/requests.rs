//! Library logical demand and physical worker gates have separate lifetimes.
use super::Library;
use crate::gui::library;
use rivu_protocol::{
    model::Query,
    query_tracking::QuerySubmission,
    response::{QueryError, QueryResponse, QueryRevisions, ViewResponse},
};
use std::collections::{HashMap, VecDeque};

pub(super) const DIRECTORY_WORKERS: usize = 4;
#[derive(Default)]
pub(super) struct LibraryRequests {
    generation: u64,
    directory_workers: HashMap<library::TreeBranch, (usize, u64)>,
    directory_queued: VecDeque<(library::TreeBranch, usize)>,
    root_count_worker: Option<usize>,
}
impl LibraryRequests {
    pub(in crate::gui) fn cancel_directory_demand(&mut self) {
        self.directory_queued.clear();
    }

    pub(in crate::gui) fn queue_directory(&mut self, branch: library::TreeBranch, offset: usize) {
        if let Some(index) = self
            .directory_queued
            .iter()
            .position(|(key, _)| key == &branch)
        {
            self.directory_queued.remove(index);
        } else if self.directory_queued.len() == DIRECTORY_WORKERS {
            self.directory_queued.pop_front();
        }
        // Unsubmitted demand owns no pending token; a still-visible dropped row
        // can demand again after any completion, without retaining a visited-tree log.
        self.directory_queued.push_back((branch, offset));
    }

    pub(in crate::gui) fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub(super) fn reads_pending(&self) -> bool {
        !self.directory_workers.is_empty() || self.root_count_worker.is_some()
    }
}
/// Local publication needs a redraw; queued demand alone must wait for a worker.
pub(in crate::gui) struct DirectoryRequest {
    pub(in crate::gui) published: bool,
    pub(in crate::gui) read: Option<DirectoryRead>,
}

/// A physical directory read; cancellation never releases its worker reservation.
pub(in crate::gui) struct DirectoryRead {
    pub(in crate::gui) branch: library::TreeBranch,
    pub(in crate::gui) generation: u64,
    pub(in crate::gui) query: Query,
    pub(in crate::gui) ticket: rivu_protocol::query_tracking::QueryTicket,
    submission: QuerySubmission,
}

pub(in crate::gui) struct RootCountRead {
    pub(in crate::gui) query: Query,
    pub(in crate::gui) ticket: rivu_protocol::query_tracking::QueryTicket,
    generation: u64,
    offset: usize,
}

impl Library {
    pub(in crate::gui) fn prepare_directory_read(
        &mut self,
        branch: library::TreeBranch,
        offset: usize,
        page_size: usize,
        roots: &[std::path::PathBuf],
        revisions: QueryRevisions,
        now: std::time::Instant,
    ) -> DirectoryRequest {
        if self.library.sync_projection(revisions, now) {
            self.requests.cancel_directory_demand();
        }
        if self.library.tree().status(&branch) == library::BranchStatus::Retired {
            return DirectoryRequest {
                published: false,
                read: None,
            };
        }
        let offset = offset / page_size * page_size;
        if self.requests.directory_workers.get(&branch).is_some_and(
            |(worker_offset, generation)| {
                *worker_offset == offset
                    && self.library.tree().request_pending(&branch, *generation)
            },
        ) {
            self.requests
                .directory_queued
                .retain(|(queued, _)| queued != &branch);
            return DirectoryRequest {
                published: false,
                read: None,
            };
        }
        if !branch.is_forest()
            && (self.requests.directory_workers.contains_key(&branch)
                || self.requests.directory_workers.len() >= DIRECTORY_WORKERS)
        {
            self.requests.queue_directory(branch, offset);
            return DirectoryRequest {
                published: false,
                read: None,
            };
        }
        self.requests
            .directory_queued
            .retain(|(queued, _)| queued != &branch);
        let generation = self.requests.next_generation();
        let offset = self
            .library
            .prepare_directory(branch.clone(), offset, page_size, generation);
        if branch.is_forest() {
            let page = self.library.forest_page(roots, offset, page_size);
            self.library
                .accept_directory(&branch, generation, page, now);
            return DirectoryRequest {
                published: true,
                read: None,
            };
        }
        let buffer = self.library.buffer();
        let query = if branch.is_other_tracks() {
            Query::OtherTracksPage {
                query: buffer.query.clone(),
                favorite: buffer.favorite,
                missing: buffer.missing,
                sort: buffer.sort,
                offset,
                limit: page_size,
            }
        } else if self.library.tree_active() {
            Query::DirectoryPage {
                path: branch.path().to_path_buf(),
                query: buffer.query.clone(),
                favorite: buffer.favorite,
                missing: buffer.missing,
                offset,
                limit: page_size,
            }
        } else {
            Query::LibraryRootPage {
                path: branch.path().to_path_buf(),
                query: buffer.query.clone(),
                favorite: buffer.favorite,
                missing: buffer.missing,
                sort: buffer.sort,
                offset,
                limit: page_size,
            }
        };
        self.requests
            .directory_workers
            .insert(branch.clone(), (offset, generation));
        let owner_query = self.library.projection_query();
        let submission = self.library.projection.submit(&owner_query, revisions);
        DirectoryRequest {
            published: false,
            read: Some(DirectoryRead {
                branch,
                generation,
                query,
                submission,
                ticket: self.library.projection.ticket(),
            }),
        }
    }

    pub(in crate::gui) fn directory_read_current(
        &self,
        read: &DirectoryRead,
        revisions: QueryRevisions,
    ) -> bool {
        self.library
            .tree()
            .request_pending(&read.branch, read.generation)
            && self
                .library
                .projection
                .accepts_submission(read.submission, revisions)
    }

    pub(in crate::gui) fn abandon_directory_read(&mut self, read: &DirectoryRead) {
        self.requests.directory_workers.remove(&read.branch);
        self.library.cancel_directory(&read.branch, read.generation);
    }

    pub(in crate::gui) fn complete_directory_read(
        &mut self,
        read: &DirectoryRead,
        revisions: QueryRevisions,
        response: QueryResponse,
        now: std::time::Instant,
    ) -> Option<String> {
        self.requests.directory_workers.remove(&read.branch);
        self.publish_directory_read(read, revisions, response, now)
    }

    pub(super) fn publish_directory_read(
        &mut self,
        read: &DirectoryRead,
        revisions: QueryRevisions,
        response: QueryResponse,
        now: std::time::Instant,
    ) -> Option<String> {
        if !self.directory_read_current(read, revisions) {
            self.library.cancel_directory(&read.branch, read.generation);
            return None;
        }
        if matches!(
            &response.result,
            Err(QueryError::RevisionChanged | QueryError::Cancelled)
        ) || (matches!(
            &response.result,
            Ok(ViewResponse::DirectoryPage(_) | ViewResponse::LibraryPage(_))
        ) && !self
            .library
            .projection
            .accepts_submission(read.submission, response.revisions))
        {
            self.library.retire_directory(&read.branch, read.generation);
            return None;
        }
        let page = match response.result {
            Ok(ViewResponse::DirectoryPage(page))
                if matches!(read.query, Query::DirectoryPage { .. }) =>
            {
                page
            }
            Ok(ViewResponse::LibraryPage(page))
                if matches!(
                    read.query,
                    Query::LibraryRootPage { .. } | Query::OtherTracksPage { .. }
                ) =>
            {
                rivu_protocol::model::Page {
                    total: page.total,
                    rows: page
                        .rows
                        .into_iter()
                        .map(rivu_protocol::model::DirectoryRow::Track)
                        .collect(),
                }
            }
            Err(error) => {
                self.library.fail_directory(&read.branch, read.generation);
                return Some(error.to_string());
            }
            _ => {
                self.library.fail_directory(&read.branch, read.generation);
                return None;
            }
        };
        self.library
            .accept_directory(&read.branch, read.generation, page, now);
        None
    }

    pub(super) fn prune_directory_demand(&mut self) {
        self.requests.directory_queued.retain(|(branch, offset)| {
            branch.is_forest()
                || self
                    .library
                    .tree()
                    .location_index(branch, *offset)
                    .is_some()
        });
    }

    pub(in crate::gui) fn next_directory_demand(
        &mut self,
        demanded: bool,
    ) -> Option<(library::TreeBranch, usize)> {
        if !demanded {
            self.requests.cancel_directory_demand();
            return None;
        }
        self.prune_directory_demand();
        if self.requests.directory_workers.len() >= DIRECTORY_WORKERS {
            return None;
        }
        let index = self
            .requests
            .directory_queued
            .iter()
            .position(|(branch, _)| !self.requests.directory_workers.contains_key(branch))?;
        self.requests.directory_queued.remove(index)
    }

    pub(in crate::gui) fn prepare_root_count_read(
        &mut self,
        roots: &[std::path::PathBuf],
        structure: u64,
        now: std::time::Instant,
    ) -> Option<RootCountRead> {
        self.library.sync_root_counts(roots, structure, now);
        if self.requests.root_count_worker.is_some() || self.library.root_counts_settled() {
            return None;
        }
        let (generation, offset) = self.library.begin_root_counts(roots, structure, now);
        let offset = offset?;
        self.requests.root_count_worker = Some(offset);
        Some(RootCountRead {
            query: Query::LibraryRootCounts {
                roots: roots
                    [offset..(offset + rivu_protocol::model::MAX_QUERY_ROWS).min(roots.len())]
                    .to_vec(),
            },
            ticket: self.library.root_count_ticket(),
            generation,
            offset,
        })
    }

    pub(in crate::gui) fn complete_root_count_read(
        &mut self,
        read: RootCountRead,
        roots: &[std::path::PathBuf],
        revisions: QueryRevisions,
        response: QueryResponse,
    ) -> Option<String> {
        self.retire_root_count_read(&read);
        self.publish_root_count_read(&read, roots, revisions, response)
    }

    pub(super) fn retire_root_count_read(&mut self, read: &RootCountRead) {
        if self.requests.root_count_worker == Some(read.offset) {
            self.requests.root_count_worker = None;
        }
    }

    pub(super) fn publish_root_count_read(
        &mut self,
        read: &RootCountRead,
        roots: &[std::path::PathBuf],
        revisions: QueryRevisions,
        response: QueryResponse,
    ) -> Option<String> {
        if !self
            .library
            .counts_current(read.generation, roots, revisions.structure)
        {
            return None;
        }
        if matches!(&response.result, Ok(ViewResponse::LibraryRootCounts(_)))
            && read.query.stamp(response.revisions) != read.query.stamp(revisions)
        {
            self.library.retire_root_counts(read.generation);
            return None;
        }
        match response.result {
            Ok(ViewResponse::LibraryRootCounts(counts)) => {
                self.library
                    .accept_root_counts(read.generation, read.offset, counts)
            }
            Err(QueryError::RevisionChanged | QueryError::Cancelled) => {
                self.library.retire_root_counts(read.generation);
            }
            Err(error) => {
                self.library.fail_root_counts(read.generation, read.offset);
                return Some(error.to_string());
            }
            _ => self.library.fail_root_counts(read.generation, read.offset),
        }
        None
    }
}

#[cfg(test)]
mod tests;
