//! PLR-2a: frozen funnel observations and recognised READ evidence on measured media.
use super::*;
use remanence_chaos::model::{
    DeviceRole, DriveProfile, ModelTransport, Record, SharedVirtualWorld, VirtualTape, VirtualWorld,
};
use remanence_library::{SgTransport, StaticAllowlist};
use remanence_state::tape_log::{
    SessionDrive, SessionEndReason, TailFile, TailFilemark, TailIdentity,
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

const UUID: [u8; 16] = [0x42; 16];
const SIZE: u32 = 262144;
const ID: &str = "00000000-0000-4000-8000-000000000001";
const OTHER: &str = "00000000-0000-4000-8000-000000000002";
const BAY: u16 = 0x100;
const CASES: &[&str] = &[
    "first",
    "remo",
    "plain",
    "bootstrap",
    "after_file",
    "named",
    "named_second",
    "different_remo",
    "different_plain",
    "named_empty",
    "repaired",
    "expired",
    "deferred",
    "moved",
    "unscoped",
    "identity",
    "ended_empty",
    "beyond",
];

fn plain(caller_len: usize) -> Vec<Vec<u8>> {
    let mut options = remanence_format::RemTarObjectOptions::new(
        ID,
        "x".repeat(caller_len),
        "2026-11-23T00:00:00Z",
        OTHER,
    );
    options.chunk_size = SIZE as usize;
    let payload = vec![0x35; SIZE as usize * 3];
    let file = remanence_format::RemTarFile {
        path: "payload",
        file_id: "00000000-0000-4000-8000-000000000003",
        data: &payload,
        mtime: None,
        executable: Some(false),
    };
    let mut sink = remanence_library::VecBlockSink::new();
    remanence_format::write_rem_tar_object(&mut sink, &options, &[file]).unwrap();
    sink.blocks
}
fn remo() -> Vec<Vec<u8>> {
    let h = remanence_aead::RemObjectHeader::new_envelope(SIZE, [1; 16], 32, ID, 2048)
        .unwrap()
        .serialize()
        .unwrap();
    let mut first = vec![0; SIZE as usize];
    first[..128].copy_from_slice(&h);
    vec![first, vec![0x42; SIZE as usize]]
}
fn named_file(index: u64, blocks: usize, complete: bool, expected: &str) -> TailFile {
    TailFile {
        tape_file_number: index + 1,
        identity: TailIdentity::Object(expected.into()),
        known_blocks: blocks as u64,
        unknown_blocks: u64::from(!complete),
        filemark: if complete {
            TailFilemark::Present
        } else {
            TailFilemark::Absent
        },
        synchronized_blocks: 0,
        synchronized_filemark: false,
    }
}
/// One committed parity object leaves closeout due at C=6 before the failed READ.
fn closeout_commit() -> remanence_state::authority::AuthorityCommit {
    use remanence_state::{
        NativeObjectFileProjectionInput, NativeObjectInstanceProjectionInput,
        NativeObjectProjectionInput,
    };
    use sha2::Digest;
    const PAYLOAD: &[u8] = b"checkpoint selection test payload";
    let object_uuid = uuid::Uuid::from_bytes([0x51; 16]);
    let content_sha256 = sha2::Sha256::digest(PAYLOAD).to_vec();
    let fixture = remanence_state::CommitFixture {
        ordinal: 1,
        committed_object_count: 1,
        eod_partition: 0,
        eod_lba: 6,
        tape_uuid: UUID,
        batch_id: [0x42; 16],
        next_tape_file_number: 2,
        block_size: SIZE,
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
                tape_uuid: UUID,
                tape_file_number: 1,
                first_body_lba: 2,
                first_parity_data_ordinal: Some(0),
                protected_until_ordinal: Some(0),
                status: "committed".to_string(),
                representation: remanence_state::OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT
                    .to_string(),
                recipient_epoch_ids: None,
                metadata_frame_len: None,
                plaintext_digest: Some(vec![0x33; 32]),
                stored_digest: Some(vec![0x33; 32]),
            },
            block_size: SIZE,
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
        scheme: Some(remanence_parity::default_scheme()),
        object_tape_file_bundles: Vec::new(),
        barrier_bundle: None,
        terminal_finalization: None,
        sealed_after_write: false,
        seal_due: None,
    };
    let mut report: remanence_state::authority::AuthorityCommit = (&fixture).into();
    report.session_id = Some([0x61; 16]);
    report.check = Some((
        remanence_parity::CheckValue(7),
        remanence_parity::CheckProvenance::OriginalWrite,
    ));
    report
        .object_files
        .push(remanence_parity::authority::FilePublication {
            purpose: remanence_parity::authority::FilePurpose::Object,
            files: vec![remanence_parity::TapeFileEntry {
                tape_file_number: 1,
                kind: remanence_parity::TapeFileKind::Object,
                block_count: 3,
                physical_start_hint: Some(2),
                object_id: Some(report.payloads[0].object.object_id.clone()),
                first_parity_data_ordinal: Some(0),
                epoch_id: None,
                protected_ordinal_start: None,
                protected_ordinal_end_exclusive: None,
                canonical_metadata_hash: None,
                object_recovery_row: Some(report.payloads[0].object_recovery_row.clone()),
            }],
            protected: 0,
            total: 3,
            cursor: None,
            check: None,
            seal_due: None,
        });
    report
}

/// Encode the partial epoch's deterministic closeout, including its footer.
fn sidecar() -> remanence_parity::EncodedSidecarTapeFile {
    let scheme = remanence_parity::default_scheme();
    remanence_parity::encode_sidecar_tape_file(
        &remanence_parity::SidecarDescriptor {
            tape_uuid: UUID,
            epoch_id: 0,
            k: scheme.data_blocks_per_stripe,
            m: scheme.parity_blocks_per_stripe,
            stripes_per_epoch: 1,
            block_size: SIZE,
            protected_ordinal_start: 0,
            protected_ordinal_end_exclusive: 3,
        },
        &vec![vec![0x33; SIZE as usize]; scheme.parity_blocks_per_stripe as usize],
        vec![0; 3],
    )
    .unwrap()
}

/// MED-01 goes through the production chaos transport, with its durable event log.
fn injected_transport(inner: ModelTransport, root: &Path, case: &str) -> Box<dyn SgTransport> {
    let path = root.join("fault.sqlite");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE scenarios (id TEXT PRIMARY KEY, seed TEXT NOT NULL, source_json TEXT NOT NULL, armed_at TEXT NOT NULL); CREATE TABLE faults (id INTEGER PRIMARY KEY, scenario_id TEXT NOT NULL, ordinal INTEGER NOT NULL, catalogue_id TEXT NOT NULL, target_json TEXT NOT NULL, trigger_json TEXT NOT NULL, action_json TEXT NOT NULL, scope TEXT NOT NULL); CREATE TABLE events (id INTEGER PRIMARY KEY, ts TEXT NOT NULL, scenario_id TEXT, fault_id INTEGER, catalogue_id TEXT, event_json TEXT NOT NULL); INSERT INTO scenarios VALUES ('plr2a1', 'plr2a1', '{}', '2026-11-23T00:00:00Z');").unwrap();
    let action = match case {
        "deferred" => serde_json::json!({"check_condition":{"rc":"71"}}),
        "moved" => serde_json::json!({"check_condition":{"bytes_transferred":1}}),
        _ => serde_json::json!({}),
    };
    conn.execute(
        "INSERT INTO faults VALUES (1,'plr2a1',0,'MED-01','{}',?1,?2,'transient')",
        rusqlite::params![
            serde_json::json!({"op":"read", "lba": if case == "identity" {0} else {2}}).to_string(),
            action.to_string()
        ],
    )
    .unwrap();
    drop(conn);
    Box::new(
        remanence_chaos::ChaosTransport::from_state_path(
            inner,
            path,
            remanence_chaos::DeviceCtx::new()
                .with_drive_id("PLR-DRIVE")
                .with_tape_id("TAIL"),
        )
        .unwrap(),
    )
}
struct Observation {
    error: AdmissionError,
    world: SharedVirtualWorld,
    before: u64,
    after: u64,
    events: Vec<serde_json::Value>,
}
/// Every tape has an initialized native cursor; the own_* cases carry a pending parity closeout.
fn observe(case: &str) -> Observation {
    let own = case.starts_with("own_");
    let cursor = if own { 6 } else { 2 };
    let encoded = sidecar();
    let scheme = own.then(remanence_parity::default_scheme);
    let bootstrap = crate::build_tape_bootstrap(
        UUID,
        SIZE,
        scheme.clone().map_or(
            remanence_parity::ParityConfig::None,
            remanence_parity::ParityConfig::Scheme,
        ),
        "2026-11-23T00:00:00Z",
        "PLR-2a-1",
    );
    let mut boot = vec![0; SIZE as usize];
    remanence_parity::bootstrap::write_bootstrap_block(&bootstrap, &mut boot).unwrap();
    let mut records = vec![Record::Block(boot.clone()), Record::Filemark];
    let mut files = Vec::new();
    if own {
        records.extend((0..3).map(|_| Record::Block(vec![0; SIZE as usize])));
        records.push(Record::Filemark);
    }
    if matches!(case, "after_file" | "named_second" | "beyond_named") {
        let full = plain(1);
        files.push(named_file(0, full.len(), true, ID));
        records.extend(full.into_iter().map(Record::Block));
        records.push(Record::Filemark);
    }
    if case == "beyond_named" {
        records.extend(plain(1).into_iter().map(Record::Block));
        records.push(Record::Filemark);
    }
    let blocks = match case {
        "first" | "named_empty" | "repaired" | "expired" | "ended_empty" | "own_empty" => vec![],
        "own_prefix" => encoded.blocks[..2].to_vec(),
        "own_mark" | "beyond_sidecar" => encoded.blocks.clone(),
        "plain" | "different_plain" => plain(SIZE as usize + 100)[..2].to_vec(),
        "cap" => plain(4 * 1024 * 1024 + SIZE as usize)[..19].to_vec(),
        "short_record" => {
            let mut blocks = remo();
            blocks[1].truncate(37);
            blocks
        }
        "bootstrap" => vec![boot, vec![0x33; SIZE as usize]],
        _ => remo(),
    };
    let expected = if matches!(case, "different_remo" | "different_plain") {
        OTHER
    } else {
        ID
    };
    let ended = matches!(
        case,
        "named"
            | "named_second"
            | "different_remo"
            | "different_plain"
            | "named_empty"
            | "repaired"
            | "expired"
            | "ended_empty"
            | "beyond"
            | "beyond_named"
            | "beyond_sidecar"
    );
    if ended
        && !matches!(
            case,
            "ended_empty" | "beyond" | "beyond_named" | "beyond_sidecar"
        )
    {
        files.push(named_file(
            files.len() as u64,
            blocks.len(),
            false,
            expected,
        ));
    }
    records.extend(blocks.into_iter().map(Record::Block));
    if matches!(case, "own_mark" | "beyond_sidecar") {
        records.push(Record::Filemark);
    }
    let mut tape = VirtualTape::empty(64 * 1024 * 1024, SIZE);
    tape.records = records;
    let mut world = VirtualWorld::single_drive("PLR", BAY, "PLR-DRIVE", 0x400, 0);
    world.put_tape_in_drive(BAY, "TAIL", None, tape);
    world.drive_states.get_mut(&BAY).unwrap().profile = DriveProfile::MeasuredHpLto6;
    let keep = world.tapes["TAIL"].records.len();
    world.power_cut_during_write(BAY, keep).unwrap();
    if matches!(case, "repaired" | "expired") {
        let tape = world.tapes.get_mut("TAIL").unwrap();
        tape.missing_eod_sense = None;
        tape.short_erased_end = Some(2);
        if case == "repaired" {
            world
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .measured_timings
                .read_at_short_erased_end_ms = 890_000;
        } else {
            world
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .measured_timings
                .read_at_short_erased_end_ms = 3_700_000;
        }
    }
    if matches!(case, "cursor_session" | "cursor_checkpoint") {
        world.drive_states.get_mut(&BAY).unwrap().read_sense_at = Some((cursor - 1, (3, 0x11, 0)));
    }
    let world = Arc::new(Mutex::new(world));
    let temp = tempfile::tempdir().unwrap();
    let inner = ModelTransport::new(world.clone(), DeviceRole::Drive { bay: BAY });
    let injected = matches!(case, "deferred" | "moved" | "identity");
    let transport: Box<dyn SgTransport> = if injected {
        injected_transport(inner, temp.path(), case)
    } else {
        Box::new(inner)
    };
    let mut drive = DriveHandle::open_standalone_with_transport(
        Path::new("/virtual/plr2a1"),
        transport,
        &StaticAllowlist::new(["PLR-DRIVE"]),
    )
    .unwrap();
    drive.locate(0).unwrap();
    let typed = crate::tests::TypedRoot::open();
    let index = typed.catalog().write_handle();
    let runtime = index.library_runtime().unwrap();
    let authority =
        remanence_state::TapeAuthority::open(runtime.manifest().tape_root(), UUID, index.path())
            .unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    lease
        .publish_initialized(
            SIZE,
            scheme,
            remanence_parity::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .unwrap();
    lease
        .open_session(
            [0x61; 16],
            "2026-11-23T00:00:00Z".into(),
            SessionDrive {
                serial: "PLR-DRIVE".into(),
                vendor: None,
                product: None,
                endpoint: remanence_state::library_log::DriveKey::Standalone(
                    remanence_state::library_log::Standalone {
                        drive_serial: "PLR-DRIVE".into(),
                    },
                ),
                drive_uuid: None,
            },
        )
        .unwrap();
    if own {
        let report = closeout_commit();
        lease.stage_report(&report).unwrap();
        lease.complete_report(&report).unwrap();
    }
    if ended {
        lease
            .end_session(
                [0x61; 16],
                "2026-11-23T00:00:01Z".into(),
                SessionEndReason::DriveError,
                None,
                files.into_iter().map(Ok),
            )
            .unwrap();
    }
    let snapshot = lease.freeze().unwrap();
    assert_eq!(snapshot.tape_summary().closeout_due(), own);
    if case == "unscoped" {
        drive.locate(2).unwrap();
    }
    world.lock().unwrap().command_log.clear();
    let before = drive.identity_generation();
    let error = if case == "unscoped" {
        crate::catalogless_restore::scan_append_suffix_observed(
            &mut drive, &UUID, SIZE, 2, None, None, true, None, false,
        )
        .unwrap_err()
    } else if case == "cursor_checkpoint" {
        let ctx = context(UUID, SIZE, 0, cursor);
        let eod = ctx.boundary;
        admit_append_boundary(&mut drive, AppendAuthority::Checkpoint { eod }, ctx).unwrap_err()
    } else if case == "identity" {
        admit_append_boundary(
            &mut drive,
            AppendAuthority::Fresh,
            context(UUID, SIZE, 0, 0),
        )
        .unwrap_err()
    } else {
        admit_append_boundary(
            &mut drive,
            AppendAuthority::Session {
                snapshot: &snapshot,
                closeout: own.then_some(&encoded),
            },
            context(UUID, SIZE, 0, cursor),
        )
        .unwrap_err()
    };
    let after = drive.identity_generation();
    drop(drive);
    let events = if injected {
        std::fs::read_to_string(temp.path().join("fault.sqlite.events.jsonl"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .filter(|e: &serde_json::Value| e["catalogue_id"] == "MED-01")
            .collect()
    } else {
        vec![]
    };
    Observation {
        error,
        world,
        before,
        after,
        events,
    }
}
fn normalized(text: &str) -> String {
    let Some((left, right)) = text.split_once("proof_elapsed_ms=") else {
        return text.into();
    };
    let (digits, rest) = right.split_once(' ').unwrap();
    assert!(!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    format!("{left}proof_elapsed_ms=<ms> {rest}")
}
/// G0b literals are frozen from the unchanged 9d1e1147 production funnel.
#[test]
fn baseline_funnel_observations() {
    for &case in CASES {
        let o = observe(case);
        let (message, opcodes, generation): (&str, &[u8], u64) = match case {
            "first" => ("append suffix at LBA 2: drive rejected the command: SCSI check condition (bytes_transferred=0): sense=[f0, 00, 03, 00, 04, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]", &[146, 52, 8, 52, 8], 1),
            "remo" => ("append suffix at LBA 2: drive rejected the command: SCSI check condition (bytes_transferred=0): sense=[f0, 00, 03, 00, 04, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]", &[146, 52, 8, 52, 8, 146, 52, 8, 52, 8, 8, 8], 1),
            "plain" => ("append suffix at LBA 2: drive rejected the command: SCSI check condition (bytes_transferred=0): sense=[f0, 00, 03, 00, 04, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]", &[146, 52, 8, 52, 8, 146, 52, 8, 52, 8, 8, 8], 1),
            "bootstrap" => ("append suffix at LBA 2: drive rejected the command: SCSI check condition (bytes_transferred=0): sense=[f0, 00, 03, 00, 04, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]", &[146, 52, 8, 52, 8, 146, 52, 8, 52, 8, 8, 8], 1),
            "after_file" => ("append suffix at LBA 2: drive rejected the command: SCSI check condition (bytes_transferred=0): sense=[f0, 00, 03, 00, 04, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]", &[146, 52, 8, 52, 8, 146, 52, 8, 52, 8, 8, 8, 8, 8, 8, 8, 146, 52, 8, 8, 8, 8, 8, 8, 146, 52, 8, 8, 8], 1),
            "named" => ("tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=2; opcode=0x08; sense=03/11/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)", &[146, 52, 8, 52, 52, 8, 8, 8], 1),
            "named_second" => ("tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=9; opcode=0x08; sense=03/11/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)", &[146, 52, 8, 52, 52, 8, 8, 8, 8, 8, 8, 8, 52, 146, 52, 8, 146, 52, 52, 8, 8, 8], 1),
            "different_remo" => ("tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=2; opcode=0x08; sense=03/11/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)", &[146, 52, 8, 52, 52, 8, 8, 8], 1),
            "different_plain" => ("tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=2; opcode=0x08; sense=03/11/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)", &[146, 52, 8, 52, 52, 8, 8, 8], 1),
            "named_empty" => ("tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=2; opcode=0x08; sense=03/11/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)", &[146, 52, 8, 52, 52, 8], 1),
            "repaired" => ("tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=2; opcode=0x08; sense=03/14/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)", &[146, 52, 8, 52, 52, 8], 1),
            "expired" => ("the drive did not answer the READ at LBA 2 within its time limit; tape identity invalidated: proved generation 0, current generation 3; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=2; opcode=0x08; sense=unavailable; sense_timing=unavailable; host_status=0x0003; host_bytes_transferred=unavailable; bytes_transferred=unavailable; proof_elapsed_ms=<ms> (probe start to returned error)", &[146, 52, 8, 52, 52, 8], 3),
            "deferred" => ("append suffix at LBA 2: transport error (completion unknown): SCSI check condition (bytes_transferred=0): sense=[71, 00, 03, 00, 00, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]", &[146, 52, 8, 52], 3),
            "moved" => ("append suffix at LBA 2: drive rejected the command: SCSI check condition (bytes_transferred=1): sense=[70, 00, 03, 00, 00, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]", &[146, 52, 8, 52], 1),
            "unscoped" => ("drive rejected the command: SCSI check condition (bytes_transferred=0): sense=[f0, 00, 03, 00, 04, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]", &[8, 8, 8], 1),
            "identity" => ("tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=0; opcode=0x08; sense=03/11/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)", &[1, 146, 52, 146, 52], 1),
            "ended_empty" => ("tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=2; opcode=0x08; sense=03/11/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)", &[146, 52, 8, 52, 8], 1),
            "beyond" => ("append suffix at LBA 2: drive rejected the command: SCSI check condition (bytes_transferred=0): sense=[f0, 00, 03, 00, 04, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]", &[146, 52, 8, 52, 8, 146, 52, 8, 52, 8, 8, 8], 1),
            _ => unreachable!(),
        };
        match case {
            "first" | "remo" | "plain" | "bootstrap" | "after_file" | "deferred" | "moved"
            | "beyond" => assert!(
                matches!(
                    o.error.kind,
                    AdmissionErrorKind::SuffixIo { start_lba: 2, .. }
                ),
                "{case}: {:?}",
                o.error.kind
            ),
            "unscoped" => assert!(
                matches!(&o.error.kind, AdmissionErrorKind::Io(io) if matches!(io.kind, remanence_library::TapeIoErrorKind::CheckCondition(_)))
            ),
            _ => assert!(
                matches!(&o.error.kind, AdmissionErrorKind::Io(io) if matches!(io.kind, remanence_library::TapeIoErrorKind::IdentityInvalidated { proved: 0, current } if current == generation)),
                "{case}: {:?}",
                o.error.kind
            ),
        }
        assert_eq!(normalized(&o.error.to_string()), message, "{case}");
        assert_eq!(
            o.world
                .lock()
                .unwrap()
                .command_log
                .iter()
                .map(|c| c.opcode)
                .collect::<Vec<_>>(),
            opcodes,
            "{case}"
        );
        assert_eq!((o.before, o.after), (0, generation), "{case}");
        if matches!(case, "deferred" | "moved" | "identity") {
            assert_eq!(o.events.len(), 1);
            let mut event = o.events[0].clone();
            assert!(event
                .as_object_mut()
                .unwrap()
                .remove("ts")
                .unwrap()
                .as_str()
                .is_some_and(|s| !s.is_empty()));
            let (lba, requested, returned, rc) = match case {
                "deferred" => (2, 262144, 0, "0x71"),
                "moved" => (2, 262144, 1, "0x70"),
                "identity" => (0, 1048576, 0, "0x70"),
                _ => unreachable!(),
            };
            assert_eq!(
                event,
                serde_json::json!({
                    "backend":"fixture", "barcode":null, "catalogue_id":"MED-01", "cdb_opcode":"0x08", "data_direction":"in", "drive_id":"PLR-DRIVE", "element_status":null, "fault_id":1, "inner_called":false, "lba_after":lba, "lba_before":lba, "library_id":null, "mutation_summary":null, "operation":"read", "requested_bytes":requested, "returned_bytes":returned, "scenario_id":"plr2a1", "seed":"plr2a1", "sense":{"asc":"0x11", "ascq":"0x00", "eom":false, "fm":false, "ili":false, "information":null, "response_code":rc, "sk":"0x03"}, "state_delta":null, "status":"check_condition", "tape_alert":null, "tape_id":"TAIL"
                })
            );
        } else {
            assert!(o.events.is_empty());
        }
    }
}

/// Evidence is checked before any assertion about a captured record.
fn captured(o: &Observation) -> &TornTailEvidence {
    assert!(
        o.error.torn_tail().is_some(),
        "missing torn-tail evidence: {}",
        o.error
    );
    match &o.error.kind {
        AdmissionErrorKind::SuffixIo { .. } => {}
        AdmissionErrorKind::Io(io) => {
            assert!(matches!(
                io.kind,
                remanence_library::TapeIoErrorKind::IdentityInvalidated { .. }
            ));
            assert!(!io.completion_evidence().committed_contradiction());
        }
        other => panic!("recognition changed the refusal kind: {other:?}"),
    }
    o.error.torn_tail().unwrap()
}
#[test]
fn t1_open_first_read() {
    let o = observe("first");
    let e = captured(&o);
    assert_eq!(e.site, Some(TornTailSite::OpenFirstRead));
    assert_eq!(e.cursor, Some(context(UUID, SIZE, 0, 2).boundary));
    assert_eq!((e.file_start_lba, e.blocks_read, e.failing_lba), (2, 0, 2));
    assert!(e.aligned);
    assert!(e.delimiters.is_empty());
    assert!(e.head.blocks.is_empty());
    assert_eq!(e.head.identity, TornTailIdentity::Undecided);
    assert_eq!(e.read.opcode, Some(0x08));
    assert_eq!(e.read.transferred_bytes, Some(0));
    let sense = e.read.decoded.unwrap();
    assert_eq!((sense.key, sense.asc, sense.ascq), (3, 0x11, 0));
}
#[test]
fn t3_scan_delimiters() {
    let o = observe("after_file");
    let e = captured(&o);
    assert_eq!(e.delimiters, [9]);
    assert_eq!(e.site, Some(TornTailSite::OpenScan));
    assert_eq!(e.recognised, Recognised::TornEnd);
    assert_eq!((e.file_start_lba, e.blocks_read, e.failing_lba), (9, 2, 11));
    assert_eq!(e.cursor.unwrap().lba, 2);
    assert!(e.aligned);
    assert_eq!(e.head.blocks, remo());
}
#[test]
fn t4b_named_delimiters() {
    let o = observe("named_second");
    let e = captured(&o);
    assert_eq!(e.delimiters, [9]);
    assert_eq!(e.site, Some(TornTailSite::NamedFile { index: 1 }));
    assert_eq!(e.recognised, Recognised::TornEnd);
    assert_eq!((e.file_start_lba, e.blocks_read, e.failing_lba), (9, 2, 11));
    assert_eq!(e.cursor.unwrap().lba, 2);
    assert!(e.aligned);
    assert_eq!(e.head.blocks, remo());
    let Some(AdmissionEvidence::Returned { error, .. }) = o.error.evidence.as_deref() else {
        panic!("probe evidence")
    };
    assert!(
        error.any_torn_tail().is_none(),
        "record must move to the refusal"
    );
}
#[test]
fn t7_repaired_end() {
    let o = observe("repaired");
    let e = captured(&o);
    assert_eq!(e.site, Some(TornTailSite::NamedFile { index: 0 }));
    assert_eq!((e.blocks_read, e.failing_lba), (0, 2));
    assert_eq!(e.read.transferred_bytes, Some(0));
    assert_eq!(e.read.host_transferred_bytes, Some(0));
    assert!(e.read.residual_valid);
    assert_eq!(e.read.residual, Some(u64::from(SIZE)));
    let sense = e.read.decoded.unwrap();
    assert_eq!((sense.key, sense.asc, sense.ascq), (3, 0x14, 0));
    let expired = observe("expired");
    let e = captured(&expired);
    assert_eq!(e.recognised, Recognised::Timeout);
    assert_eq!(e.site, Some(TornTailSite::NamedFile { index: 0 }));
    assert_eq!(e.cursor, Some(context(UUID, SIZE, 0, 2).boundary));
    assert_eq!((e.file_start_lba, e.blocks_read, e.failing_lba), (2, 0, 2));
    assert!(expired
        .error
        .to_string()
        .starts_with("the drive did not answer the READ at LBA 2 within its time limit; "));
}
#[test]
fn t8_deferred_and_transferred_controls() {
    use remanence_library::outcome::Completion;
    for case in ["deferred", "moved"] {
        let o = observe(case);
        let AdmissionErrorKind::SuffixIo { source, .. } = &o.error.kind else {
            panic!("suffix IO")
        };
        let read = source.completion_evidence();
        assert_eq!(read.opcode, Some(0x08));
        assert_eq!(read.decoded.unwrap().key, 3);
        if case == "deferred" {
            assert!(read.decoded.unwrap().is_deferred());
            assert_eq!(read.completion, Completion::Unknown);
        } else {
            assert!(!read.decoded.unwrap().is_deferred());
            assert_eq!(read.completion, Completion::Known);
            assert_eq!(read.transferred_bytes, Some(1));
        }
        if case == "deferred" {
            assert!(!torn_tail_read(&read));
            assert!(o.error.any_torn_tail().is_none());
        } else {
            assert!(torn_tail_read(&read));
            let e = captured(&o);
            assert_eq!(e.site, Some(TornTailSite::OpenFirstRead));
            assert_eq!(e.recognised, Recognised::TornEnd);
            assert_eq!(e.cursor, Some(context(UUID, SIZE, 0, 2).boundary));
            assert_eq!((e.file_start_lba, e.blocks_read, e.failing_lba), (2, 0, 2));
            assert!(e.head.blocks.is_empty());
            assert!(e.aligned);
            assert_eq!(e.read.transferred_bytes, Some(1));
        }
    }
}
#[test]
fn t8_unscoped_scan() {
    let o = observe("unscoped");
    assert!(
        o.error.any_torn_tail().is_none(),
        "tail None must never capture, even partially"
    );
}
#[test]
fn t8_other_exclusions() {
    let identity = observe("identity");
    assert!(identity.error.any_torn_tail().is_none(), "identity");
    assert!(matches!(
        &identity.error.kind,
        AdmissionErrorKind::Io(io)
            if matches!(io.kind, remanence_library::TapeIoErrorKind::IdentityInvalidated { .. })
                && !io.completion_evidence().committed_contradiction()
    ));
    let o = observe("first");
    let e = captured(&o);
    let mut read = e.read.clone();
    for bytes in [Some(0), Some(1), None] {
        read.transferred_bytes = bytes;
        assert!(torn_tail_read(&read), "{bytes:?}");
    }
    read.transferred_bytes = Some(0);
    read.opcode = Some(0x11);
    assert!(!torn_tail_read(&read));
    read.opcode = Some(0x08);
    read.host_transferred_bytes = Some(1234);
    read.residual_valid = false;
    read.residual = None;
    assert!(torn_tail_read(&read));
    let mut primary = remanence_library::outcome::CompletionEvidence::unknown();
    primary.post_transfer = Some(Box::new(read));
    assert!(!torn_tail_read(&primary));
    assert!(AdmissionError::from("ordinary").any_torn_tail().is_none());
}

#[test]
fn t2_open_prefix_identities() {
    for (case, chunk_size) in [("remo", Some(SIZE)), ("plain", None)] {
        let o = observe(case);
        let e = captured(&o);
        assert_eq!(e.site, Some(TornTailSite::OpenScan));
        assert_eq!(e.cursor.unwrap().lba, 2);
        assert_eq!((e.file_start_lba, e.blocks_read, e.failing_lba), (2, 2, 4));
        assert!(e.aligned);
        assert_eq!(e.head.kind, Some(remanence_parity::TapeFileKind::Object));
        assert_eq!(e.head.bootstrap_magic, Some(false));
        assert_eq!(
            e.head.identity,
            TornTailIdentity::Object {
                object_id: ID.into(),
                chunk_size
            }
        );
    }
    let o = observe("bootstrap");
    let e = captured(&o);
    assert_eq!(e.head.bootstrap_magic, Some(true));
    assert_eq!(e.head.kind, Some(remanence_parity::TapeFileKind::Object));
    assert_eq!(e.head.identity, TornTailIdentity::Unrecognised);
}
#[test]
fn t2c_production_head_cap() {
    let o = observe("cap");
    let e = captured(&o);
    assert_eq!(
        e.head.blocks.iter().map(Vec::len).sum::<usize>(),
        4 * 1024 * 1024
    );
    assert_eq!(e.head.blocks, plain(4 * 1024 * 1024 + SIZE as usize)[..16]);
    assert_eq!((e.blocks_read, e.failing_lba), (19, 21));
    assert_eq!(e.head.identity, TornTailIdentity::Undecided);
    // Locate the complete PAX record in the actual readable fixture bytes, not the kept head.
    let world = o.world.lock().unwrap();
    let readable: Vec<u8> = world.tapes["TAIL"].records
        [e.file_start_lba as usize..e.failing_lba as usize]
        .iter()
        .flat_map(|record| match record {
            Record::Block(bytes) => bytes.iter().copied(),
            Record::Filemark | Record::ZeroBlock(_) => {
                panic!("the torn-object fixture must contain explicit byte blocks")
            }
        })
        .collect();
    let encoded = pax_id(format!("{ID}\n").as_bytes());
    let id_record = &encoded[512..];
    let record_start = readable
        .windows(id_record.len())
        .position(|bytes| bytes == id_record)
        .expect("complete object-id PAX record, including its newline, is readable");
    let record_end = record_start + id_record.len();
    assert!(record_start >= 4 * 1024 * 1024);
    assert!(record_end > 4 * 1024 * 1024 && record_end <= readable.len());
    let last_id_lba = e.file_start_lba + (record_end as u64 - 1) / u64::from(SIZE);
    assert!(last_id_lba < e.failing_lba);
}
#[test]
fn t4_named_identity_and_carriage() {
    let o = observe("named");
    let e = captured(&o);
    assert_eq!(e.site, Some(TornTailSite::NamedFile { index: 0 }));
    assert_eq!(e.head.identity, TornTailIdentity::Matches);
    assert_eq!(e.head.blocks, remo());
    let Some(AdmissionEvidence::Returned { error, .. }) = o.error.evidence.as_deref() else {
        panic!("probe evidence")
    };
    assert!(error.any_torn_tail().is_none());
}
#[test]
fn t5_named_mismatch_and_empty() {
    for (case, reason) in [
        ("different_remo", "named object identity differs"),
        ("different_plain", "named object header differs"),
    ] {
        let o = observe(case);
        let e = captured(&o);
        assert_eq!(e.head.identity, TornTailIdentity::Differs { reason });
    }
    let o = observe("named_empty");
    let e = captured(&o);
    assert_eq!(e.head.identity, TornTailIdentity::Undecided);
    assert!(e.head.blocks.is_empty());
    assert_eq!(e.head.kind, None);
    assert_eq!(e.head.bootstrap_magic, None);
}
/// Build only the global PAX header for precise reader-exhaustion boundaries.
fn pax_header(size: usize) -> Vec<u8> {
    let mut header = vec![0; 512];
    header[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    header[156] = b'g';
    header[257..263].copy_from_slice(b"ustar\0");
    header[148..156].fill(b' ');
    let sum: u64 = header.iter().map(|b| u64::from(*b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    header
}
fn pax_id(value: &[u8]) -> Vec<u8> {
    let mut len = 1 + 1 + b"REMANENCE.object_id=".len() + value.len();
    loop {
        let next = len.to_string().len() + 1 + b"REMANENCE.object_id=".len() + value.len();
        if next == len {
            break;
        }
        len = next;
    }
    let mut bytes = pax_header(len);
    bytes.extend(format!("{len} REMANENCE.object_id=").as_bytes());
    bytes.extend(value);
    bytes
}
fn memory_head(blocks: Vec<Vec<u8>>) -> TornTailHead {
    let mut head = TornTailEvidence::partial(
        0,
        blocks.len() as u64,
        false,
        vec![],
        blocks,
        remanence_library::outcome::CompletionEvidence::success(),
    )
    .head;
    head.observe_open(&UUID, SIZE);
    head
}
#[test]
fn t6_parser_exhaustion_and_identity() {
    use crate::catalogless_restore::{parse_plain_identity, HeadReader, PlainIdentityPrefix};
    for suffix in [
        b"".as_slice(),
        b"100 REM",
        b"100 REMANENCE.object_id=x",
        b"100 XXXXXXXXXXXXXXXXXXXX",
    ] {
        let mut bytes = pax_header(100);
        bytes.extend(suffix);
        assert_eq!(
            parse_plain_identity(bytes.as_slice()),
            PlainIdentityPrefix::Exhausted,
            "{suffix:?}"
        );
    }
    assert_eq!(
        parse_plain_identity(&[0; 511][..]),
        PlainIdentityPrefix::ShortHeader
    );
    assert_eq!(
        parse_plain_identity(&[0; 512][..]),
        PlainIdentityPrefix::NotHeader
    );
    let value = format!("{ID}\n").into_bytes();
    let bytes = pax_id(&value);
    assert_eq!(
        parse_plain_identity(bytes.as_slice()),
        PlainIdentityPrefix::Id(value)
    );
    let mut refused = pax_header(100);
    refused.push(b'x');
    assert_eq!(
        parse_plain_identity(refused.as_slice()),
        PlainIdentityPrefix::Invalid
    );
    assert_eq!(
        parse_plain_identity(pax_header(0).as_slice()),
        PlainIdentityPrefix::Invalid
    );
    let partial = plain(SIZE as usize + 100)[..1].to_vec();
    assert_eq!(
        parse_plain_identity(HeadReader::new(&partial)),
        PlainIdentityPrefix::Exhausted
    );
    assert_eq!(memory_head(partial).identity, TornTailIdentity::Undecided);
    // The memory reader concatenates exactly the bytes returned, with no geometry padding.
    let split = vec![bytes[..17].to_vec(), vec![], bytes[17..].to_vec()];
    assert_eq!(
        memory_head(split).identity,
        TornTailIdentity::Object {
            object_id: ID.into(),
            chunk_size: None
        }
    );
}
#[test]
fn t6_open_invalid_and_non_object_heads() {
    for value in [b"\n".as_slice(), b"x\n\n", &[0xff, b'\n'], b"x"] {
        let head = memory_head(vec![pax_id(value)]);
        let TornTailIdentity::Invalid { reason } = head.identity else {
            panic!("invalid id: {value:?}")
        };
        assert!(!reason.is_empty());
    }
    let head = memory_head(vec![b"REMO".to_vec()]);
    assert_eq!(
        head.identity,
        TornTailIdentity::Invalid {
            reason: "short envelope header".into()
        }
    );
    let mut bad = vec![0; 128];
    bad[..4].copy_from_slice(b"REMO");
    let expected = remanence_aead::RemObjectHeader::parse(bad.as_slice().try_into().unwrap())
        .unwrap_err()
        .to_string();
    assert_eq!(
        memory_head(vec![bad]).identity,
        TornTailIdentity::Invalid { reason: expected }
    );
    let mut replica = vec![0; SIZE as usize];
    replica[..8].copy_from_slice(
        &remanence_parity::tape_index_replica::derive_tape_index_replica_header_magic(&UUID),
    );
    let head = memory_head(vec![replica]);
    assert_eq!(
        head.kind,
        Some(remanence_parity::TapeFileKind::TapeIndexReplica)
    );
    assert_eq!(head.bootstrap_magic, Some(false));
    assert_eq!(head.identity, TornTailIdentity::Undecided);
    assert_eq!(
        memory_head(vec![vec![0; 512]]).identity,
        TornTailIdentity::Unrecognised
    );
    let head = memory_head(vec![]);
    assert_eq!(head.kind, None);
    assert_eq!(head.bootstrap_magic, None);
    assert_eq!(head.identity, TornTailIdentity::Undecided);
}

#[test]
fn t4_daemon_named_refusal_label() {
    let o = observe("named");
    let e = captured(&o);
    assert_eq!(e.head.identity, TornTailIdentity::Matches);
    let outcome = admission_error_outcome(&o.error);
    let expected = o.error.to_string();
    let typed = crate::tests::TypedRoot::open();
    let mut index = typed.catalog().write_handle();
    let runtime = index.library_runtime().unwrap();
    let cfg = crate::write_owner::TerminalWriteConfig {
        checkpoint_journal_dir: runtime.manifest().tape_root().to_path_buf(),
        authority: crate::write_owner::TerminalAuthority::Typed(runtime),
        io_memory: crate::io_memory::IoMemoryReservation::new(1024).unwrap(),
        mounted_endpoint: None,
    };
    let status = daemon_admission_error(
        remanence_state::AuditActor::System,
        &mut index,
        &cfg,
        UUID,
        o.error,
        &outcome,
    );
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(status.message(), format!("{expected}; append refusal cannot be durably fenced: tape has no Reprovision authority"));
    assert_eq!(
        status.metadata().get("remanence-retry").unwrap(),
        "operator"
    );
    assert!(index.list_active_tape_io_fences().unwrap().is_empty());
    assert_eq!(
        status.metadata().get("remanence-torn-tail").unwrap(),
        "inspect"
    );
}

/// FR1: the production forward collector retains the exact length of a short record.
#[test]
fn fr1_open_scan_keeps_short_record() {
    let o = observe("short_record");
    let e = captured(&o);
    assert_eq!(e.site, Some(TornTailSite::OpenScan));
    assert_eq!(e.cursor.unwrap().lba, 2);
    assert_eq!((e.file_start_lba, e.blocks_read, e.failing_lba), (2, 2, 4));
    assert!(!e.aligned);
    let expected = vec![remo().remove(0), vec![0x42; 37]];
    assert_eq!(
        e.head.blocks, expected,
        "kept bytes must include the short record at its returned length"
    );
}

/// Both predicates describe primary READs only; transfer accounting is retained.
#[test]
fn plr2ar_predicates() {
    use remanence_library::outcome::{Completion, CompletionEvidence};
    let o = observe("first");
    let mut read = captured(&o).read.clone();
    for bytes in [Some(0), Some(1), None] {
        read.transferred_bytes = bytes;
        assert!(torn_tail_read(&read));
        assert!(!timed_out_read(&read));
    }
    let mut timeout = CompletionEvidence::unknown();
    timeout.opcode = Some(0x08);
    timeout.host_status = Some(0x0003);
    assert_eq!(timeout.completion, Completion::Unknown);
    assert!(timed_out_read(&timeout));
    assert!(!torn_tail_read(&timeout));
    timeout.host_status = Some(0);
    assert!(!timed_out_read(&timeout));
    timeout.host_status = Some(0x0003);
    timeout.opcode = Some(0x11);
    assert!(!timed_out_read(&timeout));
    timeout.opcode = Some(0x08);
    timeout.completion = Completion::Known;
    assert!(!timed_out_read(&timeout));
}

/// Admission completes both the matched prefix and post-filemark eod records.
#[test]
fn plr2ar_own_closeout_reads() {
    let encoded = sidecar();
    for (case, count, marked) in [
        ("own_prefix", 2, false),
        ("own_empty", 0, false),
        ("own_mark", encoded.blocks.len(), true),
    ] {
        let o = observe(case);
        let e = captured(&o);
        assert!(matches!(o.error.kind, AdmissionErrorKind::Io(_)));
        assert_eq!(e.site, Some(TornTailSite::OwnCloseout));
        assert_eq!(e.recognised, Recognised::TornEnd);
        assert_eq!(e.cursor, Some(context(UUID, SIZE, 0, 6).boundary));
        assert!(e.aligned);
        if marked {
            let end = 6 + count as u64 + 1;
            assert_eq!(
                (e.file_start_lba, e.blocks_read, e.failing_lba),
                (end, 0, end)
            );
            assert!(e.head.blocks.is_empty());
            assert_eq!(e.delimiters, [end]);
        } else {
            assert_eq!(
                (e.file_start_lba, e.blocks_read, e.failing_lba),
                (6, count as u64, 6 + count as u64)
            );
            assert_eq!(e.head.blocks, encoded.blocks[..count]);
            assert!(e.delimiters.is_empty());
            if count > 0 {
                assert_eq!(
                    e.head.kind,
                    Some(remanence_parity::TapeFileKind::ParitySidecar)
                );
            }
        }
    }
}

/// Ended sessions attach both at empty EOD and after named/unnamed suffix files.
#[test]
fn plr2ar_ended_reads() {
    for case in ["ended_empty", "beyond", "beyond_named", "beyond_sidecar"] {
        let o = observe(case);
        let e = captured(&o);
        assert_eq!(e.recognised, Recognised::TornEnd);
        assert_eq!(e.cursor, Some(context(UUID, SIZE, 0, 2).boundary));
        assert!(e.aligned);
        if case == "ended_empty" {
            assert!(matches!(o.error.kind, AdmissionErrorKind::Io(_)));
            assert_eq!(e.site, Some(TornTailSite::EndedEod));
            assert_eq!((e.file_start_lba, e.blocks_read, e.failing_lba), (2, 0, 2));
            assert!(e.head.blocks.is_empty());
            assert!(e.delimiters.is_empty());
        } else {
            let named_end = if case == "beyond_named" { 9 } else { 2 };
            assert!(
                matches!(o.error.kind, AdmissionErrorKind::SuffixIo {start_lba, ..} if start_lba == named_end)
            );
            assert_eq!(e.site, Some(TornTailSite::EndedScan));
            if case == "beyond_sidecar" {
                let end = 2 + sidecar().blocks.len() as u64 + 1;
                assert_eq!(e.delimiters, [end]);
                assert_eq!(
                    (e.file_start_lba, e.blocks_read, e.failing_lba),
                    (end, 0, end)
                );
                assert!(e.head.blocks.is_empty());
            } else {
                assert_eq!(e.head.blocks, remo());
                let start = if case == "beyond_named" { 16 } else { 2 };
                assert_eq!(
                    (e.file_start_lba, e.blocks_read, e.failing_lba),
                    (start, 2, start + 2)
                );
                assert_eq!(
                    e.delimiters,
                    if case == "beyond_named" {
                        vec![9, 16]
                    } else {
                        vec![]
                    }
                );
            }
        }
    }
}

/// Only a session cursor recognises the one-shot damaged predecessor READ.
#[test]
fn plr2ar_cursor_proof() {
    let o = observe("cursor_session");
    let e = captured(&o);
    assert!(matches!(o.error.kind, AdmissionErrorKind::Io(_)));
    assert_eq!(e.site, Some(TornTailSite::CursorProof));
    assert_eq!(e.recognised, Recognised::DamagedFilemark);
    assert_eq!(e.cursor, Some(context(UUID, SIZE, 0, 2).boundary));
    assert_eq!((e.file_start_lba, e.blocks_read, e.failing_lba), (1, 0, 1));
    assert!(e.head.blocks.is_empty());
    assert!(e.delimiters.is_empty());
    assert!(e.aligned);
    let checkpoint = observe("cursor_checkpoint");
    assert!(checkpoint.error.any_torn_tail().is_none());
    assert!(
        matches!(checkpoint.error.kind, AdmissionErrorKind::Io(ref io) if matches!(io.kind, remanence_library::TapeIoErrorKind::IdentityInvalidated { proved: 0, current: 1 }))
    );
    assert!(matches!(
        &checkpoint.error.kind,
        AdmissionErrorKind::Io(io) if !io.completion_evidence().committed_contradiction()
    ));
}
