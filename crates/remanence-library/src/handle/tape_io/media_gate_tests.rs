//! DriveHandle-level tests for the media-dispatch gate and the
//! pre-dispatch media-write fence, plus the source audit that keeps the gate the sole
//! write-direction dispatcher.
//!
//! The failure paths carry the weight here: fence-not-durable refusal
//! (and recovery), CDB failure after a durable fence, allocator
//! exhaustion, unit-attention re-arming, and the never-serve-a-stale-
//! map guarantee are all asserted alongside the once-per-load happy
//! path.

use std::path::Path;

use remanence_scsi::{read_write, ScsiError};

use super::super::DriveHandle;
use super::media_gate::{wrap_map_is_servable, InMemoryCalibrationControl};
use super::{BlockSize, TapeConfig, TapeIoError, WormMediaState};
use crate::transport::{
    FixtureTransport, RecordingLog, RecordingTransport, SgTransport, TransferOutcome,
};

// ---------------------------------------------------------------------
//  Fixtures — the INQUIRY bytes are the captured LTO-9 golden fixture
//  the rest of the handle tests use, not invented data.
// ---------------------------------------------------------------------

fn lto9_inquiry() -> Vec<u8> {
    include_bytes!("../../../../../fixtures/inquiry/drive1-lto9.bin").to_vec()
}

fn vpd80_response(serial: &str) -> Vec<u8> {
    let bytes = serial.as_bytes();
    let mut v = vec![0x08u8, 0x80, 0x00, bytes.len() as u8];
    v.extend_from_slice(bytes);
    v
}

fn rp_long_response(flags: u8, partition: u32, lba: u64) -> Vec<u8> {
    let mut v = vec![0u8; 32];
    v[0] = flags;
    v[4..8].copy_from_slice(&partition.to_be_bytes());
    v[8..16].copy_from_slice(&lba.to_be_bytes());
    v
}

fn fixed_sense(key: u8, asc: u8, ascq: u8) -> Vec<u8> {
    let mut v = vec![0u8; 32];
    v[0] = 0x70;
    v[2] = key & 0x0F;
    v[7] = 24;
    v[12] = asc;
    v[13] = ascq;
    v
}

/// Fixture transport seeded for `open_standalone_with_transport`
/// (INQUIRY + VPD 0x80) plus `rp_count` canned READ POSITION
/// responses for the write paths' inline/seeding RPs.
fn seeded_fixture(rp_count: usize) -> FixtureTransport {
    let mut fixture =
        FixtureTransport::new().with_responses([lto9_inquiry(), vpd80_response("DRV_FENCE")]);
    for _ in 0..rp_count {
        fixture.push_response(rp_long_response(0, 0, 0));
    }
    fixture
}

/// Open a standalone DriveHandle over `transport`, install a fresh
/// in-memory calibration control as the fence, and hand back the
/// observation clone.
fn fenced_drive_over(transport: Box<dyn SgTransport>) -> (DriveHandle, InMemoryCalibrationControl) {
    let mut drive = DriveHandle::open_standalone_with_transport(
        Path::new("/dev/sg-fence-test"),
        transport,
        &crate::StaticAllowlist::new(["/dev/sg-fence-test"]),
    )
    .expect("standalone drive opens over fixture transport");
    let control = InMemoryCalibrationControl::new();
    drive.install_media_write_fence(Box::new(control.clone()));
    (drive, control)
}

/// Standard harness: recording transport over a seeded fixture, so
/// tests can assert exactly which CDBs reached the transport.
fn fenced_drive(rp_count: usize) -> (DriveHandle, InMemoryCalibrationControl, RecordingLog) {
    let (recording, log) = RecordingTransport::new(seeded_fixture(rp_count));
    let (drive, control) = fenced_drive_over(Box::new(recording));
    (drive, control, log)
}

fn opcode_count(log: &RecordingLog, opcode: u8) -> usize {
    log.borrow()
        .iter()
        .filter(|cdb| cdb.first() == Some(&opcode))
        .count()
}

/// Transport wrapper that fails the first WRITE-direction data-out
/// CDB with the given CHECK CONDITION, then forwards cleanly.
struct FailFirstExecuteOut<T: SgTransport> {
    inner: T,
    sense: Option<Vec<u8>>,
}

impl<T: SgTransport> SgTransport for FailFirstExecuteOut<T> {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_in(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.inner.execute_none(cdb)
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        if let Some(sense) = self.sense.take() {
            return Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: 0,
            });
        }
        self.inner.execute_out(cdb, buf)
    }
}

// ---------------------------------------------------------------------
//  Once per load, never once per command — all seven media paths
// ---------------------------------------------------------------------

#[test]
fn write_block_fences_once_per_load_not_once_per_command() {
    let (mut drive, control, log) = fenced_drive(4);
    let payload = vec![0xAAu8; 64];
    drive.write_block(&payload).expect("first write");
    drive.write_block(&payload).expect("second write");

    assert_eq!(
        control.fence_transactions(),
        1,
        "one epoch advance per load"
    );
    assert_eq!(control.write_epoch(), 1);
    assert_eq!(opcode_count(&log, 0x0A), 2, "both WRITEs dispatched");
    assert!(drive.media_write_fenced_this_load());
}

#[test]
fn write_block_unpositioned_fences_once_per_load() {
    let (mut drive, control, log) = fenced_drive(0);
    let payload = vec![0xBBu8; 64];
    drive
        .write_block_unpositioned(&payload)
        .expect("first write");
    drive
        .write_block_unpositioned(&payload)
        .expect("second write");

    assert_eq!(control.fence_transactions(), 1);
    assert_eq!(opcode_count(&log, 0x0A), 2);
}

#[test]
fn write_block_batch_fences_once_per_load() {
    let (mut drive, control, log) = fenced_drive(2);
    let buf = vec![0u8; 512];
    drive.write_block_batch(&buf, 512).expect("first batch");
    drive.write_block_batch(&buf, 512).expect("second batch");

    assert_eq!(control.fence_transactions(), 1);
    assert_eq!(opcode_count(&log, 0x0A), 2);
}

#[test]
fn write_block_batch_pipelined_fences_once_per_load_never_per_command() {
    // The pipelined path is the one the design singles out: it skips
    // fire_tape_started on its clean pre-dispatch path, so a fence
    // hung on that audit hook would miss it entirely. Assert the
    // epoch advances exactly once across several pipelined commands.
    let (mut drive, control, log) = fenced_drive(2);
    let buf = vec![0u8; 512];
    let cdb = read_write::build_write_fixed_cdb(1);
    for i in 0..3 {
        drive
            .write_block_batch_pipelined(&buf, 512, &cdb)
            .unwrap_or_else(|e| panic!("pipelined write {i}: {e}"));
    }

    assert_eq!(
        control.fence_transactions(),
        1,
        "pipelined path advances the epoch once per load, not once per command"
    );
    assert_eq!(control.write_epoch(), 1);
    assert_eq!(opcode_count(&log, 0x0A), 3, "all three WRITEs dispatched");
}

#[test]
fn write_filemarks_fences_once_per_load() {
    let (mut drive, control, log) = fenced_drive(4);
    drive.write_filemarks(1).expect("first filemarks");
    drive.write_filemarks(1).expect("second filemarks");

    assert_eq!(control.fence_transactions(), 1);
    assert_eq!(opcode_count(&log, 0x10), 2);
}

#[test]
fn write_filemarks_zero_count_form_still_fences() {
    // The design names the zero-count WRITE FILEMARKS form (the
    // drive-buffer flush) as part of the media-modifying set.
    let (mut drive, control, log) = fenced_drive(2);
    drive.write_filemarks(0).expect("zero-count filemarks");

    assert_eq!(control.fence_transactions(), 1);
    assert_eq!(opcode_count(&log, 0x10), 1);
}

#[test]
fn write_filemarks_immediate_fences_once_per_load() {
    let (mut drive, control, log) = fenced_drive(0);
    drive.write_filemarks_immediate(1).expect("first immediate");
    drive
        .write_filemarks_immediate(1)
        .expect("second immediate");

    assert_eq!(control.fence_transactions(), 1);
    assert_eq!(opcode_count(&log, 0x10), 2);
}

#[test]
fn write_filemarks_pipelined_fences_once_per_load() {
    let (mut drive, control, log) = fenced_drive(4);
    drive.write_filemarks_pipelined(1).expect("first pipelined");
    drive
        .write_filemarks_pipelined(1)
        .expect("second pipelined");

    assert_eq!(control.fence_transactions(), 1);
    assert_eq!(opcode_count(&log, 0x10), 2);
}

#[test]
fn cross_path_writes_in_one_load_share_one_epoch_advance() {
    let (mut drive, control, _log) = fenced_drive(4);
    let payload = vec![0xCCu8; 64];
    let buf = vec![0u8; 512];
    drive.write_block(&payload).expect("write_block");
    drive.write_filemarks(1).expect("write_filemarks");
    drive
        .write_block_batch(&buf, 512)
        .expect("write_block_batch");

    assert_eq!(
        control.fence_transactions(),
        1,
        "the fence is per load, not per path"
    );
}

// ---------------------------------------------------------------------
//  write_config — through the gate, never through the fence
// ---------------------------------------------------------------------

#[test]
fn write_config_routes_through_the_gate_but_never_trips_the_fence() {
    // MODE SELECT is a write-direction CDB (it routes through the
    // gate — the eighth dispatch site) but it does not modify
    // recorded media, so it must not advance the epoch: the parity
    // read/recovery path sets block size through it, and fencing it
    // would uncalibrate volumes on read. This diverges deliberately
    // from a literal reading of the prompt's test list and follows
    // §6.5's media-modifying set and D4b; see the P3 report.
    let (mut drive, control, log) = fenced_drive(2);
    drive
        .write_config(TapeConfig {
            density_code: None,
            block_size: BlockSize::Variable,
            compression: false,
            max_block_size_bytes: 0,
            write_protected: false,
            worm: WormMediaState::NotWorm,
        })
        .expect("write_config");

    assert_eq!(opcode_count(&log, 0x15), 1, "MODE SELECT was dispatched");
    assert_eq!(control.fence_transactions(), 0, "no epoch advance");
    assert_eq!(control.write_epoch(), 0);
    assert!(
        !drive.media_write_fenced_this_load(),
        "config dispatch must not mark the load fenced"
    );

    // The first actual media write afterwards still fences.
    drive.write_block(&[0u8; 64]).expect("write after config");
    assert_eq!(control.fence_transactions(), 1);
}

// ---------------------------------------------------------------------
//  Load boundaries
// ---------------------------------------------------------------------

#[test]
fn load_unload_boundary_rearms_the_fence() {
    let (mut drive, control, _log) = fenced_drive(4);
    drive.write_block(&[0u8; 64]).expect("write in load 1");
    assert_eq!(control.fence_transactions(), 1);

    drive.unload().expect("unload");
    assert!(
        !drive.media_write_fenced_this_load(),
        "unload clears the load-local flag"
    );
    drive.load().expect("load");

    assert!(matches!(
        drive.write_block(&[0u8; 64]),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::IdentityInvalidated { .. },
            ..
        })
    ));
    // Fixture models the caller completing media re-proof for the new load.
    drive
        .bind_identity_generation(drive.identity_generation())
        .unwrap();
    drive.write_block(&[0u8; 64]).expect("write in load 2");
    assert_eq!(
        control.fence_transactions(),
        2,
        "the next load's first write advances the epoch again"
    );
    assert_eq!(control.write_epoch(), 2);
}

#[test]
fn installing_a_fence_rearms_the_once_per_load_flag() {
    let (mut drive, control, _log) = fenced_drive(4);
    drive.write_block(&[0u8; 64]).expect("write");
    assert_eq!(control.fence_transactions(), 1);

    // Installation happens at load boundaries (P4's harvest path);
    // it must err toward re-fencing.
    drive.install_media_write_fence(Box::new(control.clone()));
    assert!(!drive.media_write_fenced_this_load());

    drive.write_block(&[0u8; 64]).expect("write after install");
    assert_eq!(control.fence_transactions(), 2);
}

// ---------------------------------------------------------------------
//  Failure paths
// ---------------------------------------------------------------------

#[test]
fn failed_durable_transaction_means_the_cdb_is_not_dispatched() {
    let (mut drive, control, log) = fenced_drive(2);
    control.fail_fence("wal sync failed");

    let err = drive
        .write_block(&[0u8; 64])
        .expect_err("write must be refused while the fence cannot be made durable");
    match &err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::WriteFenceNotDurable(inner),
            ..
        } => {
            assert!(inner.reason().contains("wal sync failed"));
        }
        other => panic!("expected WriteFenceNotDurable, got {other:?}"),
    }
    assert!(!err.is_completion_unknown(), "nothing was dispatched");
    assert_eq!(opcode_count(&log, 0x0A), 0, "the WRITE CDB never went out");
    assert_eq!(control.write_epoch(), 0, "epoch untouched");
    assert!(!drive.media_write_fenced_this_load());

    // Recovery: once the store is durable again, the same load
    // fences exactly once and the write proceeds.
    control.clear_fence_failure();
    drive.write_block(&[0u8; 64]).expect("write after recovery");
    assert_eq!(control.fence_transactions(), 1);
    assert_eq!(opcode_count(&log, 0x0A), 1);
}

#[test]
fn failed_durable_transaction_refuses_the_pipelined_path_too() {
    let (mut drive, control, log) = fenced_drive(2);
    control.fail_fence("store offline");

    let buf = vec![0u8; 512];
    let cdb = read_write::build_write_fixed_cdb(1);
    let err = drive
        .write_block_batch_pipelined(&buf, 512, &cdb)
        .expect_err("pipelined write must be refused");
    assert!(matches!(
        err,
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::WriteFenceNotDurable(_),
            ..
        }
    ));
    assert_eq!(
        opcode_count(&log, 0x0A),
        0,
        "no WRITE reached the transport"
    );
    assert_eq!(control.fence_transactions(), 0);
}

#[test]
fn write_whose_cdb_fails_still_leaves_the_epoch_advanced() {
    // False invalidation is deliberate and correct: the fence runs
    // before dispatch, so a WRITE that then dies on the drive leaves
    // the epoch advanced and the map invalid.
    let transport = FailFirstExecuteOut {
        inner: seeded_fixture(2),
        // MEDIUM ERROR / write error — a hard, current CDB failure.
        sense: Some(fixed_sense(0x03, 0x0C, 0x00)),
    };
    let (recording, log) = RecordingTransport::new(transport);
    let (mut drive, control) = fenced_drive_over(Box::new(recording));

    drive
        .write_block(&[0u8; 64])
        .expect_err("the injected medium error surfaces");
    assert_eq!(
        control.fence_transactions(),
        1,
        "epoch advanced even though the CDB failed"
    );
    assert_eq!(control.write_epoch(), 1);
    assert_eq!(opcode_count(&log, 0x0A), 1, "the WRITE was dispatched");
    assert!(
        !drive.media_write_fenced_this_load(),
        "unproved variable WRITE invalidates the load's identity trust"
    );
    assert_eq!(drive.known_position(), None);
    // The advanced durable epoch stays advanced, but a new write needs reproof.
    drive
        .write_block(&[0u8; 64])
        .expect_err("retry needs fresh identity proof");
    assert_eq!(opcode_count(&log, 0x0A), 1);
    assert_eq!(control.fence_transactions(), 1);
}

#[test]
fn reset_unit_attention_rearms_the_fence() {
    // A reset UA can sit on a load boundary (power cycle, medium
    // change under the handle). The next media write must re-advance
    // the epoch rather than trusting the pre-reset fence.
    let transport = FailFirstExecuteOut {
        inner: seeded_fixture(4),
        sense: Some(fixed_sense(0x06, 0x29, 0x00)),
    };
    let (recording, _log) = RecordingTransport::new(transport);
    let (mut drive, control) = fenced_drive_over(Box::new(recording));

    drive
        .write_block(&[0u8; 64])
        .expect_err("reset UA surfaces as an error");
    assert_eq!(control.fence_transactions(), 1, "fence ran pre-dispatch");
    assert!(
        !drive.media_write_fenced_this_load(),
        "reset UA cleared the load-local flag"
    );

    // Recover position (reset invalidated it), then write again:
    // the fence must run a second time.
    drive.position().expect("re-establish position after reset");
    assert!(matches!(
        drive.write_block(&[0u8; 64]),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::IdentityInvalidated { .. },
            ..
        })
    ));
    // Position recovery alone cannot authorize writes after an identity change.
    drive
        .bind_identity_generation(drive.identity_generation())
        .unwrap();
    drive.write_block(&[0u8; 64]).expect("write after reset");
    assert_eq!(
        control.fence_transactions(),
        2,
        "post-reset write re-advanced the epoch"
    );
}

#[test]
fn allocator_exhaustion_fails_closed_at_the_drive_handle_surface() {
    let (mut drive, control, log) = fenced_drive(2);
    control.set_write_epoch(u64::MAX);

    let err = drive
        .write_block(&[0u8; 64])
        .expect_err("exhausted allocator must refuse the write");
    assert!(matches!(
        err,
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::WriteFenceNotDurable(_),
            ..
        }
    ));
    assert_eq!(opcode_count(&log, 0x0A), 0);
    assert_eq!(control.write_epoch(), u64::MAX, "no wrap-around");
}

// ---------------------------------------------------------------------
//  The map-validity guarantee the fence exists for
// ---------------------------------------------------------------------

#[test]
fn map_with_mismatched_write_epoch_is_never_served_after_a_write() {
    let (mut drive, control, _log) = fenced_drive(2);

    // Simulate P4's load-time harvest: a map bound to the current
    // durable epoch, volume calibrated.
    let map_epoch = control.mark_calibrated();
    assert!(
        wrap_map_is_servable(map_epoch, control.write_epoch()),
        "freshly harvested map is servable"
    );

    drive.write_block(&[0u8; 64]).expect("write");

    assert!(
        !wrap_map_is_servable(map_epoch, control.write_epoch()),
        "after the fence, the pre-write map's epoch no longer matches and it is never served"
    );
    assert!(
        !control.is_calibrated(),
        "fence marked the volume uncalibrated"
    );
    assert_eq!(
        control.calibration_generation(),
        1,
        "a fresh calibration generation was allocated"
    );
}

// ---------------------------------------------------------------------
//  The structural guard bites: source audit
// ---------------------------------------------------------------------

/// How a file may use write-direction transport calls.
enum DispatchPolicy {
    /// Any number of occurrences, with a recorded justification.
    AllowAny(&'static str),
    /// Exactly this many occurrences of each pattern.
    Exact {
        execute_out: usize,
        execute_none: usize,
        why: &'static str,
    },
}

/// Fails when a write-direction transport call (`.execute_out(` or
/// `.execute_none(`) appears anywhere in the workspace outside the
/// sanctioned files, or when the sanctioned production files drift
/// from their pinned counts. Adding a ninth dispatch site — in any
/// crate, production or test — turns up here and must be classified
/// deliberately.
#[test]
fn media_dispatch_gate_is_the_sole_write_direction_dispatcher() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates_root = manifest
        .parent()
        .expect("remanence-library sits under crates/");

    let policies: &[(&str, DispatchPolicy)] = &[
        (
            "remanence-api/src/append_admission/evidence_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "PLR-T3 test forwarder uses only concrete in-memory ModelTransport",
            },
        ),
        (
            "remanence-cli/tests/post_erase_admission.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "PLR-T3 test forwarder uses only concrete in-memory ModelTransport",
            },
        ),
        (
            "remanence-library/src/handle/tape_io/media_gate.rs",
            DispatchPolicy::Exact {
                // The gate's data-out dispatch + the test-only
                // UnitAttentionOnce forwarder in its unit tests.
                execute_out: 2,
                // The gate's no-data dispatch, the non-media
                // passthrough, and the test-only forwarder.
                execute_none: 3,
                why: "the media-dispatch gate itself",
            },
        ),
        (
            "remanence-library/src/handle/mod.rs",
            DispatchPolicy::Exact {
                execute_out: 0,
                // The three CHANGER-transport sites (MOVE MEDIUM
                // path probe, move_medium, PREVENT/ALLOW). The
                // changer is a medium-changer device: rem builds no
                // tape-media CDB for it, and the drive transport in
                // this file is the fenced wrapper.
                execute_none: 3,
                why: "changer-transport dispatch only",
            },
        ),
        (
            "remanence-library/src/handle/changer_ready.rs",
            DispatchPolicy::Exact {
                execute_out: 0,
                // One CHANGER-transport site: the TEST UNIT READY readiness
                // poll while a MOVE MEDIUM waits out a not-ready library.
                execute_none: 1,
                why: "changer-transport readiness poll only",
            },
        ),
        (
            "remanence-library/src/transport.rs",
            DispatchPolicy::Exact {
                execute_out: 4,
                execute_none: 8,
                why: "the SgTransport abstraction: trait plumbing, forwarders \
                      (Box/Recording/Foreign) and its own unit tests",
            },
        ),
        (
            "remanence-api/src/write_owner/tests.rs",
            DispatchPolicy::Exact {
                execute_out: 7,
                execute_none: 7,
                why: "cfg(test) TurScriptTransport forwards to FixtureTransport; \
                      RecoveryReadFaultTransport, VerificationCancelTransport, LoadRefreshGate, \
                      ReadinessFailedLoad, WbrSessionTransport and K67CleaningTransport forward to in-memory ModelTransport only; \
                      LoadRefreshGate pauses changer refresh; production write_owner code \
                      dispatches through DriveHandle",
            },
        ),
        (
            "remanence-api/src/mount/tests/closed_retry_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) mount::tests module: U7ShortWrite forwards to \
                      in-memory ModelTransport only",
            },
        ),
        (
            "remanence-api/src/write_owner/motion_reconcile_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 2,
                execute_none: 2,
                why: "cfg(test) InitializingDrive and FailReadsAfterMove forwarders \
                      to in-memory ModelTransport only; no production dispatch",
            },
        ),
        (
            "remanence-api/src/write_owner/r1c2_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 3,
                execute_none: 3,
                why: "cfg(test) FailSecondElementStatus, LifecycleDrive and Fx1FailMove \
                      forwarders to in-memory ModelTransport only",
            },
        ),
        (
            "remanence-api/src/write_owner/drive_fence_api_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) HeldTur forwarder to in-memory ModelTransport only",
            },
        ),
        (
            "remanence-cli/src/pool_ops/write_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) FailSecondElementStatus forwarder to the fixture \
                      mounted_tests::library_transport wrapping in-memory ModelTransport only",
            },
        ),
        (
            "remanence-api/src/write_owner/shutdown_round1_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 2,
                execute_none: 2,
                why: "cfg(test) StopAtUnloadInventory and ShutdownOnLoad forwarders \
                      to in-memory ModelTransport only; production uses DriveHandle",
            },
        ),
        (
            "remanence-api/src/write_owner/closeout_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) closeout read-corruption forwarder to in-memory ModelTransport; \
                      both adapters dispatch through DriveHandle and assert zero media writes",
            },
        ),
        (
            "remanence-api/src/engine/drive_adapter/tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) mounted actor transport forwarder only; observes audit evidence \
                      before forwarding to in-memory ModelTransport; production adapter \
                      dispatches through DriveHandle",
            },
        ),
        (
            "remanence-api/src/engine/drive_adapter/tests/pool_sessions.rs",
            DispatchPolicy::Exact {
                execute_out: 2,
                execute_none: 3,
                why: "cfg(test) session fault and bootstrap barrier crash forwarders use only in-memory ModelTransport; production uses DriveHandle",
            },
        ),
        (
            "remanence-api/src/write_owner/b6c_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "B6c deadline/settlement forwarder holds or fails in-memory ModelTransport commands; no hardware transport",
            },
        ),
        (
            "remanence-api/src/write_owner/b3b_golden_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 2,
                execute_none: 1,
                why: "cfg(test) golden bootstrap fault transport forwards only to in-memory ModelTransport; production bootstrap still dispatches through DriveHandle",
            },
        ),
        (
            "remanence-api/src/write_owner/b7_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) obligation-worker fault forwarder uses only in-memory ModelTransport; no hardware transport",
            },
        ),
        (
            "remanence-api/src/write_owner/b6b_fix_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) final-barrier failure forwarder uses only in-memory ModelTransport; no hardware transport",
            },
        ),
        (
            "remanence-api/src/write_owner/b5_fix2_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 2,
                why: "cfg(test) cleaning shutdown fault forwarder uses only in-memory ModelTransport; no hardware transport",
            },
        ),
        (
            "remanence-cli/src/lib.rs",
            DispatchPolicy::Exact {
                execute_out: 2,
                execute_none: 3,
                why: "cfg(test) TurSequenceTransport and BootstrapTransport forwarders, plus \
                      WbrLoadTransport forwarding to in-memory ModelTransport only; production \
                      CLI code dispatches through DriveHandle",
            },
        ),
        (
            "remanence-library/src/handle/tests.rs",
            DispatchPolicy::AllowAny("test-only SgTransport forwarders"),
        ),
        (
            "remanence-library/src/handle/tape_io/tests.rs",
            DispatchPolicy::AllowAny("test-only SgTransport forwarders"),
        ),
        (
            "remanence-library/src/handle/tape_io/media_gate_tests.rs",
            DispatchPolicy::AllowAny("this file's failure-injection transports"),
        ),
        (
            "remanence-library/tests/quadstor_smoke.rs",
            DispatchPolicy::AllowAny(
                "hardware smoke test writing through the raw public surface; \
                 ignored by default, needs REM_QUADSTOR_DRIVE_PATH; the \
                 out-of-band-writer case is covered by write_path_trust (D4c)",
            ),
        ),
        (
            "remanence-chaos/src/lib.rs",
            DispatchPolicy::Exact {
                execute_out: 5,
                execute_none: 17,
                why: "fault-injection wrapper forwards to a transport owned by handles; \
                      lost-response tests dispatch only to in-memory ModelTransport",
            },
        ),
        (
            "remanence-chaos/tests/durability.rs",
            DispatchPolicy::Exact {
                execute_out: 9,
                execute_none: 9,
                why: "durability tests dispatch only to in-memory ModelTransport",
            },
        ),
        (
            "remanence-api/src/write_owner/acceptance_finalization.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) finalization crash and lost-response forwarder uses only in-memory ModelTransport",
            },
        ),
        (
            "remanence-api/src/write_owner/u8_13_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "Early-warning test forwarder uses only in-memory ModelTransport",
            },
        ),
        (
            "remanence-api/src/write_owner/durability_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) crash-cut forwarder and missing-barrier control use only in-memory ModelTransport",
            },
        ),
        (
            "remanence-api/src/write_owner/plr1_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "cfg(test) LateTransport forwarder to in-memory ModelTransport only; no production dispatch",
            },
        ),
        (
            "remanence-cli/tests/power_loss_reading.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "CaptureTransport test forwarder to in-memory ModelTransport only; no production dispatch",
            },
        ),
        (
            "remanence-chaos/src/model.rs",
            DispatchPolicy::Exact {
                execute_out: 13,
                // Six calls exercise the opt-in UNLOAD state and dismount pair.
                execute_none: 16,
                why: "in-memory virtual-world SgTransport model and its \
                      tests; no real device behind it",
            },
        ),
        (
            "remanence-cli/src/dev/damage_vectors.rs",
            DispatchPolicy::Exact {
                execute_out: 2,
                execute_none: 2,
                why: "the damage-vector executor's over-length and recovered-read \
                      wrappers, which forward every other command unchanged \
                      to the in-memory chaos model; it initiates nothing and \
                      has no real device behind it",
            },
        ),
        (
            "remanence-api/src/append_admission/tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "append-admission exact-sense fixture forwards only to in-memory ModelTransport; no real device",
            },
        ),
        (
            "remanence-api/tests/acceptance.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "acceptance scheduling and fault transport forwards only to in-memory ModelTransport; no hardware transport",
            },
        ),
        // P4 model-only failure and mounted-reader forwarders.
        (
            "remanence-api/src/mount_support/tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "mount crash-cut tests forward through an in-memory ModelTransport; no real device",
            },
        ),
        (
            "remanence-cli/src/pool_ops/mounted_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "mounted-reader tests forward through an in-memory ModelTransport; no real device",
            },
        ),
        (
            "remanence-cli/src/tape_read_rate.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "read-rate test transport forwards MODE SELECT and positioning to an in-memory ModelTransport; no hardware transport",
            },
        ),
        (
            "remanence-parity/src/scan/tests/forward_file_model_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "forward file tests forward MODE SELECT and positioning only to in-memory ModelTransport; no hardware transport",
            },
        ),
        (
            "remanence-api/tests/characterisation_sessions.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "boundary-test forwarder injects recorded outcomes into in-memory ModelTransport; no real device",
            },
        ),
        (
            "remanence-cli/tests/characterisation_standalone.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 2,
                why: "standalone boundary-test forwarder uses only in-memory ModelTransport and FixtureTransport; no real device",
            },
        ),
        (
            "remanence-library/src/handle/tape_io/completion_evidence_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 1,
                execute_none: 1,
                why: "completion-evidence tests forward only to FixtureTransport; no device I/O",
            },
        ),
        (
            "remanence-library/src/handle/changer_evidence_tests.rs",
            DispatchPolicy::Exact {
                execute_out: 2,
                execute_none: 2,
                why: "cfg(test) FailOpcode and FailConfirmation forwarders to FixtureTransport \
                      and the test handle's own fixture transport and inventory only; no device I/O",
            },
        ),
        // Frozen P1 model-only fault-injection forwarders.
        ("remanence-api/tests/oracle_standalone_mount.rs", DispatchPolicy::Exact { execute_out: 1, execute_none: 2, why: "P1 model fault-injection forwarder" }),
        ("remanence-cli/tests/standalone_dispatch.rs", DispatchPolicy::Exact { execute_out: 2, execute_none: 2, why: "integration model and source-mutation transport forwarders; no production dispatch" }),
        ("remanence-cli/tests/oracle_standalone_cli.rs", DispatchPolicy::Exact { execute_out: 1, execute_none: 2, why: "P1 model fault-injection forwarder" }),
    ];

    let mut rust_files = Vec::new();
    collect_rust_files(crates_root, &mut rust_files);
    assert!(
        rust_files.len() > 100,
        "audit walked implausibly few files ({}); wrong root?",
        rust_files.len()
    );

    let mut violations = Vec::new();
    for path in &rust_files {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("audit failed to read {}: {e}", path.display()));
        let out_count = count_occurrences(&text, ".execute_out(");
        let none_count = count_occurrences(&text, ".execute_none(");
        if out_count == 0 && none_count == 0 {
            continue;
        }
        let normalized = path.to_string_lossy().replace('\\', "/");
        match policies
            .iter()
            .find(|(suffix, _)| normalized.ends_with(suffix))
        {
            Some((_, DispatchPolicy::AllowAny(why))) => {
                assert!(
                    !why.is_empty(),
                    "every allowlisted dispatch file needs a recorded justification"
                );
            }
            Some((
                suffix,
                DispatchPolicy::Exact {
                    execute_out,
                    execute_none,
                    why,
                },
            )) => {
                if out_count != *execute_out || none_count != *execute_none {
                    violations.push(format!(
                        "{suffix}: expected exactly {execute_out} `.execute_out(` and \
                         {execute_none} `.execute_none(` ({why}); found {out_count} and \
                         {none_count} — a write-direction dispatch site changed; route it \
                         through the media gate or update this audit deliberately"
                    ));
                }
            }
            None => {
                violations.push(format!(
                    "{normalized}: {out_count} `.execute_out(` / {none_count} `.execute_none(` \
                     outside the sanctioned dispatch files — every write-direction transport \
                     call must go through MediaFencedTransport::dispatch_media_cdb"
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "write-direction dispatch outside the media gate:\n{}",
        violations.join("\n")
    );
}

fn collect_rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // Skip build output; everything else under crates/ is
            // source (src/, tests/, benches/, examples/).
            if path.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn count_occurrences(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

#[test]
fn fixed_ili_information_is_signed_and_only_current_data_sense() {
    for (response, key, expected) in [
        (0x70, 0, Some(-42)),
        (0x70, 1, Some(-42)),
        (0x71, 0, None),
        (0x70, 8, None),
        (0x70, 6, None),
    ] {
        let mut sense = vec![0; 18];
        sense[0] = response | 0x80;
        sense[2] = key | 0x20;
        sense[3..7].copy_from_slice(&(-42i32).to_be_bytes());
        sense[7] = 10;
        assert_eq!(super::ili_signed_information(&sense), expected);
    }
}

/// Evidence observer used to pin the request/settlement boundary independently
/// from the handle's later position proof and error mapping.
type DispatchEvent = (Vec<u8>, Option<usize>, Option<bool>);

#[derive(Clone, Default)]
struct DispatchEvidence {
    events: std::sync::Arc<std::sync::Mutex<Vec<DispatchEvent>>>,
    refuse: bool,
}
impl super::MediaDispatchObserver for DispatchEvidence {
    fn dispatching(&mut self, cdb: &[u8], data: Option<&[u8]>) -> Result<(), TapeIoError> {
        if self.refuse {
            return Err(crate::TapeIoError::new(
                crate::TapeIoErrorKind::OperationFailed("tail evidence unavailable".into()),
            ));
        }
        self.events
            .lock()
            .unwrap()
            .push((cdb.to_vec(), data.map(<[u8]>::len), None));
        Ok(())
    }
    fn settled(&mut self, cdb: &[u8], result: &Result<Option<TransferOutcome>, ScsiError>) {
        self.events
            .lock()
            .unwrap()
            .push((cdb.to_vec(), None, Some(result.is_ok())));
    }
}

#[test]
fn dispatch_evidence_covers_every_writer_and_barrier_route() {
    for route in 0..8 {
        let (mut drive, _, log) = fenced_drive(4);
        let evidence = DispatchEvidence::default();
        drive.set_media_dispatch_observer(Some(Box::new(evidence.clone())));
        let bytes = vec![0x55; 512];
        match route {
            0 => {
                drive.write_block(&bytes).unwrap();
            }
            1 => {
                drive.write_block_unpositioned(&bytes).unwrap();
            }
            2 => {
                drive.write_block_batch(&bytes, 512).unwrap();
            }
            3 => {
                drive
                    .write_block_batch_pipelined(&bytes, 512, &read_write::build_write_fixed_cdb(1))
                    .unwrap();
            }
            4 => {
                drive.write_filemarks(1).unwrap();
            }
            5 => {
                drive.write_filemarks_immediate(1).unwrap();
            }
            6 => {
                drive.write_filemarks_pipelined(1).unwrap();
            }
            7 => {
                drive.write_filemarks(0).unwrap();
            }
            _ => unreachable!(),
        }
        let events = evidence.events.lock().unwrap();
        assert_eq!(events.len(), 2, "route {route}");
        assert_eq!(events[0].0, events[1].0);
        assert_eq!(events[0].1, (route < 4).then_some(512));
        assert_eq!(events[0].2, None);
        assert_eq!(events[1].2, Some(true));
        assert_eq!(opcode_count(&log, if route < 4 { 0x0a } else { 0x10 }), 1);
        assert_eq!(drive.media_write_dispatch_count(), 1);
    }
}

#[test]
fn dispatch_evidence_refusal_precedes_transport_and_detach_stops_observation() {
    let (mut drive, _, log) = fenced_drive(0);
    let evidence = DispatchEvidence {
        refuse: true,
        ..Default::default()
    };
    drive.set_media_dispatch_observer(Some(Box::new(evidence.clone())));
    assert!(drive
        .write_block_unpositioned(&[0; 64])
        .unwrap_err()
        .to_string()
        .contains("tail evidence unavailable"));
    assert_eq!(opcode_count(&log, 0x0a), 0);
    assert_eq!(drive.media_write_dispatch_count(), 0);
    assert!(evidence.events.lock().unwrap().is_empty());
    drive.set_media_dispatch_observer(None);
    drive.write_block_unpositioned(&[0; 64]).unwrap();
    assert_eq!(opcode_count(&log, 0x0a), 1);
    assert!(evidence.events.lock().unwrap().is_empty());
}

/// Complete the fixture command, then lose its response. The evidence must
/// report uncertainty even though the command reached the underlying transport.
struct LostDispatchResponse<T>(T);
impl<T: SgTransport> SgTransport for LostDispatchResponse<T> {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.0.execute_in(cdb, buf)
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.0.execute_out(cdb, buf)?;
        Err(ScsiError::Io(std::io::Error::other(
            "completed response lost",
        )))
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.0.execute_none(cdb)?;
        Err(ScsiError::Io(std::io::Error::other(
            "completed response lost",
        )))
    }
}

#[test]
fn dispatch_evidence_preserves_lost_block_filemark_and_barrier_responses() {
    for route in 0..3 {
        let (transport, log) = RecordingTransport::new(seeded_fixture(2));
        let (mut drive, _) = fenced_drive_over(Box::new(LostDispatchResponse(transport)));
        let evidence = DispatchEvidence::default();
        drive.set_media_dispatch_observer(Some(Box::new(evidence.clone())));
        let result = match route {
            0 => drive.write_block_unpositioned(&[0; 64]).map(|_| ()),
            1 => drive.write_filemarks_immediate(1),
            _ => drive.write_filemarks(0).map(|_| ()),
        };
        assert!(result.is_err());
        let events = evidence.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].2, None);
        assert_eq!(events[1].2, Some(false));
        assert_eq!(opcode_count(&log, if route == 0 { 0x0a } else { 0x10 }), 1);
    }
}

/// PLR-2bG: exercise the recovery capability through the handle and real gate.
mod recovery_permit_tests {
    use super::*;
    use crate::TapeIoErrorKind;

    struct Proof([u8; 16], u32, u64, u64);
    // SAFETY: test-only capability for the fixture's explicitly scripted boundary.
    #[cfg(test)]
    unsafe impl crate::RecoveryWriteProof for Proof {
        fn into_recovery_boundary(self) -> ([u8; 16], u32, u64, u64) {
            (self.0, self.1, self.2, self.3)
        }
    }
    // SAFETY: test-only append proof for the same immediately observed fixture position.
    #[cfg(test)]
    unsafe impl crate::AppendBoundaryProof for Proof {
        fn into_boundary(self) -> ([u8; 16], u32, u64, u64) {
            (self.0, self.1, self.2, self.3)
        }
    }

    /// Prove the scripted position before handing its test capability to the installer.
    fn arm(drive: &mut DriveHandle) {
        let position = drive.position().unwrap();
        drive
            .install_recovery_permit(Proof(
                [7; 16],
                position.partition,
                position.lba,
                drive.identity_generation(),
            ))
            .unwrap();
        assert!(drive.transport.recovery_permit().is_some());
    }

    fn assert_invalid(error: TapeIoError, expected: &str) {
        match error.kind {
            TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(message)) => {
                assert_eq!(message, expected);
            }
            other => panic!("expected InvalidRequest(InvalidInput({expected:?})), got {other:?}"),
        }
    }

    fn assert_identity(error: TapeIoError, proved: u64, current: u64) {
        match error.kind {
            TapeIoErrorKind::IdentityInvalidated {
                proved: actual,
                current: now,
            } => {
                assert_eq!(actual, proved);
                assert_eq!(now, current);
            }
            other => panic!("expected IdentityInvalidated, got {other:?}"),
        }
    }

    /// Inject exactly one no-data answer while retaining fixture discovery and RP.
    struct FailNone {
        inner: FixtureTransport,
        opcode: u8,
        error: Option<ScsiError>,
    }
    impl SgTransport for FailNone {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_in(cdb, buf)
        }
        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_out(cdb, buf)
        }
        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            if cdb.first() == Some(&self.opcode) {
                if let Some(error) = self.error.take() {
                    return Err(error);
                }
            }
            self.inner.execute_none(cdb)
        }
    }

    const SHAPE_REFUSAL: &str =
        "media-dispatch gate refused a media-modifying CDB while a recovery permit is armed";

    /// P1: all other media shapes refuse before any epoch; config and motion retain the permit.
    #[test]
    fn p1_refused_shapes() {
        let (mut drive, control, log) = fenced_drive(8);
        arm(&mut drive);
        let armed = drive.transport.recovery_permit();
        for shape in 0..7 {
            if shape > 0 {
                drive.position().unwrap();
            }
            let error = match shape {
                0 => drive.write_block(&[0; 64]).unwrap_err(),
                1 => drive.write_block_batch(&[0; 512], 512).unwrap_err(),
                2 => drive
                    .write_block_batch_pipelined(
                        &[0; 512],
                        512,
                        &read_write::build_write_fixed_cdb(1),
                    )
                    .unwrap_err(),
                3 => drive.write_filemarks_immediate(1).unwrap_err(),
                4 => drive.write_filemarks(0).unwrap_err(),
                5 => drive.write_filemarks(2).unwrap_err(),
                _ => drive.write_block_unpositioned(&[0; 64]).unwrap_err(),
            };
            assert_invalid(error, SHAPE_REFUSAL);
            assert_eq!(opcode_count(&log, 0x0A), 0);
            assert_eq!(opcode_count(&log, 0x10), 0);
            assert_eq!(control.fence_transactions(), 0);
            assert_eq!(drive.transport.recovery_permit(), armed);
            if shape == 0 {
                assert!(drive.known_position().is_none());
            }
        }
        for cdb in [[0x10, 2, 0, 0, 1, 0], [0x10, 0, 0, 0, 1, 1]] {
            let error = drive.transport.dispatch_media_none(&cdb).unwrap_err();
            match error {
                super::super::media_gate::MediaDispatchError::NotDispatched(error) => {
                    assert_invalid(error, SHAPE_REFUSAL);
                }
                other => panic!("expected pre-dispatch shape refusal, got {other:?}"),
            }
            assert_eq!(opcode_count(&log, 0x10), 0);
            assert_eq!(control.fence_transactions(), 0);
            assert_eq!(drive.transport.recovery_permit(), armed);
        }
        drive
            .write_config(TapeConfig {
                density_code: None,
                block_size: BlockSize::Variable,
                compression: false,
                max_block_size_bytes: 0,
                write_protected: false,
                worm: WormMediaState::NotWorm,
            })
            .unwrap();
        assert_eq!(
            drive.transport.recovery_permit(),
            armed,
            "config stays armed"
        );
        assert_eq!(opcode_count(&log, 0x15), 1);
        drive.rewind().unwrap();
        assert_eq!(
            drive.transport.recovery_permit(),
            armed,
            "REWIND stays armed"
        );
        assert_eq!(opcode_count(&log, 0x01), 1);
        assert_eq!(control.fence_transactions(), 0);
        drive.clear_append_admission();
        drive.install_media_write_fence(Box::new(control));
        assert_eq!(drive.transport.recovery_permit(), armed);
    }

    /// P3: a failed durable fence retains the capability for the retry.
    #[test]
    fn p3_fence_failure() {
        let (mut drive, control, log) = fenced_drive(2);
        arm(&mut drive);
        control.fail_fence("recovery test fence unavailable");
        let error = drive.write_filemarks(1).unwrap_err();
        assert!(
            matches!(error.kind, TapeIoErrorKind::WriteFenceNotDurable(ref e)
            if e.reason() == "recovery test fence unavailable")
        );
        assert_eq!(opcode_count(&log, 0x10), 0);
        assert!(
            drive.transport.recovery_permit().is_some(),
            "fence refusal stays armed"
        );
        control.clear_fence_failure();
        drive.write_filemarks(1).unwrap();
        assert_eq!(opcode_count(&log, 0x10), 1);
        assert_eq!(control.fence_transactions(), 1);
        assert!(drive.transport.recovery_permit().is_none());
    }

    /// P4: Good consumes once, restoring the ordinary write surface.
    #[test]
    fn p4_consumed_on_good() {
        let (mut drive, control, log) = fenced_drive(3);
        arm(&mut drive);
        drive.write_filemarks(1).unwrap();
        assert_eq!(opcode_count(&log, 0x10), 1);
        assert!(drive.transport.recovery_permit().is_none());
        drive.write_block(&[0; 64]).unwrap();
        assert_eq!(opcode_count(&log, 0x0A), 1);
        assert_eq!(control.fence_transactions(), 1);
    }

    /// P5: an issued filemark consumes authority even on a medium error.
    #[test]
    fn p5_consumed_on_check_condition() {
        assert_p5_consumed_on_error(false);
    }

    /// P5/U2: the transport's host-capacity refusal has no permit restore path.
    #[test]
    fn p5_consumed_on_host_capacity_refusal() {
        assert_p5_consumed_on_error(true);
    }

    fn assert_p5_consumed_on_error(host_refusal: bool) {
        let transport = FailNone {
            inner: seeded_fixture(1),
            opcode: 0x10,
            error: Some(if host_refusal {
                ScsiError::HostCapacityRefused("recovery test capacity")
            } else {
                ScsiError::CheckCondition {
                    sense: fixed_sense(3, 0x0c, 0),
                    bytes_transferred: 0,
                }
            }),
        };
        let (recording, log) = RecordingTransport::new(transport);
        let (mut drive, control) = fenced_drive_over(Box::new(recording));
        arm(&mut drive);
        let error = drive.write_filemarks(1).unwrap_err();
        if host_refusal {
            assert!(matches!(
                error.kind,
                TapeIoErrorKind::InvalidRequest(ScsiError::HostCapacityRefused(
                    "recovery test capacity"
                ))
            ));
        } else {
            assert!(matches!(error.kind, TapeIoErrorKind::CheckCondition(
                    ScsiError::CheckCondition { ref sense, bytes_transferred: 0 })
                    if *sense == fixed_sense(3, 0x0c, 0)));
        }
        assert_eq!(opcode_count(&log, 0x10), 1);
        assert!(
            drive.transport.recovery_permit().is_none(),
            "inner error consumes: host={host_refusal}"
        );
        assert_eq!(drive.media_write_dispatch_count(), u64::from(!host_refusal));
        assert_eq!(control.fence_transactions(), 1);
    }

    /// P6: append and recovery capabilities exclude one another on success only.
    #[test]
    fn p6_append_exclusion() {
        let (mut drive, _, _) = fenced_drive(1);
        arm(&mut drive);
        let generation = drive.identity_generation();
        let session = drive
            .install_append_admission(Proof([7; 16], 0, 0, generation))
            .unwrap();
        assert!(
            drive.transport.recovery_permit().is_none(),
            "append disarms recovery"
        );
        drive.check_append_admission().unwrap();
        drive
            .install_recovery_permit(Proof([7; 16], 0, 0, generation))
            .unwrap();
        let error = drive.check_append_admission().unwrap_err();
        assert!(
            matches!(error.kind, TapeIoErrorKind::OperationFailed(ref message)
            if message == "media write refused: missing append admission")
        );
        assert!(drive.transport.recovery_permit().is_some());
        drop(session);
    }

    /// P7: admitted UNLOAD and a reset attention on REWIND both end the permit's load.
    #[test]
    fn p7_load_boundaries() {
        let transport = FailNone {
            inner: seeded_fixture(2),
            opcode: 0x01,
            error: Some(ScsiError::CheckCondition {
                sense: fixed_sense(6, 0x29, 0),
                bytes_transferred: 0,
            }),
        };
        let (recording, log) = RecordingTransport::new(transport);
        let (mut drive, _) = fenced_drive_over(Box::new(recording));
        arm(&mut drive);
        drive.unload().unwrap();
        assert!(
            drive.transport.recovery_permit().is_none(),
            "UNLOAD disarms"
        );
        drive
            .bind_identity_generation(drive.identity_generation())
            .unwrap();
        arm(&mut drive);
        let error = drive.rewind().unwrap_err();
        assert!(
            matches!(error.kind, TapeIoErrorKind::StateInvalidatingReset(
            ScsiError::CheckCondition { ref sense, bytes_transferred: 0 }) if *sense == fixed_sense(6, 0x29, 0))
        );
        assert!(
            drive.transport.recovery_permit().is_none(),
            "reset REWIND disarms"
        );
        assert_eq!(opcode_count(&log, 0x1b), 1);
        assert_eq!(opcode_count(&log, 0x01), 1);
    }

    /// P8: TUR attention alone invalidates identity but retains the armed permit.
    #[test]
    fn p8_identity_loss_keeps_permit() {
        for asc in [0x28, 0x29] {
            let transport = FailNone {
                inner: seeded_fixture(2),
                opcode: 0,
                error: Some(ScsiError::CheckCondition {
                    sense: fixed_sense(6, asc, 0),
                    bytes_transferred: 0,
                }),
            };
            let (recording, log) = RecordingTransport::new(transport);
            let (mut drive, control) = fenced_drive_over(Box::new(recording));
            arm(&mut drive);
            let armed = drive.transport.recovery_permit();
            let generation = drive.identity_generation();
            let error = drive.test_unit_ready().unwrap_err();
            match (asc, &error.kind) {
                (
                    0x28,
                    TapeIoErrorKind::CheckCondition(ScsiError::CheckCondition {
                        sense,
                        bytes_transferred: 0,
                    }),
                )
                | (
                    0x29,
                    TapeIoErrorKind::StateInvalidatingReset(ScsiError::CheckCondition {
                        sense,
                        bytes_transferred: 0,
                    }),
                ) => {
                    assert_eq!(*sense, fixed_sense(6, asc, 0));
                }
                _ => panic!("unexpected TUR attention error: {error:?}"),
            }
            assert_eq!(
                drive.transport.recovery_permit(),
                armed,
                "TUR attention stays armed"
            );
            // Re-observe the position without rebinding write identity. This also
            // keeps the subsequent position guard from masking the identity refusal.
            drive.position().unwrap();
            let error = drive.write_filemarks(1).unwrap_err();
            assert_identity(error, generation, drive.identity_generation());
            assert_eq!(opcode_count(&log, 0x10), 0);
            assert_eq!(control.fence_transactions(), 0);
            assert_eq!(drive.transport.recovery_permit(), armed);
        }
    }

    /// P9: rebinding writes cannot refresh an older permit's generation (U3).
    #[test]
    fn p9_stale_generation() {
        let (mut drive, control, log) = fenced_drive(3);
        arm(&mut drive);
        let armed = drive.transport.recovery_permit();
        let generation = drive.identity_generation();
        drive.transport.invalidate_identity();
        drive
            .bind_identity_generation(drive.identity_generation())
            .unwrap();
        drive.position().unwrap();
        let error = drive.write_filemarks(1).unwrap_err();
        assert_identity(error, generation, drive.identity_generation());
        assert_eq!(opcode_count(&log, 0x10), 0);
        assert_eq!(control.fence_transactions(), 0);
        assert_eq!(drive.transport.recovery_permit(), armed);
    }

    /// D: installer refusals retain append authority; successful installs replace recovery authority.
    #[test]
    fn d_installer_checks_and_replaces() {
        /// Compare the entire installed proof and watermark, plus the session's identity.
        fn assert_kept_admission(
            drive: &DriveHandle,
            saved: &Option<(super::super::AppendProof, u64, std::sync::Weak<()>)>,
        ) {
            match (saved, &drive.append_admission) {
                (Some((before, watermark, session)), Some((after, current_watermark, current))) => {
                    assert_eq!(after.position_proved, before.position_proved);
                    assert_eq!(after.tape_uuid, before.tape_uuid);
                    assert_eq!(after.partition, before.partition);
                    assert_eq!(after.lba, before.lba);
                    assert_eq!(after.identity_generation, before.identity_generation);
                    assert_eq!(current_watermark, watermark);
                    assert!(current.ptr_eq(session));
                }
                (None, None) => {}
                _ => panic!("installer refusal changed the installed append admission"),
            }
        }

        let fixture = seeded_fixture(1).with_responses([
            rp_long_response(0x04, 0, 0),
            rp_long_response(0, 0, 0),
            rp_long_response(0x04, 0, 0),
            rp_long_response(0, 0, 0),
        ]);
        let (recording, log) = RecordingTransport::new(fixture);
        let (mut drive, _) = fenced_drive_over(Box::new(recording));
        drive.position().unwrap();
        let old = drive.identity_generation();
        // A real LONU report invalidates identity; re-observe before admitting append.
        assert!(
            drive
                .position_report()
                .unwrap()
                .logical_object_number_unknown
        );
        assert!(drive.identity_generation() > old);
        drive.position().unwrap();
        let generation = drive.identity_generation();
        let session = drive
            .install_append_admission(Proof([7; 16], 0, 0, generation))
            .unwrap();
        let saved_admission = drive.append_admission.clone();
        let error = drive
            .install_recovery_permit(Proof([7; 16], 0, 0, old))
            .unwrap_err();
        assert_identity(error, old, generation);
        assert!(drive.transport.recovery_permit().is_none());
        assert_kept_admission(&drive, &saved_admission);
        drive.check_append_admission().unwrap();
        let error = drive
            .install_recovery_permit(Proof([7; 16], 0, 0, generation + 1))
            .unwrap_err();
        assert_identity(error, generation + 1, generation);
        assert!(drive.transport.recovery_permit().is_none());
        assert_kept_admission(&drive, &saved_admission);
        drive.check_append_admission().unwrap();
        // LONU removes the known cursor; the installed admission itself remains.
        assert!(
            drive
                .position_report()
                .unwrap()
                .logical_object_number_unknown
        );
        assert!(drive.known_position().is_none());
        let saved_admission = drive.append_admission.clone();
        let admitted_generation = generation;
        let generation = drive.identity_generation();
        let error = drive
            .install_recovery_permit(Proof([7; 16], 0, 0, generation))
            .unwrap_err();
        assert!(
            matches!(error.kind, TapeIoErrorKind::OperationFailed(ref message)
            if message == "recovery permit requires a proved position")
        );
        assert!(drive.transport.recovery_permit().is_none());
        assert_kept_admission(&drive, &saved_admission);
        assert_identity(
            drive.check_append_admission().unwrap_err(),
            admitted_generation,
            generation,
        );
        drive.position().unwrap();
        // LONU made the preceding admission stale; install a current one for position refusals.
        drop(session);
        let session = drive
            .install_append_admission(Proof([7; 16], 0, 0, generation))
            .unwrap();
        let saved_admission = drive.append_admission.clone();
        for (partition, lba) in [(0, 5), (1, 0)] {
            let error = drive
                .install_recovery_permit(Proof([7; 16], partition, lba, generation))
                .unwrap_err();
            assert!(
                matches!(error.kind, TapeIoErrorKind::OperationFailed(ref message)
                if message == "recovery permit position mismatch")
            );
            assert!(drive.transport.recovery_permit().is_none());
            assert_kept_admission(&drive, &saved_admission);
            drive.check_append_admission().unwrap();
        }
        drive
            .install_recovery_permit(Proof([7; 16], 0, 0, generation))
            .unwrap();
        assert_eq!(
            drive.transport.recovery_permit(),
            Some(([7; 16], 0, 0, generation))
        );
        drive
            .install_recovery_permit(Proof([8; 16], 0, 0, generation))
            .unwrap();
        assert_eq!(
            drive.transport.recovery_permit(),
            Some(([8; 16], 0, 0, generation))
        );
        let armed = drive.transport.recovery_permit();
        let saved_admission = drive.append_admission.clone();
        let error = drive
            .install_recovery_permit(Proof([9; 16], 0, 5, generation))
            .unwrap_err();
        assert!(
            matches!(error.kind, TapeIoErrorKind::OperationFailed(ref message)
            if message == "recovery permit position mismatch")
        );
        assert_eq!(drive.transport.recovery_permit(), armed);
        assert_kept_admission(&drive, &saved_admission);
        assert!(matches!(drive.check_append_admission().unwrap_err().kind,
            TapeIoErrorKind::OperationFailed(ref message)
            if message == "media write refused: missing append admission"));
        let error = drive
            .install_append_admission(Proof([9; 16], 0, 5, generation))
            .unwrap_err();
        assert!(
            matches!(error.kind, TapeIoErrorKind::OperationFailed(ref message)
            if message == "append admission position mismatch")
        );
        assert_eq!(drive.transport.recovery_permit(), armed);
        assert_kept_admission(&drive, &saved_admission);
        assert!(matches!(drive.check_append_admission().unwrap_err().kind,
            TapeIoErrorKind::OperationFailed(ref message)
            if message == "media write refused: missing append admission"));
        assert_eq!(opcode_count(&log, 0x10), 0);
        drop(session);
    }

    /// P2: recovery writes require the exact proved position before any audit or CDB.
    #[test]
    fn p2_wrong_position() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fixture = FixtureTransport::new().with_responses([
            lto9_inquiry(),
            vpd80_response("DRV_FENCE"),
            rp_long_response(0, 0, 10),
            rp_long_response(0, 0, 15),
            rp_long_response(0, 0, 10),
            rp_long_response(0, 0, 11),
        ]);
        let (recording, log) = RecordingTransport::new(fixture);
        let (mut drive, control) = fenced_drive_over(Box::new(recording));
        arm(&mut drive);
        let armed = drive.transport.recovery_permit();
        assert_eq!(drive.position().unwrap().lba, 15);
        let events = std::sync::Arc::new(AtomicUsize::new(0));
        let captured = events.clone();
        drive.set_audit_hook(move |_| {
            captured.fetch_add(1, Ordering::SeqCst);
        });
        let commands = log.borrow().len();
        let audit_count = events.load(Ordering::SeqCst);
        let error = drive.write_filemarks(1).unwrap_err();
        assert_invalid(
            error,
            "write_filemarks: a recovery permit is armed and the drive is not at its position",
        );
        assert_eq!(opcode_count(&log, 0x10), 0);
        assert_eq!(log.borrow().len(), commands);
        assert_eq!(
            events.load(Ordering::SeqCst),
            audit_count,
            "position refusal precedes audit"
        );
        assert!(!crate::handle::lock_drive_shared(&drive.shared)
            .dirty
            .is_dirty());
        assert_eq!(control.fence_transactions(), 0);
        assert_eq!(drive.transport.recovery_permit(), armed);
        assert_eq!(drive.position().unwrap().lba, 10);
        drive.write_filemarks(1).unwrap();
        assert_eq!(opcode_count(&log, 0x10), 1);
        assert!(drive.transport.recovery_permit().is_none());
        assert_eq!(control.fence_transactions(), 1);
    }

    /// A failed motion must force a device position before the armed filemark can dispatch.
    #[cfg(target_os = "linux")]
    fn assert_failed_motion_forgets_position(
        opcode: u8,
        sense: Vec<u8>,
        command: impl FnOnce(&mut DriveHandle) -> Result<(), TapeIoError>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fixture = FixtureTransport::new().with_responses([
            lto9_inquiry(),
            vpd80_response("DRV_FENCE"),
            rp_long_response(0, 0, 10),
            rp_long_response(0, 0, 10),
            rp_long_response(0, 0, 11),
        ]);
        let transport = FailNone {
            inner: fixture,
            opcode,
            error: Some(ScsiError::CheckCondition {
                sense: sense.clone(),
                bytes_transferred: 0,
            }),
        };
        let (recording, log) = RecordingTransport::new(transport);
        let (mut drive, control) = fenced_drive_over(Box::new(recording));
        arm(&mut drive);
        let armed = drive.transport.recovery_permit();
        let generation = drive.identity_generation();
        assert_eq!(drive.known_position().unwrap().lba, 10);
        let filemark_finishes = std::sync::Arc::new(AtomicUsize::new(0));
        let captured = filemark_finishes.clone();
        drive.set_audit_hook(move |event| {
            if matches!(
                event,
                crate::AuditEvent::Finished {
                    operation: crate::AuditOp::TapeWriteFilemarks { .. },
                    ..
                }
            ) {
                captured.fetch_add(1, Ordering::SeqCst);
            }
        });
        let error = command(&mut drive).unwrap_err();
        assert!(matches!(error.kind, TapeIoErrorKind::CheckCondition(
            ScsiError::CheckCondition { sense: ref actual, bytes_transferred: 0 })
            if *actual == sense));
        assert_eq!(opcode_count(&log, opcode), 1);
        let result = drive.write_filemarks(1);
        assert!(
            result.is_err(),
            "failed command must block the filemark; dispatched {} opcode 0x10 CDBs",
            opcode_count(&log, 0x10)
        );
        assert_invalid(
            result.unwrap_err(),
            "drive position is unknown after a completion-unknown transport error or reset; \
             call position(), locate(), rewind(), or space() before the next data command",
        );
        assert!(drive.known_position().is_none());
        assert_eq!(opcode_count(&log, 0x10), 0);
        assert_eq!(filemark_finishes.load(Ordering::SeqCst), 0);
        assert_eq!(control.fence_transactions(), 0);
        assert_eq!(drive.transport.recovery_permit(), armed);
        assert_eq!(drive.identity_generation(), generation);
        assert_eq!(drive.position().unwrap().lba, 10);
        drive.write_filemarks(1).unwrap();
        assert_eq!(opcode_count(&log, 0x10), 1);
        assert_eq!(filemark_finishes.load(Ordering::SeqCst), 1);
        assert_eq!(control.fence_transactions(), 1);
        assert!(drive.transport.recovery_permit().is_none());
    }

    /// T1: LOCATE past EOD can move the head despite a definite BLANK CHECK failure.
    #[cfg(target_os = "linux")]
    #[test]
    fn t1_failed_locate_forgets_position() {
        assert_failed_motion_forgets_position(0x92, fixed_sense(8, 0, 5), |drive| {
            drive.locate(15).map(|_| ())
        });
    }

    /// T2: use SPACE for the medium error; the existing forwarder injects no-data failures.
    #[cfg(target_os = "linux")]
    #[test]
    fn t2_failed_space_forgets_position() {
        assert_failed_motion_forgets_position(0x11, fixed_sense(3, 0x11, 0), |drive| {
            drive.space(1, super::super::SpaceKind::Blocks).map(|_| ())
        });
    }

    /// T5: the deferred SPACE error funnel must also forget the cached cursor.
    #[cfg(target_os = "linux")]
    #[test]
    fn t5_failed_pipelined_space_forgets_position() {
        assert_failed_motion_forgets_position(0x11, fixed_sense(3, 0x11, 0), |drive| {
            drive
                .space_pipelined(1, super::super::SpaceKind::Blocks)
                .map(|_| ())
        });
    }

    /// P10/U4: identical wire bytes on the pipelined method cannot use the permit.
    #[test]
    fn p10_pipelined_route_refused() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (mut drive, control, log) = fenced_drive(2);
        arm(&mut drive);
        let armed = drive.transport.recovery_permit();
        let events = std::sync::Arc::new(AtomicUsize::new(0));
        let captured = events.clone();
        drive.set_audit_hook(move |_| {
            captured.fetch_add(1, Ordering::SeqCst);
        });
        let commands = log.borrow().len();
        let audit_count = events.load(Ordering::SeqCst);
        let error = drive.write_filemarks_pipelined(1).unwrap_err();
        assert_invalid(
            error,
            "write_filemarks_pipelined: a recovery permit is armed",
        );
        assert_eq!(opcode_count(&log, 0x10), 0);
        assert_eq!(log.borrow().len(), commands);
        assert_eq!(
            events.load(Ordering::SeqCst),
            audit_count,
            "pipelined refusal precedes audit"
        );
        assert!(!crate::handle::lock_drive_shared(&drive.shared)
            .dirty
            .is_dirty());
        assert_eq!(control.fence_transactions(), 0);
        assert_eq!(drive.transport.recovery_permit(), armed);
        drive.write_filemarks(1).unwrap();
        assert_eq!(opcode_count(&log, 0x10), 1);
        assert!(drive.transport.recovery_permit().is_none());
        assert_eq!(control.fence_transactions(), 1);
    }
}
