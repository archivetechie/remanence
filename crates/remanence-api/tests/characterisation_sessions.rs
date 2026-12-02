//! Client-visible storage contracts over gRPC and virtual tape media.
//!
//! | ID | Observable behaviour | Boundary coverage and limits |
//! | --- | --- | --- |
//! | B01 | Acknowledged objects survive process exit and remain listed and readable. | API crash, restart and read tests; CLI fresh-command reads. |
//! | B02 | Later sessions and cartridge removal preserve earlier committed data. | API successive-session and restart tests; CLI successive puts. |
//! | B03 | Checkpoint and close return the durable objects the caller can release. | API explicit and automatic checkpoint tests. |
//! | B04 | Retrying the same object returns its identity without writing another copy. | API retry and CLI unchanged-file tests. |
//! | B05 | Abort preserves committed objects and hides unfinished objects. | API abort test; standalone exposes no abort command. |
//! | B06 | Conflicting access is refused while a tape is active and succeeds after close. | API conflicting-open test; internal handoff races remain lower-level tests. |
//! | B07 | Loading waits without data commands and eventually admits access without operator action. | API delayed-load and interrupted-unload tests. |
//! | B08 | Operators can observe loading, cancel work and resume safely after interruption. | API health during loading; cancellation/restart state matrix remains lower-level coverage. |
//! | B09 | Wrong pool, wrong cartridge and unsafe append targets are refused before media writes. | API pool, identity and unexpected-tail tests; CLI pool refusal. |
//! | B10 | Uncertain or failed writes do not become successful committed copies. | API lost-write-reply test; host journal and catalog failure cuts remain lower-level tests. |
//! | B11 | Finalized tapes remain readable and refuse more writes. | API finalization and bounded read-reopen tests; standalone lifecycle routing changes intentionally. |
//! | B12 | Catalog replay preserves committed copies, tape state and operator decisions. | Restart object/copy reads are covered; operator-state rebuild matrix has no public rebuild RPC. |
//! | B13 | State opens only when its format can be interpreted without losing data. | Format and migration tests remain; historical migration is outside the retained contract. |
//! | B14 | Resource exhaustion refuses work without damaging committed data. | API oversized-append test; internal memory-pressure cuts remain lower-level tests. |
//! | B15 | Standalone commands list and restore the files they acknowledge. | CLI dispatcher tests on fresh command invocations. |
//!
//! The fixture supplies media and initial configuration only. All session actions
//! and assertions on stored objects use generated RPC clients over HTTP/2.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyper_util::rt::TokioIo;
use remanence_api::{pb, ApiState};
use remanence_chaos::model::{
    DeviceRole, ModelTransport, Record, SharedVirtualWorld, VirtualTape, VirtualWorld,
};
use remanence_library::transport::TransferOutcome;
use remanence_library::{DiscoveryReport, ScsiError, SgTransport, StaticAllowlist, TimeoutClass};
use remanence_parity::{bootstrap::write_bootstrap_block, ParityConfig};
use remanence_state::library_runtime::LibraryRuntime;
use remanence_state::{ProvisionTapeInput, RemConfig, StateHandle, StateLockGuard, StatePaths};
use sha2::{Digest, Sha256};
use tonic::transport::{Channel, Endpoint, Server};

const UUID: [u8; 16] = [0x35; 16];
const BLOCK: u32 = 262144;
const LIBRARY: &str = "CHARACTERISATION-LIBRARY";
const BAY: u16 = 0x100;
const BARCODE: &str = "CHAR01L9";

/// The state paths of a fixture root, as the daemon resolves them from its configuration.
fn state_paths(config: &RemConfig) -> StatePaths {
    StatePaths::from_config(config.daemon.state_dir.join("config.toml"), config)
}

/// The catalog the daemon builds: the library runtime over the state root, installed on the
/// projection client. The runtime holds the state lock until every clone of it is dropped. The
/// drive-collection heartbeat, the idle-unload timers and the timer-park listener drop theirs
/// when shutdown begins; drive actors release theirs when their external mailbox owners and
/// active sessions are gone, permitting a second start in the same process.
fn open_runtime_catalog(config: &RemConfig) -> remanence_state::ProjectionClient {
    let paths = state_paths(config);
    let lock = Arc::new(StateLockGuard::acquire(&paths.state_dir).unwrap());
    let runtime = LibraryRuntime::open(&paths, config.audit.fsync, lock).unwrap();
    remanence_state::projector::open(&paths.sqlite_path)
        .unwrap()
        .with_library_runtime(runtime)
}

/// Provision a tape and assign it to a pool through the typed library authority, as the
/// operator commands do, and release the state again.
fn provision_in_pool(
    config: &RemConfig,
    tape_uuid: [u8; 16],
    voltag: &str,
    parity: ParityConfig,
    pool: &str,
) {
    let mut state = StateHandle::open_with_config(state_paths(config), config.clone()).unwrap();
    state
        .provision_tape(ProvisionTapeInput {
            tape_uuid,
            voltag: voltag.into(),
            block_size: BLOCK,
            parity,
            force: false,
        })
        .unwrap();
    let generation = state
        .library_runtime()
        .tape_state(tape_uuid)
        .unwrap()
        .assignment_generation;
    state
        .assign_tape_pool(tape_uuid, generation, Some(pool))
        .unwrap();
}

struct Harness {
    root: std::path::PathBuf,
    _temp: Option<tempfile::TempDir>,
    world: SharedVirtualWorld,
    config: RemConfig,
    injection: Arc<Mutex<Injection>>,
}

impl Harness {
    /// Wait for asynchronous actor teardown after the server task has ended.
    async fn wait_for_teardown(&self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match StateLockGuard::acquire(&self.config.daemon.state_dir) {
                Ok(lock) => {
                    drop(lock);
                    return;
                }
                Err(error) if error.is_state_lock_held() && Instant::now() < deadline => {
                    // Actor threads release their runtime owners asynchronously.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => {
                    panic!("state root still locked after asynchronous teardown: {error}")
                }
            }
        }
    }

    fn new(parity: bool) -> Self {
        Self::new_with_checkpoint_age(parity, 3600)
    }

    /// A fixture whose pending checkpoint batch goes overdue after `checkpoint_age` seconds.
    fn new_with_checkpoint_age(parity: bool, checkpoint_age: u64) -> Self {
        let temp = if let Some(parent) = std::env::var_os("CHARACTERISATION_CRASH_PARENT") {
            tempfile::tempdir_in(parent).unwrap()
        } else {
            tempfile::tempdir().unwrap()
        };
        let root = temp.path().to_path_buf();
        let path = root.display();
        let config = remanence_state::parse_config_toml(&format!(
            r#"
[daemon]
state_dir = "{path}"
default_idle_timeout_seconds = 1800
io_memory_ceiling = "64 MiB"
append_ring_bytes = "16 MiB"
checkpoint_max_objects = 100
checkpoint_max_age_seconds = {checkpoint_age}
[tape_io]
read_reservoir_bytes = "16 MiB"
[[libraries]]
serial = "{LIBRARY}"
[[tape_pools]]
id = "archive"
block_size = 262144
[[tape_pools]]
id = "other"
block_size = 262144
[journal]
dir = "{path}/journals"
require_trusted_volume = false
[audit]
dir = "{path}/audit"
fsync = true
[index]
sqlite_path = "{path}/index.sqlite"
[cache]
tape_catalog_dir = "{path}/cache"
"#
        ))
        .unwrap();
        let parity = if parity {
            ParityConfig::Scheme(remanence_parity::ParityScheme {
                id: remanence_parity::SchemeId::new_static("rs-test"),
                data_blocks_per_stripe: 2,
                parity_blocks_per_stripe: 1,
                stripes_per_neighborhood: 3,
            })
        } else {
            ParityConfig::None
        };
        {
            let _owner =
                remanence_state::StateLockGuard::acquire(&config.daemon.state_dir).unwrap();
            remanence_state::authority_layout::admit_owned_config(&config).unwrap();
        }
        provision_in_pool(&config, UUID, BARCODE, parity.clone(), "archive");
        let bootstrap = remanence_api::build_tape_bootstrap(
            UUID,
            BLOCK,
            parity,
            "2026-10-29T00:00:00Z",
            "characterisation",
        );
        let mut block = vec![0; BLOCK as usize];
        write_bootstrap_block(&bootstrap, &mut block).unwrap();
        let mut tape = VirtualTape::empty(18_000_000_000_000, BLOCK);
        tape.records = vec![Record::Block(block), Record::Filemark];
        tape.written_bytes = u64::from(BLOCK);
        let mut world =
            VirtualWorld::single_drive(LIBRARY, BAY, "CHARACTERISATION-DRIVE", 0x400, 2);
        world.put_tape_in_drive(BAY, BARCODE, Some(0x400), tape);
        Self {
            root,
            _temp: Some(temp),
            world: Arc::new(Mutex::new(world)),
            config,
            injection: Arc::default(),
        }
    }

    async fn start(&self) -> Client {
        let report = DiscoveryReport {
            libraries: vec![self.world.lock().unwrap().library_snapshot()],
            unattached_drives: vec![],
            complete: true,
            incomplete_evidence: vec![],
            warnings: vec![],
        };
        let world = Arc::clone(&self.world);
        let injection = Arc::clone(&self.injection);
        let spool = self.root.join("spool");
        std::fs::create_dir_all(&spool).unwrap();
        let local_roots = remanence_api::LocalSourceRoots::open_and_check(
            &self.config.daemon.local_source_roots,
            &spool,
        )
        .unwrap();
        let state = ApiState::with_drive_pool_opener(
            open_runtime_catalog(&self.config),
            &self.config,
            report,
            StaticAllowlist::new([LIBRARY]),
            spool,
            64 * 1024 * 1024,
            move |library, policy| {
                let world = Arc::clone(&world);
                let injection = Arc::clone(&injection);
                library.open_with(policy, move |path| {
                    let role = world
                        .lock()
                        .unwrap()
                        .role_for_path(path)
                        .expect("model path");
                    Ok(Box::new(Transport {
                        inner: ModelTransport::new(Arc::clone(&world), role),
                        role,
                        injection: Arc::clone(&injection),
                    }) as Box<dyn SgTransport>)
                })
            },
        )
        .unwrap();
        let state = state.with_local_source_roots(local_roots);
        let (client, server) = tokio::io::duplex(1024 * 1024);
        let task = tokio::spawn(
            Server::builder()
                .add_service(
                    pb::write_session_service_server::WriteSessionServiceServer::new(
                        state.write_session_service(),
                    ),
                )
                .add_service(
                    pb::read_session_service_server::ReadSessionServiceServer::new(
                        state.read_session_service(),
                    ),
                )
                .add_service(pb::catalog_server::CatalogServer::new(
                    state.catalog_service(),
                ))
                .add_service(pb::daemon_server::DaemonServer::new(state.daemon_service()))
                .add_service(pb::audit_server::AuditServer::new(state.audit_service()))
                .add_service(pb::library_service_server::LibraryServiceServer::new(
                    state.library_service(),
                ))
                .serve_with_incoming(tokio_stream::iter([Ok::<_, std::io::Error>(server)])),
        );
        let client = Arc::new(Mutex::new(Some(client)));
        let channel = Endpoint::from_static("http://model.invalid")
            .connect_with_connector(tower::service_fn(move |_| {
                let client = client.lock().unwrap().take();
                async move {
                    client
                        .map(TokioIo::new)
                        .ok_or_else(|| std::io::Error::other("connection already used"))
                }
            }))
            .await
            .unwrap();
        Client {
            channel,
            state,
            task,
        }
    }
}

struct Client {
    channel: Channel,
    state: ApiState,
    task: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Client {
    /// Await server cancellation so its service handles release their state owners.
    async fn shutdown(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }

    fn reader(&self) -> pb::read_session_service_client::ReadSessionServiceClient<Channel> {
        pb::read_session_service_client::ReadSessionServiceClient::new(self.channel.clone())
    }
    fn writer(&self) -> pb::write_session_service_client::WriteSessionServiceClient<Channel> {
        pb::write_session_service_client::WriteSessionServiceClient::new(self.channel.clone())
    }
    async fn open(&self) -> pb::WriteSession {
        self.writer()
            .open_write_session(open_request("archive"))
            .await
            .unwrap()
            .into_inner()
    }
    async fn append(
        &self,
        session: &pb::WriteSession,
        name: &str,
        bytes: &[u8],
    ) -> pb::ObjectRecord {
        self.try_append(session, name, bytes).await.unwrap()
    }
    async fn try_append(
        &self,
        session: &pb::WriteSession,
        name: &str,
        bytes: &[u8],
    ) -> Result<pb::ObjectRecord, tonic::Status> {
        use pb::append_object_message::Payload;
        let digest = Sha256::digest(bytes).to_vec();
        let messages = vec![
            Payload::Start(pb::AppendObjectStart {
                session_id: session.session_id.clone(),
                caller_object_id: name.into(),
                declared_size_bytes: Some(bytes.len() as u64),
                expected_content_sha256: Some(digest.clone()),
                source_replay_capability: pb::SourceReplayCapability::ReplayFromStart as i32,
                ..Default::default()
            }),
            Payload::Chunk(pb::AppendObjectChunk {
                session_id: session.session_id.clone(),
                data: bytes.to_vec(),
            }),
            Payload::Finish(pb::AppendObjectFinish {
                session_id: session.session_id.clone(),
                expected_content_sha256: Some(digest),
                ..Default::default()
            }),
        ];
        self.writer()
            .append_object(tokio_stream::iter(messages.into_iter().map(|payload| {
                pb::AppendObjectMessage {
                    payload: Some(payload),
                }
            })))
            .await
            .map(tonic::Response::into_inner)
    }
    async fn checkpoint(&self, session: &pb::WriteSession) -> pb::CheckpointSessionResponse {
        self.writer()
            .checkpoint_session(pb::CheckpointSessionRequest {
                session_id: session.session_id.clone(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner()
    }
    async fn close(&self, session: &pb::WriteSession) -> pb::WriteSession {
        self.writer()
            .close_write_session(pb::CloseWriteSessionRequest {
                session_id: session.session_id.clone(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner()
    }
    async fn assert_object(&self, object: &pb::ObjectRecord, bytes: &[u8]) {
        let catalog = pb::catalog_client::CatalogClient::new(self.channel.clone())
            .get_object(pb::GetObjectRequest {
                pool_id: String::new(),
                key: Some(pb::get_object_request::Key::ObjectId(
                    object.object_id.clone(),
                )),
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(catalog.object_id, object.object_id);
        assert!(!catalog.copies.is_empty());
        let mut reader =
            pb::read_session_service_client::ReadSessionServiceClient::new(self.channel.clone());
        let request = pb::OpenReadSessionRequest {
            target: Some(pb::open_read_session_request::Target::TapeTarget(
                tape_target("archive"),
            )),
            ..Default::default()
        };
        // Completion can precede release of the operation's drive by a task turn.
        let session = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match reader.open_read_session(request.clone()).await {
                    Ok(session) => break session.into_inner(),
                    Err(error) if error.code() == tonic::Code::Aborted => {
                        let operation = error
                            .metadata()
                            .get_bin("remanence-busy-operation-bin")
                            .expect("finalization Busy carries its operation")
                            .to_bytes()
                            .unwrap();
                        uuid::Uuid::from_slice(&operation).expect("Busy operation is a UUID");
                    }
                    Err(error) => {
                        assert_eq!(error.code(), tonic::Code::FailedPrecondition, "{error}")
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("completed work releases the tape for reading");
        let mut stream = reader
            .read_object_range(pb::ReadObjectRangeRequest {
                session_id: session.session_id.clone(),
                object_id: object.object_id.clone(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner();
        let mut actual = Vec::new();
        while let Some(chunk) = stream.message().await.unwrap() {
            actual.extend(chunk.data);
        }
        assert_eq!(actual, bytes);
        reader
            .close_read_session(pb::CloseReadSessionRequest {
                session_id: session.session_id,
                ..Default::default()
            })
            .await
            .unwrap();
    }
}

fn tape_target(pool: &str) -> pb::TapeTarget {
    pb::TapeTarget {
        tape_uuid: UUID.to_vec(),
        mount_if_needed: true,
        required_pool_id: pool.into(),
        allow_unpooled: false,
    }
}
fn open_request(pool: &str) -> pb::OpenWriteSessionRequest {
    pb::OpenWriteSessionRequest {
        target: Some(pb::open_write_session_request::Target::TapeTarget(
            tape_target(pool),
        )),
        ..Default::default()
    }
}

#[tokio::test]
async fn checkpoint_and_close_report_objects_that_remain_readable_after_restart() {
    for parity in [false, true] {
        let fixture = Harness::new(parity);
        let client = fixture.start().await;
        let session = client.open().await;
        let first = client.append(&session, "first", b"checkpoint bytes").await;
        let second = client
            .append(&session, "second", b"more checkpoint bytes")
            .await;
        let checkpoint = client.checkpoint(&session).await;
        assert_eq!(
            checkpoint
                .committed_objects
                .iter()
                .map(|o| &o.object_id)
                .collect::<Vec<_>>(),
            vec![&first.object_id, &second.object_id]
        );
        assert_eq!(checkpoint.committed_copies.len(), 2);
        assert!(client
            .checkpoint(&session)
            .await
            .committed_objects
            .is_empty());
        let third = client.append(&session, "third", b"close bytes").await;
        let closed = client.close(&session).await;
        assert_eq!(closed.checkpointed_objects.len(), 1);
        assert_eq!(closed.checkpointed_objects[0].object_id, third.object_id);
        client.state.shutdown_drive_pool().await.unwrap();
        client.shutdown().await;
        fixture.wait_for_teardown().await;
        let client = fixture.start().await;
        client.assert_object(&first, b"checkpoint bytes").await;
        client
            .assert_object(&second, b"more checkpoint bytes")
            .await;
        client.assert_object(&third, b"close bytes").await;
        client.state.shutdown_drive_pool().await.unwrap();
    }
}

/// Every `RefusalRecorded` of the library log as `(code, name, subject_kind, subject_id, actor)`,
/// replayed from its bytes once the daemon has stopped and released the log. Reopening the state
/// to learn the log's identity appends nothing: its configuration is the one already accepted.
fn recorded_refusals(
    fixture: &Harness,
) -> Vec<(
    u64,
    String,
    String,
    Option<String>,
    remanence_state::AuditActor,
)> {
    use remanence_state::library_log::{
        native_view::NativeTapeView, store, DiagnosticEvent, DiagnosticValue,
    };
    let paths = state_paths(&fixture.config);
    let uuid = StateHandle::open_with_config(paths.clone(), fixture.config.clone())
        .unwrap()
        .library_runtime()
        .manifest()
        .library_uuid();
    let view = NativeTapeView::probe(&paths.journal_dir.join("tapes"), &paths.sqlite_path).unwrap();
    let mut found = Vec::new();
    store::replay_observed(&paths.audit_dir, uuid, &view, &mut |applied| {
        let record = applied.record();
        if let Some(d) = record.diagnostic() {
            if d.event == DiagnosticEvent::RefusalRecorded {
                let entry = |key: &str| {
                    d.detail
                        .0
                        .iter()
                        .find(|e| e.0.as_str() == key)
                        .map(|e| e.1.clone())
                };
                let (Some(DiagnosticValue::Unsigned(code)), Some(DiagnosticValue::Text(name))) =
                    (entry("code"), entry("name"))
                else {
                    panic!("a refusal record without its code and name: {d:?}");
                };
                found.push((
                    code,
                    name.as_str().to_owned(),
                    d.subject_kind.as_str().to_owned(),
                    d.subject_id.as_ref().map(|id| id.as_str().to_owned()),
                    record.envelope.actor.clone(),
                ));
            }
        }
        Ok(())
    })
    .unwrap();
    found
}

/// What starting the daemon records: the foreign drive poll is off, once per start (code 9).
fn foreign_poll_disabled() -> (
    u64,
    String,
    String,
    Option<String>,
    remanence_state::AuditActor,
) {
    (
        9,
        "ForeignDrivePollDisabled".to_owned(),
        "library".to_owned(),
        None,
        remanence_state::AuditActor::System,
    )
}

/// A timer checkpoint that runs more than a second past its batch deadline is counted in the
/// library log (`CheckpointBarrierAlarmUnrecorded`, code 11), once, naming the session's tape.
/// The second append is held in the transport past the one-second timer, so the timer's
/// checkpoint queues behind it and runs late. A session whose timer checkpoint runs on time
/// records nothing. Each start of the daemon also records its one code 9.
#[tokio::test]
async fn an_overdue_timer_checkpoint_is_counted_in_the_library_log() {
    let on_time = Harness::new_with_checkpoint_age(false, 1);
    let client = on_time.start().await;
    let session = client.open().await;
    client.append(&session, "first", b"first object").await;
    // The timer's checkpoint runs on its own deadline, with the actor idle.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    client.close(&session).await;
    client.state.shutdown_drive_pool().await.unwrap();
    client.shutdown().await;
    on_time.wait_for_teardown().await;
    assert_eq!(
        recorded_refusals(&on_time),
        [foreign_poll_disabled()],
        "an on-time checkpoint records no refusal"
    );

    let fixture = Harness::new_with_checkpoint_age(false, 1);
    let client = fixture.start().await;
    let session = client.open().await;
    client.append(&session, "first", b"first object").await;
    fixture.injection.lock().unwrap().write_delay = Duration::from_secs(3);
    client.append(&session, "second", b"second object").await;
    client.close(&session).await;
    client.state.shutdown_drive_pool().await.unwrap();
    client.shutdown().await;
    fixture.wait_for_teardown().await;
    // Code 9 comes from a thread that starts asynchronously with the daemon, so the two records
    // are compared as a set, not in order.
    let recorded = recorded_refusals(&fixture);
    let barrier = (
        11,
        "CheckpointBarrierAlarmUnrecorded".to_owned(),
        "tape".to_owned(),
        Some(uuid::Uuid::from_bytes(UUID).to_string()),
        remanence_state::AuditActor::System,
    );
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert!(recorded.contains(&foreign_poll_disabled()), "{recorded:?}");
    assert!(recorded.contains(&barrier), "{recorded:?}");
}

/// Replay typed close-out chains after daemon teardown, following `recorded_refusals`.
fn recorded_closeouts(fixture: &Harness) -> Vec<remanence_state::library_log::OperationRecorded> {
    use remanence_state::library_log::{native_view::NativeTapeView, store};
    let paths = state_paths(&fixture.config);
    let uuid = StateHandle::open_with_config(paths.clone(), fixture.config.clone())
        .unwrap()
        .library_runtime()
        .manifest()
        .library_uuid();
    let view = NativeTapeView::probe(&paths.journal_dir.join("tapes"), &paths.sqlite_path).unwrap();
    let mut records = Vec::new();
    store::replay_observed(&paths.audit_dir, uuid, &view, &mut |applied| {
        if let Some(operation) = applied.record().operation_recorded() {
            if operation.kind == remanence_state::library_log::OperationKind::TapeCloseout {
                records.push(operation.clone());
            }
        }
        Ok(())
    })
    .unwrap();
    records
}

/// Bind a write session's shutdown to its exact native ending, without a second owner.
fn assert_write_session_shutdown(fixture: &Harness, session_id: &[u8]) {
    let id = *uuid::Uuid::from_slice(session_id).unwrap().as_bytes();
    assert!(
        ruling24_native_records(&fixture.config).iter().any(|record| matches!(record,
            remanence_state::tape_log::Record::SessionEnded(end)
                if end.session_id == id
                    && end.reason == remanence_state::tape_log::SessionEndReason::GracefulShutdown)),
        "session {} has a native GracefulShutdown ending", uuid::Uuid::from_bytes(id)
    );
}

/// A graceful stop checkpoints pending data without motion; a fresh owner proves
/// the seated tape and rebuilds its partial epoch before accepting another write.
#[tokio::test]
async fn graceful_shutdown_restart_proves_closed_session_and_idle_unloads() {
    for other_drive in [false, true] {
        check_graceful_shutdown_restart(other_drive).await;
    }
}

/// Repeat the cold-open proof on the original drive and after an offline transfer
/// to another virtual drive, preserving the earlier OtherDrive restart coverage.
async fn check_graceful_shutdown_restart(other_drive: bool) {
    let mut fixture = Harness::new(true);
    fixture.config.daemon.drive_idle_unload_seconds = 0;
    let client = fixture.start().await;
    let session = client.open().await;
    let first = client
        .append(&session, "before-stop", b"committed by shutdown")
        .await;
    let before = fixture.world.lock().unwrap().command_log.len();
    client.state.shutdown_drive_pool().await.unwrap();
    {
        let world = fixture.world.lock().unwrap();
        assert!(world.drive_bays[&BAY].is_some());
        let commands = &world.command_log[before..];
        assert!(
            commands.iter().any(|c| c.opcode == 0x10),
            "shutdown checkpoints the open batch"
        );
        assert_eq!(
            commands
                .iter()
                .filter(|c| matches!(c.opcode, 0x01 | 0x1b | 0xa5))
                .count(),
            0
        );
    }
    let closed = client
        .writer()
        .get_write_session(pb::GetWriteSessionRequest {
            session_id: session.session_id.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        closed.state,
        pb::write_session::State::WriteSessionStateClosed as i32,
        "shutdown retains the completed session and its receipts"
    );
    assert_write_session_shutdown(&fixture, &session.session_id);
    let authority = remanence_state::TapeAuthority::open(
        fixture.config.journal.dir.join("tapes"),
        UUID,
        &fixture.config.index.sqlite_path,
    )
    .unwrap();
    use remanence_state::authority::TapeAuthorityView;
    let native = authority.freeze().unwrap();
    let end = native.tape_summary().last_session_end.as_ref().unwrap();
    assert_eq!(
        end.reason,
        remanence_state::tape_log::SessionEndReason::GracefulShutdown
    );
    assert_eq!(end.tail_file_count, 0);
    assert!(end.crash_ack_audit_sequence.is_none());
    let index = remanence_state::projector::open(&fixture.config.index.sqlite_path)
        .map(|catalog| catalog.write_handle())
        .unwrap();
    let tape = index.get_tape(&UUID).unwrap().unwrap();
    assert_eq!(
        tape.highest_protected_ordinal, tape.total_committed_ordinals,
        "graceful shutdown closes the session-owned partial epoch"
    );
    let cursor = tape.written_extent_lba.unwrap();
    client.shutdown().await;
    fixture.wait_for_teardown().await;

    let restart_bay = if other_drive {
        // Simulate an operator transfer while the daemon is stopped. Keep the
        // actual post-shutdown tape bytes and its recorded home slot.
        let mut world = fixture.world.lock().unwrap();
        let cartridge = world.drive_bays.get_mut(&BAY).unwrap().take();
        world.drive_bays.insert(BAY + 1, cartridge);
        world.drive_serials.insert(BAY + 1, "SECOND-DRIVE".into());
        world.drive_source_slots.insert(BAY, None);
        world.drive_source_slots.insert(BAY + 1, Some(0x400));
        world.drive_states.insert(BAY + 1, Default::default());
        world.drive_alert_flags.insert(BAY + 1, Default::default());
        world.element_layout.drive_count = 2;
        BAY + 1
    } else {
        BAY
    };

    let client = fixture.start().await;
    fixture.injection.lock().unwrap().commands.clear();
    let session = client.open().await;
    {
        let injection = fixture.injection.lock().unwrap();
        let commands = &injection.commands;
        let locates: Vec<_> = commands
            .iter()
            .filter(|c| c[0] == 0x92)
            .map(|c| u64::from_be_bytes(c[4..12].try_into().unwrap()))
            .collect();
        assert!(
            commands.iter().any(|c| c[0] == 0x01) || locates.contains(&0),
            "BOT identity positioning"
        );
        assert!(
            commands.iter().any(|c| c[0] == 0x08),
            "identity and committed epoch readback"
        );
        assert!(
            locates.contains(&(cursor - 1)),
            "predecessor filemark proof at C-1: {locates:?}"
        );
        assert!(commands.iter().any(|c| c[0] == 0x34), "READ POSITION proof");
        assert!(
            !locates.contains(&2),
            "a closed session epoch needs no committed Object readback"
        );
        assert_eq!(locates.last(), Some(&(cursor - 1)));
        let last_locate = commands.iter().rposition(|c| c[0] == 0x92).unwrap();
        assert_eq!(
            commands[last_locate..]
                .iter()
                .map(|c| c[0])
                .take(4)
                .collect::<Vec<_>>(),
            vec![0x92, 0x34, 0x08, 0x34],
            "after rebuild, read the predecessor filemark and prove position C before append"
        );
        assert!(
            !commands.iter().any(|c| matches!(c[0], 0x0a | 0x10)),
            "open rebuild writes no media"
        );
    }
    let second = client
        .append(&session, "after-stop", b"after checked rebuild")
        .await;
    client.close(&session).await;
    client.assert_object(&first, b"committed by shutdown").await;
    client
        .assert_object(&second, b"after checked rebuild")
        .await;
    let before = fixture.world.lock().unwrap().command_log.len();
    client.state.shutdown_drive_pool().await.unwrap();
    assert_eq!(
        fixture.world.lock().unwrap().command_log.len(),
        before,
        "idle shutdown sends no commands"
    );
    client.shutdown().await;
    fixture.wait_for_teardown().await;

    // Startup itself schedules the normal idle timer for the still-seated tape.
    fixture.config.daemon.drive_idle_unload_seconds = 1;
    let started = Instant::now();
    let client = fixture.start().await;
    assert!(fixture.world.lock().unwrap().drive_bays[&restart_bay].is_some());
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture.world.lock().unwrap().drive_bays[&restart_bay].is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("startup seated cartridge returns home on the idle schedule");
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(
        fixture
            .world
            .lock()
            .unwrap()
            .slots
            .iter()
            .find(|s| s.address == 0x400)
            .unwrap()
            .barcode
            .as_deref(),
        Some(BARCODE)
    );
    client.state.shutdown_drive_pool().await.unwrap();
}

/// Read sessions also close cleanly at shutdown and leave their cartridge seated.
#[tokio::test]
async fn graceful_shutdown_closes_read_session_without_motion() {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    client
        .append(&session, "readable", b"read session shutdown")
        .await;
    client.close(&session).await;
    let mut reader =
        pb::read_session_service_client::ReadSessionServiceClient::new(client.channel.clone());
    let read = reader
        .open_read_session(pb::OpenReadSessionRequest {
            target: Some(pb::open_read_session_request::Target::TapeTarget(
                tape_target("archive"),
            )),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let before = fixture.world.lock().unwrap().command_log.len();
    client.state.shutdown_drive_pool().await.unwrap();
    let closed = reader
        .get_read_session(pb::GetReadSessionRequest {
            session_id: read.session_id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        closed.code(),
        tonic::Code::NotFound,
        "shutdown releases the read session"
    );
    {
        let world = fixture.world.lock().unwrap();
        assert!(world.drive_bays[&BAY].is_some());
        assert_eq!(
            world.command_log[before..]
                .iter()
                .filter(|c| matches!(c.opcode, 0x01 | 0x1b | 0xa5))
                .count(),
            0
        );
    }
    drop(reader);
    client.shutdown().await;
    fixture.wait_for_teardown().await;
    let state = StateHandle::open_with_config(state_paths(&fixture.config), fixture.config.clone())
        .unwrap();
    state.library_runtime().catch_up().unwrap();
    assert_eq!(
        state
            .catalog()
            .session_state(uuid::Uuid::from_slice(&read.session_id).unwrap())
            .unwrap()
            .as_deref(),
        Some("closed"),
        "shutdown projects the read session's typed Closed observation"
    );
}

#[tokio::test]
async fn later_session_preserves_earlier_objects() {
    let fixture = Harness::new(true);
    let client = fixture.start().await;
    let session = client.open().await;
    let first = client.append(&session, "first", b"first session").await;
    client.close(&session).await;
    let session = client.open().await;
    let second = client.append(&session, "second", b"second session").await;
    client.close(&session).await;
    client.assert_object(&first, b"first session").await;
    client.assert_object(&second, b"second session").await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn active_write_excludes_conflicting_access_until_close() {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    let error = client
        .writer()
        .open_write_session(open_request("archive"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    client.close(&session).await;
    let next = client.open().await;
    client.close(&next).await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn wrong_pool_refuses_write_and_preserves_existing_object() {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    let object = client.append(&session, "first", b"right pool").await;
    client.close(&session).await;
    let error = client
        .writer()
        .open_write_session(open_request("other"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    client.assert_object(&object, b"right pool").await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn abort_keeps_checkpointed_data_and_hides_uncommitted_object() {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    let committed = client
        .append(&session, "committed", b"keep these bytes")
        .await;
    client.checkpoint(&session).await;
    let pending = client
        .append(&session, "pending", b"discard these bytes")
        .await;
    client
        .writer()
        .abort_write_session(pb::AbortWriteSessionRequest {
            session_id: session.session_id,
            reason: Some("caller stops".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let error = pb::catalog_client::CatalogClient::new(client.channel.clone())
        .get_object(pb::GetObjectRequest {
            pool_id: String::new(),
            key: Some(pb::get_object_request::Key::ObjectId(pending.object_id)),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
    client.assert_object(&committed, b"keep these bytes").await;
    client.state.shutdown_drive_pool().await.unwrap();
}

/// Raw transport evidence supplements the world model; it never supplies RPC outcomes.
#[derive(Default)]
struct Injection {
    held_barrier: Option<(
        tokio::sync::oneshot::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    )>,
    /// One WRITE barrier, taken out of the mutex before waiting.
    held_write: Option<(
        tokio::sync::oneshot::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    )>,
    /// Observe successfully forwarded WRITE bytes and the model records they created.
    #[expect(
        clippy::type_complexity,
        reason = "Keep this optional test callback inline beside the existing transport barriers"
    )]
    post_write: Option<Box<dyn FnMut(&[u8], &[u8]) + Send>>,
    load_delay: Duration,
    waiting_until: Option<Instant>,
    waiting_commands: Vec<u8>,
    move_full: bool,
    move_failures: usize,
    kernel_omits_residual: bool,
    corrected_eod: usize,
    corrected_filemark: usize,
    lose_write_reply: bool,
    lose_sidecar_reply: bool,
    lost_write_replies: usize,
    commands: Vec<Vec<u8>>,
    crash_cut: Option<(bool, std::path::PathBuf, SharedVirtualWorld)>,
    crash_writes: usize,
    /// Stall the next WRITE this long before the model sees it, then clear.
    write_delay: Duration,
    /// One READ failure after skipping this many READ dispatches, with current sense key/ASC.
    read_failure: Option<(usize, u8, u8)>,
}
struct Transport {
    inner: ModelTransport,
    role: DeviceRole,
    injection: Arc<Mutex<Injection>>,
}
impl Transport {
    fn before(&self, cdb: &[u8]) -> Result<(), ScsiError> {
        let mut injection = self.injection.lock().unwrap();
        if matches!(self.role, DeviceRole::Drive { .. }) {
            injection.commands.push(cdb.to_vec());
            if cdb[0] == 0x0a {
                injection.crash_writes += 1;
            }
            if let Some((after_commit, path, world)) = &injection.crash_cut {
                let cut = if *after_commit {
                    cdb[0] == 0x0a && injection.crash_writes == 2
                } else {
                    cdb[0] == 0x10 && cdb[1] & 1 == 0 && cdb[2..5] == [0, 0, 0]
                };
                if cut {
                    let world = world.lock().unwrap();
                    let tape = &world.tapes[BARCODE];
                    let records: Vec<(u8, Vec<u8>, u32)> = tape
                        .records
                        .iter()
                        .map(|record| match record {
                            Record::Block(bytes) => (0, bytes.clone(), 0),
                            Record::ZeroBlock(size) => (1, vec![], *size),
                            Record::Filemark => (2, vec![], 0),
                        })
                        .collect();
                    std::fs::write(
                        path,
                        serde_json::to_vec(&serde_json::json!({
                            "records": records, "written_bytes": tape.written_bytes,
                        }))
                        .unwrap(),
                    )
                    .unwrap();
                    std::process::exit(86);
                }
            }
        }
        if matches!(self.role, DeviceRole::Drive { .. })
            && injection
                .waiting_until
                .is_some_and(|until| Instant::now() < until)
        {
            injection.waiting_commands.push(cdb[0]);
            if cdb[0] == 0 {
                return Err(check_condition(2, 4, 1));
            }
        }
        if cdb[0] == 0xa5 && injection.move_full {
            injection.move_failures += 1;
            return Err(check_condition(5, 0x3b, 0x0d));
        }
        Ok(())
    }
}
fn check_condition(key: u8, asc: u8, ascq: u8) -> ScsiError {
    let mut sense = vec![0; 18];
    sense[0] = 0x70;
    sense[2] = key;
    sense[7] = 10;
    sense[12] = asc;
    sense[13] = ascq;
    ScsiError::CheckCondition {
        sense,
        bytes_transferred: 0,
    }
}
impl SgTransport for Transport {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.before(cdb)?;
        if cdb[0] == 0x08 && matches!(self.role, DeviceRole::Drive { .. }) {
            let mut injection = self.injection.lock().unwrap();
            if let Some((remaining, key, asc)) = injection.read_failure.as_mut() {
                if *remaining == 0 {
                    let error = check_condition(*key, *asc, 0);
                    injection.read_failure = None;
                    return Err(error);
                }
                *remaining -= 1;
            }
        }
        let result = self.inner.execute_in(cdb, buf);
        if let Err(ScsiError::CheckCondition { sense, .. }) = &result {
            let mut injection = self.injection.lock().unwrap();
            if injection.kernel_omits_residual
                && cdb[0] == 8
                && sense.get(2).is_some_and(|key| key & 0x80 != 0)
            {
                injection.corrected_filemark += 1;
                let mut sense = sense.clone();
                if cdb[1] & 1 == 0 {
                    // Variable READ filemarks transfer no data: when SG_IO
                    // omits its residual, sense must carry the requested bytes.
                    sense[3..7].copy_from_slice(&(buf.len() as u32).to_be_bytes());
                }
                return Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred: buf.len() as u32,
                });
            }
            if injection.kernel_omits_residual
                && cdb[0] == 8
                && sense.get(2).is_some_and(|key| key & 15 == 8)
            {
                // Recorded variable READ EOD: information=262144, SG_IO resid=0.
                let sense = vec![
                    0xf0, 0, 8, 0, 4, 0, 0, 0x58, 0, 0, 0, 0, 0, 5, 0x30, 0, 0x64, 2, 0x20, 0, 6,
                    1, 0x41, 0x4f, 0x58, 0x30, 0x33, 0x32, 0x4c, 0, 0, 0,
                ];
                assert_eq!(cdb[1] & 1, 0, "recorded outcome is a variable READ");
                assert_eq!(buf.len(), BLOCK as usize);
                injection.corrected_eod += 1;
                return Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred: BLOCK,
                });
            }
        }
        result
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        if cdb[0] == 0x0a && matches!(self.role, DeviceRole::Drive { .. }) {
            let delay = std::mem::take(&mut self.injection.lock().unwrap().write_delay);
            std::thread::sleep(delay);
        }
        self.before(cdb)?;
        if cdb[0] == 0x0a && matches!(self.role, DeviceRole::Drive { .. }) {
            let held = self.injection.lock().unwrap().held_write.take();
            if let Some((entered, release)) = held {
                let _ = entered.send(());
                let _ = release.recv();
            }
        }
        let outcome = self.inner.execute_out(cdb, buf)?;
        if cdb[0] == 0x0a && matches!(self.role, DeviceRole::Drive { .. }) {
            if let Some(observer) = self.injection.lock().unwrap().post_write.as_mut() {
                observer(cdb, buf);
            }
        }
        let mut injection = self.injection.lock().unwrap();
        let sidecar = cdb[0] == 0x0a
            && injection.lose_sidecar_reply
            && remanence_parity::sidecar::parse_sidecar_header_block(
                buf.get(..BLOCK as usize).unwrap_or(buf),
                &UUID,
            )
            .is_ok();
        if cdb[0] == 0x0a && (injection.lose_write_reply || sidecar) {
            injection.lose_sidecar_reply = false;
            injection.lose_write_reply = false;
            injection.lost_write_replies += 1;
            return Err(ScsiError::TransportError {
                status: 0,
                host_status: 3,
                driver_status: 0,
                info: 1,
                sense: vec![],
            });
        }
        Ok(outcome)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.before(cdb)?;
        if cdb[0] == 0x10 && cdb[1] & 1 == 0 && cdb[2..5] == [0, 0, 0] {
            let held = self.injection.lock().unwrap().held_barrier.take();
            if let Some((entered, release)) = held {
                let _ = entered.send(());
                let _ = release.recv();
            }
        }
        self.inner.execute_none(cdb)?;
        if (cdb[0] == 0x1b && cdb[4] & 1 != 0)
            || (cdb[0] == 0xa5 && u16::from_be_bytes([cdb[6], cdb[7]]) == BAY)
        {
            let mut injection = self.injection.lock().unwrap();
            injection.waiting_until = Some(Instant::now() + injection.load_delay);
        }
        Ok(())
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}

#[tokio::test]
async fn first_append_after_load_accepts_recorded_eod_without_kernel_residual() {
    let fixture = Harness::new(false);
    {
        let mut world = fixture.world.lock().unwrap();
        world.drive_bays.insert(BAY, None);
        let tape = world.tapes[BARCODE].clone();
        world.put_tape_in_slot(0x400, BARCODE, tape);
    }
    fixture.injection.lock().unwrap().kernel_omits_residual = true;
    let client = fixture.start().await;
    let session = client.open().await;
    let object = client
        .append(&session, "eod", b"first append after load")
        .await;
    client.close(&session).await;
    assert!(
        fixture.injection.lock().unwrap().corrected_eod > 0,
        "recorded sense reaches the production reader"
    );
    client
        .assert_object(&object, b"first append after load")
        .await;
    client.state.shutdown_drive_pool().await.unwrap();
}

/// The production wait uses a wall clock. This test spends two minutes in 02/04/01.
#[tokio::test]
async fn first_load_optimisation_and_subsequent_load_wait_without_data_commands() {
    let fixture = Harness::new(false);
    {
        let mut world = fixture.world.lock().unwrap();
        world.drive_bays.insert(BAY, None);
        let tape = world.tapes[BARCODE].clone();
        world.put_tape_in_slot(0x400, BARCODE, tape);
    }
    for delay in [Duration::from_secs(120), Duration::from_secs(2)] {
        {
            let mut injection = fixture.injection.lock().unwrap();
            injection.load_delay = delay;
            injection.waiting_commands.clear();
        }
        let client = fixture.start().await;
        let started = Instant::now();
        let session = tokio::time::timeout(Duration::from_secs(180), async {
            loop {
                match client
                    .writer()
                    .open_write_session(open_request("archive"))
                    .await
                {
                    Ok(session) => break session.into_inner(),
                    Err(error) => {
                        assert_eq!(error.code(), tonic::Code::FailedPrecondition, "{error}")
                    }
                }
                let health = pb::daemon_client::DaemonClient::new(client.channel.clone())
                    .health(())
                    .await
                    .unwrap()
                    .into_inner();
                assert_ne!(
                    health.status,
                    pb::health_response::Status::Unspecified as i32
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("loading eventually admits a write without operator action");
        assert!(started.elapsed() >= delay);
        {
            let injection = fixture.injection.lock().unwrap();
            assert!(injection.waiting_commands.contains(&0));
            assert!(
                injection
                    .waiting_commands
                    .iter()
                    .all(|opcode| matches!(opcode, 0 | 0x12)),
                "only TUR and INQUIRY during loading: {:?}",
                injection.waiting_commands
            );
        }
        client.close(&session).await;
        client.state.shutdown_drive_pool().await.unwrap();
        client.shutdown().await;
        fixture.wait_for_teardown().await;
        fixture
            .library_handle()
            .unload(BAY, Some(0x400), &StaticAllowlist::new([LIBRARY]))
            .unwrap();
    }
}

#[tokio::test]
async fn interrupted_unload_is_rethreaded_before_reading() {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    let object = client
        .append(&session, "kept", b"survives interrupted unload")
        .await;
    client.close(&session).await;
    fixture
        .world
        .lock()
        .unwrap()
        .leave_cartridge_unthreaded(BAY);
    client
        .assert_object(&object, b"survives interrupted unload")
        .await;
    assert!(!fixture.world.lock().unwrap().drive_states[&BAY].initializing_command_required);
    client.state.shutdown_drive_pool().await.unwrap();
}

impl Harness {
    fn library_handle(&self) -> remanence_library::LibraryHandle {
        let library = self.world.lock().unwrap().library_snapshot();
        let world = Arc::clone(&self.world);
        let injection = Arc::clone(&self.injection);
        library
            .open_with(&StaticAllowlist::new([LIBRARY]), move |path| {
                let role = world.lock().unwrap().role_for_path(path).unwrap();
                Ok(Box::new(Transport {
                    inner: ModelTransport::new(Arc::clone(&world), role),
                    role,
                    injection: Arc::clone(&injection),
                }) as Box<dyn SgTransport>)
            })
            .unwrap()
    }
}

/// Explicit robotics RPCs reopen hardware, so this case uses the public library boundary.
#[test]
fn move_check_condition_reports_failure_without_moving_cartridges() {
    let fixture = Harness::new(false);
    {
        let mut world = fixture.world.lock().unwrap();
        world.drive_bays.insert(BAY, None);
        let tape = world.tapes[BARCODE].clone();
        world.put_tape_in_slot(0x400, BARCODE, tape);
    }
    let mut library = fixture.library_handle();
    fixture.injection.lock().unwrap().move_full = true;
    let error = library
        .move_medium(0x400, 0x401, &StaticAllowlist::new([LIBRARY]))
        .unwrap_err();
    assert!(
        matches!(
            error,
            remanence_library::MoveError {
                kind: remanence_library::MoveErrorKind::DestinationFull { addr: 0x401 },
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(fixture.injection.lock().unwrap().move_failures, 1);
    assert!(
        !library.is_dirty(),
        "definite command rejection has a known outcome"
    );
    library.refresh().unwrap();
    assert_eq!(
        library
            .library()
            .slots
            .iter()
            .find(|slot| slot.element_address == 0x400)
            .unwrap()
            .cartridge
            .as_deref(),
        Some(BARCODE)
    );
    assert!(
        !library
            .library()
            .slots
            .iter()
            .find(|slot| slot.element_address == 0x401)
            .unwrap()
            .full
    );
}

/// A full slot is a definite refusal even when its barcode cannot be read.
#[test]
fn move_to_full_slot_preserves_both_cartridges() {
    for labelled in [false, true] {
        let fixture = Harness::new(false);
        {
            let mut world = fixture.world.lock().unwrap();
            world.drive_bays.insert(BAY, None);
            let tape = world.tapes[BARCODE].clone();
            world.put_tape_in_slot(0x400, BARCODE, tape);
            if labelled {
                world.put_tape_in_slot(
                    0x401,
                    "OTHERL9",
                    VirtualTape::empty(18_000_000_000_000, BLOCK),
                );
            } else {
                assert!(world.set_slot_full_without_voltag(0x401));
            }
        }
        let mut library = fixture.library_handle();
        let error = library
            .move_medium(0x400, 0x401, &StaticAllowlist::new([LIBRARY]))
            .unwrap_err();
        assert!(
            matches!(
                error,
                remanence_library::MoveError {
                    kind: remanence_library::MoveErrorKind::DestinationFull { .. },
                    ..
                }
            ),
            "{error}"
        );
        let world = fixture.world.lock().unwrap();
        assert!(world.slots.iter().all(|slot| slot.full));
        assert!(world
            .command_log
            .iter()
            .all(|command| command.opcode != 0xa5));
    }
}

#[test]
fn full_destination_refusal_leaves_source_cartridge_threaded() {
    let fixture = Harness::new(false);
    {
        let mut world = fixture.world.lock().unwrap();
        world.put_tape_in_slot(
            0x401,
            "OTHERL9",
            VirtualTape::empty(18_000_000_000_000, BLOCK),
        );
        world
            .drive_states
            .entry(BAY)
            .or_default()
            .unload_leaves_unthreaded = true;
    }
    let mut library = fixture.library_handle();
    let error = library
        .unload(BAY, Some(0x401), &StaticAllowlist::new([LIBRARY]))
        .unwrap_err();
    assert!(
        matches!(
            error,
            remanence_library::UnloadError::Move(remanence_library::MoveError {
                kind: remanence_library::MoveErrorKind::DestinationFull { .. },
                ..
            })
        ),
        "{error}"
    );
    let world = fixture.world.lock().unwrap();
    assert!(
        !world.drive_states[&BAY].initializing_command_required,
        "a full destination is refused before UNLOAD"
    );
    assert!(
        world
            .command_log
            .iter()
            .all(|command| command.opcode != 0x1b && command.opcode != 0xa5),
        "refusal sends neither UNLOAD nor MOVE"
    );
}

/// The child exits after the checkpoint response, without close or daemon shutdown.
#[tokio::test]
async fn acknowledged_object_survives_process_exit_without_close() {
    const NAME: &str = "acknowledged_object_survives_process_exit_without_close";
    const BYTES: &[u8] = b"acknowledged before process exit";
    if let Some(parent) = std::env::var_os("CHARACTERISATION_CRASH_PARENT") {
        let mut fixture = Harness::new(true);
        let client = fixture.start().await;
        let session = client.open().await;
        let object = client.append(&session, "crash", BYTES).await;
        let checkpoint = client.checkpoint(&session).await;
        assert_eq!(checkpoint.committed_objects[0].object_id, object.object_id);
        let world = fixture.world.lock().unwrap();
        let tape = &world.tapes[BARCODE];
        let records: Vec<(u8, Vec<u8>, u32)> = tape
            .records
            .iter()
            .map(|record| match record {
                Record::Block(bytes) => (0, bytes.clone(), 0),
                Record::ZeroBlock(size) => (1, vec![], *size),
                Record::Filemark => (2, vec![], 0),
            })
            .collect();
        let snapshot = serde_json::json!({
            "root": fixture.root, "config": fixture.config, "object_id": object.object_id,
            "records": records, "written_bytes": tape.written_bytes,
        });
        std::fs::write(
            std::path::Path::new(&parent).join("snapshot.json"),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();
        let _ = fixture._temp.take().unwrap().keep();
        // All tape bytes and state are durable; no actor gets a close request.
        std::process::exit(0);
    }
    let parent = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME, "--nocapture"])
        .env("CHARACTERISATION_CRASH_PARENT", parent.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshot: serde_json::Value =
        serde_json::from_slice(&std::fs::read(parent.path().join("snapshot.json")).unwrap())
            .unwrap();
    let mut fixture = Harness::new(true);
    fixture.root = serde_json::from_value(snapshot["root"].clone()).unwrap();
    fixture.config = serde_json::from_value(snapshot["config"].clone()).unwrap();
    let records: Vec<(u8, Vec<u8>, u32)> =
        serde_json::from_value(snapshot["records"].clone()).unwrap();
    {
        let mut world = fixture.world.lock().unwrap();
        let tape = world.tapes.get_mut(BARCODE).unwrap();
        tape.records = records
            .into_iter()
            .map(|(kind, bytes, size)| match kind {
                0 => Record::Block(bytes),
                1 => Record::ZeroBlock(size),
                2 => Record::Filemark,
                _ => panic!("invalid snapshot record"),
            })
            .collect();
        tape.written_bytes = snapshot["written_bytes"].as_u64().unwrap();
    }
    let object = pb::ObjectRecord {
        object_id: serde_json::from_value(snapshot["object_id"].clone()).unwrap(),
        ..Default::default()
    };
    let client = fixture.start().await;
    client.assert_object(&object, BYTES).await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn automatic_commits_remain_deliverable_at_checkpoint() {
    let mut fixture = Harness::new(false);
    fixture.config.daemon.checkpoint_max_objects = 1;
    let client = fixture.start().await;
    let session = client.open().await;
    let first = client
        .append(&session, "automatic-first", b"first automatic commit")
        .await;
    let second = client
        .append(&session, "automatic-second", b"second automatic commit")
        .await;
    let checkpoint = client.checkpoint(&session).await;
    assert_eq!(
        checkpoint
            .committed_objects
            .iter()
            .map(|object| &object.object_id)
            .collect::<Vec<_>>(),
        vec![&first.object_id, &second.object_id]
    );
    assert_eq!(checkpoint.committed_copies.len(), 2);
    assert!(client
        .checkpoint(&session)
        .await
        .committed_objects
        .is_empty());
    client.close(&session).await;
    client
        .assert_object(&first, b"first automatic commit")
        .await;
    client
        .assert_object(&second, b"second automatic commit")
        .await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn retrying_same_object_returns_same_identity_without_another_copy() {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    let first = client.append(&session, "retry", b"retry bytes").await;
    let repeated = client.append(&session, "retry", b"retry bytes").await;
    assert_eq!(first.object_id, repeated.object_id);
    assert_eq!(client.checkpoint(&session).await.committed_objects.len(), 1);
    client.close(&session).await;
    let before = fixture.world.lock().unwrap().tapes[BARCODE].records.clone();
    let session = client.open().await;
    let repeated = client.append(&session, "retry", b"retry bytes").await;
    assert_eq!(first.object_id, repeated.object_id);
    client.close(&session).await;
    assert_eq!(fixture.world.lock().unwrap().tapes[BARCODE].records, before);
    client.assert_object(&first, b"retry bytes").await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn mismatched_loaded_identity_refuses_writes_without_changing_media() {
    let fixture = Harness::new(false);
    let bootstrap = remanence_api::build_tape_bootstrap(
        [0x36; 16],
        BLOCK,
        ParityConfig::None,
        "2026-10-29T00:00:00Z",
        "characterisation",
    );
    let mut block = vec![0; BLOCK as usize];
    write_bootstrap_block(&bootstrap, &mut block).unwrap();
    fixture
        .world
        .lock()
        .unwrap()
        .tapes
        .get_mut(BARCODE)
        .unwrap()
        .records[0] = Record::Block(block);
    let before = fixture.world.lock().unwrap().tapes[BARCODE].records.clone();
    let client = fixture.start().await;
    let error = client
        .writer()
        .open_write_session(open_request("archive"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(fixture.world.lock().unwrap().tapes[BARCODE].records, before);
    assert!(fixture
        .world
        .lock()
        .unwrap()
        .command_log
        .iter()
        .all(|command| !matches!(command.opcode, 0x0a | 0x8a | 0x10 | 0x80)));
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn unexpected_complete_tail_refuses_append_without_overwriting_data() {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    let object = client
        .append(&session, "safe", b"committed before extra tail")
        .await;
    client.close(&session).await;
    {
        let mut world = fixture.world.lock().unwrap();
        let tape = world.tapes.get_mut(BARCODE).unwrap();
        let extra = tape.records[2..].to_vec();
        assert!(extra
            .iter()
            .any(|record| matches!(record, Record::Block(_))));
        tape.written_bytes += extra
            .iter()
            .map(|record| match record {
                Record::Block(bytes) => bytes.len() as u64,
                Record::ZeroBlock(size) => u64::from(*size),
                Record::Filemark => 0,
            })
            .sum::<u64>();
        tape.records.extend(extra);
    }
    let before = fixture.world.lock().unwrap().tapes[BARCODE].records.clone();
    let error = client
        .writer()
        .open_write_session(open_request("archive"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(fixture.world.lock().unwrap().tapes[BARCODE].records, before);
    // The catalog still names the earlier acknowledged object.
    let found = pb::catalog_client::CatalogClient::new(client.channel.clone())
        .get_object(pb::GetObjectRequest {
            pool_id: String::new(),
            key: Some(pb::get_object_request::Key::ObjectId(
                object.object_id.clone(),
            )),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(found.object_id, object.object_id);
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn finalized_tape_remains_readable_after_restart_and_refuses_more_writes() {
    check_finalized_access(true).await;
}

/// Keep a bounded repeat of the full finalization/read/write contract in CI.
#[tokio::test]
async fn finalized_tape_refuses_more_writes_stress_5() {
    for _ in 0..5 {
        check_finalized_access(true).await;
    }
}

/// Repeat the client-visible finalization/read/write contract across 50 fresh
/// daemon lifetimes. Run explicitly so the ordinary suite retains its duration.
#[tokio::test]
#[ignore = "50-iteration finalization stress; run explicitly with --ignored --nocapture"]
async fn finalized_tape_refuses_more_writes_stress_50() {
    for iteration in 1..=50 {
        check_finalized_access(true).await;
        eprintln!("finalized access iteration {iteration}/50 passed");
    }
}

#[tokio::test]
async fn completed_finalization_releases_tape_for_reading_without_restart() {
    check_finalized_access(false).await;
}

async fn check_finalized_access(restart: bool) {
    let fixture = Harness::new(true);
    let client = fixture.start().await;
    let session = client.open().await;
    let object = client.append(&session, "final", b"finalized bytes").await;
    client.close(&session).await;
    let mut catalog = pb::catalog_client::CatalogClient::new(client.channel.clone());
    let request = pb::FinalizeTapeRequest {
        tape_uuid: UUID.to_vec(),
        expected_pool_id: Some("archive".into()),
        reason: "archive complete".into(),
        idempotency_key: Some(pb::IdempotencyKey {
            value: vec![0x37; 16],
        }),
    };
    let accepted = catalog
        .finalize_tape(request.clone())
        .await
        .unwrap()
        .into_inner();
    let finalized = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let status = catalog
                .get_tape_finalization(pb::GetTapeFinalizationRequest {
                    tape_uuid: UUID.to_vec(),
                })
                .await
                .unwrap()
                .into_inner();
            if status.outcome != pb::TapeFinalizationOutcome::Finalizing as i32 {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("finalization completes");
    assert_eq!(finalized.operation_id, accepted.operation_id);
    let mut daemon = pb::daemon_client::DaemonClient::new(client.channel.clone());
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let operation = daemon
                .get_operation(pb::GetOperationRequest {
                    operation_id: finalized.operation_id.clone().unwrap(),
                })
                .await
                .unwrap()
                .into_inner();
            if operation.state != pb::OperationState::Queued as i32
                && operation.state != pb::OperationState::Running as i32
            {
                assert_eq!(
                    operation.state,
                    pb::OperationState::Succeeded as i32,
                    "{operation:?}"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("finalization operation completes");
    assert_eq!(
        finalized.outcome,
        pb::TapeFinalizationOutcome::Finalized as i32,
        "{finalized:?}"
    );

    if !restart {
        client.assert_object(&object, b"finalized bytes").await;
    }
    let repeated = catalog.finalize_tape(request).await.unwrap().into_inner();
    assert_eq!(repeated.operation_id, finalized.operation_id);
    assert_eq!(repeated.edition_digest, finalized.edition_digest);
    let error = client
        .writer()
        .open_write_session(open_request("archive"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    client.state.shutdown_drive_pool().await.unwrap();
    // Release every RPC channel so the server's connections can finish teardown.
    drop(catalog);
    drop(daemon);
    client.shutdown().await;
    fixture.wait_for_teardown().await;
    // Native inspection owns a lease only after the actor has released it.
    {
        use remanence_state::authority::TapeAuthorityView;
        let authority = remanence_state::TapeAuthority::open(
            fixture.config.journal.dir.join("tapes"),
            UUID,
            &fixture.config.index.sqlite_path,
        )
        .unwrap();
        let commit = authority.latest_commit().unwrap().unwrap();
        let plan = commit.finalization.unwrap();
        assert!(plan.manual.is_some());
        let entries = &plan.terminal_prefix.unwrap().sidecar_directory_entries;
        assert!(!entries.is_empty());
        assert!(
            entries.iter().all(|e| e.flags
                & remanence_parity::SIDECAR_DIRECTORY_FLAG_FINAL_PARTIAL_EPOCH
                == 0),
            "ordinary closeout preceded the manual decision"
        );
    }
    if restart {
        let client = fixture.start().await;
        client.assert_object(&object, b"finalized bytes").await;
        client.state.shutdown_drive_pool().await.unwrap();
    }
}

#[tokio::test]
async fn lost_write_reply_never_reports_an_uncommitted_object_as_successful() {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    let committed = client.append(&session, "before-error", b"safe bytes").await;
    client.checkpoint(&session).await;
    fixture.injection.lock().unwrap().lose_write_reply = true;
    let error = client
        .try_append(&session, "lost-reply", b"unknown write bytes")
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal, "{error}");
    assert_eq!(fixture.injection.lock().unwrap().lost_write_replies, 1);
    let mut catalog = pb::catalog_client::CatalogClient::new(client.channel.clone());
    let error = catalog
        .get_object(pb::GetObjectRequest {
            pool_id: String::new(),
            key: Some(pb::get_object_request::Key::CallerObjectId(
                "lost-reply".into(),
            )),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
    let found = catalog
        .get_object(pb::GetObjectRequest {
            pool_id: String::new(),
            key: Some(pb::get_object_request::Key::ObjectId(
                committed.object_id.clone(),
            )),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(found.object_id, committed.object_id);
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn oversized_append_is_refused_without_damaging_committed_data() {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    let object = client.append(&session, "safe-size", b"safe bytes").await;
    client.checkpoint(&session).await;
    let before = fixture.world.lock().unwrap().tapes[BARCODE].records.clone();
    let error = client
        .writer()
        .append_object(tokio_stream::iter([pb::AppendObjectMessage {
            payload: Some(pb::append_object_message::Payload::Start(
                pb::AppendObjectStart {
                    session_id: session.session_id.clone(),
                    caller_object_id: "too-large".into(),
                    declared_size_bytes: Some(65 * 1024 * 1024),
                    ..Default::default()
                },
            )),
        }]))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::ResourceExhausted, "{error}");
    assert_eq!(fixture.world.lock().unwrap().tapes[BARCODE].records, before);
    client.close(&session).await;
    client.assert_object(&object, b"safe bytes").await;
    client.state.shutdown_drive_pool().await.unwrap();
}

/// Reopen the recorded cursor under both host residual conventions.
#[tokio::test]
async fn committed_cursor_reopen_with_and_without_kernel_residual() {
    for omitted in [false, true] {
        let fixture = Harness::new(true);
        fixture.injection.lock().unwrap().kernel_omits_residual = omitted;
        let client = fixture.start().await;
        let session = client.open().await;
        let first = client
            .append(&session, "cursor-first", b"committed prefix")
            .await;
        client.close(&session).await;
        let session = client.open().await;
        let second = client
            .append(&session, "cursor-second", b"after cursor proof")
            .await;
        client.close(&session).await;
        if omitted {
            let injection = fixture.injection.lock().unwrap();
            assert!(injection.corrected_filemark > 0);
            assert!(injection.corrected_eod > 0);
        }
        client.assert_object(&first, b"committed prefix").await;
        client.assert_object(&second, b"after cursor proof").await;
        client.state.shutdown_drive_pool().await.unwrap();
    }
}

/// Explicit closeout joins a failed writer's ownership, repairs only committed
/// debt, and binds retries to the original operation without further media work.
#[tokio::test]
async fn closeout_due_noop_idempotency_and_wrong_pool() {
    let fixture = Harness::new(true);
    let client = fixture.start().await;
    let mut catalog = pb::catalog_client::CatalogClient::new(client.channel.clone());
    let mut daemon = pb::daemon_client::DaemonClient::new(client.channel.clone());
    let request = |key: uuid::Uuid, pool: &str| pb::CloseoutTapeRequest {
        tape_uuid: UUID.to_vec(),
        expected_pool_id: Some(pool.into()),
        idempotency_key: Some(pb::IdempotencyKey {
            value: key.as_bytes().to_vec(),
        }),
    };
    async fn completed(
        daemon: &mut pb::daemon_client::DaemonClient<Channel>,
        op: &pb::OperationRef,
    ) -> pb::OperationStatus {
        let mut watch = daemon
            .watch_operation(pb::GetOperationRequest {
                operation_id: op.operation_id.clone(),
            })
            .await
            .unwrap()
            .into_inner();
        let last = tokio::time::timeout(Duration::from_secs(30), async {
            let mut last = None;
            while let Some(status) = watch.message().await.unwrap() {
                last = Some(status);
            }
            last.unwrap()
        })
        .await
        .unwrap();
        assert_eq!(last.state, pb::OperationState::Succeeded as i32, "{last:?}");
        last
    }
    let before = fixture.world.lock().unwrap().command_log.len();
    let noop = catalog
        .closeout_tape(request(uuid::Uuid::new_v4(), "archive"))
        .await
        .unwrap()
        .into_inner();
    completed(&mut daemon, &noop).await;
    assert_eq!(
        fixture.world.lock().unwrap().command_log.len(),
        before,
        "nothing due means no media commands"
    );
    assert_eq!(
        catalog
            .closeout_tape(request(uuid::Uuid::new_v4(), "other"))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    let session = client.open().await;
    let committed = client
        .append(&session, "protected-by-closeout", b"committed bytes")
        .await;
    client.checkpoint(&session).await;
    fixture.injection.lock().unwrap().lose_write_reply = true;
    client
        .try_append(&session, "abandoned-by-drive", b"unknown completion")
        .await
        .unwrap_err();
    let key = uuid::Uuid::new_v4();
    let op = catalog
        .closeout_tape(request(key, "archive"))
        .await
        .unwrap()
        .into_inner();
    let status = completed(&mut daemon, &op).await;
    for field in [
        "tape_uuid",
        "tape_incarnation",
        "tape_log_sequence",
        "w",
        "t",
        "attempt",
        "unprotected_bytes",
        "started_at_utc",
        "elapsed_ms",
        "reserved_bytes",
        "peak_reserved_bytes",
        "source",
        "already_protected",
    ] {
        assert!(
            status.progress.contains_key(field),
            "missing {field}: {status:?}"
        );
    }
    assert_eq!(status.progress["source"], "rebuilt");
    assert_eq!(status.progress["phase"], "complete");
    let authority = remanence_state::TapeAuthority::open(
        fixture.config.journal.dir.join("tapes"),
        UUID,
        &fixture.config.index.sqlite_path,
    )
    .unwrap();
    use remanence_state::authority::TapeAuthorityView;
    let snapshot = authority.freeze().unwrap();
    assert!(!snapshot.tape_summary().closeout_due());
    assert!(snapshot.tape_summary().open_session.is_none());
    let session_id = *uuid::Uuid::from_slice(&session.session_id)
        .unwrap()
        .as_bytes();
    assert!(
        ruling24_native_records(&fixture.config)
            .iter()
            .any(|record| matches!(record,
            remanence_state::tape_log::Record::SessionEnded(end)
                if end.session_id == session_id
                    && end.reason == remanence_state::tape_log::SessionEndReason::DriveError)),
        "failed write session has a native DriveError ending"
    );
    // A worker may win the closeout hold after the failed write. The operator
    // then waits and succeeds as already protected, without publishing a second
    // media proof under its own operation ID. Require the actual native proof
    // and its terminal worker library record in that case, not merely a zero-debt view.
    let proof = snapshot
        .tape_summary()
        .last_closeout_record
        .as_ref()
        .expect("committed debt has a native closeout proof");
    assert!(snapshot.has_closeout_operation(proof.operation_id).unwrap());
    let operator_id = *uuid::Uuid::from_slice(&op.operation_id).unwrap().as_bytes();
    if proof.operation_id != operator_id {
        assert_eq!(status.progress["already_protected"], "true");
        assert_eq!(status.progress["reserved_bytes"], "0");
    }
    assert!(
        remanence_state::projector::open(&fixture.config.index.sqlite_path)
            .map(|catalog| catalog.write_handle())
            .unwrap()
            .list_active_tape_io_fences()
            .unwrap()
            .is_empty()
    );
    let before = fixture.world.lock().unwrap().command_log.len();
    let retry = catalog
        .closeout_tape(request(key, "archive"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(retry.operation_id, op.operation_id);
    completed(&mut daemon, &retry).await;
    assert_eq!(fixture.world.lock().unwrap().command_log.len(), before);
    client.assert_object(&committed, b"committed bytes").await;
    client.state.shutdown_drive_pool().await.unwrap();
    drop(catalog);
    drop(daemon);
    client.shutdown().await;
    fixture.wait_for_teardown().await;
    if proof.operation_id != operator_id {
        assert!(
            recorded_closeouts(&fixture).iter().any(|record| {
                record.operation == proof.operation_id
                    && record.kind == remanence_state::library_log::OperationKind::TapeCloseout
                    && matches!(
                        record.event,
                        remanence_state::library_log::OperationEvent::Finished(_)
                    )
            }),
            "worker's native closeout proof must have a Finished library operation"
        );
    }
}

/// The close receipt is early, but ownership remains exclusive until native
/// closeout and the end record settle. Following access waits without retrying.
#[tokio::test]
async fn post_reply_closeout_holds_drive_and_log_until_end() {
    for access in ["write", "read", "shutdown", "idle", "eviction"] {
        let mut fixture = Harness::new(true);
        if access == "idle" {
            fixture.config.daemon.drive_idle_unload_seconds = 1;
        }
        if access == "eviction" {
            let other = [0x36; 16];
            let parity = ParityConfig::None;
            provision_in_pool(&fixture.config, other, "CHAR02L9", parity.clone(), "other");
            let payload = remanence_api::build_tape_bootstrap(
                other,
                BLOCK,
                parity,
                "2026-11-02T00:00:00Z",
                "characterisation",
            );
            let mut block = vec![0; BLOCK as usize];
            write_bootstrap_block(&payload, &mut block).unwrap();
            let mut tape = VirtualTape::empty(18_000_000_000_000, BLOCK);
            tape.records = vec![Record::Block(block), Record::Filemark];
            tape.written_bytes = u64::from(BLOCK);
            fixture
                .world
                .lock()
                .unwrap()
                .put_tape_in_slot(0x401, "CHAR02L9", tape);
        }
        let client = fixture.start().await;
        let session = client.open().await;
        client.append(&session, "held", b"a short epoch").await;
        client.checkpoint(&session).await;
        let (entered, at_barrier) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        fixture.injection.lock().unwrap().held_barrier = Some((entered, gate));
        tokio::time::timeout(Duration::from_secs(5), client.close(&session))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), at_barrier)
            .await
            .unwrap()
            .unwrap();
        let authority = remanence_state::TapeAuthority::open(
            fixture.config.journal.dir.join("tapes"),
            UUID,
            &fixture.config.index.sqlite_path,
        )
        .unwrap();
        assert!(
            authority.acquire_exclusive().is_err(),
            "post-reply actor still owns tape log"
        );
        let channel = client.channel.clone();
        let state = client.state.clone();
        let model = fixture.world.clone();
        let commands_before_release = model.lock().unwrap().command_log.len();
        let mut following = tokio::spawn(async move {
            match access {
                "write" | "eviction" => {
                    let mut writer =
                        pb::write_session_service_client::WriteSessionServiceClient::new(channel);
                    let mut request = open_request(if access == "eviction" {
                        "other"
                    } else {
                        "archive"
                    });
                    if access == "eviction" {
                        let Some(pb::open_write_session_request::Target::TapeTarget(target)) =
                            request.target.as_mut()
                        else {
                            unreachable!()
                        };
                        target.tape_uuid = vec![0x36; 16];
                    }
                    let next = writer
                        .open_write_session(request)
                        .await
                        .unwrap()
                        .into_inner();
                    writer
                        .close_write_session(pb::CloseWriteSessionRequest {
                            session_id: next.session_id,
                            ..Default::default()
                        })
                        .await
                        .unwrap();
                }
                "read" => {
                    let mut reader =
                        pb::read_session_service_client::ReadSessionServiceClient::new(channel);
                    let next = reader
                        .open_read_session(pb::OpenReadSessionRequest {
                            target: Some(pb::open_read_session_request::Target::TapeTarget(
                                tape_target("archive"),
                            )),
                            ..Default::default()
                        })
                        .await
                        .unwrap()
                        .into_inner();
                    reader
                        .close_read_session(pb::CloseReadSessionRequest {
                            session_id: next.session_id,
                            ..Default::default()
                        })
                        .await
                        .unwrap();
                }
                "idle" => {
                    while model.lock().unwrap().drive_bays[&BAY].is_some() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
                _ => state.shutdown_drive_pool().await.unwrap(),
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut following)
                .await
                .is_err(),
            "{access} waits for closeout"
        );
        if access == "idle" {
            tokio::time::sleep(Duration::from_millis(1100)).await;
            assert!(fixture.world.lock().unwrap().drive_bays[&BAY].is_some());
            assert!(!following.is_finished());
        }
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), following)
            .await
            .unwrap_or_else(|_| panic!("{access} finishes after closeout"))
            .unwrap();
        client.state.shutdown_drive_pool().await.unwrap();
        if access == "idle" {
            assert!(
                fixture.world.lock().unwrap().command_log[commands_before_release..]
                    .iter()
                    .all(|c| c.opcode != 0x0a),
                "removal never writes parity"
            );
        }
        use remanence_state::authority::TapeAuthorityView;
        let snapshot = authority.freeze().unwrap();
        assert!(!snapshot.tape_summary().closeout_due());
        assert!(snapshot.tape_summary().open_session.is_none());
    }
}

/// A lost full-epoch sidecar reply cannot commit its preceding Object; a lost
/// post-reply short-sidecar reply cannot retract already delivered receipts.
#[tokio::test]
async fn failed_sidecar_names_both_full_epoch_and_post_reply_tails() {
    use remanence_state::authority::TapeAuthorityView;
    use remanence_state::tape_log::{SessionEndReason, TailFilemark, TailIdentity};
    for full_epoch in [false, true] {
        let fixture = Harness::new(true);
        let client = fixture.start().await;
        let session = client.open().await;
        fixture.injection.lock().unwrap().lose_sidecar_reply = true;
        if full_epoch {
            client
                .try_append(&session, "failed-full", &vec![0x5a; 7 * BLOCK as usize])
                .await
                .unwrap_err();
        } else {
            client
                .append(&session, "short-closeout", b"durable receipt")
                .await;
            let close = client.close(&session).await;
            assert_eq!(close.checkpointed_objects.len(), 1);
        }
        // The ordered Get reply follows the actor's end and ownership cleanup.
        client
            .writer()
            .get_write_session(pb::GetWriteSessionRequest {
                session_id: session.session_id.clone(),
            })
            .await
            .unwrap();
        client.state.shutdown_drive_pool().await.unwrap();
        let authority = remanence_state::TapeAuthority::open(
            fixture.config.journal.dir.join("tapes"),
            UUID,
            &fixture.config.index.sqlite_path,
        )
        .unwrap();
        let snapshot = authority.freeze().unwrap();
        let summary = snapshot.tape_summary();
        assert!(summary.open_session.is_none());
        assert_eq!(summary.object_count, u64::from(!full_epoch));
        assert_eq!(summary.closeout_due(), !full_epoch);
        assert_eq!(
            summary.last_session_end.as_ref().unwrap().reason,
            if full_epoch {
                SessionEndReason::DriveError
            } else {
                SessionEndReason::CloseoutFailed
            }
        );
        let mut files = Vec::new();
        snapshot
            .visit_session_tail(&mut |file| {
                files.push(file.clone());
                Ok(())
            })
            .unwrap();
        assert_eq!(files.len(), if full_epoch { 2 } else { 1 });
        if full_epoch {
            assert!(matches!(files[0].identity, TailIdentity::Object(_)));
            assert_eq!(files[0].filemark, TailFilemark::Present);
        }
        let sidecar = files.last().unwrap();
        assert!(matches!(sidecar.identity, TailIdentity::Sidecar(_)));
        assert!(sidecar.unknown_blocks > 0);
        assert_eq!(sidecar.filemark, TailFilemark::Absent);
        assert!(
            remanence_state::projector::open(&fixture.config.index.sqlite_path)
                .map(|catalog| catalog.write_handle())
                .unwrap()
                .list_active_tape_io_fences()
                .unwrap()
                .is_empty()
        );
        assert_eq!(fixture.injection.lock().unwrap().lost_write_replies, 1);
    }
}

/// Explicit maintenance reserves its complete rebuild workspace before LOAD,
/// readiness, identity reads, or any other drive command.
#[tokio::test]
async fn closeout_memory_refuses_before_any_drive_command_and_retry_survives_restart() {
    let mut fixture = Harness::new(true);
    let client = fixture.start().await;
    let session = client.open().await;
    client.append(&session, "memory-prefix", b"committed").await;
    client.checkpoint(&session).await;
    fixture.injection.lock().unwrap().lose_write_reply = true;
    client
        .try_append(&session, "memory-failure", b"unknown")
        .await
        .unwrap_err();
    client.state.shutdown_drive_pool().await.unwrap();
    client.shutdown().await;
    fixture.wait_for_teardown().await;
    {
        let paths = remanence_state::StatePaths::from_config(
            fixture.root.join("config.toml"),
            &fixture.config,
        );
        let mut state =
            remanence_state::StateHandle::open_with_config(paths, fixture.config.clone()).unwrap();
        let error = state
            .retire_tape(remanence_state::RetireTapeInput {
                tape_uuid: UUID,
                reason: "must close out first".into(),
            })
            .unwrap_err();
        let text = error.to_string();
        assert!(text.contains("CloseoutRequired:"), "{text}");
        assert!(text.contains("run rem tape closeout"), "{text}");
        assert!(text.contains("before retirement"), "{text}");
    }
    // Ruling 25 and DEC-4: a close-out ended by failure or restart loss is
    // final under its key. Further physical work requires a new key.
    let keys = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()];
    let mut operation = None;
    let mut failed_chain = Vec::new();
    for (attempt, limited) in [true, true, false, false].into_iter().enumerate() {
        fixture.config.daemon.io_memory_ceiling = if limited {
            1024 * 1024
        } else {
            64 * 1024 * 1024
        };
        fixture.config.daemon.append_ring_bytes = 1024 * 1024;
        fixture.config.tape_io.read_reservoir_bytes = 1024 * 1024;
        let client = fixture.start().await;
        let before = fixture.world.lock().unwrap().command_log.len();
        let answer = pb::catalog_client::CatalogClient::new(client.channel.clone())
            .closeout_tape(pb::CloseoutTapeRequest {
                tape_uuid: UUID.to_vec(),
                expected_pool_id: Some("archive".into()),
                idempotency_key: Some(pb::IdempotencyKey {
                    value: keys[attempt / 2].as_bytes().to_vec(),
                }),
            })
            .await;

        if attempt == 1 {
            let error = answer.expect_err("an ended close-out refuses the same key");
            assert_eq!(error.code(), tonic::Code::FailedPrecondition, "{error}");
            assert_eq!(error.message(), "ClosedOperationRetry: this closeout operation has ended; a new operation is required for further physical work");
            assert_eq!(
                fixture.world.lock().unwrap().command_log.len(),
                before,
                "refused retry does no drive work"
            );
        } else {
            let op = answer.unwrap().into_inner();
            let mut watch = pb::daemon_client::DaemonClient::new(client.channel.clone())
                .watch_operation(pb::GetOperationRequest {
                    operation_id: op.operation_id.clone(),
                })
                .await
                .unwrap()
                .into_inner();
            let mut last = None;
            while let Some(status) = watch.message().await.unwrap() {
                last = Some(status);
            }
            let last = last.unwrap();

            if attempt == 0 {
                assert_eq!(last.state, pb::OperationState::Failed as i32);
                assert!(last.error_summary.contains("CloseoutMemory:"), "{last:?}");
                assert_eq!(fixture.world.lock().unwrap().command_log.len(), before);
            } else if attempt >= 2 {
                assert_eq!(last.state, pb::OperationState::Succeeded as i32, "{last:?}");
            }
            if attempt == 3 {
                assert_eq!(
                    fixture.world.lock().unwrap().command_log.len(),
                    before,
                    "durable retry does no media work after restart"
                );
                assert_eq!(Some(&op.operation_id), operation.as_ref());
            }
            operation = Some(op.operation_id);
            drop(watch);
        }
        client.state.shutdown_drive_pool().await.unwrap();
        client.shutdown().await;
        fixture.wait_for_teardown().await;
        if attempt == 0 {
            failed_chain = recorded_closeouts(&fixture);
        } else if attempt == 1 {
            let closeouts = recorded_closeouts(&fixture);
            let failed_id = *uuid::Uuid::from_slice(operation.as_ref().unwrap())
                .unwrap()
                .as_bytes();
            assert!(
                closeouts.iter().all(|record| record.operation == failed_id),
                "refused retry creates no other TapeCloseout operation: {closeouts:?}"
            );
            assert_eq!(
                closeouts, failed_chain,
                "refused retry leaves the failed operation's chain unchanged"
            );
        }
    }
}

/// Each ended session protects its own short range; a checkpoint within one
/// session does not split the full-epoch bytes or reset its accumulator.
#[tokio::test]
async fn session_epochs_end_at_close_and_full_epoch_ignores_checkpoint_boundaries() {
    use remanence_state::authority::TapeAuthorityView;
    fn sidecars(fixture: &Harness) -> Vec<(u64, u64, u64, Vec<Vec<u8>>)> {
        let world = fixture.world.lock().unwrap();
        world.tapes[BARCODE]
            .records
            .split(|r| matches!(r, Record::Filemark))
            .filter_map(|file| {
                let blocks: Vec<_> = file
                    .iter()
                    .filter_map(|r| match r {
                        Record::Block(b) => Some(b.clone()),
                        _ => None,
                    })
                    .collect();
                let header =
                    remanence_parity::sidecar::parse_sidecar_header_block(blocks.first()?, &UUID)
                        .ok()?;
                Some((
                    header.epoch_id,
                    header.protected_ordinal_start,
                    header.protected_ordinal_end_exclusive,
                    blocks,
                ))
            })
            .collect()
    }
    let fixture = Harness::new(true);
    let client = fixture.start().await;
    for n in 0..2 {
        let session = client.open().await;
        client
            .append(&session, &format!("short-{n}"), b"one block")
            .await;
        client.close(&session).await;
        // Following access serializes with the post-reply owner.
        let reader = client
            .reader()
            .open_read_session(pb::OpenReadSessionRequest {
                target: Some(pb::open_read_session_request::Target::TapeTarget(
                    tape_target("archive"),
                )),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner();
        client
            .reader()
            .close_read_session(pb::CloseReadSessionRequest {
                session_id: reader.session_id,
                ..Default::default()
            })
            .await
            .unwrap();
        let authority = remanence_state::TapeAuthority::open(
            fixture.config.journal.dir.join("tapes"),
            UUID,
            &fixture.config.index.sqlite_path,
        )
        .unwrap();
        let summary = authority.freeze().unwrap();
        assert_eq!(
            summary.tape_summary().protected,
            summary.tape_summary().total
        );
        assert!(summary.tape_summary().open_session.is_none());
        assert_eq!(sidecars(&fixture).len(), n + 1);
    }
    let shorts = sidecars(&fixture);
    assert_eq!((shorts[0].0, shorts[0].1, shorts[0].2), (0, 0, 3));
    assert_eq!((shorts[1].0, shorts[1].1, shorts[1].2), (1, 3, 6));
    client.state.shutdown_drive_pool().await.unwrap();

    let seed = Harness::new(true);
    let client = seed.start().await;
    let session = client.open().await;
    for n in 0..2 {
        client
            .append(&session, &format!("full-{n}"), b"one block")
            .await;
        client.checkpoint(&session).await;
        assert_eq!(sidecars(&seed).len(), usize::from(n == 1));
    }
    client.close(&session).await;
    client.state.shutdown_drive_pool().await.unwrap();
    let full = sidecars(&seed);
    assert_eq!(full.len(), 1);
    assert_eq!((full[0].1, full[0].2), (0, 6));
}

#[path = "characterisation/b10_pool.rs"]
mod b10_pool;

#[path = "characterisation/cu1a_history.rs"]
mod cu1a_history;

#[path = "characterisation/full_pass.rs"]
mod full_pass;

#[path = "characterisation/sw_local_start.rs"]
mod sw_local_start;
#[path = "characterisation/sw_read_rule.rs"]
mod sw_read_rule;

#[path = "characterisation/x22_restore.rs"]
mod x22_restore;

/// Shutting down the real actor pool releases its runtime and permits a second start.
#[tokio::test]
async fn shutdown_releases_actor_state_lock_and_allows_restart() {
    let harness = Harness::new(false);
    let client = harness.start().await;
    client.state.shutdown_drive_pool().await.unwrap();
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(2);
    let lock = loop {
        match StateLockGuard::acquire(&harness.config.daemon.state_dir) {
            Ok(lock) => break lock,
            Err(error) if error.is_state_lock_held() && Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => panic!("state root still locked after actor shutdown: {error}"),
        }
    };
    drop(lock);
    let restarted = harness.start().await;
    restarted.state.shutdown_drive_pool().await.unwrap();
    drop(restarted);
}

/// Read native source records without acquiring a second tape owner.
fn ruling24_native_records(config: &RemConfig) -> Vec<remanence_state::tape_log::Record> {
    let path = config
        .journal
        .dir
        .join("tapes")
        .join(format!("{}.remtape", uuid::Uuid::from_bytes(UUID).simple()));
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("read tape source: {error}"),
    };
    remanence_state::tape_log::store::Header::decode(&mut file, UUID).unwrap();
    let offset = std::io::Seek::stream_position(&mut file).unwrap();
    let mut decoder = remanence_state::tape_log::codec::Decoder::at(file, 1, offset);
    let mut records = Vec::new();
    while let Some(frame) = decoder.next_frame().unwrap() {
        records.push(frame.record.clone());
    }
    records
}

/// Require the same Initialized/SessionOpened prefix as every golden tape log.
fn ruling24_assert_prefix(config: &RemConfig) {
    use remanence_state::tape_log::Tag;
    let records = ruling24_native_records(config);
    assert_eq!(records[0].tag(), Tag::Initialized);
    assert_eq!(records[1].tag(), Tag::SessionOpened);
    let golden = include_str!("../../../fixtures/tape-log/FRAMES.tsv");
    let mut pairs = [0, 0];
    for line in golden.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        match fields.get(1).copied() {
            Some("1") => {
                assert_eq!(fields[2], "Initialized");
                pairs[0] += 1;
            }
            Some("2") => {
                assert_eq!(fields[2], "SessionOpened");
                pairs[1] += 1;
            }
            _ => {}
        }
    }
    assert!(pairs[0] > 0);
    assert_eq!(pairs[0], pairs[1]);
}

/// A fresh library tape writes and reads in both modes, with native publication after Bootstrap.
#[tokio::test]
async fn ruling24_fresh_first_write_matches_native_golden() {
    for parity in [false, true] {
        let fixture = Harness::new(parity);
        let client = fixture.start().await;
        fixture.injection.lock().unwrap().commands.clear();
        let session = client.open().await;
        let object = client
            .append(&session, "first-native", b"first native write")
            .await;
        client.close(&session).await;
        client.assert_object(&object, b"first native write").await;
        ruling24_assert_prefix(&fixture.config);
        {
            let injection = fixture.injection.lock().unwrap();
            let modifying: Vec<_> = injection
                .commands
                .iter()
                .filter(|c| matches!(c[0], 0x0a | 0x10 | 0x19))
                .collect();
            assert_eq!(modifying[0][0], 0x0a);
            assert_eq!(modifying[1][0], 0x10);
            assert_eq!(&modifying[1][2..5], &[0, 0, 1]);
            assert_eq!(modifying[2][0], 0x10);
            assert_eq!(&modifying[2][1..5], &[0, 0, 0, 0]);
            assert_eq!(modifying[3][0], 0x0a);
        }
        client.state.shutdown_drive_pool().await.unwrap();
        client.shutdown().await;
        fixture.wait_for_teardown().await;
    }
}

/// Capture every library segment byte to prove a precommit crash adds no library authority.
fn ruling24_library_bytes(config: &RemConfig) -> std::collections::BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(&config.audit.dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "remlib"))
        .map(|path| {
            (
                path.file_name().unwrap().to_str().unwrap().to_string(),
                std::fs::read(path).unwrap(),
            )
        })
        .collect()
}

/// Wait for the start's one code-9 record from its own thread before taking the crash snapshot.
/// Requiring stable bytes preserves the parent's whole-file check for new library authority.
fn ruling24_settled_library_bytes(
    config: &RemConfig,
) -> std::collections::BTreeMap<String, Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let name = b"ForeignDrivePollDisabled";
    let mut previous = None;
    loop {
        let library = ruling24_library_bytes(config);
        let count: usize = library
            .values()
            .map(|bytes| {
                bytes
                    .windows(name.len())
                    .filter(|window| *window == name)
                    .count()
            })
            .sum();
        assert!(
            count <= 1,
            "expected one record from src/drive_collection.rs::foreign_drive_poll_loop; found {count} ForeignDrivePollDisabled names"
        );
        assert!(
            Instant::now() < deadline,
            "no stable library snapshot within 30 seconds: last read contained {count} ForeignDrivePollDisabled names from src/drive_collection.rs::foreign_drive_poll_loop"
        );
        if count == 1 && previous.as_ref() == Some(&library) {
            return library;
        }
        let delay = if count == 1 {
            previous = Some(library);
            Duration::from_millis(100)
        } else {
            previous = None;
            Duration::from_millis(20)
        };
        std::thread::sleep(delay.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Run the real gRPC writer in a child that exits at the media/native publication boundary.
async fn ruling24_crash_test(name: &str, after_commit: bool) {
    if let Some(parent) = std::env::var_os("R2A_CRASH_PARENT") {
        let parent = std::path::PathBuf::from(parent);
        let fixture = Harness::new(std::env::var("R2A_PARITY").unwrap() == "true");
        let client = fixture.start().await;
        std::fs::write(
            parent.join("state.json"),
            serde_json::to_vec(&serde_json::json!({
                "root": fixture.root, "config": fixture.config,
                "library": ruling24_settled_library_bytes(&fixture.config),
            }))
            .unwrap(),
        )
        .unwrap();
        fixture.injection.lock().unwrap().crash_cut = Some((
            after_commit,
            parent.join("media.json"),
            fixture.world.clone(),
        ));
        let session = client.open().await;
        client
            .append(&session, "cut", b"cut before first data write")
            .await;
        panic!("native publication crash cut was not reached");
    }
    for parity in [false, true] {
        let parent = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("R2A_CRASH_PARENT", parent.path())
            .env("CHARACTERISATION_CRASH_PARENT", parent.path())
            .env("R2A_PARITY", parity.to_string())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(86),
            "child: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(parent.path().join("state.json")).unwrap())
                .unwrap();
        let media: serde_json::Value =
            serde_json::from_slice(&std::fs::read(parent.path().join("media.json")).unwrap())
                .unwrap();
        let mut fixture = Harness::new(parity);
        fixture.root = serde_json::from_value(saved["root"].clone()).unwrap();
        fixture.config = serde_json::from_value(saved["config"].clone()).unwrap();
        let records: Vec<(u8, Vec<u8>, u32)> =
            serde_json::from_value(media["records"].clone()).unwrap();
        {
            let mut world = fixture.world.lock().unwrap();
            let tape = world.tapes.get_mut(BARCODE).unwrap();
            tape.records = records
                .into_iter()
                .map(|(kind, bytes, size)| match kind {
                    0 => Record::Block(bytes),
                    1 => Record::ZeroBlock(size),
                    2 => Record::Filemark,
                    _ => panic!("invalid saved media"),
                })
                .collect();
            tape.written_bytes = media["written_bytes"].as_u64().unwrap();
        }
        let before = ruling24_native_records(&fixture.config);
        if after_commit {
            ruling24_assert_prefix(&fixture.config);
        } else {
            assert!(before.is_empty());
            let projection =
                remanence_state::projector::open(&fixture.config.index.sqlite_path).unwrap();
            assert!(
                projection
                    .write_handle()
                    .non_terminal_sessions()
                    .unwrap()
                    .is_empty(),
                "the child left no precommit session row before restart"
            );
            drop(projection);
            assert!(!remanence_state::TapeAuthority::exists(
                fixture.config.journal.dir.join("tapes"),
                UUID
            )
            .unwrap());
            let library: std::collections::BTreeMap<String, Vec<u8>> =
                serde_json::from_value(saved["library"].clone()).unwrap();
            assert!(
                !library.is_empty(),
                "fixture has provisioned library authority"
            );
            assert_eq!(
                ruling24_library_bytes(&fixture.config),
                library,
                "no library record can name the process-local session"
            );
        }
        let client = fixture.start().await;
        let index = remanence_state::projector::open(&fixture.config.index.sqlite_path)
            .unwrap()
            .write_handle();
        if after_commit {
            let session = before
                .iter()
                .find_map(|r| match r {
                    remanence_state::tape_log::Record::SessionOpened(open) => Some(open.session_id),
                    _ => None,
                })
                .unwrap();
            let projected = index
                .session_state(uuid::Uuid::from_bytes(session))
                .unwrap()
                .unwrap();
            assert!(
                matches!(projected.as_str(), "open" | "closed"),
                "{projected}"
            );
            if projected == "closed" {
                assert!(ruling24_native_records(&fixture.config).iter().any(|record| matches!(record,
                    remanence_state::tape_log::Record::SessionEnded(end)
                        if end.session_id == session
                            && end.reason == remanence_state::tape_log::SessionEndReason::CrashRecovered)));
            }
        } else {
            assert!(index.non_terminal_sessions().unwrap().is_empty());
        }
        drop(index);
        let session = client.open().await;
        let object = client
            .append(&session, "after-cut", b"readable after cut")
            .await;
        client.close(&session).await;
        client.assert_object(&object, b"readable after cut").await;
        ruling24_assert_prefix(&fixture.config);
        client.state.shutdown_drive_pool().await.unwrap();
        client.shutdown().await;
        fixture.wait_for_teardown().await;
    }
}

/// A process exit at the Bootstrap barrier leaves no durable session or library record.
#[tokio::test]
async fn ruling24_crash_before_bootstrap_commit() {
    ruling24_crash_test("ruling24_crash_before_bootstrap_commit", false).await;
}

/// A process exit before the first data WRITE preserves the committed native session on restart.
#[tokio::test]
async fn ruling24_crash_after_bootstrap_commit() {
    ruling24_crash_test("ruling24_crash_after_bootstrap_commit", true).await;
}

/// A4: an admissible seated tape is excluded by a durable endpoint fence across restart.
#[tokio::test]
async fn l1r3e_drive_fence_excludes_seated_ready_session_across_restart() {
    use remanence_state::library_log as lib;
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let session = client.open().await;
    client
        .append(&session, "drive-fence-control", b"control bytes")
        .await;
    client.close(&session).await;
    client.state.shutdown_drive_pool().await.unwrap();
    client.shutdown().await;
    fixture.wait_for_teardown().await;
    let fence = {
        let state =
            StateHandle::open_with_config(state_paths(&fixture.config), fixture.config.clone())
                .unwrap();
        state
            .library_runtime()
            .append(|a, v| {
                a.fence_raised(
                    lib::FenceRaised {
                        kind: lib::FenceKind::DriveFault,
                        scope: lib::FenceScope::Drive(lib::DriveKey::Bay(lib::Bay {
                            library_serial: LIBRARY.into(),
                            bay: BAY,
                        })),
                        cause: lib::FenceCause::Cleaning,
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
            .sequence
    };
    let before_native = ruling24_native_records(&fixture.config)
        .iter()
        .filter(|r| matches!(r, remanence_state::tape_log::Record::SessionOpened(_)))
        .count();
    let client = fixture.start().await;
    fixture.injection.lock().unwrap().commands.clear();
    let error = client
        .writer()
        .open_write_session(open_request("archive"))
        .await
        .unwrap_err();
    assert!(error.message().starts_with("DriveFenced: "), "{error}");
    assert!(fixture
        .injection
        .lock()
        .unwrap()
        .commands
        .iter()
        .all(|c| !matches!(
            c[0],
            0x00 | 0x01 | 0x08 | 0x0a | 0x10 | 0x1b | 0x2b | 0x34 | 0x92 | 0xa5
        )));
    client.state.shutdown_drive_pool().await.unwrap();
    client.shutdown().await;
    fixture.wait_for_teardown().await;
    assert_eq!(
        ruling24_native_records(&fixture.config)
            .iter()
            .filter(|r| matches!(r, remanence_state::tape_log::Record::SessionOpened(_)))
            .count(),
        before_native
    );
    assert_eq!(
        recorded_refusals(&fixture)
            .iter()
            .filter(|r| r.0 == 12)
            .count(),
        1
    );
    let paths = state_paths(&fixture.config);
    let uuid = StateHandle::open_with_config(paths.clone(), fixture.config.clone())
        .unwrap()
        .library_runtime()
        .manifest()
        .library_uuid();
    let view = lib::native_view::NativeTapeView::probe(
        &paths.journal_dir.join("tapes"),
        &paths.sqlite_path,
    )
    .unwrap();
    lib::store::replay_observed(&paths.audit_dir, uuid, &view, &mut |applied| {
        if applied.sequence() > fence {
            assert!(!matches!(
                applied.record().tag(),
                lib::Tag::MotionIntent | lib::Tag::SessionObserved
            ));
        }
        Ok(())
    })
    .unwrap();
    {
        let state = StateHandle::open_with_config(paths, fixture.config.clone()).unwrap();
        state
            .library_runtime()
            .append(|a, v| {
                a.fence_released(
                    lib::FenceReleased {
                        fence,
                        evidence: "drive fence test release".into(),
                        forced: false,
                        detail: lib::Bounded(vec![]),
                    },
                    lib::AuditActor::System,
                    lib::SourceLayer::Layer4,
                    v,
                )
            })
            .unwrap();
    }
    let client = fixture.start().await;
    let session = client.open().await;
    client.close(&session).await;
    client.state.shutdown_drive_pool().await.unwrap();
}

/// Both production read scopes must report damage without fencing later reads.
#[tokio::test]
async fn read_finding_medium_error_on_object_and_member() {
    check_read_finding_wire(3, 0x11, true, &[false, true]).await;
}

/// A hardware fault shares the media retry axis but is not a read finding.
#[tokio::test]
async fn read_finding_hardware_fault_has_retry_only() {
    check_read_finding_wire(4, 0x44, false, &[false]).await;
}

/// Fail the measured first object READ, observe wire metadata and both fence surfaces,
/// then prove a fresh session can still read the committed object.
async fn check_read_finding_wire(key: u8, asc: u8, finding: bool, members: &[bool]) {
    let fixture = Harness::new(false);
    let client = fixture.start().await;
    let write = client.open().await;
    let bytes = b"read finding fixture";
    let object = client.append(&write, "read-finding", bytes).await;
    client.close(&write).await;
    let files = pb::catalog_client::CatalogClient::new(client.channel.clone())
        .list_files_in_object(pb::ListFilesInObjectRequest {
            object_id: object.object_id.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner()
        .files;
    assert_eq!(files.len(), 1);
    assert!(!files[0].file_id.is_empty());
    let catalog = remanence_state::projector::open(&fixture.config.index.sqlite_path)
        .unwrap()
        .write_handle();
    let fences_before = catalog.list_active_tape_io_fences().unwrap().len();
    let serial = fixture.world.lock().unwrap().drive_serials[&BAY].clone();
    let mut library = pb::library_service_client::LibraryServiceClient::new(client.channel.clone());
    let drive_before = library
        .get_drive(pb::GetDriveRequest {
            drive: serial.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!drive_before.fenced);
    for &member in members {
        let mut reader = client.reader();
        let before_open = fixture.injection.lock().unwrap().commands.len();
        let session = reader
            .open_read_session(pb::OpenReadSessionRequest {
                target: Some(pb::open_read_session_request::Target::TapeTarget(
                    tape_target("archive"),
                )),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner();
        {
            let mut injection = fixture.injection.lock().unwrap();
            // S0: READ #1 since open is the bootstrap; READ #2 is object data.
            // Both routes position without a READ between open and object data.
            assert_eq!(
                injection.commands[before_open..]
                    .iter()
                    .filter(|c| c[0] == 0x08)
                    .count(),
                1
            );
            injection.read_failure = Some((0, key, asc));
        }
        let mut stream = if member {
            reader
                .read_file(pb::ReadFileRequest {
                    session_id: session.session_id.clone(),
                    object_id: object.object_id.clone(),
                    file_id: files[0].file_id.clone(),
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner()
        } else {
            reader
                .read_object_range(pb::ReadObjectRangeRequest {
                    session_id: session.session_id.clone(),
                    object_id: object.object_id.clone(),
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner()
        };
        let error = loop {
            match stream.message().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("injected READ must fail the stream"),
                Err(status) => break status,
            }
        };
        assert!(fixture.injection.lock().unwrap().read_failure.is_none());
        assert_eq!(
            error.code(),
            tonic::Code::Internal,
            "member={member}: {error:?}"
        );
        assert_eq!(
            error
                .metadata()
                .get("remanence-retry")
                .map(|v| v.to_str().unwrap()),
            Some("media"),
            "member={member}: retry label"
        );
        assert_eq!(
            error
                .metadata()
                .get("remanence-finding")
                .map(|v| v.to_str().unwrap()),
            if finding { Some("media-damage") } else { None },
            "member={member}: finding label"
        );
        reader
            .close_read_session(pb::CloseReadSessionRequest {
                session_id: session.session_id,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    assert_eq!(
        catalog.list_active_tape_io_fences().unwrap().len(),
        fences_before
    );
    let drive_after = library
        .get_drive(pb::GetDriveRequest { drive: serial })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(drive_after.fenced, drive_before.fenced);
    client.assert_object(&object, bytes).await;
    client.state.shutdown_drive_pool().await.unwrap();
}
