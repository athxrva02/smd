use smd_core::{
    Clock, DeterministicIds, DurableEngine, EngineConfig, EngineFailpoint, Operation,
    ProposalRequest,
};
use smd_daemon::{
    AuthorityLock, CancelOutcome, FairAdmissionQueue, HealthState, LockOwnerMetadata,
    MaintenanceConfig, MaintenanceCoordinator, MemoryAccountant, WorkspacePaths,
    default_worker_count, resolve_worker_count,
};
use smd_types::{Dialect, ErrorKind, WorkspaceId};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::Uuid;

struct ManualClock(AtomicU64);
impl ManualClock {
    fn new(start: u64) -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(start)))
    }
    fn advance(&self, delta: u64) {
        self.0.fetch_add(delta, Ordering::SeqCst);
    }
}
impl Clock for ManualClock {
    fn now_millis(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[test]
fn second_authority_fails_safely_and_lock_inode_remains_stable() {
    let dir = tempfile::tempdir().unwrap();
    let paths = WorkspacePaths::new(dir.path());
    let server1 = Uuid::new_v4();
    let server2 = Uuid::new_v4();

    let lock1 = AuthorityLock::acquire(&paths, server1, 1_000).unwrap();
    assert_eq!(lock1.owner().server_instance_id, server1);

    // Owner metadata is written cleanly for diagnostics.
    let meta_bytes = fs::read(lock1.path()).unwrap();
    let parsed: LockOwnerMetadata = serde_json::from_slice(&meta_bytes).unwrap();
    assert_eq!(parsed.server_instance_id, server1);
    assert_eq!(parsed.pid, std::process::id());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&paths.smd_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&paths.lock_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Second concurrent authority MUST fail safely with Busy!
    let err = AuthorityLock::acquire(&paths, server2, 2_000)
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::Busy);

    #[cfg(unix)]
    let inode_before = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&paths.lock_path).unwrap().ino()
    };

    // Release first lock; file remains intact on disk with same inode and can be re-acquired.
    drop(lock1);
    assert!(paths.lock_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&paths.lock_path).unwrap().ino(), inode_before);
    }

    let lock2 = AuthorityLock::acquire(&paths, server2, 3_000).unwrap();
    assert_eq!(lock2.owner().server_instance_id, server2);
}

#[test]
fn fair_round_robin_queue_caps_memory_reservations_and_cancellation() {
    assert!((1..=4).contains(&default_worker_count()));
    assert_eq!(resolve_worker_count(Some(6)), 6);
    assert_eq!(resolve_worker_count(Some(0)), 1);

    let memory = MemoryAccountant::new(1000);
    let queue = FairAdmissionQueue::new(6, 500, memory.clone());

    // Flooder enqueues 3 items; alice and bob enqueue 1 each.
    let c_f1 = queue.enqueue("flooder", "f1", 50, 50).unwrap();
    let c_f2 = queue.enqueue("flooder", "f2", 50, 50).unwrap();
    let _c_f3 = queue.enqueue("flooder", "f3", 50, 50).unwrap();
    let _c_a1 = queue.enqueue("alice", "a1", 50, 50).unwrap();
    let _c_b1 = queue.enqueue("bob", "b1", 50, 50).unwrap();
    assert_eq!(memory.used_bytes(), 500);
    assert_eq!(queue.stats().queued_count, 5);
    assert_eq!(queue.stats().queued_bytes, 250);

    // Count cap (6) and byte cap (500) enforce bounded overload cleanly.
    let byte_over = queue.enqueue("carol", "big", 300, 0).err().unwrap();
    assert_eq!(byte_over.kind, ErrorKind::Busy);
    let _c_a2 = queue.enqueue("alice", "a2", 50, 50).unwrap();
    assert_eq!(queue.stats().queued_count, 6);
    let count_over = queue.enqueue("carol", "too-many", 10, 0).err().unwrap();
    assert_eq!(count_over.kind, ErrorKind::Busy);
    assert_eq!(queue.stats().rejected_overload, 2);

    // Cancelling f2 before commit releases its memory reservation immediately on reap!
    assert_eq!(c_f2.cancel(), CancelOutcome::CancelledBeforeCommit);
    assert_eq!(queue.reap_all_cancelled(), 1);
    assert_eq!(queue.stats().queued_count, 5);
    assert_eq!(memory.used_bytes(), 500);

    // Per-principal round-robin scheduling prevents flooder from starving alice & bob!
    let mut order = Vec::new();
    while let Some(item) = queue.pop_next() {
        if item.payload == "f1" {
            // Once commit starts, cancellation reports UncertainCommitStarted!
            assert!(item.cancel.mark_commit_started());
            assert_eq!(c_f1.cancel(), CancelOutcome::UncertainCommitStarted);
        }
        order.push(item.payload);
    }
    assert_eq!(order, vec!["f1", "a1", "b1", "f3", "a2"]);
    // All memory reservations released after items drop!
    assert_eq!(memory.used_bytes(), 0);
    assert_eq!(memory.peak_bytes(), 600);

    // Stopping admission blocks new work cleanly.
    queue.stop_admission();
    let stopped = queue.enqueue("alice", "late", 10, 0).err().unwrap();
    assert_eq!(stopped.kind, ErrorKind::Busy);
    queue.resume_admission();
    queue.enqueue("alice", "ok", 10, 0).unwrap();
    assert_eq!(queue.drain_all().len(), 1);
    assert_eq!(memory.used_bytes(), 0);
}

#[test]
fn maintenance_evicts_expired_contexts_and_unpinned_docs_checkpoints_wal_and_tracks_health() {
    let dir = tempfile::tempdir().unwrap();
    let paths = WorkspacePaths::new(dir.path());
    let _lock = AuthorityLock::acquire(&paths, Uuid::new_v4(), 1_000).unwrap();
    let clock = ManualClock::new(10_000);

    let engine = DurableEngine::create_with_sources(
        &paths.state_db_path,
        WorkspaceId::new(),
        EngineConfig::default(),
        clock.clone(),
        Box::new(DeterministicIds::new(5)),
    )
    .unwrap();

    // Create two documents so WAL has frames and resident cache can be populated.
    let mut doc_ids = Vec::new();
    for (name, body) in [
        ("a.md", "# A\n\n".to_string() + &"alpha ".repeat(100) + "\n"),
        ("b.md", "# B\n\n".to_string() + &"beta ".repeat(100) + "\n"),
    ] {
        let (lease, _) = engine
            .open_context("seed", None, Some(5_000), false)
            .unwrap();
        let (cat_rev, _) = engine.observe_catalog(lease.context_id, "seed").unwrap();
        let prop = engine
            .propose(
                "seed",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::CreateDocument {
                        path: name.into(),
                        expected_catalog: cat_rev,
                        dialect: Dialect::CommonMark,
                        markdown: body,
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        let out = engine
            .commit("seed", prop.proposal_id, &prop.commit_ticket)
            .unwrap();
        doc_ids.push(out.created_documents[0]);
        engine.close_context(lease.context_id);
    }

    // Open one context that will expire soon, and pin doc_ids[0] with an active Arc while leaving doc_ids[1] unpinned.
    let (_expiring_lease, _) = engine
        .open_context("alice", None, Some(1_000), false)
        .unwrap();
    let snap = engine.latest_snapshot().unwrap();
    let pinned_doc0 = engine.load_document(&snap, doc_ids[0]).unwrap();
    let _loaded_doc1 = engine.load_document(&snap, doc_ids[1]).unwrap();
    drop(_loaded_doc1);
    assert_eq!(engine.catalog_stats().resident_documents, 2);

    // Advance clock past alice's context expiry.
    clock.advance(5_000);

    let memory = MemoryAccountant::new(1024 * 1024);
    let queue: FairAdmissionQueue<()> = FairAdmissionQueue::new(16, 1024, memory.clone());
    let maint = MaintenanceCoordinator::new(MaintenanceConfig {
        wal_checkpoint_trigger_bytes: 1, // Force passive checkpoint on any non-empty WAL!
        wal_soft_limit_bytes: 64 * 1024 * 1024,
        wal_hard_limit_bytes: 128 * 1024 * 1024,
        resident_cache_budget_bytes: 1, // Force eviction of unpinned resident docs!
        max_evictions_per_tick: 16,
        reclaimer_capacity: 64,
        reclaimer_throttle_watermark: 48,
    });

    let tick = maint.run_tick(&engine).unwrap();
    assert_eq!(tick.expired_contexts_evicted, 1);
    assert_eq!(
        tick.resident_docs_evicted, 1,
        "pinned doc0 must stay resident while unpinned doc1 evicts"
    );
    assert!(tick.wal_checkpoint_ran);
    assert_eq!(engine.catalog_stats().resident_documents, 1);
    drop(pinned_doc0);

    let health = maint.health_report(&engine, &memory, queue.stats());
    assert_eq!(health.state, HealthState::Healthy);
    assert!(health.admission_allowed);
    assert_eq!(health.head_sequence, 2);
    assert_eq!(health.active_contexts, 0);

    // Trigger post-persist-before-publish failure -> health reports RecoveryRequired and blocks admission!
    let (lease, _) = engine.open_context("alice", None, None, false).unwrap();
    let (cat_rev, _) = engine.observe_catalog(lease.context_id, "alice").unwrap();
    let prop = engine
        .propose(
            "alice",
            ProposalRequest {
                context_id: lease.context_id,
                operations: vec![Operation::CreateDocument {
                    path: "c.md".into(),
                    expected_catalog: cat_rev,
                    dialect: Dialect::CommonMark,
                    markdown: "# C\n".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();
    engine
        .faults()
        .arm_once(EngineFailpoint::AfterPersistBeforePublish);
    let err = engine
        .commit("alice", prop.proposal_id, &prop.commit_ticket)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::RecoveryRequired);

    let halted_health = maint.health_report(&engine, &memory, queue.stats());
    assert_eq!(halted_health.state, HealthState::RecoveryRequired);
    assert!(!halted_health.admission_allowed);
    assert_eq!(
        maint.check_write_admission(&engine).unwrap_err().kind,
        ErrorKind::RecoveryRequired
    );

    // Shutdown cleanly joins the async reclaimer thread and transitions health to ShuttingDown.
    maint.shutdown();
    let down = maint.health_report(&engine, &memory, queue.stats());
    assert_eq!(down.state, HealthState::ShuttingDown);
    assert!(!down.admission_allowed);
}
