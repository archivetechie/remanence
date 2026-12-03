//! Rung D-R (design D r2, D1 and D1b): the verified whole-object read answers a
//! stored-byte integrity failure with DATA_LOSS, for objects of any length.
//!
//! `stream_one_object` is driven directly over a model drive. The drive-actor
//! fixtures in `write_owner/tests.rs` are private to that module, so the small
//! model-library and configuration fixtures below stand alone.

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

use remanence_chaos::model::{DeviceRole, ModelTransport, Record, VirtualTape, VirtualWorld};
use remanence_format::{write_rem_tar_object, RemTarFile, RemTarObjectLayout, RemTarObjectOptions};
use remanence_library::{TapeIoRuntimeConfig, VecBlockSink};
use remanence_parity::{FileRowsKind, FileRowsReport, ParityConfig, TapeFileEntry, TapeFileKind};
use remanence_state::{
    NativeObjectFileProjectionInput, NativeObjectInstanceProjectionInput,
    NativeObjectProjectionInput, ProvisionTapeInput, TapeJournalIndexInput,
    OBJECT_INSTANCE_REPRESENTATION_ENCRYPTED, OBJECT_INSTANCE_REPRESENTATION_UNKNOWN,
};
use tonic::Code;

use super::*;

const BLOCK: usize = 512;
const OBJECT_ID: &str = "d0d0d0d0-d0d0-4d0d-8d0d-d0d0d0d0d0d0";
const TAPE_UUID: [u8; 16] = [0xd5; 16];
const VOLTAG: &str = "DRCORR01";
const BAY: u16 = 0x0100;
const SLOT: u16 = 0x0400;
const MEMBER_1: &str = "member-1.bin";
const MEMBER_2: &str = "member-2.bin";

/// The same two-member object as `read_core`'s D-R tests: member 1 (the first
/// payload member, 3 chunks) has the first byte of its last chunk flipped, and
/// member 2 (12 chunks), the manifest and the tar EOF records follow it.
fn two_member_object_with_flipped_member_1() -> (Vec<Vec<u8>>, RemTarObjectLayout) {
    let mut opts = RemTarObjectOptions::new(
        OBJECT_ID,
        "caller-stored-corrupt",
        "2026-11-08T00:00:00Z",
        "d1d1d1d1-d1d1-4d1d-8d1d-d1d1d1d1d1d1",
    );
    opts.chunk_size = BLOCK;
    let member_1 = (0..1300)
        .map(|value| u8::try_from(value % 251).unwrap())
        .collect::<Vec<_>>();
    let member_2 = (0..12 * BLOCK)
        .map(|value| u8::try_from(value % 241).unwrap())
        .collect::<Vec<_>>();
    let files = [
        RemTarFile {
            path: MEMBER_1,
            file_id: "file-member-1",
            data: member_1.as_slice(),
            mtime: Some("0"),
            executable: Some(false),
        },
        RemTarFile {
            path: MEMBER_2,
            file_id: "file-member-2",
            data: member_2.as_slice(),
            mtime: Some("0"),
            executable: Some(false),
        },
    ];
    let mut sink = VecBlockSink::new();
    let layout = write_rem_tar_object(&mut sink, &opts, &files).expect("write object");
    let member = &layout.files[0];
    assert_eq!(member.path, MEMBER_1);
    let last = member
        .first_chunk_lba
        .expect("member 1 has payload chunks")
        .0
        + member.chunk_count
        - 1;
    let mut blocks = sink.blocks;
    blocks[usize::try_from(last).unwrap()][0] ^= 0x01;
    (blocks, layout)
}

/// A well-formed object of one member, `member-1.bin`, holding `data`.
fn one_member_object(data: &[u8]) -> (Vec<Vec<u8>>, RemTarObjectLayout) {
    let mut opts = RemTarObjectOptions::new(
        OBJECT_ID,
        "caller-stored-corrupt",
        "2026-11-08T00:00:00Z",
        "d1d1d1d1-d1d1-4d1d-8d1d-d1d1d1d1d1d1",
    );
    opts.chunk_size = BLOCK;
    let files = [RemTarFile {
        path: MEMBER_1,
        file_id: "file-member-1",
        data,
        mtime: Some("0"),
        executable: Some(false),
    }];
    let mut sink = VecBlockSink::new();
    let layout = write_rem_tar_object(&mut sink, &opts, &files).expect("write object");
    (sink.blocks, layout)
}

/// What the catalogue records of the object beyond its layout: the fields the empty-`file_id`
/// rule reads.
struct Catalogued {
    content_hash: Option<[u8; 32]>,
    representation: &'static str,
    stored_digest: Option<[u8; 32]>,
    /// Replaces the digest of every file row.
    row_sha256: Option<[u8; 32]>,
}

impl Catalogued {
    /// An object without a content hash on a plaintext copy: case 1 of the rule.
    fn without_content_hash() -> Self {
        Self {
            content_hash: None,
            representation: OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT,
            stored_digest: None,
            row_sha256: None,
        }
    }
}

/// Catalog the object as tape file 1 of the given provisioned no-parity tape.
fn project_object(
    index: &mut CatalogIndex,
    layout: &RemTarObjectLayout,
    catalogued: &Catalogued,
    tape_uuid: [u8; 16],
) {
    let encrypted = catalogued.representation == OBJECT_INSTANCE_REPRESENTATION_ENCRYPTED;
    let files = layout
        .files
        .iter()
        .map(|file| NativeObjectFileProjectionInput {
            object_id: OBJECT_ID.to_string(),
            file_id: file.file_id.clone(),
            path: file.path.clone(),
            size_bytes: file.size_bytes,
            file_sha256: catalogued
                .row_sha256
                .unwrap_or_else(|| file.file_sha256.expect("regular member hash"))
                .to_vec(),
            first_chunk_lba: file.first_chunk_lba.map(|lba| lba.0),
            chunk_count: file.chunk_count,
            mtime: Some("0".to_string()),
            executable: Some(false),
        })
        .collect::<Vec<_>>();
    index
        .project_native_object_and_committed_tape_file_bundle(
            NativeObjectProjectionInput {
                object_id: OBJECT_ID.to_string(),
                caller_object_id: Some("caller-stored-corrupt".to_string()),
                body_format: "rem-object-v1".to_string(),
                logical_size_bytes: Some(layout.files.iter().map(|file| file.size_bytes).sum()),
                content_hash: catalogued.content_hash.map(|hash| hash.to_vec()),
                metadata_hash: Some(layout.manifest_sha256.to_vec()),
                created_at_utc: Some("2026-11-08T00:00:00Z".to_string()),
            },
            &files,
            &[NativeObjectInstanceProjectionInput {
                object_id: OBJECT_ID.to_string(),
                tape_uuid,
                tape_file_number: 1,
                first_body_lba: 0,
                first_parity_data_ordinal: None,
                protected_until_ordinal: None,
                status: "committed".to_string(),
                representation: catalogued.representation.to_string(),
                recipient_epoch_ids: encrypted
                    .then(|| vec!["0123456789abcdef0123456789abcdef".into()]),
                metadata_frame_len: encrypted.then_some(64),
                plaintext_digest: None,
                stored_digest: catalogued.stored_digest.map(|digest| digest.to_vec()),
            }],
            TapeJournalIndexInput {
                tape_uuid,
                block_size: BLOCK as u32,
                scheme: None,
                journal_offset_bytes: 0,
            },
            &(&FileRowsReport {
                kind: FileRowsKind::Object,
                entries: vec![TapeFileEntry {
                    tape_file_number: 1,
                    kind: TapeFileKind::Object,
                    block_count: layout.projected_size_blocks,
                    physical_start_hint: Some(2),
                    object_id: Some(OBJECT_ID.to_string()),
                    first_parity_data_ordinal: None,
                    epoch_id: None,
                    protected_ordinal_start: None,
                    protected_ordinal_end_exclusive: None,
                    canonical_metadata_hash: None,
                    object_recovery_row: None,
                }],
                highest_protected_ordinal: 0,
                total_committed_ordinals: 0,
            })
                .try_into()
                .expect("file publication"),
        )
        .expect("project object");
}

fn open_model_library(world: Arc<Mutex<VirtualWorld>>) -> remanence_library::LibraryHandle {
    let library = world.lock().expect("world lock").library_snapshot();
    let policy = remanence_library::StaticAllowlist::new([library.serial.as_str()]);
    library
        .open_with(&policy, move |path| {
            let role = world
                .lock()
                .expect("world lock")
                .role_for_path(path)
                .expect("known model path");
            Ok(Box::new(ModelTransport::new(Arc::clone(&world), role)))
        })
        .expect("open model library")
}

fn discovery_report(
    library: &remanence_library::LibraryHandle,
) -> remanence_library::DiscoveryReport {
    remanence_library::DiscoveryReport {
        unattached_drives: Vec::new(),
        complete: true,
        incomplete_evidence: Vec::new(),
        libraries: vec![library.library().clone()],
        warnings: Vec::new(),
    }
}

/// A library-placed actor configuration; `stream_one_object` reads only its
/// `tape_io` and `io_memory`.
fn write_owner_config(
    root: &crate::tests::TypedRoot,
    library: &remanence_library::LibraryHandle,
    tape_io: TapeIoConfig,
) -> WriteOwnerConfig {
    let serial = library.library().serial.clone();
    let catalog = root.catalog();
    WriteOwnerConfig {
        authority: crate::write_owner::TerminalAuthority::Typed(catalog.library_runtime().unwrap()),
        catalog,
        index_path: root.paths().sqlite_path.clone(),
        report: discovery_report(library),
        policy: remanence_library::StaticAllowlist::new([serial.as_str()]),
        reservations: Arc::new(HashMap::new()),
        placement: crate::write_owner::ActorPlacement::Library(
            crate::write_owner::LibraryActorContext {
                opener: crate::write_owner::LibraryActorContext::shared_opener(|l, p| l.open(p)),
                serial: serial.clone(),
                snapshot: Arc::new(RwLock::new(Arc::new(crate::LibrarySnapshot {
                    report: discovery_report(library),
                    captured_at: OffsetDateTime::UNIX_EPOCH,
                }))),
            },
        ),
        snapshot_miss_alarm: 1,
        managed_library_serials: Arc::new(HashSet::from([serial])),
        cleaning: remanence_state::CleaningConfig::default(),
        tape_io,
        tape_pools: Vec::new(),
        verification_route: remanence_parity::VerificationRoute::Walk,
        io_memory: crate::io_memory::IoMemoryReservation::new(64 * 1024 * 1024)
            .expect("I/O memory manager"),
        write_admissions: crate::write_owner::WriteAdmissionCoordinator::default(),
        checkpoint_journal_dir: root.paths().journal_dir.join("tapes"),
        checkpoint_max_bytes: remanence_state::DEFAULT_CHECKPOINT_MAX_BYTES,
        checkpoint_max_objects: remanence_state::DEFAULT_CHECKPOINT_MAX_OBJECTS,
        checkpoint_max_age_seconds: remanence_state::DEFAULT_CHECKPOINT_MAX_AGE_SECONDS,
        session_idle_seconds: 1800,
        lifecycle: None,
        changer_ready_wait: remanence_library::ChangerReadyWait::default(),
        calibration_store: remanence_state::CalibrationControlStore::open(
            &root.paths().calibration_dir,
        )
        .expect("open calibration store"),
    }
}

struct ModelObjectRead {
    result: Result<(), Status>,
    /// READ(6) commands the drive saw during `stream_one_object`.
    reads: usize,
    block_count: u64,
    /// `file_range_read_request` for an empty `file_id` and the whole range, asked after the
    /// command log was cleared and before `stream_one_object`.
    ranged: Result<crate::read_core::PlaintextFileRangeReadRequest, Status>,
    /// Commands any model device saw after the log was cleared, over both calls.
    commands: usize,
}

/// The corrupt two-member object, catalogued without a content hash.
fn read_corrupt_object_through_model_drive(read_batch_blocks: u32) -> ModelObjectRead {
    let (blocks, layout) = two_member_object_with_flipped_member_1();
    read_object_through_model_drive(
        blocks,
        &layout,
        &Catalogued::without_content_hash(),
        read_batch_blocks,
    )
}

/// Write the object's blocks to tape file 1 of a model cartridge and catalogue it as
/// `catalogued` says, open the drive with `read_batch_blocks` per READ and a two-buffer staging
/// ring, set it to fixed reads as a read session does, and ask both read functions for the
/// object with an empty `file_id`: `file_range_read_request`, then `stream_one_object` with the
/// minimum reservoir for that batch.
fn read_object_through_model_drive(
    blocks: Vec<Vec<u8>>,
    layout: &RemTarObjectLayout,
    catalogued: &Catalogued,
    read_batch_blocks: u32,
) -> ModelObjectRead {
    read_object_through_model_drive_with_setup(
        blocks,
        layout,
        catalogued,
        read_batch_blocks,
        &[],
        None,
        |_, _| {},
    )
}

/// Provision additional tapes and finish catalogue setup after projection, before either read
/// or the model command-log measurement. The session always stays on `TAPE_UUID`.
/// Refusal tests check the ranged route immediately, so a mutation that admits that route
/// cannot hide its failure behind a whole read that should never have been attempted.
fn read_object_through_model_drive_with_setup(
    blocks: Vec<Vec<u8>>,
    layout: &RemTarObjectLayout,
    catalogued: &Catalogued,
    read_batch_blocks: u32,
    additional_tapes: &[([u8; 16], &str)],
    ranged_refusal_test: Option<&str>,
    setup: impl FnOnce(&crate::tests::TypedRoot, &mut CatalogIndex),
) -> ModelObjectRead {
    let tapes = std::iter::once((TAPE_UUID, VOLTAG)).chain(additional_tapes.iter().copied());
    let root = crate::tests::TypedRoot::open_with_tape_inputs(tapes.map(|(tape_uuid, voltag)| {
        (
            ProvisionTapeInput {
                tape_uuid,
                voltag: voltag.into(),
                block_size: BLOCK as u32,
                parity: ParityConfig::None,
                force: false,
            },
            remanence_state::LabelProvenance::Operator,
            Some(remanence_state::MediaObservation {
                generation: remanence_state::LtoGen::Lto9,
                source: remanence_state::GenerationSource::Operator,
            }),
        )
    }));
    let mut index = root.catalog().write_handle();
    project_object(&mut index, layout, catalogued, TAPE_UUID);
    setup(&root, &mut index);

    let mut tape = VirtualTape::empty(64 * 1024 * 1024, BLOCK as u32);
    tape.records = std::iter::once(Record::Block(vec![0; BLOCK]))
        .chain([Record::Filemark])
        .chain(blocks.into_iter().map(Record::Block))
        .chain([Record::Filemark])
        .collect();
    tape.written_bytes = tape
        .records
        .iter()
        .filter(|record| matches!(record, Record::Block(_)))
        .count() as u64
        * BLOCK as u64;
    let mut world =
        VirtualWorld::single_drive("LIB-STORED-CORRUPT", BAY, "DRV-STORED-CORRUPT", SLOT, 1);
    world.put_tape_in_drive(BAY, VOLTAG, Some(SLOT), tape);
    let world = Arc::new(Mutex::new(world));
    let mut library = open_model_library(Arc::clone(&world));
    let serial = library.library().serial.clone();
    crate::drive_collection::observe_drive_catalog_from_libraries(
        &mut index,
        [library.library()],
        &HashSet::from([serial.clone()]),
    )
    .unwrap();
    let policy = remanence_library::StaticAllowlist::new([serial.as_str()]);
    let ring_buffers = 2;
    let mut drive = library
        .open_drive_with_tape_io(
            BAY,
            &policy,
            TapeIoRuntimeConfig {
                staging_ring_buffers: ring_buffers,
                write_batch_blocks: read_batch_blocks,
                read_batch_blocks,
                ..TapeIoRuntimeConfig::default()
            },
        )
        .expect("open model drive");
    crate::write_owner::terminal_inventory::prepare_drive_for_read(
        &index,
        &mut drive,
        &TAPE_UUID,
        Uuid::new_v4(),
    )
    .expect("fixed read mode");
    let tape_io = TapeIoConfig {
        read_reservoir_bytes: BLOCK as u64 * u64::from(read_batch_blocks) * u64::from(ring_buffers),
        ..TapeIoConfig::default()
    };
    let cfg = write_owner_config(&root, &library, tape_io);
    world.lock().expect("world lock").command_log.clear();

    let ranged = file_range_read_request(&index, &TAPE_UUID, OBJECT_ID, "", 0, 0);
    if let Some(test) = ranged_refusal_test {
        assert_case_4_refusal(test, ranged.as_ref().map(|_| ()).map_err(Clone::clone));
    }
    let (chunk_tx, _chunk_rx) = crate::read_core::read_stream_channel(0);
    let result = stream_one_object(
        &mut index,
        &mut drive,
        &cfg,
        Uuid::new_v4(),
        &TAPE_UUID,
        OBJECT_ID,
        0,
        chunk_tx,
    );
    let world = world.lock().expect("world lock");
    let reads = world
        .command_log
        .iter()
        .filter(|command| command.role == DeviceRole::Drive { bay: BAY } && command.opcode == 0x08)
        .count();
    ModelObjectRead {
        result,
        reads,
        block_count: layout.projected_size_blocks,
        ranged,
        commands: world.command_log.len(),
    }
}

fn assert_stored_corrupt_data_loss(test: &str, read: ModelObjectRead) {
    let status = read
        .result
        .expect_err("a flipped stored byte must refuse the whole-object read");
    eprintln!(
        "{test}: READ commands {} of {} blocks; status {:?} {:?}; remanence-retry {:?}",
        read.reads,
        read.block_count,
        status.code(),
        status.message(),
        status.metadata().get("remanence-retry")
    );
    assert_eq!(status.code(), Code::DataLoss, "{test}: {status:?}");
    assert!(
        status
            .message()
            .starts_with(&format!("read object: file digest mismatch for {MEMBER_1}")),
        "{test}: {}",
        status.message()
    );
    assert!(
        status.metadata().get("remanence-retry").is_none(),
        "{test}: DATA_LOSS carries no retry metadata"
    );
    assert!(
        status.metadata().get("remanence-finding").is_none(),
        "{test}: DATA_LOSS carries no finding metadata"
    );
}

/// Rung D-R, T3 (D1 and D1b): one block per READ and the minimum reservoir, so
/// the decoder fails on member 1 while the submitter is still feeding; the
/// client is sent DATA_LOSS with the digest text.
#[test]
fn whole_object_read_answers_data_loss_when_the_object_spans_read_batches() {
    let read = read_corrupt_object_through_model_drive(1);
    assert!(
        read.reads > 1 && (read.reads as u64) < read.block_count,
        "T3 must span READ batches and stop early: {} of {}",
        read.reads,
        read.block_count
    );
    assert_stored_corrupt_data_loss("T3", read);
}

/// Rung D-R, T5 (D1): the whole object in one READ batch; the digest failure
/// reaches the mapper and the client is sent DATA_LOSS.
#[test]
fn whole_object_read_answers_data_loss_when_the_object_is_one_read_batch() {
    let read = read_corrupt_object_through_model_drive(64);
    assert_eq!(read.reads, 1, "T5 reads the object in one batch");
    assert_stored_corrupt_data_loss("T5", read);
}

const CASE_4_REFUSAL: &str =
    "empty file_id read refused: this copy holds no bytes that hash to the object's content hash";

fn assert_case_4_refusal(test: &str, result: Result<(), Status>) {
    let status = result.expect_err("case 4 refuses the read");
    assert_eq!(
        status.code(),
        Code::FailedPrecondition,
        "{test}: {status:?}"
    );
    assert_eq!(status.message(), CASE_4_REFUSAL, "{test}");
    assert!(status.metadata().is_empty(), "{test}: {status:?}");
}

/// SW-R1 T5 (i), case 1: an object without a content hash keeps the refusal the ranged read had
/// before the rule, for an object of two file rows.
#[test]
fn empty_file_id_read_of_an_object_without_content_hash_is_unchanged() {
    let mut read = read_corrupt_object_through_model_drive(64);
    let ranged = std::mem::replace(&mut read.ranged, Err(Status::ok("taken")));
    let status = ranged.expect_err("two file rows refuse the ranged read");
    assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
    assert_eq!(
        status.message(),
        "empty file_id ranged reads require exactly one object file row; found 2"
    );
    // The whole read asks nothing of the rule's digests: it reads the tape and finds the
    // flipped byte, as it did before the rule.
    assert!(
        read.reads >= 1 && read.commands >= read.reads,
        "the whole read reads the tape: {} READs of {} commands",
        read.reads,
        read.commands
    );
    assert_stored_corrupt_data_loss("T5 (i)", read);
}

/// SW-R1 T5 (i), case 1, on a sound object: without a content hash an object of two members
/// keeps both refusals it had before the rule, the ranged read's from the catalogue and the
/// whole read's after it has read the object.
#[test]
fn empty_file_id_read_of_a_sound_object_without_content_hash_is_unchanged() {
    let (mut blocks, layout) = two_member_object_with_flipped_member_1();
    let member = &layout.files[0];
    let last = member
        .first_chunk_lba
        .expect("member 1 has payload chunks")
        .0
        + member.chunk_count
        - 1;
    blocks[usize::try_from(last).unwrap()][0] ^= 0x01;
    let read =
        read_object_through_model_drive(blocks, &layout, &Catalogued::without_content_hash(), 64);
    let status = read
        .ranged
        .expect_err("two file rows refuse the ranged read");
    assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
    assert_eq!(
        status.message(),
        "empty file_id ranged reads require exactly one object file row; found 2"
    );
    assert!(read.reads >= 1, "the whole read reads the object");
    let status = read
        .result
        .expect_err("two payload members fail the whole read");
    assert_eq!(status.code(), Code::Internal, "{status:?}");
    assert_eq!(
        status.message(),
        "finish payload stream: object contains 2 payload entries; single-file restore only \
         (no --path in v1)"
    );
}

/// SW-R1 T5 (ii), case 4: a plaintext copy of an object with two file rows whose stored digest
/// is not the content hash holds no bytes that hash to it, and the read is refused.
#[test]
fn empty_file_id_read_is_refused_when_the_stored_digest_is_not_the_content_hash() {
    let (blocks, layout) = two_member_object_with_flipped_member_1();
    let read = read_object_through_model_drive(
        blocks,
        &layout,
        &Catalogued {
            content_hash: Some([0x11; 32]),
            stored_digest: Some([0x22; 32]),
            ..Catalogued::without_content_hash()
        },
        64,
    );
    assert_case_4_refusal("T5 (ii) ranged", read.ranged.map(|_| ()));
    assert_case_4_refusal("T5 (ii) whole", read.result);
    assert_eq!(read.commands, 0, "T5 (ii): a refusal issues no command");
}

/// SW-R1 T5 (iii), case 4: an encrypted copy is refused even when the object's one file row has
/// the content hash as its digest, since cases 2 and 3 require a plaintext copy.
#[test]
fn empty_file_id_read_is_refused_for_an_encrypted_copy() {
    let (blocks, layout) = one_member_object(b"one member of an encrypted copy");
    let member_sha256 = layout.files[0].file_sha256.expect("regular member hash");
    let read = read_object_through_model_drive(
        blocks,
        &layout,
        &Catalogued {
            content_hash: Some(member_sha256),
            representation: OBJECT_INSTANCE_REPRESENTATION_ENCRYPTED,
            stored_digest: Some(member_sha256),
            row_sha256: None,
        },
        64,
    );
    assert_case_4_refusal("T5 (iii) ranged", read.ranged.map(|_| ()));
    assert_case_4_refusal("T5 (iii) whole", read.result);
    assert_eq!(read.commands, 0, "T5 (iii): a refusal issues no command");
}

/// PGL-TEST-R T2: an unknown representation cannot use either matching digest to answer a read.
#[test]
fn empty_file_id_read_is_refused_for_an_unknown_copy() {
    let (blocks, layout) = one_member_object(b"one member of an unknown copy");
    let member_sha256 = layout.files[0].file_sha256.expect("regular member hash");
    let read = read_object_through_model_drive_with_setup(
        blocks,
        &layout,
        &Catalogued {
            content_hash: Some(member_sha256),
            representation: OBJECT_INSTANCE_REPRESENTATION_UNKNOWN,
            stored_digest: Some(member_sha256),
            row_sha256: Some(member_sha256),
        },
        64,
        &[],
        Some("T2 ranged"),
        |_, _| {},
    );
    assert_case_4_refusal("T2 ranged", read.ranged.map(|_| ()));
    assert_case_4_refusal("T2 whole", read.result);
    assert_eq!(read.commands, 0, "T2: a refusal issues no command");
}

/// PGL-TEST-R T3: the stored digest's bytes match, but its recorded algorithm is not SHA-256.
/// Read the SQL plant through the catalogue before either route can use it.
#[test]
fn empty_file_id_read_is_refused_for_another_stored_digest_algorithm() {
    let (blocks, layout) = two_member_object_with_flipped_member_1();
    let read = read_object_through_model_drive_with_setup(
        blocks,
        &layout,
        &Catalogued {
            content_hash: Some([0x11; 32]),
            stored_digest: Some([0x11; 32]),
            ..Catalogued::without_content_hash()
        },
        64,
        &[],
        Some("T3 ranged"),
        |root, index| {
            let connection = rusqlite::Connection::open(&root.paths().sqlite_path).unwrap();
            assert_eq!(
                connection
                    .execute(
                        "update object_instances set stored_digest_algorithm = 'blake3' where object_id = ?1",
                        [OBJECT_ID],
                    )
                    .unwrap(),
                1,
                "T3: plant exactly one copy"
            );
            let object = index.get_native_object(OBJECT_ID).unwrap().unwrap();
            assert_eq!(object.instances.len(), 1);
            let copy = &object.instances[0];
            assert_eq!(copy.stored_digest_algorithm.as_deref(), Some("blake3"));
            assert_eq!(copy.stored_digest.as_deref(), Some([0x11; 32].as_slice()));
            assert_eq!(object.content_hash.as_deref(), Some([0x11; 32].as_slice()));
        },
    );
    assert_case_4_refusal("T3 ranged", read.ranged.map(|_| ()));
    assert_case_4_refusal("T3 whole", read.result);
    assert_eq!(read.commands, 0, "T3: a refusal issues no command");
}

/// PGL-TEST-R T4: a sole file row and a plaintext copy both have digests other than the content
/// hash, so neither the sole-member nor the stored-object branch may answer the read.
#[test]
fn empty_file_id_read_is_refused_when_neither_sole_member_nor_stored_digest_matches() {
    let (blocks, layout) = one_member_object(b"one member with other catalogued digests");
    let read = read_object_through_model_drive_with_setup(
        blocks,
        &layout,
        &Catalogued {
            content_hash: Some([0x11; 32]),
            row_sha256: Some([0x22; 32]),
            stored_digest: Some([0x33; 32]),
            ..Catalogued::without_content_hash()
        },
        64,
        &[],
        Some("T4 ranged"),
        |_, _| {},
    );
    assert_case_4_refusal("T4 ranged", read.ranged.map(|_| ()));
    assert_case_4_refusal("T4 whole", read.result);
    assert_eq!(read.commands, 0, "T4: a refusal issues no command");
}

/// PGL-TEST-R T5: another tape's matching copy cannot authorize a read on the session's tape.
/// Both copies use tape file 1, so choosing the other copy would resolve a real session file.
#[test]
fn empty_file_id_read_is_refused_when_only_another_tapes_copy_matches() {
    const OTHER_TAPE_UUID: [u8; 16] = [0xd6; 16];
    let (blocks, layout) = two_member_object_with_flipped_member_1();
    let read = read_object_through_model_drive_with_setup(
        blocks,
        &layout,
        &Catalogued {
            content_hash: Some([0x11; 32]),
            stored_digest: Some([0x22; 32]),
            ..Catalogued::without_content_hash()
        },
        64,
        &[(OTHER_TAPE_UUID, "DRCORR02")],
        Some("T5 ranged"),
        |_, index| {
            project_object(
                index,
                &layout,
                &Catalogued {
                    content_hash: Some([0x11; 32]),
                    stored_digest: Some([0x11; 32]),
                    ..Catalogued::without_content_hash()
                },
                OTHER_TAPE_UUID,
            );
            let object = index.get_native_object(OBJECT_ID).unwrap().unwrap();
            assert_eq!(object.content_hash.as_deref(), Some([0x11; 32].as_slice()));
            assert_eq!(object.instances.len(), 2, "T5: both copies are catalogued");
            for (tape_uuid, digest) in [(TAPE_UUID, [0x22; 32]), (OTHER_TAPE_UUID, [0x11; 32])] {
                let copy = object
                    .instances
                    .iter()
                    .find(|copy| copy.tape_uuid.as_slice() == tape_uuid)
                    .expect("the copy is on the expected tape");
                assert_eq!(copy.tape_file_number, 1);
                assert_eq!(
                    copy.representation,
                    OBJECT_INSTANCE_REPRESENTATION_PLAINTEXT
                );
                assert_eq!(copy.stored_digest_algorithm.as_deref(), Some("sha256"));
                assert_eq!(copy.stored_digest.as_deref(), Some(digest.as_slice()));
            }
        },
    );
    assert_case_4_refusal("T5 ranged", read.ranged.map(|_| ()));
    assert_case_4_refusal("T5 whole", read.result);
    assert_eq!(read.commands, 0, "T5: a refusal issues no command");
}

/// SW-R1 T5 (iv), case 2: the catalogue's one file row has the content hash as its digest, and
/// the tape holds a well-formed object, with the catalogued manifest digest, whose member is
/// other bytes. Nothing in the object on tape is inconsistent, so only the comparison with the
/// content hash can tell: the whole read ends with DATA_LOSS.
#[test]
fn whole_read_of_a_sole_member_that_is_not_the_content_hash_answers_data_loss() {
    use sha2::{Digest, Sha256};
    let catalogued_member = b"the member the catalogue records";
    let (blocks, layout) = one_member_object(b"another member, of an object sound in itself");
    let content_hash: [u8; 32] = Sha256::digest(catalogued_member).into();
    assert_ne!(Some(content_hash), layout.files[0].file_sha256);
    let read = read_object_through_model_drive(
        blocks,
        &layout,
        &Catalogued {
            content_hash: Some(content_hash),
            row_sha256: Some(content_hash),
            ..Catalogued::without_content_hash()
        },
        64,
    );
    read.ranged
        .expect("case 2 resolves the sole file row for a range");
    assert!(read.reads >= 1, "the whole read reads the object");
    let status = read
        .result
        .expect_err("the member read is not the bytes of the content hash");
    assert_eq!(status.code(), Code::DataLoss, "{status:?}");
    assert_eq!(
        status.message(),
        "read object: the bytes read do not hash to the object's content hash"
    );
    assert!(status.metadata().is_empty(), "{status:?}");
}

/// Names every `FormatError` variant; a new variant fails to compile here
/// until T1 constructs it.
fn format_error_variant(err: &FormatError) -> &'static str {
    match err {
        FormatError::InvalidInput(_) => "InvalidInput",
        FormatError::Layout(_) => "Layout",
        FormatError::Parse(_) => "Parse",
        FormatError::UstarChecksumMismatch { .. } => "UstarChecksumMismatch",
        FormatError::UnsupportedTarTypeflag { .. } => "UnsupportedTarTypeflag",
        FormatError::ChunkAlignmentViolation { .. } => "ChunkAlignmentViolation",
        FormatError::ChunkSizeMismatch { .. } => "ChunkSizeMismatch",
        FormatError::InvalidPath(_) => "InvalidPath",
        FormatError::InvalidHardlinkTarget { .. } => "InvalidHardlinkTarget",
        FormatError::TruncatedPayload => "TruncatedPayload",
        FormatError::PaxRecordMalformed(_) => "PaxRecordMalformed",
        FormatError::Cbor(_) => "Cbor",
        FormatError::ManifestDigestMismatch => "ManifestDigestMismatch",
        FormatError::ManifestInvalid(_) => "ManifestInvalid",
        FormatError::FileDigestMismatch { .. } => "FileDigestMismatch",
        FormatError::InnerObjectMismatch { .. } => "InnerObjectMismatch",
        FormatError::Aead(_) => "Aead",
        FormatError::UnsupportedOperation(_) => "UnsupportedOperation",
        FormatError::UnsupportedFeature(_) => "UnsupportedFeature",
        FormatError::UnsupportedFormatGate { .. } => "UnsupportedFormatGate",
        FormatError::IncompleteBlockWrite { .. } => "IncompleteBlockWrite",
        FormatError::SourceIo { .. } => "SourceIo",
        FormatError::RestoreDestination(_) => "RestoreDestination",
        FormatError::TapeIo(_) => "TapeIo",
    }
}

const FORMAT_ERROR_VARIANTS: [&str; 24] = [
    "InvalidInput",
    "Layout",
    "Parse",
    "UstarChecksumMismatch",
    "UnsupportedTarTypeflag",
    "ChunkAlignmentViolation",
    "ChunkSizeMismatch",
    "InvalidPath",
    "InvalidHardlinkTarget",
    "TruncatedPayload",
    "PaxRecordMalformed",
    "Cbor",
    "ManifestDigestMismatch",
    "ManifestInvalid",
    "FileDigestMismatch",
    "InnerObjectMismatch",
    "Aead",
    "UnsupportedOperation",
    "UnsupportedFeature",
    "UnsupportedFormatGate",
    "IncompleteBlockWrite",
    "SourceIo",
    "RestoreDestination",
    "TapeIo",
];

fn every_format_error() -> Vec<FormatError> {
    use remanence_format::error::FormatGate;
    vec![
        FormatError::invalid("caller input"),
        FormatError::layout("layout overflow"),
        FormatError::parse("bad header"),
        FormatError::UstarChecksumMismatch {
            stored: 4321,
            computed: 4322,
        },
        FormatError::UnsupportedTarTypeflag { typeflag: 0x58 },
        FormatError::ChunkAlignmentViolation {
            path: MEMBER_1.to_string(),
            data_offset: 7,
        },
        FormatError::ChunkSizeMismatch {
            advertised: 512,
            supplied: 4096,
        },
        FormatError::invalid_path("../escape"),
        FormatError::InvalidHardlinkTarget {
            path: "link".to_string(),
            target: "missing".to_string(),
        },
        FormatError::TruncatedPayload,
        FormatError::PaxRecordMalformed("12 path=".to_string()),
        FormatError::cbor("encode"),
        FormatError::ManifestDigestMismatch,
        FormatError::manifest_invalid("files missing"),
        FormatError::file_digest_mismatch(MEMBER_1, &[0x11; 32], &[0x22; 32]),
        FormatError::inner_object_mismatch(FormatGate::ObjectId, "inner object id"),
        FormatError::Aead(remanence_aead::RemObjectAeadError::InvalidMagicBytes),
        FormatError::unsupported("ranged write"),
        FormatError::UnsupportedFeature("sparse files".to_string()),
        FormatError::UnsupportedFormatGate {
            gate: FormatGate::FormatId,
            message: "format id".to_string(),
        },
        FormatError::IncompleteBlockWrite {
            expected_bytes: 512,
            bytes_written: 0,
            early_warning: false,
            end_of_medium: true,
        },
        FormatError::SourceIo {
            context: "write payload".to_string(),
            source: std::io::Error::other("client went away"),
        },
        FormatError::RestoreDestination("exists".to_string()),
        FormatError::TapeIo(remanence_library::TapeIoError::new(
            remanence_library::TapeIoErrorKind::OperationFailed("drive refused".to_string()),
        )),
    ]
}

/// Rung D-R, T1 (D1): the read-path mapper answers DATA_LOSS, with the message
/// unchanged and no retry metadata, for exactly the three stored-byte integrity
/// failures, and delegates every other variant to `status_from_format_error`.
#[test]
fn read_object_mapper_answers_data_loss_only_for_stored_byte_integrity_failures() {
    let errors = every_format_error();
    let constructed = errors.iter().map(format_error_variant).collect::<Vec<_>>();
    assert_eq!(
        constructed, FORMAT_ERROR_VARIANTS,
        "T1 constructs every FormatError variant once"
    );
    for err in &errors {
        let message = format!("read object: {err}");
        let status = status_from_read_object_error(err, message.clone());
        match err {
            FormatError::FileDigestMismatch { .. }
            | FormatError::ManifestDigestMismatch
            | FormatError::UstarChecksumMismatch { .. } => {
                assert_eq!(status.code(), Code::DataLoss, "{err}");
                assert_eq!(status.message(), message, "{err}");
                assert!(
                    status.metadata().is_empty(),
                    "{err}: DATA_LOSS carries no retry metadata: {:?}",
                    status.metadata()
                );
            }
            _ => {
                let shared = status_from_format_error(err, message.clone());
                assert_eq!(status.code(), shared.code(), "{err}");
                assert_eq!(status.message(), shared.message(), "{err}");
                assert_eq!(
                    status.metadata().get("remanence-retry"),
                    shared.metadata().get("remanence-retry"),
                    "{err}"
                );
                assert_eq!(status.metadata().len(), shared.metadata().len(), "{err}");
            }
        }
    }
}
