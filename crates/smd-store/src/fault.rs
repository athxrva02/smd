//! Deterministic storage failpoints for testing atomicity, rollback, disk-full,
//! and post-commit uncertainty handling without altering production semantics.

use crate::error::{StoreError, StoreResult};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Failpoint {
    BeforeProposalWrite,
    AfterProposalWrite,
    BeforeObjectInsert,
    AfterObjectInsert,
    AfterVersionInsert,
    AfterIdentityInsert,
    AfterAttemptInsert,
    BeforeCommit,
    AfterCommitBeforeReturn,
    BeforeCheckpointComplete,
    DuringMigration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultMode {
    /// Fail once with `StoreError::FaultInjected(point)`.
    Once,
    /// Fail once with a simulated `ENOSPC` / disk-full I/O error.
    DiskFullOnce,
    /// Always fail with `StoreError::FaultInjected(point)` until cleared.
    Always,
}

#[derive(Default)]
struct State {
    armed: BTreeMap<Failpoint, FaultMode>,
    fired: Vec<Failpoint>,
}

/// Thread-safe deterministic failpoint controller. Disabled by default.
#[derive(Clone, Default)]
pub struct FaultInjector {
    state: Arc<Mutex<State>>,
}

impl FaultInjector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn arm(&self, point: Failpoint, mode: FaultMode) {
        let mut guard = self.state.lock().expect("fault injector lock");
        guard.armed.insert(point, mode);
    }

    pub fn clear(&self, point: Failpoint) {
        let mut guard = self.state.lock().expect("fault injector lock");
        guard.armed.remove(&point);
    }

    pub fn clear_all(&self) {
        let mut guard = self.state.lock().expect("fault injector lock");
        guard.armed.clear();
    }

    pub fn fired(&self) -> Vec<Failpoint> {
        let guard = self.state.lock().expect("fault injector lock");
        guard.fired.clone()
    }

    pub(crate) fn trigger(&self, point: Failpoint) -> StoreResult<()> {
        let mut guard = self.state.lock().expect("fault injector lock");
        let Some(mode) = guard.armed.get(&point).copied() else {
            return Ok(());
        };
        guard.fired.push(point);
        match mode {
            FaultMode::Once => {
                guard.armed.remove(&point);
                Err(StoreError::FaultInjected(point))
            }
            FaultMode::DiskFullOnce => {
                guard.armed.remove(&point);
                Err(StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    format!("simulated ENOSPC at {point:?}"),
                )))
            }
            FaultMode::Always => Err(StoreError::FaultInjected(point)),
        }
    }
}
