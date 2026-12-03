use crate::drive_pool::tests::ReserveFreeDrive;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::Read as _;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use ciborium::value::Value as CborValue;
use remanence_aead::{RecipientPrivateKey, RecipientPublicKey};
use remanence_chaos::model::{
    DeviceRole, ModelTransport, Record as VirtualRecord, VirtualTape, VirtualWorld,
};
use remanence_format::{read_encrypted_rem_object, read_rem_tar_object};
use remanence_format_driver::{
    ArchiveEventSink, ArchiveGapCause, ArchiveGapRange, ArchiveReader, EntryCatalogSink, EntryKind,
    FileDataSink, FileId, FileStreamReport, ForeignFormatAdapter, ForeignFormatRegistry,
    FormatCapabilities, FormatDescriptor, FormatError, NormalizedEntry, ScanIntegrityBasis,
    ScanReport, SourceRequirement, StreamReport,
};
use remanence_library::scsi::{DeviceType, Inquiry};
use remanence_library::{
    BlockSink, DiscoveryReport, DriveBay, ElementLayout, IdentitySource, IePort, InstalledDrive,
    Library, Slot, TapeIoError, TapePosition, VecBlockSink, VecBlockSource, WriteBatchOutcome,
    WriteFilemarksOutcome, WriteOutcome,
};
use remanence_parity::bootstrap::{parse_bootstrap_block, write_bootstrap_block, BootstrapPayload};
use remanence_parity::{
    FileRowsKind, FileRowsReport, FileRowsState, ParityConfig, ParityScheme, SchemeId,
    TapeFileEntry, TapeFileKind,
};
use remanence_state::{
    watermark_floor_bytes, AuditActor, AuditEvent, AuditRecord, AuditSubject,
    NativeObjectFileProjectionInput, NativeObjectInstanceProjectionInput,
    NativeObjectProjectionInput, PoolSelectionPolicyName, ProvisionTapeInput, RetireTapeInput,
    SourceLayer, TapeJournalIndexInput, TapePoolProjectionInput,
    OBJECT_INSTANCE_REPRESENTATION_ENCRYPTED, OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT,
};
use remanence_stream::{restore_object_to_directory, FilesystemRestoreOptions};
use sha2::{Digest, Sha256};
use tokio_stream::StreamExt;
use tracing::dispatcher::Dispatch;
use tracing::field::{Field, Visit};
use tracing::metadata::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};

use super::*;
use crate::append_request::*;
use crate::audit_query_service::*;
use crate::catalog_conversion::*;
use crate::drive_collection::*;
use crate::live_status::*;
use crate::read_session_service::*;
use crate::startup_checkpoint::*;
use crate::startup_guard::*;
use crate::startup_media_readiness::*;
use crate::write_session_ingress::*;

#[path = "ingress_deadline_tests.rs"]
mod ingress_deadline_tests;

#[path = "refusal_tests.rs"]
pub(crate) mod refusal_tests;

const OBJECT_ID_TEXT: &str = "11111111-1111-1111-1111-111111111111";
const OPERATION_ID_TEXT: &str = "22222222-2222-2222-2222-222222222222";
const TAPE_UUID: [u8; 16] = [3u8; 16];
const POOL_WRITE_TAPE_UUID: [u8; 16] = [4u8; 16];

#[test]
fn finalization_progress_uses_wire_tag_11_not_legacy_health_tag_5() {
    use prost::Message as _;

    let encoded = pb::TapeFinalization {
        replica_progress: vec![pb::TapeIndexReplicaProgress {
            replica_ordinal: 1,
            state: pb::tape_index_replica_progress::State::TapeIndexReplicaProgressStatePending
                as i32,
            detail: String::new(),
        }],
        ..Default::default()
    }
    .encode_to_vec();
    assert_eq!(encoded.first(), Some(&0x5A), "field 11 wire key");
    assert!(!encoded.contains(&0x2A), "legacy field 5 wire key");
}

#[test]
fn optional_presence_survives_a_wire_round_trip_including_zero() {
    use prost::Message as _;

    let present = pb::TapeFinalization {
        completed_replicas: Some(0),
        edition_digest: Some(vec![0xE1; 32]),
        ..Default::default()
    };
    let decoded = pb::TapeFinalization::decode(present.encode_to_vec().as_slice())
        .expect("decode present zero");
    assert_eq!(
        decoded.completed_replicas,
        Some(0),
        "a present zero stays present"
    );
    assert_eq!(
        decoded.edition_digest.as_deref(),
        Some([0xE1; 32].as_slice())
    );
    assert_eq!(decoded.operation_id, None);
    assert_eq!(decoded.layout_digest, None);

    let absent =
        pb::TapeFinalization::decode(pb::TapeFinalization::default().encode_to_vec().as_slice())
            .expect("decode absent");
    assert_eq!(
        absent.completed_replicas, None,
        "absent stays absent, not zero"
    );

    let inventory = pb::TapeInventory {
        object_row_count: Some(0),
        ..Default::default()
    };
    let decoded =
        pb::TapeInventory::decode(inventory.encode_to_vec().as_slice()).expect("decode inventory");
    assert_eq!(decoded.object_row_count, Some(0));
    assert_eq!(decoded.structural_entry_count, None);
}

#[test]
fn finalization_projection_carries_present_zero_and_absent_automatic_operation_id() {
    use remanence_state::{
        TerminalFinalizationOutcome, TerminalFinalizationProgress, TerminalFinalizationProjection,
        TerminalFinalizationTrigger,
    };

    let projection = |trigger| TerminalFinalizationProjection {
        trigger,
        operation_id: None,
        progress: TerminalFinalizationProgress::BeforeReplicaA,
        edition_digest: [0xA1; 32],
        layout_digest: [0xA2; 32],
        completed_replicas: 0,
        outcome: TerminalFinalizationOutcome::InProgress,
    };

    // An automatic trigger has no operator operation; the column is NULL.
    let automatic = tape_finalization_to_proto(
        TAPE_UUID,
        None,
        projection(TerminalFinalizationTrigger::ReachedLowWatermark),
    );
    assert_eq!(automatic.operation_id, None);
    assert_eq!(automatic.trigger, "reached_low_watermark");
    // BeforeReplicaA is a real zero, not an unknown.
    assert_eq!(automatic.completed_replicas, Some(0));
    assert_eq!(
        automatic.edition_digest.as_deref(),
        Some([0xA1; 32].as_slice())
    );
    assert_eq!(
        automatic.layout_digest.as_deref(),
        Some([0xA2; 32].as_slice())
    );

    let operation_id = Uuid::from_u128(0xF1);
    let operator = tape_finalization_to_proto(
        TAPE_UUID,
        Some(operation_id),
        projection(TerminalFinalizationTrigger::OperatorCloseOut),
    );
    assert_eq!(
        operator.operation_id.as_deref(),
        Some(operation_id.as_bytes().as_slice())
    );
    assert_eq!(operator.completed_replicas, Some(0));
}

#[test]
fn recovery_progress_marks_only_the_replica_currently_in_flight_unknown() {
    use pb::tape_index_replica_progress::State as ReplicaState;
    use remanence_state::{
        TerminalFinalizationOutcome, TerminalFinalizationProgress, TerminalFinalizationProjection,
        TerminalFinalizationTrigger,
    };

    let cases = [
        (
            TerminalFinalizationProgress::BeforeReplicaA,
            [
                ReplicaState::TapeIndexReplicaProgressStateCompletionUnknown,
                ReplicaState::TapeIndexReplicaProgressStatePending,
                ReplicaState::TapeIndexReplicaProgressStatePending,
            ],
        ),
        (
            TerminalFinalizationProgress::AfterReplicaA,
            [
                ReplicaState::TapeIndexReplicaProgressStateBarrierProved,
                ReplicaState::TapeIndexReplicaProgressStatePending,
                ReplicaState::TapeIndexReplicaProgressStatePending,
            ],
        ),
        (
            TerminalFinalizationProgress::AfterSeparationAb,
            [
                ReplicaState::TapeIndexReplicaProgressStateBarrierProved,
                ReplicaState::TapeIndexReplicaProgressStateCompletionUnknown,
                ReplicaState::TapeIndexReplicaProgressStatePending,
            ],
        ),
        (
            TerminalFinalizationProgress::AfterReplicaB,
            [
                ReplicaState::TapeIndexReplicaProgressStateBarrierProved,
                ReplicaState::TapeIndexReplicaProgressStateBarrierProved,
                ReplicaState::TapeIndexReplicaProgressStatePending,
            ],
        ),
        (
            TerminalFinalizationProgress::AfterSeparationBc,
            [
                ReplicaState::TapeIndexReplicaProgressStateBarrierProved,
                ReplicaState::TapeIndexReplicaProgressStateBarrierProved,
                ReplicaState::TapeIndexReplicaProgressStateCompletionUnknown,
            ],
        ),
        (
            TerminalFinalizationProgress::AfterReplicaC,
            [ReplicaState::TapeIndexReplicaProgressStateBarrierProved; 3],
        ),
    ];
    for (progress, expected) in cases {
        let status = tape_finalization_to_proto(
            TAPE_UUID,
            None,
            TerminalFinalizationProjection {
                trigger: TerminalFinalizationTrigger::ReachedLowWatermark,
                operation_id: None,
                progress,
                edition_digest: [0xA1; 32],
                layout_digest: [0xA2; 32],
                completed_replicas: progress.completed_replicas(),
                outcome: TerminalFinalizationOutcome::RecoveryRequired,
            },
        );
        assert_eq!(
            status
                .replica_progress
                .iter()
                .map(|row| ReplicaState::try_from(row.state).expect("known replica progress"))
                .collect::<Vec<_>>(),
            expected,
            "{progress:?}",
        );
    }
}

#[test]
fn native_file_proto_preserves_u64_chunk_count() {
    let chunk_count = u64::from(u32::MAX) + 1;
    let record = NativeObjectFileRecord {
        object_id: OBJECT_ID_TEXT.to_string(),
        file_id: "large-file".to_string(),
        path: "large.bin".to_string(),
        size_bytes: 0,
        file_sha256: vec![0x5a; 32],
        file_digest_algorithm: "sha256".to_string(),
        first_chunk_lba: Some(0),
        chunk_count,
        mtime: Some("1234567890.123456789".into()),
        executable: None,
    };

    let proto = native_object_file_to_proto(record).expect("valid file record");

    assert_eq!(proto.chunk_count, chunk_count);
    assert_eq!(proto.mtime.as_deref(), Some("1234567890.123456789"));
}

#[test]
fn rolling_drive_rate_uses_only_the_last_five_seconds() {
    let started_at = Instant::now();
    let mut window = RollingByteWindow::new(started_at);
    window.record_at(5_000, started_at + Duration::from_secs(1));
    window.record_at(5_000, started_at + Duration::from_secs(4));

    assert_eq!(
        window.bytes_per_second_at(started_at + Duration::from_secs(5)),
        2_000
    );
    assert_eq!(
        window.bytes_per_second_at(started_at + Duration::from_millis(6_100)),
        1_000
    );
    assert_eq!(
        window.bytes_per_second_at(started_at + Duration::from_millis(9_100)),
        0
    );
}

#[test]
fn mount_age_resets_on_barcode_change_or_empty_bay() {
    let state = LiveStatusState::new(Duration::from_secs(1));
    let started_at = Instant::now();
    let mut drive = pb::Drive {
        element_address: Some(0x0100),
        loaded_tape_barcode: Some("A00001L9".to_string()),
        ..pb::Drive::default()
    };

    state.observe_mount_at("mainlib", &mut drive, started_at);
    state.observe_mount_at("mainlib", &mut drive, started_at + Duration::from_secs(83));
    assert_eq!(drive.mount_age_seconds, Some(83));

    // A different barcode is a NEW mount, seated just now: age zero, and
    // zero here is a real measurement of a real cartridge.
    drive.loaded_tape_barcode = Some("A00002L9".to_string());
    state.observe_mount_at("mainlib", &mut drive, started_at + Duration::from_secs(84));
    assert_eq!(drive.mount_age_seconds, Some(0));

    // An empty bay has no mount, so it has no age. This used to assert 0,
    // which made an empty bay indistinguishable from a cartridge that had
    // just been seated -- the two lines above and below reported the same
    // number for opposite situations.
    drive.loaded_tape_barcode = None;
    state.observe_mount_at("mainlib", &mut drive, started_at + Duration::from_secs(85));
    assert_eq!(drive.mount_age_seconds, None);
}
const SECOND_POOL_WRITE_TAPE_UUID: [u8; 16] = [5u8; 16];
const API_SESSION_BLOCK_SIZE: u32 = 256 * 1024;

fn media_readiness_record(
    operation_id: Uuid,
    library_serial: &str,
    drive_element: i64,
    drive_serial: &str,
    barcode: &str,
) -> MediaReadinessOperationRecord {
    MediaReadinessOperationRecord {
        operation_id: operation_id.to_string(),
        run_id: None,
        endpoint: remanence_state::DriveKey::new(
            library_serial,
            u16::try_from(drive_element).unwrap(),
        ),
        library_serial: Some(library_serial.to_string()),
        changer_sg: Some("/dev/sg8".to_string()),
        drive_element: Some(drive_element),
        drive_sg: Some("/dev/sg11".to_string()),
        drive_serial: Some(drive_serial.to_string()),
        barcode: Some(barcode.to_string()),
        source_slot: Some(0x03ed),
        media_generation: Some(9),
        phase: "readiness_poll".to_string(),
        state: "media_initializing".to_string(),
        dirty_scope: Some("drive+tape".to_string()),
        started_at_utc: "2026-07-06T00:00:00Z".to_string(),
        updated_at_utc: "2026-07-06T00:01:00Z".to_string(),
        deadline_at_utc: None,
        last_cdb_opcode: Some(0),
        last_sense_raw: None,
        last_sense_key: Some(2),
        last_asc: Some(4),
        last_ascq: Some(1),
        last_host_status: None,
        last_driver_status: None,
        target_status: None,
        transport_class: None,
        cancel_source: None,
        signal: None,
        evidence_path: None,
        last_error_json: None,
        quarantine_id: None,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn media_readiness_admission_helper_blocks_active_fence() {
    // Typed owner identity comes from discovery; its sense comes from a captured TUR.
    use remanence_state::library_log as lib;
    let mut root = TypedRoot::open();
    let mut index = root.catalog().write_handle();
    index
        .observe_drive(remanence_state::DriveObservationInput {
            serial: "DRV2".into(),
            identity_source: "DvcidAndInquiry".into(),
            vendor: None,
            product: None,
            firmware_rev: None,
            managed: "rem".into(),
            library_serial: Some("LIB-A".into()),
            element_address: Some(0x0002),
            observed_at_utc: None,
        })
        .expect("discovery records the owner drive");
    let planned = index
        .begin_typed_media_readiness_operation(remanence_state::MediaReadinessOperationInput {
            operation_id: Uuid::from_u128(0xabc),
            run_id: None,
            endpoint: remanence_state::DriveKey::new("LIB-A".to_string(), 0x0002),
            changer_sg: None,
            drive_sg: None,
            drive_serial: Some("DRV2".to_string()),
            barcode: Some("AOX032L9".to_string()),
            source_slot: Some(0x03ed),
            media_generation: Some(9),
            media_family: Some(LtoGen::Lto9),
            phase: "readiness_poll".to_string(),
            state: "planned".to_string(),
            dirty_scope: Some("drive+tape".to_string()),
            deadline_at_utc: None,
            evidence_path: None,
        })
        .expect("record readiness operation");
    let operation_id = Uuid::parse_str(&planned.operation_id).expect("minted owner UUID");
    let (mut drive, log) = crate::write_owner::tests::open_test_drive_with_tur_script(
        "LIB-A",
        vec![Some(crate::write_owner::tests::readiness_fixed_sense(
            2, 4, 1,
        ))],
    );
    let polled = drive.probe_media_readiness(remanence_library::MediaFamily::Lto9OrLater);
    let captured: lib::CompletionEvidence = (&polled.outcome().evidence).into();
    let transitioned = index
        .record_media_readiness_transition(remanence_state::MediaReadinessTransitionInput {
            completion_evidence: Some((&polled.outcome().evidence).into()),
            operation_id,
            phase: Some("readiness_poll".to_string()),
            state: "media_initializing".to_string(),
            dirty_scope: Some("drive+tape".to_string()),
            last_cdb_opcode: Some(0x00),
            last_sense_raw: None,
            last_sense_key: None,
            last_asc: None,
            last_ascq: None,
            last_host_status: None,
            last_driver_status: None,
            target_status: None,
            transport_class: None,
            cancel_source: None,
            signal: None,
            evidence_path: None,
            last_error_json: None,
            quarantine_id: None,
        })
        .expect("record readiness transition");
    assert_eq!(transitioned.quarantine_id, None);
    let owner_drive = index
        .get_actionable_drive_at("LIB-A", 0x0002)
        .expect("projected owner drive")
        .expect("typed discovery supplied the owner identity");
    assert_eq!(owner_drive.serial.as_deref(), Some("DRV2"));
    assert_eq!(owner_drive.last_library_serial.as_deref(), Some("LIB-A"));
    assert_eq!(owner_drive.last_element_address, Some(0x0002));
    assert_eq!(owner_drive.identity_source, "DvcidAndInquiry");

    let err = ensure_media_readiness_admitted(
        &index,
        None,
        "open session",
        "LIB-A",
        Some(0x0002),
        Some("AOX032L9"),
        false,
    )
    .expect_err("active same-drive/barcode fence must block admission");
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert!(
        err.message().contains(&format!("operation={operation_id}")),
        "{err}"
    );
    assert_eq!(
        crate::readiness_wait::ReadinessFence::from_status(&err).map(|f| f.0),
        Some(operation_id)
    );
    assert!(err.message().contains("AOX032L9"), "{err}");
    assert!(err.message().contains("media_initializing"), "{err}");
    assert!(
        err.message()
            .contains("state=media_initializing sense=02/04/01 (becoming ready)"),
        "the fence names the drive's not-ready reason: {err}"
    );

    let admitted = ensure_media_readiness_admitted(
        &index,
        None,
        "open session",
        "LIB-B",
        Some(0x0002),
        Some("AOX032L9"),
        true,
    );
    admitted.expect("different selected library is not blocked");

    // The scripted drive supplies only completion evidence; DRV2 owns LIB-A/0x0002.
    drop(drive);
    drop(log);
    drop(index);
    root.release();
    let received = t1_checked_received(root.paths(), root.library_uuid);
    let observations: Vec<_> = received
        .iter()
        .filter_map(|(record, receipt)| {
            record
                .readiness_observation()
                .filter(|value| value.operation == *operation_id.as_bytes())
                .map(|value| (value, receipt))
        })
        .collect();
    assert_eq!(observations.len(), 2);
    let (predecessor, predecessor_receipt) = observations[0];
    assert_eq!(predecessor.state, lib::ReadinessState::Planned);
    assert_eq!(predecessor.previous, None);
    let (successor, _) = observations[1];
    assert_eq!(successor.state, lib::ReadinessState::MediaInitializing);
    assert_eq!(
        successor.previous,
        Some(lib::DecisionRef {
            sequence: predecessor_receipt.sequence,
            record_uuid: predecessor_receipt.record_uuid,
        })
    );
    assert_eq!(successor.evidence.as_ref(), Some(&captured));
    assert_eq!(successor.media, Some(lib::MediumFamily::Lto(LtoGen::Lto9)));
}

#[test]
fn startup_readiness_plan_requires_verified_drive_and_barcode() {
    let mut library = test_library("LIB-A");
    library.drive_bays[0].loaded = true;
    library.drive_bays[0].loaded_tape = Some("AOX032L9".to_string());
    let operation_id = Uuid::from_u128(0xabc);
    let record = media_readiness_record(operation_id, "LIB-A", 1, "8031BDC7D1", "AOX032L9");

    match startup_media_readiness_probe_plan(&record, &library, operation_id) {
        StartupReadinessPlan::Probe {
            drive_element,
            family,
            ..
        } => {
            assert_eq!(drive_element, 1);
            assert_eq!(family, remanence_library::MediaFamily::Lto9OrLater);
        }
        StartupReadinessPlan::KeepFenced { transition } => {
            panic!("expected probe plan, got fenced transition {transition:?}");
        }
    }

    library.drive_bays[0].loaded_tape = Some("OTHERL9".to_string());
    match startup_media_readiness_probe_plan(&record, &library, operation_id) {
        StartupReadinessPlan::KeepFenced { transition } => {
            assert_eq!(transition.state, "aborted_unknown");
            assert_eq!(
                transition.dirty_scope.as_deref(),
                Some("selected-library-snapshot")
            );
            assert!(
                transition
                    .last_error_json
                    .as_deref()
                    .unwrap_or_default()
                    .contains("expected barcode AOX032L9"),
                "{transition:?}"
            );
        }
        StartupReadinessPlan::Probe { .. } => panic!("barcode mismatch must not probe TUR"),
    }

    let mut missing_barcode =
        media_readiness_record(operation_id, "LIB-A", 1, "8031BDC7D1", "AOX032L9");
    missing_barcode.barcode = None;
    library.drive_bays[0].loaded_tape = Some("AOX032L9".to_string());
    match startup_media_readiness_probe_plan(&missing_barcode, &library, operation_id) {
        StartupReadinessPlan::KeepFenced { transition } => {
            assert_eq!(transition.state, "aborted_unknown");
            assert!(
                transition
                    .last_error_json
                    .as_deref()
                    .unwrap_or_default()
                    .contains("no barcode"),
                "{transition:?}"
            );
        }
        StartupReadinessPlan::Probe { .. } => {
            panic!("missing barcode must remain fenced without TUR")
        }
    }
}

#[test]
fn startup_readiness_plan_preserves_release_required_prior_state() {
    let mut library = test_library("LIB-A");
    library.drive_bays[0].loaded = true;
    library.drive_bays[0].loaded_tape = Some("AOX032L9".to_string());
    let operation_id = Uuid::from_u128(0xabc);
    let mut record = media_readiness_record(operation_id, "LIB-A", 1, "8031BDC7D1", "AOX032L9");
    record.state = "transport_unknown".to_string();
    record.dirty_scope = Some("selected-library-snapshot".to_string());
    record.last_error_json = Some("{\"detail\":\"DID_TIME_OUT\"}".to_string());
    record.quarantine_id = Some("mrq-existing".to_string());

    match startup_media_readiness_probe_plan(&record, &library, operation_id) {
        StartupReadinessPlan::KeepFenced { transition } => {
            assert_eq!(
                transition.phase.as_deref(),
                Some("startup_reconcile_requires_release")
            );
            assert_eq!(transition.state, "transport_unknown");
            assert_eq!(
                transition.dirty_scope.as_deref(),
                Some("selected-library-snapshot")
            );
            assert_eq!(transition.quarantine_id.as_deref(), Some("mrq-existing"));
            assert!(
                transition
                    .last_error_json
                    .as_deref()
                    .unwrap_or_default()
                    .contains("requires operator release"),
                "{transition:?}"
            );
        }
        StartupReadinessPlan::Probe { .. } => {
            panic!("release-required prior state must not be cleared by startup TUR")
        }
    }
}

#[test]
fn startup_readiness_probe_transition_clears_ready_and_keeps_initializing_fenced() {
    let operation_id = Uuid::from_u128(0xabc);
    let ready = startup_media_readiness_probe_transition(
        operation_id,
        &remanence_library::MediaReadiness::new(remanence_library::MediaReadinessKind::Ready),
    );
    assert_eq!(ready.phase.as_deref(), Some("startup_reconcile_tur"));
    assert_eq!(ready.state, "ready");
    assert_eq!(ready.dirty_scope.as_deref(), Some("none"));
    assert_eq!(ready.quarantine_id, None);

    let initializing = startup_media_readiness_probe_transition(
        operation_id,
        &remanence_library::MediaReadiness::new(
            remanence_library::MediaReadinessKind::BecomingReady {
                ascq: 0x01,
                media_initializing: true,
            },
        ),
    );
    assert_eq!(initializing.state, "media_initializing");
    assert_eq!(initializing.dirty_scope.as_deref(), Some("drive+tape"));
    assert_eq!(initializing.last_sense_key, Some(0x02));
    assert_eq!(initializing.last_asc, Some(0x04));
    assert_eq!(initializing.last_ascq, Some(0x01));
    assert_eq!(initializing.quarantine_id, None);

    let transport = startup_media_readiness_probe_transition(
        operation_id,
        &remanence_library::MediaReadiness::new(
            remanence_library::MediaReadinessKind::TransportUnknown {
                detail: "DID_TIME_OUT".to_string(),
            },
        ),
    );
    assert_eq!(transport.state, "transport_unknown");
    assert_eq!(
        transport.quarantine_id.as_deref(),
        Some("mrq-00000000-0000-0000-0000-000000000abc")
    );
    assert_eq!(transport.transport_class.as_deref(), Some("unknown"));
}

struct WarningCaptureSubscriber {
    messages: Arc<Mutex<Vec<String>>>,
    next_span_id: AtomicU64,
}

impl WarningCaptureSubscriber {
    fn new(messages: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            messages,
            next_span_id: AtomicU64::new(1),
        }
    }
}

struct WarningMessageVisitor {
    message: Option<String>,
}

impl WarningMessageVisitor {
    fn new() -> Self {
        Self { message: None }
    }
}

impl Visit for WarningMessageVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        }
    }
}

impl Subscriber for WarningCaptureSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }

    fn new_span(&self, _attrs: &Attributes<'_>) -> Id {
        Id::from_u64(self.next_span_id.fetch_add(1, AtomicOrdering::Relaxed))
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if *event.metadata().level() > tracing::Level::WARN {
            return;
        }
        let mut visitor = WarningMessageVisitor::new();
        event.record(&mut visitor);
        if let Some(message) = visitor.message {
            self.messages
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(message);
        }
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}

    fn register_callsite(
        &self,
        _metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        // This subscriber is installed only as a thread-local default.  A
        // process-wide `never` cache can otherwise suppress INFO callsites in
        // concurrently running tests that install their own local subscriber.
        tracing::subscriber::Interest::sometimes()
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        None
    }
}

/// A silent dispatcher that keeps tracing's single-dispatcher shortcut off during captures.
struct LogCaptureAnchor;

impl Subscriber for LogCaptureAnchor {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        false
    }

    fn new_span(&self, _attrs: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, _event: &Event<'_>) {}

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}

    fn register_callsite(
        &self,
        _metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::never()
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::OFF)
    }
}

/// Keep a second dispatcher alive for all test captures without installing a default.
pub(crate) fn ensure_log_capture_anchor() {
    static ANCHOR: std::sync::OnceLock<Dispatch> = std::sync::OnceLock::new();
    ANCHOR.get_or_init(|| Dispatch::new(LogCaptureAnchor));
}

pub(crate) fn capture_warnings<F>(f: F) -> Vec<String>
where
    F: FnOnce(),
{
    let messages = Arc::new(Mutex::new(Vec::new()));
    let subscriber = WarningCaptureSubscriber::new(Arc::clone(&messages));
    ensure_log_capture_anchor();
    tracing::dispatcher::with_default(&Dispatch::new(subscriber), f);
    let mut captured = messages.lock().expect("warning capture mutex not poisoned");
    std::mem::take(&mut *captured)
}

/// A fresh callsite first reached without a subscriber still delivers to its capture.
#[test]
fn warning_capture_keeps_event_after_other_thread_registers_callsite() {
    fn emit_probe_warning() {
        tracing::warn!("A1b warning capture fresh-callsite probe");
    }

    let messages = capture_warnings(|| {
        std::thread::spawn(emit_probe_warning).join().unwrap();
        emit_probe_warning();
    });
    assert_eq!(messages.len(), 1, "capture keeps its own warning");
    assert_eq!(messages[0], "A1b warning capture fresh-callsite probe");
}

fn test_index() -> CatalogIndex {
    let dir = std::env::temp_dir().join(format!("remanence-api-{}", Uuid::new_v4()));
    remanence_state::projector::open(dir.join("state.sqlite"))
        .map(|catalog| catalog.write_handle())
        .expect("open test index")
}

/// Keep the authority root alive alongside its attached projection writer.
fn typed_index() -> (TypedRoot, CatalogIndex) {
    let typed = TypedRoot::open();
    let index = typed.catalog().write_handle();
    (typed, index)
}

/// Service fixtures retain the owner and use the runtime's native tape directory.
fn typed_state(typed: TypedRoot) -> (TypedRoot, ApiState) {
    let mut state = typed.api_state();
    state.checkpoint_journal_dir = Arc::new(
        state
            .catalog
            .library_runtime()
            .expect("typed fixture runtime")
            .manifest()
            .tape_root()
            .to_path_buf(),
    );
    (typed, state)
}

/// The spool stays separate from authority storage, including missing-path fixtures.
fn typed_state_with_spool(spool_dir: PathBuf, budget_bytes: u64) -> (TypedRoot, ApiState) {
    let (typed, mut state) = typed_state(TypedRoot::open());
    state.spool_dir = Some(Arc::new(spool_dir));
    state.spool_budget_bytes = Some(budget_bytes);
    state.io_memory =
        crate::io_memory::IoMemoryReservation::new(budget_bytes).expect("test I/O memory ceiling");
    (typed, state)
}

fn temp_dir(prefix: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn recipient_pair(first_epoch: u8) -> (RecipientPrivateKey, Vec<RecipientPublicKey>) {
    let primary = RecipientPrivateKey::new(
        [first_epoch; 16],
        format!("archive-{first_epoch:02x}"),
        [first_epoch.wrapping_add(1); 32],
    )
    .expect("primary recipient key");
    let recovery_epoch = first_epoch.wrapping_add(1);
    let recovery = RecipientPrivateKey::new(
        [recovery_epoch; 16],
        format!("recovery-{recovery_epoch:02x}"),
        [recovery_epoch.wrapping_add(1); 32],
    )
    .expect("recovery recipient key");
    let recipients = vec![
        primary.public_key(0).expect("primary public key"),
        recovery.public_key(1).expect("recovery public key"),
    ];
    (primary, recipients)
}

#[allow(dead_code)]
fn state_with_spool(spool_dir: PathBuf, budget_bytes: u64) -> ApiState {
    let mut state = ApiState::new({
        let index = test_index();
        let catalog = remanence_state::projector::open(index.path()).unwrap();
        drop(index);
        catalog
    });
    state.spool_dir = Some(Arc::new(spool_dir));
    state.spool_budget_bytes = Some(budget_bytes);
    state.io_memory =
        crate::io_memory::IoMemoryReservation::new(budget_bytes).expect("test I/O memory ceiling");
    state
}

fn append_start_message(session_id: Uuid, declared_size_bytes: u64) -> pb::AppendObjectMessage {
    pb::AppendObjectMessage {
        payload: Some(pb::append_object_message::Payload::Start(
            pb::AppendObjectStart {
                mtime: None,
                session_id: session_id.as_bytes().to_vec(),
                caller_object_id: "caller-object".to_string(),
                caller_metadata: HashMap::new(),
                declared_size_bytes: Some(declared_size_bytes),
                body_format_manifest: None,
                expected_content_sha256: None,
                source_replay_capability: pb::SourceReplayCapability::Unspecified as i32,
                expected_content_digest: None,
            },
        )),
    }
}

fn append_chunk_message(session_id: Uuid, data: Vec<u8>) -> pb::AppendObjectMessage {
    pb::AppendObjectMessage {
        payload: Some(pb::append_object_message::Payload::Chunk(
            pb::AppendObjectChunk {
                session_id: session_id.as_bytes().to_vec(),
                data,
            },
        )),
    }
}

fn append_finish_message(session_id: Uuid, digest: [u8; 32]) -> pb::AppendObjectMessage {
    pb::AppendObjectMessage {
        payload: Some(pb::append_object_message::Payload::Finish(
            pb::AppendObjectFinish {
                session_id: session_id.as_bytes().to_vec(),
                expected_content_sha256: Some(digest.to_vec()),
                expected_content_digest: None,
            },
        )),
    }
}

#[test]
fn object_record_to_proto_carries_append_commit_info() {
    let record = NativeObjectRecord {
        object_id: OBJECT_ID_TEXT.to_string(),
        caller_object_id: Some("caller-object".to_string()),
        body_format: "rem-object-v1".to_string(),
        logical_size_bytes: Some(456),
        content_hash: Some(vec![0x33; 32]),
        content_hash_algorithm: Some(remanence_state::DIGEST_ALGORITHM_SHA256.to_string()),
        metadata_hash: None,
        metadata_hash_algorithm: None,
        created_at_utc: "2026-07-05T00:00:00Z".to_string(),
        instances: vec![NativeObjectInstanceRecord {
            tape_log_sequence: None,
            tape_incarnation: None,
            object_id: OBJECT_ID_TEXT.to_string(),
            tape_uuid: TAPE_UUID.to_vec(),
            tape_file_number: 2,
            first_body_lba: 7,
            first_parity_data_ordinal: None,
            protected_until_ordinal: None,
            status: "committed".to_string(),
            pool_id: Some("camera.copy-a".to_string()),
            representation: OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT.to_string(),
            recipient_epoch_ids: None,
            metadata_frame_len: None,
            plaintext_digest: Some(vec![0x33; 32]),
            plaintext_digest_algorithm: Some(remanence_state::DIGEST_ALGORITHM_SHA256.to_string()),
            stored_digest: Some(vec![0x33; 32]),
            stored_digest_algorithm: Some(remanence_state::DIGEST_ALGORITHM_SHA256.to_string()),
            global_start_block: None,
            global_end_block: None,
        }],
    };

    let proto = object_record_to_proto(record).expect("object record to proto");
    let info = proto
        .append_commit_info
        .expect("append commit info from first copy");
    assert_eq!(info.append_mode, pb::AppendMode::Append as i32);
    assert_eq!(info.tape_uuid, TAPE_UUID.to_vec());
    assert_eq!(info.tape_file_number, Some(2));
    assert_eq!(info.first_body_lba, 7);
    assert_eq!(info.position_before_lba, None);
    assert_eq!(info.position_after_lba, None);
    assert_eq!(info.journal_record_ordinal, None);
    let content_digest = proto.content_digest.expect("content digest pair");
    assert_eq!(content_digest.algorithm, "sha256");
    assert_eq!(content_digest.value, vec![0x33; 32]);
    assert!(proto.metadata_digest.is_none());
    let copy = proto.copies.first().expect("copy");
    assert_eq!(
        copy.plaintext_digest
            .as_ref()
            .map(|digest| digest.algorithm.as_str()),
        Some("sha256")
    );
    assert_eq!(
        copy.stored_digest
            .as_ref()
            .map(|digest| digest.value.as_slice()),
        Some(&[0x33; 32][..])
    );
}

#[test]
fn wire_span_and_extent_keep_absent_distinguishable_from_zero() {
    // Proto3 optional: absent = unknown, never guessed, never defaulted.
    // Block 0 is a valid position, so Some(0) must survive the wire as
    // present-zero — distinguishable from absent.
    let mut copy_record = NativeObjectInstanceRecord {
        tape_log_sequence: None,
        tape_incarnation: None,
        object_id: OBJECT_ID_TEXT.to_string(),
        tape_uuid: TAPE_UUID.to_vec(),
        tape_file_number: 1,
        first_body_lba: 0,
        first_parity_data_ordinal: None,
        protected_until_ordinal: None,
        status: "committed".to_string(),
        pool_id: None,
        representation: OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT.to_string(),
        recipient_epoch_ids: None,
        metadata_frame_len: None,
        plaintext_digest: None,
        plaintext_digest_algorithm: None,
        stored_digest: None,
        stored_digest_algorithm: None,
        global_start_block: None,
        global_end_block: None,
    };
    let absent = object_copy_to_proto(&copy_record);
    assert_eq!(absent.global_start_block, None);
    assert_eq!(absent.global_end_block, None);

    copy_record.global_start_block = Some(0);
    copy_record.global_end_block = Some(3);
    let present = object_copy_to_proto(&copy_record);
    assert_eq!(
        present.global_start_block,
        Some(0),
        "a span starting at block 0 is present-zero, not absent"
    );
    assert_eq!(present.global_end_block, Some(3));
    assert_ne!(present.global_start_block, absent.global_start_block);

    let mut tape_record = writable_tape_record();
    assert_eq!(tape_record.written_extent_lba, None);
    let absent_tape = tape_to_proto(tape_record.clone());
    assert_eq!(absent_tape.written_extent_lba, None);
    tape_record.written_extent_lba = Some(11);
    let present_tape = tape_to_proto(tape_record);
    assert_eq!(present_tape.written_extent_lba, Some(11));
}

#[test]
fn tape_target_shape_requires_the_pool_guard() {
    let base = pb::TapeTarget {
        tape_uuid: Uuid::from_bytes([9; 16]).as_bytes().to_vec(),
        mount_if_needed: true,
        required_pool_id: "camera.copy-a".to_string(),
        allow_unpooled: false,
    };

    let (tape_uuid, pool) = validate_tape_target_shape(&base).expect("valid shape");
    assert_eq!(tape_uuid, [9; 16]);
    assert_eq!(pool, "camera.copy-a");

    // No guard at all: the caller must state an intent.
    let mut no_guard = base.clone();
    no_guard.required_pool_id = String::new();
    let status = validate_tape_target_shape(&no_guard).unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("required_pool_id"), "{status}");

    // allow_unpooled alongside a guard is contradictory.
    let mut both = base.clone();
    both.allow_unpooled = true;
    let status = validate_tape_target_shape(&both).unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("mutually exclusive"), "{status}");

    // allow_unpooled alone is honest but not wired yet.
    let mut unpooled = base.clone();
    unpooled.required_pool_id = String::new();
    unpooled.allow_unpooled = true;
    let status = validate_tape_target_shape(&unpooled).unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);

    // mount_if_needed=false is not wired in this slice.
    let mut no_mount = base.clone();
    no_mount.mount_if_needed = false;
    let status = validate_tape_target_shape(&no_mount).unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("mount_if_needed"), "{status}");
}

#[test]
fn append_mode_for_tape_file_number_handles_unset_and_append_files() {
    assert_eq!(
        append_mode_for_tape_file_number(0),
        pb::AppendMode::Unspecified
    );
    assert_eq!(append_mode_for_tape_file_number(1), pb::AppendMode::Fresh);
    assert_eq!(append_mode_for_tape_file_number(2), pb::AppendMode::Append);
}

#[test]
fn object_record_without_append_info_decodes_as_absent() {
    use prost::Message as _;

    let record = pb::ObjectRecord {
        object_id: Uuid::nil().as_bytes().to_vec(),
        caller_object_id: Some(String::new()),
        content_sha256: Some(vec![0x11; 32]),
        logical_size_bytes: Some(10),
        body_format: Some("rem-object-v1".to_string()),
        caller_metadata: Default::default(),
        created_at: None,
        copies: Vec::new(),
        append_commit_info: None,
        content_digest: None,
        metadata_digest: None,
    };
    let mut encoded = Vec::new();
    record.encode(&mut encoded).expect("encode object record");

    let decoded = pb::ObjectRecord::decode(encoded.as_slice()).expect("decode object record");
    assert!(decoded.append_commit_info.is_none());
}

#[tokio::test]
async fn connect_unix_to_missing_socket_fails() {
    let missing = temp_dir("remanence-api-missing-socket").join("nope.sock");
    let result = crate::connect_unix(missing).await;
    assert!(result.is_err(), "connecting to a missing socket must error");
}

#[test]
fn append_spool_cap_clamps_client_declared_size() {
    assert_eq!(
        append_spool_cap(None),
        crate::write_owner::SPOOL_MAX_BYTES,
        "an undeclared size buys the full spool"
    );
    assert_eq!(
        append_spool_cap(Some(0)),
        0,
        "a declared empty object is held to its own declaration, not \
             silently given the largest spool we allow"
    );
    assert_eq!(append_spool_cap(Some(1024)), 1024);
    assert_eq!(
        append_spool_cap(Some(u64::MAX)),
        crate::write_owner::SPOOL_MAX_BYTES
    );
}

#[test]
fn overlap_admission_compatibility_table_routes_deterministically() {
    let digest = [0x44; 32];
    let eligible = pb::AppendObjectStart {
        mtime: None,
        session_id: Uuid::new_v4().as_bytes().to_vec(),
        caller_object_id: "caller-object".into(),
        caller_metadata: HashMap::new(),
        declared_size_bytes: Some(123),
        body_format_manifest: None,
        expected_content_sha256: Some(digest.to_vec()),
        source_replay_capability: pb::SourceReplayCapability::ReplayFromStart as i32,
        expected_content_digest: None,
    };
    assert!(overlap_append_eligible(
        remanence_state::AppendStagingMode::Overlap,
        &eligible,
        Some(&digest),
        123,
    ));
    assert!(!overlap_append_eligible(
        remanence_state::AppendStagingMode::Serial,
        &eligible,
        Some(&digest),
        123,
    ));

    let mut missing_id = eligible.clone();
    missing_id.caller_object_id.clear();
    let mut unknown_size = eligible.clone();
    unknown_size.declared_size_bytes = None;
    // Distinct from the above: the caller knows the size and it is zero.
    // There is nothing to overlap, but it is not an unknown.
    let mut declared_empty = eligible.clone();
    declared_empty.declared_size_bytes = Some(0);
    let mut supplied_manifest = eligible.clone();
    supplied_manifest.body_format_manifest = Some(Vec::new());
    let mut no_replay = eligible.clone();
    no_replay.source_replay_capability = pb::SourceReplayCapability::Unspecified as i32;
    for fallback in [
        &missing_id,
        &unknown_size,
        &declared_empty,
        &supplied_manifest,
        &no_replay,
    ] {
        assert!(!overlap_append_eligible(
            remanence_state::AppendStagingMode::Overlap,
            fallback,
            Some(&digest),
            123,
        ));
    }
    assert!(!overlap_append_eligible(
        remanence_state::AppendStagingMode::Overlap,
        &eligible,
        None,
        123,
    ));
}

#[test]
fn algorithm_aware_expected_digest_validates_compatibility_mirror() {
    let digest = [0x45; 32];
    let paired = pb::Digest {
        algorithm: "sha256".to_string(),
        value: digest.to_vec(),
    };
    assert_eq!(
        expected_content_digest(None, Some(&paired)).expect("paired digest"),
        Some(digest)
    );
    assert_eq!(
        expected_content_digest(Some(&digest), Some(&paired)).expect("matching mirrors"),
        Some(digest)
    );

    let mismatch = pb::Digest {
        algorithm: "sha256".to_string(),
        value: vec![0x46; 32],
    };
    assert_eq!(
        expected_content_digest(Some(&digest), Some(&mismatch))
            .expect_err("mismatched mirrors")
            .code(),
        tonic::Code::InvalidArgument
    );
    let unsupported = pb::Digest {
        algorithm: "sha512".to_string(),
        value: vec![0x45; 64],
    };
    assert_eq!(
        expected_content_digest(None, Some(&unsupported))
            .expect_err("unsupported digest algorithm")
            .code(),
        tonic::Code::InvalidArgument
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlap_receiver_preserves_bytes_and_accepts_only_the_binding_digest() {
    let session_id = Uuid::new_v4();
    let payload = b"receiver and REM-OBJECT writer observe the same plaintext".to_vec();
    let digest: [u8; 32] = Sha256::digest(&payload).into();
    let capacity = crate::append_ring::APPEND_RING_SLAB_BYTES as u64;
    let manager = crate::io_memory::IoMemoryReservation::new(capacity).expect("manager");
    let (producer, mut consumer, control) =
        crate::append_ring::create_append_ring(&manager, capacity, 90, 25, payload.len() as u64)
            .expect("ring");
    let stream = tokio_stream::iter([
        Ok(append_chunk_message(session_id, payload.clone())),
        Ok(append_finish_message(session_id, digest)),
    ]);
    let receive = tokio::spawn(receive_overlap_messages(
        stream,
        producer,
        session_id,
        payload.len() as u64,
        digest,
        control,
        AppendIngressDeadline::new(300),
    ));
    let consumed = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        consumer.read_to_end(&mut bytes).expect("consume ring");
        bytes
    });

    let report = receive.await.expect("receive task").expect("valid Finish");
    assert_eq!(report.bytes, payload.len() as u64);
    assert_eq!(report.chunks, 1);
    assert_eq!(consumed.await.expect("consumer task"), payload);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlap_receiver_rejects_finish_or_observed_digest_disagreement() {
    for mismatch in ["finish", "observed"] {
        let session_id = Uuid::new_v4();
        let payload = format!("payload for {mismatch}").into_bytes();
        let actual_digest: [u8; 32] = Sha256::digest(&payload).into();
        let binding_digest = if mismatch == "observed" {
            [0x7b; 32]
        } else {
            actual_digest
        };
        let finish_digest = if mismatch == "finish" {
            [0x8c; 32]
        } else {
            binding_digest
        };
        let capacity = crate::append_ring::APPEND_RING_SLAB_BYTES as u64;
        let manager = crate::io_memory::IoMemoryReservation::new(capacity).expect("manager");
        let (producer, mut consumer, control) = crate::append_ring::create_append_ring(
            &manager,
            capacity,
            90,
            25,
            payload.len() as u64,
        )
        .expect("ring");
        let stream = tokio_stream::iter([
            Ok(append_chunk_message(session_id, payload.clone())),
            Ok(append_finish_message(session_id, finish_digest)),
        ]);
        let receive = tokio::spawn(receive_overlap_messages(
            stream,
            producer,
            session_id,
            payload.len() as u64,
            binding_digest,
            control,
            AppendIngressDeadline::new(300),
        ));
        let consumer_task = tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            consumer
                .read_to_end(&mut bytes)
                .expect_err("invalid Finish reaches consumer")
        });

        let status = receive
            .await
            .expect("receive task")
            .expect_err("digest disagreement must reject");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        let error = consumer_task.await.expect("consumer task");
        let expected = if mismatch == "finish" {
            "disagree"
        } else {
            "payload SHA-256"
        };
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn append_spool_write_error_mapping_keeps_io_errors_distinct() {
    let cap = status_from_append_spool_write_error(io::Error::new(
        io::ErrorKind::InvalidInput,
        "spool size cap exceeded",
    ));
    assert_eq!(cap.code(), tonic::Code::ResourceExhausted);
    assert!(cap.message().contains("cap"));

    let io_error = status_from_append_spool_write_error(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "permission denied",
    ));
    assert_eq!(io_error.code(), tonic::Code::Internal);
    assert!(io_error.message().contains("write append spool"));
}

#[test]
fn append_object_spool_create_failure_returns_cause_and_logs_path() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let temp = tempfile::Builder::new()
        .prefix("remanence-api-spool-create-failure")
        .tempdir()
        .expect("tempdir");
    let spool_dir = temp.path().join("missing").join("spool");
    let (_typed, state) = typed_state_with_spool(spool_dir.clone(), APPEND_SPOOL_MAX_BYTES);
    let service = state.write_session_service();
    let session_id = Uuid::new_v4();
    let stream = tokio_stream::iter([Ok(append_start_message(session_id, 1))]);

    let mut status = None;
    let warnings = capture_warnings(|| {
        status = Some(
            runtime
                .block_on(service.append_object_stream_logged(stream))
                .expect_err("missing spool dir must fail"),
        );
    });
    let status = status.expect("status captured");
    assert_eq!(status.code(), tonic::Code::Internal);
    assert!(
        status.message().contains("create append spool in"),
        "{status}"
    );
    assert!(
        status.message().contains(&spool_dir.display().to_string()),
        "{status}"
    );
    assert!(
        !status.message().contains("stream closed"),
        "spool-create failure must not collapse to a bare stream close: {status}"
    );
    assert!(
        warnings.iter().any(|message| {
            message.contains("append_object failed")
                && message.contains(&spool_dir.display().to_string())
                && message.contains("create append spool")
        }),
        "append failure log must include spool path and cause, got {warnings:?}"
    );
}

#[test]
fn append_object_refuses_request_beyond_effective_tmpfs_budget() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let temp = tempfile::Builder::new()
        .prefix("remanence-api-spool-budget")
        .tempdir()
        .expect("tempdir");
    let spool_dir = temp.path().join("spool");
    std::fs::create_dir_all(&spool_dir).expect("spool dir");
    let budget = 1024 * 1024;
    let (_typed, state) = typed_state_with_spool(spool_dir.clone(), budget);
    let service = state.write_session_service();
    let session_id = Uuid::new_v4();
    let stream = tokio_stream::iter([Ok(append_start_message(session_id, budget + 1))]);

    let status = runtime
        .block_on(service.append_object_stream_logged(stream))
        .expect_err("over-budget append must fail");
    assert_eq!(status.code(), tonic::Code::ResourceExhausted);
    assert!(
        status.message().contains("daemon.spool_tmpfs_ram_budget"),
        "{status}"
    );
    assert!(
        status
            .message()
            .contains("overflow-to-disk is not implemented"),
        "{status}"
    );
    assert!(
        status.message().contains(&spool_dir.display().to_string()),
        "{status}"
    );
}

// ---- A spool on a disk: limited by free space and a reserve, not by memory ----

const DISK_SPOOL_MIB: u64 = 1024 * 1024;
const DISK_SPOOL_WAIT: Duration = Duration::from_secs(30);

type DiskSpoolMessages = tokio::sync::mpsc::Sender<Result<pb::AppendObjectMessage, tonic::Status>>;
type DiskSpoolAppend =
    tokio::task::JoinHandle<Result<tonic::Response<pb::ObjectRecord>, tonic::Status>>;

/// A state with a real spool directory, a 1 MiB budget and a 1 MiB I/O memory ceiling,
/// and a pool of fake drives with one recorded session on each.
struct DiskSpoolFixture {
    _typed: TypedRoot,
    _temp: tempfile::TempDir,
    _changer: tokio::sync::mpsc::Receiver<crate::write_owner::ChangerCommand>,
    spool_dir: PathBuf,
    state: ApiState,
    /// What the test's free-space reader reports; only a disk spool reads it.
    free_bytes: Arc<std::sync::atomic::AtomicU64>,
    free_read_fails: Arc<std::sync::atomic::AtomicBool>,
    sessions: Vec<Uuid>,
    drives: Vec<Option<tokio::sync::mpsc::Receiver<crate::write_owner::DriveCommand>>>,
    /// DisconnectWrite commands the fake actors have taken, all drives together.
    disconnects_seen: Arc<std::sync::atomic::AtomicUsize>,
}

/// What a fake drive actor saw in the one AppendFinish it handled.
struct DiskSpoolSeenFinish {
    spool_bytes: Vec<u8>,
    content_sha256: [u8; 32],
    input_kind: crate::WriteObjectInputKind,
}

/// The memory kind: every state that was not told its spool is on a disk.
fn memory_spool_fixture(session_count: u16) -> DiskSpoolFixture {
    let temp = tempfile::Builder::new()
        .prefix("remanence-api-disk-spool")
        .tempdir()
        .expect("tempdir");
    let spool_dir = temp.path().join("spool");
    std::fs::create_dir_all(&spool_dir).expect("spool dir");
    let (typed, mut state) = typed_state_with_spool(spool_dir.clone(), DISK_SPOOL_MIB);
    let (changer_tx, changer_rx) = tokio::sync::mpsc::channel(1);
    let mut senders = HashMap::new();
    let mut reservations = HashMap::new();
    let mut drives = Vec::new();
    for bay in 1..=session_count {
        let (drive_tx, drive_rx) = tokio::sync::mpsc::channel(1);
        senders.insert(bay, drive_tx);
        reservations.insert(bay, std::sync::atomic::AtomicBool::new(false));
        drives.push(Some(drive_rx));
    }
    let pool = crate::write_owner::DrivePool::new_for_library(
        "LIB-A",
        changer_tx,
        senders,
        Arc::new(reservations),
    );
    let mut sessions = Vec::new();
    for bay in 1..=session_count {
        let session_id = Uuid::new_v4();
        pool.record_session(
            session_id,
            crate::write_owner::MountedSession {
                bay,
                library_serial: "LIB-A".into(),
                barcode: None,
                home_slot: None,
                tape_uuid: [bay as u8; 16],
                drive_uuid: None,
            },
        );
        sessions.push(session_id);
    }
    state.drive_pool = Some(pool);
    DiskSpoolFixture {
        _typed: typed,
        _temp: temp,
        _changer: changer_rx,
        spool_dir,
        state,
        free_bytes: Arc::default(),
        free_read_fails: Arc::default(),
        sessions,
        drives,
        disconnects_seen: Arc::default(),
    }
}

/// The disk kind, set as the daemon sets it: the reserve and a free-space reader.
fn disk_spool_fixture(free_bytes: u64, reserve_bytes: u64, session_count: u16) -> DiskSpoolFixture {
    let mut fixture = memory_spool_fixture(session_count);
    fixture
        .free_bytes
        .store(free_bytes, std::sync::atomic::Ordering::SeqCst);
    let free = Arc::clone(&fixture.free_bytes);
    let fails = Arc::clone(&fixture.free_read_fails);
    let expected_dir = fixture.spool_dir.clone();
    fixture.state = fixture
        .state
        .with_disk_spool(reserve_bytes, move |spool_dir: &Path| {
            assert_eq!(spool_dir, expected_dir.as_path());
            if fails.load(std::sync::atomic::Ordering::SeqCst) {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "statfs refused",
                ))
            } else {
                Ok(free.load(std::sync::atomic::Ordering::SeqCst))
            }
        });
    fixture
}

impl DiskSpoolFixture {
    fn arriving(&self) -> u64 {
        *self
            .state
            .spool_arriving_bytes
            .lock()
            .expect("arriving count")
    }

    fn io_memory_in_use(&self) -> u64 {
        self.state.io_memory.granted()
    }

    fn spool_files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.spool_dir)
            .expect("read spool dir")
            .map(|entry| entry.expect("spool entry").path())
            .collect()
    }

    fn spool_file_len(&self) -> Option<u64> {
        match self.spool_files().as_slice() {
            [only] => Some(std::fs::metadata(only).expect("spool file").len()),
            _ => None,
        }
    }

    fn session_is_recorded(&self, index: usize) -> bool {
        self.state
            .drive_pool
            .as_ref()
            .expect("drive pool")
            .append_session(self.sessions[index])
            .is_ok()
    }

    /// True when no command is waiting in the fake drive's channel.
    fn drive_channel_is_empty(&mut self, index: usize) -> bool {
        matches!(
            self.drives[index]
                .as_mut()
                .expect("drive receiver still held by the test")
                .try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        )
    }

    /// Start the production handler on a stream the test feeds message by message.
    fn open_append(&self) -> (DiskSpoolMessages, DiskSpoolAppend) {
        let (messages, stream) = tokio::sync::mpsc::channel(4);
        let api = WriteSessionApi {
            state: self.state.clone(),
        };
        let append = tokio::spawn(async move {
            api.append_object_stream(tokio_stream::wrappers::ReceiverStream::new(stream))
                .await
        });
        (messages, append)
    }

    /// Run the production handler over a complete list of messages.
    async fn run_append(
        &self,
        messages: Vec<pb::AppendObjectMessage>,
    ) -> Result<tonic::Response<pb::ObjectRecord>, tonic::Status> {
        let api = WriteSessionApi {
            state: self.state.clone(),
        };
        tokio::time::timeout(
            DISK_SPOOL_WAIT,
            api.append_object_stream(tokio_stream::iter(
                messages.into_iter().map(Ok).collect::<Vec<_>>(),
            )),
        )
        .await
        .expect("append handler ends")
    }

    /// A fake drive actor for one session. It completes one AppendFinish as the real
    /// actor does (it takes the spool file and replies with a record naming
    /// `record_caller_object_id`), accepts a DisconnectWrite, and ends when the test
    /// asks for what it saw.
    fn spawn_actor(
        &mut self,
        index: usize,
        record_caller_object_id: &'static str,
    ) -> (
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<(Option<DiskSpoolSeenFinish>, usize)>,
    ) {
        let mut drive = self.drives[index].take().expect("one actor for each drive");
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let disconnects_seen = Arc::clone(&self.disconnects_seen);
        let actor = tokio::spawn(async move {
            let mut seen = None;
            let mut disconnects = 0;
            loop {
                let command = tokio::select! {
                    command = drive.recv() => command,
                    _ = &mut stopped => None,
                };
                match command {
                    Some(crate::write_owner::DriveCommand::AppendFinish {
                        source,
                        input_kind,
                        reply,
                        ..
                    }) => {
                        assert!(seen.is_none(), "one AppendFinish for each actor");
                        let crate::WriteObjectSource::Spool {
                            path,
                            content_sha256,
                            ..
                        } = source
                        else {
                            panic!("a completed spool is required");
                        };
                        let spool_bytes = std::fs::read(&path).expect("read completed spool");
                        std::fs::remove_file(&path).expect("actor removes the spool file");
                        seen = Some(DiskSpoolSeenFinish {
                            spool_bytes,
                            content_sha256,
                            input_kind,
                        });
                        reply
                            .send(Ok(crate::write_owner::AppendFinishOutcome {
                                native_record: empty_actor_native_record(),
                                durable_receipt: Default::default(),
                                record: pb::ObjectRecord {
                                    caller_object_id: Some(record_caller_object_id.to_string()),
                                    ..Default::default()
                                },
                                replay: false,
                            }))
                            .expect("handler awaits the reply");
                    }
                    Some(crate::write_owner::DriveCommand::DisconnectWrite { .. }) => {
                        disconnects += 1;
                        disconnects_seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    Some(_) => panic!("unexpected drive command"),
                    None => return (seen, disconnects),
                }
            }
        });
        (stop, actor)
    }
}

async fn disk_spool_wait_until(what: &str, mut reached: impl FnMut() -> bool) {
    let deadline = Instant::now() + DISK_SPOOL_WAIT;
    while !reached() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn disk_spool_send(messages: &DiskSpoolMessages, message: pb::AppendObjectMessage) {
    messages
        .send(Ok(message))
        .await
        .expect("handler is receiving");
}

/// Send the Finish and end the stream, as a caller does.
async fn disk_spool_finish(messages: DiskSpoolMessages, finish: pb::AppendObjectMessage) {
    disk_spool_send(&messages, finish).await;
}

async fn disk_spool_reply(
    append: DiskSpoolAppend,
) -> Result<tonic::Response<pb::ObjectRecord>, tonic::Status> {
    tokio::time::timeout(DISK_SPOOL_WAIT, append)
        .await
        .expect("append handler ends")
        .expect("append handler task")
}

fn disk_spool_payload(len: u64) -> (Vec<u8>, [u8; 32]) {
    let payload: Vec<u8> = (0..len).map(|index| (index % 251) as u8).collect();
    let digest = Sha256::digest(&payload).into();
    (payload, digest)
}

fn disk_spool_canonical_start(
    session_id: Uuid,
    declared_size_bytes: u64,
    digest: [u8; 32],
) -> pb::AppendObjectMessage {
    pb::AppendObjectMessage {
        payload: Some(pb::append_object_message::Payload::CanonicalStart(
            pb::AppendCanonicalPlaintextObjectStart {
                session_id: session_id.as_bytes().to_vec(),
                declared_size_bytes,
                expected_plaintext_digest: Some(pb::Digest {
                    algorithm: "sha256".into(),
                    value: digest.to_vec(),
                }),
                source_replay_capability: pb::SourceReplayCapability::ReplayFromStart as i32,
                expected_object_id: Uuid::new_v4().as_bytes().to_vec(),
                expected_caller_object_id: "caller-object".into(),
            },
        )),
    }
}

/// The start, the payload in 1 MiB chunks, and the Finish of one canonical object.
fn disk_spool_canonical_messages(
    session_id: Uuid,
    payload: &[u8],
    digest: [u8; 32],
) -> Vec<pb::AppendObjectMessage> {
    let mut messages = vec![disk_spool_canonical_start(
        session_id,
        payload.len() as u64,
        digest,
    )];
    for chunk in payload.chunks(DISK_SPOOL_MIB as usize) {
        messages.push(append_chunk_message(session_id, chunk.to_vec()));
    }
    messages.push(append_finish_message(session_id, digest));
    messages
}

fn disk_spool_no_room_text(
    fixture: &DiskSpoolFixture,
    declared: u64,
    reserve: u64,
    free: u64,
    arriving: u64,
) -> String {
    format!(
        "append spool has no room: object of {declared} bytes plus daemon.spool_disk_reserve of {reserve} bytes exceeds {free} bytes free in {} ({arriving} bytes of other appends still arriving)",
        fixture.spool_dir.display()
    )
}

/// U1: the admission arithmetic and the cap of one spool file.
#[test]
fn disk_spool_admission_rule_and_cap_are_exact() {
    use crate::append_request::{disk_append_spool_cap, disk_spool_admits};

    // declared, reserve, free, arriving
    assert!(disk_spool_admits(100, 10, 200, 0), "fits");
    assert!(disk_spool_admits(100, 10, 110, 0), "fits exactly");
    assert!(!disk_spool_admits(100, 10, 109, 0), "over by one byte");
    assert!(
        disk_spool_admits(100, 10, 150, 40),
        "the count is taken off the free space: exactly fits"
    );
    assert!(
        !disk_spool_admits(100, 10, 150, 41),
        "the count is taken off the free space: over by one byte"
    );
    assert!(
        !disk_spool_admits(u64::MAX, 1, u64::MAX, 0),
        "declared plus reserve overflows"
    );
    assert!(
        !disk_spool_admits(0, 0, 5, 6),
        "more bytes arriving than free"
    );
    assert!(
        disk_spool_admits(0, 10, 10, 0),
        "no declared size is admitted when the reserve alone fits"
    );
    assert!(
        !disk_spool_admits(0, 10, 9, 0),
        "no declared size is refused when the reserve alone does not fit"
    );

    let over_fixed_cap = APPEND_SPOOL_MAX_BYTES + 1;
    assert_eq!(disk_append_spool_cap(Some(over_fixed_cap)), over_fixed_cap);
    assert_eq!(disk_append_spool_cap(Some(0)), 0);
    assert_eq!(disk_append_spool_cap(None), APPEND_SPOOL_MAX_BYTES);
    // A memory spool keeps today's clamp.
    assert_eq!(
        append_spool_cap(Some(over_fixed_cap)),
        APPEND_SPOOL_MAX_BYTES
    );
    assert_eq!(append_spool_cap(None), APPEND_SPOOL_MAX_BYTES);
}

/// T1: on a disk neither the budget nor the I/O memory ceiling limits the receive.
#[tokio::test]
async fn disk_spool_receives_object_beyond_budget_and_ceiling_without_io_memory() {
    let mut fixture = disk_spool_fixture(1024 * DISK_SPOOL_MIB, DISK_SPOOL_MIB, 1);
    assert_eq!(fixture.state.spool_budget_bytes, Some(DISK_SPOOL_MIB));
    assert_eq!(fixture.state.io_memory.ceiling(), DISK_SPOOL_MIB);
    let session_id = fixture.sessions[0];
    let (payload, digest) = disk_spool_payload(8 * DISK_SPOOL_MIB);
    let declared = payload.len() as u64;

    let (messages, append) = fixture.open_append();
    disk_spool_send(
        &messages,
        disk_spool_canonical_start(session_id, declared, digest),
    )
    .await;
    disk_spool_wait_until("the start is admitted", || fixture.arriving() == declared).await;
    assert_eq!(fixture.io_memory_in_use(), 0);
    let mut received = 0u64;
    for chunk in payload.chunks(DISK_SPOOL_MIB as usize) {
        disk_spool_send(&messages, append_chunk_message(session_id, chunk.to_vec())).await;
        received += chunk.len() as u64;
        disk_spool_wait_until("the chunk is in the spool file", || {
            fixture.arriving() == declared - received
        })
        .await;
        assert_eq!(
            fixture.io_memory_in_use(),
            0,
            "no I/O memory is in use after {received} bytes"
        );
        assert_eq!(fixture.spool_file_len(), Some(received));
    }
    let (stop, actor) = fixture.spawn_actor(0, "disk-spool-t1");
    disk_spool_finish(messages, append_finish_message(session_id, digest)).await;
    let record = disk_spool_reply(append)
        .await
        .expect("append is stored")
        .into_inner();
    assert_eq!(record.caller_object_id.as_deref(), Some("disk-spool-t1"));
    stop.send(()).expect("actor is running");
    let (seen, disconnects) = actor.await.expect("actor task");
    let seen = seen.expect("AppendFinish reached the actor");
    assert_eq!(seen.spool_bytes.len() as u64, declared);
    assert_eq!(seen.spool_bytes, payload);
    assert_eq!(seen.content_sha256, digest);
    assert_eq!(
        seen.input_kind,
        crate::WriteObjectInputKind::CanonicalPlaintextRemObject
    );
    assert_eq!(disconnects, 0);
    assert_eq!(fixture.arriving(), 0);
    assert_eq!(fixture.io_memory_in_use(), 0);
    assert!(fixture.spool_files().is_empty());
}

/// T0 uses its own actor to sample arriving bytes at the handoff itself.
#[cfg(target_os = "linux")]
async fn local_source_resource_exemption(disk: bool) {
    use std::os::unix::fs::MetadataExt;
    let mut fixture = if disk {
        disk_spool_fixture(DISK_SPOOL_MIB, 0, 1)
    } else {
        memory_spool_fixture(1)
    };
    let root = fixture._temp.path().join("local-source");
    std::fs::create_dir(&root).unwrap();
    let (payload, digest) = disk_spool_payload(8 * DISK_SPOOL_MIB);
    let path = root.join("finished-object");
    std::fs::write(&path, &payload).unwrap();
    let roots = crate::LocalSourceRoots::open_and_check(&[root], &fixture.spool_dir).unwrap();
    fixture.state = fixture.state.with_local_source_roots(roots);
    let _memory = if disk {
        assert_eq!(
            fixture
                .state
                .admit_disk_spool(Some(payload.len() as u64))
                .err()
                .expect("disk admission refuses")
                .code(),
            tonic::Code::ResourceExhausted
        );
        None
    } else {
        assert_eq!(
            fixture
                .state
                .validate_spool_budget(payload.len() as u64)
                .unwrap_err()
                .code(),
            tonic::Code::ResourceExhausted
        );
        Some(
            fixture
                .state
                .reserve_io_memory(fixture.state.io_memory.ceiling())
                .unwrap(),
        )
    };
    let arriving = Arc::clone(&fixture.state.spool_arriving_bytes);
    let mut drive = fixture.drives[0].take().unwrap();
    let actor = tokio::spawn(async move {
        let command = drive.recv().await.expect("append reaches actor");
        let sampled = *arriving.lock().unwrap();
        let crate::write_owner::DriveCommand::AppendFinish {
            source,
            input_kind,
            reply,
            ..
        } = command
        else {
            panic!("expected AppendFinish");
        };
        let crate::WriteObjectSource::Spool {
            path,
            content_sha256,
            received_bytes,
            ..
        } = source
        else {
            panic!("expected completed source");
        };
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        reply
            .send(Ok(crate::write_owner::AppendFinishOutcome {
                native_record: empty_actor_native_record(),
                durable_receipt: Default::default(),
                record: pb::ObjectRecord::default(),
                replay: false,
            }))
            .unwrap();
        (sampled, input_kind, content_sha256, received_bytes, bytes)
    });
    let session_id = fixture.sessions[0];
    fixture
        .run_append(vec![
            pb::AppendObjectMessage {
                payload: Some(pb::append_object_message::Payload::CanonicalLocalStart(
                    pb::AppendCanonicalLocalObjectStart {
                        session_id: session_id.as_bytes().to_vec(),
                        declared_size_bytes: payload.len() as u64,
                        expected_plaintext_digest: Some(pb::Digest {
                            algorithm: "sha256".into(),
                            value: digest.to_vec(),
                        }),
                        expected_object_id: vec![0x73; 16],
                        expected_caller_object_id: "local-t0".into(),
                        local_source_path: path.to_str().unwrap().into(),
                    },
                )),
            },
            append_finish_message(session_id, digest),
        ])
        .await
        .expect("local source bypasses receive-spool limits");
    let (sampled, kind, seen_digest, declared, bytes) = actor.await.unwrap();
    assert_eq!(sampled, 0);
    assert_eq!(fixture.arriving(), 0);
    assert_eq!(
        kind,
        crate::WriteObjectInputKind::CanonicalPlaintextRemObject
    );
    assert_eq!(seen_digest, digest);
    assert_eq!(declared, payload.len() as u64);
    assert_eq!(bytes, payload);
    assert!(fixture.spool_files().is_empty());
    assert_eq!(std::fs::metadata(&path).unwrap().nlink(), 1);
    assert_eq!(std::fs::read(path).unwrap(), payload);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn local_source_t0_disk_takes_no_arriving_allowance() {
    local_source_resource_exemption(true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn local_source_t0_memory_takes_no_budget_or_permit() {
    local_source_resource_exemption(false).await;
}

/// T1b: a declared size over the fixed 64 GiB cap is admitted whole on a disk.
#[tokio::test]
async fn disk_spool_admits_declared_size_over_the_fixed_cap() {
    let mut fixture = disk_spool_fixture(1024 * 1024 * DISK_SPOOL_MIB, DISK_SPOOL_MIB, 1);
    let session_id = fixture.sessions[0];
    let declared = 68_719_476_737u64;
    assert_eq!(declared, APPEND_SPOOL_MAX_BYTES + 1);

    let (messages, append) = fixture.open_append();
    disk_spool_send(
        &messages,
        disk_spool_canonical_start(session_id, declared, [7; 32]),
    )
    .await;
    disk_spool_wait_until("the start is admitted", || fixture.arriving() != 0).await;
    assert_eq!(fixture.arriving(), declared);

    disk_spool_send(
        &messages,
        append_chunk_message(session_id, vec![3; DISK_SPOOL_MIB as usize]),
    )
    .await;
    disk_spool_finish(messages, append_finish_message(session_id, [7; 32])).await;
    let status = disk_spool_reply(append)
        .await
        .expect_err("a short stream is refused");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        status.message(),
        "canonical REM object streamed 1048576 bytes, expected 68719476737"
    );
    assert_eq!(fixture.arriving(), 0);
    assert!(fixture.spool_files().is_empty());
    assert!(fixture.drive_channel_is_empty(0));
}

/// T1c: the spool branch also serves ordinary starts; on a disk they take no memory.
#[tokio::test]
async fn disk_spool_serves_ordinary_starts_that_take_the_spool_route() {
    for declares_size in [true, false] {
        let mut fixture = disk_spool_fixture(1024 * DISK_SPOOL_MIB, DISK_SPOOL_MIB, 1);
        if declares_size {
            fixture.state.append_staging_mode = remanence_state::AppendStagingMode::Serial;
        }
        let session_id = fixture.sessions[0];
        let (payload, digest) = disk_spool_payload(2 * DISK_SPOOL_MIB);
        let declared = payload.len() as u64;
        let mut start = append_start_message(session_id, declared);
        if let Some(pb::append_object_message::Payload::Start(fields)) = start.payload.as_mut() {
            if !declares_size {
                fields.declared_size_bytes = None;
            }
        }
        let held_after_start = if declares_size { declared } else { 0 };

        let (messages, append) = fixture.open_append();
        disk_spool_send(&messages, start).await;
        disk_spool_wait_until("the spool file is made", || {
            fixture.spool_file_len() == Some(0)
        })
        .await;
        assert_eq!(fixture.arriving(), held_after_start);
        assert_eq!(fixture.io_memory_in_use(), 0);
        let mut received = 0u64;
        for chunk in payload.chunks(DISK_SPOOL_MIB as usize) {
            disk_spool_send(&messages, append_chunk_message(session_id, chunk.to_vec())).await;
            received += chunk.len() as u64;
            disk_spool_wait_until("the chunk is in the spool file and counted", || {
                fixture.spool_file_len() == Some(received)
                    && fixture.arriving() == held_after_start.saturating_sub(received)
            })
            .await;
            assert_eq!(fixture.io_memory_in_use(), 0);
        }
        let (stop, actor) = fixture.spawn_actor(0, "disk-spool-t1c");
        disk_spool_finish(messages, append_finish_message(session_id, digest)).await;
        let record = disk_spool_reply(append)
            .await
            .expect("append is stored")
            .into_inner();
        assert_eq!(record.caller_object_id.as_deref(), Some("disk-spool-t1c"));
        stop.send(()).expect("actor is running");
        let (seen, _) = actor.await.expect("actor task");
        let seen = seen.expect("AppendFinish reached the actor");
        assert_eq!(seen.spool_bytes, payload);
        assert_eq!(seen.content_sha256, digest);
        assert_eq!(seen.input_kind, crate::WriteObjectInputKind::LogicalFile);
        assert_eq!(fixture.arriving(), 0);
        assert_eq!(fixture.io_memory_in_use(), 0);
    }
}

/// T2: the declared size plus the reserve must fit in the free space, to the byte.
#[tokio::test]
async fn disk_spool_refuses_at_admission_when_the_reserve_does_not_fit() {
    let free = 10 * DISK_SPOOL_MIB;
    let reserve = 2 * DISK_SPOOL_MIB;
    let mut fixture = disk_spool_fixture(free, reserve, 1);
    let session_id = fixture.sessions[0];
    let (payload, digest) = disk_spool_payload(8 * DISK_SPOOL_MIB);
    let fits_exactly = payload.len() as u64;
    assert_eq!(fits_exactly + reserve, free);

    // One byte over.
    let status = fixture
        .run_append(vec![disk_spool_canonical_start(
            session_id,
            fits_exactly + 1,
            digest,
        )])
        .await
        .expect_err("one byte over is refused");
    assert_eq!(status.code(), tonic::Code::ResourceExhausted);
    assert_eq!(
        status.message(),
        disk_spool_no_room_text(&fixture, fits_exactly + 1, reserve, free, 0)
    );
    assert!(fixture.spool_files().is_empty());
    assert_eq!(fixture.arriving(), 0);
    assert!(fixture.drive_channel_is_empty(0));
    assert!(fixture.session_is_recorded(0));

    // The free space cannot be read.
    fixture
        .free_read_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let status = fixture
        .run_append(vec![disk_spool_canonical_start(session_id, 1, digest)])
        .await
        .expect_err("an unreadable filesystem is refused");
    assert_eq!(status.code(), tonic::Code::Internal);
    assert_eq!(
        status.message(),
        format!(
            "read free space of append spool {}: statfs refused",
            fixture.spool_dir.display()
        )
    );
    assert!(fixture.spool_files().is_empty());
    assert_eq!(fixture.arriving(), 0);
    assert!(fixture.drive_channel_is_empty(0));
    assert!(fixture.session_is_recorded(0));
    fixture
        .free_read_fails
        .store(false, std::sync::atomic::Ordering::SeqCst);

    // A start that fits exactly is then admitted on the same state and stored.
    let (stop, actor) = fixture.spawn_actor(0, "disk-spool-t2");
    let record = fixture
        .run_append(disk_spool_canonical_messages(session_id, &payload, digest))
        .await
        .expect("a start that fits is admitted")
        .into_inner();
    assert_eq!(record.caller_object_id.as_deref(), Some("disk-spool-t2"));
    stop.send(()).expect("actor is running");
    let (seen, _) = actor.await.expect("actor task");
    assert_eq!(
        seen.expect("AppendFinish reached the actor").spool_bytes,
        payload
    );
    assert_eq!(fixture.arriving(), 0);
}

/// T3: appends at once are summed in the one count, on every clone of the state, and
/// the count follows the bytes as they land and the handler however it ends.
#[tokio::test]
async fn disk_spool_sums_appends_at_once_in_one_count() {
    for first_ends_by in ["finish", "dropped handler"] {
        let free = 8 * DISK_SPOOL_MIB;
        let reserve = DISK_SPOOL_MIB;
        let chunk = DISK_SPOOL_MIB;
        let mut fixture = disk_spool_fixture(free, reserve, 2);
        let (first_session, second_session) = (fixture.sessions[0], fixture.sessions[1]);
        let (first_payload, first_digest) = disk_spool_payload(4 * DISK_SPOOL_MIB);
        let (second_payload, second_digest) = disk_spool_payload(4 * DISK_SPOOL_MIB);
        let first_declared = first_payload.len() as u64;
        let second_declared = second_payload.len() as u64;
        // The second fits alone and does not fit beside the first.
        assert!(second_declared + reserve <= free);
        assert!(second_declared + reserve > free - first_declared);
        let second_start =
            || disk_spool_canonical_start(second_session, second_declared, second_digest);
        let (stop_first, first_actor) = fixture.spawn_actor(0, "disk-spool-t3-first");

        // (1) The first append is admitted and held open after its start.
        let (first_messages, first_append) = fixture.open_append();
        disk_spool_send(
            &first_messages,
            disk_spool_canonical_start(first_session, first_declared, first_digest),
        )
        .await;
        disk_spool_wait_until("the first start is admitted and its file made", || {
            fixture.arriving() == first_declared && fixture.spool_file_len() == Some(0)
        })
        .await;

        // (2) The second, on its own clone of the state, is refused beside it.
        let status = fixture
            .run_append(vec![second_start()])
            .await
            .expect_err("the second does not fit beside the first");
        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert_eq!(
            status.message(),
            disk_spool_no_room_text(&fixture, second_declared, reserve, free, first_declared)
        );
        assert_eq!(
            fixture.spool_files().len(),
            1,
            "no file for the refused append"
        );
        assert_eq!(fixture.arriving(), first_declared);

        // (3) One chunk of the first lands: the count falls by it, and so does the disk.
        let mut first_chunks = first_payload.chunks(chunk as usize);
        disk_spool_send(
            &first_messages,
            append_chunk_message(first_session, first_chunks.next().unwrap().to_vec()),
        )
        .await;
        disk_spool_wait_until("the first chunk is counted", || {
            fixture.arriving() == first_declared - chunk
        })
        .await;
        assert_eq!(fixture.spool_file_len(), Some(chunk));
        fixture
            .free_bytes
            .store(free - chunk, std::sync::atomic::Ordering::SeqCst);
        let status = fixture
            .run_append(vec![second_start()])
            .await
            .expect_err("the second still does not fit");
        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert_eq!(
            status.message(),
            disk_spool_no_room_text(
                &fixture,
                second_declared,
                reserve,
                free - chunk,
                first_declared - chunk
            )
        );
        assert_eq!(fixture.arriving(), first_declared - chunk);

        // (4) The first append ends.
        if first_ends_by == "finish" {
            for rest in first_chunks {
                disk_spool_send(
                    &first_messages,
                    append_chunk_message(first_session, rest.to_vec()),
                )
                .await;
            }
            disk_spool_finish(
                first_messages,
                append_finish_message(first_session, first_digest),
            )
            .await;
            let record = disk_spool_reply(first_append)
                .await
                .expect("the first append is stored")
                .into_inner();
            assert_eq!(
                record.caller_object_id.as_deref(),
                Some("disk-spool-t3-first")
            );
        } else {
            // The handler's future is dropped while it waits for its next message.
            first_append.abort();
            let cancelled = tokio::time::timeout(DISK_SPOOL_WAIT, first_append)
                .await
                .expect("aborted handler ends")
                .expect_err("the handler was dropped");
            assert!(cancelled.is_cancelled());
        }
        assert_eq!(fixture.arriving(), 0, "{first_ends_by}");
        assert!(fixture.spool_files().is_empty(), "{first_ends_by}");

        // With the free space restored, the same second request is admitted and stored.
        fixture
            .free_bytes
            .store(free, std::sync::atomic::Ordering::SeqCst);
        let (stop_second, second_actor) = fixture.spawn_actor(1, "disk-spool-t3-second");
        let record = fixture
            .run_append(disk_spool_canonical_messages(
                second_session,
                &second_payload,
                second_digest,
            ))
            .await
            .expect("the second is admitted once the first is over")
            .into_inner();
        assert_eq!(
            record.caller_object_id.as_deref(),
            Some("disk-spool-t3-second")
        );
        assert_eq!(fixture.arriving(), 0, "both appends are over");

        stop_second.send(()).expect("second actor is running");
        let (second_seen, _) = second_actor.await.expect("second actor task");
        assert_eq!(
            second_seen
                .expect("the second AppendFinish reached its actor")
                .spool_bytes,
            second_payload
        );
        if first_ends_by == "finish" {
            stop_first.send(()).expect("first actor is running");
            let (first_seen, disconnects) = first_actor.await.expect("first actor task");
            assert_eq!(
                first_seen
                    .expect("the first AppendFinish reached its actor")
                    .spool_bytes,
                first_payload
            );
            assert_eq!(disconnects, 0);
        } else {
            // The dropped handler's owner guard disconnects its session; the actor
            // accepts that command and never sees an AppendFinish.
            disk_spool_wait_until("the dropped handler's disconnect reaches the actor", || {
                fixture
                    .disconnects_seen
                    .load(std::sync::atomic::Ordering::SeqCst)
                    == 1
            })
            .await;
            stop_first.send(()).expect("first actor is running");
            let (first_seen, disconnects) = first_actor.await.expect("first actor task");
            assert!(
                first_seen.is_none(),
                "no AppendFinish for a dropped handler"
            );
            assert_eq!(disconnects, 1);
        }
    }
}

/// T4: a disk that fills in the middle of a receive is refused with its own text and
/// leaves the session as it was: nothing reaches the drive actor, the pool keeps the
/// session, and the ingress dispatches a following append on it.
#[tokio::test]
async fn disk_spool_full_disk_mid_receive_leaves_the_session_usable() {
    for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
        let mut fixture = disk_spool_fixture(1024 * DISK_SPOOL_MIB, DISK_SPOOL_MIB, 1);
        let session_id = fixture.sessions[0];
        let (payload, digest) = disk_spool_payload(4 * DISK_SPOOL_MIB);
        // The write of the third chunk fails.
        crate::append_spool::write_fault::arm(&fixture.spool_dir, 2 * DISK_SPOOL_MIB, kind);

        let status = fixture
            .run_append(disk_spool_canonical_messages(session_id, &payload, digest))
            .await
            .expect_err("a full disk is refused");
        assert_eq!(status.code(), tonic::Code::ResourceExhausted, "{kind:?}");
        assert_eq!(
            status.message(),
            format!(
                "append spool is full: {} ran out of space after 2097152 bytes of this object; no tape was written",
                fixture.spool_dir.display()
            ),
            "{kind:?}"
        );
        assert!(fixture.spool_files().is_empty(), "{kind:?}");
        assert_eq!(fixture.arriving(), 0, "{kind:?}");
        assert!(fixture.drive_channel_is_empty(0), "{kind:?}");
        assert!(fixture.session_is_recorded(0), "{kind:?}");

        // A following append on the same session reaches the actor and returns its record.
        let (stop, actor) = fixture.spawn_actor(0, "disk-spool-t4-following");
        let record = fixture
            .run_append(disk_spool_canonical_messages(session_id, &payload, digest))
            .await
            .expect("the session accepts a following append")
            .into_inner();
        assert_eq!(
            record.caller_object_id.as_deref(),
            Some("disk-spool-t4-following")
        );
        stop.send(()).expect("actor is running");
        let (seen, disconnects) = actor.await.expect("actor task");
        assert_eq!(
            seen.expect("AppendFinish reached the actor").spool_bytes,
            payload
        );
        assert_eq!(disconnects, 0);
        assert_eq!(fixture.arriving(), 0, "{kind:?}");
    }

    // Any other write error keeps today's mapping.
    let mut fixture = disk_spool_fixture(1024 * DISK_SPOOL_MIB, DISK_SPOOL_MIB, 1);
    let session_id = fixture.sessions[0];
    let (payload, digest) = disk_spool_payload(4 * DISK_SPOOL_MIB);
    crate::append_spool::write_fault::arm(
        &fixture.spool_dir,
        2 * DISK_SPOOL_MIB,
        io::ErrorKind::PermissionDenied,
    );
    let status = fixture
        .run_append(disk_spool_canonical_messages(session_id, &payload, digest))
        .await
        .expect_err("a failed write is refused");
    assert_eq!(status.code(), tonic::Code::Internal);
    assert!(
        status.message().starts_with("write append spool: write "),
        "{status}"
    );
    assert!(fixture.spool_files().is_empty());
    assert_eq!(fixture.arriving(), 0);
    assert!(fixture.drive_channel_is_empty(0));
    assert!(fixture.session_is_recorded(0));
}

/// T5: a memory spool is untouched: the same object is refused with today's budget text.
#[tokio::test]
async fn disk_spool_rule_leaves_a_memory_spool_untouched() {
    let mut fixture = memory_spool_fixture(1);
    let session_id = fixture.sessions[0];
    let (payload, digest) = disk_spool_payload(8 * DISK_SPOOL_MIB);

    let status = fixture
        .run_append(disk_spool_canonical_messages(session_id, &payload, digest))
        .await
        .expect_err("a memory spool refuses an object over its budget");
    assert_eq!(status.code(), tonic::Code::ResourceExhausted);
    assert_eq!(
        status.message(),
        format!(
            "append spool request 8388608 bytes exceeds effective daemon.spool_tmpfs_ram_budget 1048576 bytes for {}; overflow-to-disk is not implemented",
            fixture.spool_dir.display()
        )
    );
    assert!(fixture.spool_files().is_empty());
    assert_eq!(fixture.arriving(), 0);
    assert!(fixture.drive_channel_is_empty(0));
}

/// T5b: a memory spool still takes an I/O memory permit for each chunk.
#[tokio::test]
async fn memory_spool_refuses_the_chunk_that_passes_the_io_memory_ceiling() {
    let mut fixture = memory_spool_fixture(1);
    // The budget admits the object; the ceiling of 1 MiB does not.
    fixture.state.spool_budget_bytes = Some(8 * DISK_SPOOL_MIB);
    let session_id = fixture.sessions[0];
    let (payload, digest) = disk_spool_payload(8 * DISK_SPOOL_MIB);

    let status = fixture
        .run_append(disk_spool_canonical_messages(session_id, &payload, digest))
        .await
        .expect_err("the second chunk passes the ceiling");
    assert_eq!(status.code(), tonic::Code::ResourceExhausted);
    assert!(
        status.message().starts_with(
            "append spool growth of 1048576 bytes exceeds remaining daemon.io_memory_ceiling capacity"
        ),
        "{status}"
    );
    assert!(fixture.spool_files().is_empty());
    assert_eq!(fixture.io_memory_in_use(), 0);
    assert!(fixture.drive_channel_is_empty(0));
}

#[test]
fn actor_from_request_uses_metadata_fallback_when_no_peer_cert() {
    let mut request = Request::new(());
    request
        .metadata_mut()
        .insert("x-remanence-actor", "operator-a".parse().unwrap());

    assert_eq!(
        actor_from_request(&request),
        AuditActor::Service("operator-a".to_string())
    );
}

#[test]
fn actor_from_request_defaults_to_system_without_identity() {
    assert_eq!(actor_from_request(&Request::new(())), AuditActor::System);
}

#[test]
fn manual_finalize_fingerprint_binds_presence_actor_and_exact_reason() {
    let tape_uuid = [0x11; 16];
    let baseline = manual_finalize_request_fingerprint(
        tape_uuid,
        Some("slow-pool"),
        "service:operator-a",
        b"ship copy offsite",
    );
    assert_ne!(
        baseline,
        manual_finalize_request_fingerprint(
            tape_uuid,
            None,
            "service:operator-a",
            b"ship copy offsite",
        )
    );
    assert_ne!(
        baseline,
        manual_finalize_request_fingerprint(
            [0x12; 16],
            Some("slow-pool"),
            "service:operator-a",
            b"ship copy offsite",
        )
    );
    assert_ne!(
        baseline,
        manual_finalize_request_fingerprint(
            tape_uuid,
            Some("other-slow-pool"),
            "service:operator-a",
            b"ship copy offsite",
        )
    );
    assert_ne!(
        baseline,
        manual_finalize_request_fingerprint(
            tape_uuid,
            Some("slow-pool"),
            "service:operator-b",
            b"ship copy offsite",
        )
    );
    assert_ne!(
        baseline,
        manual_finalize_request_fingerprint(
            tape_uuid,
            Some("slow-pool"),
            "service:operator-a",
            b" ship copy offsite ",
        )
    );
    assert_eq!(
        baseline,
        manual_finalize_request_fingerprint(
            tape_uuid,
            Some("slow-pool"),
            "service:operator-a",
            b"ship copy offsite",
        )
    );
}

#[test]
fn manual_finalize_changed_fields_conflict_after_catalog_restart() {
    use remanence_state::library_log::{self as lib, AuthorityError, FoldError};
    use remanence_state::library_runtime::{LibraryRuntime, RuntimeError};

    let mut typed = TypedRoot::open();
    let paths = typed.paths().clone();
    let catalog = typed.catalog();
    let runtime = catalog.library_runtime().expect("attached catalog");
    let library_uuid = runtime.manifest().library_uuid();
    let actor_fingerprint = "service:operator-a";
    let actor = lib::AuditActor::Service("operator-a".into());
    let idempotency_key = Uuid::from_u128(0xf101);
    let tape_uuid = [0x11; 16];
    let baseline = manual_finalize_request_fingerprint(
        tape_uuid,
        Some("slow-pool"),
        actor_fingerprint,
        b"ship copy offsite",
    );
    let accepted = lib::Accepted {
        actor_fingerprint: actor_fingerprint.into(),
        idempotency_key: Some(*idempotency_key.as_bytes()),
        request_fingerprint: baseline,
        subject: Some(Uuid::from_bytes(tape_uuid).to_string().as_str().into()),
    };
    let operation_id = runtime
        .begin_manual_finalization(accepted.clone(), actor.clone())
        .expect("register baseline request");
    drop(runtime);
    drop(catalog);
    typed.release();
    let before = cu2ft_checked_received(&paths, library_uuid);
    let original = before
        .iter()
        .find_map(|(record, _)| {
            let operation = record.operation_recorded()?;
            if operation.operation == operation_id
                && operation.kind == lib::OperationKind::FinalizeTape
            {
                if let lib::OperationEvent::Accepted(value) = &operation.event {
                    return Some(value);
                }
            }
            None
        })
        .expect("the minted operation has its original full Accepted record");
    assert_eq!(original, &accepted);
    let reopen = || {
        let lock = remanence_state::StateLockGuard::acquire(&paths.state_dir)
            .expect("release prior owners before restart");
        let runtime = LibraryRuntime::open(&paths, true, Arc::new(lock))
            .expect("restart authority on the same manifest");
        let catalog = remanence_state::projector::open(&paths.sqlite_path)
            .expect("restart catalog")
            .with_library_runtime(runtime.clone());
        (runtime, catalog)
    };
    let changed_fingerprints = [
        manual_finalize_request_fingerprint(
            [0x12; 16],
            Some("slow-pool"),
            actor_fingerprint,
            b"ship copy offsite",
        ),
        manual_finalize_request_fingerprint(
            tape_uuid,
            Some("other-slow-pool"),
            actor_fingerprint,
            b"ship copy offsite",
        ),
        manual_finalize_request_fingerprint(
            tape_uuid,
            Some("slow-pool"),
            actor_fingerprint,
            b"ship the copy offsite",
        ),
    ];
    for changed_fingerprint in changed_fingerprints {
        assert_ne!(changed_fingerprint, baseline);
        let (runtime, catalog) = reopen();
        // Hold actor, key and original subject fixed: only the digest changes.
        let conflict = runtime
            .begin_manual_finalization(
                lib::Accepted {
                    request_fingerprint: changed_fingerprint,
                    ..accepted.clone()
                },
                actor.clone(),
            )
            .expect_err("changed request must conflict after restart");
        assert!(matches!(
            conflict,
            RuntimeError::Authority(AuthorityError::Store(lib::store::StoreError::Fold(
                FoldError::ConflictingDuplicate
            )))
        ));
        drop(catalog);
        drop(runtime);
        assert_eq!(cu2ft_checked_received(&paths, library_uuid), before);
    }
    let (runtime, catalog) = reopen();
    assert_eq!(
        runtime
            .begin_manual_finalization(accepted, actor)
            .expect("exact open retry returns the original operation"),
        operation_id
    );
    drop(catalog);
    drop(runtime);
    assert_eq!(cu2ft_checked_received(&paths, library_uuid), before);
}

#[test]
fn auth_role_parser_accepts_spec_roles_and_subject_prefixes() {
    assert_eq!(parse_client_role("readonly"), Some(ClientRole::Readonly));
    assert_eq!(
        parse_client_role("role:orchestrator"),
        Some(ClientRole::Orchestrator)
    );
    assert_eq!(
        parse_client_role("remanence-role=operator"),
        Some(ClientRole::Operator)
    );
    assert_eq!(
        parse_client_role("Role:Operator"),
        Some(ClientRole::Operator)
    );
    assert_eq!(parse_client_role("admin"), Some(ClientRole::Admin));
    assert_eq!(parse_client_role("system"), Some(ClientRole::System));
    assert_eq!(parse_client_role("writer"), None);
}

#[test]
fn certificate_role_requires_remanence_prefix() {
    assert_eq!(
        parse_certificate_role_attribute("remanence-role=operator"),
        Some(ClientRole::Operator)
    );
    assert_eq!(
        parse_certificate_role_attribute("Remanence-Role:Admin"),
        Some(ClientRole::Admin)
    );
    // A human-chosen subject value must never grant a role from a
    // certificate: bare words and generic prefixes are rejected.
    assert_eq!(parse_certificate_role_attribute("operator"), None);
    assert_eq!(parse_certificate_role_attribute("admin"), None);
    assert_eq!(parse_certificate_role_attribute("role=admin"), None);
    assert_eq!(parse_certificate_role_attribute("role:operator"), None);
}

#[test]
fn auth_role_parser_reads_mtls_certificate_subject() {
    // CN = "remanence-role=orchestrator" — the only certificate
    // form that grants a role.
    const CERT: &[u8] = b"-----BEGIN CERTIFICATE-----
MIICKDCCAZGgAwIBAgIUSC6Pz9m7L+r7OACC/z3EyzxjlukwDQYJKoZIhvcNAQEL
BQAwJjEkMCIGA1UEAwwbcmVtYW5lbmNlLXJvbGU9b3JjaGVzdHJhdG9yMB4XDTI2
MDYxMDA5MzYxM1oXDTI3MDYxMDA5MzYxM1owJjEkMCIGA1UEAwwbcmVtYW5lbmNl
LXJvbGU9b3JjaGVzdHJhdG9yMIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDT
Oj3oJ5Mj+bwA9KUTNWM6Sn7085JZJFyWXFYnnTCXGeQKcFB/4hWtNT4RzNOPOuHE
yenUAdnjERB0Q88+ZGiCFW0a7mqVgGvIQ0ALe5hUtDbr1C/L5PVnTPdJL6qx05tW
AFKiFiSgTZCf5jXmUL8ijJk6PwaWsziX78aowc8ahQIDAQABo1MwUTAdBgNVHQ4E
FgQUC6w9intd3BWy5ndUax7FvPuFys0wHwYDVR0jBBgwFoAUC6w9intd3BWy5ndU
ax7FvPuFys0wDwYDVR0TAQH/BAUwAwEB/zANBgkqhkiG9w0BAQsFAAOBgQBHhl8C
ut8itrK85Q5dfBXf9PF+VO2mBDwygxFHq2zGc7h+adH22nDP5O9ruYp0f6CO/YE+
UCR1Of7847/e0wZzH2MZWiSxwbcPPO9IbLLfJcL9+WOZDuLlbJOlSW3fsQjuCK/3
0BJvX603jdLLX35ExjbI9rZf+ljSS7BGLFDHBA==
-----END CERTIFICATE-----
";
    let (_, pem) = x509_parser::pem::parse_x509_pem(CERT).expect("parse pem");

    assert_eq!(
        role_from_certificate_subject(&pem.contents),
        Some(ClientRole::Orchestrator)
    );
}

#[test]
fn auth_role_certificate_ignores_unprefixed_subject_values() {
    // CN = "role:orchestrator" — the generic prefix (and any bare
    // role word) must NOT grant a role from a certificate subject;
    // such a client falls back to the Readonly default.
    const CERT: &[u8] = b"-----BEGIN CERTIFICATE-----
MIICFDCCAX2gAwIBAgIUWUo200SX/lizn4w3+toMUqWGebAwDQYJKoZIhvcNAQEL
BQAwHDEaMBgGA1UEAwwRcm9sZTpvcmNoZXN0cmF0b3IwHhcNMjYwNjEwMDYwOTQ1
WhcNMjYwNjExMDYwOTQ1WjAcMRowGAYDVQQDDBFyb2xlOm9yY2hlc3RyYXRvcjCB
nzANBgkqhkiG9w0BAQEFAAOBjQAwgYkCgYEAvlexVTSFywY/KmuOrb/JcWHZRe+k
+4xTSSoli2GPVtLLbtG20P8M2f3ztgmspofWYEHizDTAazEDUVpuNVMArHxtCYkl
F870VaNGqNLQbuO7RTuxZBdBsPx53r4r9+y98EoMXaIDY9fr+KLHCVbRM95fdVoE
SbZhirGgZDzedZUCAwEAAaNTMFEwHQYDVR0OBBYEFErl+mpvQQw8/j/Wtwleg0Hj
SuTbMB8GA1UdIwQYMBaAFErl+mpvQQw8/j/Wtwleg0HjSuTbMA8GA1UdEwEB/wQF
MAMBAf8wDQYJKoZIhvcNAQELBQADgYEAp1gfrStgB/mqWv9CEp5RN4zzHRK4M52m
Hr4Eecw8Zz+C5rD4eTUvlTEVUuOHsHkXm3/KYkp5Emw3ncNvtjnrc5eKRalaj59Z
hZqLlGKuZLlibfY5VIYyxzQ1tuZlG7PFCKFjOmT8xoY7/nysfaITmwD7JazQPELZ
BCw3Wyv2UWY=
-----END CERTIFICATE-----
";
    let (_, pem) = x509_parser::pem::parse_x509_pem(CERT).expect("parse pem");

    assert_eq!(role_from_certificate_subject(&pem.contents), None);
}

#[test]
fn authorization_allows_readonly_reads_but_denies_writes() {
    let mut request = Request::new(());
    request
        .metadata_mut()
        .insert("x-remanence-role", "readonly".parse().unwrap());

    assert!(authorize_request(&request, AuthPermission::Read).is_ok());
    assert!(authorize_request(&request, AuthPermission::ReadTape).is_ok());
    assert_eq!(
        authorize_request(&request, AuthPermission::Write)
            .expect_err("readonly must not write")
            .code(),
        tonic::Code::PermissionDenied
    );
}

#[test]
fn authorization_denies_operator_write_but_allows_robotics() {
    let mut request = Request::new(());
    request
        .metadata_mut()
        .insert("x-remanence-role", "operator".parse().unwrap());

    assert!(authorize_request(&request, AuthPermission::Robotics).is_ok());
    assert_eq!(
        authorize_request(&request, AuthPermission::Write)
            .expect_err("operator must not write")
            .code(),
        tonic::Code::PermissionDenied
    );
}

#[test]
fn authorization_matrix_covers_drive_stewardship_mutations() {
    let cases = [
        (ClientRole::System, true, true, true),
        (ClientRole::Admin, true, true, false),
        (ClientRole::Orchestrator, true, true, false),
        (ClientRole::Operator, false, true, false),
        (ClientRole::Readonly, false, false, false),
    ];
    for (role, annotate, robotics, lifecycle) in cases {
        assert_eq!(
            role.allows(AuthPermission::Write),
            annotate,
            "{role:?} AnnotateDrive/Write"
        );
        assert_eq!(
            role.allows(AuthPermission::Robotics),
            robotics,
            "{role:?} PollDrive/CleanDrive/AckAlarm/Robotics"
        );
        assert_eq!(
            role.allows(AuthPermission::Lifecycle),
            lifecycle,
            "{role:?} RetireDrive/Lifecycle"
        );
    }
}

#[tokio::test]
async fn write_session_rejects_readonly_role_before_validation() {
    let (_typed, state) = typed_state(TypedRoot::open());
    let service = state.write_session_service();
    let mut request = Request::new(pb::OpenWriteSessionRequest {
        target: None,
        body_format: None,
        idempotency_key: None,
        recover_session_id: None,
    });
    request
        .metadata_mut()
        .insert("x-remanence-role", "readonly".parse().unwrap());

    let err = pb::write_session_service_server::WriteSessionService::open_write_session(
        &service, request,
    )
    .await
    .expect_err("readonly write must be rejected before request validation");
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
}

#[test]
fn unimplemented_idempotency_rejects_only_non_empty_keys() {
    reject_unimplemented_idempotency(None, "TestRpc").expect("absent key");
    reject_unimplemented_idempotency(Some(&pb::IdempotencyKey { value: Vec::new() }), "TestRpc")
        .expect("empty key");

    let err =
        reject_unimplemented_idempotency(Some(&pb::IdempotencyKey { value: vec![1] }), "TestRpc")
            .expect_err("malformed key rejected before feature gate");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);

    let err = reject_unimplemented_idempotency(
        Some(&pb::IdempotencyKey {
            value: Uuid::new_v4().as_bytes().to_vec(),
        }),
        "TestRpc",
    )
    .expect_err("non-empty valid key is not silently accepted");
    assert_eq!(err.code(), tonic::Code::Unimplemented);
}

#[tokio::test]
async fn write_session_rejects_idempotency_key_before_validation() {
    let (_typed, state) = typed_state(TypedRoot::open());
    let service = state.write_session_service();
    let err = pb::write_session_service_server::WriteSessionService::open_write_session(
        &service,
        Request::new(pb::OpenWriteSessionRequest {
            target: None,
            body_format: None,
            idempotency_key: Some(pb::IdempotencyKey {
                value: Uuid::new_v4().as_bytes().to_vec(),
            }),
            recover_session_id: None,
        }),
    )
    .await
    .expect_err("non-enforced idempotency key must fail before dispatch");
    assert_eq!(err.code(), tonic::Code::Unimplemented);
}

/// An absent body_format asks for the daemon default; a present but blank
/// one names no format and is malformed. Before the field carried presence
/// these were the same request on the wire.
#[tokio::test]
async fn write_session_separates_absent_body_format_from_a_blank_one() {
    let (_typed, state) = typed_state(TypedRoot::open());
    let service = state.write_session_service();
    let open = |body_format| {
        pb::write_session_service_server::WriteSessionService::open_write_session(
            &service,
            Request::new(pb::OpenWriteSessionRequest {
                target: None,
                body_format,
                idempotency_key: None,
                recover_session_id: None,
            }),
        )
    };

    let absent = open(None)
        .await
        .expect_err("no target, so the open fails either way");
    assert_eq!(
        absent.code(),
        tonic::Code::InvalidArgument,
        "absent body_format must take the default and fall through to the target check"
    );
    assert!(
        absent.message().contains("target"),
        "absent body_format must not itself be the complaint: {absent}"
    );

    let blank = open(Some("   ".to_string()))
        .await
        .expect_err("a blank body_format is malformed");
    assert_eq!(blank.code(), tonic::Code::InvalidArgument);
    assert!(
        blank.message().contains("body_format"),
        "a supplied-but-blank body_format must be refused by name: {blank}"
    );
}

#[tokio::test]
async fn cancel_audit_records_request_actor() {
    use remanence_state::library_log as lib;
    let (mut typed, state) = typed_state(TypedRoot::open());
    let tape = [0x5A; 16];
    let fingerprint = {
        let mut hash = Sha256::new();
        hash.update(b"tape_verification\0");
        hash.update(tape);
        hash.finalize().into()
    };
    let operation_id = state
        .accept_owner_request(
            AuditActor::Service("submitter".into()),
            "tape_verification",
            "tape",
            Uuid::from_bytes(tape).to_string(),
            fingerprint,
        )
        .expect("accept tape verification fixture");
    let actor = AuditActor::Service("operator-a".to_string());
    state
        .record_cancel_requested(actor.clone(), operation_id, "tape_verification")
        .expect("record cancel");
    assert_no_legacy_audit_records(&state);
    drop(state);
    let records = typed.operation_chain(operation_id).await;
    assert_eq!(records.len(), 2);
    assert!(records
        .iter()
        .all(|r| r.kind == lib::OperationKind::TapeVerification));
    assert!(matches!(records[0].event, lib::OperationEvent::Accepted(_)));
    assert_eq!(records[0].actor, AuditActor::Service("submitter".into()));
    assert_eq!(records[1].actor, actor);
    assert_eq!(
        records[1].event,
        lib::OperationEvent::CancelRequested(lib::Unit)
    );
    let operations = typed
        .records(|record| record.operation_recorded().map(|value| value.operation))
        .await;
    assert_eq!(
        operations,
        vec![*operation_id.as_bytes(); 2],
        "whole-log operation IDs found: {operations:?}"
    );
}

/// With a library runtime, a cancel that lands before the operation publishes its first
/// status still reaches the typed log, under the kind it was registered with and the actor
/// of the cancelling request. The legacy audit log is not written.
#[tokio::test]
async fn cancel_before_first_publish_records_typed_cancel_requested() {
    use crate::pb::daemon_server::Daemon;
    use remanence_state::library_log as lib;

    let mut typed = TypedRoot::open();
    let state = typed.api_state();
    let id = state
        .accept_owner_request(
            AuditActor::Service("submitter".into()),
            "reconcile_tape",
            "tape",
            Uuid::from_bytes([0x5A; 16]).to_string(),
            [0x44; 32],
        )
        .expect("accept reconcile_tape");
    let handle = state.operations.register(id, "reconcile_tape");
    assert!(
        state.operations.latest(&id).is_none(),
        "the operation has published nothing yet"
    );
    let daemon = state.daemon_service();
    let cancel = || {
        let mut request = Request::new(pb::CancelOperationRequest {
            operation_id: id.as_bytes().to_vec(),
            idempotency_key: None,
            force: false,
        });
        request
            .metadata_mut()
            .insert("x-remanence-actor", "operator-a".parse().unwrap());
        request
    };

    let first = Daemon::cancel_operation(&daemon, cancel())
        .await
        .expect("first cancel")
        .into_inner();
    assert_eq!(first.detail, "cancellation requested");
    assert!(handle.is_cancelled());
    Daemon::cancel_operation(&daemon, cancel())
        .await
        .expect("a repeated cancel is accepted");

    assert_no_legacy_audit_records(&state);
    drop((daemon, handle, state));
    let chain = typed.operation_chain(id).await;
    assert_eq!(
        chain.iter().map(|r| r.kind).collect::<Vec<_>>(),
        [lib::OperationKind::ReconcileTape; 2],
    );
    assert_eq!(chain.len(), 2, "the repeat appended nothing: {chain:?}");
    assert!(matches!(chain[0].event, lib::OperationEvent::Accepted(_)));
    assert_eq!(chain[0].actor, AuditActor::Service("submitter".into()));
    assert_eq!(
        chain[1].event,
        lib::OperationEvent::CancelRequested(lib::Unit)
    );
    assert_eq!(chain[1].actor, AuditActor::Service("operator-a".into()));
}

/// With a library runtime, ReconcileTape is refused before the tape is resolved, a library
/// is reserved, an operation is accepted or anything is loaded. This state has no drive
/// pool, so a refusal that followed `drive_pool()?` would answer `Unavailable`.
#[tokio::test]
async fn reconcile_tape_typed_is_deferred_before_any_load() {
    use crate::pb::catalog_server::Catalog;
    use remanence_state::library_log as lib;

    let mut typed = TypedRoot::open();
    let state = typed.api_state();
    let service = state.catalog_service();
    let mut request = Request::new(pb::ReconcileTapeRequest {
        tape_uuid: vec![0x5B; 16],
        idempotency_key: None,
    });
    request
        .metadata_mut()
        .insert("x-remanence-actor", "operator-a".parse().unwrap());

    let refused = Catalog::reconcile_tape(&service, request)
        .await
        .expect_err("a tape cannot be reconciled from a scan yet");
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        refused.message(),
        "ReconcileTapeDeferred: reconciling a tape from a physical scan is deferred; no tape was loaded or scanned"
    );
    assert!(
        state.index().unwrap().list_operations().unwrap().is_empty(),
        "the refusal accepted no operation"
    );
    assert_no_legacy_audit_records(&state);

    drop((service, state));
    let recorded = typed
        .records(|record| {
            matches!(
                record.tag(),
                lib::Tag::DriveDecision | lib::Tag::OperationRecorded
            )
            .then_some(())
        })
        .await;
    assert!(
        recorded.is_empty(),
        "the refusal recorded {} typed record(s)",
        recorded.len()
    );
}

#[tokio::test]
async fn library_request_audit_records_request_actor() {
    use remanence_state::library_log as lib;
    let (mut typed, state) = typed_state(TypedRoot::open());
    let actor = AuditActor::Service("operator-a".to_string());
    let fingerprint = crate::operation_source::robotics_fingerprint(
        "LIB001",
        &crate::write_owner::RoboticsAction::Refresh,
    );
    let operation_id = state
        .accept_owner_request(
            actor.clone(),
            "refresh_inventory",
            "library",
            "LIB001".into(),
            fingerprint,
        )
        .expect("accept library request");
    assert_no_legacy_audit_records(&state);
    drop(state);
    let records = typed.operation_chain(operation_id).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].actor, actor);
    assert_eq!(records[0].kind, lib::OperationKind::RefreshInventory);
    let lib::OperationEvent::Accepted(accepted) = &records[0].event else {
        panic!("expected RefreshInventory acceptance: {records:?}");
    };
    assert_eq!(
        accepted.subject.as_ref().map(|subject| subject.as_str()),
        Some("LIB001")
    );
    assert_eq!(accepted.request_fingerprint, fingerprint);
    let operations = typed
        .records(|record| record.operation_recorded().map(|value| value.operation))
        .await;
    assert_eq!(
        operations,
        vec![*operation_id.as_bytes(); 1],
        "whole-log operation IDs found: {operations:?}"
    );
}

fn test_scheme() -> ParityScheme {
    ParityScheme {
        id: SchemeId::new_static("rs-test"),
        data_blocks_per_stripe: 2,
        parity_blocks_per_stripe: 1,
        stripes_per_neighborhood: 3,
    }
}

fn project_pool(index: &mut CatalogIndex, pool_id: &str) {
    index
        .upsert_tape_pool_projection(TapePoolProjectionInput {
            pool_id: pool_id.to_string(),
            display_name: Some(pool_id.to_string()),
            copy_class: None,
            content_class: None,
            created_at_utc: Some("2026-05-28T09:00:00Z".to_string()),
        })
        .expect("project pool");
}

fn pool_config(pool_id: &str) -> TapePoolConfig {
    TapePoolConfig {
        scheme: None,
        id: pool_id.trim().to_string(),
        display_name: None,
        copy_class: None,
        content_class: None,
        selection_policy: PoolSelectionPolicyName::CompleteOrFill,
        watermark_low: 0.92,
        watermark_high: 0.97,
        capacity_cap_bytes: None,
        block_size_bytes: u64::from(API_SESSION_BLOCK_SIZE),
        min_object_size_bytes: 0,
    }
}

fn pool_config_with_block_size(pool_id: &str, block_size: u32) -> TapePoolConfig {
    let mut cfg = pool_config(pool_id);
    cfg.block_size_bytes = u64::from(block_size);
    cfg
}

fn pool_config_with_watermarks(
    pool_id: &str,
    watermark_low: f64,
    watermark_high: f64,
    min_object_size_bytes: u64,
) -> TapePoolConfig {
    TapePoolConfig {
        scheme: None,
        id: pool_id.to_string(),
        display_name: None,
        copy_class: None,
        content_class: None,
        selection_policy: PoolSelectionPolicyName::CompleteOrFill,
        watermark_low,
        watermark_high,
        capacity_cap_bytes: None,
        block_size_bytes: u64::from(API_SESSION_BLOCK_SIZE),
        min_object_size_bytes,
    }
}

fn project_eligible_tape(index: &mut CatalogIndex, pool_id: &str, tape_uuid: [u8; 16]) {
    project_eligible_tape_with_voltag(
        index,
        pool_id,
        tape_uuid,
        format!("RMN{:03}L9", tape_uuid[0]).as_str(),
    );
}

fn project_eligible_tape_with_block_size(
    index: &mut CatalogIndex,
    pool_id: &str,
    tape_uuid: [u8; 16],
    block_size: u32,
) {
    index
        .provision_tape(ProvisionTapeInput {
            tape_uuid,
            voltag: format!("RMN{:03}L9", tape_uuid[0]),
            block_size,
            parity: ParityConfig::Scheme(remanence_parity::default_scheme_for_block_size(
                block_size,
            )),
            force: false,
        })
        .expect("provision parity tape");
    index
        .project_tape_pool_membership(tape_uuid, pool_id)
        .expect("project tape pool membership");
}

fn project_eligible_tape_with_voltag(
    index: &mut CatalogIndex,
    pool_id: &str,
    tape_uuid: [u8; 16],
    voltag: &str,
) {
    index
        .provision_tape(ProvisionTapeInput {
            tape_uuid,
            voltag: voltag.to_string(),
            block_size: API_SESSION_BLOCK_SIZE,
            parity: ParityConfig::Scheme(test_scheme()),
            force: false,
        })
        .expect("provision parity tape");
    index
        .project_tape_pool_membership(tape_uuid, pool_id)
        .expect("assign tape to pool");
}

fn project_no_parity_tape_usage(
    index: &mut CatalogIndex,
    tape_uuid: [u8; 16],
    total_committed_ordinals: u64,
) {
    index
        .project_committed_tape_file_bundle(
            TapeJournalIndexInput {
                tape_uuid,
                block_size: API_SESSION_BLOCK_SIZE,
                scheme: None,
                journal_offset_bytes: 0,
            },
            &FileRowsReport {
                kind: FileRowsKind::Object,
                entries: vec![TapeFileEntry {
                    tape_file_number: 1,
                    kind: TapeFileKind::Object,
                    block_count: total_committed_ordinals,
                    physical_start_hint: Some(0),
                    object_id: None,
                    first_parity_data_ordinal: None,
                    epoch_id: None,
                    protected_ordinal_start: None,
                    protected_ordinal_end_exclusive: None,
                    canonical_metadata_hash: None,
                    object_recovery_row: None,
                }],
                highest_protected_ordinal: 0,
                total_committed_ordinals,
            },
        )
        .expect("project no-parity tape usage");
}

fn project_no_parity_tape(index: &mut CatalogIndex, pool_id: &str, tape_uuid: [u8; 16]) {
    project_no_parity_tape_with_block_size(index, pool_id, tape_uuid, API_SESSION_BLOCK_SIZE);
}

fn append_checkpoint_record(checkpoint_dir: &Path, tape_uuid: [u8; 16]) {
    let journal =
        remanence_state::authority::fixtures::AuthorityBuilder::new(checkpoint_dir, tape_uuid)
            .build()
            .expect("open checkpoint journal");
    journal
        .append(&selection_checkpoint_record(tape_uuid))
        .expect("append checkpoint record");
}

fn selection_checkpoint_record(tape_uuid: [u8; 16]) -> remanence_state::CommitFixture {
    const PAYLOAD: &[u8] = b"checkpoint selection test payload";
    let object_uuid = Uuid::from_bytes([0x51; 16]);
    let content_sha256 = Sha256::digest(PAYLOAD).to_vec();
    remanence_state::CommitFixture {
        ordinal: 1,
        committed_object_count: 1,
        eod_partition: 0,
        eod_lba: 6,
        tape_uuid,
        batch_id: [0x42; 16],
        next_tape_file_number: 2,
        block_size: API_SESSION_BLOCK_SIZE,
        objects: vec![remanence_state::ObjectProjectionFixture {
            object: NativeObjectProjectionInput {
                object_id: object_uuid.to_string(),
                caller_object_id: Some("checkpoint-selection-test".to_string()),
                body_format: "rem-object-v1".to_string(),
                logical_size_bytes: Some(PAYLOAD.len() as u64),
                content_hash: Some(content_sha256.clone()),
                metadata_hash: Some(vec![0x22; 32]),
                created_at_utc: Some("2026-07-21T00:00:00Z".to_string()),
            },
            files: vec![NativeObjectFileProjectionInput {
                object_id: object_uuid.to_string(),
                file_id: "checkpoint-selection-file".to_string(),
                path: "payload.bin".to_string(),
                size_bytes: PAYLOAD.len() as u64,
                file_sha256: content_sha256,
                first_chunk_lba: Some(1),
                chunk_count: 1,
                mtime: Some("0".to_string()),
                executable: Some(false),
            }],
            instance: NativeObjectInstanceProjectionInput {
                object_id: object_uuid.to_string(),
                tape_uuid,
                tape_file_number: 1,
                first_body_lba: 0,
                first_parity_data_ordinal: None,
                protected_until_ordinal: None,
                status: "committed".to_string(),
                representation: OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT.to_string(),
                recipient_epoch_ids: None,
                metadata_frame_len: None,
                plaintext_digest: Some(vec![0x33; 32]),
                stored_digest: Some(vec![0x33; 32]),
            },
            block_size: API_SESSION_BLOCK_SIZE,
            block_count: 3,
            fresh_tape: true,
            total_committed_ordinals: 3,
            object_recovery_row: remanence_state::ObjectRecoveryFixture {
                tape_file_number: 1,
                stored_block_count: 3,
                object_id: object_uuid.to_string().into_bytes(),
                representation: remanence_state::ObjectRecoveryFixtureRepresentation::Plaintext {
                    manifest_first_chunk_lba: 1,
                    manifest_size_bytes: 1,
                    manifest_chunk_count: 1,
                    manifest_sha256: [0x44; 32],
                },
            },
        }],
        scheme: None,
        object_tape_file_bundles: Vec::new(),
        barrier_bundle: None,
        terminal_finalization: None,
        sealed_after_write: false,
        seal_due: None,
    }
}

#[test]
fn direct_reconciliation_projects_cross_tape_identity_before_retry_selection() {
    const PAYLOAD: &[u8] = b"checkpoint selection test payload";
    let temp = tempfile::Builder::new()
        .prefix("remanence-direct-global-checkpoint-replay-")
        .tempdir()
        .expect("tempdir");
    let config_text = format!(
        r#"
[daemon]
state_dir = "{0}"
default_idle_timeout_seconds = 1800
read_only = false

[[tape_pools]]
id = "direct-replay"

[[tape_pool_rules]]
prefix = "DRP"
pool_id = "direct-replay"

[journal]
dir = "{0}/journals"
require_trusted_volume = false

[audit]
dir = "{0}/audit"
fsync = true

[index]
sqlite_path = "{0}/index/rem-state.sqlite"

[cache]
tape_catalog_dir = "{0}/cache/tapes"
"#,
        temp.path().display()
    );
    let config = remanence_state::parse_config_toml(&config_text).expect("parse config");
    let paths = remanence_state::StatePaths::from_config(temp.path().join("config.toml"), &config);
    let checkpoint_dir = paths.journal_dir.join("tapes");
    let mut state = StateHandle::open_with_config(paths, config).expect("open locked state");
    let tape_uuid = [0x93; 16];
    state
        .write_handle()
        .provision_tape(ProvisionTapeInput {
            tape_uuid,
            voltag: "DRP001L9".to_string(),
            block_size: API_SESSION_BLOCK_SIZE,
            parity: ParityConfig::None,
            force: false,
        })
        .expect("provision first tape");
    state
        .write_handle()
        .project_tape_pool_membership(tape_uuid, "direct-replay")
        .expect("assign first tape");
    append_checkpoint_record(&checkpoint_dir, tape_uuid);
    assert!(
        state
            .catalog()
            .get_native_object_by_pool_and_caller_object_id(
                "direct-replay",
                "checkpoint-selection-test",
            )
            .expect("query pre-reconcile identity")
            .is_none(),
        "the test must begin at the journal-fsync before-SQLite crash cut"
    );

    let source_path = temp.path().join("payload.bin");
    std::fs::write(&source_path, PAYLOAD).expect("write exact replay source");
    let request = WriteObjectToPoolRequest {
        pool_id: "direct-replay".to_string(),
        source: WriteObjectSource::Path(source_path.clone()),
        archive_path: "./payload.bin".into(),
        caller_object_id: "checkpoint-selection-test".to_string(),
        expected_content_sha256: None,
        expected_object_id: None,
        input_kind: WriteObjectInputKind::LogicalFile,
        representation: PoolWriteRepresentation::Plaintext,
    };
    let wrong_path = replay_committed_pool_write_from_state(
        &mut state,
        &WriteObjectToPoolRequest {
            pool_id: "direct-replay".to_string(),
            source: WriteObjectSource::Path(source_path.clone()),
            archive_path: "renamed.bin".into(),
            caller_object_id: "checkpoint-selection-test".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect_err("journal replay must reject a changed logical member path");
    assert!(matches!(
        wrong_path,
        PoolWriteError::CallerObjectIdArchivePathConflict { .. }
    ));

    let (_, recipients) = recipient_pair(0x72);
    let wrong_representation = replay_committed_pool_write_from_state(
        &mut state,
        &WriteObjectToPoolRequest {
            pool_id: "direct-replay".to_string(),
            source: WriteObjectSource::Path(source_path),
            archive_path: "./payload.bin".into(),
            caller_object_id: "checkpoint-selection-test".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Encrypted { recipients },
        },
    )
    .expect_err("journal replay must reject a changed stored representation");
    assert!(matches!(
        wrong_representation,
        PoolWriteError::CallerObjectIdRepresentationConflict { .. }
    ));

    let replay = replay_committed_pool_write_from_state(&mut state, &request)
        .expect("global host-only direct-write replay")
        .expect("durable checkpoint identity must replay before selection");
    assert!(replay.is_replay());

    assert!(
        state
            .catalog()
            .get_native_object_by_pool_and_caller_object_id(
                "direct-replay",
                "checkpoint-selection-test",
            )
            .expect("query reconciled identity")
            .is_some(),
        "a retry must see tape A's identity before it can select tape B"
    );
}

#[allow(dead_code)]
fn restart_cycle_checkpoint_record(
    tape_uuid: [u8; 16],
    ordinal: u64,
    object_byte: u8,
    object_tape_file: u64,
    block_count: u64,
    total_committed_ordinals: u64,
) -> remanence_state::CommitFixture {
    let object_uuid = Uuid::from_bytes([object_byte; 16]);
    remanence_state::CommitFixture {
        ordinal,
        committed_object_count: ordinal,
        eod_partition: 0,
        eod_lba: total_committed_ordinals + ordinal + 2,
        tape_uuid,
        batch_id: [0x60 + ordinal as u8; 16],
        next_tape_file_number: object_tape_file + 1,
        block_size: API_SESSION_BLOCK_SIZE,
        objects: vec![remanence_state::ObjectProjectionFixture {
            object: NativeObjectProjectionInput {
                object_id: object_uuid.to_string(),
                caller_object_id: Some(format!("restart-object-{ordinal}")),
                body_format: "rem-object-v1".to_string(),
                logical_size_bytes: Some(block_count * u64::from(API_SESSION_BLOCK_SIZE)),
                content_hash: Some(vec![object_byte; 32]),
                metadata_hash: Some(vec![object_byte.wrapping_add(1); 32]),
                created_at_utc: Some(format!("2026-07-21T00:00:0{ordinal}Z")),
            },
            files: Vec::new(),
            instance: NativeObjectInstanceProjectionInput {
                object_id: object_uuid.to_string(),
                tape_uuid,
                tape_file_number: object_tape_file,
                first_body_lba: 1,
                first_parity_data_ordinal: None,
                protected_until_ordinal: None,
                status: "committed".to_string(),
                representation: OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT.to_string(),
                recipient_epoch_ids: None,
                metadata_frame_len: None,
                plaintext_digest: Some(vec![object_byte.wrapping_add(2); 32]),
                stored_digest: Some(vec![object_byte.wrapping_add(2); 32]),
            },
            block_size: API_SESSION_BLOCK_SIZE,
            block_count,
            fresh_tape: ordinal == 1,
            total_committed_ordinals,
            object_recovery_row: remanence_state::ObjectRecoveryFixture {
                tape_file_number: object_tape_file,
                stored_block_count: block_count,
                object_id: object_uuid.to_string().into_bytes(),
                representation: remanence_state::ObjectRecoveryFixtureRepresentation::Plaintext {
                    manifest_first_chunk_lba: 1,
                    manifest_size_bytes: 1,
                    manifest_chunk_count: 1,
                    manifest_sha256: [object_byte.wrapping_add(1); 32],
                },
            },
        }],
        scheme: None,
        object_tape_file_bundles: Vec::new(),
        barrier_bundle: None,
        terminal_finalization: None,
        sealed_after_write: false,
        seal_due: None,
    }
}

#[test]
fn startup_replay_repairs_live_restart_cycle_partial_projection() {
    // Real closed writes supply native history; startup repairs a deliberately partial SQL image.
    use crate::engine::drive_adapter::tests::Fixture;
    use remanence_state::authority::{CatalogPayload, TapeAuthorityView};
    use remanence_state::{library_log as lib, tape_log as native};
    use std::io::Seek as _;

    let tape_uuid = [0x73; 16];
    let (f, mut state) = Fixture::initialized(false);
    // P1-30's consistency calls; Reprovision below supplies the actual provenance.
    state.record_rule_tape_pool_assignment(tape_uuid).unwrap();
    state
        .set_tape_generation(
            tape_uuid,
            remanence_state::MediaObservation {
                generation: LtoGen::Lto9,
                source: remanence_state::GenerationSource::Operator,
            },
        )
        .unwrap();
    let paths = state.paths().clone();
    let config = state.config().clone();
    let index_path = paths.sqlite_path.clone();
    let checkpoint_dir = config.journal.dir.join("tapes");
    let library_uuid = state.library_runtime().manifest().library_uuid();
    drop(state);
    let received = t1_checked_received(&paths, library_uuid);
    let provisions: Vec<_> = received
        .iter()
        .filter_map(|(record, _)| record.reprovision())
        .filter(|value| value.tape.uuid == tape_uuid)
        .collect();
    assert_eq!(provisions.len(), 1);
    let provision = provisions[0];
    assert_eq!(provision.tape.uuid, tape_uuid);
    assert_eq!(
        provision.label.as_ref().map(|value| value.as_str()),
        Some("HAND")
    );
    assert_eq!(
        provision.pool.as_ref().map(|value| value.as_str()),
        Some("default")
    );
    assert_eq!(
        provision.medium.family,
        lib::MediumFamily::Lto(LtoGen::Lto9)
    );
    assert_eq!(
        provision.medium.source,
        remanence_state::GenerationSource::Operator
    );
    assert_eq!(provision.medium.record_size, 262144);
    assert_eq!(provision.parity_scheme, None);

    let mut owner = f.owner(f.reopen().unwrap());
    let first = owner
        .write_checkpointed(f.request("restart-object-1"))
        .expect("fsync first checkpoint");
    let first_object_id = Uuid::from_bytes(first.object.object_id).to_string();
    assert_ne!(first.object.object_id, [0; 16]);
    let first_copies = owner
        .catalog_index()
        .find_native_object_instances(&first_object_id)
        .expect("query first copy through the live writer");
    assert_eq!(first_copies.len(), 1);
    assert_eq!(first_copies[0].object_id, first_object_id);
    assert_eq!(first_copies[0].tape_uuid, tape_uuid);
    assert_eq!(first_copies[0].tape_file_number, 1);
    assert_eq!(first_copies[0].status, "committed");
    owner.finish().unwrap();
    drop(owner);
    let state = f.reopen().expect("open bound state after first finish");
    let mut index = state.write_handle();
    replay_checkpoint_journal_projections(&mut index, &checkpoint_dir)
        .expect("project first checkpoint");
    drop(index);
    drop(state);
    let state = f.reopen().expect("restart after first checkpoint");
    let mut index = state.write_handle();
    replay_checkpoint_journal_projections(&mut index, &checkpoint_dir)
        .expect("startup replay after first kill");
    drop(index);
    drop(state);

    // P1-30's SQL-only cut, with every runtime released; the source logs remain intact.
    let cut_sequence =
        remanence_state::TapeAuthority::open(&checkpoint_dir, tape_uuid, &index_path)
            .unwrap()
            .freeze()
            .unwrap()
            .tape_summary()
            .last_closed_sequence;
    let saved = paths.state_dir.join("before-second-object.sqlite");
    rusqlite::Connection::open(&index_path)
        .unwrap()
        .execute("vacuum into ?1", [saved.to_str().unwrap()])
        .unwrap();
    let mut owner = f.owner(f.reopen().unwrap());
    let second = owner
        .write_checkpointed(f.request("restart-object-2"))
        .expect("fsync second checkpoint");
    let second_object_id = Uuid::from_bytes(second.object.object_id).to_string();
    assert_ne!(second.object.object_id, first.object.object_id);
    owner.finish().unwrap();
    drop(owner);

    // Capture the unique native Object report by the writer's returned ID before any fault.
    let authority =
        remanence_state::TapeAuthority::open(&checkpoint_dir, tape_uuid, &index_path).unwrap();
    let final_sequence = authority
        .freeze()
        .unwrap()
        .tape_summary()
        .last_closed_sequence;
    let mut second_reports = Vec::new();
    authority
        .visit_reports(&mut |report| {
            let summary = report.summary();
            report.visit_payloads(&mut |payload| {
                if let CatalogPayload::Object(object) = payload {
                    if object.object.object_id == second_object_id {
                        second_reports.push((
                            summary.ordinal,
                            report.commit().batch_id,
                            (**object).clone(),
                        ));
                    }
                }
                Ok(())
            })
        })
        .unwrap();
    assert_eq!(second_reports.len(), 1);
    let (s2, b2, second_payload) = second_reports.pop().unwrap();
    assert_eq!(second_payload.object.object_id, second_object_id);
    assert_eq!(second_payload.instance.tape_uuid, tape_uuid);
    assert_eq!(second_payload.instance.tape_file_number, 2);
    let second_metadata = second_payload.object;
    drop(authority);

    // Decode every frame independently. The sole Committed after the saved cut is object two's
    // closer; neither advertised report sequence nor batch is used to select it.
    let native_path =
        checkpoint_dir.join(format!("{}.remtape", Uuid::from_bytes(tape_uuid).simple()));
    let mut file = std::fs::File::open(native_path).unwrap();
    native::store::Header::decode(&mut file, tape_uuid).unwrap();
    let offset = file.stream_position().unwrap();
    let mut decoder = native::codec::Decoder::at(file, 1, offset);
    let mut decoded_closers = Vec::new();
    while let Some(frame) = decoder.next_frame().unwrap() {
        if let native::Record::Committed(commit) = frame.record {
            if frame.sequence > cut_sequence {
                decoded_closers.push((frame.sequence, commit.batch_id));
            }
        }
    }
    assert_eq!(decoder.tail(), native::codec::Tail::Complete);
    assert_eq!(decoded_closers.len(), 1);
    let (decoded_s2, decoded_b2) = decoded_closers[0];
    assert_eq!(s2, decoded_s2);
    assert_eq!(b2, decoded_b2);
    drop(decoder);

    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", index_path.display()));
        if path.exists() {
            std::fs::remove_file(path).unwrap();
        }
    }
    std::fs::rename(saved, &index_path).unwrap();
    let mut index = remanence_state::projector::open(&index_path)
        .map(|catalog| catalog.write_handle())
        .expect("open partial SQL image");
    index
        .upsert_native_object_projection(second_metadata.clone(), &[])
        .expect("project independently visible object metadata");
    // Phase (a): compatible metadata exists, but its native instance and file are absent.
    assert!(index
        .get_native_object(&second_object_id)
        .unwrap()
        .is_some());
    assert!(index
        .find_native_object_instances(&second_object_id)
        .unwrap()
        .is_empty());
    assert!(!index
        .list_tape_files(&tape_uuid)
        .unwrap()
        .iter()
        .any(|entry| entry.tape_file_number == 2 && entry.kind == "object"));
    assert_eq!(
        index.projected_through_sequence(tape_uuid).unwrap(),
        cut_sequence
    );
    assert!(cut_sequence < s2);
    drop(index);

    let mut state = f.reopen().expect("restart after projection kill");
    let mut index = state.write_handle();
    // Phase (b): the bound reopen repairs; this is measured before the helper runs.
    assert!(state.library_runtime().projection_lag(tape_uuid).is_none());
    let reopened_copies = index
        .find_native_object_instances(&second_object_id)
        .expect("query copy immediately after bound reopen");
    assert_eq!(reopened_copies.len(), 1);
    assert_eq!(reopened_copies[0].tape_uuid, tape_uuid);
    assert_eq!(reopened_copies[0].tape_file_number, 2);
    assert_eq!(reopened_copies[0].status, "committed");
    let reopened_files = index.list_tape_files(&tape_uuid).unwrap();
    let file2: Vec<_> = reopened_files
        .iter()
        .filter(|entry| entry.tape_file_number == 2 && entry.kind == "object")
        .collect();
    assert_eq!(file2.len(), 1);
    assert_eq!(
        file2[0].object_id.as_deref(),
        Some(second_object_id.as_str())
    );
    let reopened_mark = index.projected_through_sequence(tape_uuid).unwrap();
    assert_eq!(reopened_mark, final_sequence);
    assert!(reopened_mark >= s2);

    // Phase (c): the startup helper preserves the already repaired projection.
    let replay = replay_checkpoint_journal_projections(&mut index, &checkpoint_dir);
    replay.expect("journal-authoritative startup repair");
    let copies = index
        .find_native_object_instances(&second_object_id)
        .expect("query repaired copy");
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].tape_uuid, tape_uuid);
    assert_eq!(copies[0].tape_file_number, 2);
    let tape_files = index
        .list_tape_files(&tape_uuid)
        .expect("query repaired tape files");
    assert!(tape_files.iter().any(|entry| {
        entry.tape_file_number == 2
            && entry.kind == "object"
            && entry.object_id.as_deref() == Some(second_object_id.as_str())
    }));
    assert_eq!(copies, reopened_copies);
    assert_eq!(tape_files, reopened_files);
    assert_eq!(
        index.projected_through_sequence(tape_uuid).unwrap(),
        reopened_mark
    );

    for object_id in [&first_object_id, &second_object_id] {
        assert_eq!(
            index.find_native_object_instances(object_id).unwrap()[0].status,
            "committed"
        );
    }
    let retirement = state
        .retire_tape(RetireTapeInput {
            tape_uuid,
            reason: "restart-regression-retire".to_string(),
        })
        .expect("retire checkpoint tape");
    assert!(retirement.newly_retired);
    assert_eq!(retirement.released_voltag.as_deref(), Some("HAND"));
    assert_eq!(retirement.instances_marked_missing, 2);
    let retired_replay = replay_checkpoint_journal_projections(&mut index, &checkpoint_dir);
    retired_replay.expect("retired copy status is compatible with checkpoint history");
    assert_eq!(
        index
            .find_native_object_instances(&second_object_id)
            .expect("query retired checkpoint copy")[0]
            .status,
        "missing"
    );
    assert_eq!(
        index
            .find_native_object_instances(&first_object_id)
            .unwrap()[0]
            .status,
        "missing"
    );

    // Incremental replay preserves history; a full rebuild diagnoses the contradictory metadata.
    let mut divergent_object = second_metadata;
    divergent_object.content_hash = Some(vec![0xff; 32]);
    let divergent_upsert = index.upsert_native_object_projection(divergent_object, &[]);
    divergent_upsert.expect("seed contradictory SQLite object view");
    let incremental = replay_checkpoint_journal_projections(&mut index, &checkpoint_dir);
    incremental.expect("incremental startup does not compare historical payloads");
    let authority =
        remanence_state::TapeAuthority::open(&checkpoint_dir, tape_uuid, &index_path).unwrap();
    let rebuilt = index.rebuild_tape_log_projection(&[], &[authority.freeze().unwrap()]);
    let error = rebuilt.expect_err("contradictory projection must refuse full rebuild");
    let message = error.to_string();
    let expected_tape = format!("tape={}", Uuid::from_bytes(tape_uuid).simple());
    let expected_batch = format!("batch={}", Uuid::from_bytes(b2).simple());
    let expected_sequence = format!("sequence={s2}");
    assert!(message.contains(&expected_tape), "{message}");
    assert!(
        message
            .split_whitespace()
            .any(|token| token == expected_sequence),
        "{message}"
    );
    assert!(message.contains(&expected_batch), "{message}");
    assert!(message.contains(&second_object_id), "{message}");
    assert!(message.contains("log="), "{message}");
    assert!(message.contains("sqlite="), "{message}");
}

#[test]
fn startup_replay_retires_only_companion_only_manual_acceptance() {
    // Independent arrangements discriminate source disposition from disposable SQL images.
    use remanence_state::authority::{TapeAuthorityView, TapeAuthorityWriter};
    use remanence_state::library_log as lib;
    use remanence_state::library_runtime::terminal::ManualAcceptanceStatus;
    use remanence_state::tape_log::Record as NativeRecord;
    const SOURCE: [u8; 16] = [0x93; 16];
    const TARGET: [u8; 16] = [0x94; 16];
    let cases = [
        "absent_direct",
        "exact_direct",
        "absent_startup",
        "exact_startup",
        "archived",
        "at",
        "actor",
        "key",
        "fingerprint",
        "generation",
    ];
    for case in cases {
        for image in 0..if matches!(case, "at" | "actor" | "key" | "fingerprint" | "generation") {
            1
        } else {
            4
        } {
            let archived = case == "archived";
            let absent = case.starts_with("absent");
            let mismatch = ["at", "actor", "key", "fingerprint", "generation"]
                .iter()
                .position(|name| *name == case);
            let tapes = if archived {
                vec![(SOURCE, "RST003L9"), (TARGET, "RST004L9")]
            } else {
                vec![(SOURCE, "RST003L9")]
            };
            let mut root = TypedRoot::open_with_tapes(&tapes);
            let paths = root.paths().clone();
            let config = root.config();
            let library_uuid = root.library_uuid;
            root.release();
            let mut state =
                remanence_state::StateHandle::open_with_config(paths.clone(), config.clone())
                    .expect("open typed manual state");
            let source = t2_ordinary_native(&state, SOURCE, 0x74);
            let target = archived.then(|| t2_ordinary_native(&state, TARGET, 0x75));
            drop(state);
            let prefix = t1_checked_received(&paths, library_uuid);
            assert!(!prefix.is_empty());
            state = remanence_state::StateHandle::open_with_config(paths.clone(), config.clone())
                .unwrap();
            let request = lib::Accepted {
                actor_fingerprint: "user:restart-operator".into(),
                idempotency_key: Some(*Uuid::from_u128(0x9302).as_bytes()),
                request_fingerprint: [0x93; 32],
                subject: Some(Uuid::from_bytes(SOURCE).to_string().as_str().into()),
            };
            let operation = state
                .library_runtime()
                .begin_manual_finalization(request.clone(), lib::AuditActor::local_user())
                .expect("mint manual request");
            let generation = state
                .library_runtime()
                .tape_state(SOURCE)
                .unwrap()
                .assignment_generation;
            let original_manual = remanence_state::ManualTerminalFinalizationIdentity {
                operation_id: operation,
                operation_kind: FINALIZE_TAPE_OPERATION_KIND.into(),
                actor_fingerprint: request.actor_fingerprint.as_str().into(),
                idempotency_key: request.idempotency_key.unwrap(),
                request_fingerprint: request.request_fingerprint,
                assigned_pool_id: None,
                expected_pool_id: None,
                assignment_generation: generation,
                reason: "restart provisional acceptance".into(),
            };
            let mut plan = t2_terminal_plan(&source, Some(original_manual.clone()));
            if let Some(manual) = &mut plan.manual {
                match case {
                    "actor" => manual.actor_fingerprint = "user:other-operator".into(),
                    "key" => manual.idempotency_key = [0x41; 16],
                    "fingerprint" => manual.request_fingerprint = [0x42; 32],
                    "generation" => manual.assignment_generation += 1,
                    _ => {}
                }
            }
            let mut owner = source
                .acquire_exclusive()
                .expect("acquire checkpoint owner");
            owner
                .begin_finalization(&plan)
                .expect("publish provisional companion");
            let first_at = state
                .library_runtime()
                .manual_prepared_reference(&owner.freeze().unwrap(), operation)
                .unwrap();
            if case == "at" {
                assert!(state
                    .library_runtime()
                    .manual_acceptance(operation)
                    .unwrap()
                    .is_none());
                owner
                    .retire_preparation(&plan, false, false)
                    .expect("retire unaccepted preparation");
                owner
                    .begin_finalization(&plan)
                    .expect("republish provisional companion");
                let later = state
                    .library_runtime()
                    .manual_prepared_reference(&owner.freeze().unwrap(), operation)
                    .unwrap();
                assert!(later.sequence > first_at.sequence);
            }
            if !absent {
                state
                    .library_runtime()
                    .accept_manual_finalization(
                        &owner.freeze().unwrap(),
                        lib::ManualFinalizationAccepted {
                            at: first_at.clone(),
                            operation,
                            actor_fingerprint: request.actor_fingerprint.clone(),
                            idempotency_key: request.idempotency_key.unwrap(),
                            request_fingerprint: request.request_fingerprint,
                            assignment_generation: generation,
                        },
                        lib::AuditActor::local_user(),
                    )
                    .expect("publish exact source acceptance");
                assert_eq!(
                    state
                        .library_runtime()
                        .manual_acceptance(operation)
                        .unwrap()
                        .unwrap()
                        .status,
                    ManualAcceptanceStatus::Applied
                );
            }
            let count_decided = |tape| {
                t2_native_frames(&paths, tape)
                    .iter()
                    .filter(|(_, r)| matches!(r, NativeRecord::FinalizationDecided(_)))
                    .count()
            };
            assert_eq!(count_decided(SOURCE), 0);
            if archived {
                owner
                    .accept_preparation()
                    .expect("accept SOURCE preparation");
                assert_eq!(count_decided(SOURCE), 1);
                t2_advance_terminal(&mut owner, &paths, SOURCE);
                owner.seal(|| Ok(())).expect("seal SOURCE");
            }
            drop(owner);
            let tape = if archived { TARGET } else { SOURCE };
            if archived {
                let outcome = state
                    .retire_tape(RetireTapeInput {
                        tape_uuid: SOURCE,
                        reason: "recycled".into(),
                    })
                    .expect("retire sealed SOURCE");
                assert_eq!(
                    (
                        outcome.newly_retired,
                        outcome.released_voltag.as_deref(),
                        outcome.instances_marked_missing
                    ),
                    (true, Some("RST003L9"), 1)
                );
                plan = t2_terminal_plan(target.as_ref().unwrap(), Some(original_manual));
                let mut owner = target
                    .as_ref()
                    .unwrap()
                    .acquire_exclusive()
                    .expect("reacquire checkpoint owner");
                owner
                    .begin_finalization(&plan)
                    .expect("TARGET preparation under original request");
                drop(owner);
                assert!(state.library_runtime().tape_state(SOURCE).unwrap().retired);
                assert!(!state.library_runtime().tape_state(TARGET).unwrap().retired);
            }
            drop(state);
            let history_before = t1_checked_received(&paths, library_uuid);
            let native_path = |id| {
                paths
                    .journal_dir
                    .join("tapes")
                    .join(format!("{}.remtape", Uuid::from_bytes(id).simple()))
            };
            let before_source = std::fs::read(native_path(SOURCE)).unwrap();
            let before_target = archived.then(|| std::fs::read(native_path(TARGET)).unwrap());
            let state =
                remanence_state::StateHandle::open_with_config(paths.clone(), config.clone())
                    .unwrap();
            let authority = if archived {
                target.as_ref().unwrap()
            } else {
                &source
            };
            let pending = authority
                .pending_finalization()
                .unwrap()
                .expect("Prepared present before action");
            assert_eq!(pending, plan);
            assert_eq!(
                pending.progress,
                remanence_state::TerminalFinalizationProgress::BeforeReplicaA
            );
            assert!(
                authority
                    .freeze()
                    .unwrap()
                    .tape_summary()
                    .finalization
                    .as_ref()
                    .unwrap()
                    .prepared
            );
            assert_eq!(count_decided(tape), 0);
            let current_at = state
                .library_runtime()
                .manual_prepared_reference(&authority.freeze().unwrap(), operation)
                .expect("current Prepared reference");
            assert_eq!(current_at.tape.uuid, tape);
            let acceptance = state
                .library_runtime()
                .manual_acceptance(operation)
                .unwrap();
            if absent {
                assert!(acceptance.is_none());
            } else {
                let accepted = acceptance.as_ref().unwrap();
                assert_eq!(
                    accepted.status,
                    if archived {
                        ManualAcceptanceStatus::Archived
                    } else {
                        ManualAcceptanceStatus::Applied
                    }
                );
                assert_eq!(accepted.value.at.tape.uuid, SOURCE);
                let manual = pending.manual.as_ref().unwrap();
                let differs = [
                    accepted.value.at != current_at,
                    accepted.value.actor_fingerprint.as_str() != manual.actor_fingerprint,
                    accepted.value.idempotency_key != manual.idempotency_key,
                    accepted.value.request_fingerprint != manual.request_fingerprint,
                    accepted.value.assignment_generation != manual.assignment_generation,
                ];
                let mut expected = [false; 5];
                if archived {
                    expected[0] = true;
                } else if let Some(i) = mismatch {
                    expected[i] = true;
                }
                assert_eq!(
                    differs, expected,
                    "exactly the named comparison differs: {case}"
                );
                if case == "at" {
                    assert_eq!(accepted.value.at, first_at);
                    assert!(current_at.sequence > first_at.sequence);
                }
            }
            assert!(!state
                .catalog()
                .tape_io_is_fenced(Some(&tape), None, None)
                .unwrap());
            if archived {
                assert_eq!(
                    state.catalog().get_tape(&SOURCE).unwrap().unwrap().state,
                    "retired"
                );
                assert!(source.freeze().unwrap().tape_summary().sealed);
                assert_one_native_seal(&paths.journal_dir.join("tapes"), SOURCE);
                assert_eq!(
                    history_before
                        .iter()
                        .filter(|(r, _)| r.tag() == lib::Tag::Retire)
                        .count(),
                    1
                );
            }
            let source_sql = archived.then(|| t2_raw_terminal(&paths.sqlite_path, SOURCE));
            let retired_before = t2_native_frames(&paths, tape)
                .iter()
                .filter(|(_, r)| matches!(r, NativeRecord::FinalizationPreparationRetired { .. }))
                .count();
            if absent {
                assert_eq!(retired_before, 0);
            }
            if case.ends_with("direct") {
                let mut lease = authority.acquire_exclusive_for_terminal_recovery().unwrap();
                t2_manual_sql_image(&paths.sqlite_path, &plan, operation, image);
                let result = crate::write_owner::reconcile_manual_terminal_acceptance(
                    state.catalog(),
                    &mut lease,
                    &plan,
                )
                .expect("direct source reconciliation");
                assert_eq!(result, !absent);
                drop(lease);
            } else {
                t2_manual_sql_image(&paths.sqlite_path, &plan, operation, image);
                let result = replay_checkpoint_journal_projections(
                    &mut state.write_handle(),
                    &paths.journal_dir.join("tapes"),
                );
                if archived || mismatch.is_some() {
                    let error = result.expect_err("startup refuses inconsistent source acceptance");
                    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
                    assert_eq!(
                        error.message(),
                        if archived {
                            "manual acceptance is Archived; physical finalization remains fenced"
                        } else {
                            "manual acceptance differs from its native Prepared source"
                        }
                    );
                } else {
                    result.expect("startup resolves source acceptance");
                }
            }
            if let Some(source_sql) = source_sql {
                assert_eq!(t2_raw_terminal(&paths.sqlite_path, SOURCE), source_sql);
                assert_eq!(
                    state.catalog().get_tape(&SOURCE).unwrap().unwrap().state,
                    "retired"
                );
            }
            if absent {
                assert!(authority.pending_finalization().unwrap().is_none());
                assert_eq!(
                    t2_native_frames(&paths, tape)
                        .iter()
                        .filter(|(_, r)| matches!(
                            r,
                            NativeRecord::FinalizationPreparationRetired { .. }
                        ))
                        .count(),
                    1
                );
                assert_eq!(count_decided(tape), 0);
                if image == 0 {
                    assert!(state
                        .catalog()
                        .terminal_finalization(&tape)
                        .unwrap()
                        .is_none());
                }
            } else if archived || mismatch.is_some() {
                assert_eq!(authority.pending_finalization().unwrap(), Some(pending));
                assert_eq!(count_decided(tape), 0);
                assert_eq!(std::fs::read(native_path(SOURCE)).unwrap(), before_source);
                if let Some(bytes) = before_target {
                    assert_eq!(std::fs::read(native_path(TARGET)).unwrap(), bytes);
                }
                assert_eq!(
                    state
                        .library_runtime()
                        .manual_acceptance(operation)
                        .unwrap()
                        .unwrap()
                        .status,
                    if archived {
                        ManualAcceptanceStatus::Archived
                    } else {
                        ManualAcceptanceStatus::Applied
                    }
                );
            } else {
                assert_eq!(count_decided(tape), 1);
                assert!(authority.pending_finalization().unwrap().is_some());
            }
            drop(state);
            let history_after = t1_checked_received(&paths, library_uuid);
            if archived {
                assert_eq!(history_after, history_before);
            }
            if absent {
                assert_eq!(
                    history_after
                        .iter()
                        .filter(|(r, _)| r.tag() == lib::Tag::ManualFinalizationAccepted)
                        .count(),
                    0
                );
            }
            let scopes: Vec<_> = history_after
                .iter()
                .filter_map(|(r, _)| r.operation_recorded())
                .filter(|r| r.operation == operation)
                .filter_map(|r| {
                    if let lib::OperationEvent::Accepted(a) = &r.event {
                        Some(a)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(scopes, vec![&request]);
        }
    }
}

#[test]
fn startup_replay_restores_pending_automatic_finalization_through_replica_c() {
    // Each branch owns its source history; only released SQL images are restored.
    use remanence_state::authority::{TapeAuthorityView, TapeAuthorityWriter};
    use remanence_state::library_log as lib;
    use remanence_state::tape_log::Record as NativeRecord;
    use remanence_state::{
        TerminalFinalizationOutcome as Outcome, TerminalFinalizationProgress as Progress,
    };
    use rusqlite::types::Value;
    const TAPE: [u8; 16] = [0x92; 16];
    for branch in ["cold", "warm"] {
        let mut root = TypedRoot::open_with_tapes(&[(TAPE, "RST002L9")]);
        let paths = root.paths().clone();
        let config = root.config();
        let library_uuid = root.library_uuid;
        root.release();
        let state = remanence_state::StateHandle::open_with_config(paths.clone(), config.clone())
            .expect("open typed automatic state");
        let authority = t2_ordinary_native(&state, TAPE, 0x73);
        let native_dir = paths.journal_dir.join("tapes");
        let native_path = native_dir.join(format!("{}.remtape", Uuid::from_bytes(TAPE).simple()));
        let ordinary_end = t2_native_frames(&paths, TAPE).last().unwrap().0;
        let c0 = root._root.path().join("ordinary.sqlite");
        assert!(state
            .catalog()
            .terminal_finalization(&TAPE)
            .unwrap()
            .is_none());
        assert_eq!(
            t2_raw_terminal(&paths.sqlite_path, TAPE),
            vec![Value::Null; 7]
        );
        assert_eq!(
            state.catalog().projected_through_sequence(TAPE).unwrap(),
            ordinary_end
        );
        drop(state);
        let ordinary_history = t1_checked_received(&paths, library_uuid);
        assert!(!ordinary_history.is_empty());
        rusqlite::Connection::open(&paths.sqlite_path)
            .unwrap()
            .execute("vacuum into ?1", [c0.to_str().unwrap()])
            .expect("capture C0");
        let plan = t2_terminal_plan(&authority, None);
        let mut owner = authority
            .acquire_exclusive()
            .expect("exclusive checkpoint owner");
        owner
            .begin_finalization(&plan)
            .expect("persist terminal intent");
        t2_advance_terminal(&mut owner, &paths, TAPE);
        owner
            .require_finalization_recovery()
            .expect("persist recovery-required state before restart");
        drop(owner);
        let recovery = authority
            .pending_finalization()
            .unwrap()
            .expect("independent recovery plan");
        assert_eq!(recovery.progress, Progress::AfterReplicaC);
        assert!(recovery.recovery_required);
        assert_eq!(recovery.edition_digest, plan.edition_digest);
        assert_eq!(recovery.layout.layout_digest, plan.layout.layout_digest);
        t2_restore_catalog(&paths, &c0, root._root.path());
        assert_eq!(
            t2_raw_terminal(&paths.sqlite_path, TAPE),
            vec![Value::Null; 7]
        );
        assert_eq!(
            remanence_state::projector::open(&paths.sqlite_path)
                .unwrap()
                .write_handle()
                .projected_through_sequence(TAPE)
                .unwrap(),
            ordinary_end
        );
        let state = remanence_state::StateHandle::open_with_config(paths.clone(), config.clone())
            .expect("cold recovery replay");
        let check_recovery = |state: &remanence_state::StateHandle| {
            let tape = state
                .catalog()
                .get_tape(&TAPE)
                .expect("read tape")
                .expect("known tape");
            assert_eq!(tape.state, "recovery_required");
            let projection = tape.terminal_finalization.expect("terminal projection");
            assert_eq!(projection.progress, Progress::AfterReplicaC);
            assert_eq!(projection.completed_replicas, 3);
            assert_eq!(projection.edition_digest, recovery.edition_digest);
            assert_eq!(projection.layout_digest, recovery.layout.layout_digest);
            assert_eq!(projection.outcome, Outcome::RecoveryRequired);
        };
        check_recovery(&state);
        for _ in 0..2 {
            assert!(state
                .catalog()
                .list_active_tape_io_fences()
                .unwrap()
                .is_empty());
            replay_checkpoint_journal_projections(&mut state.write_handle(), &native_dir)
                .expect("pending finalization replay is idempotent");
            check_recovery(&state);
        }
        let recovery_row = t2_raw_terminal(&paths.sqlite_path, TAPE);
        let recovery_mark = state.catalog().projected_through_sequence(TAPE).unwrap();
        let cr = root._root.path().join("recovery.sqlite");
        drop(state);
        rusqlite::Connection::open(&paths.sqlite_path)
            .unwrap()
            .execute("vacuum into ?1", [cr.to_str().unwrap()])
            .expect("capture CR");
        let seal_count = || {
            t2_native_frames(&paths, TAPE)
                .iter()
                .filter(|(_, r)| matches!(r, NativeRecord::Sealed { .. }))
                .count()
        };
        assert_eq!(seal_count(), 0);
        if branch == "warm" {
            t2_restore_catalog(&paths, &cr, root._root.path());
            let state =
                remanence_state::StateHandle::open_with_config(paths.clone(), config.clone())
                    .expect("warm CR open");
            assert_eq!(t2_raw_terminal(&paths.sqlite_path, TAPE), recovery_row);
            let fault = t2_warm_automatic_sql_fault(&paths.sqlite_path, &plan, &recovery_row);
            let cached = state
                .library_runtime()
                .current_native_reference(TAPE)
                .unwrap()
                .unwrap();
            let mut owner = authority
                .acquire_exclusive_for_terminal_recovery()
                .expect("warm seal owner");
            owner
                .seal(|| Ok(()))
                .expect("publish warm Sealed without runtime refresh");
            drop(owner);
            let bytes = std::fs::read(&native_path).unwrap();
            let native_end = t2_native_frames(&paths, TAPE).last().unwrap().0;
            assert!(cached.sequence < native_end);
            assert_eq!(t2_raw_terminal(&paths.sqlite_path, TAPE), fault);
            assert!(state
                .catalog()
                .list_active_tape_io_fences()
                .unwrap()
                .is_empty());
            state
                .library_runtime()
                .catch_up()
                .expect("cached catch-up does not see warm seal");
            assert_eq!(
                state
                    .library_runtime()
                    .current_native_reference(TAPE)
                    .unwrap()
                    .unwrap(),
                cached
            );
            assert_eq!(t2_raw_terminal(&paths.sqlite_path, TAPE), fault);
            let error =
                replay_checkpoint_journal_projections(&mut state.write_handle(), &native_dir)
                    .expect_err("fresh helper snapshot refuses identity fault");
            assert!(
                error
                    .message()
                    .contains("terminal finalization identity changed in tape-log projection"),
                "{error}"
            );
            assert!(state.library_runtime().projection_lag(TAPE).is_none());
            assert_eq!(std::fs::read(&native_path).unwrap(), bytes);
            assert!(state
                .catalog()
                .list_active_tape_io_fences()
                .unwrap()
                .is_empty());
            assert_eq!(seal_count(), 1);
            drop(state);
            assert_eq!(
                t1_checked_received(&paths, library_uuid)
                    .iter()
                    .filter(|(r, _)| r.tag() == lib::Tag::FenceRaised)
                    .count(),
                0
            );
            continue;
        }
        let mut owner = authority
            .acquire_exclusive_for_terminal_recovery()
            .expect("acquire final host recovery");
        let interrupted = owner
            .seal(|| {
                Err(remanence_state::StateError::JournalReplayFailed(
                    "simulated sealed-checkpoint cleanup interruption".into(),
                ))
            })
            .expect_err("error after durable native seal");
        assert!(interrupted.to_string().contains("cleanup interruption"));
        assert!(owner.freeze().unwrap().tape_summary().sealed);
        assert!(owner.pending_finalization().unwrap().is_none());
        drop(owner);
        assert_eq!(seal_count(), 1);
        t2_restore_catalog(&paths, &c0, root._root.path());
        let fault = t2_automatic_sql_fault(&paths.sqlite_path, &plan);
        assert_eq!(
            remanence_state::projector::open(&paths.sqlite_path)
                .unwrap()
                .write_handle()
                .projected_through_sequence(TAPE)
                .unwrap(),
            ordinary_end
        );
        let h0 = t1_checked_received(&paths, library_uuid);
        let sealed_bytes = std::fs::read(&native_path).unwrap();
        assert_eq!(seal_count(), 1);
        let error =
            match remanence_state::StateHandle::open_with_config(paths.clone(), config.clone()) {
                Err(error) => error,
                Ok(_) => panic!("CF must refuse conflicting terminal identity"),
            };
        assert!(
            error
                .to_string()
                .contains("terminal finalization identity changed in tape-log projection"),
            "{error}"
        );
        assert_eq!(t2_raw_terminal(&paths.sqlite_path, TAPE), fault);
        assert_eq!(
            remanence_state::projector::open(&paths.sqlite_path)
                .unwrap()
                .write_handle()
                .projected_through_sequence(TAPE)
                .unwrap(),
            ordinary_end
        );
        assert_eq!(std::fs::read(&native_path).unwrap(), sealed_bytes);
        assert!(authority.freeze().unwrap().tape_summary().sealed);
        let h1 = t1_checked_received(&paths, library_uuid);
        assert_eq!(h1, h0);
        assert_eq!(
            h1.iter()
                .filter(|(r, _)| r.tag() == lib::Tag::FenceRaised)
                .count(),
            0
        );
        t2_restore_catalog(&paths, &cr, root._root.path());
        assert_eq!(t2_raw_terminal(&paths.sqlite_path, TAPE), recovery_row);
        assert_eq!(
            remanence_state::projector::open(&paths.sqlite_path)
                .unwrap()
                .write_handle()
                .projected_through_sequence(TAPE)
                .unwrap(),
            recovery_mark
        );
        assert!(authority.pending_finalization().unwrap().is_none());
        assert!(authority.freeze().unwrap().tape_summary().sealed);
        let hs0 = t1_checked_received(&paths, library_uuid);
        let state = remanence_state::StateHandle::open_with_config(paths.clone(), config)
            .expect("restart after sealed checkpoint");
        let mut open_history = Vec::new();
        let history_end = state
            .library_runtime()
            .history(&mut |entry| {
                open_history.push((entry.head().sequence, entry.head().event_kind.clone()));
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(history_end, lib::HistoryEnd::Clean);
        assert_eq!(open_history.len(), hs0.len());
        assert_eq!(
            open_history.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            hs0.iter()
                .map(|(_, receipt)| receipt.sequence)
                .collect::<Vec<_>>()
        );
        let open_additions = &open_history[hs0.len()..];
        assert!(open_additions.is_empty());
        let sealed_row = t2_raw_terminal(&paths.sqlite_path, TAPE);
        let sealed_mark = state.catalog().projected_through_sequence(TAPE).unwrap();
        assert_eq!(
            sealed_mark,
            t2_native_frames(&paths, TAPE).last().unwrap().0
        );
        let check_sealed = |state: &remanence_state::StateHandle| {
            assert_eq!(t2_raw_terminal(&paths.sqlite_path, TAPE), sealed_row);
            assert_eq!(
                state.catalog().projected_through_sequence(TAPE).unwrap(),
                sealed_mark
            );
            let tape = state
                .catalog()
                .get_tape(&TAPE)
                .expect("read sealed tape")
                .expect("known sealed tape");
            assert_eq!(tape.state, "sealed");
            let outcome = tape
                .terminal_finalization
                .expect("sealed finalization projection")
                .outcome;
            assert_eq!(outcome, Outcome::Finalized);
            assert_eq!(
                authority
                    .pending_finalization()
                    .expect("read absent pending plan"),
                None
            );
            assert!(state
                .catalog()
                .list_active_tape_io_fences()
                .unwrap()
                .is_empty());
            assert_eq!(seal_count(), 1);
            assert_one_native_seal(&native_dir, TAPE);
        };
        check_sealed(&state);
        for _ in 0..2 {
            assert!(state
                .catalog()
                .list_active_tape_io_fences()
                .unwrap()
                .is_empty());
            replay_checkpoint_journal_projections(&mut state.write_handle(), &native_dir)
                .expect("sealed startup replay is idempotent");
            check_sealed(&state);
        }
        drop(state);
        let hs2 = t1_checked_received(&paths, library_uuid);
        assert_eq!(hs2, hs0);
    }
}

fn project_no_parity_tape_with_block_size(
    index: &mut CatalogIndex,
    pool_id: &str,
    tape_uuid: [u8; 16],
    block_size: u32,
) {
    index
        .provision_tape(ProvisionTapeInput {
            tape_uuid,
            voltag: format!("RMN{:03}L9", tape_uuid[0]),
            block_size,
            parity: ParityConfig::None,
            force: false,
        })
        .expect("provision no-parity tape");
    index
        .project_tape_pool_membership(tape_uuid, pool_id)
        .expect("assign no-parity tape to pool");
}

fn no_parity_bootstrap_block(tape_uuid: [u8; 16]) -> Vec<u8> {
    let payload = BootstrapPayload {
        scheme: None,
        no_parity_flag: true,
        filemark_map_digest: None,
        tape_uuid,
        written_by_version: "test".to_string(),
        written_at: "2026-05-29T00:00:00Z".to_string(),
        sequence: 0,
        block_size_bytes: API_SESSION_BLOCK_SIZE,
        drive_compression: false,
    };
    let mut block = vec![0u8; API_SESSION_BLOCK_SIZE as usize];
    write_bootstrap_block(&payload, &mut block).expect("write no-parity bootstrap");
    block
}

fn writable_tape_record() -> TapeRecord {
    TapeRecord {
        seal_due: None,
        highest_protected_ordinal: 0,
        last_verified_at_utc: None,
        last_verification_state: None,
        last_verified_edition_digest: None,
        tape_uuid: POOL_WRITE_TAPE_UUID.to_vec(),
        voltag: Some("RMN001L9".to_string()),
        voltag_source: Some(remanence_state::LabelProvenance::Changer),
        cartridge_generation: Some("L9".into()),
        generation_source: Some("label".into()),
        kind: "data".to_string(),
        pool_id: Some("camera.copy-a".to_string()),
        assignment_generation: 0,
        body_format: None,
        block_size: Some(API_SESSION_BLOCK_SIZE as u64),
        scheme_id: None,
        data_blocks_per_stripe: None,
        parity_blocks_per_stripe: None,
        stripes_per_neighborhood: None,
        last_committed_tape_file: None,
        total_committed_ordinals: 0,
        written_extent_lba: None,
        terminal_finalization: None,
        state: "ready".to_string(),
        updated_at_utc: "2026-05-29T00:00:00Z".to_string(),
    }
}

#[test]
fn recorded_generation_controls_capacity_without_a_label_fallback() {
    let mut tape = writable_tape_record();
    tape.cartridge_generation = None;
    tape.generation_source = None;
    assert!(check_writability_preconditions(&tape, 1)
        .unwrap_err()
        .to_string()
        .contains("generation"));
    tape.cartridge_generation = Some("L7".into());
    tape.generation_source = Some("operator".into());
    assert!(check_writability_preconditions(&tape, raw_capacity_bytes(LtoGen::Lto7) + 1).is_err());
    tape.voltag = None;
    check_writability_preconditions(&tape, 1).unwrap();
}

#[test]
fn tape_proto_exposes_only_the_unprotected_parity_tail() {
    let mut record = writable_tape_record();
    record.scheme_id = Some("rs-cauchy-gf256-v1".into());
    record.highest_protected_ordinal = 128;
    record.total_committed_ordinals = 131;
    let projected = tape_to_proto(record.clone());
    assert_eq!(projected.open_epoch_start, Some(128));
    assert_eq!(projected.open_epoch_end, Some(131));
    record.highest_protected_ordinal = 131;
    let projected = tape_to_proto(record.clone());
    assert_eq!(projected.open_epoch_start, None);
    assert_eq!(projected.open_epoch_end, None);
    record.scheme_id = None;
    record.highest_protected_ordinal = 0;
    assert_eq!(tape_to_proto(record).open_epoch_end, None);
}

#[test]
fn tape_proto_preserves_adoption_state_and_assignment_generation() {
    let mut record = writable_tape_record();
    record.assignment_generation = 7;
    record.state = "recovery_required".to_string();
    let projected = tape_to_proto(record.clone());
    assert_eq!(projected.assignment_generation, 7);
    assert_eq!(
        projected.state,
        pb::tape::State::TapeStateRecoveryRequired as i32
    );
    record.state = "retired".to_string();
    assert_eq!(
        tape_to_proto(record).state,
        pb::tape::State::TapeStateRetired as i32
    );
}

#[test]
fn bootstrap_build_write_parse_round_trips_no_parity_and_parity() {
    let no_parity = build_tape_bootstrap(
        POOL_WRITE_TAPE_UUID,
        API_SESSION_BLOCK_SIZE,
        ParityConfig::None,
        "2026-05-29T00:00:00Z",
        "test-version",
    );
    let mut no_parity_sink = VecBlockSink::new();
    write_tape_bootstrap(&mut no_parity_sink, &no_parity).expect("write no-parity bootstrap");
    assert_eq!(no_parity_sink.filemarks, vec![1]);
    let parsed =
        parse_bootstrap_block(&no_parity_sink.blocks[0]).expect("parse no-parity bootstrap");
    assert_eq!(parsed.tape_uuid, POOL_WRITE_TAPE_UUID);
    assert_eq!(parsed.block_size_bytes, API_SESSION_BLOCK_SIZE);
    assert!(parsed.no_parity_flag);
    assert!(parsed.scheme.is_none());
    assert!(parsed.filemark_map_digest.is_none());

    let parity = build_tape_bootstrap(
        SECOND_POOL_WRITE_TAPE_UUID,
        API_SESSION_BLOCK_SIZE,
        ParityConfig::Scheme(test_scheme()),
        "2026-05-29T00:00:00Z",
        "test-version",
    );
    let mut parity_sink = VecBlockSink::new();
    write_tape_bootstrap(&mut parity_sink, &parity).expect("write parity bootstrap");
    assert_eq!(parity_sink.filemarks, vec![1]);
    let parsed = parse_bootstrap_block(&parity_sink.blocks[0]).expect("parse parity bootstrap");
    assert_eq!(parsed.tape_uuid, SECOND_POOL_WRITE_TAPE_UUID);
    assert_eq!(parsed.block_size_bytes, API_SESSION_BLOCK_SIZE);
    assert!(!parsed.no_parity_flag);
    assert!(parsed.scheme.is_some());
    assert_eq!(
        parsed.filemark_map_digest,
        Some(remanence_parity::sole_bot_filemark_map_digest().expect("sole BOT digest"))
    );
}

#[test]
fn lto_capacity_table_parses_suffixes_and_reports_raw_capacity() {
    assert_eq!(
        MediaObservation::label_hint("RMN001L9").map(|observation| observation.generation),
        Some(LtoGen::Lto9)
    );
    assert_eq!(
        MediaObservation::label_hint("rmn002l8").map(|observation| observation.generation),
        Some(LtoGen::Lto8)
    );
    assert_eq!(
        MediaObservation::label_hint("RMN003L7").map(|observation| observation.generation),
        Some(LtoGen::Lto7)
    );
    assert_eq!(
        MediaObservation::label_hint("RMN004").map(|observation| observation.generation),
        None
    );
    assert_eq!(raw_capacity_bytes(LtoGen::Lto7), 6_000_000_000_000);
    assert_eq!(raw_capacity_bytes(LtoGen::Lto8), 12_000_000_000_000);
    assert_eq!(raw_capacity_bytes(LtoGen::Lto9), 18_000_000_000_000);
}

#[test]
fn writability_preconditions_accept_ready_tape_and_report_each_reject() {
    let tape = writable_tape_record();
    check_writability_preconditions(&tape, 1024).expect("ready tape is writable");

    let mut not_ready = tape.clone();
    not_ready.state = "ingested".to_string();
    let err = check_writability_preconditions(&not_ready, 1024).expect_err("not ready rejects");
    assert!(
        matches!(err, WritabilityError::NotReady { ref state } if state == "ingested"),
        "{err}"
    );

    let mut missing_geometry = tape.clone();
    missing_geometry.scheme_id = Some("rs-test".to_string());
    let err = check_writability_preconditions(&missing_geometry, 1024)
        .expect_err("partial parity geometry rejects");
    assert!(
        matches!(err, WritabilityError::MissingGeometry { .. }),
        "{err}"
    );

    let mut exhausted = tape;
    exhausted.voltag = Some("RMN001L1".to_string());
    exhausted.cartridge_generation = Some("L1".into());
    exhausted.block_size = Some(100);
    let scheme = test_scheme();
    exhausted.scheme_id = Some(scheme.id.as_str().to_string());
    exhausted.data_blocks_per_stripe = Some(u32::from(scheme.data_blocks_per_stripe));
    exhausted.parity_blocks_per_stripe = Some(u32::from(scheme.parity_blocks_per_stripe));
    exhausted.stripes_per_neighborhood = Some(scheme.stripes_per_neighborhood);
    let err = check_writability_preconditions(
        &exhausted,
        raw_capacity_bytes(LtoGen::Lto1).saturating_add(1),
    )
    .expect_err("capacity rejects");
    assert!(
        matches!(err, WritabilityError::InsufficientCapacity { .. }),
        "{err}"
    );

    let mut written_no_parity = writable_tape_record();
    written_no_parity.total_committed_ordinals = 7;
    check_writability_preconditions(&written_no_parity, 1)
        .expect("written no-parity tape is appendable");

    let mut written_parity = writable_tape_record();
    let scheme = test_scheme();
    written_parity.scheme_id = Some(scheme.id.as_str().to_string());
    written_parity.data_blocks_per_stripe = Some(u32::from(scheme.data_blocks_per_stripe));
    written_parity.parity_blocks_per_stripe = Some(u32::from(scheme.parity_blocks_per_stripe));
    written_parity.stripes_per_neighborhood = Some(scheme.stripes_per_neighborhood);
    written_parity.total_committed_ordinals = 11;
    let err = check_writability_preconditions(&written_parity, 1)
        .expect_err("written parity tape must not be reopened at BOT");
    assert!(
        matches!(
            err,
            WritabilityError::ParityAppendUnsupported {
                total_committed_ordinals: 11
            }
        ),
        "{err}"
    );
}

#[test]
fn retired_tape_is_rejected_as_not_ready_for_writes() {
    let mut retired = writable_tape_record();
    retired.state = "retired".to_string();

    let err = check_writability_preconditions(&retired, 1024)
        .expect_err("retired tape must reject writes");

    assert!(
        matches!(err, WritabilityError::NotReady { ref state } if state == "retired"),
        "{err}"
    );
}

fn object_uuid() -> Uuid {
    Uuid::parse_str(OBJECT_ID_TEXT).expect("valid object uuid")
}

fn operation_uuid() -> Uuid {
    Uuid::parse_str(OPERATION_ID_TEXT).expect("valid operation uuid")
}

fn populated_state() -> (TypedRoot, ApiState) {
    let (typed, mut index) = typed_index();
    let scheme = ParityScheme {
        id: SchemeId::new_static("rs-test"),
        data_blocks_per_stripe: 2,
        parity_blocks_per_stripe: 1,
        stripes_per_neighborhood: 3,
    };
    index
        .upsert_tape_pool_projection(TapePoolProjectionInput {
            pool_id: "camera.copy-a".to_string(),
            display_name: Some("Camera copy A".to_string()),
            copy_class: Some("copy-a".to_string()),
            content_class: Some("camera".to_string()),
            created_at_utc: Some("2026-05-28T09:00:00Z".to_string()),
        })
        .expect("project tape pool");
    index
        .provision_tape(ProvisionTapeInput {
            tape_uuid: TAPE_UUID,
            voltag: "ACM003L9".to_string(),
            block_size: 4096,
            parity: ParityConfig::Scheme(scheme.clone()),
            force: false,
        })
        .expect("provision tape before assigning pool");
    index
        .project_tape_pool_membership(TAPE_UUID, "camera.copy-a")
        .expect("assign tape to pool");
    index
        .index_committed_tape_journal(
            TapeJournalIndexInput {
                tape_uuid: TAPE_UUID,
                block_size: 4096,
                scheme: Some(scheme),
                journal_offset_bytes: 99,
            },
            &FileRowsState {
                entries: vec![
                    TapeFileEntry {
                        tape_file_number: 4,
                        kind: TapeFileKind::Object,
                        block_count: 5,
                        physical_start_hint: Some(0),
                        object_id: Some(OBJECT_ID_TEXT.to_string()),
                        first_parity_data_ordinal: Some(0),
                        epoch_id: None,
                        protected_ordinal_start: None,
                        protected_ordinal_end_exclusive: None,
                        canonical_metadata_hash: None,
                        object_recovery_row: None,
                    },
                    TapeFileEntry {
                        tape_file_number: 5,
                        kind: TapeFileKind::ParitySidecar,
                        block_count: 2,
                        physical_start_hint: Some(5),
                        object_id: None,
                        first_parity_data_ordinal: None,
                        epoch_id: Some(0),
                        protected_ordinal_start: Some(0),
                        protected_ordinal_end_exclusive: Some(5),
                        canonical_metadata_hash: Some([9u8; 32]),
                        object_recovery_row: None,
                    },
                    TapeFileEntry {
                        tape_file_number: 6,
                        kind: TapeFileKind::ParityMap,
                        block_count: 1,
                        physical_start_hint: Some(7),
                        object_id: None,
                        first_parity_data_ordinal: None,
                        epoch_id: Some(0),
                        protected_ordinal_start: Some(0),
                        protected_ordinal_end_exclusive: Some(5),
                        canonical_metadata_hash: Some([8u8; 32]),
                        object_recovery_row: None,
                    },
                    TapeFileEntry {
                        tape_file_number: 7,
                        kind: TapeFileKind::Bootstrap,
                        block_count: 1,
                        physical_start_hint: Some(8),
                        object_id: None,
                        first_parity_data_ordinal: None,
                        epoch_id: None,
                        protected_ordinal_start: None,
                        protected_ordinal_end_exclusive: None,
                        canonical_metadata_hash: Some([7u8; 32]),
                        object_recovery_row: None,
                    },
                ],
                highest_protected_ordinal: 5,
                total_committed_ordinals: 5,
                orphaned_bundles: Vec::new(),
            },
        )
        .expect("index tape journal");
    index
        .upsert_native_object_projection(
            NativeObjectProjectionInput {
                object_id: OBJECT_ID_TEXT.to_string(),
                caller_object_id: Some("caller-1".to_string()),
                body_format: "rem-object-v1".to_string(),
                logical_size_bytes: Some(17),
                content_hash: Some(vec![7u8; 32]),
                metadata_hash: None,
                created_at_utc: Some("2026-05-28T12:00:00Z".to_string()),
            },
            &[NativeObjectInstanceProjectionInput {
                object_id: OBJECT_ID_TEXT.to_string(),
                tape_uuid: TAPE_UUID,
                tape_file_number: 4,
                first_body_lba: 0,
                first_parity_data_ordinal: Some(0),
                protected_until_ordinal: Some(8),
                status: "committed".to_string(),
                representation: OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT.to_string(),
                recipient_epoch_ids: None,
                metadata_frame_len: None,
                plaintext_digest: Some(vec![0x51; 32]),
                stored_digest: Some(vec![0x51; 32]),
            }],
        )
        .expect("populate object");
    typed_state(typed)
}

fn populated_state_with_file_catalog() -> (TypedRoot, ApiState) {
    let (typed, state) = populated_state();
    let scheme = ParityScheme {
        id: SchemeId::new_static("rs-test"),
        data_blocks_per_stripe: 2,
        parity_blocks_per_stripe: 1,
        stripes_per_neighborhood: 3,
    };
    let mut index = state.catalog.write_handle();
    index
        .project_native_object_and_committed_tape_file_bundle(
            NativeObjectProjectionInput {
                object_id: OBJECT_ID_TEXT.to_string(),
                caller_object_id: Some("caller-1".to_string()),
                body_format: "rem-object-v1".to_string(),
                logical_size_bytes: Some(17),
                content_hash: Some(vec![7u8; 32]),
                metadata_hash: None,
                created_at_utc: Some("2026-05-28T12:00:00Z".to_string()),
            },
            &[NativeObjectFileProjectionInput {
                object_id: OBJECT_ID_TEXT.to_string(),
                file_id: "file-camera".to_string(),
                path: "payload.bin".to_string(),
                size_bytes: 17,
                file_sha256: vec![7u8; 32],
                first_chunk_lba: Some(2),
                chunk_count: 1,
                mtime: Some("0".to_string()),
                executable: Some(false),
            }],
            &[NativeObjectInstanceProjectionInput {
                object_id: OBJECT_ID_TEXT.to_string(),
                tape_uuid: TAPE_UUID,
                tape_file_number: 4,
                first_body_lba: 0,
                first_parity_data_ordinal: Some(0),
                protected_until_ordinal: Some(8),
                status: "committed".to_string(),
                representation: OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT.to_string(),
                recipient_epoch_ids: None,
                metadata_frame_len: None,
                plaintext_digest: Some(vec![0x51; 32]),
                stored_digest: Some(vec![0x51; 32]),
            }],
            TapeJournalIndexInput {
                tape_uuid: TAPE_UUID,
                block_size: 4096,
                scheme: Some(scheme),
                journal_offset_bytes: 99,
            },
            &(&FileRowsReport {
                kind: FileRowsKind::Object,
                entries: vec![TapeFileEntry {
                    tape_file_number: 4,
                    kind: TapeFileKind::Object,
                    block_count: 5,
                    physical_start_hint: Some(0),
                    object_id: Some(OBJECT_ID_TEXT.to_string()),
                    first_parity_data_ordinal: Some(0),
                    epoch_id: None,
                    protected_ordinal_start: None,
                    protected_ordinal_end_exclusive: None,
                    canonical_metadata_hash: None,
                    object_recovery_row: None,
                }],
                highest_protected_ordinal: 5,
                total_committed_ordinals: 5,
            })
                .try_into()
                .unwrap(),
        )
        .expect("populate object file rows");
    (typed, state)
}

fn empty_pool_state() -> (TypedRoot, ApiState) {
    pool_state_with_tapes(&[TAPE_UUID])
}

fn state_with_library_snapshot(serial: &str) -> (TypedRoot, ApiState) {
    let (typed, mut state) = empty_pool_state();
    state.default_library_serial = Some(Arc::new(serial.to_string()));
    state.library_snapshot = Some(Arc::new(RwLock::new(Arc::new(LibrarySnapshot {
        report: DiscoveryReport {
            unattached_drives: Vec::new(),
            complete: true,
            incomplete_evidence: Vec::new(),
            libraries: vec![test_library(serial)],
            warnings: Vec::new(),
        },
        captured_at: OffsetDateTime::UNIX_EPOCH,
    }))));
    (typed, state)
}

fn test_library(serial: &str) -> Library {
    Library {
        serial: serial.to_string(),
        changer_sg: PathBuf::from("/dev/sg7"),
        changer_sysfs: PathBuf::from("/sys/test"),
        changer_inquiry: Inquiry {
            device_type: DeviceType::MediumChanger,
            peripheral_qualifier: 0,
            removable: true,
            version: 7,
            response_data_format: 2,
            additional_length: 31,
            vendor: *b"HPE     ",
            product: *b"MSL3040         ",
            revision: *b"6.40",
        },
        chassis_designator: None,
        layout: ElementLayout {
            robot_address: 0,
            drive_start: 1,
            drive_count: 1,
            slot_start: 0x03e8,
            slot_count: 1,
            ie_start: 0x10,
            ie_count: 1,
        },
        drive_bays: vec![DriveBay {
            element_address: 1,
            accessible: true,
            exception: None,
            installed: Some(InstalledDrive {
                serial: "8031BDC7D1".to_string(),
                identity_source: IdentitySource::DvcidInline,
                vendor: Some("HPE".to_string()),
                product: Some("Ultrium 9-SCSI".to_string()),
                revision: Some("R1.0".to_string()),
                sg_path: Some(PathBuf::from("/dev/sg8")),
                sysfs_path: None,
            }),
            loaded: false,
            loaded_tape: None,
            source_slot: None,
        }],
        slots: vec![Slot {
            element_address: 0x03e9,
            accessible: true,
            exception: None,
            full: true,
            cartridge: Some("S30002L9".to_string()),
        }],
        ie_ports: vec![IePort {
            element_address: 0x10,
            accessible: true,
            exception: None,
            full: false,
            cartridge: None,
            import_enabled: true,
            export_enabled: true,
        }],
    }
}

/// With a library runtime the foreign-drive poll thread logs `FOREIGN_DRIVE_POLL_DISABLED`
/// once and returns before its first sleep, so no LOG SENSE and no SQL write can follow.
/// The loop sleeps before its first pass, so a missing guard shows as a thread that never
/// returns within the timeout.
#[test]
fn foreign_poll_typed_is_disabled_before_any_poll() {
    let root = TypedRoot::open();
    let catalog = root.catalog();
    assert!(catalog.library_runtime().is_some());
    let report = DiscoveryReport {
        unattached_drives: Vec::new(),
        complete: true,
        incomplete_evidence: Vec::new(),
        libraries: Vec::new(),
        warnings: Vec::new(),
    };
    let audit_dir = tempfile::tempdir().expect("audit tempdir");
    let audit = AuditAppendContext {
        dir: audit_dir.path().to_path_buf(),
        fsync: false,
        lock: Arc::new(std::sync::Mutex::new(())),
    };
    let warnings = capture_warnings(|| {
        let dispatch = tracing::dispatcher::get_default(|current| current.clone());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tracing::dispatcher::with_default(&dispatch, || {
                foreign_drive_poll_loop(
                    catalog,
                    report,
                    remanence_state::DrivesConfig::default(),
                    HashSet::new(),
                    audit,
                    std::time::Duration::from_millis(50),
                );
            });
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the foreign drive poll thread did not return within 5 s");
        worker.join().expect("foreign drive poll thread joined");
    });
    assert_eq!(
        warnings
            .iter()
            .filter(|message| message.as_str() == FOREIGN_DRIVE_POLL_DISABLED)
            .count(),
        1,
        "one start-up warning with the stand-in code: {warnings:?}"
    );
}

/// Daemon shutdown ends the drive-collection threads and, with them, releases the clones of
/// the catalog they hold. The heartbeat sleeps for an hour by default and holds a catalog clone,
/// so one that shutdown does not wake keeps the library runtime, and the state lock it carries,
/// for the life of the process: a start in the same process then fails with `StateLockHeld`.
/// The pool here has no actors, so the only holders are this fixture, the state, and the
/// worker threads.
#[test]
fn drive_collection_workers_exit_on_shutdown_and_release_the_state_lock() {
    let within = std::time::Duration::from_secs(2);
    let mut root = TypedRoot::open();
    let config = root.config();
    let pool = crate::write_owner::DrivePool::new_with_lifecycle(
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
        Arc::new(std::collections::HashMap::new()),
        crate::drive_pool::DrivePoolLifecycle::default(),
    );
    let mut state = root.api_state();
    state.drive_pool = Some(pool.clone());
    let report = DiscoveryReport {
        unattached_drives: Vec::new(),
        complete: true,
        incomplete_evidence: Vec::new(),
        libraries: Vec::new(),
        warnings: Vec::new(),
    };
    let [heartbeat, foreign_poll] = spawn_drive_collection_workers(
        state.catalog.clone(),
        report,
        &config,
        pool.clone(),
        Arc::clone(&state.audit_append_lock),
    );
    let finished = |thread: &std::thread::JoinHandle<()>| {
        let deadline = std::time::Instant::now() + within;
        while !thread.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        thread.is_finished()
    };
    assert!(
        finished(&foreign_poll),
        "with a runtime the foreign poll returns at once"
    );
    assert!(
        !heartbeat.is_finished(),
        "the heartbeat sleeps until shutdown"
    );

    // The daemon's own call; it reaches the pool, whose wake the thread sleeps on.
    state.begin_shutdown();
    drop(pool);
    drop(state);
    root.release();
    assert!(
        finished(&heartbeat),
        "the heartbeat thread did not exit within 2 s of shutdown"
    );
    heartbeat.join().expect("heartbeat thread joined");

    // A restart in this process opens the same root again.
    let deadline = std::time::Instant::now() + within;
    let lock = loop {
        match remanence_state::StateLockGuard::acquire(&root.paths().state_dir) {
            Ok(lock) => break lock,
            Err(error) if error.is_state_lock_held() && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => panic!("the state root was still locked 2 s after shutdown: {error}"),
        }
    };
    remanence_state::library_runtime::LibraryRuntime::open(root.paths(), true, Arc::new(lock))
        .expect("a new runtime opens over the same state root");
}

fn pool_state_with_tapes(tape_uuids: &[[u8; 16]]) -> (TypedRoot, ApiState) {
    let (typed, mut index) = typed_index();
    index
        .upsert_tape_pool_projection(TapePoolProjectionInput {
            pool_id: "camera.copy-a".to_string(),
            display_name: Some("Camera copy A".to_string()),
            copy_class: Some("copy-a".to_string()),
            content_class: Some("camera".to_string()),
            created_at_utc: Some("2026-05-28T09:00:00Z".to_string()),
        })
        .expect("project tape pool");
    for tape_uuid in tape_uuids {
        project_eligible_tape(&mut index, "camera.copy-a", *tape_uuid);
    }
    let (typed, mut state) = typed_state(typed);
    let config = pool_config("camera.copy-a");
    state.pool_configs = Arc::new(HashMap::from([(config.id.clone(), config)]));
    (typed, state)
}

fn state_with_operation() -> (TypedRoot, ApiState) {
    let (typed, mut index) = typed_index();
    let operation_id = operation_uuid();
    let session_id = Uuid::from_u128(0x33);
    for record in [
        audit_record(
            1,
            AuditEvent::OperationStarted,
            operation_id,
            Some(session_id),
            detail(&[(
                "operation_kind",
                CborValue::Text("write_object".to_string()),
            )]),
        ),
        audit_record(
            2,
            AuditEvent::OperationFinished,
            operation_id,
            Some(session_id),
            detail(&[("response_fingerprint", CborValue::Bytes(vec![1, 2, 3, 4]))]),
        ),
    ] {
        index
            .project_audit_record(&record)
            .expect("project operation audit record");
    }
    typed_state(typed)
}

fn state_with_queued_operation() -> (TypedRoot, ApiState) {
    let (typed, mut index) = typed_index();
    let operation_id = operation_uuid();
    let record = audit_record(
        1,
        AuditEvent::RequestReceived,
        operation_id,
        None,
        detail(&[
            (
                "operation_kind",
                CborValue::Text("write_object".to_string()),
            ),
            ("request_fingerprint", CborValue::Bytes(vec![1, 2, 3])),
        ]),
    );
    index
        .project_audit_record(&record)
        .expect("project queued operation");
    typed_state(typed)
}

fn state_with_failed_operation() -> (TypedRoot, ApiState) {
    let (typed, mut index) = typed_index();
    let operation_id = operation_uuid();
    let record = audit_record(
        1,
        AuditEvent::OperationFailed,
        operation_id,
        None,
        detail(&[
            ("operation_kind", CborValue::Text("clean_drive".to_string())),
            (
                "error_summary",
                CborValue::Text("no eligible cleaning cartridge: CLNU01L9 is expired".to_string()),
            ),
        ]),
    );
    index
        .project_audit_record(&record)
        .expect("project failed operation");
    typed_state(typed)
}

#[derive(Debug)]
struct TestForeignAdapter;

impl FormatDescriptor for TestForeignAdapter {
    fn id(&self) -> &'static str {
        "test-foreign-v1"
    }

    fn version(&self) -> &'static str {
        "test"
    }

    fn source_requirement(&self) -> SourceRequirement {
        SourceRequirement::ByteStreamDump
    }

    fn capabilities(&self) -> FormatCapabilities {
        FormatCapabilities {
            catalog_scan: true,
            ..FormatCapabilities::default()
        }
    }
}

impl ForeignFormatAdapter for TestForeignAdapter {
    fn aliases(&self) -> &'static [&'static str] {
        &["test-foreign"]
    }

    fn supported_sources(&self) -> &'static [SourceRequirement] {
        &[SourceRequirement::ByteStreamDump]
    }

    fn open_dump_reader<'a>(
        &self,
        _source: Box<dyn remanence_format_driver::ReadSeek + 'a>,
        adapter_state: &[u8],
    ) -> Result<Box<dyn ArchiveReader + 'a>, FormatError> {
        if adapter_state != b"test-resume-state" {
            return Err(FormatError::invalid("missing persisted adapter state"));
        }
        Ok(Box::new(TestForeignReader))
    }
}

struct TestForeignReader;

impl ArchiveReader for TestForeignReader {
    fn scan(&mut self, sink: &mut dyn EntryCatalogSink) -> Result<ScanReport, FormatError> {
        sink.entry(&NormalizedEntry {
            file_id: FileId::from("test:1"),
            path: "camera/a.txt".to_string(),
            kind: EntryKind::RegularFile,
            link_target: None,
            size_bytes: Some(3),
            adapter_state: Vec::new(),
        })?;
        sink.archive_gap(&ArchiveGapRange {
            source_start: 8,
            source_end: 16,
            cause: ArchiveGapCause::UnrecognizedData,
            adapter_state: Vec::new(),
        })?;
        Ok(ScanReport {
            entries: 1,
            damage_events: 0,
            archive_gaps: 1,
            integrity_basis: ScanIntegrityBasis::Unknown,
        })
    }

    fn stream_all(
        &mut self,
        _sink: &mut dyn ArchiveEventSink,
    ) -> Result<StreamReport, FormatError> {
        Err(FormatError::unsupported("test adapter is scan-only"))
    }

    fn stream_file(
        &mut self,
        _file_id: &FileId,
        _sink: &mut dyn FileDataSink,
    ) -> Result<FileStreamReport, FormatError> {
        Err(FormatError::unsupported("test adapter is scan-only"))
    }
}

/// Construct the reader-facing catalog row without the removed foreign SQL writer.
fn foreign_test_unit(format_id: &str, source_id: String) -> remanence_state::CatalogUnitRecord {
    remanence_state::CatalogUnitRecord {
        unit_id: "foreign:test-unit".to_string(),
        tape_uuid: Vec::new(),
        origin_kind: "foreign_archive".to_string(),
        format_id: format_id.to_string(),
        native_object_id: None,
        scan_id: Some("scan-test-1".to_string()),
        source_kind: Some("byte_stream_dump".to_string()),
        source_id: Some(source_id),
        confidence: Some("high".to_string()),
        entry_count: Some(1),
        damage_event_count: Some(1),
        last_scan_at_utc: Some("2026-05-28T13:15:00Z".to_string()),
        adapter_state: b"test-resume-state".to_vec(),
        created_at_utc: "2026-05-28T13:15:01Z".to_string(),
    }
}

fn audit_record(
    sequence: u64,
    event: AuditEvent,
    operation_id: Uuid,
    session_id: Option<Uuid>,
    detail: BTreeMap<String, CborValue>,
) -> AuditRecord {
    AuditRecord {
        schema_version: 1,
        record_uuid: Uuid::from_u128(sequence as u128),
        sequence,
        timestamp_utc: format!("2026-05-28T13:15:0{sequence}Z"),
        host_id: "host".to_string(),
        process_id: 123,
        software_build: Some("test-build".to_string()),
        actor: AuditActor::System,
        source_layer: SourceLayer::Layer5,
        operation_id: Some(operation_id),
        session_id,
        idempotency_key: None,
        event,
        subject: AuditSubject {
            kind: "object".to_string(),
            id: Some("subject-1".to_string()),
        },
        detail,
    }
}

fn detail(entries: &[(&str, CborValue)]) -> BTreeMap<String, CborValue> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect()
}

fn sha256_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().to_vec()
}

/// Test sink that injects a deterministic write failure after a fixed
/// number of successful tape blocks while preserving all captured writes.
#[derive(Debug)]
struct FailAfterBlocksSink {
    inner: VecBlockSink,
    max_successful_blocks: usize,
}

impl FailAfterBlocksSink {
    fn new(max_successful_blocks: usize) -> Self {
        Self {
            inner: VecBlockSink::new(),
            max_successful_blocks,
        }
    }
}

impl BlockSink for FailAfterBlocksSink {
    fn write_block(&mut self, buf: &[u8]) -> Result<WriteOutcome, TapeIoError> {
        if self.inner.blocks.len() >= self.max_successful_blocks {
            return Err(remanence_library::TapeIoError::new(
                remanence_library::TapeIoErrorKind::OperationFailed(
                    "injected write_block failure".to_string(),
                ),
            ));
        }
        self.inner.write_block(buf)
    }

    fn write_filemarks(&mut self, count: u32) -> Result<WriteFilemarksOutcome, TapeIoError> {
        self.inner.write_filemarks(count)
    }

    fn position(&mut self) -> Result<TapePosition, TapeIoError> {
        self.inner.position()
    }
}

#[derive(Debug)]
struct BatchedVecSink {
    inner: VecBlockSink,
    batch_blocks: u32,
    batch_calls: u64,
}

impl BatchedVecSink {
    fn new(batch_blocks: u32) -> Self {
        assert!(batch_blocks > 1, "test batch size must exercise batching");
        Self {
            inner: VecBlockSink::new(),
            batch_blocks,
            batch_calls: 0,
        }
    }
}

impl BlockSink for BatchedVecSink {
    fn write_block(&mut self, buf: &[u8]) -> Result<WriteOutcome, TapeIoError> {
        self.inner.write_block(buf)
    }

    fn write_block_batch(
        &mut self,
        buf: &[u8],
        block_size_bytes: u32,
    ) -> Result<WriteBatchOutcome, TapeIoError> {
        self.batch_calls = self.batch_calls.saturating_add(1);
        self.inner.write_block_batch(buf, block_size_bytes)
    }

    fn write_batch_blocks(&self, _block_size_bytes: u32) -> u32 {
        self.batch_blocks
    }

    fn requested_write_batch_blocks(&self) -> u32 {
        self.batch_blocks
    }

    fn write_filemarks(&mut self, count: u32) -> Result<WriteFilemarksOutcome, TapeIoError> {
        self.inner.write_filemarks(count)
    }

    fn position(&mut self) -> Result<TapePosition, TapeIoError> {
        self.inner.position()
    }
}

/// Test sink that reports one partial fixed batch after the bootstrap has
/// been written, modeling an object body that cannot be committed.
#[derive(Debug)]
struct PartialBatchSink {
    inner: VecBlockSink,
    batch_blocks: u32,
    partial_records: u32,
    injected: bool,
}

impl PartialBatchSink {
    fn new(batch_blocks: u32, partial_records: u32) -> Self {
        assert!(batch_blocks > 1, "test batch size must exercise batching");
        assert!(
            partial_records > 0 && partial_records < batch_blocks,
            "partial batch must write a nonzero prefix"
        );
        Self {
            inner: VecBlockSink::new(),
            batch_blocks,
            partial_records,
            injected: false,
        }
    }
}

impl BlockSink for PartialBatchSink {
    fn write_block(&mut self, buf: &[u8]) -> Result<WriteOutcome, TapeIoError> {
        self.inner.write_block(buf)
    }

    fn write_block_batch(
        &mut self,
        buf: &[u8],
        block_size_bytes: u32,
    ) -> Result<WriteBatchOutcome, TapeIoError> {
        let block_size = usize::try_from(block_size_bytes).expect("test block size fits usize");
        assert_eq!(
            buf.len() % block_size,
            0,
            "test batch buffer must contain whole records"
        );
        let records = u32::try_from(buf.len() / block_size).expect("test record count fits");
        if !self.injected && records > self.partial_records {
            self.injected = true;
            let partial_len =
                usize::try_from(self.partial_records).expect("partial count fits") * block_size;
            return self
                .inner
                .write_block_batch(&buf[..partial_len], block_size_bytes);
        }
        self.inner.write_block_batch(buf, block_size_bytes)
    }

    fn write_batch_blocks(&self, _block_size_bytes: u32) -> u32 {
        self.batch_blocks
    }

    fn requested_write_batch_blocks(&self) -> u32 {
        self.batch_blocks
    }

    fn write_filemarks(&mut self, count: u32) -> Result<WriteFilemarksOutcome, TapeIoError> {
        self.inner.write_filemarks(count)
    }

    fn position(&mut self) -> Result<TapePosition, TapeIoError> {
        self.inner.position()
    }
}

/// Test sink that reports a full record count but a short byte count for
/// one object-body batch. This models inconsistent completion accounting
/// at the physical submission boundary.
#[derive(Debug)]
struct ShortByteBatchSink {
    inner: VecBlockSink,
    batch_blocks: u32,
    bootstrap_delimited: bool,
    injected: bool,
}

impl ShortByteBatchSink {
    fn new(batch_blocks: u32) -> Self {
        assert!(batch_blocks > 1, "test batch size must exercise batching");
        Self {
            inner: VecBlockSink::new(),
            batch_blocks,
            bootstrap_delimited: false,
            injected: false,
        }
    }
}

impl BlockSink for ShortByteBatchSink {
    fn write_block(&mut self, buf: &[u8]) -> Result<WriteOutcome, TapeIoError> {
        self.inner.write_block(buf)
    }

    fn write_block_batch(
        &mut self,
        buf: &[u8],
        block_size_bytes: u32,
    ) -> Result<WriteBatchOutcome, TapeIoError> {
        let outcome = self.inner.write_block_batch(buf, block_size_bytes)?;
        if self.bootstrap_delimited && !self.injected {
            self.injected = true;
            return Ok(WriteBatchOutcome::from_computed_position(
                outcome.records_written,
                outcome
                    .bytes_written
                    .checked_sub(1)
                    .expect("nonempty test batch"),
                outcome.early_warning,
                outcome.end_of_medium,
                outcome.position_after,
            ));
        }
        Ok(outcome)
    }

    fn write_batch_blocks(&self, _block_size_bytes: u32) -> u32 {
        self.batch_blocks
    }

    fn requested_write_batch_blocks(&self) -> u32 {
        self.batch_blocks
    }

    fn write_filemarks(&mut self, count: u32) -> Result<WriteFilemarksOutcome, TapeIoError> {
        let outcome = self.inner.write_filemarks(count)?;
        self.bootstrap_delimited = true;
        Ok(outcome)
    }

    fn position(&mut self) -> Result<TapePosition, TapeIoError> {
        self.inner.position()
    }
}

#[derive(Debug)]
struct PositionDriftBatchSink {
    inner: VecBlockSink,
    batch_blocks: u32,
    injected: bool,
}

impl PositionDriftBatchSink {
    fn new(batch_blocks: u32) -> Self {
        assert!(batch_blocks > 1, "test batch size must exercise batching");
        Self {
            inner: VecBlockSink::new(),
            batch_blocks,
            injected: false,
        }
    }
}

impl BlockSink for PositionDriftBatchSink {
    fn write_block(&mut self, buf: &[u8]) -> Result<WriteOutcome, TapeIoError> {
        self.inner.write_block(buf)
    }

    fn write_block_batch(
        &mut self,
        buf: &[u8],
        block_size_bytes: u32,
    ) -> Result<WriteBatchOutcome, TapeIoError> {
        let block_size = usize::try_from(block_size_bytes).expect("test block size fits usize");
        let records = u32::try_from(buf.len() / block_size).expect("test record count fits");
        if !self.injected && records > 1 {
            self.injected = true;
            return Err(remanence_library::TapeIoError::new(remanence_library::TapeIoErrorKind::OperationFailed(
                    "position drift: expected_partition=0 expected_lba=11 device_partition=0 device_lba=12"
                        .to_string(),
                )));
        }
        self.inner.write_block_batch(buf, block_size_bytes)
    }

    fn write_batch_blocks(&self, _block_size_bytes: u32) -> u32 {
        self.batch_blocks
    }

    fn requested_write_batch_blocks(&self) -> u32 {
        self.batch_blocks
    }

    fn write_filemarks(&mut self, count: u32) -> Result<WriteFilemarksOutcome, TapeIoError> {
        self.inner.write_filemarks(count)
    }

    fn position(&mut self) -> Result<TapePosition, TapeIoError> {
        self.inner.position()
    }
}

fn assert_no_pool_write_catalog_reference(
    index: &CatalogIndex,
    caller_object_id: &str,
    tape_uuid: [u8; 16],
) {
    assert!(
        index
            .get_native_object_by_unique_caller_object_id(caller_object_id)
            .expect("query caller object id")
            .is_none(),
        "failed write must not leave an object row"
    );
    assert!(
        index
            .list_native_objects()
            .expect("list native objects")
            .is_empty(),
        "failed write must not leave any native object rows"
    );
    assert!(
        index
            .list_tape_files(&tape_uuid)
            .expect("list tape files")
            .is_empty(),
        "failed write must not leave committed tape-file rows"
    );
}

#[test]
fn select_tape_in_pool_returns_unique_eligible_tape() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_eligible_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);

    let cfg = pool_config("camera.copy-a");
    let selected = select_tape_in_pool(&index, &cfg, 123, &HashSet::new()).expect("select tape");

    assert_eq!(selected.pool_id, "camera.copy-a");
    assert_eq!(selected.tape_uuid, POOL_WRITE_TAPE_UUID);
    assert_eq!(selected.block_size, API_SESSION_BLOCK_SIZE);
    match selected.parity_config {
        ParityConfig::Scheme(ref scheme) => assert_eq!(scheme, &test_scheme()),
        ParityConfig::None => panic!("expected parity scheme"),
    }
}

#[test]
fn select_tape_in_pool_accepts_no_parity_tape_geometry() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);

    let cfg = pool_config("camera.copy-a");
    let selected = select_tape_in_pool(&index, &cfg, 123, &HashSet::new()).expect("select tape");

    assert_eq!(selected.pool_id, "camera.copy-a");
    assert_eq!(selected.tape_uuid, POOL_WRITE_TAPE_UUID);
    assert_eq!(selected.block_size, API_SESSION_BLOCK_SIZE);
    assert!(matches!(selected.parity_config, ParityConfig::None));
}

#[test]
fn tape_io_fence_refuses_pool_selection_until_operator_release() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    let fence = index
        .record_tape_io_fence(remanence_state::TapeIoFenceInput {
            tape_uuid: POOL_WRITE_TAPE_UUID,
            barcode: Some("RMN004L9".to_string()),
            reason: "partial_batch".to_string(),
            evidence_json: Some("{\"written_records\":2}".to_string()),
        })
        .expect("record active tape-I/O fence");

    let cfg = pool_config("camera.copy-a");
    let err = select_tape_in_pool(&index, &cfg, 123, &HashSet::new())
        .expect_err("active tape-I/O fence must block selection");
    match err {
        SelectTapeError::NoWritableTapes { pool_id, reasons } => {
            assert_eq!(pool_id, "camera.copy-a");
            assert!(
                reasons.iter().any(|reason| matches!(
                    reason,
                    WritabilityError::TapeIoFence {
                        quarantine_id,
                        reason,
                    } if quarantine_id == &fence.quarantine_id && reason == "partial_batch"
                )),
                "{reasons:?}"
            );
        }
        other => panic!("unexpected selection error: {other}"),
    }

    index
        .release_tape_io_fence(&fence.quarantine_id, "operator released")
        .expect("release active tape-I/O fence")
        .expect("released fence");
    let selected =
        select_tape_in_pool(&index, &cfg, 123, &HashSet::new()).expect("selection after release");
    assert_eq!(selected.tape_uuid, POOL_WRITE_TAPE_UUID);
}

#[test]
fn startup_accepts_scoped_tape_io_fence_until_operator_release() {
    let (_index_typed, mut index) = typed_index();
    let fence = index
        .record_tape_io_fence(remanence_state::TapeIoFenceInput {
            tape_uuid: POOL_WRITE_TAPE_UUID,
            barcode: Some("RMN004L9".to_string()),
            reason: "position_drift".to_string(),
            evidence_json: Some("{\"expected_lba\":9,\"device_lba\":8}".to_string()),
        })
        .expect("record startup fence");

    reject_active_tape_io_fences_on_startup(&index).expect("scoped fence permits startup");

    index
        .release_tape_io_fence(&fence.quarantine_id, "operator released")
        .expect("release startup fence")
        .expect("released fence");
    reject_active_tape_io_fences_on_startup(&index).expect("startup after release");
}

#[test]
fn select_tape_in_pool_prefers_appendable_written_no_parity_tape() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_no_parity_tape(&mut index, "camera.copy-a", SECOND_POOL_WRITE_TAPE_UUID);
    project_no_parity_tape_usage(&mut index, POOL_WRITE_TAPE_UUID, 7);

    let cfg = pool_config("camera.copy-a");
    let selected =
        select_tape_in_pool(&index, &cfg, 123, &HashSet::new()).expect("select append tape");

    assert_eq!(selected.pool_id, "camera.copy-a");
    assert_eq!(selected.tape_uuid, POOL_WRITE_TAPE_UUID);
    assert_eq!(selected.block_size, API_SESSION_BLOCK_SIZE);
    assert!(matches!(selected.parity_config, ParityConfig::None));
}

#[test]
fn checkpoint_selection_skips_journal_less_legacy_tape() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_no_parity_tape(&mut index, "camera.copy-a", SECOND_POOL_WRITE_TAPE_UUID);
    project_no_parity_tape_usage(&mut index, POOL_WRITE_TAPE_UUID, 7);
    let checkpoint_dir = index
        .library_runtime()
        .expect("typed selection runtime")
        .manifest()
        .tape_root()
        .to_path_buf();
    let cfg = pool_config("camera.copy-a");

    let batched = crate::pool_write::select_tape_in_pool_for_write_session(
        &index,
        &cfg,
        123,
        &HashSet::new(),
        checkpoint_dir.as_path(),
    )
    .expect("batched selection should use the fresh tape");
    assert_eq!(batched.tape_uuid, SECOND_POOL_WRITE_TAPE_UUID);
}

#[test]
fn batched_selection_accepts_non_fresh_tape_with_checkpoint_journal() {
    let _index_typed = TypedRoot::open_with_tape_inputs([(
        ProvisionTapeInput {
            tape_uuid: POOL_WRITE_TAPE_UUID,
            voltag: "RMN004L9".into(),
            block_size: API_SESSION_BLOCK_SIZE,
            parity: ParityConfig::None,
            force: false,
        },
        remanence_state::LabelProvenance::Changer,
        remanence_state::MediaObservation::label_hint("RMN004L9"),
    )]);
    let mut index = _index_typed.catalog().write_handle();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_no_parity_tape_usage(&mut index, POOL_WRITE_TAPE_UUID, 3);
    let checkpoint_dir = index
        .library_runtime()
        .expect("typed selection runtime")
        .manifest()
        .tape_root()
        .to_path_buf();
    append_checkpoint_record(checkpoint_dir.as_path(), POOL_WRITE_TAPE_UUID);

    let selected = crate::pool_write::select_tape_in_pool_for_write_session(
        &index,
        &pool_config("camera.copy-a"),
        123,
        &HashSet::new(),
        checkpoint_dir.as_path(),
    )
    .expect("checkpoint journal should make a non-fresh tape eligible");

    assert_eq!(selected.tape_uuid, POOL_WRITE_TAPE_UUID);
}

#[test]
fn checkpoint_selection_reports_every_accept_sealed_legacy_candidate() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_no_parity_tape(&mut index, "camera.copy-a", SECOND_POOL_WRITE_TAPE_UUID);
    project_no_parity_tape_usage(&mut index, POOL_WRITE_TAPE_UUID, 3);
    project_no_parity_tape_usage(&mut index, SECOND_POOL_WRITE_TAPE_UUID, 5);
    let checkpoint_dir = index
        .library_runtime()
        .expect("typed selection runtime")
        .manifest()
        .tape_root()
        .to_path_buf();

    let error = crate::pool_write::select_tape_in_pool_for_write_session(
        &index,
        &pool_config("camera.copy-a"),
        123,
        &HashSet::new(),
        checkpoint_dir.as_path(),
    )
    .expect_err("journal-less non-fresh pool must fail before ranking");
    let message = error.to_string();

    let SelectTapeError::NoBatchedEligibleTapes {
        pool_id,
        ineligible_candidates,
    } = error
    else {
        panic!("expected batched eligibility error, got {message}");
    };
    assert_eq!(pool_id, "camera.copy-a");
    assert_eq!(ineligible_candidates.len(), 2);
    assert!(message.contains("RMN004L9"), "{message}");
    assert!(message.contains("RMN005L9"), "{message}");
    assert!(message.contains("accept-sealed"), "{message}");
    assert!(message.contains("re-initialized before reuse"), "{message}");
}

/// Run `f` and return every INFO+ event it logged, rendered as text.
fn capture_debug_logs<F: FnOnce() -> T, T>(f: F) -> (T, String) {
    let log_file = tempfile::tempfile().expect("log capture file");
    let mut reader = log_file.try_clone().expect("clone log capture file");
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || log_file.try_clone().expect("clone log writer"))
        .finish();
    ensure_log_capture_anchor();
    let result = tracing::subscriber::with_default(subscriber, f);
    let mut logs = String::new();
    std::io::Seek::rewind(&mut reader).expect("rewind log capture");
    reader.read_to_string(&mut logs).expect("read log capture");
    (result, logs)
}

#[test]
fn selection_logs_fenced_skips_at_debug_when_another_tape_is_selected() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_no_parity_tape(&mut index, "camera.copy-a", SECOND_POOL_WRITE_TAPE_UUID);
    let fence = index
        .record_tape_io_fence(remanence_state::TapeIoFenceInput {
            tape_uuid: [0x0f; 16],
            barcode: Some("RMN004L9".to_string()),
            reason: "position_mismatch".to_string(),
            evidence_json: None,
        })
        .expect("record barcode fence");
    let cfg = pool_config("camera.copy-a");

    let (selected, logs) =
        capture_debug_logs(|| select_tape_in_pool(&index, &cfg, 123, &HashSet::new()));
    let selected = selected.expect("the unfenced tape is selected");
    assert_eq!(selected.tape_uuid, SECOND_POOL_WRITE_TAPE_UUID);
    assert!(
        logs.contains("DEBUG") && logs.contains("pool selection skipped tape"),
        "{logs}"
    );
    assert!(
        logs.contains(&format!(
            "fenced by {}: position_mismatch",
            fence.quarantine_id
        )),
        "{logs}"
    );
    assert!(
        logs.contains(&Uuid::from_bytes(POOL_WRITE_TAPE_UUID).to_string()),
        "{logs}"
    );
    assert_eq!(
        logs.matches("pool selection skipped tape").count(),
        1,
        "{logs}"
    );
    assert!(
        !logs.contains("INFO"),
        "speculative selector passes stay DEBUG: {logs}"
    );

    // Nothing is logged when no candidate was fenced.
    index
        .release_tape_io_fence(&fence.quarantine_id, "operator released")
        .expect("release fence")
        .expect("released fence");
    let (selected, logs) =
        capture_debug_logs(|| select_tape_in_pool(&index, &cfg, 123, &HashSet::new()));
    assert_eq!(
        selected.expect("selection after release").tape_uuid,
        POOL_WRITE_TAPE_UUID
    );
    assert!(!logs.contains("pool selection skipped tape"), "{logs}");
}

#[test]
fn selection_ranks_unlabelled_rows_after_every_labelled_row() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    // The unlabelled row has the lower UUID, so neither the voltag nor the
    // UUID tie-break may put it first.
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_no_parity_tape(&mut index, "camera.copy-a", SECOND_POOL_WRITE_TAPE_UUID);
    project_no_parity_tape(&mut index, "camera.copy-a", [9u8; 16]);
    let conn = rusqlite::Connection::open(index.path()).expect("open catalog");
    conn.execute(
        "update tapes set voltag = null, voltag_source = null where tape_uuid = ?1",
        rusqlite::params![POOL_WRITE_TAPE_UUID.to_vec()],
    )
    .expect("clear voltag");
    drop(conn);
    let cfg = pool_config("camera.copy-a");

    for policy in [
        &crate::pool_selection::CompleteOrFill as &dyn crate::pool_selection::PoolSelectionPolicy,
        &crate::pool_selection::FillOldest,
    ] {
        let selected = crate::pool_write::select_tape_in_pool_with_policy(
            &index,
            &cfg,
            123,
            &HashSet::new(),
            policy,
        )
        .expect("select labelled tape");
        assert_eq!(selected.tape_uuid, SECOND_POOL_WRITE_TAPE_UUID);
    }

    // Once every labelled row is out of the way, the unlabelled row is still
    // a candidate; it only ranks last.
    let reserved = HashSet::from([SECOND_POOL_WRITE_TAPE_UUID, [9u8; 16]]);
    let selected = select_tape_in_pool(&index, &cfg, 123, &reserved).expect("select remaining");
    assert_eq!(selected.tape_uuid, POOL_WRITE_TAPE_UUID);
}

#[test]
fn checkpoint_selection_skips_reserved_tape_before_peeking_its_log() {
    let _index_typed = TypedRoot::open_with_tape_inputs([(
        ProvisionTapeInput {
            tape_uuid: POOL_WRITE_TAPE_UUID,
            voltag: "RMN004L9".into(),
            block_size: API_SESSION_BLOCK_SIZE,
            parity: ParityConfig::None,
            force: false,
        },
        remanence_state::LabelProvenance::Changer,
        remanence_state::MediaObservation::label_hint("RMN004L9"),
    )]);
    let mut index = _index_typed.catalog().write_handle();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_no_parity_tape(&mut index, "camera.copy-a", SECOND_POOL_WRITE_TAPE_UUID);
    project_no_parity_tape_usage(&mut index, POOL_WRITE_TAPE_UUID, 3);
    let checkpoint_dir = index
        .library_runtime()
        .expect("typed selection runtime")
        .manifest()
        .tape_root()
        .to_path_buf();
    append_checkpoint_record(checkpoint_dir.as_path(), POOL_WRITE_TAPE_UUID);
    // The live owner of the reserved tape holds its exclusive tape-log lease.
    let owner = remanence_state::TapeAuthority::open(
        checkpoint_dir.as_path(),
        POOL_WRITE_TAPE_UUID,
        index.path(),
    )
    .expect("open owner authority");
    let _lease = owner.acquire_exclusive().expect("owner holds the lease");
    let reserved = HashSet::from([POOL_WRITE_TAPE_UUID]);

    let selected = crate::pool_write::select_tape_in_pool_for_write_session(
        &index,
        &pool_config("camera.copy-a"),
        123,
        &reserved,
        checkpoint_dir.as_path(),
    )
    .expect("selection never peeks the reserved tape's log");
    assert_eq!(selected.tape_uuid, SECOND_POOL_WRITE_TAPE_UUID);

    // With only the reserved tape left, the reservation is what is reported.
    let both = HashSet::from([POOL_WRITE_TAPE_UUID, SECOND_POOL_WRITE_TAPE_UUID]);
    let error = crate::pool_write::select_tape_in_pool_for_write_session(
        &index,
        &pool_config("camera.copy-a"),
        123,
        &both,
        checkpoint_dir.as_path(),
    )
    .expect_err("every tape is reserved");
    assert!(
        matches!(
            error,
            SelectTapeError::NoUnreservedWritableTapes {
                reserved_tape_count: 2,
                ..
            }
        ),
        "{error}"
    );
}

#[test]
fn select_tape_in_pool_reports_unknown_pool() {
    let (_index_typed, index) = typed_index();

    let cfg = pool_config("missing.pool");
    let err = select_tape_in_pool(&index, &cfg, 123, &HashSet::new()).expect_err("unknown pool");

    assert!(matches!(
        err,
        SelectTapeError::UnknownPool { ref pool_id } if pool_id == "missing.pool"
    ));
}

#[test]
fn select_tape_in_pool_reports_empty_pool() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");

    let cfg = pool_config("camera.copy-a");
    let err = select_tape_in_pool(&index, &cfg, 123, &HashSet::new()).expect_err("empty pool");

    assert!(matches!(
        err,
        SelectTapeError::EmptyPool { ref pool_id } if pool_id == "camera.copy-a"
    ));
}

#[test]
fn select_tape_in_pool_uses_policy_for_multiple_eligible_tapes() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_eligible_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_eligible_tape(&mut index, "camera.copy-a", SECOND_POOL_WRITE_TAPE_UUID);

    let cfg = pool_config("camera.copy-a");
    let selected = select_tape_in_pool(&index, &cfg, 123, &HashSet::new()).expect("select tape");

    assert_eq!(selected.pool_id, "camera.copy-a");
    assert_eq!(selected.tape_uuid, POOL_WRITE_TAPE_UUID);
}

#[test]
fn write_session_selection_respects_the_physical_library_scope() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_eligible_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_eligible_tape(&mut index, "camera.copy-a", SECOND_POOL_WRITE_TAPE_UUID);
    let cfg = pool_config("camera.copy-a");
    let allowed = HashSet::from([SECOND_POOL_WRITE_TAPE_UUID]);
    let checkpoint_dir = index
        .library_runtime()
        .expect("typed selection runtime")
        .manifest()
        .tape_root()
        .to_path_buf();

    let selected = crate::pool_write::select_tape_in_pool_for_write_session_scoped(
        &index,
        &cfg,
        123,
        &crate::pool_write::TapeSelectionHolds::default(),
        checkpoint_dir.as_path(),
        &allowed,
        &mut crate::pool_write::SelectionSkips::default(),
    )
    .expect("select tape from physical library scope");

    assert_eq!(selected.tape_uuid, SECOND_POOL_WRITE_TAPE_UUID);
}

#[test]
fn select_tape_in_pool_excludes_reserved_preferred_tape() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_eligible_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    project_eligible_tape(&mut index, "camera.copy-a", SECOND_POOL_WRITE_TAPE_UUID);
    let reserved = [POOL_WRITE_TAPE_UUID].into_iter().collect();

    let cfg = pool_config("camera.copy-a");
    let selected =
        select_tape_in_pool(&index, &cfg, 123, &reserved).expect("select unreserved tape");

    assert_eq!(selected.pool_id, "camera.copy-a");
    assert_eq!(selected.tape_uuid, SECOND_POOL_WRITE_TAPE_UUID);
}

#[test]
fn select_tape_in_pool_errors_when_only_eligible_tape_is_reserved() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_eligible_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    let reserved = [POOL_WRITE_TAPE_UUID].into_iter().collect();

    let cfg = pool_config("camera.copy-a");
    let err = select_tape_in_pool(&index, &cfg, 123, &reserved)
        .expect_err("reserved-only pool must fail");

    assert!(matches!(
        err,
        SelectTapeError::NoUnreservedWritableTapes {
            ref pool_id,
            reserved_tape_count: 1,
        } if pool_id == "camera.copy-a"
    ));
}

#[test]
fn select_tape_in_pool_uses_partially_written_no_parity_tape_to_complete() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape_with_block_size(
        &mut index,
        "camera.copy-a",
        POOL_WRITE_TAPE_UUID,
        API_SESSION_BLOCK_SIZE,
    );
    project_no_parity_tape_with_block_size(
        &mut index,
        "camera.copy-a",
        SECOND_POOL_WRITE_TAPE_UUID,
        API_SESSION_BLOCK_SIZE,
    );
    let cfg = pool_config_with_watermarks("camera.copy-a", 0.0001, 0.0002, 0);
    let low_bytes = watermark_floor_bytes(raw_capacity_bytes(LtoGen::Lto9), cfg.watermark_low)
        .expect("low watermark");
    let object_size = u64::from(API_SESSION_BLOCK_SIZE) * 2;
    let ordinals_before_low = low_bytes / u64::from(API_SESSION_BLOCK_SIZE);
    project_no_parity_tape_usage(
        &mut index,
        SECOND_POOL_WRITE_TAPE_UUID,
        ordinals_before_low - 1,
    );

    let selected = select_tape_in_pool(&index, &cfg, object_size, &HashSet::new())
        .expect("select completing append tape");

    assert_eq!(selected.tape_uuid, SECOND_POOL_WRITE_TAPE_UUID);
}

#[test]
fn select_tape_in_pool_reuses_appendable_no_parity_tape_before_fresh_empty_tape() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape_with_block_size(
        &mut index,
        "camera.copy-a",
        POOL_WRITE_TAPE_UUID,
        API_SESSION_BLOCK_SIZE,
    );
    project_no_parity_tape_with_block_size(
        &mut index,
        "camera.copy-a",
        SECOND_POOL_WRITE_TAPE_UUID,
        API_SESSION_BLOCK_SIZE,
    );
    let cfg = pool_config_with_watermarks("camera.copy-a", 0.0001, 0.0002, 0);
    let low_bytes = watermark_floor_bytes(raw_capacity_bytes(LtoGen::Lto9), cfg.watermark_low)
        .expect("low watermark");
    let object_size = u64::from(API_SESSION_BLOCK_SIZE) * 2;
    let ordinals_before_low = low_bytes / u64::from(API_SESSION_BLOCK_SIZE);
    project_no_parity_tape_usage(&mut index, POOL_WRITE_TAPE_UUID, ordinals_before_low - 3);

    let selected = select_tape_in_pool(&index, &cfg, object_size, &HashSet::new())
        .expect("select appendable tape");

    assert_eq!(selected.tape_uuid, POOL_WRITE_TAPE_UUID);
}

#[test]
fn select_tape_in_pool_enforces_capacity_invariant_against_lto_capacity() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_eligible_tape_with_voltag(
        &mut index,
        "camera.copy-a",
        POOL_WRITE_TAPE_UUID,
        "RMN004L1",
    );
    let cfg = pool_config_with_watermarks("camera.copy-a", 0.10, 0.11, 1_000_000_001);

    let err = select_tape_in_pool(&index, &cfg, 1, &HashSet::new())
        .expect_err("too-narrow watermark band must reject");

    assert!(
        matches!(
            err,
            SelectTapeError::State(StateError::ConfigInvalid(ref message))
                if message.contains("watermark band")
        ),
        "{err}"
    );
}

#[test]
fn seal_decision_uses_actual_position_inclusive_boundary() {
    assert_eq!(
        seal_decision_after_write(
            TapePositionAfterWrite {
                used_bytes: 100,
                early_warning: false,
            },
            100,
            None,
        ),
        Some(TapeSealReason::ReachedLowWatermark)
    );
}

#[test]
fn seal_decision_keeps_below_low_tape_active_without_force_or_early_warning() {
    assert_eq!(
        seal_decision_after_write(
            TapePositionAfterWrite {
                used_bytes: 99,
                early_warning: false,
            },
            100,
            None,
        ),
        None
    );
}

#[test]
fn seal_decision_hardware_early_warning_wins_below_low() {
    assert_eq!(
        seal_decision_after_write(
            TapePositionAfterWrite {
                used_bytes: 10,
                early_warning: true,
            },
            100,
            None,
        ),
        Some(TapeSealReason::HardwareEarlyWarning)
    );
}

#[test]
fn seal_decision_honors_force_seal_valve_below_low() {
    assert_eq!(
        seal_decision_after_write(
            TapePositionAfterWrite {
                used_bytes: 10,
                early_warning: false,
            },
            100,
            Some(TapeSealReason::NoPendingObjectFits),
        ),
        Some(TapeSealReason::NoPendingObjectFits)
    );
}

#[test]
fn write_object_to_pool_returns_locator_commits_catalog_and_round_trips_payload() {
    const BLOCK_SIZE: u32 = 256 * 1024;
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_eligible_tape_with_block_size(
        &mut index,
        "camera.copy-a",
        POOL_WRITE_TAPE_UUID,
        BLOCK_SIZE,
    );
    let source_dir = temp_dir("remanence-api-pool-write-src");
    let restore_dir = temp_dir("remanence-api-pool-write-restore");
    let source_path = source_dir.join("payload.bin");
    let payload = b"pool targeted write payload".to_vec();
    std::fs::write(&source_path, &payload).expect("write source payload");
    let expected_hash = sha256_bytes(&payload);
    let mut tape_sink = VecBlockSink::new();
    let cfg = pool_config_with_block_size("camera.copy-a", BLOCK_SIZE);

    let result = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: " camera.copy-a ".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-pool-core".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("write object to pool");

    assert_eq!(result.object.caller_object_id, "caller-pool-core");
    assert_eq!(result.object.content_sha256.to_vec(), expected_hash);
    assert_eq!(result.object.logical_size_bytes, payload.len() as u64);
    assert_eq!(result.object.body_format, "rem-object-v1");
    assert_eq!(result.object.copies.len(), 1);
    let copy = &result.object.copies[0];
    assert_eq!(copy.tape_uuid, POOL_WRITE_TAPE_UUID);
    assert_eq!(copy.pool_id, "camera.copy-a");
    assert_eq!(
        copy.tape_file_number,
        result.expect_write_report().object_close.tape_file_number
    );
    assert_eq!(
        copy.first_body_lba,
        result.expect_write_report().catalog.files[0]
            .first_chunk_lba
            .expect("payload lba")
            .0
    );

    let committed = index
        .get_native_object(result.object.object_id_text().as_str())
        .expect("query committed object")
        .expect("committed object exists");
    assert_eq!(
        committed.caller_object_id.as_deref(),
        Some("caller-pool-core")
    );
    assert_eq!(
        committed.content_hash.as_deref(),
        Some(expected_hash.as_slice())
    );
    assert_eq!(committed.instances.len(), 1);
    assert_eq!(
        committed.instances[0].pool_id.as_deref(),
        Some(copy.pool_id.as_str())
    );
    assert_eq!(committed.instances[0].first_body_lba, copy.first_body_lba);
    let projected_file = &result.expect_write_report().catalog.files[0];
    let committed_file = index
        .get_native_object_file(
            result.object.object_id_text().as_str(),
            projected_file.file_id.as_str(),
        )
        .expect("query committed object file")
        .expect("committed object file exists");
    assert_eq!(committed_file.path, "payload.bin");
    assert_eq!(
        committed_file.size_bytes,
        u64::try_from(payload.len()).expect("payload length fits u64")
    );
    assert_eq!(committed_file.file_sha256, expected_hash);
    assert_eq!(
        committed_file.first_chunk_lba,
        projected_file.first_chunk_lba.map(|lba| lba.0)
    );
    assert_eq!(committed_file.chunk_count, projected_file.chunk_count);

    let object_block_start = 1usize;
    let object_block_count =
        usize::try_from(result.expect_write_report().object_close.data_block_count)
            .expect("object block count fits usize");
    let object_blocks =
        tape_sink.blocks[object_block_start..object_block_start + object_block_count].to_vec();
    let mut object_source = VecBlockSource::new(object_blocks);
    let restore = restore_object_to_directory(
        &mut object_source,
        BLOCK_SIZE as usize,
        result.expect_write_report().layout.projected_size_blocks,
        &restore_dir,
        FilesystemRestoreOptions::default(),
    )
    .expect("restore object");

    assert_eq!(restore.files_written, 1);
    assert_eq!(
        std::fs::read(restore_dir.join("payload.bin")).unwrap(),
        payload
    );
}

#[test]
fn no_parity_write_round_trips_payload_and_commits_without_parity_geometry() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-no-parity-src");
    let source_path = source_dir.join("payload.bin");
    let payload = b"scenario-a no parity payload".to_vec();
    std::fs::write(&source_path, &payload).expect("write source payload");
    let mut tape_sink = VecBlockSink::new();
    let cfg = pool_config("scenario-a");

    let result = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-no-parity".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("write no-parity object");

    assert_eq!(tape_sink.filemarks, vec![1, 1]);
    assert_eq!(
        result
            .expect_write_report()
            .catalog
            .object_copy
            .first_parity_data_ordinal,
        None
    );
    assert_eq!(
        result
            .expect_write_report()
            .catalog
            .object_copy
            .protected_until_ordinal,
        None
    );
    let bootstrap = parse_bootstrap_block(&tape_sink.blocks[0]).expect("parse no-parity bootstrap");
    assert!(bootstrap.no_parity_flag);
    assert!(bootstrap.scheme.is_none());
    assert_eq!(bootstrap.tape_uuid, POOL_WRITE_TAPE_UUID);

    let mut source = VecBlockSource::new(tape_sink.blocks.clone());
    verify_tape_identity(&mut source, &POOL_WRITE_TAPE_UUID)
        .expect("verify matching no-parity bootstrap");
    let read = read_rem_tar_object(
        &mut source,
        API_SESSION_BLOCK_SIZE as usize,
        result.expect_write_report().layout.projected_size_blocks,
    )
    .expect("read no-parity REM-OBJECT object");
    assert_eq!(
        read.entry("payload.bin").expect("payload entry").data,
        payload
    );

    let tape = index
        .get_tape(&POOL_WRITE_TAPE_UUID)
        .expect("query tape")
        .expect("tape row");
    assert_eq!(tape.scheme_id, None);
    assert_eq!(tape.data_blocks_per_stripe, None);
    assert_eq!(tape.parity_blocks_per_stripe, None);
    assert_eq!(tape.stripes_per_neighborhood, None);

    let committed = index
        .get_native_object(result.object.object_id_text().as_str())
        .expect("query committed no-parity object")
        .expect("committed no-parity object exists");
    assert_eq!(
        committed.metadata_hash.as_deref(),
        Some(&result.expect_write_report().catalog.object.manifest_sha256[..])
    );
    assert_eq!(committed.instances.len(), 1);
    assert_eq!(committed.instances[0].first_parity_data_ordinal, None);
    assert_eq!(committed.instances[0].protected_until_ordinal, None);
}

#[test]
fn fresh_tape_first_object_span_excludes_bootstrap_prefix_and_trailing_filemark() {
    // The panel's named fixture, no-parity flavor: the fresh-tape
    // bootstrap prefix (bootstrap block at LBA 0 + its filemark at 1)
    // precedes the first object's start and is excluded at capture, so
    // the object's span is [2, 2 + block_count) — exclusive — with the
    // trailing filemark at 2 + block_count outside the span.
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-fresh-span-src");
    let source_path = source_dir.join("payload.bin");
    std::fs::write(&source_path, b"fresh tape span payload").expect("write source payload");
    let mut tape_sink = VecBlockSink::new();
    let cfg = pool_config("scenario-a");

    let result = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-fresh-span".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("write no-parity object");

    let report = result.expect_write_report();
    let entries = &report.catalog.tape_file_bundle.files;
    assert_eq!(entries.len(), 2, "fresh tape: bootstrap prefix + object");
    let bootstrap = &entries[0];
    assert_eq!(bootstrap.kind, remanence_parity::TapeFileKind::Bootstrap);
    assert_eq!(
        bootstrap.physical_start_hint,
        Some(0),
        "the fresh-tape bootstrap prefix starts at BOT — Some(0), a valid position, not absent"
    );
    let object = &entries[1];
    assert_eq!(object.kind, remanence_parity::TapeFileKind::Object);
    assert_eq!(
        object.physical_start_hint,
        Some(2),
        "the first object's start sits after the bootstrap prefix, never at 0"
    );
    assert_eq!(object.block_count, report.layout.projected_size_blocks);
    // Exclusive span: the trailing filemark at start + block_count is
    // outside it, so the position after that filemark is one more.
    let span_end_exclusive = object.physical_start_hint.expect("captured") + object.block_count;
    assert_eq!(
        report.object_close.filemark_outcome.position_after.lba,
        span_end_exclusive + 1,
        "start + block_count addresses the trailing filemark, outside the span"
    );
    assert_eq!(report.object_close.physical_start_lba, Some(2));

    // The catalog read path serves the same span through the
    // instance→tape-file join — the fact the wire fields project.
    let committed = index
        .get_native_object(result.object.object_id_text().as_str())
        .expect("query committed object")
        .expect("committed object exists");
    assert_eq!(committed.instances.len(), 1);
    assert_eq!(committed.instances[0].global_start_block, Some(2));
    assert_eq!(
        committed.instances[0].global_end_block,
        Some(span_end_exclusive)
    );
}

#[test]
fn no_parity_stored_images_cross_read_between_serial_and_batched_paths() {
    let source_dir = temp_dir("remanence-api-cross-version-src");
    let source_path = source_dir.join("payload.bin");
    let payload = (0..(API_SESSION_BLOCK_SIZE as usize * 6 + 123))
        .map(|value| u8::try_from(value % 251).unwrap())
        .collect::<Vec<_>>();
    std::fs::write(&source_path, &payload).expect("write source payload");
    let cfg = pool_config("scenario-a");

    let (_batched_index_typed, mut batched_index) = typed_index();
    project_pool(&mut batched_index, "scenario-a");
    project_no_parity_tape(&mut batched_index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let mut batched_sink = BatchedVecSink::new(4);
    let batched = write_object_to_pool(
        &mut batched_index,
        &mut batched_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-batched-image".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("write batched image");
    assert!(
        batched_sink.batch_calls > 0,
        "test must exercise write_block_batch"
    );
    let batched_block_count =
        usize::try_from(batched.expect_write_report().object_close.data_block_count)
            .expect("batched block count fits usize");
    let mut old_reader =
        VecBlockSource::new(batched_sink.inner.blocks[1..1 + batched_block_count].to_vec());
    let old_read = read_rem_tar_object(
        &mut old_reader,
        API_SESSION_BLOCK_SIZE as usize,
        batched.expect_write_report().layout.projected_size_blocks,
    )
    .expect("old single-block reader reads batched image");
    assert_eq!(
        old_read
            .entry("payload.bin")
            .expect("payload entry")
            .data
            .as_slice(),
        payload.as_slice()
    );

    let (_serial_index_typed, mut serial_index) = typed_index();
    project_pool(&mut serial_index, "scenario-a");
    project_no_parity_tape(&mut serial_index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let mut serial_sink = VecBlockSink::new();
    let serial = write_object_to_pool(
        &mut serial_index,
        &mut serial_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-serial-image".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("write serial image");
    let serial_block_count =
        usize::try_from(serial.expect_write_report().object_close.data_block_count)
            .expect("serial block count fits usize");
    let mut batched_reader =
        VecBlockSource::new(serial_sink.blocks[1..1 + serial_block_count].to_vec())
            .with_read_batch_blocks_for_test(4);
    let mut restored = Vec::new();
    let mut capture = crate::read_core::CapturePayloadSink::new(&mut restored);
    let position = remanence_library::BlockSource::position(&mut batched_reader).unwrap();
    crate::read_core::read_object_payload(
        &mut batched_reader,
        API_SESSION_BLOCK_SIZE as usize,
        serial.expect_write_report().layout.projected_size_blocks,
        position,
        None,
        &mut capture,
    )
    .expect("new batched reader reads serial image");
    let (bytes_written, _digest) = capture.finish().expect("finish capture");
    assert_eq!(bytes_written, payload.len() as u64);
    assert_eq!(restored, payload);
    assert!(
        batched_reader.calls.iter().any(|call| matches!(
            call,
            remanence_library::VecBlockSourceCall::ReadBlockBatch {
                requested_records,
                ..
            } if *requested_records > 1
        )),
        "test must exercise read_block_batch: {:?}",
        batched_reader.calls
    );
}

#[test]
fn partial_batched_no_parity_write_is_uncommittable_without_automatic_fence() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-partial-batch-src");
    let source_path = source_dir.join("payload.bin");
    let payload = vec![0xA5; API_SESSION_BLOCK_SIZE as usize * 8];
    std::fs::write(&source_path, &payload).expect("write source payload");
    let mut tape_sink = PartialBatchSink::new(4, 2);
    let cfg = pool_config("scenario-a");

    let err = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-partial-batch".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect_err("partial batch must fail the write");

    assert!(
        err.to_string()
            .contains("partial fixed batch uncommittable"),
        "{err}"
    );
    assert_eq!(
        tape_sink.inner.filemarks,
        vec![1],
        "bootstrap filemark is allowed; object-closing filemark must not be written"
    );
    assert_no_pool_write_catalog_reference(&index, "caller-partial-batch", POOL_WRITE_TAPE_UUID);
    assert!(
        index
            .tape_io_admission_conflicts(&POOL_WRITE_TAPE_UUID, Some("RMN004L9"))
            .unwrap()
            .is_empty(),
        "the session owner records the dispatched tail; the writer does not fence"
    );
}

#[test]
fn encrypted_no_parity_short_byte_batch_is_uncommittable_without_automatic_fence() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-short-byte-encrypted-src");
    let source_path = source_dir.join("payload.bin");
    let payload = vec![0x5A; API_SESSION_BLOCK_SIZE as usize * 8];
    std::fs::write(&source_path, &payload).expect("write source payload");
    let mut tape_sink = ShortByteBatchSink::new(4);
    let cfg = pool_config("scenario-a");
    let (_private_key, recipients) = recipient_pair(0x52);

    let err = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-short-byte-encrypted".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Encrypted { recipients },
        },
    )
    .expect_err("short byte accounting must fail the write");

    let message = err.to_string();
    assert!(
        message.contains("partial fixed batch uncommittable"),
        "{err}"
    );
    assert!(message.contains("requested_bytes="), "{err}");
    assert!(message.contains("written_bytes="), "{err}");
    assert_eq!(
        tape_sink.inner.filemarks,
        vec![1],
        "bootstrap filemark is allowed; object-closing filemark must not be written"
    );
    assert_no_pool_write_catalog_reference(
        &index,
        "caller-short-byte-encrypted",
        POOL_WRITE_TAPE_UUID,
    );
    assert!(
        index
            .tape_io_admission_conflicts(&POOL_WRITE_TAPE_UUID, Some("RMN004L9"))
            .unwrap()
            .is_empty(),
        "the session owner records the dispatched tail; the writer does not fence"
    );
}

#[test]
fn position_drift_during_batched_write_is_uncommittable_without_automatic_fence() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-position-drift-src");
    let source_path = source_dir.join("payload.bin");
    let payload = vec![0x5A; API_SESSION_BLOCK_SIZE as usize * 4];
    std::fs::write(&source_path, &payload).expect("write source payload");
    let mut tape_sink = PositionDriftBatchSink::new(4);
    let cfg = pool_config("scenario-a");

    let err = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-position-drift".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect_err("position drift must fail the write");

    assert!(err.to_string().contains("position drift"), "{err}");
    assert_eq!(
        tape_sink.inner.filemarks,
        vec![1],
        "object-closing filemark must not be written after drift"
    );
    assert_no_pool_write_catalog_reference(&index, "caller-position-drift", POOL_WRITE_TAPE_UUID);
    assert!(
        index
            .tape_io_admission_conflicts(&POOL_WRITE_TAPE_UUID, Some("RMN004L9"))
            .unwrap()
            .is_empty(),
        "the session owner records the dispatched tail; the writer does not fence"
    );
}

#[test]
fn encrypted_no_parity_write_round_trips_payload_and_commits_envelope_fields() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-encrypted-no-parity-src");
    let source_path = source_dir.join("payload.bin");
    let payload = b"encrypted no parity payload".to_vec();
    std::fs::write(&source_path, &payload).expect("write source payload");
    let mut tape_sink = VecBlockSink::new();
    let cfg = pool_config("scenario-a");
    let (primary_key, recipients) = recipient_pair(0x42);
    let recipient_epoch_ids = vec![
        "42424242424242424242424242424242".to_string(),
        "43434343434343434343434343434343".to_string(),
    ];

    let result = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "./payload.bin".into(),
            caller_object_id: "caller-encrypted-no-parity".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Encrypted {
                recipients: recipients.clone(),
            },
        },
    )
    .expect("write encrypted no-parity object");

    assert_eq!(tape_sink.filemarks, vec![1, 1]);
    assert_eq!(
        result.object.copies[0].representation,
        OBJECT_INSTANCE_REPRESENTATION_ENCRYPTED
    );
    assert_eq!(
        result.object.copies[0].recipient_epoch_ids,
        Some(recipient_epoch_ids.clone())
    );
    let metadata_frame_len = result.object.copies[0]
        .metadata_frame_len
        .expect("metadata frame length");
    let committed = index
        .get_native_object(result.object.object_id_text().as_str())
        .expect("query encrypted object")
        .expect("encrypted object exists");
    assert_eq!(committed.metadata_hash, None);
    assert_eq!(committed.instances.len(), 1);
    assert_eq!(
        committed.instances[0].representation,
        OBJECT_INSTANCE_REPRESENTATION_ENCRYPTED
    );
    assert_eq!(
        committed.instances[0].recipient_epoch_ids.as_deref(),
        Some(recipient_epoch_ids.as_slice())
    );
    assert_eq!(
        committed.instances[0].metadata_frame_len,
        Some(metadata_frame_len)
    );

    let blocks_after_commit = tape_sink.blocks.len();
    let filemarks_after_commit = tape_sink.filemarks.clone();
    let exact_replay = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-encrypted-no-parity".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Encrypted { recipients },
        },
    )
    .expect("exact encrypted recipient replay succeeds");
    assert!(exact_replay.is_replay());
    assert_eq!(exact_replay.object.copies.len(), 1);
    assert_eq!(
        exact_replay.object.copies[0].recipient_epoch_ids.as_deref(),
        Some(recipient_epoch_ids.as_slice())
    );

    let (_, changed_recipients) = recipient_pair(0x52);
    let changed_recipient_error = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-encrypted-no-parity".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Encrypted {
                recipients: changed_recipients,
            },
        },
    )
    .expect_err("encrypted replay must preserve ordered recipient epochs");
    assert!(matches!(
        changed_recipient_error,
        PoolWriteError::CallerObjectIdRepresentationConflict { .. }
    ));

    let plaintext_error = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "./payload.bin".into(),
            caller_object_id: "caller-encrypted-no-parity".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect_err("encrypted replay must not return a plaintext request as committed");
    assert!(matches!(
        plaintext_error,
        PoolWriteError::CallerObjectIdRepresentationConflict { .. }
    ));
    assert_eq!(tape_sink.blocks.len(), blocks_after_commit);
    assert_eq!(tape_sink.filemarks, filemarks_after_commit);

    let stored_block_count =
        usize::try_from(result.expect_write_report().object_close.data_block_count)
            .expect("stored block count fits usize");
    let mut source = VecBlockSource::new(tape_sink.blocks[1..1 + stored_block_count].to_vec());
    let opened = read_encrypted_rem_object(
        &mut source,
        API_SESSION_BLOCK_SIZE as usize,
        result.expect_write_report().object_close.data_block_count,
        &primary_key,
    )
    .expect("decrypt encrypted REM-OBJECT object");
    let restored = opened.object.entry("payload.bin").expect("payload entry");
    assert_eq!(restored.data, payload);
    assert_eq!(opened.envelope.header.format_version, 2);
    assert_eq!(
        opened.envelope.header.metadata_frame_len,
        metadata_frame_len
    );
}

#[test]
fn pool_write_rejects_pool_tape_block_size_mismatch_before_tape_io() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-block-mismatch-src");
    let source_path = source_dir.join("payload.bin");
    std::fs::write(&source_path, b"block mismatch must not reach tape")
        .expect("write source payload");
    let cfg = pool_config_with_block_size("scenario-a", API_SESSION_BLOCK_SIZE * 2);
    let mut tape_sink = VecBlockSink::new();

    let err = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-block-mismatch".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect_err("pool/tape block-size mismatch must reject");

    match err {
        PoolWriteError::Select(SelectTapeError::NoWritableTapes { pool_id, reasons }) => {
            assert_eq!(pool_id, "scenario-a");
            assert!(
                reasons.iter().any(|reason| matches!(
                    reason,
                    WritabilityError::BlockSizeMismatch {
                        tape_block_size,
                        pool_block_size,
                    } if *tape_block_size == u64::from(API_SESSION_BLOCK_SIZE)
                        && *pool_block_size == u64::from(API_SESSION_BLOCK_SIZE * 2)
                )),
                "{reasons:?}"
            );
        }
        other => panic!("unexpected pool write error: {other}"),
    }
    assert!(tape_sink.blocks.is_empty());
    assert!(tape_sink.filemarks.is_empty());

    let selected_path = source_dir.join("selected-payload.bin");
    std::fs::write(&selected_path, b"selected mismatch must not reach tape")
        .expect("write selected source payload");
    let selected = SelectedTape {
        standalone_endpoint: None,
        pool_id: "scenario-a".to_string(),
        tape_uuid: POOL_WRITE_TAPE_UUID,
        block_size: API_SESSION_BLOCK_SIZE,
        parity_config: ParityConfig::None,
    };
    let mut selected_sink = VecBlockSink::new();

    let err = write_to_selected_tape(
        &mut index,
        &mut selected_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(selected_path),
            archive_path: "selected-payload.bin".into(),
            caller_object_id: "caller-selected-block-mismatch".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
        selected,
    )
    .expect_err("selected pool/tape block-size mismatch must reject");

    assert!(
        matches!(
            err,
            PoolWriteError::InvalidInput(ref message)
                if message.contains("does not match pool configured block size")
        ),
        "{err}"
    );
    assert!(selected_sink.blocks.is_empty());
    assert!(selected_sink.filemarks.is_empty());
}

#[test]
fn pool_write_uses_selected_tape_block_size_as_rem_object_chunk_size() {
    const CUSTOM_BLOCK_SIZE: u32 = 8192;

    let (_plaintext_index_typed, mut plaintext_index) = typed_index();
    project_pool(&mut plaintext_index, "custom-plain");
    project_no_parity_tape_with_block_size(
        &mut plaintext_index,
        "custom-plain",
        POOL_WRITE_TAPE_UUID,
        CUSTOM_BLOCK_SIZE,
    );
    let source_dir = temp_dir("remanence-api-custom-block-plain-src");
    let plaintext_path = source_dir.join("plain.bin");
    let plaintext_payload = b"plaintext custom block size payload".to_vec();
    std::fs::write(&plaintext_path, &plaintext_payload).expect("write plaintext source");
    let mut plaintext_sink = VecBlockSink::new();
    let plaintext_cfg = pool_config_with_block_size("custom-plain", CUSTOM_BLOCK_SIZE);

    let plaintext = write_object_to_pool(
        &mut plaintext_index,
        &mut plaintext_sink,
        &plaintext_cfg,
        WriteObjectToPoolRequest {
            pool_id: "custom-plain".to_string(),
            source: crate::WriteObjectSource::Path(plaintext_path),
            archive_path: "plain.bin".into(),
            caller_object_id: "caller-custom-block-plain".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("write plaintext custom-block object");

    assert_eq!(
        plaintext.expect_write_report().layout.chunk_size,
        CUSTOM_BLOCK_SIZE as usize
    );
    assert_eq!(
        parse_bootstrap_block(&plaintext_sink.blocks[0])
            .expect("parse plaintext bootstrap")
            .block_size_bytes,
        CUSTOM_BLOCK_SIZE
    );
    assert_eq!(
        plaintext_index
            .get_tape(&POOL_WRITE_TAPE_UUID)
            .expect("query plaintext custom-block tape")
            .expect("plaintext custom-block tape exists")
            .block_size,
        Some(u64::from(CUSTOM_BLOCK_SIZE))
    );
    let plaintext_block_count = usize::try_from(
        plaintext
            .expect_write_report()
            .object_close
            .data_block_count,
    )
    .expect("plaintext object block count fits usize");
    let mut plaintext_source =
        VecBlockSource::new(plaintext_sink.blocks[1..1 + plaintext_block_count].to_vec());
    let plaintext_read = read_rem_tar_object(
        &mut plaintext_source,
        CUSTOM_BLOCK_SIZE as usize,
        plaintext
            .expect_write_report()
            .object_close
            .data_block_count,
    )
    .expect("read plaintext custom-block REM-OBJECT object");
    assert_eq!(
        plaintext_read
            .global_pax
            .get("REMANENCE.chunk_size")
            .map(String::as_str),
        Some("8192")
    );
    assert_eq!(
        plaintext_read.entry("plain.bin").expect("plain entry").data,
        plaintext_payload
    );

    let (_encrypted_index_typed, mut encrypted_index) = typed_index();
    project_pool(&mut encrypted_index, "custom-encrypted");
    project_no_parity_tape_with_block_size(
        &mut encrypted_index,
        "custom-encrypted",
        SECOND_POOL_WRITE_TAPE_UUID,
        CUSTOM_BLOCK_SIZE,
    );
    let source_dir = temp_dir("remanence-api-custom-block-encrypted-src");
    let encrypted_path = source_dir.join("secret.bin");
    let encrypted_payload = b"encrypted custom block size payload".to_vec();
    std::fs::write(&encrypted_path, &encrypted_payload).expect("write encrypted source");
    let mut encrypted_sink = VecBlockSink::new();
    let encrypted_cfg = pool_config_with_block_size("custom-encrypted", CUSTOM_BLOCK_SIZE);
    let (primary_key, recipients) = recipient_pair(0x62);

    let encrypted = write_object_to_pool(
        &mut encrypted_index,
        &mut encrypted_sink,
        &encrypted_cfg,
        WriteObjectToPoolRequest {
            pool_id: "custom-encrypted".to_string(),
            source: crate::WriteObjectSource::Path(encrypted_path),
            archive_path: "secret.bin".into(),
            caller_object_id: "caller-custom-block-encrypted".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Encrypted { recipients },
        },
    )
    .expect("write encrypted custom-block object");

    assert_eq!(
        encrypted.expect_write_report().layout.chunk_size,
        CUSTOM_BLOCK_SIZE as usize
    );
    assert_eq!(
        parse_bootstrap_block(&encrypted_sink.blocks[0])
            .expect("parse encrypted bootstrap")
            .block_size_bytes,
        CUSTOM_BLOCK_SIZE
    );
    assert_eq!(
        encrypted_index
            .get_tape(&SECOND_POOL_WRITE_TAPE_UUID)
            .expect("query encrypted custom-block tape")
            .expect("encrypted custom-block tape exists")
            .block_size,
        Some(u64::from(CUSTOM_BLOCK_SIZE))
    );
    let encrypted_block_count = usize::try_from(
        encrypted
            .expect_write_report()
            .object_close
            .data_block_count,
    )
    .expect("encrypted object block count fits usize");
    let mut encrypted_source =
        VecBlockSource::new(encrypted_sink.blocks[1..1 + encrypted_block_count].to_vec());
    let opened = read_encrypted_rem_object(
        &mut encrypted_source,
        CUSTOM_BLOCK_SIZE as usize,
        encrypted
            .expect_write_report()
            .object_close
            .data_block_count,
        &primary_key,
    )
    .expect("decrypt encrypted custom-block REM-OBJECT object");
    assert_eq!(opened.envelope.header.chunk_size, CUSTOM_BLOCK_SIZE);
    assert_eq!(
        opened
            .object
            .global_pax
            .get("REMANENCE.chunk_size")
            .map(String::as_str),
        Some("8192")
    );
    assert_eq!(
        opened
            .object
            .entry("secret.bin")
            .expect("secret entry")
            .data,
        encrypted_payload
    );
}

#[test]
fn encrypted_write_transfer_failure_leaves_no_durable_catalog_reference() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-encrypted-transfer-fail-src");
    let source_path = source_dir.join("payload.bin");
    let payload = b"encrypted transfer failure payload".to_vec();
    std::fs::write(&source_path, &payload).expect("write source payload");
    let cfg = pool_config("scenario-a");
    let selected = select_tape_in_pool(&index, &cfg, payload.len() as u64, &HashSet::new())
        .expect("select no-parity tape");
    let (_primary_key, recipients) = recipient_pair(0x42);
    let mut tape_sink = FailAfterBlocksSink::new(1);

    let err = write_to_selected_tape(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-encrypted-transfer-fail".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Encrypted { recipients },
        },
        selected,
    )
    .expect_err("injected transfer error must fail the write");

    assert!(
        matches!(
            err,
            PoolWriteError::TapeIo(remanence_library::TapeIoError { kind: remanence_library::TapeIoErrorKind::OperationFailed(ref message), .. })
                if message.contains("injected write_block failure")
        ),
        "{err}"
    );
    assert_eq!(
        tape_sink.inner.blocks.len(),
        1,
        "only the tape bootstrap should be written before the injected failure"
    );
    assert_eq!(
        tape_sink.inner.filemarks,
        vec![1],
        "failed transfer must not write an object-closing filemark"
    );
    assert_no_pool_write_catalog_reference(
        &index,
        "caller-encrypted-transfer-fail",
        POOL_WRITE_TAPE_UUID,
    );
}

#[test]
fn plaintext_write_transfer_failure_leaves_no_durable_catalog_reference() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-plaintext-transfer-fail-src");
    let source_path = source_dir.join("payload.bin");
    let payload = b"plaintext transfer failure payload".to_vec();
    std::fs::write(&source_path, &payload).expect("write source payload");
    let cfg = pool_config("scenario-a");
    let selected = select_tape_in_pool(&index, &cfg, payload.len() as u64, &HashSet::new())
        .expect("select no-parity tape");
    let mut tape_sink = FailAfterBlocksSink::new(1);

    let err = write_to_selected_tape(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-plaintext-transfer-fail".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
        selected,
    )
    .expect_err("injected transfer error must fail the write");

    assert!(
        err.to_string().contains("injected write_block failure"),
        "{err}"
    );
    assert_eq!(
        tape_sink.inner.blocks.len(),
        1,
        "only the tape bootstrap should be written before the injected failure"
    );
    assert_eq!(
        tape_sink.inner.filemarks,
        vec![1],
        "failed transfer must not write an object-closing filemark"
    );
    assert_no_pool_write_catalog_reference(
        &index,
        "caller-plaintext-transfer-fail",
        POOL_WRITE_TAPE_UUID,
    );
}

/// §10.6 integration: the recycle-concern repro with **no** catalog
/// reset anywhere. Init → write+commit → retire → re-init the same
/// barcode under a fresh identity → write+commit; the first identity's
/// instances read back `missing` while the second's read back `committed`.
#[test]
fn retire_then_reinit_same_barcode_round_trips_without_catalog_reset() {
    // Exercise barcode reuse through two mounted writes and typed retirement,
    // retaining one catalog and both native histories throughout the lifecycle.
    use crate::engine::drive_adapter::{tests::Transport, MountedDrive};
    use crate::pool_write::{select_tape_in_pool, SelectTapeError};
    use remanence_library::StaticAllowlist;
    use remanence_state::{
        GenerationSource, LabelProvenance, LtoGen, MediaObservation, StateHandle, StatePaths,
    };
    const FIRST_UUID: [u8; 16] = [0xA1; 16];
    const SECOND_UUID: [u8; 16] = [0xB2; 16];
    const VOLTAG: &str = "RMN161L9";
    const BAY: u16 = 0x100;
    const SERIAL: &str = "STEP1-MOUNTED";
    // The injected model transport never opens this virtual device path.
    const DEVICE: &str = "/virtual/step1-drive";

    let root = tempfile::tempdir().expect("empty lifecycle root");
    let mut config = TypedRoot::config_for(root.path());
    let cfg = pool_config_with_block_size("scenario-a", API_SESSION_BLOCK_SIZE);
    config.tape_pools.push(cfg.clone());
    config
        .tape_pool_rules
        .push(remanence_state::TapePoolRuleConfig {
            prefix: "RMN".into(),
            pool_id: "scenario-a".into(),
        });
    let mut paths = StatePaths::from_config(root.path().join("config"), &config);
    paths.calibration_dir = root.path().join("calibration");
    let mut state = StateHandle::open_with_config(paths.clone(), config.clone())
        .expect("admit empty authority layout before runtime/catalog");
    assert!(paths.state_dir.join("authority-format").is_file());
    let library_uuid = state.library_runtime().manifest().library_uuid();
    state
        .provision_tape_with_media(
            ProvisionTapeInput {
                tape_uuid: FIRST_UUID,
                voltag: VOLTAG.into(),
                block_size: API_SESSION_BLOCK_SIZE,
                parity: ParityConfig::None,
                force: false,
            },
            LabelProvenance::Operator,
            Some(MediaObservation {
                generation: LtoGen::Lto9,
                source: GenerationSource::Operator,
            }),
        )
        .expect("provision first identity with recorded media");
    let first_tape = state
        .catalog()
        .get_tape(&FIRST_UUID)
        .expect("first assignment query")
        .expect("first provisioned tape");
    assert_eq!(first_tape.pool_id.as_deref(), Some("scenario-a"));
    assert_eq!(first_tape.assignment_generation, 1);
    let initial_selection = select_tape_in_pool(
        state.catalog(),
        &cfg,
        u64::from(API_SESSION_BLOCK_SIZE),
        &HashSet::new(),
    )
    .expect("select before initialization");
    assert_eq!(initial_selection.tape_uuid, FIRST_UUID);

    let bootstrap = build_tape_bootstrap(
        FIRST_UUID,
        API_SESSION_BLOCK_SIZE,
        ParityConfig::None,
        "2026-10-15T00:00:00Z",
        "mounted-test",
    );
    let mut block = vec![0; API_SESSION_BLOCK_SIZE as usize];
    write_bootstrap_block(&bootstrap, &mut block).expect("encode first model bootstrap");
    assert_eq!(
        parse_bootstrap_block(&block)
            .expect("parse first model bootstrap")
            .tape_uuid,
        FIRST_UUID
    );
    let mut medium = VirtualTape::empty(3 * 1024 * 1024 * 1024, API_SESSION_BLOCK_SIZE);
    medium.records = vec![VirtualRecord::Block(block), VirtualRecord::Filemark];
    medium.written_bytes = u64::from(API_SESSION_BLOCK_SIZE);
    let mut world = VirtualWorld::single_drive("NOT-A-LIBRARY-ENDPOINT", BAY, SERIAL, 0x400, 0);
    world.put_tape_in_drive(BAY, VOLTAG, None, medium);
    let world = Arc::new(Mutex::new(world));
    p125_publish_initialized(&state, &paths, FIRST_UUID);

    let first_path = root.path().join("first.bin");
    let second_path = root.path().join("second.bin");
    std::fs::write(&first_path, b"first lifecycle payload").expect("write first payload");
    std::fs::write(&second_path, b"second lifecycle payload").expect("write second payload");
    let first_selection = select_tape_in_pool(
        state.catalog(),
        &cfg,
        std::fs::metadata(&first_path)
            .expect("first payload size")
            .len(),
        &HashSet::new(),
    )
    .expect("select first tape for actual payload");
    assert_eq!(first_selection.tape_uuid, FIRST_UUID);
    assert_eq!(p125_native_object_count(&paths, FIRST_UUID), 0);
    let transport = Transport {
        inner: ModelTransport::new(world.clone(), DeviceRole::Drive { bay: BAY }),
        commands: Default::default(),
        fault: Default::default(),
        evidence: None,
        last_opcode: None,
        bootstrap_step: 0,
        empty_prefix_recovery: None,
    };
    let mut owner = MountedDrive::with_transport(
        state,
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(transport),
        root.path(),
        None,
    )
    .expect("mount first identity from model BOT");
    assert_eq!(owner.tape_uuid(), first_selection.tape_uuid);
    let first = owner
        .write_checkpointed(WriteObjectToPoolRequest {
            pool_id: "scenario-a".into(),
            source: WriteObjectSource::Path(first_path),
            archive_path: "first.bin".into(),
            caller_object_id: "caller-retire-first".into(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        })
        .expect("first write succeeds");
    assert_eq!(first.object.copies.len(), 1);
    assert_eq!(first.object.copies[0].tape_uuid, FIRST_UUID);
    assert_eq!(first.object.copies[0].tape_uuid, first_selection.tape_uuid);
    let first_committed = owner
        .catalog_index()
        .get_native_object(&first.object.object_id_text())
        .expect("query first object before finish")
        .expect("first committed object before finish");
    assert_eq!(first_committed.instances.len(), 1);
    assert_eq!(
        first_committed.instances[0].tape_uuid,
        first_selection.tape_uuid
    );
    assert_eq!(first_committed.instances[0].status, "committed");
    owner.finish().expect("finish first mounted write");
    drop(owner);
    assert_eq!(p125_native_object_count(&paths, FIRST_UUID), 1);

    // Bind once for the paired whole-catalog retirement measurement. Neither a
    // repair-capable reopen nor SECOND provisioning may intervene in this pair.
    let mut state = StateHandle::open_with_config(paths.clone(), config.clone())
        .expect("reopen after first finish");
    let before_retire = state
        .catalog()
        .list_native_objects()
        .expect("whole catalog before retire");
    let missing_before = before_retire
        .iter()
        .flat_map(|object| &object.instances)
        .filter(|instance| instance.status == "missing")
        .count();
    assert_eq!(missing_before, 0);
    let first_before_retire = state
        .catalog()
        .get_native_object(&first.object.object_id_text())
        .expect("query first immediately before retire")
        .expect("first exists before retire");
    assert_eq!(first_before_retire.instances.len(), 1);
    assert_eq!(first_before_retire.instances[0].status, "committed");
    let outcome = state
        .retire_tape(RetireTapeInput {
            tape_uuid: FIRST_UUID,
            reason: "recycled".to_string(),
        })
        .expect("retire first identity");
    assert!(outcome.newly_retired);
    assert_eq!(outcome.released_voltag.as_deref(), Some(VOLTAG));
    assert_eq!(outcome.instances_marked_missing, 1);
    let after_retire = state
        .catalog()
        .list_native_objects()
        .expect("whole catalog after retire");
    let missing_after = after_retire
        .iter()
        .flat_map(|object| &object.instances)
        .filter(|instance| instance.status == "missing")
        .count();
    assert_eq!(missing_after, 1);
    let first_after_retire = state
        .catalog()
        .get_native_object(&first.object.object_id_text())
        .expect("query first immediately after retire")
        .expect("first retained after retire");
    assert_eq!(first_after_retire.instances.len(), 1);
    assert_eq!(first_after_retire.instances[0].status, "missing");
    let retired_tape = state
        .catalog()
        .get_tape(&FIRST_UUID)
        .expect("query retired tape")
        .expect("retained first tape");
    assert_eq!(retired_tape.state, "retired");
    assert!(state
        .catalog()
        .get_tape_by_voltag(VOLTAG)
        .expect("released label lookup")
        .is_none());
    let empty_selection = select_tape_in_pool(
        state.catalog(),
        &cfg,
        std::fs::metadata(&second_path)
            .expect("second payload size")
            .len(),
        &HashSet::new(),
    );
    assert!(
        matches!(empty_selection, Err(SelectTapeError::EmptyPool { ref pool_id }) if pool_id == "scenario-a")
    );
    let native_path = paths.journal_dir.join("tapes").join(format!(
        "{}.remtape",
        uuid::Uuid::from_bytes(FIRST_UUID).simple()
    ));
    let first_native_bytes =
        std::fs::read(&native_path).expect("FIRST native bytes after retirement");

    // Omit filemarks from the BOT probe, retaining the actual completed model
    // write's Bootstrap and data blocks, rather than a synthesized source.
    let blocks = world.lock().unwrap().tapes[VOLTAG]
        .records
        .iter()
        .filter_map(|record| match record {
            VirtualRecord::Block(bytes) => Some(bytes.clone()),
            VirtualRecord::Filemark | VirtualRecord::ZeroBlock(_) => None,
        })
        .collect();
    let mut bot_source = VecBlockSource::new(blocks);
    let projection = classify_bot_from_source(&mut bot_source);
    assert!(matches!(
        projection.classification,
        BotClassification::OursBootstrap {
            uuid: FIRST_UUID,
            ..
        }
    ));
    assert!(
        projection.physical_data_past_bootstrap,
        "fixture must reproduce the concern doc's data-past-bootstrap state"
    );
    let catalog_inputs = project_tape_init_catalog_inputs(
        state.catalog(),
        VOLTAG,
        &projection.classification,
        "scenario-a",
    )
    .expect("project init inputs");
    assert_eq!(catalog_inputs.barcode_state, LabelLifecycleState::Available);
    assert_eq!(
        catalog_inputs
            .catalog_row
            .as_ref()
            .map(|row| row.disposition),
        Some(CatalogRowDisposition::Retired)
    );
    assert_eq!(catalog_inputs.committed_copies, CommittedCopyState::None);
    let decision = decide_tape_init(
        &projection.classification,
        catalog_inputs.catalog_row.as_ref(),
        &catalog_inputs.barcode_state,
        "scenario-a",
        projection.physical_data_past_bootstrap,
        &catalog_inputs.committed_copies,
    );
    assert_eq!(
        decision,
        InitDecision::RefuseClobber {
            reason: TapeInitError::CatalogIndicatesWritten
        },
        "retirement alone must not authorize overwrite"
    );

    let mut reinit_sink = VecBlockSink::new();
    let identity = remanence_parity::WriterIdentity::fixed(
        "remanence-test".into(),
        std::time::SystemTime::UNIX_EPOCH.into(),
    );
    let refused = maybe_write_tape_init_bootstrap(
        &mut reinit_sink,
        &decision,
        TapeInitWriteOptions::default(),
        SECOND_UUID,
        API_SESSION_BLOCK_SIZE,
        ParityConfig::None,
        &identity,
    )
    .expect("unconfirmed init refuses");
    assert_eq!(refused, TapeInitWriteAction::Refused);
    assert!(reinit_sink.blocks.is_empty());
    let action = maybe_write_tape_init_bootstrap(
        &mut reinit_sink,
        &decision,
        TapeInitWriteOptions {
            clobber_data_confirmed: true,
            ..Default::default()
        },
        SECOND_UUID,
        API_SESSION_BLOCK_SIZE,
        ParityConfig::None,
        &identity,
    )
    .expect("write fresh bootstrap");
    assert_eq!(action, TapeInitWriteAction::WroteBootstrap);
    let parsed = parse_bootstrap_block(
        reinit_sink
            .blocks
            .first()
            .expect("successful gate bootstrap"),
    )
    .expect("parse successful clobber gate bytes");
    assert_eq!(parsed.tape_uuid, SECOND_UUID);

    let mut second_medium = VirtualTape::empty(3 * 1024 * 1024 * 1024, API_SESSION_BLOCK_SIZE);
    second_medium.written_bytes = reinit_sink
        .blocks
        .iter()
        .map(|block| block.len() as u64)
        .sum();
    second_medium.records = reinit_sink
        .blocks
        .into_iter()
        .map(VirtualRecord::Block)
        .chain(std::iter::once(VirtualRecord::Filemark))
        .collect();
    let mut second_world =
        VirtualWorld::single_drive("NOT-A-LIBRARY-ENDPOINT", BAY, SERIAL, 0x400, 0);
    second_world.put_tape_in_drive(BAY, VOLTAG, None, second_medium);
    let second_world = Arc::new(Mutex::new(second_world));
    state
        .provision_replacing_media(
            ProvisionTapeInput {
                tape_uuid: SECOND_UUID,
                voltag: VOLTAG.to_string(),
                block_size: API_SESSION_BLOCK_SIZE,
                parity: ParityConfig::None,
                force: false,
            },
            LabelProvenance::Operator,
            Some(MediaObservation {
                generation: LtoGen::Lto9,
                source: GenerationSource::Operator,
            }),
            Some(FIRST_UUID),
            None,
        )
        .expect("provision fresh identity for the released barcode");
    p125_publish_initialized(&state, &paths, SECOND_UUID);
    let second_tape = state
        .catalog()
        .get_tape(&SECOND_UUID)
        .expect("query fresh assignment")
        .expect("fresh identity assigned by rule");
    assert_eq!(second_tape.assignment_generation, 1);
    assert_eq!(second_tape.pool_id.as_deref(), Some("scenario-a"));
    let second_selection = select_tape_in_pool(
        state.catalog(),
        &cfg,
        std::fs::metadata(&second_path)
            .expect("second actual payload size")
            .len(),
        &HashSet::new(),
    )
    .expect("select second tape for actual payload");
    assert_eq!(second_selection.tape_uuid, SECOND_UUID);
    assert_eq!(p125_native_object_count(&paths, SECOND_UUID), 0);
    let transport = Transport {
        inner: ModelTransport::new(second_world.clone(), DeviceRole::Drive { bay: BAY }),
        commands: Default::default(),
        fault: Default::default(),
        evidence: None,
        last_opcode: None,
        bootstrap_step: 0,
        empty_prefix_recovery: None,
    };
    let mut owner = MountedDrive::with_transport(
        state,
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(transport),
        root.path(),
        None,
    )
    .expect("discover replacement from successful gate bootstrap");
    assert_eq!(owner.tape_uuid(), second_selection.tape_uuid);
    let second = owner
        .write_checkpointed(WriteObjectToPoolRequest {
            pool_id: "scenario-a".into(),
            source: WriteObjectSource::Path(second_path),
            archive_path: "second.bin".into(),
            caller_object_id: "caller-retire-second".into(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        })
        .expect("second write succeeds without any catalog reset");
    assert_eq!(second.object.copies.len(), 1);
    assert_eq!(second.object.copies[0].tape_uuid, SECOND_UUID);
    assert_eq!(
        second.object.copies[0].tape_uuid,
        second_selection.tape_uuid
    );
    let second_committed = owner
        .catalog_index()
        .get_native_object(&second.object.object_id_text())
        .expect("query second object before finish")
        .expect("second committed object before finish");
    assert_eq!(second_committed.instances.len(), 1);
    assert_eq!(
        second_committed.instances[0].tape_uuid,
        second_selection.tape_uuid
    );
    assert_eq!(second_committed.instances[0].status, "committed");
    owner.finish().expect("finish second mounted write");
    drop(owner);
    assert_eq!(p125_native_object_count(&paths, SECOND_UUID), 1);

    let state = StateHandle::open_with_config(paths.clone(), config.clone())
        .expect("reopen after second finish");
    let first_record = state
        .catalog()
        .get_native_object(first.object.object_id_text().as_str())
        .expect("query first object")
        .expect("first object exists");
    assert_eq!(first_record.instances.len(), 1);
    assert_eq!(first_record.instances[0].status, "missing");
    let second_record = state
        .catalog()
        .get_native_object(second.object.object_id_text().as_str())
        .expect("query second object")
        .expect("second object exists");
    assert_eq!(second_record.instances.len(), 1);
    assert_eq!(second_record.instances[0].status, "committed");
    let degraded = state
        .catalog()
        .list_objects_with_no_committed_instances()
        .expect("degraded objects");
    assert_eq!(degraded, vec![first.object.object_id_text()]);
    let first_bytes_after =
        std::fs::read(&native_path).expect("FIRST native bytes after second write");
    assert_eq!(first_bytes_after, first_native_bytes);
    let mut native_uuids = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(paths.journal_dir.join("tapes")).expect("native directory") {
        let entry = entry.expect("native directory entry");
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("remtape") {
            continue;
        }
        assert!(entry.file_type().expect("native file type").is_file());
        let stem = path
            .file_stem()
            .and_then(|name| name.to_str())
            .expect("native UUID stem");
        let uuid = uuid::Uuid::parse_str(stem).expect("parse native UUID");
        assert!(path.with_extension("lock").is_file());
        native_uuids.insert(uuid);
    }
    assert_eq!(
        native_uuids,
        std::collections::BTreeSet::from([
            uuid::Uuid::from_bytes(FIRST_UUID),
            uuid::Uuid::from_bytes(SECOND_UUID),
        ])
    );
    let runtime = state.library_runtime();
    let first_runtime = runtime
        .tape_state(FIRST_UUID)
        .expect("FIRST runtime state retained");
    let second_runtime = runtime
        .tape_state(SECOND_UUID)
        .expect("SECOND runtime state live");
    assert!(first_runtime.retired);
    assert!(!second_runtime.retired);
    drop(runtime);
    drop(state);

    // This complete released-stream read keeps all received records/receipts;
    // the isolated runtime states attribute its sole Retire to FIRST.
    let received = t1_checked_received(&paths, library_uuid);
    let retire_count = received
        .iter()
        .filter(|(record, _)| record.tag() == remanence_state::library_log::Tag::Retire)
        .count();
    assert_eq!(retire_count, 1);
    let reprovisions = received
        .iter()
        .filter_map(|(record, _)| record.reprovision())
        .filter(|value| value.tape.uuid == SECOND_UUID)
        .collect::<Vec<_>>();
    assert_eq!(reprovisions.len(), 1);
    let reprovision = reprovisions[0];
    assert_eq!(reprovision.tape.uuid, SECOND_UUID);
    assert_eq!(
        reprovision.label.as_ref().map(|label| label.as_str()),
        Some(VOLTAG)
    );
    assert_eq!(
        reprovision.predecessor,
        Some(remanence_state::library_log::TapeRef {
            uuid: FIRST_UUID,
            incarnation: 1
        })
    );
    assert_eq!(reprovision.tape.incarnation, 1);
    assert_eq!(
        reprovision.pool.as_ref().map(|pool| pool.as_str()),
        Some("scenario-a")
    );
    assert!(matches!(
        reprovision.pool_source,
        Some(remanence_state::library_log::PoolSource::Rule(_))
    ));
}

#[test]
fn no_parity_pool_write_appends_second_object_to_same_tape() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-no-parity-reuse-src");
    let first_path = source_dir.join("first.bin");
    let second_path = source_dir.join("second.bin");
    let first_payload = b"first no parity payload".to_vec();
    let second_payload = b"second no parity payload".to_vec();
    std::fs::write(&first_path, &first_payload).expect("write first payload");
    std::fs::write(&second_path, &second_payload).expect("write second payload");
    let cfg = pool_config("scenario-a");
    let mut tape_sink = VecBlockSink::new();

    let first = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(first_path),
            archive_path: "first.bin".into(),
            caller_object_id: "caller-no-parity-first".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("first no-parity write succeeds");
    assert_eq!(first.object.copies[0].tape_uuid, POOL_WRITE_TAPE_UUID);
    assert_eq!(first.object.copies[0].tape_file_number, 1);
    let eod_after_first = tape_sink.eod_lba();
    tape_sink.set_next_lba_for_test(0);

    let second = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(second_path),
            archive_path: "second.bin".into(),
            caller_object_id: "caller-no-parity-second".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("second no-parity append succeeds");

    assert_eq!(second.object.copies[0].tape_uuid, POOL_WRITE_TAPE_UUID);
    assert_eq!(second.object.copies[0].tape_file_number, 2);
    assert_eq!(
        second.expect_write_report().object_close.tape_file_number,
        2,
        "append report must carry the real tape file number"
    );
    assert_eq!(
        tape_sink.filemarks,
        vec![1, 1, 1],
        "append must not write a second file-0 bootstrap"
    );
    assert_eq!(
        tape_sink.space_to_eod_calls, 1,
        "append from a BOT-positioned session must space to EOD before writing"
    );

    let tape_files = index
        .list_tape_files(&POOL_WRITE_TAPE_UUID)
        .expect("list committed tape files");
    assert_eq!(tape_files.len(), 3);
    assert_eq!(tape_files[0].tape_file_number, 0);
    assert_eq!(tape_files[0].kind, "bootstrap");
    assert_eq!(tape_files[1].tape_file_number, 1);
    assert_eq!(tape_files[1].kind, "object");
    assert_eq!(tape_files[2].tape_file_number, 2);
    assert_eq!(tape_files[2].kind, "object");

    let tape = index
        .get_tape(&POOL_WRITE_TAPE_UUID)
        .expect("query tape")
        .expect("tape row");
    assert_eq!(tape.last_committed_tape_file, Some(2));
    assert_eq!(
        tape.total_committed_ordinals,
        first.expect_write_report().object_close.data_block_count
            + second.expect_write_report().object_close.data_block_count
    );

    let first_blocks = usize::try_from(first.expect_write_report().object_close.data_block_count)
        .expect("first block count fits usize");
    let second_blocks = usize::try_from(second.expect_write_report().object_close.data_block_count)
        .expect("second block count fits usize");
    let second_start = 1 + first_blocks;
    assert_eq!(
        tape_sink.block_lbas[second_start], eod_after_first,
        "second object must be written at the captured EOD, not over BOT"
    );
    let mut second_source =
        VecBlockSource::new(tape_sink.blocks[second_start..second_start + second_blocks].to_vec());
    let read = read_rem_tar_object(
        &mut second_source,
        API_SESSION_BLOCK_SIZE as usize,
        second.expect_write_report().layout.projected_size_blocks,
    )
    .expect("read appended no-parity REM-OBJECT object");
    assert_eq!(
        read.entry("second.bin").expect("second entry").data,
        second_payload
    );
}

#[test]
fn pool_write_replays_same_pool_caller_object_id_without_tape_io() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-caller-replay-src");
    let source_path = source_dir.join("payload.bin");
    let payload = b"same caller id replay payload".to_vec();
    std::fs::write(&source_path, &payload).expect("write source payload");
    let cfg = pool_config("scenario-a");
    let mut tape_sink = VecBlockSink::new();

    let first = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "./payload.bin".into(),
            caller_object_id: "caller-replay".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("first write succeeds");
    assert!(!first.is_replay());
    let blocks_after_first = tape_sink.blocks.len();
    let filemarks_after_first = tape_sink.filemarks.clone();

    let replay = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "./payload.bin".into(),
            caller_object_id: "caller-replay".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("same caller/content replay succeeds");

    assert!(replay.is_replay());
    assert!(replay.write_report().is_none());
    assert_eq!(replay.object, first.object);
    assert_eq!(tape_sink.blocks.len(), blocks_after_first);
    assert_eq!(tape_sink.filemarks, filemarks_after_first);
    assert_eq!(
        index
            .list_native_objects()
            .expect("list native objects")
            .len(),
        1
    );
    assert_eq!(
        index
            .list_tape_files(&POOL_WRITE_TAPE_UUID)
            .expect("list tape files")
            .len(),
        2,
        "replay must not append another object tape file"
    );

    let selected = select_tape_in_pool(&index, &cfg, payload.len() as u64, &HashSet::new())
        .expect("select tape before drive-bound replay recheck");
    let mut drive_bound_sink = VecBlockSink::new();
    let drive_bound_replay = write_to_selected_tape(
        &mut index,
        &mut drive_bound_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "./payload.bin".into(),
            caller_object_id: "caller-replay".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
        selected.clone(),
    )
    .expect("drive-bound exact replay normalizes the accepted member path");
    assert!(drive_bound_replay.is_replay());

    let wrong_path = write_to_selected_tape(
        &mut index,
        &mut drive_bound_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "renamed.bin".into(),
            caller_object_id: "caller-replay".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
        selected.clone(),
    )
    .expect_err("drive-bound replay must reject a changed member path");
    assert!(matches!(
        wrong_path,
        PoolWriteError::CallerObjectIdArchivePathConflict { .. }
    ));

    let (_, recipients) = recipient_pair(0x62);
    let wrong_representation = write_to_selected_tape(
        &mut index,
        &mut drive_bound_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "./payload.bin".into(),
            caller_object_id: "caller-replay".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Encrypted { recipients },
        },
        selected,
    )
    .expect_err("drive-bound replay must reject a changed representation");
    assert!(matches!(
        wrong_representation,
        PoolWriteError::CallerObjectIdRepresentationConflict { .. }
    ));
    assert!(drive_bound_sink.blocks.is_empty());
    assert!(drive_bound_sink.filemarks.is_empty());
}

#[test]
fn canonical_uuid_collision_is_rejected_before_tape_motion() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-canonical-uuid-collision");
    let source_path = source_dir.join("payload.bin");
    std::fs::write(&source_path, b"already committed logical source")
        .expect("write source payload");
    let cfg = pool_config("scenario-a");
    let mut tape_sink = VecBlockSink::new();
    let first = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "payload.bin".into(),
            caller_object_id: "original-caller".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("seed existing object UUID");
    let blocks_before = tape_sink.blocks.len();
    let filemarks_before = tape_sink.filemarks.clone();

    let collision = WriteObjectToPoolRequest {
        pool_id: "scenario-a".to_string(),
        source: crate::WriteObjectSource::Path(source_path),
        archive_path: PathBuf::new(),
        caller_object_id: "different-caller".to_string(),
        expected_content_sha256: None,
        expected_object_id: Some(first.object.object_id),
        input_kind: crate::WriteObjectInputKind::CanonicalPlaintextRemObject,
        representation: PoolWriteRepresentation::Plaintext,
    };
    let error = crate::pool_write::maybe_replay_pool_write(&index, &cfg, &collision)
        .expect_err("global object UUID collision must fail before append");
    assert!(
        error.to_string().contains("already exists outside"),
        "{error}"
    );
    assert_eq!(tape_sink.blocks.len(), blocks_before);
    assert_eq!(tape_sink.filemarks, filemarks_before);
}

#[test]
fn committed_replay_rejects_input_kind_change_before_tape_motion() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-input-kind-replay");
    let source_path = source_dir.join("payload.bin");
    std::fs::write(&source_path, b"same bytes, different ingestion semantics")
        .expect("write source payload");
    let cfg = pool_config("scenario-a");
    let mut tape_sink = VecBlockSink::new();
    let first = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "payload.bin".into(),
            caller_object_id: "input-kind-replay".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("seed logical-file object");
    let blocks_before = tape_sink.blocks.len();
    let filemarks_before = tape_sink.filemarks.clone();

    let error = crate::pool_write::maybe_replay_pool_write(
        &index,
        &cfg,
        &WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: PathBuf::new(),
            caller_object_id: "input-kind-replay".to_string(),
            expected_content_sha256: None,
            expected_object_id: Some(first.object.object_id),
            input_kind: crate::WriteObjectInputKind::CanonicalPlaintextRemObject,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect_err("committed replay must preserve the original input kind");
    assert!(matches!(
        error,
        PoolWriteError::CallerObjectIdInputKindConflict { .. }
    ));
    assert_eq!(tape_sink.blocks.len(), blocks_before);
    assert_eq!(tape_sink.filemarks, filemarks_before);
}

#[test]
fn pool_write_conflicts_same_pool_caller_object_id_with_different_content() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-caller-conflict-src");
    let first_path = source_dir.join("first.bin");
    let second_path = source_dir.join("second.bin");
    let first_payload = b"first caller id payload".to_vec();
    let second_payload = b"second caller id payload".to_vec();
    std::fs::write(&first_path, &first_payload).expect("write first payload");
    std::fs::write(&second_path, &second_payload).expect("write second payload");
    let cfg = pool_config("scenario-a");
    let mut tape_sink = VecBlockSink::new();

    let first = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(first_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-conflict".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("first write succeeds");
    let blocks_after_first = tape_sink.blocks.len();
    let filemarks_after_first = tape_sink.filemarks.clone();

    let err = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(second_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-conflict".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect_err("same caller with different content must conflict");

    match err {
        PoolWriteError::CallerObjectIdConflict {
            pool_id,
            caller_object_id,
            existing_content_sha256,
            requested_content_sha256,
        } => {
            assert_eq!(pool_id, "scenario-a");
            assert_eq!(caller_object_id, "caller-conflict");
            assert_eq!(
                existing_content_sha256,
                bytes_to_hex(&sha256_bytes(&first_payload))
            );
            assert_eq!(
                requested_content_sha256,
                bytes_to_hex(&sha256_bytes(&second_payload))
            );
        }
        other => panic!("unexpected pool write error: {other}"),
    }
    assert_eq!(first.object.caller_object_id, "caller-conflict");
    assert_eq!(tape_sink.blocks.len(), blocks_after_first);
    assert_eq!(tape_sink.filemarks, filemarks_after_first);
    assert_eq!(
        index
            .list_native_objects()
            .expect("list native objects")
            .len(),
        1
    );
}

#[test]
fn streamed_caller_id_digest_conflict_rejects_before_any_tape_motion() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-streamed-caller-conflict");
    let committed_path = source_dir.join("committed.bin");
    let committed_payload = b"committed overlap identity".to_vec();
    std::fs::write(&committed_path, &committed_payload).expect("write committed payload");
    let cfg = pool_config("scenario-a");
    let mut tape_sink = VecBlockSink::new();
    write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(committed_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "streamed-conflict".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("seed committed object");
    let blocks_before_conflict = tape_sink.blocks.len();
    let conflicting_digest: [u8; 32] = sha256_bytes(b"different streamed bytes")
        .try_into()
        .expect("SHA-256 length");
    let ring_bytes = crate::append_ring::APPEND_RING_SLAB_BYTES as u64;
    let manager = crate::io_memory::IoMemoryReservation::new(ring_bytes).expect("manager");
    let (_producer, consumer, control) =
        crate::append_ring::create_append_ring(&manager, ring_bytes, 90, 25, ring_bytes)
            .expect("ring");
    let request = WriteObjectToPoolRequest {
        pool_id: "scenario-a".to_string(),
        source: crate::WriteObjectSource::Streamed(crate::StreamedWriteSource::new(
            consumer,
            ring_bytes,
            conflicting_digest,
            control,
        )),
        archive_path: "payload.bin".into(),
        caller_object_id: "streamed-conflict".to_string(),
        expected_content_sha256: Some(conflicting_digest),
        expected_object_id: None,
        input_kind: crate::WriteObjectInputKind::LogicalFile,
        representation: PoolWriteRepresentation::Plaintext,
    };
    let error = crate::pool_write::maybe_replay_pool_write(&index, &cfg, &request)
        .expect_err("different streamed digest must conflict");
    assert!(matches!(
        error,
        PoolWriteError::CallerObjectIdConflict { .. }
    ));
    assert_eq!(
        tape_sink.blocks.len(),
        blocks_before_conflict,
        "identity conflict must not issue another tape write"
    );
}

#[test]
fn pool_write_rejects_empty_caller_object_id_without_tape_io() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-empty-caller-src");
    let source_path = source_dir.join("payload.bin");
    std::fs::write(&source_path, b"empty caller may duplicate").expect("write payload");
    let cfg = pool_config("scenario-a");
    let mut tape_sink = VecBlockSink::new();

    let error = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path.clone()),
            archive_path: "payload.bin".into(),
            caller_object_id: String::new(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect_err("empty caller_object_id must be rejected");

    assert_eq!(
        error.to_string(),
        "invalid REM-OBJECT input: caller_object_id must not be empty"
    );
    assert!(tape_sink.blocks.is_empty());
    assert!(tape_sink.filemarks.is_empty());
    assert!(index
        .list_native_objects()
        .expect("list native objects")
        .is_empty());
}

#[test]
fn write_to_selected_tape_rejects_second_parity_object_before_tape_io() {
    const BLOCK_SIZE: u32 = 256 * 1024;
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_eligible_tape_with_block_size(
        &mut index,
        "scenario-a",
        POOL_WRITE_TAPE_UUID,
        BLOCK_SIZE,
    );
    let source_dir = temp_dir("remanence-api-parity-reuse-src");
    let first_path = source_dir.join("first.bin");
    let second_path = source_dir.join("second.bin");
    std::fs::write(&first_path, b"first parity payload").expect("write first payload");
    std::fs::write(&second_path, b"second parity payload").expect("write second payload");
    let cfg = pool_config_with_block_size("scenario-a", BLOCK_SIZE);
    let selected =
        select_tape_in_pool(&index, &cfg, 123, &HashSet::new()).expect("select parity tape");
    let mut first_sink = VecBlockSink::new();

    let first = write_to_selected_tape(
        &mut index,
        &mut first_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(first_path),
            archive_path: "first.bin".into(),
            caller_object_id: "caller-parity-first".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
        selected.clone(),
    )
    .expect("first parity write succeeds");
    let mut second_sink = VecBlockSink::new();

    let err = write_to_selected_tape(
        &mut index,
        &mut second_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(second_path),
            archive_path: "second.bin".into(),
            caller_object_id: "caller-parity-second".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
        selected,
    )
    .expect_err("second parity write must reject before opening at BOT");

    assert!(
        matches!(
            err,
            PoolWriteError::ParityAppendUnsupported {
                ref tape_uuid,
                total_committed_ordinals
            } if tape_uuid == &Uuid::from_bytes(POOL_WRITE_TAPE_UUID).to_string()
                && total_committed_ordinals
                    == first.expect_write_report().catalog.tape_file_bundle.total
        ),
        "{err}"
    );
    assert!(second_sink.blocks.is_empty());
    assert!(second_sink.filemarks.is_empty());
}

#[test]
fn write_rejects_expected_content_sha256_mismatch_before_writing() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "scenario-a");
    project_no_parity_tape(&mut index, "scenario-a", POOL_WRITE_TAPE_UUID);
    let source_dir = temp_dir("remanence-api-hash-mismatch-src");
    let source_path = source_dir.join("payload.bin");
    let payload = b"hash mismatch must stop before tape I/O".to_vec();
    std::fs::write(&source_path, &payload).expect("write source payload");
    let cfg = pool_config("scenario-a");
    let selected = select_tape_in_pool(&index, &cfg, payload.len() as u64, &HashSet::new())
        .expect("select tape");
    let mut tape_sink = VecBlockSink::new();
    let mut wrong_hash = [0u8; 32];
    wrong_hash[0] = 1;

    let err = write_to_selected_tape(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "scenario-a".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-hash-mismatch".to_string(),
            expected_content_sha256: Some(wrong_hash),
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
        selected,
    )
    .expect_err("hash mismatch must reject before tape write");

    assert!(
        matches!(err, PoolWriteError::ContentHashMismatch { .. }),
        "{err}"
    );
    assert!(tape_sink.blocks.is_empty());
    assert!(tape_sink.filemarks.is_empty());
}

#[test]
fn write_object_to_pool_seals_after_crossing_low_and_excludes_tape() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "seal.pool");
    project_no_parity_tape(&mut index, "seal.pool", POOL_WRITE_TAPE_UUID);
    project_no_parity_tape(&mut index, "seal.pool", SECOND_POOL_WRITE_TAPE_UUID);
    let cfg = pool_config_with_watermarks("seal.pool", 0.00000000001, 0.000000001, 0);
    let source_dir = temp_dir("remanence-api-seal-src");
    let source_path = source_dir.join("payload.bin");
    std::fs::write(&source_path, b"seal after actual position crosses low")
        .expect("write source payload");
    let mut tape_sink = VecBlockSink::new();

    let result = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "seal.pool".to_string(),
            source: crate::WriteObjectSource::Path(source_path),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-seal".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect("write and seal first tape");

    assert_eq!(result.object.copies[0].tape_uuid, POOL_WRITE_TAPE_UUID);
    let sealed = index
        .get_tape(&POOL_WRITE_TAPE_UUID)
        .expect("query sealed tape")
        .expect("sealed tape exists");
    assert_eq!(sealed.state, "sealed");

    let selected = select_tape_in_pool(&index, &cfg, 1, &HashSet::new())
        .expect("select unsealed tape after seal");
    assert_eq!(selected.tape_uuid, SECOND_POOL_WRITE_TAPE_UUID);
}

#[test]
fn verify_tape_identity_accepts_match_and_rejects_mismatch_or_absent_bootstrap() {
    let mut matching = VecBlockSource::new(vec![no_parity_bootstrap_block(POOL_WRITE_TAPE_UUID)]);
    verify_tape_identity(&mut matching, &POOL_WRITE_TAPE_UUID).expect("matching identity");

    let mut mismatched = VecBlockSource::new(vec![no_parity_bootstrap_block(POOL_WRITE_TAPE_UUID)]);
    let err = verify_tape_identity(&mut mismatched, &SECOND_POOL_WRITE_TAPE_UUID)
        .expect_err("mismatched identity");
    assert!(matches!(err, TapeIdentityError::Mismatch { .. }), "{err}");

    let mut absent = VecBlockSource::new(vec![vec![0u8; API_SESSION_BLOCK_SIZE as usize]]);
    let err =
        verify_tape_identity(&mut absent, &POOL_WRITE_TAPE_UUID).expect_err("absent bootstrap");
    assert!(
        matches!(err, TapeIdentityError::AbsentBootstrap(_)),
        "{err}"
    );
}

#[test]
fn write_object_to_pool_rejects_non_regular_source_as_invalid_argument() {
    let (_index_typed, mut index) = typed_index();
    project_pool(&mut index, "camera.copy-a");
    project_no_parity_tape(&mut index, "camera.copy-a", POOL_WRITE_TAPE_UUID);
    let mut tape_sink = VecBlockSink::new();
    let source_dir = temp_dir("remanence-api-pool-write-dir-src");
    let cfg = pool_config("camera.copy-a");

    let err = write_object_to_pool(
        &mut index,
        &mut tape_sink,
        &cfg,
        WriteObjectToPoolRequest {
            pool_id: "camera.copy-a".to_string(),
            source: crate::WriteObjectSource::Path(source_dir),
            archive_path: "payload.bin".into(),
            caller_object_id: "caller-non-regular".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            representation: PoolWriteRepresentation::Plaintext,
        },
    )
    .expect_err("directory source must be caller-fault input");

    assert!(
        matches!(&err, PoolWriteError::InvalidInput(message) if message.contains("not a regular file")),
        "{err}"
    );
    assert!(tape_sink.blocks.is_empty());
    assert!(tape_sink.filemarks.is_empty());
    assert_no_pool_write_catalog_reference(&index, "caller-non-regular", POOL_WRITE_TAPE_UUID);
}

#[tokio::test]
async fn daemon_health_and_version_are_wired() {
    let (_typed, state) = populated_state();
    let service = state.daemon_service();

    let health = pb::daemon_server::Daemon::health(&service, Request::new(()))
        .await
        .expect("health")
        .into_inner();
    assert_eq!(health.status, pb::health_response::Status::Healthy as i32);
    assert_eq!(
        health.components.get("sqlite_index").map(String::as_str),
        Some("ok")
    );
    assert_eq!(health.component_health.len(), 2);
    assert_eq!(
        health
            .components
            .get("library_authority")
            .map(String::as_str),
        Some("healthy")
    );
    assert_eq!(health.component_health[1].component, "library_authority");
    assert_eq!(
        health.component_health[1].status,
        pb::component_health::Status::Healthy as i32
    );
    assert!(health.component_health[1].other_status.is_empty());
    assert_eq!(health.component_health[0].component, "sqlite_index");
    assert_eq!(
        health.component_health[0].status,
        pb::component_health::Status::Healthy as i32
    );
    assert!(health.component_health[0].other_status.is_empty());
    assert_eq!(health.supported_endpoint_kinds, ["library", "standalone"]);
    assert_eq!(health.daemon_capabilities, ["read_only"]);
    assert!(health.observed_endpoints.is_empty());

    let version = pb::daemon_server::Daemon::version(&service, Request::new(()))
        .await
        .expect("version")
        .into_inner();
    assert_eq!(version.api_version, "v1-draft");
    assert!(!version.daemon_version.is_empty());
    assert!(!version.rust_target.is_empty());
    assert_eq!(
        version.supported_endpoint_kinds,
        health.supported_endpoint_kinds
    );
    assert_eq!(version.daemon_capabilities, health.daemon_capabilities);
    assert_eq!(version.observed_endpoints, health.observed_endpoints);
}

fn drive_target_test_state(
    loaded: bool,
    loaded_tape: Option<&str>,
    busy: bool,
) -> (
    TypedRoot,
    ApiState,
    tokio::sync::mpsc::Receiver<crate::write_owner::DriveCommand>,
) {
    let (typed, mut state) = populated_state();
    let serial = "LIB-DRIVE-TARGET";
    let mut library = test_library(serial);
    library.drive_bays[0].loaded = loaded;
    library.drive_bays[0].loaded_tape = loaded_tape.map(str::to_string);
    library.drive_bays[0].source_slot = loaded.then_some(0x03e9);
    state.default_library_serial = Some(Arc::new(serial.to_string()));
    state.library_snapshot = Some(Arc::new(RwLock::new(Arc::new(LibrarySnapshot {
        report: DiscoveryReport {
            unattached_drives: Vec::new(),
            complete: true,
            incomplete_evidence: Vec::new(),
            libraries: vec![library],
            warnings: Vec::new(),
        },
        captured_at: OffsetDateTime::UNIX_EPOCH,
    }))));
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let (drive_tx, drive_rx) = tokio::sync::mpsc::channel(1);
    state.drive_pool = Some(crate::write_owner::DrivePool::new_for_library(
        serial,
        changer_tx,
        HashMap::from([(1, drive_tx)]),
        Arc::new(HashMap::from([(1, AtomicBool::new(busy))])),
    ));
    (typed, state, drive_rx)
}

fn drive_target_request(required_pool_id: &str) -> pb::OpenReadSessionRequest {
    pb::OpenReadSessionRequest {
        target: Some(pb::open_read_session_request::Target::DriveTarget(
            pb::DriveTarget {
                library_uuid: crate::library::library_uuid("LIB-DRIVE-TARGET").to_vec(),
                drive_element_address: 1,
                required_pool_id: required_pool_id.to_string(),
            },
        )),
        idempotency_key: None,
        resume_target: None,
    }
}

#[tokio::test]
async fn drive_target_read_open_uses_loaded_drive_and_reports_it() {
    let (_typed, state, mut drive_rx) = drive_target_test_state(true, Some("ACM003L9"), false);
    let session_id = Uuid::new_v4();
    let actor = tokio::spawn(async move {
        match drive_rx.recv().await.expect("read-open command") {
            crate::write_owner::DriveCommand::OpenRead {
                tape_uuid,
                needs_drive_load,
                source_slot,
                reply,
                ..
            } => {
                assert_eq!(tape_uuid, TAPE_UUID);
                assert!(!needs_drive_load);
                assert_eq!(source_slot, None);
                reply
                    .send(Ok(pb::ReadSession {
                        session_id: session_id.as_bytes().to_vec(),
                        tape_uuid: Some(TAPE_UUID.to_vec()),
                        drive_element_address: Some(1),
                        state: pb::read_session::State::ReadSessionStateOpen as i32,
                        opened_at: Some(prost_types::Timestamp {
                            seconds: 0,
                            nanos: 0,
                        }),
                        position_proof: None,
                        daemon_epoch: 1,
                    }))
                    .expect("open reply receiver");
            }
            _ => panic!("drive-target open must use the common OpenRead actor command"),
        }
    });

    let opened = pb::read_session_service_server::ReadSessionService::open_read_session(
        &state.read_session_service(),
        Request::new(drive_target_request("camera.copy-a")),
    )
    .await
    .expect("open read session on loaded drive")
    .into_inner();

    assert_eq!(opened.tape_uuid.as_deref(), Some(TAPE_UUID.as_slice()));
    assert_eq!(opened.drive_element_address, Some(1));
    actor.await.expect("mock drive actor joins");
}

#[tokio::test]
async fn drive_target_read_open_uses_virtual_world_actor_and_proves_bot_identity() {
    const LIBRARY_SERIAL: &str = "LIB-DRIVE-TARGET";
    const DRIVE_SERIAL: &str = "DRV-DRIVE-TARGET";
    const BAY: u16 = 1;
    const SLOT: u16 = 0x03e9;

    let typed = TypedRoot::open_with_tape_inputs([(
        ProvisionTapeInput {
            tape_uuid: TAPE_UUID,
            voltag: "RMN003L9".into(),
            block_size: API_SESSION_BLOCK_SIZE,
            parity: ParityConfig::None,
            force: false,
        },
        remanence_state::LabelProvenance::Changer,
        remanence_state::MediaObservation::label_hint("RMN003L9"),
    )]);
    let mut index = typed.catalog().write_handle();
    project_pool(&mut index, "camera.copy-a");
    index
        .project_tape_pool_membership(TAPE_UUID, "camera.copy-a")
        .expect("project read pool membership");

    let barcode = format!("RMN{:03}L9", TAPE_UUID[0]);
    let bootstrap = no_parity_bootstrap_block(TAPE_UUID);
    let mut tape = VirtualTape::empty(64 * 1024 * 1024, API_SESSION_BLOCK_SIZE);
    tape.written_bytes = bootstrap.len() as u64;
    tape.records.push(VirtualRecord::Block(bootstrap));
    let mut virtual_world = VirtualWorld::single_drive(LIBRARY_SERIAL, BAY, DRIVE_SERIAL, SLOT, 1);
    virtual_world.put_tape_in_drive(BAY, barcode, None, tape);
    let world = Arc::new(Mutex::new(virtual_world));

    let discovered_library = world.lock().expect("virtual world lock").library_snapshot();
    let report = DiscoveryReport {
        unattached_drives: Vec::new(),
        complete: true,
        incomplete_evidence: Vec::new(),
        libraries: vec![discovered_library.clone()],
        warnings: Vec::new(),
    };
    observe_drive_catalog_from_libraries(
        &mut index,
        report.libraries.iter(),
        &HashSet::from([LIBRARY_SERIAL.to_string()]),
    )
    .expect("observe real read drive");
    let policy = remanence_library::StaticAllowlist::new([LIBRARY_SERIAL]);
    let actor_world = Arc::clone(&world);
    let mut library = discovered_library
        .open_with(&policy, move |path| {
            let role = actor_world
                .lock()
                .expect("virtual world lock")
                .role_for_path(path)
                .expect("known virtual device path");
            Ok::<_, remanence_library::IoErrorKind>(Box::new(ModelTransport::new(
                Arc::clone(&actor_world),
                role,
            ))
                as Box<dyn remanence_library::SgTransport>)
        })
        .expect("open virtual library");
    let drive = library
        .open_drive(BAY, &policy)
        .expect("open virtual drive");
    let library_snapshot = Arc::new(RwLock::new(Arc::new(LibrarySnapshot {
        report: report.clone(),
        captured_at: OffsetDateTime::UNIX_EPOCH,
    })));
    let reservations = Arc::new(HashMap::from([(
        crate::drive_pool::DriveKey::new(LIBRARY_SERIAL, BAY),
        AtomicBool::new(false),
    )]));

    drop(index);
    let (mut typed, mut state) = typed_state(typed);
    let owner_config = crate::write_owner::WriteOwnerConfig {
        authority: crate::write_owner::TerminalAuthority::Typed(
            state
                .catalog
                .library_runtime()
                .expect("typed read authority"),
        ),
        catalog: state.catalog.clone(),
        index_path: state.index_path.as_ref().clone(),
        report,
        policy,
        reservations: Arc::clone(&reservations),
        placement: crate::write_owner::ActorPlacement::Library(
            crate::write_owner::LibraryActorContext {
                opener: crate::write_owner::LibraryActorContext::shared_opener(|l, p| l.open(p)),
                serial: LIBRARY_SERIAL.to_string(),
                snapshot: Arc::clone(&library_snapshot),
            },
        ),
        snapshot_miss_alarm: 1,
        managed_library_serials: Arc::new(HashSet::from([LIBRARY_SERIAL.to_string()])),
        cleaning: remanence_state::CleaningConfig::default(),
        tape_io: remanence_state::TapeIoConfig::default(),
        tape_pools: Vec::new(),
        verification_route: remanence_parity::VerificationRoute::Walk,
        io_memory: crate::io_memory::IoMemoryReservation::new(
            remanence_state::DEFAULT_IO_MEMORY_CEILING_BYTES,
        )
        .expect("test I/O memory manager"),
        write_admissions: crate::write_owner::WriteAdmissionCoordinator::default(),
        checkpoint_journal_dir: state.checkpoint_journal_dir.as_ref().clone(),
        checkpoint_max_bytes: remanence_state::DEFAULT_CHECKPOINT_MAX_BYTES,
        checkpoint_max_objects: remanence_state::DEFAULT_CHECKPOINT_MAX_OBJECTS,
        checkpoint_max_age_seconds: remanence_state::DEFAULT_CHECKPOINT_MAX_AGE_SECONDS,
        session_idle_seconds: 1800,
        lifecycle: None,
        changer_ready_wait: remanence_library::ChangerReadyWait::default(),
        calibration_store: state.calibration_store().clone(),
    };
    let drive_tx = crate::write_owner::spawn_drive_actor(BAY, drive, owner_config.clone());
    let changer_tx = crate::write_owner::spawn_changer_actor(library.into_changer(), owner_config);
    state.drive_pool = Some(crate::write_owner::DrivePool::new_with_lifecycle(
        HashMap::from([(LIBRARY_SERIAL.to_string(), changer_tx)]),
        HashMap::from([(
            crate::drive_pool::DriveKey::new(LIBRARY_SERIAL, BAY),
            drive_tx,
        )]),
        reservations,
        crate::drive_pool::DrivePoolLifecycle::default(),
    ));
    state.default_library_serial = Some(Arc::new(LIBRARY_SERIAL.to_string()));
    state.library_snapshot = Some(library_snapshot);

    let opened = pb::read_session_service_server::ReadSessionService::open_read_session(
        &state.read_session_service(),
        Request::new(drive_target_request("camera.copy-a")),
    )
    .await
    .expect("open read session through real drive actor")
    .into_inner();

    assert_eq!(opened.tape_uuid.as_deref(), Some(TAPE_UUID.as_slice()));
    assert_eq!(opened.drive_element_address, Some(u32::from(BAY)));
    let drive_opcodes = world
        .lock()
        .expect("virtual world lock")
        .command_log
        .iter()
        .filter_map(|command| {
            matches!(command.role, DeviceRole::Drive { bay: BAY }).then_some(command.opcode)
        })
        .collect::<Vec<_>>();
    assert!(
        drive_opcodes.contains(&0x00),
        "actor must prove media readiness with TEST UNIT READY: {drive_opcodes:?}"
    );
    assert!(
        drive_opcodes.contains(&0x01) && drive_opcodes.contains(&0x08),
        "actor must rewind and read the BOT bootstrap identity: {drive_opcodes:?}"
    );

    let closed = pb::read_session_service_server::ReadSessionService::close_read_session(
        &state.read_session_service(),
        Request::new(pb::CloseReadSessionRequest {
            session_id: opened.session_id,
            idempotency_key: None,
        }),
    )
    .await
    .expect("close real-actor read session")
    .into_inner();
    assert_eq!(
        closed.state,
        pb::read_session::State::ReadSessionStateClosed as i32
    );
    // Actor senders have no join handle; wait for their runtime clones to retire.
    drop(state);
    let _ = typed.records(|_| None::<()>).await;
}

#[test]
fn drive_target_read_errors_are_precise_and_pool_guard_is_enforced() {
    let (_empty_typed, empty, _rx) = drive_target_test_state(false, None, false);
    let error = select_read_target(&empty, drive_target_request("").target)
        .expect_err("empty drive must fail");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(), "drive bay 0x0001 is empty");

    let (_busy_typed, busy, _rx) = drive_target_test_state(true, Some("ACM003L9"), true);
    let error = select_read_target(&busy, drive_target_request("").target)
        .expect_err("busy drive must fail");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(), "drive bay 0x0001 is busy");

    let (_unproven_typed, unproven, _rx) = drive_target_test_state(true, None, false);
    let error = select_read_target(&unproven, drive_target_request("").target)
        .expect_err("unproven identity must fail");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("identity cannot be proven"));

    let (_wrong_pool_typed, wrong_pool, _rx) =
        drive_target_test_state(true, Some("ACM003L9"), false);
    let error = select_read_target(&wrong_pool, drive_target_request("camera.copy-b").target)
        .expect_err("pool guard mismatch must fail");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(), "tape is not assigned to the required pool");

    let (_foreign_typed, mut foreign, _rx) = drive_target_test_state(true, Some("ACM003L9"), false);
    let mut second_library = test_library("LIB-D2");
    second_library.drive_bays[0].loaded = true;
    second_library.drive_bays[0].loaded_tape = Some("ACM003L9".to_string());
    let current = foreign
        .current_library_snapshot()
        .expect("library snapshot");
    foreign.library_snapshot = Some(Arc::new(RwLock::new(Arc::new(LibrarySnapshot {
        report: DiscoveryReport {
            unattached_drives: Vec::new(),
            complete: true,
            incomplete_evidence: Vec::new(),
            libraries: vec![current.report.libraries[0].clone(), second_library],
            warnings: Vec::new(),
        },
        captured_at: current.captured_at,
    }))));
    let mut request = drive_target_request("");
    let Some(pb::open_read_session_request::Target::DriveTarget(target)) = request.target.as_mut()
    else {
        panic!("drive target request")
    };
    target.library_uuid = crate::library::library_uuid("LIB-D2").to_vec();
    let error = select_read_target(&foreign, request.target)
        .expect_err("a foreign discovered library must not alias the operated drive pool");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        "library LIB-D2 is discovered but is not operated by this daemon"
    );
}

/// Construct searchable library-envelope values without a renderer or a log reader.
fn audit_test_head(
    sequence: u64,
    timestamp_utc: &str,
    session_id: Option<Uuid>,
    operation_id: Option<Uuid>,
    event_kind: &str,
) -> remanence_state::library_runtime::HistoryHead {
    remanence_state::library_runtime::HistoryHead {
        sequence,
        timestamp_unix_ns: OffsetDateTime::parse(
            timestamp_utc,
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
        .unix_timestamp_nanos()
        .try_into()
        .unwrap(),
        software_build: "test-build".into(),
        actor: AuditActor::System,
        source_layer: SourceLayer::Layer5,
        operation_id: operation_id.map(|id| *id.as_bytes()),
        session_id: session_id.map(|id| *id.as_bytes()),
        event_kind: event_kind.into(),
        subject_kind: "session".into(),
        subject_id: session_id.map(|id| id.to_string()),
    }
}

#[test]
fn audit_query_window_and_filters_select_exact_entries() {
    let session_id = Uuid::new_v4();
    let operation_id = Uuid::new_v4();
    let query = AuditQuery::try_from(pb::QueryAuditRequest {
        since: timestamp_from_rfc3339("2026-07-18T10:00:00Z"),
        until: timestamp_from_rfc3339("2026-07-18T11:00:00Z"),
        filter: HashMap::from([
            ("session_id".to_string(), session_id.to_string()),
            ("operation_id".to_string(), operation_id.to_string()),
            (
                "event_kind".to_string(),
                "OperationRecorded.Failed".to_string(),
            ),
        ]),
    })
    .expect("valid audit query");
    let heads = [
        audit_test_head(
            1,
            "2026-07-18T09:59:59Z",
            Some(session_id),
            Some(operation_id),
            "OperationRecorded.Failed",
        ),
        audit_test_head(
            2,
            "2026-07-18T10:00:00Z",
            Some(session_id),
            Some(operation_id),
            "OperationRecorded.Failed",
        ),
        audit_test_head(
            3,
            "2026-07-18T11:00:00Z",
            Some(session_id),
            Some(operation_id),
            "OperationRecorded.Failed",
        ),
        audit_test_head(
            4,
            "2026-07-18T10:45:00Z",
            Some(Uuid::new_v4()),
            Some(operation_id),
            "OperationRecorded.Failed",
        ),
    ];
    let matched = heads
        .iter()
        .filter(|head| audit_head_matches(head, &query))
        .map(|head| head.sequence)
        .collect::<Vec<_>>();
    assert_eq!(matched, vec![2]);

    for alias in ["event", "event_kind", "kind"] {
        let family = AuditQuery::try_from(pb::QueryAuditRequest {
            filter: HashMap::from([(alias.into(), "OperationRecorded".into())]),
            ..Default::default()
        })
        .unwrap();
        assert!(
            audit_head_matches(&heads[1], &family),
            "event=OperationRecorded matches OperationRecorded.Failed"
        );
        let mut other = heads[1].clone();
        other.event_kind = "OperationRecordedX".into();
        assert!(!audit_head_matches(&other, &family));
    }
    let retire = AuditQuery::try_from(pb::QueryAuditRequest {
        filter: HashMap::from([("event".into(), "Retire".into())]),
        ..Default::default()
    })
    .unwrap();
    let mut other = heads[1].clone();
    other.event_kind = "DriveDecision.Retire".into();
    assert!(!audit_head_matches(&other, &retire));
    other.event_kind = "Retire".into();
    assert!(audit_head_matches(&other, &retire));
    for (key, value) in [
        ("actor", "system"),
        ("source_layer", "layer5"),
        ("subject_kind", "session"),
    ] {
        let mut request = pb::QueryAuditRequest {
            filter: HashMap::from([(key.into(), value.into())]),
            ..Default::default()
        };
        assert!(audit_head_matches(
            &heads[1],
            &AuditQuery::try_from(request.clone()).unwrap()
        ));
        request.filter.insert(key.into(), "other".into());
        assert!(!audit_head_matches(
            &heads[1],
            &AuditQuery::try_from(request).unwrap()
        ));
    }
}

#[test]
fn audit_query_uuid_filters_canonicalize_uppercase_and_unhyphenated_inputs() {
    let session_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").expect("session UUID");
    let operation_id =
        Uuid::parse_str("a987fbc9-4bed-4078-8f07-9141ba07c9f3").expect("operation UUID");
    let query = AuditQuery::try_from(pb::QueryAuditRequest {
        since: None,
        until: None,
        filter: HashMap::from([
            (
                "session_id".to_string(),
                session_id.to_string().to_ascii_uppercase(),
            ),
            (
                "operation_id".to_string(),
                operation_id.simple().to_string(),
            ),
            (
                "subject_id".to_string(),
                session_id.simple().to_string().to_ascii_uppercase(),
            ),
        ]),
    })
    .expect("non-canonical UUID spellings are valid filters");
    let mut head = audit_test_head(
        1,
        "2026-07-18T10:30:00Z",
        Some(session_id),
        Some(operation_id),
        "OperationRecorded.Failed",
    );
    assert!(audit_head_matches(&head, &query));
    head.subject_id = Some("550E8400E29B41D4A716446655440000".into());
    let canonical = AuditQuery::try_from(pb::QueryAuditRequest {
        filter: HashMap::from([("subject_id".into(), session_id.to_string())]),
        ..Default::default()
    })
    .unwrap();
    assert!(
        audit_head_matches(&head, &canonical),
        "noncanonical stored subject matches canonical filter"
    );
}

/// The actual runtime supplies known UUID envelopes and the recorded timestamp and build.
#[tokio::test]
async fn audit_service_streams_filtered_records() {
    use remanence_state::library_log as lib;
    use std::ops::ControlFlow;

    let typed = TypedRoot::open();
    let state = typed.api_state();
    let runtime = state.catalog.library_runtime().unwrap();
    let session_id = [0x51; 16];
    let actor = AuditActor::Service("history-writer".into());
    let mut operation_id = None;
    runtime
        .append(|authority, view| {
            let (id, receipt) = authority.start_operation(
                lib::OperationKind::TapeCloseout,
                actor.clone(),
                SourceLayer::Layer3b,
                view,
            )?;
            operation_id = Some(id);
            Ok(receipt)
        })
        .unwrap();
    let operation_id = operation_id.unwrap();
    runtime
        .append(|authority, view| {
            authority.session_observed(
                lib::SessionObserved {
                    session_id,
                    kind: lib::SessionKind::Read,
                    endpoint: None,
                    tape: None,
                    event: lib::SessionEvent::Opened,
                    previous: None,
                    reason: None,
                },
                actor.clone(),
                SourceLayer::Layer3b,
                view,
            )
        })
        .unwrap();
    for layer in [SourceLayer::Layer3b, SourceLayer::Layer4] {
        runtime
            .append(|authority, view| {
                authority.diagnostic(
                    lib::Diagnostic {
                        event: lib::DiagnosticEvent::RequestReceived,
                        subject_kind: "history-test".into(),
                        subject_id: None,
                        detail: lib::Bounded(vec![]),
                    },
                    actor.clone(),
                    layer,
                    view,
                )
            })
            .unwrap();
    }
    let mut heads = Vec::new();
    runtime
        .history(&mut |entry| {
            heads.push(entry.head().clone());
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(heads.len(), 4);
    let mut stream = pb::audit_server::Audit::query_audit(
        &state.audit_service(),
        Request::new(pb::QueryAuditRequest {
            since: timestamp_from_rfc3339("2020-01-01T00:00:00Z"),
            until: timestamp_from_rfc3339("2100-01-01T00:00:00Z"),
            filter: HashMap::from([("source_layer".to_string(), "layer3b".into())]),
        }),
    )
    .await
    .expect("query audit")
    .into_inner();
    let mut entries = Vec::new();
    for head in &heads[..3] {
        let entry = stream.next().await.expect("one entry").expect("audit item");
        assert_eq!(entry.sequence, head.sequence);
        assert_eq!(entry.actor, "service:history-writer");
        assert_eq!(entry.source_layer, "layer3b");
        let timestamp = entry.timestamp.as_ref().unwrap();
        assert_eq!(
            timestamp.seconds,
            (head.timestamp_unix_ns / 1_000_000_000) as i64
        );
        assert_eq!(
            timestamp.nanos,
            (head.timestamp_unix_ns % 1_000_000_000) as i32
        );
        assert_eq!(
            entry.software_build.as_deref(),
            Some(head.software_build.as_str())
        );
        assert_eq!(
            entry.software_build.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        entries.push(entry);
    }
    assert_eq!(entries[0].operation_id, operation_id);
    assert!(entries[0].session_id.is_empty());
    assert_eq!(entries[0].event_kind, "OperationRecorded.Started");
    assert!(entries[1].operation_id.is_empty());
    assert_eq!(entries[1].session_id, session_id);
    assert_eq!(entries[1].event_kind, "SessionObserved.Opened");
    assert!(entries[2].operation_id.is_empty());
    assert!(entries[2].session_id.is_empty());
    assert_eq!(entries[2].event_kind, "Diagnostic.RequestReceived");
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn audit_service_without_runtime_refuses() {
    let state = ApiState::new({
        let index = test_index();
        let catalog = remanence_state::projector::open(index.path()).unwrap();
        drop(index);
        catalog
    });
    let result = pb::audit_server::Audit::query_audit(
        &state.audit_service(),
        Request::new(pb::QueryAuditRequest::default()),
    )
    .await;
    let error = match result {
        Ok(_) => panic!("no runtime must refuse"),
        Err(error) => error,
    };
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        "audit history reads the library log, and this service has no library authority"
    );
}

#[tokio::test]
async fn daemon_operations_are_projected() {
    let (_typed, state) = state_with_operation();
    let service = state.daemon_service();
    let operation_id = operation_uuid();

    let status = pb::daemon_server::Daemon::get_operation(
        &service,
        Request::new(pb::GetOperationRequest {
            operation_id: operation_id.as_bytes().to_vec(),
        }),
    )
    .await
    .expect("get operation")
    .into_inner();
    assert_eq!(status.operation_id, operation_id.as_bytes().to_vec());
    assert_eq!(status.operation_kind, "write_object");
    assert_eq!(status.state, pb::OperationState::Succeeded as i32);
    assert!(status.created_at.is_some());
    assert!(status.updated_at.is_some());
    assert!(status.progress.is_empty());
    assert!(status.error_summary.is_empty());

    let listed = pb::daemon_server::Daemon::list_operations(
        &service,
        Request::new(pb::ListOperationsRequest {
            filter: Default::default(),
            page_token: None,
            page_size: 0,
        }),
    )
    .await
    .expect("list operations")
    .into_inner();
    assert_eq!(listed.operations, vec![status.clone()]);
    assert!(listed.next_page_token.is_none());

    let filtered = pb::daemon_server::Daemon::list_operations(
        &service,
        Request::new(pb::ListOperationsRequest {
            filter: [("state".to_string(), "succeeded".to_string())]
                .into_iter()
                .collect(),
            page_token: None,
            page_size: 0,
        }),
    )
    .await
    .expect("list filtered operations")
    .into_inner();
    assert_eq!(filtered.operations, vec![status]);
}

#[tokio::test]
async fn daemon_reports_queued_operation() {
    let (_typed, state) = state_with_queued_operation();
    let service = state.daemon_service();
    let operation_id = operation_uuid();

    let status = pb::daemon_server::Daemon::get_operation(
        &service,
        Request::new(pb::GetOperationRequest {
            operation_id: operation_id.as_bytes().to_vec(),
        }),
    )
    .await
    .expect("get queued operation")
    .into_inner();

    assert_eq!(status.operation_id, operation_id.as_bytes().to_vec());
    assert_eq!(status.operation_kind, "write_object");
    assert_eq!(status.state, pb::OperationState::Queued as i32);
    assert!(status.created_at.is_some());
    assert_eq!(status.created_at, status.updated_at);
    assert!(status.progress.is_empty());
    assert!(status.error_summary.is_empty());
}

#[tokio::test]
async fn daemon_reports_durable_operation_failure_detail() {
    let (_typed, state) = state_with_failed_operation();
    let service = state.daemon_service();

    let status = pb::daemon_server::Daemon::get_operation(
        &service,
        Request::new(pb::GetOperationRequest {
            operation_id: operation_uuid().as_bytes().to_vec(),
        }),
    )
    .await
    .expect("get failed operation")
    .into_inner();

    assert_eq!(status.operation_kind, "clean_drive");
    assert_eq!(status.state, pb::OperationState::Failed as i32);
    assert_eq!(
        status.error_summary,
        "no eligible cleaning cartridge: CLNU01L9 is expired"
    );
}

#[tokio::test]
async fn watch_streams_until_terminal_and_cancel_flips_token() {
    use remanence_state::library_log as lib;
    let (mut typed, state) = typed_state(TypedRoot::open());
    let operation_id = state
        .accept_owner_request(
            AuditActor::Service("submitter".into()),
            "reconcile_tape",
            "tape",
            Uuid::from_bytes([0x5A; 16]).to_string(),
            [0x44; 32],
        )
        .expect("accept reconcile fixture");
    let handle = state.operations.register(operation_id, "reconcile_tape");
    let daemon = state.daemon_service();

    pb::daemon_server::Daemon::cancel_operation(
        &daemon,
        Request::new(pb::CancelOperationRequest {
            operation_id: operation_id.as_bytes().to_vec(),
            idempotency_key: None,
            force: false,
        }),
    )
    .await
    .expect("cancel operation");
    assert!(handle.is_cancelled());

    handle.publish(crate::operations::status(
        operation_id,
        "reconcile_tape",
        pb::OperationState::Cancelled,
        &[],
    ));
    let mut stream = pb::daemon_server::Daemon::watch_operation(
        &daemon,
        Request::new(pb::GetOperationRequest {
            operation_id: operation_id.as_bytes().to_vec(),
        }),
    )
    .await
    .expect("watch operation")
    .into_inner();
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first.state, pb::OperationState::Cancelled as i32);
    assert!(stream.next().await.is_none());
    assert_no_legacy_audit_records(&state);
    drop((stream, daemon, handle, state));
    let records = typed.operation_chain(operation_id).await;
    assert_eq!(records.len(), 2);
    assert!(records
        .iter()
        .all(|r| r.kind == lib::OperationKind::ReconcileTape));
    assert!(matches!(records[0].event, lib::OperationEvent::Accepted(_)));
    assert_eq!(records[0].actor, AuditActor::Service("submitter".into()));
    assert_eq!(
        records[1].event,
        lib::OperationEvent::CancelRequested(lib::Unit)
    );
    assert_eq!(records[1].actor, AuditActor::System);
}

#[tokio::test]
async fn cancel_terminal_live_operation_does_not_regress_durable_state() {
    let (_typed, state) = state_with_operation();
    let operation_id = operation_uuid();
    let handle = state.operations.register(operation_id, "write_object");
    handle.publish(crate::operations::status(
        operation_id,
        "write_object",
        pb::OperationState::Succeeded,
        &[],
    ));
    let daemon = state.daemon_service();

    let cancel = pb::daemon_server::Daemon::cancel_operation(
        &daemon,
        Request::new(pb::CancelOperationRequest {
            operation_id: operation_id.as_bytes().to_vec(),
            idempotency_key: None,
            force: false,
        }),
    )
    .await
    .expect("cancel terminal operation")
    .into_inner();
    assert_eq!(cancel.resulting_state, pb::OperationState::Succeeded as i32);

    let durable = pb::daemon_server::Daemon::get_operation(
        &daemon,
        Request::new(pb::GetOperationRequest {
            operation_id: operation_id.as_bytes().to_vec(),
        }),
    )
    .await
    .expect("get durable operation")
    .into_inner();
    assert_eq!(durable.state, pb::OperationState::Succeeded as i32);
}

#[test]
fn drive_pool_reserves_bays_independently() {
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let key1 = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
    let key2 = crate::drive_pool::DriveKey::new("LIB001", 0x0102);
    let reservations = Arc::new(HashMap::from([
        (key1.clone(), AtomicBool::new(false)),
        (key2, AtomicBool::new(false)),
    ]));
    let pool = crate::write_owner::DrivePool::new_with_lifecycle(
        HashMap::from([("LIB001".to_string(), changer_tx)]),
        HashMap::new(),
        reservations.clone(),
        crate::drive_pool::DrivePoolLifecycle::default(),
    );

    assert_eq!(
        pool.reserve_free_drive("LIB001")
            .expect("first bay")
            .bay()
            .unwrap(),
        0x0101
    );
    assert_eq!(
        pool.reserve_free_drive("LIB001")
            .expect("second bay")
            .bay()
            .unwrap(),
        0x0102
    );
    assert_eq!(
        pool.reserve_free_drive("LIB001")
            .expect_err("pool full")
            .code(),
        tonic::Code::FailedPrecondition
    );
    pool.release(&key1);
    assert_eq!(
        pool.reserve_free_drive("LIB001")
            .expect("released bay")
            .bay()
            .unwrap(),
        0x0101
    );
    assert!(reservations
        .get(&key1)
        .expect("reservation")
        .load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn drive_pool_exclusive_reservation_rolls_back_on_busy_bay() {
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let key1 = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
    let key2 = crate::drive_pool::DriveKey::new("LIB001", 0x0102);
    let key3 = crate::drive_pool::DriveKey::new("LIB001", 0x0103);
    let reservations = Arc::new(HashMap::from([
        (key1.clone(), AtomicBool::new(false)),
        (key2.clone(), AtomicBool::new(true)),
        (key3.clone(), AtomicBool::new(false)),
    ]));
    let pool = crate::write_owner::DrivePool::new_with_lifecycle(
        HashMap::from([("LIB001".to_string(), changer_tx)]),
        HashMap::new(),
        reservations.clone(),
        crate::drive_pool::DrivePoolLifecycle::default(),
    );

    assert_eq!(
        pool.reserve_all_exclusive()
            .expect_err("busy bay blocks exclusive reservation")
            .code(),
        tonic::Code::FailedPrecondition
    );
    assert!(!reservations
        .get(&key1)
        .expect("rolled back")
        .load(std::sync::atomic::Ordering::SeqCst));
    assert!(reservations
        .get(&key2)
        .expect("busy remains busy")
        .load(std::sync::atomic::Ordering::SeqCst));
    assert!(!reservations
        .get(&key3)
        .expect("unvisited remains free")
        .load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn drive_pool_shutdown_closes_normal_admission_but_keeps_cleanup_reservation() {
    let bay = 0x0101;
    let key = crate::drive_pool::DriveKey::new("LIB001", bay);
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(HashMap::from([(key.clone(), AtomicBool::new(false))]));
    let pool = crate::write_owner::DrivePool::new_with_lifecycle(
        HashMap::from([("LIB001".to_string(), changer_tx)]),
        HashMap::new(),
        reservations.clone(),
        crate::drive_pool::DrivePoolLifecycle::default(),
    );

    pool.begin_shutdown();

    let err = pool
        .reserve_drive(&key)
        .expect_err("normal admission must close during shutdown");
    assert_eq!(err.code(), tonic::Code::Unavailable);
    let cleanup = pool
        .reserve_drive_for_shutdown(&key)
        .expect("shutdown cleanup keeps a reservation path");
    assert!(reservations
        .get(&key)
        .expect("reservation")
        .load(std::sync::atomic::Ordering::SeqCst));
    drop(cleanup);
}

#[test]
fn drive_pool_exclusive_guard_drop_releases_all_bays() {
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let key1 = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
    let key2 = crate::drive_pool::DriveKey::new("LIB001", 0x0102);
    let reservations = Arc::new(HashMap::from([
        (key1, AtomicBool::new(false)),
        (key2, AtomicBool::new(false)),
    ]));
    let pool = crate::write_owner::DrivePool::new_with_lifecycle(
        HashMap::from([("LIB001".to_string(), changer_tx)]),
        HashMap::new(),
        reservations.clone(),
        crate::drive_pool::DrivePoolLifecycle::default(),
    );

    pool.reserve_all_exclusive().expect("reserve all");
    let holder = Uuid::new_v4();
    pool.set_library_holder("LIB001", "reconcile_tape", holder);
    assert!(pool.busy_error().message().contains(&holder.to_string()));
    assert_eq!(
        pool.reserve_free_drive("LIB001")
            .expect_err("exclusive reservation holds all bays")
            .code(),
        tonic::Code::FailedPrecondition
    );
    drop(crate::write_owner::ExclusiveGuard::from_reserved(
        reservations.clone(),
    ));
    pool.reserve_all_exclusive().expect("reserve all again");
    assert!(!pool.busy_error().message().contains(&holder.to_string()));
    drop(crate::write_owner::ExclusiveGuard::from_reserved(
        reservations.clone(),
    ));
    assert_eq!(
        pool.reserve_free_drive("LIB001")
            .expect("released bay")
            .bay()
            .unwrap(),
        0x0101
    );
    assert!(!pool.busy_error().message().contains(&holder.to_string()));
}

#[test]
fn drive_pool_tracks_mounted_tapes_for_selection_exclusion() {
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(HashMap::from([(0x0101, AtomicBool::new(false))]));
    let pool = crate::write_owner::DrivePool::new(changer_tx, HashMap::new(), reservations);
    let session_id = Uuid::new_v4();

    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay: 0x0101,
            library_serial: "LIB-A".to_string(),
            barcode: Some("AOX001L9".to_string()),
            home_slot: Some(0x1001),
            tape_uuid: TAPE_UUID,
            drive_uuid: Some(Uuid::new_v4().as_bytes().to_vec()),
        },
    );

    assert!(pool.mounted_tape_uuids().contains(&TAPE_UUID));
    pool.forget_session(session_id);
    assert!(!pool.mounted_tape_uuids().contains(&TAPE_UUID));
}

#[test]
fn drive_pool_close_parks_cartridge_and_follow_on_session_claims_it() {
    let bay = 0x0101;
    let key = crate::drive_pool::DriveKey::new("LIB-A", bay);
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(HashMap::from([(key.clone(), AtomicBool::new(true))]));
    let pool = crate::write_owner::DrivePool::new_with_lifecycle(
        HashMap::from([("LIB-A".to_string(), changer_tx)]),
        HashMap::new(),
        reservations.clone(),
        crate::drive_pool::DrivePoolLifecycle::default(),
    );
    let first_session = Uuid::new_v4();
    let mounted = crate::write_owner::MountedSession {
        bay,
        library_serial: "LIB-A".to_string(),
        barcode: Some("AOX001L9".to_string()),
        home_slot: Some(0x1001),
        tape_uuid: TAPE_UUID,
        drive_uuid: Some(Uuid::new_v4().as_bytes().to_vec()),
    };
    pool.record_session(first_session, mounted.clone());

    let parked = pool
        .finish_session(first_session, mounted.clone())
        .expect("library tape remains parked");
    assert!(pool.parked_is_current(&parked));
    assert_eq!(parked.seated.prior_session_id, Some(first_session));
    assert!(!reservations
        .get(&key)
        .expect("reservation")
        .load(std::sync::atomic::Ordering::SeqCst));
    assert!(!pool.mounted_tape_uuids().contains(&TAPE_UUID));

    let follow_on = Uuid::new_v4();
    pool.record_session(follow_on, mounted);
    assert!(pool
        .parked_at(&crate::drive_pool::DriveKey::new("LIB-A", bay))
        .is_none());
    assert!(pool.mounted_tape_uuids().contains(&TAPE_UUID));
}

#[tokio::test]
async fn drive_byte_accounting_uses_session_drive_uuid_for_shared_bay() {
    let (_typed, state) = typed_state(TypedRoot::open());
    let shared_bay = 0x0101;
    let session_a = crate::write_owner::MountedSession {
        bay: shared_bay,
        library_serial: "LIB-A".to_string(),
        barcode: Some("AOX001L9".to_string()),
        home_slot: None,
        tape_uuid: TAPE_UUID,
        drive_uuid: Some(Uuid::from_u128(0x1111).as_bytes().to_vec()),
    };
    let session_b = crate::write_owner::MountedSession {
        bay: shared_bay,
        library_serial: "LIB-A".to_string(),
        barcode: Some("AOX002L9".to_string()),
        home_slot: None,
        tape_uuid: TAPE_UUID,
        drive_uuid: Some(Uuid::from_u128(0x2222).as_bytes().to_vec()),
    };
    let mut read_a = CountingBytesStream {
        inner: Box::pin(tokio_stream::iter(vec![Ok(pb::BytesChunk {
            data: b"abc".to_vec(),
            is_last: true,
        })])),
        state: state.clone(),
        drive_uuid: session_a.drive_uuid.clone(),
    };
    let mut read_b = CountingBytesStream {
        inner: Box::pin(tokio_stream::iter(vec![Ok(pb::BytesChunk {
            data: b"defgh".to_vec(),
            is_last: true,
        })])),
        state: state.clone(),
        drive_uuid: session_b.drive_uuid.clone(),
    };

    assert_eq!(session_a.bay, session_b.bay);
    assert!(read_a.next().await.is_some());
    assert!(read_b.next().await.is_some());
    state.record_drive_write_bytes(session_b.drive_uuid.as_deref(), 7);

    let counters = state
        .live_status
        .drive_counters
        .read()
        .unwrap_or_else(|err| err.into_inner());
    assert_eq!(counters.len(), 2);
    let a = counters
        .get(
            session_a
                .drive_uuid
                .as_deref()
                .expect("session A drive uuid"),
        )
        .expect("session A counter");
    let b = counters
        .get(
            session_b
                .drive_uuid
                .as_deref()
                .expect("session B drive uuid"),
        )
        .expect("session B counter");
    assert_eq!(a.read_bytes.load(AtomicOrdering::Relaxed), 3);
    assert_eq!(a.write_bytes.load(AtomicOrdering::Relaxed), 0);
    assert_eq!(b.read_bytes.load(AtomicOrdering::Relaxed), 5);
    assert_eq!(b.write_bytes.load(AtomicOrdering::Relaxed), 7);
}

#[tokio::test]
async fn append_finish_does_not_double_count() {
    let temp = tempfile::Builder::new()
        .prefix("remanence-append-finish-live-counter")
        .tempdir()
        .expect("tempdir");
    let (_typed, mut state) = typed_state(TypedRoot::open());
    let session_id = Uuid::new_v4();
    let bay = 0x0101;
    let drive_uuid = Uuid::new_v4().as_bytes().to_vec();
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(std::collections::HashMap::from([(
        bay,
        std::sync::atomic::AtomicBool::new(false),
    )]));
    let pool = crate::write_owner::DrivePool::new_for_library(
        "LIB-A",
        changer_tx,
        std::collections::HashMap::from([(bay, drive_tx)]),
        reservations,
    );
    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay,
            library_serial: "LIB-A".to_string(),
            barcode: Some("AOX001L9".to_string()),
            home_slot: Some(0x0400),
            tape_uuid: [0xAB; 16],
            drive_uuid: Some(drive_uuid.clone()),
        },
    );
    state.drive_pool = Some(pool);

    let actor = tokio::spawn(async move {
        while let Some(cmd) = drive_rx.recv().await {
            match cmd {
                crate::write_owner::DriveCommand::AppendFinish {
                    source,
                    live_write_counter,
                    reply,
                    ..
                } => {
                    let spool_path = match source {
                        crate::WriteObjectSource::Path(path)
                        | crate::WriteObjectSource::Spool { path, .. } => path,
                        crate::WriteObjectSource::Streamed(_)
                        | crate::WriteObjectSource::PreparedPath(_) => {
                            panic!("test expected path-backed append source")
                        }
                    };
                    let counter = live_write_counter.expect("live write counter");
                    counter.record_write_bytes(3);
                    counter.record_write_bytes(5);
                    let _ = std::fs::remove_file(spool_path);
                    let _ = reply.send(Ok(crate::write_owner::AppendFinishOutcome {
                        native_record: empty_actor_native_record(),
                        durable_receipt: Default::default(),
                        record: pb::ObjectRecord {
                            object_id: Uuid::nil().to_string().into_bytes(),
                            caller_object_id: Some("caller-object".to_string()),
                            content_sha256: Some(vec![0x11; 32]),
                            logical_size_bytes: Some(8),
                            body_format: Some("rem-object-v1".to_string()),
                            caller_metadata: Default::default(),
                            created_at: None,
                            copies: Vec::new(),
                            append_commit_info: None,
                            content_digest: None,
                            metadata_digest: None,
                        },
                        replay: false,
                    }));
                }
                _ => panic!("unexpected drive command"),
            }
        }
    });

    let spool_path = temp.path().join("spool.bin");
    std::fs::write(&spool_path, b"spool").expect("write spool");
    let archive_path = temp.path().join("archive.rem-object");

    let record = crate::mount::append_finish(
        &state,
        session_id,
        crate::mount::AppendFinishRequest {
            staging_reason: "configured_serial",
            mtime: None,
            content_sha256: Sha256::digest(b"spool").into(),
            received_bytes: 5,
            spool_path,
            archive_path,
            caller_object_id: "caller-object".to_string(),
            expected_content_sha256: None,
            expected_object_id: None,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
        },
    )
    .await
    .expect("append finish");

    assert_eq!(record.logical_size_bytes, Some(8));
    let counter = state.drive_counters(&drive_uuid);
    assert_eq!(counter.write_bytes(), 8);

    actor.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlap_consumer_failure_survives_ring_cancellation() {
    let (_typed, mut state) = typed_state(TypedRoot::open());
    let session_id = Uuid::new_v4();
    let bay = 0x0102;
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(std::collections::HashMap::from([(
        bay,
        std::sync::atomic::AtomicBool::new(false),
    )]));
    let pool = crate::write_owner::DrivePool::new_for_library(
        "LIB-A",
        changer_tx,
        std::collections::HashMap::from([(bay, drive_tx)]),
        reservations,
    );
    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay,
            library_serial: "LIB-A".to_string(),
            barcode: Some("AOX002L9".to_string()),
            home_slot: Some(0x0401),
            tape_uuid: [0xAC; 16],
            drive_uuid: None,
        },
    );
    state.drive_pool = Some(pool);
    state.append_staging_mode = remanence_state::AppendStagingMode::Overlap;
    let ring_bytes = crate::append_ring::APPEND_RING_SLAB_BYTES as u64;
    state.append_ring_bytes = ring_bytes;
    state.append_overlap_min_bytes = ring_bytes;
    state.append_ring_high_pct = 50;
    state.append_ring_low_pct = 25;
    state.io_memory = crate::io_memory::IoMemoryReservation::new(ring_bytes).expect("manager");

    let (receive_dropped_tx, receive_dropped_rx) = tokio::sync::oneshot::channel();
    let actor = tokio::spawn(async move {
        let command = drive_rx.recv().await.expect("append command");
        let crate::write_owner::DriveCommand::AppendFinish { source, reply, .. } = command else {
            panic!("expected append command");
        };
        drop(source);
        // Wait until the receiver has exited on the closed ring. This pins
        // the branch that used to replace the consumer's diagnostic.
        receive_dropped_rx.await.expect("receiver drops stream");
        tokio::task::yield_now().await;
        reply
            .send(Err(tonic::Status::failed_precondition(
                "injected append admission refusal",
            )))
            .expect("deliver underlying cause");
    });
    struct ObservedStream {
        messages: std::collections::VecDeque<Result<pb::AppendObjectMessage, tonic::Status>>,
        dropped: Option<tokio::sync::oneshot::Sender<()>>,
    }
    impl tokio_stream::Stream for ObservedStream {
        type Item = Result<pb::AppendObjectMessage, tonic::Status>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(self.messages.pop_front())
        }
    }
    impl Drop for ObservedStream {
        fn drop(&mut self) {
            let _ = self.dropped.take().expect("drop once").send(());
        }
    }
    let payload = vec![0x5a; 2 * crate::append_ring::APPEND_RING_SLAB_BYTES];
    let digest: [u8; 32] = Sha256::digest(&payload).into();
    let mut start_message = append_start_message(session_id, payload.len() as u64);
    let Some(pb::append_object_message::Payload::Start(start)) = start_message.payload.as_mut()
    else {
        panic!("Start");
    };
    start.expected_content_sha256 = Some(digest.to_vec());
    start.source_replay_capability = pb::SourceReplayCapability::ReplayFromStart as i32;
    let stream = ObservedStream {
        messages: [
            Ok(start_message),
            Ok(append_chunk_message(session_id, payload)),
            Ok(append_finish_message(session_id, digest)),
        ]
        .into(),
        dropped: Some(receive_dropped_tx),
    };
    let api = WriteSessionApi { state };
    let error = tokio::time::timeout(Duration::from_secs(2), api.append_object_stream(stream))
        .await
        .expect("no deadlock after consumer failure")
        .expect_err("append must fail");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(), "injected append admission refusal");
    actor.await.expect("actor task");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlap_idempotent_replay_cancels_the_live_receive_and_returns_the_record() {
    let (_typed, mut state) = typed_state(TypedRoot::open());
    let session_id = Uuid::new_v4();
    let bay = 0x0102;
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(std::collections::HashMap::from([(
        bay,
        std::sync::atomic::AtomicBool::new(false),
    )]));
    let pool = crate::write_owner::DrivePool::new_for_library(
        "LIB-A",
        changer_tx,
        std::collections::HashMap::from([(bay, drive_tx)]),
        reservations,
    );
    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay,
            library_serial: "LIB-A".to_string(),
            barcode: Some("AOX002L9".to_string()),
            home_slot: Some(0x0401),
            tape_uuid: [0xAC; 16],
            drive_uuid: None,
        },
    );
    state.drive_pool = Some(pool);
    state.append_staging_mode = remanence_state::AppendStagingMode::Overlap;
    let ring_bytes = crate::append_ring::APPEND_RING_SLAB_BYTES as u64;
    state.append_ring_bytes = ring_bytes;
    state.append_overlap_min_bytes = ring_bytes;
    state.append_ring_high_pct = 50;
    state.append_ring_low_pct = 25;
    state.io_memory = crate::io_memory::IoMemoryReservation::new(ring_bytes).expect("manager");

    let replayed_id = Uuid::new_v4();
    let actor = tokio::spawn(async move {
        let command = drive_rx.recv().await.expect("append command");
        let crate::write_owner::DriveCommand::AppendFinish { source, reply, .. } = command else {
            panic!("expected append command");
        };
        assert!(matches!(source, crate::WriteObjectSource::Streamed(_)));
        let _ = reply.send(Ok(crate::write_owner::AppendFinishOutcome {
            native_record: empty_actor_native_record(),
            durable_receipt: Default::default(),
            record: pb::ObjectRecord {
                object_id: replayed_id.as_bytes().to_vec(),
                caller_object_id: Some("caller-object".to_string()),
                content_sha256: Some(vec![0x11; 32]),
                logical_size_bytes: Some(2 * ring_bytes),
                body_format: Some("rem-object-v1".to_string()),
                caller_metadata: Default::default(),
                created_at: None,
                copies: Vec::new(),
                append_commit_info: None,
                content_digest: None,
                metadata_digest: None,
            },
            replay: true,
        }));
    });

    let payload = vec![0x5a; 2 * crate::append_ring::APPEND_RING_SLAB_BYTES];
    let digest: [u8; 32] = Sha256::digest(&payload).into();
    let mut start_message = append_start_message(session_id, payload.len() as u64);
    let Some(pb::append_object_message::Payload::Start(start_fields)) =
        start_message.payload.as_mut()
    else {
        panic!("start helper must emit Start");
    };
    start_fields.expected_content_sha256 = Some(digest.to_vec());
    start_fields.source_replay_capability = pb::SourceReplayCapability::ReplayFromStart as i32;
    let messages = vec![
        Ok(start_message),
        Ok(append_chunk_message(
            session_id,
            payload[..crate::append_ring::APPEND_RING_SLAB_BYTES].to_vec(),
        )),
        Ok(append_chunk_message(
            session_id,
            payload[crate::append_ring::APPEND_RING_SLAB_BYTES..].to_vec(),
        )),
        Ok(append_finish_message(session_id, digest)),
    ];
    let api = WriteSessionApi { state };
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        api.append_object_stream(tokio_stream::iter(messages)),
    )
    .await
    .expect("replay must not deadlock on a full receive ring")
    .expect("committed replay returns success")
    .into_inner();
    assert_eq!(response.object_id, replayed_id.as_bytes());
    actor.await.expect("actor task");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlap_success_response_waits_for_checkpointed_receipt() {
    let (_typed, mut state) = typed_state(TypedRoot::open());
    let session_id = Uuid::new_v4();
    let bay = 0x0103;
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(2);
    let reservations = Arc::new(std::collections::HashMap::from([(
        bay,
        std::sync::atomic::AtomicBool::new(false),
    )]));
    let pool = crate::write_owner::DrivePool::new_for_library(
        "LIB-A",
        changer_tx,
        std::collections::HashMap::from([(bay, drive_tx)]),
        reservations,
    );
    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay,
            library_serial: "LIB-A".to_string(),
            barcode: Some("AOX003L9".to_string()),
            home_slot: Some(0x0402),
            tape_uuid: [0xAD; 16],
            drive_uuid: None,
        },
    );
    state.drive_pool = Some(pool);
    state.append_staging_mode = remanence_state::AppendStagingMode::Overlap;
    let ring_bytes = crate::append_ring::APPEND_RING_SLAB_BYTES as u64;
    state.append_ring_bytes = ring_bytes;
    state.append_overlap_min_bytes = ring_bytes;
    state.append_ring_high_pct = 50;
    state.append_ring_low_pct = 25;
    state.io_memory = crate::io_memory::IoMemoryReservation::new(ring_bytes).expect("manager");

    let object_id = Uuid::new_v4();
    let (checkpoint_seen_tx, checkpoint_seen_rx) = tokio::sync::oneshot::channel();
    let (release_checkpoint_tx, release_checkpoint_rx) = tokio::sync::oneshot::channel();
    let actor = tokio::spawn(async move {
        let command = drive_rx.recv().await.expect("append command");
        let crate::write_owner::DriveCommand::AppendFinish { source, reply, .. } = command else {
            panic!("expected append command");
        };
        let streamed = match source {
            crate::WriteObjectSource::Streamed(streamed) => streamed,
            crate::WriteObjectSource::Path(_)
            | crate::WriteObjectSource::Spool { .. }
            | crate::WriteObjectSource::PreparedPath(_) => {
                panic!("expected overlap stream")
            }
        };
        let received = tokio::task::spawn_blocking(move || streamed.read_all_for_test())
            .await
            .expect("overlap consumer task")
            .expect("actor consumes overlap stream");
        assert!(!received.is_empty());
        let written = pb::ObjectRecord {
            object_id: object_id.as_bytes().to_vec(),
            append_commit_info: Some(pb::AppendCommitInfo {
                durability: pb::AppendDurability::Written as i32,
                ..Default::default()
            }),
            ..Default::default()
        };
        let durable_receipt = Arc::new(std::sync::Mutex::new(None));
        reply
            .send(Ok(crate::write_owner::AppendFinishOutcome {
                native_record: empty_actor_native_record(),
                durable_receipt: durable_receipt.clone(),
                record: written,
                replay: false,
            }))
            .expect("send WRITTEN");

        let command = drive_rx.recv().await.expect("checkpoint command");
        let crate::write_owner::DriveCommand::Checkpoint { reply, .. } = command else {
            panic!("overlap must funnel through checkpoint before returning");
        };
        checkpoint_seen_tx.send(()).expect("signal checkpoint call");
        release_checkpoint_rx.await.expect("release checkpoint");
        let mut checkpointed = pb::ObjectRecord {
            object_id: object_id.as_bytes().to_vec(),
            ..Default::default()
        };
        checkpointed.append_commit_info = Some(pb::AppendCommitInfo {
            durability: pb::AppendDurability::Checkpointed as i32,
            ..Default::default()
        });
        *durable_receipt.lock().unwrap() = Some(checkpointed.clone());
        reply
            .expect("explicit checkpoint carries a reply")
            .send(Ok(crate::write_owner::CheckpointActorReply {
                session: pb::WriteSession::default(),
                committed_objects: vec![checkpointed],
            }))
            .expect("send CHECKPOINTED");
    });

    let payload = vec![0x6b; crate::append_ring::APPEND_RING_SLAB_BYTES];
    let digest: [u8; 32] = Sha256::digest(&payload).into();
    let mut start_message = append_start_message(session_id, payload.len() as u64);
    let Some(pb::append_object_message::Payload::Start(start_fields)) =
        start_message.payload.as_mut()
    else {
        panic!("start helper must emit Start");
    };
    start_fields.expected_content_sha256 = Some(digest.to_vec());
    start_fields.source_replay_capability = pb::SourceReplayCapability::ReplayFromStart as i32;
    let messages = vec![
        Ok(start_message),
        Ok(append_chunk_message(session_id, payload)),
        Ok(append_finish_message(session_id, digest)),
    ];
    let api = WriteSessionApi { state };
    let append =
        tokio::spawn(async move { api.append_object_stream(tokio_stream::iter(messages)).await });
    checkpoint_seen_rx
        .await
        .expect("overlap issued explicit checkpoint");
    assert!(
        !append.is_finished(),
        "caller response must remain held while durability is only WRITTEN"
    );
    release_checkpoint_tx
        .send(())
        .expect("release checkpoint reply");
    let response = append
        .await
        .expect("append task")
        .expect("checkpointed overlap succeeds")
        .into_inner();
    assert_eq!(response.object_id, object_id.as_bytes());
    assert_eq!(
        response
            .append_commit_info
            .expect("checkpoint receipt")
            .durability,
        pb::AppendDurability::Checkpointed as i32
    );
    actor.await.expect("actor task");
}

#[test]
fn drive_byte_accounting_skips_unresolvable_drive_and_warns() {
    let (_typed, state) = typed_state(TypedRoot::open());
    let warnings = capture_warnings(|| {
        state.record_drive_read_bytes(None, 512);
        state.record_drive_write_bytes(Some(&[]), 1024);
    });

    let counters = state
        .live_status
        .drive_counters
        .read()
        .unwrap_or_else(|err| err.into_inner());
    assert!(counters.is_empty());
    assert_eq!(warnings.len(), 2);
    assert!(warnings
        .iter()
        .all(|message| message.contains("skipping byte accounting for unresolved drive")));
}

#[test]
fn drive_pool_tracks_pending_tape_reservations_for_selection_exclusion() {
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(HashMap::from([(0x0101, AtomicBool::new(false))]));
    let pool = crate::write_owner::DrivePool::new(changer_tx, HashMap::new(), reservations);

    let reservation = pool.reserve_tape(TAPE_UUID).expect("reserve tape");

    assert!(pool.mounted_tape_uuids().contains(&TAPE_UUID));
    assert_eq!(
        pool.reserve_tape(TAPE_UUID)
            .expect_err("duplicate tape reservation")
            .code(),
        tonic::Code::FailedPrecondition
    );
    drop(reservation);
    assert!(!pool.mounted_tape_uuids().contains(&TAPE_UUID));
}

#[tokio::test]
async fn catalog_missing_authority_refuses_tapes_but_lists_projected_files() {
    let (_typed, state) = populated_state();
    let service = state.catalog_service();

    let tapes = pb::catalog_server::Catalog::list_tapes(
        &service,
        Request::new(pb::ListTapesRequest {
            library_uuid: Vec::new(),
            page_token: None,
            page_size: 0,
            pool_id: String::new(),
            kind: "data".to_string(),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(tapes.tapes.len(), 1);
    assert!(tapes.tapes[0].closeout_authority_error.is_some());
    assert_eq!(tapes.tapes[0].unprotected_bytes, None);

    let filtered_tapes = pb::catalog_server::Catalog::list_tapes(
        &service,
        Request::new(pb::ListTapesRequest {
            library_uuid: Vec::new(),
            page_token: None,
            page_size: 0,
            pool_id: "camera.copy-a".to_string(),
            kind: "data".to_string(),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(filtered_tapes.tapes, tapes.tapes);

    let pools = pb::catalog_server::Catalog::list_tape_pools(
        &service,
        Request::new(pb::ListTapePoolsRequest {
            page_token: None,
            page_size: 0,
        }),
    )
    .await
    .expect("list tape pools")
    .into_inner();
    assert_eq!(pools.pools.len(), 1);
    assert_eq!(pools.pools[0].pool_id, "camera.copy-a");
    assert_eq!(pools.pools[0].display_name, "Camera copy A");
    assert_eq!(pools.pools[0].copy_class, "copy-a");
    assert_eq!(pools.pools[0].content_class, "camera");

    let pool = pb::catalog_server::Catalog::get_tape_pool(
        &service,
        Request::new(pb::GetTapePoolRequest {
            pool_id: "camera.copy-a".to_string(),
        }),
    )
    .await
    .expect("get tape pool")
    .into_inner();
    assert_eq!(pool, pools.pools[0]);

    let invalid_pool = pb::catalog_server::Catalog::list_tapes(
        &service,
        Request::new(pb::ListTapesRequest {
            library_uuid: Vec::new(),
            page_token: None,
            page_size: 0,
            pool_id: "camera copy a".to_string(),
            kind: "data".to_string(),
        }),
    )
    .await
    .expect_err("invalid pool id must fail");
    assert_eq!(invalid_pool.code(), tonic::Code::InvalidArgument);

    let tape = pb::catalog_server::Catalog::get_tape(
        &service,
        Request::new(pb::GetTapeRequest {
            tape_uuid: TAPE_UUID.to_vec(),
        }),
    )
    .await
    .expect_err("GetTape also requires native authority");
    assert_eq!(tape.code(), tonic::Code::DataLoss);

    let files = pb::catalog_server::Catalog::list_tape_files(
        &service,
        Request::new(pb::ListTapeFilesRequest {
            tape_uuid: TAPE_UUID.to_vec(),
            page_token: None,
            page_size: 0,
        }),
    )
    .await
    .expect("list tape files")
    .into_inner();
    assert_eq!(files.tape_files.len(), 4);
    assert_eq!(files.tape_files[0].kind, "object");
    assert_eq!(
        files.tape_files[0].object_id,
        object_uuid().as_bytes().to_vec()
    );
    assert_eq!(files.tape_files[1].kind, "parity_sidecar");
    assert_eq!(files.tape_files[2].kind, "parity_map");
    assert_eq!(files.tape_files[3].kind, "bootstrap");
}

#[tokio::test]
async fn terminal_inventory_rpcs_require_an_exact_tape_uuid_before_mounting() {
    let (_typed, state) = populated_state();
    let service = state.catalog_service();
    let inventory = pb::catalog_server::Catalog::get_tape_inventory(
        &service,
        Request::new(pb::TapeInventoryRequest {
            tape_uuid: vec![0x11; 15],
        }),
    )
    .await
    .err()
    .expect("short tape UUID must fail before drive ownership");
    assert_eq!(inventory.code(), tonic::Code::InvalidArgument);

    let verify = pb::catalog_server::Catalog::verify_tape_index(
        &service,
        Request::new(pb::VerifyTapeIndexRequest {
            tape_uuid: vec![0x22; 17],
        }),
    )
    .await
    .expect_err("long tape UUID must fail before drive ownership");
    assert_eq!(verify.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn catalog_lists_and_fetches_files_in_native_object() {
    let (_typed, state) = populated_state_with_file_catalog();
    let service = state.catalog_service();

    let files = pb::catalog_server::Catalog::list_files_in_object(
        &service,
        Request::new(pb::ListFilesInObjectRequest {
            object_id: object_uuid().as_bytes().to_vec(),
            page_token: None,
            page_size: 0,
        }),
    )
    .await
    .expect("list object files")
    .into_inner();
    assert_eq!(files.files.len(), 1);
    let file = &files.files[0];
    assert_eq!(file.object_id, object_uuid().as_bytes().to_vec());
    assert_eq!(file.file_id, b"file-camera");
    assert_eq!(file.path, "payload.bin");
    assert_eq!(file.size_bytes, 17);
    assert_eq!(file.file_sha256, vec![7u8; 32]);
    assert_eq!(
        file.file_digest
            .as_ref()
            .map(|digest| digest.algorithm.as_str()),
        Some("sha256")
    );
    assert_eq!(
        file.file_digest
            .as_ref()
            .map(|digest| digest.value.as_slice()),
        Some(&[7u8; 32][..])
    );
    assert_eq!(file.first_chunk_body_lba, Some(2));
    assert_eq!(file.chunk_count, 1);

    let by_path = pb::catalog_server::Catalog::get_file(
        &service,
        Request::new(pb::GetFileRequest {
            object_id: object_uuid().as_bytes().to_vec(),
            key: Some(pb::get_file_request::Key::Path("payload.bin".to_string())),
        }),
    )
    .await
    .expect("get file by path")
    .into_inner();
    assert_eq!(by_path, *file);

    let by_id = pb::catalog_server::Catalog::get_file(
        &service,
        Request::new(pb::GetFileRequest {
            object_id: object_uuid().as_bytes().to_vec(),
            key: Some(pb::get_file_request::Key::FileId(b"file-camera".to_vec())),
        }),
    )
    .await
    .expect("get file by id")
    .into_inner();
    assert_eq!(by_id, *file);
}

#[tokio::test]
async fn catalog_enumerates_and_fetches_native_objects() {
    let (_typed, state) = populated_state();
    let service = state.catalog_service();
    let mut stream = pb::catalog_server::Catalog::enumerate_objects(
        &service,
        Request::new(pb::EnumerateObjectsRequest {
            scope: Some(pb::enumerate_objects_request::Scope::All(())),
            reconcile_from_tape: false,
        }),
    )
    .await
    .expect("enumerate objects")
    .into_inner();

    let first = stream
        .next()
        .await
        .expect("one object")
        .expect("object record");
    assert_eq!(first.object_id, object_uuid().as_bytes().to_vec());
    assert_eq!(first.caller_object_id.as_deref(), Some("caller-1"));
    assert_eq!(first.body_format.as_deref(), Some("rem-object-v1"));
    assert_eq!(first.logical_size_bytes, Some(17));
    assert_eq!(first.content_sha256, Some(vec![7u8; 32]));
    assert_eq!(first.copies.len(), 1);
    assert_eq!(first.copies[0].pool_id, "camera.copy-a");
    assert!(stream.next().await.is_none());

    let fetched = pb::catalog_server::Catalog::get_object(
        &service,
        Request::new(pb::GetObjectRequest {
            pool_id: String::new(),
            key: Some(pb::get_object_request::Key::CallerObjectId(
                "caller-1".to_string(),
            )),
        }),
    )
    .await
    .expect("get object")
    .into_inner();
    assert_eq!(fetched.object_id, object_uuid().as_bytes().to_vec());

    let fetched_by_id = pb::catalog_server::Catalog::get_object(
        &service,
        Request::new(pb::GetObjectRequest {
            pool_id: String::new(),
            key: Some(pb::get_object_request::Key::ObjectId(
                object_uuid().as_bytes().to_vec(),
            )),
        }),
    )
    .await
    .expect("get object by uuid")
    .into_inner();
    assert_eq!(fetched_by_id.object_id, object_uuid().as_bytes().to_vec());

    let fetched_by_digest = pb::catalog_server::Catalog::get_object(
        &service,
        Request::new(pb::GetObjectRequest {
            pool_id: String::new(),
            key: Some(pb::get_object_request::Key::ContentDigest(pb::Digest {
                algorithm: "sha256".to_string(),
                value: vec![7u8; 32],
            })),
        }),
    )
    .await
    .expect("get object by algorithm-aware digest")
    .into_inner();
    assert_eq!(
        fetched_by_digest.object_id,
        object_uuid().as_bytes().to_vec()
    );

    let copies = pb::catalog_server::Catalog::find_object_copies(
        &service,
        Request::new(pb::FindObjectCopiesRequest {
            pool_id: String::new(),
            key: Some(pb::find_object_copies_request::Key::ContentSha256(vec![
                7u8;
                32
            ])),
        }),
    )
    .await
    .expect("find copies")
    .into_inner();
    assert_eq!(copies.copies.len(), 1);
    assert_eq!(copies.copies[0].tape_uuid, vec![3u8; 16]);
    assert_eq!(copies.copies[0].tape_file_number, 4);
    assert_eq!(copies.copies[0].pool_id, "camera.copy-a");
}

#[test]
fn content_digest_lookup_rejects_ambiguous_or_malformed_keys() {
    let (_typed, state) = populated_state();
    let second_object_id = Uuid::from_u128(0x2222).to_string();
    let mut index = state.catalog.write_handle();
    index
        .upsert_native_object_projection(
            NativeObjectProjectionInput {
                object_id: second_object_id,
                caller_object_id: Some("caller-2".to_string()),
                body_format: "rem-object-v1".to_string(),
                logical_size_bytes: Some(17),
                content_hash: Some(vec![7u8; 32]),
                metadata_hash: None,
                created_at_utc: Some("2026-05-28T13:00:00Z".to_string()),
            },
            &[],
        )
        .expect("project colliding logical object");
    drop(index);

    let ambiguous = find_object_for_key(
        &state,
        Some(pb::get_object_request::Key::ContentSha256(vec![7u8; 32])),
        "",
    )
    .expect_err("ambiguous content identity must fail");
    assert_eq!(ambiguous.code(), tonic::Code::FailedPrecondition);
    assert!(ambiguous.message().contains("multiple logical objects"));

    let malformed = find_object_for_key(
        &state,
        Some(pb::get_object_request::Key::ContentSha256(vec![7u8; 31])),
        "",
    )
    .expect_err("malformed SHA-256 key must fail");
    assert_eq!(malformed.code(), tonic::Code::InvalidArgument);

    let unsupported = find_object_for_key(
        &state,
        Some(pb::get_object_request::Key::ContentDigest(pb::Digest {
            algorithm: "sha512".to_string(),
            value: vec![7u8; 64],
        })),
        "",
    )
    .expect_err("unsupported digest algorithm must fail");
    assert_eq!(unsupported.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn write_session_tape_target_is_wired_and_shape_validated() {
    // The tape-target arm is wired (no longer Unimplemented); its shape
    // validation runs before any catalog or hardware access, so a
    // mount_if_needed=false request fails with InvalidArgument even on a
    // state with no drive pool.
    let (_typed, state) = empty_pool_state();
    let service = state.write_session_service();
    let err = pb::write_session_service_server::WriteSessionService::open_write_session(
        &service,
        Request::new(pb::OpenWriteSessionRequest {
            target: Some(pb::open_write_session_request::Target::TapeTarget(
                pb::TapeTarget {
                    tape_uuid: TAPE_UUID.to_vec(),
                    mount_if_needed: false,
                    required_pool_id: "camera.copy-b".to_string(),
                    allow_unpooled: false,
                },
            )),
            body_format: Some("rem-object-v1".to_string()),
            idempotency_key: None,
            recover_session_id: None,
        }),
    )
    .await
    .expect_err("shape validation refuses mount_if_needed=false");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(err.message().contains("mount_if_needed"), "{err}");
}

#[tokio::test]
async fn write_session_drive_target_stays_unimplemented() {
    let (_typed, state) = empty_pool_state();
    let service = state.write_session_service();
    let err = pb::write_session_service_server::WriteSessionService::open_write_session(
        &service,
        Request::new(pb::OpenWriteSessionRequest {
            target: Some(pb::open_write_session_request::Target::DriveTarget(
                pb::DriveTarget {
                    library_uuid: Vec::new(),
                    drive_element_address: 0x0100,
                    required_pool_id: String::new(),
                },
            )),
            body_format: Some("rem-object-v1".to_string()),
            idempotency_key: None,
            recover_session_id: None,
        }),
    )
    .await
    .expect_err("drive target is out of scope for this slice");
    assert_eq!(err.code(), tonic::Code::Unimplemented);
}

#[test]
fn pool_target_library_uuid_resolves_snapshot_uuid() {
    let (_typed, state) = state_with_library_snapshot("LIB001");
    let service = state.write_session_service();
    let target = pb::TapePoolTarget {
        pool_id: "camera.copy-a".to_string(),
        library_uuid: crate::library::library_uuid("LIB001").to_vec(),
        mount_if_needed: true,
    };

    let serial = service
        .library_serial_for_pool_target(&target)
        .expect("library UUID resolves to serial");

    assert_eq!(serial.as_deref(), Some("LIB001"));
}

#[test]
fn pool_target_library_uuid_rejects_legacy_raw_serial_bytes() {
    let (_typed, state) = state_with_library_snapshot("LIB001");
    let service = state.write_session_service();
    let target = pb::TapePoolTarget {
        pool_id: "camera.copy-a".to_string(),
        library_uuid: b"LIB001".to_vec(),
        mount_if_needed: true,
    };

    let err = service
        .library_serial_for_pool_target(&target)
        .expect_err("library_uuid is a 16-byte UUID, not a serial string");

    assert_eq!(err.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn write_session_pool_target_rejects_legacy_raw_library_serial() {
    let (_typed, state) = empty_pool_state();
    let service = state.write_session_service();
    let err = pb::write_session_service_server::WriteSessionService::open_write_session(
        &service,
        Request::new(pb::OpenWriteSessionRequest {
            target: Some(pb::open_write_session_request::Target::PoolTarget(
                pb::TapePoolTarget {
                    pool_id: "camera.copy-a".to_string(),
                    library_uuid: b"LIB001".to_vec(),
                    mount_if_needed: true,
                },
            )),
            body_format: Some("rem-object-v1".to_string()),
            idempotency_key: None,
            recover_session_id: None,
        }),
    )
    .await
    .expect_err("legacy raw serial is not a library_uuid");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn read_session_read_only_state_returns_unavailable_for_tape_open() {
    let (_typed, state) = populated_state();
    let service = state.read_session_service();
    let err = pb::read_session_service_server::ReadSessionService::open_read_session(
        &service,
        Request::new(pb::OpenReadSessionRequest {
            target: Some(pb::open_read_session_request::Target::TapeTarget(
                pb::TapeTarget {
                    tape_uuid: TAPE_UUID.to_vec(),
                    mount_if_needed: true,
                    required_pool_id: "camera.copy-a".to_string(),
                    allow_unpooled: false,
                },
            )),
            idempotency_key: None,
            resume_target: None,
        }),
    )
    .await
    .expect_err("read-only ApiState has no session owner");
    assert_eq!(err.code(), tonic::Code::Unavailable);
}

#[tokio::test]
async fn read_object_range_dispatches_empty_file_id_range_to_drive_actor() {
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(HashMap::from([(0x0101, AtomicBool::new(true))]));
    let pool = crate::write_owner::DrivePool::new_for_library(
        "LIB-A",
        changer_tx,
        HashMap::from([(0x0101, drive_tx)]),
        reservations,
    );
    let session_id = Uuid::new_v4();
    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay: 0x0101,
            library_serial: "LIB-A".to_string(),
            barcode: Some("AOX001L9".to_string()),
            home_slot: None,
            tape_uuid: TAPE_UUID,
            drive_uuid: Some(Uuid::new_v4().as_bytes().to_vec()),
        },
    );
    let (_typed, mut state) = populated_state();
    state.drive_pool = Some(pool);
    let service = state.read_session_service();

    let drive_task = tokio::spawn(async move {
        let command = drive_rx.recv().await.expect("drive command");
        let crate::write_owner::DriveCommand::ReadObjectRange {
            session_id: got_session_id,
            object_id,
            file_id,
            start_byte,
            end_byte,
            stream_chunk_bytes,
            chunk_tx,
        } = command
        else {
            panic!("expected ReadObjectRange command");
        };
        assert_eq!(got_session_id, session_id);
        assert_eq!(object_id, OBJECT_ID_TEXT);
        assert_eq!(file_id, "");
        assert_eq!(start_byte, 1);
        assert_eq!(end_byte, 5);
        assert_eq!(stream_chunk_bytes, 4);
        chunk_tx
            .send(Ok(pb::BytesChunk {
                data: b"ANGE".to_vec(),
                is_last: false,
            }))
            .await
            .expect("send data chunk");
        chunk_tx
            .send(Ok(pb::BytesChunk {
                data: Vec::new(),
                is_last: true,
            }))
            .await
            .expect("send last chunk");
    });

    let mut stream = pb::read_session_service_server::ReadSessionService::read_object_range(
        &service,
        Request::new(pb::ReadObjectRangeRequest {
            session_id: session_id.as_bytes().to_vec(),
            object_id: object_uuid().as_bytes().to_vec(),
            file_id: Vec::new(),
            start_byte: 1,
            end_byte: 5,
            stream_chunk_bytes: 4,
        }),
    )
    .await
    .expect("range stream")
    .into_inner();

    let mut got = Vec::new();
    let mut saw_last = false;
    while let Some(item) = stream.next().await {
        let chunk = item.expect("chunk");
        got.extend_from_slice(&chunk.data);
        saw_last |= chunk.is_last;
    }
    drive_task.await.expect("drive task");
    assert_eq!(got, b"ANGE");
    assert!(saw_last);
}

#[tokio::test]
async fn read_object_range_empty_file_id_zero_zero_uses_whole_payload_path() {
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(HashMap::from([(0x0101, AtomicBool::new(true))]));
    let pool = crate::write_owner::DrivePool::new_for_library(
        "LIB-A",
        changer_tx,
        HashMap::from([(0x0101, drive_tx)]),
        reservations,
    );
    let session_id = Uuid::new_v4();
    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay: 0x0101,
            library_serial: "LIB-A".to_string(),
            barcode: Some("AOX001L9".to_string()),
            home_slot: None,
            tape_uuid: TAPE_UUID,
            drive_uuid: Some(Uuid::new_v4().as_bytes().to_vec()),
        },
    );
    let (_typed, mut state) = populated_state();
    state.drive_pool = Some(pool);
    let service = state.read_session_service();

    let drive_task = tokio::spawn(async move {
        let command = drive_rx.recv().await.expect("drive command");
        let crate::write_owner::DriveCommand::ReadFile {
            session_id: got_session_id,
            object_id,
            file_id,
            stream_chunk_bytes,
            chunk_tx,
        } = command
        else {
            panic!("expected ReadFile command");
        };
        assert_eq!(got_session_id, session_id);
        assert_eq!(object_id, OBJECT_ID_TEXT);
        assert!(file_id.is_empty());
        assert_eq!(stream_chunk_bytes, 6);
        chunk_tx
            .send(Ok(pb::BytesChunk {
                data: b"whole payload".to_vec(),
                is_last: false,
            }))
            .await
            .expect("send data chunk");
        chunk_tx
            .send(Ok(pb::BytesChunk {
                data: Vec::new(),
                is_last: true,
            }))
            .await
            .expect("send last chunk");
    });

    let mut stream = pb::read_session_service_server::ReadSessionService::read_object_range(
        &service,
        Request::new(pb::ReadObjectRangeRequest {
            session_id: session_id.as_bytes().to_vec(),
            object_id: object_uuid().as_bytes().to_vec(),
            file_id: Vec::new(),
            start_byte: 0,
            end_byte: 0,
            stream_chunk_bytes: 6,
        }),
    )
    .await
    .expect("whole payload stream")
    .into_inner();

    let mut got = Vec::new();
    let mut saw_last = false;
    while let Some(item) = stream.next().await {
        let chunk = item.expect("chunk");
        got.extend_from_slice(&chunk.data);
        saw_last |= chunk.is_last;
    }
    drive_task.await.expect("drive task");
    assert_eq!(got, b"whole payload");
    assert!(saw_last);
}

#[tokio::test]
async fn read_object_range_dispatches_file_scoped_range_to_drive_actor() {
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(HashMap::from([(0x0101, AtomicBool::new(true))]));
    let pool = crate::write_owner::DrivePool::new_for_library(
        "LIB-A",
        changer_tx,
        HashMap::from([(0x0101, drive_tx)]),
        reservations,
    );
    let session_id = Uuid::new_v4();
    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay: 0x0101,
            library_serial: "LIB-A".to_string(),
            barcode: Some("AOX001L9".to_string()),
            home_slot: None,
            tape_uuid: TAPE_UUID,
            drive_uuid: Some(Uuid::new_v4().as_bytes().to_vec()),
        },
    );
    let (_typed, mut state) = populated_state();
    state.drive_pool = Some(pool);
    let service = state.read_session_service();

    let drive_task = tokio::spawn(async move {
        let command = drive_rx.recv().await.expect("drive command");
        let crate::write_owner::DriveCommand::ReadObjectRange {
            session_id: got_session_id,
            object_id,
            file_id,
            start_byte,
            end_byte,
            stream_chunk_bytes,
            chunk_tx,
        } = command
        else {
            panic!("expected ReadObjectRange command");
        };
        assert_eq!(got_session_id, session_id);
        assert_eq!(object_id, OBJECT_ID_TEXT);
        assert_eq!(file_id, "file-camera");
        assert_eq!(start_byte, 5);
        assert_eq!(end_byte, 9);
        assert_eq!(stream_chunk_bytes, 3);
        chunk_tx
            .send(Ok(pb::BytesChunk {
                data: b"nge".to_vec(),
                is_last: false,
            }))
            .await
            .expect("send data chunk");
        chunk_tx
            .send(Ok(pb::BytesChunk {
                data: Vec::new(),
                is_last: true,
            }))
            .await
            .expect("send last chunk");
    });

    let mut stream = pb::read_session_service_server::ReadSessionService::read_object_range(
        &service,
        Request::new(pb::ReadObjectRangeRequest {
            session_id: session_id.as_bytes().to_vec(),
            object_id: object_uuid().as_bytes().to_vec(),
            file_id: b"file-camera".to_vec(),
            start_byte: 5,
            end_byte: 9,
            stream_chunk_bytes: 3,
        }),
    )
    .await
    .expect("range stream")
    .into_inner();

    let mut got = Vec::new();
    let mut saw_last = false;
    while let Some(item) = stream.next().await {
        let chunk = item.expect("chunk");
        got.extend_from_slice(&chunk.data);
        saw_last |= chunk.is_last;
    }
    drive_task.await.expect("drive task");
    assert_eq!(got, b"nge");
    assert!(saw_last);
}

#[tokio::test]
async fn read_file_dispatches_file_id_as_whole_file_range() {
    let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
    let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
    let reservations = Arc::new(HashMap::from([(0x0101, AtomicBool::new(true))]));
    let pool = crate::write_owner::DrivePool::new_for_library(
        "LIB-A",
        changer_tx,
        HashMap::from([(0x0101, drive_tx)]),
        reservations,
    );
    let session_id = Uuid::new_v4();
    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay: 0x0101,
            library_serial: "LIB-A".to_string(),
            barcode: Some("AOX001L9".to_string()),
            home_slot: None,
            tape_uuid: TAPE_UUID,
            drive_uuid: Some(Uuid::new_v4().as_bytes().to_vec()),
        },
    );
    let (_typed, mut state) = populated_state();
    state.drive_pool = Some(pool);
    let service = state.read_session_service();

    let drive_task = tokio::spawn(async move {
        let command = drive_rx.recv().await.expect("drive command");
        let crate::write_owner::DriveCommand::ReadObjectRange {
            file_id,
            start_byte,
            end_byte,
            chunk_tx,
            ..
        } = command
        else {
            panic!("expected ReadObjectRange command");
        };
        assert_eq!(file_id, "file-camera");
        assert_eq!(start_byte, 0);
        assert_eq!(end_byte, 0);
        chunk_tx
            .send(Ok(pb::BytesChunk {
                data: Vec::new(),
                is_last: true,
            }))
            .await
            .expect("send last chunk");
    });

    let mut stream = pb::read_session_service_server::ReadSessionService::read_file(
        &service,
        Request::new(pb::ReadFileRequest {
            session_id: session_id.as_bytes().to_vec(),
            object_id: object_uuid().as_bytes().to_vec(),
            file_id: b"file-camera".to_vec(),
            stream_chunk_bytes: 0,
        }),
    )
    .await
    .expect("read file stream")
    .into_inner();

    assert!(stream.next().await.expect("last").expect("chunk").is_last);
    assert!(stream.next().await.is_none());
    drive_task.await.expect("drive task");
}

#[tokio::test]
async fn catalog_units_are_exposed_as_parallel_surface() {
    let (_typed, state) = populated_state();
    let service = state.catalog_service();
    let mut stream = pb::catalog_server::Catalog::enumerate_units(
        &service,
        Request::new(pb::EnumerateUnitsRequest {
            scope: Some(pb::enumerate_units_request::Scope::All(())),
            origin_filter: pb::CatalogUnitOriginFilter::NativeObjects as i32,
            refresh_from_source: false,
        }),
    )
    .await
    .expect("enumerate units")
    .into_inner();

    let unit = stream
        .next()
        .await
        .expect("one unit")
        .expect("catalog unit");
    assert_eq!(
        unit.origin_kind,
        pb::CatalogUnitOriginKind::NativeObject as i32
    );
    assert_eq!(unit.format_id, "rem-object-v1");
    assert!(matches!(
        unit.origin,
        Some(pb::catalog_unit::Origin::Native(
            pb::NativeUnitSummary { .. }
        ))
    ));

    let fetched = pb::catalog_server::Catalog::get_catalog_unit(
        &service,
        Request::new(pb::GetCatalogUnitRequest {
            unit_id: unit.unit_id.clone(),
        }),
    )
    .await
    .expect("get catalog unit")
    .into_inner();
    assert_eq!(fetched.unit_id, unit.unit_id);

    let err = pb::catalog_server::Catalog::list_entries_in_unit(
        &service,
        Request::new(pb::ListEntriesInUnitRequest {
            unit_id: fetched.unit_id,
            page_token: None,
            page_size: 0,
            refresh_from_source: false,
        }),
    )
    .await
    .expect_err("entry listing is deliberately not wired yet");
    assert_eq!(err.code(), tonic::Code::Unimplemented);
}

/// Retain adapter dispatch, saved state delivery and API conversion coverage.
#[test]
fn foreign_unit_uses_registered_adapter_for_normalized_entries() {
    let temp = tempfile::tempdir().expect("create foreign fixture directory");
    let source = temp.path().join("fixture.bin");
    std::fs::write(&source, b"test").expect("write foreign fixture");
    let unit = foreign_test_unit("test-foreign-v1", source.to_string_lossy().into_owned());
    let mut registry = ForeignFormatRegistry::new();
    registry.register(Arc::new(TestForeignAdapter)).unwrap();
    let entries = crate::catalog_conversion::list_entries_for_unit(unit, &registry)
        .expect("list foreign unit entries")
        .into_inner();

    assert_eq!(entries.entries.len(), 1);
    assert_eq!(entries.entries[0].path, "camera/a.txt");
    assert_eq!(
        entries.entries[0].kind,
        pb::CatalogEntryKind::RegularFile as i32
    );
    assert_eq!(entries.entries[0].size_bytes, Some(3));
    assert_eq!(
        entries.entries[0].integrity_basis,
        pb::IntegrityBasis::Unknown as i32
    );
    assert_eq!(entries.archive_gaps.len(), 1);
    assert_eq!(entries.archive_gaps[0].source_start, 8);
    assert_eq!(entries.archive_gaps[0].source_end, 16);
}

/// The core distribution reports an absent adapter before trying to open its source.
#[test]
fn foreign_unit_reports_unregistered_format_in_core_distribution() {
    let unit = foreign_test_unit(
        "legacy-example-v1",
        "/nonexistent/fixture.archive".to_string(),
    );
    let error =
        crate::catalog_conversion::list_entries_for_unit(unit, &ForeignFormatRegistry::new())
            .expect_err("core distribution has an empty foreign-format registry");

    assert_eq!(error.code(), tonic::Code::Unimplemented);
    assert!(error
        .message()
        .contains("foreign format legacy-example-v1 is not registered in this distribution"));
}
use crate::auth::{authorize_request, AuthPermission};

/// Malformed timestamps are rejected at ingress, before spool or mount admission.
#[tokio::test]
async fn append_rejects_invalid_mtime_before_io() {
    let (_typed, state) = typed_state(TypedRoot::open());
    let service = state.write_session_service();
    for invalid in ["", "-1", "1.", "1.2.3", "tomorrow"] {
        let mut start = append_start_message(Uuid::new_v4(), 4);
        let Some(pb::append_object_message::Payload::Start(ref mut fields)) = start.payload else {
            panic!("start")
        };
        fields.mtime = Some(invalid.into());
        let error = service
            .append_object_stream(tokio_stream::iter([Ok(start)]))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert!(error.message().contains("mtime"));
    }
}

/// Registered reconcile operations retain their durable response bytes and filter semantics.
#[tokio::test]
async fn reconcile_operation_get_and_list_preserve_stored_status() {
    use pb::daemon_server::Daemon;
    use prost::Message;
    let (typed, mut index) = typed_index();
    let id = Uuid::new_v4();
    index
        .project_audit_record(&audit_record(
            1,
            AuditEvent::OperationStarted,
            id,
            None,
            detail(&[("operation_kind", CborValue::Text("reconcile_tape".into()))]),
        ))
        .unwrap();
    let expected = crate::catalog_conversion::operation_to_proto(
        index.get_operation(&id.to_string()).unwrap().unwrap(),
    )
    .unwrap();
    drop(index);
    let (_typed, state) = typed_state(typed);
    let handle = state.operations.register(id, "reconcile_tape");
    assert!(expected.progress.is_empty());
    let service = state.daemon_service();
    for failed in [false, true] {
        if failed {
            handle.publish_failed(
                "live state must not replace durable state",
                &[("phase", "project"), ("tape_files", "3")],
            );
        } else {
            handle.publish_state(pb::OperationState::Running, &[("phase", "scan")]);
        }
        assert!(!state.operations.latest(&id).unwrap().progress.is_empty());
        let fetched = service
            .get_operation(Request::new(pb::GetOperationRequest {
                operation_id: id.as_bytes().to_vec(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(fetched.encode_to_vec(), expected.encode_to_vec());
        let listed = service
            .list_operations(Request::new(pb::ListOperationsRequest {
                filter: HashMap::from([("state".into(), "running".into())]),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            listed.encode_to_vec(),
            pb::ListOperationsResponse {
                operations: vec![expected.clone()],
                next_page_token: None
            }
            .encode_to_vec()
        );
    }
}

/// Verification progress retains registration time, and filters use the returned terminal state.
#[tokio::test]
async fn verification_operation_progress_timestamps_and_terminal_filters() {
    use pb::daemon_server::Daemon;
    let (typed, mut index) = typed_index();
    let id = Uuid::new_v4();
    index
        .project_audit_record(&audit_record(
            1,
            AuditEvent::OperationStarted,
            id,
            None,
            detail(&[(
                "operation_kind",
                CborValue::Text("tape_verification".into()),
            )]),
        ))
        .unwrap();
    drop(index);
    let (_typed, state) = typed_state(typed);
    let handle = state.operations.register(id, "tape_verification");
    let service = state.daemon_service();
    let mut created = None;
    for phase in ["setup", "walk", "protected_data"] {
        handle.publish_state(pb::OperationState::Running, &[("phase", phase)]);
        let status = service
            .get_operation(Request::new(pb::GetOperationRequest {
                operation_id: id.as_bytes().to_vec(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(status.progress["phase"], phase);
        assert_eq!(*created.get_or_insert(status.created_at), status.created_at);
        assert_eq!(
            status.updated_at,
            state.operations.latest(&id).unwrap().updated_at
        );
        let listed = service
            .list_operations(Request::new(pb::ListOperationsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(listed.operations, vec![status]);
    }
    handle.publish_state(pb::OperationState::Cancelled, &[]);
    for (filter, expected) in [("running", 0), ("cancelled", 1)] {
        let listed = service
            .list_operations(Request::new(pb::ListOperationsRequest {
                filter: HashMap::from([("state".into(), filter.into())]),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(listed.operations.len(), expected);
        for status in listed.operations {
            assert_eq!(status.state, pb::OperationState::Cancelled as i32);
        }
    }
}

/// Exercise ingress routing, including the canonical start and unsupported manifests.
#[tokio::test]
async fn default_overlap_stream_fallbacks_reach_completed_spool() {
    for reason in [
        "no_declared_size",
        "no_start_digest",
        "no_replay_capability",
        "canonical_start",
        "configured_serial",
        "empty_object",
        "no_caller_object_id",
        "below_overlap_min",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (_typed, mut state) = typed_state_with_spool(temp.path().to_path_buf(), 1024 * 1024);
        assert_eq!(
            state.append_staging_mode,
            remanence_state::AppendStagingMode::Overlap
        );
        state.spool_budget_bytes = Some(crate::write_owner::SPOOL_MAX_BYTES);
        if reason == "configured_serial" {
            state.append_staging_mode = remanence_state::AppendStagingMode::Serial;
        }
        let session_id = Uuid::new_v4();
        let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
        let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new_for_library(
            "LIB-A",
            changer_tx,
            HashMap::from([(1, drive_tx)]),
            Arc::new(HashMap::from([(
                1,
                std::sync::atomic::AtomicBool::new(false),
            )])),
        );
        pool.record_session(
            session_id,
            crate::write_owner::MountedSession {
                bay: 1,
                library_serial: "LIB-A".into(),
                barcode: None,
                home_slot: None,
                tape_uuid: [1; 16],
                drive_uuid: None,
            },
        );
        state.drive_pool = Some(pool);
        let payload = if reason == "empty_object" {
            Vec::new()
        } else {
            b"completed spool routing".to_vec()
        };
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let mut start = append_start_message(session_id, payload.len() as u64);
        if let Some(pb::append_object_message::Payload::Start(fields)) = start.payload.as_mut() {
            fields.expected_content_sha256 = Some(digest.to_vec());
            fields.source_replay_capability = pb::SourceReplayCapability::ReplayFromStart as i32;
            match reason {
                "no_caller_object_id" => fields.caller_object_id.clear(),
                "no_declared_size" => fields.declared_size_bytes = None,
                "no_start_digest" => fields.expected_content_sha256 = None,
                "no_replay_capability" => {
                    fields.source_replay_capability = pb::SourceReplayCapability::Unspecified as i32
                }
                _ => {}
            }
        }
        if reason == "canonical_start" {
            start.payload = Some(pb::append_object_message::Payload::CanonicalStart(
                pb::AppendCanonicalPlaintextObjectStart {
                    session_id: session_id.as_bytes().to_vec(),
                    declared_size_bytes: payload.len() as u64,
                    expected_plaintext_digest: Some(pb::Digest {
                        algorithm: "sha256".into(),
                        value: digest.to_vec(),
                    }),
                    source_replay_capability: pb::SourceReplayCapability::ReplayFromStart as i32,
                    expected_object_id: Uuid::new_v4().as_bytes().to_vec(),
                    expected_caller_object_id: "caller-object".into(),
                },
            ));
        }
        let expected_payload = payload.clone();
        let actor = tokio::spawn(async move {
            let crate::write_owner::DriveCommand::AppendFinish {
                source,
                input_kind,
                reply,
                ..
            } = drive_rx.recv().await.unwrap()
            else {
                panic!("append command");
            };
            let crate::WriteObjectSource::Spool {
                path,
                content_sha256,
                staging_reason,
                ..
            } = source
            else {
                panic!("completed spool required for {reason}");
            };
            assert_eq!(staging_reason, reason);
            assert_eq!(std::fs::read(&path).unwrap(), expected_payload);
            assert_eq!(content_sha256, digest);
            assert_eq!(
                input_kind == crate::WriteObjectInputKind::CanonicalPlaintextRemObject,
                reason == "canonical_start"
            );
            std::fs::remove_file(path).unwrap();
            reply
                .send(Ok(crate::write_owner::AppendFinishOutcome {
                    native_record: empty_actor_native_record(),
                    durable_receipt: Default::default(),
                    record: pb::ObjectRecord::default(),
                    replay: false,
                }))
                .unwrap();
        });
        let api = WriteSessionApi { state };
        api.append_object_stream(tokio_stream::iter(vec![
            Ok(start),
            Ok(append_chunk_message(session_id, payload)),
            Ok(append_finish_message(session_id, digest)),
        ]))
        .await
        .unwrap();
        actor.await.unwrap();
    }
}

/// Unsupported manifests and incorrect client hashes never reach the drive dispatcher.
#[tokio::test]
async fn spool_digest_mismatch_and_manifest_refuse_before_dispatch() {
    for reason in ["manifest", "start_mismatch", "finish_mismatch"] {
        let temp = tempfile::tempdir().unwrap();
        let (_typed, mut state) = typed_state_with_spool(temp.path().to_path_buf(), 1024);
        if reason != "manifest" {
            state.append_staging_mode = remanence_state::AppendStagingMode::Serial;
        }
        let session_id = Uuid::new_v4();
        let mut start = append_start_message(session_id, 3);
        if let Some(pb::append_object_message::Payload::Start(fields)) = start.payload.as_mut() {
            if reason == "manifest" {
                fields.body_format_manifest = Some(Vec::new());
            }
            if reason == "start_mismatch" {
                fields.expected_content_sha256 = Some(vec![0; 32]);
            }
        }
        // There is no drive pool: reaching dispatch would report an internal error.
        let api = WriteSessionApi { state };
        let error = api
            .append_object_stream(tokio_stream::iter(vec![
                Ok(start),
                Ok(append_chunk_message(session_id, b"abc".to_vec())),
                Ok(append_finish_message(session_id, [0; 32])),
            ]))
            .await
            .unwrap_err();
        assert_eq!(
            error.code(),
            if reason == "manifest" {
                tonic::Code::Unimplemented
            } else {
                tonic::Code::FailedPrecondition
            }
        );
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}

/// A refused sized reservation never polls payload or creates a spool.
#[tokio::test]
async fn overlap_reservation_refuses_before_payload_receive() {
    let temp = tempfile::tempdir().unwrap();
    let slab = crate::append_ring::APPEND_RING_SLAB_BYTES as u64;
    let (_typed, mut state) = typed_state_with_spool(temp.path().to_path_buf(), 4 * slab);
    state.append_staging_mode = remanence_state::AppendStagingMode::Overlap;
    state.append_ring_bytes = 8 * slab;
    state.append_overlap_min_bytes = slab;
    state.io_memory = crate::io_memory::IoMemoryReservation::new(2 * slab).unwrap();
    let held = slab - 1;
    let _occupied = state.io_memory.try_reserve(held).unwrap();
    let session_id = Uuid::new_v4();
    let mut start = append_start_message(session_id, slab + 1);
    if let Some(pb::append_object_message::Payload::Start(fields)) = start.payload.as_mut() {
        fields.expected_content_sha256 = Some(vec![0; 32]);
        fields.source_replay_capability = pb::SourceReplayCapability::ReplayFromStart as i32;
    }
    let mut first = Some(start);
    let stream = tokio_stream::StreamExt::map(tokio_stream::iter([(), ()]), move |_| {
        Ok(first
            .take()
            .expect("refusal must precede polling the first payload"))
    });
    let api = WriteSessionApi { state };
    let error = api.append_object_stream(stream).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::ResourceExhausted);
    assert!(error
        .message()
        .contains(&format!("reservation of {} bytes", 2 * slab)));
    assert!(error
        .message()
        .contains(&format!("io_memory_ceiling={} bytes", 2 * slab)));
    assert!(error.message().contains(&format!("held={held} bytes")));
    assert!(error.message().contains("restore reservoirs"));
    assert_eq!(api.state.io_memory.granted(), held);
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
}

/// An explicit checkpoint can deliver a ring receipt before the internal barrier runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b9_overlap_checkpoint_claim_survives_catalog_and_later_checkpoint_failure() {
    for destination in ["catalog", "session", "catalog_error", "checkpoint_error"] {
        let (_typed, mut state) = populated_state();
        let session_id = Uuid::new_v4();
        let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
        let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(2);
        let pool = crate::write_owner::DrivePool::new_for_library(
            "LIB-A",
            changer_tx,
            std::collections::HashMap::from([(1, drive_tx)]),
            Arc::new(std::collections::HashMap::from([(
                1,
                std::sync::atomic::AtomicBool::new(false),
            )])),
        );
        pool.record_session(
            session_id,
            crate::write_owner::MountedSession {
                bay: 1,
                library_serial: "LIB-A".into(),
                barcode: None,
                home_slot: None,
                tape_uuid: TAPE_UUID,
                drive_uuid: None,
            },
        );
        state.drive_pool = Some(pool);
        let slab = crate::append_ring::APPEND_RING_SLAB_BYTES;
        state.append_ring_bytes = slab as u64;
        state.append_overlap_min_bytes = slab as u64;
        let api = WriteSessionApi { state };
        let explicit_api = api.clone();
        let index_path = api.state.index_path.clone();
        let (append_seen_tx, append_seen_rx) = tokio::sync::oneshot::channel();
        let actor = tokio::spawn(async move {
            let crate::write_owner::DriveCommand::AppendFinish {
                source,
                reply: append_reply,
                ..
            } = drive_rx.recv().await.unwrap()
            else {
                panic!("append command")
            };
            let crate::WriteObjectSource::Streamed(streamed) = source else {
                panic!("ring source")
            };
            tokio::task::spawn_blocking(move || streamed.read_all_for_test())
                .await
                .unwrap()
                .unwrap();
            let record = pb::ObjectRecord {
                object_id: object_uuid().as_bytes().to_vec(),
                append_commit_info: Some(pb::AppendCommitInfo {
                    durability: pb::AppendDurability::Checkpointed as i32,
                    ..Default::default()
                }),
                ..Default::default()
            };
            append_seen_tx.send(()).unwrap();
            // Hold the append reply until the caller checkpoint is queued and
            // claims its receipt, so the internal checkpoint cannot win the race.
            let crate::write_owner::DriveCommand::Checkpoint { reply, trigger, .. } =
                drive_rx.recv().await.unwrap()
            else {
                panic!("explicit checkpoint")
            };
            assert_eq!(trigger, crate::write_owner::CheckpointTrigger::Explicit);
            reply
                .unwrap()
                .send(Ok(crate::write_owner::CheckpointActorReply {
                    session: pb::WriteSession::default(),
                    committed_objects: vec![record.clone()],
                }))
                .unwrap();
            if destination == "catalog_error" {
                std::fs::rename(index_path.as_ref(), index_path.with_extension("held")).unwrap();
                std::fs::create_dir(index_path.as_ref()).unwrap();
                assert!(remanence_state::CatalogReader::open(index_path.as_ref()).is_err());
            }
            let mut written = record.clone();
            written.append_commit_info.as_mut().unwrap().durability =
                pb::AppendDurability::Written as i32;
            append_reply
                .send(Ok(crate::write_owner::AppendFinishOutcome {
                    native_record: empty_actor_native_record(),
                    durable_receipt: Arc::new(std::sync::Mutex::new(Some(record.clone()))),
                    record: written,
                    replay: false,
                }))
                .unwrap();
            let crate::write_owner::DriveCommand::Checkpoint { reply, trigger, .. } =
                drive_rx.recv().await.unwrap()
            else {
                panic!("internal checkpoint")
            };
            assert_eq!(trigger, crate::write_owner::CheckpointTrigger::Append);
            let result = if destination == "checkpoint_error" {
                Err(tonic::Status::failed_precondition(
                    "injected internal checkpoint cause",
                ))
            } else {
                Ok(crate::write_owner::CheckpointActorReply {
                    session: pb::WriteSession {
                        checkpointed_objects: if destination == "session" {
                            vec![record]
                        } else {
                            vec![]
                        },
                        ..Default::default()
                    },
                    committed_objects: vec![],
                })
            };
            reply.unwrap().send(result).unwrap();
        });
        let payload = vec![0x6b; slab];
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let mut start = append_start_message(session_id, slab as u64);
        if let Some(pb::append_object_message::Payload::Start(fields)) = start.payload.as_mut() {
            fields.expected_content_sha256 = Some(digest.to_vec());
            fields.source_replay_capability = pb::SourceReplayCapability::ReplayFromStart as i32;
        }
        let append = tokio::spawn(async move {
            api.append_object_stream(tokio_stream::iter(vec![
                Ok(start),
                Ok(append_chunk_message(session_id, payload)),
                Ok(append_finish_message(session_id, digest)),
            ]))
            .await
        });
        append_seen_rx.await.unwrap();
        let claimed = crate::mount::checkpoint_write_session(
            &explicit_api.state,
            session_id,
            crate::write_owner::CheckpointTrigger::Explicit,
        )
        .await
        .unwrap();
        assert_eq!(
            claimed.committed_objects[0].object_id,
            object_uuid().as_bytes()
        );
        let response = tokio::time::timeout(Duration::from_secs(5), append)
            .await
            .unwrap()
            .unwrap();
        {
            let record = response.unwrap().into_inner();
            assert_eq!(record.object_id, object_uuid().as_bytes());
            assert_eq!(
                record.append_commit_info.unwrap().durability,
                pb::AppendDurability::Checkpointed as i32
            );
        }
        actor.await.unwrap();
    }
}

/// Scoped startup preserves fencing; absent scope retains the original refusal.
#[test]
fn startup_fence_scope_and_readiness_recovery() {
    let (_index_typed, mut index) = typed_index();
    let endpoint = remanence_state::DriveKey::new("LIB-A", 1);
    let fence = index
        .record_tape_io_fence_at_endpoint(
            remanence_state::TapeIoFenceInput {
                tape_uuid: [0; 16],
                barcode: None,
                reason: "transfer_error".into(),
                evidence_json: None,
            },
            Some(&endpoint),
        )
        .unwrap();
    reject_active_tape_io_fences_on_startup(&index).unwrap();
    let record = media_readiness_record(Uuid::new_v4(), "LIB-A", 1, "drive", "tape");
    let before = index.list_active_media_readiness_operations(None).unwrap();
    // No drive handle exists: reaching the old recovery branch writes an unresolved transition.
    let count = reconcile_library_media_readiness_records_on_startup(
        &mut index,
        &test_library("LIB-A"),
        &mut [],
        vec![record],
    )
    .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        index
            .list_active_media_readiness_operations(None)
            .unwrap()
            .len(),
        before.len()
    );
    assert!(ensure_media_readiness_admitted(
        &index,
        index.library_runtime().as_ref(),
        "open",
        "LIB-A",
        Some(1),
        None,
        false
    )
    .is_err());
    index
        .release_tape_io_fence(&fence.quarantine_id, "checked")
        .unwrap();
    ensure_media_readiness_admitted(
        &index,
        index.library_runtime().as_ref(),
        "open",
        "LIB-A",
        Some(1),
        None,
        false,
    )
    .unwrap();
    let unscoped = index
        .record_tape_io_fence(remanence_state::TapeIoFenceInput {
            tape_uuid: [0; 16],
            barcode: None,
            reason: "unknown".into(),
            evidence_json: None,
        })
        .unwrap();
    let error = reject_active_tape_io_fences_on_startup(&index).unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error
        .message()
        .starts_with("startup blocked by active tape-I/O fence"));
    assert!(error.message().contains(&unscoped.quarantine_id));
}

/// A production state/daemon restart fences only the tape whose native source disappeared.
#[tokio::test]
async fn startup_fences_only_the_tape_below_its_projection_mark() {
    let mut root =
        TypedRoot::open_with_tapes(&[([0x51; 16], "FLOOR51L9"), ([0x52; 16], "FLOOR52L9")]);
    for id in [[0x51; 16], [0x52; 16]] {
        l1a_api_native(&root, id, false);
    }
    let paths = root.paths().clone();
    let config = root.config();
    root.release();
    std::fs::remove_file(
        paths
            .journal_dir
            .join("tapes")
            .join(format!("{}.remtape", Uuid::from_bytes([0x51; 16]).simple())),
    )
    .unwrap();
    let state = StateHandle::open_with_config(paths, config.clone()).unwrap();
    let api = ApiState::new_with_config(state.projection_client(), &config).unwrap();
    let lost = active_fences_for(state.catalog(), [0x51; 16]);
    assert_eq!(lost.len(), 1);
    assert_eq!(lost[0].reason, "native_log_behind_projection");
    assert!(active_fences_for(state.catalog(), [0x52; 16]).is_empty());
    state.library_runtime().catch_up().unwrap();
    drop(api);
}

/// Publish a real native source and return the sequence-one prefix for destructive restart tests.
fn l1a_api_native(root: &TypedRoot, id: [u8; 16], long: bool) -> Vec<u8> {
    use remanence_state::authority::TapeAuthorityView;
    let paths = root.paths();
    let authority = remanence_state::TapeAuthority::open(
        paths.journal_dir.join("tapes"),
        id,
        &paths.sqlite_path,
    )
    .unwrap();
    let mut owner = authority.acquire_exclusive().unwrap();
    owner
        .publish_initialized(
            262144,
            None,
            remanence_state::tape_log::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .unwrap();
    let prefix = std::fs::read(
        paths
            .journal_dir
            .join("tapes")
            .join(format!("{}.remtape", Uuid::from_bytes(id).simple())),
    )
    .unwrap();
    let time = if long {
        format!("2026-11-11T00:00:00.{}Z", "1".repeat(9))
    } else {
        "2026-11-11T00:00:00Z".into()
    };
    owner
        .open_session(
            id,
            time.clone(),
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
    owner
        .end_session(
            id,
            time,
            remanence_state::tape_log::SessionEndReason::CleanClose,
            None,
            std::iter::empty(),
        )
        .unwrap();
    let runtime = root.runtime.as_ref().unwrap();
    runtime.refresh_native(&owner.freeze().unwrap()).unwrap();
    runtime.catch_up().unwrap();
    prefix
}

/// Daemon startup and later catch-up both tolerate each fenced projection failure mode.
#[tokio::test]
async fn l1a_daemon_starts_for_short_rewritten_and_short_bytes() {
    for fault in ["behind", "digest_mismatch", "short_bytes"] {
        let id = [0x51; 16];
        let mut root = TypedRoot::open_with_tapes(&[(id, "FLOOR51L9")]);
        let prefix = l1a_api_native(&root, id, fault == "short_bytes");
        let paths = root.paths().clone();
        let config = root.config();
        root.release();
        let path = paths
            .journal_dir
            .join("tapes")
            .join(format!("{}.remtape", Uuid::from_bytes(id).simple()));
        std::fs::write(path, prefix).unwrap();
        if fault != "behind" {
            let authority =
                remanence_state::TapeAuthority::open_fixture(paths.journal_dir.join("tapes"), id)
                    .unwrap();
            let mut owner = authority.acquire_exclusive().unwrap();
            owner
                .open_session(
                    [0x91; 16],
                    "2026-11-11T00:00:00Z".into(),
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
            owner
                .end_session(
                    [0x91; 16],
                    "2026-11-11T00:00:00Z".into(),
                    remanence_state::tape_log::SessionEndReason::CleanClose,
                    None,
                    std::iter::empty(),
                )
                .unwrap();
        }
        let state = StateHandle::open_with_config(paths, config.clone()).unwrap();
        assert_eq!(
            state
                .library_runtime()
                .take_projection_measurement()
                .1
                .len(),
            0
        );
        let api = ApiState::new_with_config(state.projection_client(), &config).unwrap();
        let fences = active_fences_for(state.catalog(), id);
        assert_eq!(fences.len(), 1);
        assert_eq!(fences[0].reason, "native_log_behind_projection");
        assert_eq!(state.catalog().projected_through_sequence(id).unwrap(), 3);
        assert_eq!(
            state
                .catalog()
                .session_state(Uuid::from_bytes(id))
                .unwrap()
                .as_deref(),
            Some("closed")
        );
        state.library_runtime().catch_up().unwrap();
        assert_eq!(
            state
                .library_runtime()
                .take_projection_measurement()
                .1
                .len(),
            0
        );
        drop(api);
    }
}

/// Active fences of one tape, oldest first.
fn active_fences_for(
    index: &CatalogIndex,
    id: [u8; 16],
) -> Vec<remanence_state::TapeIoFenceRecord> {
    let mut fences: Vec<_> = index
        .list_active_tape_io_fences()
        .unwrap()
        .into_iter()
        .filter(|fence| fence.tape_uuid.as_slice() == id)
        .collect();
    fences.sort_by_key(|fence| fence.fence_id);
    fences
}

/// A retired tape's leftover mark does not fence its archived log.
#[test]
fn retired_tape_mark_does_not_fence_its_archived_log() {
    // A typed retirement preserves the nonzero native floor across archival and reopen.
    use remanence_state::library_log as lib;
    let id = [0x5a; 16];
    let mut root = TypedRoot::open_with_tapes(&[(id, "FLOOR5AL9")]);
    assert!(root
        .catalog()
        .write_handle()
        .get_tape(&id)
        .unwrap()
        .is_some());
    assert_eq!(
        root.catalog()
            .write_handle()
            .projected_through_sequence(id)
            .unwrap(),
        0
    );
    l1a_api_native(&root, id, false);
    assert_eq!(
        root.catalog()
            .write_handle()
            .projected_through_sequence(id)
            .unwrap(),
        3
    );
    let paths = root.paths().clone();
    let config = root.config();
    let library_uuid = root.library_uuid;
    let tapes = paths.journal_dir.join("tapes");
    root.release();
    let mut state = StateHandle::open_with_config(paths.clone(), config.clone()).unwrap();
    let retirement = state
        .retire_tape(remanence_state::RetireTapeInput {
            tape_uuid: id,
            reason: "recycled".into(),
        })
        .unwrap();
    assert!(retirement.newly_retired);
    assert_eq!(retirement.released_voltag.as_deref(), Some("FLOOR5AL9"));
    assert_eq!(retirement.instances_marked_missing, 0);
    assert_eq!(
        state.catalog().get_tape(&id).unwrap().unwrap().state,
        "retired"
    );
    assert_eq!(state.catalog().projected_through_sequence(id).unwrap(), 3);
    drop(state);
    let h0 = t1_checked_received(&paths, library_uuid);

    let state = StateHandle::open_with_config(paths.clone(), config.clone()).unwrap();
    let mut index = state.write_handle();
    assert!(index.projected_through_sequence(id).unwrap() > 0);
    assert_eq!(index.projected_through_sequence(id).unwrap(), 3);
    let path = tapes.join(format!("{}.remtape", Uuid::from_bytes(id).simple()));
    std::fs::rename(&path, root._root.path().join("archived.remtape")).unwrap();
    let replay = replay_checkpoint_journal_projections(&mut index, &tapes);
    replay.unwrap();
    assert!(active_fences_for(&index, id).is_empty());
    assert_eq!(index.projected_through_sequence(id).unwrap(), 3);
    drop(index);
    drop(state);
    let h1 = t1_checked_received(&paths, library_uuid);

    // Fresh open runs native-floor detection, which warm catch-up alone does not.
    let fresh = StateHandle::open_with_config(paths.clone(), config);
    let fresh = fresh.unwrap();
    assert_eq!(
        fresh.catalog().get_tape(&id).unwrap().unwrap().state,
        "retired"
    );
    assert!(fresh.catalog().projected_through_sequence(id).unwrap() > 0);
    assert_eq!(fresh.catalog().projected_through_sequence(id).unwrap(), 3);
    assert!(active_fences_for(fresh.catalog(), id).is_empty());
    drop(fresh);
    let h2 = t1_checked_received(&paths, library_uuid);
    assert_eq!(h0, h1);
    assert_eq!(h1, h2);
    for history in [&h0, &h1, &h2] {
        assert_eq!(
            history
                .iter()
                .filter(|(record, _)| record.tag() == lib::Tag::FenceRaised)
                .count(),
            0
        );
    }
}

#[test]
fn startup_checkpoint_replay_leaves_fenced_journal_untouched() {
    // A warm runtime skips damaged native bytes under the fence raised while they were healthy.
    use crate::write_owner::{TerminalAuthority, TerminalWriteConfig};
    use remanence_state::library_log as lib;
    let tape = [0x52; 16];
    let mut root = TypedRoot::open_with_tapes(&[(tape, "FLOOR52L9")]);
    l1a_api_native(&root, tape, false);
    let paths = root.paths().clone();
    let checkpoints = paths.journal_dir.join("tapes");
    let runtime = root.runtime.as_ref().unwrap().clone();
    let mut index = root.catalog().write_handle();
    assert_eq!(index.projected_through_sequence(tape).unwrap(), 3);
    let healthy = runtime.current_native_reference(tape).unwrap().unwrap();
    assert_eq!(healthy.sequence, 3);
    let terminal = TerminalWriteConfig {
        authority: TerminalAuthority::Typed(runtime.clone()),
        io_memory: crate::io_memory::IoMemoryReservation::new(1024).unwrap(),
        mounted_endpoint: None,
        checkpoint_journal_dir: checkpoints.clone(),
    };
    let fence = crate::write_owner::raise_tape_io_fence(
        &mut index,
        &terminal,
        remanence_state::TapeIoFenceInput {
            tape_uuid: tape,
            barcode: None,
            reason: "checkpoint_barrier_failed".into(),
            evidence_json: None,
        },
        None,
        None,
    )
    .unwrap();
    let sequence = fence
        .quarantine_id
        .strip_prefix("library:")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let raised = runtime
        .active_fence(sequence)
        .expect("typed fence is active before damage");
    assert_eq!(raised.cause, lib::FenceCause::CheckpointBarrierFailed);
    assert_eq!(raised.at, Some(healthy));
    runtime.catch_up().unwrap();
    let authority =
        remanence_state::TapeAuthority::open(&checkpoints, tape, &paths.sqlite_path).unwrap();
    let evidence = remanence_state::authority::fixtures::damage_authority(authority).unwrap();
    let entries = remanence_state::TapeAuthority::list_entries(&checkpoints).unwrap();
    assert_eq!(entries.len(), 1);
    let fences_before = active_fences_for(&index, tape);
    assert_eq!(fences_before, vec![fence.clone()]);
    let replay = replay_checkpoint_journal_projections(&mut index, &checkpoints);
    replay.unwrap();
    assert!(evidence.is_unchanged().unwrap());
    assert_eq!(active_fences_for(&index, tape), fences_before);
    drop(evidence);
    drop(terminal);
    drop(runtime);
    drop(index);
    root.release();
    let received = t1_checked_received(&paths, root.library_uuid);
    let received_fences: Vec<_> = received
        .iter()
        .filter(|(record, _)| record.tag() == lib::Tag::FenceRaised)
        .collect();
    assert_eq!(received_fences.len(), 1);
    assert_eq!(received_fences[0].1.sequence, sequence);
}

/// The typed release RPC validates requests, preserves evidence, refreshes tape admission,
/// and refuses to release drive fences.
#[tokio::test]
async fn release_fence_rpc_and_live_admission() {
    use pb::{daemon_server::Daemon, library_service_server::LibraryService};
    use remanence_state::{library_log as lib, library_runtime::DriveDataRefusal};

    let typed = TypedRoot::open_with_tapes(&[(POOL_WRITE_TAPE_UUID, "RMN004L9")]);
    {
        let mut index = typed.catalog().write_handle();
        project_pool(&mut index, "camera.copy-a");
        index
            .project_tape_pool_membership(POOL_WRITE_TAPE_UUID, "camera.copy-a")
            .unwrap();
    }
    let runtime = typed.catalog().library_runtime().unwrap();
    let tape = runtime.tape_state(POOL_WRITE_TAPE_UUID).unwrap().tape;
    let fence = runtime
        .append(|a, v| {
            a.fence_raised(
                lib::FenceRaised {
                    detail: lib::Bounded(vec![]),
                    kind: lib::FenceKind::Write,
                    scope: lib::FenceScope::Tape(tape),
                    cause: lib::FenceCause::PositionDrift,
                    evidence: None,
                    at: None,
                    operation: None,
                },
                lib::AuditActor::System,
                lib::SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
    let fence_id = format!("library:{}", fence.sequence);
    let state = ApiState::new(typed.catalog());
    let daemon = state.daemon_service();
    let library = state.library_service();
    let request = |id: &str, ack: &str| {
        tonic::Request::new(pb::ReleaseTapeIoFenceRequest {
            force: false,
            quarantine_id: id.into(),
            acknowledgment: ack.into(),
        })
    };
    assert_eq!(
        library
            .release_tape_io_fence(request("library:18446744073709551615", "checked"))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    let legacy_id = library
        .release_tape_io_fence(request("missing", "checked"))
        .await
        .unwrap_err();
    assert_eq!(legacy_id.code(), tonic::Code::FailedPrecondition);
    assert!(legacy_id
        .message()
        .contains("fence has no typed library source identity"));
    assert_eq!(
        library
            .release_tape_io_fence(request(&fence_id, " "))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument
    );
    let mut denied = request(&fence_id, "checked");
    denied
        .metadata_mut()
        .insert("x-remanence-role", "readonly".parse().unwrap());
    assert_eq!(
        library
            .release_tape_io_fence(denied)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert!(state
        .index()
        .unwrap()
        .tape_io_is_fenced(Some(&POOL_WRITE_TAPE_UUID), None, None)
        .unwrap());
    assert_eq!(
        daemon
            .health(tonic::Request::new(()))
            .await
            .unwrap()
            .into_inner()
            .active_tape_io_fence_count,
        1
    );
    let first = library
        .release_tape_io_fence(request(&fence_id, "verified"))
        .await
        .unwrap()
        .into_inner();
    let second = library
        .release_tape_io_fence(request(&fence_id, "changed"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(first, second);
    assert!(!state
        .index()
        .unwrap()
        .tape_io_is_fenced(Some(&POOL_WRITE_TAPE_UUID), None, None)
        .unwrap());
    assert_eq!(
        daemon
            .health(tonic::Request::new(()))
            .await
            .unwrap()
            .into_inner()
            .active_tape_io_fence_count,
        0
    );
    let endpoint = remanence_state::DriveKey::new("LIB", 1);
    let drive_fence = runtime
        .append(|a, v| {
            a.fence_raised(
                lib::FenceRaised {
                    detail: lib::Bounded(vec![]),
                    kind: lib::FenceKind::DriveFault,
                    scope: lib::FenceScope::Drive(lib::DriveKey::Bay(lib::Bay {
                        library_serial: "LIB".into(),
                        bay: 1,
                    })),
                    cause: lib::FenceCause::TransferError,
                    evidence: None,
                    at: None,
                    operation: None,
                },
                lib::AuditActor::System,
                lib::SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
    assert!(matches!(
        runtime.admit_drive_data(
            &endpoint,
            remanence_state::library_runtime::RefusalSubject::Tape(None),
            lib::AuditActor::System,
        ),
        Err(DriveDataRefusal::Fenced(f))
            if f.fence == drive_fence.sequence && f.cause == lib::FenceCause::TransferError
    ));
    let refused = library
        .release_tape_io_fence(request(
            &format!("library:{}", drive_fence.sequence),
            "drive checked",
        ))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    assert!(refused.message().contains("fence is not tape-scoped"));
    assert!(runtime.active_fence(drive_fence.sequence).is_some());
    assert!(matches!(
        runtime.admit_drive_data(
            &endpoint,
            remanence_state::library_runtime::RefusalSubject::Tape(None),
            lib::AuditActor::System,
        ),
        Err(DriveDataRefusal::Fenced(f))
            if f.fence == drive_fence.sequence && f.cause == lib::FenceCause::TransferError
    ));
}

/// The RPC names the standalone release route without appending or clearing the hold.
#[tokio::test]
async fn release_fence_rpc_names_a_standalone_hold() {
    use pb::library_service_server::LibraryService;
    use remanence_state::library_log as lib;

    let typed = TypedRoot::open();
    let runtime = typed.catalog().library_runtime().unwrap();
    let sequence = runtime
        .append(|a, v| {
            a.fence_raised(
                lib::FenceRaised {
                    kind: lib::FenceKind::DriveFault,
                    scope: lib::FenceScope::Drive(lib::DriveKey::Standalone(lib::Standalone {
                        drive_serial: "HOLD-RPC".into(),
                    })),
                    cause: lib::FenceCause::TransferError,
                    evidence: None,
                    at: None,
                    operation: None,
                    detail: lib::Bounded(vec![]),
                },
                lib::AuditActor::System,
                lib::SourceLayer::Layer4,
                v,
            )
        })
        .unwrap()
        .sequence;
    let bytes = || -> u64 {
        std::fs::read_dir(&typed.paths().audit_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "remlib"))
            .map(|path| std::fs::metadata(path).unwrap().len())
            .sum()
    };
    let state = ApiState::new(typed.catalog());
    let before = bytes();
    let error = state
        .library_service()
        .release_tape_io_fence(tonic::Request::new(pb::ReleaseTapeIoFenceRequest {
            quarantine_id: format!("library:{sequence}"),
            acknowledgment: "drive checked".into(),
            force: false,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    let expected = format!("fence library:{sequence} holds standalone drive HOLD-RPC; stop the daemon and run `rem tape quarantine release library:{sequence} --device PATH --allow-device HOLD-RPC --ack TEXT` as a standalone command");
    assert!(error.message().contains(&expected), "{error}");
    assert_eq!(bytes(), before);
    assert!(runtime.active_fence(sequence).is_some());
}

/// Startup logs one warning per scoped fence and rejects malformed endpoint evidence.
#[test]
fn startup_reports_each_fence_and_refuses_malformed_scope() {
    let (_index_typed, mut index) = typed_index();
    for (tape, barcode, endpoint) in [
        ([1; 16], None, None),
        ([0; 16], Some("LABEL".to_string()), None),
        (
            [0; 16],
            None,
            Some(remanence_state::DriveKey::new("LIB", 1)),
        ),
    ] {
        index
            .record_tape_io_fence_at_endpoint(
                remanence_state::TapeIoFenceInput {
                    tape_uuid: tape,
                    barcode,
                    reason: "transfer_error".into(),
                    evidence_json: None,
                },
                endpoint.as_ref(),
            )
            .unwrap();
    }
    let warnings = capture_warnings(|| reject_active_tape_io_fences_on_startup(&index).unwrap());
    assert_eq!(warnings.len(), 3);
    rusqlite::Connection::open(index.path()).unwrap().execute(
        "update tape_io_fences set endpoint_key = 'unparseable-endpoint' where endpoint_key is not null", [],
    ).unwrap();
    let error = reject_active_tape_io_fences_on_startup(&index).unwrap_err();
    assert!(error
        .message()
        .contains("startup blocked by active tape-I/O fence"));
}

/// Caller ids resolve within a pool and never select the oldest cross-pool match.
#[tokio::test]
async fn catalog_caller_id_requires_pool_when_two_pools_hold_it() {
    let (_typed, state) = populated_state();
    let service = state.catalog_service();
    let mut index = state.catalog.write_handle();
    index
        .upsert_tape_pool_projection(remanence_state::TapePoolProjectionInput {
            pool_id: "copy-b".into(),
            display_name: None,
            copy_class: None,
            content_class: None,
            created_at_utc: None,
        })
        .unwrap();
    let original = index
        .get_native_object(&object_uuid().to_string())
        .unwrap()
        .unwrap();
    index
        .provision_tape(remanence_state::ProvisionTapeInput {
            tape_uuid: [99; 16],
            voltag: "COPYB".into(),
            block_size: 4096,
            parity: remanence_parity::ParityConfig::None,
            force: false,
        })
        .unwrap();
    index
        .project_tape_pool_membership([99; 16], "copy-b")
        .unwrap();
    let other = Uuid::from_u128(99);
    index
        .upsert_native_object_projection(
            remanence_state::NativeObjectProjectionInput {
                object_id: other.to_string(),
                caller_object_id: original.caller_object_id.clone(),
                body_format: original.body_format.clone(),
                logical_size_bytes: original.logical_size_bytes,
                content_hash: original.content_hash.clone(),
                metadata_hash: original.metadata_hash.clone(),
                created_at_utc: None,
            },
            &[remanence_state::NativeObjectInstanceProjectionInput {
                object_id: other.to_string(),
                tape_uuid: [99; 16],
                tape_file_number: 1,
                first_body_lba: 0,
                first_parity_data_ordinal: None,
                protected_until_ordinal: None,
                status: "committed".into(),
                representation: "plaintext".into(),
                recipient_epoch_ids: None,
                metadata_frame_len: None,
                plaintext_digest: None,
                stored_digest: None,
            }],
        )
        .unwrap();
    for (pool, expected) in [("camera.copy-a", object_uuid()), ("copy-b", other)] {
        let record = pb::catalog_server::Catalog::get_object(
            &service,
            Request::new(pb::GetObjectRequest {
                pool_id: pool.into(),
                key: Some(pb::get_object_request::Key::CallerObjectId(
                    "caller-1".into(),
                )),
            }),
        )
        .await
        .unwrap()
        .into_inner();
        assert_eq!(record.object_id, expected.as_bytes());
        let copies = pb::catalog_server::Catalog::find_object_copies(
            &service,
            Request::new(pb::FindObjectCopiesRequest {
                pool_id: pool.into(),
                key: Some(pb::find_object_copies_request::Key::CallerObjectId(
                    "caller-1".into(),
                )),
            }),
        )
        .await
        .unwrap()
        .into_inner();
        assert!(copies.copies.iter().all(|copy| copy.pool_id == pool));
    }
    for pool in ["", "missing"] {
        let error = pb::catalog_server::Catalog::get_object(
            &service,
            Request::new(pb::GetObjectRequest {
                pool_id: pool.into(),
                key: Some(pb::get_object_request::Key::CallerObjectId(
                    "caller-1".into(),
                )),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.code(),
            if pool.is_empty() {
                tonic::Code::FailedPrecondition
            } else {
                tonic::Code::NotFound
            }
        );
        if pool.is_empty() {
            assert!(error.message().contains("camera.copy-a, copy-b"));
        }
    }
}

/// Compare live fences with the typed rebuild after all caller-owned handles are released.
/// The catalog is disposable; library records must remain identical through three rebuilds.
pub(crate) fn assert_fences_survive_empty_rebuild(
    paths: &remanence_state::StatePaths,
    config: remanence_state::RemConfig,
    library_uuid: [u8; 16],
    expected: &[remanence_state::TapeIoFenceRecord],
) -> Vec<(u64, remanence_state::library_log::Record)> {
    use remanence_state::library_log::{native_view::NativeTapeView, store, Tag};

    /// Retain source sequences, retrying only competing-owner failures as TypedRoot does.
    fn records(
        paths: &remanence_state::StatePaths,
        library_uuid: [u8; 16],
    ) -> Vec<(u64, remanence_state::library_log::Record)> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let attempt = (|| {
                let view =
                    NativeTapeView::probe(&paths.journal_dir.join("tapes"), &paths.sqlite_path)
                        .map_err(|error| match error {
                            remanence_state::tape_log::store::StoreError::Locked(errno)
                                if errno == nix::errno::Errno::EWOULDBLOCK =>
                            {
                                ChainRead::Busy(errno)
                            }
                            other => {
                                ChainRead::Failed(format!("probe the native tape logs: {other:?}"))
                            }
                        })?;
                let mut records = Vec::new();
                store::replay_observed(&paths.audit_dir, library_uuid, &view, &mut |applied| {
                    records.push((applied.sequence(), applied.record().clone()));
                    Ok(())
                })
                .map_err(|error| match error {
                    store::StoreError::Locked(errno) if errno == nix::errno::Errno::EWOULDBLOCK => {
                        ChainRead::Busy(errno)
                    }
                    other => ChainRead::Failed(format!("replay the library log: {other:?}")),
                })?;
                Ok::<_, ChainRead>(records)
            })();
            match attempt {
                Ok(records) => return records,
                Err(ChainRead::Busy(_)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(ChainRead::Busy(errno)) => panic!(
                    "the library log was still locked ({errno}) 5 s after the test dropped its \
                     states: a clone of the runtime outlived them"
                ),
                Err(ChainRead::Failed(message)) => panic!("{message}"),
            }
        }
    }

    assert!(
        !expected.is_empty(),
        "the caller must exercise its fence path"
    );
    let before_records = records(paths, library_uuid);
    for suffix in ["", "-wal", "-shm"] {
        let path = std::path::PathBuf::from(format!("{}{suffix}", paths.sqlite_path.display()));
        match std::fs::remove_file(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => panic!("remove disposable SQLite file {}: {error}", path.display()),
        }
    }
    let mut rebuilt =
        remanence_state::StateHandle::open_with_config(paths.clone(), config).unwrap();
    rebuilt.rebuild_projection_from_tape_logs().unwrap();
    assert_eq!(
        rebuilt
            .catalog()
            .list_active_tape_io_fences()
            .unwrap()
            .len(),
        expected.len()
    );
    for fence in expected {
        let mut actual = rebuilt
            .catalog()
            .tape_io_fence_by_quarantine_id(&fence.quarantine_id)
            .unwrap()
            .unwrap();
        actual.fence_id = fence.fence_id;
        assert_eq!(&actual, fence);
        let sequence: u64 = fence
            .quarantine_id
            .strip_prefix("library:")
            .expect("typed fence source")
            .parse()
            .unwrap();
        let named: Vec<_> = before_records
            .iter()
            .filter(|(at, _)| *at == sequence)
            .collect();
        assert_eq!(named.len(), 1, "one record at {sequence}");
        assert_eq!(named[0].1.tag(), Tag::FenceRaised);
        eprintln!(
            "rebuilt fence: reason={} quarantine_id={} sequence={sequence}",
            fence.reason, fence.quarantine_id
        );
    }
    let before = rebuilt.catalog().list_active_tape_io_fences().unwrap();
    for _ in 0..2 {
        rebuilt.rebuild_projection_from_tape_logs().unwrap();
        assert_eq!(
            rebuilt.catalog().list_active_tape_io_fences().unwrap(),
            before
        );
    }
    drop(rebuilt);
    assert_eq!(records(paths, library_uuid), before_records);
    before_records
}

/// Native actor data is irrelevant to these synthetic RPC delivery tests.
fn empty_actor_native_record() -> crate::PoolWriteObjectRecord {
    crate::PoolWriteObjectRecord {
        object_id: [0; 16],
        caller_object_id: String::new(),
        content_sha256: [0; 32],
        logical_size_bytes: 0,
        body_format: String::new(),
        created_at_utc: String::new(),
        copies: Vec::new(),
    }
}

/// Count the durable native seal itself, independently of catalog and audit rows.
pub(crate) fn assert_one_native_seal(directory: &Path, tape_uuid: [u8; 16]) {
    use remanence_state::tape_log::{codec::Decoder, store::Header, Record};
    let path = remanence_state::TapeAuthority::list_entries(directory)
        .unwrap()
        .into_iter()
        .find(|path| remanence_state::TapeAuthority::entry_tape_uuid(path).unwrap() == tape_uuid)
        .expect("native tape log");
    let mut file = std::fs::File::open(path).unwrap();
    Header::decode(&mut file, tape_uuid).unwrap();
    let offset = std::io::Seek::stream_position(&mut file).unwrap();
    let mut decoder = Decoder::at(file, 1, offset);
    let mut seals = 0;
    while let Some(frame) = decoder.next_frame().unwrap() {
        if matches!(frame.record, Record::Sealed { .. }) {
            seals += 1;
        }
    }
    assert_eq!(
        seals, 1,
        "one native seal across retries and startup replay"
    );
}

/// One operation event as the library log recorded it.
#[derive(Debug)]
pub(crate) struct ChainEvent {
    pub(crate) kind: remanence_state::library_log::OperationKind,
    pub(crate) event: remanence_state::library_log::OperationEvent,
    pub(crate) actor: AuditActor,
}

/// A library runtime over a fresh state root, with the catalog that projects it.
/// The library log is exclusively locked while any clone of the runtime is alive, so
/// `records` and `operation_chain` are called only after every state built from this fixture is dropped.
pub(crate) struct TypedRoot {
    paths: remanence_state::StatePaths,
    library_uuid: [u8; 16],
    runtime: Option<remanence_state::library_runtime::LibraryRuntime>,
    catalog: Option<remanence_state::ProjectionClient>,
    _root: tempfile::TempDir,
}

impl TypedRoot {
    pub(crate) fn open() -> Self {
        Self::open_with_tapes(&[])
    }

    /// A root whose library log already holds a Reprovision for each `(tape_uuid, label)`. The
    /// tapes are provisioned with Changer provenance and label-derived media evidence,
    /// before the runtime opens, so a typed write fence can name them.
    pub(crate) fn open_with_tapes(tapes: &[([u8; 16], &str)]) -> Self {
        Self::open_with_tape_inputs(tapes.iter().map(|(tape_uuid, label)| {
            (
                ProvisionTapeInput {
                    tape_uuid: *tape_uuid,
                    voltag: (*label).into(),
                    block_size: 256 * 1024,
                    parity: ParityConfig::None,
                    force: false,
                },
                remanence_state::LabelProvenance::Changer,
                remanence_state::MediaObservation::label_hint(label),
            )
        }))
    }

    /// Provision each tape's geometry, label provenance and media evidence through typed authority
    /// before opening the runtime.
    pub(crate) fn open_with_tape_inputs(
        tapes: impl IntoIterator<
            Item = (
                ProvisionTapeInput,
                remanence_state::LabelProvenance,
                Option<remanence_state::MediaObservation>,
            ),
        >,
    ) -> Self {
        let tapes: Vec<_> = tapes.into_iter().collect();
        let root = tempfile::tempdir().unwrap();
        let paths = remanence_state::StatePaths {
            config_path: root.path().join("config"),
            state_dir: root.path().join("state"),
            audit_dir: root.path().join("library"),
            journal_dir: root.path().join("native"),
            sqlite_path: root.path().join("catalog.sqlite"),
            tape_cache_dir: root.path().join("cache"),
            calibration_dir: root.path().join("calibration"),
        };
        if !tapes.is_empty() {
            let config = Self::config_for(root.path());
            let mut state =
                remanence_state::StateHandle::open_with_config(paths.clone(), config).unwrap();
            for (tape, provenance, observation) in tapes {
                state
                    .provision_tape_with_media(tape, provenance, observation)
                    .unwrap();
            }
        }
        let runtime = remanence_state::library_runtime::LibraryRuntime::open(
            &paths,
            true,
            Arc::new(remanence_state::StateLockGuard::acquire(&paths.state_dir).unwrap()),
        )
        .unwrap();
        let catalog = remanence_state::projector::open(&paths.sqlite_path)
            .unwrap()
            .with_library_runtime(runtime.clone());
        Self {
            library_uuid: runtime.manifest().library_uuid(),
            paths,
            runtime: Some(runtime),
            catalog: Some(catalog),
            _root: root,
        }
    }

    pub(crate) fn catalog(&self) -> remanence_state::ProjectionClient {
        self.catalog.clone().expect("fixture still open")
    }

    /// The state paths of this root.
    pub(crate) fn paths(&self) -> &remanence_state::StatePaths {
        &self.paths
    }

    /// The daemon configuration whose paths are this root's, with no library or pool.
    pub(crate) fn config(&self) -> remanence_state::RemConfig {
        Self::config_for(self._root.path())
    }

    fn config_for(root: &Path) -> remanence_state::RemConfig {
        remanence_state::parse_config_toml(&format!(
            r#"
[daemon]
state_dir = "{0}/state"
default_idle_timeout_seconds = 1800
io_memory_ceiling = "64 MiB"
append_ring_bytes = "16 MiB"
[tape_io]
read_reservoir_bytes = "16 MiB"
[journal]
dir = "{0}/native"
require_trusted_volume = false
[audit]
dir = "{0}/library"
fsync = true
[index]
sqlite_path = "{0}/catalog.sqlite"
[cache]
tape_catalog_dir = "{0}/cache"
"#,
            root.display()
        ))
        .unwrap()
    }

    /// Drop the fixture's own catalog and runtime handles. The state lock is free again once
    /// every other clone of the runtime is gone too.
    pub(crate) fn release(&mut self) {
        self.catalog = None;
        self.runtime = None;
    }

    /// Service state over this runtime. The legacy audit directory is created up front, so
    /// `assert_no_legacy_audit_records` checks a directory that exists and must stay empty.
    pub(crate) fn api_state(&self) -> ApiState {
        let state = ApiState::new(self.catalog());
        std::fs::create_dir_all(state.audit_dir.as_ref()).unwrap();
        state
    }

    /// Release the fixture's own handles, then read every typed record of `operation` back
    /// from the library log in sequence order.
    pub(crate) async fn operation_chain(&mut self, operation: Uuid) -> Vec<ChainEvent> {
        self.records(|record| {
            let value = record.operation_recorded()?;
            (value.operation == *operation.as_bytes()).then(|| ChainEvent {
                kind: value.kind,
                event: value.event.clone(),
                actor: record.envelope.actor.clone(),
            })
        })
        .await
    }

    /// Release the fixture's own handles, then collect `pick` over every typed record of the
    /// library log in sequence order. A state built from this fixture may still be finishing
    /// its last poll on another thread, so a read refused because a competing owner holds the
    /// log is retried every 10 ms for up to 5 s. Any other error fails at once.
    pub(crate) async fn records<T>(
        &mut self,
        mut pick: impl FnMut(&remanence_state::library_log::Record) -> Option<T>,
    ) -> Vec<T> {
        self.release();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match self.read_records(&mut pick) {
                Ok(records) => return records,
                Err(ChainRead::Busy(_)) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Err(ChainRead::Busy(errno)) => panic!(
                    "the library log was still locked ({errno}) 5 s after the test dropped its \
                     states: a clone of the runtime outlived them"
                ),
                Err(ChainRead::Failed(message)) => panic!("{message}"),
            }
        }
    }

    fn read_records<T>(
        &self,
        pick: &mut impl FnMut(&remanence_state::library_log::Record) -> Option<T>,
    ) -> Result<Vec<T>, ChainRead> {
        read_library_records(&self.paths, self.library_uuid, pick)
    }
}

/// Replay the library log of `library_uuid` under `paths` and collect `pick` over its records in
/// sequence order. The log is exclusively locked while any runtime over it is alive, which this
/// reports as `ChainRead::Busy`.
pub(crate) fn read_library_records<T>(
    paths: &remanence_state::StatePaths,
    library_uuid: [u8; 16],
    pick: &mut impl FnMut(&remanence_state::library_log::Record) -> Option<T>,
) -> Result<Vec<T>, ChainRead> {
    use nix::errno::Errno;
    use remanence_state::library_log::{native_view::NativeTapeView, store};
    use remanence_state::tape_log::store::StoreError as TapeStoreError;
    let view = NativeTapeView::probe(&paths.journal_dir.join("tapes"), &paths.sqlite_path)
        .map_err(|error| match error {
            TapeStoreError::Locked(errno) if errno == Errno::EWOULDBLOCK => ChainRead::Busy(errno),
            other => ChainRead::Failed(format!("probe the native tape logs: {other:?}")),
        })?;
    let mut picked = Vec::new();
    store::replay_observed(&paths.audit_dir, library_uuid, &view, &mut |record| {
        if let Some(value) = pick(record.record()) {
            picked.push(value);
        }
        Ok(())
    })
    .map_err(|error| match error {
        store::StoreError::Locked(errno) if errno == Errno::EWOULDBLOCK => ChainRead::Busy(errno),
        other => ChainRead::Failed(format!("replay the library log: {other:?}")),
    })?;
    Ok(picked)
}

/// Why one attempt to read the library log failed. The two stores report a competing owner
/// through different error types; both map to `Busy`.
pub(crate) enum ChainRead {
    Busy(nix::errno::Errno),
    Failed(String),
}

/// The typed arm is the only record: the legacy audit directory exists and holds nothing.
pub(crate) fn assert_no_legacy_audit_records(state: &ApiState) {
    assert!(
        state.audit_dir.is_dir(),
        "the legacy audit directory must exist, or an empty replay proves nothing"
    );
    assert!(FileAuditLog::replay(state.audit_dir.as_ref())
        .expect("replay legacy audit")
        .is_empty());
}

/// Read the complete released library source, including native histories.
fn t1_checked_received(
    paths: &remanence_state::StatePaths,
    library_uuid: [u8; 16],
) -> Vec<(
    remanence_state::library_log::Record,
    remanence_state::library_log::Receipt,
)> {
    use remanence_state::library_log::{native_view::NativeTapeView, store};
    let native_dir = paths.journal_dir.join("tapes");
    assert!(native_dir.is_dir(), "the bound native directory must exist");
    let view = NativeTapeView::probe(&native_dir, &paths.sqlite_path).unwrap();
    let mut received = Vec::new();
    let replay = store::replay_observed_with_received(
        &paths.audit_dir,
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
    for segment in &replay.segments {
        assert_eq!(segment.tail, remanence_state::log_frame::Tail::Complete);
        assert_eq!(
            segment.through,
            std::fs::metadata(paths.audit_dir.join(&segment.name))
                .unwrap()
                .len()
        );
    }
    for (n, (record, receipt)) in received.iter().enumerate() {
        assert_eq!(receipt.sequence, n as u64 + 1);
        assert_eq!(receipt.record_uuid, record.envelope.record_uuid);
        assert!(receipt.synced);
    }
    assert_eq!(replay.last_sequence, received.len() as u64);
    assert_eq!(
        replay.terminal_hash,
        received
            .last()
            .map_or([0; 32], |(_, receipt)| receipt.record_hash)
    );
    received
}

fn cu2ft_checked_received(
    paths: &remanence_state::StatePaths,
    library_uuid: [u8; 16],
) -> Vec<(
    remanence_state::library_log::Record,
    remanence_state::library_log::Receipt,
)> {
    // Read the complete released library source and verify the empty native boundary.
    use remanence_state::library_log::{native_view::NativeTapeView, store};
    let native_dir = paths.journal_dir.join("tapes");
    assert!(native_dir.is_dir(), "the bound native directory must exist");
    assert!(remanence_state::TapeAuthority::list_entries(&native_dir)
        .expect("enumerate the readable native directory")
        .is_empty());
    let view = NativeTapeView::probe(&native_dir, &paths.sqlite_path).unwrap();
    let mut received = Vec::new();
    let replay = store::replay_observed_with_received(
        &paths.audit_dir,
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
    for segment in &replay.segments {
        assert_eq!(segment.tail, remanence_state::log_frame::Tail::Complete);
        assert_eq!(
            segment.through,
            std::fs::metadata(paths.audit_dir.join(&segment.name))
                .unwrap()
                .len()
        );
    }
    for (n, (record, receipt)) in received.iter().enumerate() {
        assert_eq!(receipt.sequence, n as u64 + 1);
        assert_eq!(receipt.record_uuid, record.envelope.record_uuid);
        assert!(receipt.synced);
    }
    assert_eq!(replay.last_sequence, received.len() as u64);
    assert_eq!(
        replay.terminal_hash,
        received
            .last()
            .map_or([0; 32], |(_, receipt)| receipt.record_hash)
    );
    received
}

/// Decode every native frame independently of publisher return values.
fn t2_native_frames(
    paths: &remanence_state::StatePaths,
    tape: [u8; 16],
) -> Vec<(u64, remanence_state::tape_log::Record)> {
    use remanence_state::tape_log::{
        codec::{Decoder, Tail},
        store::Header,
    };
    let path = paths
        .journal_dir
        .join("tapes")
        .join(format!("{}.remtape", Uuid::from_bytes(tape).simple()));
    let mut file = std::fs::File::open(&path).unwrap();
    Header::decode(&mut file, tape).unwrap();
    let offset = std::io::Seek::stream_position(&mut file).unwrap();
    let mut decoder = Decoder::at(file, 1, offset);
    let mut frames = Vec::new();
    let mut end = offset;
    while let Some(frame) = decoder.next_frame().unwrap() {
        assert_eq!(frame.sequence, frames.len() as u64 + 1);
        end = frame.end;
        frames.push((frame.sequence, frame.record.clone()));
    }
    assert_eq!(decoder.tail(), Tail::Complete);
    assert_eq!(end, std::fs::metadata(path).unwrap().len());
    frames
}

/// Publish an ordinary three-block object through explicit production prerequisites.
fn t2_ordinary_native(
    state: &remanence_state::StateHandle,
    tape: [u8; 16],
    seed: u8,
) -> remanence_state::TapeAuthority {
    use remanence_state::authority::{
        AuthorityCommit, ObjectPayload, TapeAuthorityView, TapeAuthorityWriter,
    };
    use remanence_state::tape_log::{Record, SessionDrive, SessionEndReason};
    let paths = state.paths();
    let authority = remanence_state::TapeAuthority::open(
        paths.journal_dir.join("tapes"),
        tape,
        &paths.sqlite_path,
    )
    .unwrap();
    let object = Uuid::from_bytes([seed; 16]).to_string();
    assert!(state
        .catalog()
        .get_native_object(&object)
        .unwrap()
        .is_none());
    assert_eq!(state.catalog().projected_through_sequence(tape).unwrap(), 0);
    let mut owner = authority.acquire_exclusive().unwrap();
    owner
        .publish_initialized(
            262144,
            None,
            remanence_parity::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .unwrap();
    let session = [seed.wrapping_add(8); 16];
    let opened = "2026-07-21T00:00:00Z";
    let serial = "T2-ORDINARY-DRIVE";
    let drive_uuid = [0xd2; 16];
    owner
        .open_session(
            session,
            opened.into(),
            SessionDrive {
                serial: serial.into(),
                vendor: None,
                product: None,
                endpoint: remanence_state::library_log::DriveKey::Standalone(
                    remanence_state::library_log::Standalone {
                        drive_serial: serial.into(),
                    },
                ),
                drive_uuid: Some(drive_uuid),
            },
        )
        .unwrap();
    let before = t2_native_frames(paths, tape);
    assert_eq!(before.len(), 2);
    assert!(matches!(before[0].1, Record::Initialized(_)));
    assert!(matches!(before[1].1, Record::SessionOpened(_)));
    assert!(!owner.freeze().unwrap().tape_summary().is_fresh());
    assert!(state
        .catalog()
        .get_native_object(&object)
        .unwrap()
        .is_none());
    assert_eq!(state.catalog().projected_through_sequence(tape).unwrap(), 0);
    let report = AuthorityCommit {
        session_id: Some(session),
        committed_at_utc: "2026-07-21T00:00:01Z".into(),
        ordinal: 1,
        object_count: 1,
        protected: 0,
        total: 3,
        cursor: remanence_parity::CommitCursor {
            partition: 0,
            lba: 6,
        },
        tape_uuid: tape,
        operation_id: [0x61; 16],
        next_file: 2,
        block_size: 262144,
        payloads: vec![ObjectPayload {
            projection: remanence_state::tape_log::payload::CommittedObjectProjection {
                object: NativeObjectProjectionInput {
                    object_id: object.clone(),
                    caller_object_id: Some("restart-object-1".into()),
                    body_format: "rem-object-v1".into(),
                    logical_size_bytes: Some(786432),
                    content_hash: Some(vec![seed; 32]),
                    metadata_hash: Some(vec![seed.wrapping_add(1); 32]),
                    created_at_utc: Some("2026-07-21T00:00:01Z".into()),
                },
                instance: NativeObjectInstanceProjectionInput {
                    object_id: object.clone(),
                    tape_uuid: tape,
                    tape_file_number: 1,
                    first_body_lba: 1,
                    first_parity_data_ordinal: None,
                    protected_until_ordinal: None,
                    status: "committed".into(),
                    representation: OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT.into(),
                    recipient_epoch_ids: None,
                    metadata_frame_len: None,
                    plaintext_digest: Some(vec![seed.wrapping_add(2); 32]),
                    stored_digest: Some(vec![seed.wrapping_add(2); 32]),
                },
                block_size: 262144,
                block_count: 3,
                fresh_tape: true,
                total_committed_ordinals: 3,
                object_recovery_row: remanence_parity::ObjectRecoveryRow::plaintext(
                    1,
                    3,
                    1,
                    1,
                    1,
                    [seed.wrapping_add(1); 32],
                )
                .with_object_id(object.as_bytes().to_vec()),
            },
            files: Vec::new(),
        }],
        scheme: None,
        object_files: Vec::new(),
        barrier: None,
        finalization: None,
        sealed: false,
        seal_due: None,
        check: None,
    };
    owner
        .publish_report(&report)
        .expect("publish ordinary native object");
    owner
        .end_session(
            session,
            "2026-07-21T00:00:02Z".into(),
            SessionEndReason::CleanClose,
            None,
            std::iter::empty(),
        )
        .unwrap();
    let snapshot = owner.freeze().unwrap();
    let summary = snapshot.tape_summary();
    assert_eq!(summary.object_count, 1);
    assert_eq!(summary.block_size, 262144);
    assert_eq!(summary.scheme, None);
    assert_eq!((summary.cursor.partition, summary.cursor.lba), (0, 6));
    assert_eq!(summary.next_file, 2);
    assert_eq!((summary.total, summary.protected), (3, 0));
    assert!(summary.open_session.is_none());
    assert!(summary.finalization.is_none());
    assert!(!summary.sealed);
    let frames = t2_native_frames(paths, tape);
    let initialized: Vec<_> = frames
        .iter()
        .filter(|(_, r)| matches!(r, Record::Initialized(_)))
        .collect();
    let sessions: Vec<_> = frames
        .iter()
        .filter_map(|(n, r)| {
            if let Record::SessionOpened(s) = r {
                Some((*n, s))
            } else {
                None
            }
        })
        .collect();
    let commits: Vec<_> = frames
        .iter()
        .filter_map(|(n, r)| {
            if let Record::Committed(c) = r {
                Some((*n, c))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        (initialized.len(), sessions.len(), commits.len()),
        (1, 1, 1)
    );
    assert!(initialized[0].0 < commits[0].0 && sessions[0].0 < commits[0].0);
    assert_eq!(sessions[0].1.drive.serial, serial);
    assert_ne!(sessions[0].1.drive.serial, "DRV-FIXTURE");
    assert_eq!(sessions[0].1.drive.drive_uuid, Some(drive_uuid));
    assert_ne!(sessions[0].1.drive.drive_uuid, Some([0xd1; 16]));
    assert_eq!(sessions[0].1.opened_at_utc, opened);
    assert_ne!(sessions[0].1.opened_at_utc, commits[0].1.committed_at_utc);
    assert_eq!(sessions[0].1.session_id, session);
    assert_eq!(commits[0].1.session_id, Some(sessions[0].1.session_id));
    let closed_end = frames.last().unwrap().0;
    assert!(matches!(frames.last().unwrap().1, Record::SessionEnded(_)));
    state.library_runtime().refresh_native(&snapshot).unwrap();
    state.library_runtime().catch_up().unwrap();
    let projected = state.catalog().get_native_object(&object).unwrap().unwrap();
    assert_eq!(projected.instances.len(), 1);
    assert_eq!(projected.instances[0].status, "committed");
    assert_eq!(projected.instances[0].tape_uuid, tape);
    assert_eq!(
        state.catalog().projected_through_sequence(tape).unwrap(),
        closed_end
    );
    drop(owner);
    authority
}

/// Construct the ruled layout from the actual closed native append boundary.
fn t2_terminal_plan(
    authority: &remanence_state::TapeAuthority,
    manual: Option<remanence_state::ManualTerminalFinalizationIdentity>,
) -> remanence_state::authority::AuthorityFinalization {
    use remanence_state::authority::TapeAuthorityView;
    let snapshot = authority.freeze().unwrap();
    let s = snapshot.tape_summary();
    let layout = remanence_parity::TerminalTailLayout::new(
        s.cursor.partition,
        s.block_size,
        s.next_file,
        s.cursor.lba,
        3,
        remanence_parity::index_separation_records(
            s.block_size,
            remanence_parity::DEFAULT_INDEX_SEPARATION_BYTES,
        )
        .expect("gap records"),
    )
    .expect("terminal layout");
    let is_manual = manual.is_some();
    remanence_state::authority::AuthorityFinalization {
        tape_uuid: authority.authority_summary().unwrap().tape_uuid,
        trigger: if is_manual {
            remanence_state::TerminalFinalizationTrigger::OperatorCloseOut
        } else {
            remanence_state::TerminalFinalizationTrigger::ReachedLowWatermark
        },
        manual,
        progress: remanence_state::TerminalFinalizationProgress::BeforeReplicaA,
        recovery_required: false,
        edition_id: [if is_manual { 0x94 } else { 0x24 }; 16],
        edition_sequence: 2,
        edition_digest: [if is_manual { 0x95 } else { 0x25 }; 32],
        writer_version: if is_manual {
            "restart-manual-test"
        } else {
            "restart-test"
        }
        .into(),
        write_timestamp: if is_manual {
            "2026-08-10T00:00:00Z"
        } else {
            "2026-08-09T00:00:00Z"
        }
        .into(),
        terminal_prefix: None,
        layout: remanence_state::TerminalFinalizationLayout::try_from(layout)
            .expect("persist layout"),
    }
}

/// Decode the whole tape-log file before and after each production terminal successor.
/// Check the retained frame prefix, component index/count, and common decision from those frames.
fn t2_advance_terminal(
    owner: &mut remanence_state::TapeAuthorityLease,
    paths: &remanence_state::StatePaths,
    tape: [u8; 16],
) {
    use remanence_state::authority::TapeAuthorityWriter;
    use remanence_state::tape_log::Record;
    use remanence_state::TerminalFinalizationProgress::*;
    let mut decision = None;
    for (index, (before, after)) in [
        (BeforeReplicaA, AfterReplicaA),
        (AfterReplicaA, AfterSeparationAb),
        (AfterSeparationAb, AfterReplicaB),
        (AfterReplicaB, AfterSeparationBc),
        (AfterSeparationBc, AfterReplicaC),
    ]
    .into_iter()
    .enumerate()
    {
        let frames_before = t2_native_frames(paths, tape);
        owner
            .advance_finalization(before, after)
            .expect("validated native successor");
        let frames_after = t2_native_frames(paths, tape);
        let prefix_kept = frames_after.starts_with(&frames_before);
        assert!(prefix_kept);
        let Some((
            _,
            Record::ComponentWritten {
                component,
                decision: step_decision,
                ..
            },
        )) = frames_after.last()
        else {
            panic!("native successor must end with ComponentWritten");
        };
        assert_eq!(*component, index as u8);
        let component_written_total = frames_after
            .iter()
            .filter(|(_, record)| matches!(record, Record::ComponentWritten { .. }))
            .count();
        assert_eq!(component_written_total, index + 1);
        let expected_decision = *decision.get_or_insert(*step_decision);
        assert_eq!(*step_decision, expected_decision);
    }
}

/// Read the entire disposable terminal tuple without opening a repairing runtime.
fn t2_raw_terminal(path: &Path, tape: [u8; 16]) -> Vec<rusqlite::types::Value> {
    rusqlite::Connection::open(path).unwrap().query_row("select finalization_trigger, finalization_operation_id, finalization_progress, finalization_edition_digest, finalization_layout_digest, completed_replicas, finalization_outcome from tapes where tape_uuid=?1",[tape.as_slice()],|r| (0..7).map(|i|r.get(i)).collect()).unwrap()
}

/// Seed and immediately witness the four SQL images without changing source authority.
fn t2_manual_sql_image(
    path: &Path,
    plan: &remanence_state::authority::AuthorityFinalization,
    operation: [u8; 16],
    image: u8,
) {
    use rusqlite::types::Value;
    let raw = rusqlite::Connection::open(path).expect("open raw index connection");
    let key = Uuid::from_u128(0x9302).to_string();
    raw.execute("delete from idempotency_keys where actor_fingerprint=?1 and operation_kind=?2 and idempotency_key=?3",rusqlite::params!["user:restart-operator",FINALIZE_TAPE_OPERATION_KIND,key]).expect("remove idempotency half");
    if image & 1 != 0 {
        raw.execute("insert into idempotency_keys(actor_fingerprint,operation_kind,idempotency_key,request_fingerprint,operation_id,updated_at_utc) values(?1,?2,?3,?4,?5,?6)",rusqlite::params!["user:restart-operator",FINALIZE_TAPE_OPERATION_KIND,key,[0x93u8;32].as_slice(),Uuid::from_bytes(operation).to_string(),"2026-08-10T00:00:00Z"]).expect("seed exact SQL binding");
    }
    let expected = if image & 2 != 0 {
        raw.execute("update tapes set finalization_trigger='operator_close_out',finalization_operation_id=?2,finalization_progress='before_replica_a',finalization_edition_digest=?3,finalization_layout_digest=?4,completed_replicas=0,finalization_outcome='in_progress' where tape_uuid=?1",rusqlite::params![plan.tape_uuid.as_slice(),Uuid::from_bytes(operation).to_string(),plan.edition_digest.as_slice(),plan.layout.layout_digest.as_slice()]).expect("seed finalization projection");
        vec![
            Value::Text("operator_close_out".into()),
            Value::Text(Uuid::from_bytes(operation).to_string()),
            Value::Text("before_replica_a".into()),
            Value::Blob(plan.edition_digest.to_vec()),
            Value::Blob(plan.layout.layout_digest.to_vec()),
            Value::Integer(0),
            Value::Text("in_progress".into()),
        ]
    } else {
        raw.execute("update tapes set finalization_trigger=NULL,finalization_operation_id=NULL,finalization_progress=NULL,finalization_edition_digest=NULL,finalization_layout_digest=NULL,completed_replicas=NULL,finalization_outcome=NULL where tape_uuid=?1",[plan.tape_uuid.as_slice()]).unwrap();
        vec![Value::Null; 7]
    };
    assert_eq!(t2_raw_terminal(path, plan.tape_uuid), expected);
    let bindings: Vec<(Vec<u8>,String)> = raw.prepare("select request_fingerprint,operation_id from idempotency_keys where actor_fingerprint=?1 and operation_kind=?2 and idempotency_key=?3").unwrap().query_map(rusqlite::params!["user:restart-operator",FINALIZE_TAPE_OPERATION_KIND,key],|r|Ok((r.get(0)?,r.get(1)?))).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(
        bindings,
        if image & 1 != 0 {
            vec![(vec![0x93; 32], Uuid::from_bytes(operation).to_string())]
        } else {
            vec![]
        }
    );
}

/// Restore only the owning fixture's released catalog, leaving both source logs intact.
fn t2_restore_catalog(paths: &remanence_state::StatePaths, image: &Path, owner: &Path) {
    assert!(paths.sqlite_path.starts_with(owner));
    assert!(image.starts_with(owner));
    for suffix in ["", "-wal", "-shm"] {
        let path = std::path::PathBuf::from(format!("{}{suffix}", paths.sqlite_path.display()));
        if path.exists() {
            std::fs::remove_file(path).expect("remove released SQL image");
        }
    }
    std::fs::copy(image, &paths.sqlite_path).expect("restore captured SQL image");
}

/// Corrupt only the automatic terminal projection and witness all seven raw fields.
fn t2_automatic_sql_fault(
    path: &Path,
    plan: &remanence_state::authority::AuthorityFinalization,
) -> Vec<rusqlite::types::Value> {
    use rusqlite::types::Value;
    let mut digest = plan.edition_digest;
    digest[0] ^= 0xff;
    rusqlite::Connection::open(path).unwrap().execute("update tapes set finalization_trigger='reached_low_watermark',finalization_operation_id=NULL,finalization_progress='before_replica_a',finalization_edition_digest=?2,finalization_layout_digest=?3,completed_replicas=0,finalization_outcome='in_progress' where tape_uuid=?1",rusqlite::params![plan.tape_uuid.as_slice(),digest.as_slice(),plan.layout.layout_digest.as_slice()]).expect("seed a contradiction reached only by sealed projection");
    let row = t2_raw_terminal(path, plan.tape_uuid);
    assert_eq!(
        row,
        vec![
            Value::Text("reached_low_watermark".into()),
            Value::Null,
            Value::Text("before_replica_a".into()),
            Value::Blob(digest.to_vec()),
            Value::Blob(plan.layout.layout_digest.to_vec()),
            Value::Integer(0),
            Value::Text("in_progress".into())
        ]
    );
    row
}

/// Seed only the four warm fault fields and witness the other three against saved CR.
fn t2_warm_automatic_sql_fault(
    path: &Path,
    plan: &remanence_state::authority::AuthorityFinalization,
    cr_row: &[rusqlite::types::Value],
) -> Vec<rusqlite::types::Value> {
    use rusqlite::types::Value;
    let mut digest = plan.edition_digest;
    digest[0] ^= 0xff;
    rusqlite::Connection::open(path).unwrap().execute("update tapes set finalization_progress='before_replica_a',completed_replicas=0,finalization_edition_digest=?2,finalization_outcome='in_progress' where tape_uuid=?1",rusqlite::params![plan.tape_uuid.as_slice(),digest.as_slice()]).expect("seed only the warm terminal identity fault fields");
    let mut expected = cr_row.to_vec();
    expected[2] = Value::Text("before_replica_a".into());
    expected[3] = Value::Blob(digest.to_vec());
    expected[5] = Value::Integer(0);
    expected[6] = Value::Text("in_progress".into());
    let row = t2_raw_terminal(path, plan.tape_uuid);
    assert_eq!(row, expected);
    row
}

/// Publish P1-25's modeled Bootstrap through production authority, then project it.
fn p125_publish_initialized(
    state: &remanence_state::StateHandle,
    paths: &remanence_state::StatePaths,
    tape_uuid: [u8; 16],
) {
    use remanence_state::authority::TapeAuthorityView;
    let authority = remanence_state::TapeAuthority::open(
        paths.journal_dir.join("tapes"),
        tape_uuid,
        &paths.sqlite_path,
    )
    .expect("open initialized native authority");
    let mut owner = authority
        .acquire_exclusive()
        .expect("own initialized native authority");
    owner
        .publish_initialized(
            API_SESSION_BLOCK_SIZE,
            None,
            remanence_parity::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .expect("publish Initialized");
    state
        .library_runtime()
        .refresh_native(&owner.freeze().expect("initialized native snapshot"))
        .expect("refresh Initialized");
    state
        .library_runtime()
        .catch_up()
        .expect("project Initialized");
}

/// Read native object count independently, outside either mounted writer's lease.
fn p125_native_object_count(paths: &remanence_state::StatePaths, tape_uuid: [u8; 16]) -> u64 {
    use remanence_state::authority::TapeAuthorityView;
    let authority = remanence_state::TapeAuthority::open(
        paths.journal_dir.join("tapes"),
        tape_uuid,
        &paths.sqlite_path,
    )
    .expect("open native authority for count");
    authority
        .freeze()
        .expect("independent native snapshot")
        .tape_summary()
        .object_count
}
