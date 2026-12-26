//! Versioned post-acceptance invalidation events and bounded cursor log (PROTOCOL.md §8, W05).

use crate::scope::ScopeHandle;
use serde::{Deserialize, Serialize};
use smd_types::{BlockId, DocumentId, Epoch, ErrorKind, Result, Sequence, SmdError, TransactionId};
use std::collections::VecDeque;
use std::sync::Mutex;

/// Published only AFTER durable commit and atomic workspace-root publication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidationEvent {
    pub epoch: Epoch,
    pub sequence: Sequence,
    pub transaction_id: TransactionId,
    pub touched_documents: Vec<DocumentId>,
    pub created_documents: Vec<DocumentId>,
    pub deleted_documents: Vec<DocumentId>,
    pub touched_blocks: Vec<BlockId>,
    pub invalidated_scopes: Vec<ScopeHandle>,
}

/// Cursor into the authoritative post-acceptance change stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventCursor {
    pub epoch: Epoch,
    pub sequence: Sequence,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventPage {
    pub events: Vec<InvalidationEvent>,
    pub next_cursor: EventCursor,
}

struct Inner {
    epoch: Epoch,
    head_sequence: Sequence,
    oldest_retained_sequence: Sequence,
    max_events: usize,
    events: VecDeque<InvalidationEvent>,
}

/// Bounded in-memory post-acceptance invalidation stream.
pub struct EventLog {
    inner: Mutex<Inner>,
}

impl EventLog {
    pub const DEFAULT_MAX_EVENTS: usize = 4_096;

    pub fn new(epoch: Epoch, initial_sequence: Sequence, max_events: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                epoch,
                head_sequence: initial_sequence,
                oldest_retained_sequence: initial_sequence,
                max_events: max_events.max(1),
                events: VecDeque::new(),
            }),
        }
    }

    pub fn head_cursor(&self) -> EventCursor {
        let guard = self.inner.lock().expect("event log lock");
        EventCursor {
            epoch: guard.epoch,
            sequence: guard.head_sequence,
        }
    }

    /// Append a newly accepted event. Must be called ONLY after durable commit and publication.
    pub fn publish(&self, event: InvalidationEvent) {
        let mut guard = self.inner.lock().expect("event log lock");
        guard.head_sequence = event.sequence;
        guard.events.push_back(event);
        while guard.events.len() > guard.max_events {
            if let Some(evicted) = guard.events.pop_front() {
                guard.oldest_retained_sequence = evicted.sequence;
            }
        }
    }

    /// Reset log state after recovery or epoch change.
    pub fn reset(&self, epoch: Epoch, sequence: Sequence) {
        let mut guard = self.inner.lock().expect("event log lock");
        guard.epoch = epoch;
        guard.head_sequence = sequence;
        guard.oldest_retained_sequence = sequence;
        guard.events.clear();
    }

    /// Read ordered events strictly after `cursor` (or return current head cursor when `None`).
    /// Returns `RESYNC_REQUIRED` when `cursor` belongs to another epoch or precedes retention.
    pub fn read_since(&self, cursor: Option<EventCursor>, limit: usize) -> Result<EventPage> {
        let limit = limit.clamp(1, 1_000);
        let guard = self.inner.lock().expect("event log lock");
        let Some(cursor) = cursor else {
            return Ok(EventPage {
                events: Vec::new(),
                next_cursor: EventCursor {
                    epoch: guard.epoch,
                    sequence: guard.head_sequence,
                },
            });
        };
        if cursor.epoch != guard.epoch {
            return Err(SmdError::new(
                ErrorKind::ResyncRequired,
                "event cursor belongs to another workspace epoch",
            ));
        }
        if cursor.sequence < guard.oldest_retained_sequence {
            return Err(SmdError::new(
                ErrorKind::ResyncRequired,
                format!(
                    "event cursor sequence {} precedes retained event history ({})",
                    cursor.sequence, guard.oldest_retained_sequence
                ),
            ));
        }
        if cursor.sequence > guard.head_sequence {
            return Err(SmdError::new(
                ErrorKind::InvalidRevision,
                "event cursor sequence exceeds current accepted head",
            ));
        }

        let mut events = Vec::new();
        let mut last_seq = cursor.sequence;
        for event in &guard.events {
            if event.sequence > cursor.sequence {
                last_seq = event.sequence;
                events.push(event.clone());
                if events.len() >= limit {
                    break;
                }
            }
        }
        Ok(EventPage {
            events,
            next_cursor: EventCursor {
                epoch: guard.epoch,
                sequence: last_seq,
            },
        })
    }
}
