//! Local canonical append contracts, using real gRPC services and virtual media.
//! S1 first measures the unchanged chunked admission and session outcome.
#![cfg(target_os = "linux")]

use super::*;
use remanence_state::authority::TapeAuthorityView;

const LOCAL_STAMP: &str = "2026-12-01T00:00:00Z";
const LOCAL_BLOCK: usize = BLOCK as usize;

struct LocalMember {
    path: &'static str,
    file_id: &'static str,
    data: Vec<u8>,
}

/// A finished REM-OBJECT as a caller builds it: the bytes it appends, and what it knows of them.
struct LocalObject {
    uuid: uuid::Uuid,
    caller: &'static str,
    bytes: Vec<u8>,
    members: Vec<LocalMember>,
}

/// Build the object with the production writer at the harness's block size.
fn local_build(uuid_byte: u8, caller: &'static str, members: Vec<LocalMember>) -> LocalObject {
    let uuid = uuid::Uuid::from_bytes([uuid_byte; 16]);
    let mut options = remanence_format::RemTarObjectOptions::new(
        uuid.to_string(),
        caller,
        LOCAL_STAMP,
        "5a5a5a5a-0000-4000-8000-0000000000ff",
    );
    options.chunk_size = LOCAL_BLOCK;
    let files = members
        .iter()
        .map(|member| remanence_format::RemTarFile {
            path: member.path,
            file_id: member.file_id,
            data: member.data.as_slice(),
            mtime: None,
            executable: Some(false),
        })
        .collect::<Vec<_>>();
    let mut sink = remanence_library::VecBlockSink::new();
    let layout = remanence_format::write_rem_tar_object(&mut sink, &options, &files).unwrap();
    let bytes = sink.blocks.concat();
    assert_eq!(
        bytes.len() as u64,
        layout.projected_size_blocks * u64::from(BLOCK)
    );
    LocalObject {
        uuid,
        caller,
        bytes,
        members,
    }
}

/// Append the finished object as it is, with the chunked canonical start.
async fn local_append_canonical(
    client: &Client,
    session: &pb::WriteSession,
    object: &LocalObject,
    expected_object_id: uuid::Uuid,
) -> Result<pb::ObjectRecord, tonic::Status> {
    use pb::append_object_message::Payload;
    let digest = pb::Digest {
        algorithm: "sha256".into(),
        value: Sha256::digest(&object.bytes).to_vec(),
    };
    let mut messages = vec![Payload::CanonicalStart(
        pb::AppendCanonicalPlaintextObjectStart {
            session_id: session.session_id.clone(),
            declared_size_bytes: object.bytes.len() as u64,
            expected_plaintext_digest: Some(digest.clone()),
            source_replay_capability: pb::SourceReplayCapability::ReplayFromStart as i32,
            expected_object_id: expected_object_id.as_bytes().to_vec(),
            expected_caller_object_id: object.caller.into(),
        },
    )];
    messages.extend(object.bytes.chunks(LOCAL_BLOCK).map(|chunk| {
        Payload::Chunk(pb::AppendObjectChunk {
            session_id: session.session_id.clone(),
            data: chunk.to_vec(),
        })
    }));
    messages.push(Payload::Finish(pb::AppendObjectFinish {
        session_id: session.session_id.clone(),
        expected_content_digest: Some(digest),
        ..Default::default()
    }));
    client
        .writer()
        .append_object(tokio_stream::iter(messages.into_iter().map(|payload| {
            pb::AppendObjectMessage {
                payload: Some(payload),
            }
        })))
        .await
        .map(tonic::Response::into_inner)
}

/// Measure the existing admission refusal before adding the local wire arm.
async fn measure_chunked_identity_refusal(parity: bool) {
    let mut fixture = Harness::new(parity);
    fixture.config.daemon.drive_idle_unload_seconds = 0;
    let client = fixture.start().await;
    let session = client.open().await;
    let object = local_build(
        0x91,
        "s1-identity",
        vec![LocalMember {
            path: "batch/member.bin",
            file_id: "5a5a5a5a-0000-4000-8000-000000000001",
            data: vec![0x71; LOCAL_BLOCK + 17],
        }],
    );
    let wrong = uuid::Uuid::from_bytes([0x92; 16]);
    let error = local_append_canonical(&client, &session, &object, wrong)
        .await
        .unwrap_err();
    println!(
        "S1 parity={parity} refusal code={:?} text={}",
        error.code(),
        error.message()
    );
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), format!(
        "invalid pool write input: canonical plaintext REM object_id mismatch: embedded={}, expected={wrong}", object.uuid));
    let observed = client
        .writer()
        .get_write_session(pb::GetWriteSessionRequest {
            session_id: session.session_id.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    println!("S1 parity={parity} session state={}", observed.state);
    let good_session = if parity {
        assert_eq!(
            observed.state,
            pb::write_session::State::WriteSessionStateOpen as i32
        );
        session.clone()
    } else {
        assert_eq!(
            observed.state,
            pb::write_session::State::WriteSessionStateAborted as i32
        );
        let error = local_append_canonical(&client, &session, &object, object.uuid)
            .await
            .unwrap_err();
        println!(
            "S1 parity=false ended-session append code={:?} text={}",
            error.code(),
            error.message()
        );
        client.open().await
    };
    let record = local_append_canonical(&client, &good_session, &object, object.uuid)
        .await
        .unwrap();
    assert_eq!(record.object_id, object.uuid.as_bytes());
    let checkpoint = client.checkpoint(&good_session).await;
    assert_eq!(checkpoint.committed_objects.len(), 1);
    let committed = &checkpoint.committed_objects[0];
    assert_eq!(committed.object_id, record.object_id);
    assert_eq!(
        committed.append_commit_info.as_ref().unwrap().durability,
        pb::AppendDurability::Checkpointed as i32
    );
    println!(
        "S1 parity={parity} good object CHECKPOINTED same_session={}",
        good_session.session_id == session.session_id
    );
    client.close(&good_session).await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn s1_chunked_canonical_identity_refusal_parity() {
    measure_chunked_identity_refusal(true).await;
}

#[tokio::test]
async fn s1_chunked_canonical_identity_refusal_without_parity() {
    measure_chunked_identity_refusal(false).await;
}

async fn local_open_reader(client: &Client) -> pb::ReadSession {
    let mut reader = client.reader();
    let request = pb::OpenReadSessionRequest {
        target: Some(pb::open_read_session_request::Target::TapeTarget(
            tape_target("archive"),
        )),
        ..Default::default()
    };
    // The write session's close can precede release of its drive by a task turn.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match reader.open_read_session(request.clone()).await {
                Ok(session) => break session.into_inner(),
                Err(error) => assert!(
                    matches!(
                        error.code(),
                        tonic::Code::Aborted | tonic::Code::FailedPrecondition
                    ),
                    "{error}"
                ),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("closed work releases the tape for reading")
}

/// Test roots are made before Harness::start installs their checked handles.
fn local_harness(parity: bool) -> Harness {
    let mut fixture = Harness::new(parity);
    let root = fixture.root.join("local-source");
    std::fs::create_dir(&root).unwrap();
    fixture.config.daemon.local_source_roots = vec![root];
    fixture.config.daemon.drive_idle_unload_seconds = 0;
    fixture
}

fn local_object(id: u8, caller: &'static str, blocks: usize, fill: u8) -> LocalObject {
    local_build(
        id,
        caller,
        vec![LocalMember {
            path: "batch/member.bin",
            file_id: "5a5a5a5a-0000-4000-8000-000000000001",
            data: vec![fill; blocks * LOCAL_BLOCK + 17],
        }],
    )
}

fn local_materialize(fixture: &Harness, object: &LocalObject) -> std::path::PathBuf {
    let path = fixture.config.daemon.local_source_roots[0].join(format!("{}.rem", object.caller));
    std::fs::write(&path, &object.bytes).unwrap();
    path
}

fn local_messages(
    session: &pb::WriteSession,
    object: &LocalObject,
    path: &std::path::Path,
) -> Vec<pb::AppendObjectMessage> {
    use pb::append_object_message::Payload;
    let digest = pb::Digest {
        algorithm: "sha256".into(),
        value: Sha256::digest(&object.bytes).to_vec(),
    };
    vec![
        pb::AppendObjectMessage {
            payload: Some(Payload::CanonicalLocalStart(
                pb::AppendCanonicalLocalObjectStart {
                    session_id: session.session_id.clone(),
                    declared_size_bytes: object.bytes.len() as u64,
                    expected_plaintext_digest: Some(digest.clone()),
                    expected_object_id: object.uuid.as_bytes().to_vec(),
                    expected_caller_object_id: object.caller.into(),
                    local_source_path: path.to_str().unwrap().into(),
                },
            )),
        },
        pb::AppendObjectMessage {
            payload: Some(Payload::Finish(pb::AppendObjectFinish {
                session_id: session.session_id.clone(),
                expected_content_digest: Some(digest),
                ..Default::default()
            })),
        },
    ]
}

async fn local_send(
    client: &Client,
    messages: Vec<pb::AppendObjectMessage>,
) -> Result<pb::ObjectRecord, tonic::Status> {
    tokio::time::timeout(
        Duration::from_secs(30),
        client.writer().append_object(tokio_stream::iter(messages)),
    )
    .await
    .expect("local append replies")
    .map(tonic::Response::into_inner)
}

async fn local_append(
    client: &Client,
    session: &pb::WriteSession,
    object: &LocalObject,
    path: &std::path::Path,
) -> Result<pb::ObjectRecord, tonic::Status> {
    local_send(client, local_messages(session, object, path)).await
}

fn local_write_count(fixture: &Harness) -> usize {
    fixture
        .injection
        .lock()
        .unwrap()
        .commands
        .iter()
        .filter(|cdb| cdb[0] == 0x0a)
        .count()
}

fn local_assert_source(fixture: &Harness, path: &std::path::Path, expected: &[u8]) {
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        std::fs::read(path).unwrap(),
        expected,
        "caller bytes untouched"
    );
    assert_eq!(
        std::fs::metadata(path).unwrap().nlink(),
        1,
        "caller has its original name only"
    );
    assert_eq!(
        std::fs::read_dir(fixture.root.join("spool"))
            .unwrap()
            .count(),
        0,
        "no link left"
    );
}

async fn local_checkpoint(
    client: &Client,
    session: &pb::WriteSession,
    object: &LocalObject,
) -> pb::ObjectRecord {
    let checkpoint = client.checkpoint(session).await;
    let record = checkpoint
        .committed_objects
        .into_iter()
        .find(|record| record.object_id == object.uuid.as_bytes())
        .expect("checkpoint confirms object");
    assert_eq!(
        record.append_commit_info.as_ref().unwrap().durability,
        pb::AppendDurability::Checkpointed as i32
    );
    record
}

/// Read through the generated client after closing the writer; no tape data is substituted.
async fn local_read(
    client: &Client,
    reader: &pb::ReadSession,
    record: &pb::ObjectRecord,
    file_id: &str,
) -> Vec<u8> {
    let mut stream = client
        .reader()
        .read_file(pb::ReadFileRequest {
            session_id: reader.session_id.clone(),
            object_id: record.object_id.clone(),
            file_id: file_id.as_bytes().to_vec(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.message().await.unwrap() {
        bytes.extend(chunk.data);
    }
    bytes
}

async fn local_read_back(client: &Client, object: &LocalObject, record: &pb::ObjectRecord) {
    let reader = local_open_reader(client).await;
    assert_eq!(local_read(client, &reader, record, "").await, object.bytes);
    for member in &object.members {
        assert_eq!(
            local_read(client, &reader, record, member.file_id).await,
            member.data
        );
    }
    client
        .reader()
        .close_read_session(pb::CloseReadSessionRequest {
            session_id: reader.session_id,
            ..Default::default()
        })
        .await
        .unwrap();
}

/// T1 confirms durability explicitly, then reads every member and the complete object.
#[tokio::test]
async fn t1_local_commit_and_read_back_both_tape_kinds() {
    for parity in [false, true] {
        let fixture = local_harness(parity);
        let object = local_build(
            0xa1,
            "t1-commit",
            vec![
                LocalMember {
                    path: "batch/one",
                    file_id: "5a5a5a5a-0000-4000-8000-000000000001",
                    data: vec![0x31; LOCAL_BLOCK + 37],
                },
                LocalMember {
                    path: "batch/two",
                    file_id: "5a5a5a5a-0000-4000-8000-000000000002",
                    data: vec![0x32; 777],
                },
            ],
        );
        let path = local_materialize(&fixture, &object);
        let client = fixture.start().await;
        let session = client.open().await;
        let record = local_append(&client, &session, &object, &path)
            .await
            .unwrap_or_else(|error| panic!("T1 append: {error}"));
        assert_eq!(record.object_id, object.uuid.as_bytes());
        assert_eq!(
            record.content_sha256,
            Some(Sha256::digest(&object.bytes).to_vec())
        );
        let committed = local_checkpoint(&client, &session, &object).await;
        local_assert_source(&fixture, &path, &object.bytes);
        client.close(&session).await;
        local_read_back(&client, &object, &committed).await;
        println!(
            "T1 parity={parity}: CHECKPOINTED, bytes and members read back, nlink=1, spool empty"
        );
        client.state.shutdown_drive_pool().await.unwrap();
    }
}

async fn local_retry(
    client: &Client,
    fixture: &Harness,
    session: &pb::WriteSession,
    object: &LocalObject,
    path: &std::path::Path,
    original: &pb::ObjectRecord,
) {
    let before = local_write_count(fixture);
    let replay = local_append(client, session, object, path).await.unwrap();
    assert_eq!(
        local_write_count(fixture),
        before,
        "no WRITE across retry RPC"
    );
    assert_eq!(replay.object_id, original.object_id);
    assert_eq!(replay.content_sha256, original.content_sha256);
    let expected = original.append_commit_info.as_ref().unwrap();
    let got = replay.append_commit_info.as_ref().unwrap();
    assert_eq!(got.durability, expected.durability);
    if expected.durability == pb::AppendDurability::Written as i32 {
        assert_eq!(got.batch_id, expected.batch_id);
        assert_eq!(got.provisional_ordinal, expected.provisional_ordinal);
    } else {
        // A copy locator is its tape, tape file and per-object body coordinate.
        // Replay does not project the optional volume-global span fields.
        let locators = |record: &pb::ObjectRecord| {
            record
                .copies
                .iter()
                .map(|copy| {
                    (
                        copy.tape_uuid.clone(),
                        copy.tape_file_number,
                        copy.first_body_lba,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(locators(&replay), locators(original));
        assert_eq!(got.tape_file_number, expected.tape_file_number);
    }
    assert_eq!(
        std::fs::read_dir(fixture.root.join("spool"))
            .unwrap()
            .count(),
        0
    );
}

/// T2 retries declarations, including a same-size file that no longer contains REM bytes.
#[tokio::test]
async fn t2_local_pending_and_committed_replay_without_writes() {
    for parity in [false, true] {
        let fixture = local_harness(parity);
        let object = local_object(0xa2, "t2-replay", 2, 0x33);
        let path = local_materialize(&fixture, &object);
        let client = fixture.start().await;
        let session = client.open().await;
        let pending = local_append(&client, &session, &object, &path)
            .await
            .unwrap();
        assert_eq!(
            pending.append_commit_info.as_ref().unwrap().durability,
            pb::AppendDurability::Written as i32
        );
        local_retry(&client, &fixture, &session, &object, &path, &pending).await;
        let changed = vec![0x5d; object.bytes.len()];
        std::fs::write(&path, &changed).unwrap();
        local_retry(&client, &fixture, &session, &object, &path, &pending).await;
        local_assert_source(&fixture, &path, &changed);
        let committed = local_checkpoint(&client, &session, &object).await;
        std::fs::write(&path, &object.bytes).unwrap();
        local_retry(&client, &fixture, &session, &object, &path, &committed).await;
        std::fs::write(&path, &changed).unwrap();
        local_retry(&client, &fixture, &session, &object, &path, &committed).await;
        client.close(&session).await;
        let session = client.open().await;
        std::fs::write(&path, &object.bytes).unwrap();
        local_retry(&client, &fixture, &session, &object, &path, &committed).await;
        std::fs::write(&path, &changed).unwrap();
        local_retry(&client, &fixture, &session, &object, &path, &committed).await;
        local_assert_source(&fixture, &path, &changed);
        client.close(&session).await;
        println!("T2 parity={parity}: pending and committed same/new-session replays retained identity, durability and locator without WRITE");
        client.state.shutdown_drive_pool().await.unwrap();
    }
}

/// A close reply precedes closeout; the ordered Get and native summary prove it ended.
async fn local_close_prefix(client: &Client, fixture: &Harness, session: &pb::WriteSession) {
    client.close(session).await;
    client
        .writer()
        .get_write_session(pb::GetWriteSessionRequest {
            session_id: session.session_id.clone(),
        })
        .await
        .unwrap();
    local_wait_released(client, session).await;
    let authority = remanence_state::TapeAuthority::open(
        fixture.config.journal.dir.join("tapes"),
        UUID,
        &fixture.config.index.sqlite_path,
    )
    .unwrap();
    let snapshot = authority.freeze().unwrap();
    let summary = snapshot.tape_summary();
    assert!(summary.open_session.is_none(), "P has no open session");
    assert!(!summary.closeout_due(), "P has no closeout due");
    assert_eq!(
        summary.last_session_end.as_ref().unwrap().reason,
        remanence_state::tape_log::SessionEndReason::CleanClose
    );
}

/// T3's observer samples the model only after a single-record WRITE completed.
/// After mutating Y, count only later blocks containing its distinctive payload.
fn local_observe(
    fixture: &Harness,
    object: &LocalObject,
    mutation: Option<std::path::PathBuf>,
) -> Arc<Mutex<(Option<usize>, usize)>> {
    let observed = Arc::new(Mutex::new((None, 0)));
    let result = Arc::clone(&observed);
    let world = Arc::clone(&fixture.world);
    let first = object.bytes[..LOCAL_BLOCK].to_vec();
    fixture.injection.lock().unwrap().post_write = Some(Box::new(move |cdb, bytes| {
        let mut observed = result.lock().unwrap();
        if observed.0.is_some()
            && mutation.is_some()
            && bytes
                .windows(64)
                .any(|run| run.iter().all(|byte| *byte == 0x6d))
        {
            observed.1 += 1;
        }
        if bytes == first && observed.0.is_none() {
            let length = u32::from_be_bytes([0, cdb[2], cdb[3], cdb[4]]);
            if cdb[1] & 1 != 0 {
                assert_eq!(length, 1, "one fixed record per observed WRITE");
            } else {
                assert_eq!(length, BLOCK, "one variable record per observed WRITE");
            }
            let records = &world.lock().unwrap().tapes[BARCODE].records;
            let index = records
                .iter()
                .position(|record| matches!(record, Record::Block(data) if data == bytes))
                .unwrap();
            observed.0 = Some(index);
            if let Some(path) = &mutation {
                use std::io::{Seek, SeekFrom, Write};
                let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
                file.seek(SeekFrom::End(-1)).unwrap();
                file.write_all(&[0x76]).unwrap();
            }
        }
    }));
    observed
}

/// A control and two independent failed-tail trials materialize pristine source files.
async fn local_tail_trial(
    parity: bool,
    mode: u8,
    p: &LocalObject,
    y: &LocalObject,
    x: &LocalObject,
) -> (usize, usize, u64) {
    let mut fixture = local_harness(parity);
    fixture.config.tape_io.write_batch_blocks = 1;
    fixture.config.tape_io.staging_ring_buffers = 2;
    let pp = local_materialize(&fixture, p);
    let yp = local_materialize(&fixture, y);
    let xp = local_materialize(&fixture, x);
    let mut client = fixture.start().await;
    let prefix_session = client.open().await;
    local_append(&client, &prefix_session, p, &pp)
        .await
        .unwrap();
    let prefix_record = local_checkpoint(&client, &prefix_session, p).await;
    local_close_prefix(&client, &fixture, &prefix_session).await;
    let prefix = fixture.world.lock().unwrap().tapes[BARCODE].records.clone();
    let mut failed_index = None;
    if mode != 0 {
        let observation = local_observe(&fixture, y, Some(yp.clone()));
        let session = client.open().await;
        let error = local_append(&client, &session, y, &yp).await.unwrap_err();
        let observed = *observation.lock().unwrap();
        failed_index = observed.0;
        assert!(failed_index.is_some(), "Y had its first data WRITE");
        assert!(observed.1 > 0, "Y had a later Y data block after mutation");
        let changed = std::fs::read(&yp).unwrap();
        let expected = format!(
            "content SHA-256 mismatch: expected {}, actual {}",
            Sha256::digest(&y.bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            Sha256::digest(&changed)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        println!("T3 parity={parity} mode={mode} Y index={failed_index:?}, later Y data blocks after mutation={}, refusal={error}", observed.1);
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(error.message(), expected);
        let absent = pb::catalog_client::CatalogClient::new(client.channel.clone())
            .get_object(pb::GetObjectRequest {
                pool_id: String::new(),
                key: Some(pb::get_object_request::Key::ObjectId(
                    y.uuid.as_bytes().to_vec(),
                )),
            })
            .await
            .unwrap_err();
        assert_eq!(absent.code(), tonic::Code::NotFound);
        local_assert_source(&fixture, &yp, &changed);
        client
            .writer()
            .get_write_session(pb::GetWriteSessionRequest {
                session_id: session.session_id,
            })
            .await
            .unwrap();
        fixture.injection.lock().unwrap().post_write = None;
        if mode == 2 {
            client.state.shutdown_drive_pool().await.unwrap();
            client.shutdown().await;
            fixture.wait_for_teardown().await;
            client = fixture.start().await;
        }
    }
    let observation = local_observe(&fixture, x, None);
    let session = client.open().await;
    local_append(&client, &session, x, &xp).await.unwrap();
    let record = local_checkpoint(&client, &session, x).await;
    let index = observation
        .lock()
        .unwrap()
        .0
        .expect("X first data WRITE observed");
    let records = fixture.world.lock().unwrap().tapes[BARCODE].records.clone();
    assert_eq!(
        &records[..prefix.len()],
        prefix.as_slice(),
        "trial's own prefix preserved"
    );
    assert!(!records.iter().any(|record| matches!(record, Record::Block(bytes) if bytes.windows(64).any(|run| run.iter().all(|byte| *byte == 0x6d)))), "no Y fill remains");
    if let Some(y_index) = failed_index {
        assert_eq!(index, y_index, "X replaces Y's first data record");
    }
    let file_number = record.copies[0].tape_file_number;
    println!("T3 parity={parity} mode={mode} X index={index}, records before X close={}, tape file={file_number}, prefix length={}", records.len(), prefix.len());
    fixture.injection.lock().unwrap().post_write = None;
    client.close(&session).await;
    local_read_back(&client, p, &prefix_record).await;
    local_read_back(&client, x, &record).await;
    local_assert_source(&fixture, &pp, &p.bytes);
    local_assert_source(&fixture, &xp, &x.bytes);
    client.state.shutdown_drive_pool().await.unwrap();
    (index, records.len(), file_number)
}

#[tokio::test]
async fn t3_local_digest_refusal_replaces_tail_live_and_after_restart() {
    let p = local_object(0xb1, "t3-prefix", 2, 0x61);
    let y = local_object(0xb2, "t3-failed", 17, 0x6d);
    let x = local_object(0xb3, "t3-replacement", 9, 0x62);
    // On parity, more than 17 encoded blocks guarantee the final byte is still unread
    // when the observer fires: the producer reads one block ahead of the sixteen buffers.
    // With exactly 17, observing the change depends on scheduling; this fixture
    // has 17 blocks of member data plus 17 bytes, giving the required margin.
    assert!(y.bytes.len() >= 16 * LOCAL_BLOCK && x.bytes.len() >= 8 * LOCAL_BLOCK);
    for parity in [false, true] {
        let control = local_tail_trial(parity, 0, &p, &y, &x).await;
        for mode in [1, 2] {
            assert_eq!(
                local_tail_trial(parity, mode, &p, &y, &x).await,
                control,
                "trial matches control: parity={parity} mode={mode}"
            );
        }
    }
}

#[tokio::test]
async fn t6_local_missing_finish_and_cancel_before_handoff_leave_no_link() {
    let fixture = local_harness(true);
    let object = local_object(0xc1, "t6-disconnect", 1, 0x65);
    let path = local_materialize(&fixture, &object);
    let client = fixture.start().await;
    let session = client.open().await;
    let error = local_send(
        &client,
        local_messages(&session, &object, &path)[..1].to_vec(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), "append stream must end with Finish");
    println!("T6a half-close: {error}");
    local_assert_source(&fixture, &path, &object.bytes);
    let session = client.open().await;
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    tx.send(local_messages(&session, &object, &path)[0].clone())
        .await
        .unwrap();
    let mut writer = client.writer();
    let call = tokio::spawn(async move {
        writer
            .append_object(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
    });
    tokio::task::yield_now().await;
    call.abort();
    let _ = call.await;
    drop(tx);
    local_assert_source(&fixture, &path, &object.bytes);
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn t6_local_cancel_after_write_keeps_link_until_actor_finishes() {
    use std::os::unix::fs::MetadataExt;
    let fixture = local_harness(true);
    let object = local_object(0xc2, "t6-actor", 4, 0x66);
    let path = local_materialize(&fixture, &object);
    let client = fixture.start().await;
    let session = client.open().await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    fixture.injection.lock().unwrap().held_write = Some((entered_tx, release_rx));
    let messages = local_messages(&session, &object, &path);
    let mut writer = client.writer();
    let mut call =
        tokio::spawn(async move { writer.append_object(tokio_stream::iter(messages)).await });
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::select! {
            entered = entered_rx => entered.expect("WRITE barrier entered"),
            reply = &mut call => panic!("T6 append ended before WRITE: {reply:?}"),
        }
    })
    .await
    .expect("append reaches WRITE or replies");
    let paths = std::fs::read_dir(fixture.root.join("spool"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(paths.len(), 1);
    let linked = std::fs::metadata(&paths[0]).unwrap();
    let original = std::fs::metadata(&path).unwrap();
    assert_eq!(
        (linked.dev(), linked.ino()),
        (original.dev(), original.ino())
    );
    assert_eq!(original.nlink(), 2);
    call.abort();
    let _ = call.await;
    release_tx.send(()).unwrap();
    let answered = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .writer()
            .get_write_session(pb::GetWriteSessionRequest {
                session_id: session.session_id,
            }),
    )
    .await
    .expect("actor answers its next request");
    println!("T6b next request: {answered:?}");
    local_assert_source(&fixture, &path, &object.bytes);
    client.state.shutdown_drive_pool().await.unwrap();
}

/// Snapshot names, type, identity and content without opening a FIFO or following a link.
#[derive(Debug, PartialEq, Eq)]
struct LocalSnapshot {
    dev: u64,
    ino: u64,
    nlink: u64,
    mode: u32,
    bytes: Option<Vec<u8>>,
    target: Option<std::path::PathBuf>,
    entries: Vec<std::ffi::OsString>,
}
fn local_snapshot(path: &std::path::Path) -> LocalSnapshot {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).unwrap();
    let mut entries = if meta.is_dir() {
        std::fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    entries.sort();
    LocalSnapshot {
        dev: meta.dev(),
        ino: meta.ino(),
        nlink: meta.nlink(),
        mode: meta.mode(),
        bytes: meta.is_file().then(|| std::fs::read(path).unwrap()),
        target: meta
            .file_type()
            .is_symlink()
            .then(|| std::fs::read_link(path).unwrap()),
        entries,
    }
}

/// Observe the public live session mapping, not a timed assumption about actor teardown.
async fn local_wait_released(client: &Client, session: &pb::WriteSession) {
    let mut library = pb::library_service_client::LibraryServiceClient::new(client.channel.clone());
    let libraries = library.list_libraries(()).await.unwrap().into_inner();
    let library_uuid = libraries.libraries[0].library_uuid.clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state = library
                .get_library(pb::GetLibraryRequest {
                    library_uuid: library_uuid.clone(),
                })
                .await
                .unwrap()
                .into_inner();
            if state
                .drives
                .iter()
                .all(|drive| drive.session_id.as_deref() != Some(session.session_id.as_slice()))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("closed session's active mount entry releases");
}

/// Read the unchanged chunked UUID refusal as an independent wire-text reference.
async fn local_uuid_refusal(
    client: &Client,
    session: &pb::WriteSession,
    object: &LocalObject,
    malformed_session: bool,
) -> String {
    let start = pb::AppendCanonicalPlaintextObjectStart {
        session_id: if malformed_session {
            vec![]
        } else {
            session.session_id.clone()
        },
        declared_size_bytes: object.bytes.len() as u64,
        expected_plaintext_digest: Some(pb::Digest {
            algorithm: "sha256".into(),
            value: Sha256::digest(&object.bytes).to_vec(),
        }),
        source_replay_capability: pb::SourceReplayCapability::ReplayFromStart as i32,
        expected_object_id: if malformed_session {
            object.uuid.as_bytes().to_vec()
        } else {
            vec![]
        },
        expected_caller_object_id: object.caller.into(),
    };
    let error = local_send(
        client,
        vec![pb::AppendObjectMessage {
            payload: Some(pb::append_object_message::Payload::CanonicalStart(start)),
        }],
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    error.message().to_owned()
}

async fn local_ingress_refusal(row: &str) {
    use pb::append_object_message::Payload;
    use std::os::unix::fs::{symlink, PermissionsExt};
    // SAFETY: geteuid has no arguments or memory access through caller pointers.
    if row == "link-permission" && unsafe { libc::geteuid() } == 0 {
        println!("SKIP T4 link-permission: uid 0 bypasses the unwritable spool");
        return;
    }
    let mut fixture = local_harness(true);
    let object = local_object(0xd1, "t4-ingress", 1, 0x41);
    let path = local_materialize(&fixture, &object);
    let root = fixture.config.daemon.local_source_roots[0].clone();
    if row == "not-enabled" {
        fixture.config.daemon.local_source_roots.clear();
    }
    let client = fixture.start().await;
    let session = client.open().await;
    let mut messages = local_messages(&session, &object, &path);
    let mut observed_path = path.clone();
    let mut code = tonic::Code::InvalidArgument;
    let mut restore_spool = None;
    let expected: String;
    let Payload::CanonicalLocalStart(start) = messages[0].payload.as_mut().unwrap() else {
        unreachable!()
    };
    match row {
        "not-enabled" => {
            start.declared_size_bytes = 0;
            code = tonic::Code::FailedPrecondition;
            expected =
                "canonical local start is not enabled: daemon.local_source_roots is empty".into();
        }
        "no-start-payload" => {
            messages[0].payload = None;
            expected = "first AppendObject message must be Start or CanonicalStart".into();
        }
        "bad-session" => {
            start.session_id.clear();
            expected = local_uuid_refusal(&client, &session, &object, true).await;
        }
        "zero-size" => {
            start.declared_size_bytes = 0;
            expected = "canonical REM object declared_size_bytes must be nonzero".into();
        }
        "missing-digest" => {
            start.expected_plaintext_digest = None;
            expected = "canonical REM object expected_plaintext_digest is required".into();
        }
        "digest-length" => {
            start
                .expected_plaintext_digest
                .as_mut()
                .unwrap()
                .value
                .clear();
            expected = "expected_content_digest.value must be 32 bytes".into();
        }
        "digest-algorithm" => {
            start.expected_plaintext_digest.as_mut().unwrap().algorithm = "sha512".into();
            expected = "expected_content_digest.algorithm must be sha256".into();
        }
        "nil-object" => {
            start.expected_object_id = vec![0; 16];
            expected = "canonical REM object expected_object_id must not be nil".into();
        }
        "bad-object" => {
            start.expected_object_id.clear();
            expected = local_uuid_refusal(&client, &session, &object, false).await;
        }
        "empty-caller" | "blank-caller" => {
            start.expected_caller_object_id =
                if row == "empty-caller" { "" } else { " \t " }.into();
            expected = "canonical REM object expected_caller_object_id must not be empty".into();
        }
        "empty-path" | "relative-path" => {
            start.local_source_path = if row == "empty-path" {
                ""
            } else {
                "relative/object"
            }
            .into();
            expected = "canonical local start local_source_path must be an absolute path".into();
        }
        "root" | "directory" | "fifo" => {
            observed_path = if row == "root" {
                root.clone()
            } else {
                root.join(row)
            };
            if row == "directory" {
                std::fs::create_dir(&observed_path).unwrap();
            }
            if row == "fifo" {
                use std::os::unix::ffi::OsStrExt;
                let cpath = std::ffi::CString::new(observed_path.as_os_str().as_bytes()).unwrap();
                // SAFETY: the terminated path lives through mkfifo; this is a test-owned name.
                assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
            }
            start.local_source_path = observed_path.to_str().unwrap().into();
            code = tonic::Code::FailedPrecondition;
            expected = format!(
                "local_source_path {} is not a regular file",
                observed_path.display()
            );
        }
        "outside" | "parent-escape" => {
            observed_path = fixture.root.join("outside.rem");
            std::fs::write(&observed_path, &object.bytes).unwrap();
            let requested = if row == "outside" {
                observed_path.clone()
            } else {
                root.join("../outside.rem")
            };
            start.local_source_path = requested.to_str().unwrap().into();
            code = tonic::Code::FailedPrecondition;
            expected = if row == "outside" {
                format!(
                    "local_source_path {} is not beneath any daemon.local_source_roots directory",
                    requested.display()
                )
            } else {
                format!(
                    "cannot open local_source_path {} beneath {} without following links: {}",
                    requested.display(),
                    root.display(),
                    std::io::Error::from_raw_os_error(libc::EXDEV)
                )
            };
        }
        "last-symlink" | "middle-symlink" => {
            observed_path = root.join("link");
            let requested = if row == "last-symlink" {
                symlink(path.file_name().unwrap(), &observed_path).unwrap();
                observed_path.clone()
            } else {
                symlink(".", &observed_path).unwrap();
                observed_path.join(path.file_name().unwrap())
            };
            start.local_source_path = requested.to_str().unwrap().into();
            code = tonic::Code::FailedPrecondition;
            expected = format!(
                "cannot open local_source_path {} beneath {} without following links: {}",
                requested.display(),
                root.display(),
                std::io::Error::from_raw_os_error(libc::ELOOP)
            );
        }
        "wrong-size" => {
            start.declared_size_bytes += 1;
            expected = format!(
                "canonical REM object file holds {} bytes, expected {}",
                object.bytes.len(),
                object.bytes.len() + 1
            );
        }
        "chunk" | "empty-chunk" | "chunk-after-finish" => {
            let chunk = pb::AppendObjectMessage {
                payload: Some(Payload::Chunk(pb::AppendObjectChunk {
                    session_id: session.session_id.clone(),
                    data: if row == "empty-chunk" {
                        vec![]
                    } else {
                        vec![1]
                    },
                })),
            };
            if row == "chunk-after-finish" {
                messages.push(chunk);
            } else {
                messages.insert(1, chunk);
            }
            expected = "canonical local start takes no chunks".into();
        }
        "second-start" | "second-canonical" | "second-local" => {
            let payload = match row {
                "second-start" => Payload::Start(Default::default()),
                "second-canonical" => Payload::CanonicalStart(Default::default()),
                _ => messages[0].payload.clone().unwrap(),
            };
            messages.insert(
                1,
                pb::AppendObjectMessage {
                    payload: Some(payload),
                },
            );
            expected = "append stream has more than one start message".into();
        }
        "second-finish" => {
            messages.push(messages[1].clone());
            expected = "append stream has more than one finish message".into();
        }
        "finish-session" | "finish-digest" | "finish-legacy" | "finish-disagreement" => {
            let Payload::Finish(finish) = messages[1].payload.as_mut().unwrap() else {
                unreachable!()
            };
            expected = if row == "finish-session" {
                finish.session_id = vec![7; 16];
                "append stream contains more than one session_id"
            } else if row == "finish-disagreement" {
                finish.expected_content_sha256 = Some(vec![0; 32]);
                "expected_content_sha256 and expected_content_digest disagree"
            } else {
                if row == "finish-legacy" {
                    finish.expected_content_digest = None;
                    finish.expected_content_sha256 = Some(vec![0; 32]);
                } else {
                    finish.expected_content_digest.as_mut().unwrap().value = vec![0; 32];
                }
                "Start and Finish expected_content_sha256 values disagree"
            }
            .into();
        }
        "missing-payload" => {
            messages.insert(1, pb::AppendObjectMessage { payload: None });
            expected = "append stream message is missing payload".into();
        }
        "replaced-removed" | "replaced-renamed" => {
            if row == "replaced-removed" {
                std::fs::remove_file(&path).unwrap();
                std::fs::remove_dir(&root).unwrap();
                std::fs::create_dir(&root).unwrap();
                std::fs::write(&path, &object.bytes).unwrap();
            } else {
                let away = fixture.root.join("old-root");
                std::fs::rename(&root, &away).unwrap();
                std::fs::create_dir(&root).unwrap();
                observed_path = away.join(path.file_name().unwrap());
            }
            code = tonic::Code::FailedPrecondition;
            expected = format!(
                "local source root {} was replaced after the daemon started; restart the daemon",
                root.display()
            );
        }
        "link-permission" => {
            let spool = fixture.root.join("spool");
            restore_spool = Some(std::fs::metadata(&spool).unwrap().permissions());
            std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(0o500)).unwrap();
            code = tonic::Code::FailedPrecondition;
            expected = format!(
                "cannot link local_source_path {} into the spool {}: {}",
                path.display(),
                spool.display(),
                std::io::Error::from_raw_os_error(libc::EACCES)
            );
        }
        _ => panic!("unknown ingress row {row}"),
    }
    let before = local_snapshot(&observed_path);
    let before_commands = fixture.injection.lock().unwrap().commands.len();
    let result = local_send(&client, messages).await;
    if let Some(permissions) = restore_spool {
        std::fs::set_permissions(fixture.root.join("spool"), permissions).unwrap();
    }
    if row == "replaced-renamed" && result.is_ok() {
        // The negative control must demonstrate that the old held file can
        // commit, not merely that the resolver accepts it after the rename.
        let committed = local_checkpoint(&client, &session, &object).await;
        panic!("replaced root unexpectedly committed the old file: {committed:?}");
    }
    let error = result.unwrap_err();
    println!("T4 ingress {row}: {:?}: {}", error.code(), error.message());
    assert_eq!(error.code(), code, "{row}");
    assert_eq!(error.message(), expected, "{row}");
    assert_eq!(
        fixture.injection.lock().unwrap().commands.len(),
        before_commands,
        "{row}: no drive command"
    );
    assert_eq!(
        local_snapshot(&observed_path),
        before,
        "{row}: caller file untouched"
    );
    assert_eq!(
        std::fs::read_dir(fixture.root.join("spool"))
            .unwrap()
            .count(),
        0,
        "{row}: no link left"
    );
    if matches!(row, "not-enabled" | "replaced-removed" | "replaced-renamed") {
        local_append_canonical(&client, &session, &object, object.uuid)
            .await
            .unwrap();
    } else {
        local_append(&client, &session, &object, &path)
            .await
            .unwrap();
    }
    local_checkpoint(&client, &session, &object).await;
    client.close(&session).await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn t4_local_ingress_refusal_table() {
    for row in [
        "not-enabled",
        "no-start-payload",
        "bad-session",
        "zero-size",
        "missing-digest",
        "digest-length",
        "digest-algorithm",
        "nil-object",
        "bad-object",
        "empty-caller",
        "blank-caller",
        "empty-path",
        "relative-path",
        "root",
        "outside",
        "parent-escape",
        "last-symlink",
        "middle-symlink",
        "directory",
        "fifo",
        "wrong-size",
        "chunk",
        "empty-chunk",
        "chunk-after-finish",
        "second-start",
        "second-canonical",
        "second-local",
        "second-finish",
        "finish-session",
        "finish-digest",
        "finish-legacy",
        "finish-disagreement",
        "missing-payload",
        "replaced-removed",
        "replaced-renamed",
        "link-permission",
    ] {
        local_ingress_refusal(row).await;
    }
}

#[tokio::test]
async fn t4_local_closed_session_removes_handed_off_link() {
    let fixture = local_harness(true);
    let object = local_object(0xd2, "t4-closed", 1, 0x42);
    let path = local_materialize(&fixture, &object);
    let client = fixture.start().await;
    let session = client.open().await;
    client.close(&session).await;
    local_wait_released(&client, &session).await;
    let before = fixture.injection.lock().unwrap().commands.len();
    let snapshot = local_snapshot(&path);
    let error = local_append(&client, &session, &object, &path)
        .await
        .unwrap_err();
    println!("T4 closed session: {:?}: {}", error.code(), error.message());
    assert_eq!(error.code(), tonic::Code::NotFound);
    assert_eq!(error.message(), "session not found");
    assert_eq!(
        std::fs::read_dir(fixture.root.join("spool"))
            .unwrap()
            .count(),
        0,
        "no link left"
    );
    assert_eq!(fixture.injection.lock().unwrap().commands.len(), before);
    assert_eq!(local_snapshot(&path), snapshot);
    let session = client.open().await;
    local_append(&client, &session, &object, &path)
        .await
        .unwrap();
    local_checkpoint(&client, &session, &object).await;
    client.close(&session).await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn t4_local_missing_finish_ends_the_session_without_object_write() {
    let fixture = local_harness(true);
    let object = local_object(0xd3, "t4-no-finish", 1, 0x43);
    let path = local_materialize(&fixture, &object);
    let client = fixture.start().await;
    let session = client.open().await;
    let before = fixture.injection.lock().unwrap().commands.len();
    let snapshot = local_snapshot(&path);
    let error = local_send(
        &client,
        local_messages(&session, &object, &path)[..1].to_vec(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.message(), "append stream must end with Finish");
    let commands = fixture.injection.lock().unwrap().commands[before..].to_vec();
    assert!(!commands.iter().any(|cdb| cdb[0] == 0x0a));
    let observed = client
        .writer()
        .get_write_session(pb::GetWriteSessionRequest {
            session_id: session.session_id.clone(),
        })
        .await;
    println!(
        "T4 missing Finish: {error}; teardown commands={commands:?}; GetWriteSession={observed:?}"
    );
    assert!(
        local_append(&client, &session, &object, &path)
            .await
            .is_err(),
        "ended session cannot append"
    );
    assert_eq!(local_snapshot(&path), snapshot);
    assert_eq!(
        std::fs::read_dir(fixture.root.join("spool"))
            .unwrap()
            .count(),
        0
    );
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn t4_local_replaced_renamed_root() {
    local_ingress_refusal("replaced-renamed").await;
}

#[tokio::test]
async fn t4_local_admission_refusal_table_both_tape_kinds() {
    use pb::append_object_message::Payload;
    for parity in [false, true] {
        for row in [
            "not-rem",
            "object-id",
            "caller-id",
            "digest",
            "directory-member",
            "extra-zero-block",
        ] {
            let fixture = local_harness(parity);
            let mut object = local_object(0xe1, "t4-admission", 1, 0x51);
            let expected = match row {
                "not-rem" => {
                    object.bytes = vec![0; LOCAL_BLOCK];
                    "canonical plaintext REM object is malformed: REM-OBJECT parse error: missing required pax key REMANENCE.format_id".to_owned()
                }
                "object-id" => format!("canonical plaintext REM object_id mismatch: embedded={}, expected={}", object.uuid, uuid::Uuid::from_bytes([0xe2;16])),
                "caller-id" => format!("canonical plaintext REM caller_object_id mismatch: embedded={:?}, requested=\"other-caller\"", object.caller),
                "digest" => "canonical plaintext REM bytes differ from the deterministic writer output".to_owned(),
                "directory-member" => {
                    let mut options = remanence_format::RemTarObjectOptions::new(object.uuid.to_string(), object.caller, LOCAL_STAMP, "5a5a5a5a-0000-4000-8000-0000000000ff");
                    options.chunk_size = LOCAL_BLOCK;
                    let mut reader = std::io::empty();
                    let mut streams = [remanence_format::RemTarFileStream::new(remanence_format::RemTarFileSpec::directory("empty/", "dir-empty"), &mut reader)];
                    let mut sink = remanence_library::VecBlockSink::new();
                    remanence_format::write_rem_tar_object_from_readers(&mut sink, &options, &mut streams).unwrap();
                    object.bytes = sink.blocks.concat();
                    "canonical daemon ingest currently requires regular payload members; \"empty/\" is Directory".to_owned()
                }
                "extra-zero-block" => {
                    object.bytes.extend(vec![0;LOCAL_BLOCK]);
                    "canonical plaintext REM bytes do not match the deterministic layout plan".to_owned()
                }
                _ => unreachable!(),
            };
            let path = local_materialize(&fixture, &object);
            let client = fixture.start().await;
            let session = client.open().await;
            let mut messages = local_messages(&session, &object, &path);
            let Payload::CanonicalLocalStart(start) = messages[0].payload.as_mut().unwrap() else {
                unreachable!()
            };
            match row {
                "object-id" => start.expected_object_id = vec![0xe2; 16],
                "caller-id" => start.expected_caller_object_id = "other-caller".into(),
                "digest" => {
                    start.expected_plaintext_digest.as_mut().unwrap().value = vec![0; 32];
                    let Payload::Finish(finish) = messages[1].payload.as_mut().unwrap() else {
                        unreachable!()
                    };
                    finish.expected_content_digest.as_mut().unwrap().value = vec![0; 32];
                }
                _ => {}
            }
            let snapshot = local_snapshot(&path);
            let before = fixture.injection.lock().unwrap().commands.len();
            let error = local_send(&client, messages).await.unwrap_err();
            let commands = fixture.injection.lock().unwrap().commands[before..].to_vec();
            println!(
                "T4 admission {row} parity={parity}: {:?}: {}; commands={commands:?}",
                error.code(),
                error.message()
            );
            assert_eq!(error.code(), tonic::Code::InvalidArgument, "{row}");
            assert_eq!(
                error.message(),
                format!("invalid pool write input: {expected}"),
                "{row}"
            );
            assert!(
                !commands.iter().any(|cdb| cdb[0] == 0x0a),
                "{row}: no object WRITE"
            );
            assert_eq!(
                local_snapshot(&path),
                snapshot,
                "{row}: caller file untouched"
            );
            assert_eq!(
                std::fs::read_dir(fixture.root.join("spool"))
                    .unwrap()
                    .count(),
                0,
                "{row}: no link left"
            );
            let observed = client
                .writer()
                .get_write_session(pb::GetWriteSessionRequest {
                    session_id: session.session_id.clone(),
                })
                .await
                .unwrap()
                .into_inner();
            let good_session = if parity {
                assert_eq!(
                    observed.state,
                    pb::write_session::State::WriteSessionStateOpen as i32
                );
                session.clone()
            } else {
                assert_eq!(
                    observed.state,
                    pb::write_session::State::WriteSessionStateAborted as i32
                );
                local_wait_released(&client, &session).await;
                client.open().await
            };
            let good = local_object(0xe3, "t4-after-refusal", 1, 0x53);
            let good_path = local_materialize(&fixture, &good);
            local_append(&client, &good_session, &good, &good_path)
                .await
                .unwrap();
            local_checkpoint(&client, &good_session, &good).await;
            println!("T4 admission {row} parity={parity}: state={}, next good object CHECKPOINTED same_session={}", observed.state, good_session.session_id == session.session_id);
            client.close(&good_session).await;
            client.state.shutdown_drive_pool().await.unwrap();
        }
    }
}

/// FR1: a stable skipped-padding mismatch must retain the original owner's batch.
/// The wrong-declaration control exercises the existing nonparity fallback separately.
async fn fr1_admission_owner_trial(parity: bool, wrong_declaration: bool) {
    use pb::append_object_message::Payload;
    let mut fixture = local_harness(parity);
    fixture.config.tape_io.write_batch_blocks = 1;
    fixture.config.tape_io.staging_ring_buffers = 2;
    let prior = local_object(0xf1, "fr1-prior", 2, 0x41);
    let current = local_object(0xf2, "fr1-refused", 17, 0x6d);
    assert!(current.bytes.len() >= 16 * LOCAL_BLOCK);
    let prior_path = local_materialize(&fixture, &prior);
    let path = local_materialize(&fixture, &current);
    let parse = |path: &std::path::Path| {
        let mut source = remanence_library::FileBlockSource::open(path, LOCAL_BLOCK).unwrap();
        remanence_format::read_rem_tar_object(
            &mut source,
            LOCAL_BLOCK,
            (current.bytes.len() / LOCAL_BLOCK) as u64,
        )
        .unwrap()
    };
    let parsed = parse(&path);
    let entry = parsed.entry(current.members[0].path).unwrap();
    let padding = (entry.data_offset + entry.size_bytes) as usize;
    assert_ne!(entry.size_bytes % 512, 0);
    assert_eq!(current.bytes[padding], 0);
    let mut changed = current.bytes.clone();
    if !wrong_declaration {
        changed[padding] = 0x75;
        std::fs::write(&path, &changed).unwrap();
        assert_eq!(
            parse(&path),
            parsed,
            "parser discards only inter-member padding"
        );
        let regenerated = local_build(
            0xf2,
            current.caller,
            vec![LocalMember {
                path: current.members[0].path,
                file_id: current.members[0].file_id,
                data: parse(&path)
                    .entry(current.members[0].path)
                    .unwrap()
                    .data
                    .clone(),
            }],
        );
        assert_eq!(
            regenerated.bytes, current.bytes,
            "regenerated domain matches declaration"
        );
        assert_ne!(Sha256::digest(&changed), Sha256::digest(&current.bytes));
    }
    let client = fixture.start().await;
    let session = client.open().await;
    let pending = local_append(&client, &session, &prior, &prior_path)
        .await
        .unwrap();
    let original = pending.append_commit_info.as_ref().unwrap();
    assert_eq!(original.durability, pb::AppendDurability::Written as i32);
    let mut messages = local_messages(&session, &current, &path);
    if wrong_declaration {
        let Some(Payload::CanonicalLocalStart(start)) = &mut messages[0].payload else {
            unreachable!()
        };
        start.expected_plaintext_digest.as_mut().unwrap().value = vec![0; 32];
        let Some(Payload::Finish(finish)) = &mut messages[1].payload else {
            unreachable!()
        };
        finish.expected_content_digest.as_mut().unwrap().value = vec![0; 32];
    }
    let snapshot = local_snapshot(&path);
    let before = local_write_count(&fixture);
    let reply = local_send(&client, messages).await;
    let delta = local_write_count(&fixture) - before;
    let after = local_snapshot(&path);
    let spool_entries = std::fs::read_dir(fixture.root.join("spool"))
        .unwrap()
        .count();
    let observed = client
        .writer()
        .get_write_session(pb::GetWriteSessionRequest {
            session_id: session.session_id.clone(),
        })
        .await
        .map(tonic::Response::into_inner);
    // Collect both outcomes before asserting: a broken owner must not hide the batch loss.
    let replay = local_append(&client, &session, &prior, &prior_path).await;
    let checkpoint = client
        .writer()
        .checkpoint_session(pb::CheckpointSessionRequest {
            session_id: session.session_id.clone(),
            ..Default::default()
        })
        .await
        .map(tonic::Response::into_inner);
    let absent = pb::catalog_client::CatalogClient::new(client.channel.clone())
        .get_object(pb::GetObjectRequest {
            pool_id: String::new(),
            key: Some(pb::get_object_request::Key::ObjectId(
                current.uuid.as_bytes().to_vec(),
            )),
        })
        .await;
    println!("FR1 OWNER parity={parity} wrong_declaration={wrong_declaration} WRITE_delta={delta} reply={reply:?} session={observed:?} original={original:?} replay={replay:?} checkpoint={checkpoint:?} spool_entries={spool_entries} source_unchanged={} catalog={absent:?}", after == snapshot);
    // Opt-in baseline/mutation witness still proceeds to the acceptance assertion below.
    if std::env::var_os("REM_FR1_REQUIRE_WRITE").is_some() {
        assert!(
            delta > 0,
            "FR1 base/mutation must observe a transport WRITE"
        );
    }
    let error = reply.unwrap_err();
    assert_eq!(
        delta, 0,
        "fresh admission refuses before the object's first WRITE"
    );
    assert_eq!(after, snapshot);
    assert_eq!(spool_entries, 0);
    assert_eq!(absent.unwrap_err().code(), tonic::Code::NotFound);
    let observed = observed.unwrap();
    if wrong_declaration {
        assert_eq!(error.code(), tonic::Code::Unavailable);
        assert_eq!(error.message(), format!("checkpoint batch {} failed while appending {}; re-send all 1 prior WRITTEN objects and the current object: invalid pool write input: canonical plaintext REM bytes differ from the deterministic writer output", uuid::Uuid::from_slice(&original.batch_id).unwrap(), current.caller));
        assert_eq!(
            observed.state,
            pb::write_session::State::WriteSessionStateAborted as i32
        );
        assert!(
            replay.is_err(),
            "original session cannot replay a taken batch"
        );
        assert!(
            checkpoint.is_err(),
            "original session cannot checkpoint a taken batch"
        );
    } else {
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            error.message(),
            format!(
                "content SHA-256 mismatch: expected {}, actual {}",
                Sha256::digest(&current.bytes)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
                Sha256::digest(&changed)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            )
        );
        assert_eq!(
            observed.state,
            pb::write_session::State::WriteSessionStateOpen as i32
        );
        let replay = replay.unwrap();
        let replay_info = replay.append_commit_info.as_ref().unwrap();
        assert_eq!(replay_info.durability, pb::AppendDurability::Written as i32);
        assert_eq!(replay_info.batch_id, original.batch_id);
        assert_eq!(
            replay_info.provisional_ordinal,
            original.provisional_ordinal
        );
        let checkpoint = checkpoint.unwrap();
        assert_eq!(checkpoint.committed_objects.len(), 1);
        let record = &checkpoint.committed_objects[0];
        assert_eq!(record.object_id, prior.uuid.as_bytes());
        assert_eq!(
            record.append_commit_info.as_ref().unwrap().durability,
            pb::AppendDurability::Checkpointed as i32
        );
        client.close(&session).await;
        local_read_back(&client, &prior, record).await;
    }
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn t4_fr1_raw_admission_owner_nonparity() {
    fr1_admission_owner_trial(false, false).await;
}
#[tokio::test]
async fn t4_fr1_raw_admission_owner_parity() {
    fr1_admission_owner_trial(true, false).await;
}
#[tokio::test]
async fn t4_fr1_wrong_declaration_keeps_legacy_fallback() {
    fr1_admission_owner_trial(false, true).await;
}

/// Preserve the literal wire suffix through Finish, before the held-handle open.
async fn fr1_directory_suffix(suffix: &str) {
    use pb::append_object_message::Payload;
    let fixture = local_harness(false);
    let object = local_object(0xf3, "fr1-suffix", 1, 0x73);
    let path = local_materialize(&fixture, &object);
    let client = fixture.start().await;
    let session = client.open().await;
    let snapshot = local_snapshot(&path);
    let spelling = format!("{}{suffix}", path.display());
    let mut messages = local_messages(&session, &object, &path);
    let Some(Payload::CanonicalLocalStart(start)) = &mut messages[0].payload else {
        unreachable!()
    };
    start.local_source_path = spelling.clone();
    let before = local_write_count(&fixture);
    let reply = local_send(&client, messages).await;
    let delta = local_write_count(&fixture) - before;
    println!("FR1 suffix={suffix:?} reply={reply:?} WRITE_delta={delta}");
    let error = reply.unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        format!(
            "cannot open local_source_path {spelling} beneath {} without following links: {}",
            fixture.config.daemon.local_source_roots[0].display(),
            std::io::Error::from_raw_os_error(libc::ENOTDIR)
        )
    );
    assert_eq!(delta, 0);
    assert_eq!(local_snapshot(&path), snapshot);
    local_assert_source(&fixture, &path, &object.bytes);
    local_append(&client, &session, &object, &path)
        .await
        .unwrap();
    local_checkpoint(&client, &session, &object).await;
    client.close(&session).await;
    client.state.shutdown_drive_pool().await.unwrap();
}
#[tokio::test]
async fn t4_fr1_terminal_slash() {
    fr1_directory_suffix("/").await;
}
#[tokio::test]
async fn t4_fr1_terminal_slash_dot() {
    fr1_directory_suffix("/.").await;
}

/// A test-only observation filter leaves real transport WRITEs untouched.
/// Structural observations cannot count as a later Y payload observation.
#[tokio::test]
async fn t3_fr1_counter_excludes_structural_observations() {
    let mut fixture = local_harness(false);
    fixture.config.tape_io.write_batch_blocks = 1;
    fixture.config.tape_io.staging_ring_buffers = 2;
    let prefix = local_object(0xf4, "fr1-counter-prefix", 2, 0x61);
    let y = local_object(0xf5, "fr1-counter-y", 17, 0x6d);
    let pp = local_materialize(&fixture, &prefix);
    let yp = local_materialize(&fixture, &y);
    let structural = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&structural);
    fixture.injection.lock().unwrap().post_write = Some(Box::new(move |cdb, bytes| {
        if !bytes.windows(64).any(|run| run.iter().all(|b| *b == 0x6d)) {
            *captured.lock().unwrap() = Some((cdb.to_vec(), bytes.to_vec()));
        }
    }));
    let client = fixture.start().await;
    let session = client.open().await;
    local_append(&client, &session, &prefix, &pp).await.unwrap();
    local_checkpoint(&client, &session, &prefix).await;
    local_close_prefix(&client, &fixture, &session).await;
    let observation = local_observe(&fixture, &y, Some(yp.clone()));
    let mut callback = fixture.injection.lock().unwrap().post_write.take().unwrap();
    let first = y.bytes[..LOCAL_BLOCK].to_vec();
    let forwarded = Arc::new(Mutex::new(0usize));
    let count = Arc::clone(&forwarded);
    fixture.injection.lock().unwrap().post_write = Some(Box::new(move |cdb, bytes| {
        let is_y = bytes.windows(64).any(|run| run.iter().all(|b| *b == 0x6d));
        if bytes == first || !is_y {
            if !is_y {
                *count.lock().unwrap() += 1;
            }
            callback(cdb, bytes);
        }
    }));
    let session = client.open().await;
    let reply = local_append(&client, &session, &y, &yp).await;
    // Replay a captured completed non-Y block through the same installed callback.
    let (cdb, bytes) = structural.lock().unwrap().take().unwrap();
    fixture
        .injection
        .lock()
        .unwrap()
        .post_write
        .as_mut()
        .unwrap()(&cdb, &bytes);
    let observed = *observation.lock().unwrap();
    let forwarded = *forwarded.lock().unwrap();
    println!("FR1 counter observed={observed:?} non_Y_forwarded={forwarded} reply={reply:?}");
    assert!(reply.is_err());
    assert!(observed.0.is_some());
    assert!(forwarded > 0);
    assert_eq!(
        observed.1, 0,
        "non-Y observations never count as later Y data"
    );
    fixture.injection.lock().unwrap().post_write = None;
    client.state.shutdown_drive_pool().await.unwrap();
}
