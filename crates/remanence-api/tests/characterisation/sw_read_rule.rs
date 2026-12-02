//! The read rule for an empty `file_id`: the read returns exactly the bytes whose SHA-256 is the
//! catalogue's recorded content hash of the object, on `ReadObjectRange` and on `ReadFile`.
//!
//! A canonical object is a finished REM-OBJECT appended as it was built, so its content hash is
//! the hash of the stored blocks; an ordinary append's content hash is the hash of its one
//! member. Every object here is appended and read through the generated RPC clients; the model
//! tape is read from the world only to compare the stored records with the built bytes.
use super::*;

const SW_STAMP: &str = "2026-12-01T00:00:00Z";
const SW_BLOCK: usize = BLOCK as usize;

struct SwMember {
    path: &'static str,
    file_id: &'static str,
    data: Vec<u8>,
}

/// A finished REM-OBJECT as a caller builds it: the bytes it appends, and what it knows of them.
struct SwObject {
    uuid: uuid::Uuid,
    caller: &'static str,
    bytes: Vec<u8>,
    members: Vec<SwMember>,
}

fn sw_pattern(len: usize, modulus: usize) -> Vec<u8> {
    (0..len)
        .map(|value| u8::try_from(value % modulus).unwrap())
        .collect()
}

/// Two members: the first spans two blocks and ends inside the second, the second is short.
fn sw_two_members() -> Vec<SwMember> {
    vec![
        SwMember {
            path: "batch/first.bin",
            file_id: "5a5a5a5a-0000-4000-8000-000000000001",
            data: sw_pattern(SW_BLOCK + 4321, 251),
        },
        SwMember {
            path: "batch/second.bin",
            file_id: "5a5a5a5a-0000-4000-8000-000000000002",
            data: sw_pattern(777, 241),
        },
    ]
}

fn sw_one_member() -> Vec<SwMember> {
    vec![SwMember {
        path: "batch/only.bin",
        file_id: "5a5a5a5a-0000-4000-8000-000000000003",
        data: sw_pattern(SW_BLOCK + 99, 239),
    }]
}

/// Build the object with the production writer at the harness's block size.
fn sw_build(uuid_byte: u8, caller: &'static str, members: Vec<SwMember>) -> SwObject {
    let uuid = uuid::Uuid::from_bytes([uuid_byte; 16]);
    let mut options = remanence_format::RemTarObjectOptions::new(
        uuid.to_string(),
        caller,
        SW_STAMP,
        "5a5a5a5a-0000-4000-8000-0000000000ff",
    );
    options.chunk_size = SW_BLOCK;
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
    SwObject {
        uuid,
        caller,
        bytes,
        members,
    }
}

/// Append the finished object as it is, with the chunked canonical start.
async fn sw_append_canonical(
    client: &Client,
    session: &pb::WriteSession,
    object: &SwObject,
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
            expected_object_id: object.uuid.as_bytes().to_vec(),
            expected_caller_object_id: object.caller.into(),
        },
    )];
    messages.extend(object.bytes.chunks(SW_BLOCK).map(|chunk| {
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

/// Open a write session, append the object as built, and close the session so the tape can be read.
async fn sw_store_canonical(client: &Client, object: &SwObject) -> pb::ObjectRecord {
    let session = client.open().await;
    let record = sw_append_canonical(client, &session, object)
        .await
        .expect("a canonical append commits");
    client.close(&session).await;
    record
}

async fn sw_catalogued(client: &Client, object: &pb::ObjectRecord) -> pb::ObjectRecord {
    pb::catalog_client::CatalogClient::new(client.channel.clone())
        .get_object(pb::GetObjectRequest {
            pool_id: String::new(),
            key: Some(pb::get_object_request::Key::ObjectId(
                object.object_id.clone(),
            )),
        })
        .await
        .unwrap()
        .into_inner()
}

/// The records of one filemark-delimited file of the model tape, as the drive holds them.
fn sw_tape_file(fixture: &Harness, tape_file_number: u64) -> Vec<Vec<u8>> {
    let world = fixture.world.lock().unwrap();
    world.tapes[BARCODE]
        .records
        .split(|record| matches!(record, Record::Filemark))
        .nth(usize::try_from(tape_file_number).unwrap())
        .expect("the tape holds the object's tape file")
        .iter()
        .map(|record| match record {
            Record::Block(block) => block.clone(),
            Record::ZeroBlock(len) => vec![0; *len as usize],
            Record::Filemark => unreachable!("files are split at filemarks"),
        })
        .collect()
}

async fn sw_open_reader(client: &Client) -> pb::ReadSession {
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

async fn sw_close_reader(client: &Client, session: pb::ReadSession) {
    client
        .reader()
        .close_read_session(pb::CloseReadSessionRequest {
            session_id: session.session_id,
            ..Default::default()
        })
        .await
        .unwrap();
}

/// What one read RPC delivered: the bytes of its chunks, and the status that ended the stream
/// when it did not end cleanly.
#[derive(Debug)]
struct SwRead {
    data: Vec<u8>,
    error: Option<tonic::Status>,
}

impl SwRead {
    fn bytes(self) -> Vec<u8> {
        assert!(self.error.is_none(), "read failed: {:?}", self.error);
        self.data
    }
}

async fn sw_drain(
    opened: Result<tonic::Response<tonic::Streaming<pb::BytesChunk>>, tonic::Status>,
) -> SwRead {
    let mut data = Vec::new();
    let mut stream = match opened {
        Ok(stream) => stream.into_inner(),
        Err(error) => {
            return SwRead {
                data,
                error: Some(error),
            }
        }
    };
    let error = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match stream.message().await {
                Ok(Some(chunk)) => data.extend(chunk.data),
                Ok(None) => break None,
                Err(error) => break Some(error),
            }
        }
    })
    .await
    .expect("the read stream ends");
    SwRead { data, error }
}

/// `ReadObjectRange` of `[start, end)`; an empty `file_id` asks for the object.
async fn sw_range(
    client: &Client,
    session: &pb::ReadSession,
    object: &pb::ObjectRecord,
    file_id: &str,
    start: u64,
    end: u64,
) -> SwRead {
    sw_drain(
        client
            .reader()
            .read_object_range(pb::ReadObjectRangeRequest {
                session_id: session.session_id.clone(),
                object_id: object.object_id.clone(),
                file_id: file_id.as_bytes().to_vec(),
                start_byte: start,
                end_byte: end,
                ..Default::default()
            })
            .await,
    )
    .await
}

/// `ReadFile`; an empty `file_id` asks for the object.
async fn sw_file(
    client: &Client,
    session: &pb::ReadSession,
    object: &pb::ObjectRecord,
    file_id: &str,
) -> SwRead {
    sw_drain(
        client
            .reader()
            .read_file(pb::ReadFileRequest {
                session_id: session.session_id.clone(),
                object_id: object.object_id.clone(),
                file_id: file_id.as_bytes().to_vec(),
                ..Default::default()
            })
            .await,
    )
    .await
}

/// T0, the measurement the read rule stands on, for one kind of tape: a canonical object of two
/// members commits; its content hash is the SHA-256 of the built bytes and equals the copy's
/// stored digest; its tape file holds the built bytes, block for block, and nothing else.
async fn sw_canonical_object_is_stored_as_built(parity: bool) {
    let fixture = Harness::new(parity);
    let client = fixture.start().await;
    let built = sw_build(0x5a, "sw-two-members", sw_two_members());
    let record = sw_store_canonical(&client, &built).await;
    assert_eq!(record.object_id, built.uuid.as_bytes().to_vec());

    // (a) The content hash is the hash of the built bytes, and so is the copy's stored digest.
    let built_sha256 = Sha256::digest(&built.bytes).to_vec();
    let catalogued = sw_catalogued(&client, &record).await;
    assert_eq!(
        catalogued.content_sha256.as_deref(),
        Some(built_sha256.as_slice()),
        "parity={parity}: the content hash is the SHA-256 of the built bytes"
    );
    assert_eq!(catalogued.copies.len(), 1, "parity={parity}");
    let copy = &catalogued.copies[0];
    let stored = copy
        .stored_digest
        .as_ref()
        .expect("the copy records a stored digest");
    assert_eq!(
        (stored.algorithm.as_str(), stored.value.as_slice()),
        ("sha256", built_sha256.as_slice()),
        "parity={parity}: the stored digest equals the content hash"
    );

    // (b) The object's tape file is the built bytes, one record per block.
    let records = sw_tape_file(&fixture, copy.tape_file_number);
    assert_eq!(
        records.len(),
        built.bytes.len() / SW_BLOCK,
        "parity={parity}: one record per block of the built object"
    );
    assert!(
        records.concat() == built.bytes,
        "parity={parity}: the tape file's records concatenate to the built bytes"
    );
    eprintln!(
        "T0 parity={parity}: built {} bytes = {} blocks of {BLOCK}; tape file {} holds {} records; \
         content hash = stored digest = sha256(built) = {}",
        built.bytes.len(),
        built.bytes.len() / SW_BLOCK,
        copy.tape_file_number,
        records.len(),
        built_sha256
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );

    // (c) An empty-file_id read of this object returns the built bytes: a range addresses the
    // stored object from the start of its tape file, and a whole read is the stored object.
    let session = sw_open_reader(&client).await;
    let ranged = sw_range(&client, &session, &record, "", 0, 4096).await;
    assert!(
        ranged.bytes() == built.bytes[..4096],
        "parity={parity}: a range addresses the stored object from the start of its tape file"
    );
    let whole = sw_range(&client, &session, &record, "", 0, 0).await;
    assert!(
        whole.bytes() == built.bytes,
        "parity={parity}: the whole read returns the stored object"
    );
    sw_close_reader(&client, session).await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn sw_t0_canonical_object_is_stored_as_built_without_parity() {
    sw_canonical_object_is_stored_as_built(false).await;
}

#[tokio::test]
async fn sw_t0_canonical_object_is_stored_as_built_under_parity() {
    sw_canonical_object_is_stored_as_built(true).await;
}

/// Flip one bit of one record of a tape file on the model tape.
fn sw_flip_stored_bit(fixture: &Harness, tape_file_number: u64, record: usize, byte: usize) {
    let mut world = fixture.world.lock().unwrap();
    let tape = world.tapes.get_mut(BARCODE).unwrap();
    let (mut file, mut in_file) = (0, 0);
    for entry in tape.records.iter_mut() {
        match entry {
            Record::Filemark => (file, in_file) = (file + 1, 0),
            Record::Block(block) if file == tape_file_number && in_file == record => {
                block[byte] ^= 0x01;
                return;
            }
            Record::Block(_) | Record::ZeroBlock(_) => in_file += 1,
        }
    }
    panic!("tape file {tape_file_number} has no data record {record}");
}

const SW_CONTENT_HASH_MISMATCH: &str =
    "read object: the bytes read do not hash to the object's content hash";
const SW_EMPTY_FILE_ID_READ_REFUSED: &str =
    "empty file_id read refused: this copy holds no bytes that hash to the object's content hash";

/// The slices T1 asks of a stored object: inside one block, across a block boundary, and to the
/// last byte.
fn sw_ranges(size: usize) -> [(usize, usize); 4] {
    [
        (0, size),
        (1000, 5000),
        (SW_BLOCK - 3, SW_BLOCK + 3),
        (size - SW_BLOCK - 7, size),
    ]
}

/// T1, case 3 for one kind of tape: an empty-`file_id` read of a canonical object returns the
/// built bytes, for an object of two members and for an object of one member.
async fn sw_canonical_object_reads_back_as_built(parity: bool) {
    let fixture = Harness::new(parity);
    let client = fixture.start().await;
    let objects = [
        sw_build(0x5a, "sw-two-members", sw_two_members()),
        sw_build(0x5b, "sw-one-member", sw_one_member()),
    ];
    let session = client.open().await;
    let mut records = Vec::new();
    for built in &objects {
        records.push(
            sw_append_canonical(&client, &session, built)
                .await
                .expect("a canonical append commits"),
        );
    }
    client.close(&session).await;

    let session = sw_open_reader(&client).await;
    for (built, record) in objects.iter().zip(&records) {
        let what = format!("parity={parity} {}", built.caller);
        for (start, end) in sw_ranges(built.bytes.len()) {
            let read = sw_range(&client, &session, record, "", start as u64, end as u64).await;
            assert!(
                read.bytes() == built.bytes[start..end],
                "{what}: range [{start}, {end}) of the stored object"
            );
        }
        let whole = sw_range(&client, &session, record, "", 0, 0).await;
        assert!(
            whole.bytes() == built.bytes,
            "{what}: ReadObjectRange (0, 0)"
        );
        let file = sw_file(&client, &session, record, "").await;
        assert!(file.bytes() == built.bytes, "{what}: ReadFile");
    }
    sw_close_reader(&client, session).await;
    client.state.shutdown_drive_pool().await.unwrap();
}

#[tokio::test]
async fn sw_t1_canonical_object_reads_back_as_built_without_parity() {
    sw_canonical_object_reads_back_as_built(false).await;
}

#[tokio::test]
async fn sw_t1_canonical_object_reads_back_as_built_under_parity() {
    sw_canonical_object_reads_back_as_built(true).await;
}

/// T4: a member of a canonical object read by its `file_id` is the member, on both RPCs.
#[tokio::test]
async fn sw_t4_member_of_a_canonical_object_reads_by_file_id() {
    for parity in [false, true] {
        let fixture = Harness::new(parity);
        let client = fixture.start().await;
        let built = sw_build(0x5a, "sw-two-members", sw_two_members());
        let record = sw_store_canonical(&client, &built).await;
        let session = sw_open_reader(&client).await;
        for member in &built.members {
            let what = format!("parity={parity} {}", member.path);
            let whole = sw_range(&client, &session, &record, member.file_id, 0, 0).await;
            assert!(
                whole.bytes() == member.data,
                "{what}: ReadObjectRange (0, 0)"
            );
            let file = sw_file(&client, &session, &record, member.file_id).await;
            assert!(file.bytes() == member.data, "{what}: ReadFile");
            let end = member.data.len() as u64;
            let tail = sw_range(&client, &session, &record, member.file_id, 100, end).await;
            assert!(tail.bytes() == member.data[100..], "{what}: a range");
        }
        sw_close_reader(&client, session).await;
        client.state.shutdown_drive_pool().await.unwrap();
    }
}

/// T2, case 3: a whole read hashes what it streams, so one changed bit of the stored object ends
/// the stream with `DATA_LOSS` on both RPCs. A range is not verified.
#[tokio::test]
async fn sw_t2_whole_read_of_a_changed_stored_object_ends_with_data_loss() {
    for parity in [false, true] {
        let fixture = Harness::new(parity);
        let client = fixture.start().await;
        let built = sw_build(0x5a, "sw-two-members", sw_two_members());
        let record = sw_store_canonical(&client, &built).await;
        let tape_file_number = sw_catalogued(&client, &record).await.copies[0].tape_file_number;
        let session = sw_open_reader(&client).await;
        let whole = sw_range(&client, &session, &record, "", 0, 0).await;
        assert!(
            whole.bytes() == built.bytes,
            "parity={parity}: the whole read succeeds before the change"
        );

        // One bit of the third record, inside the first member's data.
        let offset = 2 * SW_BLOCK + 17;
        sw_flip_stored_bit(&fixture, tape_file_number, 2, 17);
        let mut changed = built.bytes.clone();
        changed[offset] ^= 0x01;

        for (rpc, read) in [
            (
                "ReadObjectRange (0, 0)",
                sw_range(&client, &session, &record, "", 0, 0).await,
            ),
            ("ReadFile", sw_file(&client, &session, &record, "").await),
        ] {
            let what = format!("parity={parity} {rpc}");
            let error = read
                .error
                .unwrap_or_else(|| panic!("{what}: the stream must not end cleanly"));
            assert_eq!(error.code(), tonic::Code::DataLoss, "{what}: {error}");
            assert_eq!(error.message(), SW_CONTENT_HASH_MISMATCH, "{what}");
            assert!(
                error.metadata().get("remanence-retry").is_none(),
                "{what}: DATA_LOSS carries no retry metadata"
            );
        }
        let size = built.bytes.len() as u64;
        let ranged = sw_range(&client, &session, &record, "", 0, size).await;
        assert!(
            ranged.bytes() == changed,
            "parity={parity}: a range returns the stored bytes unverified"
        );
        sw_close_reader(&client, session).await;
        client.state.shutdown_drive_pool().await.unwrap();
    }
}

/// T3, case 2: an ordinary append's empty-`file_id` read is its one member, as before the rule.
#[tokio::test]
async fn sw_t3_ordinary_append_reads_back_its_payload() {
    for parity in [false, true] {
        let fixture = Harness::new(parity);
        let client = fixture.start().await;
        let payload = sw_pattern(SW_BLOCK + 555, 233);
        let session = client.open().await;
        let record = client.append(&session, "sw-ordinary", &payload).await;
        client.close(&session).await;
        assert_eq!(
            sw_catalogued(&client, &record)
                .await
                .content_sha256
                .as_deref(),
            Some(Sha256::digest(&payload).as_slice()),
            "parity={parity}: an ordinary append's content hash is its payload's"
        );

        let session = sw_open_reader(&client).await;
        let whole = sw_range(&client, &session, &record, "", 0, 0).await;
        assert!(
            whole.bytes() == payload,
            "parity={parity}: ReadObjectRange (0, 0)"
        );
        let file = sw_file(&client, &session, &record, "").await;
        assert!(file.bytes() == payload, "parity={parity}: ReadFile");
        let (start, end) = (SW_BLOCK - 5, SW_BLOCK + 500);
        let ranged = sw_range(&client, &session, &record, "", start as u64, end as u64).await;
        assert!(
            ranged.bytes() == payload[start..end],
            "parity={parity}: a range"
        );
        sw_close_reader(&client, session).await;
        client.state.shutdown_drive_pool().await.unwrap();
    }
}

/// PGL-TEST-R T6, case 4: a canonical object's stored digest differs from its planted content
/// hash, so both RPCs refuse an empty-file-id read without delivering bytes, with and without parity.
#[tokio::test]
async fn sw_t6_empty_file_id_case_4_is_refused_on_both_rpcs() {
    for parity in [false, true] {
        let fixture = Harness::new(parity);
        let client = fixture.start().await;
        let built = sw_build(0x5a, "sw-case-4", sw_two_members());
        let record = sw_store_canonical(&client, &built).await;
        let content_hash = [0x11u8; 32];
        {
            let connection = rusqlite::Connection::open(&fixture.config.index.sqlite_path).unwrap();
            connection.busy_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                connection
                    .execute(
                        "update objects set content_hash = ?1 where object_id = ?2",
                        rusqlite::params![content_hash.as_slice(), built.uuid.to_string()],
                    )
                    .unwrap(),
                1,
                "parity={parity}: plant exactly one object's content hash"
            );
        }
        assert_eq!(
            sw_catalogued(&client, &record)
                .await
                .content_sha256
                .as_deref(),
            Some(content_hash.as_slice()),
            "parity={parity}: the catalogue exposes the planted content hash"
        );

        let session = sw_open_reader(&client).await;
        for (rpc, read) in [
            (
                "ReadObjectRange (0, 0)",
                sw_range(&client, &session, &record, "", 0, 0).await,
            ),
            ("ReadFile", sw_file(&client, &session, &record, "").await),
        ] {
            let what = format!("parity={parity} {rpc}");
            let error = read
                .error
                .unwrap_or_else(|| panic!("{what}: case 4 must refuse the read"));
            assert_eq!(
                error.code(),
                tonic::Code::FailedPrecondition,
                "{what}: {error}"
            );
            assert_eq!(error.message(), SW_EMPTY_FILE_ID_READ_REFUSED, "{what}");
            assert!(read.data.is_empty(), "{what}: a refusal delivers no bytes");
        }
        sw_close_reader(&client, session).await;
        client.state.shutdown_drive_pool().await.unwrap();
    }
}
