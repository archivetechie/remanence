//! Tape rows projected from typed sources (the library log and each tape's log): live, after a typed rebuild, and
//! after a restart over an empty SQLite projection.
#[path = "support/tape_log_stream.rs"]
#[allow(dead_code)]
mod stream;

use remanence_parity::ParityConfig;
use remanence_state::authority::{AuthorityFinalization, TapeAuthorityView, TapeAuthorityWriter};
use remanence_state::tape_log::authority::AuthoritySnapshot;
use remanence_state::{
    ProvisionTapeInput, RetireTapeInput, StateHandle, TapeAuthority, TapeRecord,
    TerminalFinalizationOutcome, TerminalFinalizationProgress, TerminalFinalizationProjectionInput,
    TerminalFinalizationTrigger,
};
use rusqlite::Connection;
use uuid::Uuid;

/// A `StateHandle` over a temporary state directory: library `LIB001`, pools `archive` and `camera.copy-a`.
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
                 [[libraries]]\nserial = \"LIB001\"\n\
                 [[tape_pools]]\nid = \"archive\"\n[[tape_pools]]\nid = \"camera.copy-a\"\n\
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

    /// Step 0 is the live projection; step 1 a typed rebuild, whose report it returns; step 2 a restart over an
    /// empty SQLite projection.
    fn step(&mut self, step: u8) -> Option<remanence_state::RebuildReport> {
        match step {
            1 => {
                let report = self.state().rebuild_projection_from_tape_logs().unwrap();
                assert_eq!(report.audit_records_replayed, 0);
                assert!(report.preserved_fallbacks.is_empty(), "{report:?}");
                assert!(report.replay_divergences.is_empty(), "{report:?}");
                return Some(report);
            }
            2 => {
                self.handle = None;
                std::fs::remove_dir_all(self.root.path().join("index")).unwrap();
                self.handle = Some(StateHandle::open_from_config_file(&self.config).unwrap());
            }
            _ => {}
        }
        None
    }

    fn provision(&mut self, id: u8, label: &str) {
        self.state()
            .provision_tape(ProvisionTapeInput {
                tape_uuid: [id; 16],
                voltag: label.into(),
                block_size: 262144,
                parity: ParityConfig::None,
                force: false,
            })
            .unwrap();
    }

    fn tape(&mut self, id: u8) -> TapeRecord {
        self.state().catalog().get_tape(&[id; 16]).unwrap().unwrap()
    }

    /// The tape's object instances as (object id, status), and its count of tape files.
    fn contents(&mut self, id: u8) -> (Vec<(String, String)>, i64) {
        let connection = Connection::open(&self.state().paths().sqlite_path).unwrap();
        let mut query = connection
            .prepare("select object_id, status from object_instances where tape_uuid = ?1 order by object_id")
            .unwrap();
        let instances = query
            .query_map([[id; 16].to_vec()], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let files = connection
            .query_row(
                "select count(*) from tape_files where tape_uuid = ?1",
                [[id; 16].to_vec()],
                |r| r.get(0),
            )
            .unwrap();
        (instances, files)
    }

    /// Every row the tape holds in `tape_files`, `object_instances` and `catalog_units`, as text.
    fn rows(&mut self, id: u8) -> Vec<String> {
        let connection = Connection::open(&self.state().paths().sqlite_path).unwrap();
        let mut rows = Vec::new();
        for query in [
            "select tape_file_number, kind, block_count, object_id from tape_files where tape_uuid = ?1 \
             order by tape_file_number",
            "select object_id, tape_file_number, status from object_instances where tape_uuid = ?1 \
             order by object_id",
            "select unit_id, origin_kind, format_id, native_object_id from catalog_units where tape_uuid = ?1 \
             order by unit_id",
        ] {
            let mut statement = connection.prepare(query).unwrap();
            let width = statement.column_count();
            let mut result = statement.query([[id; 16].to_vec()]).unwrap();
            while let Some(row) = result.next().unwrap() {
                let values: Vec<rusqlite::types::Value> =
                    (0..width).map(|i| row.get(i).unwrap()).collect();
                rows.push(format!("{values:?}"));
            }
        }
        rows
    }

    /// Puts the checked-in sealed tape log (three replicas finalized, one object) under tape `id` and projects it.
    fn sealed_log(&mut self, id: u8) {
        let path = self
            .state()
            .paths()
            .journal_dir
            .join("tapes")
            .join(format!("{}.remtape", Uuid::from_bytes([id; 16]).simple()));
        std::fs::write(
            path,
            include_bytes!("../../../fixtures/tape-log/sealed-terminal.remtape"),
        )
        .unwrap();
        let snapshot =
            TapeAuthority::open_fixture(self.state().paths().journal_dir.join("tapes"), [id; 16])
                .unwrap()
                .freeze()
                .unwrap();
        self.state()
            .write_handle()
            .project_tape_log(&snapshot)
            .unwrap();
    }

    /// Publishes one commit (the stream fixture's report: one object, three ordinals) to tape `id`'s log and
    /// projects it, carrying `seal_due` when given.
    fn commit(&mut self, id: u8, seal_due: Option<TerminalFinalizationTrigger>) {
        let tape = [id; 16];
        let authority =
            TapeAuthority::open_fixture(self.state().paths().journal_dir.join("tapes"), tape)
                .unwrap();
        let mut owner = authority.acquire_exclusive().unwrap();
        let mut report = stream::semantic_report();
        report.tape_uuid = tape;
        report.session_id = Some(tape);
        report.operation_id = tape;
        report.payloads[0].projection.instance.tape_uuid = tape;
        report.seal_due = seal_due;
        owner.publish_report(&report).unwrap();
        self.state()
            .write_handle()
            .project_tape_log(&owner.freeze().unwrap())
            .unwrap();
    }

    /// Freeze the configured source, including its already projected groups.
    fn snapshot(&mut self, id: u8) -> AuthoritySnapshot {
        TapeAuthority::open_fixture(self.state().paths().journal_dir.join("tapes"), [id; 16])
            .unwrap()
            .freeze()
            .unwrap()
    }

    /// Remove only this tape's SQL watermark, retaining its populated catalogue row for historical replay.
    fn clear_watermark(&mut self, id: u8) {
        let before = self.tape(id);
        let deleted = Connection::open(&self.state().paths().sqlite_path)
            .unwrap()
            .execute(
                "delete from tape_log_projection where tape_uuid = ?1",
                [[id; 16].to_vec()],
            )
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(
            self.state()
                .catalog()
                .projected_through_sequence([id; 16])
                .unwrap(),
            0
        );
        assert_eq!(self.tape(id), before);
    }

    /// Seal the parity-off stream commit through the native writer, then apply its actual suffix.
    fn seal(&mut self, id: u8, reason: TerminalFinalizationTrigger) -> AuthoritySnapshot {
        let authority =
            TapeAuthority::open_fixture(self.state().paths().journal_dir.join("tapes"), [id; 16])
                .unwrap();
        let mut writer = authority.acquire_exclusive().unwrap();
        let before = writer.freeze().unwrap();
        let summary = before.tape_summary();
        let plan = AuthorityFinalization {
            tape_uuid: [id; 16],
            trigger: reason,
            manual: None,
            progress: TerminalFinalizationProgress::BeforeReplicaA,
            recovery_required: false,
            edition_id: [0x65; 16],
            edition_sequence: 1,
            edition_digest: [0x65; 32],
            writer_version: "typed-projection-test".into(),
            write_timestamp: "2026-11-02T00:00:00Z".into(),
            terminal_prefix: None,
            layout: remanence_parity::TerminalTailLayout::new(
                summary.cursor.partition,
                summary.block_size,
                summary.next_file,
                summary.cursor.lba,
                3,
                remanence_parity::index_separation_records(
                    summary.block_size,
                    remanence_parity::DEFAULT_INDEX_SEPARATION_BYTES,
                )
                .unwrap(),
            )
            .unwrap()
            .try_into()
            .unwrap(),
        };
        writer.begin_finalization(&plan).unwrap();
        let mut progress = plan.progress;
        while let Some(next) = progress.successor() {
            writer.advance_finalization(progress, next).unwrap();
            progress = next;
        }
        writer.seal(|| Ok(())).unwrap();
        let sealed = writer.freeze().unwrap();
        self.state()
            .write_handle()
            .project_tape_log(&sealed)
            .unwrap();
        sealed
    }
}

/// The sealed log's object, the only one on the tape.
const SEALED_OBJECT: &str = "51515151-5151-5151-5151-515151515151";

#[test]
fn typed_rebuild_keeps_retired_tape_and_rederives_missing_instances() {
    let mut typed = Typed::open();
    typed.provision(0xa3, "B1003L9");
    typed.sealed_log(0xa3);
    typed
        .state()
        .retire_tape(RetireTapeInput {
            tape_uuid: [0xa3; 16],
            reason: "retired after seal".into(),
        })
        .unwrap();
    for step in 0..3 {
        typed.step(step);
        let tape = typed.tape(0xa3);
        assert_eq!(tape.state, "retired", "step {step}");
        assert_eq!(tape.voltag, None);
        assert_eq!(
            typed.contents(0xa3),
            (vec![(SEALED_OBJECT.to_string(), "missing".to_string())], 9)
        );
    }
}

#[test]
fn typed_rebuild_reproduces_the_sealed_tape_and_its_finalization() {
    let mut typed = Typed::open();
    typed.provision(0xa3, "B1003L9");
    typed
        .state()
        .assign_tape_pool([0xa3; 16], 1, Some("archive"))
        .unwrap();
    typed.sealed_log(0xa3);
    let mut live = typed.tape(0xa3);
    live.updated_at_utc.clear();
    let live_contents = typed.contents(0xa3);
    let live_rows = typed.rows(0xa3);
    // Nine tape files, one instance, one catalog unit.
    assert_eq!(live_rows.len(), 11, "{live_rows:#?}");
    assert_eq!(
        live_contents,
        (
            vec![(SEALED_OBJECT.to_string(), "committed".to_string())],
            9
        )
    );
    assert_eq!(live.state, "sealed");
    assert_eq!(live.pool_id.as_deref(), Some("archive"));
    assert_eq!(live.assignment_generation, 2);
    assert_eq!(live.seal_due, None);
    assert_eq!(live.total_committed_ordinals, 3);
    assert_eq!(live.last_committed_tape_file, Some(8));
    let finalization = live.terminal_finalization.clone().unwrap();
    assert_eq!(
        finalization.trigger,
        TerminalFinalizationTrigger::ReachedLowWatermark
    );
    assert_eq!(
        finalization.progress,
        TerminalFinalizationProgress::AfterReplicaC
    );
    assert_eq!(finalization.completed_replicas, 3);
    assert_eq!(finalization.outcome, TerminalFinalizationOutcome::Finalized);
    assert_eq!(finalization.edition_digest, [0x65; 32]);
    assert_eq!(
        finalization.layout_digest,
        [
            38, 143, 70, 205, 141, 250, 242, 241, 205, 67, 176, 2, 89, 48, 136, 224, 87, 141, 206,
            15, 154, 32, 117, 201, 104, 150, 210, 105, 81, 91, 193, 131
        ]
    );
    for step in 1..3 {
        if let Some(report) = typed.step(step) {
            // Table counts, and the journal count is the sum of each log's last closed sequence (22 in this log).
            assert_eq!(
                (
                    report.tapes_rebuilt,
                    report.tape_files_rebuilt,
                    report.object_instances_rebuilt,
                    report.journal_records_replayed
                ),
                (1, 9, 1, 22)
            );
        }
        let mut tape = typed.tape(0xa3);
        tape.updated_at_utc.clear();
        assert_eq!(tape, live, "step {step}");
        assert_eq!(typed.contents(0xa3), live_contents);
        assert_eq!(typed.rows(0xa3), live_rows);
    }
}

#[test]
fn typed_rebuild_keeps_provisioning_columns_and_unwritten_tapes() {
    let mut typed = Typed::open();
    typed.provision(7, "RMN101L9");
    typed.provision(0x77, "RMN102L9");
    typed
        .state()
        .assign_tape_pool([7; 16], 1, Some("camera.copy-a"))
        .unwrap();
    typed.commit(7, None);
    for step in 0..3 {
        if let Some(report) = typed.step(step) {
            // The report counts the rebuilt table: the unwritten tape is a row too.
            assert_eq!(report.tapes_rebuilt, 2);
        }
        let written = typed.tape(7);
        assert_eq!(written.voltag.as_deref(), Some("RMN101L9"), "step {step}");
        assert_eq!(written.pool_id.as_deref(), Some("camera.copy-a"));
        assert_eq!(written.assignment_generation, 2);
        assert_eq!(written.state, "ready");
        assert_eq!(written.total_committed_ordinals, 3);
        assert_eq!(written.last_committed_tape_file, Some(1));
        let unwritten = typed.tape(0x77);
        assert_eq!(unwritten.voltag.as_deref(), Some("RMN102L9"));
        assert_eq!(unwritten.state, "ready");
        assert_eq!(unwritten.total_committed_ordinals, 0);
        assert_eq!(unwritten.last_committed_tape_file, None);
    }
}

#[test]
fn seal_due_survives_typed_rebuild_and_a_seal_clears_it() {
    for reason in [
        TerminalFinalizationTrigger::HardwareEarlyWarning,
        TerminalFinalizationTrigger::ReachedLowWatermark,
    ] {
        let mut typed = Typed::open();
        typed.provision(0x64, "PENDINGL9");
        typed.commit(0x64, Some(reason));
        for step in 0..3 {
            typed.step(step);
            let tape = typed.tape(0x64);
            assert_eq!(
                tape.seal_due.as_deref(),
                Some(reason.as_str()),
                "step {step}"
            );
            assert_eq!(tape.state, "ready");
        }
        // A tape with a seal due is not retired, and nothing changes.
        let refused = typed
            .state()
            .retire_tape(RetireTapeInput {
                tape_uuid: [0x64; 16],
                reason: "retire while due".into(),
            })
            .unwrap_err();
        assert!(
            refused.to_string().contains("finalization protects"),
            "{refused}"
        );
        assert_eq!(typed.tape(0x64).seal_due.as_deref(), Some(reason.as_str()));
        // The finalization projection clears the obligation when the tape is sealed (the core the tape log's
        // own finalization records reach on projection).
        let mut index = typed.state().write_handle();
        let steps = [
            TerminalFinalizationProgress::BeforeReplicaA,
            TerminalFinalizationProgress::AfterReplicaA,
            TerminalFinalizationProgress::AfterSeparationAb,
            TerminalFinalizationProgress::AfterReplicaB,
            TerminalFinalizationProgress::AfterSeparationBc,
            TerminalFinalizationProgress::AfterReplicaC,
        ];
        for (n, progress) in steps.into_iter().enumerate() {
            let outcome = if n + 1 == steps.len() {
                TerminalFinalizationOutcome::Finalized
            } else {
                TerminalFinalizationOutcome::InProgress
            };
            let tape = index
                .project_terminal_finalization(TerminalFinalizationProjectionInput {
                    tape_uuid: [0x64; 16],
                    trigger: reason,
                    operation_id: None,
                    progress,
                    edition_digest: [0xED; 32],
                    layout_digest: [0x1A; 32],
                    outcome,
                    updated_at_utc: Some("2026-08-09T00:00:00Z".to_string()),
                })
                .unwrap();
            if outcome == TerminalFinalizationOutcome::InProgress {
                assert_eq!(tape.seal_due.as_deref(), Some(reason.as_str()));
            } else {
                assert_eq!(tape.state, "sealed");
                assert_eq!(tape.seal_due, None);
            }
        }
    }
}

/// V1: reprocess the same historical commit over its populated row after deleting only its watermark.
#[test]
fn same_due_snapshot_replay_keeps_the_catalogue_reason() {
    for reason in [
        TerminalFinalizationTrigger::HardwareEarlyWarning,
        TerminalFinalizationTrigger::ReachedLowWatermark,
    ] {
        let mut typed = Typed::open();
        typed.provision(0x64, "PENDINGL9");
        typed.commit(0x64, Some(reason));
        let snapshot = typed.snapshot(0x64);
        let through = snapshot.log_reference().0;
        assert_eq!(typed.tape(0x64).seal_due.as_deref(), Some(reason.as_str()));
        assert_eq!(
            typed
                .state()
                .catalog()
                .projected_through_sequence([0x64; 16])
                .unwrap(),
            through
        );
        typed.clear_watermark(0x64);
        typed
            .state()
            .write_handle()
            .project_tape_log(&snapshot)
            .unwrap();
        let replayed = typed.tape(0x64);
        assert_eq!(
            (replayed.state.as_str(), replayed.seal_due.as_deref()),
            ("ready", Some(reason.as_str())),
            "V1: historical commit reprocessing keeps the reason"
        );
        assert_eq!(
            typed.tape(0x64).seal_due.as_deref(),
            Some(reason.as_str()),
            "V1: same due snapshot replay"
        );
        assert_eq!(
            typed
                .state()
                .catalog()
                .projected_through_sequence([0x64; 16])
                .unwrap(),
            through
        );
    }
}

/// V2: a cache-only obligation has no authority; native debt and its seal do, for either trigger.
#[test]
fn typed_rebuild_discards_cache_only_debt_and_replays_native_seals() {
    for reason in [
        TerminalFinalizationTrigger::HardwareEarlyWarning,
        TerminalFinalizationTrigger::ReachedLowWatermark,
    ] {
        let mut cached = Typed::open();
        cached.provision(0x64, "PENDINGL9");
        // Deliberately seed the old cache-only precondition, without any native commit carrying debt.
        Connection::open(&cached.state().paths().sqlite_path)
            .unwrap()
            .execute(
                "update tapes set seal_due = ?2 where tape_uuid = ?1",
                rusqlite::params![[0x64u8; 16].as_slice(), reason.as_str()],
            )
            .unwrap();
        assert_eq!(cached.tape(0x64).seal_due.as_deref(), Some(reason.as_str()));
        cached.step(1);
        assert_eq!(
            cached.tape(0x64).seal_due,
            None,
            "V2: cache-only debt is discarded"
        );
        assert_eq!(cached.tape(0x64).state, "ready");

        let mut native = Typed::open();
        native.provision(0x64, "PENDINGL9");
        native.commit(0x64, Some(reason));
        assert_eq!(native.tape(0x64).seal_due.as_deref(), Some(reason.as_str()));
        let sealed = native.seal(0x64, reason);
        assert_eq!(
            native.tape(0x64).seal_due,
            None,
            "V2: native seal clears debt"
        );
        assert_eq!(native.tape(0x64).state, "sealed");
        for step in 1..3 {
            native.step(step);
            assert_eq!(
                native.tape(0x64).seal_due,
                None,
                "V2: sealed-history replay, step {step}"
            );
            assert_eq!(native.tape(0x64).state, "sealed");
            native.clear_watermark(0x64);
            native
                .state()
                .write_handle()
                .project_tape_log(&sealed)
                .unwrap();
            assert_eq!(
                native
                    .state()
                    .catalog()
                    .projected_through_sequence([0x64; 16])
                    .unwrap(),
                sealed.log_reference().0
            );
            let replayed = native.tape(0x64);
            assert_eq!(
                (replayed.state.as_str(), replayed.seal_due.as_deref()),
                ("sealed", None),
                "V2: historical sealed replay keeps the row sealed without debt"
            );
            assert_eq!(native.tape(0x64).seal_due, None);
        }
    }
}

/// V3: retired tapes stay free of seal debt after rebuild, restart and historical due replay.
#[test]
fn retired_tape_replay_does_not_restore_historical_seal_debt() {
    for reason in [
        TerminalFinalizationTrigger::HardwareEarlyWarning,
        TerminalFinalizationTrigger::ReachedLowWatermark,
    ] {
        let mut native = Typed::open();
        let id = 0x64;
        native.provision(id, "PENDINGL9");
        native.commit(id, Some(reason));
        let due = native.snapshot(id);
        let due_sequence = due.log_reference().0;
        let sealed = native.seal(id, reason);
        assert!(sealed.log_reference().0 > due_sequence);
        assert!(
            native
                .state()
                .retire_tape(RetireTapeInput {
                    tape_uuid: [id; 16],
                    reason: "retired after native seal".into(),
                })
                .unwrap()
                .newly_retired
        );

        native.step(1);
        let rebuilt = native.tape(id);
        assert_eq!(
            (rebuilt.state.as_str(), rebuilt.seal_due.as_deref()),
            ("retired", None),
            "V3(a): typed rebuild preserves retirement without debt, {reason:?}"
        );
        native.step(2);
        let restarted = native.tape(id);
        assert_eq!(
            (restarted.state.as_str(), restarted.seal_due.as_deref()),
            ("retired", None),
            "V3(b): empty-SQLite restart preserves retirement without debt, {reason:?}"
        );

        native.clear_watermark(id);
        let sqlite_path = native.state().paths().sqlite_path.clone();
        // A fresh projector consumes the saved due prefix without substituting the sealed view.
        remanence_state::projector::open(&sqlite_path)
            .unwrap()
            .write_handle()
            .project_tape_log(&due)
            .unwrap();
        let replayed = native.tape(id);
        assert_eq!(
            (replayed.state.as_str(), replayed.seal_due.as_deref()),
            ("retired", None),
            "V3(c): historical due replay preserves retirement without debt, {reason:?}"
        );
        assert_eq!(
            native
                .state()
                .catalog()
                .projected_through_sequence([id; 16])
                .unwrap(),
            due_sequence
        );
    }
}

/// V4: consume a new native group live after legal retirement, without a rebuild or startup.
#[test]
fn live_typed_apply_consumes_an_unprojected_group_after_retirement() {
    let mut typed = Typed::open();
    typed.provision(7, "RMN101L9");
    typed.commit(7, None);
    let first = typed.snapshot(7).log_reference().0;
    let authority =
        TapeAuthority::open_fixture(typed.state().paths().journal_dir.join("tapes"), [7; 16])
            .unwrap();
    let mut report = stream::semantic_report();
    report.ordinal = 2;
    report.session_id = Some([7; 16]);
    report.object_count = 2;
    report.operation_id = [0x72; 16];
    report.total = 6;
    report.next_file = 3;
    report.cursor.lba = 10;
    let object = &mut report.payloads[0].projection;
    object.object.object_id = "second-object".into();
    object.object.caller_object_id = Some("second-caller".into());
    object.instance.object_id = "second-object".into();
    object.instance.tape_file_number = 2;
    object.fresh_tape = false;
    object.total_committed_ordinals = 6;
    object.object_recovery_row.tape_file_number = 2;
    object.object_recovery_row.object_id = Some(b"second-object".to_vec());
    let snapshot = {
        let mut writer = authority.acquire_exclusive().unwrap();
        writer.publish_report(&report).unwrap();
        writer.freeze().unwrap()
    };
    assert!(snapshot.log_reference().0 > first);
    assert!(
        typed
            .state()
            .retire_tape(RetireTapeInput {
                tape_uuid: [7; 16],
                reason: "retired before live suffix projection".into(),
            })
            .unwrap()
            .newly_retired
    );
    assert_eq!(typed.tape(7).state, "retired");
    assert_eq!(
        typed
            .state()
            .catalog()
            .projected_through_sequence([7; 16])
            .unwrap(),
        first
    );
    assert_eq!(typed.contents(7).1, 2);
    typed
        .state()
        .write_handle()
        .project_tape_log(&snapshot)
        .unwrap();
    assert_eq!(
        typed
            .state()
            .catalog()
            .projected_through_sequence([7; 16])
            .unwrap(),
        snapshot.log_reference().0
    );
    assert_eq!(typed.contents(7).1, 3, "V4: unprojected group consumed");
    assert_eq!(
        typed.tape(7).state,
        "retired",
        "V4: live bundle apply preserves retirement"
    );
    assert_eq!(
        typed.contents(7).0,
        vec![
            ("o".into(), "missing".into()),
            ("second-object".into(), "missing".into())
        ]
    );
}

/// V5: direct operator SQL projection is checked after refusal and re-derived from typed authority.
#[test]
fn typed_rebuild_rederives_a_direct_operator_finalization_without_a_native_seal() {
    let mut typed = Typed::open();
    typed.provision(0x64, "PENDINGL9");
    typed
        .state()
        .assign_tape_pool([0x64; 16], 1, Some("archive"))
        .unwrap();
    let mut authoritative = typed.tape(0x64);
    authoritative.updated_at_utc.clear();
    assert!(!typed.snapshot(0x64).tape_summary().sealed);
    let input = |progress, outcome| TerminalFinalizationProjectionInput {
        tape_uuid: [0x64; 16],
        trigger: TerminalFinalizationTrigger::OperatorCloseOut,
        operation_id: Some(Uuid::from_u128(0xFA11)),
        progress,
        edition_digest: [0xED; 32],
        layout_digest: [0x1A; 32],
        outcome,
        updated_at_utc: Some("2026-08-09T00:00:00Z".into()),
    };
    let mut progress = TerminalFinalizationProgress::BeforeReplicaA;
    loop {
        let outcome = if progress == TerminalFinalizationProgress::AfterReplicaC {
            TerminalFinalizationOutcome::Finalized
        } else {
            TerminalFinalizationOutcome::InProgress
        };
        typed
            .state()
            .write_handle()
            .project_terminal_finalization(input(progress, outcome))
            .unwrap();
        match progress.successor() {
            Some(next) => progress = next,
            None => break,
        }
    }
    let sealed = typed.tape(0x64);
    assert_eq!(sealed.state, "sealed");
    assert_eq!(
        sealed.terminal_finalization.as_ref().unwrap().operation_id,
        Some(Uuid::from_u128(0xFA11))
    );
    typed
        .state()
        .write_handle()
        .project_terminal_finalization(input(
            TerminalFinalizationProgress::AfterReplicaB,
            TerminalFinalizationOutcome::InProgress,
        ))
        .unwrap_err();
    assert_eq!(
        typed.tape(0x64),
        sealed,
        "V5: refused regression leaves the stored row unchanged"
    );
    typed.step(1);
    let mut rebuilt = typed.tape(0x64);
    assert_eq!(
        rebuilt.terminal_finalization, None,
        "V5: no native seal backs the operator projection"
    );
    rebuilt.updated_at_utc.clear();
    assert_eq!(
        rebuilt, authoritative,
        "V5: all fields re-derived from library authority"
    );
}

/// The base snapshot's four whole tables, with tape identity and deterministic ordering in every query.
fn global_catalog_rows(path: &std::path::Path) -> Vec<String> {
    let connection = Connection::open(path).unwrap();
    let mut rows = Vec::new();
    for (table, sql) in [
        ("tapes", "select tape_uuid, state, last_committed_tape_file from tapes order by tape_uuid"),
        ("tape_files", "select tape_uuid, tape_file_number, kind, block_count, object_id from tape_files order by tape_uuid, tape_file_number"),
        ("object_instances", "select object_id, tape_uuid, tape_file_number, status from object_instances order by object_id, tape_uuid, tape_file_number"),
        ("catalog_units", "select unit_id, tape_uuid, origin_kind, format_id, native_object_id from catalog_units order by unit_id"),
    ] {
        let mut statement = connection.prepare(sql).unwrap();
        let width = statement.column_count();
        let mut result = statement.query([]).unwrap();
        while let Some(row) = result.next().unwrap() {
            let values: Vec<rusqlite::types::Value> = (0..width).map(|i| row.get(i).unwrap()).collect();
            rows.push(format!("{table}|{values:?}"));
        }
    }
    rows
}

/// V6: the explicit offline typed rebuild, before startup, reproduces the four global tables after a wipe.
#[test]
fn explicit_typed_rebuild_of_wiped_catalogue_matches_all_four_tables() {
    let mut typed = Typed::open();
    typed.provision(0xa3, "B1003L9");
    typed.sealed_log(0xa3);
    let sqlite = typed.state().paths().sqlite_path.clone();
    let live = global_catalog_rows(&sqlite);
    assert_eq!(live.len(), 12);
    typed.handle = None;
    // The entire SQLite directory includes the database and any WAL/SHM sidecars.
    std::fs::remove_dir_all(sqlite.parent().unwrap()).unwrap();
    assert!(!sqlite.exists());
    let report = StateHandle::rebuild_projection_from_config_file(&typed.config).unwrap();
    assert_eq!(
        (
            report.tapes_rebuilt,
            report.tape_files_rebuilt,
            report.object_instances_rebuilt,
            report.journal_records_replayed
        ),
        (1, 9, 1, 22)
    );
    assert_eq!(report.audit_records_replayed, 0);
    assert!(report.preserved_fallbacks.is_empty());
    assert!(report.replay_divergences.is_empty());
    assert_eq!(
        global_catalog_rows(&sqlite),
        live,
        "V6: wiped explicit rebuild matches global tables"
    );
}
