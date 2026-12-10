//! Exact-sense transport tests for append proof and its structural write gate.
use super::*;
use remanence_chaos::model::{DeviceRole, ModelTransport, Record, VirtualTape, VirtualWorld};
use remanence_library::{
    transport::TransferOutcome, BlockSink, DriveHandleSink, ScsiError, SgTransport, StaticAllowlist,
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

const UUID: [u8; 16] = [0x42; 16];
const SIZE: u32 = 4096;
type World = Arc<Mutex<VirtualWorld>>;
type ProbeResponse = Arc<Mutex<Option<(Vec<u8>, u32)>>>;
struct ProbeTransport {
    inner: ModelTransport,
    last_read_fixed: bool,
    response: ProbeResponse,
    fail_read_after: Arc<Mutex<Option<usize>>>,
    response_skip: Arc<Mutex<usize>>,
    omit_kernel_residual: Arc<Mutex<bool>>,
    position_fault: Arc<Mutex<Option<(u64, u32)>>>,
    reported_partition: Arc<Mutex<u32>>,
    position_fault_min_lba: Arc<Mutex<u64>>,
    commands: Arc<Mutex<Vec<u8>>>,
}
impl SgTransport for ProbeTransport {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.commands.lock().unwrap().push(cdb[0]);
        if cdb[0] == 0x08 {
            self.last_read_fixed = cdb[1] & 1 != 0;
            let mut countdown = self.fail_read_after.lock().unwrap();
            if let Some(remaining) = countdown.as_mut() {
                if *remaining == 0 {
                    *countdown = None;
                    return Err(ScsiError::CheckCondition {
                        sense: vec![0x70, 0, 4, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x44, 0, 0, 0, 0, 0],
                        bytes_transferred: 0,
                    });
                }
                *remaining -= 1;
            }
            let mut skip = self.response_skip.lock().unwrap();
            let response = if *skip > 0 {
                *skip -= 1;
                None
            } else {
                self.response.lock().unwrap().take()
            };
            if let Some((sense, bytes_transferred)) = response {
                return Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                });
            }
        }
        let mut result = self.inner.execute_in(cdb, buf);
        if cdb[0] == 0x08 && *self.omit_kernel_residual.lock().unwrap() {
            if let Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred,
            }) = &mut result
            {
                if cdb[1] & 1 == 0
                    && sense.len() >= 7
                    && (sense[2] & 0x80 != 0 || sense[2] & 15 == 8)
                {
                    sense[0] |= 0x80;
                    sense[3..7]
                        .copy_from_slice(&(buf.len() as u32 - *bytes_transferred).to_be_bytes());
                }
                *bytes_transferred = buf.len() as u32;
            }
        }
        if cdb[0] == 0x34 && result.is_ok() {
            buf[4..8].copy_from_slice(&self.reported_partition.lock().unwrap().to_be_bytes());
            let commands = self.commands.lock().unwrap();
            if commands.len() >= 2
                && commands[commands.len() - 2] == 0x08
                && u64::from_be_bytes(buf[8..16].try_into().unwrap())
                    >= *self.position_fault_min_lba.lock().unwrap()
                && (*self.position_fault_min_lba.lock().unwrap() == 0 || self.last_read_fixed)
            {
                if let Some((lba, partition)) = *self.position_fault.lock().unwrap() {
                    buf[4..8].copy_from_slice(&partition.to_be_bytes());
                    buf[8..16].copy_from_slice(&lba.to_be_bytes());
                }
            }
        }
        result
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.commands.lock().unwrap().push(cdb[0]);
        self.inner.execute_out(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.commands.lock().unwrap().push(cdb[0]);
        self.inner.execute_none(cdb)
    }
}
struct Fixture {
    drive: DriveHandle,
    world: World,
    response: ProbeResponse,
    fail_read_after: Arc<Mutex<Option<usize>>>,
    response_skip: Arc<Mutex<usize>>,
    omit_kernel_residual: Arc<Mutex<bool>>,
    position_fault: Arc<Mutex<Option<(u64, u32)>>>,
    reported_partition: Arc<Mutex<u32>>,
    position_fault_min_lba: Arc<Mutex<u64>>,
    commands: Arc<Mutex<Vec<u8>>>,
}
fn fixture() -> Fixture {
    fixture_with_size(SIZE)
}
fn fixture_with_size(size: u32) -> Fixture {
    let bootstrap = crate::build_tape_bootstrap(
        UUID,
        size,
        remanence_parity::ParityConfig::None,
        "2026-10-23T00:00:00Z",
        "test",
    );
    let mut block = vec![0; size as usize];
    remanence_parity::bootstrap::write_bootstrap_block(&bootstrap, &mut block).unwrap();
    let mut tape = VirtualTape::empty(16 * 1024 * 1024, size);
    tape.records = vec![Record::Block(block), Record::Filemark];
    let mut world = VirtualWorld::single_drive("APPEND", 0x100, "APPEND-DRIVE", 0x400, 0);
    world.put_tape_in_drive(0x100, "TAIL", None, tape);
    let world = Arc::new(Mutex::new(world));
    let response = Arc::new(Mutex::new(None));
    let position_fault_min_lba = Arc::new(Mutex::new(0));
    let commands = Arc::new(Mutex::new(Vec::new()));
    let fail_read_after = Arc::new(Mutex::new(None));
    let response_skip = Arc::new(Mutex::new(0));
    let omit_kernel_residual = Arc::new(Mutex::new(false));
    let position_fault = Arc::new(Mutex::new(None));
    let reported_partition = Arc::new(Mutex::new(0));
    let drive = DriveHandle::open_standalone_with_transport(
        Path::new("/dev/sg-append-test"),
        Box::new(ProbeTransport {
            inner: ModelTransport::new(world.clone(), DeviceRole::Drive { bay: 0x100 }),
            last_read_fixed: false,
            response: response.clone(),
            fail_read_after: fail_read_after.clone(),
            response_skip: response_skip.clone(),
            omit_kernel_residual: omit_kernel_residual.clone(),
            position_fault: position_fault.clone(),
            reported_partition: reported_partition.clone(),
            position_fault_min_lba: position_fault_min_lba.clone(),
            commands: commands.clone(),
        }),
        &StaticAllowlist::new(["APPEND-DRIVE"]),
    )
    .unwrap();
    Fixture {
        drive,
        world,
        response,
        fail_read_after,
        response_skip,
        omit_kernel_residual,
        position_fault,
        reported_partition,
        position_fault_min_lba,
        commands,
    }
}
fn checkpoint(drive: &mut DriveHandle) -> Result<AppendAdmission, AdmissionError> {
    let ctx = context(UUID, SIZE, 0, 2);
    admit_append_boundary(
        drive,
        AppendAuthority::Checkpoint { eod: ctx.boundary },
        ctx,
    )
}
fn writes(commands: &[u8]) -> usize {
    commands
        .iter()
        .filter(|&&op| op == 0x0a || op == 0x10)
        .count()
}
#[test]
fn clean_checkpoint_counts_commands_and_preserves_the_normal_write_bytes() {
    let mut f = fixture();
    f.commands.lock().unwrap().clear();
    let _admission = checkpoint(&mut f.drive).unwrap();
    // The writer's existing initial LOCATE reuses the admission's device proof.
    DriveHandleSink(&mut f.drive).locate(2).unwrap();
    let commands = f.commands.lock().unwrap().clone();
    assert_eq!(
        commands,
        [0x92, 0x34, 0x08, 0x34, 0x08, 0x92, 0x34, 0x08, 0x34]
    );
    assert_eq!(writes(&commands), 0);
    let block = vec![0xab; SIZE as usize];
    DriveHandleSink(&mut f.drive).write_block(&block).unwrap();
    assert_eq!(
        f.world.lock().unwrap().tapes["TAIL"].records[2],
        Record::Block(block)
    );
}
#[test]
fn both_production_adapters_refuse_missing_admission_without_dispatch() {
    use remanence_parity::RawTapeSink;
    let mut f = fixture();
    f.drive.locate(2).unwrap();
    assert!(DriveHandleSink(&mut f.drive)
        .write_block(&[1; 4096])
        .is_err());
    assert!(DriveHandleSink(&mut f.drive)
        .write_block_batch(&[1; 4096], SIZE)
        .is_err());
    assert!(DriveHandleSink(&mut f.drive).write_filemarks(1).is_err());
    assert!(DriveHandleSink(&mut f.drive)
        .write_filemarks_immediate(1)
        .is_err());
    assert!(remanence_parity::DriveHandleRawSink::new(&mut f.drive)
        .write_fixed_block(&[1; 4096])
        .is_err());
    assert!(remanence_parity::DriveHandleRawSink::new(&mut f.drive)
        .write_filemarks(1, false)
        .is_err());
    assert_eq!(writes(&f.commands.lock().unwrap()), 0);
    assert_eq!(f.drive.media_write_dispatch_count(), 0);
}
#[test]
fn admission_is_bound_to_position_and_identity_generation() {
    let mut f = fixture();
    let _admission = checkpoint(&mut f.drive).unwrap();
    f.drive.locate(0).unwrap();
    assert!(DriveHandleSink(&mut f.drive)
        .write_block(&[1; 4096])
        .is_err());
    f.drive.locate(2).unwrap();
    *f.response.lock().unwrap() = Some((vec![0x72, 6, 0x29, 0], 0));
    assert!(f.drive.read_block(&mut [0; 4096]).is_err());
    f.drive.locate(2).unwrap();
    assert!(DriveHandleSink(&mut f.drive).write_filemarks(1).is_err());
    assert_eq!(writes(&f.commands.lock().unwrap()), 0);
}
#[test]
fn only_exact_current_zero_transfer_blank_check_is_eod() {
    for (sense, bytes, allowed) in [
        (vec![0x72, 8, 0, 5], 0, true),
        (vec![0x72, 8, 0x50, 0], 0, false),
        (vec![0x73, 8, 0, 5], 0, false),
        (vec![0x72, 8, 0, 5], 1, false),
        (vec![0x72, 3, 0x0c, 0], 0, false),
        (vec![0x72, 6, 0x29, 0], 0, false),
    ] {
        let mut f = fixture();
        *f.response_skip.lock().unwrap() = 1; // Inject at C, after its predecessor proof.
        *f.response.lock().unwrap() = Some((sense.clone(), bytes));
        assert_eq!(
            checkpoint(&mut f.drive).is_ok(),
            allowed,
            "{sense:?}, bytes={bytes}"
        );
        assert_eq!(writes(&f.commands.lock().unwrap()), 0);
        if !allowed {
            assert!(DriveHandleSink(&mut f.drive).write_filemarks(1).is_err());
        }
    }
}
#[test]
fn torn_first_object_is_admitted_by_fresh_and_checkpoint() {
    for fresh in [false, true] {
        let mut f = fixture();
        f.world
            .lock()
            .unwrap()
            .tapes
            .get_mut("TAIL")
            .unwrap()
            .records
            .push(Record::Block(plain_blocks()[0].clone()));
        let _admission = if fresh {
            admit_append_boundary(
                &mut f.drive,
                AppendAuthority::Fresh,
                context(UUID, SIZE, 0, 0),
            )
            .unwrap()
        } else {
            checkpoint(&mut f.drive).unwrap()
        };
        assert_eq!(writes(&f.commands.lock().unwrap()), 0);
        assert_eq!(f.drive.position().unwrap().lba, if fresh { 0 } else { 2 });
        DriveHandleSink(&mut f.drive).write_filemarks(1).unwrap();
    }
}

#[test]
fn terminal_admission_preserves_reconciliation_at_each_component_cut() {
    use remanence_parity::{
        DriveHandleRawSource, TerminalComponentReconcileEvidence as Evidence, TerminalTailProgress,
    };
    let vector = crate::tape_image_vectors::generate("a4-minimal").unwrap();
    let plan = vector.written.terminal_plan.as_ref().unwrap();
    let layout = &plan.edition.descriptor.terminal_layout;
    let mut records = Vec::new();
    for file in &vector.image.files {
        for (index, offset) in file.record_offsets.iter().enumerate() {
            let end = file
                .record_offsets
                .get(index + 1)
                .copied()
                .unwrap_or(file.bytes.len());
            records.push(Record::Block(file.bytes[*offset..end].to_vec()));
        }
        if file.filemark_record.is_some() {
            records.push(Record::Filemark);
        }
    }
    // Reconcile first, as the production terminal path does, then admit from
    // the checkpoint before the existing parity prefix rather than replica A.
    let prefix = vector.written.terminal_prefix.as_ref().unwrap();
    let mut f = fixture();
    {
        let mut world = f.world.lock().unwrap();
        let tape = world.tapes.get_mut("TAIL").unwrap();
        tape.block_size = plan.edition.descriptor.block_size;
        tape.records = records.clone();
    }
    assert_eq!(
        remanence_parity::reconcile_terminal_prefix(
            &mut DriveHandleRawSource::new(&mut f.drive),
            prefix,
            &plan.edition.descriptor.tape_uuid,
            plan.edition.descriptor.block_size,
            true
        ),
        remanence_parity::TerminalPrefixReconcileEvidence::Complete
    );
    let mut ctx = context(
        plan.edition.descriptor.tape_uuid,
        plan.edition.descriptor.block_size,
        0,
        prefix.start_lba,
    );
    ctx.terminal_prefix = Some(prefix.clone());
    ctx.write_position = f.drive.position().unwrap();
    let _admission =
        admit_append_boundary(&mut f.drive, AppendAuthority::Terminal { plan }, ctx).unwrap();
    assert_eq!(writes(&f.commands.lock().unwrap()), 0);

    // A sidecar with no owning terminal plan is foreign even when alone.
    let sidecar = vector
        .written
        .map
        .entries()
        .iter()
        .find(|e| e.kind == remanence_parity::TapeFileKind::ParitySidecar)
        .unwrap();
    let start = vector
        .written
        .map
        .physical_position(remanence_parity::TapeFilePosition {
            tape_file_number: sidecar.tape_file_number,
            block_within_file: 0,
        })
        .unwrap()
        .lba;
    let mut ctx = context(
        plan.edition.descriptor.tape_uuid,
        plan.edition.descriptor.block_size,
        0,
        start,
    );
    ctx.write_position = ctx.boundary;
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("TAIL")
        .unwrap()
        .records
        .truncate((start + sidecar.block_count + 1) as usize);
    let error = admit_append_boundary(
        &mut f.drive,
        AppendAuthority::Checkpoint { eod: ctx.boundary },
        ctx,
    )
    .unwrap_err();
    assert!(error.to_string().contains("terminal sidecar"), "{error}");

    let mut progress = TerminalTailProgress::BeforeReplicaA;
    for component in layout.components {
        for retained in [
            0,
            1,
            component.record_count - 1,
            component.record_count,
            component.record_count + 1,
        ] {
            let mut f = fixture();
            f.world
                .lock()
                .unwrap()
                .tapes
                .get_mut("TAIL")
                .unwrap()
                .block_size = plan.edition.descriptor.block_size;
            f.world
                .lock()
                .unwrap()
                .tapes
                .get_mut("TAIL")
                .unwrap()
                .records = records[..(component.planned_start_lba + retained) as usize].to_vec();
            let mut ctx = context(
                plan.edition.descriptor.tape_uuid,
                plan.edition.descriptor.block_size,
                0,
                layout.components[0].planned_start_lba,
            );
            ctx.write_position.lba = component.planned_start_lba;
            f.commands.lock().unwrap().clear();
            let _admission =
                admit_append_boundary(&mut f.drive, AppendAuthority::Terminal { plan }, ctx)
                    .unwrap();
            if progress == TerminalTailProgress::BeforeReplicaA && retained == 0 {
                assert_eq!(
                    *f.commands.lock().unwrap(),
                    [0x92, 0x34, 0x08, 0x34, 0x08, 0x92, 0x34, 0x08, 0x34]
                );
            }
            let evidence = remanence_parity::reconcile_terminal_tail_next(
                &mut DriveHandleRawSource::new(&mut f.drive),
                plan,
                progress,
                true,
            );
            let expected = if retained == 0 {
                Evidence::Absent
            } else if retained == component.record_count + 1 {
                Evidence::Complete
            } else {
                Evidence::TornRewritable
            };
            assert_eq!(evidence, expected, "{progress:?}, retained={retained}");
            assert_eq!(writes(&f.commands.lock().unwrap()), 0);
        }
        progress = progress.successor().unwrap();
    }
}

#[test]
fn fresh_admission_command_budget_is_explicit() {
    let mut f = fixture();
    f.commands.lock().unwrap().clear();
    let _admission = admit_append_boundary(
        &mut f.drive,
        AppendAuthority::Fresh,
        context(UUID, SIZE, 0, 0),
    )
    .unwrap();
    let commands = f.commands.lock().unwrap().clone();
    println!("fresh admission SCSI opcodes: {commands:02x?}");
    assert_eq!(
        commands,
        [0x01, 0x92, 0x34, 0x08, 0x08, 0x34, 0x08, 0x92, 0x34]
    );
    assert_eq!(writes(&commands), 0);
    assert_eq!(commands.iter().filter(|&&op| op == 0x08).count(), 3);
    assert_eq!(commands.last(), Some(&0x34));
}

fn plain_blocks() -> Vec<Vec<u8>> {
    plain_blocks_with_size(SIZE)
}
fn plain_blocks_with_size(size: u32) -> Vec<Vec<u8>> {
    let mut options = remanence_format::RemTarObjectOptions::new(
        "00000000-0000-4000-8000-000000000001",
        "append-test",
        "2026-10-23T00:00:00Z",
        "00000000-0000-4000-8000-000000000002",
    );
    options.chunk_size = size as usize;
    let payload = vec![0x35; size as usize * 8];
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

#[test]
fn closed_admission_refuses_a_second_session_with_zero_dispatch() {
    let mut f = fixture();
    let admission = checkpoint(&mut f.drive).unwrap();
    DriveHandleSink(&mut f.drive).write_filemarks(1).unwrap();
    drop(admission);
    let before = f.drive.media_write_dispatch_count();
    assert!(DriveHandleSink(&mut f.drive).write_filemarks(1).is_err());
    use remanence_parity::RawTapeSink;
    assert!(remanence_parity::DriveHandleRawSink::new(&mut f.drive)
        .write_fixed_block(&[0; 4096])
        .is_err());
    assert_eq!(f.drive.media_write_dispatch_count(), before);
}

#[test]
fn corrupt_trailer_short_block_and_fragment_before_complete_are_refused() {
    let blocks = plain_blocks();
    let mut corrupt = blocks.clone();
    *corrupt.last_mut().unwrap().last_mut().unwrap() = 1;
    let mut short = blocks.clone();
    short.last_mut().unwrap().pop();
    for suffix in [
        corrupt
            .into_iter()
            .map(Record::Block)
            .chain([Record::Filemark])
            .collect::<Vec<_>>(),
        short
            .into_iter()
            .map(Record::Block)
            .chain([Record::Filemark])
            .collect(),
        std::iter::once(Record::Block(blocks[0].clone()))
            .chain([Record::Filemark])
            .chain(blocks.iter().cloned().map(Record::Block))
            .collect(),
    ] {
        let mut f = fixture();
        f.world
            .lock()
            .unwrap()
            .tapes
            .get_mut("TAIL")
            .unwrap()
            .records
            .extend(suffix);
        let error = checkpoint(&mut f.drive).unwrap_err();
        assert!(
            matches!(
                error,
                crate::append_admission::AdmissionError {
                    kind: crate::append_admission::AdmissionErrorKind::TailBeyondKnownState { .. },
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(writes(&f.commands.lock().unwrap()), 0);
    }
}

#[test]
fn encrypted_unsupported_version_and_geometry_are_not_truncation() {
    use sha2::{Digest, Sha256};
    let payload = vec![0x35; 8192];
    let key = remanence_aead::RecipientPrivateKey::new([1; 16], "test", [7; 32]).unwrap();
    let (sealed, _) = remanence_aead::seal_to_vec(
        &payload,
        &remanence_aead::EnvelopeSealOptions {
            allow_single_recipient: true,
            common: remanence_aead::SealOptions {
                chunk_size: SIZE,
                object_id: "test-object".into(),
                plaintext_size: payload.len() as u64,
                plaintext_digest: Sha256::digest(&payload).into(),
            },
            recipients: vec![key.public_key(0).unwrap()],
        },
    )
    .unwrap();
    let mut torn = fixture();
    torn.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("TAIL")
        .unwrap()
        .records
        .push(Record::Block(sealed[..SIZE as usize].to_vec()));
    let admission = admit_append_boundary(
        &mut torn.drive,
        AppendAuthority::Fresh,
        context(UUID, SIZE, 0, 0),
    )
    .expect("supported envelope with a validated key frame and truncated first payload is torn");
    assert_eq!(admission.boundary().2, 0);
    assert_eq!(writes(&torn.commands.lock().unwrap()), 0);
    for geometry in [false, true] {
        let mut bytes = sealed.clone();
        if geometry {
            bytes[8..12].copy_from_slice(&(SIZE * 2).to_be_bytes());
        } else {
            bytes[6] = 99;
        }
        let mut f = fixture();
        f.world
            .lock()
            .unwrap()
            .tapes
            .get_mut("TAIL")
            .unwrap()
            .records
            .extend(
                bytes
                    .chunks(SIZE as usize)
                    .map(|b| Record::Block(b.to_vec()))
                    .chain([Record::Filemark]),
            );
        let error = checkpoint(&mut f.drive).unwrap_err();
        assert!(
            error.to_string().contains("unclassifiable at LBA 2"),
            "{error}"
        );
        assert_eq!(writes(&f.commands.lock().unwrap()), 0);
    }
}

#[test]
fn fresh_missing_delimiter_restores_position_and_requires_explicit_supersede() {
    let mut f = fixture();
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("TAIL")
        .unwrap()
        .records
        .truncate(1);
    assert!(matches!(
        admit_append_boundary(
            &mut f.drive,
            AppendAuthority::Fresh,
            context(UUID, SIZE, 0, 0)
        ),
        Err(crate::append_admission::AdmissionError {
            kind: crate::append_admission::AdmissionErrorKind::MissingBootstrapFilemark,
            ..
        })
    ));
    assert_eq!(f.drive.position().unwrap().lba, 0);
    assert_eq!(f.drive.media_write_dispatch_count(), 0);
    let mut ctx = context(UUID, SIZE, 0, 0);
    ctx.allow_missing_bootstrap_filemark = true;
    let _admission = admit_append_boundary(&mut f.drive, AppendAuthority::Fresh, ctx).unwrap();
    assert_eq!(f.drive.position().unwrap().lba, 0);
}

#[test]
fn large_torn_candidate_requires_no_temporary_directory() {
    const CHILD: &str = "REM_APPEND_SCAN_NO_TEMP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "append_admission::tests::large_torn_candidate_requires_no_temporary_directory",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("TMPDIR", "/nonexistent-rem-append-scan-temp")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    struct CutSink(remanence_library::VecBlockSink);
    impl BlockSink for CutSink {
        fn write_block(
            &mut self,
            buf: &[u8],
        ) -> Result<remanence_library::WriteOutcome, TapeIoError> {
            if self.0.blocks.len() == 2 {
                return Err(remanence_library::TapeIoError::new(
                    remanence_library::TapeIoErrorKind::OperationFailed(
                        "intentional fixture cut".into(),
                    ),
                ));
            }
            self.0.write_block(buf)
        }
        fn write_filemarks(
            &mut self,
            n: u32,
        ) -> Result<remanence_library::WriteFilemarksOutcome, TapeIoError> {
            self.0.write_filemarks(n)
        }
        fn position(&mut self) -> Result<TapePosition, TapeIoError> {
            self.0.position()
        }
    }
    let mut options = remanence_format::RemTarObjectOptions::new(
        "large-candidate",
        "large",
        "2026-10-23T00:00:00Z",
        "manifest",
    );
    options.chunk_size = SIZE as usize;
    let spec = remanence_format::RemTarFileSpec::new("large", "large-file", 4u64 << 30, [0; 32]);
    let mut payload = std::io::repeat(0);
    let mut input = [remanence_format::RemTarFileStream {
        spec,
        reader: &mut payload,
    }];
    let mut cut = CutSink(remanence_library::VecBlockSink::new());
    let error = remanence_format::write_rem_tar_object_from_readers(&mut cut, &options, &mut input)
        .unwrap_err();
    assert!(
        error.to_string().contains("intentional fixture cut"),
        "{error}"
    );
    let mut f = fixture();
    {
        let mut world = f.world.lock().unwrap();
        let tape = world.tapes.get_mut("TAIL").unwrap();
        tape.records
            .extend(cut.0.blocks.into_iter().map(Record::Block));
        tape.records
            .extend(std::iter::repeat_n(Record::ZeroBlock(SIZE), 16384));
    }
    let _admission = checkpoint(&mut f.drive).unwrap();
    assert_eq!(f.drive.position().unwrap().lba, 2);
    assert_eq!(f.drive.media_write_dispatch_count(), 0);
}

#[test]
fn transient_error_in_candidate_validation_does_not_classify_a_foreign_tail() {
    let mut f = fixture();
    let blocks = plain_blocks();
    // The measuring walk and physical EOD succeed. Fail the first
    // read through the tape-backed validator, not the initial measurement.
    *f.fail_read_after.lock().unwrap() = Some(blocks.len() + 2);
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("TAIL")
        .unwrap()
        .records
        .extend(
            blocks
                .into_iter()
                .map(Record::Block)
                .chain([Record::Filemark]),
        );
    f.drive.locate(2).unwrap();
    let err = crate::catalogless_restore::scan_append_suffix(
        &mut f.drive,
        &UUID,
        SIZE,
        2,
        None,
        None,
        false,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        crate::append_admission::AdmissionError {
            kind: crate::append_admission::AdmissionErrorKind::Io(_),
            ..
        }
    ));
    assert_eq!(writes(&f.commands.lock().unwrap()), 0);
}

#[test]
fn truncated_global_header_without_closing_filemark_is_torn() {
    let mut head = plain_blocks()[0].clone();
    head[124..136].copy_from_slice(b"00000100000\0");
    head[148..156].fill(b' ');
    let checksum: u32 = head[..512].iter().map(|b| u32::from(*b)).sum();
    head[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
    let mut f = fixture();
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("TAIL")
        .unwrap()
        .records
        .push(Record::Block(head));
    let _admission = checkpoint(&mut f.drive).unwrap();
    assert_eq!(writes(&f.commands.lock().unwrap()), 0);
}

/// A whole fixed block need not contain the Object identity. A long, valid
/// caller id precedes it in canonical PAX ordering. Recovery cannot infer which
/// Object produced this prefix, even though the existing crash rule accepts it.
#[test]
fn crash_prefix_can_be_identical_for_distinct_object_identities() {
    let ids = [
        "00000000-0000-4000-8000-000000000001",
        "00000000-0000-4000-8000-000000000002",
    ];
    let mut first_blocks = Vec::new();
    for id in ids {
        let mut options = remanence_format::RemTarObjectOptions::new(
            id,
            "caller-".to_owned() + &"x".repeat(8192),
            "2026-11-02T00:00:00Z",
            "00000000-0000-4000-8000-000000000003",
        );
        options.chunk_size = SIZE as usize;
        let file = remanence_format::RemTarFile {
            path: "payload",
            file_id: "00000000-0000-4000-8000-000000000004",
            data: b"payload",
            mtime: None,
            executable: Some(false),
        };
        let mut sink = remanence_library::VecBlockSink::new();
        remanence_format::write_rem_tar_object(&mut sink, &options, &[file]).unwrap();
        let first = sink.blocks.remove(0);
        assert_eq!(first.len(), SIZE as usize);
        assert!(!first
            .windows(id.len())
            .any(|window| window == id.as_bytes()));
        let mut f = fixture();
        f.world
            .lock()
            .unwrap()
            .tapes
            .get_mut("TAIL")
            .unwrap()
            .records
            .push(Record::Block(first.clone()));
        let _admission = checkpoint(&mut f.drive)
            .expect("whole-block crash prefix is admitted by the existing suffix rule");
        assert_eq!(writes(&f.commands.lock().unwrap()), 0);
        let tail = crate::write_owner::session_tail::SessionTail::new(UUID, SIZE, 1).unwrap();
        f.drive.locate(2).unwrap();
        crate::catalogless_restore::scan_append_suffix_observed(
            &mut f.drive,
            &UUID,
            SIZE,
            2,
            None,
            None,
            true,
            Some(&tail),
            false,
        )
        .unwrap();
        let files: Vec<_> = tail.files().unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(files.len(), 1);
        use sha2::{Digest, Sha256};
        assert_eq!(
            files[0].identity,
            remanence_state::tape_log::TailIdentity::TornPrefix(Sha256::digest(&first).into())
        );
        assert_eq!(files[0].known_blocks, 1);
        f.drive.locate(2).unwrap();
        super::session_suffix::named_file(&mut f.drive, &UUID, SIZE, &files[0]).unwrap();
        super::session_suffix::eod(&mut f.drive, SIZE, 3).unwrap();
        for extra in [Record::Block(vec![0; SIZE as usize]), Record::Filemark] {
            f.world
                .lock()
                .unwrap()
                .tapes
                .get_mut("TAIL")
                .unwrap()
                .records
                .push(extra);
            f.drive.locate(2).unwrap();
            assert!(
                super::session_suffix::named_file(&mut f.drive, &UUID, SIZE, &files[0])
                    .unwrap_err()
                    .to_string()
                    .contains("SessionSuffixContradiction:")
            );
            f.world
                .lock()
                .unwrap()
                .tapes
                .get_mut("TAIL")
                .unwrap()
                .records
                .pop();
        }
        if let Record::Block(bytes) = &mut f
            .world
            .lock()
            .unwrap()
            .tapes
            .get_mut("TAIL")
            .unwrap()
            .records[2]
        {
            bytes[0] ^= 1;
        }
        f.drive.locate(2).unwrap();
        assert!(
            super::session_suffix::named_file(&mut f.drive, &UUID, SIZE, &files[0])
                .unwrap_err()
                .to_string()
                .contains("SessionSuffixContradiction:")
        );
        first_blocks.push(first);
    }
    assert_eq!(
        first_blocks[0], first_blocks[1],
        "physical evidence cannot select the missing Object id"
    );
}

/// Every open candidate cut is physical truncation, including the header and trailer.
#[test]
fn all_plaintext_cuts_are_torn_but_closed_corruption_and_complete_prefix_refuse() {
    let blocks = plain_blocks();
    for cut in 1..=blocks.len() {
        let mut f = fixture();
        f.world
            .lock()
            .unwrap()
            .tapes
            .get_mut("TAIL")
            .unwrap()
            .records
            .extend(blocks[..cut].iter().cloned().map(Record::Block));
        let _admission = checkpoint(&mut f.drive).unwrap();
        assert_eq!(f.drive.media_write_dispatch_count(), 0);
    }
    // Partial physical records cut inside the first header and final trailer.
    for candidate in [vec![blocks[0][..128].to_vec()], {
        let mut trailer_cut = blocks.clone();
        let last = trailer_cut.last_mut().unwrap();
        last.truncate(last.len() - 256);
        trailer_cut
    }] {
        let mut f = fixture();
        f.world
            .lock()
            .unwrap()
            .tapes
            .get_mut("TAIL")
            .unwrap()
            .records
            .extend(candidate.into_iter().map(Record::Block));
        let _admission = checkpoint(&mut f.drive).unwrap();
        assert_eq!(f.drive.media_write_dispatch_count(), 0);
    }
    let mut f = fixture();
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("TAIL")
        .unwrap()
        .records
        .extend(
            blocks
                .iter()
                .cloned()
                .map(Record::Block)
                .chain([Record::Filemark, Record::Block(blocks[0].clone())]),
        );
    assert!(matches!(
        checkpoint(&mut f.drive),
        Err(crate::append_admission::AdmissionError {
            kind: crate::append_admission::AdmissionErrorKind::TailBeyondKnownState { .. },
            ..
        })
    ));
}

#[test]
fn encrypted_multiblock_cuts_are_torn_and_closed_corrupt_footer_refuses() {
    use sha2::{Digest, Sha256};
    let payload = vec![0x35; SIZE as usize * 8];
    let key = remanence_aead::RecipientPrivateKey::new([1; 16], "test", [7; 32]).unwrap();
    let (sealed, _) = remanence_aead::seal_to_vec(
        &payload,
        &remanence_aead::EnvelopeSealOptions {
            allow_single_recipient: true,
            common: remanence_aead::SealOptions {
                chunk_size: SIZE,
                object_id: "encrypted-cut".into(),
                plaintext_size: payload.len() as u64,
                plaintext_digest: Sha256::digest(&payload).into(),
            },
            recipients: vec![key.public_key(0).unwrap()],
        },
    )
    .unwrap();
    for cut in [2 * SIZE as usize, 4 * SIZE as usize + 123] {
        let mut f = fixture();
        f.world
            .lock()
            .unwrap()
            .tapes
            .get_mut("TAIL")
            .unwrap()
            .records
            .extend(
                sealed[..cut]
                    .chunks(SIZE as usize)
                    .map(|b| Record::Block(b.to_vec())),
            );
        let _admission = checkpoint(&mut f.drive).unwrap();
    }
    let mut corrupt = sealed;
    *corrupt.last_mut().unwrap() ^= 1;
    let mut f = fixture();
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("TAIL")
        .unwrap()
        .records
        .extend(
            corrupt
                .chunks(SIZE as usize)
                .map(|b| Record::Block(b.to_vec()))
                .chain([Record::Filemark]),
        );
    assert!(matches!(
        checkpoint(&mut f.drive),
        Err(crate::append_admission::AdmissionError {
            kind: crate::append_admission::AdmissionErrorKind::TailBeyondKnownState { .. },
            ..
        })
    ));
}

#[test]
fn unused_fresh_session_abandonment_dispatches_nothing() {
    let mut f = fixture();
    let _admission = admit_append_boundary(
        &mut f.drive,
        AppendAuthority::Fresh,
        context(UUID, SIZE, 0, 0),
    )
    .unwrap();
    assert_eq!(f.drive.media_write_dispatch_count(), 0);
    f.drive.clear_append_admission();
    assert!(f.drive.check_append_admission().is_err());
    assert_eq!(f.drive.media_write_dispatch_count(), 0);
}

/// All physical append entry adapters must refuse a bad predecessor or a bad
/// post-filemark device report, even while a previously good admission is held.
#[tokio::test]
async fn cursor_refusal_matrix_before_any_write() {
    use remanence_parity::{DriveHandleRawSource, PhysicalPositionHint, RawTapeSource};
    let vector = crate::tape_image_vectors::generate("a4-minimal").unwrap();
    let plan = vector.written.terminal_plan.as_ref().unwrap();
    for omitted in [false, true] {
        for route in ["admission", "terminal", "checkpoint", "parity", "overlap"] {
            for fault in ["data", "missing", "short", "io", "lba", "partition"] {
                let mut f = fixture();
                *f.omit_kernel_residual.lock().unwrap() = omitted;
                let _old_admission = checkpoint(&mut f.drive).unwrap();
                // Configure a real fixed-mode writer before sink repositioning.
                let mut config = f.drive.read_config().unwrap();
                config.block_size = remanence_library::BlockSize::Fixed { size_bytes: SIZE };
                f.drive.write_config(config).unwrap();
                match fault {
                    "data" | "short" => {
                        f.world
                            .lock()
                            .unwrap()
                            .tapes
                            .get_mut("TAIL")
                            .unwrap()
                            .records[1] =
                            Record::Block(vec![
                                0x57;
                                if fault == "data" { SIZE as usize } else { 7 }
                            ]);
                    }
                    "missing" => f
                        .world
                        .lock()
                        .unwrap()
                        .tapes
                        .get_mut("TAIL")
                        .unwrap()
                        .records
                        .truncate(1),
                    "io" => *f.fail_read_after.lock().unwrap() = Some(0),
                    "lba" => *f.position_fault.lock().unwrap() = Some((3, 0)),
                    "partition" => *f.position_fault.lock().unwrap() = Some((2, 1)),
                    _ => unreachable!(),
                }
                f.commands.lock().unwrap().clear();
                let boundary = context(UUID, SIZE, 0, 2).boundary;
                let refused = match route {
                    "admission" => checkpoint(&mut f.drive).is_err(),
                    "terminal" => admit_append_boundary(
                        &mut f.drive,
                        AppendAuthority::Terminal { plan },
                        context(UUID, SIZE, 0, 2),
                    )
                    .is_err(),
                    "checkpoint" => f
                        .drive
                        .prove_cursor(boundary, SIZE, f.drive.identity_generation())
                        .is_err(),
                    "parity" => DriveHandleRawSource::new(&mut f.drive)
                        .prove_cursor(PhysicalPositionHint::new(2), SIZE)
                        .is_err(),
                    "overlap" => {
                        let capacity = crate::append_ring::APPEND_RING_SLAB_BYTES as u64 * 2;
                        let manager = crate::io_memory::IoMemoryReservation::new(capacity).unwrap();
                        let (mut producer, _consumer, control) =
                            crate::append_ring::create_append_ring(
                                &manager, capacity, 50, 25, capacity,
                            )
                            .unwrap();
                        producer
                            .push(&vec![0; crate::append_ring::APPEND_RING_SLAB_BYTES])
                            .await
                            .unwrap();
                        // An explicit locate revokes the old proof even at the same C.
                        f.drive.locate(boundary.lba).unwrap();
                        let mut sink = DriveHandleSink(&mut f.drive);
                        let mut overlap = crate::pool_write::overlap::OverlapBlockSink {
                            inner: &mut sink,
                            control,
                            expected_initial_lba: 2,
                            expected_next_lba: 2,
                            initial_position_proved: false,
                            write_started: false,
                            low_water_events: 0,
                        };
                        overlap.locate(2).is_err()
                    }
                    _ => unreachable!(),
                };
                assert!(refused, "{route}/{fault}/omitted={omitted}");
                assert!(
                    DriveHandleSink(&mut f.drive)
                        .write_block(&[1; SIZE as usize])
                        .is_err(),
                    "failed proof left a usable capability: {route}/{fault}"
                );
                assert_eq!(writes(&f.commands.lock().unwrap()), 0, "{route}/{fault}");
            }
        }
    }
}

/// A late locate is dangerous even after the session's first write, and even
/// when it returns to the exact same LBA. Only another proof restores permission.
#[test]
fn cursor_capability_is_revoked_by_later_locate_and_read() {
    for omitted in [false, true] {
        let mut f = fixture();
        *f.omit_kernel_residual.lock().unwrap() = omitted;
        let _admission = checkpoint(&mut f.drive).unwrap();
        DriveHandleSink(&mut f.drive)
            .write_block(&[0x55; SIZE as usize])
            .unwrap();
        DriveHandleSink(&mut f.drive).write_filemarks(1).unwrap();
        f.drive
            .advance_append_commit(context(UUID, SIZE, 0, 4).boundary)
            .unwrap();
        let before = writes(&f.commands.lock().unwrap());
        f.drive.locate(4).unwrap();
        assert!(DriveHandleSink(&mut f.drive).write_filemarks(1).is_err());
        assert_eq!(writes(&f.commands.lock().unwrap()), before);
        let cursor = context(UUID, SIZE, 0, 4).boundary;
        f.drive
            .prove_cursor(cursor, SIZE, f.drive.identity_generation())
            .unwrap();
        assert!(f
            .drive
            .read_block(&mut [0; SIZE as usize])
            .unwrap_err()
            .is_physical_eod());
        assert!(DriveHandleSink(&mut f.drive).write_filemarks(1).is_err());
        f.drive
            .prove_cursor(cursor, SIZE, f.drive.identity_generation())
            .unwrap();
        DriveHandleSink(&mut f.drive).write_filemarks(1).unwrap();
        assert_eq!(writes(&f.commands.lock().unwrap()), before + 1);
    }
}

/// Publication advances C for every commit; old and future filemark boundaries
/// cannot re-arm either entry point, even after the first write was dispatched.
#[test]
fn cursor_rearming_tracks_each_committed_position() {
    let mut f = fixture();
    let _admission = checkpoint(&mut f.drive).unwrap();
    let mut config = f.drive.read_config().unwrap();
    config.block_size = remanence_library::BlockSize::Fixed { size_bytes: SIZE };
    f.drive.write_config(config).unwrap();
    for c in [4, 6, 8] {
        DriveHandleSink(&mut f.drive)
            .write_block(&[0x55; SIZE as usize])
            .unwrap();
        DriveHandleSink(&mut f.drive).write_filemarks(1).unwrap();
        let boundary = context(UUID, SIZE, 0, c).boundary;
        f.drive.advance_append_commit(boundary).unwrap();
        let commands = f.commands.lock().unwrap().len();
        for stale in [2, c - 2, c + 2] {
            assert!(f.drive.locate_admitted_append(stale).is_err());
            assert!(f
                .drive
                .prove_cursor(
                    context(UUID, SIZE, 0, stale).boundary,
                    SIZE,
                    f.drive.identity_generation(),
                )
                .is_err());
            assert!(DriveHandleSink(&mut f.drive).write_filemarks(1).is_err());
        }
        assert_eq!(f.commands.lock().unwrap().len(), commands);
        assert!(f
            .drive
            .advance_append_commit(context(UUID, SIZE, 0, c - 2).boundary)
            .is_err());
        assert_eq!(f.drive.locate_admitted_append(c).unwrap().lba, c);
        f.drive.locate(c).unwrap();
        f.drive
            .prove_cursor(boundary, SIZE, f.drive.identity_generation())
            .unwrap();
        f.drive.check_append_admission().unwrap();
    }
}

/// A synthetic nonzero partition report exercises the admitted locate arguments
/// without any physical device or partition-changing commands.
#[test]
fn admitted_locate_uses_the_admitted_partition() {
    let mut f = fixture();
    *f.reported_partition.lock().unwrap() = 3;
    let ctx = context(UUID, SIZE, 3, 2);
    let _admission = admit_append_boundary(
        &mut f.drive,
        AppendAuthority::Checkpoint { eod: ctx.boundary },
        ctx,
    )
    .unwrap();
    let mut config = f.drive.read_config().unwrap();
    config.block_size = remanence_library::BlockSize::Fixed { size_bytes: SIZE };
    f.drive.write_config(config).unwrap();
    f.drive.locate(0).unwrap();
    assert_eq!(f.drive.locate_admitted_append(2).unwrap().partition, 3);
    f.drive.check_append_admission().unwrap();
}

/// Resume wrappers must re-arm the owning drive, rather than performing an
/// independent head-moving proof that leaves its adapter gate revoked.
#[test]
fn resume_source_wrappers_rearm_the_owning_drive() {
    use remanence_parity::{
        raw::CancellableRawSource, BlockSourceRawTapeSource, DriveHandleRawSource,
        PhysicalPositionHint, RawTapeSource,
    };
    let mut f = fixture();
    let _admission = checkpoint(&mut f.drive).unwrap();
    f.drive.locate(0).unwrap();
    CancellableRawSource(DriveHandleRawSource::new(&mut f.drive))
        .prove_cursor(PhysicalPositionHint::new(2), SIZE)
        .unwrap();
    f.drive.check_append_admission().unwrap();
    f.drive.locate(0).unwrap();
    BlockSourceRawTapeSource::new(&mut DriveHandleSource(&mut f.drive))
        .prove_cursor(PhysicalPositionHint::new(2), SIZE)
        .unwrap();
    f.drive.check_append_admission().unwrap();
    assert_eq!(writes(&f.commands.lock().unwrap()), 0);
}

/// A filemark needs no valid residual when the actual read transfers zero bytes.
/// Every other key, ILI and any data transfer must remain an error.
#[test]
fn filemark_read_sense_and_transfer_matrix() {
    for valid in [false, true] {
        for key in 0..16 {
            for ili in [false, true] {
                for bytes in [0, 1] {
                    let mut f = fixture();
                    let mut sense = vec![0; 18];
                    sense[0] = 0x70 | if valid { 0x80 } else { 0 };
                    sense[2] = 0x80 | key | if ili { 0x20 } else { 0 };
                    // Keep the synthetic valid residual consistent with the
                    // intended data transfer; invalid sense uses SG's count.
                    sense[3..7].copy_from_slice(&(SIZE - bytes).to_be_bytes());
                    sense[7] = 10;
                    sense[13] = 1;
                    *f.response.lock().unwrap() = Some((sense, bytes));
                    let result = f.drive.read_block(&mut [0; SIZE as usize]);
                    assert_eq!(
                        matches!(
                            result,
                            Err(remanence_library::TapeIoError {
                                kind: remanence_library::TapeIoErrorKind::FilemarkEncountered,
                                ..
                            })
                        ),
                        matches!(key, 0 | 1) && !ili && bytes == 0,
                        "valid={valid}, key={key}, ili={ili}, bytes={bytes}: {result:?}"
                    );
                }
            }
        }
    }
}

/// The log chooses the suffix row; every allowed physical completion is bounded
/// by its named commands, and every successful proof returns to committed C.
#[test]
fn native_session_suffix_rows_and_unknown_command_frontiers() {
    use remanence_state::authority::TapeAuthorityView;
    use remanence_state::tape_log::{SessionEndReason, TailFile, TailFilemark, TailIdentity};
    const NATIVE_SIZE: u32 = 262144;
    let object = plain_blocks_with_size(NATIVE_SIZE);
    for row in ["closed_empty", "live_named", "crash"] {
        for survivors in 0..=3 {
            for mark in [false, true] {
                let mut f = fixture_with_size(NATIVE_SIZE);
                let typed = crate::tests::TypedRoot::open();
                let index = typed.catalog().write_handle();
                let tape_root = index
                    .library_runtime()
                    .unwrap()
                    .manifest()
                    .tape_root()
                    .to_path_buf();
                let authority =
                    remanence_state::TapeAuthority::open(&tape_root, UUID, index.path()).unwrap();
                let mut lease = authority.acquire_exclusive().unwrap();
                lease
                    .publish_initialized(
                        NATIVE_SIZE,
                        None,
                        remanence_parity::CommitCursor {
                            partition: 0,
                            lba: 2,
                        },
                    )
                    .unwrap();
                lease
                    .open_session(
                        [0x61; 16],
                        "2026-11-02T00:00:00Z".into(),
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
                if row != "crash" {
                    let files = if row == "live_named" {
                        vec![TailFile {
                            tape_file_number: 1,
                            identity: TailIdentity::Object(
                                "00000000-0000-4000-8000-000000000001".into(),
                            ),
                            known_blocks: 0,
                            synchronized_blocks: 0,
                            unknown_blocks: 2,
                            filemark: TailFilemark::Absent,
                            synchronized_filemark: false,
                        }]
                    } else {
                        vec![]
                    };
                    lease
                        .end_session(
                            [0x61; 16],
                            "2026-11-02T00:00:01Z".into(),
                            SessionEndReason::FailedAppend,
                            None,
                            files.into_iter().map(Ok),
                        )
                        .unwrap();
                }
                let snapshot = lease.freeze().unwrap();
                {
                    let mut world = f.world.lock().unwrap();
                    let tape = world.tapes.get_mut("TAIL").unwrap();
                    tape.records
                        .extend(object[..survivors].iter().cloned().map(Record::Block));
                    if mark {
                        tape.records.push(Record::Filemark);
                    }
                }
                let result = admit_append_boundary(
                    &mut f.drive,
                    AppendAuthority::Session {
                        snapshot: &snapshot,
                        closeout: None,
                    },
                    context(UUID, NATIVE_SIZE, 0, 2),
                );
                if row == "crash" && mark && survivors == 0 {
                    assert!(result
                        .as_ref()
                        .unwrap_err()
                        .to_string()
                        .contains("without a session-tail identity"));
                }
                let accepted = !mark
                    && match row {
                        "closed_empty" => survivors == 0,
                        "live_named" => survivors <= 2,
                        _ => true,
                    };
                assert_eq!(
                    result.is_ok(),
                    accepted,
                    "{row} survivors={survivors} mark={mark}: {result:?}"
                );
                if let Ok(admission) = result {
                    assert_eq!(admission.boundary().2, 2);
                    if row == "crash" {
                        let files = admission
                            .recovered_tail
                            .unwrap()
                            .files()
                            .unwrap()
                            .collect::<Result<Vec<_>, _>>()
                            .unwrap();
                        assert_eq!(files.len(), usize::from(survivors > 0));
                        if survivors > 0 {
                            assert!(matches!(files[0].identity, TailIdentity::TornPrefix(_)));
                            assert_eq!(files[0].known_blocks, survivors as u64);
                        }
                    }
                }
                assert_eq!(writes(&f.commands.lock().unwrap()), 0);
            }
        }
    }
}

/// Build closed native authority and pin both the extra-tail boundary and its refusal under confirmation.
fn x22_closed_tail_row(row: &str) {
    use remanence_state::tape_log::{SessionEndReason, TailFile, TailFilemark, TailIdentity};
    const NATIVE_SIZE: u32 = 262144;
    const ID: &str = "00000000-0000-4000-8000-000000000001";
    let object = plain_blocks_with_size(NATIVE_SIZE);
    let named = matches!(row, "named" | "proved_eod");
    let conflicting_eod = row == "proved_eod";
    let mut f = fixture_with_size(NATIVE_SIZE);
    let typed = crate::tests::TypedRoot::open();
    let index = typed.catalog().write_handle();
    let tape_root = index
        .library_runtime()
        .unwrap()
        .manifest()
        .tape_root()
        .to_path_buf();
    let authority = remanence_state::TapeAuthority::open(&tape_root, UUID, index.path()).unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    lease
        .publish_initialized(
            NATIVE_SIZE,
            None,
            remanence_parity::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .unwrap();
    lease
        .open_session(
            [0x61; 16],
            "2026-11-02T00:00:00Z".into(),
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
    let files = if named {
        vec![TailFile {
            tape_file_number: 1,
            identity: TailIdentity::Object(ID.into()),
            known_blocks: object.len() as u64,
            synchronized_blocks: if conflicting_eod {
                0
            } else {
                object.len() as u64
            },
            unknown_blocks: 0,
            filemark: TailFilemark::Present,
            synchronized_filemark: !conflicting_eod,
        }]
    } else {
        vec![]
    };
    lease
        .end_session(
            [0x61; 16],
            "2026-11-02T00:00:01Z".into(),
            SessionEndReason::FailedAppend,
            None,
            files.into_iter().map(Ok),
        )
        .unwrap();
    if conflicting_eod {
        lease.record_session_tail_eod(2).unwrap();
    }
    let snapshot = lease.freeze().unwrap();
    {
        let mut world = f.world.lock().unwrap();
        let records = &mut world.tapes.get_mut("TAIL").unwrap().records;
        if row == "filemark" {
            records.push(Record::Filemark);
        } else {
            for _ in 0..2 {
                records.extend(object.iter().cloned().map(Record::Block));
                records.push(Record::Filemark);
            }
        }
    }
    let expected_lba = if named { object.len() as u64 + 3 } else { 2 };
    let (found, object_ids) = if row == "filemark" {
        (vec!["empty filemark at LBA 2".to_owned()], vec![])
    } else {
        let ids = vec![ID.to_owned(); if named { 1 } else { 2 }];
        (ids.clone(), ids)
    };
    for confirmed in [false, true] {
        let mut ctx = context(UUID, NATIVE_SIZE, 0, 2);
        ctx.confirmed_discard = confirmed.then(|| found.clone());
        let error = admit_append_boundary(
            &mut f.drive,
            AppendAuthority::Session {
                snapshot: &snapshot,
                closeout: None,
            },
            ctx,
        )
        .unwrap_err();
        if conflicting_eod {
            assert!(
                matches!(
                    error.kind,
                    AdmissionErrorKind::SessionSuffixContradiction { .. }
                ),
                "{row} confirmed={confirmed}: {error}"
            );
        } else {
            assert!(
                matches!(error.kind, AdmissionErrorKind::TailBeyondKnownState { .. }),
                "{row} confirmed={confirmed}: {error}"
            );
            let AdmissionErrorKind::TailBeyondKnownState {
                tape_uuid,
                expected_eod_lba,
                found: actual_found,
                object_ids: actual_ids,
            } = error.kind
            else {
                unreachable!()
            };
            assert_eq!(tape_uuid, uuid::Uuid::from_bytes(UUID));
            assert_eq!(
                expected_eod_lba, expected_lba,
                "{row} confirmed={confirmed}"
            );
            assert_eq!(actual_found, found, "{row} confirmed={confirmed}");
            assert_eq!(actual_ids, object_ids, "{row} confirmed={confirmed}");
        }
        assert_eq!(
            writes(&f.commands.lock().unwrap()),
            0,
            "{row} confirmed={confirmed}"
        );
    }
}

/// Extra objects, a lone mark, and an object after a proved named file all remain refused tails.
#[test]
fn x22_closed_session_scans_all_extra_tail_and_refuses_confirmation() {
    for row in ["empty", "filemark", "named"] {
        x22_closed_tail_row(row);
    }
}

/// A recorded EOD that differs from the named suffix end must remain a contradiction.
#[test]
fn x22_closed_session_preserves_conflicting_proved_eod() {
    x22_closed_tail_row("proved_eod");
}

/// The RPC diagnostic is bounded; the error's found and object-id vectors stay complete.
#[test]
fn x22_tail_refusal_caps_only_display_at_eight_entries() {
    let found: Vec<_> = (1..=10).map(|n| format!("tail-entry-{n:02}")).collect();
    let make = |found: Vec<String>| AdmissionErrorKind::TailBeyondKnownState {
        tape_uuid: uuid::Uuid::from_bytes(UUID),
        expected_eod_lba: 2,
        object_ids: found.clone(),
        found,
    };
    let error = make(found.clone());
    let text = error.to_string();
    assert!(
        !text.contains(&found[8]),
        "ninth entry must not be rendered: {text}"
    );
    let expected = |listing: String| {
        format!(
        "TailBeyondKnownState: tape {}, expected EOD LBA 2, found {listing}. The tape holds data this state does not record, often after restoring an older copy of the state directory. It stays readable and closed for writing. To keep the data, start from a newer copy of the state directory. If this state shows no open session on the tape (its last session closed, or none opened since it was initialized here), discard is refused in this release. In other cases, `rem tape supersede-tail --tape-uuid <uuid> --ack-tape-uuid <uuid>` (library) or `rem tape supersede-tail --acknowledge-tape <label|uuid>` (standalone home mode; for an explicit device add `--device <path> --allow-device <serial>`) can discard it if the recovery checks pass and you confirm the preview; a drive outside a library can first copy its files out with `rem tape restore --scan`.",
        uuid::Uuid::from_bytes(UUID),
    )
    };
    assert_eq!(text, expected(format!("{:?} and 2 more", &found[..8])));
    assert_eq!(
        make(found[..8].to_vec()).to_string(),
        expected(format!("{:?}", &found[..8]))
    );
    let AdmissionErrorKind::TailBeyondKnownState {
        found: retained,
        object_ids,
        ..
    } = error
    else {
        unreachable!()
    };
    assert_eq!(retained, found);
    assert_eq!(object_ids, found);
}

/// Decision 4 admits only exact deterministic sidecar prefixes, including a
/// header too short to identify itself; neither an extra block nor a second
/// filemark can be hidden by that alternative.
#[test]
fn own_closeout_prefix_consumes_every_block_and_proves_eod() {
    let encoded = vec![
        vec![0x31; SIZE as usize],
        vec![0x32; SIZE as usize],
        vec![0x33; SIZE as usize],
    ];
    for count in 0..=encoded.len() {
        for mark in [false, true] {
            for extra in [false, true] {
                let mut f = fixture();
                {
                    let mut world = f.world.lock().unwrap();
                    let tape = world.tapes.get_mut("TAIL").unwrap();
                    tape.records
                        .extend(encoded[..count].iter().cloned().map(Record::Block));
                    if mark {
                        tape.records.push(Record::Filemark);
                    }
                    if extra {
                        tape.records.push(Record::Block(vec![0x99; SIZE as usize]));
                    }
                }
                f.drive.locate(2).unwrap();
                let result = super::session_suffix::own_closeout(&mut f.drive, &encoded, SIZE, 2);
                assert_eq!(
                    result.is_ok(),
                    !extra && (!mark || count == encoded.len()),
                    "count={count} mark={mark} extra={extra}"
                );
                if let Err(error) = result {
                    assert!(
                        error.to_string().contains("SessionSuffixContradiction:"),
                        "{error}"
                    );
                }
                assert_eq!(writes(&f.commands.lock().unwrap()), 0);
            }
        }
    }
}

/// Item 32 re-proves a durable crash ending through the complete admission row.
#[test]
fn durable_torn_prefix_reproof_rejects_every_physical_contradiction_and_fences() {
    use remanence_state::authority::TapeAuthorityView;
    use remanence_state::tape_log::{SessionEndReason, TailFile, TailFilemark, TailIdentity};
    use sha2::{Digest, Sha256};
    const BLOCK: u32 = 262144;
    let observed = vec![0x53; BLOCK as usize];
    for mutation in ["exact", "mutated", "extra", "filemark", "early_eod"] {
        let mut f = fixture_with_size(BLOCK);
        let typed = crate::tests::TypedRoot::open_with_tapes(&[(UUID, "TAIL01L9")]);
        let mut index = typed.catalog().write_handle();
        let tapes = typed.paths().journal_dir.join("tapes");
        std::fs::create_dir_all(&tapes).unwrap();
        let authority = remanence_state::TapeAuthority::open(&tapes, UUID, index.path()).unwrap();
        let mut lease = authority.acquire_exclusive().unwrap();
        lease
            .publish_initialized(
                BLOCK,
                None,
                remanence_parity::CommitCursor {
                    partition: 0,
                    lba: 2,
                },
            )
            .unwrap();
        lease
            .open_session(
                [0x61; 16],
                "2026-11-02T00:00:00Z".into(),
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
        lease
            .end_session(
                [0x61; 16],
                "2026-11-02T00:00:01Z".into(),
                SessionEndReason::CrashRecovered,
                None,
                [Ok(TailFile {
                    tape_file_number: 1,
                    identity: TailIdentity::TornPrefix(Sha256::digest(&observed).into()),
                    known_blocks: 1,
                    synchronized_blocks: 1,
                    unknown_blocks: 0,
                    filemark: TailFilemark::Absent,
                    synchronized_filemark: false,
                })],
            )
            .unwrap();
        let snapshot = lease.freeze().unwrap();
        let mut block = observed.clone();
        if mutation == "mutated" {
            block[100] ^= 1;
        }
        {
            let mut world = f.world.lock().unwrap();
            let tape = world.tapes.get_mut("TAIL").unwrap();
            if mutation != "early_eod" {
                tape.records.push(Record::Block(block));
            }
            if mutation == "extra" {
                tape.records.push(Record::Block(observed.clone()));
            }
            if mutation == "filemark" {
                tape.records.push(Record::Filemark);
            }
        }
        let result = admit_append_boundary(
            &mut f.drive,
            AppendAuthority::Session {
                snapshot: &snapshot,
                closeout: None,
            },
            context(UUID, BLOCK, 0, 2),
        );
        if mutation == "exact" {
            assert_eq!(result.unwrap().boundary().2, 2);
        } else {
            let error = result.unwrap_err();
            assert!(
                matches!(error, crate::append_admission::AdmissionError { kind: crate::append_admission::AdmissionErrorKind::SessionSuffixContradiction { .. }, .. }),
                "{mutation}: {error}"
            );
            let cfg = crate::write_owner::TerminalWriteConfig {
                authority: crate::write_owner::TerminalAuthority::Typed(
                    typed.catalog().library_runtime().unwrap(),
                ),
                io_memory: crate::io_memory::IoMemoryReservation::new(1024).unwrap(),
                mounted_endpoint: None,
                checkpoint_journal_dir: tapes.clone(),
            };
            let status = {
                let outcome = crate::append_admission::admission_error_outcome(&error);
                daemon_admission_error(
                    remanence_state::AuditActor::System,
                    &mut index,
                    &cfg,
                    UUID,
                    error,
                    &outcome,
                )
            };
            assert!(
                status.message().contains("SessionSuffixContradiction:"),
                "{status}"
            );
            let fences = index.list_active_tape_io_fences().unwrap();
            assert_eq!(fences.len(), 1);
            assert_eq!(fences[0].reason, "session_suffix_contradiction");
        }
        assert_eq!(writes(&f.commands.lock().unwrap()), 0);
    }
}

/// EOD may cut an accepted suffix, but cannot erase any synchronized record.
#[test]
fn b9_named_tail_accepts_buffer_loss_and_fences_below_sync() {
    use remanence_state::tape_log::{TailFile, TailFilemark, TailIdentity};
    for synchronized in [0, 1] {
        let mut f = fixture();
        f.drive.locate(2).unwrap();
        let file = TailFile {
            tape_file_number: 1,
            identity: TailIdentity::Object("object".into()),
            known_blocks: 3,
            unknown_blocks: 0,
            filemark: TailFilemark::Present,
            synchronized_blocks: synchronized,
            synchronized_filemark: false,
        };
        let result = super::session_suffix::named_file(&mut f.drive, &UUID, SIZE, &file);
        assert_eq!(result.is_ok(), synchronized == 0);
        if let Err(error) = result {
            assert!(error.to_string().contains("SessionSuffixContradiction"));
        }
    }
}

/// Restoration may replace the handle record but cannot replace the suffix failure used by admission consumers.
#[test]
fn b3b_admission_carrier_and_renderer_census() {
    use remanence_library::outcome::census;
    let mut f = fixture();
    *f.fail_read_after.lock().unwrap() = Some(2);
    let before = (f.commands.lock().unwrap().len(), census::count());
    let error = admit_append_boundary(
        &mut f.drive,
        AppendAuthority::Fresh,
        context(UUID, SIZE, 0, 0),
    )
    .unwrap_err();
    assert!(
        matches!(&error.kind, AdmissionErrorKind::SuffixIo { .. }),
        "{error:?}"
    );
    assert_eq!(
        census::count() - before.1,
        (f.commands.lock().unwrap().len() - before.0) as u64
    );
    let outcome = admission_error_outcome(&error);
    assert_eq!(outcome.evidence.opcode, Some(8));
    assert_eq!(outcome.evidence.current_sense().unwrap().key, 4);
    assert_ne!(f.drive.last_command_outcome().unwrap(), &outcome);
    let typed = crate::tests::TypedRoot::open();
    let mut index = typed.catalog().write_handle();
    let runtime = index.library_runtime().unwrap();
    let tape_root = runtime.manifest().tape_root().to_path_buf();
    let cfg = crate::write_owner::TerminalWriteConfig {
        authority: crate::write_owner::TerminalAuthority::Typed(runtime),
        io_memory: crate::io_memory::IoMemoryReservation::new(1024).unwrap(),
        mounted_endpoint: None,
        checkpoint_journal_dir: tape_root,
    };
    let before = (census::total(), census::normalizations());
    assert_eq!(admission_error_outcome(&error), outcome);
    let status = daemon_admission_error(
        remanence_state::AuditActor::System,
        &mut index,
        &cfg,
        UUID,
        error,
        &outcome,
    );
    assert_eq!(status.metadata().get("remanence-retry").unwrap(), "media");
    assert!(index.list_active_tape_io_fences().unwrap().is_empty());
    assert_eq!((census::total(), census::normalizations()), before);
}

/// Provision the physical TAIL fixture's exact geometry with explicit operator media evidence.
fn typed_tail_root(block_size: u32) -> crate::tests::TypedRoot {
    crate::tests::TypedRoot::open_with_tape_inputs([(
        remanence_state::ProvisionTapeInput {
            tape_uuid: UUID,
            voltag: "TAIL".into(),
            block_size,
            parity: remanence_parity::ParityConfig::None,
            force: false,
        },
        remanence_state::LabelProvenance::Operator,
        Some(remanence_state::MediaObservation {
            generation: remanence_state::LtoGen::Lto9,
            source: remanence_state::GenerationSource::Operator,
        }),
    )])
}

/// Observe all received authority, including records excluded from application.
/// Call only after releasing every runtime clone; retain the complete replay and segment bytes.
fn checked_received_tail(
    library_dir: &std::path::Path,
    tape_dir: &std::path::Path,
    sqlite_path: &std::path::Path,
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
                && provision.label.as_ref().map(|label| label.as_str()) == Some("TAIL")
                && provision.medium.record_size == 4096
                && provision.parity_scheme.is_none()
        })
    }));
    assert!(received
        .iter()
        .all(|(record, _)| !matches!(record.tag(), Tag::FenceRaised | Tag::RecoveryRecorded)));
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

/// A scoped native-session contradiction adds one fact after all real commands have finished.
#[test]
fn b3b_scoped_suffix_contradiction_classifies_once() {
    use remanence_state::authority::TapeAuthorityView;
    use remanence_state::tape_log::{SessionEndReason, TailFile, TailFilemark, TailIdentity};
    use sha2::{Digest, Sha256};
    const BLOCK: u32 = 262144;
    let observed = vec![0x53; BLOCK as usize];
    let mutation = "mutated";
    let mut f = fixture_with_size(BLOCK);
    let typed = typed_tail_root(BLOCK);
    let index = typed.catalog().write_handle();
    let runtime = typed.catalog().library_runtime().unwrap();
    let tapes = runtime.manifest().tape_root();
    // Provisioning creates the layout; check those same manifest-owned directories.
    assert!(tapes.is_dir());
    assert!(runtime.manifest().library_root().is_dir());
    let authority = remanence_state::TapeAuthority::open(tapes, UUID, index.path()).unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    lease
        .publish_initialized(
            BLOCK,
            None,
            remanence_parity::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .unwrap();
    lease
        .open_session(
            [0x61; 16],
            "2026-11-02T00:00:00Z".into(),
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
    lease
        .end_session(
            [0x61; 16],
            "2026-11-02T00:00:01Z".into(),
            SessionEndReason::CrashRecovered,
            None,
            [Ok(TailFile {
                tape_file_number: 1,
                identity: TailIdentity::TornPrefix(Sha256::digest(&observed).into()),
                known_blocks: 1,
                synchronized_blocks: 1,
                unknown_blocks: 0,
                filemark: TailFilemark::Absent,
                synchronized_filemark: false,
            })],
        )
        .unwrap();
    let snapshot = lease.freeze().unwrap();
    let mut block = observed.clone();
    if mutation == "mutated" {
        block[100] ^= 1;
    }
    {
        let mut world = f.world.lock().unwrap();
        let tape = world.tapes.get_mut("TAIL").unwrap();
        if mutation != "early_eod" {
            tape.records.push(Record::Block(block));
        }
        if mutation == "extra" {
            tape.records.push(Record::Block(observed.clone()));
        }
        if mutation == "filemark" {
            tape.records.push(Record::Filemark);
        }
    }

    let before = (
        remanence_library::outcome::census::total(),
        f.commands.lock().unwrap().len(),
    );
    let error = admit_append_boundary(
        &mut f.drive,
        AppendAuthority::Session {
            snapshot: &snapshot,
            closeout: None,
        },
        context(UUID, BLOCK, 0, 2),
    )
    .unwrap_err();
    assert!(matches!(
        error.kind,
        AdmissionErrorKind::SessionSuffixContradiction { .. }
    ));
    assert_eq!(
        remanence_library::outcome::census::total() - before.0,
        (f.commands.lock().unwrap().len() - before.1) as u64 + 1,
        "one classification per CDB plus the final scoped contradiction"
    );
    let before = (
        remanence_library::outcome::census::total(),
        remanence_library::outcome::census::normalizations(),
    );
    assert!(matches!(
        admission_error_outcome(&error).effect,
        remanence_library::outcome::Effect::WriteFence(
            remanence_library::outcome::FenceCause::SessionSuffixContradiction
        )
    ));
    assert_eq!(
        (
            remanence_library::outcome::census::total(),
            remanence_library::outcome::census::normalizations()
        ),
        before
    );
}

/// A production batch READ crossing 1 GiB remains transient at the suffix renderer.
/// The current suffix scanner uses single-block READs; the batch result is passed
/// through its production SuffixIo carrier to pin the renderer independently.
#[test]
fn b3b_fix1_admission_suffix_position_drift_is_transient() {
    let mut f = fixture();
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("TAIL")
        .unwrap()
        .records
        .extend(std::iter::repeat_n(
            Record::ZeroBlock(SIZE),
            (1usize << 30) / SIZE as usize + 64,
        ));
    *f.position_fault.lock().unwrap() = Some((999, 0));
    *f.position_fault_min_lba.lock().unwrap() = (1u64 << 30) / u64::from(SIZE);
    assert_eq!(f.drive.position_check_bytes(), 1 << 30);
    let _scope = f
        .drive
        .scoped_outcome_context(remanence_library::outcome::OperationContext {
            phase: remanence_library::outcome::Phase::Admission,
            region: remanence_library::outcome::Region::Unknown,
            ..Default::default()
        });
    f.drive.locate(2).unwrap();
    let mut buffer = vec![0; SIZE as usize * 32];
    let mut read_bytes = 0u64;
    let source = loop {
        assert!(read_bytes < 1 << 30, "tripwire must fire at 1 GiB");
        match f.drive.read_block_batch(&mut buffer, SIZE, 32, 32) {
            Ok(read) => read_bytes += u64::from(read.bytes_read),
            Err(error) => break error,
        }
    };
    assert!(
        matches!(
            source.kind,
            remanence_library::TapeIoErrorKind::PositionDrift { .. }
        ),
        "{source:?}"
    );
    eprintln!("1 GiB admission drift: {:?}", source.outcome());
    let error = AdmissionError::new(AdmissionErrorKind::SuffixIo {
        start_lba: 2,
        source,
    });
    let outcome = admission_error_outcome(&error);
    assert_eq!(
        outcome.retry,
        remanence_library::outcome::RetryCause::Transient
    );
    let mut typed = typed_tail_root(SIZE);
    let paths = typed.paths().clone();
    let runtime = typed.catalog().library_runtime().unwrap();
    let library_uuid = runtime.manifest().library_uuid();
    let library_dir = runtime.manifest().library_root().to_path_buf();
    let tape_dir = runtime.manifest().tape_root().to_path_buf();
    drop(runtime);
    typed.release();
    // Include every entry, including the existing lock file, with no exclusions.
    let directory_bytes = || {
        std::fs::read_dir(&library_dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                assert!(
                    entry.file_type().unwrap().is_file(),
                    "unexpected library entry: {:?}",
                    entry.path()
                );
                (entry.file_name(), std::fs::read(entry.path()).unwrap())
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let directory_before = directory_bytes();
    let mut segments_before = std::collections::BTreeMap::new();
    let (before_replay, received_before) = checked_received_tail(
        &library_dir,
        &tape_dir,
        &paths.sqlite_path,
        library_uuid,
        &mut segments_before,
    );
    // The same-root locked reopen is part of the measured no-publication interval.
    let runtime = remanence_state::library_runtime::LibraryRuntime::open(
        &paths,
        true,
        Arc::new(remanence_state::StateLockGuard::acquire(&paths.state_dir).unwrap()),
    )
    .unwrap();
    assert_eq!(runtime.manifest().library_uuid(), library_uuid);
    assert_eq!(runtime.manifest().library_root(), library_dir);
    assert_eq!(runtime.manifest().tape_root(), tape_dir);
    let mut index = remanence_state::projector::open(&paths.sqlite_path)
        .unwrap()
        .with_library_runtime(runtime.clone())
        .write_handle();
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
        error,
        &outcome,
    );
    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert_eq!(
        status.metadata().get("remanence-retry").unwrap(),
        "transient"
    );
    assert!(index.list_active_tape_io_fences().unwrap().is_empty());
    assert_eq!(index.get_tape(&UUID).unwrap().unwrap().state, "ready");
    drop(cfg);
    drop(index);
    let mut segments_after = std::collections::BTreeMap::new();
    let (after_replay, received_after) = checked_received_tail(
        &library_dir,
        &tape_dir,
        &paths.sqlite_path,
        library_uuid,
        &mut segments_after,
    );
    assert_eq!(
        directory_bytes(),
        directory_before,
        "complete library directory names and bytes"
    );
    assert_eq!(
        received_after.len(),
        received_before.len(),
        "received delta must be zero"
    );
    assert_eq!(
        received_after, received_before,
        "complete records and receipts"
    );
    assert_eq!(
        segments_after, segments_before,
        "library segment names and bytes"
    );
    assert_eq!(after_replay.last_sequence, before_replay.last_sequence);
    assert_eq!(after_replay.terminal_hash, before_replay.terminal_hash);
    assert_eq!(f.drive.media_write_dispatch_count(), 0);
}

/// Produce a scoped contradiction by changing a recorded torn prefix on the model tape.
fn golden_suffix_contradiction() -> AdmissionError {
    use remanence_state::authority::TapeAuthorityView;
    use remanence_state::tape_log::{SessionEndReason, TailFile, TailFilemark, TailIdentity};
    use sha2::{Digest, Sha256};
    const BLOCK: u32 = 262144;
    let observed = vec![0x53; BLOCK as usize];
    let mutation = "mutated";
    let mut f = fixture_with_size(BLOCK);
    let typed = typed_tail_root(BLOCK);
    let index = typed.catalog().write_handle();
    let runtime = typed.catalog().library_runtime().unwrap();
    let tapes = runtime.manifest().tape_root();
    // Provisioning creates the layout; check those same manifest-owned directories.
    assert!(tapes.is_dir());
    assert!(runtime.manifest().library_root().is_dir());
    let authority = remanence_state::TapeAuthority::open(tapes, UUID, index.path()).unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    lease
        .publish_initialized(
            BLOCK,
            None,
            remanence_parity::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .unwrap();
    lease
        .open_session(
            [0x61; 16],
            "2026-11-02T00:00:00Z".into(),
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
    lease
        .end_session(
            [0x61; 16],
            "2026-11-02T00:00:01Z".into(),
            SessionEndReason::CrashRecovered,
            None,
            [Ok(TailFile {
                tape_file_number: 1,
                identity: TailIdentity::TornPrefix(Sha256::digest(&observed).into()),
                known_blocks: 1,
                synchronized_blocks: 1,
                unknown_blocks: 0,
                filemark: TailFilemark::Absent,
                synchronized_filemark: false,
            })],
        )
        .unwrap();
    let snapshot = lease.freeze().unwrap();
    let mut block = observed.clone();
    if mutation == "mutated" {
        block[100] ^= 1;
    }
    {
        let mut world = f.world.lock().unwrap();
        let tape = world.tapes.get_mut("TAIL").unwrap();
        if mutation != "early_eod" {
            tape.records.push(Record::Block(block));
        }
        if mutation == "extra" {
            tape.records.push(Record::Block(observed.clone()));
        }
        if mutation == "filemark" {
            tape.records.push(Record::Filemark);
        }
    }

    admit_append_boundary(
        &mut f.drive,
        AppendAuthority::Session {
            snapshot: &snapshot,
            closeout: None,
        },
        context(UUID, BLOCK, 0, 2),
    )
    .unwrap_err()
}

/// Real admission producers and the base daemon destination, independent of S15.
pub(crate) fn golden_production_admission_rows() {
    for name in [
        "TailBeyondKnownState",
        "Unproved",
        "MissingBootstrapFilemark",
        "SessionSuffixContradiction",
        "Io",
        "SuffixIo",
    ] {
        let mut f = fixture();
        let error = match name {
            "TailBeyondKnownState" => {
                f.world
                    .lock()
                    .unwrap()
                    .tapes
                    .get_mut("TAIL")
                    .unwrap()
                    .records
                    .extend(plain_blocks().into_iter().map(Record::Block));
                f.world
                    .lock()
                    .unwrap()
                    .tapes
                    .get_mut("TAIL")
                    .unwrap()
                    .records
                    .push(Record::Filemark);
                checkpoint(&mut f.drive).unwrap_err()
            }
            "Unproved" => {
                admit_append_boundary(&mut f.drive, AppendAuthority::Fresh, context(UUID, 0, 0, 0))
                    .unwrap_err()
            }
            "MissingBootstrapFilemark" => {
                f.world
                    .lock()
                    .unwrap()
                    .tapes
                    .get_mut("TAIL")
                    .unwrap()
                    .records
                    .truncate(1);
                admit_append_boundary(
                    &mut f.drive,
                    AppendAuthority::Fresh,
                    context(UUID, SIZE, 0, 0),
                )
                .unwrap_err()
            }
            "SessionSuffixContradiction" => golden_suffix_contradiction(),
            "Io" | "SuffixIo" => {
                *f.fail_read_after.lock().unwrap() = Some(if name == "Io" { 0 } else { 2 });
                admit_append_boundary(
                    &mut f.drive,
                    AppendAuthority::Fresh,
                    context(UUID, SIZE, 0, 0),
                )
                .unwrap_err()
            }
            _ => unreachable!(),
        };
        let actual_kind = match error.kind {
            AdmissionErrorKind::TailBeyondKnownState { .. } => "TailBeyondKnownState",
            AdmissionErrorKind::Unproved(_) => "Unproved",
            AdmissionErrorKind::MissingBootstrapFilemark => "MissingBootstrapFilemark",
            AdmissionErrorKind::SessionSuffixContradiction { .. } => "SessionSuffixContradiction",
            AdmissionErrorKind::Io(_) => "Io",
            AdmissionErrorKind::SuffixIo { .. } => "SuffixIo",
        };
        assert_eq!(actual_kind, name);
        let typed = crate::tests::TypedRoot::open_with_tapes(&[(UUID, "TAIL01L9")]);
        let mut index = typed.catalog().write_handle();
        let cfg = crate::write_owner::TerminalWriteConfig {
            authority: crate::write_owner::TerminalAuthority::Typed(
                typed.catalog().library_runtime().unwrap(),
            ),
            io_memory: crate::io_memory::IoMemoryReservation::new(1024).unwrap(),
            mounted_endpoint: None,
            checkpoint_journal_dir: typed.paths().journal_dir.join("tapes"),
        };
        let outcome = admission_error_outcome(&error);
        daemon_admission_error(
            remanence_state::AuditActor::System,
            &mut index,
            &cfg,
            UUID,
            error,
            &outcome,
        );
        let fences = index.list_active_tape_io_fences().unwrap();
        // Ruling 13: a recovery-required refusal is a durable write fence, not the SQL state flag.
        if matches!(
            name,
            "SessionSuffixContradiction"
                | "TailBeyondKnownState"
                | "Unproved"
                | "MissingBootstrapFilemark"
        ) {
            assert_eq!(fences.len(), 1, "{name}: {fences:?}");
            assert_eq!(
                fences[0].reason,
                if name == "SessionSuffixContradiction" {
                    "session_suffix_contradiction"
                } else {
                    "append_admission_refused"
                },
                "{name}"
            );
        } else {
            assert!(fences.is_empty(), "{name}: {fences:?}");
        }
        assert_eq!(
            index.tape_io_is_fenced(Some(&UUID), None, None).unwrap(),
            matches!(
                name,
                "TailBeyondKnownState"
                    | "Unproved"
                    | "MissingBootstrapFilemark"
                    | "SessionSuffixContradiction"
            )
        );
        // Ruling 13 deleted the SQL flag: no row may leave the tape in "recovery_required".
        assert_ne!(
            index.get_tape(&UUID).unwrap().unwrap().state,
            "recovery_required",
            "{name}"
        );
        eprintln!("golden admission: {name}: base destination preserved");
    }
}
