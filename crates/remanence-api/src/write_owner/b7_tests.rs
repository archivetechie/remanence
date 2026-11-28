//! Obligation regressions using real native commits and model-only drive I/O.
use super::*;
use crate::closeout_obligation::{scan, summary};
use remanence_state::library_log as b7lib;

/// Release the bound authority while retaining its temporary root and API attachments.
/// Reopening delegates to the same production root/configuration used by the writer.
struct B7rRoot {
    typed: crate::tests::TypedRoot,
    paths: remanence_state::StatePaths,
    config: remanence_state::RemConfig,
    manifest: remanence_state::authority_manifest::AuthorityManifest,
    library_snapshot: Option<Arc<RwLock<Arc<crate::LibrarySnapshot>>>>,
    drive_pool: Option<DrivePool>,
    operations: crate::operations::OperationRegistry,
}

impl B7rRoot {
    fn release(root: DurabilityRoot, api: crate::ApiState) -> Self {
        let paths = root.state.paths().clone();
        let config = root.state.config().clone();
        let manifest = root.state.library_runtime().manifest().clone();
        let library_snapshot = api.library_snapshot.clone();
        let drive_pool = api.drive_pool.clone();
        let operations = api.operations.clone();
        drop(api);
        let DurabilityRoot { state, mut typed } = root;
        drop(state);
        typed.release();
        Self {
            typed,
            paths,
            config,
            manifest,
            library_snapshot,
            drive_pool,
            operations,
        }
    }

    fn reopen(self) -> Result<(DurabilityRoot, crate::ApiState), remanence_state::StateError> {
        let state = remanence_state::StateHandle::open_with_config(self.paths, self.config)?;
        let root = DurabilityRoot {
            state,
            typed: self.typed,
        };
        let mut api = root.api_state();
        api.library_snapshot = self.library_snapshot;
        api.drive_pool = self.drive_pool;
        api.operations = self.operations;
        Ok((root, api))
    }
}

/// Read the entire received library history with all runtime clones released.
/// Segment bytes retain the full source, including records outside applied projections.
fn b7r_received(
    root: &B7rRoot,
    segments: &mut BTreeMap<String, Vec<u8>>,
) -> (
    b7lib::store::Replay,
    Vec<(b7lib::Record, b7lib::store::Receipt)>,
) {
    let manifest = remanence_state::authority_manifest::AuthorityManifest::preflight(&root.paths)
        .unwrap()
        .unwrap();
    assert_eq!(manifest, root.manifest);
    let view =
        b7lib::native_view::NativeTapeView::probe(manifest.tape_root(), &root.paths.sqlite_path)
            .unwrap();
    let mut received = Vec::new();
    let replay = b7lib::store::replay_observed_with_received(
        manifest.library_root(),
        manifest.library_uuid(),
        &view,
        &mut |_| Ok(()),
        &mut |record, receipt| {
            received.push((record.clone(), receipt.clone()));
            Ok(())
        },
    )
    .unwrap();
    assert!(
        replay.refusal.is_none(),
        "received replay refusal: {:?}",
        replay.refusal
    );
    assert!(replay.fold.pending.is_empty());
    assert!(received.iter().any(|(record, _)| {
        record.reprovision().is_some_and(|provision| {
            provision.tape.uuid == TAPE
                && provision.tape.incarnation == 1
                && provision.label.as_ref().map(|label| label.as_str()) == Some(BARCODE)
                && provision.label_provenance == Some(b7lib::LabelProvenance::Operator)
                && provision.medium.record_size == BLOCK
                && provision.parity_scheme.is_some()
        })
    }));
    *segments = replay
        .segments
        .iter()
        .map(|segment| {
            assert!(matches!(
                segment.tail,
                remanence_state::log_frame::Tail::Complete
            ));
            assert_eq!(
                segment.header.as_ref().unwrap().log_uuid,
                manifest.library_uuid()
            );
            let bytes = std::fs::read(manifest.library_root().join(&segment.name)).unwrap();
            assert_eq!(segment.through, bytes.len() as u64);
            (segment.name.clone(), bytes)
        })
        .collect();
    (replay, received)
}

/// Observe candidate frames and refuse exactly the armed terminal append before host effect.
/// The durable-file wrapper performs all successful host writes and namespace operations.
#[derive(Clone)]
struct B7rLibraryFault {
    library_uuid: b7lib::Id,
    tail: Arc<Mutex<(u64, b7lib::Hash)>>,
    frames: Arc<Mutex<Vec<(b7lib::Record, b7lib::store::Receipt)>>>,
    target: Arc<Mutex<Option<(b7lib::Id, b7lib::DecisionRef)>>>,
    tripped: Arc<Mutex<Vec<(b7lib::Record, b7lib::store::Receipt)>>>,
}

impl B7rLibraryFault {
    fn new(library_uuid: b7lib::Id, replay: &b7lib::store::Replay) -> Self {
        Self {
            library_uuid,
            tail: Arc::new(Mutex::new((replay.last_sequence, replay.terminal_hash))),
            frames: Default::default(),
            target: Default::default(),
            tripped: Default::default(),
        }
    }

    fn arm(&self, operation: b7lib::Id) {
        let tail = self.tail.lock().unwrap();
        let frames = self.frames.lock().unwrap();
        let (record, receipt) = frames.last().unwrap();
        let started = record.operation_recorded().unwrap();
        assert_eq!(started.operation, operation);
        assert_eq!(started.kind, b7lib::OperationKind::TapeCloseout);
        assert!(matches!(started.event, b7lib::OperationEvent::Started(_)));
        assert_eq!(tail.0, receipt.sequence);
        *self.target.lock().unwrap() = Some((
            operation,
            b7lib::DecisionRef {
                sequence: receipt.sequence,
                record_uuid: receipt.record_uuid,
            },
        ));
    }
}

/// Per-handle adapter; successful operations are intentionally effect-free here.
struct B7rLibraryFaultFile(B7rLibraryFault);

impl remanence_library::durable_file::DurableFile for B7rLibraryFaultFile {
    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let mut tail = self.0.tail.lock().unwrap();
        if bytes.len() == b7lib::codec::HEADER_LEN as usize {
            if let Ok(header) = b7lib::codec::Header::decode(&mut &bytes[..], self.0.library_uuid) {
                assert_eq!(header.first_sequence, tail.0 + 1);
                assert_eq!(header.previous_segment_hash, tail.1);
                return Ok(());
            }
        }
        let mut decoder = b7lib::codec::Decoder::at(bytes, tail.0 + 1, 0);
        let frame = decoder
            .next_frame()
            .map_err(std::io::Error::other)?
            .ok_or_else(|| std::io::Error::other("missing candidate frame"))?;
        let hash = b7lib::codec::verify(&frame, tail.1).map_err(std::io::Error::other)?;
        assert_eq!(frame.end, bytes.len() as u64);
        let receipt = b7lib::store::Receipt {
            sequence: frame.sequence,
            record_uuid: frame.record.envelope.record_uuid,
            record_hash: hash,
            synced: false,
        };
        let candidate = (frame.record, receipt);
        self.0.frames.lock().unwrap().push(candidate.clone());
        let mut target = self.0.target.lock().unwrap();
        if let Some((operation, previous)) = *target {
            if candidate.0.operation_recorded().is_some_and(|value| {
                value.operation == operation
                    && value.kind == b7lib::OperationKind::TapeCloseout
                    && value.previous == Some(previous)
                    && matches!(value.event, b7lib::OperationEvent::Failed(_))
            }) {
                assert_eq!(candidate.1.sequence, previous.sequence + 1);
                self.0.tripped.lock().unwrap().push(candidate);
                *target = None;
                return Err(std::io::Error::other("injected terminal append failure"));
            }
        }
        *tail = (candidate.1.sequence, hash);
        Ok(())
    }

    fn sync(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl remanence_library::durable_file::DurableDirectory for B7rLibraryFault {
    fn create(
        &self,
        path: &Path,
    ) -> std::io::Result<Box<dyn remanence_library::durable_file::DurableFile>> {
        self.open(path)
    }
    fn open(
        &self,
        _: &Path,
    ) -> std::io::Result<Box<dyn remanence_library::durable_file::DurableFile>> {
        Ok(Box::new(B7rLibraryFaultFile(self.clone())))
    }
    fn rename(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        Ok(())
    }
    fn rename_noreplace(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        Ok(())
    }
    fn sync(&self, _: &Path) -> std::io::Result<()> {
        Ok(())
    }
    fn set_len(&self, _: &Path, _: u64) -> std::io::Result<()> {
        Ok(())
    }
}

/// Commit a short epoch, then exercise the B6c cutoff to leave durable debt.
#[allow(dead_code)]
pub(super) async fn due_tape(root: &Path) -> Arc<Mutex<VirtualWorld>> {
    let world = setup(root);
    let lifecycle = DrivePoolLifecycle::default();
    let (tx, opened, thread) = open_writer_configured(
        root,
        open_model_library(world.clone()),
        selected(),
        |cfg, _| cfg.lifecycle = Some(lifecycle.clone()),
    )
    .await;
    let id = opened.unwrap();
    append_actor_test_file(&tx, id, root.join("saved"), "saved", "saved", b"committed").await;
    let (reply, received) = oneshot::channel();
    tx.send(DriveCommand::Checkpoint {
        session_id: id,
        trigger: CheckpointTrigger::Explicit,
        expected_batch_id: None,
        reply: Some(reply),
    })
    .await
    .unwrap();
    received.await.unwrap().unwrap();
    let state = state(root);
    scan(&state).unwrap();
    assert!(
        state.closeout_work.contains((TAPE, 1)),
        "live owner debt is observable without stealing its lease"
    );
    assert!(summary(&state, TAPE).unwrap().open_session.is_some());
    lifecycle
        .shutdown_deadline
        .set(std::time::Instant::now())
        .unwrap();
    lifecycle.shutting_down.store(true, Ordering::SeqCst);
    let (reply, received) = oneshot::channel();
    tx.send(DriveCommand::Abort {
        session_id: id,
        reason: Some("deadline test".into()),
        reply,
    })
    .await
    .unwrap();
    received.await.unwrap().unwrap();
    thread.join().unwrap();
    assert!(summary(&state, TAPE).unwrap().closeout_due());
    world
}
pub(super) fn state(root: &Path) -> crate::ApiState {
    let mut s = crate::ApiState::new_with_pool_configs(
        remanence_state::projector::open(root.join("state.sqlite")).unwrap(),
        vec![pool()],
    );
    s.checkpoint_journal_dir = Arc::new(root.join("journals/tapes"));
    s.audit_dir = Arc::new(root.join("audit"));
    s.drive_idle_unload_seconds = 0;
    s
}

#[tokio::test]
async fn b7_restart_replays_deadline_and_crash_debt_without_ending_or_mounting() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let before = world.lock().unwrap().command_log.len();
    let state = root.api_state();
    scan(&state).unwrap();
    scan(&state).unwrap();
    assert!(state.closeout_work.contains((TAPE, 1)));
    let s = summary(&state, TAPE).unwrap();
    assert_eq!(
        s.last_session_end.unwrap().reason,
        remanence_state::tape_log::SessionEndReason::GracefulShutdown
    );
    // Remove the last metadata group to recreate the crash cut after Committed.
    let path = remanence_state::TapeAuthority::list_entries(&*state.checkpoint_journal_dir)
        .unwrap()
        .pop()
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mut cursor = std::io::Cursor::new(&bytes);
    remanence_state::tape_log::store::Header::decode(&mut cursor, TAPE).unwrap();
    let mut decoder = remanence_state::tape_log::codec::Decoder::at(
        &bytes[cursor.position() as usize..],
        1,
        cursor.position(),
    );
    let mut end = None;
    while let Some(frame) = decoder.next_frame().unwrap() {
        if matches!(
            frame.record,
            remanence_state::tape_log::Record::SessionEnded(_)
        ) {
            end = Some(frame.offset);
        }
    }
    let released = B7rRoot::release(root, state);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(end.unwrap())
        .unwrap();
    // Startup fences this tape's SQL-ahead cut without synthesizing a native ending.
    let (_root, restarted) = released.reopen().unwrap();
    scan(&restarted).unwrap();
    assert!(restarted.closeout_work.contains((TAPE, 1)));
    assert!(
        summary(&restarted, TAPE).unwrap().open_session.is_some(),
        "scan cannot synthesize crash endings"
    );
    assert_eq!(world.lock().unwrap().command_log.len(), before);
}
#[allow(dead_code)]
fn state_for_crash(root: &Path) -> crate::ApiState {
    state(root)
}

/// B4b flips this to kept. A retirement stored only by the writable catalog
/// suppresses live debt, but startup recreates that debt after SQLite loss.
#[tokio::test]
async fn current_empty_rebuild_retired_closeout_debt_exclusion_lost() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let before_commands = world.lock().unwrap().command_log.len();
    let released = {
        let state = root.api_state();
        scan(&state).unwrap();
        assert!(state.closeout_work.contains((TAPE, 1)));
        {
            let mut index = state.catalog.write_handle();
            if let Some(pool) = &state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        }
        .retire_tape(remanence_state::RetireTapeInput {
            tape_uuid: TAPE,
            reason: "retired medium".into(),
        })
        .unwrap();
        scan(&state).unwrap();
        assert!(!state.closeout_work.contains((TAPE, 1)));
        B7rRoot::release(root, state)
    };
    std::fs::remove_file(&released.paths.sqlite_path).unwrap();
    for suffix in ["-wal", "-shm"] {
        let mut path = released.paths.sqlite_path.as_os_str().to_os_string();
        path.push(suffix);
        match std::fs::remove_file(path) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => panic!("remove disposable SQLite sidecar: {e}"),
        }
    }
    let (_root, state) = released.reopen().unwrap();
    scan(&state).unwrap();
    assert!(state.closeout_work.contains((TAPE, 1)));
    assert_ne!(
        state
            .index()
            .unwrap()
            .get_tape(&TAPE)
            .unwrap()
            .unwrap()
            .state,
        "retired"
    );
    assert_eq!(world.lock().unwrap().command_log.len(), before_commands);
}

#[tokio::test]
async fn b7_out_of_scope_debt_is_visible_and_never_worked() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    for foreign_library in [true, false] {
        let mut state = root.api_state();
        let library = open_model_library(world.clone());
        state.library_snapshot = Some(library_snapshot_cell(library.library().clone()));
        let (changer, mut changer_rx) = mpsc::channel(2);
        let (drive, mut drive_rx) = mpsc::channel(2);
        let serial = if foreign_library {
            "UNCONFIGURED"
        } else {
            LIBRARY
        };
        let bay = if foreign_library { BAY } else { BAY + 1 };
        let pool = DrivePool::new_for_library(
            serial,
            changer,
            HashMap::from([(bay, drive)]),
            Arc::new(HashMap::from([(bay, AtomicBool::new(false))])),
        );
        state.drive_pool = Some(pool);
        let before = summary(&state, TAPE).unwrap().last_closed_sequence;
        scan(&state).unwrap();
        let mut live = pb::GetLiveStatusResponse::default();
        state.refresh_closeout_surfaces(&mut live).unwrap();
        assert_eq!(live.closeout_debt.len(), 1);
        assert_eq!(live.closeout_debt[0].tape_uuid, TAPE);
        assert_eq!(live.closeout_debt[0].closeout_due, Some(true));
        crate::mount::service_closeout_obligation(&state, TAPE, 1)
            .await
            .unwrap_err();
        assert_eq!(summary(&state, TAPE).unwrap().last_closed_sequence, before);
        assert!(drive_rx.try_recv().is_err());
        assert!(changer_rx.try_recv().is_err());
        assert!(state.closeout_work.contains((TAPE, 1)));
    }
}

#[tokio::test]
async fn b7_projection_failure_preserves_startup_queue_and_read_errors() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let state = root.api_state();
    let db = rusqlite::Connection::open(&*state.index_path).unwrap();
    db.execute_batch("CREATE TRIGGER fail_b7_projection BEFORE UPDATE ON tapes BEGIN SELECT RAISE(ABORT, 'injected projection failure'); END;").unwrap();
    crate::startup_checkpoint::replay_checkpoint_journal_projections_with_audit(
        &mut {
            let mut index = state.catalog.write_handle();
            if let Some(pool) = &state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        },
        &state.checkpoint_journal_dir,
        &state.audit_dir,
        &state.audit_append_lock,
    )
    .unwrap();
    scan(&state).unwrap();
    assert!(state.closeout_work.contains((TAPE, 1)));
    let tape = state.index().unwrap().get_tape(&TAPE).unwrap().unwrap();
    let pb = state
        .tape_with_debt(crate::catalog_conversion::tape_to_proto(tape))
        .unwrap();
    assert!(pb.unprotected_bytes.is_some_and(|b| b > 0));
    assert!(pb.unprotected_since.is_some());
    let path = TapeAuthority::list_entries(&*state.checkpoint_journal_dir)
        .unwrap()
        .pop()
        .unwrap();
    std::fs::write(path, b"broken authority").unwrap();
    scan(&state).unwrap();
    assert!(state.closeout_work.contains((TAPE, 1)));
    let mut live = pb::GetLiveStatusResponse::default();
    state.refresh_closeout_surfaces(&mut live).unwrap();
    assert!(live.closeout_debt[0].closeout_authority_error.is_some());
    assert_eq!(live.closeout_debt[0].unprotected_bytes, None);
}

#[tokio::test]
async fn b7_selection_prefers_debt_but_keeps_pinned_identity_and_capacity() {
    let other = [0x11; 16];
    let root = DurabilityRoot::with_tapes(
        &[(TAPE, BARCODE), (other, "AAA001L9")],
        &[TAPE, other],
        true,
    );
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let mut config = pool();
    config.selection_policy = remanence_state::PoolSelectionPolicyName::FillOldest;
    let state = root.api_state();
    let index = {
        let mut index = state.catalog.write_handle();
        if let Some(pool) = &state.drive_pool {
            index.set_readiness_observer(pool.readiness_wake.clone());
        }
        index
    };
    let picked = crate::pool_write::select_tape_in_pool_for_write_session(
        &index,
        &config,
        1,
        &HashSet::new(),
        &state.checkpoint_journal_dir,
    )
    .unwrap();
    assert_eq!(picked.tape_uuid, TAPE);
    let pinned = crate::pool_write::admit_pinned_tape_for_write_session(
        &index,
        other,
        POOL,
        &config,
        &state.checkpoint_journal_dir,
    )
    .unwrap();
    assert!(
        matches!(pinned, crate::pool_write::PinnedWriteDisposition::Writable(t) if t.tape_uuid == other)
    );
    let debt = summary(&state, TAPE).unwrap();
    let scheme = debt.scheme.as_ref().unwrap();
    let encoded = remanence_parity::sidecar::encode_sidecar_tape_file(
        &remanence_parity::sidecar::SidecarDescriptor {
            tape_uuid: TAPE,
            epoch_id: 0,
            k: scheme.data_blocks_per_stripe,
            m: scheme.parity_blocks_per_stripe,
            stripes_per_epoch: scheme.stripes_per_neighborhood,
            block_size: BLOCK,
            protected_ordinal_start: debt.protected,
            protected_ordinal_end_exclusive: debt.total,
        },
        &vec![
            vec![0u8; BLOCK as usize];
            (scheme.parity_blocks_per_stripe as usize)
                * (scheme.stripes_per_neighborhood as usize)
        ],
        vec![0; (debt.total - debt.protected) as usize],
    )
    .unwrap();
    assert_eq!(
        crate::pool_write::closeout_charge(&debt).unwrap(),
        (encoded.blocks.len() as u64 + 1) * u64::from(BLOCK)
    );
    let db = rusqlite::Connection::open(&*state.index_path).unwrap();
    // The inflated extent exceeds the pool watermark and excludes this tape.
    let inflated_extent = (18_000_000_000_000u64 / u64::from(BLOCK) - 1).to_be_bytes();
    db.execute(
        "UPDATE tapes SET written_extent_lba = ? WHERE tape_uuid = ?",
        rusqlite::params![inflated_extent.as_slice(), TAPE.as_slice()],
    )
    .unwrap();
    let observed_extent: Vec<u8> = db
        .query_row(
            "SELECT written_extent_lba FROM tapes WHERE tape_uuid = ?",
            [TAPE.as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(observed_extent.as_slice(), inflated_extent.as_slice());
    let picked = crate::pool_write::select_tape_in_pool_for_write_session(
        &index,
        &config,
        1,
        &HashSet::new(),
        &state.checkpoint_journal_dir,
    )
    .unwrap();
    assert_eq!(picked.tape_uuid, other);
    db.execute(
        "UPDATE tapes SET written_extent_lba = ? WHERE tape_uuid = ?",
        rusqlite::params![debt.cursor.lba.to_be_bytes().as_slice(), TAPE.as_slice()],
    )
    .unwrap();
    let restored_extent: Vec<u8> = db
        .query_row(
            "SELECT written_extent_lba FROM tapes WHERE tape_uuid = ?",
            [TAPE.as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        restored_extent.as_slice(),
        debt.cursor.lba.to_be_bytes().as_slice()
    );
    drop(index);
    let (tx, opened, thread) = root
        .writer(open_model_library(world), selected(), |_, _| {})
        .await;
    let id = opened.unwrap(); // real admission closes the prior debt
    let (reply, received) = oneshot::channel();
    tx.send(DriveCommand::Abort {
        session_id: id,
        reason: None,
        reply,
    })
    .await
    .unwrap();
    received.await.unwrap().unwrap();
    thread.join().unwrap();
    assert!(!summary(&state, TAPE).unwrap().closeout_due());
    let settled = summary(&state, TAPE).unwrap();
    assert_eq!(settled.protected, settled.total);
    let control = crate::pool_write::select_tape_in_pool_for_write_session(
        &state.index().unwrap(),
        &config,
        1,
        &HashSet::new(),
        &state.checkpoint_journal_dir,
    )
    .unwrap();
    assert_eq!(
        control.tape_uuid, other,
        "without debt, ordinary barcode ranking picks the other tape"
    );
}

#[tokio::test]
async fn b7_worker_waits_for_owner_retries_dispatch_and_merges_seal_debt() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let mut state = root.api_state();
    let library = open_model_library(world);
    state.library_snapshot = Some(library_snapshot_cell(library.library().clone()));
    let (changer, mut changer_rx) = mpsc::channel(2);
    let (drive, mut drive_rx) = mpsc::channel(2);
    let pool = DrivePool::new_for_library(
        LIBRARY,
        changer,
        HashMap::from([(BAY, drive)]),
        Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
    );
    state.drive_pool = Some(pool.clone());
    let owner = pool.reserve_tape(TAPE).unwrap();
    scan(&state).unwrap();
    crate::mount::service_closeout_obligation(&state, TAPE, 1)
        .await
        .unwrap_err();
    assert!(drive_rx.try_recv().is_err());
    drop(owner);
    let work = tokio::spawn({
        let state = state.clone();
        async move { crate::mount::service_closeout_obligation(&state, TAPE, 1).await }
    });
    let command = tokio::time::timeout(StdDuration::from_secs(5), drive_rx.recv())
        .await
        .unwrap()
        .unwrap();
    match command {
        DriveCommand::CloseoutTape { reply, .. } => {
            reply
                .send(Err(Status::unavailable("injected unavailable drive")))
                .unwrap();
        }
        _ => panic!("closeout command expected"),
    }
    work.await.unwrap().unwrap_err();
    let operations = state.index().unwrap().list_operations().unwrap();
    let closeouts = operations
        .iter()
        .filter(|o| o.operation_kind == "tape_closeout")
        .collect::<Vec<_>>();
    assert!(!closeouts.is_empty());
    assert!(
        closeouts
            .iter()
            .all(|o| o.state == "failed" || o.state == "finished"),
        "every worker operation is terminal: {closeouts:?}"
    );
    scan(&state).unwrap();
    assert!(state.closeout_work.contains((TAPE, 1)));
    // A subsequent barrier records a seal trigger after a settled drive error.
    // Startup must merge both predicates into the existing finalization route.
    let first_root = B7rRoot::release(root, state);
    let sealed_root = DurabilityRoot::new(BARCODE, true);
    let sealed_world = model_world(BARCODE, true);
    typed_due_tape(&sealed_root, sealed_world.clone()).await;
    let mut state = sealed_root.api_state();
    state.library_snapshot = first_root.library_snapshot.clone();
    state.drive_pool = first_root.drive_pool.clone();
    let directory = sealed_root.tape_dir();
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::create_dir_all(&sealed_root.state.paths().audit_dir).unwrap();
    let released = B7rRoot::release(sealed_root, state);
    let path = TapeAuthority::list_entries(&directory)
        .unwrap()
        .pop()
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mut cursor = std::io::Cursor::new(&bytes);
    remanence_state::tape_log::store::Header::decode(&mut cursor, TAPE).unwrap();
    let mut decoder = remanence_state::tape_log::codec::Decoder::at(
        &bytes[cursor.position() as usize..],
        1,
        cursor.position(),
    );
    let mut cut = None;
    while let Some(frame) = decoder.next_frame().unwrap() {
        if matches!(
            frame.record,
            remanence_state::tape_log::Record::SessionEnded(_)
        ) {
            cut = Some(frame.offset);
        }
    }
    std::fs::write(
        directory.join(path.file_name().unwrap()),
        &bytes[..cut.unwrap() as usize],
    )
    .unwrap();
    std::fs::remove_file(&released.paths.sqlite_path).unwrap();
    for suffix in ["-wal", "-shm"] {
        let mut path = released.paths.sqlite_path.as_os_str().to_os_string();
        path.push(suffix);
        match std::fs::remove_file(path) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => panic!("remove disposable SQLite sidecar: {e}"),
        }
    }
    let (_sealed_root, state) = released.reopen().unwrap();
    let authority =
        TapeAuthority::open(&*state.checkpoint_journal_dir, TAPE, &state.index_path).unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    let session = lease
        .freeze()
        .unwrap()
        .tape_summary()
        .open_session
        .as_ref()
        .unwrap()
        .session_id;
    let mut commit = lease
        .freeze()
        .unwrap()
        .tape_summary()
        .last_ordinary_record
        .clone()
        .unwrap();
    commit.session_id = Some(session);
    commit.seal_due =
        Some(remanence_parity::authority::TerminalFinalizationTrigger::HardwareEarlyWarning);
    lease
        .with_store(|core| {
            let group = core.prepare()?;
            commit.group = group.reference(0);
            core.append(group.close(&remanence_state::tape_log::Record::Committed(commit))?)?;
            Ok(())
        })
        .unwrap();
    lease
        .end_session(
            session,
            "2026-11-02T00:00:01Z".into(),
            remanence_state::tape_log::SessionEndReason::DriveError,
            None,
            std::iter::empty(),
        )
        .unwrap();
    drop(lease);
    scan(&state).unwrap();
    assert!(summary(&state, TAPE).unwrap().closeout_due());
    assert!(
        crate::pool_write::select_tape_in_pool_for_write_session(
            &state.index().unwrap(),
            &super::pool(),
            1,
            &HashSet::new(),
            &state.checkpoint_journal_dir
        )
        .unwrap_err()
        .to_string()
        .contains("seal-due or finalizing"),
        "seal-due tape refusal explains the maintenance restriction"
    );
    let work = tokio::spawn({
        let state = state.clone();
        async move { crate::mount::service_closeout_obligation(&state, TAPE, 1).await }
    });
    let command = tokio::time::timeout(StdDuration::from_secs(5), drive_rx.recv())
        .await
        .unwrap()
        .unwrap();
    match command {
        DriveCommand::OpenWrite { reply, .. } => {
            reply
                .send(Err(Status::unavailable("injected terminal drive refusal")))
                .unwrap();
        }
        _ => panic!("one merged automatic finalization dispatch expected"),
    }
    work.await.unwrap().unwrap_err();
    assert!(drive_rx.try_recv().is_err());
    assert!(changer_rx.try_recv().is_err());
    assert!(state.closeout_work.contains((TAPE, 1)));
}

/// Pause the actual synchronous media barrier after stage_report has returned.
struct HeldBarrier {
    inner: ModelTransport,
    armed: Arc<AtomicBool>,
    entered: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    release: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
}
impl SgTransport for HeldBarrier {
    fn execute_in(
        &mut self,
        cdb: &[u8],
        buf: &mut [u8],
    ) -> Result<remanence_library::transport::TransferOutcome, remanence_library::ScsiError> {
        self.inner.execute_in(cdb, buf)
    }
    fn execute_out(
        &mut self,
        cdb: &[u8],
        buf: &[u8],
    ) -> Result<remanence_library::transport::TransferOutcome, remanence_library::ScsiError> {
        self.inner.execute_out(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), remanence_library::ScsiError> {
        if cdb.first() == Some(&0x10)
            && cdb.get(2..5) == Some(&[0, 0, 0])
            && self.armed.swap(false, Ordering::SeqCst)
        {
            self.entered
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(())
                .unwrap();
            let _ = self.release.lock().unwrap().recv();
        }
        self.inner.execute_none(cdb)
    }
    fn set_timeout_for(&mut self, class: remanence_library::TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}

#[tokio::test]
async fn b7_fix_catalog_and_live_read_last_commit_during_held_checkpoint_barrier() {
    use pb::{catalog_server::Catalog, library_service_server::LibraryService};
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    let armed = Arc::new(AtomicBool::new(false));
    let (entered, arrived) = oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Arc::new(Mutex::new(wait));
    let model = world.lock().unwrap().library_snapshot();
    let library = model
        .open_with(&remanence_library::StaticAllowlist::new([LIBRARY]), {
            let armed = armed.clone();
            move |path| {
                let role = world.lock().unwrap().role_for_path(path).unwrap();
                Ok(Box::new(HeldBarrier {
                    inner: ModelTransport::new(world.clone(), role),
                    armed: armed.clone(),
                    entered: entered.clone(),
                    release: wait.clone(),
                }))
            }
        })
        .unwrap();
    let (tx, opened, thread) = root.writer(library, selected(), |_, _| {}).await;
    let id = opened.unwrap();
    let mut state = root.api_state();
    state.library_snapshot = Some(library_snapshot_cell(model));
    let before = summary(&state, TAPE).unwrap();
    append_actor_test_file(
        &tx,
        id,
        root.path().join("held"),
        "held",
        "held",
        b"pending",
    )
    .await;
    armed.store(true, Ordering::SeqCst);
    let (reply, received) = oneshot::channel();
    tx.send(DriveCommand::Checkpoint {
        session_id: id,
        trigger: CheckpointTrigger::Explicit,
        expected_batch_id: None,
        reply: Some(reply),
    })
    .await
    .unwrap();
    tokio::time::timeout(StdDuration::from_secs(10), arrived)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        format!("{:?}", summary(&state, TAPE).unwrap()),
        format!("{before:?}")
    );
    let catalog = state.catalog_service();
    let listed = catalog
        .list_tapes(tonic::Request::new(pb::ListTapesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let tape = catalog
        .get_tape(tonic::Request::new(pb::GetTapeRequest {
            tape_uuid: TAPE.to_vec(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.tapes, vec![tape.clone()]);
    assert_eq!(tape.unprotected_bytes, Some(0));
    assert_eq!(tape.closeout_due, Some(false));
    for _ in 0..2 {
        // fresh and cached paths
        let live = state
            .library_service()
            .get_live_status(tonic::Request::new(pb::GetLiveStatusRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert!(live.closeout_debt.is_empty());
        assert_eq!(live.libraries[0].drives[0].unprotected_bytes, Some(0));
    }
    release.send(()).unwrap();
    received.await.unwrap().unwrap();
    assert!(summary(&state, TAPE).unwrap().total > before.total);
    let (reply, received) = oneshot::channel();
    tx.send(DriveCommand::Abort {
        session_id: id,
        reason: None,
        reply,
    })
    .await
    .unwrap();
    received.await.unwrap().unwrap();
    thread.join().unwrap();
}

#[tokio::test]
async fn b7_fix_partial_catalog_live_and_positive_native_mapping() {
    use pb::{catalog_server::Catalog, library_service_server::LibraryService};
    let bad = [0xb9; 16];
    let fresh = [0xba; 16];
    let root = DurabilityRoot::with_tapes(
        &[(TAPE, BARCODE), (bad, "BAD001L9"), (fresh, "NEW001L9")],
        &[TAPE],
        true,
    );
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let mut state = root.api_state();
    state.library_snapshot = Some(library_snapshot_cell(
        world.lock().unwrap().library_snapshot(),
    ));
    std::fs::write(
        state
            .checkpoint_journal_dir
            .join(format!("{}.remtape", Uuid::from_bytes(bad).simple())),
        b"bad native log",
    )
    .unwrap();
    let catalog = state.catalog_service();
    let list = catalog
        .list_tapes(tonic::Request::new(pb::ListTapesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(list.tapes.len(), 3);
    let bad_tape = list.tapes.iter().find(|t| t.tape_uuid == bad).unwrap();
    assert!(bad_tape.closeout_authority_error.is_some());
    assert_eq!(
        (
            bad_tape.unprotected_bytes,
            bad_tape.closeout_due,
            bad_tape.closeout_overdue
        ),
        (None, None, None)
    );
    assert!(bad_tape.unprotected_since.is_none());
    assert_eq!(
        catalog
            .get_tape(tonic::Request::new(pb::GetTapeRequest {
                tape_uuid: bad.to_vec()
            }))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    let tape = catalog
        .get_tape(tonic::Request::new(pb::GetTapeRequest {
            tape_uuid: TAPE.to_vec(),
        }))
        .await
        .unwrap()
        .into_inner();
    let projected = crate::catalog_conversion::tape_to_proto(
        state.index().unwrap().get_tape(&TAPE).unwrap().unwrap(),
    );
    assert_eq!(tape.tape_uuid, TAPE);
    assert_eq!(tape.body_format, projected.body_format);
    assert_eq!(tape.block_size_bytes, Some(u64::from(BLOCK)));
    assert_eq!(
        tape.last_committed_tape_file,
        projected.last_committed_tape_file
    );
    assert_eq!(tape.state, projected.state);
    assert_eq!(tape.pool_id.as_deref(), Some(POOL));
    assert!(tape.unprotected_bytes.unwrap() > 0);
    let filtered = catalog
        .list_tapes(tonic::Request::new(pb::ListTapesRequest {
            pool_id: POOL.into(),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    let mut expected_list_entry = tape.clone();
    expected_list_entry.correlation_rollups.clear();
    assert_eq!(filtered.tapes, vec![expected_list_entry]);
    assert!(filtered.tapes[0].correlation_rollups.is_empty());

    assert_eq!(tape.correlation_rollups.len(), 1);
    let rollup = &tape.correlation_rollups[0];
    assert_eq!(rollup.tape_uuid, TAPE);
    assert_eq!(rollup.drive_serial, DRIVE);
    assert_eq!(rollup.drive_uuid.len(), 16);
    assert_eq!(rollup.session_count, 1);
    assert_eq!(rollup.snapshot_count, 0);
    let live = state
        .library_service()
        .get_live_status(tonic::Request::new(pb::GetLiveStatusRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(live.closeout_debt.len(), 2);
    assert!(live
        .closeout_debt
        .iter()
        .any(|t| t.tape_uuid == bad && t.closeout_authority_error.is_some()));
}

/// Worker ownership is visible before it reserves a drive, so all exact-tape
/// client entry points wait and then make their normal admission decision.
#[tokio::test]
async fn b7_fix_pinned_closeout_and_finalize_wait_for_worker() {
    for caller in ["pinned", "closeout", "finalize"] {
        let root = DurabilityRoot::new(BARCODE, true);
        let world = model_world(BARCODE, true);
        typed_due_tape(&root, world.clone()).await;
        let mut state = root.api_state();
        state.library_snapshot = Some(library_snapshot_cell(
            world.lock().unwrap().library_snapshot(),
        ));
        let (changer, _changer_rx) = mpsc::channel(2);
        let (drive, mut drive_rx) = mpsc::channel(2);
        state.drive_pool = Some(DrivePool::new_for_library(
            LIBRARY,
            changer,
            HashMap::from([(BAY, drive)]),
            Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
        ));
        let worker = tokio::spawn({
            let state = state.clone();
            async move { crate::mount::service_closeout_obligation(&state, TAPE, 1).await }
        });
        let command = tokio::time::timeout(StdDuration::from_secs(5), drive_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let DriveCommand::CloseoutTape {
            reply: worker_reply,
            ..
        } = command
        else {
            panic!("worker must dispatch closeout")
        };
        let mut client = tokio::spawn({
            let state = state.clone();
            async move {
                match caller {
                    "pinned" => crate::mount::test_open_write_for_caller(
                        &state,
                        TAPE,
                        POOL,
                        Arc::new(AtomicBool::new(false)),
                    )
                    .await
                    .map(|_| ()),
                    "closeout" => {
                        crate::mount::closeout_tape(
                            &state,
                            TAPE,
                            None,
                            crate::closeout_progress::CloseoutProgress::for_owner(
                                &TerminalAuthority::from_api(&state).unwrap(),
                                TAPE,
                                true,
                            )
                            .unwrap(),
                        )
                        .await
                    }
                    _ => crate::mount::manual_finalize_tape(
                        &state,
                        crate::mount::ManualFinalizeTapeAdmission {
                            candidate_operation_id: Uuid::new_v4(),
                            actor: remanence_state::AuditActor::System,
                            actor_fingerprint: "test".into(),
                            idempotency_key: Uuid::new_v4(),
                            request_fingerprint: [7; 32],
                            tape_uuid: TAPE,
                            expected_pool_id: Some(POOL.into()),
                            reason: "operator".into(),
                        },
                    )
                    .await
                    .and_then(|result| match result {
                        ManualFinalizeTapeResult::Busy { .. } => {
                            Err(Status::failed_precondition("unexpected Busy"))
                        }
                        _ => Ok(()),
                    }),
                }
            }
        });
        assert!(
            tokio::time::timeout(StdDuration::from_millis(30), &mut client)
                .await
                .is_err(),
            "{caller} must wait while worker owns tape"
        );
        worker_reply
            .send(Err(Status::unavailable("worker test settled")))
            .unwrap();
        worker.await.unwrap().unwrap_err();
        if caller != "finalize" {
            match tokio::time::timeout(StdDuration::from_secs(5), drive_rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                DriveCommand::OpenWrite { reply, .. } => {
                    reply
                        .send(Err(Status::unavailable("client reached actor")))
                        .unwrap();
                }
                DriveCommand::CloseoutTape { reply, .. } => {
                    reply
                        .send(Err(Status::unavailable("client reached actor")))
                        .unwrap();
                }
                _ => panic!("unexpected client command"),
            }
        }
        let result = tokio::time::timeout(StdDuration::from_secs(5), client)
            .await
            .unwrap()
            .unwrap();
        if let Err(error) = result {
            assert!(
                !error.message().contains("already mounted") && !error.message().contains("Busy"),
                "{caller}: {error}"
            );
        }
    }
}

#[tokio::test]
async fn b7_fix_worker_waits_for_drive_without_reserving_memory() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let mut state = root.api_state();
    state.library_snapshot = Some(library_snapshot_cell(
        world.lock().unwrap().library_snapshot(),
    ));
    let (changer, _changer_rx) = mpsc::channel(2);
    let (drive, mut drive_rx) = mpsc::channel(2);
    let pool = DrivePool::new_for_library(
        LIBRARY,
        changer,
        HashMap::from([(BAY, drive)]),
        Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
    );
    state.drive_pool = Some(pool.clone());
    let key = crate::drive_pool::DriveKey::new(LIBRARY, BAY);
    let reserved = pool.reserve_drive(&key).unwrap();
    let closing = pool.test_begin_closing([0xaa; 16], key);
    let mut work = tokio::spawn({
        let state = state.clone();
        async move { crate::mount::service_closeout_obligation(&state, TAPE, 1).await }
    });
    assert!(
        tokio::time::timeout(StdDuration::from_millis(50), &mut work)
            .await
            .is_err()
    );
    assert_eq!(
        state.io_memory.granted(),
        0,
        "no parity charge before drive reservation"
    );
    drop(reserved);
    drop(closing);
    match tokio::time::timeout(StdDuration::from_secs(5), drive_rx.recv())
        .await
        .unwrap()
        .unwrap()
    {
        DriveCommand::CloseoutTape { reply, permit, .. } => {
            assert!(permit.bytes() > 0);
            assert_eq!(state.io_memory.granted(), permit.bytes());
            drop(permit);
            reply
                .send(Err(Status::unavailable("settled test attempt")))
                .unwrap();
        }
        _ => panic!("closeout expected"),
    }
    work.await.unwrap().unwrap_err();
    assert_eq!(state.io_memory.granted(), 0);
}

#[tokio::test]
async fn b7_fix_scan_skips_bad_entries_prunes_keys_and_reprojects_out_of_scope() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let state = root.api_state(); // no operated library/drive at all
    let before = world.lock().unwrap().command_log.len();
    std::fs::write(
        state.checkpoint_journal_dir.join("000-malformed.remtape"),
        b"bad",
    )
    .unwrap();
    let db = rusqlite::Connection::open(&*state.index_path).unwrap();
    db.execute_batch("DELETE FROM tape_log_projection; DELETE FROM tape_log_object_commits; DELETE FROM tape_files;").unwrap();
    scan(&state).unwrap();
    assert!(
        state.closeout_work.contains((TAPE, 1)),
        "malformed entry cannot stop later discovery"
    );
    let native = summary(&state, TAPE).unwrap();
    assert_eq!(
        state
            .index()
            .unwrap()
            .projected_through_sequence(TAPE)
            .unwrap(),
        native.last_closed_sequence
    );
    let files: i64 = db
        .query_row("SELECT count(*) FROM tape_files", [], |r| r.get(0))
        .unwrap();
    assert!(
        files > 0,
        "host-only projection restores file rows outside mount scope"
    );
    assert_eq!(world.lock().unwrap().command_log.len(), before);
    db.execute(
        "UPDATE tapes SET state = 'retired' WHERE tape_uuid = ?",
        [TAPE.as_slice()],
    )
    .unwrap();
    scan(&state).unwrap();
    assert!(!state.closeout_work.contains((TAPE, 1)));
    db.execute(
        "UPDATE tapes SET state = 'ready' WHERE tape_uuid = ?",
        [TAPE.as_slice()],
    )
    .unwrap();
    scan(&state).unwrap();
    assert!(state.closeout_work.contains((TAPE, 1)));
    db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    db.execute("DELETE FROM tapes WHERE tape_uuid = ?", [TAPE.as_slice()])
        .unwrap();
    scan(&state).unwrap();
    assert!(!state.closeout_work.contains((TAPE, 1)));
}

#[tokio::test]
async fn b7_fix_pool_skips_excluded_or_failed_preferred_drive_and_never_evicts_excluded_bay() {
    for excluded in [true, false] {
        let other = [0xbc; 16];
        let root = DurabilityRoot::with_tapes(
            &[(TAPE, BARCODE), (other, "OTHER1L9")],
            &[TAPE, other],
            true,
        );
        let world = model_world(BARCODE, true);
        typed_due_tape(&root, world.clone()).await;
        let mut state = root.api_state();
        // Seat a distinct real model drive before installing passive sender faults.
        let bootstrap = crate::build_tape_bootstrap(
            other,
            BLOCK,
            ParityConfig::Scheme(scheme()),
            "2026-11-03T00:00:00Z",
            "cu2fs",
        );
        let mut block = vec![0; BLOCK as usize];
        write_bootstrap_block(&bootstrap, &mut block).unwrap();
        let mut tape = VirtualTape::empty(18_000_000_000_000, BLOCK);
        tape.records = vec![Record::Block(block), Record::Filemark];
        tape.written_bytes = BLOCK.into();
        tape.durable_frontier = 2;
        {
            let mut model = world.lock().unwrap();
            model.drive_serials.insert(BAY + 1, "CU2FS-OTHER".into());
            model.drive_states.insert(BAY + 1, Default::default());
            model.drive_alert_flags.insert(BAY + 1, Default::default());
            model.element_layout.drive_count += 1;
            model.put_tape_in_drive(BAY + 1, "OTHER1L9", None, tape);
        }
        let library = open_model_library(world.clone());
        crate::drive_collection::observe_drive_catalog_from_libraries(
            &mut root.state.write_handle(),
            [library.library()],
            &HashSet::from([LIBRARY.to_owned()]),
        )
        .unwrap();
        let mut inventory = world.lock().unwrap().library_snapshot();
        // Keep the healthy second bay last for the excluded-only refusal below.
        inventory.drive_bays.sort_by_key(|bay| bay.element_address);
        state.library_snapshot = Some(library_snapshot_cell(inventory.clone()));
        let (changer, mut changer_rx) = mpsc::channel(2);
        let (drive, mut drive_rx) = mpsc::channel(2);
        let mut drives = HashMap::from([(BAY + 1, drive)]);
        let mut reservations = HashMap::from([(BAY + 1, AtomicBool::new(false))]);
        if !excluded {
            let (dead, receiver) = mpsc::channel(1);
            drop(receiver);
            drives.insert(BAY, dead);
            reservations.insert(BAY, AtomicBool::new(false));
        }
        let pool = DrivePool::new_for_library(LIBRARY, changer, drives, Arc::new(reservations));
        state.drive_pool = Some(pool.clone());
        let located =
            crate::mount::located_tapes_in_operated_libraries(&state, &pool, None).unwrap();
        assert_eq!(located.contains_key(&TAPE), !excluded);
        let refusal = crate::mount::test_mount_for_write(&state, LIBRARY, &TAPE)
            .await
            .unwrap_err();
        assert!(refusal.message().contains("0x0100"));
        assert!(refusal.message().contains(if excluded {
            "out-of-scope"
        } else {
            "unavailable"
        }));
        let open = tokio::spawn({
            let state = state.clone();
            async move {
                crate::mount::open_write_session(
                    remanence_state::AuditActor::System,
                    &state,
                    crate::mount::WriteSessionTarget::Pool {
                        pool_id: POOL.into(),
                    },
                    None,
                )
                .await
            }
        });
        match tokio::time::timeout(StdDuration::from_secs(5), drive_rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            DriveCommand::OpenWrite {
                selected, reply, ..
            } => {
                assert_eq!(
                    selected.tape_uuid, other,
                    "unreachable due tape cannot monopolize pool opens"
                );
                reply
                    .send(Err(Status::unavailable("test reached healthy actor")))
                    .unwrap();
            }
            _ => panic!("open expected"),
        }
        open.await.unwrap().unwrap_err();
        assert!(changer_rx.try_recv().is_err());
        if excluded {
            // Remove the healthy bay and fill the sole home slot. This refusal
            // must leave both command channels empty.
            inventory.drive_bays.pop();
            inventory.slots[0].full = true;
            inventory.slots[0].cartridge = Some("OTHER1L9".into());
            state.library_snapshot = Some(library_snapshot_cell(inventory));
            crate::mount::test_mount_for_write(&state, LIBRARY, &other)
                .await
                .unwrap_err();
            assert!(changer_rx.try_recv().is_err());
            assert!(drive_rx.try_recv().is_err());
        }
    }
}

/// Long worker ownership refuses exact-tape callers with a watchable typed Busy.
#[tokio::test]
async fn b7_fix2_finalizing_worker_refuses_pinned_read_closeout_and_finalize() {
    use crate::pb::catalog_server::Catalog;
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let mut state = root.api_state();
    state.library_snapshot = Some(library_snapshot_cell(
        world.lock().unwrap().library_snapshot(),
    ));
    let (changer, mut changer_rx) = mpsc::channel(2);
    let (drive, mut drive_rx) = mpsc::channel(2);
    let pool = DrivePool::new_for_library(
        LIBRARY,
        changer,
        HashMap::from([(BAY, drive)]),
        Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
    );
    state.drive_pool = Some(pool.clone());
    let (hold, _reservation) = pool.reserve_worker_tape(TAPE).unwrap();
    let operation = Uuid::new_v4();
    hold.finalizing(operation);
    let errors = tokio::time::timeout(StdDuration::from_secs(1), async {
        vec![
            crate::mount::open_write_session(
                AuditActor::System,
                &state,
                crate::mount::WriteSessionTarget::Pool {
                    pool_id: POOL.into(),
                },
                None,
            )
            .await
            .unwrap_err(),
            crate::mount::test_open_write_for_caller(
                &state,
                TAPE,
                POOL,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap_err(),
            crate::mount::open_read_session(
                &state,
                crate::mount::ReadSessionTarget::Tape { tape_uuid: TAPE },
                None,
            )
            .await
            .unwrap_err(),
            state
                .catalog_service()
                .closeout_tape(tonic::Request::new(pb::CloseoutTapeRequest {
                    tape_uuid: TAPE.to_vec(),
                    expected_pool_id: None,
                    idempotency_key: Some(pb::IdempotencyKey {
                        value: Uuid::new_v4().as_bytes().to_vec(),
                    }),
                }))
                .await
                .unwrap_err(),
        ]
    })
    .await
    .expect("long work must not block callers");
    for error in errors {
        assert_eq!(
            crate::drive_pool::TapeBusy::from_status(&error).unwrap().0,
            operation
        );
        assert!(error.message().contains(&operation.to_string()));
    }
    let result = tokio::time::timeout(StdDuration::from_secs(1), async {
        crate::mount::manual_finalize_tape(
            &state,
            crate::mount::ManualFinalizeTapeAdmission {
                candidate_operation_id: Uuid::new_v4(),
                actor: AuditActor::System,
                actor_fingerprint: "test".into(),
                idempotency_key: Uuid::new_v4(),
                request_fingerprint: [7; 32],
                tape_uuid: TAPE,
                expected_pool_id: Some(POOL.into()),
                reason: "operator".into(),
            },
        )
        .await
        .unwrap()
    })
    .await
    .expect("finalize admission is prompt");
    assert_eq!(
        result,
        ManualFinalizeTapeResult::Busy {
            operation_id: Some(operation)
        }
    );
    let rpc = state
        .catalog_service()
        .finalize_tape(tonic::Request::new(pb::FinalizeTapeRequest {
            tape_uuid: TAPE.to_vec(),
            expected_pool_id: Some(POOL.into()),
            reason: "operator".into(),
            idempotency_key: Some(pb::IdempotencyKey {
                value: Uuid::new_v4().as_bytes().to_vec(),
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(rpc.outcome, pb::TapeFinalizationOutcome::Busy as i32);
    assert!(rpc.operation_id.is_none()); // The proto reserves this for accepted work.
    assert!(rpc.detail.contains(&operation.to_string()));
    assert!(drive_rx.try_recv().is_err());
    assert!(changer_rx.try_recv().is_err());
}

/// Operator wakes happen after its reservation and attempt finish; an early
/// native-lease refusal still has a Started/Failed pair with the same identity.
#[tokio::test]
async fn b7_fix2_operator_wake_order_and_worker_early_failure_audit() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let mut state = root.api_state();
    state.library_snapshot = Some(library_snapshot_cell(
        world.lock().unwrap().library_snapshot(),
    ));
    let (changer, _changer_rx) = mpsc::channel(2);
    let (drive, mut drive_rx) = mpsc::channel(2);
    state.drive_pool = Some(DrivePool::new_for_library(
        LIBRARY,
        changer,
        HashMap::from([(BAY, drive)]),
        Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
    ));
    let task = tokio::spawn({
        let state = state.clone();
        async move {
            crate::mount::closeout_tape(
                &state,
                TAPE,
                None,
                crate::closeout_progress::CloseoutProgress::for_owner(
                    &crate::write_owner::TerminalAuthority::from_api(&state).unwrap(),
                    TAPE,
                    true,
                )
                .unwrap(),
            )
            .await
        }
    });
    let command = tokio::time::timeout(StdDuration::from_secs(2), drive_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let DriveCommand::CloseoutTape { reply, .. } = command else {
        panic!("closeout dispatch")
    };
    assert!(
        tokio::time::timeout(
            StdDuration::from_millis(30),
            state.closeout_work.wake.notified()
        )
        .await
        .is_err(),
        "operator must retain priority until attempt ends"
    );
    reply
        .send(Err(Status::unavailable("operator attempt complete")))
        .unwrap();
    task.await.unwrap().unwrap_err();
    tokio::time::timeout(
        StdDuration::from_secs(1),
        state.closeout_work.wake.notified(),
    )
    .await
    .unwrap();
    let released = B7rRoot::release(root, state);
    let (_, baseline) = b7r_received(&released, &mut BTreeMap::new());
    let (root, state) = released.reopen().unwrap();
    let authority = remanence_state::TapeAuthority::open(
        &*state.checkpoint_journal_dir,
        TAPE,
        &state.index_path,
    )
    .unwrap();
    let _lease = authority.acquire_exclusive().unwrap();
    let error = crate::mount::closeout_worker_attempt(&state, TAPE, None)
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unavailable);
    drop(_lease);
    drop(authority);
    let released = B7rRoot::release(root, state);
    let (early_replay, records) = b7r_received(&released, &mut BTreeMap::new());
    let suffix = &records[baseline.len()..];
    assert_eq!(suffix.len(), 2);
    let started = suffix[0].0.operation_recorded().unwrap();
    let failed = suffix[1].0.operation_recorded().unwrap();
    assert_eq!(started.kind, b7lib::OperationKind::TapeCloseout);
    assert_eq!(failed.kind, started.kind);
    assert_eq!(failed.operation, started.operation);
    assert!(matches!(started.event, b7lib::OperationEvent::Started(_)));
    assert_eq!(started.previous, None);
    assert_eq!(
        failed.previous,
        Some(b7lib::DecisionRef {
            sequence: suffix[0].1.sequence,
            record_uuid: suffix[0].1.record_uuid,
        })
    );
    let b7lib::OperationEvent::Failed(failure) = &failed.event else {
        panic!("early worker Failed")
    };
    assert_eq!(failure.summary.as_str(), error.message());
    assert_eq!(
        records
            .iter()
            .filter(
                |(record, _)| record.operation_recorded().is_some_and(|operation| {
                    operation.operation == started.operation
                        && matches!(operation.event, b7lib::OperationEvent::Started(_))
                })
            )
            .count(),
        1
    );
    let fault = B7rLibraryFault::new(released.manifest.library_uuid(), &early_replay);
    let library_dir = released.manifest.library_root().to_path_buf();
    let (root, state) = released.reopen().unwrap();
    let registration = register(library_dir, Arc::new(fault.clone()));
    let worker = tokio::spawn({
        let state = state.clone();
        async move { crate::mount::closeout_worker_attempt(&state, TAPE, None).await }
    });
    let command = tokio::time::timeout(StdDuration::from_secs(2), drive_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let DriveCommand::CloseoutTape {
        reply, progress, ..
    } = command
    else {
        panic!("worker dispatch")
    };
    // A terminal audit failure must not replace the actual refusal classification.
    fault.arm(*progress.id.as_bytes());
    reply
        .send(Err(Status::failed_precondition(
            "write-protected original refusal",
        )))
        .unwrap();
    let error = worker.await.unwrap().unwrap_err();
    assert_eq!(error.message(), "write-protected original refusal");
    let trips = fault.tripped.lock().unwrap();
    assert_eq!(trips.len(), 1);
    let tripped = trips[0].0.operation_recorded().unwrap();
    assert_eq!(tripped.operation, *progress.id.as_bytes());
    assert_eq!(tripped.kind, b7lib::OperationKind::TapeCloseout);
    assert!(matches!(tripped.event, b7lib::OperationEvent::Failed(_)));
    drop(trips);
    let _released = B7rRoot::release(root, state);
    drop(registration);
}

/// Retirement removes live debt before reading either a damaged or missing log,
/// including a loaded drive cached before the retirement.
#[tokio::test]
async fn b7_fix2_retired_debt_skips_unreadable_and_missing_logs() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let state = root.api_state();
    let mut live = pb::GetLiveStatusResponse {
        libraries: vec![pb::LibraryState {
            drives: vec![pb::Drive {
                loaded_tape_uuid: Some(TAPE.to_vec()),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    state.refresh_closeout_surfaces(&mut live).unwrap();
    assert_eq!(live.closeout_debt.len(), 1);
    {
        let mut index = state.catalog.write_handle();
        if let Some(pool) = &state.drive_pool {
            index.set_readiness_observer(pool.readiness_wake.clone());
        }
        index
    }
    .retire_tape(remanence_state::RetireTapeInput {
        tape_uuid: TAPE,
        reason: "damaged medium".into(),
    })
    .unwrap();
    let path = state
        .checkpoint_journal_dir
        .join(format!("{}.remtape", Uuid::from_bytes(TAPE).simple()));
    for missing in [false, true] {
        if missing {
            std::fs::remove_file(&path).unwrap();
        } else {
            std::fs::write(&path, b"corrupt").unwrap();
        }
        state.refresh_closeout_surfaces(&mut live).unwrap();
        assert!(live.closeout_debt.is_empty());
        let drive = &live.libraries[0].drives[0];
        assert!(drive.closeout_authority_error.is_none());
        assert!(drive.unprotected_bytes.is_none());
    }
}

/// Model the worker's load and idle dismount as inventory updates while the
/// attempt runs and after it parks. Neither must create a second dispatch.
#[tokio::test]
async fn b7_fix2_worker_motion_does_not_wake_parked_media_failure() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let mut state = root.api_state();
    let loaded = world.lock().unwrap().library_snapshot();
    let mut unloaded = loaded.clone();
    let bay = unloaded
        .drive_bays
        .iter_mut()
        .find(|b| b.element_address == BAY)
        .unwrap();
    let barcode = bay.loaded_tape.take().expect("loaded cartridge");
    bay.loaded = false;
    let home = bay.source_slot.take().unwrap();
    let slot = unloaded
        .slots
        .iter_mut()
        .find(|s| s.element_address == home)
        .unwrap();
    slot.full = true;
    slot.cartridge = Some(barcode);
    let cell = library_snapshot_cell(loaded.clone());
    state.library_snapshot = Some(cell.clone());
    let (changer, mut changer_rx) = mpsc::channel(2);
    let (drive, mut drive_rx) = mpsc::channel(2);
    let pool = DrivePool::new_for_library(
        LIBRARY,
        changer,
        HashMap::from([(BAY, drive)]),
        Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
    );
    state.drive_pool = Some(pool.clone());
    crate::closeout_obligation::spawn(state.clone());
    let command = tokio::time::timeout(StdDuration::from_secs(5), drive_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let DriveCommand::CloseoutTape { reply, .. } = command else {
        panic!("worker closeout")
    };
    for library in [unloaded.clone(), loaded] {
        *cell.write().unwrap() = library_snapshot_cell(library).read().unwrap().clone();
        tokio::time::sleep(StdDuration::from_millis(1100)).await;
    }
    reply
        .send(Err(Status::failed_precondition(
            "write-protected cartridge",
        )))
        .unwrap();
    tokio::time::timeout(StdDuration::from_secs(2), async {
        loop {
            if let Ok(reservation) = pool.reserve_tape(TAPE) {
                drop(reservation);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    *cell.write().unwrap() = library_snapshot_cell(unloaded).read().unwrap().clone();
    tokio::time::sleep(StdDuration::from_millis(2200)).await;
    assert!(
        changer_rx.try_recv().is_err(),
        "own idle dismount must not reload parked failure"
    );
    assert!(
        drive_rx.try_recv().is_err(),
        "own load wake must not survive as another retry"
    );
    state.readiness_shutdown.store(true, Ordering::SeqCst);
}

/// A completed same-key closeout replays even while a later finalization owns tape.
#[tokio::test]
async fn b8_closeout_replay_precedes_finalizing_busy() {
    closeout_replay_after_admission_change(true).await;
}

#[tokio::test]
async fn b9_closeout_completed_replay_precedes_retirement() {
    closeout_replay_after_admission_change(false).await;
}

async fn closeout_replay_after_admission_change(finalizing: bool) {
    let mut root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let (tx, opened, thread) = root
        .writer(open_model_library(world.clone()), selected(), |_, _| {})
        .await;
    let session_id = opened.unwrap();
    let (reply, received) = oneshot::channel();
    tx.send(DriveCommand::Abort {
        session_id,
        reason: None,
        reply,
    })
    .await
    .unwrap();
    received.await.unwrap().unwrap();
    thread.join().unwrap();
    let mut state = root.api_state();
    let request = pb::CloseoutTapeRequest {
        tape_uuid: TAPE.to_vec(),
        expected_pool_id: Some(POOL.into()),
        idempotency_key: Some(pb::IdempotencyKey {
            value: Uuid::new_v4().as_bytes().to_vec(),
        }),
    };
    let original =
        crate::tape_closeout::start(&state, AuditActor::System, request.clone()).unwrap();
    let id = Uuid::from_slice(&original.operation_id).unwrap();
    // The debt-free tape completes before requiring a drive.
    tokio::time::timeout(StdDuration::from_secs(2), async {
        while state.operations.is_live(&id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (changer, _rx) = mpsc::channel(1);
    let pool =
        DrivePool::new_for_library(LIBRARY, changer, HashMap::new(), Arc::new(HashMap::new()));
    let (hold, _reservation) = pool.reserve_worker_tape(TAPE).unwrap();
    if finalizing {
        hold.finalizing(Uuid::new_v4());
    }
    state.drive_pool = Some(pool);
    assert_eq!(
        crate::tape_closeout::start(&state, AuditActor::System, request.clone()).unwrap(),
        original
    );
    let key = Uuid::from_slice(&request.idempotency_key.as_ref().unwrap().value).unwrap();
    let (operation, accepted) = root
        .state
        .library_runtime()
        .operation_request(
            b7lib::OperationKind::TapeCloseout,
            &crate::catalog_conversion::audit_actor_fingerprint(&AuditActor::System),
            *key.as_bytes(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        operation.operation.as_slice(),
        original.operation_id.as_slice()
    );
    assert_eq!(accepted.idempotency_key, Some(*key.as_bytes()));
    let operations = state.index().unwrap().list_operations().unwrap();
    assert!(
        operations
            .iter()
            .any(|operation| operation.operation_id == id.to_string()
                && operation.state == "finished")
    );
    // Occupied tapes cannot be unassigned. Retirement is the permitted
    // admission change; completed idempotent replay must still win over it.
    root.state
        .retire_tape(remanence_state::RetireTapeInput {
            tape_uuid: TAPE,
            reason: "completed replay after retirement".into(),
        })
        .unwrap();
    state.operations = Default::default();
    assert_eq!(
        crate::tape_closeout::start(&state, AuditActor::System, request).unwrap(),
        original
    );
}

/// Run the real field hook against the model transport in an isolated process:
/// the seed receipt survives and a post-dispatch failure cannot commit the tail.
#[cfg(feature = "field-kit")]
#[tokio::test]
async fn b8_field_failure_is_after_real_model_dispatch() {
    const CHILD: &str = "REM_B8_MODEL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "write_owner::tests::durability_tests::b7_tests::b8_field_failure_is_after_real_model_dispatch", "--nocapture"])
            .env(CHILD, "1").status().unwrap();
        assert!(status.success());
        return;
    }
    let root = DurabilityRoot::new("AOX032L9", true);
    let gate = root.path().join("gate");
    std::fs::create_dir(&gate).unwrap();
    std::env::set_var("REM_FIELD_GATE_DIR", &gate);
    std::env::set_var("REM_FIELD_TRACE", root.path().join("commands.jsonl"));
    std::env::set_var("REM_FIELD_PROGRESS", root.path().join("progress.jsonl"));
    std::env::set_var("REM_FIELD_ALLOW_FAIL", "1");
    let world = model_world("AOX032L9", true);
    let (tx, opened, thread) = root
        .writer(open_model_library(world.clone()), selected(), |_, _| {})
        .await;
    let id = opened.unwrap();
    append_actor_test_file(
        &tx,
        id,
        root.path().join("seed"),
        "seed",
        "seed",
        b"retained",
    )
    .await;
    let (reply, rx) = oneshot::channel();
    tx.send(DriveCommand::Checkpoint {
        session_id: id,
        trigger: CheckpointTrigger::Explicit,
        expected_batch_id: None,
        reply: Some(reply),
    })
    .await
    .unwrap();
    rx.await.unwrap().unwrap();
    let before = summary(&root.api_state(), TAPE).unwrap();
    assert!(before.protected < before.total);
    std::fs::write(gate.join("arm.json"),serde_json::json!({"schema":"rem.field.arm.v1", "tape_uuid":Uuid::from_bytes(TAPE).to_string(),"barcode":"AOX032L9","action":"fail","nonce":Uuid::new_v4().to_string()}).to_string()).unwrap();
    let release = std::thread::spawn({
        let gate = gate.clone();
        move || {
            let start = std::time::Instant::now();
            while !gate.join("dispatch.json").exists() {
                assert!(
                    start.elapsed() < StdDuration::from_secs(5),
                    "no real WRITE completion"
                );
                std::thread::sleep(StdDuration::from_millis(10));
            }
            let proof: serde_json::Value =
                serde_json::from_slice(&std::fs::read(gate.join("dispatch.json")).unwrap())
                    .unwrap();
            assert!(proof["bytes_completed"].as_u64().unwrap() > 0);
            assert_eq!(proof["committed"], false);
            std::fs::write(gate.join("release"), b"fail").unwrap();
        }
    });
    let result = append_actor_test_file_result(
        &tx,
        id,
        root.path().join("abandoned"),
        "abandoned",
        "abandoned",
        &vec![2; BLOCK as usize * 2],
    )
    .await;
    assert!(result.is_err(), "injected append returned a receipt");
    release.join().unwrap();
    drop(tx);
    thread.join().unwrap();
    let after = summary(&root.api_state(), TAPE).unwrap();
    assert_eq!(after.total, before.total);
    assert_eq!(after.object_count, 1);
    assert!(after.last_session_end.unwrap().tail_file_count > 0);
    assert!(
        after.protected < after.total,
        "dispatch failure leaves explicit closeout debt"
    );
    let (tx, opened, thread) = root
        .writer(open_model_library(world), selected(), |_, _| {})
        .await;
    let id = opened.expect("named failed-append tail must recover without acknowledgement");
    let recovered = summary(&root.api_state(), TAPE).unwrap();
    assert_eq!(recovered.protected, recovered.total);
    assert_eq!(recovered.total, before.total);
    let stages = std::fs::read_to_string(root.path().join("host-stages.jsonl")).unwrap();
    assert!(stages.contains("checksum"));
    assert!(stages.contains("native_publication_fsync"));
    let proof: serde_json::Value =
        serde_json::from_slice(&std::fs::read(gate.join("dispatch.json")).unwrap()).unwrap();
    assert!(proof["trace_offset"].as_u64().unwrap() > 0);
    close_writer(&tx, id, thread).await;
}

/// Hold a real model WRITE with more slabs queued, then fail ingress before
/// release. Expiry uses the same actor path and must be rejected by the verifier.
#[cfg(feature = "field-kit")]
#[tokio::test]
async fn b8_field_hold_cancel_and_expiry() {
    use sha2::{Digest, Sha256};
    const CHILD: &str = "REM_B8_HOLD_CHILD";
    let Ok(mode) = std::env::var(CHILD) else {
        for mode in ["cancel", "expiry"] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "write_owner::tests::durability_tests::b7_tests::b8_field_hold_cancel_and_expiry", "--nocapture"])
                .env(CHILD, mode).status().unwrap();
            assert!(status.success(), "{mode}");
        }
        return;
    };
    let root = DurabilityRoot::new("AOX032L9", true);
    let gate = root.path().join("gate");
    std::fs::create_dir(&gate).unwrap();
    std::env::set_var("REM_FIELD_GATE_DIR", &gate);
    std::env::set_var("REM_FIELD_TRACE", root.path().join("commands.jsonl"));
    if mode == "expiry" {
        std::env::set_var("REM_B8_TEST_HOLD_MS", "100");
    }
    let world = model_world("AOX032L9", true);
    let (tx, opened, thread) = root
        .writer(open_model_library(world), selected(), |_, _| {})
        .await;
    let id = opened.unwrap();
    append_actor_test_file(
        &tx,
        id,
        root.path().join("seed"),
        "seed",
        "seed",
        b"retained",
    )
    .await;
    let (reply, rx) = oneshot::channel();
    tx.send(DriveCommand::Checkpoint {
        session_id: id,
        trigger: CheckpointTrigger::Explicit,
        expected_batch_id: None,
        reply: Some(reply),
    })
    .await
    .unwrap();
    rx.await.unwrap().unwrap();
    let before = summary(&root.api_state(), TAPE).unwrap();
    let nonce = Uuid::new_v4();
    std::fs::write(
        gate.join("arm.json"),
        serde_json::json!({"schema":"rem.field.arm.v1",
        "tape_uuid":Uuid::from_bytes(TAPE).to_string(),"barcode":"AOX032L9","action":"hold",
        "nonce":nonce.to_string(),"session_id":id.to_string()})
        .to_string(),
    )
    .unwrap();
    let payload = vec![2; 8 * 1024 * 1024];
    let digest: [u8; 32] = Sha256::digest(&payload).into();
    let size = payload.len() as u64;
    let manager = crate::io_memory::IoMemoryReservation::new(size).unwrap();
    let (mut producer, consumer, control) =
        crate::append_ring::create_append_ring(&manager, size / 2, 75, 25, size).unwrap();
    // Fill queued slabs and retain the producer without Finish. No producer
    // task may panic unseen while the actor is settling the failure.
    producer.push(&payload[..payload.len() / 2]).await.unwrap();
    let mut producer = Some(producer);
    control.wait_for_prefill().await.unwrap();
    let (reply, rx) = oneshot::channel();
    tx.send(DriveCommand::AppendFinish {
        session_id: id,
        source: crate::WriteObjectSource::Streamed(crate::pool_write::StreamedWriteSource::new(
            consumer,
            size,
            digest,
            control.clone(),
        )),
        archive_path: "abandoned".into(),
        caller_object_id: "abandoned".into(),
        expected_content_sha256: Some(digest),
        expected_object_id: None,
        representation: crate::PoolWriteRepresentation::Plaintext,
        input_kind: crate::WriteObjectInputKind::LogicalFile,
        live_write_counter: None,
        reply,
    })
    .await
    .unwrap();
    tokio::time::timeout(StdDuration::from_secs(5), async {
        while !gate.join("dispatch.json").exists() {
            tokio::time::sleep(StdDuration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let proof: serde_json::Value =
        serde_json::from_slice(&std::fs::read(gate.join("dispatch.json")).unwrap()).unwrap();
    assert!(gate.join("holding.json").exists());
    assert!(
        control.occupancy_bytes() > u64::from(BLOCK),
        "must have buffered data when cancelled"
    );
    if mode == "cancel" {
        // Same order as OverlapReceiveGuard::drop, without a sandbox socket.
        control.fail("client disconnected during append");
        super::super::field_gate::stream_cancelled(id);
        drop(producer.take());
        assert!(gate.join("cancelled.json").exists());
        std::fs::write(gate.join("release"), b"cancel").unwrap();
    }
    let result = tokio::time::timeout(StdDuration::from_secs(5), rx)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err(), "abandoned ring returned a receipt");
    drop(producer);
    drop(tx);
    thread.join().unwrap();
    assert!(!gate.join("holding.json").exists());
    assert_eq!(gate.join("timeout.json").exists(), mode == "expiry");
    let trace = std::fs::read(root.path().join("commands.jsonl")).unwrap();
    let offset = proof["trace_offset"].as_u64().unwrap() as usize;
    let subsequent = std::str::from_utf8(&trace[offset..]).unwrap();
    let state = root.api_state();
    let after = summary(&state, TAPE).unwrap();
    assert_eq!(after.object_count, 1);
    // Closeout clears the summary's latest-ending pointer, so inspect the
    // durable TailFile itself, including the already-closed-out ending.
    use remanence_state::tape_log::{codec::Decoder, store::Header, Chunk, Record, TailFilemark};
    use std::io::Seek;
    let path = state
        .checkpoint_journal_dir
        .join(format!("{}.remtape", Uuid::from_bytes(TAPE).simple()));
    let mut file = std::fs::File::open(path).unwrap();
    Header::decode(&mut file, TAPE).unwrap();
    let offset = file.stream_position().unwrap();
    let mut decoder = Decoder::at(file, 1, offset);
    let mut tails = 0;
    while let Some(frame) = decoder.next_frame().unwrap() {
        if let Record::PayloadContinuation(c) = frame.record {
            if let Chunk::TailFile(tail) = c.chunk {
                tails += 1;
                assert_eq!(
                    tail.known_blocks * u64::from(BLOCK),
                    proof["bytes_completed"].as_u64().unwrap(),
                    "actor dispatched another block from the already-failed ring"
                );
                assert_eq!(tail.unknown_blocks, 0);
                assert_eq!(tail.filemark, TailFilemark::Absent);
            }
        }
    }
    assert_eq!(tails, 1);
    // The ending may immediately rebuild closeout. Every later WRITE must be
    // accounted for by that sidecar's committed cursor advancement.
    let written: u64 = subsequent
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|row| row["cdb"][0] == 10)
        .map(|row| row["bytes_transferred"].as_u64().unwrap())
        .sum();
    let closeout_bytes = if after.cursor.lba > before.cursor.lba {
        (after.cursor.lba - before.cursor.lba - 1) * u64::from(BLOCK)
    } else {
        0
    };
    assert_eq!(written, closeout_bytes, "extra writes outside closeout");
    if mode == "expiry" {
        let verifier = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fieldtest/scripts/session-epoch-evidence.py");
        let output = std::process::Command::new("python3")
            .arg(verifier)
            .args([
                "verify",
                root.path().to_str().unwrap(),
                "kill-mid-write",
                "",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("field hold expired"));
        let observed: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.path().join("verify-gate-state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(observed["timeout"], true);
    }
}

/// A worker's short hold remains selectable while it owns the native lease;
/// changing that hold to finalization wakes selection and returns typed Busy.
#[tokio::test]
async fn b10_pool_joins_worker_closeout_but_not_its_finalization() {
    for finalizing in [false, true] {
        let root = DurabilityRoot::new(BARCODE, true);
        let world = model_world(BARCODE, true);
        typed_due_tape(&root, world.clone()).await;
        let mut state = root.api_state();
        state.library_snapshot = Some(library_snapshot_cell(
            world.lock().unwrap().library_snapshot(),
        ));
        let (changer, mut changer_rx) = mpsc::channel(2);
        let (drive, mut drive_rx) = mpsc::channel(2);
        let pool = DrivePool::new_for_library(
            LIBRARY,
            changer,
            HashMap::from([(BAY, drive)]),
            Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
        );
        state.drive_pool = Some(pool.clone());
        let (hold, reservation) = pool.reserve_worker_tape(TAPE).unwrap();
        let authority =
            TapeAuthority::open(&*state.checkpoint_journal_dir, TAPE, &state.index_path).unwrap();
        let lease = authority.acquire_exclusive().unwrap();
        let task_state = state.clone();
        let mut opening = tokio::spawn(async move {
            crate::mount::open_write_session(
                AuditActor::System,
                &task_state,
                crate::mount::WriteSessionTarget::Pool {
                    pool_id: POOL.into(),
                },
                None,
            )
            .await
        });
        assert!(
            tokio::time::timeout(StdDuration::from_millis(50), &mut opening)
                .await
                .is_err()
        );
        assert!(drive_rx.try_recv().is_err());
        assert!(changer_rx.try_recv().is_err());
        if finalizing {
            let operation = Uuid::new_v4();
            hold.finalizing(operation);
            let error = tokio::time::timeout(StdDuration::from_secs(2), opening)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(
                crate::drive_pool::TapeBusy::from_status(&error).unwrap().0,
                operation
            );
            assert!(drive_rx.try_recv().is_err());
        } else {
            drop(lease);
            drop(reservation);
            drop(hold);
            match tokio::time::timeout(StdDuration::from_secs(2), drive_rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                DriveCommand::OpenWrite {
                    selected, reply, ..
                } => {
                    assert_eq!(selected.tape_uuid, TAPE);
                    reply
                        .send(Err(Status::cancelled("observed chosen tape")))
                        .unwrap();
                }
                _ => panic!("expected write admission"),
            }
            assert_eq!(
                opening.await.unwrap().unwrap_err().code(),
                tonic::Code::Cancelled
            );
        }
    }
}

/// A durable debt attempt crosses its early checks, then is paused immediately
/// before motion admission. The queue variant also waits for changer capacity.
async fn shutdown_debt_at_motion_admission(queued: bool) {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    {
        let mut world = world.lock().unwrap();
        let barcode = world.drive_bays.get_mut(&BAY).unwrap().take().unwrap();
        world.drive_source_slots.insert(BAY, None);
        world.slots[0].full = true;
        world.slots[0].barcode = Some(barcode);
    }
    let mut state = root.api_state();
    let mut library = open_model_library(world.clone());
    state.library_snapshot = Some(library_snapshot_cell(library.library().clone()));
    let (changer, mut changer_rx) = mpsc::channel(1);
    let (drive, mut drive_rx) = mpsc::channel(1);
    let pool = DrivePool::new_for_library(
        LIBRARY,
        changer.clone(),
        HashMap::from([(BAY, drive)]),
        Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
    );
    state.drive_pool = Some(pool.clone());
    scan(&state).unwrap();
    assert!(state.closeout_work.contains((TAPE, 1)));
    let before = world.lock().unwrap().command_log.len();
    let (entered, reached) = oneshot::channel();
    if queued {
        changer
            .send(ChangerCommand::Reconcile {
                tape_uuid: TAPE,
                handle: state
                    .operations
                    .register(Uuid::new_v4(), "test_queue_barrier"),
            })
            .await
            .unwrap();
        *pool.motion_admission_hook.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
        }));
    } else {
        let stopping = state.clone();
        *pool.motion_admission_hook.lock().unwrap() = Some(Box::new(move || {
            stopping.begin_shutdown();
            entered.send(()).unwrap();
        }));
    }
    let worker_state = state.clone();
    let mut worker = tokio::spawn(async move {
        crate::closeout_obligation::service_unheld_for_test(&worker_state).await
    });
    tokio::time::timeout(StdDuration::from_secs(5), reached)
        .await
        .unwrap()
        .unwrap();
    if queued {
        // Consume the real signal synchronously: Tokio's signal self-pipe uses
        // send(), which the offline test sandbox denies even for socketpair.
        // SAFETY: this isolated child blocks/restores only its calling thread's
        // mask; raise targets that thread and sigwait consumes the pending signal.
        unsafe {
            let mut signals = std::mem::zeroed();
            let mut previous = std::mem::zeroed();
            assert_eq!(libc::sigemptyset(&mut signals), 0);
            assert_eq!(libc::sigaddset(&mut signals, libc::SIGTERM), 0);
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_BLOCK, &signals, &mut previous),
                0
            );
            assert_eq!(libc::raise(libc::SIGTERM), 0);
            let mut received = 0;
            assert_eq!(libc::sigwait(&signals, &mut received), 0);
            assert_eq!(received, libc::SIGTERM);
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut()),
                0
            );
        }
        state.begin_shutdown();
        assert!(matches!(
            changer_rx.recv().await,
            Some(ChangerCommand::Reconcile { .. })
        ));
    }
    // Drive real model I/O if a regression admits a command. This both avoids
    // hanging on the base and makes the failure evidence a physical CDB trace.
    let policy = remanence_library::StaticAllowlist::new([LIBRARY]);
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            tokio::select! {
                result = &mut worker => { result.unwrap(); break; }
                command = changer_rx.recv() => {
                    let Some(ChangerCommand::Move { src, dst, reply, dismount_guard, .. }) = command else {
                        panic!("unexpected changer command");
                    };
                    library.move_medium(src, dst, &policy).unwrap();
                    drop(dismount_guard);
                    reply.send(Ok(())).unwrap();
                }
                command = drive_rx.recv() => {
                    let Some(DriveCommand::CloseoutTape { reply, needs_drive_load, .. }) = command else {
                        panic!("unexpected drive command");
                    };
                    if needs_drive_load { library.open_drive(BAY, &policy).unwrap().load().unwrap(); }
                    reply.send(Err(Status::unavailable("model attempt settled"))).unwrap();
                }
            }
        }
    }).await.unwrap();
    state.shutdown_drive_pool().await.unwrap();
    let world = world.lock().unwrap();
    assert!(
        world.command_log[before..]
            .iter()
            .all(|c| !matches!(c.opcode, 0xa5 | 0x1b)),
        "debt worker issued MOVE/LOAD after shutdown: {:?}",
        &world.command_log[before..]
    );
    assert!(
        world.loaded_barcode(BAY).is_none(),
        "shutdown leaves drive empty"
    );
    drop(world);
    assert!(summary(&state, TAPE).unwrap().closeout_due());
    assert!(state.closeout_work.contains((TAPE, 1)));
    state.closeout_work.assert_unattempted_for_test(TAPE);
    assert!(!state
        .index()
        .unwrap()
        .tape_io_is_fenced(Some(&TAPE), None, None)
        .unwrap());
}

/// An attempt already waiting for channel capacity must recheck at commitment.
#[test]
fn shutdown_gate_pending_closeout_debt_does_not_move_or_load() {
    const CHILD: &str = "REM_TEST_SHUTDOWN_DEBT_SIGNAL";
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(shutdown_debt_at_motion_admission(true));
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "write_owner::tests::durability_tests::b7_tests::shutdown_gate_pending_closeout_debt_does_not_move_or_load", "--nocapture"])
        .env(CHILD, "1").output().unwrap();
    assert!(output.status.success(), "SIGTERM debt child: {output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

/// Set shutdown at an exact hook after the worker's early checks, without sleeps.
#[tokio::test]
async fn shutdown_gate_debt_race_after_early_check_does_not_move() {
    shutdown_debt_at_motion_admission(false).await;
}
