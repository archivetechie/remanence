//! P2 regression coverage for durable endpoint keys, media evidence, and ledger
//! authority. Predecessor refusal uses the frozen released-schema fixture.
use remanence_parity::ParityConfig;
use remanence_state::{
    tape_generation, CatalogIndex, DriveKey, GenerationSource, LabelProvenance, LtoGen,
    MediaObservation, MediaReadinessOperationInput, ProvisionTapeInput, StateHandle,
    TapeIoFenceInput, TapePoolProjectionInput, TapePoolRuleConfig, TapeRecord,
};
use rusqlite::{params, Connection};
use uuid::Uuid;

fn provision(index: &mut CatalogIndex, id: u8, label: &str) {
    index
        .provision_tape(ProvisionTapeInput {
            tape_uuid: [id; 16],
            voltag: label.into(),
            block_size: 262144,
            parity: ParityConfig::None,
            force: false,
        })
        .unwrap();
}
fn pool() -> TapePoolProjectionInput {
    TapePoolProjectionInput {
        pool_id: "archive".into(),
        display_name: None,
        copy_class: None,
        content_class: None,
        created_at_utc: None,
    }
}

/// A `StateHandle` over a temporary state directory: pools `archive` and `second` and, when `rule` is set, the
/// barcode rule `AUTO` -> `rule`. The typed logs are the authority; SQLite is their projection.
struct Typed {
    root: tempfile::TempDir,
    config: std::path::PathBuf,
    handle: Option<StateHandle>,
}

fn typed_config(root: &std::path::Path, rule: Option<&str>) -> String {
    let rule = rule
        .map(|pool| format!("[[tape_pool_rules]]\nprefix = \"AUTO\"\npool_id = \"{pool}\"\n"))
        .unwrap_or_default();
    format!(
        "[daemon]\ndefault_idle_timeout_seconds = 1800\nread_only = false\nstate_dir = \"{0}\"\n\
         [[libraries]]\nserial = \"B1-LIBRARY\"\n\
         [[tape_pools]]\nid = \"archive\"\n[[tape_pools]]\nid = \"second\"\n{rule}\
         [journal]\ndir = \"{0}/journals\"\nrequire_trusted_volume = false\n\
         [audit]\ndir = \"{0}/audit\"\nfsync = true\n\
         [index]\nsqlite_path = \"{0}/index/rem-state.sqlite\"\n\
         [cache]\ntape_catalog_dir = \"{0}/cache/tapes\"\n",
        root.display()
    )
}

impl Typed {
    fn open(rule: Option<&str>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(&config, typed_config(root.path(), rule)).unwrap();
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

    /// Restarts under `rule`. With `empty_sql` the SQLite projection is deleted first, so the restart rebuilds it
    /// from the typed logs alone.
    fn reopen(&mut self, rule: Option<&str>, empty_sql: bool) {
        self.handle = None;
        std::fs::write(&self.config, typed_config(self.root.path(), rule)).unwrap();
        if empty_sql {
            std::fs::remove_dir_all(self.root.path().join("index")).unwrap();
        }
        self.handle = Some(StateHandle::open_from_config_file(&self.config).unwrap());
    }

    fn provision(&mut self, id: u8, label: &str) {
        self.state()
            .provision_tape(typed_input(id, label, 262144))
            .unwrap();
    }

    fn tape(&self, id: u8) -> TapeRecord {
        let handle = self.handle.as_ref().unwrap();
        handle.catalog().get_tape(&[id; 16]).unwrap().unwrap()
    }

    fn assignment_rows(&self) -> i64 {
        let handle = self.handle.as_ref().unwrap();
        Connection::open(&handle.paths().sqlite_path)
            .unwrap()
            .query_row("select count(*) from tape_pool_assignments", [], |r| {
                r.get(0)
            })
            .unwrap()
    }
}

fn typed_input(id: u8, label: &str, block_size: u32) -> ProvisionTapeInput {
    ProvisionTapeInput {
        tape_uuid: [id; 16],
        voltag: label.into(),
        block_size,
        parity: ParityConfig::None,
        force: false,
    }
}

#[test]
fn predecessor_geometry_and_bay_zero_rows_require_reset_without_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("legacy.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!(
        "../../../fixtures/standalone/index-v0.1.0.sql"
    ))
    .unwrap();
    db.execute("insert into tapes(tape_uuid, voltag, state, updated_at_utc, highest_protected_ordinal, total_committed_ordinals, written_extent_lba) values (?1, 'OLD001L7', 'ready', 'now', 7, 9, 42)", [[1u8;16].as_slice()]).unwrap();
    db.execute_batch("insert into media_readiness_ops(operation_id, library_serial, drive_element, phase, state, started_at_utc, updated_at_utc) values ('00000000-0000-0000-0000-000000000001', 'LIB:0', 0, 'poll', 'planned', 'now', 'now');
        insert into media_readiness_transitions(operation_id, state, at_utc) values ('00000000-0000-0000-0000-000000000001','planned','now');
        insert into sessions(session_id, session_kind, library_serial, drive_bay, state, opened_at_utc, updated_at_utc) values ('00000000-0000-0000-0000-000000000002','read','LIB:0',0,'open','now','now');
        insert into tape_files(tape_uuid, tape_file_number, kind, block_count) values (X'01010101010101010101010101010101',3,'object',23);").unwrap();
    drop(db);
    let before = std::fs::read(&path).unwrap();
    for _ in 0..2 {
        let error = remanence_state::projector::open(&path)
            .map(|catalog| catalog.write_handle())
            .unwrap_err();
        assert!(error
            .to_string()
            .contains(remanence_state::authority_layout::RESET_REQUIRED));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn clearing_bay_coordinates_clears_old_key_but_preserves_explicit_standalone_key() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("index.sqlite");
    let _index = remanence_state::projector::open(&path)
        .map(|catalog| catalog.write_handle())
        .unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute_batch("insert into drives(drive_uuid, serial, identity_source, managed, first_seen_utc, last_seen_utc, last_library_serial, last_element_address)
        values (X'01010101010101010101010101010101','drive','vpd','rem','now','now','LIB',0);").unwrap();
    let key = || {
        db.query_row("select endpoint_key from drives", [], |r| {
            r.get::<_, Option<String>>(0)
        })
        .unwrap()
    };
    assert_eq!(key(), Some(DriveKey::new("LIB", 0).encode()));
    db.execute_batch("update drives set last_library_serial = null, last_element_address = null;")
        .unwrap();
    assert_eq!(key(), None);
    db.execute_batch("update drives set last_library_serial = 'LIB', last_element_address = 1;")
        .unwrap();
    assert_eq!(key(), Some(DriveKey::new("LIB", 1).encode()));
    let standalone = DriveKey::Standalone {
        drive_serial: "drive".into(),
    }
    .encode();
    db.execute("update drives set last_library_serial = null, last_element_address = null, endpoint_key = ?1", [&standalone]).unwrap();
    assert_eq!(key(), Some(standalone));
}

#[test]
fn rebuild_preserves_recorded_generation_without_a_label_or_assignment() {
    let mut typed = Typed::open(None);
    typed.provision(1, "OLD001L7");
    typed.provision(2, "OLD002L7");
    let error = typed
        .state()
        .set_tape_generation(
            [1; 16],
            MediaObservation {
                generation: LtoGen::Lto8,
                source: GenerationSource::Operator,
            },
        )
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("CapacityIncreaseRequiresMeasurement"));
    assert_eq!(
        tape_generation(&typed.tape(1)),
        Some((LtoGen::Lto7, GenerationSource::Label))
    );
    typed
        .state()
        .set_tape_generation(
            [1; 16],
            MediaObservation {
                generation: LtoGen::Lto6,
                source: GenerationSource::Operator,
            },
        )
        .unwrap();
    typed
        .state()
        .rebind_tape_label([2; 16], "OLD001L7", [1; 16])
        .unwrap();
    for empty_sql in [false, true] {
        if empty_sql {
            typed.reopen(None, true);
        } else {
            typed.state().rebuild_projection_from_tape_logs().unwrap();
        }
        let tape = typed.tape(1);
        assert_eq!((tape.voltag.as_deref(), tape.voltag_source), (None, None));
        assert_eq!(tape.pool_id, None);
        assert_eq!(
            tape_generation(&tape),
            Some((LtoGen::Lto6, GenerationSource::Operator))
        );
    }
}

#[test]
fn invalid_legacy_geometry_rolls_back_the_entire_migration() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("legacy.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!(
        "../../../fixtures/standalone/index-v0.1.0.sql"
    ))
    .unwrap();
    db.execute("insert into tapes(tape_uuid, state, updated_at_utc, total_committed_ordinals) values (?1, 'ready','now',-1)",[[2u8;16].as_slice()]).unwrap();
    assert!(remanence_state::projector::open(&path)
        .map(|catalog| catalog.write_handle())
        .is_err());
    assert_eq!(
        db.query_row("pragma user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        16
    );
    assert_eq!(
        db.query_row("select total_committed_ordinals from tapes", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        -1
    );
    assert_eq!(
        db.query_row(
            "select count(*) from sqlite_master where name like 'p2_%'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn standalone_readiness_and_fence_round_trip_without_library_coordinates() {
    let mut index = remanence_state::projector::open(":memory:")
        .map(|catalog| catalog.write_handle())
        .unwrap();
    let endpoint = DriveKey::Standalone {
        drive_serial: "LIB:0\"/drive".into(),
    };
    assert_ne!(
        endpoint.encode(),
        DriveKey::new("LIB:0\"/drive", 0).encode()
    );
    assert_eq!(DriveKey::decode(&endpoint.encode()).unwrap(), endpoint);
    let row = index
        .record_media_readiness_operation(MediaReadinessOperationInput {
            operation_id: Uuid::new_v4(),
            run_id: None,
            endpoint: endpoint.clone(),
            changer_sg: None,
            drive_sg: Some("/dev/sg1".into()),
            drive_serial: Some("LIB:0\"/drive".into()),
            barcode: None,
            source_slot: None,
            media_generation: None,
            media_family: None,
            phase: "poll".into(),
            state: "planned".into(),
            dirty_scope: Some("drive+tape".into()),
            deadline_at_utc: None,
            evidence_path: None,
        })
        .unwrap();
    assert_eq!(row.endpoint, endpoint);
    assert_eq!((row.library_serial, row.drive_element), (None, None));
    assert_eq!(
        index
            .media_readiness_admission_conflicts(&endpoint, None, None, false)
            .unwrap()
            .len(),
        1
    );
    assert!(index
        .media_readiness_admission_conflicts(&DriveKey::new("LIB:0\"/drive", 0), None, None, false)
        .unwrap()
        .is_empty());
    let fence = index
        .record_tape_io_fence_at_endpoint(
            TapeIoFenceInput {
                tape_uuid: [1; 16],
                barcode: None,
                reason: "uncertain_write".into(),
                evidence_json: None,
            },
            Some(&endpoint),
        )
        .unwrap();
    assert_eq!(fence.endpoint, Some(endpoint));
}

#[test]
fn explicit_unassignment_and_same_pool_takeover_survive_rules() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("index.sqlite");
    let mut index = remanence_state::projector::open(&path)
        .map(|catalog| catalog.write_handle())
        .unwrap();
    provision(&mut index, 1, "AUTO01L7");
    let rules = [TapePoolRuleConfig {
        pool_id: "archive".into(),
        prefix: "AUTO".into(),
    }];
    index
        .reconcile_tape_pool_projection_from_rules(&[pool()], &rules)
        .unwrap();
    let before = index
        .get_tape_assignment_snapshot(&[1; 16])
        .unwrap()
        .unwrap();
    let manual = index
        .compare_and_set_tape_pool_assignment(
            [1; 16],
            before.assignment_generation,
            Some("archive"),
        )
        .unwrap();
    assert_eq!(
        manual.assignment_generation,
        before.assignment_generation + 1
    );
    index
        .reconcile_tape_pool_projection_from_rules(&[pool()], &[])
        .unwrap();
    assert_eq!(
        index
            .get_tape_assignment_snapshot(&[1; 16])
            .unwrap()
            .unwrap(),
        manual
    );
    let cleared = index
        .compare_and_set_tape_pool_assignment([1; 16], manual.assignment_generation, None)
        .unwrap();
    index
        .reconcile_tape_pool_projection_from_rules(&[pool()], &rules)
        .unwrap();
    assert_eq!(
        index
            .get_tape_assignment_snapshot(&[1; 16])
            .unwrap()
            .unwrap(),
        cleared
    );
    assert!(index
        .compare_and_set_tape_pool_assignment(
            [1; 16],
            manual.assignment_generation,
            Some("archive")
        )
        .is_err());
    let db = Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("select count(*) from tape_pool_assignments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        3
    );
    db.execute(
        "update tapes set state = 'sealed' where tape_uuid = ?1",
        params![[1u8; 16].as_slice()],
    )
    .unwrap();
    index
        .reconcile_tape_pool_projection_from_rules(&[pool()], &rules)
        .unwrap();
    assert_eq!(
        index
            .get_tape_assignment_snapshot(&[1; 16])
            .unwrap()
            .unwrap(),
        cleared
    );
}

#[test]
fn observed_generation_is_independent_of_label_and_operator_reuse_needs_rebind() {
    let mut index = remanence_state::projector::open(":memory:")
        .map(|catalog| catalog.write_handle())
        .unwrap();
    let observation = MediaObservation {
        generation: LtoGen::Lto7,
        source: GenerationSource::Measured,
    };
    let input = ProvisionTapeInput {
        tape_uuid: [1; 16],
        voltag: "PEN001L9".into(),
        block_size: 262144,
        parity: ParityConfig::None,
        force: false,
    };
    index
        .provision_tape_with_media(input.clone(), LabelProvenance::Operator, Some(observation))
        .unwrap();
    // A legacy idempotent init hint must not overwrite measured capacity.
    index.provision_tape(input.clone()).unwrap();
    assert_eq!(
        tape_generation(&index.get_tape(&[1; 16]).unwrap().unwrap()),
        Some((LtoGen::Lto7, GenerationSource::Measured))
    );
    let mut reused = input;
    reused.tape_uuid = [2; 16];
    reused.force = true;
    assert!(index
        .provision_tape_with_media(reused, LabelProvenance::Operator, Some(observation))
        .is_err());
    let hint = MediaObservation::label_hint("PEN001L9");
    assert!(MediaObservation::measured(LtoGen::Lto7, hint, false).is_err());
    assert_eq!(
        MediaObservation::measured(LtoGen::Lto7, hint, true).unwrap(),
        observation
    );
}

fn audit(
    sequence: u64,
    event: remanence_state::AuditEvent,
    id: u8,
    detail: &[(&str, ciborium::value::Value)],
) -> remanence_state::AuditRecord {
    remanence_state::AuditRecord {
        schema_version: 1,
        record_uuid: Uuid::from_u128(sequence as u128),
        sequence,
        timestamp_utc: "2026-10-15T00:00:00Z".into(),
        host_id: "test".into(),
        process_id: 1,
        software_build: None,
        actor: remanence_state::AuditActor::User("tester".into()),
        source_layer: remanence_state::SourceLayer::Layer4,
        operation_id: None,
        session_id: None,
        idempotency_key: None,
        event,
        subject: remanence_state::AuditSubject {
            kind: "tape".into(),
            id: Some(Uuid::from_bytes([id; 16]).simple().to_string()),
        },
        detail: detail
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect(),
    }
}
fn assignment(sequence: u64, pool: Option<&str>) -> remanence_state::AuditRecord {
    use ciborium::value::Value;
    audit(
        sequence,
        remanence_state::AuditEvent::TapePoolAssigned,
        1,
        &[
            (
                "pool_id",
                pool.map(|p| Value::Text(p.into())).unwrap_or(Value::Null),
            ),
            ("assignment_source", Value::Text("operator".into())),
            ("assignment_generation", Value::Integer(sequence.into())),
        ],
    )
}

#[test]
fn assignment_replay_preserves_order_null_intent_and_projection_generation() {
    let mut typed = Typed::open(Some("archive"));
    typed.provision(1, "AUTO01L7");
    let initial = typed.tape(1);
    assert_eq!(initial.pool_id.as_deref(), Some("archive"));
    assert_eq!(initial.assignment_generation, 1);
    for (generation, pool) in [(1, Some("archive")), (2, Some("second")), (3, None)] {
        let assigned = typed
            .state()
            .assign_tape_pool([1; 16], generation, pool)
            .unwrap();
        assert_eq!(assigned.pool_id.as_deref(), pool);
        assert_eq!(assigned.assignment_generation, generation + 1);
        if pool == Some("second") {
            for _ in 0..2 {
                typed.reopen(Some("archive"), false);
                let tape = typed.tape(1);
                assert_eq!(tape.pool_id.as_deref(), Some("second"));
                assert_eq!(tape.assignment_generation, 3);
                assert_eq!(typed.assignment_rows(), 2);
            }
        }
    }
    let error = typed
        .state()
        .assign_tape_pool([1; 16], 1, Some("second"))
        .unwrap_err();
    assert!(error.to_string().contains("GenerationMismatch"));
    let assert_unassigned = |typed: &Typed| {
        let tape = typed.tape(1);
        assert_eq!(tape.pool_id, None);
        assert_eq!(tape.assignment_generation, 4);
        assert_eq!(typed.assignment_rows(), 3);
    };
    assert_unassigned(&typed);
    typed.state().rebuild_projection_from_tape_logs().unwrap();
    typed
        .state()
        .record_rule_tape_pool_assignment([1; 16])
        .unwrap();
    assert_unassigned(&typed);
    typed.reopen(Some("archive"), false);
    assert_unassigned(&typed);
    typed.reopen(Some("archive"), true);
    assert_unassigned(&typed);
}

#[test]
fn historical_library_init_assignment_remains_rule_derived() {
    use ciborium::value::Value;
    let mut index = remanence_state::projector::open(":memory:")
        .map(|catalog| catalog.write_handle())
        .unwrap();
    provision(&mut index, 1, "AUTO01L7");
    index.upsert_tape_pool_projection(pool()).unwrap();
    let events = [
        audit(
            1,
            remanence_state::AuditEvent::TapeProvisioned,
            1,
            &[
                ("voltag", Value::Text("AUTO01L7".into())),
                ("pool_id", Value::Text("archive".into())),
            ],
        ),
        audit(
            2,
            remanence_state::AuditEvent::TapePoolAssigned,
            1,
            &[("pool_id", Value::Text("archive".into()))],
        ),
    ];
    index.replay_audit_records(&events).unwrap();
    index
        .reconcile_tape_pool_projection_from_rules(&[pool()], &[])
        .unwrap();
    index.replay_audit_records(&events).unwrap();
    assert_eq!(index.get_tape(&[1; 16]).unwrap().unwrap().pool_id, None);
}

#[test]
fn provision_rebind_replay_and_rebuild_keep_final_label_binding() {
    let mut typed = Typed::open(None);
    typed
        .state()
        .provision_tape_with_media(
            typed_input(1, "PEN001L9", 262144),
            LabelProvenance::Operator,
            Some(MediaObservation {
                generation: LtoGen::Lto7,
                source: GenerationSource::Measured,
            }),
        )
        .unwrap();
    typed.provision(2, "PEN002L9");
    let error = typed
        .state()
        .rebind_tape_label([2; 16], "PEN001L9", [3; 16])
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("prior holder has no Reprovision authority"));
    typed
        .state()
        .rebind_tape_label([2; 16], "PEN001L9", [1; 16])
        .unwrap();
    let assert_binding = |typed: &Typed| {
        let old = typed.tape(1);
        assert_eq!((old.voltag, old.voltag_source), (None, None));
        let new = typed.tape(2);
        assert_eq!(new.voltag.as_deref(), Some("PEN001L9"));
        assert_eq!(new.voltag_source, Some(LabelProvenance::Operator));
    };
    assert_binding(&typed);
    // Retrying the original provisioning after a rebind must preserve the new holder.
    typed
        .state()
        .provision_tape_with_media(
            typed_input(1, "PEN001L9", 262144),
            LabelProvenance::Operator,
            Some(MediaObservation {
                generation: LtoGen::Lto7,
                source: GenerationSource::Measured,
            }),
        )
        .unwrap();
    assert_binding(&typed);
    for _ in 0..2 {
        typed.state().rebuild_projection_from_tape_logs().unwrap();
        assert_binding(&typed);
    }
    typed.reopen(None, true);
    assert_binding(&typed);
    assert_eq!(
        typed
            .state()
            .catalog()
            .get_tape_by_voltag("PEN001L9")
            .unwrap()
            .unwrap()
            .tape_uuid,
        vec![2; 16]
    );
    assert!(typed
        .state()
        .catalog()
        .get_tape_by_voltag("PEN002L9")
        .unwrap()
        .is_none());
}

#[test]
fn readiness_uses_recorded_generation_and_only_hints_before_row_creation() {
    let mut index = remanence_state::projector::open(":memory:")
        .map(|catalog| catalog.write_handle())
        .unwrap();
    assert_eq!(
        index.readiness_media_observation(Some("CAP001L9")).unwrap(),
        MediaObservation::label_hint("CAP001L9")
    );
    provision(&mut index, 1, "CAP001L9");
    let measured = MediaObservation {
        generation: LtoGen::Lto7,
        source: GenerationSource::Measured,
    };
    index.set_tape_generation([1; 16], measured).unwrap();
    assert_eq!(
        index.readiness_media_observation(Some("CAP001L9")).unwrap(),
        Some(measured)
    );
    provision(&mut index, 2, "handwritten");
    assert_eq!(
        index
            .readiness_media_observation(Some("handwritten"))
            .unwrap(),
        None
    );
}

fn readiness(index: &mut CatalogIndex, endpoint: DriveKey, label: &str, scope: Option<&str>) {
    index
        .record_media_readiness_operation(MediaReadinessOperationInput {
            operation_id: Uuid::new_v4(),
            run_id: None,
            endpoint,
            changer_sg: None,
            drive_sg: None,
            drive_serial: None,
            barcode: Some(label.into()),
            source_slot: None,
            media_generation: None,
            media_family: None,
            phase: "poll".into(),
            state: "planned".into(),
            dirty_scope: scope.map(str::to_string),
            deadline_at_utc: None,
            evidence_path: None,
        })
        .unwrap();
}
#[test]
fn endpoint_admission_preserves_cartridge_robotics_and_unknown_scope_guards() {
    let mut index = remanence_state::projector::open(":memory:")
        .map(|catalog| catalog.write_handle())
        .unwrap();
    readiness(
        &mut index,
        DriveKey::new("LIB", 1),
        "TAPE1",
        Some("drive+tape"),
    );
    let second = DriveKey::new("LIB", 2);
    assert_eq!(
        index
            .media_readiness_admission_conflicts(&second, None, Some("TAPE1"), false)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        index
            .media_readiness_admission_conflicts(&second, None, None, true)
            .unwrap()
            .len(),
        1
    );
    assert!(index
        .media_readiness_admission_conflicts(&second, None, None, false)
        .unwrap()
        .is_empty());
    readiness(&mut index, DriveKey::new("LIB", 3), "TAPE3", None);
    assert_eq!(
        index
            .media_readiness_admission_conflicts(&second, None, None, false)
            .unwrap()
            .len(),
        1
    );
    let standalone = DriveKey::Standalone {
        drive_serial: "drive".into(),
    };
    assert_eq!(
        index
            .media_readiness_admission_conflicts(&standalone, None, Some("TAPE1"), false)
            .unwrap()
            .len(),
        1
    );
    assert!(index
        .media_readiness_admission_conflicts(&standalone, None, None, false)
        .unwrap()
        .is_empty());
    readiness(&mut index, standalone.clone(), "LOADED", Some("unknown"));
    assert_eq!(
        index
            .media_readiness_admission_conflicts(&standalone, None, None, false)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn predecessor_terminal_assignment_requires_reset_without_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("legacy.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!(
        "../../../fixtures/standalone/index-v0.1.0.sql"
    ))
    .unwrap();
    db.execute_batch(
        "alter table tapes add column assignment_generation integer not null default 0;
        insert into tape_pools(pool_id,created_at_utc) values('archive','now');
        insert into tapes(tape_uuid,voltag,pool_id,state,updated_at_utc,assignment_generation)
        values(X'01010101010101010101010101010101','TERM01L7','archive','sealed','now',17);",
    )
    .unwrap();
    drop(db);
    let before = std::fs::read(&path).unwrap();
    for _ in 0..2 {
        let error = remanence_state::projector::open(&path)
            .map(|catalog| catalog.write_handle())
            .unwrap_err();
        assert!(error
            .to_string()
            .contains(remanence_state::authority_layout::RESET_REQUIRED));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn failed_assignment_replay_rolls_back_event_cursor_and_projection() {
    let mut typed = Typed::open(None);
    typed.provision(1, "CAP001L7");
    let db = Connection::open(&typed.state().paths().sqlite_path).unwrap();
    db.execute_batch("create trigger crash before insert on library_projection_records begin select raise(abort,'crash cut'); end;").unwrap();
    let error = typed
        .state()
        .assign_tape_pool([1; 16], 1, Some("archive"))
        .unwrap_err();
    assert!(error.to_string().contains("crash cut"));
    let tape = typed.tape(1);
    assert_eq!(tape.pool_id, None);
    assert_eq!(tape.assignment_generation, 1);
    assert_eq!(typed.assignment_rows(), 0);
    db.execute_batch("drop trigger crash").unwrap();
    drop(db);
    typed.reopen(None, false);
    for rebuild in [false, true] {
        if rebuild {
            typed.state().rebuild_projection_from_tape_logs().unwrap();
        }
        let tape = typed.tape(1);
        assert_eq!(tape.pool_id.as_deref(), Some("archive"));
        assert_eq!(tape.assignment_generation, 2);
        assert_eq!(typed.assignment_rows(), 1);
    }
}

/// A restart's rule pass records a changed or cleared rule for a blank tape, and the typed logs keep it.
#[test]
fn rule_clear_or_change_survives_repeated_replay_and_rebuild() {
    for target in [None, Some("second")] {
        let mut typed = Typed::open(Some("archive"));
        typed.provision(1, "AUTO01L7");
        assert_eq!(typed.tape(1).pool_id.as_deref(), Some("archive"));
        typed.reopen(target, false);
        let assert_rule = |typed: &Typed| {
            let tape = typed.tape(1);
            assert_eq!(tape.pool_id.as_deref(), target);
            assert_eq!(tape.assignment_generation, 2);
            assert_eq!(typed.assignment_rows(), 1);
        };
        assert_rule(&typed);
        for _ in 0..2 {
            typed.state().rebuild_projection_from_tape_logs().unwrap();
            assert_rule(&typed);
        }
        typed.reopen(target, true);
        assert_rule(&typed);
        let cleared = typed.state().assign_tape_pool([1; 16], 2, None).unwrap();
        assert_eq!(cleared.pool_id, None);
        assert_eq!(cleared.assignment_generation, 3);
        let tape = typed.tape(1);
        assert_eq!(tape.pool_id, None);
        assert_eq!(tape.assignment_generation, 3);
        assert_eq!(typed.assignment_rows(), 2);
    }
}

/// A released UUID is not provisioned again: a second `Reprovision` of a live tape is refused
/// (`ConflictingDuplicate`) for either geometry, and nothing changes.
#[test]
fn reprovision_of_a_released_uuid_is_refused_and_changes_nothing() {
    for block_size in [262144, 524288] {
        let mut typed = Typed::open(None);
        typed.provision(1, "PEN001L9");
        typed.provision(2, "PEN002L9");
        typed
            .state()
            .rebind_tape_label([2; 16], "PEN001L9", [1; 16])
            .unwrap();
        let released = typed.tape(1);
        assert_eq!((released.voltag, released.voltag_source), (None, None));
        let error = typed
            .state()
            .provision_tape_with_media(
                typed_input(1, "replacement", block_size),
                LabelProvenance::Operator,
                Some(MediaObservation {
                    generation: LtoGen::Lto7,
                    source: GenerationSource::Measured,
                }),
            )
            .unwrap_err();
        assert!(error.to_string().contains("ConflictingDuplicate"));
        let released = typed.tape(1);
        assert_eq!(
            (released.voltag.as_deref(), released.voltag_source),
            (None, None)
        );
        assert_eq!(released.block_size, Some(262144));
        assert_eq!(
            tape_generation(&released),
            Some((LtoGen::Lto9, GenerationSource::Label))
        );
        assert_eq!(typed.tape(2).voltag.as_deref(), Some("PEN001L9"));
    }
}

/// Audit generations are transition identities, not audit sequence numbers.
#[test]
fn assignment_replay_reconstructs_recorded_generations_across_unaudited_changes() {
    use ciborium::value::Value;
    let mut index = remanence_state::projector::open(":memory:")
        .map(|catalog| catalog.write_handle())
        .unwrap();
    provision(&mut index, 1, "AUTO01L7");
    index.upsert_tape_pool_projection(pool()).unwrap();
    let mut assigned = assignment(20, Some("archive"));
    assigned
        .detail
        .insert("assignment_generation".into(), Value::Integer(5.into()));
    let mut cleared = assignment(30, None);
    cleared
        .detail
        .insert("assignment_generation".into(), Value::Integer(9.into()));
    let events = [assigned, cleared];
    index.replay_audit_records(&events).unwrap();
    let expected = index
        .get_tape_assignment_snapshot(&[1; 16])
        .unwrap()
        .unwrap();
    assert_eq!(expected.pool_id, None);
    assert_eq!(expected.assignment_generation, 9);
    for _ in 0..2 {
        index.replay_audit_records(&events).unwrap();
        index
            .rebuild_from_authoritative_sources(&events, &[])
            .unwrap();
        assert_eq!(
            index
                .get_tape_assignment_snapshot(&[1; 16])
                .unwrap()
                .unwrap(),
            expected
        );
    }
}
