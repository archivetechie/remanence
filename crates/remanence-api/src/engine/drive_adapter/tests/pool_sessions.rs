//! Session assertions migrated from the deleted direct writer. Every write here
//! uses the owned actor; raw faults are confined to the virtual transport.
use super::*;
use crate::pool_write::*;
use remanence_parity::{ParityScheme, SchemeId, TapeFileKind, TapeReportPublisher};
use remanence_state::authority::row_fixtures::RowAuthority as TapeRowAuthority;
use remanence_state::authority::TapeAuthorityView;
use remanence_state::{TapeAuthority, TerminalFinalizationProgress};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

fn scheme(stripe: u16) -> crate::ParityConfig {
    crate::ParityConfig::Scheme(ParityScheme {
        id: SchemeId::new_static("pool-session"),
        data_blocks_per_stripe: stripe,
        parity_blocks_per_stripe: 1,
        stripes_per_neighborhood: 1,
    })
}
fn checkpoint(f: &Fixture) -> TapeAuthority {
    remanence_state::authority::fixtures::AuthorityBuilder::new(
        f.config.journal.dir.join("tapes"),
        UUID,
    )
    .build()
    .unwrap()
}
fn parity(f: &Fixture) -> TapeRowAuthority {
    let tape = f.index().get_tape(&UUID).unwrap().unwrap();
    let (_, crate::ParityConfig::Scheme(scheme)) =
        selected_tape_geometry(&tape, "default").unwrap()
    else {
        panic!("parity tape")
    };
    remanence_state::authority::row_fixtures::RowAuthorityBuilder::new(
        f.config.journal.dir.join("tapes"),
        UUID,
        BLOCK,
        scheme,
    )
    .build()
    .unwrap()
}
fn command_count(f: &Fixture) -> usize {
    f.commands.lock().unwrap().len()
}
/// Count both LOCATE encodings at the transport boundary, including read positioning.
fn locate_count(f: &Fixture, from: usize) -> usize {
    f.commands.lock().unwrap()[from..]
        .iter()
        .filter(|c| matches!(c[0], 0x2b | 0x92))
        .count()
}
fn no_modifications(f: &Fixture, from: usize) {
    assert!(!f.commands.lock().unwrap()[from..]
        .iter()
        .any(|c| matches!(c[0], 0x0a | 0x10 | 0x19)));
}
fn recipient(byte: u8, slot: u8) -> remanence_aead::RecipientPublicKey {
    remanence_aead::RecipientPrivateKey::new([byte; 16], "test", [byte; 32])
        .unwrap()
        .public_key(slot)
        .unwrap()
}

/// Faults change physical responses only, never catalog or actor outcomes.
struct FaultTransport {
    inner: Transport,
    replica_attempts: Option<Arc<AtomicUsize>>,
    misdirect_locate: bool,
    located: bool,
}
impl SgTransport for FaultTransport {
    fn execute_in(
        &mut self,
        cdb: &[u8],
        bytes: &mut [u8],
    ) -> std::result::Result<TransferOutcome, ScsiError> {
        let result = self.inner.execute_in(cdb, bytes)?;
        if cdb[0] == 0x34 && self.misdirect_locate && self.located {
            bytes[8..16].copy_from_slice(&99u64.to_be_bytes());
        }
        Ok(result)
    }
    fn execute_out(
        &mut self,
        cdb: &[u8],
        bytes: &[u8],
    ) -> std::result::Result<TransferOutcome, ScsiError> {
        if cdb[0] == 0x0a && remanence_parity::parse_tape_index_replica_header(bytes, &UUID).is_ok()
        {
            if let Some(attempts) = &self.replica_attempts {
                attempts.fetch_add(1, Ordering::SeqCst);
                return Err(ScsiError::TransportError {
                    status: 0,
                    host_status: 3,
                    driver_status: 0,
                    info: 1,
                    sense: vec![],
                });
            }
        }
        self.inner.execute_out(cdb, bytes)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> std::result::Result<(), ScsiError> {
        let result = self.inner.execute_none(cdb);
        if matches!(cdb[0], 0x2b | 0x92) {
            self.located = true;
        }
        result
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}
fn configured_owner(
    f: &Fixture,
    state: StateHandle,
    memory: Option<u64>,
    replicas: Option<Arc<AtomicUsize>>,
    misdirect: bool,
    admissions: crate::write_admission::WriteAdmissionCoordinator,
) -> MountedDrive {
    configured_owner_and_memory(f, state, memory, replicas, misdirect, admissions).0
}

fn configured_owner_and_memory(
    f: &Fixture,
    mut state: StateHandle,
    memory: Option<u64>,
    replicas: Option<Arc<AtomicUsize>>,
    misdirect: bool,
    admissions: crate::write_admission::WriteAdmissionCoordinator,
) -> (MountedDrive, Arc<crate::io_memory::IoMemoryReservation>) {
    let mut mount = crate::OperatorMount::with_transport_for_test(
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(FaultTransport {
            inner: Transport {
                inner: ModelTransport::new(f.world.clone(), DeviceRole::Drive { bay: BAY }),
                commands: f.commands.clone(),
                fault: f.fault.clone(),
                evidence: Some(f.config.audit.dir.clone()),
                last_opcode: None,
                bootstrap_step: 0,
                empty_prefix_recovery: None,
            },
            replica_attempts: replicas,
            misdirect_locate: misdirect,
            located: false,
        }),
        &mut state,
        f.root.path(),
    )
    .unwrap();
    use crate::MountBackend;
    let mounted = mount
        .mount(crate::MountTarget::Device {
            path: DEVICE.into(),
            expected_uuid: Some(UUID),
        })
        .unwrap();
    mount.finish().unwrap();
    let mut cfg = mounted_config(
        &state,
        &mounted,
        StaticAllowlist::new([SERIAL]),
        Default::default(),
    )
    .unwrap();
    cfg.write_admissions = admissions;
    if let Some(memory) = memory {
        cfg.io_memory = crate::io_memory::IoMemoryReservation::new(memory).unwrap();
    }
    let memory = cfg.io_memory.clone();
    (
        MountedDrive::start_configured(state, mounted, cfg, None).unwrap(),
        memory,
    )
}

/// Fail both the real checkpoint frame fsync and its rollback fsync, then
/// retry through a separate actor so a failed-session gate cannot mask quarantine.
#[test]
fn uncertain_checkpoint_append_quarantines_identity_until_restart() {
    use remanence_chaos::file_model::{FileEvent, MemoryDirectory};
    use remanence_library::durable_file::test_support::register;

    for parity_enabled in [false, true] {
        let admissions = crate::write_admission::WriteAdmissionCoordinator::default();
        let (f, state) = Fixture::new(parity_enabled);
        let files = MemoryDirectory::default();
        let registration = register(f.config.journal.dir.join("tapes"), Arc::new(files.clone()));
        let mut actor = configured_owner(&f, state, None, None, false, admissions.clone());
        actor.open_session("default").unwrap();
        let publication = remanence_state::authority::fixtures::publication_target(&checkpoint(&f));
        let failures = Arc::new(AtomicUsize::new(0));
        let observed = failures.clone();
        let backend = files.clone();
        let failed_at = Arc::new(AtomicUsize::new(usize::MAX));
        let observed_at = failed_at.clone();
        let commands = f.commands.clone();
        let syncs = AtomicUsize::new(0);
        files.observe(Some(Arc::new(move |event| {
            if let FileEvent::BeforeSync(path) = event {
                if publication.matches(&path) && syncs.fetch_add(1, Ordering::SeqCst) == 1 {
                    observed_at.store(commands.lock().unwrap().len(), Ordering::SeqCst);
                    backend.fail_next_sync(&path).unwrap();
                    observed.fetch_add(1, Ordering::SeqCst);
                }
            }
        })));
        let error = actor.append(f.request("uncertain-caller")).unwrap_err();
        assert_eq!(
            failures.load(Ordering::SeqCst),
            1,
            "single tape-log fsync failed"
        );
        assert!(
            error
                .status
                .message()
                .contains("durable authority uncertain"),
            "{error}"
        );
        assert!(
            error.status.message().contains("journal reconciliation"),
            "{error}"
        );
        assert!(f
            .index()
            .get_native_object_by_unique_caller_object_id("uncertain-caller")
            .unwrap()
            .is_none());
        let before_retry = command_count(&f);
        assert!(actor
            .append(f.request("after-publication-failure"))
            .is_err());
        no_modifications(&f, before_retry);
        files.observe(None);
        let _ = actor.finish();
        no_modifications(&f, failed_at.load(Ordering::SeqCst));
        assert!(f
            .index()
            .tape_io_is_fenced(Some(&UUID), None, None)
            .unwrap());
        drop(registration);

        // Another drive has no tape fence or failed-session latch. Only the shared
        // in-process identity claim can refuse its otherwise valid append.
        let (other, state) = Fixture::new(false);
        let mut retry = configured_owner(&other, state, None, None, false, admissions.clone());
        retry.open_session("default").unwrap();
        let before = command_count(&other);
        let error = retry.append(other.request("uncertain-caller")).unwrap_err();
        assert_eq!(error.status.code(), tonic::Code::Aborted, "{error}");
        assert!(
            error
                .status
                .message()
                .contains("same pool/caller replay key"),
            "{error}"
        );
        no_modifications(&other, before);
        retry.finish().unwrap();
        // Recreating the process-wide coordinator models restart. It does not
        // release the first tape's durable fence or bypass journal reconciliation.
        drop(admissions);
        let mut restarted = configured_owner(
            &other,
            other.reopen().unwrap(),
            None,
            None,
            false,
            Default::default(),
        );
        let committed = restarted
            .write_checkpointed(other.request("uncertain-caller"))
            .unwrap();
        assert_eq!(committed.object.caller_object_id, "uncertain-caller");
        restarted.finish().unwrap();
    }
}

#[test]
fn selected_drive_writer_binds_media_check_and_write_to_one_drive() {
    let (f, state) = Fixture::new(false);
    f.world.lock().unwrap().tapes.get_mut("HAND").unwrap().worm = true;
    let (library, drive, policy) = super::library::library_parts(&f);
    let before = command_count(&f);
    let mut actor = MountedDrive::from_placed_library(
        state,
        library,
        drive,
        policy,
        UUID,
        "worm",
        f.root.path(),
    )
    .unwrap();
    let error = actor.write_checkpointed(f.request("worm")).unwrap_err();
    assert!(error.to_string().to_lowercase().contains("worm"), "{error}");
    let _ = actor.finish();
    let commands = f.commands.lock().unwrap();
    let opcodes: Vec<_> = commands[before..].iter().map(|c| c[0]).collect();
    assert!(opcodes.contains(&0x01) && opcodes.contains(&0x08));
    assert!(opcodes.contains(&0x1a));
    for forbidden in [0x15, 0x0a, 0x10] {
        assert!(!opcodes.contains(&forbidden));
    }
    drop(commands);
    f.world.lock().unwrap().tapes.get_mut("HAND").unwrap().worm = false;
    let before = command_count(&f);
    let mut actor = super::library::library_owner(&f, f.reopen().unwrap(), "rewritable").unwrap();
    let result = actor.write_checkpointed(f.request("rewritable")).unwrap();
    assert_eq!(result.object.copies.len(), 1);
    let commands = f.commands.lock().unwrap();
    let opcodes: Vec<_> = commands[before..].iter().map(|c| c[0]).collect();
    let mode_sense = opcodes.iter().position(|c| *c == 0x1a).unwrap();
    let mode_select = opcodes.iter().position(|c| *c == 0x15).unwrap();
    let verified = opcodes
        .iter()
        .enumerate()
        .find(|(i, c)| *i > mode_select && **c == 0x1a)
        .unwrap()
        .0;
    let write = opcodes
        .iter()
        .position(|c| matches!(c, 0x0a | 0x10))
        .unwrap();
    assert!(mode_sense < mode_select && mode_select < verified && verified < write);
    let before = commands.len();
    drop(commands);
    let replay = actor.write_checkpointed(f.request("rewritable")).unwrap();
    assert!(replay.is_replay());
    assert_eq!(replay.object.object_id, result.object.object_id);
    assert_eq!(command_count(&f), before);
    let conflict = f.request("rewritable");
    std::fs::write(
        f.root.path().join("rewritable"),
        b"different caller content",
    )
    .unwrap();
    assert!(
        matches!(actor.write_checkpointed(conflict), Err(crate::MountError::PoolWrite(cause)) if matches!(*cause, PoolWriteError::CallerObjectIdConflict { .. }))
    );
    assert_eq!(command_count(&f), before);
    actor.finish().unwrap();
}

#[test]
fn encrypted_parity_write_uses_configured_spool_ceiling_before_object_motion() {
    let (f, state) = Fixture::with_parity(scheme(2));
    let mut actor = configured_owner(
        &f,
        state,
        Some(
            remanence_parity::closeout::EpochAccumulator::working_reservation_bytes(
                match &scheme(2) {
                    remanence_parity::ParityConfig::Scheme(s) => s,
                    _ => unreachable!(),
                },
                BLOCK,
                0,
            )
            .unwrap(),
        ),
        None,
        false,
        Default::default(),
    );
    let mut input = f.request("encrypted-capacity");
    input.representation = PoolWriteRepresentation::Encrypted {
        recipients: vec![recipient(0x71, 0), recipient(0x72, 1)],
    };
    actor.open_session("default").unwrap();
    let before = command_count(&f);
    let error = actor.write_checkpointed(input).unwrap_err();
    assert!(error.to_string().contains("ParitySpoolCapacity"), "{error}");
    if let crate::MountError::Actor(failure) = &error {
        assert_eq!(failure.status.code(), tonic::Code::ResourceExhausted);
    } else {
        panic!("typed capacity error: {error:?}");
    }
    let writes = f.commands.lock().unwrap()[before..]
        .iter()
        .filter(|c| c[0] == 0x0a)
        .count();
    assert_eq!(writes, 0, "spool reservation refuses before Object motion");

    assert_eq!(
        f.world.lock().unwrap().tapes["HAND"].records.len(),
        2,
        "only the original identity bootstrap and delimiter"
    );
    assert!(f
        .index()
        .get_native_object_by_unique_caller_object_id("encrypted-capacity")
        .unwrap()
        .is_none());
    let _ = actor.finish();
    assert!(checkpoint(&f).replay().unwrap().is_empty());
}

#[test]
fn checkpointed_parity_raw_write_failure_names_tail_and_allows_retry() {
    let (f, state) = Fixture::with_parity(scheme(2));
    let mut actor = f.owner(state);
    actor.open_session("default").unwrap();
    *f.fault.lock().unwrap() = Some(0x0a);
    assert!(actor.write_checkpointed(f.request("raw-fence")).is_err());
    let _ = actor.finish();
    assert_eq!(f.world.lock().unwrap().tapes["HAND"].records.len(), 2);
    assert!(checkpoint(&f).replay().unwrap().is_empty());
    let index = f.index();
    let fences = index
        .tape_io_admission_conflicts(&UUID, Some("HAND"))
        .unwrap();
    assert!(
        fences.is_empty(),
        "durable live ends do not fence reads or retries"
    );
    let mut retry = f.owner(f.reopen().unwrap());
    retry.write_checkpointed(f.request("raw-retry")).unwrap();
    retry.finish().unwrap();
}

#[test]
fn batch_of_one_core_journals_tape_for_later_daemon_admission() {
    let (f, state) = Fixture::new(false);
    let journal = checkpoint(&f);
    let lease = journal.acquire_exclusive().unwrap();
    let mut actor = f.owner(state);
    let before = command_count(&f);
    assert!(actor.write_checkpointed(f.request("leased")).is_err());
    assert_eq!(
        command_count(&f),
        before,
        "competing checkpoint lease rejects before positioning"
    );
    drop(lease);
    let result = actor.write_checkpointed(f.request("batch-one")).unwrap();
    actor.finish().unwrap();
    let record = journal.last().unwrap().unwrap();
    assert_eq!(record.committed_object_count, 1);
    assert_eq!(record.objects.len(), 1);
    let index = f.index();
    assert!(index
        .get_native_object(&uuid::Uuid::from_bytes(result.object.object_id).to_string())
        .unwrap()
        .is_some());
    assert_eq!(
        select_tape_in_pool_for_write_session(
            &index,
            &f.config.tape_pools[0],
            7,
            &HashSet::new(),
            &f.config.journal.dir.join("tapes")
        )
        .unwrap()
        .tape_uuid,
        UUID
    );
}

/// Read complete host history against the bound native tape and expected provisioned geometry.
fn checked_received_terminal(
    library_dir: &Path,
    tape_dir: &Path,
    sqlite_path: &Path,
    library_uuid: [u8; 16],
    expected_parity: Option<&remanence_state::library_log::ParityScheme>,
    segments: &mut std::collections::BTreeMap<String, Vec<u8>>,
) -> (
    remanence_state::library_log::store::Replay,
    Vec<(
        remanence_state::library_log::Record,
        remanence_state::library_log::store::Receipt,
    )>,
) {
    use remanence_state::library_log::{native_view::NativeTapeView, store, Tag};
    let entries = TapeAuthority::list_entries(tape_dir).unwrap();
    assert_eq!(
        entries,
        vec![tape_dir.join(format!("{}.remtape", uuid::Uuid::from_bytes(UUID).simple()))]
    );
    let mut native = std::fs::File::open(&entries[0]).unwrap();
    remanence_state::tape_log::store::Header::decode(&mut native, UUID).unwrap();
    let view = NativeTapeView::probe(tape_dir, sqlite_path).unwrap();
    let mut received = Vec::new();
    let replay = store::replay_observed_with_received(
        library_dir,
        library_uuid,
        &view,
        &mut |_| Ok(()),
        &mut |record, receipt| {
            received.push((record.clone(), receipt.clone()));
            Ok(())
        },
    )
    .unwrap();
    assert!(replay.refusal.is_none(), "{:?}", replay.refusal);
    assert!(replay.fold.pending.is_empty());
    assert!(!replay.segments.is_empty());
    assert!(received
        .iter()
        .any(|(record, _)| record.reprovision().is_some_and(|provision| {
            provision.tape.uuid == UUID
                && provision.label.as_ref().map(|label| label.as_str()) == Some("HAND")
                && provision.medium.record_size == 262144
                && provision.parity_scheme.as_ref() == expected_parity
        })));
    assert!(received
        .iter()
        .all(|(record, _)| record.tag() != Tag::RecoveryRecorded));
    *segments = replay
        .segments
        .iter()
        .map(|segment| {
            assert!(matches!(
                segment.tail,
                remanence_state::log_frame::Tail::Complete
            ));
            let bytes = std::fs::read(library_dir.join(&segment.name)).unwrap();
            assert_eq!(segment.through, bytes.len() as u64);
            (segment.name.clone(), bytes)
        })
        .collect();
    (replay, received)
}

#[test]
fn watermark_seal_journals_exact_terminal_authority_and_host_suffix() {
    for parity_enabled in [false, true] {
        let (mut f, state) = Fixture::new(parity_enabled);
        let library_uuid = state.library_runtime().manifest().library_uuid();
        let library_dir = state
            .library_runtime()
            .manifest()
            .library_root()
            .to_path_buf();
        let tape_dir = state.library_runtime().manifest().tape_root().to_path_buf();
        let sqlite_path = state.paths().sqlite_path.clone();
        let expected_parity = parity_enabled.then(|| remanence_state::library_log::ParityScheme {
            id: "mounted".into(),
            data_blocks_per_stripe: 4,
            parity_blocks_per_stripe: 2,
            stripes_per_neighborhood: 2,
        });
        drop(state);
        f.config.tape_pools[0].capacity_cap_bytes = Some(3 * 1024 * 1024 * 1024);
        f.config.tape_pools[0].watermark_low = 0.000001;
        f.config.tape_pools[0].watermark_high = 0.25;
        let mut actor = f.owner(f.reopen().unwrap());
        actor
            .write_checkpointed(f.request("terminal-success"))
            .unwrap();
        actor.finish().unwrap();
        let records = checkpoint(&f).replay().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].objects.len(), 1);
        assert!(!records[0].sealed_after_write);
        let terminal = &records[1];
        assert!(terminal.objects.is_empty());
        assert!(terminal.sealed_after_write);
        assert_eq!(terminal.committed_object_count, 1);
        assert_eq!(terminal.ordinal, records[0].ordinal + 1);
        assert_eq!(terminal.barrier_bundle.as_ref().map(|b| b.kind), None);
        let finalization = terminal.terminal_finalization.as_ref().unwrap();
        assert_eq!(
            finalization.progress,
            TerminalFinalizationProgress::AfterReplicaC
        );
        assert_eq!(finalization.layout.components[4].ordinal, 3);
        assert_eq!(
            terminal.next_tape_file_number,
            finalization.layout.components[4].tape_file_number + 1
        );
        let physical_eod = f.world.lock().unwrap().tapes["HAND"].records.len() as u64;
        assert_eq!(terminal.eod_partition, 0);
        assert_eq!(terminal.eod_lba, physical_eod);
        let tape = f.index().get_tape(&UUID).unwrap().unwrap();
        assert_eq!(tape.state, "sealed");
        assert_eq!(tape.written_extent_lba, Some(physical_eod));
        if parity_enabled {
            assert!(finalization.terminal_prefix.is_some());
            let (_, crate::ParityConfig::Scheme(scheme)) =
                selected_tape_geometry(&tape, "default").unwrap()
            else {
                panic!()
            };
            assert_eq!(terminal.scheme.as_ref(), Some(&scheme));
            let authority = checkpoint(&f).freeze().unwrap();
            let mut last = None;
            remanence_state::authority::TapeAuthoritySnapshot::visit_file_rows(
                &authority,
                &mut |row| {
                    last = Some(row.kind);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(last, Some(TapeFileKind::TapeIndexReplica));
        }
        // Re-enter the actor's host-only terminal completion twice: idempotent
        // sealing and the StateHandle audit append cursor must remain intact.
        let mut actor = f.owner(f.reopen().unwrap());
        for _ in 0..2 {
            assert!(actor.open_session("default").is_err());
        }
        actor.finish().unwrap();
        let mut prefix_segments = std::collections::BTreeMap::new();
        let (before, prefix) = checked_received_terminal(
            &library_dir,
            &tape_dir,
            &sqlite_path,
            library_uuid,
            expected_parity.as_ref(),
            &mut prefix_segments,
        );
        let state = f.reopen().unwrap();
        let operation = state
            .library_runtime()
            .start_owned_operation(
                remanence_state::library_log::OperationKind::TapeCloseout,
                remanence_state::AuditActor::System,
            )
            .unwrap();
        drop(state);
        let mut segments = std::collections::BTreeMap::new();
        let (after, received) = checked_received_terminal(
            &library_dir,
            &tape_dir,
            &sqlite_path,
            library_uuid,
            expected_parity.as_ref(),
            &mut segments,
        );
        crate::tests::assert_one_native_seal(&f.config.journal.dir.join("tapes"), UUID);
        crate::tests::assert_no_legacy_audit_segments(&f.config.audit.dir);
        // The source Started suffix now proves host-writer continuity after terminal completion.
        assert_eq!(received.len(), prefix.len() + 1);
        assert_eq!(&received[..prefix.len()], prefix.as_slice());
        for (name, bytes) in prefix_segments {
            assert!(segments.get(&name).unwrap().starts_with(&bytes));
        }
        let (record, receipt) = received.last().unwrap();
        let started = record.operation_recorded().unwrap();
        assert_eq!(started.operation, operation);
        assert_eq!(
            started.kind,
            remanence_state::library_log::OperationKind::TapeCloseout
        );
        assert_eq!(started.previous, None);
        assert!(matches!(
            started.event,
            remanence_state::library_log::OperationEvent::Started(_)
        ));
        assert_eq!(record.envelope.actor, remanence_state::AuditActor::System);
        assert_eq!(
            record.envelope.source_layer,
            remanence_state::SourceLayer::Layer5
        );
        assert_eq!(record.envelope.operation_id, Some(operation));
        assert_eq!(record.envelope.session_id, None);
        assert_eq!(receipt.sequence, before.last_sequence + 1);
        assert_eq!(after.last_sequence, receipt.sequence);
    }
}

#[test]
fn terminal_failure_preserves_object_checkpoint_and_structured_intent() {
    let (mut f, state) = Fixture::new(false);
    drop(state);
    f.config.tape_pools[0].capacity_cap_bytes = Some(3 * 1024 * 1024 * 1024);
    f.config.tape_pools[0].watermark_low = 0.000001;
    f.config.tape_pools[0].watermark_high = 0.25;
    let attempts = Arc::new(AtomicUsize::new(0));
    let mut actor = configured_owner(
        &f,
        f.reopen().unwrap(),
        None,
        Some(attempts.clone()),
        false,
        Default::default(),
    );
    let receipt = actor
        .write_checkpointed(f.request("terminal-failure"))
        .unwrap();
    assert!(
        !receipt.object.object_id.is_empty(),
        "object receipt precedes terminal work"
    );
    let _ = actor.finish();
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    let index = f.index();
    let journal = checkpoint(&f);
    assert_eq!(journal.replay().unwrap().len(), 1);
    let recovery = journal
        .acquire_exclusive_for_terminal_recovery()
        .and_then(|mut l| l.replay_for_terminal_recovery())
        .unwrap();
    assert_eq!(recovery.records.len(), 1);
    assert_eq!(recovery.records[0].objects.len(), 1);
    let intent = recovery.finalization_intent.unwrap();
    assert_eq!(
        intent.progress,
        TerminalFinalizationProgress::BeforeReplicaA
    );
    assert!(intent.recovery_required);
    assert_eq!(
        index.get_tape(&UUID).unwrap().unwrap().state,
        "recovery_required"
    );
    let fences = index
        .tape_io_admission_conflicts(&UUID, Some("HAND"))
        .unwrap();
    assert_eq!(fences.len(), 1);
    assert_eq!(fences[0].reason, "transfer_error");
    assert!(index
        .get_native_object_by_unique_caller_object_id("terminal-failure")
        .unwrap()
        .is_some());
    let expected = index.list_active_tape_io_fences().unwrap();
    drop(index);
    drop(journal);
    drop(actor);
    let state = f.reopen().unwrap();
    let paths = state.paths().clone();
    let library_uuid = state.library_runtime().manifest().library_uuid();
    drop(state);
    crate::tests::assert_fences_survive_empty_rebuild(
        &paths,
        f.config.clone(),
        library_uuid,
        &expected,
    );
}

#[test]
fn fresh_parity_requires_exact_bot_position_before_bootstrap_write() {
    let (f, state) = Fixture::new(true);
    let mut actor = configured_owner(&f, state, None, None, true, Default::default());
    let before = command_count(&f);
    let records_before = f.world.lock().unwrap().tapes["HAND"].records.clone();
    let error = actor
        .write_checkpointed(f.request("bot-proof"))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("expected TapePosition { lba: 0, partition: 0,")
            && error.to_string().contains("99"),
        "{error}"
    );
    let _ = actor.finish();
    no_modifications(&f, before);
    assert_eq!(
        f.world.lock().unwrap().tapes["HAND"].records,
        records_before,
        "neither a block nor a filemark was emitted"
    );
    assert_eq!(
        f.world.lock().unwrap().tapes["HAND"].written_bytes,
        u64::from(BLOCK)
    );
    assert_eq!(
        locate_count(&f, before),
        3,
        "two BOT identity probes and one append-position restoration"
    );
    assert!(checkpoint(&f).replay().unwrap().is_empty());
    let committed = parity(&f).load_committed().unwrap();
    assert!(committed.entries.is_empty());
    assert!(committed.orphaned_bundles.is_empty());
    let tape = f.index().get_tape(&UUID).unwrap().unwrap();
    assert_eq!(tape.last_committed_tape_file, None);
    assert_eq!(tape.written_extent_lba, None);
}

/// Zero protection watermark still belongs to a parity writer.
#[test]
fn encrypted_first_epoch_journals_parity_state_and_replays() {
    for (stripe, size) in [(128, 32 * 1024), (2, 768 * 1024)] {
        let (f, state) = Fixture::with_parity(scheme(stripe));
        let mut actor = f.owner(state);
        let mut input = f.request("encrypted-first");
        std::fs::write(f.root.path().join("encrypted-first"), vec![0x5a; size]).unwrap();
        input.representation = PoolWriteRepresentation::Encrypted {
            recipients: vec![recipient(0x71, 0), recipient(0x72, 1)],
        };
        let result = actor.write_checkpointed(input).unwrap();
        actor.close_session().unwrap();
        // A checkpoint leaves a partial epoch open. Finish closes it separately.
        let records = checkpoint(&f).replay().unwrap();
        assert_eq!(records.len(), 1);
        let bundle = &records[0].object_tape_file_bundles[0];
        if stripe == 128 {
            assert_eq!(bundle.highest_protected_ordinal, 0);
        } else {
            assert!(bundle.highest_protected_ordinal > 0);
        }
        assert!(records[0].objects[0]
            .instance
            .first_parity_data_ordinal
            .is_some());
        assert!(records[0].scheme.is_some());
        assert!(!records[0].object_tape_file_bundles.is_empty());
        let mut index = f.index();
        let id = uuid::Uuid::from_bytes(result.object.object_id).to_string();
        let expected = index.get_native_object(&id).unwrap().unwrap();
        index
            .project_tape_log(
                &remanence_state::authority::TapeAuthorityView::freeze(&checkpoint(&f)).unwrap(),
            )
            .unwrap();
        assert_eq!(index.get_native_object(&id).unwrap().unwrap(), expected);
        actor.finish().unwrap();
    }
}

#[test]
fn bootstrap_open_commits_bot_before_objects_in_both_parity_modes() {
    for parity_enabled in [false, true] {
        let (f, state) = if parity_enabled {
            Fixture::with_parity(scheme(8))
        } else {
            Fixture::new(false)
        };
        let mut actor = f.owner(state);
        assert!(
            !remanence_state::TapeAuthority::exists(f.config.journal.dir.join("tapes"), UUID)
                .unwrap()
        );
        actor.open_session("default").unwrap();
        assert!(
            remanence_state::TapeAuthority::exists(f.config.journal.dir.join("tapes"), UUID)
                .unwrap()
        );
        let tape = f.index().get_tape(&UUID).unwrap().unwrap();
        assert_eq!(tape.total_committed_ordinals, 0);
        assert_eq!(tape.highest_protected_ordinal, 0);
        assert_eq!(tape.last_committed_tape_file, Some(0));
        let commands = f.commands.lock().unwrap();
        let modifying: Vec<_> = commands
            .iter()
            .filter(|c| matches!(c[0], 0x0a | 0x10))
            .collect();
        assert_eq!(
            modifying.len(),
            3,
            "BOT block, filemark, synchronous barrier"
        );
        assert_eq!(modifying[0][0], 0x0a);
        assert_eq!(modifying[1][0], 0x10);
        assert_eq!(&modifying[2][..5], &[0x10, 0, 0, 0, 0]);
        drop(commands);
        actor.finish().unwrap();
        let summary = checkpoint(&f).authority_summary().unwrap();
        assert_eq!(
            summary.cursor,
            Some(remanence_parity::CommitCursor {
                partition: 0,
                lba: 2
            })
        );
        assert_eq!(summary.checkpoint_ordinal, 0);
        assert_eq!(summary.object_count, 0);

        assert_eq!(f.index().list_tape_files(&UUID).unwrap().len(), 1);
        let before = command_count(&f);
        let mut restarted = f.owner(f.reopen().unwrap());
        restarted.open_session("default").unwrap();
        no_modifications(&f, before);
        restarted
            .write_checkpointed(f.request("after-bootstrap"))
            .unwrap();
        restarted.finish().unwrap();
        assert_eq!(
            checkpoint(&f)
                .replay()
                .unwrap()
                .iter()
                .map(|r| r.objects.len())
                .sum::<usize>(),
            1
        );
    }
}

#[test]
fn checkpointed_parity_tape_is_admitted_for_daemon_resume() {
    let (f, state) = Fixture::with_parity(scheme(8));
    let mut actor = f.owner(state);
    let fresh = command_count(&f);
    actor.write_checkpointed(f.request("resume-first")).unwrap();
    assert_eq!(
        locate_count(&f, fresh),
        3,
        "two BOT identity probes and one append-position restoration"
    );
    let last_read = {
        let commands = f.commands.lock().unwrap();
        fresh
            + commands[fresh..]
                .iter()
                .rposition(|c| c[0] == 0x08)
                .expect("physical suffix was read")
            + 1
    };
    assert_eq!(
        locate_count(&f, last_read),
        1,
        "fresh append positions once after the read-only proof"
    );
    actor.close_session().unwrap();
    let before = command_count(&f);
    let index = f.index();
    let checkpoint_dir = f.config.journal.dir.join("tapes");
    let cfg = &f.config.tape_pools[0];
    assert_eq!(
        select_tape_in_pool_for_write_session(&index, cfg, 7, &HashSet::new(), &checkpoint_dir)
            .unwrap()
            .tape_uuid,
        UUID
    );
    assert!(
        matches!(admit_pinned_tape_for_write_session(&index, UUID, "default", cfg, &checkpoint_dir).unwrap(), PinnedWriteDisposition::Writable(selected) if selected.tape_uuid == UUID)
    );
    let path = checkpoint_dir.join(format!("{}.remtape", uuid::Uuid::from_bytes(UUID).simple()));
    let saved = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(select_tape_in_pool_for_write_session(
        &index,
        cfg,
        7,
        &HashSet::new(),
        &checkpoint_dir
    )
    .is_err());
    assert!(
        admit_pinned_tape_for_write_session(&index, UUID, "default", cfg, &checkpoint_dir).is_err()
    );
    no_modifications(&f, before);
    std::fs::write(&path, saved).unwrap();
    actor
        .write_checkpointed(f.request("resume-second"))
        .unwrap();
    assert!(command_count(&f) > before);
    actor.finish().unwrap();
    assert_eq!(
        checkpoint(&f)
            .replay()
            .unwrap()
            .iter()
            .map(|r| r.objects.len())
            .sum::<usize>(),
        2
    );
}

/// Fail the actual closing-frame sync after each physical barrier. No epoch
/// action injection is involved; the normal actor publication/fence paths run.
#[test]
fn closeout_prefix_and_component_publication_failures_poison_release_and_fence() {
    use remanence_chaos::file_model::{FileEvent, MemoryDirectory};
    use remanence_library::durable_file::test_support::register;
    use remanence_state::tape_log::{codec::Decoder, store::Header, Record};
    for target in ["closeout", "prefix", "component"] {
        let (mut f, state) = Fixture::with_parity(scheme(128));
        drop(state);
        if target != "closeout" {
            f.config.tape_pools[0].capacity_cap_bytes = Some(3 * 1024 * 1024 * 1024);
            f.config.tape_pools[0].watermark_low = 0.000001;
            f.config.tape_pools[0].watermark_high = 0.25;
        }
        let files = MemoryDirectory::default();
        let registration = register(f.config.journal.dir.join("tapes"), Arc::new(files.clone()));
        let (mut actor, memory) = configured_owner_and_memory(
            &f,
            f.reopen().unwrap(),
            None,
            None,
            false,
            Default::default(),
        );
        let failed_at = Arc::new(AtomicUsize::new(usize::MAX));
        let observed = failed_at.clone();
        let commands = f.commands.clone();
        let backend = files.clone();
        files.observe(Some(Arc::new(move |event| {
            if let FileEvent::BeforeSync(path) = event {
                if observed.load(Ordering::SeqCst) != usize::MAX
                    || path.extension().is_none_or(|e| e != "remtape")
                {
                    return;
                }
                let snapshot = backend.snapshot();
                let Some((_, inode)) = snapshot.files().find(|(p, _)| *p == path) else {
                    return;
                };
                let mut reader = std::io::Cursor::new(&inode.written);
                if Header::decode(&mut reader, UUID).is_err() {
                    return;
                }
                let offset = reader.position();
                let mut decoder = Decoder::at(reader, 1, offset);
                let mut last = None;
                while let Ok(Some(frame)) = decoder.next_frame() {
                    last = Some(frame.record);
                }
                let selected = match last {
                    Some(Record::ClosedOut(_)) => target == "closeout",
                    Some(Record::TerminalPrefix { .. }) => target == "prefix",
                    Some(Record::ComponentWritten { .. }) => target == "component",
                    _ => false,
                };
                if selected {
                    observed.store(commands.lock().unwrap().len(), Ordering::SeqCst);
                    backend.fail_next_sync(&path).unwrap();
                }
            }
        })));
        if target == "closeout" {
            actor
                .write_checkpointed(f.request("retained-object"))
                .unwrap();
            assert!(memory.granted() > 0, "session accumulator is reserved");
            let _ = actor.finish();
        } else {
            actor
                .write_checkpointed(f.request("terminal-object"))
                .unwrap();
            let _ = actor.close_session();
            let before_retry = command_count(&f);
            assert!(actor.append(f.request("poisoned-retry")).is_err());
            no_modifications(&f, before_retry);
            let _ = actor.finish();
        }
        let failed = failed_at.load(Ordering::SeqCst);
        assert_ne!(failed, usize::MAX, "{target} reached its closing fsync");
        no_modifications(&f, failed);
        assert_eq!(memory.granted(), 0, "{target} released session memory");
        assert!(
            f.index()
                .tape_io_is_fenced(Some(&UUID), None, None)
                .unwrap(),
            "{target} persisted SQLite fence"
        );
        assert!(
            checkpoint(&f)
                .acquire_exclusive_for_terminal_recovery()
                .is_err(),
            "ambiguous authority refuses further publication"
        );
        files.observe(None);
        drop(registration);
    }
}

/// Kill the actual owner process at either side of the BOT durability barrier.
/// Only the injected virtual transport is used; save its BOT for restart proof.
struct BootstrapCrashTransport {
    inner: ModelTransport,
    world: SharedVirtualWorld,
    manifest: PathBuf,
    after_barrier: bool,
}
impl SgTransport for BootstrapCrashTransport {
    fn execute_in(
        &mut self,
        cdb: &[u8],
        bytes: &mut [u8],
    ) -> std::result::Result<TransferOutcome, ScsiError> {
        self.inner.execute_in(cdb, bytes)
    }
    fn execute_out(
        &mut self,
        cdb: &[u8],
        bytes: &[u8],
    ) -> std::result::Result<TransferOutcome, ScsiError> {
        self.inner.execute_out(cdb, bytes)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> std::result::Result<(), ScsiError> {
        if matches!(cdb[0], 0x1e | 0x16 | 0x17) {
            return Ok(());
        }
        if cdb.starts_with(&[0x10, 0, 0, 0, 0]) {
            if self.after_barrier {
                self.inner.execute_none(cdb)?;
            }
            let world = self.world.lock().unwrap();
            let records = &world.tapes["HAND"].records;
            let [Record::Block(bot), Record::Filemark] = records.as_slice() else {
                panic!("crash cut must contain exactly BOT and its filemark")
            };
            std::fs::write(self.manifest.with_extension("bot"), bot).unwrap();
            std::process::exit(86);
        }
        self.inner.execute_none(cdb)
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}

#[test]
#[ignore = "subprocess helper for bootstrap_barrier_crashes_recover_without_publishing_initialized"]
fn bootstrap_barrier_crash_child() {
    let manifest = PathBuf::from(std::env::var_os("REM_B6A_BOOTSTRAP_MANIFEST").unwrap());
    let parity = std::env::var("REM_B6A_PARITY").unwrap() == "true";
    let (f, state) = Fixture::new(parity);
    std::fs::write(&manifest, serde_json::to_vec(&f.config).unwrap()).unwrap();
    let mut actor = MountedDrive::with_transport(
        state,
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(BootstrapCrashTransport {
            inner: ModelTransport::new(f.world.clone(), DeviceRole::Drive { bay: BAY }),
            world: f.world.clone(),
            manifest,
            after_barrier: std::env::var("REM_B6A_AFTER_BARRIER").unwrap() == "true",
        }),
        f.root.path(),
        Some(UUID),
    )
    .unwrap();
    actor.open_session("default").unwrap();
    panic!("bootstrap crash cut was not reached");
}

#[test]
fn bootstrap_barrier_crashes_recover_without_publishing_initialized() {
    for parity in [false, true] {
        for after_barrier in [false, true] {
            let (mut f, state) = Fixture::new(parity);
            drop(state);
            let manifest = f.root.path().join("bootstrap-crash.json");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "engine::drive_adapter::tests::pool_sessions::bootstrap_barrier_crash_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("REM_B6A_BOOTSTRAP_MANIFEST", &manifest)
                .env("REM_B6A_PARITY", parity.to_string())
                .env("REM_B6A_AFTER_BARRIER", after_barrier.to_string())
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(86),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let config: remanence_state::RemConfig =
                serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
            let bot = std::fs::read(manifest.with_extension("bot")).unwrap();
            assert!(!remanence_state::TapeAuthority::exists(
                config.journal.dir.join("tapes"),
                UUID
            )
            .unwrap());
            f.world
                .lock()
                .unwrap()
                .tapes
                .get_mut("HAND")
                .unwrap()
                .records = vec![Record::Block(bot), Record::Filemark];
            let mut state = StateHandle::open_with_config(
                remanence_state::StatePaths::from_config(
                    config.daemon.state_dir.join("config.toml"),
                    &config,
                ),
                config.clone(),
            )
            .unwrap();
            // A precommit session is process-local; neither Bootstrap nor its
            // completed barrier invents a durable session or restart fence.
            let mount = OperatorMount::with_transport(
                Path::new(DEVICE),
                &StaticAllowlist::new([SERIAL]),
                Box::new(Transport {
                    inner: ModelTransport::new(f.world.clone(), DeviceRole::Drive { bay: BAY }),
                    commands: f.commands.clone(),
                    fault: f.fault.clone(),
                    evidence: None,
                    last_opcode: None,
                    bootstrap_step: 0,
                    empty_prefix_recovery: None,
                }),
                &mut state,
                f.root.path(),
            )
            .unwrap();
            mount.finish().unwrap();
            let fences = state.catalog().list_active_tape_io_fences().unwrap();
            assert!(fences.is_empty());
            assert!(state.catalog().non_terminal_sessions().unwrap().is_empty());
            assert!(!remanence_state::TapeAuthority::exists(
                config.journal.dir.join("tapes"),
                UUID
            )
            .unwrap());
            no_modifications(&f, 0);
            f.config = config.clone();
            let mut owner = f.owner(state);
            owner.open_session("default").unwrap();
            owner.append(f.request("after-bootstrap-crash")).unwrap();
            owner.close_session().unwrap();
            owner.finish().unwrap();
            assert_fresh_native_prefix(&config);
            std::fs::remove_dir_all(&config.daemon.state_dir).unwrap();
        }
    }
}
/// Read the complete received library history after all mounted owners have joined.
/// The manifest paths and positive provisioning/native checks prevent an empty-root proof.
fn checked_received_pool(
    library_dir: &Path,
    tape_dir: &Path,
    sqlite_path: &Path,
    library_uuid: [u8; 16],
    segments: &mut std::collections::BTreeMap<String, Vec<u8>>,
) -> (
    remanence_state::library_log::store::Replay,
    Vec<(
        remanence_state::library_log::Record,
        remanence_state::library_log::store::Receipt,
    )>,
) {
    use remanence_state::library_log::{native_view::NativeTapeView, store, Tag};
    let entries = TapeAuthority::list_entries(tape_dir).unwrap();
    assert_eq!(
        entries,
        vec![tape_dir.join("73737373737373737373737373737373.remtape")]
    );
    let mut native = std::fs::File::open(&entries[0]).unwrap();
    remanence_state::tape_log::store::Header::decode(&mut native, UUID).unwrap();
    let view = NativeTapeView::probe(tape_dir, sqlite_path).unwrap();
    let mut received = Vec::new();
    let replay = store::replay_observed_with_received(
        library_dir,
        library_uuid,
        &view,
        &mut |_| Ok(()),
        &mut |record, receipt| {
            received.push((record.clone(), receipt.clone()));
            Ok(())
        },
    )
    .unwrap();
    assert!(replay.refusal.is_none(), "{:?}", replay.refusal);
    assert!(replay.fold.pending.is_empty());
    assert!(!replay.segments.is_empty());
    assert!(received.iter().any(|(record, _)| {
        record.reprovision().is_some_and(|provision| {
            provision.tape.uuid == UUID
                && provision.label.as_ref().map(|label| label.as_str()) == Some("HAND")
                && provision.medium.record_size == 262144
                && provision.parity_scheme.is_none()
        })
    }));
    assert!(received
        .iter()
        .all(|(record, _)| record.tag() != Tag::RecoveryRecorded));
    assert!(segments.is_empty());
    *segments = replay
        .segments
        .iter()
        .map(|segment| {
            assert!(matches!(
                segment.tail,
                remanence_state::log_frame::Tail::Complete
            ));
            let bytes = std::fs::read(library_dir.join(&segment.name)).unwrap();
            assert_eq!(segment.through, bytes.len() as u64);
            (segment.name.clone(), bytes)
        })
        .collect();
    (replay, received)
}

/// Item 5 equivalence: real mounted writes create the facts; deleting SQLite
/// preserves native session/seal decisions and the physical append refusal.
#[test]
fn b4b2b_tape_owned_decisions_survive_empty_catalog_rebuild() {
    use remanence_state::tape_log::Record as Native;

    fn records(f: &Fixture) -> Vec<Native> {
        let path = TapeAuthority::list_entries(f.config.journal.dir.join("tapes"))
            .unwrap()
            .pop()
            .unwrap();
        let mut file = std::fs::File::open(path).unwrap();
        remanence_state::tape_log::store::Header::decode(&mut file, UUID).unwrap();
        let offset = std::io::Seek::stream_position(&mut file).unwrap();
        let mut decoder = remanence_state::tape_log::codec::Decoder::at(file, 1, offset);
        let mut records = Vec::new();
        while let Some(frame) = decoder.next_frame().unwrap() {
            records.push(frame.record);
        }
        records
    }
    fn decisions(f: &Fixture, phase: &str) -> (String, Vec<(Uuid, String)>, bool, bool, u64) {
        let index = f.index();
        let snapshot = TapeAuthority::open(f.config.journal.dir.join("tapes"), UUID, index.path())
            .unwrap()
            .freeze()
            .unwrap();
        let mut sessions: Vec<_> = records(f)
            .into_iter()
            .filter_map(|record| match record {
                Native::SessionOpened(open) => {
                    let id = Uuid::from_bytes(open.session_id);
                    Some((
                        id,
                        index.session_state(id).unwrap().unwrap_or_else(|| {
                            panic!("{phase}: native session {id} has no projection")
                        }),
                    ))
                }
                _ => None,
            })
            .collect();
        sessions.sort();
        let summary = snapshot.tape_summary();
        (
            index.get_tape(&UUID).unwrap().unwrap().state,
            sessions,
            summary.sealed,
            summary.open_session.is_some(),
            summary
                .last_session_end
                .as_ref()
                .map_or(0, |end| end.possible_tail_blocks),
        )
    }
    fn admission(f: &Fixture) -> bool {
        let mut owner = f.owner(f.reopen().unwrap());
        let admitted = owner.open_session("default").is_ok();
        if admitted {
            owner.close_session().unwrap();
        }
        owner.finish().unwrap();
        admitted
    }
    for case in ["closed", "sealed", "retired", "crashed_tail"] {
        let (mut f, mut state) = Fixture::initialized(false);
        // Persist the existing non-tape facts through their production facade.
        state.record_rule_tape_pool_assignment(UUID).unwrap();
        state
            .set_tape_generation(
                UUID,
                remanence_state::MediaObservation {
                    generation: crate::LtoGen::Lto9,
                    source: remanence_state::GenerationSource::Operator,
                },
            )
            .unwrap();
        let library_uuid = state.library_runtime().manifest().library_uuid();
        let library_dir = state
            .library_runtime()
            .manifest()
            .library_root()
            .to_path_buf();
        let tape_dir = state.library_runtime().manifest().tape_root().to_path_buf();
        let sqlite_path = state.paths().sqlite_path.clone();
        drop(state);
        if case == "sealed" {
            f.config.tape_pools[0].capacity_cap_bytes = Some(3 * 1024 * 1024 * 1024);
            f.config.tape_pools[0].watermark_low = 0.000001;
            f.config.tape_pools[0].watermark_high = 0.25;
        }
        let mut owner = f.owner(f.reopen().unwrap());
        owner.write_checkpointed(f.request("retained")).unwrap();
        owner.finish().unwrap();
        if case == "retired" {
            f.reopen()
                .unwrap()
                .retire_tape(remanence_state::RetireTapeInput {
                    tape_uuid: UUID,
                    reason: "equivalence retirement".into(),
                })
                .unwrap();
        }
        if case == "crashed_tail" {
            // Save the complete host state at C, write a real later Object on
            // the model tape, then restore only the host cut and leave media.
            let log = TapeAuthority::list_entries(f.config.journal.dir.join("tapes"))
                .unwrap()
                .pop()
                .unwrap();
            let prefix = std::fs::read(&log).unwrap();
            let saved = f.root.path().join("before-later-object.sqlite");
            rusqlite::Connection::open(&f.config.index.sqlite_path)
                .unwrap()
                .execute("vacuum into ?1", [saved.to_str().unwrap()])
                .unwrap();
            let mut owner = f.owner(f.reopen().unwrap());
            owner.write_checkpointed(f.request("later-object")).unwrap();
            owner.finish().unwrap();
            std::fs::write(&log, prefix).unwrap();
            for suffix in ["", "-wal", "-shm"] {
                let path =
                    PathBuf::from(format!("{}{suffix}", f.config.index.sqlite_path.display()));
                if path.exists() {
                    std::fs::remove_file(path).unwrap();
                }
            }
            std::fs::rename(saved, &f.config.index.sqlite_path).unwrap();
            let authority = TapeAuthority::open(
                f.config.journal.dir.join("tapes"),
                UUID,
                &f.config.index.sqlite_path,
            )
            .unwrap();
            let mut lease = authority.acquire_exclusive().unwrap();
            lease
                .open_session(
                    [0xda; 16],
                    "2026-11-05T00:00:00Z".into(),
                    remanence_state::tape_log::SessionDrive {
                        serial: "DRV-TEST".into(),
                        vendor: None,
                        product: None,
                        endpoint: remanence_state::library_log::DriveKey::Standalone(
                            remanence_state::library_log::Standalone {
                                drive_serial: "DRV-TEST".into(),
                            },
                        ),
                        drive_uuid: None,
                    },
                )
                .unwrap();
            f.index()
                .project_tape_log(&lease.freeze().unwrap())
                .unwrap();
        }
        let admitted = admission(&f);
        assert_eq!(admitted, case == "closed", "{case}");
        let before = decisions(&f, &format!("{case} before rebuild"));
        assert_eq!(before.2, case == "sealed");
        if case == "crashed_tail" {
            assert!(before.3);
        }
        let native_before = std::fs::read(
            TapeAuthority::list_entries(f.config.journal.dir.join("tapes"))
                .unwrap()
                .pop()
                .unwrap(),
        )
        .unwrap();
        let mut library_before = std::collections::BTreeMap::new();
        let (before_replay, received_before) = checked_received_pool(
            &library_dir,
            &tape_dir,
            &sqlite_path,
            library_uuid,
            &mut library_before,
        );
        crate::tests::assert_no_legacy_audit_segments(&f.config.audit.dir);
        for suffix in ["", "-wal", "-shm"] {
            let path = PathBuf::from(format!("{}{suffix}", f.config.index.sqlite_path.display()));
            if path.exists() {
                std::fs::remove_file(path).unwrap();
            }
        }
        let mut rebuilt = f.reopen().unwrap();
        rebuilt.rebuild_projection_from_tape_logs().unwrap();
        drop(rebuilt);
        assert_eq!(
            decisions(&f, &format!("{case} after rebuild")),
            before,
            "{case}"
        );
        assert_eq!(
            std::fs::read(
                TapeAuthority::list_entries(f.config.journal.dir.join("tapes"))
                    .unwrap()
                    .pop()
                    .unwrap()
            )
            .unwrap(),
            native_before
        );
        crate::tests::assert_no_legacy_audit_segments(&f.config.audit.dir);
        let mut library_after = std::collections::BTreeMap::new();
        let (after_replay, received_after) = checked_received_pool(
            &library_dir,
            &tape_dir,
            &sqlite_path,
            library_uuid,
            &mut library_after,
        );
        assert_eq!(
            received_after.len(),
            received_before.len(),
            "{case}: received delta must be zero"
        );
        assert_eq!(
            received_after, received_before,
            "{case}: complete records and receipts"
        );
        assert_eq!(
            library_after, library_before,
            "{case}: library names and bytes"
        );
        assert_eq!(
            after_replay.last_sequence, before_replay.last_sequence,
            "{case}"
        );
        assert_eq!(
            after_replay.terminal_hash, before_replay.terminal_hash,
            "{case}"
        );
        assert_eq!(admission(&f), admitted, "{case}");
        let seals = records(&f)
            .iter()
            .filter(|record| matches!(record, Native::Sealed { .. }))
            .count();
        assert_eq!(seals, usize::from(case == "sealed"));
    }
}

/// Fresh admission refuses data in place of the Bootstrap delimiter in both
/// parity modes, before the precommit gate and before any media modification.
#[test]
fn typed_fresh_session_refuses_before_parity_or_plain_bootstrap() {
    for parity in [false, true] {
        let (f, state) = Fixture::new(parity);
        f.world
            .lock()
            .unwrap()
            .tapes
            .get_mut("HAND")
            .unwrap()
            .records[1] = Record::Block(vec![0x55; BLOCK as usize]);
        let mut owner = f.owner(state);
        let before = command_count(&f);
        let error = owner.open_session("default").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("data where bootstrap filemark was expected"),
            "{error:?}"
        );
        no_modifications(&f, before);
        owner.finish().unwrap();
        let reopened = f.reopen().unwrap();
        assert!(!reopened.library_runtime().motion_fenced());
        drop(reopened);
    }
}

/// Compare the first native records with the unchanged tape-log golden corpus.
fn assert_fresh_native_prefix(config: &remanence_state::RemConfig) {
    let path = config
        .journal
        .dir
        .join("tapes")
        .join(format!("{}.remtape", Uuid::from_bytes(UUID).simple()));
    let mut file = std::fs::File::open(path).unwrap();
    remanence_state::tape_log::store::Header::decode(&mut file, UUID).unwrap();
    let offset = std::io::Seek::stream_position(&mut file).unwrap();
    let mut decoder = remanence_state::tape_log::codec::Decoder::at(file, 1, offset);
    for (sequence, tag) in [
        (1, remanence_state::tape_log::Tag::Initialized),
        (2, remanence_state::tape_log::Tag::SessionOpened),
    ] {
        let frame = decoder.next_frame().unwrap().unwrap();
        assert_eq!(frame.sequence, sequence);
        assert_eq!(frame.record.tag(), tag);
    }
    let golden = include_str!("../../../../../../fixtures/tape-log/FRAMES.tsv");
    for line in golden.lines().filter(|line| !line.starts_with('#')) {
        let fields: Vec<_> = line.split('\t').collect();
        if fields.get(1) == Some(&"1") {
            assert_eq!(fields[2], "Initialized");
        }
        if fields.get(1) == Some(&"2") {
            assert_eq!(fields[2], "SessionOpened");
        }
    }
}

/// Construct fixed canonical bytes with exactly the requested REM object geometry.
fn pw1_canonical_object(f: &Fixture, id: u8, blocks: usize) -> (PathBuf, Uuid, String, Vec<u8>) {
    let object_uuid = Uuid::from_bytes([id; 16]);
    let caller = format!("pw1-canonical-{id}");
    let path = f.root.path().join(format!("{caller}.rem-object"));
    let mut options = remanence_format::RemTarObjectOptions::new(
        object_uuid.to_string(),
        &caller,
        "2026-08-11T09:30:00Z",
        Uuid::from_bytes([id.wrapping_add(1); 16]).to_string(),
    );
    options.chunk_size = BLOCK as usize;
    let payload = vec![id; (blocks - 3) * BLOCK as usize];
    let file_id = Uuid::from_bytes([id.wrapping_add(2); 16]).to_string();
    let files = [remanence_format::RemTarFile {
        path: "pw1/payload.bin",
        file_id: &file_id,
        data: &payload,
        mtime: None,
        executable: Some(false),
    }];
    let mut sink = remanence_library::FileBlockSink::create(&path, BLOCK as usize).unwrap();
    let layout = remanence_format::write_rem_tar_object(&mut sink, &options, &files).unwrap();
    sink.sync_all().unwrap();
    assert_eq!(layout.projected_size_blocks, blocks as u64);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), blocks * BLOCK as usize);
    (path, object_uuid, caller, bytes)
}

/// Compare each durable locator with the catalog and the actual filemark-delimited media bytes.
fn pw1_assert_receipt(f: &Fixture, receipt: &pb::ObjectRecord, bytes: &[u8]) {
    let copy = &receipt.copies[0];
    let start = copy.global_start_block.unwrap();
    let end = copy.global_end_block.unwrap();
    assert_eq!(end - start, (bytes.len() / BLOCK as usize) as u64);
    let instances = f
        .index()
        .find_native_object_instances(&Uuid::from_slice(&receipt.object_id).unwrap().to_string())
        .unwrap();
    assert_eq!(instances.len(), 1);
    assert_eq!(instances[0].tape_file_number, copy.tape_file_number);
    assert_eq!(instances[0].global_start_block, Some(start));
    assert_eq!(instances[0].global_end_block, Some(end));
    let world = f.world.lock().unwrap();
    let records = &world.tapes["HAND"].records;
    let file_number = records[..start as usize]
        .iter()
        .filter(|record| matches!(record, Record::Filemark))
        .count() as u64;
    assert_eq!(file_number, copy.tape_file_number);
    for (record, expected) in records[start as usize..end as usize]
        .iter()
        .zip(bytes.chunks_exact(BLOCK as usize))
    {
        match record {
            Record::Block(actual) => assert_eq!(actual, expected),
            Record::ZeroBlock(len) => {
                assert_eq!(*len, BLOCK);
                assert!(expected.iter().all(|byte| *byte == 0));
            }
            Record::Filemark => panic!("filemark inside canonical object"),
        }
    }
    assert!(matches!(records[end as usize], Record::Filemark));
}

/// T1/T2: freeze every command and tape byte through checkpoint and odd-epoch closeout.
#[test]
fn pw1_canonical_parity_golden_and_command_counts() {
    use remanence_state::tape_log::Record as Native;
    use sha2::{Digest, Sha256};
    let (f, state) = Fixture::with_parity(scheme(2));
    let a = pw1_canonical_object(&f, 0xd1, 5);
    let b = pw1_canonical_object(&f, 0xd4, 34);
    let mut owner = f.owner(state);
    owner.open_session("default").unwrap();
    let command_start = command_count(&f);
    let record_start = f.world.lock().unwrap().tapes["HAND"].records.len();
    let native_start = native_records(&f.config).len();
    let mut counts = Vec::new();
    for (path, uuid, caller, bytes) in [&a, &b] {
        let before = command_count(&f);
        let appended = pw1_append_canonical(&owner, path, *uuid, caller).unwrap();
        {
            let commands = f.commands.lock().unwrap();
            let interval = &commands[before..];
            counts.push((
                interval.iter().filter(|c| c[0] == 0x34).count(),
                interval
                    .iter()
                    .filter(|c| matches!(c[0], 0x2b | 0x92))
                    .count(),
            ));
        }
        owner.checkpoint().unwrap();
        let receipt = appended.durable_receipt.lock().unwrap().clone().unwrap();
        pw1_assert_receipt(&f, &receipt, bytes);
    }
    let before_finish = native_records(&f.config);
    let committed = before_finish
        .iter()
        .rev()
        .find_map(|r| match r {
            Native::Committed(c) => Some(c),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        committed.total - committed.protected,
        1,
        "odd A plus even B requires closeout"
    );
    assert!(!before_finish[native_start..]
        .iter()
        .any(|r| matches!(r, Native::ClosedOut(_))));
    owner.finish().unwrap();
    let natives = native_records(&f.config);
    let closeouts: Vec<_> = natives[native_start..]
        .iter()
        .filter_map(|r| match r {
            Native::ClosedOut(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(closeouts.len(), 1);
    assert_eq!(closeouts[0].to_t - closeouts[0].from_w, 1);
    let mut hash = Sha256::new();
    let commands = f.commands.lock().unwrap();
    for cdb in &commands[command_start..] {
        hash.update(b"C");
        hash.update((cdb.len() as u64).to_le_bytes());
        hash.update(cdb);
    }
    let world = f.world.lock().unwrap();
    let records = &world.tapes["HAND"].records[record_start..];
    for (index, record) in records.iter().enumerate() {
        match record {
            Record::Block(bytes) => {
                hash.update(b"B");
                hash.update((bytes.len() as u64).to_le_bytes());
                hash.update(bytes);
                println!(
                    "PW1 record {index}: block {} sha256={}",
                    bytes.len(),
                    crate::bytes_to_hex(&Sha256::digest(bytes))
                );
            }
            Record::ZeroBlock(len) => {
                hash.update(b"Z");
                hash.update(u64::from(*len).to_le_bytes());
                println!("PW1 record {index}: zero {len}");
            }
            Record::Filemark => {
                hash.update(b"F");
                println!("PW1 record {index}: filemark");
            }
        }
    }
    for native in &natives[native_start..] {
        if let Native::Committed(c) = native {
            hash.update(b"N");
            hash.update(c.check.0.to_le_bytes());
            hash.update([match c.provenance {
                remanence_parity::CheckProvenance::Empty => 0,
                remanence_parity::CheckProvenance::OriginalWrite => 1,
            }]);
            println!(
                "PW1 committed check={} provenance={:?}",
                c.check.0, c.provenance
            );
        }
    }
    let digest = crate::bytes_to_hex(&hash.finalize());
    println!(
        "PW1 T1 digest={digest} objects=5,34 commands={} records={}",
        commands.len() - command_start,
        records.len()
    );
    println!("PW1 T2 counts={counts:?}");
    // Filled from the first G1 invocation, then held unchanged through G2.
    const GOLDEN: &str = "2751ee9a2925abf716aaaba19ec924120f3436bfedba8964d1420986c0539026";
    assert_eq!(
        (counts, digest.as_str()),
        (vec![(1, 0), (1, 0)], GOLDEN),
        "T2 command counts and T1 full-interval digest"
    );
    remove_canonical_block_fault(a.1);
    remove_canonical_block_fault(b.1);
}

/// T5: both producer and device failures keep their cause and allow a fresh owner retry.
#[test]
fn pw1_canonical_failures_keep_fence_and_recovery_outcomes() {
    for (id, producer_fault) in [(0xe1, true), (0xe4, false)] {
        let (f, state) = Fixture::with_parity(scheme(2));
        let (path, uuid, caller, bytes) = pw1_canonical_object(&f, id, 24);
        let mut owner = f.owner(state);
        owner.open_session("default").unwrap();
        let error = {
            let _fault = if producer_fault {
                Some(Fr1CanonicalReadFault::new(uuid))
            } else {
                *f.fault.lock().unwrap() = Some(0x0a);
                None
            };
            pw1_append_canonical(&owner, &path, uuid, &caller).unwrap_err()
        };
        let cause = error
            .pool_write_error
            .as_deref()
            .expect("original typed write error");
        if producer_fault {
            assert!(
                matches!(cause, PoolWriteError::Io {
                context: "read canonical plaintext REM object block", source, ..
            } if source.to_string() == "PW-1 injected canonical block read failure"),
                "{cause:?}"
            );
        } else {
            assert!(
                matches!(cause, PoolWriteError::TapeIo(remanence_library::TapeIoError {
                kind: remanence_library::TapeIoErrorKind::Transport(ScsiError::TransportError {
                    status: 0, host_status: 3, driver_status: 0, info: 1, sense,
                }), ..
            }) if sense.is_empty()),
                "{cause:?}"
            );
        }
        let _ = owner.finish();
        let fences = f
            .index()
            .tape_io_admission_conflicts(&UUID, Some("HAND"))
            .unwrap();
        println!("PW1 T5 producer={producer_fault} cause={cause:?} conflicts={fences:?}");
        assert!(fences.is_empty());
        let mut retry = f.owner(f.reopen().unwrap());
        retry.open_session("default").unwrap();
        let appended = pw1_append_canonical(&retry, &path, uuid, &caller).unwrap();
        retry.checkpoint().unwrap();
        let receipt = appended.durable_receipt.lock().unwrap().clone().unwrap();
        pw1_assert_receipt(&f, &receipt, &bytes);
        retry.finish().unwrap();
        println!("PW1 T5 producer={producer_fault} reopened fresh retry succeeded");
    }
}

#[test]
fn a_late_change_leaves_the_tape_appendable() {
    for (parity, blocks, changed) in [(crate::ParityConfig::None, 200, 100), (scheme(2), 34, 20)] {
        let (f, state) = Fixture::with_parity(parity);
        let a = pw1_canonical_object(&f, 0x91, 6);
        let b = pw1_canonical_object(&f, 0x94, 6);
        let c = pw1_canonical_object(&f, 0x97, blocks);
        let mut owner = f.owner(state);
        owner.open_session("default").unwrap();
        let first = pw1_append_canonical(&owner, &a.0, a.1, &a.2).unwrap();
        owner.checkpoint().unwrap();
        let receipt_a = first.durable_receipt.lock().unwrap().clone().unwrap();
        // Include A's delimiter and any parity records in the committed position.
        let committed_end = f.world.lock().unwrap().tapes["HAND"].records.len();
        let pending = pw1_append_canonical(&owner, &b.0, b.1, &b.2).unwrap();
        let before_c = f.world.lock().unwrap().tapes["HAND"].records.len();
        assert!(before_c > committed_end);
        set_canonical_block_fault(c.1, changed, true);
        let error = pw1_append_canonical(&owner, &c.0, c.1, &c.2).unwrap_err();
        assert!(
            matches!(
                error.pool_write_error.as_deref(),
                Some(PoolWriteError::ContentHashMismatch { .. })
            ),
            "{error:?}"
        );
        assert!(
            error
                .status
                .message()
                .contains("re-send all 1 prior WRITTEN objects"),
            "{error:?}"
        );
        assert!(f.world.lock().unwrap().tapes["HAND"].records.len() > before_c);
        let _ = owner.finish();
        assert!(pending.durable_receipt.lock().unwrap().is_none());
        let index = f.index();
        assert!(index.get_native_object(&a.1.to_string()).unwrap().is_some());
        for uuid in [b.1, c.1] {
            assert!(index
                .get_native_object(&uuid.to_string())
                .unwrap()
                .is_none());
            assert!(index
                .find_native_object_instances(&uuid.to_string())
                .unwrap()
                .is_empty());
        }
        assert!(index
            .tape_io_admission_conflicts(&UUID, Some("HAND"))
            .unwrap()
            .is_empty());

        let mut retry = f.owner(f.reopen().unwrap());
        retry.open_session("default").unwrap();
        let second = pw1_append_canonical(&retry, &b.0, b.1, &b.2).unwrap();
        let third = pw1_append_canonical(&retry, &c.0, c.1, &c.2).unwrap();
        retry.checkpoint().unwrap();
        let receipt_b = second.durable_receipt.lock().unwrap().clone().unwrap();
        let receipt_c = third.durable_receipt.lock().unwrap().clone().unwrap();
        retry.finish().unwrap();
        assert_eq!(
            receipt_b.copies[0].global_start_block,
            Some(committed_end as u64)
        );
        pw1_assert_receipt(&f, &receipt_a, &a.3);
        pw1_assert_receipt(&f, &receipt_b, &b.3);
        pw1_assert_receipt(&f, &receipt_c, &c.3);
    }
}

/// Keep T5's UUID-scoped read fault registered only for the guarded append.
struct Fr1CanonicalReadFault(Uuid);
impl Fr1CanonicalReadFault {
    fn new(uuid: Uuid) -> Self {
        set_canonical_block_fault(uuid, 20, false);
        Self(uuid)
    }
}
impl Drop for Fr1CanonicalReadFault {
    fn drop(&mut self) {
        remove_canonical_block_fault(self.0);
    }
}

/// C: create a valid ordinal archive before admission and decode the fixture's media.
#[test]
fn fr1_canonical_payload_order_on_media() {
    let (f, state) = Fixture::with_parity(scheme(2));
    let uuid = Uuid::from_bytes([0xf1; 16]);
    let caller = "fr1-ordered-canonical";
    let path = f.root.path().join("fr1-ordered.rem-object");
    let mut options = remanence_format::RemTarObjectOptions::new(
        uuid.to_string(),
        caller,
        "2026-08-11T09:30:00Z",
        Uuid::from_bytes([0xf2; 16]).to_string(),
    );
    options.chunk_size = BLOCK as usize;
    let mut payload = vec![0x95; 31 * BLOCK as usize];
    for (ordinal, block) in payload.chunks_exact_mut(BLOCK as usize).enumerate() {
        block[..8].copy_from_slice(&(ordinal as u64).to_le_bytes());
    }
    let file_id = Uuid::from_bytes([0xf3; 16]).to_string();
    let files = [remanence_format::RemTarFile {
        path: "fr1/payload.bin",
        file_id: &file_id,
        data: &payload,
        mtime: None,
        executable: Some(false),
    }];
    let mut sink = remanence_library::FileBlockSink::create(&path, BLOCK as usize).unwrap();
    let layout = remanence_format::write_rem_tar_object(&mut sink, &options, &files).unwrap();
    sink.sync_all().unwrap();
    assert_eq!(layout.projected_size_blocks, 34);
    let first = &layout.files[0];
    assert_eq!(first.data_offset % u64::from(BLOCK), 0);
    assert_eq!(first.size_bytes, 31 * u64::from(BLOCK));
    let payload_record = first.data_offset / u64::from(BLOCK);
    assert!(
        payload_record <= 8 && 9 < payload_record + 31,
        "mutation slots 8,9 must be payload"
    );
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), 34 * BLOCK as usize);
    let mut owner = f.owner(state);
    owner.open_session("default").unwrap();
    let appended = pw1_append_canonical(&owner, &path, uuid, caller).unwrap();
    owner.checkpoint().unwrap();
    let receipt = appended.durable_receipt.lock().unwrap().clone().unwrap();
    let copy = &receipt.copies[0];
    let start = copy.global_start_block.unwrap();
    let end = copy.global_end_block.unwrap();
    assert_eq!(end - start, 34);
    assert!(start + payload_record + 31 <= end);
    let ordinals: Vec<_> = {
        let world = f.world.lock().unwrap();
        let records = &world.tapes["HAND"].records;
        let first = (start + payload_record) as usize;
        records[first..first + 31]
            .iter()
            .map(|record| match record {
                Record::Block(block) => {
                    assert_eq!(block.len(), BLOCK as usize);
                    u64::from_le_bytes(block[..8].try_into().unwrap())
                }
                _ => panic!("ordinal payload must be a physical data block"),
            })
            .collect()
    };
    println!("FR1 C start={start} end={end} data_offset={} payload_record={payload_record} ordinals={ordinals:?}", first.data_offset);
    assert_eq!(
        ordinals,
        (0..31).collect::<Vec<u64>>(),
        "C media payload ordinals in input order"
    );
    pw1_assert_receipt(&f, &receipt, &bytes);
    owner.finish().unwrap();
}

/// E: an unwind before submission must remove the unconsumed T5 read fault.
#[test]
fn fr1_read_fault_guard_cleans_early_unwind() {
    let (f, state) = Fixture::with_parity(scheme(2));
    let (path, uuid, caller, bytes) = pw1_canonical_object(&f, 0xf5, 24);
    let mut owner = f.owner(state);
    owner.open_session("default").unwrap();
    let unwind = std::panic::catch_unwind(|| {
        let _fault = Fr1CanonicalReadFault::new(uuid);
        panic!("FR1 registration unwind sentinel");
    })
    .expect_err("deliberate pre-submission unwind");
    assert_eq!(
        unwind.downcast_ref::<&str>(),
        Some(&"FR1 registration unwind sentinel")
    );
    // Do not remove or overwrite the registration: the fresh append proves cleanup.
    let appended = pw1_append_canonical(&owner, &path, uuid, &caller)
        .expect("E stale read-20 fault must be gone after early unwind");
    owner.checkpoint().unwrap();
    let receipt = appended.durable_receipt.lock().unwrap().clone().unwrap();
    pw1_assert_receipt(&f, &receipt, &bytes);
    owner.finish().unwrap();
    println!("FR1 E pre-submission unwind caught; same UUID fresh append, checkpoint and receipt succeeded");
}
