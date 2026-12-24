//! Model coverage for invocation boundaries, durable crash cuts, and the shared
//! finalization/import funnels. Transport injection never substitutes a writer.
use super::*;
use crate::{StandaloneFinalizeRequest, WriteObjectToPoolRequest};
use remanence_chaos::model::{
    DeviceRole, ModelTransport, Record, SharedVirtualWorld, VirtualTape, VirtualWorld,
};
use remanence_library::{transport::TransferOutcome, ScsiError, TimeoutClass};
use remanence_state::{AuditActor, SourceLayer};
use std::collections::BTreeMap;
const UUID: TapeUuid = [
    0x73, 0x73, 0x73, 0x73, 0x73, 0x73, 0x43, 0x73, 0x83, 0x73, 0x73, 0x73, 0x73, 0x73, 0x73, 0x73,
];
const BLOCK: u32 = 262144;
const BAY: u16 = 0x100;
const DEVICE: &str = "/dev/sg-model-p4";
const SERIAL: &str = "P4-MODEL";
// Checkpoint publication triggers either a readiness fault or a media swap.
type PublicationBoundary = (
    Arc<remanence_state::TapeAuthority>,
    SharedVirtualWorld,
    bool,
    Arc<Mutex<bool>>,
);
/// Observe a rejected LOAD before the handle processes its reset attention.
type LoadErrorHook = Box<dyn FnOnce(&ScsiError) + Send>;
struct Transport {
    on_load_error: Option<LoadErrorHook>,
    inner: ModelTransport,
    fault: Arc<Mutex<Option<u8>>>,
    audit_cut: Option<PathBuf>,
    hide_serial: bool,
    commands: Option<Arc<Mutex<Vec<Vec<u8>>>>>,
    cut_after_prevent: bool,
    boundary: Option<PublicationBoundary>,
}
impl Transport {
    fn fail(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        if let Some(commands) = &self.commands {
            commands.lock().unwrap().push(cdb.to_vec());
        }
        if self.boundary.as_ref().is_some_and(|(authority, _, _, _)| {
            remanence_state::authority::fixtures::has_publication(authority)
        }) {
            let (_, world, ua, seen) = self.boundary.take().unwrap();
            *seen.lock().unwrap() = true;
            assert_eq!(
                cdb[0], 0x00,
                "checkpoint must be followed by fresh readiness proof"
            );
            if ua {
                let mut sense = vec![0; 18];
                sense[0] = 0x70;
                sense[2] = 6;
                sense[7] = 10;
                sense[12] = 0x28;
                return Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred: 0,
                });
            }
            world
                .lock()
                .unwrap()
                .put_tape_in_drive(BAY, "SWAPPED", None, media([0x82; 16]));
        }
        let mut fault = self.fault.lock().unwrap();
        // R8(b) rejects exactly one standalone mark before the model changes.
        if *fault == Some(REJECT_REPAIR_MARK) && cdb[0] == 0x10 {
            *fault = None;
            return Err(ScsiError::CheckCondition {
                sense: vec![0x72, 3, 0x0c, 0],
                bytes_transferred: 0,
            });
        }
        // C3 arms only after dispatch. The returned sense takes the
        // stopped-at-boundary Ok path, including the inline READ POSITION.
        if matches!(*fault, Some(WRONG_PARTITION | WRONG_POSITION)) && cdb[0] == 0x11 {
            *fault = Some(if *fault == Some(WRONG_PARTITION) {
                ALTER_PARTITION
            } else {
                ALTER_POSITION
            });
            let mut sense = vec![0; 18];
            sense[0] = 0xf0;
            sense[7] = 10;
            sense[13] = 2;
            return Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: 0,
            });
        }
        // FR1: a valid residual makes key-0 SPACE a successful boundary stop.
        if *fault == Some(0xfd) && cdb[0] == 0x11 {
            *fault = None;
            let mut sense = vec![0; 18];
            sense[0] = 0xf0;
            sense[3..7].copy_from_slice(&1u32.to_be_bytes());
            sense[7] = 10;
            sense[13] = 2;
            return Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: 0,
            });
        }
        // R6: the transport reports a definite WRITE rejection and zero transferred bytes.
        if *fault == Some(0xfe) && cdb[0] == 0x0a {
            *fault = None;
            return Err(ScsiError::CheckCondition {
                sense: vec![0x72, 5, 0x24, 0],
                bytes_transferred: 0,
            });
        }

        // 0xff is a test-only arm for a validated partial fixed WRITE, with
        // no modeled media mutation so later positioning has an independent oracle.
        if *fault == Some(0xff) && cdb[0] == 0x0a {
            *fault = None;
            assert_eq!(cdb[1] & 1, 1);
            let mut sense = vec![0; 18];
            sense[0] = 0xf0;
            sense[2] = 3;
            sense[3..7].copy_from_slice(&2u32.to_be_bytes());
            sense[7] = 10;
            sense[12] = 0x0c;
            return Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: 4 * BLOCK,
            });
        }
        if *fault == Some(cdb[0]) {
            *fault = None;
            if let Some(path) = self.audit_cut.take() {
                std::fs::rename(&path, path.with_extension("saved")).unwrap();
                std::fs::create_dir(&path).unwrap();
            }
            return Err(ScsiError::TransportError {
                status: 0,
                host_status: 3,
                driver_status: 0,
                info: 1,
                sense: vec![],
            });
        }
        Ok(())
    }
}
impl SgTransport for Transport {
    fn execute_in(&mut self, cdb: &[u8], bytes: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.fail(cdb)?;
        if self.hide_serial && cdb[0] == 0x12 && cdb[1] & 1 != 0 && cdb[2] == 0x80 {
            return Ok(TransferOutcome::clean(0));
        }
        let result = self.inner.execute_in(cdb, bytes)?;
        if cdb[0] == 0x34 {
            let mut injected = self.fault.lock().unwrap();
            match *injected {
                Some(ALTER_PARTITION) => {
                    bytes[7] ^= 1;
                    *injected = None;
                }
                Some(ALTER_POSITION) => {
                    bytes[15] ^= 1;
                    *injected = None;
                }
                _ => (),
            }
        }
        Ok(result)
    }
    fn execute_out(&mut self, cdb: &[u8], bytes: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.fail(cdb)?;
        self.inner.execute_out(cdb, bytes)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.fail(cdb)?;
        if cdb[0] == 0x1e && cdb[4] == 1 && self.cut_after_prevent {
            *self.fault.lock().unwrap() = Some(0x01);
        }
        if matches!(cdb[0], 0x1e | 0x16 | 0x17) {
            return Ok(());
        }
        self.inner.execute_none(cdb).inspect_err(|error| {
            if cdb[0] == 0x1b && cdb[4] == 1 {
                if let Some(hook) = self.on_load_error.take() {
                    hook(error);
                }
            }
        })?;
        // Never synthesize the mark itself. Only change the completion or
        // arm a failure of its auxiliary proof after the model wrote it.
        if cdb[0] == 0x10 {
            let mut injected = self.fault.lock().unwrap();
            match *injected {
                Some(EARLY_WARNING | EARLY_EOM) => {
                    let mut sense = vec![0; 18];
                    sense[0] = 0x70;
                    sense[2] = if *injected == Some(EARLY_WARNING) {
                        0x40
                    } else {
                        0x4d
                    };
                    sense[7] = 10;
                    *injected = None;
                    return Err(ScsiError::CheckCondition {
                        sense,
                        bytes_transferred: 0,
                    });
                }
                Some(FAIL_AUX) => *injected = Some(0x34),
                _ => (),
            }
        }
        Ok(())
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}
const EARLY_WARNING: u8 = 0xe0;
const EARLY_EOM: u8 = 0xe1;
const FAIL_AUX: u8 = 0xe2;
const WRONG_PARTITION: u8 = 0xe3;
const WRONG_POSITION: u8 = 0xe4;
const ALTER_PARTITION: u8 = 0xe5;
const ALTER_POSITION: u8 = 0xe6;
const REJECT_REPAIR_MARK: u8 = 0xe7;

fn media(uuid: TapeUuid) -> VirtualTape {
    let payload = crate::build_tape_bootstrap(
        uuid,
        BLOCK,
        crate::ParityConfig::None,
        "2026-10-15T00:00:00Z",
        "P4-model",
    );
    let mut block = vec![0; BLOCK as usize];
    remanence_parity::bootstrap::write_bootstrap_block(&payload, &mut block).unwrap();
    let mut tape = VirtualTape::empty(3 * 1024 * 1024 * 1024, BLOCK);
    tape.records = vec![Record::Block(block), Record::Filemark];
    tape.written_bytes = u64::from(BLOCK);
    tape
}
fn world() -> SharedVirtualWorld {
    let mut w = VirtualWorld::single_drive("UNUSED", BAY, SERIAL, 0x400, 0);
    w.put_tape_in_drive(BAY, "HAND", None, media(UUID));
    Arc::new(Mutex::new(w))
}
fn state(root: &Path) -> StateHandle {
    state_with_audit(root, true)
}
fn state_with_audit(root: &Path, fsync: bool) -> StateHandle {
    state_with_parity(root, fsync, crate::ParityConfig::None)
}
fn configured_state(root: &Path, fsync: bool) -> StateHandle {
    let mut config = remanence_state::parse_config_toml(&format!(
        r#"
[daemon]
state_dir = "{0}"
default_idle_timeout_seconds = 1800
io_memory_ceiling = "64 MiB"
append_ring_bytes = "16 MiB"
[tape_io]
read_reservoir_bytes = "16 MiB"
[[tape_pools]]
id = "default"
block_size = 262144
[[tape_pool_rules]]
prefix = "HAND"
pool_id = "default"
[journal]
dir = "{0}/journals"
require_trusted_volume = false
[audit]
dir = "{0}/audit"
fsync = true
[index]
sqlite_path = "{0}/index.sqlite"
[cache]
tape_catalog_dir = "{0}/cache"
"#,
        root.display()
    ))
    .unwrap();
    config.audit.fsync = fsync;
    StateHandle::open_with_config(
        remanence_state::StatePaths::from_config(root.join("config.toml"), &config),
        config,
    )
    .unwrap()
}
fn state_with_parity(root: &Path, fsync: bool, parity: crate::ParityConfig) -> StateHandle {
    let mut state = configured_state(root, fsync);
    state
        .provision_tape_with_media(
            remanence_state::ProvisionTapeInput {
                tape_uuid: UUID,
                voltag: "HAND".into(),
                block_size: BLOCK,
                parity,
                force: false,
            },
            remanence_state::LabelProvenance::Operator,
            Some(remanence_state::MediaObservation {
                generation: LtoGen::Lto9,
                source: GenerationSource::Operator,
            }),
        )
        .unwrap();
    state
}
fn adopted_state(root: &Path, parity: crate::ParityConfig) -> StateHandle {
    let mut state = configured_state(root, true);
    state
        .adopt_bootstrap_identity(
            remanence_state::AdoptBootstrapIdentityInput {
                operation_id: uuid::Uuid::new_v4(),
                tape_uuid: UUID,
                voltag: Some("HAND".into()),
                label_provenance: LabelProvenance::Operator,
                observation: Some(remanence_state::MediaObservation {
                    generation: LtoGen::Lto9,
                    source: GenerationSource::Operator,
                }),
                pool_id: Some("default".into()),
                block_size: BLOCK,
                parity,
            },
            remanence_state::BootstrapAdoptionEvidence {
                endpoint: remanence_library::DriveKey::Standalone {
                    drive_serial: SERIAL.into(),
                },
                library_revision: None,
                home_slot: None,
                drive_serial: SERIAL.into(),
                bootstrap_drive_compression: false,
                configured_drive_compression: false,
                physical_tail: remanence_state::BootstrapAdoptionTailEvidence::DataAfterBootstrap,
            },
        )
        .unwrap();
    assert_eq!(
        state.catalog().get_tape(&UUID).unwrap().unwrap().state,
        "recovery_required"
    );
    state
}
fn backend<'a>(
    state: &'a mut StateHandle,
    world: &SharedVirtualWorld,
    root: &Path,
    fault: Arc<Mutex<Option<u8>>>,
) -> Result<OperatorMount<'a>, MountError> {
    OperatorMount::with_transport_for_test(
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(model_transport(world, fault)),
        state,
        root,
    )
}
fn model_transport(world: &SharedVirtualWorld, fault: Arc<Mutex<Option<u8>>>) -> Transport {
    Transport {
        inner: ModelTransport::new(Arc::clone(world), DeviceRole::Drive { bay: BAY }),
        fault,
        audit_cut: None,
        hide_serial: false,
        commands: None,
        cut_after_prevent: false,
        boundary: None,
        on_load_error: None,
    }
}
/// Transfer the original state and proven mount into the production owned actor.
macro_rules! own_mount {
    ($backend:ident, $mounted:ident, $state:ident) => {{
        let paths = $backend.state.paths().clone();
        let config = $backend.state.config().clone();
        let audit = $backend.context.audit_error.clone();
        $backend.finish().unwrap();
        let owner = crate::engine::drive_adapter::MountedDrive::start(
            $state,
            $mounted,
            StaticAllowlist::new([SERIAL]),
            audit,
        )
        .unwrap();
        (owner, move || {
            StateHandle::open_with_config(paths.clone(), config.clone()).unwrap()
        })
    }};
}
fn target() -> MountTarget {
    MountTarget::Device {
        path: DEVICE.into(),
        expected_uuid: Some(UUID),
    }
}
fn request(root: &Path, name: &str) -> WriteObjectToPoolRequest {
    let file = root.join(name);
    std::fs::write(&file, name.as_bytes()).unwrap();
    WriteObjectToPoolRequest {
        pool_id: "default".into(),
        source: crate::WriteObjectSource::Path(file),
        archive_path: name.into(),
        caller_object_id: name.into(),
        expected_content_sha256: None,
        expected_object_id: None,
        input_kind: crate::WriteObjectInputKind::LogicalFile,
        representation: crate::PoolWriteRepresentation::Plaintext,
    }
}
fn fault() -> Arc<Mutex<Option<u8>>> {
    Arc::new(Mutex::new(None))
}
#[test]
fn insertion_removal_and_swap_require_a_new_proof() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    let lock = root.path().join("locks");
    world.lock().unwrap().drive_bays.insert(BAY, None);
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    assert!(mount.mount(target()).is_err());
    drop(mount);
    world
        .lock()
        .unwrap()
        .put_tape_in_drive(BAY, "HAND", None, media(UUID));
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    world.lock().unwrap().drive_bays.insert(BAY, None);
    assert!(actor
        .write_checkpointed(request(root.path(), "removed"))
        .is_err());
    assert_eq!(
        world.lock().unwrap().tapes["HAND"].written_bytes,
        u64::from(BLOCK)
    );
    let _ = actor.finish();
    let state = reopen_state();
    assert!(
        state
            .catalog()
            .list_active_tape_io_fences()
            .unwrap()
            .is_empty(),
        "readiness failure before media dispatch must not quarantine the tape"
    );
    // A distinct invocation proves the swapped BOT against the original UUID.
    let second = tempfile::tempdir().unwrap();
    let mut second_state = self::state(second.path());
    world
        .lock()
        .unwrap()
        .put_tape_in_drive(BAY, "OTHER", None, media([0x74; 16]));
    let mut mount = backend(&mut second_state, &world, &lock, fault()).unwrap();
    assert!(mount.mount(target()).is_err());
    assert_eq!(
        world.lock().unwrap().tapes["OTHER"].written_bytes,
        u64::from(BLOCK)
    );
}
#[test]
#[ignore = "ruling 24: a pre-commit session is process-local, so no durable session exists to recover; the post-commit restart fence waits on ruling 29 (L2)"]
fn crash_after_session_open_allows_read_mount_but_refuses_writes() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    let lock = root.path().join("locks");
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    drop(mounted);
    drop(mount);
    let paths = state.paths().clone();
    let config = state.config().clone();
    drop(state);
    let mut state = StateHandle::open_with_config(paths, config).unwrap();
    let mut recovered = backend(&mut state, &world, &lock, fault()).unwrap();
    let mounted = recovered.mount(target()).unwrap();
    assert!(
        matches!(recovered.mutate_catalog(&mounted, |_| Ok(())), Err(MountError::Refused(ref message)) if message.contains("fence"))
    );
    assert_eq!(
        world.lock().unwrap().tapes["HAND"].written_bytes,
        u64::from(BLOCK)
    );
}
#[test]
fn uncertain_write_cut_records_a_live_end_and_preserves_prior_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    let lock = root.path().join("locks");
    let fault = fault();
    let mut mount = backend(&mut state, &world, &lock, Arc::clone(&fault)).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    actor
        .write_checkpointed(request(root.path(), "first"))
        .unwrap();
    *fault.lock().unwrap() = Some(0x0a);
    assert!(actor
        .write_checkpointed(request(root.path(), "second"))
        .is_err());
    assert!(fault.lock().unwrap().is_none(), "the write cut was reached");
    let _ = actor.finish();
    let mut state = reopen_state();
    assert!(state
        .catalog()
        .list_active_tape_io_fences()
        .unwrap()
        .is_empty());
    let mut reopened = backend(&mut state, &world, &lock, self::fault()).unwrap();
    let mounted = reopened.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(reopened, mounted, state);
    actor
        .write_checkpointed(request(root.path(), "third"))
        .unwrap();
    actor.finish().unwrap();
    let state = reopen_state();
    assert_eq!(state.catalog().list_native_objects().unwrap().len(), 2);
}
/// A terminal component whose log record is durable but whose SQLite
/// projection fails reports the replay retry, and the same request resumes.
#[test]
fn durable_terminal_component_projection_failure_asks_for_replay_and_resumes() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state_with_audit(root.path(), false);
    let sqlite = state.paths().sqlite_path.clone();
    let world = world();
    let lock = root.path().join("locks");
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    actor
        .write_checkpointed(request(root.path(), "component"))
        .unwrap();
    actor.close_session().unwrap();
    let key = uuid::Uuid::new_v4();
    let finalize = || StandaloneFinalizeRequest {
        tape_uuid: UUID,
        acknowledge_tape: UUID,
        expected_pool_id: Some("default".into()),
        reason: "operator finished".into(),
        idempotency_key: key,
    };
    let conn = rusqlite::Connection::open(&sqlite).unwrap();
    conn.execute_batch("create trigger fail_component_projection before update of finalization_progress on tapes when new.finalization_progress = 'after_replica_a' begin select raise(abort, 'injected component projection failure'); end;").unwrap();
    let error = actor
        .finalize_standalone(finalize())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("terminal component is durable; retry after tape-log replay"),
        "{error}"
    );
    assert!(
        error.contains("injected component projection failure"),
        "{error}"
    );
    conn.execute_batch("drop trigger fail_component_projection")
        .unwrap();
    drop(conn);
    let _ = actor.finish();
    let mut state = reopen_state();
    // The standalone owner fences the tape on the failed request; after the
    // operator's release the same request resumes from the durable log.
    let fences = state.catalog().list_active_tape_io_fences().unwrap();
    assert!(!fences.is_empty());
    for fence in fences {
        state
            .release_tape_io_fence(&fence.quarantine_id, "projection fault removed", false)
            .unwrap();
    }
    let holds = state.library_runtime().standalone_drive_holds().unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].drive_serial, SERIAL);
    assert!(state
        .library_runtime()
        .release_standalone_drive_hold(
            &format!("library:{}", holds[0].fence),
            "projection fault removed",
            AuditActor::local_user(),
        )
        .unwrap()
        .is_some());
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    actor.finalize_standalone(finalize()).unwrap();
    let _ = actor.finish();
    let state = reopen_state();
    assert_eq!(
        state.catalog().get_tape(&UUID).unwrap().unwrap().state,
        "sealed"
    );
}

/// Typed catch-up restores a lost SQLite seal before supersede-tail can dispatch a write.
#[test]
fn supersede_tail_refuses_a_sealed_log_that_sqlite_reports_ready() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state_with_audit(root.path(), false);
    let sqlite = state.paths().sqlite_path.clone();
    let world = world();
    let lock = root.path().join("locks");
    let runtime = state.library_runtime();
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    actor
        .write_checkpointed(request(root.path(), "sealed"))
        .unwrap();
    actor.close_session().unwrap();
    actor
        .finalize_standalone(StandaloneFinalizeRequest {
            tape_uuid: UUID,
            acknowledge_tape: UUID,
            expected_pool_id: Some("default".into()),
            reason: "operator finished".into(),
            idempotency_key: uuid::Uuid::new_v4(),
        })
        .unwrap();
    rusqlite::Connection::open(&sqlite)
        .unwrap()
        .execute(
            "update tapes set state = 'ready', finalization_progress = null, finalization_trigger = null, finalization_operation_id = null, finalization_edition_digest = null, finalization_layout_digest = null, finalization_outcome = null, completed_replicas = null where tape_uuid = ?1",
            [UUID.as_slice()],
        )
        .unwrap();
    remanence_state::projector::open(&sqlite)
        .unwrap()
        .write_handle()
        .fixture_forget_projection_markers()
        .unwrap();
    runtime.fixture_mark_projection_dirty();
    let before = dispatched_writes(&world);
    // On typed state, catch-up repairs a lost SQLite seal from the logs.
    let refusal = actor
        .supersede_tail_confirmed("HAND", |_, _| Ok(()))
        .unwrap_err()
        .to_string();
    assert!(
        refusal.contains("terminal finalization prevents tail discard"),
        "{refusal}"
    );
    assert_eq!(dispatched_writes(&world), before);
    let _ = actor.finish();
    drop(runtime);
    let state = reopen_state();
    assert_eq!(
        state.catalog().get_tape(&UUID).unwrap().unwrap().state,
        "sealed"
    );
}
#[test]
fn checkpoint_finalize_and_terminal_restore_share_the_production_funnels() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state_with_audit(root.path(), false);
    let world = world();
    let lock = root.path().join("locks");
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    actor
        .write_checkpointed(request(root.path(), "first"))
        .unwrap();
    actor
        .write_checkpointed(request(root.path(), "second"))
        .unwrap();
    let id = uuid::Uuid::new_v4();
    let finalize = || StandaloneFinalizeRequest {
        tape_uuid: UUID,
        acknowledge_tape: UUID,
        expected_pool_id: Some("default".into()),
        reason: "operator finished".into(),
        idempotency_key: id,
    };
    actor.close_session().unwrap();
    actor.finalize_standalone(finalize()).unwrap();
    actor.finalize_standalone(finalize()).unwrap();
    let before_replay = dispatched_writes(&world);
    assert!(actor
        .write_checkpointed(request(root.path(), "first"))
        .unwrap()
        .is_replay());
    assert_eq!(dispatched_writes(&world), before_replay);
    let output = root.path().join("restored");
    actor.finish().unwrap();
    let mut state = reopen_state();
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    let report = crate::restore_catalogless(&mut mounted.drive, &output, None).unwrap();
    assert_eq!(report["terminal_index"], true, "{report}");
    assert_eq!(
        std::fs::read(output.join("candidate-1/first")).unwrap(),
        b"first"
    );
    assert_eq!(
        std::fs::read(output.join("candidate-2/second")).unwrap(),
        b"second"
    );
    mount.release(mounted);
}
/// Every file and directory below `path`, as relative paths, sorted.
fn journal_tree(path: &Path) -> Vec<PathBuf> {
    fn visit(root: &Path, path: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap().path();
            out.push(entry.strip_prefix(root).unwrap().to_path_buf());
            if entry.is_dir() {
                visit(root, &entry, out);
            }
        }
    }
    let mut out = Vec::new();
    visit(path, path, &mut out);
    out.sort();
    out
}
/// A source journal directory as a previous host leaves it: one initialized native log for the
/// model tape. The import is refused before it is read; this is what a non-refusing import would
/// have staged and published.
fn source_journal(root: &Path, parity: crate::ParityConfig) -> PathBuf {
    let source = state_with_parity(root, true, parity.clone());
    let scheme = match parity {
        crate::ParityConfig::Scheme(scheme) => Some(scheme),
        _ => None,
    };
    let authority = remanence_state::TapeAuthority::open(
        source.paths().journal_dir.join("tapes"),
        UUID,
        &source.paths().sqlite_path,
    )
    .unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    lease
        .publish_initialized(
            BLOCK,
            scheme,
            remanence_parity::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .unwrap();
    drop(lease);
    source.paths().journal_dir.clone()
}
/// Ruling 32-L1: the import refuses before it checks, stages, publishes or writes anything,
/// whatever the source or the tape's restrictions are.
fn assert_import_refused(
    mount: &mut OperatorMount<'_>,
    mounted: &mut MountedTape,
    from: &Path,
    world: &SharedVirtualWorld,
) {
    let journal_dir = mount.state.paths().journal_dir.clone();
    let sqlite = mount.state.paths().sqlite_path.clone();
    let commands = world.lock().unwrap().command_log.len();
    let tree = journal_tree(&journal_dir);
    let before = crate::tests::refusal_tests::mark(&sqlite);
    let tape_state = mount
        .state
        .catalog()
        .get_tape(&UUID)
        .unwrap()
        .unwrap()
        .state;
    let error = mount
        .import_journals(mounted, from)
        .unwrap_err()
        .to_string();
    assert!(error.starts_with("JournalImportDeferred"), "{error}");
    assert_eq!(
        world.lock().unwrap().command_log.len(),
        commands,
        "the refusal sends no SCSI command"
    );
    assert_eq!(
        journal_tree(&journal_dir),
        tree,
        "no staging directory and no publication"
    );
    assert!(!remanence_state::TapeAuthority::exists(journal_dir.join("tapes"), UUID).unwrap());
    // The refusal is counted in the library log: one record, which the projection applies and
    // projects nothing from. Every row outside the projection's own books is unchanged.
    crate::tests::refusal_tests::assert_grew_by(&sqlite, &before, 1);
    assert_eq!(
        mount
            .state
            .catalog()
            .get_tape(&UUID)
            .unwrap()
            .unwrap()
            .state,
        tape_state
    );
}

/// Idle removal leaves the adopted tape without a journal, and ruling 32-L1 then refuses the
/// import of any journal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopted_idle_unload_leaves_the_journal_absent_and_import_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let from = source_journal(&root.path().join("original"), crate::ParityConfig::None);
    let world = world();
    let lock = root.path().join("locks");
    let mut adopted = adopted_state(&root.path().join("new-host"), crate::ParityConfig::None);
    crate::write_owner::tests::unload_adopted_cartridge(&adopted, world.clone(), UUID).await;
    {
        let mut world = world.lock().unwrap();
        world.drive_bays.insert(BAY, Some("HAND".into()));
        world.slots[0].full = false;
        world.slots[0].barcode = None;
    }
    let mut mount = backend(&mut adopted, &world, &lock, fault()).unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    assert_import_refused(&mut mount, &mut mounted, &from, &world);
    mount.release(mounted);
}

/// Ruling 32-L1: a journal import, repeated or not, is refused before any effect and grants no
/// append authority, so the adopted tape stays `recovery_required`.
#[test]
fn journal_import_is_refused_before_any_effect_and_authorizes_no_append() {
    let root = tempfile::tempdir().unwrap();
    let from = source_journal(&root.path().join("original"), crate::ParityConfig::None);
    let world = world();
    let lock = root.path().join("locks");
    let mut state = adopted_state(&root.path().join("new-host"), crate::ParityConfig::None);
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    assert_import_refused(&mut mount, &mut mounted, &from, &world);
    assert_import_refused(&mut mount, &mut mounted, &from, &world);
    mount.release(mounted);
    assert_eq!(
        state.catalog().get_tape(&UUID).unwrap().unwrap().state,
        "recovery_required"
    );
}

/// Ruling 32-L1, counted. Each refused import is one `RefusalRecorded` naming the mounted tape,
/// in the library log of the state that refused it, and the log holds nothing else of them.
#[test]
fn journal_import_refusal_is_recorded_each_time_with_its_tape() {
    use crate::tests::refusal_tests::{read_log, refusals, RecordedRefusal};
    let root = tempfile::tempdir().unwrap();
    let from = source_journal(&root.path().join("original"), crate::ParityConfig::None);
    let world = world();
    let lock = root.path().join("locks");
    let mut state = adopted_state(&root.path().join("new-host"), crate::ParityConfig::None);
    let paths = state.paths().clone();
    let library_uuid = state.library_runtime().manifest().library_uuid();
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    assert_import_refused(&mut mount, &mut mounted, &from, &world);
    assert_import_refused(&mut mount, &mut mounted, &from, &world);
    mount.release(mounted);
    drop(state);

    let log = read_log(&paths, library_uuid);
    let expected = RecordedRefusal::expect(
        14,
        "JournalImportDeferred",
        "tape",
        Some(UUID),
        remanence_state::AuditActor::local_user(),
    );
    assert_eq!(refusals(&log), [expected.clone(), expected]);
    assert!(
        log[log.len() - 2..]
            .iter()
            .all(|(tag, _)| *tag == remanence_state::library_log::Tag::Diagnostic),
        "the two refusals are the last two records: {log:?}"
    );
}

#[test]
fn encrypted_scan_uses_the_same_contained_restore_sink() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    let key = remanence_aead::RecipientPrivateKey::new([9; 16], "model", [7; 32]).unwrap();
    let mut input = request(root.path(), "secret");
    input.representation = crate::PoolWriteRepresentation::Encrypted {
        recipients: vec![
            key.public_key(0).unwrap(),
            remanence_aead::RecipientPrivateKey::new([10; 16], "backup", [8; 32])
                .unwrap()
                .public_key(1)
                .unwrap(),
        ],
    };
    actor.write_checkpointed(input).unwrap();
    let _ = actor.finish();
    let mut state = reopen_state();
    let mut mount = self::backend(
        &mut state,
        &world,
        &root.path().join("locks"),
        self::fault(),
    )
    .unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    let refused =
        crate::scan_and_restore(&mut mounted.drive, &root.path().join("no-key"), None).unwrap();
    assert!(refused.to_string().contains("--private-key"));
    let output = root.path().join("with-key");
    let report = crate::scan_and_restore(&mut mounted.drive, &output, Some(&key)).unwrap();
    assert_eq!(report["candidates"][0]["status"], "restored", "{report}");
    assert_eq!(
        std::fs::read(output.join("candidate-1/secret")).unwrap(),
        b"secret"
    );
    mount.release(mounted);
}

#[test]
fn position_overflow_refuses_without_motion_and_reservation_is_opt_in() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let mut mount = OperatorMount::with_transport_for_test(
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(Transport {
            on_load_error: None,
            inner: ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: BAY }),
            fault: fault(),
            audit_cut: None,
            hide_serial: false,
            boundary: None,
            commands: Some(Arc::clone(&commands)),
            cut_after_prevent: false,
        }),
        &mut state,
        &root.path().join("locks"),
    )
    .unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    let count = world.lock().unwrap().command_log.len();
    assert!(
        crate::position_to_object(&mut mounted.drive, crate::BotRelativeTapeFile(u64::MAX))
            .is_err()
    );
    assert_eq!(world.lock().unwrap().command_log.len(), count);
    assert!(!mounted.reserved);
    let reservations = || {
        commands
            .lock()
            .unwrap()
            .iter()
            .map(|cdb| cdb[0])
            .filter(|opcode| matches!(opcode, 0x16 | 0x17))
            .collect::<Vec<_>>()
    };
    assert!(reservations().is_empty());
    mount.reserve(&mut mounted).unwrap();
    assert_eq!(reservations(), [0x16]);
    assert!(mounted.reserved);
    mount.release(mounted);
    assert_eq!(reservations(), [0x16, 0x17]);
}

/// Ruling 32-L1: the refusal does not look at the source, so a missing log and a complete one are
/// refused alike and nothing is published to the destination.
#[test]
fn parity_import_is_refused_whether_or_not_the_source_log_is_present() {
    let root = tempfile::tempdir().unwrap();
    let parity = crate::ParityConfig::Scheme(remanence_parity::ParityScheme {
        id: remanence_parity::SchemeId::new_static("p4-import"),
        data_blocks_per_stripe: 2,
        parity_blocks_per_stripe: 1,
        stripes_per_neighborhood: 1,
    });
    let world = world();
    let bootstrap =
        crate::build_tape_bootstrap(UUID, BLOCK, parity.clone(), "2026-10-15T00:00:00Z", "P4");
    let mut block = vec![0; BLOCK as usize];
    remanence_parity::bootstrap::write_bootstrap_block(&bootstrap, &mut block).unwrap();
    world.lock().unwrap().tapes.get_mut("HAND").unwrap().records[0] = Record::Block(block);
    let lock = root.path().join("locks");
    let from = source_journal(&root.path().join("original"), parity.clone());
    let partner = from
        .join("tapes")
        .join(format!("{}.remtape", uuid::Uuid::from_bytes(UUID).simple()));
    let mut state = adopted_state(&root.path().join("new-host"), parity);
    let destination = state.paths().journal_dir.join("tapes");
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    let hidden = remanence_state::authority::row_fixtures::hide_authority(&partner).unwrap();
    assert_import_refused(&mut mount, &mut mounted, &from, &world);
    hidden.restore().unwrap();
    assert_import_refused(&mut mount, &mut mounted, &from, &world);
    assert!(!remanence_state::TapeAuthority::exists(&destination, UUID).unwrap());
    mount.release(mounted);
}

/// DEC-1 and D-N-1-1: the coupled failure latches until recovery, but a durable live ending owes no fence.
#[test]
fn combined_transport_and_audit_failure_latches_until_recovery_then_owes_no_fence() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let recovery_paths = state.paths().clone();
    let library_uuid = state.library_runtime().manifest().library_uuid();
    let world = world();
    // This fault starts after the fixture's real complete Bootstrap+delimiter.
    // Publish that verified native fact; fresh-media refusal has its own test.
    {
        use remanence_state::authority::TapeAuthorityView;
        let records = world.lock().unwrap().tapes["HAND"].records.clone();
        assert_eq!(records.len(), 2);
        let Record::Block(bytes) = &records[0] else {
            panic!("Bootstrap")
        };
        let bootstrap = remanence_parity::bootstrap::parse_bootstrap_block(bytes).unwrap();
        assert_eq!(bootstrap.tape_uuid, UUID);
        assert_eq!(bootstrap.block_size_bytes, BLOCK);
        assert!(bootstrap.scheme.is_none());
        assert!(matches!(records[1], Record::Filemark));
        let authority = remanence_state::TapeAuthority::open(
            state.paths().journal_dir.join("tapes"),
            UUID,
            &state.paths().sqlite_path,
        )
        .unwrap();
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
        state
            .write_handle()
            .project_tape_log(&lease.freeze().unwrap())
            .unwrap();
    }
    let audit_path = std::fs::read_dir(state.paths().audit_dir.clone())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|e| e == "remlib"))
        .unwrap();
    let fault = fault();
    let mut backend = OperatorMount::with_transport_for_test(
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(Transport {
            on_load_error: None,
            inner: ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: BAY }),
            fault: Arc::clone(&fault),
            audit_cut: Some(audit_path.clone()),
            hide_serial: false,
            commands: None,
            cut_after_prevent: false,
            boundary: None,
        }),
        &mut state,
        &root.path().join("locks"),
    )
    .unwrap();
    let mounted = backend.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(backend, mounted, state);
    actor.open_session("default").unwrap(); // Commit BOT before injecting the Object failure.
    *fault.lock().unwrap() = Some(0x0a);
    let failed_write = actor
        .write_checkpointed(request(root.path(), "cut"))
        .unwrap_err();
    eprintln!("coupled failure: {failed_write}");
    assert!(actor
        .write_checkpointed(request(root.path(), "latched"))
        .is_err());
    assert!(actor
        .catalog_index()
        .list_active_tape_io_fences()
        .unwrap()
        .is_empty());
    std::fs::remove_dir(&audit_path).unwrap();
    std::fs::rename(audit_path.with_extension("saved"), &audit_path).unwrap();
    let count = dispatched_writes(&world);
    for _ in 0..2 {
        let error = actor
            .write_checkpointed(request(root.path(), "retry"))
            .unwrap_err();
        assert!(!error.to_string().is_empty(), "retry must remain refused");
    }
    assert_eq!(dispatched_writes(&world), count);
    let _ = actor.finish();
    // Exercise the existing explicit publication recovery algorithm, retaining
    // every complete frame and syncing it before clearing the ambiguity marker.
    // This is a reproduction of the remaining startup integration boundary.
    {
        use remanence_state::library_log::{
            native_view::NativeTapeView,
            store::{Clock, Origin, UuidSource},
            LibraryLog,
        };
        struct ClockNow;
        impl Clock for ClockNow {
            fn now(&self) -> u64 {
                1
            }
        }
        struct Fresh;
        impl UuidSource for Fresh {
            fn next(&self, _: u64) -> [u8; 16] {
                *uuid::Uuid::new_v4().as_bytes()
            }
        }
        let _lease = remanence_state::StateLockGuard::acquire(&recovery_paths.state_dir).unwrap();
        let native = remanence_state::tape_log::store::Store::open(
            recovery_paths.journal_dir.join("tapes"),
            UUID,
            &recovery_paths.sqlite_path,
        )
        .unwrap();
        let native = native.snapshot().unwrap();
        eprintln!(
            "durable native ending after failed fence: {:?}",
            native
                .summary()
                .last_session_end
                .as_ref()
                .map(|end| end.reason)
        );
        assert!(
            native.summary().last_session_end.is_some(),
            "exercise durable native ending"
        );
        let view = NativeTapeView::probe(
            &recovery_paths.journal_dir.join("tapes"),
            &recovery_paths.sqlite_path,
        )
        .unwrap();
        let mut log = LibraryLog::open(
            &recovery_paths.audit_dir,
            library_uuid,
            Origin {
                host: "r11-reproduction".into(),
                pid: std::process::id(),
                build: "test".into(),
            },
            Box::new(ClockNow),
            Box::new(Fresh),
            true,
            &view,
        )
        .unwrap();
        log.clear_ambiguity(&view).unwrap();
    }
    let mut state = reopen_state();
    // DEC-1 and D-N-1-1: recovery preserves the durable ending without a quarantine.
    let recovered = self::backend(
        &mut state,
        &world,
        &root.path().join("locks"),
        self::fault(),
    )
    .unwrap();
    drop(recovered);
    let expected = state.catalog().list_active_tape_io_fences().unwrap();
    assert!(
        expected.is_empty(),
        "a durable live ending owes no quarantine (DEC-1, D-N-1-1)"
    );
    let paths = state.paths().clone();
    let config = state.config().clone();
    drop(state);
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", paths.sqlite_path.display()));
        if p.exists() {
            std::fs::remove_file(p).unwrap();
        }
    }
    for _ in 0..2 {
        let state = StateHandle::open_with_config(paths.clone(), config.clone()).unwrap();
        let actual = state.catalog().list_active_tape_io_fences().unwrap();
        assert!(actual.is_empty(), "rebuild preserves the no-fence ending");
        drop(state);
    }
}

#[test]
fn automatic_terminal_close_reproves_after_checkpoint_publication() {
    for ua in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path());
        let paths = state.paths().clone();
        let mut config = state.config().clone();
        drop(state);
        config.tape_pools[0].capacity_cap_bytes = Some(3 * 1024 * 1024 * 1024);
        config.tape_pools[0].watermark_low = 0.000001;
        config.tape_pools[0].watermark_high = 0.25;
        let mut state = StateHandle::open_with_config(paths, config).unwrap();
        let checkpoint = remanence_state::authority::fixtures::AuthorityBuilder::new(
            state.paths().journal_dir.join("tapes"),
            UUID,
        )
        .build()
        .unwrap();
        let checkpoint = Arc::new(checkpoint);
        let world = world();
        let seen = Arc::new(Mutex::new(false));
        let mut backend = OperatorMount::with_transport_for_test(
            Path::new(DEVICE),
            &StaticAllowlist::new([SERIAL]),
            Box::new(Transport {
                on_load_error: None,
                inner: ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: BAY }),
                fault: fault(),
                audit_cut: None,
                hide_serial: false,
                commands: None,
                cut_after_prevent: false,
                boundary: Some((
                    Arc::clone(&checkpoint),
                    Arc::clone(&world),
                    ua,
                    Arc::clone(&seen),
                )),
            }),
            &mut state,
            &root.path().join("locks"),
        )
        .unwrap();
        let mounted = backend.mount(target()).unwrap();
        let (mut actor, reopen_state) = own_mount!(backend, mounted, state);
        let receipt = actor
            .write_checkpointed(request(root.path(), "boundary"))
            .unwrap();
        assert!(!receipt.object.object_id.is_empty());
        let _ = actor.finish();
        assert!(
            *seen.lock().unwrap(),
            "post-reply readiness boundary exercised"
        );
        assert!(checkpoint
            .acquire_exclusive_for_terminal_recovery()
            .unwrap()
            .last_record_bounded()
            .unwrap()
            .is_some());
        assert!(
            checkpoint.terminal_finalization_intent().unwrap().is_some(),
            "decision precedes the object reply and media readiness"
        );
        if !ua {
            assert_eq!(
                world.lock().unwrap().tapes["SWAPPED"].written_bytes,
                u64::from(BLOCK)
            );
        }
        assert!(
            world.lock().unwrap().tapes["HAND"].written_bytes < 16 * 1024 * 1024,
            "no terminal extent written"
        );
        let _ = actor.finish();
        drop(reopen_state());
    }
}

#[test]
fn barcode_mount_preserves_the_legacy_read_command_stream_without_generation() {
    let root = tempfile::tempdir().unwrap();
    let state = configured_state(root.path(), true);
    state
        .write_handle()
        .provision_tape(remanence_state::ProvisionTapeInput {
            tape_uuid: UUID,
            voltag: "HAND".into(),
            block_size: BLOCK,
            parity: crate::ParityConfig::None,
            force: false,
        })
        .unwrap();
    let policy = StaticAllowlist::new(["UNUSED"]);
    let mut streams = Vec::new();
    for legacy in [true, false] {
        let world = world();
        let snapshot = world.lock().unwrap().library_snapshot();
        let shared = Arc::clone(&world);
        let mut library = snapshot
            .open_with(&policy, move |path| {
                let role = shared.lock().unwrap().role_for_path(path).unwrap();
                Ok(Box::new(ModelTransport::new(Arc::clone(&shared), role)))
            })
            .unwrap();
        world.lock().unwrap().command_log.clear();
        if legacy {
            let mut drive =
                crate::load_tape_by_uuid(state.catalog(), &mut library, &policy, &UUID).unwrap();
            drive.rewind().unwrap();
            crate::verify_tape_identity(&mut DriveHandleSource(&mut drive), &UUID).unwrap();
        } else {
            let mut backend = ChangerMount {
                library: &mut library,
                policy: &policy,
                index: state.catalog(),
            };
            let mounted = backend
                .mount(MountTarget::Tape { tape_uuid: UUID })
                .unwrap();
            assert!(
                mounted.generation.is_none(),
                "generation cannot be invented for reads"
            );
            backend.release(mounted);
        }
        streams.push(
            world
                .lock()
                .unwrap()
                .command_log
                .iter()
                .map(|c| c.opcode)
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(streams[0], streams[1]);
    // INQUIRY/VPD from opening the loaded drive, then the existing identity
    // verification prefix: REWIND, LOCATE, READ POSITION, READ.
    assert_eq!(streams[1], [0x12, 0x12, 0x01, 0x92, 0x34, 0x08]);
    assert!(
        !streams[1].contains(&0x00) && !streams[1].contains(&0x1e),
        "no new readiness or removal commands"
    );
    assert_eq!(streams[1].iter().filter(|&&op| op == 0x01).count(), 1);
}

fn authority_snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, path: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, files);
            }
            // SQLite read-lock slots are volatile shared-memory coordination,
            // not durable authority. Database and WAL bytes remain covered.
            else if !path.to_string_lossy().ends_with("-shm") {
                files.insert(
                    path.strip_prefix(root).unwrap().into(),
                    std::fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}
#[test]
fn ephemeral_open_and_mount_leave_all_durable_authority_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    let mut backend = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = backend.mount(target()).unwrap();
    backend.release(mounted);
    seed_native_open_session(
        &mut state,
        remanence_library::DriveKey::new("LIB", 0x100),
        [0x44; 16],
    );
    let before = authority_snapshot(root.path());
    let policy = StaticAllowlist::new([DEVICE]).with_unserialized_device_allowed(Path::new(DEVICE));
    let mut backend = OperatorMount::with_transport_for_test(
        Path::new(DEVICE),
        &policy,
        Box::new(Transport {
            on_load_error: None,
            inner: ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: BAY }),
            fault: fault(),
            audit_cut: None,
            hide_serial: true,
            commands: None,
            cut_after_prevent: false,
            boundary: None,
        }),
        &mut state,
        &root.path().join("ephemeral-locks"),
    )
    .unwrap();
    let mounted = backend.mount(target()).unwrap();
    assert!(!mounted.writable());
    backend.release(mounted);
    let after = authority_snapshot(root.path());
    let changed: Vec<_> = after
        .iter()
        .filter(|(p, bytes)| before.get(*p) != Some(*bytes))
        .map(|(p, _)| p)
        .collect();
    assert!(changed.is_empty(), "authority files changed: {changed:?}");
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>()
    );
}

#[test]
fn catalogless_manifest_named_members_use_a_disjoint_payload_namespace() {
    use remanence_format::{RemTarFileSpec, RemTarFileStream, RemTarObjectOptions};
    use sha2::{Digest, Sha256};
    for kind in ["file", "directory", "symlink"] {
        let root = tempfile::tempdir().unwrap();
        let mut state = state(root.path());
        let world = world();
        let spec = match kind {
            "file" => RemTarFileSpec::new(
                "manifest.json",
                "member",
                7,
                Sha256::digest(b"payload").into(),
            ),
            "directory" => RemTarFileSpec::directory("manifest.json/", "member"),
            _ => RemTarFileSpec::symlink("manifest.json", "member", "target.txt"),
        };
        let mut data = std::io::Cursor::new(if kind == "file" {
            b"payload".as_slice()
        } else {
            b"".as_slice()
        });
        let mut target_bytes = std::io::Cursor::new(b"target".as_slice());
        let target_spec =
            RemTarFileSpec::new("target.txt", "target", 6, Sha256::digest(b"target").into());
        let mut inputs = [
            RemTarFileStream::new(spec, &mut data),
            RemTarFileStream::new(target_spec, &mut target_bytes),
        ];
        let mut options =
            RemTarObjectOptions::new("collision", "test", "2026-10-15T00:00:00Z", "manifest");
        options.chunk_size = BLOCK as usize;
        let mut sink = remanence_library::VecBlockSink::new();
        remanence_format::write_rem_tar_object_from_readers(&mut sink, &options, &mut inputs)
            .unwrap();
        {
            let mut w = world.lock().unwrap();
            let tape = w.tapes.get_mut("HAND").unwrap();
            tape.written_bytes += sink.blocks.len() as u64 * u64::from(BLOCK);
            tape.records
                .extend(sink.blocks.into_iter().map(Record::Block));
            tape.records.push(Record::Filemark);
        }
        let mut backend = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
        let mut mounted = backend.mount(target()).unwrap();
        let out = root.path().join("out");
        let report = crate::scan_and_restore(&mut mounted.drive, &out, None).unwrap();
        assert_eq!(
            report["candidates"][0]["status"], "restored",
            "{kind}: {report}"
        );
        let candidate = out.join("candidate-1");
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(candidate.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(metadata["payload"], "payload");
        let member = candidate.join("payload/manifest.json");
        match kind {
            "file" => assert_eq!(std::fs::read(member).unwrap(), b"payload"),
            "directory" => assert!(member.is_dir()),
            _ => assert_eq!(std::fs::read_link(member).unwrap(), Path::new("target.txt")),
        }
        // The collision layout must reject links at either directory boundary,
        // before creating a report or payload outside the selected destination.
        for link_at in ["candidate-1", "candidate-1/payload"] {
            let hostile = root
                .path()
                .join(format!("hostile-{}", link_at.replace('/', "-")));
            let outside = root
                .path()
                .join(format!("outside-{}", link_at.replace('/', "-")));
            std::fs::create_dir(&outside).unwrap();
            let link = hostile.join(link_at);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let report = crate::scan_and_restore(&mut mounted.drive, &hostile, None).unwrap();
            assert_eq!(
                report["candidates"][0]["status"], "refused",
                "{kind}: {report}"
            );
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        }
        backend.release(mounted);
    }
}

/// Seed an unresolved native write session and refresh its typed projection.
fn seed_native_open_session(
    state: &mut StateHandle,
    endpoint: remanence_library::DriveKey,
    tape: TapeUuid,
) -> uuid::Uuid {
    use remanence_state::authority::TapeAuthorityView as _;
    let id = uuid::Uuid::new_v4();
    state.catch_up_authority_projection().unwrap();
    state
        .provision_tape_with_media(
            remanence_state::ProvisionTapeInput {
                tape_uuid: tape,
                voltag: "LIBRARY".into(),
                block_size: BLOCK,
                parity: crate::ParityConfig::None,
                force: false,
            },
            remanence_state::LabelProvenance::Operator,
            Some(remanence_state::MediaObservation {
                generation: LtoGen::Lto9,
                source: GenerationSource::Operator,
            }),
        )
        .unwrap();
    let authority = remanence_state::TapeAuthority::open(
        state.paths().journal_dir.join("tapes"),
        tape,
        &state.paths().sqlite_path,
    )
    .unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    lease
        .publish_initialized(
            BLOCK,
            None,
            remanence_state::tape_log::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .unwrap();
    lease
        .open_session(
            *id.as_bytes(),
            "2026-11-02T00:00:00Z".into(),
            remanence_state::tape_log::SessionDrive {
                serial: "DRV-TEST".into(),
                vendor: None,
                product: None,
                endpoint: (&endpoint).into(),
                drive_uuid: None,
            },
        )
        .unwrap();
    drop(lease);
    let snapshot = authority.freeze().unwrap();
    state.library_runtime().refresh_native(&snapshot).unwrap();
    state.library_runtime().catch_up().unwrap();
    id
}

macro_rules! append_for_rollback {
    (&mut $state:ident, $world:expr, $root:expr, $name:expr) => {{
        let world = $world;
        let root = $root;
        let mut mount = backend(&mut $state, world, &root.join("locks"), fault()).unwrap();
        let mounted = mount.mount(target()).unwrap();
        let (mut actor, reopen_state) = own_mount!(mount, mounted, $state);
        let result = actor.write_checkpointed(request(root, $name));
        let _ = actor.finish();
        $state = reopen_state();
        let _ = &$state; // The caller regains state ownership even on refusal.
        result
    }};
}
/// Publish an endpoint operation through the producer used by pool_ops/write_tests.
fn seed_operation_session(
    state: &StateHandle,
    endpoint: remanence_library::DriveKey,
    tape: TapeUuid,
) -> uuid::Uuid {
    use remanence_state::library_log as lib;
    let id = uuid::Uuid::new_v4();
    state
        .library_runtime()
        .observe_session(
            *id.as_bytes(),
            lib::SessionKind::Operation,
            Some(&endpoint),
            Some(tape),
            lib::SessionEvent::Opened,
            None,
            AuditActor::System,
            (None, None),
        )
        .unwrap();
    id
}

#[test]
fn restart_recovery_is_shared_and_scoped_to_the_owned_endpoint() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    // D-C3a-1c-1: prime a native media commit before opening the crash session.
    let world = world();
    set_rollback_bootstrap(&world, crate::ParityConfig::None);
    append_for_rollback!(&mut state, &world, root.path(), "A").unwrap();

    let library_tape = [0x44; 16];
    // Accepted source fact (D-C3a-1c-1): state_with_parity supplies a recorded medium.
    state
        .provision_tape_with_media(
            remanence_state::ProvisionTapeInput {
                tape_uuid: library_tape,
                voltag: "LIBRARY".into(),
                block_size: BLOCK,
                parity: crate::ParityConfig::None,
                force: false,
            },
            remanence_state::LabelProvenance::Operator,
            Some(remanence_state::MediaObservation {
                generation: LtoGen::Lto9,
                source: GenerationSource::Operator,
            }),
        )
        .unwrap();
    let library_session = seed_operation_session(
        &state,
        remanence_library::DriveKey::new("LIB", 0x100),
        library_tape,
    );
    let standalone_session = seed_operation_session(
        &state,
        remanence_library::DriveKey::Standalone {
            drive_serial: SERIAL.into(),
        },
        UUID,
    );
    open_crash_fixture(&state);
    // Like drive_adapter's passing automatic-terminal-completion fixture,
    // refresh the external native producer's prefix before runtime catch-up.
    {
        use remanence_state::authority::TapeAuthorityView as _;
        let authority = remanence_state::TapeAuthority::open(
            state.paths().journal_dir.join("tapes"),
            UUID,
            &state.paths().sqlite_path,
        )
        .unwrap();
        let snapshot = authority.freeze().unwrap();
        state.library_runtime().refresh_native(&snapshot).unwrap();
        state.library_runtime().catch_up().unwrap();
    }
    let before = state.calibration_control().row(library_tape).write_epoch;
    assert!(backend(&mut state, &world, &root.path().join("locks"), fault()).is_ok());
    let open = state.catalog().non_terminal_sessions().unwrap();
    assert!(open.iter().any(|s| s.session_id == library_session));
    assert!(!open.iter().any(|s| s.session_id == standalone_session));
    assert_eq!(
        state.calibration_control().row(library_tape).write_epoch,
        before
    );
    // C8-G2 / DEC-2: endpoint recovery ends only its library sessions and
    // raises no native-write restart fence; the tape's next open resolves that write.
    assert!(state
        .catalog()
        .list_active_tape_io_fences()
        .unwrap()
        .is_empty());
    let native_before_global = state.calibration_control().row(UUID).write_epoch;
    // The daemon uses exactly this boundary with global state ownership.
    assert_eq!(
        state
            .recover_sessions_after_restart(None, |_, _| Ok(()))
            .unwrap(),
        1
    );
    let open = state.catalog().non_terminal_sessions().unwrap();
    assert!(open.iter().all(|session| session.session_kind == "write"));
    assert_eq!(open.len(), 1);
    let native_session = uuid::Uuid::from_bytes([0xc7; 16]);
    assert_eq!(open[0].session_id, native_session);
    assert_eq!(
        state
            .catalog()
            .session_state(native_session)
            .unwrap()
            .as_deref(),
        Some("open")
    );
    assert!(state.calibration_control().row(UUID).write_epoch > native_before_global);
}

/// Ruling 32-L1: the refusal does not depend on the tape's fence or seal, and an import that is
/// refused leaves the quarantine and terminal restrictions exactly as they were.
#[test]
fn imported_authority_preserves_quarantine_and_terminal_restrictions() {
    let root = tempfile::tempdir().unwrap();
    let from = source_journal(&root.path().join("source"), crate::ParityConfig::None);
    let world = world();
    for restricted in ["fence", "sealed"] {
        let mut state = adopted_state(&root.path().join(restricted), crate::ParityConfig::None);
        let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
        let mut mounted = mount.mount(target()).unwrap();
        if restricted == "fence" {
            mount
                .state
                .write_handle()
                .record_tape_io_fence(remanence_state::TapeIoFenceInput {
                    tape_uuid: UUID,
                    barcode: Some("HAND".into()),
                    reason: "unrelated".into(),
                    evidence_json: None,
                })
                .unwrap();
        } else {
            mount.state.write_handle().seal_tape(UUID).unwrap();
        }
        assert_import_refused(&mut mount, &mut mounted, &from, &world);
        let tape = mount.state.catalog().get_tape(&UUID).unwrap().unwrap();
        assert_eq!(
            tape.state,
            if restricted == "fence" {
                "recovery_required"
            } else {
                "sealed"
            }
        );
        mount.release(mounted);
    }
}

/// The library CLI owns a plain drive: its removal guard must survive the
/// checkpointed call and release before the transport closes, on either exit.
#[test]
fn library_automatic_sealing_releases_owned_removal_guard() {
    for cut in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let state = state_with_audit(root.path(), false);
        let paths = state.paths().clone();
        let mut config = state.config().clone();
        drop(state);
        config.tape_pools[0].capacity_cap_bytes = Some(3 * 1024 * 1024 * 1024);
        config.tape_pools[0].watermark_low = 0.000001;
        config.tape_pools[0].watermark_high = 0.25;
        let state = StateHandle::open_with_config(paths, config).unwrap();
        let world = world();
        let snapshot = world.lock().unwrap().library_snapshot();
        let policy = StaticAllowlist::new(["UNUSED"]);
        let shared = Arc::clone(&world);
        let commands = Arc::new(Mutex::new(Vec::new()));
        let trace = Arc::clone(&commands);
        let mut library = snapshot
            .open_with(&policy, move |path| {
                let role = shared.lock().unwrap().role_for_path(path).unwrap();
                Ok(Box::new(Transport {
                    on_load_error: None,
                    inner: ModelTransport::new(Arc::clone(&shared), role),
                    fault: fault(),
                    audit_cut: None,
                    hide_serial: false,
                    boundary: None,
                    commands: Some(Arc::clone(&trace)),
                    cut_after_prevent: cut,
                }))
            })
            .unwrap();
        let drive =
            crate::load_tape_by_uuid(state.catalog(), &mut library, &policy, &UUID).unwrap();
        let mut owner = crate::engine::drive_adapter::MountedDrive::from_placed_library(
            state,
            library,
            drive,
            policy,
            UUID,
            "seal",
            &root.path().join("locks"),
        );
        if let Ok(actor) = &mut owner {
            let result = actor.write_checkpointed(request(root.path(), "seal"));
            if cut {
                assert!(result.is_err());
            } else {
                result.unwrap();
                actor.close_session().unwrap();
                assert_eq!(
                    actor
                        .catalog_index()
                        .get_tape(&UUID)
                        .unwrap()
                        .unwrap()
                        .state,
                    "sealed"
                );
            }
            let prevents: Vec<_> = commands
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c[0] == 0x1e)
                .map(|c| c[4])
                .collect();
            assert!(!prevents.is_empty());
            assert!(
                prevents.iter().all(|value| *value == 1),
                "no premature ALLOW"
            );
            let _ = actor.finish();
        } else {
            assert!(cut);
        }
        let commands = commands.lock().unwrap();
        let removal: Vec<_> = commands
            .iter()
            .filter(|c| c[0] == 0x1e)
            .map(|c| c[4])
            .collect();
        assert_eq!(removal.iter().filter(|v| **v == 0).count(), 1);
        assert_eq!(removal.last(), Some(&0));
        assert!(removal[..removal.len() - 1].iter().all(|v| *v == 1));
        assert_eq!(
            commands
                .iter()
                .rev()
                .find(|c| c[0] == 0x1e)
                .unwrap()
                .as_slice(),
            &[0x1e, 0, 0, 0, 0, 0]
        );
    }
}

#[test]
fn mounted_positioning_reuses_only_current_bootstrap_evidence_and_releases_once() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let mut backend = OperatorMount::with_transport_for_test(
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(Transport {
            on_load_error: None,
            inner: ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: BAY }),
            fault: fault(),
            audit_cut: None,
            hide_serial: false,
            boundary: None,
            commands: Some(Arc::clone(&commands)),
            cut_after_prevent: false,
        }),
        &mut state,
        &root.path().join("locks"),
    )
    .unwrap();
    let mut mounted = backend.mount(target()).unwrap();
    commands.lock().unwrap().clear();
    crate::position_to_object(&mut mounted, crate::BotRelativeTapeFile(1)).unwrap();
    assert!(!commands.lock().unwrap().iter().any(|c| c[0] == 1));
    // The mount no longer sits just after Bootstrap: recover BOT before SPACE.
    commands.lock().unwrap().clear();
    crate::position_to_object(&mut mounted, crate::BotRelativeTapeFile(1)).unwrap();
    assert_eq!(commands.lock().unwrap().first().unwrap()[0], 1);
    mounted.drive.locate(1).unwrap();
    assert!(mounted.drive.known_position().is_some());
    mounted.drive.allow_medium_removal().unwrap();
    assert!(
        mounted.drive.known_position().is_none(),
        "release invalidates cached proof"
    );
    commands.lock().unwrap().clear();
    crate::position_to_object(&mut mounted, crate::BotRelativeTapeFile(1)).unwrap();
    assert_eq!(commands.lock().unwrap().first().unwrap()[0], 1);
    mounted.drive.prevent_medium_removal().unwrap();
    commands.lock().unwrap().clear();
    backend.release(mounted);
    assert_eq!(*commands.lock().unwrap(), vec![vec![0x1e, 0, 0, 0, 0, 0]]);
}

/// Physical release leaves endpoint sessions for startup recovery and cannot clear fences.
#[test]
fn release_context_does_not_run_write_owner_recovery() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let session = seed_operation_session(
        &state,
        remanence_library::DriveKey::Standalone {
            drive_serial: SERIAL.into(),
        },
        UUID,
    );
    let world = world();
    OperatorMount::release_with_transport(
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(Transport {
            on_load_error: None,
            inner: ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: BAY }),
            fault: fault(),
            audit_cut: None,
            hide_serial: false,
            commands: None,
            cut_after_prevent: false,
            boundary: None,
        }),
        &mut state,
        &root.path().join("locks"),
    )
    .unwrap();
    assert!(state
        .catalog()
        .non_terminal_sessions()
        .unwrap()
        .iter()
        .any(|s| s.session_id == session));
    assert!(state
        .catalog()
        .list_active_tape_io_fences()
        .unwrap()
        .is_empty());
    {
        let mut reopened =
            backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
        let mounted = reopened.mount(target()).unwrap();
        // C8-G2 / DEC-2: endpoint recovery ends library sessions without a
        // restart fence; native writes await their tape's next open.
        assert!(reopened.mutate_catalog(&mounted, |_| Ok(())).is_ok());
    }
    assert!(state
        .catalog()
        .non_terminal_sessions()
        .unwrap()
        .iter()
        .all(|s| s.session_id != session));
    assert!(state
        .catalog()
        .list_active_tape_io_fences()
        .unwrap()
        .is_empty());
}

/// The release-only type is still a mutation boundary: ephemeral devices cannot
/// acquire it even with the read override used by diagnostic/read consumers.
#[test]
fn release_context_refuses_ephemeral_devices() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let commands = Arc::new(Mutex::new(Vec::new()));
    let policy = StaticAllowlist::new([DEVICE]).with_unserialized_device_allowed(Path::new(DEVICE));
    let result = OperatorMount::release_with_transport(
        Path::new(DEVICE),
        &policy,
        Box::new(Transport {
            on_load_error: None,
            inner: ModelTransport::new(world(), DeviceRole::Drive { bay: BAY }),
            fault: fault(),
            audit_cut: None,
            hide_serial: true,
            commands: Some(Arc::clone(&commands)),
            cut_after_prevent: false,
            boundary: None,
        }),
        &mut state,
        &root.path().join("locks"),
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("ephemeral endpoint is read-only"));
    assert!(commands.lock().unwrap().iter().all(|c| c[0] != 0x1e));
}

/// Copy closed state, including journals, as an operator backup would.
fn copy_closed_state(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_closed_state(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}
/// Restore an actual crash cut: the previous closed boundary plus a new unended owner.
fn open_crash_fixture(state: &StateHandle) {
    let authority = remanence_state::TapeAuthority::open(
        state.paths().journal_dir.join("tapes"),
        UUID,
        &state.paths().sqlite_path,
    )
    .unwrap();
    authority
        .acquire_exclusive()
        .unwrap()
        .open_session(
            [0xc7; 16],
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
}

fn dispatched_writes(world: &SharedVirtualWorld) -> usize {
    world
        .lock()
        .unwrap()
        .command_log
        .iter()
        .filter(|c| matches!(c.opcode, 0x0a | 0x10))
        .count()
}
fn rollback_parity(enabled: bool) -> crate::ParityConfig {
    if enabled {
        crate::ParityConfig::Scheme(remanence_parity::ParityScheme {
            id: remanence_parity::SchemeId::new_static("rollback"),
            data_blocks_per_stripe: 2,
            parity_blocks_per_stripe: 1,
            stripes_per_neighborhood: 1,
        })
    } else {
        crate::ParityConfig::None
    }
}
fn set_rollback_bootstrap(world: &SharedVirtualWorld, parity: crate::ParityConfig) {
    let bootstrap =
        crate::build_tape_bootstrap(UUID, BLOCK, parity, "2026-10-23T00:00:00Z", "test");
    let mut bytes = vec![0; BLOCK as usize];
    remanence_parity::bootstrap::write_bootstrap_block(&bootstrap, &mut bytes).unwrap();
    world.lock().unwrap().tapes.get_mut("HAND").unwrap().records[0] = Record::Block(bytes);
}

#[tokio::test]
async fn standalone_and_daemon_state_rollback_refuses_checkpoint_and_fresh_with_both_parity_modes()
{
    for parity_on in [false, true] {
        for fresh in [false, true] {
            for daemon in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let state_dir = root.path().join("state");
                let backup = root.path().join("backup");
                let parity = rollback_parity(parity_on);
                let world = world();
                set_rollback_bootstrap(&world, parity.clone());
                let mut state = state_with_parity(&state_dir, true, parity.clone());
                if !fresh {
                    append_for_rollback!(&mut state, &world, root.path(), "A").unwrap();
                }
                drop(state);
                copy_closed_state(&state_dir, &backup);
                let mut state = configured_state(&state_dir, true);
                let b = append_for_rollback!(&mut state, &world, root.path(), "B").unwrap();
                drop(state);
                let intact = world.lock().unwrap().tapes["HAND"].records.clone();
                std::fs::remove_dir_all(&state_dir).unwrap();
                copy_closed_state(&backup, &state_dir);
                let mut state = configured_state(&state_dir, true);
                let before = dispatched_writes(&world);
                let old = state
                    .write_handle()
                    .record_tape_io_fence(remanence_state::TapeIoFenceInput {
                        tape_uuid: UUID,
                        barcode: Some("HAND".into()),
                        reason: "old_uncertain_session".into(),
                        evidence_json: None,
                    })
                    .unwrap();
                state
                    .write_handle()
                    .release_tape_io_fence(&old.quarantine_id, "old recovery completed")
                    .unwrap();
                let error = if daemon {
                    crate::write_owner::tests::daemon_rollback_refusal(
                        &state,
                        world.clone(),
                        crate::SelectedTape {
                            standalone_endpoint: None,
                            pool_id: "default".into(),
                            tape_uuid: UUID,
                            block_size: BLOCK,
                            parity_config: parity,
                        },
                    )
                    .await
                } else {
                    append_for_rollback!(&mut state, &world, root.path(), "C")
                        .unwrap_err()
                        .to_string()
                };

                assert!(
                    error.contains("TailBeyondKnownState"),
                    "parity={parity_on} fresh={fresh}: {error}"
                );
                assert!(
                    error.contains(&uuid::Uuid::from_bytes(b.object.object_id).to_string()),
                    "{error}"
                );
                assert_eq!(dispatched_writes(&world), before);
                assert_eq!(world.lock().unwrap().tapes["HAND"].records, intact);
            }
        }
    }
}

#[test]
fn complete_uncheckpointed_tail_requires_confirmation_and_records_discarded_ids() {
    for finalize_after in [false, true] {
        for parity_on in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("state");
            let backup = root.path().join("backup");
            let parity = rollback_parity(parity_on);
            let world = world();
            set_rollback_bootstrap(&world, parity.clone());
            let mut state = state_with_parity(&dir, false, parity);
            append_for_rollback!(&mut state, &world, root.path(), "A").unwrap();
            drop(state);
            copy_closed_state(&dir, &backup);
            let mut state = configured_state(&dir, false);
            let b = append_for_rollback!(&mut state, &world, root.path(), "B").unwrap();
            drop(state);
            // Crash after the complete object and closing delimiter, before checkpoint.
            let b_id = uuid::Uuid::from_bytes(b.object.object_id).to_string();
            {
                let mut locked = world.lock().unwrap();
                let records = &mut locked.tapes.get_mut("HAND").unwrap().records;
                let file = b.object.copies[0].tape_file_number as usize;
                let start = records
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| matches!(r, Record::Filemark))
                    .nth(file - 1)
                    .unwrap()
                    .0
                    + 1;
                let end = records[start..]
                    .iter()
                    .position(|r| matches!(r, Record::Filemark))
                    .unwrap()
                    + start;
                records.truncate(end + 1);
            }
            std::fs::remove_dir_all(&dir).unwrap();
            copy_closed_state(&backup, &dir);
            let mut state = configured_state(&dir, false);
            open_crash_fixture(&state);
            let paths = state.paths().clone();
            let library_uuid = state.library_runtime().manifest().library_uuid();
            let before = dispatched_writes(&world);
            assert!(append_for_rollback!(&mut state, &world, root.path(), "C")
                .unwrap_err()
                .to_string()
                .contains(&b_id));
            assert_eq!(dispatched_writes(&world), before);
            let mut mount =
                backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
            let mounted = mount.mount(target()).unwrap();
            let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
            assert!(actor
                .supersede_tail_confirmed("HAND", |_, _| Err("no confirmation".into()))
                .is_err());
            assert_eq!(dispatched_writes(&world), before);
            let crate::SupersedeTailOutcome::Superseded(discarded) = actor
                .supersede_tail_confirmed("HAND", |expected, found| {
                    assert_eq!(expected, "SUPERSEDE HAND");
                    assert_eq!(found, std::slice::from_ref(&b_id));
                    Ok(())
                })
                .unwrap()
            else {
                panic!("expected superseded tail")
            };
            assert_eq!(discarded, std::slice::from_ref(&b_id));
            use remanence_state::authority::TapeAuthorityView as _;
            let authority = remanence_state::TapeAuthority::open(
                paths.journal_dir.join("tapes"),
                UUID,
                &paths.sqlite_path,
            )
            .unwrap();
            let snapshot = authority.freeze().unwrap();
            let ending = snapshot.tape_summary().last_session_end.clone().unwrap();
            assert_eq!(ending.session_id, [0xc7; 16]);
            assert_eq!(
                ending.reason,
                remanence_state::tape_log::SessionEndReason::CrashRecovered
            );
            let crash_ack = ending
                .crash_ack_audit_sequence
                .expect("crash ending must cite the SupersedeTail acknowledgement");
            let mut tail = Vec::new();
            snapshot
                .visit_session_tail(&mut |file| {
                    tail.push(file.clone());
                    Ok(())
                })
                .unwrap();
            assert!(tail.iter().any(|file| file.identity
                == remanence_state::tape_log::TailIdentity::Object(b_id.clone())));
            drop(snapshot);
            drop(authority);
            if finalize_after {
                actor
                    .finalize_standalone(StandaloneFinalizeRequest {
                        tape_uuid: UUID,
                        acknowledge_tape: UUID,
                        expected_pool_id: Some("default".into()),
                        reason: "close recovered tape".into(),
                        idempotency_key: uuid::Uuid::new_v4(),
                    })
                    .unwrap();
            }
            let _ = actor.finish();
            let mut state = reopen_state();
            if !finalize_after {
                append_for_rollback!(&mut state, &world, root.path(), "C").unwrap();
            }
            drop(state);
            // Use the same validated replay as read_library_records; its Record callback
            // cannot borrow SupersedeTail, so inspect the public fold by source sequence.
            use remanence_state::library_log::{native_view::NativeTapeView, store, Tag};
            let view = NativeTapeView::probe(&paths.journal_dir.join("tapes"), &paths.sqlite_path)
                .unwrap();
            let mut sequences = Vec::new();
            let replay =
                store::replay_observed(&paths.audit_dir, library_uuid, &view, &mut |applied| {
                    if applied.record().tag() == Tag::SupersedeTail {
                        sequences.push(applied.sequence());
                    }
                    Ok(())
                })
                .unwrap();
            assert!(
                replay.refusal.is_none(),
                "typed library replay refused: {:?}",
                replay.refusal
            );
            assert!(replay.fold.pending.is_empty());
            let acknowledgments: Vec<_> = sequences
                .into_iter()
                .filter_map(|sequence| {
                    replay
                        .fold
                        .supersede(sequence)
                        .filter(|value| value.at.tape.uuid == UUID)
                        .map(|value| (sequence, value.clone()))
                })
                .collect();
            let (sequence, _) = acknowledgments
                .iter()
                .find(|(_, value)| value.session_id == Some([0xc7; 16]))
                .expect("library log must acknowledge this tape's crashed-session discard");
            assert_eq!(crash_ack, *sequence);
        }
    }
}

#[test]
fn stale_import_publishes_nothing_and_terminal_finalize_preserves_foreign_objects() {
    for parity_on in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let backup = root.path().join("backup");
        let parity = rollback_parity(parity_on);
        let world = world();
        set_rollback_bootstrap(&world, parity.clone());
        let mut state = state_with_parity(&dir, true, parity.clone());
        append_for_rollback!(&mut state, &world, root.path(), "A").unwrap();
        drop(state);
        copy_closed_state(&dir, &backup);
        let mut state = configured_state(&dir, true);
        let b = append_for_rollback!(&mut state, &world, root.path(), "B").unwrap();
        let id = uuid::Uuid::from_bytes(b.object.object_id).to_string();
        drop(state);
        let intact = world.lock().unwrap().tapes["HAND"].records.clone();
        let before = dispatched_writes(&world);
        let mut new_host = adopted_state(&root.path().join("new-host"), parity);
        let destination = new_host.paths().journal_dir.clone();
        let mut mount =
            backend(&mut new_host, &world, &root.path().join("locks"), fault()).unwrap();
        let mut mounted = mount.mount(target()).unwrap();
        let error = mount
            .import_journals(&mut mounted, &backup.join("journals"))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("JournalImportDeferred"), "{error}");
        mount.release(mounted);
        assert!(!remanence_state::TapeAuthority::exists(destination.join("tapes"), UUID).unwrap());
        drop(new_host);
        std::fs::remove_dir_all(&dir).unwrap();
        copy_closed_state(&backup, &dir);
        let mut state = configured_state(&dir, true);
        let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
        let mounted = mount.mount(target()).unwrap();
        let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
        let error = actor
            .finalize_standalone(StandaloneFinalizeRequest {
                tape_uuid: UUID,
                acknowledge_tape: UUID,
                expected_pool_id: Some("default".into()),
                reason: "close tape".into(),
                idempotency_key: uuid::Uuid::new_v4(),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains(&id), "{error}");
        let refusal = actor
            .supersede_tail_confirmed("HAND", |_, _| Ok(()))
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("restore a newer copy of the state directory"),
            "{refusal}"
        );
        assert!(
            refusal.contains("cannot clear a stale terminal intent"),
            "{refusal}"
        );
        assert_eq!(dispatched_writes(&world), before);
        assert_eq!(world.lock().unwrap().tapes["HAND"].records, intact);
        let _ = actor.finish();
        drop(reopen_state());
    }
}

#[test]
fn torn_object_after_rollback_is_superseded_with_both_parity_modes() {
    for parity_on in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let backup = root.path().join("backup");
        let parity = rollback_parity(parity_on);
        let world = world();
        set_rollback_bootstrap(&world, parity.clone());
        let mut state = state_with_parity(&dir, true, parity);
        append_for_rollback!(&mut state, &world, root.path(), "A").unwrap();
        drop(state);
        copy_closed_state(&dir, &backup);
        let mut state = configured_state(&dir, true);
        let b = append_for_rollback!(&mut state, &world, root.path(), "B").unwrap();
        drop(state);
        {
            let mut locked = world.lock().unwrap();
            let records = &mut locked.tapes.get_mut("HAND").unwrap().records;
            let start = records
                .iter()
                .enumerate()
                .filter(|(_, r)| matches!(r, Record::Filemark))
                .nth(b.object.copies[0].tape_file_number as usize - 1)
                .unwrap()
                .0
                + 1;
            records.truncate(start + 1);
        }
        std::fs::remove_dir_all(&dir).unwrap();
        copy_closed_state(&backup, &dir);
        let mut state = configured_state(&dir, true);
        open_crash_fixture(&state);
        append_for_rollback!(&mut state, &world, root.path(), "C").unwrap();
    }
}

#[test]
fn encrypted_complete_tail_is_preserved_without_a_private_key_and_past_empty_filemarks() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("state");
    let backup = root.path().join("backup");
    let world = world();
    let mut state = state(&dir);
    append_for_rollback!(&mut state, &world, root.path(), "A").unwrap();
    let boundary = world.lock().unwrap().tapes["HAND"].records.len();
    drop(state);
    copy_closed_state(&dir, &backup);
    let mut state = configured_state(&dir, true);
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    let mut input = request(root.path(), "encrypted-B");
    input.representation = crate::PoolWriteRepresentation::Encrypted {
        recipients: vec![
            remanence_aead::RecipientPrivateKey::new([9; 16], "primary", [7; 32])
                .unwrap()
                .public_key(0)
                .unwrap(),
            remanence_aead::RecipientPrivateKey::new([10; 16], "backup", [8; 32])
                .unwrap()
                .public_key(1)
                .unwrap(),
        ],
    };
    actor.write_checkpointed(input).unwrap();
    let _ = actor.finish();
    let state = reopen_state();
    drop(state);
    // A delimiter cannot hide later complete evidence from the suffix scan.
    world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .records
        .insert(boundary, Record::Filemark);
    let intact = world.lock().unwrap().tapes["HAND"].records.clone();
    std::fs::remove_dir_all(&dir).unwrap();
    copy_closed_state(&backup, &dir);
    let mut state = configured_state(&dir, true);
    open_crash_fixture(&state);
    let before = dispatched_writes(&world);
    let error = append_for_rollback!(&mut state, &world, root.path(), "C")
        .unwrap_err()
        .to_string();
    assert!(error.contains("without a session-tail identity"), "{error}");
    assert_eq!(dispatched_writes(&world), before);
    assert_eq!(world.lock().unwrap().tapes["HAND"].records, intact);
}

#[tokio::test]
async fn daemon_abort_crash_supersede_and_healthy_append_both_parity_modes() {
    for parity_on in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let parity = rollback_parity(parity_on);
        let world = world();
        set_rollback_bootstrap(&world, parity.clone());
        let state = state_with_parity(&root.path().join("state"), true, parity.clone());
        crate::write_owner::tests::daemon_append_recovery_roundtrip(
            &state,
            world,
            crate::SelectedTape {
                standalone_endpoint: None,
                pool_id: "default".into(),
                tape_uuid: UUID,
                block_size: BLOCK,
                parity_config: parity,
            },
            root.path(),
        )
        .await;
    }
}

#[test]
fn bootstrap_without_filemark_can_be_explicitly_superseded() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .records
        .truncate(1);
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    let crate::SupersedeTailOutcome::Superseded(discarded) = actor
        .supersede_tail_confirmed("HAND", |expected, found| {
            assert_eq!(expected, "SUPERSEDE HAND");
            assert!(found.is_empty());
            Ok(())
        })
        .unwrap()
    else {
        panic!("expected superseded tail")
    };
    assert!(discarded.is_empty());
    actor
        .write_checkpointed(request(root.path(), "after-bootstrap-recovery"))
        .unwrap();
    let _ = actor.finish();
    drop(reopen_state());
}

/// Check durable absence over every received tag, including unapplied library records.
/// Call only after releasing the test's state, configuration and mount owners.
fn assert_no_received_fence_or_recovery(
    paths: &remanence_state::StatePaths,
    library_uuid: [u8; 16],
) {
    use remanence_state::library_log::{native_view::NativeTapeView, store, Tag};
    let view = NativeTapeView::probe(&paths.journal_dir.join("tapes"), &paths.sqlite_path).unwrap();
    let mut tags = Vec::new();
    let replay = store::replay_observed_with_received(
        &paths.audit_dir,
        library_uuid,
        &view,
        &mut |_| Ok(()),
        &mut |record, _receipt| {
            tags.push(record.tag());
            Ok(())
        },
    )
    .unwrap();
    assert!(
        replay.refusal.is_none(),
        "typed library replay refused: {:?}",
        replay.refusal
    );
    assert!(replay.fold.pending.is_empty());
    assert!(
        tags.iter()
            .all(|tag| !matches!(tag, Tag::FenceRaised | Tag::RecoveryRecorded)),
        "unexpected durable fence or recovery: {tags:?}"
    );
}

#[test]
fn zero_dispatch_probe_failure_is_unavailable_and_not_durable() {
    let root = tempfile::tempdir().unwrap();
    let state = state(root.path());
    let runtime = state.library_runtime();
    let checkpoint_journal_dir = runtime.manifest().tape_root().to_path_buf();
    let cfg = crate::write_owner::TerminalWriteConfig {
        authority: crate::write_owner::TerminalAuthority::Typed(runtime),
        io_memory: crate::io_memory::IoMemoryReservation::new(1024 * 1024 * 1024).unwrap(),
        mounted_endpoint: None,
        checkpoint_journal_dir,
    };
    let error = crate::append_admission::AdmissionError::new(
        crate::append_admission::AdmissionErrorKind::Io(remanence_library::TapeIoError::new(
            remanence_library::TapeIoErrorKind::OperationFailed("transient read failure".into()),
        )),
    );
    let outcome = crate::append_admission::admission_error_outcome(&error);
    let status = crate::append_admission::daemon_admission_error(
        remanence_state::AuditActor::System,
        &mut state.write_handle(),
        &cfg,
        UUID,
        error,
        &outcome,
    );
    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert_eq!(
        state.catalog().get_tape(&UUID).unwrap().unwrap().state,
        "ready"
    );
    assert!(state
        .catalog()
        .list_active_tape_io_fences()
        .unwrap()
        .is_empty());
    let paths = state.paths().clone();
    let library_uuid = state.library_runtime().manifest().library_uuid();
    drop(cfg);
    drop(state);
    assert_no_received_fence_or_recovery(&paths, library_uuid);
}

/// Structural refusals quarantine only the tape, and retain the authenticated actor.
#[test]
fn structural_admission_refusals_project_recovery_with_authenticated_actor() {
    for error in [
        crate::append_admission::AdmissionError::new(
            crate::append_admission::AdmissionErrorKind::MissingBootstrapFilemark,
        ),
        crate::append_admission::AdmissionError::new(
            crate::append_admission::AdmissionErrorKind::Unproved(
                "control suffix position mismatch".into(),
            ),
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path());
        let cfg = crate::write_owner::TerminalWriteConfig {
            authority: crate::write_owner::TerminalAuthority::Typed(state.library_runtime()),
            io_memory: crate::io_memory::IoMemoryReservation::new(1024 * 1024 * 1024).unwrap(),
            mounted_endpoint: None,
            checkpoint_journal_dir: state.paths().journal_dir.join("tapes"),
        };
        let actor = remanence_state::AuditActor::User("authenticated-test".into());
        let status = {
            let outcome = crate::append_admission::admission_error_outcome(&error);
            crate::append_admission::daemon_admission_error(
                actor.clone(),
                &mut state.write_handle(),
                &cfg,
                UUID,
                error,
                &outcome,
            )
        };
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        let fences = state.catalog().list_active_tape_io_fences().unwrap();
        assert_eq!(
            fences.len(),
            1,
            "structural refusal persists typed exclusion"
        );
        assert_eq!(fences[0].tape_uuid, UUID.to_vec());
        let paths = state.paths().clone();
        let config = state.config().clone();
        let runtime = state.library_runtime();
        let library_uuid = runtime.manifest().library_uuid();
        drop(runtime);
        drop(cfg);
        drop(state);
        let view = remanence_state::library_log::native_view::NativeTapeView::probe(
            &paths.journal_dir.join("tapes"),
            &paths.sqlite_path,
        )
        .unwrap();
        let mut raised = 0;
        remanence_state::library_log::store::replay_observed(
            &paths.audit_dir,
            library_uuid,
            &view,
            &mut |record| {
                if record.record().tag() == remanence_state::library_log::Tag::FenceRaised {
                    raised += 1;
                    assert_eq!(record.record().envelope.actor, actor);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(raised, 1);
        let reopened = remanence_state::StateHandle::open_with_config(paths, config).unwrap();
        assert_eq!(
            reopened
                .catalog()
                .list_active_tape_io_fences()
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn tape_log_lease_contention_is_unavailable_and_other_lock_faults_are_not() {
    use remanence_state::tape_log::store::StoreError;
    let busy =
        remanence_state::StateError::from(StoreError::Locked(nix::errno::Errno::EWOULDBLOCK));
    assert_eq!(
        crate::status_from_state_error(busy).code(),
        tonic::Code::Unavailable
    );
    let fault = remanence_state::StateError::from(StoreError::Header);
    assert_eq!(
        crate::status_from_state_error(fault).code(),
        tonic::Code::FailedPrecondition
    );
}

/// A child forked by another thread shares the lock's open file description
/// until it execs, so release must unlock explicitly rather than rely on close.
#[test]
fn device_lock_release_frees_the_drive_while_a_duplicate_descriptor_lives() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().to_owned();
    let mut io = move |_: &str, logical: &Path| -> std::io::Result<PathBuf> {
        Ok(base.join(logical.strip_prefix("/run/lock/rem").unwrap()))
    };
    let held = lock_device(&mut io, "DUP-DRIVE").unwrap();
    // try_clone duplicates the descriptor onto the same open file description,
    // exactly what fork(2) hands a child that has not exec'd yet.
    let inherited = held.0.try_clone().unwrap();
    let error = lock_device(&mut io, "DUP-DRIVE")
        .err()
        .expect("held lock refuses a second owner")
        .to_string();
    assert!(error.contains("os error 11"), "{error}");
    drop(held);
    let reacquired = lock_device(&mut io, "DUP-DRIVE")
        .expect("released lock is free although a duplicate descriptor is still open");
    drop(reacquired);
    drop(inherited);
}

/// Omitted staging mode reaches the real ingress and writer on both tape layouts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_overlap_batches_small_objects_and_retains_mixed_receipts() {
    for parity_on in [false, true] {
        for serial in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let parity = rollback_parity(parity_on);
            let world = world();
            set_rollback_bootstrap(&world, parity.clone());
            let state = state_with_parity(root.path(), true, parity.clone());
            crate::write_owner::tests::check_overlap_batch_receipts(
                &state,
                world,
                crate::SelectedTape {
                    standalone_endpoint: None,
                    pool_id: "default".into(),
                    tape_uuid: UUID,
                    block_size: BLOCK,
                    parity_config: parity,
                },
                serial,
                None,
            )
            .await;
        }
    }
}

/// Real spool and streamed appends feed the mounted drive's counter on both layouts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parity_session_live_write_counter_tracks_ingress_payload() {
    for parity_on in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let parity = rollback_parity(parity_on);
        let world = world();
        set_rollback_bootstrap(&world, parity.clone());
        let state = state_with_parity(root.path(), true, parity.clone());
        let counter = crate::write_owner::tests::check_overlap_batch_receipts(
            &state,
            world,
            crate::SelectedTape {
                standalone_endpoint: None,
                pool_id: "default".into(),
                tape_uuid: UUID,
                block_size: BLOCK,
                parity_config: parity,
            },
            false,
            Some(vec![0x91; 16]),
        )
        .await
        .expect("session recorded under a drive id");
        // The shared ingress fixture appends five small files and three ring-sized files.
        let payload_bytes = 5 * 31 + 3 * 1024 * 1024;
        let written = counter.write_bytes();
        println!("parity_on={parity_on}: counter={written}, payload={payload_bytes}");
        assert!(
            written >= payload_bytes,
            "parity_on={parity_on}: counter={written} must cover payload={payload_bytes}"
        );
    }
}

/// Durable receipts remain deliverable when the next append context cannot renew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_barrier_context_failures_preserve_receipts() {
    for trigger in ["threshold", "explicit"] {
        let root = tempfile::tempdir().unwrap();
        let parity = rollback_parity(false);
        let world = world();
        set_rollback_bootstrap(&world, parity.clone());
        let mut state = state_with_parity(root.path(), true, parity.clone());
        crate::write_owner::tests::check_context_failure_receipts(
            &state,
            world,
            crate::SelectedTape {
                standalone_endpoint: None,
                pool_id: "default".into(),
                tape_uuid: UUID,
                block_size: BLOCK,
                parity_config: parity,
            },
            trigger,
        )
        .await;
        crate::write_owner::tests::assert_rebuild_safety_equivalent(&mut state);
    }
}

/// An uncertain bootstrap rewrite leaves replayable supersede failure evidence.
#[test]
fn supersede_tail_failure_fence_survives_empty_catalog_rebuild() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .records
        .truncate(1);
    let cut = fault();
    let mut mount = backend(
        &mut state,
        &world,
        &root.path().join("locks"),
        Arc::clone(&cut),
    )
    .unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    *cut.lock().unwrap() = Some(0x0a);
    assert!(actor
        .supersede_tail_confirmed("HAND", |_, _| Ok(()))
        .is_err());
    assert!(cut.lock().unwrap().is_none(), "the write fault must fire");
    let _ = actor.finish();
    let state = reopen_state();
    let paths = state.paths().clone();
    let config = state.config().clone();
    let library_uuid = state.library_runtime().manifest().library_uuid();
    let fences = state.catalog().list_active_tape_io_fences().unwrap();
    assert_eq!(fences.len(), 1);
    assert_eq!(fences[0].reason, "supersede_tail_failed");
    drop(state);
    drop(actor);
    crate::tests::assert_fences_survive_empty_rebuild(&paths, config, library_uuid, &fences);
}

/// Inspect the typed hold through L1-1's authoritative list, including initialization's planned tape.
fn assert_init_hold(
    runtime: &remanence_state::library_runtime::LibraryRuntime,
    error: &str,
) -> u64 {
    assert!(!runtime.motion_fenced());
    let holds = runtime.standalone_drive_holds().unwrap();
    assert_eq!(holds.len(), 1);
    let hold = &holds[0];
    assert_eq!(hold.drive_serial, SERIAL);
    assert_eq!(
        hold.cause,
        remanence_state::library_log::FenceCause::TransferError
    );
    let evidence = hold
        .detail
        .iter()
        .find(|(key, _)| key == "evidence_json")
        .unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence.1).unwrap();
    assert_eq!(
        evidence["tape_uuid"],
        uuid::Uuid::from_bytes(UUID).to_string()
    );
    assert_eq!(evidence["error"], error);
    hold.fence
}

/// A failed initialization holds its drive without latching; the next invocation refuses before RESERVE.
#[test]
fn b3b_standalone_init_failure_one_fence_by_cause() {
    use crate::tests::refusal_tests::{read_log, refusals, RecordedRefusal};
    use remanence_library::outcome::census;
    let root = tempfile::tempdir().unwrap();
    let mut state = state_with_audit(root.path(), false);
    let paths = state.paths().clone();
    let runtime = state.library_runtime();
    let library_uuid = runtime.manifest().library_uuid();
    let world = world();
    let injected = fault();
    let mut mount = backend(
        &mut state,
        &world,
        &root.path().join("locks"),
        injected.clone(),
    )
    .unwrap();
    let finished = std::cell::Cell::new((0, 0));
    let result: Result<(), _> = mount.initialize(
        false,
        |_, _| Ok((UUID, ())),
        |drive, _, ()| {
            *injected.lock().unwrap() = Some(10);
            let before = census::count();
            let error = drive.write_block_unpositioned(&[0; 512]).unwrap_err();
            assert_eq!(census::count() - before, 1);
            finished.set((census::total(), census::normalizations()));
            Err(error.to_string())
        },
    );
    let error = result.unwrap_err().to_string();
    assert!(
        !error.contains("cannot durably record standalone write uncertainty"),
        "{error}"
    );
    assert_eq!(
        census::total(),
        finished.get().0 + 1,
        "only ALLOW removal follows the failure"
    );
    assert_eq!(census::normalizations(), finished.get().1);
    assert!(mount.unusable);
    let hold = assert_init_hold(&runtime, &error);
    let fences = mount.state.catalog().list_active_tape_io_fences().unwrap();
    assert!(fences.is_empty(), "{fences:?}");
    let commands = world.lock().unwrap().command_log.len();
    let again: Result<(), _> = mount.initialize(
        false,
        |_, _| panic!("spent invocation cannot prepare"),
        |_, _, (): ()| panic!("spent invocation cannot write"),
    );
    assert!(again.is_err());
    assert_eq!(world.lock().unwrap().command_log.len(), commands);
    drop((mount, runtime));
    drop(state);

    assert!(refusals(&read_log(&paths, library_uuid)).is_empty());

    let mut state = configured_state(root.path(), false);
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    world.lock().unwrap().command_log.clear();
    let prepared = std::cell::Cell::new(false);
    let retry: Result<(), _> = mount.initialize(
        true,
        |_, _| {
            prepared.set(true);
            Err::<(TapeUuid, ()), _>("prepare ran".into())
        },
        |_, _, ()| panic!("held drive must not write"),
    );
    let error = retry.unwrap_err().to_string();
    assert!(
        error.starts_with(&format!("DriveFenced: drive P4-MODEL library:{hold}")),
        "{error}"
    );
    assert!(!prepared.get());
    assert!(world
        .lock()
        .unwrap()
        .command_log
        .iter()
        .all(|c| c.opcode != 0x16));
    drop(mount);
    drop(state);
    assert_eq!(
        refusals(&read_log(&paths, library_uuid)),
        [RecordedRefusal::expect(
            12,
            "DriveFenced",
            "tape",
            None,
            remanence_state::AuditActor::local_user(),
        )]
    );
}

/// Code 5, through `OperatorMount::initialize`, the standalone write path. A failed WRITE whose
/// uncertainty the library log cannot record latches the motion fence and refuses with its text,
/// and the raise is counted once in the library log, naming the tape. (C8-G2 / DEC-2:
/// `recover_sessions_after_restart` at a standalone mount does not reach `raise_standalone_fence`;
/// it recovers only library-log sessions, which have no write kind.)
#[test]
fn an_unrecordable_standalone_write_fence_is_counted_once_with_its_tape() {
    use crate::tests::refusal_tests::{read_log, refusals, RecordedRefusal};
    let root = tempfile::tempdir().unwrap();
    let mut state = state_with_audit(root.path(), false);
    let paths = state.paths().clone();
    let runtime = state.library_runtime();
    let library_uuid = runtime.manifest().library_uuid();
    let world = world();
    let injected = fault();
    let mut mount = backend(
        &mut state,
        &world,
        &root.path().join("locks"),
        injected.clone(),
    )
    .unwrap();
    assert!(!runtime.motion_fenced());
    runtime.fail_next_standalone_hold_for_test();
    let result: Result<(), _> = mount.initialize(
        false,
        |_, _| Ok((UUID, ())),
        |drive, _, ()| {
            *injected.lock().unwrap() = Some(10);
            let error = drive.write_block_unpositioned(&[0; 512]).unwrap_err();
            Err(error.to_string())
        },
    );
    // The closure's refusal ("cannot durably record standalone write uncertainty ...") is what
    // `initialize` returns: it flushes the audit first, then returns the closure's refusal.
    let error = result
        .expect_err("the fence cannot be recorded")
        .to_string();
    assert!(
        error.starts_with("cannot durably record standalone write uncertainty for "),
        "{error}"
    );
    assert!(
        error.ends_with("; motion is fenced and recovery is required"),
        "{error}"
    );
    assert!(
        error.contains("; the drive hold was not recorded: "),
        "{error}"
    );
    assert!(mount.unusable);
    assert!(runtime.motion_fenced());
    assert!(runtime.standalone_drive_holds().unwrap().is_empty());
    drop((mount, runtime));
    drop(state);

    let log = read_log(&paths, library_uuid);
    assert_eq!(
        refusals(&log),
        [RecordedRefusal::expect(
            5,
            "StandaloneFenceUnrecorded",
            "tape",
            Some(UUID),
            remanence_state::AuditActor::local_user(),
        )]
    );
}

/// Mounted origin conversion discards the bootstrap shortcut after a failed pipeline.
#[test]
fn b3b_mounted_object_origin_after_pipeline_failure() {
    b3b_pipeline_position_consumer("origin");
}

/// Catalogless candidate listing positions from BOT after a failed pipeline, then reads the correct object.
#[test]
fn b3b_catalogless_listing_after_pipeline_failure() {
    b3b_pipeline_position_consumer("listing");
}

/// A candidate cache miss LOCATEs after a failed pipeline before reading the saved block.
#[test]
fn b3b_tape_candidate_after_pipeline_failure() {
    b3b_pipeline_position_consumer("candidate");
}

/// Build real object bytes, inject a partial pipeline at the consumer's cached cursor, and inspect subsequent CDBs.
fn b3b_pipeline_position_consumer(consumer: &str) {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    let lock = root.path().join("locks");
    let mut mount = backend(&mut state, &world, &lock, fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    actor
        .write_checkpointed(request(root.path(), "position-object"))
        .unwrap();
    actor.finish().unwrap();
    let mut state = reopen_state();
    let armed = fault();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let mut mount = OperatorMount::with_transport_for_test(
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(Transport {
            on_load_error: None,
            inner: ModelTransport::new(world.clone(), DeviceRole::Drive { bay: BAY }),
            fault: armed.clone(),
            audit_cut: None,
            hide_serial: false,
            boundary: None,
            commands: Some(commands.clone()),
            cut_after_prevent: false,
        }),
        &mut state,
        &lock,
    )
    .unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    let fail = |drive: &mut DriveHandle| {
        *armed.lock().unwrap() = Some(0xff);
        let error = drive
            .write_block_batch_pipelined(
                &vec![0; (4 * BLOCK) as usize],
                BLOCK,
                &remanence_scsi::read_write::build_write_fixed_cdb(4),
            )
            .unwrap_err();
        assert!(matches!(
            error.kind,
            remanence_library::TapeIoErrorKind::PartialBatchUncommittable { .. }
        ));
        assert!(armed.lock().unwrap().is_none());
        assert!(drive.known_position().is_none());
        commands.lock().unwrap().clear();
    };
    match consumer {
        "origin" => {
            assert_eq!(mounted.drive.known_position().unwrap().lba, 1);
            fail(&mut mounted.drive);
            let position =
                crate::position_to_object(&mut mounted, crate::BotRelativeTapeFile(1)).unwrap();
            assert_eq!(position.lba, 2);
            let commands = commands.lock().unwrap().clone();
            assert_eq!(commands.first().unwrap()[0], 1, "must rewind before SPACE");
            assert!(commands.iter().any(|c| c[0] == 0x11));
        }
        "listing" => {
            fail(&mut mounted.drive);
            let report = crate::restore_catalogless_selected(
                &mut mounted.drive,
                None,
                None,
                true,
                true,
                &[],
            )
            .unwrap();
            let candidates = report["candidates"].as_array().unwrap();
            assert_eq!(candidates.len(), 1, "{report}");
            assert!(candidates[0]["manifest"]["rows"].is_array(), "{report}");
            assert!(report.to_string().contains("position-object"), "{report}");
            let commands = commands.lock().unwrap().clone();
            let rewind = commands.iter().position(|c| c[0] == 1).unwrap();
            let read = commands.iter().position(|c| c[0] == 8).unwrap();
            let positioning = commands
                .iter()
                .position(|c| matches!(c[0], 1 | 0x2b | 0x92))
                .unwrap();
            assert!(
                positioning < read,
                "bootstrap discovery establishes a fresh position before reading"
            );
            let space = commands.iter().rposition(|c| c[0] == 0x11).unwrap();
            let candidate_read = commands.iter().rposition(|c| c[0] == 8).unwrap();
            assert!(
                rewind < space && space < candidate_read,
                "candidate listing proves its own origin"
            );
            assert!(
                commands.iter().any(|c| c[0] == 0x11),
                "candidate positioning uses SPACE"
            );
        }
        "candidate" => {
            let expected = match &world.lock().unwrap().tapes["HAND"].records[2] {
                Record::Block(block) => block[..16].to_vec(),
                other => panic!("{other:?}"),
            };
            crate::catalogless_restore::b3b_check_candidate_after_failure(
                &mut mounted.drive,
                BLOCK,
                fail,
                &expected,
            );
            let commands = commands.lock().unwrap().clone();
            assert!(matches!(commands.first().unwrap()[0], 0x2b | 0x92));
            let locate = commands
                .iter()
                .position(|c| matches!(c[0], 0x2b | 0x92))
                .unwrap();
            let read = commands.iter().position(|c| c[0] == 8).unwrap();
            assert!(locate < read);
        }
        _ => unreachable!(),
    }
    mount.release(mounted);
}

/// A post-write adapter failure holds the drive while preserving the original failure and no tape fence.
fn fix2_init_adapter(scenario: &str) {
    use crate::tests::refusal_tests::{read_log, refusals};
    let root = tempfile::tempdir().unwrap();
    let mut state = state_with_audit(root.path(), false);
    let paths = state.paths().clone();
    let runtime = state.library_runtime();
    let library_uuid = runtime.manifest().library_uuid();
    let world = world();
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let result: Result<(), _> = mount.initialize(
        false,
        |_, _| Ok((UUID, ())),
        |drive, _, ()| {
            let before = drive.media_write_dispatch_count();
            let error = crate::pool_write::post_write_adapter_error(drive, scenario);
            assert!(drive.media_write_dispatch_count() > before);
            assert!(error.outcome().write_context);
            assert_eq!(
                error.outcome().evidence.dispatch,
                remanence_library::outcome::Dispatch::NotIssued
            );
            Err(error.to_string())
        },
    );
    let error = result.unwrap_err().to_string();
    assert!(
        !error.contains("cannot durably record standalone write uncertainty"),
        "{error}"
    );
    assert!(mount.unusable, "{scenario}");
    assert_init_hold(&runtime, &error);
    let fences = mount.state.catalog().list_active_tape_io_fences().unwrap();
    assert!(fences.is_empty(), "{scenario}: {fences:?}");
    drop((mount, runtime));
    drop(state);

    let log = read_log(&paths, library_uuid);
    assert!(refusals(&log).is_empty(), "{scenario}");
}

/// An overlap completion failure holds the standalone drive.
#[test]
fn b3b_fix2_init_overlap_post_write() {
    fix2_init_adapter("overlap");
}

/// A post-write parity block-size refusal holds the standalone drive.
#[test]
fn b3b_fix2_init_parity_size_post_write() {
    fix2_init_adapter("parity-size");
}

/// A post-write poisoned parity sink refusal holds the standalone drive.
#[test]
fn b3b_fix2_init_parity_poisoned_post_write() {
    fix2_init_adapter("parity-poisoned");
}

/// R6 still removes the initialization blanket fence for a dispatched zero-byte definite rejection.
#[test]
fn b3b_fix2_init_r6_definite_rejection() {
    use remanence_library::outcome::{Dispatch, Effect};
    let root = tempfile::tempdir().unwrap();
    let mut state = state_with_audit(root.path(), false);
    let world = world();
    let injected = fault();
    let mut mount = backend(
        &mut state,
        &world,
        &root.path().join("locks"),
        injected.clone(),
    )
    .unwrap();
    let result: Result<(), _> = mount.initialize(
        false,
        |_, _| Ok((UUID, ())),
        |drive, _, ()| {
            drive
                .write_block_unpositioned(&vec![0; BLOCK as usize])
                .unwrap();
            *injected.lock().unwrap() = Some(0xfe);
            let error = drive
                .write_block_unpositioned(&vec![0; BLOCK as usize])
                .unwrap_err();
            assert_eq!(error.outcome().evidence.dispatch, Dispatch::Issued);
            assert!(error.outcome().write_context);
            assert_eq!(error.outcome().effect, Effect::NoFence);
            Err(error.to_string())
        },
    );
    assert!(result.is_err());
    assert!(injected.lock().unwrap().is_none());
    assert!(mount
        .state
        .catalog()
        .list_active_tape_io_fences()
        .unwrap()
        .is_empty());
    let paths = mount.state.paths().clone();
    let library_uuid = mount.state.library_runtime().manifest().library_uuid();
    drop(mount);
    drop(state);
    assert_no_received_fence_or_recovery(&paths, library_uuid);
}

/// The real operator constructor installs the shared typed runtime on its actual
/// VPD endpoint. LOAD and UNLOAD confirm through TUR plus READ POSITION and replay.
#[test]
fn operator_motion_publishes_typed_intent_observation_and_done() {
    use remanence_state::library_log as lib;
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let paths = state.paths().clone();
    let library_uuid = state.library_runtime().manifest().library_uuid();
    let world = world();
    world.lock().unwrap().leave_cartridge_unthreaded(BAY);
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    mount.context.drive.as_mut().unwrap().load().unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    mounted.drive.allow_medium_removal().unwrap();
    mounted.drive.unload().unwrap();
    mount.release(mounted);
    drop(state);
    let view = lib::native_view::NativeTapeView::probe(
        &paths.journal_dir.join("tapes"),
        &paths.sqlite_path,
    )
    .unwrap();
    let mut intents = Vec::new();
    let mut observations = Vec::new();
    let mut outcomes = Vec::new();
    lib::store::replay_observed(&paths.audit_dir, library_uuid, &view, &mut |applied| {
        if let Some(intent) = applied.record().motion_intent() {
            intents.push((applied.sequence(), intent.clone()));
        }
        if let Some(inventory) = applied.record().inventory_observation() {
            observations.push((applied.sequence(), inventory.clone()));
        }
        if let Some(outcome) = applied.record().motion_outcome() {
            outcomes.push((applied.sequence(), outcome.clone()));
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(intents.len(), 2);
    assert_eq!(observations.len(), 2);
    assert_eq!(outcomes.len(), 2);
    for (
        (intent_sequence, intent),
        ((observation_sequence, inventory), (outcome_sequence, outcome)),
    ) in intents.iter().zip(observations.iter().zip(&outcomes))
    {
        let endpoint = match &intent.motion {
            lib::Motion::Load(load) => &load.endpoint,
            lib::Motion::Unload(unload) => &unload.endpoint,
            _ => panic!("standalone CDB"),
        };
        assert_eq!(
            endpoint,
            &lib::DriveKey::Standalone(lib::Standalone {
                drive_serial: SERIAL.into()
            })
        );
        assert!(inventory.resolves.0.is_empty());
        assert!(matches!(
            inventory.subject,
            lib::InventorySubject::Standalone(_)
        ));
        assert!(
            *intent_sequence < *observation_sequence && *observation_sequence < *outcome_sequence
        );
        assert_eq!(outcome.result, lib::MotionResult::Done);
        assert_eq!(outcome.intent.sequence, *intent_sequence);
        assert_eq!(
            outcome.confirmation,
            Some(lib::Confirmation::Inventory(*observation_sequence))
        );
    }
}

/// A process cut before/after dispatch leaves an open/Unknown intent. The real
/// operator constructor observes TUR and READ POSITION before resolving its own
/// endpoint; it never replays the old motion and leaves another endpoint dirty.
#[test]
fn operator_startup_resolves_only_observed_open_or_unknown_motion() {
    use remanence_library::motion::{MotionAuthority, MotionCommand, MotionContext};
    use remanence_state::library_log as lib;
    for unknown in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path());
        let runtime = state.library_runtime();
        let command = MotionCommand::Load(remanence_library::DriveKey::Standalone {
            drive_serial: SERIAL.into(),
        });
        let other = MotionCommand::Load(remanence_library::DriveKey::Standalone {
            drive_serial: "OTHER".into(),
        });
        let ticket = runtime.intent(&command, &MotionContext::default()).unwrap();
        runtime.intent(&other, &MotionContext::default()).unwrap();
        if unknown {
            runtime
                .append(|a, v| {
                    a.motion_outcome(
                        lib::MotionOutcome {
                            intent: lib::DecisionRef {
                                sequence: ticket.sequence,
                                record_uuid: ticket.record_uuid,
                            },
                            result: lib::MotionResult::Unknown,
                            evidence: lib::CompletionEvidence {
                                dispatch: lib::Dispatch::Issued,
                                completion: lib::Completion::Unknown,
                                scsi_status: None,
                                host_status: None,
                                driver_status: None,
                                sense: None,
                                residual: None,
                            },
                            confirmation: None,
                        },
                        lib::AuditActor::System,
                        lib::SourceLayer::Layer2,
                        v,
                    )
                })
                .unwrap();
        }
        let paths = state.paths().clone();
        let config = state.config().clone();
        let log_uuid = runtime.manifest().library_uuid();
        drop(runtime);
        drop(state);
        let mut state = StateHandle::open_with_config(paths.clone(), config).unwrap();
        let world = world();
        world.lock().unwrap().command_log.clear();
        let mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
        drop(mount);
        let runtime = state.library_runtime();
        assert!(!runtime.requires_reconciliation(&command));
        assert!(runtime.requires_reconciliation(&other));
        let commands = world
            .lock()
            .unwrap()
            .command_log
            .iter()
            .map(|v| v.opcode)
            .collect::<Vec<_>>();
        assert!(commands.contains(&0x00) && commands.contains(&0x34));
        assert!(
            !commands
                .iter()
                .any(|v| matches!(v, 0x1b | 0xa5 | 0x0a | 0x10)),
            "startup must only observe: {commands:?}"
        );
        drop(runtime);
        drop(state);
        let view = lib::native_view::NativeTapeView::probe(
            &paths.journal_dir.join("tapes"),
            &paths.sqlite_path,
        )
        .unwrap();
        let mut resolved = Vec::new();
        lib::store::replay_observed(&paths.audit_dir, log_uuid, &view, &mut |record| {
            if let Some(value) = record.record().inventory_observation() {
                resolved.extend(value.resolves.0.iter().copied());
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(
            resolved,
            vec![lib::DecisionRef {
                sequence: ticket.sequence,
                record_uuid: ticket.record_uuid
            }]
        );
    }
}

#[test]
fn operator_startup_failed_position_keeps_motion_unresolved() {
    use remanence_library::motion::{MotionAuthority, MotionCommand, MotionContext};
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let runtime = state.library_runtime();
    let command = MotionCommand::Unload(remanence_library::DriveKey::Standalone {
        drive_serial: SERIAL.into(),
    });
    runtime.intent(&command, &MotionContext::default()).unwrap();
    let world = world();
    world.lock().unwrap().command_log.clear();
    let failed = Arc::new(Mutex::new(Some(0x34)));
    let result = backend(&mut state, &world, &root.path().join("locks"), failed);
    assert!(matches!(result,Err(ref error) if error.to_string().contains("TUR/READ POSITION")));
    drop(result);
    assert!(runtime.requires_reconciliation(&command));
    assert!(!world
        .lock()
        .unwrap()
        .command_log
        .iter()
        .any(|v| matches!(v.opcode, 0x1b | 0xa5 | 0x0a | 0x10)));
}

/// Reproducible operator spool measurement, run explicitly on the pre-cutover
/// export and current tree with the same model, payload and fsync policy. No
/// device path is opened: OperatorMount receives only the injected transport.
#[test]
#[ignore = "explicit operator spool measurement"]
fn operator_spool_cutover_measurement() {
    use remanence_state::authority::TapeAuthorityView;
    const PAYLOAD: usize = 8 * 1024 * 1024;
    const OBJECTS: usize = 8;
    for sample in 0..3 {
        let root = tempfile::tempdir().unwrap();
        let mut state = state(root.path());
        let world = world();
        {
            let records = &world.lock().unwrap().tapes["HAND"].records;
            assert_eq!(records.len(), 2);
            assert!(matches!(records[1], Record::Filemark));
            let Record::Block(bytes) = &records[0] else {
                panic!("bootstrap")
            };
            let bootstrap = remanence_parity::bootstrap::parse_bootstrap_block(bytes).unwrap();
            assert_eq!(bootstrap.tape_uuid, UUID);
            assert_eq!(bootstrap.block_size_bytes, BLOCK);
            assert!(bootstrap.scheme.is_none());
            let authority = remanence_state::TapeAuthority::open(
                state.paths().journal_dir.join("tapes"),
                UUID,
                &state.paths().sqlite_path,
            )
            .unwrap();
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
            state
                .write_handle()
                .project_tape_log(&lease.freeze().unwrap())
                .unwrap();
        }
        let input = root.path().join("payload");
        let payload: Vec<u8> = (0..PAYLOAD)
            .map(|i| (i.wrapping_mul(31).wrapping_add(i / 251) & 255) as u8)
            .collect();
        std::fs::write(&input, payload).unwrap();
        let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
        let mounted = mount.mount(target()).unwrap();
        let (mut actor, reopen) = own_mount!(mount, mounted, state);
        world.lock().unwrap().command_log.clear();
        let start = std::time::Instant::now();
        for object in 0..OBJECTS {
            actor
                .write_checkpointed(WriteObjectToPoolRequest {
                    pool_id: "default".into(),
                    source: crate::WriteObjectSource::Path(input.clone()),
                    archive_path: format!("sample-{sample}-{object}").into(),
                    caller_object_id: format!("sample-{sample}-{object}"),
                    expected_content_sha256: None,
                    expected_object_id: None,
                    input_kind: crate::WriteObjectInputKind::LogicalFile,
                    representation: crate::PoolWriteRepresentation::Plaintext,
                })
                .unwrap();
        }
        let seconds = start.elapsed().as_secs_f64();
        let writes = world
            .lock()
            .unwrap()
            .command_log
            .iter()
            .filter(|c| c.opcode == 0x0a)
            .count();
        actor.finish().unwrap();
        let state = reopen();
        assert_eq!(
            state.catalog().list_native_objects().unwrap().len(),
            OBJECTS
        );
        let authority_bytes: u64 = std::fs::read_dir(&state.paths().audit_dir)
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap())
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len())
            .sum();
        println!("CUTOVER_SPOOL {{\"sample\":{sample},\"input_bytes\":{},\"seconds\":{seconds:.6},\"mib_per_second\":{:.6},\"write_cdbs\":{writes},\"library_source_bytes\":{authority_bytes}}}",PAYLOAD*OBJECTS,(PAYLOAD*OBJECTS) as f64/1048576.0/seconds);
    }
}

/// L1-R3a fixtures publish the model's verified Bootstrap through the native owner.
/// Shared only by the new production-path tests; the ruling-11 reproduction stays intact.
fn r3a_initialized_state(root: &Path, world: &SharedVirtualWorld) -> StateHandle {
    use remanence_state::authority::TapeAuthorityView;
    let state = state(root);
    let records = world.lock().unwrap().tapes["HAND"].records.clone();
    assert_eq!(records.len(), 2);
    let Record::Block(bytes) = &records[0] else {
        panic!("Bootstrap")
    };
    let bootstrap = remanence_parity::bootstrap::parse_bootstrap_block(bytes).unwrap();
    assert_eq!(bootstrap.tape_uuid, UUID);
    assert_eq!(bootstrap.block_size_bytes, BLOCK);
    assert!(bootstrap.scheme.is_none());
    assert!(matches!(records[1], Record::Filemark));
    let authority = remanence_state::TapeAuthority::open(
        state.paths().journal_dir.join("tapes"),
        UUID,
        &state.paths().sqlite_path,
    )
    .unwrap();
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
    state
        .write_handle()
        .project_tape_log(&lease.freeze().unwrap())
        .unwrap();
    state
}

/// DEC-1 and D-N-1-1: the coupled failure latches, then recovery admits a WRITE after its durable ending.
#[test]
fn r3a_recovery_admits_mounted_write_after_durable_ending() {
    use remanence_state::library_log as lib;
    let root = tempfile::tempdir().unwrap();
    let world = world();
    let mut state = r3a_initialized_state(root.path(), &world);
    let paths = state.paths().clone();
    let library_uuid = state.library_runtime().manifest().library_uuid();
    let audit_path = std::fs::read_dir(&paths.audit_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "remlib"))
        .unwrap();
    let fault = fault();
    let mut mount = OperatorMount::with_transport_for_test(
        Path::new(DEVICE),
        &StaticAllowlist::new([SERIAL]),
        Box::new(Transport {
            on_load_error: None,
            inner: ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: BAY }),
            fault: fault.clone(),
            audit_cut: Some(audit_path.clone()),
            hide_serial: false,
            commands: None,
            cut_after_prevent: false,
            boundary: None,
        }),
        &mut state,
        &root.path().join("locks"),
    )
    .unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
    actor.open_session("default").unwrap();
    *fault.lock().unwrap() = Some(0x0a);
    assert!(actor
        .write_checkpointed(request(root.path(), "r3a-cut"))
        .is_err());
    assert!(actor
        .catalog_index()
        .list_active_tape_io_fences()
        .unwrap()
        .is_empty());
    let marker = paths.audit_dir.join("library-log.fence-reconcile");
    let names_tape = || match std::fs::read(&marker) {
        Ok(bytes) => bytes.chunks_exact(16).any(|entry| entry == UUID),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => panic!("read reconcile marker: {error}"),
    };
    assert!(
        !names_tape(),
        "a durable live ending owes no reconciled fence (DEC-1, D-N-1-1)"
    );
    std::fs::remove_dir(&audit_path).unwrap();
    std::fs::rename(audit_path.with_extension("saved"), &audit_path).unwrap();
    let count = dispatched_writes(&world);
    assert!(actor
        .write_checkpointed(request(root.path(), "r3a-latched"))
        .is_err());
    assert_eq!(dispatched_writes(&world), count);
    let _ = actor.finish();
    {
        use lib::{
            native_view::NativeTapeView,
            store::{Clock, Origin, UuidSource},
            LibraryLog,
        };
        struct Now;
        impl Clock for Now {
            fn now(&self) -> u64 {
                1
            }
        }
        struct Fresh;
        impl UuidSource for Fresh {
            fn next(&self, _: u64) -> [u8; 16] {
                *uuid::Uuid::new_v4().as_bytes()
            }
        }
        let _lease = remanence_state::StateLockGuard::acquire(&paths.state_dir).unwrap();
        let native = remanence_state::tape_log::store::Store::open(
            paths.journal_dir.join("tapes"),
            UUID,
            &paths.sqlite_path,
        )
        .unwrap();
        let native = native.snapshot().unwrap();
        let end = native.summary().last_session_end.as_ref().unwrap();
        assert_eq!(
            end.reason,
            remanence_state::tape_log::SessionEndReason::DriveError
        );
        let view =
            NativeTapeView::probe(&paths.journal_dir.join("tapes"), &paths.sqlite_path).unwrap();
        let mut log = LibraryLog::open(
            &paths.audit_dir,
            library_uuid,
            Origin {
                host: "r3a-recovery".into(),
                pid: std::process::id(),
                build: "test".into(),
            },
            Box::new(Now),
            Box::new(Fresh),
            true,
            &view,
        )
        .unwrap();
        log.clear_ambiguity(&view).unwrap();
        assert!(!names_tape());
    }
    let mut state = reopen_state();
    let fences = state.catalog().list_active_tape_io_fences().unwrap();
    assert!(
        fences.is_empty(),
        "a durable live ending owes no quarantine (DEC-1, D-N-1-1)"
    );
    assert!(!names_tape());
    let mut mount = backend(
        &mut state,
        &world,
        &root.path().join("locks"),
        self::fault(),
    )
    .unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, _reopen_state) = own_mount!(mount, mounted, state);
    let before = dispatched_writes(&world);
    actor
        .write_checkpointed(request(root.path(), "r3a-refused"))
        .unwrap();
    assert!(dispatched_writes(&world) > before);
    actor.finish().unwrap();
}

/// A3: a real mounted Object and clean close produce the zero-tail native shape used by S10.
#[test]
fn r3a_clean_mounted_close_has_no_native_tail() {
    let root = tempfile::tempdir().unwrap();
    let world = world();
    let mut state = r3a_initialized_state(root.path(), &world);
    let paths = state.paths().clone();
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, _reopen_state) = own_mount!(mount, mounted, state);
    actor
        .write_checkpointed(request(root.path(), "r3a-clean"))
        .unwrap();
    actor.close_session().unwrap();
    actor.finish().unwrap();
    let native = remanence_state::tape_log::store::Store::open(
        paths.journal_dir.join("tapes"),
        UUID,
        &paths.sqlite_path,
    )
    .unwrap();
    let native = native.snapshot().unwrap();
    assert!(native.summary().open_session.is_none());
    let end = native.summary().last_session_end.as_ref().unwrap();
    eprintln!(
        "A3 observed: reason={:?}, tail_file_count={}, possible_tail_blocks={}",
        end.reason, end.tail_file_count, end.possible_tail_blocks
    );
    assert_eq!(
        end.reason,
        remanence_state::tape_log::SessionEndReason::CleanClose
    );
    assert_eq!(
        end.tail_file_count, 0,
        "A3 requires stop and report on nonzero tail"
    );
    assert_eq!(
        end.possible_tail_blocks, 0,
        "A3 requires stop and report on nonzero tail"
    );
}

/// PLR-2a-1 mounted entry: a committed prefix followed by a crashed native session.
fn plr2a1_fixture(case: &str) -> Plr2a2aFixture {
    use remanence_state::authority::TapeAuthorityView;
    use remanence_state::tape_log::{SessionEndReason, TailFile, TailFilemark, TailIdentity};
    let root = tempfile::tempdir().unwrap();
    let world = world();
    set_rollback_bootstrap(&world, crate::ParityConfig::None);
    let mut state = state(root.path());
    append_for_rollback!(&mut state, &world, root.path(), "PLR-prime").unwrap();
    let authority = remanence_state::TapeAuthority::open(
        state.paths().journal_dir.join("tapes"),
        UUID,
        &state.paths().sqlite_path,
    )
    .unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    let snapshot = lease.freeze().unwrap();
    let cursor = snapshot.tape_summary().cursor.lba;
    let next_file = snapshot.tape_summary().next_file;
    assert!(!snapshot.tape_summary().closeout_due());
    let id = "00000000-0000-4000-8000-000000000001";
    let header = remanence_aead::RemObjectHeader::new_envelope(BLOCK, [1; 16], 32, id, 2048)
        .unwrap()
        .serialize()
        .unwrap();
    let mut first = vec![0; BLOCK as usize];
    first[..128].copy_from_slice(&header);
    lease
        .open_session(
            [0xc7; 16],
            "2026-11-23T00:00:00Z".into(),
            remanence_state::tape_log::SessionDrive {
                serial: SERIAL.into(),
                vendor: None,
                product: None,
                endpoint: remanence_state::library_log::DriveKey::Standalone(
                    remanence_state::library_log::Standalone {
                        drive_serial: SERIAL.into(),
                    },
                ),
                drive_uuid: None,
            },
        )
        .unwrap();
    if case != "open" {
        let files = if case == "named" {
            vec![TailFile {
                tape_file_number: next_file,
                identity: TailIdentity::Object(id.into()),
                known_blocks: 2,
                unknown_blocks: 1,
                filemark: TailFilemark::Absent,
                synchronized_blocks: 0,
                synchronized_filemark: false,
            }]
        } else {
            vec![]
        };
        lease
            .end_session(
                [0xc7; 16],
                "2026-11-23T00:00:01Z".into(),
                SessionEndReason::DriveError,
                None,
                files.into_iter().map(Ok),
            )
            .unwrap();
    }
    let snapshot = lease.freeze().unwrap();
    assert!(!snapshot.tape_summary().closeout_due());
    state.library_runtime().refresh_native(&snapshot).unwrap();
    state.library_runtime().catch_up().unwrap();
    drop(lease);
    drop(authority);
    {
        let mut world = world.lock().unwrap();
        let tape = world.tapes.get_mut("HAND").unwrap();
        assert_eq!(tape.records.len() as u64, cursor);
        if case != "empty" {
            tape.records.extend([
                Record::Block(first),
                Record::Block(vec![0x42; BLOCK as usize]),
            ]);
        }
        let keep = tape.records.len();
        world.drive_states.get_mut(&BAY).unwrap().profile =
            remanence_chaos::model::DriveProfile::MeasuredHpLto6;
        world.power_cut_during_write(BAY, keep).unwrap();
    }
    Plr2a2aFixture {
        root,
        world,
        state,
        cursor,
        sequence: snapshot.log_reference().0,
        acknowledged_sequence: None,
        commands: Arc::new(Mutex::new(Vec::new())),
    }
}

/// Keep the root alive for projection and durable replay after the actor exits.
fn plr_p_open(f: Plr2a2aFixture) -> (tonic::Status, StateHandle, tempfile::TempDir) {
    let Plr2a2aFixture {
        root,
        world,
        mut state,
        ..
    } = f;
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, reopen) = own_mount!(mount, mounted, state);
    let status = actor.open_session("default").unwrap_err().status;
    let _ = actor.finish();
    (status, reopen(), root)
}

fn plr2a1_status(case: &str) -> tonic::Status {
    plr_p_open(plr2a1_fixture(case)).0
}

fn plr2a1_normalized(text: &str) -> String {
    let Some((left, right)) = text.split_once("proof_elapsed_ms=") else {
        return text.into();
    };
    let (digits, rest) = right.split_once(' ').unwrap();
    assert!(!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    format!("{left}proof_elapsed_ms=<ms> {rest}")
}
#[test]
fn plr2a1_baseline_mounted_observations() {
    for (case, message) in [
        ("open", "append suffix at LBA 6: drive rejected the command: SCSI check condition (bytes_transferred=0): sense=[f0, 00, 03, 00, 04, 00, 00, 18, 00, 00, 00, 00, 11, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00, 00]"),
        ("named", "tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=6; opcode=0x08; sense=03/11/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)"),
        ("empty", "tape identity invalidated: proved generation 0, current generation 1; re-establish media proof before writing; admission evidence: phase=probe; kind=io; step_target_lba=6; opcode=0x08; sense=03/11/00; sense_timing=current; host_status=unavailable; host_bytes_transferred=0; bytes_transferred=0; proof_elapsed_ms=<ms> (probe start to returned error)"),
    ] {
        let status = plr2a1_status(case);
        assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{case}");
        assert_eq!(plr2a1_normalized(status.message()), message, "{case}");
        assert_eq!(status.metadata().get("remanence-retry").unwrap(), "operator", "{case}");
        if case == "empty" {
            let keys: Vec<_> = status.metadata().keys().map(|key| match key {
                tonic::metadata::KeyRef::Ascii(key) => key.as_str(),
                tonic::metadata::KeyRef::Binary(key) => key.as_str(),
            }).collect();
            assert_eq!(keys, ["remanence-retry", "remanence-torn-tail"]);
            assert_eq!(status.metadata().get("remanence-torn-tail").unwrap(), "inspect");
        }
    }
}
#[test]
fn plr2a1_label_open() {
    let status = plr2a1_status("open");
    assert_eq!(
        status
            .metadata()
            .get("remanence-torn-tail")
            .map(|v| v.to_str().unwrap()),
        Some("inspect")
    );
}
#[test]
fn plr2a1_label_named() {
    let status = plr2a1_status("named");
    assert_eq!(
        status
            .metadata()
            .get("remanence-torn-tail")
            .map(|v| v.to_str().unwrap()),
        Some("inspect")
    );
}

#[test]
fn plr_p_standalone_fence_advice() {
    use crate::tape_admission::test_support::{assert_plr_p_text, plr_p_timeout, Fixture, T};
    for torn in [true, false] {
        let f = Fixture::new();
        if torn {
            plr_p_timeout(&f);
        } else {
            f.raise(T, remanence_state::library_log::FenceCause::TransferError);
        }
        let index = f.index();
        let rows = index.list_active_tape_io_fences().unwrap();
        let id = &rows[0].quarantine_id;
        let message = standalone_fence_policy(&index, Some(T), None, true)
            .unwrap_err()
            .to_string();
        if torn {
            assert_plr_p_text(
                &message,
                &format!("write blocked by active tape-I/O fence {id}: append_admission_refused"),
            );
        } else {
            assert_eq!(message, format!("write blocked by active tape-I/O fence {id}: transfer_error; inspect `rem tape quarantine list`, then release with `rem tape quarantine release {id} --after-settled-inventory --ack TEXT`"));
        }
    }
}

/// Reproduce the same probe independently of status rendering and the library log.
fn plr_p_probe(mut f: Plr2a2aFixture) -> crate::append_admission::AdmissionError {
    use crate::append_admission::{admit_append_boundary, context, AppendAuthority};
    use remanence_state::authority::TapeAuthorityView;
    let authority = remanence_state::TapeAuthority::open(
        f.state.paths().journal_dir.join("tapes"),
        UUID,
        &f.state.paths().sqlite_path,
    )
    .unwrap();
    let lease = authority.acquire_exclusive().unwrap();
    let snapshot = lease.freeze().unwrap();
    let mut mount = backend(
        &mut f.state,
        &f.world,
        &f.root.path().join("locks"),
        fault(),
    )
    .unwrap();
    let mut mounted = mount.mount(target()).unwrap();
    admit_append_boundary(
        &mut mounted.drive,
        AppendAuthority::Session {
            snapshot: &snapshot,
            closeout: None,
        },
        context(UUID, BLOCK, 0, f.cursor),
    )
    .unwrap_err()
}

#[test]
fn plr_p_mounted_refusal_persists_failed_read() {
    use remanence_state::library_log::{self as lib, DiagnosticValue as Value};
    for (case, kind) in [
        ("open", "torn-end"),
        ("named", "torn-end"),
        ("empty", "torn-end"),
        ("damaged-filemark", "damaged-filemark"),
        ("timeout", "timeout"),
    ] {
        let fixture = || match case {
            "damaged-filemark" | "timeout" => plr2a2a_fixture(case),
            _ => plr2a1_fixture(case),
        };
        let expected = plr_p_probe(fixture());
        let record = expected.torn_tail().unwrap();
        let f = fixture();
        let cursor = f.cursor;
        let at = f
            .state
            .library_runtime()
            .current_native_reference(UUID)
            .unwrap()
            .unwrap();
        let (status, state, _root) = plr_p_open(f);
        let index = state.write_handle();
        let rows = index.list_active_tape_io_fences().unwrap();
        assert_eq!(rows.len(), 1, "{case}: {rows:?}, {status}");
        assert_eq!(rows[0].tape_uuid, UUID);
        assert_ne!(rows[0].reason, "session_suffix_contradiction");
        assert_eq!(
            crate::tape_admission::typed_cause(&index, &rows[0]),
            Some(lib::FenceCause::AppendAdmissionRefused)
        );
        assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{case}");
        assert_eq!(
            status.metadata().get("remanence-retry").unwrap(),
            "operator"
        );
        assert_eq!(
            status.metadata().get("remanence-torn-tail").unwrap(),
            "inspect"
        );
        assert_eq!(
            plr2a1_normalized(status.message()),
            plr2a1_normalized(&expected.to_string()),
            "{case}"
        );

        let paths = state.paths().clone();
        let library_uuid = state.library_runtime().manifest().library_uuid();
        drop((index, state));
        let view = lib::native_view::NativeTapeView::probe(
            &paths.journal_dir.join("tapes"),
            &paths.sqlite_path,
        )
        .unwrap();
        let replay = lib::store::replay(&paths.audit_dir, library_uuid, &view).unwrap();
        assert!(replay.refusal.is_none(), "{:?}", replay.refusal);
        let fences: Vec<_> = replay.fold.active_tape_fences(&UUID).collect();
        assert_eq!(fences.len(), 1, "{case}");
        let (_, fence) = fences[0];
        assert_eq!(fence.kind, lib::FenceKind::Write);
        assert_eq!(fence.cause, lib::FenceCause::AppendAdmissionRefused);
        assert_eq!(fence.evidence, Some((&record.read).into()), "{case}");
        assert_eq!(fence.at, Some(at), "{case}");
        assert_eq!(fence.operation, None);
        let detail = &fence.detail.0;
        let lib::DiagnosticEntry(_, Value::Unsigned(ms)) = &detail[7] else {
            panic!("missing elapsed milliseconds: {detail:?}");
        };
        if case != "open" {
            assert!(status
                .message()
                .contains(&format!("proof_elapsed_ms={ms} ")));
        }
        let count = |n: Option<u64>| n.map_or(Value::Null(lib::Unit), Value::Unsigned);
        let json = serde_json::json!({"error": status.message()}).to_string();
        assert_eq!(rows[0].barcode.as_deref(), Some("HAND"));
        assert_eq!(rows[0].evidence_json.as_deref(), Some(json.as_str()));
        let entries = [
            ("barcode", Value::Text("HAND".into())),
            ("boundary_lba", Value::Unsigned(cursor)),
            ("boundary_partition", Value::Unsigned(0)),
            ("evidence_json", Value::Text(json.as_str().into())),
            ("failing_lba", Value::Unsigned(record.failing_lba)),
            ("kind", Value::Text(kind.into())),
            ("opcode", Value::Unsigned(8)),
            ("probe_elapsed_ms", Value::Unsigned(*ms)),
            (
                "read_host_transferred_bytes",
                count(record.read.host_transferred_bytes),
            ),
            ("read_requested_bytes", count(record.read.requested_bytes)),
            (
                "read_transferred_bytes",
                count(record.read.transferred_bytes),
            ),
        ];
        assert_eq!(
            *detail,
            entries.map(|(key, value)| lib::DiagnosticEntry(key.into(), value)),
            "{case}"
        );
    }
}

/// Native session plus measured power-cut media; all seeding precedes the no-write baseline.
struct Plr2a2aFixture {
    root: tempfile::TempDir,
    world: SharedVirtualWorld,
    state: StateHandle,
    cursor: u64,
    sequence: u64,
    acknowledged_sequence: Option<u64>,
    commands: Arc<Mutex<Vec<Vec<u8>>>>,
}
const PLR2A2A_ID: &str = "00000000-0000-4000-8000-000000000001";
const PLR2A2A_SECOND: &str = "00000000-0000-4000-8000-000000000002";

fn plr2a2a_fixture(case: &str) -> Plr2a2aFixture {
    use remanence_state::authority::TapeAuthorityView;
    use remanence_state::library_log as lib;
    use remanence_state::tape_log::{SessionEndReason, TailFile, TailFilemark, TailIdentity};
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let world = world();
    set_rollback_bootstrap(&world, crate::ParityConfig::None);
    let mut state = state(root.path());
    if case == "production-stretch" {
        // A sparse source gives G a real native commit beyond the production
        // stretch without copying a large payload into the test's source buffer.
        let (positions, bytes) = crate::write_owner::tests::PRODUCTION_STRETCH;
        let count = positions.max(bytes.div_ceil(u64::from(BLOCK)));
        let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
        let mounted = mount.mount(target()).unwrap();
        let (mut actor, reopen_state) = own_mount!(mount, mounted, state);
        let request = request(root.path(), "PLR-prime");
        std::fs::OpenOptions::new()
            .write(true)
            .open(root.path().join("PLR-prime"))
            .unwrap()
            .set_len((count + 4) * u64::from(BLOCK))
            .unwrap();
        actor.write_checkpointed(request).unwrap();
        actor.finish().unwrap();
        state = reopen_state();
    } else {
        append_for_rollback!(&mut state, &world, root.path(), "PLR-prime").unwrap();
    }
    let authority = remanence_state::TapeAuthority::open(
        state.paths().journal_dir.join("tapes"),
        UUID,
        &state.paths().sqlite_path,
    )
    .unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    let snapshot = lease.freeze().unwrap();
    let cursor = snapshot.tape_summary().cursor.lba;
    let next_file = snapshot.tape_summary().next_file;
    assert!(!snapshot.tape_summary().closeout_due());
    lease
        .open_session(
            [0xc7; 16],
            "2026-11-23T00:00:00Z".into(),
            remanence_state::tape_log::SessionDrive {
                serial: SERIAL.into(),
                vendor: None,
                product: None,
                endpoint: lib::DriveKey::Standalone(lib::Standalone {
                    drive_serial: SERIAL.into(),
                }),
                drive_uuid: None,
            },
        )
        .unwrap();
    let acknowledgement_snapshot = (case == "acknowledged").then(|| lease.freeze().unwrap());
    let mut acknowledged_sequence = None;
    let mut files = vec![];
    if !matches!(
        case,
        "open"
            | "empty"
            | "plain-separators"
            | "damaged-filemark"
            | "ended-empty"
            | "production-stretch"
    ) {
        files.push(TailFile {
            tape_file_number: next_file,
            identity: if case == "torn-prefix" {
                TailIdentity::TornPrefix([0; 32])
            } else {
                TailIdentity::Object(PLR2A2A_ID.into())
            },
            known_blocks: 2,
            unknown_blocks: u64::from(!matches!(case, "first-cut" | "second-cut" | "torn-prefix")),
            filemark: if matches!(case, "first-cut" | "second-cut") {
                TailFilemark::Present
            } else {
                TailFilemark::Absent
            },
            synchronized_blocks: u64::from(case == "floor"),
            synchronized_filemark: false,
        });
        if matches!(case, "first-cut" | "second-cut") {
            files.push(TailFile {
                tape_file_number: next_file + 1,
                identity: TailIdentity::Object(PLR2A2A_SECOND.into()),
                known_blocks: 2,
                unknown_blocks: 1,
                filemark: TailFilemark::Absent,
                synchronized_blocks: 0,
                synchronized_filemark: false,
            });
        }
        lease
            .end_session(
                [0xc7; 16],
                "2026-11-23T00:00:01Z".into(),
                if case == "torn-prefix" {
                    SessionEndReason::CrashRecovered
                } else {
                    SessionEndReason::DriveError
                },
                None,
                files.iter().cloned().map(Ok),
            )
            .unwrap();
        if matches!(case, "eod-away" | "eod-here") {
            lease
                .record_session_tail_eod(cursor + u64::from(case == "eod-away"))
                .unwrap();
        }
    }
    if case == "ended-empty" {
        lease
            .end_session(
                [0xc7; 16],
                "2026-11-23T00:00:01Z".into(),
                SessionEndReason::CleanClose,
                None,
                std::iter::empty(),
            )
            .unwrap();
    }
    let snapshot = lease.freeze().unwrap();
    let sequence = snapshot.log_reference().0;
    let runtime = state.library_runtime();
    runtime.refresh_native(&snapshot).unwrap();
    runtime.catch_up().unwrap();
    if case == "acknowledged" {
        let at = runtime
            .native_reference(acknowledgement_snapshot.as_ref().unwrap())
            .unwrap();
        assert_ne!(at.sequence, sequence);
        acknowledged_sequence = Some(at.sequence);
        let mut bytes = Vec::new();
        for file in &files {
            lib::session_ack::write_preview_file(&mut bytes, file).unwrap();
        }
        runtime
            .append(|a, v| {
                a.supersede_tail(
                    lib::SupersedeTail {
                        at: at.clone(),
                        operation: None,
                        session_id: Some([0xc7; 16]),
                        preview_digest: Some(Sha256::digest(bytes).into()),
                        tail_file_count: files.len() as u64,
                    },
                    AuditActor::System,
                    SourceLayer::Layer5,
                    v,
                )
            })
            .unwrap();
        assert_eq!(
            runtime
                .supersede_for_session(at.tape, [0xc7; 16])
                .unwrap()
                .unwrap()
                .at
                .sequence,
            at.sequence
        );
    }
    let native = state
        .paths()
        .journal_dir
        .join("tapes")
        .join(format!("{}.remtape", uuid::Uuid::from_bytes(UUID).simple()));
    let retained = if case == "contradicted" {
        // Route (a): retain the catalog-compatible prefix and cite only a later native record.
        state.write_handle().project_tape_log(&snapshot).unwrap();
        let retained = std::fs::read(&native).unwrap();
        lease.record_session_tail_eod(cursor + 2).unwrap();
        let later = lease.freeze().unwrap();
        assert!(later.log_reference().0 > sequence);
        runtime.refresh_native(&later).unwrap();
        let at = runtime.native_reference(&later).unwrap();
        runtime
            .append(|a, v| {
                a.verification_verdict(
                    lib::VerificationVerdict {
                        tape: at.tape,
                        at: Some(at),
                        outcome: lib::VerificationOutcome::VerifiedComplete,
                        operation: [0x61; 16],
                        damaged: lib::Bounded(vec![]),
                        unprotected: None,
                        modes: 1,
                        edition_digest: None,
                        progress: None,
                    },
                    AuditActor::System,
                    SourceLayer::Layer4,
                    v,
                )
            })
            .unwrap();
        Some(retained)
    } else {
        None
    };
    drop(runtime);
    drop(lease);
    drop(authority);
    if case == "contradicted" {
        let paths = state.paths().clone();
        let config = state.config().clone();
        let retained = retained.unwrap();
        assert_ne!(std::fs::read(&native).unwrap(), retained);
        drop(state);
        std::fs::write(&native, &retained).unwrap();
        state = StateHandle::open_with_config(paths, config).unwrap();
        let runtime = state.library_runtime();
        for fence in state
            .catalog()
            .tape_io_admission_conflicts(&UUID, None)
            .unwrap()
        {
            let n = fence
                .quarantine_id
                .strip_prefix("library:")
                .unwrap()
                .parse()
                .unwrap();
            runtime
                .append(|a, v| {
                    a.fence_released(
                        lib::FenceReleased {
                            fence: n,
                            evidence: "fixture isolates contradiction refusal".into(),
                            forced: false,
                            detail: lib::Bounded(vec![]),
                        },
                        AuditActor::System,
                        SourceLayer::Layer4,
                        v,
                    )
                })
                .unwrap();
        }
        assert_eq!(std::fs::read(&native).unwrap(), retained);
        // Success checks the saved projection-source digest against this native prefix.
        state.write_handle().project_tape_log(&snapshot).unwrap();
        assert!(runtime.contradicted(UUID));
        assert!(runtime.projection_lag(UUID).is_none());
    }
    let block = |id: &str| {
        if case == "plain-separators" {
            return plr2a2a_plain_separator_head();
        }
        let header = remanence_aead::RemObjectHeader::new_envelope(BLOCK, [1; 16], 32, id, 2048)
            .unwrap()
            .serialize()
            .unwrap();
        let mut first = vec![0; BLOCK as usize];
        first[..128].copy_from_slice(&header);
        first
    };
    {
        let mut w = world.lock().unwrap();
        let tape = w.tapes.get_mut("HAND").unwrap();
        assert_eq!(tape.records.len() as u64, cursor);
        if !matches!(
            case,
            "empty" | "timeout" | "ended-empty" | "production-stretch"
        ) {
            tape.records.extend([
                Record::Block(block(if case == "foreign" {
                    PLR2A2A_SECOND
                } else {
                    PLR2A2A_ID
                })),
                Record::Block(vec![0x42; BLOCK as usize]),
            ]);
        }
        if case == "second-cut" {
            tape.records.extend([
                Record::Filemark,
                Record::Block(block(PLR2A2A_SECOND)),
                Record::Block(vec![0x42; BLOCK as usize]),
            ]);
        }
        let keep = tape.records.len();
        w.drive_states.get_mut(&BAY).unwrap().profile =
            remanence_chaos::model::DriveProfile::MeasuredHpLto6;
        w.power_cut_during_write(BAY, keep).unwrap();
        if case == "damaged-filemark" {
            w.drive_states.get_mut(&BAY).unwrap().read_sense_at = Some((cursor - 1, (3, 0x11, 0)));
        }
        if case == "timeout" {
            let tape = w.tapes.get_mut("HAND").unwrap();
            tape.missing_eod_sense = None;
            tape.short_erased_end = Some(cursor as usize);
            assert_eq!(tape.records.len() as u64, cursor);
            w.drive_states
                .get_mut(&BAY)
                .unwrap()
                .measured_timings
                .read_at_short_erased_end_ms = 3_700_000;
        }
    }
    Plr2a2aFixture {
        root,
        world,
        state,
        cursor,
        sequence,
        acknowledged_sequence,
        commands: Arc::new(Mutex::new(Vec::new())),
    }
}

/// Read all native source bytes in deterministic filename order, including every library segment.
fn plr2a2a_native_bytes(state: &StateHandle) -> Vec<(PathBuf, Vec<u8>)> {
    let mut paths = vec![state
        .paths()
        .journal_dir
        .join("tapes")
        .join(format!("{}.remtape", uuid::Uuid::from_bytes(UUID).simple()))];
    fn library_files(dir: &Path, paths: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                library_files(&path, paths);
            } else if path.extension().is_some_and(|ext| ext == "remlib") {
                paths.push(path);
            }
        }
    }
    library_files(&state.paths().audit_dir, &mut paths);
    paths.sort();
    assert!(paths.len() > 1, "library log must be included");
    paths
        .into_iter()
        .map(|p| {
            let bytes = std::fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

/// Include standalone preparation in both the physical and native-log no-write oracles.
fn plr2a2a_call(
    f: &mut Plr2a2aFixture,
    confirm: bool,
) -> Result<crate::pb::SupersedeTailResponse, tonic::Status> {
    plr2a2a_call_with_fault(f, confirm, fault())
}

/// Keep the same no-write oracles when a test supplies transport completion evidence.
fn plr2a2a_call_with_fault(
    f: &mut Plr2a2aFixture,
    confirm: bool,
    fault: Arc<Mutex<Option<u8>>>,
) -> Result<crate::pb::SupersedeTailResponse, tonic::Status> {
    let cfg = crate::write_owner::TerminalWriteConfig {
        authority: crate::write_owner::TerminalAuthority::Typed(f.state.library_runtime().clone()),
        io_memory: crate::io_memory::IoMemoryReservation::new(64 * 1024 * 1024).unwrap(),
        mounted_endpoint: None,
        checkpoint_journal_dir: f.state.paths().journal_dir.join("tapes"),
    };
    let mut drive = DriveHandle::open_standalone_with_transport(
        Path::new(DEVICE),
        Box::new(Transport {
            on_load_error: None,
            inner: ModelTransport::new(f.world.clone(), DeviceRole::Drive { bay: BAY }),
            fault,
            audit_cut: None,
            hide_serial: false,
            commands: Some(f.commands.clone()),
            cut_after_prevent: false,
            boundary: None,
        }),
        &StaticAllowlist::new([DEVICE]),
    )
    .unwrap();
    let before = plr2a2a_native_bytes(&f.state);
    let commands = f.world.lock().unwrap().command_log.len();
    let result = crate::write_owner::tests::plr2a2a_service(
        &mut f.state.write_handle(),
        &cfg,
        &mut drive,
        UUID,
        confirm,
    );
    assert!(
        f.world.lock().unwrap().command_log[commands..]
            .iter()
            .all(|c| !matches!(c.opcode, 0x0a | 0x10 | 0x19 | 0x1b | 0x04)),
        "inspection dispatched a write opcode"
    );
    assert_eq!(
        plr2a2a_native_bytes(&f.state),
        before,
        "inspection changed native source bytes"
    );
    result
}

#[test]
fn plr2a2a_t1_open_inspection() {
    for case in ["open", "empty"] {
        let mut f = plr2a2a_fixture(case);
        let response = plr2a2a_call(&mut f, false).unwrap();
        assert!(!response.completed);
        assert_eq!(response.tape_log_sequence, f.sequence);
        let i = response.inspection.unwrap();
        assert_eq!(i.site, "inspection");
        assert_eq!(i.cursor_partition, 0);
        assert_eq!(i.cursor_lba, f.cursor);
        assert_eq!(i.file_start_lba, f.cursor);
        assert_eq!(i.blocks_read, if case == "open" { 1 } else { 0 });
        assert_eq!(i.failing_lba, f.cursor);
        assert_eq!(i.read_sense, if case == "open" { "" } else { "03/11/00" });
        let count = if case == "open" { u64::from(BLOCK) } else { 0 };
        assert_eq!(i.accounted_bytes, Some(count));
        assert_eq!(i.host_bytes, Some(count));
        assert_eq!(
            i.head,
            if case == "open" {
                format!("object {PLR2A2A_ID}")
            } else {
                "unknown".into()
            }
        );
        assert!(i.named_files.is_empty());
    }
}
#[test]
fn plr2a2a_t2_named_inspection() {
    for case in ["named", "first-cut"] {
        let mut f = plr2a2a_fixture(case);
        let response = plr2a2a_call(&mut f, false).unwrap();
        assert_eq!(response.tape_log_sequence, f.sequence);
        let i = response.inspection.unwrap();
        assert_eq!(i.site, "inspection");
        assert_eq!(i.head, format!("matches object {PLR2A2A_ID}"));
        let mut expected = vec![format!("object {PLR2A2A_ID}")];
        if case == "first-cut" {
            expected.push(format!("object {PLR2A2A_SECOND}"));
        }
        assert_eq!(i.named_files, expected);
        assert_eq!(i.blocks_read, 1);
        assert_eq!(i.failing_lba, f.cursor);
        assert!(i.read_sense.is_empty());
    }
}
#[test]
fn plr2a2a_t2b_complete_file_refused() {
    let mut f = plr2a2a_fixture("second-cut");
    let error = plr2a2a_call(&mut f, false).unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(), PLR2I_COMPLETE_FILE);
}
#[test]
fn plr2a2a_t3_refusals() {
    for (case, name, detail) in [
        (
            "foreign",
            "TornTailForeignHead:",
            "named object identity differs",
        ),
        ("torn-prefix", "TornTailIneligible:", "TornPrefix"),
        ("floor", "TornTailIneligible:", "synchronized"),
        ("eod-away", "TornTailIneligible:", "proved EOD differs"),
        (
            "eod-here",
            "TornTailIneligible:",
            "contradicts readable blocks",
        ),
        ("contradicted", "TornTailContradicted:", "supersede-tail"),
        ("acknowledged", "TornTailAcknowledged:", "sequence"),
    ] {
        let mut f = plr2a2a_fixture(case);
        let error = plr2a2a_call(&mut f, false).unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition, "{case}");
        assert!(error.message().starts_with(name), "{case}: {error}");
        assert!(error.message().contains(detail), "{case}: {error}");
        if case == "acknowledged" {
            assert_eq!(
                error.message(),
                format!(
                    "TornTailAcknowledged: session acknowledged at tape-log sequence {}",
                    f.acknowledged_sequence.unwrap()
                )
            );
        }
    }
}
#[test]
fn plr2a2a_t4_confirmation_refused() {
    let mut f = plr2a2a_fixture("open");
    let error = plr2a2a_call(&mut f, true).unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(
        error.message().starts_with("SupersedeInspectionOnly:"),
        "{error}"
    );
}

/// Recognised time-outs and predecessor damage stop before torn-end eligibility checks.
#[test]
fn plr2a2a_plr2ar_recognised_refusals() {
    for case in ["damaged-filemark", "timeout"] {
        let mut f = plr2a2a_fixture(case);
        let damaged_answer = f.world.lock().unwrap().drive_states[&BAY]
            .read_sense_at
            .map(|(_, (key, asc, ascq))| format!("{key:02x}/{asc:02x}/{ascq:02x}"));
        let error = plr2a2a_call(&mut f, false).unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition, "{case}");
        let expected = if case == "damaged-filemark" {
            format!("TornTailDamagedStretch: the saved filemark at LBA {} did not read ({}); nothing was written. Copy the tape's files elsewhere, then retire it with rem tape retire (which refuses while parity closeout is due). If supersede-tail already ran on this cartridge since it was loaded, reload it and run supersede-tail again.", f.cursor - 1, damaged_answer.unwrap())
        } else {
            format!("TornTailUnclassified: READ at LBA {} answered no answer within its time limit; nothing was written.", f.cursor)
        };
        assert_eq!(error.message(), expected, "{case}");
    }
}

/// Compare all received recovery/fence decisions while allowing actor mount bookkeeping.
fn plr2a2a_recovery_tags(
    paths: &remanence_state::StatePaths,
    library_uuid: [u8; 16],
) -> Vec<remanence_state::library_log::Tag> {
    plr2bw_receipts(paths, library_uuid)
        .into_iter()
        .map(|(tag, _)| tag)
        .collect()
}

fn plr2bw_receipts(
    paths: &remanence_state::StatePaths,
    library_uuid: TapeUuid,
) -> Vec<(remanence_state::library_log::Tag, u64)> {
    let view = recovery_log::native_view::NativeTapeView::probe(
        &paths.journal_dir.join("tapes"),
        &paths.sqlite_path,
    )
    .unwrap();
    plr2bw_replay(paths, library_uuid, &view)
}

fn plr2bw_replay(
    paths: &remanence_state::StatePaths,
    library_uuid: TapeUuid,
    view: &recovery_log::native_view::NativeTapeView,
) -> Vec<(recovery_log::Tag, u64)> {
    use recovery_log::{store, Tag};
    // Replay a closed byte copy at a quiescent cut so the
    // oracle does not contend with the live authority's exclusive library lease.
    let copy = tempfile::tempdir().unwrap();
    let mut copied = 0;
    for entry in std::fs::read_dir(&paths.audit_dir).unwrap() {
        let entry = entry.unwrap();
        if entry.path().extension().is_some_and(|ext| ext == "remlib") {
            std::fs::copy(entry.path(), copy.path().join(entry.file_name())).unwrap();
            copied += 1;
        }
    }
    assert!(copied > 0);
    let mut tags = Vec::new();
    let replay = store::replay_observed_with_received(
        copy.path(),
        library_uuid,
        view,
        &mut |_| Ok(()),
        &mut |record, receipt| {
            if matches!(
                record.tag(),
                Tag::SupersedeTail | Tag::FenceRaised | Tag::FenceReleased | Tag::RecoveryRecorded
            ) {
                tags.push((record.tag(), receipt.sequence));
            }
            Ok(())
        },
    )
    .unwrap();
    assert!(replay.refusal.is_none(), "{:?}", replay.refusal);
    tags
}

/// Send a first raw request through the mounted actor and retain its exact wire response.
fn plr2a2a_standalone(confirm: bool) -> Result<crate::pb::SupersedeTailResponse, tonic::Status> {
    let Plr2a2aFixture {
        root,
        world,
        mut state,
        sequence,
        cursor,
        ..
    } = plr2a2a_fixture("open");
    let paths = state.paths().clone();
    let library = state.library_runtime();
    let library_uuid = state.library_runtime().manifest().library_uuid();
    let files = state.catalog().list_tape_files(&UUID).unwrap();
    let id = files
        .iter()
        .find_map(|file| file.object_id.as_ref())
        .unwrap();
    let stretch_files = vec![crate::pb::TornTailStretchFile {
        name: format!("object {id}"),
        condition: crate::pb::TornTailCondition::StatementNeeded as i32,
        copy_tape: None,
        copy_verified_at: None,
    }];
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, _reopen) = own_mount!(mount, mounted, state);
    let before = plr2a2a_recovery_tags(&paths, library_uuid);
    let commands = world.lock().unwrap().command_log.len();
    let result = actor
        .supersede_tail(crate::pb::SupersedeTailRequest {
            repair: None,
            tape_uuid: UUID.to_vec(),
            ack_tape_uuid: UUID.to_vec(),
            confirm_supersede: confirm.then(String::new),
            expected_found: vec![],
            observed_tape_log_sequence: None,
        })
        .map_err(|error| error.status);
    assert!(world.lock().unwrap().command_log[commands..]
        .iter()
        .all(|c| !matches!(c.opcode, 0x0a | 0x10 | 0x19)));
    actor.finish().unwrap();
    assert_eq!(plr2a2a_recovery_tags(&paths, library_uuid), before);
    if let Ok(response) = &result {
        assert_eq!(response.tape_log_sequence, sequence);
        crate::write_owner::tests::plr2bw_assert_reference(
            &paths, &library, UUID, response, cursor,
        );
        assert_eq!(response.inspection.as_ref().unwrap().cursor_lba, cursor);
        assert_eq!(
            response
                .inspection
                .as_ref()
                .unwrap()
                .stretch
                .as_ref()
                .unwrap()
                .files,
            stretch_files
        );
    }
    result
}
#[test]
fn plr2a2a_t6_standalone_inspection() {
    let response = plr2a2a_standalone(false).unwrap();
    let inspection = response
        .inspection
        .expect("standalone actor must retain inspection");
    assert_eq!(inspection.site, "inspection");
    plr2i_assert_wire(&inspection);
    assert_eq!(inspection.blocks_read, 1);
    assert!(response.found.is_empty());
    assert_eq!(response.required_confirmation, "SUPERSEDE HAND");
    assert!(!response.completed);
}
#[test]
fn plr2a2a_t9_standalone_empty_confirmation() {
    let error = plr2a2a_standalone(true).unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(
        error.message().starts_with("SupersedeInspectionOnly:"),
        "{error}"
    );
}
#[test]
fn plr2a2a_t8_standalone_ordinary_preview() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .records
        .truncate(1);
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, _reopen) = own_mount!(mount, mounted, state);
    let response = actor
        .supersede_tail(crate::pb::SupersedeTailRequest {
            repair: None,
            tape_uuid: UUID.to_vec(),
            ack_tape_uuid: UUID.to_vec(),
            confirm_supersede: None,
            expected_found: vec![],
            observed_tape_log_sequence: None,
        })
        .unwrap();
    assert!(response.inspection.is_none());
    assert!(response.found.is_empty());
    assert_eq!(response.required_confirmation, "SUPERSEDE HAND");
    assert!(!response.completed);
    assert_eq!(response.tape_log_sequence, 0);
    actor.finish().unwrap();
}

/// A short plaintext identity distinguishes line separators from valid multibyte text.
const PLR2A2A_SEPARATOR_ID: &str = "left\u{2028}middle\u{2029}界";

/// Retain a global PAX identity head followed by the fixture's existing torn suffix.
fn plr2a2a_plain_separator_head() -> Vec<u8> {
    let pax = remanence_format::pax::encode_pax_records(&BTreeMap::from([(
        "REMANENCE.object_id".into(),
        PLR2A2A_SEPARATOR_ID.into(),
    )]))
    .unwrap();
    let header = remanence_format::tar::encode_header(
        "global-pax",
        pax.len() as u64,
        remanence_format::tar::TYPE_PAX_GLOBAL,
        0o644,
    )
    .unwrap();
    let mut first = vec![0; BLOCK as usize];
    first[..header.len()].copy_from_slice(&header);
    first[header.len()..header.len() + pax.len()].copy_from_slice(&pax);
    first
}

/// T1d: the service displays a plaintext Object identity on one line without losing UTF-8.
#[test]
fn plr2a2a_t1d_plaintext_line_separators() {
    let mut f = plr2a2a_fixture("plain-separators");
    let response = plr2a2a_call(&mut f, false).unwrap();
    let inspection = response.inspection.unwrap();
    assert!(
        !inspection.head.contains(['\u{2028}', '\u{2029}']),
        "inspection head contains a Unicode line separator: {:?}",
        inspection.head
    );
    assert_eq!(inspection.site, "inspection");
    assert_eq!(inspection.blocks_read, 1);
    assert_eq!(inspection.failing_lba, f.cursor);
    assert!(inspection.read_sense.is_empty());
    assert_eq!(inspection.head, "object left?middle?界");
}

/// The standalone inspection must return before entering operator confirmation.
#[test]
fn plr2a2b_a1_standalone_inspection_skips_confirmation() {
    let Plr2a2aFixture {
        root,
        world,
        mut state,
        sequence,
        cursor,
        ..
    } = plr2a2a_fixture("open");
    let files = state.catalog().list_tape_files(&UUID).unwrap();
    let id = files
        .iter()
        .find_map(|file| file.object_id.as_ref())
        .unwrap();
    let stretch_files = vec![crate::pb::TornTailStretchFile {
        name: format!("object {id}"),
        condition: crate::pb::TornTailCondition::StatementNeeded as i32,
        copy_tape: None,
        copy_verified_at: None,
    }];
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, _reopen) = own_mount!(mount, mounted, state);
    let outcome = actor
        .supersede_tail_confirmed("HAND", |_, _| panic!("inspection reached confirmation"))
        .unwrap();
    let crate::SupersedeTailOutcome::InspectionOnly {
        inspection,
        tape_log_sequence,
    } = outcome
    else {
        panic!("expected inspection only")
    };
    assert_eq!(tape_log_sequence, sequence);
    assert_eq!(inspection.site, "inspection");
    plr2i_assert_wire(&inspection);
    assert_eq!(inspection.cursor_lba, cursor);
    assert_eq!(inspection.blocks_read, 1);
    assert_eq!(inspection.failing_lba, cursor);
    assert!(inspection.read_sense.is_empty());
    assert_eq!(inspection.stretch.as_ref().unwrap().files, stretch_files);
    actor.finish().unwrap();
}

const PLR2I_COMPLETE_FILE: &str = "CompleteFileAfterCommit: complete file after the committed boundary; this build cannot discard complete files. Copy the tape's files elsewhere with rem tape restore --scan (on a drive outside a library), or retire the tape with rem tape retire (which refuses while parity closeout is due), or wait for a build that can discard them.";

/// Shared wire assertions for both actor routes and the bounded direct inspection.
fn plr2i_assert_wire(i: &crate::pb::TornTailInspection) {
    assert_eq!(i.shape, crate::pb::TornTailShape::TornFile as i32);
    assert_eq!(i.path, crate::pb::SupersedePath::Repair as i32);
    let stretch = i.stretch.as_ref().expect("classified stretch");
    assert_eq!(stretch.first_position, Some(i.cursor_lba - 2));
    assert_eq!(stretch.position_count, Some(2));
    assert_eq!(stretch.files.len(), 1);
    assert!(stretch.files[0].name.starts_with("object "));
}

/// Match the base fixture's preparation exactly once, including both mode readbacks.
fn plr2i_after_preparation(f: &Plr2a2aFixture) -> Vec<Vec<u8>> {
    const PREFIX: [u8; 21] = [
        0x12, 0x12, 0x01, 0x92, 0x34, 0x08, 0x01, 0x05, 0x1a, 0x15, 0x05, 0x1a, 0x01, 0x92, 0x34,
        0x08, 0x05, 0x1a, 0x15, 0x05, 0x1a,
    ];
    let commands = f.commands.lock().unwrap();
    assert_eq!(
        commands
            .iter()
            .take(PREFIX.len())
            .map(|c| c[0])
            .collect::<Vec<_>>(),
        PREFIX,
        "preparation prefix changed"
    );
    commands[PREFIX.len()..].to_vec()
}

/// Require LOCATE's inline position and retain any post-SPACE position for comparison.
/// Each caller's exact rule list must explicitly name a post-SPACE READ POSITION;
/// all other position reads after preparation are unexpected opcodes.
fn plr2i_rule_commands(f: &Plr2a2aFixture) -> Vec<Vec<u8>> {
    let commands = plr2i_after_preparation(f);
    let mut remaining = commands.iter();
    let mut rules: Vec<Vec<u8>> = Vec::new();
    while let Some(cdb) = remaining.next() {
        match cdb[0] {
            0x92 => assert_eq!(remaining.next().expect("LOCATE's inline position")[0], 0x34),
            0x11 | 0x08 => {}
            0x34 if rules.last().is_some_and(|c| c[0] == 0x11) => {}
            opcode => panic!("unexpected rule opcode {opcode:#04x}"),
        }
        rules.push(cdb.clone());
    }
    rules
}

/// Decode LOCATE(16)'s requested position for the command-sequence oracle.
fn plr2i_located(cdb: &[u8]) -> u64 {
    assert_eq!(cdb[0], 0x92);
    u64::from_be_bytes(cdb[4..12].try_into().unwrap())
}

#[test]
fn plr2i_a_whole_block() {
    let mut f = plr2a2a_fixture("open");
    let response = plr2a2a_call(&mut f, false);
    let commands = plr2i_rule_commands(&f);
    assert_eq!(
        commands.iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x92, 8, 8, 8, 0x11]
    );
    assert_eq!(plr2i_located(&commands[0]), f.cursor - 2);
    assert_eq!(commands[4][1] & 0x07, 1, "SPACE code must be filemarks");
    assert_eq!(&commands[4][2..5], &[0, 0, 1], "SPACE count must be one");
    let i = response.unwrap().inspection.unwrap();
    plr2i_assert_wire(&i);
    assert_eq!(i.site, "inspection");
    assert_eq!(i.blocks_read, 1);
    assert_eq!(i.failing_lba, f.cursor);
    assert!(i.read_sense.is_empty());
    assert_eq!(i.head, format!("object {PLR2A2A_ID}"));
    let files = f.state.catalog().list_tape_files(&UUID).unwrap();
    let object = files
        .iter()
        .find_map(|file| file.object_id.as_ref())
        .unwrap();
    assert_eq!(i.stretch.unwrap().files[0].name, format!("object {object}"));
}

#[test]
fn plr2i_b_partial_block() {
    let mut f = plr2a2a_fixture("empty");
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .torn_read_bytes = Some(91_484);
    let i = plr2a2a_call(&mut f, false).unwrap().inspection.unwrap();
    plr2i_assert_wire(&i);
    assert_eq!(i.blocks_read, 0);
    assert_eq!(i.read_sense, "03/11/00");
    assert_eq!(i.accounted_bytes, Some(91_484));
    assert_eq!(i.host_bytes, Some(91_484));
    assert_eq!(i.failing_lba, f.cursor);
    let commands = plr2i_rule_commands(&f);
    assert_eq!(
        commands.iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x92, 8, 8, 8, 0x92, 0x11]
    );
    assert_eq!(plr2i_located(&commands[4]), f.cursor);
}

#[test]
fn plr2i_b2_partial_block_contradicts_proved_eod() {
    let mut f = plr2a2a_fixture("eod-here");
    {
        let mut w = f.world.lock().unwrap();
        let tape = w.tapes.get_mut("HAND").unwrap();
        tape.records.truncate(f.cursor as usize);
        tape.torn_read_bytes = Some(127);
    }
    let error = plr2a2a_call(&mut f, false).unwrap_err();
    assert_eq!(
        error.message(),
        "TornTailIneligible: proved EOD at the committed boundary contradicts readable blocks"
    );
}

#[test]
fn plr2i_c_nothing_readable() {
    let mut f = plr2a2a_fixture("empty");
    let i = plr2a2a_call(&mut f, false).unwrap().inspection.unwrap();
    assert_eq!(i.shape, crate::pb::TornTailShape::NothingReadable as i32);
    assert_eq!(i.blocks_read, 0);
    assert_eq!(i.failing_lba, f.cursor);
    assert_eq!(
        plr2i_rule_commands(&f)
            .iter()
            .map(|c| c[0])
            .collect::<Vec<_>>(),
        [0x92, 8, 8, 8]
    );
}

#[test]
fn plr2i_d_named_and_empty_ending() {
    for case in ["named", "first-cut"] {
        let mut f = plr2a2a_fixture(case);
        let i = plr2a2a_call(&mut f, false).unwrap().inspection.unwrap();
        plr2i_assert_wire(&i);
        assert_eq!(i.head, format!("matches object {PLR2A2A_ID}"));
        let mut names = vec![format!("object {PLR2A2A_ID}")];
        if case == "first-cut" {
            names.push(format!("object {PLR2A2A_SECOND}"));
        }
        assert_eq!(i.named_files, names);
    }
    let mut f = plr2a2a_fixture("ended-empty");
    assert_eq!(plr2a2a_call(&mut f,false).unwrap_err().message(),format!("TornTailIneligible: the session ended at LBA {} naming no files after it, as happens after a restore from an older copy of the state; supersede-tail cannot repair it. The tape stays readable and closed for writing. Keep it so, withdraw it with rem tape retire, or start the service from a newer copy of the state directory.",f.cursor));
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .missing_eod_sense = None;
    assert_eq!(
        plr2a2a_call(&mut f, false).unwrap_err().message(),
        "no foreign tail requires superseding"
    );
}

/// A catalogue row starting exactly at C contradicts the native committed boundary.
#[test]
fn plr2i_d_catalogue_at_boundary() {
    plr2i_catalogue_boundary_refusal(0);
}

/// A catalogue row starting beyond C must name that same placement contradiction.
#[test]
fn plr2i_d_catalogue_past_boundary() {
    plr2i_catalogue_boundary_refusal(1);
}

/// Inject contradictory catalogue geometry while leaving native C and damaged media unchanged.
fn plr2i_catalogue_boundary_refusal(offset: u64) {
    let mut f = plr2a2a_fixture("empty");
    let files = f.state.catalog().list_tape_files(&UUID).unwrap();
    let last = files.last().unwrap();
    let number = last.tape_file_number + 1;
    let conn = rusqlite::Connection::open(&f.state.paths().sqlite_path).unwrap();
    // To place the extra row past C, extend its catalogue predecessor by one
    // position. The native commit and the actual saved stretch stay unchanged.
    conn.execute(
        "update tape_files set block_count = ?3 where tape_uuid = ?1 and tape_file_number = ?2",
        rusqlite::params![
            UUID.as_slice(),
            last.tape_file_number.to_be_bytes().as_slice(),
            (last.block_count + offset).to_be_bytes().as_slice(),
        ],
    )
    .unwrap();
    conn.execute(
        "insert into tape_files(tape_uuid, tape_file_number, kind, block_count) values(?1, ?2, 'object', ?3)",
        rusqlite::params![UUID.as_slice(), number.to_be_bytes().as_slice(), 1u64.to_be_bytes().as_slice()],
    )
    .unwrap();
    let files = f.state.catalog().list_tape_files(&UUID).unwrap();
    assert_eq!(
        files[..files.len() - 1]
            .iter()
            .map(|file| file.block_count + 1)
            .sum::<u64>(),
        f.cursor + offset
    );
    let error = plr2a2a_call(&mut f, false).unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        format!("TornTailIneligible: catalogue records file {number} at or after the committed boundary LBA {}", f.cursor)
    );
}

/// A successful SPACE with current key-0 sense must retain the drive's answer.
#[test]
fn plr2i_j_space_boundary_sense() {
    let mut f = plr2a2a_fixture("open");
    let error =
        plr2a2a_call_with_fault(&mut f, false, Arc::new(Mutex::new(Some(0xfd)))).unwrap_err();
    assert_eq!(
        plr2i_rule_commands(&f)
            .iter()
            .map(|c| c[0])
            .collect::<Vec<_>>(),
        [0x92, 8, 8, 8, 0x11, 0x34]
    );
    let commands = f.commands.lock().unwrap();
    assert_eq!(commands[commands.len() - 2][0], 0x11);
    assert_eq!(
        commands.last().unwrap()[0],
        0x34,
        "SPACE's successful stop reads position inline"
    );
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        format!(
            "TornTailUnclassified: SPACE at LBA {} answered 00/00/02; nothing was written.",
            f.cursor
        )
    );
}

/// Malformed catalogue evidence fails its lookup before P11 judges placement.
#[test]
fn plr2i_d_catalogue_lookup_names_boundary() {
    let mut f = plr2a2a_fixture("empty");
    let conn = rusqlite::Connection::open(&f.state.paths().sqlite_path).unwrap();
    conn.execute(
        "update tape_files set canonical_metadata_hash = ?2, canonical_metadata_hash_algorithm = null where tape_uuid = ?1",
        rusqlite::params![UUID.as_slice(), vec![0u8; 32]],
    )
    .unwrap();
    let lookup = f
        .state
        .catalog()
        .list_tape_files(&UUID)
        .unwrap_err()
        .to_string();
    let error = plr2a2a_call(&mut f, false).unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        format!(
            "TornTailIneligible: catalogue file lookup failed before LBA {}: {lookup}",
            f.cursor
        )
    );
}

#[test]
fn plr2i_e_saved_stretch_refusals() {
    for (offset, sense, name) in [
        (2, (3, 0x11, 0), "TornTailDamagedStretch:"),
        (1, (3, 0x11, 0), "TornTailDamagedStretch:"),
        (2, (6, 0x29, 0), "TornTailUnclassified:"),
    ] {
        let mut f = plr2a2a_fixture("open");
        f.world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .read_sense_at = Some((f.cursor - offset, sense));
        let e = plr2a2a_call(&mut f, false).unwrap_err();
        assert_eq!(e.code(), tonic::Code::FailedPrecondition);
        assert!(e.message().starts_with(name), "{e}");
        if offset == 2 && sense.0 == 3 {
            assert!(
                e.message()
                    .contains(&format!("the saved block at LBA {}", f.cursor - 2)),
                "{e}"
            );
        }
        assert!(
            e.message().contains(&format!("LBA {}", f.cursor - offset)),
            "{e}"
        );
        assert!(
            e.message()
                .contains(if sense.0 == 6 { "06/29/00" } else { "03/11/00" }),
            "{e}"
        );
        let commands = plr2i_rule_commands(&f);
        assert_eq!(
            commands.iter().map(|c| c[0]).collect::<Vec<_>>(),
            if offset == 2 {
                vec![0x92, 8]
            } else {
                vec![0x92, 8, 8]
            }
        );
        assert_eq!(f.commands.lock().unwrap().last().unwrap()[0], 8);
    }
}

#[test]
fn plr2i_f_foreign_bootstrap_and_missing_committed_mark() {
    let mut f = plr2a2a_fixture("open");
    {
        let mut w = f.world.lock().unwrap();
        let tape = w.tapes.get_mut("HAND").unwrap();
        tape.records[f.cursor as usize] = tape.records[0].clone();
    }
    assert_eq!(
        plr2a2a_call(&mut f, false).unwrap_err().message(),
        "TornTailForeignHead: bootstrap header at the committed boundary"
    );
    let mut f = plr2a2a_fixture("open");
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .records[f.cursor as usize - 1] = Record::Block(vec![0; BLOCK as usize]);
    let e = plr2a2a_call(&mut f, false).unwrap_err();
    assert!(e.message().starts_with("TornTailIneligible:"), "{e}");
    assert!(e.message().contains("committed filemark"), "{e}");
    assert!(
        e.message().contains(&format!("LBA {}", f.cursor - 1)),
        "{e}"
    );
}

#[test]
fn plr2i_g_near_bootstrap() {
    // Reset even if an assertion fails, so the override never escapes this test.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::write_owner::tests::PLR2I_PRODUCTION_STRETCH.set(false);
        }
    }
    crate::write_owner::tests::PLR2I_PRODUCTION_STRETCH.set(true);
    let _reset = Reset;
    let mut f = plr2a2a_fixture("empty");
    let result = plr2a2a_call(&mut f, false);
    assert!(
        result
            .as_ref()
            .is_err_and(|e| e.message().starts_with("TornTailNearBootstrap:")),
        "expected TornTailNearBootstrap refusal: {result:?}"
    );
    let e = result.unwrap_err();
    let (positions, bytes) = crate::write_owner::tests::PRODUCTION_STRETCH;
    let count = positions.max(bytes.div_ceil(u64::from(BLOCK)));
    assert!(
        e.message().contains(&format!("first {count} positions")),
        "{e}"
    );
    let commands = plr2i_rule_commands(&f);
    assert_eq!(commands.iter().map(|c| c[0]).collect::<Vec<_>>(), [0x92, 8]);
    assert_eq!(plr2i_located(&commands[0]), f.cursor);
    f.commands.lock().unwrap().clear();
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .missing_eod_sense = None;
    assert_eq!(
        plr2a2a_call(&mut f, false).unwrap_err().message(),
        "no foreign tail requires superseding"
    );
    // The second call hands off after its LOCATE/READ at C; pin the base
    // admission suffix too, including its own explicit position observations.
    let commands = plr2i_after_preparation(&f);
    assert_eq!(
        commands.iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x92, 0x34, 8, 0x92, 0x34, 8, 0x34, 8, 0x92, 0x34, 8, 0x34]
    );
    assert_eq!(plr2i_located(&commands[0]), f.cursor);
    assert_eq!(
        commands[2][0], 8,
        "the rule READ follows LOCATE C's inline position"
    );

    let mut f = plr2a2a_fixture("production-stretch");
    let inspection = plr2a2a_call(&mut f, false).unwrap().inspection.unwrap();
    let stretch = inspection.stretch.unwrap();
    assert_eq!(stretch.position_count, Some(count));
    assert_eq!(stretch.first_position, Some(f.cursor - count));
    let commands = plr2i_rule_commands(&f);
    assert_eq!(plr2i_located(&commands[0]), f.cursor - count);
    assert_eq!(commands.len() as u64, count + 2);
    assert!(commands[1..].iter().all(|c| c[0] == 8));
}

#[test]
fn plr2i_h_no_committed_file() {
    let root = tempfile::tempdir().unwrap();
    let mut state = state(root.path());
    let world = world();
    world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .records
        .truncate(1);
    let mut mount = backend(&mut state, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, _reopen) = own_mount!(mount, mounted, state);
    let start = world.lock().unwrap().command_log.len();
    let r = actor.supersede_tail(crate::pb::SupersedeTailRequest {
        repair: None,
        tape_uuid: UUID.to_vec(),
        ack_tape_uuid: UUID.to_vec(),
        confirm_supersede: None,
        expected_found: vec![],
        observed_tape_log_sequence: None,
    });
    assert_eq!(
        world.lock().unwrap().command_log[start..]
            .iter()
            .map(|c| c.opcode)
            .collect::<Vec<_>>(),
        [
            1, 146, 52, 8, 0, 1, 146, 52, 8, 1, 5, 26, 21, 5, 26, 1, 146, 52, 8, 5, 26, 21, 5, 26,
            1, 146, 52, 8, 8, 146, 52
        ]
    );
    assert!(r.unwrap().inspection.is_none());
    actor.finish().unwrap();
}

#[test]
fn plr2i_i_crossed_filemark() {
    let mut f = plr2a2a_fixture("second-cut");
    assert_eq!(
        plr2a2a_call(&mut f, false).unwrap_err().message(),
        PLR2I_COMPLETE_FILE
    );
}

#[test]
fn plr2i_j_timeout_unclassified() {
    let mut f = plr2a2a_fixture("empty");
    {
        let mut w = f.world.lock().unwrap();
        let tape = w.tapes.get_mut("HAND").unwrap();
        tape.missing_eod_sense = None;
        tape.short_erased_end = Some(f.cursor as usize);
        w.drive_states
            .get_mut(&BAY)
            .unwrap()
            .measured_timings
            .read_at_short_erased_end_ms = 3_700_000;
    }
    assert_eq!(plr2a2a_call(&mut f,false).unwrap_err().message(),format!("TornTailUnclassified: READ at LBA {} answered no answer within its time limit; nothing was written.",f.cursor));
}

#[test]
fn plr2i_k_each_call_reads_afresh() {
    let mut f = plr2a2a_fixture("open");
    for _ in 0..2 {
        f.commands.lock().unwrap().clear();
        let i = plr2a2a_call(&mut f, false).unwrap().inspection.unwrap();
        plr2i_assert_wire(&i);
        let commands = plr2i_rule_commands(&f);
        assert_eq!(plr2i_located(&commands[0]), f.cursor - 2);
        assert_eq!(
            commands.iter().map(|c| c[0]).collect::<Vec<_>>(),
            [0x92, 8, 8, 8, 0x11]
        );
    }
}

/// Capture the native prefix of a real parity write before the actor closes its epoch.
fn plr2i_parity() -> Plr2a2aFixture {
    use remanence_state::authority::TapeAuthorityView;
    let root = tempfile::tempdir().unwrap();
    let world = world();
    let parity = crate::ParityConfig::Scheme(plr2i_scheme());
    set_rollback_bootstrap(&world, parity.clone());
    let mut source = state_with_parity(&root.path().join("writer"), true, parity.clone());
    let journal = source.paths().journal_dir.join("tapes");
    let file = format!("{}.remtape", uuid::Uuid::from_bytes(UUID).simple());
    let mut mount = backend(&mut source, &world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, _reopen) = own_mount!(mount, mounted, source);
    actor
        .write_checkpointed(request(root.path(), "PLR-prime"))
        .unwrap();
    let prefix = std::fs::read(journal.join(&file)).unwrap();
    let world = Arc::new(Mutex::new(world.lock().unwrap().clone()));
    let keep = world.lock().unwrap().tapes["HAND"].records.len();
    actor.finish().unwrap();
    let state = state_with_parity(root.path(), true, parity);
    let tapes = state.paths().journal_dir.join("tapes");
    std::fs::create_dir_all(&tapes).unwrap();
    std::fs::write(tapes.join(file), prefix).unwrap();
    let snapshot = remanence_state::TapeAuthority::open(tapes, UUID, &state.paths().sqlite_path)
        .unwrap()
        .freeze()
        .unwrap();
    let summary = snapshot.tape_summary();
    assert!(summary.open_session.is_some());
    assert!(summary.closeout_due());
    let cursor = summary.cursor.lba;
    assert_eq!(cursor, keep as u64);
    let sequence = snapshot.log_reference().0;
    state.library_runtime().refresh_native(&snapshot).unwrap();
    state.library_runtime().catch_up().unwrap();
    {
        let mut w = world.lock().unwrap();
        w.drive_states.get_mut(&BAY).unwrap().profile =
            remanence_chaos::model::DriveProfile::MeasuredHpLto6;
        w.power_cut_during_write(BAY, keep).unwrap();
    }
    Plr2a2aFixture {
        root,
        world,
        state,
        cursor,
        sequence,
        acknowledged_sequence: None,
        commands: Arc::new(Mutex::new(Vec::new())),
    }
}

/// Produce block zero and the exact identity the session log binds to it.
fn plr2i_sidecar() -> (Vec<u8>, remanence_state::tape_log::TailIdentity) {
    use crate::append_admission::{TornTailHead, TornTailIdentity};
    let scheme = plr2i_scheme();
    let encoded = remanence_parity::encode_sidecar_tape_file(
        &remanence_parity::SidecarDescriptor {
            tape_uuid: UUID,
            epoch_id: 0,
            k: scheme.data_blocks_per_stripe,
            m: scheme.parity_blocks_per_stripe,
            stripes_per_epoch: 1,
            block_size: BLOCK,
            protected_ordinal_start: 0,
            protected_ordinal_end_exclusive: 3,
        },
        &vec![vec![0x33; BLOCK as usize]; scheme.parity_blocks_per_stripe as usize],
        vec![0; 3],
    )
    .unwrap();
    let identity =
        remanence_state::tape_log::TailIdentity::Sidecar(encoded.header.canonical_metadata_hash);
    let mut head = TornTailHead {
        blocks: vec![encoded.blocks[0].clone()],
        kind: None,
        bootstrap_magic: None,
        identity: TornTailIdentity::Undecided,
    };
    head.observe_open(&UUID, BLOCK);
    assert_eq!(
        head.kind,
        Some(remanence_parity::TapeFileKind::ParitySidecar)
    );
    head.observe_named(&UUID, BLOCK, &identity);
    assert!(matches!(head.identity, TornTailIdentity::Matches));
    (head.blocks.remove(0), identity)
}

/// End the existing session at its actual cursor without changing the model.
fn plr2i_end(
    f: &mut Plr2a2aFixture,
    named: Option<remanence_state::tape_log::TailIdentity>,
    due: bool,
    citation: Option<u64>,
    proved: bool,
) {
    use remanence_state::{
        authority::TapeAuthorityView,
        tape_log::{SessionEndReason, TailFile, TailFilemark},
    };
    let authority = remanence_state::TapeAuthority::open(
        f.state.paths().journal_dir.join("tapes"),
        UUID,
        &f.state.paths().sqlite_path,
    )
    .unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    let snapshot = lease.freeze().unwrap();
    let summary = snapshot.tape_summary();
    let session = summary.open_session.as_ref().unwrap().session_id;
    let count = u64::from(named.is_some());
    lease
        .end_session(
            session,
            "2026-12-14T12:00:00Z".into(),
            if citation.is_some() {
                SessionEndReason::CrashRecovered
            } else if count > 0 {
                SessionEndReason::DriveError
            } else {
                SessionEndReason::CleanClose
            },
            citation,
            named.into_iter().map(|identity| {
                Ok(TailFile {
                    tape_file_number: summary.next_file,
                    identity,
                    known_blocks: 1,
                    unknown_blocks: 1,
                    filemark: TailFilemark::Absent,
                    synchronized_blocks: 0,
                    synchronized_filemark: false,
                })
            }),
        )
        .unwrap();
    if proved {
        lease.record_session_tail_eod(f.cursor).unwrap();
    }
    let snapshot = lease.freeze().unwrap();
    let summary = snapshot.tape_summary();
    assert_eq!(summary.closeout_due(), due);
    assert!(summary.open_session.is_none());
    let end = summary.last_session_end.as_ref().unwrap();
    assert_eq!((end.cursor.partition, end.cursor.lba), (0, f.cursor));
    assert_eq!(end.tail_file_count, count);
    assert_eq!(end.crash_ack_audit_sequence, citation);
    assert_eq!(end.proved_eod, proved.then_some(f.cursor));
    f.sequence = snapshot.log_reference().0;
    let rt = f.state.library_runtime();
    rt.refresh_native(&snapshot).unwrap();
    rt.catch_up().unwrap();
}

/// Acknowledge the empty preview at the open session's native log position.
fn plr2i_ack(f: &Plr2a2aFixture) -> u64 {
    use remanence_state::{authority::TapeAuthorityView, library_log as lib};
    use sha2::{Digest, Sha256};
    let snapshot = remanence_state::TapeAuthority::open(
        f.state.paths().journal_dir.join("tapes"),
        UUID,
        &f.state.paths().sqlite_path,
    )
    .unwrap()
    .freeze()
    .unwrap();
    let session = snapshot
        .tape_summary()
        .open_session
        .as_ref()
        .unwrap()
        .session_id;
    let rt = f.state.library_runtime();
    let at = rt.native_reference(&snapshot).unwrap();
    let receipt = rt
        .append(|a, v| {
            a.supersede_tail(
                lib::SupersedeTail {
                    at: at.clone(),
                    operation: None,
                    session_id: Some(session),
                    preview_digest: Some(Sha256::digest([]).into()),
                    tail_file_count: 0,
                },
                AuditActor::System,
                SourceLayer::Layer5,
                v,
            )
        })
        .unwrap();
    assert_eq!(
        rt.supersede_for_session(at.tape, session)
            .unwrap()
            .unwrap()
            .at
            .sequence,
        f.sequence
    );
    receipt.sequence
}
fn plr2i_scheme() -> remanence_parity::ParityScheme {
    remanence_parity::ParityScheme {
        data_blocks_per_stripe: 8,
        parity_blocks_per_stripe: 2,
        stripes_per_neighborhood: 1,
        ..remanence_parity::default_scheme()
    }
}

/// Keep exactly one new record at C when power fails.
fn plr2i_at_boundary(f: &Plr2a2aFixture, record: Record) {
    let mut w = f.world.lock().unwrap();
    let tape = w.tapes.get_mut("HAND").unwrap();
    assert_eq!(tape.records.len() as u64, f.cursor);
    tape.records.push(record);
    let keep = tape.records.len();
    w.power_cut_during_write(BAY, keep).unwrap();
}

fn plr2i_whole_end(f: &Plr2a2aFixture) {
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .missing_eod_sense = None;
}

fn plr2i_until_boundary(f: &Plr2a2aFixture) {
    let commands = plr2i_rule_commands(f);
    assert_eq!(
        commands.iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x92, 8, 8, 8]
    );
    assert_eq!(plr2i_located(&commands[0]), f.cursor - 2);
}

#[test]
fn plr2i_o1_open_closeout_sidecar() {
    let mut f = plr2i_parity();
    plr2i_at_boundary(&f, Record::Block(plr2i_sidecar().0));
    let i = plr2a2a_call(&mut f, false).unwrap().inspection.unwrap();
    assert_eq!(i.shape, crate::pb::TornTailShape::CloseoutSidecar as i32);
    assert_eq!(i.path, crate::pb::SupersedePath::Repair as i32);
    assert_eq!(i.head, "parity-sidecar");
    assert_eq!(i.site, "inspection");
    assert_eq!(i.blocks_read, 1);
    assert_eq!(i.failing_lba, f.cursor);
    assert!(i.read_sense.is_empty());
    assert_eq!(
        (i.accounted_bytes, i.host_bytes),
        (Some(u64::from(BLOCK)), Some(u64::from(BLOCK)))
    );
    let commands = plr2i_rule_commands(&f);
    assert_eq!(
        commands.iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x92, 8, 8, 8, 0x11]
    );
    assert_eq!(plr2i_located(&commands[0]), f.cursor - 2);
    assert_eq!(commands[4][1] & 7, 1);
    assert_eq!(&commands[4][2..5], &[0, 0, 1]);
}

fn plr2i_foreign_sidecar(mut f: Plr2a2aFixture, block: Vec<u8>) {
    plr2i_at_boundary(&f, Record::Block(block));
    let error = plr2a2a_call(&mut f, false).unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        "TornTailForeignHead: parity sidecar at the committed boundary"
    );
    plr2i_until_boundary(&f);
}

#[test]
fn plr2i_o2_open_no_closeout() {
    plr2i_foreign_sidecar(plr2a2a_fixture("empty"), plr2i_sidecar().0);
}

#[test]
fn plr2i_o3_named_matching_sidecar() {
    let mut f = plr2i_parity();
    let (block, id) = plr2i_sidecar();
    plr2i_end(&mut f, Some(id), true, None, false);
    plr2i_foreign_sidecar(f, block);
}

#[test]
fn plr2i_o4_named_object_before_sidecar() {
    let mut f = plr2i_parity();
    plr2i_end(
        &mut f,
        Some(remanence_state::tape_log::TailIdentity::Object(
            PLR2A2A_ID.into(),
        )),
        true,
        None,
        false,
    );
    plr2i_foreign_sidecar(f, plr2i_sidecar().0);
}

#[test]
fn plr2i_o5_ended_empty_no_closeout() {
    let mut f = plr2a2a_fixture("empty");
    plr2i_end(&mut f, None, false, None, false);
    plr2i_foreign_sidecar(f, plr2i_sidecar().0);
}

/// An empty ending owing closeout gives priority to the log over all heads.
fn plr2i_interrupted(record: Record) {
    let mut f = plr2i_parity();
    plr2i_end(&mut f, None, true, None, false);
    plr2i_at_boundary(&f, record);
    let error = plr2a2a_call(&mut f, false).unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(),format!("TornTailInterruptedCloseout: the session ended at LBA {} and its closeout sidecar was cut; this build cannot repair it. Copy the tape's files elsewhere with rem tape restore --scan (on a drive outside a library), or wait for a build that can repair it.",f.cursor));
    plr2i_until_boundary(&f);
}

#[test]
fn plr2i_p1_closeout_whole_block() {
    plr2i_interrupted(Record::Block(vec![0x42; BLOCK as usize]));
}
#[test]
fn plr2i_p2_closeout_filemark() {
    plr2i_interrupted(Record::Filemark);
}
#[test]
fn plr2i_p3_closeout_sidecar() {
    plr2i_interrupted(Record::Block(plr2i_sidecar().0));
}
#[test]
fn plr2i_p4_closeout_whole_end() {
    let mut f = plr2i_parity();
    plr2i_end(&mut f, None, true, None, false);
    plr2i_whole_end(&f);
    assert_eq!(
        plr2a2a_call(&mut f, false).unwrap_err().message(),
        "no foreign tail requires superseding"
    );
}

fn plr2i_ack_refusal(mut f: Plr2a2aFixture, sequence: u64) {
    plr2i_whole_end(&f);
    let error = plr2a2a_call(&mut f, false).unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        format!("TornTailAcknowledged: session acknowledged at tape-log sequence {sequence}")
    );
    plr2i_until_boundary(&f);
}

#[test]
fn plr2i_q1_open_ack() {
    let f = plr2a2a_fixture("empty");
    plr2i_ack(&f);
    let sequence = f.sequence;
    plr2i_ack_refusal(f, sequence);
}
#[test]
fn plr2i_q2_uncited_ack() {
    let mut f = plr2a2a_fixture("empty");
    plr2i_ack(&f);
    let sequence = f.sequence;
    plr2i_end(&mut f, None, false, None, false);
    plr2i_ack_refusal(f, sequence);
}
#[test]
fn plr2i_q3_cited_no_proof() {
    let mut f = plr2a2a_fixture("empty");
    let citation = plr2i_ack(&f);
    plr2i_end(&mut f, None, false, Some(citation), false);
    plr2i_whole_end(&f);
    assert_eq!(
        plr2a2a_call(&mut f, false).unwrap_err().message(),
        "no foreign tail requires superseding"
    );
}
#[test]
fn plr2i_q4_proved_no_citation() {
    let mut f = plr2a2a_fixture("empty");
    plr2i_ack(&f);
    plr2i_end(&mut f, None, false, None, true);
    plr2i_whole_end(&f);
    assert_eq!(
        plr2a2a_call(&mut f, false).unwrap_err().message(),
        "no foreign tail requires superseding"
    );
}
#[test]
fn plr2i_q5_no_ack() {
    let mut f = plr2a2a_fixture("empty");
    plr2i_whole_end(&f);
    assert_eq!(
        plr2a2a_call(&mut f, false).unwrap_err().message(),
        "no foreign tail requires superseding"
    );
}

/// The same acknowledgement must leave either crossed mark to admission.
fn plr2i_crossed_mark(case: &str) {
    let mut f = plr2a2a_fixture(case);
    plr2i_ack(&f);
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .records
        .push(Record::Filemark);
    plr2i_whole_end(&f);
    let error = plr2a2a_call(&mut f, false).unwrap_err();
    assert_eq!(error.message(),"physical append admission refused: crash suffix contains a delimited file without a session-tail identity; restore consistent tape state");
}
#[test]
fn plr2i_q6a_read_crossed_mark() {
    plr2i_crossed_mark("empty");
}
#[test]
fn plr2i_q6b_space_crossed_mark() {
    plr2i_crossed_mark("open");
}

const PLR2I_COPY: [u8; 16] = [0x41; 16];
const PLR2I_TIME: &str = "2026-11-28T15:00:00Z";

fn plr2i_provision(f: &mut Plr2a2aFixture, uuid: [u8; 16], label: &str) {
    f.state
        .provision_tape_with_media(
            remanence_state::ProvisionTapeInput {
                tape_uuid: uuid,
                voltag: label.into(),
                block_size: BLOCK,
                parity: crate::ParityConfig::None,
                force: false,
            },
            remanence_state::LabelProvenance::Operator,
            Some(remanence_state::MediaObservation {
                generation: LtoGen::Lto9,
                source: GenerationSource::Operator,
            }),
        )
        .unwrap();
}

fn plr2i_id(f: &Plr2a2aFixture) -> String {
    f.state
        .catalog()
        .list_tape_files(&UUID)
        .unwrap()
        .into_iter()
        .find_map(|file| file.object_id)
        .unwrap()
}

fn plr2i_instance(f: &Plr2a2aFixture, uuid: [u8; 16], status: &str, verdict: i32) {
    let conn = rusqlite::Connection::open(&f.state.paths().sqlite_path).unwrap();
    conn.execute(
        "insert into object_instances(object_id, tape_uuid, tape_file_number, status)
         values(?1, ?2, X'0000000000000002', ?3)",
        rusqlite::params![plr2i_id(f), uuid, status],
    )
    .unwrap();
    if uuid != UUID {
        let updated = conn
            .execute(
                "update tapes set last_verified_at_utc=?2, last_verification_state=?3
             where tape_uuid=?1",
                rusqlite::params![uuid, PLR2I_TIME, verdict],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }
}

fn plr2i_fence(f: &Plr2a2aFixture) {
    use remanence_state::library_log as lib;
    let rt = f.state.library_runtime();
    rt.append(|a, v| {
        a.fence_raised(
            lib::FenceRaised {
                kind: lib::FenceKind::Write,
                scope: lib::FenceScope::Tape(rt.tape_state(PLR2I_COPY).unwrap().tape),
                cause: lib::FenceCause::TransferError,
                evidence: None,
                at: None,
                operation: None,
                detail: lib::Bounded(vec![]),
            },
            AuditActor::System,
            SourceLayer::Layer4,
            v,
        )
    })
    .unwrap();
}

/// Leave only the other tape's projection behind its native prefix.
fn plr2i_lag(f: &Plr2a2aFixture) {
    use remanence_state::authority::TapeAuthorityView;
    let authority = remanence_state::TapeAuthority::open(
        f.state.paths().journal_dir.join("tapes"),
        PLR2I_COPY,
        &f.state.paths().sqlite_path,
    )
    .unwrap();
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
    let rt = f.state.library_runtime();
    rt.refresh_native(&lease.freeze().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&f.state.paths().sqlite_path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER fail_copy BEFORE INSERT ON tape_projection_sources
         WHEN NEW.tape_uuid = X'{}' BEGIN SELECT RAISE(ABORT, 'lagging copy'); END;",
        uuid::Uuid::from_bytes(PLR2I_COPY).simple()
    ))
    .unwrap();
    rt.catch_up().unwrap();
    assert!(rt
        .projection_lag(PLR2I_COPY)
        .unwrap()
        .contains("lagging copy"));
}

/// Retain only the projected prefix after a verdict refers to a later group.
fn plr2i_contradiction(mut f: Plr2a2aFixture) -> Plr2a2aFixture {
    use remanence_state::{authority::TapeAuthorityView, library_log as lib};
    let paths = f.state.paths().clone();
    let config = f.state.config().clone();
    let tapes = paths.journal_dir.join("tapes");
    let native = tapes.join(format!(
        "{}.remtape",
        uuid::Uuid::from_bytes(PLR2I_COPY).simple()
    ));
    let retained = {
        let authority =
            remanence_state::TapeAuthority::open(tapes, PLR2I_COPY, &paths.sqlite_path).unwrap();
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
        let rt = f.state.library_runtime();
        rt.refresh_native(&lease.freeze().unwrap()).unwrap();
        rt.catch_up().unwrap();
        let retained = std::fs::read(&native).unwrap();
        lease
            .open_session(
                [0xad; 16],
                "2026-11-23T00:00:00Z".into(),
                remanence_state::tape_log::SessionDrive {
                    serial: SERIAL.into(),
                    vendor: None,
                    product: None,
                    endpoint: lib::DriveKey::Standalone(lib::Standalone {
                        drive_serial: SERIAL.into(),
                    }),
                    drive_uuid: None,
                },
            )
            .unwrap();
        let later = lease.freeze().unwrap();
        rt.refresh_native(&later).unwrap();
        let at = rt.native_reference(&later).unwrap();
        rt.append(|a, v| {
            a.verification_verdict(
                lib::VerificationVerdict {
                    tape: at.tape,
                    at: Some(at),
                    outcome: lib::VerificationOutcome::VerifiedComplete,
                    operation: [0x61; 16],
                    damaged: lib::Bounded(vec![]),
                    unprotected: None,
                    modes: 1,
                    edition_digest: None,
                    progress: None,
                },
                AuditActor::System,
                SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
        retained
    };
    drop(f.state);
    std::fs::write(&native, retained).unwrap();
    f.state = StateHandle::open_with_config(paths, config).unwrap();
    let rt = f.state.library_runtime();
    for fence in f
        .state
        .catalog()
        .tape_io_matching_fences(Some(&PLR2I_COPY), None, None)
        .unwrap()
    {
        let n = fence
            .quarantine_id
            .strip_prefix("library:")
            .unwrap()
            .parse()
            .unwrap();
        rt.append(|a, v| {
            a.fence_released(
                lib::FenceReleased {
                    fence: n,
                    evidence: "isolate copy contradiction".into(),
                    forced: false,
                    detail: lib::Bounded(vec![]),
                },
                AuditActor::System,
                SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
    }
    assert!(rt.contradicted(PLR2I_COPY));
    f
}

/// Inspect through the service, keeping its no-write and native-byte assertions.
fn plr2i_stretch_file(f: &mut Plr2a2aFixture) -> crate::pb::TornTailStretchFile {
    let i = plr2a2a_call(f, false).unwrap().inspection.unwrap();
    plr2i_assert_wire(&i);
    i.stretch.unwrap().files.remove(0)
}

fn plr2i_catalogue_file(kind: &str, id: Option<&str>) -> crate::pb::TornTailStretchFile {
    let mut f = plr2a2a_fixture("open");
    let conn = rusqlite::Connection::open(&f.state.paths().sqlite_path).unwrap();
    assert_eq!(
        conn.execute(
            "update tape_files set kind=?1, object_id=?2 where object_id=?3",
            rusqlite::params![kind, id, plr2i_id(&f)]
        )
        .unwrap(),
        1
    );
    let i = plr2a2a_call(&mut f, false).unwrap().inspection.unwrap();
    let mut files = i.stretch.unwrap().files;
    assert_eq!(files.len(), 1);
    files.remove(0)
}

fn plr2i_condition(
    file: &crate::pb::TornTailStretchFile,
    expected: crate::pb::TornTailCondition,
    tape: Option<&str>,
    time: Option<&str>,
) {
    assert_eq!(file.condition, expected as i32, "{file:?}");
    assert_eq!(file.copy_tape.as_deref(), tape);
    assert_eq!(file.copy_verified_at.as_deref(), time);
}

#[test]
fn plr2i_r1_parity() {
    for kind in ["parity_sidecar", "parity_map"] {
        let file = plr2i_catalogue_file(kind, None);
        assert_eq!(file.name, format!("{kind} file 1"));
        plr2i_condition(&file, crate::pb::TornTailCondition::Parity, None, None);
    }
}

#[test]
fn plr2i_r2_terminal_file() {
    let file = plr2i_catalogue_file("tape_index_replica", None);
    assert_eq!(file.name, "tape_index_replica file 1");
    plr2i_condition(&file, crate::pb::TornTailCondition::NotCovered, None, None);
}

/// Each rejection case starts with a qualifying second tape and varies one fact.
fn plr2i_with_copy(status: &str, verdict: i32) -> Plr2a2aFixture {
    let mut f = plr2a2a_fixture("open");
    plr2i_provision(&mut f, PLR2I_COPY, "COPY");
    plr2i_instance(&f, PLR2I_COPY, status, verdict);
    f
}
fn plr2i_statement(f: &mut Plr2a2aFixture) {
    let file = plr2i_stretch_file(f);
    assert_eq!(file.name, format!("object {}", plr2i_id(f)));
    plr2i_condition(
        &file,
        crate::pb::TornTailCondition::StatementNeeded,
        None,
        None,
    );
}

#[test]
fn plr2i_r3_complete_copy() {
    let mut f = plr2i_with_copy("committed", 2);
    plr2i_condition(
        &plr2i_stretch_file(&mut f),
        crate::pb::TornTailCondition::CopyElsewhere,
        Some("COPY"),
        Some(PLR2I_TIME),
    );
}

#[test]
fn plr2i_r3b_degraded_copy() {
    let mut f = plr2i_with_copy("committed", 3);
    plr2i_condition(
        &plr2i_stretch_file(&mut f),
        crate::pb::TornTailCondition::CopyElsewhere,
        Some("COPY"),
        None,
    );
}

#[test]
fn plr2i_r4_only_object() {
    plr2i_statement(&mut plr2a2a_fixture("open"));
    plr2i_condition(
        &plr2i_catalogue_file("object", None),
        crate::pb::TornTailCondition::StatementNeeded,
        None,
        None,
    );
}

#[test]
fn plr2i_r5_same_tape() {
    let mut f = plr2a2a_fixture("open");
    plr2i_instance(&f, UUID, "committed", 2);
    assert_eq!(
        f.state
            .catalog()
            .find_native_object_instances(&plr2i_id(&f))
            .unwrap()
            .len(),
        2
    );
    plr2i_statement(&mut f);
}

#[test]
fn plr2i_r6_missing_copy() {
    plr2i_statement(&mut plr2i_with_copy("missing", 2));
}

#[test]
fn plr2i_r7_retired_copy() {
    let mut f = plr2i_with_copy("committed", 2);
    f.state
        .retire_tape(remanence_state::RetireTapeInput {
            tape_uuid: PLR2I_COPY,
            reason: "retire copy".into(),
        })
        .unwrap();
    assert!(
        f.state
            .library_runtime()
            .tape_state(PLR2I_COPY)
            .unwrap()
            .retired
    );
    plr2i_statement(&mut f);
    let rows = f
        .state
        .catalog()
        .find_native_object_instances(&plr2i_id(&f))
        .unwrap();
    assert_eq!(
        rows.iter()
            .find(|row| row.tape_uuid == PLR2I_COPY)
            .unwrap()
            .status,
        "missing"
    );
}

#[test]
fn plr2i_r8_fenced_copy() {
    let mut f = plr2i_with_copy("committed", 2);
    plr2i_fence(&f);
    assert!(!f
        .state
        .catalog()
        .tape_io_matching_fences(Some(&PLR2I_COPY), None, None)
        .unwrap()
        .is_empty());
    plr2i_statement(&mut f);
}

#[test]
fn plr2i_r9_catalogue_order() {
    let mut f = plr2i_with_copy("committed", 2);
    let first = [0x31; 16];
    plr2i_provision(&mut f, first, "FIRST");
    plr2i_instance(&f, first, "committed", 3);
    plr2i_condition(
        &plr2i_stretch_file(&mut f),
        crate::pb::TornTailCondition::CopyElsewhere,
        Some("FIRST"),
        None,
    );
}

#[test]
fn plr2i_r10_recovery_required() {
    plr2i_statement(&mut plr2i_with_copy("committed", 4));
}
#[test]
fn plr2i_r11_contradiction_after_release() {
    let mut f = plr2a2a_fixture("open");
    plr2i_provision(&mut f, PLR2I_COPY, "COPY");
    f = plr2i_contradiction(f);
    plr2i_instance(&f, PLR2I_COPY, "committed", 2);
    plr2i_statement(&mut f);
    assert!(f.state.library_runtime().contradicted(PLR2I_COPY));
    assert!(f
        .state
        .library_runtime()
        .projection_lag(PLR2I_COPY)
        .is_none());
    assert!(f
        .state
        .catalog()
        .tape_io_matching_fences(Some(&PLR2I_COPY), None, None)
        .unwrap()
        .is_empty());
}

#[test]
fn plr2i_r12_lagging_copy() {
    let mut f = plr2a2a_fixture("open");
    plr2i_provision(&mut f, PLR2I_COPY, "COPY");
    plr2i_lag(&f);
    plr2i_instance(&f, PLR2I_COPY, "committed", 2);
    plr2i_statement(&mut f);
    assert!(f
        .state
        .library_runtime()
        .projection_lag(PLR2I_COPY)
        .unwrap()
        .contains("lagging copy"));
}

#[test]
fn plr2i_s3_exact_catalogue_identity() {
    let file = plr2i_catalogue_file("object", Some("left\nmiddle\u{2028}right"));
    assert_eq!(file.name, "object left\nmiddle\u{2028}right");
    plr2i_condition(
        &file,
        crate::pb::TornTailCondition::StatementNeeded,
        None,
        None,
    );
}

use crate::write_owner::tests::{
    plr2br_invalid_refusal, plr2bw_assert_guard, plr2bw_damaged_refusal, plr2bw_raise,
    plr2bw_request,
};

/// Keep independent authority and command observations across the move into the owner.
struct Plr2bwMount {
    actor: crate::engine::drive_adapter::MountedDrive,
    world: SharedVirtualWorld,
    commands: Arc<Mutex<Vec<Vec<u8>>>>,
    paths: remanence_state::StatePaths,
    library: remanence_state::library_runtime::LibraryRuntime,
    _root: tempfile::TempDir,
    cursor: u64,
    sequence: u64,
    id: Option<String>,
}

impl Plr2bwMount {
    fn new(f: Plr2a2aFixture) -> Self {
        Self::with_load_hook(f, None)
    }
    fn with_load_hook(f: Plr2a2aFixture, on_load_error: Option<LoadErrorHook>) -> Self {
        Self::with_transport_fault(f, on_load_error, fault())
    }
    fn with_transport_fault(
        f: Plr2a2aFixture,
        on_load_error: Option<LoadErrorHook>,
        injected: Arc<Mutex<Option<u8>>>,
    ) -> Self {
        let Plr2a2aFixture {
            commands,
            root,
            world,
            mut state,
            cursor,
            sequence,
            ..
        } = f;
        let paths = state.paths().clone();
        let library = state.library_runtime();
        let id = state
            .catalog()
            .list_tape_files(&UUID)
            .unwrap()
            .into_iter()
            .find_map(|file| file.object_id);
        let mut transport = model_transport(&world, injected);
        transport.commands = Some(commands.clone());
        transport.on_load_error = on_load_error;
        let mut mount = OperatorMount::with_transport_for_test(
            Path::new(DEVICE),
            &StaticAllowlist::new([SERIAL]),
            Box::new(transport),
            &mut state,
            &root.path().join("locks"),
        )
        .unwrap();
        let mounted = mount.mount(target()).unwrap();
        let (actor, _reopen) = own_mount!(mount, mounted, state);
        Self {
            actor,
            commands,
            world,
            paths,
            library,
            _root: root,
            cursor,
            sequence,
            id,
        }
    }
    fn tags(&self) -> Vec<remanence_state::library_log::Tag> {
        plr2a2a_recovery_tags(&self.paths, self.library.manifest().library_uuid())
    }
    fn call(
        &self,
        request: crate::pb::SupersedeTailRequest,
    ) -> (
        Result<crate::pb::SupersedeTailResponse, tonic::Status>,
        Vec<u8>,
    ) {
        let start = self.world.lock().unwrap().command_log.len();
        let result = self.actor.supersede_tail(request).map_err(|e| e.status);
        let ops = self.world.lock().unwrap().command_log[start..]
            .iter()
            .map(|c| c.opcode)
            .collect::<Vec<_>>();
        assert_eq!(
            ops.iter()
                .filter(|&&op| matches!(op, 0x0a | 0x10 | 0x19))
                .count(),
            0,
            "{ops:?}"
        );
        (result, ops)
    }
}

fn plr2bw_mounted_guard(kind: &str, expected: fn(u64, u64) -> String) {
    let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
    let n = plr2bw_raise(&f.library, UUID, f.cursor, Some(kind), false);
    let before = f.tags();
    for confirm in [false, true] {
        let (reply, ops) = f.call(plr2bw_request(UUID, f.sequence, "HAND", confirm));
        plr2bw_assert_guard(reply, &expected(f.cursor, n), &ops);
        assert_eq!(f.tags(), before);
    }
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_a1_mounted_incomplete() {
    let kind = "repair";
    plr2bw_mounted_guard(kind, plr2br_invalid_refusal);
}
#[test]
fn plr2bw_a2_mounted_damaged() {
    plr2bw_mounted_guard("damaged-filemark", plr2bw_damaged_refusal);
}

#[test]
fn plr2bw_a4_reprove_after_failed_read() {
    let mut f = Plr2bwMount::new(plr2a2a_fixture("empty"));
    let before = f.tags();
    let (preview, first) = f.call(plr2bw_request(UUID, f.sequence, "HAND", false));
    assert_eq!(
        preview.unwrap().inspection.unwrap().shape,
        crate::pb::TornTailShape::NothingReadable as i32
    );
    let (confirmed, second) = f.call(plr2bw_request(UUID, f.sequence, "HAND", true));
    let error = confirmed.unwrap_err();
    assert!(
        error.message().starts_with("SupersedeInspectionOnly:"),
        "{error}"
    );
    for ops in [&first, &second] {
        assert!(ops.starts_with(&[1, 146, 52, 8, 0]), "{ops:?}");
    }
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("HAND")
        .unwrap()
        .records[0] = media([0x82; 16]).records.remove(0);
    let (wrong, ops) = f.call(plr2bw_request(UUID, f.sequence, "HAND", true));
    assert_eq!(ops, [1, 146, 52, 8]);
    let message = wrong.unwrap_err().message().to_owned();
    assert!(
        message.contains(&uuid::Uuid::from_bytes([0x82; 16]).to_string()),
        "{message}"
    );
    assert_eq!(f.tags(), before);
    f.actor.finish().unwrap();
}

/// Plant full structural signatures, including all three blocks for a complete parity map.
fn plr2bw_structural(case: &str) -> (Plr2a2aFixture, &'static str) {
    use remanence_parity::*;
    let f = match case {
        "due" => plr2i_parity(),
        "mismatch" => plr2a2a_fixture("named"),
        "undecided" => plr2a2a_fixture("torn-prefix"),
        _ => plr2a2a_fixture("empty"),
    };
    let mut blocks = encode_parity_map_tape_file(
        &ParityMapPayload {
            tape_uuid: UUID,
            sequence: 1,
            canonical_map_digest: [0; 32],
            writer_version: None,
            write_timestamp: None,
            directory: SidecarEpochDirectory {
                directory_scope_tape_file_count: 1,
                directory_scope_total_data_ordinals: 0,
                directory_scope_highest_protected_ordinal: 0,
                is_final_directory: true,
                entries: vec![],
            },
        },
        BLOCK,
    )
    .unwrap()
    .blocks;
    let (kind, name) = match case {
        "index" | "undecided" | "mismatch" => {
            blocks[0][..8].copy_from_slice(&derive_tape_index_replica_header_magic(&UUID));
            (TapeFileKind::TapeIndexReplica, "tape-index replica")
        }
        "extent" => {
            blocks[0][..8].copy_from_slice(&derive_index_separation_header_magic(&UUID));
            (
                TapeFileKind::IndexSeparationExtent,
                "index separation extent",
            )
        }
        _ => (TapeFileKind::ParityMap, "parity map"),
    };
    assert_eq!(
        scan::classify_tape_file_head(&blocks[0], &UUID, BLOCK, false),
        kind
    );
    {
        let mut w = f.world.lock().unwrap();
        let tape = w.tapes.get_mut("HAND").unwrap();
        if matches!(case, "mismatch" | "undecided") {
            tape.records[f.cursor as usize] = Record::Block(blocks.remove(0));
        } else if case == "complete" {
            tape.records.extend(blocks.into_iter().map(Record::Block));
            tape.records.push(Record::Filemark);
        } else {
            tape.records.push(Record::Block(blocks.remove(0)));
        }
        let keep = tape.records.len();
        w.power_cut_during_write(BAY, keep).unwrap();
    }
    (f, name)
}

async fn plr2bw_heads(case: &str, daemon: bool, confirm: bool) {
    let (f, kind) = plr2bw_structural(case);
    let c = f.cursor;
    let request = plr2bw_request(UUID, f.sequence, "HAND", confirm);
    let (reply, ops) = if daemon {
        let before = plr2a2a_recovery_tags(
            f.state.paths(),
            f.state.library_runtime().manifest().library_uuid(),
        );
        let start = f.world.lock().unwrap().command_log.len();
        let result = crate::write_owner::tests::plr2bw_library_head(
            &f.state,
            f.world.clone(),
            "HAND",
            SERIAL,
            request,
        )
        .await;
        let ops = f.world.lock().unwrap().command_log[start..]
            .iter()
            .map(|c| c.opcode)
            .collect::<Vec<_>>();
        assert_eq!(
            plr2a2a_recovery_tags(
                f.state.paths(),
                f.state.library_runtime().manifest().library_uuid()
            ),
            before
        );
        (result, ops)
    } else {
        let mut f = Plr2bwMount::new(f);
        let before = f.tags();
        let result = f.call(request);
        assert_eq!(f.tags(), before);
        f.actor.finish().unwrap();
        result
    };
    let expected = if case == "mismatch" {
        "TornTailForeignHead:".to_owned()
    } else {
        format!("TornTailStructuralHead: the block at LBA {c} begins a {kind}, a structural component; supersede-tail cannot repair it in this build. The tape stays closed for writing and readable. Copy the tape's files elsewhere, then retire it with rem tape retire.")
    };
    if !confirm || matches!(case, "complete" | "undecided") {
        assert!(
            !ops.contains(&0x11),
            "unexpected SPACE {case} {ops:?} {reply:?}"
        );
    }
    let status = reply.unwrap_err();
    assert!(
        status.message().starts_with(&expected),
        "{case} daemon={daemon} confirm={confirm} {status}"
    );
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert!(!ops.contains(&0x11), "unexpected SPACE {case} {ops:?}");
    assert!(ops.ends_with(&[146, 52, 8, 8, 8]), "{ops:?}");
    assert!(!ops.iter().any(|&op| matches!(op, 0x0a | 0x10 | 0x19)));
}

#[tokio::test]
async fn plr2bw_a9_structural_preview() {
    for case in ["map", "due", "index", "extent"] {
        for daemon in [false, true] {
            plr2bw_heads(case, daemon, false).await;
        }
    }
}
#[tokio::test]
async fn plr2bw_a9_structural_confirmed() {
    for case in ["map", "due", "index", "extent"] {
        for daemon in [false, true] {
            plr2bw_heads(case, daemon, true).await;
        }
    }
}
#[tokio::test]
async fn plr2bw_a9_named_differs() {
    for daemon in [false, true] {
        for confirm in [false, true] {
            plr2bw_heads("mismatch", daemon, confirm).await;
        }
    }
}
#[tokio::test]
async fn plr2bw_a9_named_undecided() {
    for daemon in [false, true] {
        for confirm in [false, true] {
            plr2bw_heads("undecided", daemon, confirm).await;
        }
    }
}
#[tokio::test]
async fn plr2bw_a9_complete() {
    for daemon in [false, true] {
        for confirm in [false, true] {
            plr2bw_heads("complete", daemon, confirm).await;
        }
    }
}

/// Order observations follow actual FenceReleased projection, independent of the entry ordering.
fn plr2bw_release_case(case: &str) {
    let fixture = plr2a2a_fixture("empty");
    plr2i_whole_end(&fixture);
    let mut f = Plr2bwMount::new(fixture);
    let mut raised = Vec::new();
    for (kind, suffix) in [
        (None, false),
        (Some("torn-end"), false),
        (Some("timeout"), false),
        (Some("other"), false),
        (Some("timeout"), false),
        (None, false),
        (Some("torn-end"), false),
        (None, true),
    ] {
        raised.push(plr2bw_raise(&f.library, UUID, f.cursor, kind, suffix));
    }
    if case == "damaged" {
        raised.push(plr2bw_raise(
            &f.library,
            UUID,
            f.cursor,
            Some("damaged-filemark"),
            false,
        ));
    }
    let conn = rusqlite::Connection::open(&f.paths.sqlite_path).unwrap();
    conn.execute_batch("create table observed_releases(id text);
        create trigger remember_release after update of state on tape_io_fences
        when new.state='released' begin insert into observed_releases values(new.quarantine_id); end;").unwrap();
    let ids = raised
        .iter()
        .map(|n| format!("library:{n}"))
        .collect::<Vec<_>>();
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(
            conn.execute(
                "update tape_io_fences set updated_at_utc=?1 where quarantine_id=?2",
                rusqlite::params![format!("2026-12-01T00:00:0{i}Z"), id]
            )
            .unwrap(),
            1
        );
    }
    let read_ids = |sql: &str| {
        conn.prepare(sql)
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(read_ids("select quarantine_id from tape_io_fences where state='active' order by updated_at_utc desc,fence_id"),ids.iter().rev().cloned().collect::<Vec<_>>());
    // A later candidate in both projection order and numeric order.
    let stale = raised[1];
    let before = f.tags();
    if case == "stale" {
        use remanence_state::library_log as lib;
        let library = f.library.clone();
        crate::write_owner::before_release(
            library.manifest().library_uuid(),
            Box::new(move || {
                library
                    .append(|a, v| {
                        a.fence_released(
                            lib::FenceReleased {
                                fence: stale,
                                evidence: "another owner".into(),
                                forced: false,
                                detail: lib::Bounded(vec![]),
                            },
                            AuditActor::System,
                            SourceLayer::Layer4,
                            v,
                        )
                    })
                    .unwrap();
            }),
        );
    }
    let (result, _) = f.call(plr2bw_request(UUID, f.sequence, "HAND", true));
    let active = raised
        .iter()
        .filter(|&&n| f.library.active_fence(n).is_some())
        .count();
    let released = read_ids("select id from observed_releases order by rowid");
    match case {
        "damaged" => {
            assert_eq!(active, raised.len(), "remaining fences {released:?}");
            assert!(released.is_empty());
            assert!(result
                .unwrap_err()
                .message()
                .starts_with("TornTailDamagedFilemark:"));
        }
        "stale" => {
            assert_eq!(active, raised.len() - 1, "remaining fences {released:?}");
            assert_eq!(released, [ids[1].clone()]);
            assert_eq!(
                result.unwrap_err().message(),
                format!(
                    "SupersedeReleaseRefused: fence {stale} is unreadable; nothing was released."
                )
            );
        }
        _ => {
            assert_eq!(released, ids, "numeric raise order, {result:?}");
            assert_eq!(active, 0);
            assert!(result.unwrap().completed);
        }
    }
    let mut expected = before;
    expected.extend(std::iter::repeat_n(
        remanence_state::library_log::Tag::FenceReleased,
        released.len(),
    ));
    assert_eq!(f.tags(), expected);
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_a3_sorted() {
    plr2bw_release_case("sorted");
}
#[test]
fn plr2bw_a3_damaged() {
    plr2bw_release_case("damaged");
}
#[test]
fn plr2bw_a3_stale() {
    plr2bw_release_case("stale");
}

use crate::write_owner::tests::{
    plr2bw_assert_reference, plr2bw_echo, plr2bw_invalid_echoes, plr2bw_one_mark, plr2bw_repaired,
    plr2bw_stages, plr2bw_watch, RepairStage,
};

impl Plr2bwMount {
    fn preview(&self) -> crate::pb::SupersedeTailResponse {
        let preview = self
            .call(plr2bw_request(UUID, self.sequence, "HAND", false))
            .0
            .unwrap();
        assert_eq!(preview.required_confirmation, "SUPERSEDE HAND");
        plr2bw_assert_reference(&self.paths, &self.library, UUID, &preview, self.cursor);
        preview
    }
    fn valid(&self) -> crate::pb::SupersedeTailRequest {
        plr2bw_echo(UUID, &self.preview(), self.id.clone().into_iter().collect())
    }
    fn refusal(
        &self,
        request: crate::pb::SupersedeTailRequest,
        case: &str,
        expected: &str,
    ) -> String {
        let before = self.tags();
        let error = self.call(request).0.unwrap_err();
        assert!(
            error.message().starts_with(expected),
            "{case} expected {expected}, got {error}"
        );
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(self.tags(), before);
        error.message().to_owned()
    }
}

#[test]
fn plr2bw_a5_conditions() {
    let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
    let valid = f.valid();
    let mut request = valid.clone();
    request.repair = None;
    f.refusal(
        request,
        "absent repair",
        "SupersedeInspectionOnly: torn-tail inspection cannot confirm a repair without its binding",
    );
    let mut request = valid.clone();
    request.repair.as_mut().unwrap().restored_state =
        crate::pb::RestoredStateAnswer::Restored as i32;
    f.refusal(request, "restored", "TornTailRestoredState:");
    let mut request = valid.clone();
    request.repair.as_mut().unwrap().originals_held.clear();
    f.refusal(
        request,
        "missing statement",
        &format!("TornTailOriginalNeeded: {}", f.id.as_ref().unwrap()),
    );
    let mut request = valid.clone();
    request
        .repair
        .as_mut()
        .unwrap()
        .originals_held
        .push("unrelated".into());
    f.refusal(
        request,
        "extra statement",
        "SupersedeStatementMismatch: unrelated",
    );
    let n = plr2bw_raise(&f.library, UUID, f.cursor, None, true);
    f.refusal(
        valid,
        "suffix fence",
        &format!("TornTailFenced: fence {n} has cause SessionSuffixContradiction;"),
    );
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_a5_uncovered_and_idless() {
    for kind in ["tape_index_replica", "object"] {
        let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
        let conn = rusqlite::Connection::open(&f.paths.sqlite_path).unwrap();
        assert_eq!(
            conn.execute(
                "update tape_files set kind=?1, object_id=null where object_id=?2",
                rusqlite::params![kind, f.id.as_ref().unwrap()]
            )
            .unwrap(),
            1
        );
        let preview = f.preview();
        let file = &preview
            .inspection
            .as_ref()
            .unwrap()
            .stretch
            .as_ref()
            .unwrap()
            .files[0];
        assert_eq!(file.name, format!("{kind} file 1"));
        if kind == "object" {
            for id in ["object file 1", "file 1"] {
                f.refusal(
                    plr2bw_echo(UUID, &preview, vec![id.into()]),
                    "fallback",
                    "TornTailOriginalNeeded: object file 1",
                );
            }
        } else {
            f.refusal(
                plr2bw_echo(UUID, &preview, vec![]),
                "uncovered",
                "TornTailNotCovered: tape_index_replica file 1 (tape_index_replica)",
            );
        }
        f.actor.finish().unwrap();
    }
}

#[test]
fn plr2bw_a5_contradiction_control() {
    let mut f = Plr2bwMount::new(plr2a2a_fixture("contradicted"));
    assert!(f.library.contradicted(UUID));
    for confirm in [false, true] {
        f.refusal(
            plr2bw_request(UUID, f.sequence, "HAND", confirm),
            "contradiction",
            "TornTailContradicted:",
        );
    }
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_a6_mounted_binding_and_c2() {
    for case in ["open", "named"] {
        let mut f = Plr2bwMount::new(plr2a2a_fixture(case));
        let before = f.tags();
        let valid = f.valid();
        for (field, expected, request) in plr2bw_invalid_echoes(&valid) {
            f.refusal(request, field, expected);
        }
        assert_eq!(f.tags(), before);
        f.complete(valid);
        assert_eq!(f.tags(), plr2bw_success_tags(before));
        assert!(f.library.active_tape_fences(UUID).is_empty());
        f.actor.finish().unwrap();
    }
}

#[test]
fn plr2bw_a6_changed_path() {
    for fenced in [false, true] {
        let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
        if fenced {
            plr2bw_raise(&f.library, UUID, f.cursor, Some("torn-end"), false);
        }
        let valid = f.valid();
        {
            let mut w = f.world.lock().unwrap();
            let tape = w.tapes.get_mut("HAND").unwrap();
            tape.records.truncate(f.cursor as usize);
            tape.missing_eod_sense = None;
        }
        f.refusal(
            valid,
            "whole end",
            "TailPreviewPathChanged: the preview's path was REPAIR, this call's is WHOLE_END.",
        );
        f.actor.finish().unwrap();
    }
}

#[test]
fn plr2bw_a6_changed_shape() {
    let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
    let valid = f.valid();
    {
        let mut w = f.world.lock().unwrap();
        let tape = w.tapes.get_mut("HAND").unwrap();
        tape.records.truncate(f.cursor as usize);
        tape.torn_read_bytes = None;
        assert!(tape.missing_eod_sense.is_some());
    }
    let before = f.tags();
    assert_eq!(
        valid.repair.as_ref().unwrap().shape(),
        crate::pb::TornTailShape::TornFile
    );
    let response = f.complete_shape(valid, crate::pb::TornTailShape::NothingReadable);
    assert_eq!(response.inspection.unwrap().blocks_read, 0);
    assert_eq!(f.tags(), plr2bw_success_tags(before));
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_a7_standalone_callback_and_phases() {
    for proceed in [false, true] {
        let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
        let before = f.tags();
        let start = f.world.lock().unwrap().command_log.len();
        let phases = Arc::new(Mutex::new(Vec::new()));
        let log = phases.clone();
        let observed = f.commands.clone();
        let expected = f.library.current_native_reference(UUID).unwrap().unwrap();
        let mark_start = f.commands.lock().unwrap().len();
        let result = f.actor.supersede_tail_repair(
            "HAND",
            |phrase, found, i| {
                assert_eq!(phrase, "SUPERSEDE HAND");
                assert!(found.is_empty());
                let i = i.unwrap();
                let reference = i.native_reference.as_ref().unwrap();
                assert_eq!(
                    reference.record_digest.as_deref(),
                    Some(expected.record_digest.as_slice())
                );
                assert_eq!(reference.sequence, Some(expected.sequence));
                if !proceed {
                    return Err("declined".into());
                }
                Ok(Some(crate::pb::SupersedeRepairConfirmation {
                    preview_reference: i.native_reference.clone(),
                    path: i.path,
                    shape: i.shape,
                    restored_state: crate::pb::RestoredStateAnswer::NotRestored as i32,
                    originals_held: vec![f.id.clone().unwrap()],
                }))
            },
            Some(Box::new(move |line| {
                log.lock()
                    .unwrap()
                    .push((line.to_owned(), observed.lock().unwrap().len()))
            })),
        );
        if proceed {
            let crate::SupersedeTailOutcome::Repaired {
                inspection,
                tape_log_sequence,
            } = result.unwrap()
            else {
                panic!("expected repair")
            };
            assert_eq!(tape_log_sequence, expected.sequence);
            assert_eq!(inspection.cursor_lba, f.cursor);
            assert_eq!(
                inspection
                    .native_reference
                    .unwrap()
                    .record_digest
                    .as_deref(),
                Some(expected.record_digest.as_slice())
            );
            plr2bw_one_mark(&f.commands.lock().unwrap()[mark_start..]);
        } else {
            assert!(matches!(
                result,
                Ok(crate::SupersedeTailOutcome::InspectionOnly { .. })
            ));
        }
        let count = if proceed { 6 } else { 1 };
        let observed = phases.lock().unwrap().clone();
        assert_eq!(observed.len(), count);
        let look = "Looking after the committed boundary. A READ and a SPACE there can each take up to 3,600 s.";
        let expected = [
            look,
            look,
            "Reloading and checking the tape.",
            "Locating the committed filemark.",
            "Checking the stretch conditions and writing one filemark.",
            "Reading back the stretch and proving the end of data. SPACE can take up to 3,600 s.",
        ];
        assert_eq!(
            observed
                .iter()
                .map(|(line, _)| line.as_str())
                .collect::<Vec<_>>(),
            &expected[..count]
        );
        if proceed {
            let commands = f.commands.lock().unwrap();
            let next = observed[2..]
                .iter()
                .map(|(_, i)| commands[*i][0])
                .collect::<Vec<_>>();
            assert_eq!(
                next,
                [0x1e, 0x92, 0x10, 1],
                "phase before its first command"
            );
        }
        let ops = f.world.lock().unwrap().command_log[start..]
            .iter()
            .map(|c| c.opcode)
            .collect::<Vec<_>>();
        assert_eq!(
            ops.iter().filter(|&&op| op == 0x11).count(),
            if proceed { 3 } else { 1 }
        );
        assert_eq!(
            ops.iter().filter(|&&op| op == 0x10).count(),
            usize::from(proceed)
        );
        assert!(!ops.iter().any(|&op| matches!(op, 0x0a | 0x19)));
        if proceed {
            assert_eq!(f.tags(), plr2bw_success_tags(before));
        } else {
            assert_eq!(f.tags(), before);
        }
        f.actor.finish().unwrap();
    }
}

/// A repair binding cannot authorize the distinct whole-end discard path.
#[test]
fn plr2bw_fr1_whole_end_refuses_repair_binding() {
    use crate::standalone_write::PLR2BW_FR1_LAST_REQUEST;
    let fixture = plr2a2a_fixture("empty");
    plr2i_whole_end(&fixture);
    let mut f = Plr2bwMount::new(fixture);
    plr2bw_raise(&f.library, UUID, f.cursor, Some("torn-end"), false);
    let before = f.tags();
    let start = f.world.lock().unwrap().command_log.len();
    PLR2BW_FR1_LAST_REQUEST.with(|last| *last.borrow_mut() = None);
    let mut confirmed = false;
    let result = f.actor.supersede_tail_repair(
        "HAND",
        |phrase, found, inspection| {
            confirmed = true;
            assert_eq!(phrase, "SUPERSEDE HAND");
            assert!(found.is_empty());
            assert!(inspection.is_none(), "must exercise the whole-end branch");
            Ok(Some(crate::pb::SupersedeRepairConfirmation {
                path: crate::pb::SupersedePath::Repair as i32,
                restored_state: crate::pb::RestoredStateAnswer::NotRestored as i32,
                ..Default::default()
            }))
        },
        None,
    );
    assert!(confirmed, "whole-end preview must reach the closure");
    let error = result.expect_err("whole-end preview must refuse a repair binding");
    assert_eq!(error.to_string(), "supersede-tail received a repair binding for a whole-end preview; nothing was sent after the preview");
    let sent = PLR2BW_FR1_LAST_REQUEST.with(|last| last.borrow().clone().unwrap());
    assert!(sent.confirm_supersede.is_none());
    assert!(sent.observed_tape_log_sequence.is_none());
    assert!(sent.expected_found.is_empty() && sent.repair.is_none());
    assert_eq!(f.tags(), before);
    assert!(!f.world.lock().unwrap().command_log[start..]
        .iter()
        .any(|c| matches!(c.opcode, 0x0a | 0x10 | 0x19)));
    f.actor.finish().unwrap();
}

/// Observe the complete second request before the actor validates its binding.
#[test]
fn plr2bw_fr1_second_request_echoes_binding() {
    use crate::standalone_write::PLR2BW_FR1_LAST_REQUEST;
    let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
    let preview = f.preview();
    let binding = plr2bw_echo(UUID, &preview, f.id.clone().into_iter().collect())
        .repair
        .unwrap();
    let before = f.tags();
    let start = f.commands.lock().unwrap().len();
    let result = f.actor.supersede_tail_repair(
        "HAND",
        |phrase, found, i| {
            assert_eq!(phrase, preview.required_confirmation);
            assert_eq!(found, preview.found);
            assert_eq!(i, preview.inspection.as_ref());
            Ok(Some(binding.clone()))
        },
        None,
    );
    let request = PLR2BW_FR1_LAST_REQUEST.with(|last| last.borrow().clone().unwrap());
    assert_eq!(request.repair, Some(binding));
    assert_eq!(
        request.confirm_supersede,
        Some(preview.required_confirmation)
    );
    assert_eq!(
        request.observed_tape_log_sequence,
        Some(preview.tape_log_sequence)
    );
    assert_eq!(request.expected_found, preview.found);
    let crate::SupersedeTailOutcome::Repaired {
        inspection,
        tape_log_sequence,
    } = result.unwrap()
    else {
        panic!("expected repair")
    };
    assert_eq!(Some(inspection), preview.inspection);
    assert_eq!(tape_log_sequence, preview.tape_log_sequence);
    plr2bw_one_mark(&f.commands.lock().unwrap()[start..]);
    assert_eq!(f.tags(), plr2bw_success_tags(before));
    f.actor.finish().unwrap();
}

/// Plant a retained library decision after a real open-session preview.
/// Reopening releases the preview actor's native lease; the contradiction uses
/// the ended control's later-reference/retained-prefix authority fixture.
fn plr2bw_fr1_open_guard(contradicted: bool) {
    use remanence_state::{authority::TapeAuthorityView, library_log as lib};
    use sha2::{Digest, Sha256};
    let fixture = plr2a2a_fixture("open");
    let config = fixture.state.config().clone();
    let mut f = Plr2bwMount::new(fixture);
    let preview = f.preview();
    let request = plr2bw_echo(UUID, &preview, f.id.clone().into_iter().collect());
    f.actor.finish().unwrap();
    let Plr2bwMount {
        actor,
        world,
        paths,
        library,
        _root: root,
        cursor,
        sequence,
        ..
    } = f;
    drop(actor);
    drop(library);
    let mut state = StateHandle::open_with_config(paths.clone(), config.clone()).unwrap();
    let authority = remanence_state::TapeAuthority::open(
        paths.journal_dir.join("tapes"),
        UUID,
        &paths.sqlite_path,
    )
    .unwrap();
    let mut lease = authority.acquire_exclusive().unwrap();
    let snapshot = lease.freeze().unwrap();
    assert_eq!(
        snapshot
            .tape_summary()
            .open_session
            .as_ref()
            .unwrap()
            .session_id,
        [0xc7; 16]
    );
    assert_eq!(snapshot.log_reference().0, preview.tape_log_sequence);
    let runtime = state.library_runtime();
    let native = paths
        .journal_dir
        .join("tapes")
        .join(format!("{}.remtape", uuid::Uuid::from_bytes(UUID).simple()));
    let retained = std::fs::read(&native).unwrap();
    if contradicted {
        state.write_handle().project_tape_log(&snapshot).unwrap();
        lease
            .end_session(
                [0xc7; 16],
                "2026-12-15T00:00:00Z".into(),
                remanence_state::tape_log::SessionEndReason::CleanClose,
                None,
                std::iter::empty(),
            )
            .unwrap();
        let later = lease.freeze().unwrap();
        runtime.refresh_native(&later).unwrap();
        let at = runtime.native_reference(&later).unwrap();
        runtime
            .append(|a, v| {
                a.verification_verdict(
                    lib::VerificationVerdict {
                        tape: at.tape,
                        at: Some(at),
                        outcome: lib::VerificationOutcome::VerifiedComplete,
                        operation: [0x61; 16],
                        damaged: lib::Bounded(vec![]),
                        unprotected: None,
                        modes: 1,
                        edition_digest: None,
                        progress: None,
                    },
                    AuditActor::System,
                    SourceLayer::Layer4,
                    v,
                )
            })
            .unwrap();
    } else {
        let at = runtime.native_reference(&snapshot).unwrap();
        runtime
            .append(|a, v| {
                a.supersede_tail(
                    lib::SupersedeTail {
                        at,
                        operation: None,
                        session_id: Some([0xc7; 16]),
                        preview_digest: Some(Sha256::digest([]).into()),
                        tail_file_count: 0,
                    },
                    AuditActor::System,
                    SourceLayer::Layer5,
                    v,
                )
            })
            .unwrap();
    }
    drop(runtime);
    drop(lease);
    drop(authority);
    if contradicted {
        drop(state);
        std::fs::write(&native, &retained).unwrap();
        state = StateHandle::open_with_config(paths, config).unwrap();
        let runtime = state.library_runtime();
        for fence in state
            .catalog()
            .tape_io_admission_conflicts(&UUID, None)
            .unwrap()
        {
            let n = fence
                .quarantine_id
                .strip_prefix("library:")
                .unwrap()
                .parse()
                .unwrap();
            runtime
                .append(|a, v| {
                    a.fence_released(
                        lib::FenceReleased {
                            fence: n,
                            evidence: "fixture isolates open-session contradiction".into(),
                            forced: false,
                            detail: lib::Bounded(vec![]),
                        },
                        AuditActor::System,
                        SourceLayer::Layer4,
                        v,
                    )
                })
                .unwrap();
        }
        state.write_handle().project_tape_log(&snapshot).unwrap();
        assert!(runtime.contradicted(UUID));
        assert!(runtime.projection_lag(UUID).is_none());
    }
    assert_eq!(std::fs::read(native).unwrap(), retained);
    let expected = if contradicted {
        format!(
            "TornTailContradicted: {}",
            crate::tape_admission::contradiction_text(UUID, "supersede-tail")
        )
    } else {
        format!(
            "TornTailAcknowledged: session acknowledged at tape-log sequence {}",
            preview.tape_log_sequence
        )
    };
    let before = plr2a2a_native_bytes(&state);
    let mut f = Plr2bwMount::new(Plr2a2aFixture {
        root,
        world,
        state,
        cursor,
        sequence,
        acknowledged_sequence: None,
        commands: Arc::new(Mutex::new(Vec::new())),
    });
    assert_eq!(f.refusal(request, "open session", &expected), expected);
    for (path, bytes) in before {
        assert_eq!(
            std::fs::read(path).unwrap(),
            bytes,
            "refusal appended native evidence"
        );
    }
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_fr1_open_contradicted() {
    plr2bw_fr1_open_guard(true);
}

#[test]
fn plr2bw_fr1_open_acknowledged() {
    plr2bw_fr1_open_guard(false);
}

fn plr2bw_success_tags(
    before: Vec<remanence_state::library_log::Tag>,
) -> Vec<remanence_state::library_log::Tag> {
    let mut tags = plr2bw_repair_tags(before);
    tags.push(remanence_state::library_log::Tag::FenceReleased);
    tags
}

impl Plr2bwMount {
    fn complete(&self, request: crate::pb::SupersedeTailRequest) {
        let shape = request.repair.as_ref().unwrap().shape();
        self.complete_shape(request, shape);
    }
    fn complete_shape(
        &self,
        request: crate::pb::SupersedeTailRequest,
        shape: crate::pb::TornTailShape,
    ) -> crate::pb::SupersedeTailResponse {
        let start = self.commands.lock().unwrap().len();
        let reply = self
            .actor
            .supersede_tail(request.clone())
            .map_err(|e| e.status);
        let commands = self.commands.lock().unwrap()[start..].to_vec();
        plr2bw_completed_commands(&commands, self.cursor);
        let reply = reply.unwrap();
        plr2bw_repaired(&reply, &request, shape);
        reply
    }
    fn observed_raise(
        &self,
        request: crate::pb::SupersedeTailRequest,
    ) -> Vec<(u64, remanence_state::library_log::FenceRaised)> {
        let observation = Arc::new(Mutex::new(None));
        let capture = observation.clone();
        plr2bw_watch(&self.library, false, move |rt, _, event| {
            if matches!(event, RepairStage::Prepared) {
                let fences = rt.active_tape_fences(UUID);
                for (n, raised) in &fences {
                    assert_eq!(
                        rt.fence_for_quarantine_id(&format!("library:{n}")).as_ref(),
                        Some(raised)
                    );
                }
                *capture.lock().unwrap() = Some(fences);
            }
        });
        self.complete(request);
        plr2bw_stages(&self.library);
        Arc::try_unwrap(observation)
            .unwrap()
            .into_inner()
            .unwrap()
            .unwrap()
    }
}

/// Compute P-5 from the two model records before the actor can move the drive.
#[test]
fn plr2bw_b1_saved_digests() {
    use remanence_state::library_log::DiagnosticValue;
    use sha2::{Digest, Sha256};
    let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
    let expected = {
        let w = f.world.lock().unwrap();
        let c = f.cursor as usize;
        let [Record::Block(block), Record::Filemark] = &w.tapes["HAND"].records[c - 2..c] else {
            panic!("saved model positions")
        };
        let data = Sha256::new()
            .chain_update([0])
            .chain_update(block)
            .finalize();
        let mark = Sha256::digest([1]);
        Sha256::new()
            .chain_update(data)
            .chain_update(mark)
            .finalize()
    };
    let before = f.tags();
    let fences = f.observed_raise(f.valid());
    assert_eq!(f.tags(), plr2bw_success_tags(before));
    let digest = fences
        .iter()
        .flat_map(|(_, r)| &r.detail.0)
        .find_map(|e| match &e.1 {
            DiagnosticValue::Bytes(bytes) if e.0.as_str() == "stretch_digest" => {
                Some(bytes.0.as_slice())
            }
            _ => None,
        });
    assert_eq!(
        digest,
        Some(expected.as_slice()),
        "P-5 model stretch digest"
    );
    f.actor.finish().unwrap();
}

/// Recovery adds exactly these two durable records before any repair media write.
fn plr2bw_repair_tags(
    mut before: Vec<remanence_state::library_log::Tag>,
) -> Vec<remanence_state::library_log::Tag> {
    use remanence_state::library_log::Tag;
    before.extend([Tag::FenceRaised, Tag::SupersedeTail]);
    before
}

#[test]
fn plr2bw_b2_tape_fence_only() {
    use remanence_state::library_log::{
        self as lib, DiagnosticEntry as Entry, DiagnosticValue as Value,
    };
    let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
    let before = f.tags();
    let request = f.valid();
    let at = f.library.current_native_reference(UUID).unwrap().unwrap();
    let holds = f.library.standalone_drive_holds().unwrap().len();
    let fences = f.observed_raise(request);
    assert_eq!(
        f.library.standalone_drive_holds().unwrap().len(),
        holds,
        "repair added a drive hold"
    );
    assert_eq!(fences.len(), 1, "one active repair fence");
    let (n, raised) = &fences[0];
    assert_eq!(raised.kind, lib::FenceKind::Write);
    assert_eq!(raised.scope, lib::FenceScope::Tape(at.tape));
    assert_eq!(raised.cause, lib::FenceCause::AppendAdmissionRefused);
    assert_eq!(raised.evidence, None);
    assert_eq!(raised.operation, None);
    assert_eq!(raised.at.as_ref(), Some(&at));
    let Value::Bytes(digest) = &raised.detail.0[5].1 else {
        panic!("missing digest")
    };
    assert_eq!(digest.0.len(), 32);
    assert_eq!(
        raised.detail.0,
        vec![
            Entry("barcode".into(), Value::Text("HAND".into())),
            Entry("boundary_lba".into(), Value::Unsigned(f.cursor)),
            Entry("boundary_partition".into(), Value::Unsigned(0)),
            Entry("kind".into(), Value::Text("repair".into())),
            Entry("session_id".into(), Value::Bytes(lib::Blob(vec![0xc7; 16]))),
            Entry("stretch_digest".into(), Value::Bytes(digest.clone())),
            Entry(
                "stretch_first_position".into(),
                Value::Unsigned(f.cursor - 2)
            ),
            Entry("stretch_position_count".into(), Value::Unsigned(2)),
        ]
    );
    assert!(f.library.active_fence(*n).is_none());
    assert_eq!(f.tags(), plr2bw_success_tags(before));
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_b4_acknowledge_real_session() {
    use sha2::{Digest, Sha256};
    for case in ["open", "named"] {
        let mut f = Plr2bwMount::new(plr2a2a_fixture(case));
        let before = f.tags();
        let request = f.valid();
        let at = f.library.current_native_reference(UUID).unwrap().unwrap();
        let start = f.commands.lock().unwrap().len();
        let result = f
            .actor
            .supersede_tail(request.clone())
            .map_err(|e| e.status);
        let commands = f.commands.lock().unwrap()[start..].to_vec();
        // Look up by reference so an omitted session is observable as such.
        let attempted = f.library.supersede_at(at.clone()).unwrap();
        assert_eq!(
            attempted.as_ref().map(|ack| ack.session_id),
            Some(Some([0xc7; 16])),
            "{case} acknowledgement session"
        );
        let ack = attempted.unwrap();
        assert_eq!(ack.at, at);
        assert_eq!(ack.tail_file_count, 0);
        assert_eq!(ack.preview_digest, Some(Sha256::digest([]).into()));
        assert_eq!(ack.operation, None);
        plr2bw_completed_commands(&commands, f.cursor);
        plr2bw_repaired(
            &result.unwrap(),
            &request,
            request.repair.as_ref().unwrap().shape(),
        );
        assert_eq!(f.tags(), plr2bw_success_tags(before));
        f.actor.finish().unwrap();
    }
}

use crate::write_owner::tests::{
    plr2bw_assert_repair_stands, plr2bw_reload_records, plr2bw_reload_sequence,
    plr2bw_take_installs, plr2bw_watch_installs,
};

/// Change the mode only as the actual failed LOAD passes the transport.
fn plr2bw_reset_mount(protect: bool) -> Plr2bwMount {
    let fixture = plr2a2a_fixture("open");
    let world = fixture.world.clone();
    let hook = Box::new(move |error: &ScsiError| {
        let ScsiError::CheckCondition { sense, .. } = error else {
            panic!("{error:?}")
        };
        assert_eq!((sense[2], sense[12], sense[13]), (6, 0x29, 0));
        let mut world = world.lock().unwrap();
        let tape = world.tapes.get_mut("HAND").unwrap();
        assert_eq!(tape.block_size, BLOCK);
        tape.block_size = 0;
        tape.write_protected = protect;
    });
    let f = Plr2bwMount::with_load_hook(fixture, Some(hook));
    f.world
        .lock()
        .unwrap()
        .drive_states
        .get_mut(&BAY)
        .unwrap()
        .load_senses
        .push_back((6, 0x29, 0));
    f
}

#[test]
fn plr2bw_b5_mounted_transition_and_b8_keep_mount_hook() {
    let fixture = plr2a2a_fixture("open");
    let store = fixture.state.calibration_control().clone();
    let mut f = Plr2bwMount::new(fixture);
    let library = f.library.manifest().library_uuid();
    let mounted = store.row(UUID);
    assert!(mounted.calibration_generation > 0);
    plr2bw_watch_installs(library, &f.world);
    let before = f.tags();
    let valid = f.valid();
    f.world
        .lock()
        .unwrap()
        .drive_states
        .get_mut(&BAY)
        .unwrap()
        .ready_transition_after_load = true;
    let start = f.commands.lock().unwrap().len();
    let captured = store.clone();
    plr2bw_watch(&f.library, false, move |library, _, event| {
        if matches!(event, RepairStage::Prepared) {
            assert_eq!(captured.row(UUID), mounted);
            plr2bw_assert_repair_stands(library, UUID);
        }
    });
    let prior_generation = store.last_generation();
    f.complete(valid);
    assert!(matches!(
        plr2bw_stages(&f.library).first(),
        Some(RepairStage::Prepared)
    ));
    let commands = f.commands.lock().unwrap()[start..].to_vec();
    plr2bw_reload_sequence(&commands[..commands.len() - 16], true, false);
    plr2bw_reload_records(&f.paths, library, false);
    assert!(plr2bw_take_installs(library).is_empty());
    assert_eq!(
        store.row(UUID),
        remanence_state::calibration::VolumeCalibrationRow {
            write_epoch: mounted.write_epoch + 1,
            state: remanence_state::calibration::VolumeCalibrationState::Uncalibrated,
            calibration_generation: prior_generation + 1,
            ..mounted
        }
    );
    assert_eq!(store.last_generation(), prior_generation + 1);
    assert_eq!(f.tags(), plr2bw_success_tags(before));
    assert!(f.library.active_tape_fences(UUID).is_empty());
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_b5_mounted_reset_on_load() {
    let mut f = plr2bw_reset_mount(false);
    let before = f.tags();
    let valid = f.valid();
    f.world
        .lock()
        .unwrap()
        .drive_states
        .get_mut(&BAY)
        .unwrap()
        .ready_transition_after_load = true;
    let start = f.commands.lock().unwrap().len();
    plr2bw_watch(&f.library, false, |library, _, event| {
        if matches!(event, RepairStage::Prepared) {
            plr2bw_assert_repair_stands(library, UUID);
        }
    });
    // Without the initial set and readback, preparation must refuse variable mode.
    f.complete(valid);
    assert!(matches!(
        plr2bw_stages(&f.library).first(),
        Some(RepairStage::Prepared)
    ));
    let commands = f.commands.lock().unwrap()[start..].to_vec();
    plr2bw_reload_sequence(&commands[..commands.len() - 16], true, true);
    plr2bw_reload_records(&f.paths, f.library.manifest().library_uuid(), true);
    assert_eq!(f.world.lock().unwrap().tapes["HAND"].block_size, BLOCK);
    assert_eq!(f.tags(), plr2bw_success_tags(before));
    assert!(f.library.active_tape_fences(UUID).is_empty());
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_b5_recheck_policy_before_mode_select() {
    let mut f = plr2bw_reset_mount(true);
    let before = f.tags();
    let valid = f.valid();
    let (result, ops) = f.call(valid);
    let last_load = ops
        .iter()
        .rposition(|&op| op == 0x1b)
        .expect("missing LOAD");
    assert_eq!(&ops[last_load + 1..], [0, 0x34, 0, 5, 0x1a]);
    assert_eq!(result.unwrap_err().message(), "tape is write-protected");
    assert_eq!(f.world.lock().unwrap().tapes["HAND"].block_size, 0);
    assert_eq!(f.tags(), plr2bw_repair_tags(before));
    plr2bw_assert_repair_stands(&f.library, UUID);
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_b7_mounted_load_failure() {
    let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
    let old = plr2bw_raise(&f.library, UUID, f.cursor, Some("torn-end"), false);
    let before = f.tags();
    let valid = f.valid();
    f.world
        .lock()
        .unwrap()
        .drive_states
        .get_mut(&BAY)
        .unwrap()
        .load_senses
        .push_back((5, 0x24, 0));
    let result = f.call(valid).0;
    assert_eq!(
        f.commands.lock().unwrap().last().unwrap().as_slice(),
        [0x1b, 0, 0, 0, 1, 0]
    );
    let fences = f.library.active_tape_fences(UUID);
    assert_eq!(fences.len(), 2);
    assert_eq!(fences[0].0, old);
    assert!(fences[1]
        .1
        .detail
        .0
        .iter()
        .any(|entry| entry.0.as_str() == "kind"
            && entry.1 == remanence_state::library_log::DiagnosticValue::Text("repair".into())));
    let at = f.library.current_native_reference(UUID).unwrap().unwrap();
    assert!(f.library.supersede_at(at).unwrap().is_some());
    assert_eq!(f.tags(), plr2bw_repair_tags(before));
    let error = result.unwrap_err();
    assert!(error.message().starts_with("repair LOAD:"), "{error}");
    f.actor.finish().unwrap();
}

use crate::write_owner::tests::{plr2bw_assert_copy_read, plr2bw_watch_copy};

/// Start with one independently qualifying copy. The legacy row has no
/// corresponding typed raise, even when it resolves through the live barcode.
fn plr2bw_catalogue_only(scope: TapeUuid, barcode: Option<&str>) {
    let mut fixture = plr2i_with_copy("committed", 2);
    plr2i_condition(
        &plr2i_stretch_file(&mut fixture),
        crate::pb::TornTailCondition::CopyElsewhere,
        Some("COPY"),
        Some(PLR2I_TIME),
    );
    let mut index = fixture.state.write_handle();
    let row = index
        .record_tape_io_fence(remanence_state::TapeIoFenceInput {
            tape_uuid: scope,
            barcode: barcode.map(str::to_owned),
            reason: "transfer_error".into(),
            evidence_json: None,
        })
        .unwrap();
    assert!(row.quarantine_id.starts_with("tioq-"));
    let mut f = Plr2bwMount::new(fixture);
    let before = f.tags();
    let library = f.library.manifest().library_uuid();
    plr2bw_watch_copy(library, PLR2I_COPY);
    let preview = f.preview();
    plr2bw_assert_copy_read(library, 1, false);
    assert_eq!(
        index
            .tape_io_matching_fences(Some(&PLR2I_COPY), None, None)
            .unwrap(),
        [row]
    );
    assert!(f.library.active_tape_fences(PLR2I_COPY).is_empty());
    let stretch = preview.inspection.unwrap().stretch.unwrap();
    assert_eq!(stretch.files.len(), 1);
    plr2i_condition(
        &stretch.files[0],
        crate::pb::TornTailCondition::StatementNeeded,
        None,
        None,
    );
    assert_eq!(f.tags(), before);
    f.actor.finish().unwrap();
}

#[test]
fn plr2bw_b9_legacy_uuid() {
    plr2bw_catalogue_only(PLR2I_COPY, None);
}
#[test]
fn plr2bw_b9_barcode_twin() {
    let other = [0x4c; 16];
    assert_ne!(other, PLR2I_COPY);
    plr2bw_catalogue_only(other, Some(" cOpY  "));
}

/// Delete only the projection after synchronous append. Check the split on
/// both sides of the actual preview, including its entry catch-up.
#[test]
fn plr2bw_c12_preview_typed_only() {
    let mut fixture = plr2i_with_copy("committed", 2);
    plr2i_condition(
        &plr2i_stretch_file(&mut fixture),
        crate::pb::TornTailCondition::CopyElsewhere,
        Some("COPY"),
        Some(PLR2I_TIME),
    );
    plr2i_fence(&fixture);
    let runtime = fixture.state.library_runtime();
    let index = fixture.state.write_handle();
    let raised = runtime.active_tape_fences(PLR2I_COPY);
    assert_eq!(raised.len(), 1);
    let row = format!("library:{}", raised[0].0);
    assert_eq!(
        index
            .tape_io_matching_fences(Some(&PLR2I_COPY), None, None)
            .unwrap()[0]
            .quarantine_id,
        row
    );
    let conn = rusqlite::Connection::open(index.path()).unwrap();
    assert_eq!(
        conn.execute("delete from tape_io_fences where quarantine_id=?1", [row])
            .unwrap(),
        1
    );
    drop(conn);
    let mut f = Plr2bwMount::new(fixture);
    let mismatch = || {
        assert_eq!(runtime.active_tape_fences(PLR2I_COPY), raised);
        assert!(index
            .tape_io_matching_fences(Some(&PLR2I_COPY), None, None)
            .unwrap()
            .is_empty());
        assert!(runtime.projection_lag(PLR2I_COPY).is_none());
    };
    runtime.catch_up().unwrap();
    mismatch();
    let before = f.tags();
    let library = f.library.manifest().library_uuid();
    plr2bw_watch_copy(library, PLR2I_COPY);
    let preview = f.preview();
    plr2bw_assert_copy_read(library, 0, true);
    mismatch();
    let stretch = preview.inspection.unwrap().stretch.unwrap();
    assert_eq!(stretch.files.len(), 1);
    plr2i_condition(
        &stretch.files[0],
        crate::pb::TornTailCondition::StatementNeeded,
        None,
        None,
    );
    assert_eq!(f.tags(), before);
    f.actor.finish().unwrap();
}

/// Complete the physical repair and check the CDBs before examining the reply.
fn plr2bw_completed_commands(commands: &[Vec<u8>], c: u64) {
    plr2bw_one_mark(commands);
    let mark = commands.iter().position(|cmd| cmd[0] == 0x10).unwrap();
    let ops = commands.iter().map(|cmd| cmd[0]).collect::<Vec<_>>();
    assert_eq!(
        &ops[mark - 12..mark],
        [1, 0x92, 0x34, 8, 1, 5, 0x1a, 0x15, 5, 0x1a, 0x92, 0x34],
        "preparation then final approach"
    );
    assert_eq!(plr2i_located(&commands[mark - 2]), c - 1);
    assert_eq!(
        &ops[mark..],
        [0x10, 0x34, 1, 0x92, 0x34, 8, 8, 1, 0x92, 0x34, 8, 8, 0x11, 0x34],
        "rule 4 proof"
    );
    assert_eq!(plr2i_located(&commands[mark + 3]), c - 2);
    assert_eq!(plr2i_located(&commands[mark + 8]), c - 1);
    assert_eq!(commands[mark + 12][1] & 7, 3);
}

#[test]
fn plr2bw_c1_final_approach() {
    let mut f = Plr2bwMount::new(plr2a2a_fixture("open"));
    let valid = f.valid();
    let start = f.commands.lock().unwrap().len();
    let reply = f.actor.supersede_tail(valid);
    let commands = f.commands.lock().unwrap()[start..].to_vec();
    plr2bw_completed_commands(&commands, f.cursor);
    assert!(reply.unwrap().completed);
    f.actor.finish().unwrap();
}

use crate::write_owner::tests::Plr2bwSeated;
use remanence_state::{
    library_log as recovery_log, library_runtime::LibraryRuntime as RepairRuntime,
};

enum RepairOwner {
    Mounted(Box<Plr2bwMount>),
    Seated(Plr2bwSeated, Box<Plr2a2aFixture>),
}

/// Keep one loaded actor and independent observations over the entire exchange.
struct RepairRoute {
    owner: RepairOwner,
    rt: RepairRuntime,
    index: remanence_state::CatalogIndex,
    paths: remanence_state::StatePaths,
    world: SharedVirtualWorld,
    commands: Arc<Mutex<Vec<Vec<u8>>>>,
    fault: Arc<Mutex<Option<u8>>>,
    id: String,
    c: u64,
    seq: u64,
}

impl RepairRoute {
    fn new(f: Plr2a2aFixture, daemon: bool) -> Self {
        Self::start(f, daemon, false)
    }

    fn start(f: Plr2a2aFixture, daemon: bool, reconcile: bool) -> Self {
        let commands = f.commands.clone();
        let world = f.world.clone();
        let rt = f.state.library_runtime();
        let index = f.state.write_handle();
        let paths = f.state.paths().clone();
        let id = plr2i_id(&f);
        let c = f.cursor;
        let seq = f.sequence;
        let fault = fault();
        let owner = if daemon {
            let model = world.clone();
            let log = commands.clone();
            let arm = fault.clone();
            let snapshot = model.lock().unwrap().library_snapshot();
            let policy = StaticAllowlist::new([snapshot.serial.as_str()]);
            let library = snapshot
                .open_with(&policy, move |path| {
                    let role = model.lock().unwrap().role_for_path(path).unwrap();
                    let mut t = model_transport(&model, arm.clone());
                    t.inner = ModelTransport::new(model.clone(), role);
                    t.commands = Some(log.clone());
                    Ok(Box::new(t))
                })
                .unwrap();
            let actor = if reconcile {
                Plr2bwSeated::with_reconciliation(&f.state, library)
            } else {
                Plr2bwSeated::new(&f.state, library)
            };
            RepairOwner::Seated(actor, Box::new(f))
        } else {
            RepairOwner::Mounted(Box::new(Plr2bwMount::with_transport_fault(
                f,
                None,
                fault.clone(),
            )))
        };
        Self {
            owner,
            rt,
            index,
            paths,
            world,
            commands,
            fault,
            id,
            c,
            seq,
        }
    }
    async fn call(
        &self,
        req: crate::pb::SupersedeTailRequest,
    ) -> Result<crate::pb::SupersedeTailResponse, tonic::Status> {
        self.commands.lock().unwrap().clear();
        match &self.owner {
            RepairOwner::Mounted(f) => f.actor.supersede_tail(req).map_err(|e| e.status),
            RepairOwner::Seated(actor, _keep) => actor.call("HAND", SERIAL, req).await,
        }
    }
    fn tags(&self) -> Vec<recovery_log::Tag> {
        plr2a2a_recovery_tags(&self.paths, self.rt.manifest().library_uuid())
    }
    async fn preview(&self, statement: bool) -> crate::pb::SupersedeTailRequest {
        let before = self.tags();
        let preview = self
            .call(plr2bw_request(UUID, self.seq, "HAND", false))
            .await
            .unwrap();
        assert_eq!(self.tags(), before);
        assert!(self
            .commands
            .lock()
            .unwrap()
            .iter()
            .all(|cmd| !matches!(cmd[0], 0x0a | 0x10 | 0x19)));
        assert_eq!(preview.required_confirmation, "SUPERSEDE HAND");
        let ids = if statement {
            vec![self.id.clone()]
        } else {
            vec![]
        };
        plr2bw_echo(UUID, &preview, ids)
    }
    fn finish(self) {
        if let RepairOwner::Mounted(mut f) = self.owner {
            f.actor.finish().unwrap();
        }
    }
    fn assert_decision_refusal(
        &self,
        stages: &[RepairStage],
        mut before: Vec<recovery_log::Tag>,
        plants: usize,
    ) {
        assert!(
            !stages.iter().any(|s| matches!(
                s,
                RepairStage::Permit | RepairStage::Write(..) | RepairStage::Fenced
            )),
            "{stages:?}"
        );
        let commands = self.commands.lock().unwrap();
        assert!(commands
            .iter()
            .all(|cmd| !matches!(cmd[0], 0x0a | 0x10 | 0x19)));
        assert_eq!(commands.last().unwrap()[0], 0x34);
        assert_eq!(plr2i_located(&commands[commands.len() - 2]), self.c - 1);
        plr2bw_assert_repair_stands(&self.rt, UUID);
        self.assert_readable(1);
        assert!(self.rt.standalone_drive_holds().unwrap().is_empty());
        before = plr2bw_repair_tags(before);
        before.extend(vec![recovery_log::Tag::FenceRaised; plants]);
        assert_eq!(self.tags(), before);
    }
    fn assert_readable(&self, count: usize) {
        let rows = self
            .index
            .tape_io_matching_fences(Some(&UUID), Some("HAND"), None)
            .unwrap();
        assert_eq!(rows.len(), count);
        assert!(self.rt.tape_io_fences_pass(
            &rows,
            Some(&UUID),
            remanence_state::library_runtime::TapeIoPass::Read
        ));
    }
    fn connection(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.paths.sqlite_path).unwrap()
    }
}

fn plr2bw_dispatch(
    stages: &[RepairStage],
    issued: bool,
) -> &remanence_library::outcome::CompletionEvidence {
    use remanence_library::outcome::Dispatch;
    let writes = stages
        .iter()
        .filter_map(|s| {
            if let RepairStage::Write(n, e) = s {
                Some((*n, e))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(writes.len(), 1, "{stages:?}");
    let (n, e) = writes[0];
    assert_eq!(n, u64::from(issued));
    assert_eq!(
        e.dispatch,
        if issued {
            Dispatch::Issued
        } else {
            Dispatch::NotIssued
        }
    );
    if issued {
        assert_eq!(e.opcode, Some(0x10));
    }
    e
}

fn plr2bw_parity_repair() -> Plr2a2aFixture {
    let f = plr2i_parity();
    plr2i_at_boundary(&f, Record::Block(plr2i_sidecar().0));
    f
}

/// Observe each release in the committed projection, including the repair's own id.
async fn plr2bw_completed_case(daemon: bool, case: &str, empty: bool, extra: bool) {
    use crate::pb::TornTailShape;
    use remanence_state::{
        authority::TapeAuthorityView, library_log::Tag, tape_log::SessionEndReason,
    };
    let fixture = if case == "parity" {
        plr2bw_parity_repair()
    } else {
        plr2a2a_fixture(case)
    };
    let index = fixture.state.write_handle();
    let f = RepairRoute::new(fixture, daemon);
    let at = f.rt.current_native_reference(UUID).unwrap().unwrap();
    let snapshot = || {
        remanence_state::TapeAuthority::open(
            f.paths.journal_dir.join("tapes"),
            UUID,
            &f.paths.sqlite_path,
        )
        .unwrap()
        .freeze()
        .unwrap()
    };
    let old = snapshot();
    let head = old.tape_summary();
    let session = head
        .open_session
        .as_ref()
        .map(|s| s.session_id)
        .unwrap_or_else(|| head.last_session_end.as_ref().unwrap().session_id);
    let mut ids = vec![];
    if extra {
        for kind in [Some("torn-end"), None, Some("torn-end"), None] {
            ids.push(plr2bw_raise(&f.rt, UUID, f.c, kind, false));
        }
    }
    let sql = f.connection();
    sql.execute_batch("create table observed_releases(id text);
        create trigger remember_release after update of state on tape_io_fences
        when new.state='released' begin insert into observed_releases values(new.quarantine_id); end;").unwrap();
    for (i, n) in ids.iter().enumerate() {
        assert_eq!(
            sql.execute(
                "update tape_io_fences set updated_at_utc=?1 where quarantine_id=?2",
                rusqlite::params![format!("2026-12-01T00:00:0{i}Z"), format!("library:{n}")]
            )
            .unwrap(),
            1
        );
    }
    let before = f.tags();
    let req = f.preview(true).await;
    if empty {
        let mut world = f.world.lock().unwrap();
        let tape = world.tapes.get_mut("HAND").unwrap();
        tape.records.truncate(f.c as usize);
        tape.torn_read_bytes = None;
        assert!(tape.missing_eod_sense.is_some());
    }
    let seen = Arc::new(Mutex::new(None));
    let observed = seen.clone();
    let runtime = f.rt.clone();
    crate::write_owner::before_release(
        f.rt.manifest().library_uuid(),
        Box::new(move || {
            *observed.lock().unwrap() = Some((
                index.projected_through_sequence(UUID).unwrap(),
                runtime.active_tape_fences(UUID),
            ));
        }),
    );
    plr2bw_watch(&f.rt, false, |_, _, _| {});
    let result = f.call(req.clone()).await;
    let stages = plr2bw_stages(&f.rt);
    plr2bw_completed_commands(&f.commands.lock().unwrap().clone(), f.c);
    plr2bw_dispatch(&stages, true);
    assert_eq!(
        stages
            .iter()
            .filter(|s| matches!(s, RepairStage::Discard))
            .count(),
        usize::from(case == "parity"),
        "structural discard invocation"
    );
    let (projection, active) = seen.lock().unwrap().take().unwrap();
    assert_eq!(projection, f.seq + 1, "ending projected before release");
    assert_eq!(active.len(), ids.len() + 1);
    let own = active.iter().find(|(n, _)| !ids.contains(n)).unwrap().0;
    ids.push(own);
    let releases = sql
        .prepare("select id from observed_releases order by rowid")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        releases,
        ids.iter()
            .map(|n| format!("library:{n}"))
            .collect::<Vec<_>>(),
        "numeric then own"
    );
    let mut tags = plr2bw_repair_tags(before);
    tags.extend(vec![Tag::FenceReleased; ids.len()]);
    assert_eq!(f.tags(), tags);
    assert!(f.rt.active_tape_fences(UUID).is_empty());
    let receipt = plr2bw_receipts(&f.paths, f.rt.manifest().library_uuid())
        .into_iter()
        .rev()
        .find(|(tag, _)| *tag == Tag::SupersedeTail)
        .unwrap()
        .1;
    let ack = f.rt.supersede_at(at.clone()).unwrap().unwrap();
    assert_eq!(ack.session_id, Some(session));
    assert_eq!(ack.tail_file_count, 0);
    let new = snapshot();
    let after = new.tape_summary();
    assert_eq!(
        new.log_reference().0,
        f.seq + 1,
        "only the ending, no discard or reconciliation record"
    );
    assert_eq!(after.cursor, head.cursor);
    assert_eq!(after.last_media_commit, head.last_media_commit);
    assert!(after.open_session.is_none());
    let end = after.last_session_end.as_ref().unwrap();
    assert_eq!(end.session_id, session);
    if case == "named" {
        let mut expected = head.last_session_end.clone().unwrap();
        expected.proved_eod = Some(f.c);
        assert_eq!(end, &expected);
        assert!(end.crash_ack_audit_sequence.is_none());
    } else {
        assert_eq!(end.reason, SessionEndReason::CrashRecovered);
        assert_eq!(end.tail_file_count, 0);
        assert_eq!(end.crash_ack_audit_sequence, Some(receipt));
        assert_eq!(end.proved_eod, None);
    }
    let response = result.unwrap();
    let shape = if empty {
        TornTailShape::NothingReadable
    } else if case == "parity" {
        TornTailShape::CloseoutSidecar
    } else {
        TornTailShape::TornFile
    };
    plr2bw_repaired(&response, &req, shape);
    let reference = response.inspection.unwrap().native_reference.unwrap();
    assert_eq!(reference.sequence, Some(at.sequence));
    assert_eq!(reference.record_digest, Some(at.record_digest.to_vec()));
    assert_eq!(
        reference.binding.unwrap().session_id,
        Some(session.to_vec())
    );
    f.finish();
}

#[tokio::test]
async fn plr2bw_c2_session_endings() {
    for daemon in [false, true] {
        for case in ["open", "named"] {
            for empty in [false, true] {
                plr2bw_completed_case(daemon, case, empty, false).await;
            }
        }
    }
}
#[tokio::test]
async fn plr2bw_c4_structural_discard() {
    for daemon in [false, true] {
        plr2bw_completed_case(daemon, "parity", false, false).await;
    }
}
#[tokio::test]
async fn plr2bw_c5_release_order() {
    for daemon in [false, true] {
        plr2bw_completed_case(daemon, "open", false, true).await;
    }
}

fn plr2bw_text<'a>(fence: &'a recovery_log::FenceRaised, key: &str) -> &'a str {
    fence
        .detail
        .0
        .iter()
        .find_map(|e| match &e.1 {
            recovery_log::DiagnosticValue::Text(v) if e.0.as_str() == key => Some(v.as_str()),
            _ => None,
        })
        .unwrap()
}

async fn plr2bw_failed_proof(daemon: bool, case: &'static str) {
    use recovery_log::{DiagnosticValue as V, Tag};
    use remanence_chaos::model::RewriteFault;
    let copy = matches!(case, "copy" | "removed" | "failed" | "unsettled");
    let fixture = if copy {
        plr2i_with_copy("committed", 2)
    } else {
        plr2a2a_fixture("open")
    };
    let f = RepairRoute::new(fixture, daemon);
    let req = f.preview(!copy).await;
    let c = f.c;
    let failure = match case {
        "end" | "space" | "partition" | "position" => "end-not-proven",
        "timeout" | "aux" => "write-filemarks",
        _ => "stretch-differs",
    };
    f.world
        .lock()
        .unwrap()
        .drive_states
        .get_mut(&BAY)
        .unwrap()
        .rewrite_fault = match case {
        "end" => Some(RewriteFault::GoodButEndNotWritten),
        "timeout" => Some(RewriteFault::CutAfterStretch),
        "mark" => None,
        _ if failure == "stretch-differs" => Some(RewriteFault::GoodButBlockChanged { back: 1 }),
        _ => None,
    };
    if case == "aux" {
        *f.fault.lock().unwrap() = Some(FAIL_AUX);
    }
    let before = f.tags();
    let mut expected = plr2bw_repair_tags(before);
    expected.push(Tag::FenceRaised);
    let paths = f.paths.clone();
    let model = f.world.clone();
    let fault = f.fault.clone();
    let at = f.rt.current_native_reference(UUID).unwrap().unwrap();
    let tags = expected.clone();
    // H16 precedes any publication. Freeze the unchanged native view before the lease.
    let view = recovery_log::native_view::NativeTapeView::probe(
        &paths.journal_dir.join("tapes"),
        &paths.sqlite_path,
    )
    .unwrap();
    plr2bw_watch(&f.rt, false, move |rt, index, event| match event {
        RepairStage::Write(1, _) => {
            plr2bw_assert_repair_stands(rt, UUID);
            match case {
                "space" => *fault.lock().unwrap() = Some(0x11),
                "partition" => *fault.lock().unwrap() = Some(WRONG_PARTITION),
                "position" => *fault.lock().unwrap() = Some(WRONG_POSITION),
                "mark" => {
                    model.lock().unwrap().tapes.get_mut("HAND").unwrap().records[c as usize - 1] =
                        Record::Block(vec![0; BLOCK as usize])
                }
                "removed" => assert_eq!(
                    rusqlite::Connection::open(index.path())
                        .unwrap()
                        .execute(
                            "delete from object_instances where tape_uuid=?1",
                            [PLR2I_COPY]
                        )
                        .unwrap(),
                    1
                ),
                _ => (),
            }
        }
        RepairStage::Fenced => {
            assert_eq!(rt.active_tape_fences(UUID).len(), 2, "H16 tape raises");
            assert!(
                rt.standalone_drive_holds().unwrap().is_empty(),
                "H16 added a drive hold"
            );
            assert_eq!(
                plr2bw_replay(&paths, rt.manifest().library_uuid(), &view)
                    .into_iter()
                    .map(|(tag, _)| tag)
                    .collect::<Vec<_>>(),
                tags
            );
        }
        RepairStage::Diagnostic => {
            let active = rt.active_tape_fences(UUID);
            assert_eq!(active.len(), 2, "diagnosis before fence");
            assert_eq!(plr2bw_text(&active[1].1, "kind"), "repair-failure");
            assert!(active[1].1.evidence.is_some());
            if case == "failed" {
                rusqlite::Connection::open(index.path())
                    .unwrap()
                    .execute_batch("alter table object_instances rename to missing_instances")
                    .unwrap();
            }
            if case == "unsettled" {
                rt.fixture_mark_projection_dirty();
            }
        }
        _ => (),
    });
    let result = f.call(req.clone()).await;
    let stages = plr2bw_stages(&f.rt);
    if case == "failed" && stages.iter().any(|e| matches!(e, RepairStage::Diagnostic)) {
        f.connection()
            .execute_batch("alter table missing_instances rename to object_instances")
            .unwrap();
    }
    let active = f.rt.active_tape_fences(UUID);
    let (_, raised) = active
        .iter()
        .find(|(_, r)| r.detail.0.iter().any(|e| e.0.as_str() == "failure"))
        .expect("H16 missing repair-failure fence");
    let (_, repair) = active.first().expect("H16 missing repair fence");
    assert_eq!(plr2bw_text(repair, "kind"), "repair");
    assert_eq!(active.len(), 2, "settlement added an extra tape fence");
    assert!(
        f.rt.standalone_drive_holds().unwrap().is_empty(),
        "settlement added a drive hold"
    );
    assert_eq!(f.tags(), expected);
    f.assert_readable(2);
    assert_eq!(raised.at.as_ref(), Some(&at));
    assert_eq!(raised.scope, recovery_log::FenceScope::Tape(at.tape));
    assert_eq!(raised.kind, recovery_log::FenceKind::Write);
    assert_eq!(
        raised.cause,
        recovery_log::FenceCause::AppendAdmissionRefused
    );
    assert_eq!(plr2bw_text(raised, "failure"), failure);
    assert_eq!(plr2bw_text(raised, "kind"), "repair-failure");
    assert_eq!(plr2bw_text(raised, "barcode"), "HAND");
    assert_eq!(raised.detail.0[2].1, V::Unsigned(c));
    assert_eq!(raised.detail.0[3].1, V::Unsigned(0));
    assert_eq!(
        raised.detail.0.last().unwrap().1,
        V::Bytes(recovery_log::Blob(vec![0xc7; 16]))
    );
    let diff = failure == "stretch-differs";
    let keys = raised
        .detail
        .0
        .iter()
        .map(|e| e.0.as_str())
        .collect::<Vec<_>>();
    let mut want = vec![
        "answer",
        "barcode",
        "boundary_lba",
        "boundary_partition",
        "failure",
    ];
    if diff {
        want.push("files");
    }
    want.push("kind");
    if diff {
        want.push("positions");
    }
    want.push("session_id");
    assert_eq!(keys, want);
    let ev = plr2bw_dispatch(&stages, true);
    let evidence = raised.evidence.as_ref().unwrap();
    let answer = plr2bw_text(raised, "answer");
    assert!(!answer.is_empty());
    assert_eq!(*f.fault.lock().unwrap(), None);
    let commands = f.commands.lock().unwrap().clone();
    plr2bw_one_mark(&commands);
    let ops = commands
        .iter()
        .skip_while(|cmd| cmd[0] != 0x10)
        .map(|cmd| cmd[0])
        .collect::<Vec<_>>();
    let proof = [
        0x10, 0x34, 1, 0x92, 0x34, 8, 8, 1, 0x92, 0x34, 8, 8, 0x11, 0x34,
    ];
    let count = match case {
        "timeout" => {
            assert!(answer.contains("host timeout"), "{answer}");
            assert_eq!(
                evidence.host_status,
                Some(remanence_scsi::error::SG_ERR_DID_TIME_OUT)
            );
            1
        }
        "aux" => {
            assert_eq!(
                ev.fact,
                remanence_library::outcome::CompletionFact::PostTransferFailure
            );
            assert!(ev.post_transfer.as_ref().unwrap().failed);
            assert!(
                answer.contains("auxiliary READ POSITION failed"),
                "{answer}"
            );
            2
        }
        "end" => 12,
        "space" => {
            assert!(answer.contains("SPACE to end of data"), "{answer}");
            13
        }
        "partition" | "position" => {
            assert!(answer.contains("SPACE returned"), "{answer}");
            14
        }
        _ => 7,
    };
    assert_eq!(ops, &proof[..count], "{case}");
    if failure == "write-filemarks" {
        assert_eq!(evidence, &recovery_log::CompletionEvidence::from(ev));
    }
    assert!(matches!(
        stages.as_slice(),
        [
            RepairStage::Prepared,
            RepairStage::Before(1),
            RepairStage::Sample { .. },
            RepairStage::Before(2),
            RepairStage::Sample { .. },
            RepairStage::Permit,
            RepairStage::Write(1, _),
            RepairStage::Fenced,
            ..
        ]
    ));
    assert_eq!(stages.len(), 8 + usize::from(diff));
    let status = result.unwrap_err();
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    let text = status.message();
    let position = c - if case == "mark" { 1 } else { 2 };
    let expected_answer = match case {
        "end" => format!("READ at LBA {c} answered 03/11/00"),
        "space" => "SPACE to end of data answered host timeout".into(),
        "partition" => format!("SPACE returned 1:{c}, expected 0:{c}"),
        "position" => format!("SPACE returned 0:{}, expected 0:{c}", c ^ 1),
        "timeout" => "WRITE FILEMARKS answered host timeout".into(),
        "aux" => concat!(
            "WRITE FILEMARKS answered auxiliary READ POSITION failed ",
            "(transport error (completion unknown): SG_IO transport error: ",
            "status=0x00 host_status=0x0003 driver_status=0x0000 info=0x00000001)"
        )
        .into(),
        _ => format!("READ at LBA {position} answered a different block of {BLOCK} bytes"),
    };
    assert_eq!(answer, expected_answer);
    assert!(
        text.starts_with(&format!("TornTailRepairFailed: {failure}. {answer}.")),
        "{text}"
    );
    assert!(text.ends_with(
        "The tape stays closed for writing and readable. run supersede-tail again to resume or inspect the repair."
    ));
    let differences = if diff {
        assert!(matches!(stages.last(), Some(RepairStage::Diagnostic)));
        assert_eq!(plr2bw_text(raised, "positions"), position.to_string());
        assert_eq!(plr2bw_text(raised, "files"), format!("object {}", f.id));
        let assessment = match case {
            "copy" => "copy recorded on COPY",
            "removed" => "no copy stands now",
            "mark" => "no data file",
            "failed" => "condition unknown (index prepare native object copy query: no such table: object_instances)",
            "unsettled" => "condition unknown (unsettled catalogue or pending library record)",
            _ => "original held (statement)",
        };
        assert!(
            text.contains(&format!(
                "LBA {position}, object {}, a different block of {BLOCK} bytes, {assessment}",
                f.id
            )),
            "per-file answer: {text}"
        );
        if case == "failed" {
            assert!(text.contains("object_instances"), "{text}");
        }
        format!(
            " LBA {position}, object {}, a different block of {BLOCK} bytes, {assessment}.",
            f.id
        )
    } else {
        String::new()
    };
    assert_eq!(text, format!("TornTailRepairFailed: {failure}. {expected_answer}.{differences} The tape stays closed for writing and readable. run supersede-tail again to resume or inspect the repair."));
    if case == "changed" {
        // Keep this very mount and issue another complete confirmation.
        let prior = f.tags();
        let reply = f.call(req).await;
        let ops = f
            .commands
            .lock()
            .unwrap()
            .iter()
            .map(|c| c[0])
            .collect::<Vec<_>>();
        plr2br_error(reply, &plr2br_changed(active[0].0));
        assert!(ops.iter().all(|op| !matches!(op, 0x0a | 0x10 | 0x19)));
        plr2br_rules(&f, &[0x92, 0x34, 8, 8]);
        assert_eq!(f.rt.active_tape_fences(UUID), active);
        assert_eq!(f.tags(), prior);
    }
    f.finish();
}

#[tokio::test]
async fn plr2bw_c3_stretch_differs_and_later_call() {
    for daemon in [false, true] {
        plr2bw_failed_proof(daemon, "changed").await;
    }
}
#[tokio::test]
async fn plr2bw_c3_end_not_proven() {
    for daemon in [false, true] {
        plr2bw_failed_proof(daemon, "end").await;
    }
}
#[tokio::test]
async fn plr2bw_c3_failed_space() {
    for daemon in [false, true] {
        plr2bw_failed_proof(daemon, "space").await;
    }
}
#[tokio::test]
async fn plr2bw_c3_stopped_space_wrong_position() {
    for daemon in [false, true] {
        for case in ["partition", "position"] {
            plr2bw_failed_proof(daemon, case).await;
        }
    }
}
#[tokio::test]
async fn plr2bw_c3_timeout() {
    for daemon in [false, true] {
        plr2bw_failed_proof(daemon, "timeout").await;
    }
}
#[tokio::test]
async fn plr2bw_c3_auxiliary_failure() {
    for daemon in [false, true] {
        plr2bw_failed_proof(daemon, "aux").await;
    }
}
#[tokio::test]
async fn plr2bw_c15_assess_after_fence() {
    for daemon in [false, true] {
        for case in ["copy", "removed", "mark", "failed", "unsettled"] {
            plr2bw_failed_proof(daemon, case).await;
        }
    }
}
#[tokio::test]
async fn plr2bw_c3_ew_and_eom() {
    for daemon in [false, true] {
        for code in [EARLY_WARNING, EARLY_EOM] {
            let f = RepairRoute::new(plr2a2a_fixture("open"), daemon);
            let req = f.preview(true).await;
            let tags = f.tags();
            *f.fault.lock().unwrap() = Some(code);
            plr2bw_watch(&f.rt, false, |_, _, _| {});
            let result = f.call(req.clone()).await;
            let stages = plr2bw_stages(&f.rt);
            plr2bw_completed_commands(&f.commands.lock().unwrap().clone(), f.c);
            assert_eq!(*f.fault.lock().unwrap(), None);
            assert!(!plr2bw_dispatch(&stages, true).failed);
            assert_eq!(f.tags(), plr2bw_success_tags(tags));
            plr2bw_repaired(&result.unwrap(), &req, crate::pb::TornTailShape::TornFile);
            f.finish();
        }
    }
}
#[tokio::test]
async fn plr2bw_c3_gate_not_issued() {
    for daemon in [false, true] {
        let f = RepairRoute::new(plr2a2a_fixture("open"), daemon);
        let req = f.preview(true).await;
        let tags = f.tags();
        plr2bw_watch(&f.rt, true, |_, _, _| {});
        let result = f.call(req).await;
        let stages = plr2bw_stages(&f.rt);
        assert_eq!(
            f.rt.active_tape_fences(UUID).len(),
            1,
            "NotIssued added a failure fence"
        );
        plr2bw_assert_repair_stands(&f.rt, UUID);
        assert_eq!(f.tags(), plr2bw_repair_tags(tags));
        plr2bw_dispatch(&stages, false);
        assert!(matches!(stages.last(), Some(RepairStage::Write(0, _))));
        assert!(f.commands.lock().unwrap().iter().all(|cmd| cmd[0] != 0x10));
        let error = result.unwrap_err();
        assert!(
            error
                .message()
                .starts_with("repair WRITE FILEMARKS not issued:"),
            "{error}"
        );
        f.finish();
    }
}

#[tokio::test]
async fn plr2bw_c9_ambiguous_ending() {
    use recovery_log::FenceCause;
    use remanence_chaos::file_model::{FileEvent, MemoryDirectory};
    for daemon in [false, true] {
        let fixture = plr2a2a_fixture("open");
        let tapes = fixture.state.paths().journal_dir.join("tapes");
        let files = MemoryDirectory::default();
        for entry in std::fs::read_dir(&tapes).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                files.seed(path.clone(), std::fs::read(&path).unwrap());
            }
        }
        let _registration = remanence_library::durable_file::test_support::register(
            tapes.clone(),
            Arc::new(files.clone()),
        );
        let f = RepairRoute::new(fixture, daemon);
        let req = f.preview(true).await;
        let authority =
            remanence_state::TapeAuthority::open(&tapes, UUID, &f.paths.sqlite_path).unwrap();
        let target = remanence_state::authority::fixtures::publication_target(&authority);
        // The failed sync fences the native store. Replay the library
        // against the last unambiguous prefix saved before dispatch.
        let view =
            recovery_log::native_view::NativeTapeView::probe(&tapes, &f.paths.sqlite_path).unwrap();
        let mut expected = plr2bw_repair_tags(f.tags());
        expected.extend(vec![
            recovery_log::Tag::FenceRaised;
            if daemon { 1 } else { 2 }
        ]);
        drop(authority);
        let backend = files.clone();
        let observed = Arc::new(Mutex::new(0));
        let syncs = observed.clone();
        let arm = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let enabled = arm.clone();
        plr2bw_watch(&f.rt, false, move |_, _, stage| {
            if matches!(stage, RepairStage::Write(1, _)) {
                enabled.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        files.observe(Some(Arc::new(move |event| {
            if let FileEvent::BeforeSync(path) = event {
                if arm.load(std::sync::atomic::Ordering::Acquire) && target.matches(&path) {
                    *syncs.lock().unwrap() += 1;
                    backend.fail_next_sync(&path).unwrap();
                }
            }
        })));
        let result = f.call(req).await;
        files.observe(None);
        plr2bw_completed_commands(&f.commands.lock().unwrap().clone(), f.c);
        plr2bw_dispatch(&plr2bw_stages(&f.rt), true);
        assert_eq!(*observed.lock().unwrap(), 1);
        let holds = f.rt.standalone_drive_holds().unwrap();
        let endpoints = holds
            .iter()
            .filter(|h| h.cause == FenceCause::AuthorityAmbiguous)
            .map(|h| h.drive_serial.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            endpoints,
            if daemon { vec![] } else { vec![SERIAL] },
            "ambiguous standalone endpoint"
        );
        let active = f.rt.active_tape_fences(UUID);
        assert_eq!(plr2bw_text(&active[0].1, "kind"), "repair");
        assert_eq!(active[1].1.cause, FenceCause::AuthorityAmbiguous);
        assert_eq!(active.len(), 2);
        assert_eq!(holds.len(), usize::from(!daemon));
        let actual = plr2bw_replay(&f.paths, f.rt.manifest().library_uuid(), &view);
        assert_eq!(
            actual.into_iter().map(|(tag, _)| tag).collect::<Vec<_>>(),
            expected
        );
        let rows = f
            .index
            .tape_io_matching_fences(Some(&UUID), Some("HAND"), None)
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(!f.rt.tape_io_fences_pass(
            &rows,
            Some(&UUID),
            remanence_state::library_runtime::TapeIoPass::Read
        ));
        assert_eq!(result.unwrap_err().code(), tonic::Code::Unavailable);
        f.finish();
    }
}

const PLR2BW_OTHER: TapeUuid = [0x42; 16];

/// A copy with its own closed native commit, suitable for real reprojection.
fn plr2bw_native_copy() -> Plr2a2aFixture {
    use remanence_state::authority::{TapeAuthorityView, TapeAuthorityWriter};
    let mut f = plr2a2a_fixture("open");
    plr2i_provision(&mut f, PLR2I_COPY, "COPY");
    let paths = f.state.paths();
    let open = |tape| {
        remanence_state::TapeAuthority::open(
            paths.journal_dir.join("tapes"),
            tape,
            &paths.sqlite_path,
        )
        .unwrap()
    };
    let mut report = open(UUID)
        .acquire_exclusive()
        .unwrap()
        .replay_commits()
        .unwrap()
        .pop()
        .unwrap();
    report.tape_uuid = PLR2I_COPY;
    for payload in &mut report.payloads {
        payload.instance.tape_uuid = PLR2I_COPY;
    }
    let copy = open(PLR2I_COPY);
    let mut writer = copy.acquire_exclusive().unwrap();
    writer.publish_report(&report).unwrap();
    let rt = f.state.library_runtime();
    rt.refresh_native(&writer.freeze().unwrap()).unwrap();
    rt.catch_up().unwrap();
    assert!(rt.projection_lag(PLR2I_COPY).is_none());
    assert!(f
        .state
        .write_handle()
        .find_native_object_instances(&plr2i_id(&f))
        .unwrap()
        .iter()
        .any(|row| row.tape_uuid == PLR2I_COPY && row.status == "committed"));
    f
}

fn plr2bw_lag_copy(rt: &RepairRuntime, paths: &remanence_state::StatePaths) {
    use remanence_state::authority::TapeAuthorityView;
    let copy = remanence_state::TapeAuthority::open(
        paths.journal_dir.join("tapes"),
        PLR2I_COPY,
        &paths.sqlite_path,
    )
    .unwrap();
    let mut writer = copy.acquire_exclusive().unwrap();
    let session = writer
        .freeze()
        .unwrap()
        .tape_summary()
        .open_session
        .as_ref()
        .unwrap()
        .session_id;
    writer
        .end_session(
            session,
            PLR2I_TIME.into(),
            remanence_state::tape_log::SessionEndReason::CleanClose,
            None,
            std::iter::empty(),
        )
        .unwrap();
    rt.refresh_native(&writer.freeze().unwrap()).unwrap();
    let sql = rusqlite::Connection::open(&paths.sqlite_path).unwrap();
    sql.execute_batch(&format!(
        "CREATE TRIGGER fail_copy BEFORE INSERT ON tape_projection_sources
         WHEN NEW.tape_uuid = X'{}' BEGIN SELECT RAISE(ABORT, 'lagging copy'); END;",
        uuid::Uuid::from_bytes(PLR2I_COPY).simple()
    ))
    .unwrap();
    rt.catch_up().unwrap();
    assert!(rt
        .projection_lag(PLR2I_COPY)
        .unwrap()
        .contains("lagging copy"));
}

#[derive(Debug)]
struct RepairReading {
    changes: u64,
    version: u64,
    pending: Option<TapeUuid>,
    unsettled: bool,
    condition: crate::pb::TornTailCondition,
    selected: Option<TapeUuid>,
}

fn plr2bw_readings(stages: &[RepairStage], expected: usize) -> Vec<RepairReading> {
    let readings = stages
        .iter()
        .filter_map(|s| {
            let RepairStage::Sample {
                stamp,
                pending,
                unsettled,
                outcomes,
            } = s
            else {
                return None;
            };
            let (changes, version) = stamp.expect("coherent SQL reading");
            let [(file, selected)] = outcomes.as_slice() else {
                panic!("one protected file: {outcomes:?}")
            };
            Some(RepairReading {
                changes,
                version,
                pending: *pending,
                unsettled: *unsettled,
                condition: file.condition(),
                selected: *selected,
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        readings.len(),
        expected,
        "number of whole-stretch samples: {stages:?}"
    );
    assert_eq!(
        stages
            .iter()
            .filter_map(|s| if let RepairStage::Before(n) = s {
                Some(*n)
            } else {
                None
            })
            .collect::<Vec<_>>(),
        (1..=expected).collect::<Vec<_>>()
    );
    readings
}

fn plr2bw_changed(error: &tonic::Status, details: &str) {
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(),format!("TornTailConditionChanged: {details}. Nothing was written. The tape stays closed for writing and readable. Run supersede-tail again to resume or inspect the repair."));
}

async fn plr2bw_copy_change(daemon: bool, case: &'static str) {
    use crate::pb::TornTailCondition::{CopyElsewhere, StatementNeeded};
    let mut fixture = if case == "lag" {
        plr2bw_native_copy()
    } else {
        plr2i_with_copy("committed", 2)
    };
    if case == "alternate" {
        plr2i_provision(&mut fixture, PLR2BW_OTHER, "OTHER");
        plr2i_instance(&fixture, PLR2BW_OTHER, "committed", 2);
    }
    let f = RepairRoute::new(fixture, daemon);
    let req = f.preview(false).await;
    let before = f.tags();
    let paths = f.paths.clone();
    plr2bw_watch(&f.rt, false, move |rt, index, stage| match (case, stage) {
        ("only" | "alternate", RepairStage::Before(2)) | ("typed", RepairStage::Before(1)) => {
            let n = plr2bw_raise(rt, PLR2I_COPY, 2, None, false);
            if case == "typed" {
                let sql = rusqlite::Connection::open(index.path()).unwrap();
                assert_eq!(
                    sql.execute(
                        "delete from tape_io_fences where quarantine_id=?1",
                        [format!("library:{n}")]
                    )
                    .unwrap(),
                    1
                );
            }
        }
        ("typed", RepairStage::Sample { .. }) => {
            let standing = &rt.copy_standing(&[PLR2I_COPY])[&PLR2I_COPY];
            assert!(
                standing.fenced
                    && !standing.lagging
                    && !standing.dirty_tape
                    && !standing.projection_dirty
            );
            assert!(index
                .tape_io_matching_fences(Some(&PLR2I_COPY), None, None)
                .unwrap()
                .is_empty());
        }
        ("lag", RepairStage::Before(1)) => plr2bw_lag_copy(rt, &paths),
        ("lag", RepairStage::Before(2)) => {
            assert!(rt.projection_lag(PLR2I_COPY).is_some());
            rusqlite::Connection::open(index.path())
                .unwrap()
                .execute_batch("drop trigger fail_copy")
                .unwrap();
        }
        ("lag", RepairStage::CatchUp) => assert!(rt.projection_lag(PLR2I_COPY).is_none()),
        _ => (),
    });
    let result = f.call(req).await;
    let stages = plr2bw_stages(&f.rt);
    let readings = plr2bw_readings(&stages, 2);
    let [a, b] = &readings[..] else {
        unreachable!()
    };
    if case == "typed" {
        assert!(
            result
                .as_ref()
                .is_err_and(|e| e.message().starts_with("TornTailOriginalNeeded:")),
            "typed-only fence requires original: {result:?}"
        );
        assert_eq!((a.changes, a.version), (b.changes, b.version));
        assert!(readings.iter().all(|r| !r.unsettled
            && r.pending.is_none()
            && r.condition == StatementNeeded
            && r.selected.is_none()));
    } else {
        assert_ne!((a.changes, a.version), (b.changes, b.version));
        let copy = format!(
            "TORN_TAIL_CONDITION_COPY_ELSEWHERE on {}",
            uuid::Uuid::from_bytes(PLR2I_COPY)
        );
        let needs = "TORN_TAIL_CONDITION_STATEMENT_NEEDED";
        let (old, new) = match case {
            "alternate" => (
                copy,
                format!(
                    "TORN_TAIL_CONDITION_COPY_ELSEWHERE on {}",
                    uuid::Uuid::from_bytes(PLR2BW_OTHER)
                ),
            ),
            "lag" => (needs.into(), copy),
            _ => (copy, needs.into()),
        };
        assert_eq!(
            (a.condition, a.selected),
            if case == "lag" {
                (StatementNeeded, None)
            } else {
                (CopyElsewhere, Some(PLR2I_COPY))
            }
        );
        assert_eq!(
            (b.condition, b.selected),
            match case {
                "only" => (StatementNeeded, None),
                "alternate" => (CopyElsewhere, Some(PLR2BW_OTHER)),
                _ => (CopyElsewhere, Some(PLR2I_COPY)),
            }
        );
        assert_eq!(a.unsettled, case == "lag");
        assert!(!b.unsettled);
        assert_eq!(
            stages
                .iter()
                .filter(|s| matches!(s, RepairStage::CatchUp))
                .count(),
            usize::from(case == "lag")
        );
        plr2bw_changed(
            result.as_ref().unwrap_err(),
            &format!("object {} changed from {old} to {new}", f.id),
        );
    }
    f.assert_decision_refusal(&stages, before, usize::from(case != "lag"));
    f.finish();
}

#[tokio::test]
async fn plr2bw_c10_sole_and_alternate() {
    for case in ["alternate", "only"] {
        for daemon in [false, true] {
            plr2bw_copy_change(daemon, case).await;
        }
    }
}

#[tokio::test]
async fn plr2bw_c10_protected_placement() {
    for daemon in [false, true] {
        let f = RepairRoute::new(plr2a2a_fixture("open"), daemon);
        let req = f.preview(true).await;
        let before = f.tags();
        plr2bw_watch(&f.rt, false, |_, index, stage| {
            if matches!(stage, RepairStage::Before(1)) {
                let sql = rusqlite::Connection::open(index.path()).unwrap();
                assert_eq!(sql.execute("update tape_files set object_id=?1 where tape_uuid=?2 and object_id is not null",rusqlite::params![PLR2A2A_SECOND,UUID]).unwrap(),1);
            }
        });
        let result = f.call(req).await;
        let stages = plr2bw_stages(&f.rt);
        let text = result
            .as_ref()
            .err()
            .map(tonic::Status::message)
            .unwrap_or_default();
        assert!(
            text.starts_with("TornTailConditionChanged: protected placement changed from file ")
                && text.contains(&f.id)
                && text.contains(&format!("to file 1 object {PLR2A2A_SECOND}")),
            "first differing protected file: {text}"
        );
        assert!(matches!(
            stages.as_slice(),
            [RepairStage::Prepared, RepairStage::Before(1)]
        ));
        f.assert_decision_refusal(&stages, before, 0);
        f.finish();
    }
}

#[tokio::test]
async fn plr2bw_c11_real_copy_lag() {
    for daemon in [false, true] {
        plr2bw_copy_change(daemon, "lag").await;
    }
}
#[tokio::test]
async fn plr2bw_c12_decision_typed_only() {
    for daemon in [false, true] {
        plr2bw_copy_change(daemon, "typed").await;
    }
}

async fn plr2bw_stamps(daemon: bool, case: &'static str) {
    use crate::pb::TapeIndexVerificationState as Verification;
    let fixture = plr2i_with_copy("committed", 2);
    let mut writer = fixture.state.write_handle();
    let f = RepairRoute::new(fixture, daemon);
    let req = f.preview(false).await;
    let before = f.tags();
    let sql = f.connection();
    plr2bw_watch(&f.rt, false, move |rt, _, event| {
        let RepairStage::Before(n) = *event else {
            return;
        };
        if case == "dirty" && n == 1 {
            rt.fixture_mark_projection_dirty();
        }
        if case == "same" && n == 2 {
            writer
                .record_tape_io_fence(remanence_state::TapeIoFenceInput {
                    tape_uuid: PLR2BW_OTHER,
                    barcode: None,
                    reason: "transfer_error".into(),
                    evidence_json: None,
                })
                .unwrap();
        }
        if case == "once" && n == 2 || case == "every" && n > 1 {
            for state in [
                Verification::RecoveryRequired,
                Verification::VerifiedComplete,
            ] {
                assert!(sql.is_autocommit());
                assert_eq!(
                    sql.execute(
                        "update tapes set last_verification_state=?1 where tape_uuid=?2",
                        rusqlite::params![state as i32, PLR2I_COPY]
                    )
                    .unwrap(),
                    1
                );
            }
        }
    });
    let result = f.call(req.clone()).await;
    let stages = plr2bw_stages(&f.rt);
    if case == "dirty" {
        assert!(
            matches!(
                stages.as_slice(),
                [
                    RepairStage::Prepared,
                    RepairStage::Before(1),
                    RepairStage::Sample {
                        unsettled: true,
                        ..
                    },
                    RepairStage::Before(2),
                    RepairStage::CatchUp,
                    RepairStage::Sample {
                        unsettled: false,
                        ..
                    },
                    ..
                ]
            ),
            "catch-up before sample two: {stages:?}"
        );
    }
    let readings = plr2bw_readings(
        &stages,
        match case {
            "stable" => 2,
            "every" => 5,
            _ => 3,
        },
    );
    assert!(
        readings.iter().all(|r| r.selected == Some(PLR2I_COPY)
            && r.pending.is_none()
            && r.condition == crate::pb::TornTailCondition::CopyElsewhere),
        "{readings:?}"
    );
    for (i, pair) in readings.windows(2).enumerate() {
        let (a, b) = (&pair[0], &pair[1]);
        if case == "dirty" && i == 0 {
            continue;
        }
        assert!(!a.unsettled && !b.unsettled);
        assert_eq!(a.changes != b.changes, case == "same" && i == 0);
        assert_eq!(
            a.version != b.version,
            case == "every" || case == "once" && i == 0
        );
    }
    if case == "every" {
        f.assert_decision_refusal(&stages, before, 0);
        plr2bw_changed(
            &result.unwrap_err(),
            "the catalogue changed under every reading",
        );
    } else {
        plr2bw_dispatch(&stages, true);
        plr2bw_completed_commands(&f.commands.lock().unwrap().clone(), f.c);
        assert_eq!(f.tags(), plr2bw_success_tags(before));
        let reply = result.unwrap();
        plr2bw_repaired(&reply, &req, crate::pb::TornTailShape::TornFile);
        let file = &reply.inspection.unwrap().stretch.unwrap().files[0];
        plr2i_condition(
            file,
            crate::pb::TornTailCondition::CopyElsewhere,
            Some("COPY"),
            Some(PLR2I_TIME),
        );
    }
    f.finish();
}

#[tokio::test]
async fn plr2bw_c13_stable_copy() {
    for daemon in [false, true] {
        plr2bw_stamps(daemon, "stable").await;
    }
}
#[tokio::test]
async fn plr2bw_c14_external_reversion() {
    for daemon in [false, true] {
        for case in ["once", "every"] {
            plr2bw_stamps(daemon, case).await;
        }
    }
}
#[tokio::test]
async fn plr2bw_c14_same_handle() {
    for daemon in [false, true] {
        plr2bw_stamps(daemon, "same").await;
    }
}
#[tokio::test]
async fn plr2bw_c14_dirty_projection() {
    for daemon in [false, true] {
        plr2bw_stamps(daemon, "dirty").await;
    }
}

fn plr2bw_hold_record(rt: &RepairRuntime, subject: TapeUuid, changer: bool) {
    use recovery_log::{self as lib, fold::Scope};
    let at = rt.current_native_reference(subject).unwrap().unwrap();
    let operation = [0x69; 16];
    // The target already has the repair acknowledgement. Give a copy
    // or an unrelated tape its own genuine source-dependent verdict.
    if subject != UUID {
        rt.append(|a, v| {
            a.verification_verdict(
                lib::VerificationVerdict {
                    tape: at.tape,
                    at: Some(at.clone()),
                    outcome: lib::VerificationOutcome::VerifiedComplete,
                    operation,
                    damaged: lib::Bounded(vec![]),
                    unprotected: None,
                    modes: 1,
                    edition_digest: None,
                    progress: None,
                },
                AuditActor::System,
                SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
    }
    if changer {
        rt.append(|a, v| {
            a.motion_intent(
                lib::MotionIntent {
                    command: [0x67; 16],
                    parent_operation: Some(operation),
                    tape: Some(at.tape),
                    motion: lib::Motion::Move(lib::Move {
                        library_serial: "UNUSED".into(),
                        source: 0x400,
                        destination: BAY,
                    }),
                    inventory_generation: None,
                    readiness_generation: None,
                },
                AuditActor::System,
                SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
    }
    let label = rt.tape_state(subject).unwrap().label.unwrap();
    let queue = rt.fixture_hold_pending(at.clone());
    let record = queue.iter().find(|p| p.key.as_ref() == Some(&at)).unwrap();
    assert_eq!(
        record.tag,
        if subject == UUID {
            lib::Tag::SupersedeTail
        } else {
            lib::Tag::VerificationVerdict
        }
    );
    assert!(record.scope.contains(&Scope::Tape(subject)));
    assert!(record.scope.contains(&Scope::Label(label)));
    if changer {
        assert!(queue.iter().any(|p| p.tag == lib::Tag::MotionIntent
            && p.scope.contains(&Scope::Library("UNUSED".into()))));
    }
}

#[tokio::test]
async fn plr2bw_c14_pending() {
    use remanence_state::authority::TapeAuthorityView;
    for daemon in [false, true] {
        for (subject, changer) in [
            (PLR2I_COPY, false),
            (UUID, false),
            (PLR2BW_OTHER, true),
            (PLR2BW_OTHER, false),
        ] {
            let mut fixture = plr2bw_native_copy();
            if subject == PLR2BW_OTHER {
                plr2i_provision(&mut fixture, subject, "OTHER");
                let paths = fixture.state.paths();
                let authority = remanence_state::TapeAuthority::open(
                    paths.journal_dir.join("tapes"),
                    subject,
                    &paths.sqlite_path,
                )
                .unwrap();
                let mut writer = authority.acquire_exclusive().unwrap();
                writer
                    .publish_initialized(
                        BLOCK,
                        None,
                        remanence_parity::CommitCursor {
                            partition: 0,
                            lba: 2,
                        },
                    )
                    .unwrap();
                let rt = fixture.state.library_runtime();
                rt.refresh_native(&writer.freeze().unwrap()).unwrap();
                rt.catch_up().unwrap();
            }
            let f = RepairRoute::new(fixture, daemon);
            let req = f.preview(false).await;
            let before = f.tags();
            plr2bw_watch(&f.rt, false, move |rt, _, event| {
                if matches!(event, RepairStage::Before(1)) {
                    plr2bw_hold_record(rt, subject, changer);
                }
            });
            let result = f.call(req.clone()).await;
            let stages = plr2bw_stages(&f.rt);
            let matching = subject != PLR2BW_OTHER || changer;
            let readings = plr2bw_readings(&stages, if matching { 5 } else { 2 });
            let named = if changer { UUID } else { subject };
            assert!(
                readings.iter().all(|r| r.selected == Some(PLR2I_COPY)
                    && r.pending == matching.then_some(named)
                    && !r.unsettled),
                "{readings:?}"
            );
            if matching {
                f.assert_decision_refusal(&stages, before, 0);
                plr2bw_changed(
                    &result.unwrap_err(),
                    &format!(
                        "a pending library record names tape {}",
                        uuid::Uuid::from_bytes(named)
                    ),
                );
            } else {
                plr2bw_dispatch(&stages, true);
                plr2bw_completed_commands(&f.commands.lock().unwrap().clone(), f.c);
                plr2bw_repaired(&result.unwrap(), &req, crate::pb::TornTailShape::TornFile);
                assert_eq!(f.tags(), plr2bw_success_tags(before));
            }
            f.finish();
        }
    }
}

#[tokio::test]
async fn plr2bw_c1_refuse_failed_final_approach() {
    for daemon in [false, true] {
        for failure in [0x92, ALTER_PARTITION, ALTER_POSITION] {
            let f = RepairRoute::new(plr2a2a_fixture("open"), daemon);
            let req = f.preview(true).await;
            let tags = f.tags();
            let fault = f.fault.clone();
            plr2bw_watch(&f.rt, false, move |_, _, event| {
                if matches!(event, RepairStage::Prepared) {
                    *fault.lock().unwrap() = Some(failure);
                }
            });
            let result = f.call(req).await;
            assert!(matches!(
                plr2bw_stages(&f.rt).as_slice(),
                [RepairStage::Prepared]
            ));
            assert_eq!(f.tags(), plr2bw_repair_tags(tags));
            plr2bw_assert_repair_stands(&f.rt, UUID);
            let commands = f.commands.lock().unwrap().clone();
            assert!(commands.iter().all(|c| !matches!(c[0], 0x0a | 0x10 | 0x19)));
            let locate = commands.iter().rev().find(|c| c[0] == 0x92).unwrap();
            assert_eq!(plr2i_located(locate), f.c - 1);
            let error = result.unwrap_err();
            assert!(error.message().starts_with("repair LOCATE"), "{error}");
            f.finish();
        }
    }
}

/// Prove H16 committed even when only its projection is rejected, before checking diagnostics.
async fn plr2bw_3fr1_unconfirmed_raise(daemon: bool, mark: bool) {
    use remanence_chaos::model::RewriteFault;
    let fixture = if mark {
        plr2a2a_fixture("open")
    } else {
        plr2i_with_copy("committed", 2)
    };
    let f = RepairRoute::new(fixture, daemon);
    let req = f.preview(mark).await;
    let c = f.c;
    let id = f.id.clone();
    if !mark {
        f.world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .rewrite_fault = Some(RewriteFault::GoodButBlockChanged { back: 1 });
    }
    let model = f.world.clone();
    plr2bw_watch(&f.rt, false, move |_, index, event| {
        if matches!(event, RepairStage::Write(1, _)) {
            if mark {
                model.lock().unwrap().tapes.get_mut("HAND").unwrap().records[c as usize - 1] =
                    remanence_chaos::model::Record::Block(vec![0; BLOCK as usize]);
            }
            rusqlite::Connection::open(index.path()).unwrap().execute_batch(
                "CREATE TRIGGER plr2bw_fail_f BEFORE INSERT ON tape_io_fences BEGIN SELECT RAISE(ABORT, 'FR1 failure fence projection'); END;"
            ).unwrap();
        }
    });
    let result = f.call(req).await;
    let stages = plr2bw_stages(&f.rt);
    f.connection()
        .execute_batch("DROP TRIGGER plr2bw_fail_f")
        .unwrap();
    f.rt.catch_up().unwrap();
    let active = f.rt.active_tape_fences(UUID);
    assert!(active
        .iter()
        .any(|(_, r)| plr2bw_text(r, "kind") == "repair"));
    let (_, failed) = active
        .iter()
        .find(|(_, r)| plr2bw_text(r, "kind") == "repair-failure")
        .expect("F must have committed before projection failed");
    let answer = plr2bw_text(failed, "answer");
    let position = c - if mark { 1 } else { 2 };
    assert_eq!(
        answer,
        format!("READ at LBA {position} answered a different block of {BLOCK} bytes")
    );
    assert_eq!(active.len(), 2);
    let status = result.unwrap_err();
    let code = status.code();
    let message = status.message().to_owned();
    let write = stages
        .iter()
        .position(|s| matches!(s, RepairStage::Write(1, _)))
        .unwrap();
    assert!(
        !stages[write + 1..].iter().any(|s| matches!(
            s,
            RepairStage::Fenced | RepairStage::Diagnostic | RepairStage::Sample { .. }
        )),
        "{stages:?}"
    );
    let cause = "index project TapeIoFenceRaised audit record: FR1 failure fence projection";
    if let RepairOwner::Mounted(mut mounted) = f.owner {
        let finish = mounted.actor.finish();
        let error = finish.expect_err("audit error must be latched");
        assert_eq!(error.status.code(), tonic::Code::Internal);
        assert_eq!(
            error.status.message(),
            format!("drive audit failed: {}", tonic::Status::internal(cause))
        );
    }
    assert_eq!(code, tonic::Code::Unavailable);
    let prefix =
        format!("TornTailRepairFailed: {answer}. Cannot confirm durable repair-failure fence (");
    assert!(message.starts_with(&prefix), "{message}");
    assert!(
        message.contains("FR1 failure fence projection"),
        "{message}"
    );
    let condition = if mark {
        "no data file"
    } else {
        "condition unknown (repair-failure fence not confirmed)"
    };
    let ending = format!(" LBA {position}, object {id}, a different block of {BLOCK} bytes, {condition}. The tape stays closed for writing and readable. run supersede-tail again to resume or inspect the repair.");
    let main = format!("TornTailRepairFailed: {answer}. Cannot confirm durable repair-failure fence ({cause}).{ending}");
    let expected = if daemon {
        main
    } else {
        format!("{main}; additionally failed to settle session audit: {cause}")
    };
    assert_eq!(message, expected, "missing difference sentence: {message}");
}

#[tokio::test]
async fn plr2bw_3fr1_unconfirmed_raise_mounted() {
    plr2bw_3fr1_unconfirmed_raise(false, false).await;
}

#[tokio::test]
async fn plr2bw_3fr1_unconfirmed_raise_daemon() {
    plr2bw_3fr1_unconfirmed_raise(true, false).await;
}

#[tokio::test]
async fn plr2bw_3fr1_unconfirmed_raise_mark_mounted() {
    plr2bw_3fr1_unconfirmed_raise(false, true).await;
}
#[tokio::test]
async fn plr2bw_3fr1_unconfirmed_raise_mark_daemon() {
    plr2bw_3fr1_unconfirmed_raise(true, true).await;
}

/// Queue a verdict on O and an alarm inheriting O's historical label after transfer to B.
fn plr2bw_3fr2_label_fixture() -> (Plr2a2aFixture, recovery_log::DecisionRef) {
    use remanence_state::authority::TapeAuthorityView;
    let mut fixture = plr2bw_native_copy();
    plr2i_provision(&mut fixture, PLR2BW_OTHER, "OTHER");
    let paths = fixture.state.paths();
    {
        let authority = remanence_state::TapeAuthority::open(
            paths.journal_dir.join("tapes"),
            PLR2BW_OTHER,
            &paths.sqlite_path,
        )
        .unwrap();
        let mut writer = authority.acquire_exclusive().unwrap();
        writer
            .publish_initialized(
                BLOCK,
                None,
                remanence_parity::CommitCursor {
                    partition: 0,
                    lba: 2,
                },
            )
            .unwrap();
        let rt = fixture.state.library_runtime();
        rt.refresh_native(&writer.freeze().unwrap()).unwrap();
        rt.catch_up().unwrap();
    }
    let view = recovery_log::native_view::NativeTapeView::probe(
        &paths.journal_dir.join("tapes"),
        &paths.sqlite_path,
    )
    .unwrap();
    let copy = tempfile::tempdir().unwrap();
    let mut copied = 0;
    for entry in std::fs::read_dir(&paths.audit_dir).unwrap() {
        let entry = entry.unwrap();
        if entry.path().extension().is_some_and(|ext| ext == "remlib") {
            std::fs::copy(entry.path(), copy.path().join(entry.file_name())).unwrap();
            copied += 1;
        }
    }
    assert!(copied > 0);
    let mut references = Vec::new();
    let replay = recovery_log::store::replay_observed_with_received(
        copy.path(),
        fixture.state.library_runtime().manifest().library_uuid(),
        &view,
        &mut |_| Ok(()),
        &mut |record, receipt| {
            if let Some(value) = record.reprovision() {
                if value.tape.uuid == PLR2BW_OTHER {
                    assert_eq!(value.tape.uuid, PLR2BW_OTHER);
                    assert_eq!(
                        value.label.as_ref().map(|label| label.0.as_str()),
                        Some("OTHER")
                    );
                    assert!(value.predecessor.is_none());
                    references.push(recovery_log::DecisionRef {
                        sequence: receipt.sequence,
                        record_uuid: receipt.record_uuid,
                    });
                }
            }
            Ok(())
        },
    )
    .unwrap();
    assert!(replay.refusal.is_none(), "{:?}", replay.refusal);
    assert_eq!(references.len(), 1);
    fixture
        .state
        .rebind_tape_label(PLR2I_COPY, "OTHER", PLR2BW_OTHER)
        .unwrap();
    plr2bw_3fr2_labels(&fixture.state.library_runtime());
    (fixture, references.pop().unwrap())
}

/// The pending records name O; only the alarm's historical label overlaps live B.
fn plr2bw_3fr2_labels(rt: &RepairRuntime) {
    assert_eq!(rt.tape_state(PLR2BW_OTHER).unwrap().label, None);
    assert_eq!(
        rt.tape_state(PLR2I_COPY)
            .unwrap()
            .label
            .as_ref()
            .map(|label| label.0.as_str()),
        Some("OTHER")
    );
    assert_eq!(
        rt.tape_state(UUID)
            .unwrap()
            .label
            .as_ref()
            .map(|label| label.0.as_str()),
        Some("HAND")
    );
}

fn plr2bw_3fr2_label_queue(rt: &RepairRuntime, reference: recovery_log::DecisionRef) {
    use recovery_log::{self as lib, fold::Scope};
    let at = rt.current_native_reference(PLR2BW_OTHER).unwrap().unwrap();
    let operation = [0x69; 16];
    let verdict = rt
        .append(|a, v| {
            a.verification_verdict(
                lib::VerificationVerdict {
                    tape: at.tape,
                    at: Some(at.clone()),
                    outcome: lib::VerificationOutcome::VerifiedComplete,
                    operation,
                    damaged: lib::Bounded(vec![]),
                    unprotected: None,
                    modes: 1,
                    edition_digest: None,
                    progress: None,
                },
                AuditActor::System,
                SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
    let alarm = rt
        .append(|a, v| {
            a.alarm_changed(
                lib::AlarmChanged {
                    condition_key: "plr2bw-fr2-label".into(),
                    change: lib::GenerationChange {
                        expected: 0,
                        next: 1,
                    },
                    action: lib::AlarmAction::Raise(lib::AlarmRaise {
                        kind: lib::AlarmKind::SnapshotPersistFailing,
                        severity: lib::Severity::Warning,
                        reason: "FR2 label overlap".into(),
                    }),
                    cause: Some(reference),
                },
                0,
                AuditActor::System,
                SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
    let queue = rt.fixture_hold_pending(at.clone());
    assert_eq!(queue.len(), 2, "{queue:?}");
    assert_eq!(queue[0].tag, lib::Tag::VerificationVerdict);
    assert_eq!(queue[0].sequence, verdict.sequence);
    assert_eq!(queue[0].key, Some(at));
    assert_eq!(
        queue[0].scope,
        [Scope::Tape(PLR2BW_OTHER), Scope::Operation(operation)].into()
    );
    assert_eq!(queue[1].tag, lib::Tag::AlarmChanged);
    assert_eq!(queue[1].sequence, alarm.sequence);
    assert_eq!(queue[1].key, None);
    assert_eq!(
        queue[1].scope,
        [
            Scope::Alarm("plr2bw-fr2-label".into()),
            Scope::Tape(PLR2BW_OTHER),
            Scope::Label("OTHER".into())
        ]
        .into()
    );
    plr2bw_3fr2_labels(rt);
}

async fn plr2bw_3fr2_label_pending(daemon: bool) {
    let (fixture, reference) = plr2bw_3fr2_label_fixture();
    let f = RepairRoute::new(fixture, daemon);
    let req = f.preview(false).await;
    let before = f.tags();
    plr2bw_watch(&f.rt, false, move |rt, _, event| {
        if matches!(event, RepairStage::Before(1)) {
            plr2bw_3fr2_label_queue(rt, reference);
        }
    });
    let result = f.call(req).await;
    let stages = plr2bw_stages(&f.rt);
    let pending = stages
        .iter()
        .find_map(|s| {
            if let RepairStage::Sample { pending, .. } = s {
                Some(*pending)
            } else {
                None
            }
        })
        .expect("first Sample");
    assert_eq!(pending, Some(PLR2I_COPY), "{stages:?}");
    let readings = plr2bw_readings(&stages, 5);
    assert!(
        readings.iter().all(|r| r.selected == Some(PLR2I_COPY)
            && r.pending == Some(PLR2I_COPY)
            && r.condition == crate::pb::TornTailCondition::CopyElsewhere
            && !r.unsettled),
        "{readings:?}"
    );
    f.assert_decision_refusal(&stages, before, 0);
    plr2bw_changed(
        &result.unwrap_err(),
        &format!(
            "a pending library record names tape {}",
            uuid::Uuid::from_bytes(PLR2I_COPY)
        ),
    );
    f.finish();
}

#[tokio::test]
async fn plr2bw_3fr2_label_pending_mounted() {
    plr2bw_3fr2_label_pending(false).await;
}

#[tokio::test]
async fn plr2bw_3fr2_label_pending_daemon() {
    plr2bw_3fr2_label_pending(true).await;
}

/// Plant P-6 from independent model bytes. A blank barcode contributes no key.
fn plr2br_plant(rt: &RepairRuntime, world: &SharedVirtualWorld, c: u64, case: &str) -> u64 {
    plr2br_fr1_plant_session(
        rt,
        world,
        c,
        case,
        [if case == "session" { 0xc8 } else { 0xc7 }; 16],
    )
}

/// Bind the existing P-6 fixture to an actual parity session.
fn plr2br_fr1_plant_session(
    rt: &RepairRuntime,
    world: &SharedVirtualWorld,
    c: u64,
    case: &str,
    session: [u8; 16],
) -> u64 {
    use recovery_log::{Blob, DiagnosticEntry as E, DiagnosticValue as V};
    use sha2::{Digest, Sha256};
    let digest = {
        let w = world.lock().unwrap();
        let [Record::Block(block), Record::Filemark] =
            &w.tapes["HAND"].records[c as usize - 2..c as usize]
        else {
            panic!("model stretch")
        };
        Sha256::new()
            .chain_update(
                Sha256::new()
                    .chain_update([0])
                    .chain_update(block)
                    .finalize(),
            )
            .chain_update(Sha256::digest([1]))
            .finalize()
    };
    let mut detail = crate::append_admission::tape_fence_detail(Some("   "), None);
    assert!(detail.0.is_empty());
    detail.0.extend([
        E(
            "boundary_lba".into(),
            V::Unsigned(c + u64::from(case == "lba")),
        ),
        E(
            "boundary_partition".into(),
            V::Unsigned(u64::from(case == "partition")),
        ),
        E("kind".into(), V::Text("repair".into())),
        E("session_id".into(), V::Bytes(Blob(session.to_vec()))),
        E("stretch_digest".into(), V::Bytes(Blob(digest.to_vec()))),
        E(
            "stretch_first_position".into(),
            V::Unsigned(c - 2 + u64::from(case == "first")),
        ),
        E(
            "stretch_position_count".into(),
            V::Unsigned(2 + u64::from(case == "count")),
        ),
    ]);
    if case == "missing" {
        detail.0.remove(4);
    }
    if case == "type" {
        detail.0[4].1 = V::Unsigned(32);
    }
    if case == "width" {
        detail.0[4].1 = V::Bytes(Blob(vec![0; 31]));
    }
    crate::append_admission::raise_append_fence(
        rt,
        rt.tape_state(UUID).unwrap().tape,
        AuditActor::System,
        None,
        rt.current_native_reference(UUID).unwrap(),
        detail,
    )
    .unwrap()
    .sequence
}

fn plr2br_error(reply: Result<crate::pb::SupersedeTailResponse, tonic::Status>, expected: &str) {
    let error = reply.expect_err("recovery must refuse");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(error.message(), expected);
}

fn plr2br_changed(n: u64) -> String {
    format!("TornTailStretchChanged: the stretch differs from the copy taken before the write (fence {n}); the tape stays closed for writing and readable.")
}

/// Exclude preparation's identity LOCATE and retain every command from F.
fn plr2br_rules(f: &RepairRoute, expected: &[u8]) {
    let log = f.commands.lock().unwrap().clone();
    let starts = log
        .iter()
        .enumerate()
        .filter(|(_, c)| c[0] == 0x92 && plr2i_located(c) == f.c - 2)
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    assert_eq!(
        starts.len(),
        1,
        "expected one rule-0 LOCATE and no rule-4 pass"
    );
    assert_eq!(
        log[starts[0]..].iter().map(|c| c[0]).collect::<Vec<_>>(),
        expected
    );
}

fn plr2br_no_write(f: &RepairRoute) {
    assert!(f
        .commands
        .lock()
        .unwrap()
        .iter()
        .all(|c| !matches!(c[0], 0x0a | 0x10 | 0x19)));
}

#[tokio::test]
async fn plr2br_t1_recognition() {
    for daemon in [false, true] {
        for case in [
            "session",
            "lba",
            "partition",
            "multiple",
            "missing",
            "type",
            "width",
            "matching",
            "failure",
        ] {
            let f = RepairRoute::new(plr2a2a_fixture("open"), daemon);
            let n = if case == "failure" {
                0
            } else {
                plr2br_plant(&f.rt, &f.world, f.c, case)
            };
            let second = if case == "multiple" {
                plr2br_plant(&f.rt, &f.world, f.c, "matching")
            } else {
                plr2bw_raise(&f.rt, UUID, f.c, Some("repair-failure"), false)
            };
            let before = f.tags();
            let active = f.rt.active_tape_fences(UUID);
            for confirm in [false, true] {
                let reply = f.call(plr2bw_request(UUID, f.seq, "HAND", confirm)).await;
                let ops = f
                    .commands
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|c| c[0])
                    .collect::<Vec<_>>();
                match case {
                    "multiple" => plr2bw_assert_guard(
                        reply,
                        &format!("TornTailMultipleRepairFences: 2 active repair fences stand on this tape ([{n}, {second}]); supersede-tail cannot resume; the tape stays closed for writing and readable."),
                        &ops,
                    ),
                    "missing" | "type" | "width" => plr2bw_assert_guard(
                        reply,
                        &format!("TornTailRepairFenceInvalid: active repair fence {n} has missing or invalid repair metadata (stretch_digest); the tape stays closed for writing and readable."),
                        &ops,
                    ),
                    "matching" | "failure" if !confirm => {
                        let i = reply.unwrap().inspection.unwrap();
                        assert_eq!(i.rerun, Some(case == "matching"));
                        assert_eq!(i.path, crate::pb::SupersedePath::Repair as i32);
                    }
                    "matching" | "failure" => plr2br_error(
                        reply,
                        "SupersedeInspectionOnly: torn-tail inspection cannot confirm a repair without its binding",
                    ),
                    _ => {
                        plr2br_error(reply, &format!(
                            "TornTailRepairMismatch: active repair fence {n} stands for another session or boundary (the tape's records moved after the repair began); the tape stays closed for writing and readable."
                        ));
                        let commands = f.commands.lock().unwrap();
                        let preparation = if daemon { 1 } else { 2 };
                        let locations=commands.iter().filter(|c| c[0] == 0x92).map(|c| plr2i_located(c)).collect::<Vec<_>>();
                        assert_eq!(locations,vec![0;preparation]);
                        assert!(!ops.contains(&0x11));
                        assert_eq!(ops.iter().filter(|&&c| c == 8).count(),preparation,"{ops:?}");
                    }
                }
                plr2br_no_write(&f);
                assert_eq!(f.tags(), before);
                assert_eq!(f.rt.active_tape_fences(UUID), active);
                f.assert_readable(active.len());
            }
            f.finish();
        }
    }
}

#[tokio::test]
async fn plr2br_t2_stretch() {
    for daemon in [false, true] {
        for (eod, ack) in [(false, false), (false, true), (true, false), (true, true)] {
            for case in ["flip", "first", "count", "damage"] {
                let fixture = plr2a2a_fixture(if eod { "empty" } else { "open" });
                if eod {
                    plr2i_whole_end(&fixture);
                }
                if ack {
                    plr2i_ack(&fixture);
                }
                let f = RepairRoute::new(fixture, daemon);
                let n = plr2br_plant(&f.rt, &f.world, f.c, case);
                let pos = f.c as usize - 2;
                let expected = if case == "damage" {
                    f.world
                        .lock()
                        .unwrap()
                        .tapes
                        .get_mut("HAND")
                        .unwrap()
                        .unreadable_records
                        .insert(pos);
                    format!("TornTailDamagedStretch: the saved block at LBA {pos} did not read (03/11/00); nothing was written. Copy the tape's files elsewhere, then retire it with rem tape retire (which refuses while parity closeout is due). If supersede-tail already ran on this cartridge since it was loaded, reload it and run supersede-tail again.")
                } else {
                    if case == "flip" {
                        let mut w = f.world.lock().unwrap();
                        let Record::Block(block) =
                            &mut w.tapes.get_mut("HAND").unwrap().records[pos]
                        else {
                            panic!()
                        };
                        block[0] ^= 1;
                    }
                    plr2br_changed(n)
                };
                let active = f.rt.active_tape_fences(UUID);
                let before = f.tags();
                for confirm in [false, true] {
                    plr2br_error(
                        f.call(plr2bw_request(UUID, f.seq, "HAND", confirm)).await,
                        &expected,
                    );
                    plr2br_rules(
                        &f,
                        if case == "damage" {
                            &[0x92, 0x34, 8]
                        } else {
                            &[0x92, 0x34, 8, 8]
                        },
                    );
                    plr2br_no_write(&f);
                    f.assert_readable(1);
                    assert_eq!(f.tags(), before);
                    assert_eq!(f.rt.active_tape_fences(UUID), active);
                }
                f.finish();
            }
        }
    }
}

use crate::pb::SupersedePath as RerunPath;

/// Open-session reruns with real typed acknowledgements where requested.
fn plr2br_route(daemon: bool, path: RerunPath, ack: bool) -> RepairRoute {
    let fixture = plr2a2a_fixture(if path == RerunPath::Repair {
        "open"
    } else {
        "empty"
    });
    if path != RerunPath::Repair {
        plr2i_whole_end(&fixture);
    }
    plr2br_plant(
        &fixture.state.library_runtime(),
        &fixture.world,
        fixture.cursor,
        "matching",
    );
    if ack {
        plr2i_ack(&fixture);
    }
    RepairRoute::new(fixture, daemon)
}

fn plr2br_native(f: &RepairRoute) -> std::path::PathBuf {
    f.paths
        .journal_dir
        .join("tapes")
        .join(format!("{}.remtape", uuid::Uuid::from_bytes(UUID).simple()))
}

async fn plr2br_preflight(path: RerunPath) {
    for daemon in [false, true] {
        let f = plr2br_route(daemon, path, true);
        let req = f.preview(true).await;
        assert_eq!(req.repair.as_ref().unwrap().path, path as i32);
        let before = f.tags();
        let active = f.rt.active_tape_fences(UUID);
        let native = plr2br_native(&f);
        let bytes = std::fs::read(&native).unwrap();
        crate::write_owner::fault_before_preflight(f.rt.manifest().library_uuid(), native.clone());
        let reply = f.call(req).await;
        let ops = f
            .commands
            .lock()
            .unwrap()
            .iter()
            .map(|c| c[0])
            .collect::<Vec<_>>();
        assert_eq!(
            ops.iter().filter(|&&c| matches!(c, 0x1b | 0x10)).count(),
            0,
            "unexpected reload/write {ops:?}"
        );
        plr2br_rules(
            &f,
            if path == RerunPath::Repair {
                &[0x92, 0x34, 8, 8, 8, 0x11]
            } else {
                &[0x92, 0x34, 8, 8, 8]
            },
        );
        plr2br_no_write(&f);
        assert_eq!(std::fs::read(native).unwrap(), bytes);
        plr2br_error(reply,"repair publication preflight: tape-log operation refused: active log disappeared under exclusive lease");
        assert_eq!(f.tags(), before);
        assert_eq!(f.rt.active_tape_fences(UUID), active);
        f.finish();
    }
}

#[tokio::test]
async fn plr2br_t3_repair_preflight() {
    plr2br_preflight(RerunPath::Repair).await;
}
#[tokio::test]
async fn plr2br_t3_completion_preflight() {
    plr2br_preflight(RerunPath::Completion).await;
}

fn plr2br_snapshot(f: &RepairRoute) -> remanence_state::tape_log::authority::AuthoritySnapshot {
    use remanence_state::authority::TapeAuthorityView;
    remanence_state::TapeAuthority::open(
        f.paths.journal_dir.join("tapes"),
        UUID,
        &f.paths.sqlite_path,
    )
    .unwrap()
    .freeze()
    .unwrap()
}

fn plr2br_ack(f: &RepairRoute) -> Option<recovery_log::SupersedeTail> {
    f.rt.supersede_for_session(f.rt.tape_state(UUID).unwrap().tape, [0xc7; 16])
        .unwrap()
}

fn plr2br_propose(f: &RepairRoute, body: recovery_log::SupersedeTail) -> u64 {
    let receipt =
        f.rt.append(|a, v| a.supersede_tail(body, AuditActor::System, SourceLayer::Layer5, v))
            .unwrap();
    assert!(receipt.synced);
    assert_ne!(receipt.sequence, 0);
    receipt.sequence
}

#[tokio::test]
async fn plr2br_t4_receipts() {
    use recovery_log::Tag;
    use sha2::{Digest, Sha256};
    for daemon in [false, true] {
        for (completion, duplicate) in [(false, true), (false, false), (true, true)] {
            let mut fixture = plr2a2a_fixture(if completion { "empty" } else { "open" });
            plr2br_plant(
                &fixture.state.library_runtime(),
                &fixture.world,
                fixture.cursor,
                "matching",
            );
            let original = duplicate.then(|| plr2i_ack(&fixture));
            if completion {
                plr2i_whole_end(&fixture);
                let paths = fixture.state.paths().clone();
                let config = fixture.state.config().clone();
                drop(fixture.state);
                fixture.state = StateHandle::open_with_config(paths, config).unwrap();
            }
            let f = RepairRoute::new(fixture, daemon);
            let mut expected = f.tags();
            if let Some(seq) = original {
                let body = plr2br_ack(&f).unwrap();
                assert_eq!(body.preview_digest, Some(Sha256::digest([]).into()));
                assert_eq!(body.tail_file_count, 0);
                assert_eq!(plr2br_propose(&f, body), seq);
                assert_eq!(f.tags(), expected);
            }
            let req = f.preview(true).await;
            let response = f.call(req.clone()).await.unwrap();
            assert!(response.completed && response.found.is_empty());
            let i = response.inspection.as_ref().unwrap();
            assert_eq!(i.rerun, Some(true));
            if completion {
                assert_eq!(i.path(), RerunPath::Completion);
                plr2br_no_write(&f);
                let ops = f
                    .commands
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|c| c[0])
                    .collect::<Vec<_>>();
                assert!(!ops.contains(&0x1b));
                assert!(ops.ends_with(&[1, 0x92, 0x34, 8, 8, 1, 0x92, 0x34, 8, 8, 0x11, 0x34]));
            } else {
                plr2bw_repaired(&response, &req, crate::pb::TornTailShape::TornFile);
                plr2bw_completed_commands(&f.commands.lock().unwrap(), f.c);
            }
            if !duplicate {
                expected.push(Tag::SupersedeTail);
            }
            expected.push(Tag::FenceReleased);
            assert_eq!(f.tags(), expected);
            let sequences = plr2bw_receipts(&f.paths, f.rt.manifest().library_uuid())
                .into_iter()
                .filter_map(|(tag, n)| (tag == Tag::SupersedeTail).then_some(n))
                .collect::<Vec<_>>();
            assert_eq!(sequences.len(), 1);
            let seq = sequences[0];
            assert_eq!(original.unwrap_or(seq), seq);
            let snapshot = plr2br_snapshot(&f);
            assert_eq!(snapshot.tape_summary().last_closed_sequence, f.seq + 1);
            assert_eq!(
                snapshot
                    .tape_summary()
                    .last_session_end
                    .as_ref()
                    .unwrap()
                    .crash_ack_audit_sequence,
                Some(seq)
            );
            assert!(f.rt.active_tape_fences(UUID).is_empty());
            f.finish();
        }
    }
}

/// Compare all EOD wire fields to the native frame, model READ and catalogue.
async fn plr2br_preview(f: &RepairRoute, path: RerunPath) -> crate::pb::SupersedeTailRequest {
    plr2br_fr1_preview_session(f, path, [0xc7; 16]).await
}

/// Check the genuine EOD preview with the fixture's session binding.
async fn plr2br_fr1_preview_session(
    f: &RepairRoute,
    path: RerunPath,
    session: [u8; 16],
) -> crate::pb::SupersedeTailRequest {
    use crate::pb;
    let before = f.tags();
    let preview = f
        .call(plr2bw_request(UUID, f.seq, "HAND", false))
        .await
        .unwrap();
    assert_eq!(f.tags(), before);
    plr2br_no_write(f);
    assert_eq!(preview.required_confirmation, "SUPERSEDE HAND");
    assert!(!preview.completed && preview.found.is_empty());
    assert_eq!(preview.tape_log_sequence, f.seq);
    let i = preview.inspection.as_ref().unwrap();
    assert_eq!(i.path(), path);
    assert_eq!(i.rerun, Some(true));
    if path != RerunPath::Repair {
        let at = f.rt.native_reference(&plr2br_snapshot(f)).unwrap();
        assert_eq!(
            i,
            &pb::TornTailInspection {
                site: "inspection".into(),
                cursor_partition: 0,
                cursor_lba: f.c,
                file_start_lba: f.c,
                failing_lba: f.c,
                blocks_read: 0,
                read_sense: "08/00/05".into(),
                accounted_bytes: Some(0),
                host_bytes: Some(0),
                head: "unknown".into(),
                named_files: vec![],
                shape: 0,
                path: path as i32,
                rerun: Some(true),
                stretch: Some(pb::TornTailStretch {
                    first_position: Some(f.c - 2),
                    position_count: Some(2),
                    files: vec![pb::TornTailStretchFile {
                        name: format!("object {}", f.id),
                        condition: pb::TornTailCondition::StatementNeeded as i32,
                        copy_tape: None,
                        copy_verified_at: None
                    }]
                }),
                native_reference: Some(pb::SupersedeNativeReference {
                    sequence: Some(f.seq),
                    record_digest: Some(at.record_digest.to_vec()),
                    binding: Some(pb::supersede_native_reference::SupersedePreviewBinding {
                        session_id: Some(session.to_vec()),
                        cursor_partition: Some(0),
                        cursor_lba: Some(f.c)
                    })
                })
            }
        );
    }
    let mut req = plr2bw_echo(UUID, &preview, vec![f.id.clone()]);
    if path == RerunPath::WholeEnd {
        plr2br_admissions(f, 1);
        let binding = req.repair.as_mut().unwrap();
        binding.restored_state = 0;
        binding.originals_held.clear();
    }
    req
}

/// Admission proves C on entry and restores C before returning.
fn plr2br_admissions(f: &RepairRoute, proofs: usize) {
    let count = f
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|cmd| cmd[0] == 0x92 && plr2i_located(cmd) == f.c - 1)
        .count();
    assert_eq!(count, 2 * proofs);
}

async fn plr2br_refuse(f: &RepairRoute, req: crate::pb::SupersedeTailRequest, expected: &str) {
    let before = f.tags();
    let active = f.rt.active_tape_fences(UUID);
    let native = std::fs::read(plr2br_native(f)).unwrap();
    plr2br_error(f.call(req).await, expected);
    plr2br_no_write(f);
    assert_eq!(f.tags(), before);
    assert_eq!(f.rt.active_tape_fences(UUID), active);
    assert_eq!(std::fs::read(plr2br_native(f)).unwrap(), native);
}

#[tokio::test]
async fn plr2br_t5_binding() {
    use sha2::{Digest, Sha256};
    use RerunPath::{Completion, Repair, WholeEnd};
    for daemon in [false, true] {
        for (from, to) in [
            (Repair, Completion),
            (Completion, Repair),
            (Repair, WholeEnd),
            (WholeEnd, Repair),
            (WholeEnd, Completion),
            (Completion, WholeEnd),
        ] {
            let synthetic = (from, to) == (Completion, WholeEnd);
            let start = if synthetic { WholeEnd } else { from };
            let f = plr2br_route(daemon, start, start == Completion);
            let mut req = plr2br_preview(&f, start).await;
            if synthetic {
                req.repair.as_mut().unwrap().path = Completion as i32;
            } else {
                {
                    let mut w = f.world.lock().unwrap();
                    let tape = w.tapes.get_mut("HAND").unwrap();
                    tape.records.truncate(f.c as usize);
                    tape.missing_eod_sense = (to == Repair).then_some((3, 0x14, 0));
                }
                if to == Completion {
                    plr2br_propose(
                        &f,
                        recovery_log::SupersedeTail {
                            at: f.rt.native_reference(&plr2br_snapshot(&f)).unwrap(),
                            session_id: Some([0xc7; 16]),
                            operation: None,
                            preview_digest: Some(Sha256::digest([]).into()),
                            tail_file_count: 0,
                        },
                    );
                }
            }
            let name = |p: RerunPath| p.as_str_name().trim_start_matches("SUPERSEDE_PATH_");
            plr2br_refuse(&f,req,&format!("TailPreviewPathChanged: the preview's path was {}, this call's is {}. Preview supersede-tail again.",name(from),name(to))).await;
            f.finish();
        }
        for path in [Repair, Completion, WholeEnd] {
            let f = plr2br_route(daemon, path, path == Completion);
            let mut req = plr2br_preview(&f, path).await;
            let mut stale = req.clone();
            stale
                .repair
                .as_mut()
                .unwrap()
                .preview_reference
                .as_mut()
                .unwrap()
                .record_digest = Some(vec![]);
            plr2br_refuse(&f,stale,"TailPreviewStale: missing, malformed or changed record digest. Preview supersede-tail again.").await;
            let mut stale = req.clone();
            let digest = stale
                .repair
                .as_mut()
                .unwrap()
                .preview_reference
                .as_mut()
                .unwrap()
                .record_digest
                .as_mut()
                .unwrap();
            assert_eq!(digest.len(), 32);
            digest[0] ^= 1;
            assert_eq!(digest.len(), 32);
            plr2br_refuse(&f,stale,"TailPreviewStale: missing, malformed or changed record digest. Preview supersede-tail again.").await;
            let mut absent = req.clone();
            absent.repair = None;
            plr2br_refuse(&f,absent,"SupersedeInspectionOnly: torn-tail inspection cannot confirm a repair without its binding").await;
            if path == Completion {
                req.repair.as_mut().unwrap().restored_state = 0;
                plr2br_refuse(&f,req,"SupersedeRestoredStateRequired: say whether this state was restored from an older copy with --restored-state no or yes.").await;
            } else if path == Repair {
                f.world
                    .lock()
                    .unwrap()
                    .tapes
                    .get_mut("HAND")
                    .unwrap()
                    .records
                    .truncate(f.c as usize);
                let result = f.call(req.clone()).await.unwrap();
                plr2bw_repaired(&result, &req, crate::pb::TornTailShape::NothingReadable);
                assert!(f.rt.active_tape_fences(UUID).is_empty());
            }
            f.finish();
        }
    }
}

#[tokio::test]
async fn plr2br_t5_failed_admission() {
    for daemon in [false, true] {
        let fixture = plr2a2a_fixture("floor");
        fixture
            .world
            .lock()
            .unwrap()
            .tapes
            .get_mut("HAND")
            .unwrap()
            .records
            .truncate(fixture.cursor as usize);
        plr2i_whole_end(&fixture);
        let f = RepairRoute::new(fixture, daemon);
        plr2br_plant(&f.rt, &f.world, f.c, "matching");
        for confirm in [false, true] {
            let mut req = plr2bw_request(UUID, f.seq, "HAND", confirm);
            if confirm {
                req.repair = Some(crate::pb::SupersedeRepairConfirmation {
                    path: RerunPath::WholeEnd as i32,
                    ..Default::default()
                });
            }
            plr2br_refuse(&f,req,&format!("SessionSuffixContradiction: tape {} suffix at 0:{} does not match tape-log sequence {}; writes are fenced.",uuid::Uuid::from_bytes(UUID),f.c,f.seq)).await;
        }
        f.finish();
    }
}

#[tokio::test]
async fn plr2br_t6_published() {
    for daemon in [false, true] {
        for proved in [false, true] {
            let mut fixture = plr2a2a_fixture("empty");
            plr2i_whole_end(&fixture);
            plr2br_plant(
                &fixture.state.library_runtime(),
                &fixture.world,
                fixture.cursor,
                "matching",
            );
            let seq = plr2i_ack(&fixture);
            let old = fixture
                .state
                .library_runtime()
                .current_native_reference(UUID)
                .unwrap()
                .unwrap();
            plr2i_end(&mut fixture, None, false, Some(seq), proved);
            let f = RepairRoute::new(fixture, daemon);
            let body = plr2br_ack(&f).unwrap();
            assert_eq!(body.at, old);
            assert!(old.sequence < f.seq);
            let mut tags = f.tags();
            let req = plr2br_preview(&f, RerunPath::Completion).await;
            let result = f.call(req).await.unwrap();
            assert!(result.completed);
            assert_eq!(result.inspection.unwrap().path(), RerunPath::Completion);
            plr2br_no_write(&f);
            let after = plr2br_snapshot(&f);
            assert_eq!(
                after.tape_summary().last_closed_sequence,
                f.seq,
                "no second ending"
            );
            assert_eq!(
                after
                    .tape_summary()
                    .last_session_end
                    .as_ref()
                    .unwrap()
                    .proved_eod,
                proved.then_some(f.c)
            );
            assert_eq!(plr2br_ack(&f).unwrap(), body);
            tags.push(recovery_log::Tag::FenceReleased);
            assert_eq!(f.tags(), tags);
            assert!(f.rt.active_tape_fences(UUID).is_empty());
            f.finish();
        }
    }
}

#[tokio::test]
async fn plr2br_t7_order() {
    use recovery_log::Tag;
    for daemon in [false, true] {
        for path in [
            RerunPath::Repair,
            RerunPath::Completion,
            RerunPath::WholeEnd,
        ] {
            let fixture = plr2a2a_fixture(if path == RerunPath::Repair {
                "open"
            } else {
                "empty"
            });
            if path != RerunPath::Repair {
                plr2i_whole_end(&fixture);
            }
            if path == RerunPath::Completion {
                plr2i_ack(&fixture);
            }
            let f = RepairRoute::new(fixture, daemon);
            let first = plr2bw_raise(&f.rt, UUID, f.c, Some("torn-end"), false);
            let own = plr2br_plant(&f.rt, &f.world, f.c, "matching");
            let later = plr2bw_raise(&f.rt, UUID, f.c, Some("repair-failure"), false);
            let sql = f.connection();
            sql.execute_batch("create table observed_releases(id text);
                create trigger remember_release after update of state on tape_io_fences
                when new.state='released' begin insert into observed_releases values(new.quarantine_id); end;").unwrap();
            let req = plr2br_preview(&f, path).await;
            let mut tags = f.tags();
            let reply = f.call(req).await;
            // A duplicate attempt can itself fail. Check the first releases before the status.
            let order = sql
                .prepare("select id from observed_releases order by rowid")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(
                order,
                [first, later, own].map(|n| format!("library:{n}")),
                "own last once"
            );
            let reply = reply.unwrap();
            assert!(reply.completed && reply.found.is_empty());
            if path == RerunPath::Repair {
                tags.push(Tag::SupersedeTail);
            } else {
                plr2br_no_write(&f);
            }
            if path == RerunPath::WholeEnd {
                assert!(reply.inspection.is_none());
                plr2br_admissions(&f, 2);
                assert_eq!(
                    plr2br_snapshot(&f).tape_summary().last_closed_sequence,
                    f.seq
                );
                assert!(plr2br_ack(&f).is_none());
            }
            tags.extend([Tag::FenceReleased; 3]);
            assert_eq!(f.tags(), tags);
            assert!(f.rt.active_tape_fences(UUID).is_empty());
            f.finish();
        }
    }
}

#[tokio::test]
async fn plr2br_t7_gate() {
    for daemon in [false, true] {
        for path in [RerunPath::Completion, RerunPath::Repair] {
            let f = plr2br_route(daemon, path, true);
            let req = plr2br_preview(&f, path).await;
            let n = plr2bw_raise(&f.rt, UUID, f.c, None, true);
            plr2br_refuse(&f,req.clone(),&format!("TornTailFenced: fence {n} has cause SessionSuffixContradiction; the repair runs only while every fence on the tape refuses appends; nothing was written.")).await;
            let n = plr2bw_raise(&f.rt, UUID, f.c, Some("damaged-filemark"), false);
            plr2br_refuse(&f, req, &plr2bw_damaged_refusal(f.c, n)).await;
            assert!(f.commands.lock().unwrap().is_empty());
            f.finish();
        }
    }
}

#[tokio::test]
async fn plr2br_t7_release_refusals() {
    use recovery_log::{Bounded, FenceReleased, Tag};
    for daemon in [false, true] {
        for path in [
            RerunPath::Repair,
            RerunPath::Completion,
            RerunPath::WholeEnd,
        ] {
            let f = if path == RerunPath::Repair {
                RepairRoute::new(plr2a2a_fixture("open"), daemon)
            } else {
                plr2br_route(daemon, path, path == RerunPath::Completion)
            };
            let stale = plr2bw_raise(&f.rt, UUID, f.c, Some("torn-end"), false);
            let keep = plr2bw_raise(&f.rt, UUID, f.c, Some("timeout"), false);
            let req = if path == RerunPath::Repair {
                f.preview(true).await
            } else {
                plr2br_preview(&f, path).await
            };
            let mut tags = f.tags();
            let rt = f.rt.clone();
            crate::write_owner::before_release(
                rt.manifest().library_uuid(),
                Box::new(move || {
                    rt.append(|a, v| {
                        a.fence_released(
                            FenceReleased {
                                fence: stale,
                                evidence: "another owner".into(),
                                forced: false,
                                detail: Bounded(vec![]),
                            },
                            AuditActor::System,
                            SourceLayer::Layer4,
                            v,
                        )
                    })
                    .unwrap();
                }),
            );
            let published = if path == RerunPath::WholeEnd {
                ""
            } else {
                " The tape is repaired and its records are published."
            };
            plr2br_error(f.call(req).await,&format!("SupersedeReleaseRefused: fence {stale} is unreadable; nothing was released.{published}"));
            if path == RerunPath::Repair {
                tags.extend([Tag::FenceRaised, Tag::SupersedeTail]);
            }
            tags.push(Tag::FenceReleased);
            assert_eq!(f.tags(), tags);
            assert!(f.rt.active_fence(stale).is_none());
            assert!(f.rt.active_fence(keep).is_some());
            assert_eq!(f.rt.active_tape_fences(UUID).len(), 2);
            f.finish();
        }
    }
}

#[test]
fn plr2br_t8_mounted_client() {
    use crate::{pb, SupersedeTailOutcome};
    for path in [
        RerunPath::Completion,
        RerunPath::WholeEnd,
        RerunPath::Repair,
    ] {
        let fixture = plr2a2a_fixture(if path == RerunPath::Repair {
            "open"
        } else {
            "empty"
        });
        if path != RerunPath::Repair {
            plr2i_whole_end(&fixture);
        }
        plr2br_plant(
            &fixture.state.library_runtime(),
            &fixture.world,
            fixture.cursor,
            "matching",
        );
        if path == RerunPath::Completion {
            plr2i_ack(&fixture);
        }
        let mut f = Plr2bwMount::new(fixture);
        for proceed in [false, true] {
            let before = f.tags();
            let mut called = false;
            let result = f
                .actor
                .supersede_tail_repair(
                    "HAND",
                    |phrase, found, i| {
                        called = true;
                        let i = i.unwrap();
                        assert_eq!(i.rerun, Some(true));
                        assert_eq!(i.path(), path);
                        assert!(found.is_empty());
                        assert_eq!(phrase, "SUPERSEDE HAND");
                        if !proceed {
                            return Ok(None);
                        }
                        let mut answer = pb::SupersedeRepairConfirmation {
                            preview_reference: i.native_reference.clone(),
                            path: i.path,
                            shape: i.shape,
                            ..Default::default()
                        };
                        if path != RerunPath::WholeEnd {
                            answer.restored_state = pb::RestoredStateAnswer::NotRestored as i32;
                            answer.originals_held = f.id.clone().into_iter().collect();
                        }
                        Ok(Some(answer))
                    },
                    None,
                )
                .unwrap();
            if !proceed {
                assert!(matches!(
                    result,
                    SupersedeTailOutcome::InspectionOnly { .. }
                ));
                assert_eq!(f.tags(), before);
            } else if path == RerunPath::WholeEnd {
                assert!(matches!(result,SupersedeTailOutcome::Superseded(ids) if ids.is_empty()));
            } else {
                assert!(
                    matches!(result,SupersedeTailOutcome::Repaired{inspection,..} if inspection.path()==path),
                    "expected completed repair"
                );
            }
            assert!(called);
        }
        f.actor.finish().unwrap();
    }
}

/// A real, complete extra object with an independently known identity and delimiter.
fn plr2br_object() -> (String, Vec<Record>) {
    let dir = tempfile::tempdir().unwrap();
    let w = world();
    set_rollback_bootstrap(&w, crate::ParityConfig::None);
    let mut state = state(dir.path());
    append_for_rollback!(&mut state, &w, dir.path(), "A").unwrap();
    let b = append_for_rollback!(&mut state, &w, dir.path(), "B").unwrap();
    let id = uuid::Uuid::from_bytes(b.object.object_id).to_string();
    let w = w.lock().unwrap();
    let records = &w.tapes["HAND"].records;
    let file = b.object.copies[0].tape_file_number as usize;
    let start = records
        .iter()
        .enumerate()
        .filter(|(_, r)| matches!(r, Record::Filemark))
        .nth(file - 1)
        .unwrap()
        .0
        + 1;
    let end = start
        + records[start..]
            .iter()
            .position(|r| matches!(r, Record::Filemark))
            .unwrap();
    (id, records[start..=end].to_vec())
}

#[tokio::test]
async fn plr2br_t9_crossings() {
    let (id, records) = plr2br_object();
    for daemon in [false, true] {
        let fixture = plr2a2a_fixture("empty");
        plr2i_whole_end(&fixture);
        fixture
            .world
            .lock()
            .unwrap()
            .tapes
            .get_mut("HAND")
            .unwrap()
            .records
            .extend(records.clone());
        let control = RepairRoute::new(fixture, daemon);
        let ordinary = control
            .call(plr2bw_request(UUID, control.seq, "HAND", false))
            .await
            .unwrap();
        assert_eq!(ordinary.found, std::slice::from_ref(&id));
        assert!(ordinary.inspection.is_none() && !ordinary.completed);
        plr2br_no_write(&control);
        control.finish();
        for space in [true, false] {
            let f = plr2br_route(daemon, RerunPath::WholeEnd, false);
            let req = plr2br_preview(&f, RerunPath::WholeEnd).await;
            let n = f.rt.active_tape_fences(UUID)[0].0;
            f.world
                .lock()
                .unwrap()
                .tapes
                .get_mut("HAND")
                .unwrap()
                .records
                .extend(if space {
                    records.clone()
                } else {
                    vec![Record::Filemark]
                });
            for call in [plr2bw_request(UUID, f.seq, "HAND", false), req] {
                plr2br_refuse(&f,call,&format!("TornTailRepairMismatch: observed a filemark crossing at or after LBA {} under active repair fence {n}; the tape stays closed for writing and readable.",f.c)).await;
                plr2br_rules(
                    &f,
                    if space {
                        &[0x92, 0x34, 8, 8, 8, 0x11, 0x34]
                    } else {
                        &[0x92, 0x34, 8, 8, 8]
                    },
                );
                if space {
                    let log = f.commands.lock().unwrap();
                    let cmd = log.iter().find(|c| c[0] == 0x11).unwrap();
                    assert_eq!(&cmd[1..5], &[1, 0, 0, 1]);
                }
                assert!(plr2br_ack(&f).is_none());
                f.assert_readable(1);
            }
            f.finish();
        }
    }
}

#[tokio::test]
async fn plr2br_t10_pending() {
    for daemon in [false, true] {
        let f = plr2br_route(daemon, RerunPath::WholeEnd, false);
        let req = plr2br_preview(&f, RerunPath::WholeEnd).await;
        let marker = plr2br_native(&f).with_extension("repair-required");
        std::fs::write(&marker, b"pending").unwrap();
        for call in [plr2bw_request(UUID, f.seq, "HAND", false), req] {
            plr2br_refuse(&f, call, "TornTailIneligible: repair pending").await;
            plr2br_rules(&f, &[0x92, 0x34, 8, 8, 8]);
            assert_eq!(std::fs::read(&marker).unwrap(), b"pending");
            assert!(plr2br_ack(&f).is_none());
            f.assert_readable(1);
        }
        f.finish();
    }
}

/// Exercise the published parity ending while its original repair fence stands.
async fn plr2br_fr1_closed(record: Record, filemark: bool) {
    use remanence_state::authority::TapeAuthorityView;
    let mut observations = Vec::new();
    for daemon in [false, true] {
        let mut fixture = plr2i_parity();
        let snapshot = remanence_state::TapeAuthority::open(
            fixture.state.paths().journal_dir.join("tapes"),
            UUID,
            &fixture.state.paths().sqlite_path,
        )
        .unwrap()
        .freeze()
        .unwrap();
        let session = snapshot
            .tape_summary()
            .open_session
            .as_ref()
            .unwrap()
            .session_id;
        let rt = fixture.state.library_runtime();
        let at = rt.native_reference(&snapshot).unwrap();
        let tape = at.tape;
        let n = plr2br_fr1_plant_session(&rt, &fixture.world, fixture.cursor, "matching", session);
        let ack = plr2i_ack(&fixture);
        let original = rt.supersede_for_session(tape, session).unwrap().unwrap();
        assert_eq!(original.at, at);
        plr2i_end(&mut fixture, None, true, Some(ack), false);
        plr2i_whole_end(&fixture);
        assert!(original.at.sequence < fixture.sequence);
        let f = RepairRoute::new(fixture, daemon);
        let before = f.tags();
        let active = f.rt.active_tape_fences(UUID);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0, n);
        let native = std::fs::read(plr2br_native(&f)).unwrap();
        let req = plr2br_fr1_preview_session(&f, RerunPath::Completion, session).await;
        assert_eq!(
            req.repair.as_ref().unwrap().restored_state,
            crate::pb::RestoredStateAnswer::NotRestored as i32
        );
        assert_eq!(
            req.repair.as_ref().unwrap().originals_held,
            vec![f.id.clone()]
        );
        {
            let mut w = f.world.lock().unwrap();
            let records = &mut w.tapes.get_mut("HAND").unwrap().records;
            assert_eq!(records.len(), f.c as usize);
            records.push(record.clone());
        }
        let expected = if filemark {
            format!("TornTailRepairMismatch: observed a filemark crossing at or after LBA {} under active repair fence {n}; the tape stays closed for writing and readable.", f.c)
        } else {
            format!("TornTailInterruptedCloseout: the session ended at LBA {} and its closeout sidecar was cut; this build cannot repair it. Copy the tape's files elsewhere with rem tape restore --scan (on a drive outside a library), or wait for a build that can repair it.", f.c)
        };
        for (confirmed, call) in [
            (false, plr2bw_request(UUID, f.seq, "HAND", false)),
            (true, req),
        ] {
            let error = f.call(call).await.expect_err("closed rerun must refuse");
            plr2br_rules(&f, &[0x92, 0x34, 8, 8, 8]);
            plr2br_no_write(&f);
            assert_eq!(f.tags(), before);
            assert_eq!(f.rt.active_tape_fences(UUID), active);
            assert_eq!(std::fs::read(plr2br_native(&f)).unwrap(), native);
            let snapshot = plr2br_snapshot(&f);
            assert_eq!(snapshot.log_reference().0, f.seq);
            let summary = snapshot.tape_summary();
            assert!(summary.open_session.is_none() && summary.closeout_due());
            let end = summary.last_session_end.as_ref().unwrap();
            assert_eq!(end.session_id, session);
            assert_eq!(
                end.reason,
                remanence_state::tape_log::SessionEndReason::CrashRecovered
            );
            assert_eq!(
                (end.cursor.partition, end.cursor.lba, end.tail_file_count),
                (0, f.c, 0)
            );
            assert_eq!(end.crash_ack_audit_sequence, Some(ack));
            assert_eq!(end.proved_eod, None);
            assert_eq!(
                f.rt.supersede_for_session(tape, session).unwrap(),
                Some(original.clone())
            );
            assert_eq!(plr2br_propose(&f, original.clone()), ack);
            assert_eq!(f.tags(), before);
            f.assert_readable(1);
            eprintln!(
                "FR1 daemon={daemon} confirmed={confirmed} code={:?} actual={} expected={expected}",
                error.code(),
                error.message()
            );
            observations.push((daemon, confirmed, error, expected.clone()));
        }
        f.finish();
    }
    for (daemon, confirmed, error, expected) in observations {
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            error.message(),
            expected,
            "daemon={daemon} confirmed={confirmed}"
        );
    }
}

#[tokio::test]
async fn plr2br_fr1_closed_filemark() {
    plr2br_fr1_closed(Record::Filemark, true).await;
}

#[tokio::test]
async fn plr2br_fr1_closed_whole_block() {
    plr2br_fr1_closed(Record::Block(vec![0x42; BLOCK as usize]), false).await;
}

/// Section 6 observes the two original actors across a failed confirmation.
/// Shut down the standalone owner before opening its durable state again.
impl RepairRoute {
    fn restart(self, config: remanence_state::RemConfig, pending: bool) -> Self {
        self.restart_with_index(config, pending).0
    }

    fn restart_with_index(
        self,
        config: remanence_state::RemConfig,
        pending: bool,
    ) -> (Self, CatalogIndex) {
        let receipts = plr2bw_receipts(&self.paths, self.rt.manifest().library_uuid());
        let RepairOwner::Mounted(mut old) = self.owner else {
            panic!("expected standalone")
        };
        old.actor.finish().unwrap();
        let Plr2bwMount {
            _root: root,
            actor,
            library,
            ..
        } = *old;
        drop((actor, library));
        drop((self.index, self.rt));
        let paths = self.paths;
        let mut state = StateHandle::open_with_config(paths.clone(), config).unwrap();
        let rt = state.library_runtime();
        let index = state.write_handle();
        assert_eq!(index.projected_through_sequence(UUID).unwrap(), self.seq);
        assert_eq!(
            plr2bw_receipts(&paths, rt.manifest().library_uuid()),
            receipts
        );
        let observer = state.write_handle();
        let mut t = model_transport(&self.world, self.fault.clone());
        t.commands = Some(self.commands.clone());
        self.commands.lock().unwrap().clear();
        if pending {
            self.world
                .lock()
                .unwrap()
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .next_read_position_sense = Some((2, 4, 2));
        }
        let mut backend = OperatorMount::with_transport_for_test(
            Path::new(DEVICE),
            &StaticAllowlist::new([SERIAL]),
            Box::new(t),
            &mut state,
            &root.path().join("locks"),
        )
        .unwrap();
        if pending {
            let ops = self
                .commands
                .lock()
                .unwrap()
                .iter()
                .map(|c| c[0])
                .collect::<Vec<_>>();
            eprintln!("startup {ops:02x?}");
            assert_eq!(ops, [0x12, 0x12, 0, 0x34]);
            let mut w = self.world.lock().unwrap();
            let drive = w.drive_states.get_mut(&BAY).unwrap();
            assert!(drive.next_read_position_sense.is_none());
            assert!(drive.initializing_command_required && drive.unload_leaves_unthreaded);
            drive.initializing_command_required = false;
            drive.unload_leaves_unthreaded = false;
        }
        let mounted = backend.mount(target()).unwrap();
        let (actor, _) = own_mount!(backend, mounted, state);
        let owner = RepairOwner::Mounted(Box::new(Plr2bwMount {
            actor,
            world: self.world.clone(),
            commands: self.commands.clone(),
            paths: paths.clone(),
            library: rt.clone(),
            _root: root,
            cursor: self.c,
            sequence: self.seq,
            id: Some(self.id.clone()),
        }));
        (
            Self {
                owner,
                rt,
                index,
                paths,
                ..self
            },
            observer,
        )
    }

    fn trace(&self, label: &str) -> Vec<u8> {
        let ops = self
            .commands
            .lock()
            .unwrap()
            .iter()
            .map(|cmd| cmd[0])
            .collect::<Vec<_>>();
        eprintln!("{label} {ops:02x?}");
        ops
    }

    /// Replay an isolated copy while the actor still holds the live log lease.
    fn unload_reference(&self, daemon: bool, resolved: bool) -> recovery_log::DecisionRef {
        use recovery_log::{DriveKey as Key, InventorySubject, Motion, MotionResult, Tag};
        let standalone = recovery_log::Standalone {
            drive_serial: SERIAL.into(),
        };
        let (key, endpoint, subject) = if daemon {
            (
                DriveKey::new("UNUSED", BAY),
                Key::Bay(recovery_log::Bay {
                    library_serial: "UNUSED".into(),
                    bay: BAY,
                }),
                InventorySubject::Library("UNUSED".into()),
            )
        } else {
            (
                DriveKey::Standalone {
                    drive_serial: SERIAL.into(),
                },
                Key::Standalone(standalone.clone()),
                InventorySubject::Standalone(standalone),
            )
        };
        assert!(!self.rt.endpoint_motion_owned(&key));
        assert_eq!(self.rt.endpoint_motion_unresolved(&key), !resolved);
        let view = recovery_log::native_view::NativeTapeView::probe(
            &self.paths.journal_dir.join("tapes"),
            &self.paths.sqlite_path,
        )
        .unwrap();
        let copy = tempfile::tempdir().unwrap();
        for entry in std::fs::read_dir(&self.paths.audit_dir).unwrap() {
            let entry = entry.unwrap();
            if entry.path().extension().is_some_and(|ext| ext == "remlib") {
                std::fs::copy(entry.path(), copy.path().join(entry.file_name())).unwrap();
            }
        }
        let mut reference = None;
        let mut ack = false;
        let mut unknown = false;
        let mut settled = false;
        let replay = recovery_log::store::replay_observed_with_received(
            copy.path(),
            self.rt.manifest().library_uuid(),
            &view,
            &mut |_| Ok(()),
            &mut |record, receipt| {
                if record.tag() == Tag::SupersedeTail {
                    assert!(receipt.synced && !ack);
                    ack = true;
                }
                if let Some(intent) = record.motion_intent() {
                    assert!(ack && reference.is_none());
                    assert!(matches!(&intent.motion, Motion::Unload(u) if u.endpoint == endpoint));
                    assert_ne!(intent.parent_operation.unwrap(), [0; 16]);
                    reference = Some(recovery_log::DecisionRef {
                        sequence: receipt.sequence,
                        record_uuid: receipt.record_uuid,
                    });
                    eprintln!("intent {intent:?} {reference:?}");
                }
                if let Some(outcome) = record.motion_outcome() {
                    assert_eq!(Some(&outcome.intent), reference.as_ref());
                    assert_eq!(outcome.result, MotionResult::Unknown);
                    assert!(outcome.confirmation.is_none() && !unknown);
                    assert_eq!(outcome.evidence.dispatch, recovery_log::Dispatch::Issued);
                    assert_eq!(outcome.evidence.host_status, daemon.then_some(3));
                    assert_eq!(
                        outcome.evidence.completion,
                        if daemon {
                            recovery_log::Completion::Unknown
                        } else {
                            recovery_log::Completion::Known
                        }
                    );
                    unknown = true;
                    eprintln!("unowned {outcome:?}");
                }
                if let Some(inv) = record
                    .inventory_observation()
                    .filter(|v| !v.resolves.0.is_empty())
                {
                    assert!(unknown && !settled && inv.complete);
                    assert_eq!(inv.subject, subject);
                    assert_eq!(inv.resolves.0.as_slice(), reference.as_slice());
                    eprintln!("resolution {} {inv:?}", receipt.sequence);
                    settled = true;
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(replay.refusal.is_none());
        assert!(unknown);
        assert_eq!(settled, resolved);
        reference.unwrap()
    }
}

/// A separate unthreaded drive supplies the exact Debug representation of the mixed answers.
fn plr2br_unload_error(daemon: bool) -> String {
    if daemon {
        return "repair UNLOAD: SCSI error on drive: SG_IO transport error: status=0x00 host_status=0x0003 driver_status=0x0000 info=0x00000001".into();
    }
    let model = world();
    let mut drive = DriveHandle::open_standalone_with_transport(
        Path::new(DEVICE),
        Box::new(model_transport(&model, fault())),
        &StaticAllowlist::new([DEVICE]),
    )
    .unwrap();
    model
        .lock()
        .unwrap()
        .drive_states
        .entry(BAY)
        .or_default()
        .initializing_command_required = true;
    let ready = drive.test_unit_ready();
    let position = drive.position_report();
    let sense = ready
        .as_ref()
        .unwrap_err()
        .completion_evidence()
        .current_sense()
        .unwrap();
    assert_eq!((sense.key, sense.asc, sense.ascq), (2, 4, 2));
    assert!(position.is_ok());
    format!("repair UNLOAD: motion authority: standalone TUR/READ POSITION did not establish inventory: {ready:?}; {position:?}")
}

async fn plr2br_resolve(
    mut f: RepairRoute,
    config: remanence_state::RemConfig,
    daemon: bool,
) -> RepairRoute {
    let before = f.unload_reference(daemon, false);
    let receipts = plr2bw_receipts(&f.paths, f.rt.manifest().library_uuid());
    let ack = plr2br_ack(&f).unwrap();
    let own = plr2bw_assert_repair_stands(&f.rt, UUID);
    let denied = f.call(plr2bw_request(UUID, f.seq, "HAND", false)).await;
    eprintln!("pending {denied:?}");
    let reason = if daemon {
        "supersede tape tail blocked: motion on UNUSED drive bay 0x0100 is unresolved; the daemon is re-reading the library inventory; retry in a moment"
    } else {
        "mounted write blocked: motion on drive P4-MODEL is unresolved; the daemon is re-reading the library inventory; retry in a moment"
    };
    plr2br_error(denied, reason);
    assert!(f.trace("pending").is_empty());
    assert_eq!(f.unload_reference(daemon, false), before);
    assert_eq!(
        plr2bw_receipts(&f.paths, f.rt.manifest().library_uuid()),
        receipts
    );
    f.commands.lock().unwrap().clear();
    if let RepairOwner::Seated(actor, _) = &mut f.owner {
        actor.reconcile_unload();
        let ops = f.trace("inventory");
        assert_eq!(ops, [0xb8, 0xb8]);
    } else {
        f = f.restart(config, true);
    }
    assert_eq!(f.unload_reference(daemon, true), before);
    assert_eq!(
        plr2bw_receipts(&f.paths, f.rt.manifest().library_uuid()),
        receipts
    );
    assert_eq!(plr2bw_assert_repair_stands(&f.rt, UUID), own);
    assert_eq!(plr2br_ack(&f), Some(ack));
    f
}

use crate::pb::TornTailShape as RowShape;
use recovery_log::Tag::{FenceRaised, FenceReleased, SupersedeTail};
use remanence_chaos::model::RewriteFault;

/// The oracle is frozen before either call. In particular, it never gets the
/// saved digest from a fence or advances the actor's cached native view.
struct RepairHistory {
    original: remanence_state::tape_log::authority::AuthoritySnapshot,
    at: recovery_log::TapeAt,
    tape: VirtualTape,
    session: TapeUuid,
    config: remanence_state::RemConfig,
}

impl RepairHistory {
    fn unfenced(f: &RepairRoute) {
        let rows = f
            .index
            .tape_io_matching_fences(Some(&UUID), Some("HAND"), None)
            .unwrap();
        assert!(rows.is_empty());
        assert!(!crate::tape_admission::tape_io_rows_block(
            &rows,
            Some(&f.rt),
            Some(&UUID),
            remanence_state::library_runtime::TapeIoPass::Read
        ));
    }
    fn start(fixture: Plr2a2aFixture, daemon: bool, motion: bool) -> (Self, RepairRoute) {
        let config = fixture.state.config().clone();
        let f = RepairRoute::start(fixture, daemon, motion);
        let original = plr2br_snapshot(&f);
        let head = original.tape_summary();
        let session = head
            .open_session
            .as_ref()
            .map(|s| s.session_id)
            .unwrap_or_else(|| head.last_session_end.as_ref().unwrap().session_id);
        let at = f.rt.native_reference(&original).unwrap();
        assert_eq!((at.sequence, head.cursor.lba), (f.seq, f.c));
        assert!(f.tags().is_empty());
        assert!(f.rt.active_tape_fences(UUID).is_empty());
        let tape = f.world.lock().unwrap().tapes["HAND"].clone();
        let history = Self {
            original,
            at,
            tape,
            session,
            config,
        };
        history.prefix(&f, "initial", f.seq, f.seq);
        (history, f)
    }

    fn prefix(
        &self,
        f: &RepairRoute,
        label: &str,
        native: u64,
        floor: u64,
    ) -> recovery_log::TapeAt {
        let snap = plr2br_snapshot(f);
        let at = f.rt.native_reference(&snap).unwrap();
        let observed = f.index.projected_through_sequence(UUID).unwrap();
        eprintln!("{label} native={at:?} floor={observed}");
        assert_eq!(
            (
                snap.tape_summary().last_closed_sequence,
                at.sequence,
                observed
            ),
            (native, native, floor)
        );
        assert_eq!(f.rt.projection_lag(UUID), None);
        if native == self.at.sequence {
            assert_eq!(at, self.at);
        }
        at
    }

    fn restart(&self, f: RepairRoute) -> RepairRoute {
        if matches!(f.owner, RepairOwner::Mounted(_)) {
            f.restart(self.config.clone(), false)
        } else {
            f
        }
    }

    fn ack(&self, f: &RepairRoute, expected: bool) -> Option<u64> {
        use sha2::{Digest, Sha256};
        let body =
            f.rt.supersede_for_session(self.at.tape, self.session)
                .unwrap();
        let received = plr2bw_receipts(&f.paths, f.rt.manifest().library_uuid());
        let seq = received
            .iter()
            .filter_map(|(tag, n)| (*tag == SupersedeTail).then_some(*n))
            .collect::<Vec<_>>();
        assert_eq!(seq.len(), usize::from(expected));
        assert_eq!(
            body,
            expected.then(|| recovery_log::SupersedeTail {
                at: self.at.clone(),
                operation: None,
                session_id: Some(self.session),
                preview_digest: Some(Sha256::digest([]).into()),
                tail_file_count: 0
            })
        );
        seq.first().copied()
    }

    fn standing(&self, f: &RepairRoute, expected: &[recovery_log::Tag]) {
        use recovery_log::{Blob, DiagnosticEntry as E, DiagnosticValue as V};
        use sha2::{Digest, Sha256};
        let active = f.rt.active_tape_fences(UUID);
        let count = expected.iter().filter(|t| **t == FenceRaised).count();
        assert_eq!(active.len(), count, "cut fence count");
        assert_eq!(f.tags(), expected);
        assert!(f.rt.standalone_drive_holds().unwrap().is_empty());
        if count == 0 {
            Self::unfenced(f)
        } else {
            f.assert_readable(count)
        }
        assert_eq!(
            f.index
                .tape_io_admission_conflicts(&UUID, Some("HAND"))
                .unwrap()
                .len(),
            count
        );
        self.ack(f, expected.contains(&SupersedeTail));
        let c = f.c as usize;
        let [Record::Block(block), Record::Filemark] = &self.tape.records[c - 2..c] else {
            panic!("saved pair")
        };
        let digest = Sha256::new()
            .chain_update(
                Sha256::new()
                    .chain_update([0])
                    .chain_update(block)
                    .finalize(),
            )
            .chain_update(Sha256::digest([1]))
            .finalize();
        for (i, (_, r)) in active.iter().enumerate() {
            assert_eq!(r.at.as_ref(), Some(&self.at));
            assert_eq!(r.scope, recovery_log::FenceScope::Tape(self.at.tape));
            assert_eq!(r.kind, recovery_log::FenceKind::Write);
            assert_eq!(r.cause, recovery_log::FenceCause::AppendAdmissionRefused);
            assert_eq!(r.operation, None);
            let mut required = vec![
                E("barcode".into(), V::Text("HAND".into())),
                E("boundary_lba".into(), V::Unsigned(f.c)),
                E("boundary_partition".into(), V::Unsigned(0)),
                E(
                    "kind".into(),
                    V::Text(if i == 0 { "repair" } else { "repair-failure" }.into()),
                ),
                E("session_id".into(), V::Bytes(Blob(self.session.to_vec()))),
            ];
            if i == 0 {
                required.extend([
                    E("stretch_digest".into(), V::Bytes(Blob(digest.to_vec()))),
                    E("stretch_first_position".into(), V::Unsigned(f.c - 2)),
                    E("stretch_position_count".into(), V::Unsigned(2)),
                ]);
                assert_eq!(r.detail.0, required);
                assert!(r.evidence.is_none());
            } else {
                assert!(required.iter().all(|e| r.detail.0.contains(e)));
                assert!(r.evidence.is_some());
            }
        }
    }

    fn unchanged(&self, f: &RepairRoute) {
        let w = f.world.lock().unwrap();
        let t = &w.tapes["HAND"];
        assert!(t.records == self.tape.records);
        assert_eq!(t.unreadable_records, self.tape.unreadable_records);
        assert_eq!(t.missing_eod_sense, self.tape.missing_eod_sense);
        assert_eq!(t.torn_read_bytes, self.tape.torn_read_bytes);
    }

    fn rewritten(&self, f: &RepairRoute, whole: bool, damaged: bool) {
        let w = f.world.lock().unwrap();
        let t = &w.tapes["HAND"];
        let c = f.c as usize;
        assert!(t.records == self.tape.records[..c]);
        assert_eq!(t.durable_frontier, c);
        assert_eq!(t.missing_eod_sense, (!whole).then_some((3, 0x14, 0)));
        assert_eq!(
            t.unreadable_records,
            if damaged {
                [c - 2, c - 1].into()
            } else {
                Default::default()
            }
        );
    }

    fn published(&self, f: &RepairRoute) {
        let snap = plr2br_snapshot(f);
        let head = snap.tape_summary();
        let old = self.original.tape_summary();
        assert_eq!(head.last_closed_sequence, self.at.sequence + 1);
        assert_eq!(head.cursor, old.cursor);
        assert_eq!(head.last_media_commit, old.last_media_commit);
        assert!(head.open_session.is_none());
        let end = head.last_session_end.as_ref().unwrap();
        assert_eq!(end.session_id, self.session);
        let ack = self.ack(f, true).unwrap();
        if old.open_session.is_some() {
            assert_eq!(
                end.reason,
                remanence_state::tape_log::SessionEndReason::CrashRecovered
            );
            assert_eq!(end.tail_file_count, 0);
            assert_eq!(end.crash_ack_audit_sequence, Some(ack));
            assert_eq!(end.proved_eod, None);
        } else {
            let mut expected = old.last_session_end.clone().unwrap();
            assert!(expected.tail_file_count > 0 && expected.proved_eod.is_none());
            expected.proved_eod = Some(f.c);
            assert_eq!(end, &expected);
        }
    }

    fn named_files(&self) -> Vec<String> {
        let mut names = vec![];
        if self.original.tape_summary().open_session.is_none() {
            self.original
                .visit_session_tail(&mut |file| {
                    let remanence_state::tape_log::TailIdentity::Object(id) = &file.identity else {
                        panic!("object tail")
                    };
                    names.push(format!("object {id}"));
                    Ok(())
                })
                .unwrap();
            assert_eq!(names.len(), 1);
        }
        names
    }

    async fn preview(
        &self,
        f: &RepairRoute,
        path: RerunPath,
        shape: RowShape,
        rerun: bool,
    ) -> crate::pb::SupersedeTailRequest {
        let tags = f.tags();
        let raises = f.rt.active_tape_fences(UUID);
        let floor = f.index.projected_through_sequence(UUID).unwrap();
        let response = f.call(plr2bw_request(UUID, f.seq, "HAND", false)).await;
        f.trace("preview");
        let preview = response.expect("section 6 preview");
        assert_eq!(preview.required_confirmation, "SUPERSEDE HAND");
        assert!(!preview.completed && preview.found.is_empty());
        assert_eq!(preview.tape_log_sequence, f.seq);
        let i = preview.inspection.as_ref().unwrap();
        assert_eq!((i.path(), i.shape(), i.rerun), (path, shape, Some(rerun)));
        assert_eq!((i.cursor_partition, i.cursor_lba), (0, f.c));
        let native = self.prefix(f, "preview", f.seq, floor);
        let reference = i.native_reference.as_ref().unwrap();
        assert_eq!(reference.sequence, Some(native.sequence));
        assert_eq!(reference.record_digest, Some(native.record_digest.to_vec()));
        let b = reference.binding.as_ref().unwrap();
        assert_eq!(b.session_id, Some(self.session.to_vec()));
        assert_eq!((b.cursor_partition, b.cursor_lba), (Some(0), Some(f.c)));
        let stretch = i.stretch.as_ref().unwrap();
        assert_eq!(
            (stretch.first_position, stretch.position_count),
            (Some(f.c - 2), Some(2))
        );
        assert_eq!(stretch.files.len(), 1);
        assert_eq!(stretch.files[0].name, format!("object {}", f.id));
        assert_eq!(
            stretch.files[0].condition(),
            crate::pb::TornTailCondition::StatementNeeded
        );
        assert_eq!(stretch.files[0].copy_tape, None);
        assert_eq!(stretch.files[0].copy_verified_at, None);
        assert_eq!(i.site, "inspection");
        assert_eq!(i.named_files, self.named_files());
        if path != RerunPath::Repair {
            assert_eq!(i.head, "unknown");
            assert_eq!(i.read_sense, "08/00/05");
            assert_eq!(
                (i.file_start_lba, i.failing_lba, i.blocks_read),
                (f.c, f.c, 0)
            );
            assert_eq!((i.accounted_bytes, i.host_bytes), (Some(0), Some(0)));
        }
        plr2br_no_write(f);
        assert!(!f.commands.lock().unwrap().iter().any(|c| c[0] == 0x1b));
        let mut req = plr2bw_echo(UUID, &preview, vec![f.id.clone()]);
        if path == RerunPath::WholeEnd {
            Self::admissions(f, 1);
            let binding = req.repair.as_mut().unwrap();
            binding.restored_state = 0;
            binding.originals_held.clear();
        } else {
            plr2br_rules(f, Self::inspection(shape));
        }
        assert_eq!(f.tags(), tags);
        assert_eq!(f.rt.active_tape_fences(UUID), raises);
        req
    }

    fn admissions(f: &RepairRoute, proofs: usize) {
        plr2br_admissions(f, proofs);
        let mut expected = Self::inspection(RowShape::Unspecified).to_vec();
        for _ in 0..proofs {
            expected.extend([0x92, 0x34, 8, 0x34, 8, 0x92, 0x34, 8, 0x34]);
        }
        plr2br_rules(f, &expected);
    }

    fn inspection(shape: RowShape) -> &'static [u8] {
        match shape {
            RowShape::TornFile | RowShape::CloseoutSidecar => &[0x92, 0x34, 8, 8, 8, 0x11],
            _ => &[0x92, 0x34, 8, 8, 8],
        }
    }

    /// Check every CDB from the saved stretch through the proof or cut.
    fn rewrite_commands(f: &RepairRoute, shape: RowShape, tail: &[u8]) {
        let commands = f.commands.lock().unwrap().clone();
        let start = commands
            .iter()
            .position(|cmd| cmd[0] == 0x92 && plr2i_located(cmd) == f.c - 2)
            .unwrap();
        let mut expected = Self::inspection(shape).to_vec();
        let mounted = matches!(f.owner, RepairOwner::Mounted(_));
        if mounted {
            expected.extend([0x1e, 0x1b, 0, 0x34, 0x1b, 0, 0x34, 0, 0x1e]);
        } else {
            expected.extend([0xb8, 0xb8, 0x1b, 0xb8, 0xb8, 0x1b, 0xb8, 0xb8, 0]);
        }
        expected.extend([
            5, 0x1a, 0x15, 5, 0x1a, 1, 0x92, 0x34, 8, 1, 5, 0x1a, 0x15, 5, 0x1a, 0x92, 0x34,
        ]);
        let locate = start + expected.len() - 2;
        expected.extend(tail);
        assert_eq!(
            commands[start..]
                .iter()
                .map(|cmd| cmd[0])
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(plr2i_located(&commands[locate]), f.c - 1);
        assert_eq!(
            commands
                .iter()
                .filter(|cmd| cmd[0] == 0x1b)
                .map(|cmd| cmd[4])
                .collect::<Vec<_>>(),
            [0, 1]
        );
        if tail.is_empty() {
            plr2br_no_write(f)
        } else {
            plr2bw_one_mark(&commands)
        }
    }

    fn samples(stages: &[RepairStage], issued: bool) {
        let readings = plr2bw_readings(stages, 2);
        assert_eq!(
            (readings[0].changes, readings[0].version),
            (readings[1].changes, readings[1].version)
        );
        for r in readings {
            assert!(!r.unsettled && r.pending.is_none() && r.selected.is_none());
            assert_eq!(r.condition, crate::pb::TornTailCondition::StatementNeeded);
        }
        use RepairStage::*;
        assert!(matches!(
            stages,
            [
                Prepared,
                Before(1),
                Sample { .. },
                Before(2),
                Sample { .. },
                Permit,
                Write(..),
                ..
            ]
        ));
        plr2bw_dispatch(stages, issued);
    }

    const RULE_FOUR: &'static [u8] = &[1, 0x92, 0x34, 8, 8, 1, 0x92, 0x34, 8, 8, 0x11, 0x34];

    async fn complete(&self, f: &RepairRoute, path: RerunPath, shape: RowShape) {
        self.complete_observed(f, path, shape, None).await
    }

    /// R12 brackets exactly the final projection, including the startup
    /// case where a matching marker can skip all SQL changes.
    async fn complete_observed(
        &self,
        f: &RepairRoute,
        path: RerunPath,
        shape: RowShape,
        observer: Option<CatalogIndex>,
    ) {
        let entry = f.rt.active_tape_fences(UUID);
        let req = self.preview(f, path, shape, !entry.is_empty()).await;
        let original_ack = self.ack(f, f.tags().contains(&SupersedeTail));
        let before = plr2br_snapshot(f);
        let sql = f.connection();
        sql.execute_batch("create table release_order(id text);
            create trigger observe_release after update of state on tape_io_fences
            when new.state='released' begin insert into release_order values(new.quarantine_id); end;").unwrap();
        let samples = Arc::new(Mutex::new(Vec::new()));
        let parity = before.tape_summary().closeout_due();
        if let Some(index) = observer {
            assert!(parity && path == RerunPath::Completion);
            let discard = samples.clone();
            plr2bw_watch(&f.rt, false, move |_, index, event| {
                if matches!(event, RepairStage::Discard) {
                    discard.lock().unwrap().push((
                        "discard",
                        index.fixture_apply_counts().unwrap()[0],
                        index.projected_through_sequence(UUID).unwrap(),
                    ));
                }
            });
            let release = samples.clone();
            crate::write_owner::before_release(
                f.rt.manifest().library_uuid(),
                Box::new(move || {
                    release.lock().unwrap().push((
                        "release",
                        index.fixture_apply_counts().unwrap()[0],
                        index.projected_through_sequence(UUID).unwrap(),
                    ));
                }),
            );
        } else {
            plr2bw_watch(&f.rt, false, |_, _, _| {});
        }
        let reply = f.call(req.clone()).await;
        let stages = plr2bw_stages(&f.rt);
        let ops = f.trace("confirmed");
        if path != RerunPath::Repair {
            assert_eq!(
                ops.iter().filter(|&&c| c == 0x10).count(),
                0,
                "read-only confirmation"
            );
            assert!(!ops.contains(&0x1b));
            plr2br_no_write(f);
        }
        let receipts = plr2bw_receipts(&f.paths, f.rt.manifest().library_uuid());
        let raises = receipts
            .iter()
            .filter_map(|(tag, n)| (*tag == FenceRaised).then_some(*n))
            .collect::<Vec<_>>();
        assert_eq!(raises.len(), entry.len().max(1), "FenceRaised count");
        if !entry.is_empty() {
            assert_eq!(raises, entry.iter().map(|(n, _)| *n).collect::<Vec<_>>());
        }
        let reply = reply.unwrap();
        assert!(reply.completed && reply.found.is_empty());
        assert_eq!(reply.tape_log_sequence, f.seq);
        let order = sql
            .prepare("select id from release_order order by rowid")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            order,
            raises
                .iter()
                .rev()
                .map(|n| format!("library:{n}"))
                .collect::<Vec<_>>(),
            "failure before own"
        );
        assert!(f.rt.active_tape_fences(UUID).is_empty());
        assert!(f.rt.standalone_drive_holds().unwrap().is_empty());
        Self::unfenced(f);
        let mut expected = vec![FenceRaised];
        if path == RerunPath::WholeEnd {
            assert!(reply.inspection.is_none() && stages.is_empty());
            Self::admissions(f, 2);
            self.ack(f, false);
            self.prefix(f, "whole end", self.at.sequence, self.at.sequence);
        } else {
            expected.push(SupersedeTail);
            if raises.len() == 2 {
                expected.push(FenceRaised);
            }
            let ack = self.ack(f, true);
            if original_ack.is_some() {
                assert_eq!(ack, original_ack);
            }
            let i = reply.inspection.as_ref().unwrap();
            assert_eq!(i.named_files, self.named_files());
            assert_eq!(
                (i.path(), i.shape(), i.rerun),
                (path, shape, Some(!entry.is_empty()))
            );
            assert_eq!(
                i.native_reference,
                req.repair.as_ref().unwrap().preview_reference
            );
            if path == RerunPath::Repair {
                plr2bw_repaired(&reply, &req, shape);
                Self::rewrite_commands(f, shape, &[&[0x10, 0x34][..], Self::RULE_FOUR].concat());
                plr2bw_completed_commands(&f.commands.lock().unwrap(), f.c);
                Self::samples(&stages, true);
                assert!(!plr2bw_dispatch(&stages, true).failed);
                assert_eq!(stages.len(), 7 + usize::from(parity));
                if parity {
                    assert!(matches!(stages.last(), Some(RepairStage::Discard)));
                }
            } else {
                let commands = f.commands.lock().unwrap().clone();
                let start = commands
                    .iter()
                    .position(|cmd| cmd[0] == 0x92 && plr2i_located(cmd) == f.c - 2)
                    .unwrap();
                assert_eq!(
                    ops[start..],
                    [Self::inspection(shape), Self::RULE_FOUR].concat()
                );
                assert_eq!(plr2i_located(&commands[start + 6]), f.c - 2);
                assert_eq!(plr2i_located(&commands[start + 11]), f.c - 1);
                assert_eq!(commands[commands.len() - 2][1] & 7, 3);
                if parity {
                    assert!(matches!(stages.as_slice(), [RepairStage::Discard]));
                    let readings = samples.lock().unwrap();
                    eprintln!("projection samples {readings:?}");
                    let first = readings[0].1;
                    let old = if matches!(f.owner, RepairOwner::Mounted(_)) {
                        f.seq
                    } else {
                        self.at.sequence
                    };
                    assert_eq!(
                        readings.as_slice(),
                        [("discard", first, old), ("release", first + 1, f.seq)]
                    );
                } else {
                    assert!(stages.is_empty());
                }
            }
            self.published(f);
            let seq = self.at.sequence + 1;
            let after = self.prefix(f, "confirmed", seq, seq);
            if before.log_reference().0 == seq {
                assert_eq!(after, f.rt.native_reference(&before).unwrap());
            }
        }
        expected.extend(vec![FenceReleased; raises.len()]);
        assert_eq!(f.tags(), expected);
        self.rewritten(f, true, false);
    }
}

/// Route-specific cases keep proof failures on one actor visible even if the
/// other also fails its check.
macro_rules! repair_routes {
    ($mounted:ident, $daemon:ident, $case:ident $(, $arg:expr)* $(,)?) => {
        #[tokio::test]
        async fn $mounted() { $case(false $(, $arg)*).await; }
        #[tokio::test]
        async fn $daemon() { $case(true $(, $arg)*).await; }
    }
}

async fn plr2br_read_cut(daemon: bool) {
    let (h, f) = RepairHistory::start(plr2a2a_fixture("open"), daemon, false);
    let response = f.call(plr2bw_request(UUID, f.seq, "HAND", false)).await;
    f.world
        .lock()
        .unwrap()
        .power_cut(BAY, h.tape.records.len())
        .unwrap();
    assert_eq!(
        f.rt.active_tape_fences(UUID).len(),
        0,
        "read-only cut raised a fence"
    );
    h.standing(&f, &[]);
    h.unchanged(&f);
    h.prefix(&f, "cut", f.seq, f.seq);
    let preview = response.unwrap();
    let i = preview.inspection.unwrap();
    assert!(!preview.completed && preview.found.is_empty());
    assert_eq!(i.rerun, Some(false));
    assert_eq!(
        (i.path(), i.shape()),
        (RerunPath::Repair, RowShape::TornFile)
    );
    assert_eq!(i.native_reference.unwrap().sequence, Some(f.seq));
    plr2br_rules(&f, RepairHistory::inspection(RowShape::TornFile));
    plr2br_no_write(&f);
    let f = h.restart(f);
    h.standing(&f, &[]);
    h.complete(&f, RerunPath::Repair, RowShape::TornFile).await;
    f.finish();
}
repair_routes!(plr2br_r01_mounted, plr2br_r01_daemon, plr2br_read_cut);

async fn plr2br_motion_cut(daemon: bool) {
    let (h, f) = RepairHistory::start(plr2a2a_fixture("open"), daemon, true);
    let req = h
        .preview(&f, RerunPath::Repair, RowShape::TornFile, false)
        .await;
    if daemon {
        *f.fault.lock().unwrap() = Some(0x1b);
    } else {
        let mut world = f.world.lock().unwrap();
        let d = world.drive_states.get_mut(&BAY).unwrap();
        assert!(d.next_read_position_sense.is_none());
        d.unload_leaves_unthreaded = true;
    }
    plr2bw_watch(&f.rt, false, |_, _, _| {});
    let result = f.call(req).await;
    let trace = f.trace("UNLOAD");
    let commands = f.commands.lock().unwrap().clone();
    assert_eq!(
        commands
            .iter()
            .filter(|cmd| cmd[0] == 0x1b)
            .map(|cmd| cmd[4])
            .collect::<Vec<_>>(),
        [0]
    );
    let suffix: &[u8] = if daemon {
        &[0xb8, 0xb8, 0x1b]
    } else {
        &[0x1e, 0x1b, 0, 0x34]
    };
    assert!(trace.ends_with(suffix));
    plr2br_rules(
        &f,
        &[RepairHistory::inspection(RowShape::TornFile), suffix].concat(),
    );
    assert!(plr2bw_stages(&f.rt).is_empty());
    plr2br_no_write(&f);
    plr2br_error(result, &plr2br_unload_error(daemon));
    h.standing(&f, &[FenceRaised, SupersedeTail]);
    h.prefix(&f, "UNLOAD", f.seq, f.seq);
    h.unchanged(&f);
    let f = plr2br_resolve(f, h.config.clone(), daemon).await;
    h.complete(&f, RerunPath::Repair, RowShape::TornFile).await;
    f.finish();
}
repair_routes!(plr2br_r03_mounted, plr2br_r03_daemon, plr2br_motion_cut);

async fn plr2br_store_cut(daemon: bool) {
    let fixture = plr2a2a_fixture("open");
    let mounted_store = fixture.state.calibration_control().clone();
    let (h, f) = RepairHistory::start(fixture, daemon, false);
    let store = match &f.owner {
        RepairOwner::Seated(actor, _) => actor.volume_store().clone(),
        _ => mounted_store,
    };
    let mounted = store.last_generation();
    let req = h
        .preview(&f, RerunPath::Repair, RowShape::TornFile, false)
        .await;
    let prior = store.last_generation();
    assert_eq!(prior, mounted);
    store.force_last_generation(u64::MAX);
    plr2bw_watch(&f.rt, false, |_, _, _| {});
    let result = f.call(req).await;
    let stages = plr2bw_stages(&f.rt);
    assert_eq!(store.last_generation(), u64::MAX);
    store.force_last_generation(prior);
    assert_eq!(store.last_generation(), prior);
    drop(store);
    h.standing(&f, &[FenceRaised, SupersedeTail]);
    RepairHistory::rewrite_commands(&f, RowShape::TornFile, &[]);
    RepairHistory::samples(&stages, false);
    assert_eq!(stages.len(), 7);
    plr2br_error(
        result,
        "repair WRITE FILEMARKS not issued: media-write fence refused dispatch (CDB not sent): \
         durable write-epoch advance failed: calibration control: calibration_generation \
         allocator exhausted; failing closed",
    );
    h.prefix(&f, "store cut", f.seq, f.seq);
    h.unchanged(&f);
    let f = h.restart(f);
    h.standing(&f, &[FenceRaised, SupersedeTail]);
    h.complete(&f, RerunPath::Repair, RowShape::TornFile).await;
    f.finish();
}
repair_routes!(
    plr2br_r04_store_mounted,
    plr2br_r04_store_daemon,
    plr2br_store_cut
);

/// Refusals precede the binding checks. Keep the unbound direct control
/// separate from replay of the actual first confirmation.
async fn plr2br_stretch_refusals(
    h: &RepairHistory,
    f: &RepairRoute,
    original: crate::pb::SupersedeTailRequest,
    damaged: bool,
) {
    let active = f.rt.active_tape_fences(UUID);
    let expected = if damaged {
        format!(
            "TornTailDamagedStretch: the saved block at LBA {} did not read (03/11/00); \
             nothing was written. Copy the tape's files elsewhere, then retire it with rem tape retire \
             (which refuses while parity closeout is due). If supersede-tail already ran on this \
             cartridge since it was loaded, reload it and run supersede-tail again.",
            f.c - 2
        )
    } else {
        plr2br_changed(active[0].0)
    };
    for request in [
        plr2bw_request(UUID, f.seq, "HAND", false),
        original,
        plr2bw_request(UUID, f.seq, "HAND", true),
    ] {
        plr2br_error(f.call(request).await, &expected);
        plr2br_rules(
            f,
            if damaged {
                &[0x92, 0x34, 8]
            } else {
                &[0x92, 0x34, 8, 8]
            },
        );
        plr2br_no_write(f);
        assert_eq!(f.rt.active_tape_fences(UUID), active);
        h.standing(f, &[FenceRaised, SupersedeTail, FenceRaised]);
        h.prefix(f, "refused", f.seq, f.seq);
    }
}

async fn plr2br_write_failure(daemon: bool, fault: Option<RewriteFault>) {
    let (h, f) = RepairHistory::start(plr2a2a_fixture("open"), daemon, false);
    let req = h
        .preview(&f, RerunPath::Repair, RowShape::TornFile, false)
        .await;
    f.world
        .lock()
        .unwrap()
        .drive_states
        .get_mut(&BAY)
        .unwrap()
        .rewrite_fault = fault;
    if fault.is_none() {
        assert!(!daemon);
        *f.fault.lock().unwrap() = Some(REJECT_REPAIR_MARK);
    }
    plr2bw_watch(&f.rt, false, |_, _, _| {});
    let result = f.call(req.clone()).await;
    let stages = plr2bw_stages(&f.rt);
    h.standing(&f, &[FenceRaised, SupersedeTail, FenceRaised]);
    h.prefix(&f, "failed mark", f.seq, f.seq);
    RepairHistory::rewrite_commands(&f, RowShape::TornFile, &[0x10]);
    RepairHistory::samples(&stages, true);
    assert!(matches!(
        stages.as_slice(),
        [_, _, _, _, _, _, _, RepairStage::Fenced]
    ));
    let active = f.rt.active_tape_fences(UUID);
    let r = &active[1].1;
    let ev = plr2bw_dispatch(&stages, true);
    assert_eq!(r.evidence, Some(recovery_log::CompletionEvidence::from(ev)));
    assert!(ev.failed);
    assert_eq!(*f.fault.lock().unwrap(), None);
    let answer = if fault.is_some() {
        assert_eq!(
            ev.host_status,
            Some(remanence_scsi::error::SG_ERR_DID_TIME_OUT)
        );
        "WRITE FILEMARKS answered host timeout"
    } else {
        assert_eq!(ev.scsi_status, Some(2));
        let sense = ev.current_sense().unwrap();
        assert_eq!((sense.key, sense.asc, sense.ascq), (3, 12, 0));
        "WRITE FILEMARKS answered 03/0c/00"
    };
    assert_eq!(plr2bw_text(r, "failure"), "write-filemarks");
    assert_eq!(plr2bw_text(r, "answer"), answer);
    plr2br_error(
        result,
        &format!(
            "TornTailRepairFailed: write-filemarks. {answer}. The tape stays closed for writing \
             and readable. run supersede-tail again to resume or inspect the repair."
        ),
    );
    let damaged = matches!(fault, Some(RewriteFault::CutInsideStretch { .. }));
    let whole = fault == Some(RewriteFault::CutAfterBoth);
    let unchanged = matches!(fault, None | Some(RewriteFault::CutBeforeWrite));
    if unchanged {
        h.unchanged(&f)
    } else {
        h.rewritten(&f, whole, damaged);
    }
    let f = h.restart(f);
    assert_eq!(f.rt.active_tape_fences(UUID), active);
    h.standing(&f, &[FenceRaised, SupersedeTail, FenceRaised]);
    if damaged {
        plr2br_stretch_refusals(&h, &f, req, true).await;
    } else if unchanged {
        h.complete(&f, RerunPath::Repair, RowShape::TornFile).await;
    } else if whole {
        h.complete(&f, RerunPath::Completion, RowShape::Unspecified)
            .await;
    } else {
        h.complete(&f, RerunPath::Repair, RowShape::NothingReadable)
            .await;
    }
    f.finish();
}
repair_routes!(
    plr2br_r05_mounted,
    plr2br_r05_daemon,
    plr2br_write_failure,
    Some(RewriteFault::CutInsideStretch { damaged: 1 })
);
repair_routes!(
    plr2br_r06_mounted,
    plr2br_r06_daemon,
    plr2br_write_failure,
    Some(RewriteFault::CutAfterStretch)
);
repair_routes!(
    plr2br_r07_mounted,
    plr2br_r07_daemon,
    plr2br_write_failure,
    Some(RewriteFault::CutAfterBoth)
);

repair_routes!(
    plr2br_r08a_mounted,
    plr2br_r08a_daemon,
    plr2br_write_failure,
    Some(RewriteFault::CutBeforeWrite)
);
#[tokio::test]
async fn plr2br_r08b_mounted() {
    plr2br_write_failure(false, None).await;
}

/// A Good mark still requires the rewind and both physical proofs. Check
/// the first failing read and its durable diagnosis before trying again.
async fn plr2br_bad_readback(daemon: bool, changed: bool) {
    let (h, f) = RepairHistory::start(plr2a2a_fixture("open"), daemon, false);
    let req = h
        .preview(&f, RerunPath::Repair, RowShape::TornFile, false)
        .await;
    let fault = if changed {
        RewriteFault::GoodButBlockChanged { back: 1 }
    } else {
        RewriteFault::GoodButEndNotWritten
    };
    f.world
        .lock()
        .unwrap()
        .drive_states
        .get_mut(&BAY)
        .unwrap()
        .rewrite_fault = Some(fault);
    plr2bw_watch(&f.rt, false, |_, _, _| {});
    let result = f.call(req.clone()).await;
    let stages = plr2bw_stages(&f.rt);
    h.standing(&f, &[FenceRaised, SupersedeTail, FenceRaised]);
    h.prefix(&f, "failed rule 4", f.seq, f.seq);
    RepairHistory::samples(&stages, true);
    assert!(!plr2bw_dispatch(&stages, true).failed);
    assert!(matches!(stages[7], RepairStage::Fenced));
    assert_eq!(stages.len(), 8 + usize::from(changed));
    let proof = &RepairHistory::RULE_FOUR[..if changed { 5 } else { 10 }];
    RepairHistory::rewrite_commands(&f, RowShape::TornFile, &[&[0x10, 0x34][..], proof].concat());
    let active = f.rt.active_tape_fences(UUID);
    let r = &active[1].1;
    let (failure, answer, differences) = if changed {
        let pos = f.c - 2;
        let mut expected = h.tape.records[..f.c as usize].to_vec();
        let Record::Block(block) = &mut expected[pos as usize] else {
            panic!("saved data")
        };
        block[0] ^= 1;
        let world = f.world.lock().unwrap();
        let tape = &world.tapes["HAND"];
        assert!(tape.records == expected);
        assert!(tape.missing_eod_sense.is_none() && tape.unreadable_records.is_empty());
        assert!(matches!(stages.last(), Some(RepairStage::Diagnostic)));
        assert_eq!(plr2bw_text(r, "positions"), pos.to_string());
        assert_eq!(plr2bw_text(r, "files"), format!("object {}", f.id));
        (
            "stretch-differs",
            format!("READ at LBA {pos} answered a different block of {BLOCK} bytes"),
            format!(
                " LBA {pos}, object {}, a different block of {BLOCK} bytes, original held (statement).",
                f.id
            ),
        )
    } else {
        h.rewritten(&f, false, false);
        (
            "end-not-proven",
            format!("READ at LBA {} answered 03/11/00", f.c),
            String::new(),
        )
    };
    assert_eq!(plr2bw_text(r, "failure"), failure);
    assert_eq!(plr2bw_text(r, "answer"), answer);
    plr2br_error(
        result,
        &format!(
            "TornTailRepairFailed: {failure}. {answer}.{differences} The tape stays closed for \
             writing and readable. run supersede-tail again to resume or inspect the repair."
        ),
    );
    let f = h.restart(f);
    assert_eq!(f.rt.active_tape_fences(UUID), active);
    h.standing(&f, &[FenceRaised, SupersedeTail, FenceRaised]);
    if changed {
        plr2br_stretch_refusals(&h, &f, req, false).await;
    } else {
        h.complete(&f, RerunPath::Repair, RowShape::NothingReadable)
            .await;
    }
    f.finish();
}
repair_routes!(
    plr2br_r10a_mounted,
    plr2br_r10a_daemon,
    plr2br_bad_readback,
    true
);
repair_routes!(
    plr2br_r10b_mounted,
    plr2br_r10b_daemon,
    plr2br_bad_readback,
    false
);

/// A new torn closeout belongs to a closed parity session. It cannot
/// resurrect the repair that just released the tape.
async fn plr2br_sidecar_cut(daemon: bool) {
    let (h, mut f) = RepairHistory::start(plr2bw_parity_repair(), daemon, false);
    h.complete(&f, RerunPath::Repair, RowShape::CloseoutSidecar)
        .await;
    let snap = plr2br_snapshot(&f);
    let head = snap.tape_summary();
    assert!(head.closeout_due());
    assert_eq!(head.last_session_end.as_ref().unwrap().tail_file_count, 0);
    f.seq = snap.log_reference().0;
    let released = plr2bw_receipts(&f.paths, f.rt.manifest().library_uuid());
    let at = f.rt.native_reference(&snap).unwrap();
    {
        let mut w = f.world.lock().unwrap();
        let t = w.tapes.get_mut("HAND").unwrap();
        assert_eq!(t.records.len() as u64, f.c);
        t.records.push(Record::Block(plr2i_sidecar().0));
        w.power_cut_during_write(BAY, f.c as usize + 1).unwrap();
    }
    let f = h.restart(f);
    let reply = f.call(plr2bw_request(UUID, f.seq, "HAND", false)).await;
    plr2br_error(
        reply,
        &format!(
            "TornTailInterruptedCloseout: the session ended at LBA {} and its closeout sidecar was cut; \
             this build cannot repair it. Copy the tape's files elsewhere with rem tape restore --scan \
             (on a drive outside a library), or wait for a build that can repair it.",
            f.c
        ),
    );
    plr2br_rules(&f, &[0x92, 0x34, 8, 8, 8]);
    plr2br_no_write(&f);
    assert_eq!(f.rt.native_reference(&plr2br_snapshot(&f)).unwrap(), at);
    assert_eq!(
        plr2bw_receipts(&f.paths, f.rt.manifest().library_uuid()),
        released
    );
    assert!(f.rt.active_tape_fences(UUID).is_empty());
    RepairHistory::unfenced(&f);
    h.published(&f);
    f.finish();
}
repair_routes!(plr2br_r14_mounted, plr2br_r14_daemon, plr2br_sidecar_cut);

// The cases below require the section 6 process cuts.
fn plr2br_process_cut(
    result: Result<crate::pb::SupersedeTailResponse, tonic::Status>,
    point: &str,
) {
    let error = result.expect_err("process cut");
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(error.message(), format!("injected repair cut at {point}"));
    assert_eq!(
        error.metadata().get("remanence-test-crash-cut").unwrap(),
        "true"
    );
}

async fn plr2br_fence_cut(daemon: bool, whole: bool) {
    let (h, f) = RepairHistory::start(plr2a2a_fixture("open"), daemon, false);
    let req = h
        .preview(&f, RerunPath::Repair, RowShape::TornFile, false)
        .await;
    crate::write_owner::cut_after_repair_fence(f.rt.manifest().library_uuid());
    plr2bw_watch(&f.rt, false, |_, _, _| {});
    plr2br_process_cut(f.call(req).await, "Fence");
    assert!(plr2bw_stages(&f.rt).is_empty());
    plr2br_rules(&f, RepairHistory::inspection(RowShape::TornFile));
    plr2br_no_write(&f);
    h.unchanged(&f);
    h.standing(&f, &[FenceRaised]);
    h.prefix(&f, "fence", f.seq, f.seq);
    if whole {
        let mut w = f.world.lock().unwrap();
        let t = w.tapes.get_mut("HAND").unwrap();
        t.records.truncate(f.c as usize);
        t.durable_frontier = t.records.len();
        t.missing_eod_sense = None;
        t.torn_read_bytes = None;
    }
    let f = h.restart(f);
    h.standing(&f, &[FenceRaised]);
    if whole {
        h.complete(&f, RerunPath::WholeEnd, RowShape::Unspecified)
            .await;
    } else {
        h.complete(&f, RerunPath::Repair, RowShape::TornFile).await;
    }
    f.finish();
}
repair_routes!(
    plr2br_r02a_mounted,
    plr2br_r02a_daemon,
    plr2br_fence_cut,
    false
);
repair_routes!(
    plr2br_r02b_mounted,
    plr2br_r02b_daemon,
    plr2br_fence_cut,
    true
);

async fn plr2br_before_write(daemon: bool) {
    let (h, f) = RepairHistory::start(plr2a2a_fixture("open"), daemon, false);
    let req = h
        .preview(&f, RerunPath::Repair, RowShape::TornFile, false)
        .await;
    crate::write_owner::cut_before_repair_write(f.rt.manifest().library_uuid());
    plr2bw_watch(&f.rt, false, |_, _, _| {});
    plr2br_process_cut(f.call(req).await, "BeforeWrite");
    assert!(matches!(
        plr2bw_stages(&f.rt).as_slice(),
        [RepairStage::Prepared]
    ));
    RepairHistory::rewrite_commands(&f, RowShape::TornFile, &[]);
    h.unchanged(&f);
    h.standing(&f, &[FenceRaised, SupersedeTail]);
    h.prefix(&f, "before write", f.seq, f.seq);
    let f = h.restart(f);
    h.standing(&f, &[FenceRaised, SupersedeTail]);
    h.complete(&f, RerunPath::Repair, RowShape::TornFile).await;
    f.finish();
}
repair_routes!(
    plr2br_r04_cut_mounted,
    plr2br_r04_cut_daemon,
    plr2br_before_write
);

/// For the deferred end, losing power even one motion later would land
/// the pending EOD. Perform the cut in the post-Good callback itself.
async fn plr2br_good_cut(daemon: bool, deferred: bool) {
    let (h, f) = RepairHistory::start(plr2a2a_fixture("open"), daemon, false);
    let req = h
        .preview(&f, RerunPath::Repair, RowShape::TornFile, false)
        .await;
    let id = f.rt.manifest().library_uuid();
    if deferred {
        let world = f.world.clone();
        let c = f.c as usize;
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .rewrite_fault = Some(RewriteFault::GoodButEndAtNextMotion);
        crate::write_owner::cut_after_repair_write(
            id,
            Some(Box::new(move || {
                let mut w = world.lock().unwrap();
                let tape = &w.tapes["HAND"];
                assert_eq!((tape.durable_frontier, tape.records.len()), (c, c));
                assert!(tape.missing_eod_sense.is_some());
                w.power_cut(BAY, c).unwrap();
            })),
        );
    } else {
        crate::write_owner::cut_after_repair_write(id, None);
    }
    plr2bw_watch(&f.rt, false, |_, _, _| {});
    plr2br_process_cut(f.call(req).await, "AfterWrite");
    let stages = plr2bw_stages(&f.rt);
    RepairHistory::samples(&stages, true);
    assert_eq!(stages.len(), 7);
    assert!(!plr2bw_dispatch(&stages, true).failed);
    RepairHistory::rewrite_commands(&f, RowShape::TornFile, &[0x10, 0x34]);
    h.rewritten(&f, !deferred, false);
    h.prefix(&f, "Good", f.seq, f.seq);
    h.standing(&f, &[FenceRaised, SupersedeTail]);
    let f = h.restart(f);
    h.standing(&f, &[FenceRaised, SupersedeTail]);
    if deferred {
        h.complete(&f, RerunPath::Repair, RowShape::NothingReadable)
            .await;
    } else {
        h.complete(&f, RerunPath::Completion, RowShape::Unspecified)
            .await;
    }
    f.finish();
}
repair_routes!(
    plr2br_r09a_mounted,
    plr2br_r09a_daemon,
    plr2br_good_cut,
    false
);
repair_routes!(
    plr2br_r09b_mounted,
    plr2br_r09b_daemon,
    plr2br_good_cut,
    true
);

/// The prior owner must be gone before the standalone put. Only the
/// standalone route needs to open state again. The seated fixture owns it.
fn plr2br_fresh_put(f: RepairRoute, config: remanence_state::RemConfig) {
    assert!(!plr2br_snapshot(&f).tape_summary().closeout_due());
    drop((f.rt, f.index));
    let (mut state, root) = match f.owner {
        RepairOwner::Mounted(mut mounted) => {
            mounted.actor.finish().unwrap();
            let Plr2bwMount {
                actor,
                library,
                _root,
                ..
            } = *mounted;
            drop((actor, library));
            (
                StateHandle::open_with_config(f.paths, config).unwrap(),
                _root,
            )
        }
        RepairOwner::Seated(actor, fixture) => {
            drop(actor);
            (fixture.state, fixture.root)
        }
    };
    let mut mount = backend(&mut state, &f.world, &root.path().join("locks"), fault()).unwrap();
    let mounted = mount.mount(target()).unwrap();
    let (mut actor, _) = own_mount!(mount, mounted, state);
    let put = actor.write_checkpointed(request(root.path(), "after-repair"));
    let finish = actor.finish();
    put.unwrap();
    finish.unwrap();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PublicationCut {
    RuleFour,
    Records,
    BeforeRelease,
}

/// Follow one real session across the three possible publication boundaries.
/// Count the native ending independently of the parity and projection checks.
async fn plr2br_publication(daemon: bool, named: bool, cut: PublicationCut) {
    use PublicationCut::*;
    let (fixture, shape) = match (cut, named) {
        (Records, false) => (plr2bw_parity_repair(), RowShape::CloseoutSidecar),
        (Records, true) => {
            let mut fixture = plr2i_parity();
            plr2i_end(
                &mut fixture,
                Some(remanence_state::tape_log::TailIdentity::Object(
                    PLR2A2A_ID.into(),
                )),
                true,
                None,
                false,
            );
            (fixture, RowShape::NothingReadable)
        }
        _ => (
            plr2a2a_fixture(if named { "named" } else { "open" }),
            RowShape::TornFile,
        ),
    };
    let seated_index = (daemon && cut == Records).then(|| fixture.state.write_handle());
    let (h, mut f) = RepairHistory::start(fixture, daemon, false);
    let seq = f.seq;
    let head = h.original.tape_summary();
    assert_eq!(head.open_session.is_none(), named);
    assert_eq!(head.closeout_due(), cut == Records);
    if named {
        let end = head.last_session_end.as_ref().unwrap();
        assert_eq!(end.tail_file_count, 1);
        assert_eq!(end.synchronized_tail_blocks, 0);
        assert_eq!(end.proved_eod, None);
    }
    let req = h.preview(&f, RerunPath::Repair, shape, false).await;
    let id = f.rt.manifest().library_uuid();
    let point = match cut {
        RuleFour => {
            crate::write_owner::cut_after_rule_four(id);
            "RuleFour"
        }
        Records => {
            crate::write_owner::cut_inside_records(id);
            "Records"
        }
        BeforeRelease => {
            crate::write_owner::cut_before_release(id);
            "BeforeRelease"
        }
    };
    plr2bw_watch(&f.rt, false, |_, _, _| {});
    let result = f.call(req).await;
    let stages = plr2bw_stages(&f.rt);
    plr2br_process_cut(result, point);
    let native = seq + u64::from(cut != RuleFour);
    let floor = seq + u64::from(cut == BeforeRelease);
    let after_cut = h.prefix(&f, point, native, floor);
    f.seq = after_cut.sequence;
    RepairHistory::samples(&stages, true);
    assert_eq!(stages.len(), 7, "cut must precede any structural discard");
    assert!(!plr2bw_dispatch(&stages, true).failed);
    RepairHistory::rewrite_commands(
        &f,
        shape,
        &[&[0x10, 0x34][..], RepairHistory::RULE_FOUR].concat(),
    );
    plr2bw_completed_commands(&f.commands.lock().unwrap(), f.c);
    h.rewritten(&f, true, false);
    h.standing(&f, &[FenceRaised, SupersedeTail]);
    let ack = h.ack(&f, true);
    let raises = f.rt.active_tape_fences(UUID);
    if cut == RuleFour {
        let snap = plr2br_snapshot(&f);
        assert_eq!(snap.tape_summary().open_session, head.open_session);
        assert_eq!(snap.tape_summary().last_session_end, head.last_session_end);
    } else {
        h.published(&f);
    }
    let (f, observer) = if !daemon && cut == Records {
        let (f, index) = f.restart_with_index(h.config.clone(), false);
        (f, Some(index))
    } else {
        (h.restart(f), seated_index)
    };
    let reopened = h.prefix(
        &f,
        "before preview",
        native,
        if daemon { floor } else { native },
    );
    assert_eq!(reopened, after_cut);
    assert_eq!(f.rt.active_tape_fences(UUID), raises);
    assert_eq!(h.ack(&f, true), ack);
    h.complete_observed(&f, RerunPath::Completion, RowShape::Unspecified, observer)
        .await;
    if cut == BeforeRelease {
        plr2br_fresh_put(f, h.config);
    } else {
        f.finish();
    }
}
repair_routes!(
    plr2br_r11_open_mounted,
    plr2br_r11_open_daemon,
    plr2br_publication,
    false,
    PublicationCut::RuleFour
);
repair_routes!(
    plr2br_r11_named_mounted,
    plr2br_r11_named_daemon,
    plr2br_publication,
    true,
    PublicationCut::RuleFour
);
repair_routes!(
    plr2br_r12_open_mounted,
    plr2br_r12_open_daemon,
    plr2br_publication,
    false,
    PublicationCut::Records
);
repair_routes!(
    plr2br_r12_named_mounted,
    plr2br_r12_named_daemon,
    plr2br_publication,
    true,
    PublicationCut::Records
);
repair_routes!(
    plr2br_r13_open_mounted,
    plr2br_r13_open_daemon,
    plr2br_publication,
    false,
    PublicationCut::BeforeRelease
);
repair_routes!(
    plr2br_r13_named_mounted,
    plr2br_r13_named_daemon,
    plr2br_publication,
    true,
    PublicationCut::BeforeRelease
);
