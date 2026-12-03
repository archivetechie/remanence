//! Operations, sessions and idempotency keys projected from the typed library log: live, after a typed rebuild,
//! and after a restart over an empty SQLite projection.
use remanence_parity::ParityConfig;
use remanence_state::library_log as lib;
use remanence_state::library_runtime::{LibraryRuntime, RuntimeError};
use remanence_state::{DriveKey, ProvisionTapeInput, StateHandle};
use rusqlite::Connection;
use std::ops::ControlFlow;
use uuid::Uuid;

/// A `StateHandle` over a temporary state directory with library `LIB001`.
struct Typed {
    root: tempfile::TempDir,
    config: std::path::PathBuf,
    handle: Option<StateHandle>,
}

impl Typed {
    fn open() -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "[daemon]\ndefault_idle_timeout_seconds = 1800\nread_only = false\nstate_dir = \"{0}\"\n\
                 [[libraries]]\nserial = \"LIB001\"\n[[tape_pools]]\nid = \"archive\"\n\
                 [journal]\ndir = \"{0}/journals\"\nrequire_trusted_volume = false\n\
                 [audit]\ndir = \"{0}/audit\"\nfsync = true\n\
                 [index]\nsqlite_path = \"{0}/index/rem-state.sqlite\"\n\
                 [cache]\ntape_catalog_dir = \"{0}/cache/tapes\"\n",
                root.path().display()
            ),
        )
        .unwrap();
        let handle = StateHandle::open_from_config_file(&config).unwrap();
        Self {
            root,
            config,
            handle: Some(handle),
        }
    }

    fn state(&mut self) -> &mut StateHandle {
        self.handle.as_mut().unwrap()
    }

    /// Step 0 is the live projection; step 1 a typed rebuild; step 2 a restart over an empty SQLite projection.
    fn step(&mut self, step: u8) {
        match step {
            1 => {
                // A typed rebuild replays the library log; it consumes no audit record.
                let report = self.state().rebuild_projection_from_tape_logs().unwrap();
                assert_eq!(report.audit_records_replayed, 0);
            }
            2 => {
                self.handle = None;
                std::fs::remove_dir_all(self.root.path().join("index")).unwrap();
                self.handle = Some(StateHandle::open_from_config_file(&self.config).unwrap());
            }
            _ => {}
        }
    }

    fn sql<T>(
        &mut self,
        query: &str,
        row: impl FnOnce(&rusqlite::Row) -> rusqlite::Result<T>,
    ) -> T {
        Connection::open(&self.state().paths().sqlite_path)
            .unwrap()
            .query_row(query, [], row)
            .unwrap()
    }
}

/// The projection writes RFC 3339 with trailing subsecond zeros dropped, so times are compared parsed, not as text.
fn utc(text: &str) -> time::OffsetDateTime {
    time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).unwrap()
}

/// Read verified envelope values independently of the SQLite projection.
fn history(runtime: &LibraryRuntime) -> Vec<lib::HistoryHead> {
    let mut records = Vec::new();
    let end = runtime
        .history(&mut |entry| {
            records.push(entry.head().clone());
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(end, lib::HistoryEnd::Clean);
    records
}

/// RFC 3339 storage retains nanoseconds, trimming only trailing zeros.
fn operation_timestamp(
    records: &[lib::HistoryHead],
    operation: lib::Id,
    event: &str,
) -> time::OffsetDateTime {
    let record = records
        .iter()
        .find(|head| head.operation_id == Some(operation) && head.event_kind == event)
        .expect("the minted operation has the requested source event");
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(record.timestamp_unix_ns)).unwrap()
}

fn accepted(key: Option<Uuid>, fingerprint: u8, subject: Option<&str>) -> lib::Accepted {
    lib::Accepted {
        actor_fingerprint: "user:alice".into(),
        idempotency_key: key.map(|key| *key.as_bytes()),
        request_fingerprint: [fingerprint; 32],
        subject: subject.map(Into::into),
    }
}

#[test]
fn request_received_projects_queued_operation() {
    let mut typed = Typed::open();
    let key = Uuid::from_u128(0xCCDD);
    let runtime = typed.state().library_runtime();
    let (operation, _) = runtime
        .accept_operation(
            lib::OperationKind::CleanDrive,
            accepted(Some(key), 1, None),
            lib::AuditActor::System,
        )
        .unwrap();
    let accepted_at =
        operation_timestamp(&history(&runtime), operation, "OperationRecorded.Accepted");
    drop(runtime);
    let operation = Uuid::from_bytes(operation);
    for step in 0..3 {
        typed.step(step);
        let row = typed
            .state()
            .catalog()
            .get_operation(&operation.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(row.operation_kind, "clean_drive");
        assert_eq!(row.state, "queued");
        assert_eq!(utc(&row.started_at_utc), accepted_at);
        assert_eq!(utc(&row.updated_at_utc), accepted_at);
        let open = typed.state().catalog().non_terminal_operations().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].operation_id, operation);
        assert_eq!(open[0].idempotency_key, Some(key));
    }
}

#[test]
fn operation_failure_summary_survives_durable_projection() {
    let mut typed = Typed::open();
    let runtime = typed.state().library_runtime();
    let (operation, _) = runtime
        .accept_operation(
            lib::OperationKind::CleanDrive,
            accepted(None, 3, None),
            lib::AuditActor::System,
        )
        .unwrap();
    runtime
        .record_operation_event(
            operation,
            lib::OperationKind::CleanDrive,
            lib::OperationEvent::Failed(lib::Failed {
                retry: None,
                refusal_code: None,
                summary: "no eligible cleaning cartridge: CLNU01L9 is expired".into(),
            }),
            lib::AuditActor::System,
        )
        .unwrap();
    drop(runtime);
    for step in 0..3 {
        typed.step(step);
        let row = typed
            .state()
            .catalog()
            .get_operation(&Uuid::from_bytes(operation).to_string())
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "failed");
        assert_eq!(
            row.error_summary.as_deref(),
            Some("no eligible cleaning cartridge: CLNU01L9 is expired")
        );
    }
}

#[test]
fn typed_rebuild_projects_operations_sessions_and_idempotency() {
    let mut typed = Typed::open();
    let key = Uuid::from_u128(0xCC);
    let tape = [7; 16];
    let session = [0xBB; 16];
    // A session names a tape the library log knows.
    typed
        .state()
        .provision_tape(ProvisionTapeInput {
            tape_uuid: tape,
            voltag: "SES007L9".into(),
            block_size: 262144,
            parity: ParityConfig::None,
            force: false,
        })
        .unwrap();
    let runtime = typed.state().library_runtime();
    let endpoint = DriveKey::new("LIB001", 3);
    let observe = |event| {
        runtime
            .observe_session(
                session,
                lib::SessionKind::Read,
                Some(&endpoint),
                Some(tape),
                event,
                None,
                lib::AuditActor::System,
                (None, None),
            )
            .unwrap()
    };
    observe(lib::SessionEvent::Opened);
    let (operation, _) = runtime
        .accept_operation(
            lib::OperationKind::CleanDrive,
            accepted(Some(key), 1, Some("drive:LIB001:3")),
            lib::AuditActor::System,
        )
        .unwrap();
    for event in [
        lib::OperationEvent::Started(lib::Unit),
        lib::OperationEvent::Finished(lib::Response {
            response_fingerprint: Some([5; 32]),
        }),
    ] {
        runtime
            .record_operation_event(
                operation,
                lib::OperationKind::CleanDrive,
                event,
                lib::AuditActor::System,
            )
            .unwrap();
    }
    observe(lib::SessionEvent::Closed);
    let records = history(&runtime);
    let accepted_at = operation_timestamp(&records, operation, "OperationRecorded.Accepted");
    let finished_at = operation_timestamp(&records, operation, "OperationRecorded.Finished");
    drop(runtime);
    let operation = Uuid::from_bytes(operation).to_string();
    for step in 0..3 {
        typed.step(step);
        let operations = typed.state().catalog().list_operations().unwrap();
        assert_eq!(operations.len(), 1);
        let row = &operations[0];
        assert_eq!(row.operation_id, operation);
        assert_eq!(row.operation_kind, "clean_drive");
        assert_eq!(row.state, "finished");
        // The typed operation record carries no session (`projector/apply.rs` projects it as `None`); the subject is
        // the accepted one.
        assert_eq!(row.session_id, None);
        assert_eq!(row.subject.as_deref(), Some("drive:LIB001:3"));
        assert_eq!(
            utc(&row.started_at_utc),
            accepted_at,
            "started_at must match the Accepted envelope at step {step}"
        );
        assert_eq!(
            utc(&row.updated_at_utc),
            finished_at,
            "updated_at must match the Finished envelope at step {step}"
        );
        assert_eq!(
            typed
                .state()
                .catalog()
                .get_operation(&operation)
                .unwrap()
                .as_ref(),
            Some(row)
        );
        for table in ["sessions", "idempotency_keys"] {
            let count: i64 = typed.sql(&format!("select count(*) from {table}"), |r| r.get(0));
            assert_eq!(count, 1, "{table}");
        }
        let session_row = typed.sql(
            "select session_kind, tape_uuid, library_serial, drive_bay, state from sessions",
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        );
        assert_eq!(
            session_row,
            (
                "read".to_string(),
                tape.to_vec(),
                "LIB001".to_string(),
                3,
                "closed".to_string()
            )
        );
        let key_row = typed.sql(
            "select actor_fingerprint, request_fingerprint, operation_id, terminal_state, response_fingerprint \
             from idempotency_keys",
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Vec<u8>>(4)?,
                ))
            },
        );
        assert_eq!(
            key_row,
            (
                "user:alice".to_string(),
                vec![1; 32],
                operation.clone(),
                "finished".to_string(),
                vec![5; 32]
            )
        );
    }
}

#[test]
fn idempotency_request_conflict_is_refused() {
    let mut typed = Typed::open();
    let key = Uuid::from_u128(0xCC);
    let runtime = typed.state().library_runtime();
    let (first, _) = runtime
        .accept_operation(
            lib::OperationKind::CleanDrive,
            accepted(Some(key), 1, None),
            lib::AuditActor::System,
        )
        .unwrap();
    // The same key with another request is refused, and nothing is recorded.
    let before_sequence = history(&runtime).last().unwrap().sequence;
    let refused = runtime
        .accept_operation(
            lib::OperationKind::CleanDrive,
            accepted(Some(key), 2, None),
            lib::AuditActor::System,
        )
        .unwrap_err();
    let after_sequence = history(&runtime).last().unwrap().sequence;
    assert_eq!(
        after_sequence, before_sequence,
        "a refused request must not append a library record"
    );
    assert!(
        matches!(
            &refused,
            RuntimeError::Authority(lib::AuthorityError::Store(lib::store::StoreError::Fold(
                lib::FoldError::ConflictingDuplicate
            )))
        ),
        "{refused}"
    );
    // The same key with the same request returns the first operation.
    let (again, _) = runtime
        .accept_operation(
            lib::OperationKind::CleanDrive,
            accepted(Some(key), 1, None),
            lib::AuditActor::System,
        )
        .unwrap();
    assert_eq!(again, first);
    drop(runtime);
    assert_eq!(typed.state().catalog().list_operations().unwrap().len(), 1);
}
