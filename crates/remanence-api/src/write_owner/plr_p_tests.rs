//! Exercise the daemon's pool and closeout decisions with seated tapes and
//! live actor channels. Admission uses the same durable runtime as selection.
use super::*;
use tokio::time::timeout;

const OTHER: [u8; 16] = [0xbc; 16];

/// A recorded suffix READ refusal from the first drive's admission funnel.
fn torn_refusal(root: &DurabilityRoot) -> Status {
    use crate::append_admission::{
        admission_error_outcome, context, daemon_admission_error, AdmissionError,
        AdmissionErrorKind, TornTailEvidence, TornTailSite,
    };
    use remanence_library::outcome::{CommandClass, OperationContext, Phase};
    use remanence_library::{TapeIoError, TapeIoErrorKind};
    let source = TapeIoError::new_with_context(
        TapeIoErrorKind::CheckCondition(remanence_scsi::ScsiError::CheckCondition {
            sense: vec![0x70, 0, 3, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x11, 0, 0, 0, 0, 0],
            bytes_transferred: 0,
        }),
        CommandClass::Read,
        OperationContext {
            phase: Phase::Admission,
            ..Default::default()
        },
    );
    let runtime = root.state.library_runtime();
    let boundary = crate::closeout_obligation::summary(&root.api_state(), TAPE)
        .unwrap()
        .cursor;
    let record = TornTailEvidence::partial(
        boundary.lba,
        0,
        true,
        vec![],
        vec![],
        source.completion_evidence(),
    );
    let mut error = AdmissionError::new(AdmissionErrorKind::SuffixIo {
        start_lba: boundary.lba,
        source,
    })
    .with_torn_tail(record);
    error.complete_torn_tail(
        TornTailSite::OpenFirstRead,
        context(TAPE, BLOCK, boundary.partition, boundary.lba).boundary,
        &[],
    );
    let outcome = admission_error_outcome(&error);
    daemon_admission_error(
        AuditActor::System,
        &mut root.state.write_handle(),
        &TerminalWriteConfig {
            checkpoint_journal_dir: root.tape_dir(),
            authority: TerminalAuthority::Typed(runtime.clone()),
            io_memory: crate::io_memory::IoMemoryReservation::new(1024).unwrap(),
            mounted_endpoint: None,
        },
        TAPE,
        error,
        &outcome,
    )
}

/// Seed a write-only fence through the typed library authority before dispatch.
fn fence_tape(root: &DurabilityRoot) {
    use remanence_state::library_log as lib;
    let runtime = root.state.library_runtime();
    let tape = runtime.tape_state(TAPE).unwrap().tape;
    runtime
        .append(|authority, view| {
            authority.fence_raised(
                lib::FenceRaised {
                    kind: lib::FenceKind::Write,
                    scope: lib::FenceScope::Tape(tape),
                    cause: lib::FenceCause::AppendAdmissionRefused,
                    evidence: None,
                    at: None,
                    operation: None,
                    detail: lib::Bounded(vec![]),
                },
                AuditActor::System,
                SourceLayer::Layer4,
                view,
            )
        })
        .unwrap();
}

#[tokio::test]
async fn plr_p_pool_passes_on_after_torn_refusal() {
    pool_open(false).await;
}

#[tokio::test]
async fn plr_p_pool_skips_fenced_tape() {
    pool_open(true).await;
}

async fn pool_open(already_fenced: bool) {
    let root = DurabilityRoot::with_tapes(
        &[(TAPE, BARCODE), (OTHER, "OTHER1L9")],
        &[TAPE, OTHER],
        true,
    );
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let mut state = root.api_state();
    let bootstrap = crate::build_tape_bootstrap(
        OTHER,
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
    inventory.drive_bays.sort_by_key(|bay| bay.element_address);
    state.library_snapshot = Some(library_snapshot_cell(inventory));
    let (changer, mut changer_rx) = mpsc::channel(2);
    let (first, mut first_rx) = mpsc::channel(2);
    let (second, mut second_rx) = mpsc::channel(2);
    state.drive_pool = Some(DrivePool::new_for_library(
        LIBRARY,
        changer,
        HashMap::from([(BAY, first), (BAY + 1, second)]),
        Arc::new(HashMap::from([
            (BAY, AtomicBool::new(false)),
            (BAY + 1, AtomicBool::new(false)),
        ])),
    ));
    if already_fenced {
        fence_tape(&root);
    }
    let mut open = tokio::spawn({
        let state = state.clone();
        async move {
            crate::mount::open_write_session(
                AuditActor::System,
                &state,
                crate::mount::WriteSessionTarget::Pool {
                    pool_id: POOL.into(),
                },
                None,
            )
            .await
        }
    });
    let bound = StdDuration::from_secs(5);
    let expected_opens = if already_fenced {
        &[OTHER][..]
    } else {
        &[TAPE, OTHER][..]
    };
    for &expected in expected_opens {
        let (bay, command) = timeout(bound, async {
            tokio::select! {
                command = first_rx.recv() => (BAY, command),
                command = second_rx.recv() => (BAY + 1, command),
                _ = changer_rx.recv() => panic!("both tapes are seated"),
                result = &mut open => panic!("pool stopped before selecting {expected:?}: {result:?}"),
            }
        }).await.unwrap();
        let Some(DriveCommand::OpenWrite {
            selected, reply, ..
        }) = command
        else {
            panic!("expected OpenWrite on bay {bay}");
        };
        assert_eq!(selected.tape_uuid, expected);
        let status = if expected == TAPE {
            assert_eq!(bay, BAY);
            torn_refusal(&root)
        } else {
            assert_eq!(bay, BAY + 1);
            Status::unavailable("reached second tape")
        };
        reply.send(Err(status)).unwrap();
    }
    let refusal = timeout(bound, open).await.unwrap().unwrap().unwrap_err();
    assert_eq!(refusal.message(), "reached second tape");
    assert!(first_rx.try_recv().is_err());
    assert!(second_rx.try_recv().is_err());
    assert!(changer_rx.try_recv().is_err());
    assert!(root
        .state
        .write_handle()
        .tape_io_is_fenced(Some(&TAPE), None, None)
        .unwrap());
}

/// CloseoutTape must finish without waiting for a bay, even with live channels.
#[tokio::test]
async fn plr_p_closeout_refuses_before_dispatch() {
    let root = DurabilityRoot::new(BARCODE, true);
    let world = model_world(BARCODE, true);
    typed_due_tape(&root, world.clone()).await;
    let mut state = root.api_state();
    state.library_snapshot = Some(library_snapshot_cell(
        world.lock().unwrap().library_snapshot(),
    ));
    let (changer, mut changer_rx) = mpsc::channel(2);
    let (drive, mut drive_rx) = mpsc::channel(2);
    state.drive_pool = Some(DrivePool::new_for_library(
        LIBRARY,
        changer,
        HashMap::from([(BAY, drive)]),
        Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
    ));
    fence_tape(&root);
    let task = tokio::spawn({
        let state = state.clone();
        async move {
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
    });
    let bound = StdDuration::from_secs(2);
    let status = timeout(bound, task)
        .await
        .expect("closeout waited for a drive reply")
        .unwrap()
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        status.metadata().get("remanence-retry").unwrap(),
        "operator"
    );
    assert_eq!(
        status.message(),
        "terminal recovery blocked by active tape-I/O fence"
    );
    assert!(matches!(
        drive_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        changer_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    timeout(bound, state.closeout_work.wake.notified())
        .await
        .unwrap();
}

/// Both early exits must hand the same tape back before waking closeout.
#[tokio::test]
async fn plr2bw_a11_reservation_at_wake() {
    let mut acquired = Vec::new();
    for fenced in [false, true] {
        let root = DurabilityRoot::new(BARCODE, true);
        let world = model_world(BARCODE, true);
        typed_due_tape(&root, world.clone()).await;
        let mut state = root.api_state();
        state.library_snapshot = Some(library_snapshot_cell(
            world.lock().unwrap().library_snapshot(),
        ));
        let (changer, _changer_rx) = mpsc::channel(2);
        let (drive, _drive_rx) = mpsc::channel(2);
        state.drive_pool = Some(DrivePool::new_for_library(
            LIBRARY,
            changer,
            HashMap::from([(BAY, drive)]),
            Arc::new(HashMap::from([(BAY, AtomicBool::new(false))])),
        ));
        let progress = crate::closeout_progress::CloseoutProgress::for_owner(
            &TerminalAuthority::from_api(&state).unwrap(),
            TAPE,
            true,
        )
        .unwrap();
        if fenced {
            fence_tape(&root);
        } else {
            state.index_path = Arc::new(root.path().to_owned());
            assert!(state.index().is_err());
        }
        let observation = crate::mount::before_closeout_wake::observe((
            root.state.library_runtime().manifest().library_uuid(),
            TAPE,
        ));
        let status = crate::mount::closeout_tape(&state, TAPE, None, progress)
            .await
            .unwrap_err();
        assert_eq!(
            status.code(),
            if fenced {
                tonic::Code::FailedPrecondition
            } else {
                tonic::Code::Internal
            }
        );
        acquired.push(observation.try_recv().unwrap());
    }
    assert_eq!(acquired, [true, true], "catalogue error, then fenced");
}
