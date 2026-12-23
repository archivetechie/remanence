//! Policy refusal coverage uses the production parser and dispatcher. No command
//! may open a transport before the explicit device authorization is supplied.
use std::{path::Path, process::ExitCode};

/// Doctor checks the journal's disk even before the tape-log directory exists.
#[test]
fn doctor_checks_journal_volume_via_existing_ancestor() {
    let root = tempfile::tempdir().unwrap();
    let xdg = root.path().join("state");
    let configured = xdg.join("rem/journals/tapes");
    assert!(!xdg.join("rem/journals").exists());
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let code = remanence_cli::run_with_standalone_test_io(
        &["rem", "--json", "doctor"],
        root.path(),
        &xdg,
        &root.path().join("absent-system.toml"),
        &root.path().join("locks"),
        vec![],
        |_: &Path| panic!("doctor without attachments must not open a device"),
        &mut out,
        &mut errors,
    );
    assert_ne!(code, ExitCode::SUCCESS, "no standalone drive is attached");
    let response: serde_json::Value = serde_json::from_slice(&out)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&errors)));
    let health = &response["result"];
    let checks = health["checks"].as_array().unwrap();
    let trusted = checks
        .iter()
        .position(|c| c["name"] == "trusted volume")
        .unwrap();
    let journals: Vec<_> = checks
        .iter()
        .enumerate()
        .filter(|(_, c)| c["name"] == "journal volume")
        .collect();
    assert_eq!(journals.len(), 1, "{health}");
    let (position, journal) = journals[0];
    assert_eq!(position, trusted + 1);
    let detail = journal["detail"].as_str().unwrap();
    assert!(detail.contains(configured.to_str().unwrap()), "{detail}");
    assert!(!detail.contains("No such file or directory"), "{detail}");
    assert!(
        detail.contains(&format!("(via {})", xdg.join("rem").display())),
        "{detail}"
    );
    if journal["ok"] == false {
        assert_eq!(health["fixes"]["journal_volume"], journal["fix"]);
        assert!(health["fixes"]["journal_volume"].is_string());
    }
    assert!(!xdg.join("rem/journals").exists());
}

/// A dangling journal link stops the probe and always publishes the row's remedy.
#[test]
fn doctor_journal_probe_stops_at_dangling_symlink() {
    let root = tempfile::tempdir().unwrap();
    let xdg = root.path().join("state");
    let configured = xdg.join("rem/journals/tapes");
    std::fs::create_dir_all(xdg.join("rem")).unwrap();
    std::os::unix::fs::symlink(xdg.join("missing"), xdg.join("rem/journals")).unwrap();
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let code = remanence_cli::run_with_standalone_test_io(
        &["rem", "--json", "doctor"],
        root.path(),
        &xdg,
        &root.path().join("absent-system.toml"),
        &root.path().join("locks"),
        vec![],
        |_: &Path| panic!("doctor without attachments must not open a device"),
        &mut out,
        &mut errors,
    );
    assert_ne!(code, ExitCode::SUCCESS, "no standalone drive is attached");
    let response: serde_json::Value = serde_json::from_slice(&out)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&errors)));
    let health = &response["result"];
    let journals: Vec<_> = health["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["name"] == "journal volume")
        .collect();
    assert_eq!(journals.len(), 1, "{health}");
    let journal = journals[0];
    assert_eq!(journal["ok"], false);
    let detail = journal["detail"].as_str().unwrap();
    assert!(detail.contains(configured.to_str().unwrap()), "{detail}");
    assert!(
        detail.contains(&format!("(via {})", xdg.join("rem/journals").display())),
        "{detail}"
    );
    assert_eq!(health["fixes"]["journal_volume"], journal["fix"]);
    assert!(health["fixes"]["journal_volume"].is_string());
}

/// A file in the journal path stops the probe at the configured directory.
#[test]
fn doctor_journal_probe_stops_at_file() {
    let root = tempfile::tempdir().unwrap();
    let xdg = root.path().join("state");
    let configured = xdg.join("rem/journals/tapes");
    std::fs::create_dir_all(xdg.join("rem")).unwrap();
    std::fs::write(xdg.join("rem/journals"), b"not a directory").unwrap();
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let code = remanence_cli::run_with_standalone_test_io(
        &["rem", "--json", "doctor"],
        root.path(),
        &xdg,
        &root.path().join("absent-system.toml"),
        &root.path().join("locks"),
        vec![],
        |_: &Path| panic!("doctor without attachments must not open a device"),
        &mut out,
        &mut errors,
    );
    assert_ne!(code, ExitCode::SUCCESS, "no standalone drive is attached");
    let response: serde_json::Value = serde_json::from_slice(&out)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&errors)));
    let health = &response["result"];
    let journals: Vec<_> = health["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["name"] == "journal volume")
        .collect();
    assert_eq!(journals.len(), 1, "{health}");
    let journal = journals[0];
    assert_eq!(journal["ok"], false);
    let detail = journal["detail"].as_str().unwrap();
    assert!(detail.contains(configured.to_str().unwrap()), "{detail}");
    assert!(!detail.contains("(via "), "{detail}");
}

#[test]
fn every_device_verb_refuses_missing_authorization_before_io() {
    let uuid = "31313131-3131-4131-8131-313131313131";
    let commands: Vec<Vec<&str>> = vec![
        vec!["tape", "identify"],
        vec!["tape", "init", "--label", "HOME", "--generation", "L9"],
        vec!["tape", "adopt"],
        vec!["tape", "verify"],
        vec!["tape", "verify", "--full"],
        vec!["tape", "restore", "--out", "/tmp/unused"],
        vec![
            "tape",
            "finalize",
            "--tape",
            uuid,
            "--acknowledge-tape",
            uuid,
            "--reason",
            "close",
            "--idempotency-key",
            uuid,
        ],
        vec!["tape", "assign-pool", "--pool", "default"],
        vec!["tape", "assign-pool", "--unassign"],
        vec!["tape", "rebind", "--label", "NEW", "--previous-uuid", uuid],
        vec!["tape", "set-generation", "--generation", "L7"],
        vec!["tape", "import-journals", "--from", "/tmp/unused"],
        vec!["tape", "release"],
        vec!["put", "/tmp/unused"],
        vec!["get", uuid, "--out", "/tmp/unused"],
        vec!["diagnostics", "capture", "--out", "/tmp/unused.tar"],
    ];
    for command in commands {
        let temp = tempfile::tempdir().unwrap();
        let mut args = vec!["rem", "--json", "--allow-untrusted-state-volume"];
        args.extend(command.clone());
        args.extend(["--device", "/dev/not-opened"]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = remanence_cli::run_with_standalone_test_io(
            &args,
            temp.path(),
            &temp.path().join("state"),
            &temp.path().join("absent"),
            &temp.path().join("locks"),
            vec![],
            |_: &Path| panic!("policy must precede device IO"),
            &mut stdout,
            &mut stderr,
        );
        assert_ne!(code, ExitCode::SUCCESS, "{command:?}");
        let response: serde_json::Value = serde_json::from_slice(
            stdout
                .split(|b| *b == b'\n')
                .rfind(|line| !line.is_empty())
                .unwrap(),
        )
        .unwrap_or_else(|_| {
            panic!(
                "parser rejected {command:?}: {}",
                String::from_utf8_lossy(&stderr)
            )
        });
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("--allow-device"),
            "{response}"
        );
        assert_eq!(
            response["supported_endpoint_kinds"],
            serde_json::json!(["library", "standalone"])
        );
        assert!(!temp.path().join("state/rem/config.toml").exists());
    }
}

#[test]
fn unserialized_override_refuses_all_mutations_before_io() {
    for command in [
        vec!["put", "/tmp/unused"],
        vec!["tape", "release"],
        vec!["tape", "adopt"],
        vec!["tape", "init", "--label", "HOME"],
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut args = vec![
            "rem",
            "--device",
            "/dev/not-opened",
            "--allow-device",
            "/dev/not-opened",
            "--allow-unserialized-device",
        ];
        args.extend(command);
        let mut out = Vec::new();
        let mut errors = Vec::new();
        let code = remanence_cli::run_with_standalone_test_io(
            &args,
            temp.path(),
            temp.path(),
            &temp.path().join("absent"),
            temp.path(),
            vec![],
            |_: &Path| panic!("no IO permitted"),
            &mut out,
            &mut errors,
        );
        assert_ne!(code, ExitCode::SUCCESS);
        assert!(String::from_utf8_lossy(&errors).contains("only permitted for read verbs"));
    }
}

/// Keep the model responsible for media contents; add only its missing removal command.
struct RemovalTransport {
    inner: remanence_chaos::model::ModelTransport,
    config: std::path::PathBuf,
    fail_writes: bool,
    check_all_writes: bool,
    writes_observed: u64,
    world: remanence_chaos::model::SharedVirtualWorld,
    bootstrap_step: u8,
    init_probe: bool,
    init_exit: Option<std::path::PathBuf>,
    init_fault: bool,
}
impl RemovalTransport {
    /// Inspect persisted evidence at the dispatch boundary, before model IO.
    fn assert_write_guard(&mut self, cdb: &[u8], bytes: Option<&[u8]>) {
        let opcode = cdb[0];
        // Finalization writes 2 GiB of separation records. Replaying the complete
        // audit log before every zero block makes this observer quadratic.
        // Inspect every 256th media write and every filemark boundary;
        // production append admission remains active for every session.
        if opcode == 0x0a {
            self.writes_observed += 1;
        }
        if opcode == 0x0a
            && self.writes_observed % 256 != 1
            && !self.check_all_writes
            && !matches!(self.bootstrap_step, 1 | 2)
        {
            return;
        }
        if !matches!(opcode, 0x0a | 0x10) {
            return;
        }
        if self.init_probe {
            ruling24_assert_no_init_session(&self.config);
        }
        let config = remanence_state::load_config(&self.config).unwrap();
        let paths = remanence_state::StatePaths::from_config(&self.config, &config);
        let index = remanence_state::CatalogReader::open(&config.index.sqlite_path).unwrap();
        let sessions = index.non_terminal_sessions().unwrap();
        let from_write = bytes
            .and_then(|bytes| remanence_parity::bootstrap::parse_bootstrap_block(bytes).ok())
            .map(|bootstrap| bootstrap.tape_uuid);
        let remanence_chaos::model::DeviceRole::Drive { bay } = self.inner.role() else {
            panic!("write guard requires a model drive");
        };
        let endpoint = {
            let world = self.world.lock().unwrap();
            let label = world
                .loaded_barcode(bay)
                .expect("write drive has a cartridge");
            assert!(world.tapes.contains_key(label), "write cartridge exists");
            let serial = world
                .drive_serials
                .get(&bay)
                .expect("write drive has a serial");
            assert_eq!(serial, "HOME-DRIVE", "write transport endpoint");
            remanence_library::DriveKey::Standalone {
                drive_serial: serial.clone(),
            }
        };
        let uuid = from_write
            .or_else(|| {
                let world = self.world.lock().unwrap();
                let label = world.loaded_barcode(bay)?;
                let remanence_chaos::model::Record::Block(bytes) =
                    world.tapes[label].records.first()?
                else {
                    return None;
                };
                remanence_parity::bootstrap::parse_bootstrap_block(bytes)
                    .ok()
                    .map(|b| b.tape_uuid)
            })
            .expect("write guard requires a Bootstrap tape UUID");
        for session in sessions.iter().filter(|s| {
            s.session_kind == "write" && s.tape_uuid.as_deref() == Some(uuid.as_slice())
        }) {
            // Native sessions carry no endpoint. In that case the model drive
            // and its loaded cartridge above prove the dispatch endpoint (D-R2a-7).
            if let Some(recorded) = &session.drive_key {
                assert_eq!(
                    recorded, &endpoint,
                    "matching non-terminal write session has a different endpoint: {session:?}"
                );
            }
        }
        let durable =
            remanence_state::CalibrationControlStore::open(&paths.calibration_dir).unwrap();
        assert!(
            durable.row(uuid).write_epoch > 0,
            "calibration fence must reach disk before the first bootstrap write"
        );
        let native = paths
            .journal_dir
            .join("tapes")
            .join(format!("{}.remtape", uuid::Uuid::from_bytes(uuid).simple()));
        let mut empty = true;
        let native_authorized = match std::fs::File::open(native) {
            Ok(mut file) => {
                remanence_state::tape_log::store::Header::decode(&mut file, uuid).unwrap();
                let offset = std::io::Seek::stream_position(&mut file).unwrap();
                empty = file.metadata().unwrap().len() == offset;
                let mut decoder = remanence_state::tape_log::codec::Decoder::at(file, 1, offset);
                let mut fold = remanence_state::tape_log::fold::Fold::new();
                while let Some(frame) = decoder.next_frame().unwrap() {
                    fold.push(&frame).unwrap();
                }
                let (summary, _) = fold.finish(decoder.tail()).unwrap();
                summary.open_session.is_some()
                    || summary.finalization.as_ref().is_some_and(|v| !v.prepared)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => panic!("read native write authority: {error}"),
        };
        let bootstrap_authorized = empty
            && match self.bootstrap_step {
                0 => opcode == 0x0a && from_write == Some(uuid),
                1 => opcode == 0x10 && cdb[2..5] == [0, 0, 1],
                2 => opcode == 0x10 && cdb[1] & 1 == 0 && cdb[2..5] == [0, 0, 0],
                _ => false,
            };
        if bootstrap_authorized {
            self.bootstrap_step += 1;
        }
        assert!(
            native_authorized || bootstrap_authorized,
            "write session must precede bootstrap dispatch"
        );
    }
}
impl remanence_library::SgTransport for RemovalTransport {
    fn execute_in(
        &mut self,
        cdb: &[u8],
        buf: &mut [u8],
    ) -> Result<remanence_library::transport::TransferOutcome, remanence_library::ScsiError> {
        self.inner.execute_in(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), remanence_library::ScsiError> {
        self.assert_write_guard(cdb, None);
        if cdb[0] == 0x1e {
            return Ok(());
        }
        let result = self.inner.execute_none(cdb);
        if result.is_ok() && cdb[0] == 0x10 && cdb[2..5] == [0, 0, 1] {
            if let Some(path) = &self.init_exit {
                let world = self.world.lock().unwrap();
                let label = world.loaded_barcode(0x100).unwrap();
                let tape = &world.tapes[label];
                let records: Vec<(u8, Vec<u8>, u32)> = tape
                    .records
                    .iter()
                    .map(|record| match record {
                        remanence_chaos::model::Record::Block(bytes) => (0, bytes.clone(), 0),
                        remanence_chaos::model::Record::ZeroBlock(size) => (1, vec![], *size),
                        remanence_chaos::model::Record::Filemark => (2, vec![], 0),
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
            if self.init_fault {
                return Err(remanence_library::ScsiError::TransportError {
                    status: 0,
                    host_status: 3,
                    driver_status: 0,
                    info: 1,
                    sense: vec![],
                });
            }
        }
        result
    }
    fn execute_out(
        &mut self,
        cdb: &[u8],
        buf: &[u8],
    ) -> Result<remanence_library::transport::TransferOutcome, remanence_library::ScsiError> {
        self.assert_write_guard(cdb, Some(buf));
        if self.fail_writes && cdb[0] == 0x0a {
            return Err(remanence_library::ScsiError::TransportError {
                status: 0,
                host_status: 3,
                driver_status: 0,
                info: 1,
                sense: vec![],
            });
        }
        self.inner.execute_out(cdb, buf)
    }
    fn set_timeout_for(&mut self, class: remanence_library::TimeoutClass) {
        self.inner.set_timeout_for(class)
    }
}

/// D-C3a-2d-1: discard only SQLite and reopen through the production typed replay.
fn home_rebuild_state(config_path: &Path) -> remanence_state::StateHandle {
    let config = remanence_state::load_config(config_path).unwrap();
    let paths = remanence_state::StatePaths::from_config(config_path, &config);
    std::fs::remove_file(&paths.sqlite_path).unwrap();
    for suffix in ["-wal", "-shm"] {
        let sidecar = std::path::PathBuf::from(format!("{}{suffix}", paths.sqlite_path.display()));
        match std::fs::remove_file(sidecar) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => panic!("D-C3a-2d-1: remove SQLite sidecar: {error}"),
        }
    }
    remanence_state::StateHandle::open_from_config_file(config_path).unwrap()
}

/// D-C3a-2d-1: inspect AssignPool's source using the canonical-byte precedent in
/// ruling24_reprovision_predecessor; Record has no public assignment accessor.
fn home_assignment_source(record: &remanence_state::library_log::Record) -> ciborium::Value {
    let (bytes, _) = remanence_state::library_log::codec::encode(1, [0; 32], record).unwrap();
    let size = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let start = remanence_state::log_frame::PREFIX_LEN;
    let value: ciborium::Value = ciborium::from_reader(&bytes[start..start + size]).unwrap();
    fn field(value: &ciborium::Value, key: u64) -> &ciborium::Value {
        let ciborium::Value::Map(map) = value else {
            panic!("D-C3a-2d-1: canonical map");
        };
        &map.iter()
            .find(|(k, _)| *k == ciborium::Value::Integer(key.into()))
            .unwrap()
            .1
    }
    field(field(&value, 1), 3).clone()
}

/// D-C3a-2d-1: typed operator metadata survives production rebuilds and real IO.
#[test]
fn home_roundtrip_and_metadata_use_real_dispatch() {
    use remanence_chaos::model::{DeviceRole, ModelTransport, VirtualTape, VirtualWorld};
    use std::sync::{Arc, Mutex};
    let mut model = VirtualWorld::single_drive("UNEXPOSED", 0x100, "HOME-DRIVE", 0x400, 0);
    model.put_tape_in_drive(
        0x100,
        "HOMEL9",
        None,
        VirtualTape::empty(128 * 1024 * 1024, 262144),
    );
    let world = Arc::new(Mutex::new(model));
    let root = tempfile::tempdir().unwrap();
    let run_result = |extra: &[&str]| {
        let mut args = vec!["rem", "--json", "--allow-untrusted-state-volume"];
        let device = extra[0] != "pool" && !extra.contains(&"--tape");
        if device {
            args.extend([
                "--device",
                "/dev/home-model",
                "--allow-device",
                "HOME-DRIVE",
            ]);
        }
        args.extend_from_slice(extra);
        let mut out = Vec::new();
        let mut errors = Vec::new();
        let code = remanence_cli::run_with_standalone_test_io(
            &args,
            root.path(),
            &root.path().join("state"),
            &root.path().join("absent"),
            &root.path().join("locks"),
            vec![remanence_library::DeviceAttachment {
                sg_path: "/dev/home-model".into(),
                sysfs_path: "/sys/home-model".into(),
            }],
            |_: &Path| {
                Ok(Box::new(RemovalTransport {
                    inner: ModelTransport::new(
                        Arc::clone(&world),
                        DeviceRole::Drive { bay: 0x100 },
                    ),
                    config: root.path().join("state/rem/config.toml"),
                    fail_writes: false,
                    check_all_writes: true,
                    writes_observed: 0,
                    world: world.clone(),
                    bootstrap_step: 0,
                    init_probe: false,
                    init_exit: None,
                    init_fault: false,
                })
                    as Box<dyn remanence_library::SgTransport>)
            },
            &mut out,
            &mut errors,
        );
        let response: serde_json::Value = serde_json::from_slice(
            out.split(|b| *b == b'\n')
                .rfind(|line| !line.is_empty())
                .expect("response envelope"),
        )
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&errors)));
        if device {
            assert_eq!(
                response["observed_endpoints"][0]["serial"], "HOME-DRIVE",
                "{response}"
            );
        }
        (code, response)
    };
    let run = |extra: &[&str]| {
        let (code, response) = run_result(extra);
        assert_eq!(code, ExitCode::SUCCESS, "{extra:?}: {response}");
        response["result"].clone()
    };
    run(&["tape", "init", "--label", "HOMEL9", "--generation", "L9"]);
    let config_path = root.path().join("state/rem/config.toml");
    let records = ruling24_library_records(&config_path);
    let events: Vec<_> = records
        .iter()
        .filter(|record| {
            matches!(
                record.tag(),
                remanence_state::library_log::Tag::Reprovision
                    | remanence_state::library_log::Tag::AssignPool
            )
        })
        .collect();
    assert_eq!(
        events.iter().map(|record| record.tag()).collect::<Vec<_>>(),
        [
            remanence_state::library_log::Tag::Reprovision,
            remanence_state::library_log::Tag::AssignPool,
        ],
        "D-C3a-2d-1: one reprovision precedes one assignment"
    );
    let provision = events[0].reprovision().unwrap();
    assert_eq!(
        provision.label_provenance,
        Some(remanence_state::library_log::LabelProvenance::Operator),
        "D-C3a-2d-1: operator label provenance"
    );
    assert_eq!(
        home_assignment_source(events[1]),
        ciborium::Value::Integer(
            (remanence_state::library_log::AssignmentSource::Operator as u16).into()
        ),
        "D-C3a-2d-1: operator assignment source"
    );
    let state = remanence_state::StateHandle::open_from_config_file(&config_path).unwrap();
    let folded = state
        .library_runtime()
        .tape_state(provision.tape.uuid)
        .unwrap();
    assert!(
        matches!(
            folded.pool_source,
            Some(remanence_state::library_log::PoolSource::Operator(..))
        ),
        "D-C3a-2d-1: folded operator pool source"
    );
    drop(state);
    let rebuilt = home_rebuild_state(&config_path);
    let recovered = rebuilt
        .catalog()
        .get_tape_by_voltag("HOMEL9")
        .unwrap()
        .unwrap();
    assert_eq!(recovered.pool_id.as_deref(), Some("default"));
    assert_eq!(
        recovered.voltag_source,
        Some(remanence_state::LabelProvenance::Operator)
    );
    assert_eq!(recovered.cartridge_generation.as_deref(), Some("L9"));
    assert_eq!(recovered.stripes_per_neighborhood, Some(1));
    // D-C3a-2d-1 gate dispositions: pin the first rebuilt assignment generation.
    assert_eq!(recovered.assignment_generation, 2);
    drop(rebuilt);
    let (code, verification) = run_result(&["tape", "verify"]);
    assert_ne!(code, ExitCode::SUCCESS);
    assert_eq!(verification["ok"], false);
    assert_eq!(verification["status"], "failed");
    assert!(verification["error"]
        .as_str()
        .unwrap()
        .contains("verification failed"));
    run(&["tape", "set-generation", "--generation", "L9"]);
    // D-C3a-2d-1: each production rebuild must reproduce later operator intent
    // after the SQLite cache is lost.
    run(&["pool", "new", "second"]);
    let assert_recovered = |pool: Option<&str>, generation: &str| {
        let config = remanence_state::load_config(&config_path).unwrap();
        let live = remanence_state::projector::open(&config.index.sqlite_path)
            .map(|catalog| catalog.write_handle())
            .unwrap();
        let expected = live.get_tape_by_voltag("HOMEL9").unwrap().unwrap();
        assert_eq!(expected.pool_id.as_deref(), pool);
        assert_eq!(expected.cartridge_generation.as_deref(), Some(generation));
        drop(live);
        for _ in 0..2 {
            let rebuilt = home_rebuild_state(&config_path);
            let actual = rebuilt
                .catalog()
                .get_tape(&expected.tape_uuid)
                .unwrap()
                .unwrap();
            assert_eq!(actual.pool_id, expected.pool_id, "D-C3a-2d-1: rebuilt pool");
            assert_eq!(
                actual.assignment_generation, expected.assignment_generation,
                "D-C3a-2d-1: rebuilt assignment generation"
            );
            assert_eq!(
                remanence_state::tape_generation(&actual),
                remanence_state::tape_generation(&expected),
                "D-C3a-2d-1: rebuilt tape generation"
            );
            drop(rebuilt);
        }
        uuid::Uuid::from_slice(&expected.tape_uuid)
            .unwrap()
            .to_string()
    };
    run(&["tape", "assign-pool", "--pool", "second"]);
    let uuid = assert_recovered(Some("second"), "L9");
    run(&["tape", "assign-pool", "--tape", &uuid, "--unassign"]);
    assert_recovered(None, "L9");
    run(&["tape", "set-generation", "--generation", "L8"]);
    assert_recovered(None, "L8");

    run(&["tape", "assign-pool", "--pool", "default"]);
    // R434, D-C3a-2d-1: an unmeasured capacity increase is refused without changing L8.
    let (code, refusal) = run_result(&["tape", "set-generation", "--generation", "L9"]);
    assert_eq!(code, ExitCode::from(1), "D-C3a-2d-1: {refusal}");
    assert_eq!(
        refusal["error"], "tape provisioning conflict: CapacityIncreaseRequiresMeasurement",
        "D-C3a-2d-1: R434 refusal"
    );
    let state = remanence_state::StateHandle::open_from_config_file(&config_path).unwrap();
    let unchanged = state
        .catalog()
        .get_tape_by_voltag("HOMEL9")
        .unwrap()
        .unwrap();
    assert_eq!(
        unchanged.cartridge_generation.as_deref(),
        Some("L8"),
        "D-C3a-2d-1: refused increase leaves generation unchanged"
    );
    drop(state);
    let source = root.path().join("hello.txt");
    std::fs::write(&source, b"standalone member roundtrip").unwrap();
    let result = run(&["put", source.to_str().unwrap()]);
    let object = result["objects"][0]["object_id"].as_str().unwrap();
    let destination = root.path().join("restore");
    run(&["get", object, "--out", destination.to_str().unwrap()]);
    assert_eq!(
        std::fs::read(destination.join("hello.txt")).unwrap(),
        b"standalone member roundtrip"
    );
    let config_path = root.path().join("state/rem/config.toml");
    let config = remanence_state::load_config(&config_path).unwrap();
    let mut index = remanence_state::projector::open(&config.index.sqlite_path)
        .map(|catalog| catalog.write_handle())
        .unwrap();
    let tape = index.get_tape_by_voltag("HOMEL9").unwrap().unwrap();
    index
        .record_tape_io_fence(remanence_state::TapeIoFenceInput {
            tape_uuid: tape.tape_uuid.as_slice().try_into().unwrap(),
            barcode: Some("HOMEL9".into()),
            reason: "test_uncertain_write".into(),
            evidence_json: None,
        })
        .unwrap();
    drop(index);
    run(&["tape", "release"]);
    let index = remanence_state::projector::open(&config.index.sqlite_path)
        .map(|catalog| catalog.write_handle())
        .unwrap();
    assert_eq!(
        index.list_active_tape_io_fences().unwrap().len(),
        1,
        "release must not clear quarantine"
    );
    drop(index);
    let (code, health) = run_result(&["doctor"]);
    assert_ne!(code, ExitCode::SUCCESS);
    assert_eq!(health["ok"], false);
    assert!(health["error"].as_str().unwrap().starts_with("not ready: "));
    assert!(health["result"]["checks"].is_array());
    let health = &health["result"];
    assert_eq!(health["drives"][0]["ownership"], "standalone");
    assert_eq!(
        health["state_dir"],
        root.path().join("state/rem").to_str().unwrap()
    );
    let before_capture = world.lock().unwrap().command_log.len();
    let capture = root.path().join("diagnostics.tar");
    run(&["diagnostics", "capture", "--out", capture.to_str().unwrap()]);
    assert!(std::fs::metadata(&capture).unwrap().len() > 0);
    assert!(
        world.lock().unwrap().command_log[before_capture..]
            .iter()
            .all(|command| matches!(command.opcode, 0x12 | 0x1a | 0x4d)),
        "diagnostics must never read tape data or position tape"
    );
}

/// Exercise the real binary selector, including Clap's alternate help spelling.
#[test]
fn every_new_verb_routes_help_through_the_entry_point() {
    let home = tempfile::tempdir().unwrap();
    let verbs = [
        vec!["doctor"],
        vec!["drives"],
        vec!["diagnostics", "capture"],
        vec!["pool", "new"],
        vec!["tape", "identify"],
        vec!["tape", "init"],
        vec!["tape", "adopt"],
        vec!["tape", "verify"],
        vec!["tape", "restore"],
        vec!["tape", "finalize"],
        vec!["tape", "assign-pool"],
        vec!["tape", "rebind"],
        vec!["tape", "set-generation"],
        vec!["tape", "import-journals"],
        vec!["tape", "release"],
        vec!["put"],
        vec!["get"],
    ];
    for verb in verbs {
        for prefix in [false, true] {
            let mut args = vec![];
            if prefix {
                args.push("help");
            }
            args.extend_from_slice(&verb);
            if !prefix {
                args.push("--help");
            }
            let result = std::process::Command::new(env!("CARGO_BIN_EXE_rem"))
                .env("REM_TEST_NO_LIVE_SCSI", "1")
                .env("HOME", home.path())
                .env("XDG_STATE_HOME", home.path())
                .env(
                    "REM_TEST_SYSTEM_CONFIG",
                    home.path().join("absent-system.toml"),
                )
                .args(&args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            let help = String::from_utf8(result.stdout).unwrap();
            let library_option = match verb.as_slice() {
                ["put"] | ["get"] | ["tape", "finalize"] => Some("--endpoint"),
                ["tape", "init"] => Some("--library"),
                _ => None,
            };
            if let Some(option) = library_option {
                assert!(help.contains(option), "{args:?}: {help}");
                assert!(
                    help.trim_end().ends_with("For a standalone drive: rem setup, or pass --device PATH --allow-device SERIAL."),
                    "library help follows library routing"
                );
            } else {
                assert!(help.contains("--allow-device"), "{args:?}: {help}");
            }
            if verb == ["pool", "new"] {
                for expected in [
                    "custom:128,4,1",
                    "1 MiB",
                    "512 MiB",
                    "256 KiB",
                    "--scheme default",
                ] {
                    assert!(
                        help.contains(expected),
                        "{args:?}: missing {expected}: {help}"
                    );
                }
            }
        }
    }
}

/// A literal operand named help must reach the library parser/runtime without
/// requiring a standalone device. No hardware or daemon is needed for refusal.
#[test]
fn literal_help_operands_keep_library_entry_point_routing() {
    let root = tempfile::tempdir().unwrap();
    let endpoint = format!("unix:{}", root.path().join("absent.sock").display());
    let get_error = format!("connect daemon at {endpoint}");
    for (args, expected) in [
        (vec!["put", "help", "--pool", "example"], "stat help"),
        (
            vec!["get", "help", "--dest", "out", "--endpoint", &endpoint],
            get_error.as_str(),
        ),
        (
            vec!["tape", "init", "help", "--config", "missing.toml"],
            "read config at missing.toml",
        ),
        (vec!["tape", "finalize", "--reason", "help"], "--tape-uuid"),
    ] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_TEST_NO_LIVE_SCSI", "1")
            .env("HOME", root.path())
            .env("XDG_STATE_HOME", root.path())
            .env(
                "REM_TEST_SYSTEM_CONFIG",
                root.path().join("absent-system.toml"),
            )
            .current_dir(root.path())
            .args(&args)
            .output()
            .unwrap();
        assert!(
            !result.status.success(),
            "{args:?}: expected library refusal"
        );
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            output.contains(expected),
            "{args:?}: missing {expected}: {output}"
        );
        assert!(!output.contains("requires --device"), "{args:?}: {output}");
    }
}

/// Discovery supplies the serial for changers and installed library drives too.
#[test]
fn diagnostics_accepts_discovered_library_device_serials() {
    use remanence_chaos::model::{DeviceRole, ModelTransport, VirtualWorld};
    use std::sync::{Arc, Mutex};
    let world = Arc::new(Mutex::new(VirtualWorld::single_drive(
        "CAPTURE-CHANGER",
        0x100,
        "CAPTURE-DRIVE",
        0x400,
        0,
    )));
    for (device, serial) in [
        ("/dev/capture-changer", "CAPTURE-CHANGER"),
        ("/dev/capture-drive", "CAPTURE-DRIVE"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("capture.tar");
        let args = [
            "rem",
            "--json",
            "--allow-untrusted-state-volume",
            "--device",
            device,
            "--allow-device",
            serial,
            "diagnostics",
            "capture",
            "--out",
            target.to_str().unwrap(),
        ];
        let mut out = Vec::new();
        let mut errors = Vec::new();
        let code = remanence_cli::run_with_standalone_test_io(
            &args,
            root.path(),
            root.path(),
            &root.path().join("missing"),
            &root.path().join("locks"),
            ["/dev/capture-changer", "/dev/capture-drive"]
                .iter()
                .map(|p| remanence_library::DeviceAttachment {
                    sg_path: p.into(),
                    sysfs_path: format!("/sys{p}").into(),
                })
                .collect(),
            |path: &Path| {
                Ok(Box::new(ModelTransport::new(
                    Arc::clone(&world),
                    if path.ends_with("capture-changer") {
                        DeviceRole::Changer
                    } else {
                        DeviceRole::Drive { bay: 0x100 }
                    },
                ))
                    as Box<dyn remanence_library::SgTransport>)
            },
            &mut out,
            &mut errors,
        );
        assert_eq!(
            code,
            ExitCode::SUCCESS,
            "{} {}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&errors)
        );
        assert!(std::fs::metadata(target).unwrap().len() > 0);
    }
}

/// A bootstrap uses the requested geometry; a failed write holds the drive before another init can prepare.
#[test]
fn init_geometry_and_failed_bootstrap_are_guarded() {
    use remanence_chaos::model::{DeviceRole, ModelTransport, VirtualTape, VirtualWorld};
    use std::sync::{Arc, Mutex};
    for fail in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut model = VirtualWorld::single_drive("UNEXPOSED", 0x100, "HOME-DRIVE", 0x400, 0);
        model.put_tape_in_drive(
            0x100,
            "HOMEL9",
            None,
            VirtualTape::empty(128 * 1024 * 1024, 262144),
        );
        let world = Arc::new(Mutex::new(model));
        let run = |extra: &[&str]| {
            let mut args = vec!["rem", "--json", "--allow-untrusted-state-volume"];
            args.extend_from_slice(extra);
            let mut out = Vec::new();
            let mut errors = Vec::new();
            let code = remanence_cli::run_with_standalone_test_io(
                &args,
                root.path(),
                &root.path().join("state"),
                &root.path().join("absent"),
                &root.path().join("locks"),
                vec![remanence_library::DeviceAttachment {
                    sg_path: "/dev/home-model".into(),
                    sysfs_path: "/sys/home-model".into(),
                }],
                |_: &Path| {
                    Ok(Box::new(RemovalTransport {
                        inner: ModelTransport::new(
                            Arc::clone(&world),
                            DeviceRole::Drive { bay: 0x100 },
                        ),
                        config: root.path().join("state/rem/config.toml"),
                        fail_writes: fail,
                        check_all_writes: true,
                        writes_observed: 0,
                        world: world.clone(),
                        bootstrap_step: 0,
                        init_probe: false,
                        init_exit: None,
                        init_fault: false,
                    })
                        as Box<dyn remanence_library::SgTransport>)
                },
                &mut out,
                &mut errors,
            );
            let response: serde_json::Value = serde_json::from_slice(&out)
                .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&errors)));
            (code, response)
        };
        let (code, output) = run(&["pool", "new", "library-geometry", "--scheme", "default"]);
        assert_eq!(code, ExitCode::SUCCESS, "{output}");
        let init = [
            "tape",
            "init",
            "--device",
            "/dev/home-model",
            "--allow-device",
            "HOME-DRIVE",
            "--label",
            "HOMEL9",
            "--generation",
            "L9",
            "--pool",
            "library-geometry",
            "--block-size",
            "1048576",
        ];
        let (code, output) = run(&init);
        let config =
            remanence_state::load_config(root.path().join("state/rem/config.toml")).unwrap();
        let index = remanence_state::projector::open(&config.index.sqlite_path)
            .map(|catalog| catalog.write_handle())
            .unwrap();
        if fail {
            use remanence_state::library_log::{DiagnosticEvent, DiagnosticValue};
            assert_ne!(code, ExitCode::SUCCESS, "{output}");
            let text = output["error"].as_str().expect("the error is a string");
            assert!(
                !text.contains("cannot durably record standalone write uncertainty"),
                "{text}"
            );
            assert_eq!(index.list_active_tape_io_fences().unwrap().len(), 0);
            assert!(index.get_tape_by_voltag("HOMEL9").unwrap().is_none());
            drop(index);
            let config_path = root.path().join("state/rem/config.toml");
            let records = ruling24_library_records(&config_path);
            assert!(!records
                .iter()
                .filter_map(|r| r.diagnostic())
                .any(|d| d.event == DiagnosticEvent::RefusalRecorded));
            let holds = {
                let state =
                    remanence_state::StateHandle::open_from_config_file(&config_path).unwrap();
                assert!(!state.library_runtime().motion_fenced());
                state.library_runtime().standalone_drive_holds().unwrap()
            };
            assert_eq!(holds.len(), 1);
            assert_eq!(holds[0].drive_serial, "HOME-DRIVE");
            assert_eq!(
                holds[0].cause,
                remanence_state::library_log::FenceCause::TransferError
            );
            let (code, output) = run(&init);
            assert_ne!(code, ExitCode::SUCCESS, "{output}");
            let text = output["error"].as_str().expect("the error is a string");
            assert!(
                text.starts_with(&format!(
                    "DriveFenced: drive HOME-DRIVE library:{}",
                    holds[0].fence
                )),
                "{text}"
            );
            let records = ruling24_library_records(&config_path);
            let refusals: Vec<_> = records
                .iter()
                .filter_map(|r| r.diagnostic())
                .filter(|d| d.event == DiagnosticEvent::RefusalRecorded)
                .collect();
            assert_eq!(refusals.len(), 1);
            let refusal = refusals[0];
            assert_eq!(refusal.subject_kind.as_str(), "tape");
            assert!(refusal.subject_id.is_none());
            assert_eq!(
                refusal
                    .detail
                    .0
                    .iter()
                    .map(|e| (e.0.as_str(), e.1.clone()))
                    .collect::<Vec<_>>(),
                vec![
                    ("code", DiagnosticValue::Unsigned(12)),
                    ("name", DiagnosticValue::Text("DriveFenced".into())),
                ]
            );
            let index = remanence_state::projector::open(&config.index.sqlite_path)
                .map(|catalog| catalog.write_handle())
                .unwrap();
            assert_eq!(index.list_active_tape_io_fences().unwrap().len(), 0);
            assert!(index.get_tape_by_voltag("HOMEL9").unwrap().is_none());
        } else {
            assert_eq!(code, ExitCode::SUCCESS, "{output}");
            let tape = index.get_tape_by_voltag("HOMEL9").unwrap().unwrap();
            assert_eq!(tape.block_size, Some(1048576));
            assert_eq!(tape.stripes_per_neighborhood, Some(128));
        }
    }
}

/// Informational skips remain complete and readable in both CLI output modes.
#[test]
fn skipped_disk_is_informational_without_any_tape_endpoints() {
    for json in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let mut args = vec!["rem", "--allow-untrusted-state-volume", "drives"];
        if json {
            args.push("--json");
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = remanence_cli::run_with_standalone_test_enumeration(
            &args,
            temp.path(),
            &temp.path().join("state"),
            &temp.path().join("absent"),
            &temp.path().join("locks"),
            remanence_library::sysfs::DeviceEnumeration {
                devices: vec![],
                warnings: vec![remanence_library::DiscoveryWarning::NotTapeOrChanger {
                    path: "/dev/sg2".into(),
                    peripheral_type: 0,
                }],
            },
            |_: &Path| panic!("disk must never be opened"),
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(
            code,
            ExitCode::SUCCESS,
            "{}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(String::from_utf8_lossy(&stderr).contains("skipped /dev/sg2: disk (type 0)"));
        if json {
            let response: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(response["result"]["complete"], true, "{response}");
            assert_eq!(
                response["result"]["warnings"],
                serde_json::json!(["skipped /dev/sg2: disk (type 0)"])
            );
        }
    }
}

/// Persistent virtual media with fresh production dispatch and state locks per invocation.
struct VersionFixture {
    interrupt_finalize: bool,
    fail_writes: bool,
    home_default: bool,
    terminal_input: bool,
    fail_after_path: std::sync::Mutex<Option<String>>,
    root: tempfile::TempDir,
    world: std::sync::Arc<std::sync::Mutex<remanence_chaos::model::VirtualWorld>>,
}
impl VersionFixture {
    fn new() -> Self {
        Self::with_parity(true)
    }

    fn with_parity(parity: bool) -> Self {
        let fixture = Self {
            interrupt_finalize: false,
            fail_writes: false,
            home_default: false,
            terminal_input: false,
            fail_after_path: std::sync::Mutex::new(None),
            root: tempfile::tempdir().unwrap(),
            world: std::sync::Arc::new(std::sync::Mutex::new(
                remanence_chaos::model::VirtualWorld::single_drive(
                    "UNEXPOSED",
                    0x100,
                    "HOME-DRIVE",
                    0x400,
                    0,
                ),
            )),
        };
        fixture.new_tape("FIRST");
        if !parity {
            fixture.ok(&["pool", "new", "unused", "--scheme", "none"]);
            let text = std::fs::read_to_string(fixture.config())
                .unwrap()
                .replace("custom:128,4,1", "none");
            std::fs::write(fixture.config(), text).unwrap();
        }
        fixture.ok(&["tape", "init", "--label", "FIRST", "--generation", "L9"]);
        fixture
    }
    /// Start both transports on the initialized tape with the production shared runtime.
    /// Keep the returned state handle alive until the daemon and its services are dropped.
    fn daemon_state(
        &self,
        mode: remanence_state::AppendStagingMode,
    ) -> (remanence_state::StateHandle, remanence_api::ApiState) {
        let f = self;
        let handle = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
        let mut config = handle.config().clone();
        // The daemon owns a real changer slot for mount and shutdown dismount.
        {
            let mut world = f.world.lock().unwrap();
            let tape = world.tapes.remove("FIRST").unwrap();
            *world = remanence_chaos::model::VirtualWorld::single_drive(
                "UNEXPOSED",
                0x100,
                "HOME-DRIVE",
                0x400,
                1,
            );
            world.put_tape_in_drive(0x100, "FIRST", Some(0x400), tape);
        }
        let library = f.world.lock().unwrap().library_snapshot();
        config.libraries = vec![remanence_state::LibraryConfig {
            serial: library.serial.clone(),
            allow_derived_drive_identity: false,
        }];
        config.standalone_drives.clear();
        config.daemon.append_staging_mode = mode;
        config.daemon.append_ring_bytes = 1024 * 1024;
        config.daemon.drive_idle_unload_seconds = 0;
        let spool = f.root.path().join("spool");
        std::fs::create_dir_all(&spool).unwrap();
        let world = f.world.clone();
        let state = remanence_api::ApiState::with_drive_pool_opener(
            handle.projection_client(),
            &config,
            remanence_library::DiscoveryReport {
                libraries: vec![library.clone()],
                unattached_drives: vec![],
                warnings: vec![],
                complete: true,
                incomplete_evidence: vec![],
            },
            remanence_library::StaticAllowlist::new([library.serial.as_str()]),
            spool,
            16 * 1024 * 1024,
            move |library, policy| {
                let world = world.clone();
                library.open_with(policy, move |path| {
                    let role = world
                        .lock()
                        .unwrap()
                        .role_for_path(path)
                        .expect("model device");
                    Ok(Box::new(remanence_chaos::model::ModelTransport::new(
                        world.clone(),
                        role,
                    )))
                })
            },
        )
        .unwrap();
        (handle, state)
    }
    fn new_tape(&self, label: &str) {
        self.world.lock().unwrap().put_tape_in_drive(
            0x100,
            label,
            None,
            remanence_chaos::model::VirtualTape::empty(256 * 1024 * 1024, 262144),
        );
    }
    fn config(&self) -> std::path::PathBuf {
        self.root.path().join("state/rem/config.toml")
    }
    fn index(&self) -> remanence_state::CatalogIndex {
        let config = remanence_state::load_config(self.config()).unwrap();
        remanence_state::projector::open(config.index.sqlite_path)
            .map(|catalog| catalog.write_handle())
            .unwrap()
    }
    fn writes(&self) -> usize {
        self.world
            .lock()
            .unwrap()
            .command_log
            .iter()
            .filter(|c| matches!(c.opcode, 0x0a | 0x10))
            .count()
    }
    fn run(&self, extra: &[&str], json: bool) -> (ExitCode, String, String) {
        self.run_with_mutation(extra, json, None)
    }
    fn run_with_mutation(
        &self,
        extra: &[&str],
        json: bool,
        mutation: Option<(std::path::PathBuf, Vec<u8>, bool)>,
    ) -> (ExitCode, String, String) {
        let mut args = vec!["rem", "--allow-untrusted-state-volume"];
        if json {
            args.push("--json");
        }
        if !self.home_default
            && !matches!(extra[0], "pool" | "list" | "setup")
            && !extra.starts_with(&["tape", "quarantine"])
        {
            args.extend([
                "--device",
                "/dev/home-model",
                "--allow-device",
                "HOME-DRIVE",
            ]);
        }
        args.extend_from_slice(extra);
        let mut out = Vec::new();
        let mut errors = Vec::new();
        let mutation = std::sync::Arc::new(std::sync::Mutex::new(mutation));
        let code = remanence_cli::run_with_standalone_test_input(
            &args,
            self.root.path(),
            &self.root.path().join("state"),
            &self.root.path().join("absent"),
            &self.root.path().join("locks"),
            vec![remanence_library::DeviceAttachment {
                sg_path: "/dev/home-model".into(),
                sysfs_path: "/sys/home-model".into(),
            }],
            |_: &Path| {
                Ok(Box::new(VersionMutationTransport {
                    interrupt_write: self.interrupt_finalize,
                    fail_after_path: self.fail_after_path.lock().unwrap().clone(),
                    inner: RemovalTransport {
                        inner: remanence_chaos::model::ModelTransport::new(
                            std::sync::Arc::clone(&self.world),
                            remanence_chaos::model::DeviceRole::Drive { bay: 0x100 },
                        ),
                        config: self.config(),
                        fail_writes: self.fail_writes,
                        check_all_writes: !extra.starts_with(&["tape", "finalize"]),
                        writes_observed: 0,
                        world: self.world.clone(),
                        bootstrap_step: 0,
                        init_probe: false,
                        init_exit: None,
                        init_fault: false,
                    },
                    mutation: std::sync::Arc::clone(&mutation),
                })
                    as Box<dyn remanence_library::SgTransport>)
            },
            &mut out,
            &mut errors,
            self.terminal_input,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(errors).unwrap(),
        )
    }
    fn envelope(text: &str) -> serde_json::Value {
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("each stdout line is JSON"))
            .collect();
        let envelope = lines.last().expect("final envelope").clone();
        if let Some(receipts) = envelope["result"]["receipts"]
            .as_array()
            .filter(|_| envelope["result"]["summary"].is_object())
        {
            assert_eq!(&lines[..receipts.len()], receipts);
            assert_eq!(lines[receipts.len()], envelope["result"]["summary"]);
        }
        envelope
    }
    fn ok(&self, args: &[&str]) -> serde_json::Value {
        let (code, out, errors) = self.run(args, true);
        assert_eq!(code, ExitCode::SUCCESS, "{args:?}\n{out}\n{errors}");
        Self::envelope(&out)["result"].clone()
    }
}

/// Change a source after version preparation but before the admitted writer opens it.
type SourceMutation = (std::path::PathBuf, Vec<u8>, bool);

struct VersionMutationTransport {
    interrupt_write: bool,
    fail_after_path: Option<String>,
    inner: RemovalTransport,
    mutation: std::sync::Arc<std::sync::Mutex<Option<SourceMutation>>>,
}
impl remanence_library::SgTransport for VersionMutationTransport {
    fn execute_in(
        &mut self,
        cdb: &[u8],
        buf: &mut [u8],
    ) -> Result<remanence_library::transport::TransferOutcome, remanence_library::ScsiError> {
        self.inner.execute_in(cdb, buf)
    }
    fn execute_out(
        &mut self,
        cdb: &[u8],
        buf: &[u8],
    ) -> Result<remanence_library::transport::TransferOutcome, remanence_library::ScsiError> {
        // Fresh admission has succeeded before this Bootstrap dispatch, and
        // the object source is opened only after session open returns.
        if cdb[0] == 0x0a && remanence_parity::bootstrap::parse_bootstrap_block(buf).is_ok() {
            if let Some((path, bytes, replace)) = self.mutation.lock().unwrap().take() {
                if replace {
                    std::fs::remove_file(&path).unwrap();
                }
                std::fs::write(path, bytes).unwrap();
            }
        }
        assert!(
            !(self.interrupt_write && cdb[0] == 0x0a),
            "injected interruption before finalization media write"
        );
        if cdb[0] == 0x0a {
            if let Some(path) = &self.fail_after_path {
                let config = remanence_state::load_config(&self.inner.config).unwrap();
                let index = remanence_state::projector::open(config.index.sqlite_path)
                    .map(|catalog| catalog.write_handle())
                    .unwrap();
                if !index
                    .list_committed_versions_by_path("default", path)
                    .unwrap()
                    .is_empty()
                {
                    self.inner.fail_writes = true;
                }
            }
        }
        self.inner.execute_out(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), remanence_library::ScsiError> {
        self.inner.execute_none(cdb)
    }
    fn set_timeout_for(&mut self, class: remanence_library::TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}

/// Occupied tapes report physical instances for both pool-change commands.
#[test]
fn occupied_tape_pool_changes_quote_instance_refusal() {
    let f = VersionFixture::new();
    let source = f.root.path().join("occupied.txt");
    std::fs::write(&source, b"occupied").unwrap();
    let written = f.ok(&["put", source.to_str().unwrap()]);
    assert_eq!(written["summary"]["written"], 1);
    let uuid = f.ok(&["tape", "identify"])["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    f.ok(&["pool", "new", "offsite"]);
    // D-L2-CLI-1-1: state.rs:749 adds this redundant facade clause;
    // its removal is a CLI-message row for the next landing.
    let expected = format!(
        "tape pool assignment conflict: tape {uuid} holds 1 committed instances; a tape holding data cannot change pool; it can only be retired"
    );
    for args in [
        vec!["tape", "assign-pool", "--pool", "offsite"],
        vec!["tape", "assign-pool", "--unassign"],
    ] {
        let (code, output, errors) = f.run(&args, true);
        assert_ne!(code, ExitCode::SUCCESS, "{output}\n{errors}");
        assert_eq!(VersionFixture::envelope(&output)["error"], expected);
    }
    assert_eq!(f.ok(&["tape", "identify"])["pool"], "default");
}

/// Standalone put succeeds when only the Medium Configuration page types the cartridge.
#[test]
fn put_writes_when_header_does_not_type_cartridge() {
    let f = VersionFixture::new();
    f.world
        .lock()
        .unwrap()
        .drive_states
        .get_mut(&0x100)
        .unwrap()
        .medium_type_reporting = remanence_chaos::model::MediumTypeReporting::ConfigurationPage;
    let source = f.root.path().join("untyped.txt");
    std::fs::write(&source, b"rewritable cartridge with untyped header").unwrap();
    let before = f.writes();
    let written = f.ok(&["put", source.to_str().unwrap()]);
    assert_eq!(written["summary"]["written"], 1);
    assert!(f.writes() > before, "put must dispatch media writes");
}

#[test]
fn put_versions_are_pool_scoped_and_get_is_loaded_tape_scoped() {
    let f = VersionFixture::new();
    let directory = f.root.path().join("photos");
    std::fs::create_dir(&directory).unwrap();
    let source = directory.join("a.txt");
    std::fs::write(&source, b"A").unwrap();
    std::fs::write(directory.join("b.txt"), b"unchanged").unwrap();
    std::os::unix::fs::symlink(&source, directory.join("link")).unwrap();
    let args = ["put", directory.to_str().unwrap()];
    let first = f.ok(&args);
    assert_eq!(first["summary"]["written"], 2);
    assert_eq!(first["summary"]["skipped"], 1);
    let original = first["receipts"][0]["object_id"].as_str().unwrap();
    let before = f.writes();
    let (code, human, errors) = f.run(&args, false);
    assert_eq!(code, ExitCode::SUCCESS, "{human}\n{errors}");
    println!("HUMAN PUT TRANSCRIPT\n{human}");
    assert!(human.contains("Total: 0 written, 2 already_stored, 1 skipped"));
    assert_eq!(f.writes(), before);
    std::fs::write(&source, b"B").unwrap();
    let changed = f.ok(&args);
    assert_eq!(changed["summary"]["written"], 1);
    assert_eq!(changed["summary"]["already_stored"], 1);
    assert_ne!(changed["receipts"][0]["object_id"], original);
    let out = f.root.path().join("newest");
    f.ok(&["get", "photos/a.txt", "--out", out.to_str().unwrap()]);
    assert_eq!(std::fs::read(out.join("photos/a.txt")).unwrap(), b"B");
    let out = f.root.path().join("older");
    f.ok(&[
        "get",
        "photos/a.txt",
        "--version",
        original,
        "--out",
        out.to_str().unwrap(),
    ]);
    assert_eq!(std::fs::read(out.join("photos/a.txt")).unwrap(), b"A");
    std::fs::write(&source, b"A").unwrap();
    let third = f.ok(&args);
    assert_eq!(third["summary"]["written"], 1);
    assert_ne!(third["receipts"][0]["object_id"], original);
    assert_eq!(
        f.index()
            .list_committed_versions_by_path("default", "photos/a.txt")
            .unwrap()
            .len(),
        3
    );
    let out = f.root.path().join("third");
    f.ok(&["get", "photos/a.txt", "--out", out.to_str().unwrap()]);
    assert_eq!(std::fs::read(out.join("photos/a.txt")).unwrap(), b"A");
    f.new_tape("SECOND");
    f.ok(&["tape", "init", "--label", "SECOND", "--generation", "L9"]);
    let before = f.writes();
    let (code, json, errors) = f.run(&args, true);
    assert_eq!(code, ExitCode::SUCCESS, "{json}\n{errors}");
    println!("JSON PUT TRANSCRIPT\n{json}");
    let skipped = VersionFixture::envelope(&json);
    assert_eq!(skipped["result"]["receipts"][0]["label"], "FIRST");
    assert_eq!(skipped["result"]["summary"]["written"], 0);
    assert_eq!(f.writes(), before);
    let (code, refusal, _) = f.run(
        &["get", "photos/a.txt", "--out", out.to_str().unwrap()],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    let refusal = VersionFixture::envelope(&refusal);
    assert!(refusal["error"]
        .as_str()
        .unwrap()
        .contains("is not on this tape; it is on FIRST ("));
    let stored_id = skipped["result"]["receipts"][0]["object_id"]
        .as_str()
        .unwrap();
    let (code, refusal, _) = f.run(&["get", stored_id, "--out", out.to_str().unwrap()], true);
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(VersionFixture::envelope(&refusal)["error"]
        .as_str()
        .unwrap()
        .contains("is not on this tape; it is on FIRST ("));
    let (code, refusal, _) = f.run(&["put", source.to_str().unwrap(), "--tape", "FIRST"], true);
    assert!(
        refusal.contains("requested tape FIRST differs from loaded tape SECOND"),
        "{refusal}"
    );
    assert!(VersionFixture::envelope(&refusal)["result"]["summary"]["failed"].is_object());
    assert_ne!(code, ExitCode::SUCCESS);
    assert_eq!(f.writes(), before);
    f.ok(&["pool", "new", "offsite"]);
    f.ok(&["tape", "assign-pool", "--pool", "offsite"]);
    let second_pool = f.ok(&args);
    assert_eq!(second_pool["summary"]["written"], 2);
    assert_eq!(second_pool["receipts"][0]["label"], "SECOND");
}

#[test]
fn put_partial_failure_preserves_receipts_and_summary() {
    let f = VersionFixture::new();
    let source = f.root.path().join("first.txt");
    std::fs::write(&source, b"committed").unwrap();
    let missing = f.root.path().join("missing.txt");
    let (code, output, _) = f.run(
        &["put", source.to_str().unwrap(), missing.to_str().unwrap()],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    let envelope = VersionFixture::envelope(&output);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["result"]["receipts"][0]["event"], "written");
    assert_eq!(envelope["result"]["summary"]["written"], 1);
    assert_eq!(
        envelope["result"]["summary"]["failed"]["path"],
        "missing.txt"
    );
    assert!(envelope["result"]["summary"]["next"].is_null());
    assert_eq!(
        f.index()
            .list_committed_versions_by_path("default", "first.txt")
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn prepared_source_mutations_never_report_false_success() {
    for (bytes, replace) in [
        (b"BBBB".to_vec(), false),
        (b"growth".to_vec(), false),
        (b"x".to_vec(), false),
        (b"CCCC".to_vec(), true),
        (vec![b'B'; 2 * 1024 * 1024], false),
    ] {
        let f = VersionFixture::new();
        let source = f.root.path().join("file.txt");
        std::fs::write(
            &source,
            vec![b'A'; if bytes.len() > 1024 { bytes.len() } else { 4 }],
        )
        .unwrap();
        let (code, output, _) = f.run_with_mutation(
            &["put", source.to_str().unwrap()],
            true,
            Some((source.clone(), bytes.clone(), replace)),
        );
        assert_eq!(
            std::fs::read(&source).unwrap(),
            bytes,
            "mutation hook must run: {output}"
        );
        assert_ne!(code, ExitCode::SUCCESS, "{output}");
        if bytes.len() > 1024 {
            assert!(
                f.index().list_active_tape_io_fences().unwrap().is_empty(),
                "a durable live ending names the streamed mutation without a fence"
            );
        }
        let envelope = VersionFixture::envelope(&output);
        assert_eq!(envelope["result"]["summary"]["written"], 0);
        assert_eq!(envelope["result"]["summary"]["failed"]["path"], "file.txt");
        assert!(f
            .index()
            .list_committed_versions_by_path("default", "file.txt")
            .unwrap()
            .is_empty());
    }
}

#[test]
fn checkpoints_restore_versions_after_projection_loss_and_full_rebuild() {
    for (encrypted, parity) in [(false, true), (true, true), (false, false), (true, false)] {
        let f = VersionFixture::with_parity(parity);
        let source = f.root.path().join("file.txt");
        std::fs::write(&source, b"checkpoint authority").unwrap();
        let primary =
            remanence_aead::RecipientPrivateKey::new([0x31; 16], "primary", [0x51; 32]).unwrap();
        let recovery =
            remanence_aead::RecipientPrivateKey::new([0x32; 16], "recovery", [0x52; 32]).unwrap();
        let recipient = f.root.path().join("primary.remr");
        let recovery_path = f.root.path().join("recovery.remr");
        std::fs::write(
            &recipient,
            primary.public_key(0).unwrap().serialize().unwrap(),
        )
        .unwrap();
        std::fs::write(
            &recovery_path,
            recovery.public_key(1).unwrap().serialize().unwrap(),
        )
        .unwrap();
        let mut args = vec!["put", source.to_str().unwrap()];
        if encrypted {
            args.extend([
                "--recipient",
                recipient.to_str().unwrap(),
                "--recipient",
                recovery_path.to_str().unwrap(),
            ]);
        }
        let config = remanence_state::load_config(f.config()).unwrap();
        let before_write = f.root.path().join("projection-before-write.sqlite");
        std::fs::copy(&config.index.sqlite_path, &before_write).unwrap();
        let written = f.ok(&args);
        let id = written["receipts"][0]["object_id"].as_str().unwrap();
        let expected = f.index().get_native_object(id).unwrap().unwrap();
        let timestamp = time::OffsetDateTime::parse(
            &expected.created_at_utc,
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        assert_eq!(timestamp.offset(), time::UtcOffset::UTC);
        assert_eq!(
            timestamp
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap(),
            expected.created_at_utc
        );
        let files = f.index().list_native_object_files(id).unwrap();
        let versions = f
            .index()
            .list_committed_versions_by_path("default", "file.txt")
            .unwrap();
        assert!(expected
            .caller_object_id
            .as_deref()
            .unwrap()
            .starts_with("put:"));
        // Preserve journal authority but remove the SQLite object projection.
        let text = std::fs::read_to_string(f.config())
            .unwrap()
            .replace("[journal]\n", "[journal]\nrequire_trusted_volume = false\n");
        std::fs::write(f.config(), text).unwrap();
        std::fs::copy(&before_write, &config.index.sqlite_path).unwrap();
        assert!(f.index().get_native_object(id).unwrap().is_none());
        let before = f.writes();
        for _ in 0..2 {
            let replayed = f.ok(&args);
            assert_eq!(replayed["summary"]["written"], 0);
            assert_eq!(replayed["receipts"][0]["object_id"], id);
            assert_eq!(f.writes(), before);
        }
        assert_eq!(f.index().get_native_object(id).unwrap().unwrap(), expected);
        assert_eq!(f.index().list_native_object_files(id).unwrap(), files);
        // Exercise the public rebuild command, including parity journal replay.
        let rebuilt = std::process::Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_TEST_NO_LIVE_SCSI", "1")
            .args([
                "rebuild-catalog-from-journals",
                "--config",
                f.config().to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            rebuilt.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&rebuilt.stdout),
            String::from_utf8_lossy(&rebuilt.stderr)
        );
        assert_eq!(f.index().get_native_object(id).unwrap().unwrap(), expected);
        assert_eq!(f.index().list_native_object_files(id).unwrap(), files);
        assert_eq!(
            f.index()
                .list_committed_versions_by_path("default", "file.txt")
                .unwrap(),
            versions
        );
    }
}

#[test]
fn media_failure_after_first_commit_keeps_the_written_receipt() {
    let f = VersionFixture::new();
    let first = f.root.path().join("first.txt");
    let second = f.root.path().join("second.txt");
    std::fs::write(&first, b"committed").unwrap();
    std::fs::write(&second, b"fails on media").unwrap();
    *f.fail_after_path.lock().unwrap() = Some("first.txt".into());
    let (code, output, _) = f.run(
        &["put", first.to_str().unwrap(), second.to_str().unwrap()],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS, "{output}");
    let envelope = VersionFixture::envelope(&output);
    assert_eq!(envelope["result"]["receipts"].as_array().unwrap().len(), 1);
    assert_eq!(envelope["result"]["receipts"][0]["event"], "written");
    assert_eq!(envelope["result"]["summary"]["written"], 1);
    assert_eq!(
        envelope["result"]["summary"]["failed"]["path"],
        "second.txt"
    );
    assert!(f
        .index()
        .list_committed_versions_by_path("default", "second.txt")
        .unwrap()
        .is_empty());
    *f.fail_after_path.lock().unwrap() = None;
    let before = f.writes();
    let (code, output, _) = f.run(&["put", first.to_str().unwrap()], true);
    assert_eq!(
        code,
        ExitCode::SUCCESS,
        "a durable live ending permits an all-skip retry: {output}"
    );
    assert_eq!(f.writes(), before);
    assert!(f.index().list_active_tape_io_fences().unwrap().is_empty());
}

/// Representation changes create versions even when the plaintext is unchanged.
#[test]
fn representation_changes_are_versions_and_get_selectors_normalize() {
    let f = VersionFixture::new();
    let source = f.root.path().join("file.txt");
    std::fs::write(&source, b"same bytes").unwrap();
    assert_eq!(
        f.ok(&["put", source.to_str().unwrap()])["receipts"][0]["reason"],
        "new"
    );
    for round in [1u8, 2] {
        let mut paths = Vec::new();
        for slot in [0u8, 1] {
            let key = remanence_aead::RecipientPrivateKey::new(
                [round * 10 + slot; 16],
                "recipient",
                [round * 10 + slot; 32],
            )
            .unwrap();
            let path = f.root.path().join(format!("key{slot}.remr"));
            std::fs::write(&path, key.public_key(slot).unwrap().serialize().unwrap()).unwrap();
            paths.push(path);
        }
        let args = [
            "put",
            source.to_str().unwrap(),
            "--recipient",
            paths[0].to_str().unwrap(),
            "--recipient",
            paths[1].to_str().unwrap(),
        ];
        let result = f.ok(&args);
        assert_eq!(result["receipts"][0]["reason"], "representation_changed");
        assert_eq!(f.ok(&args)["receipts"][0]["event"], "already_stored");
    }
    let versions = f
        .index()
        .list_committed_versions_by_path("default", "file.txt")
        .unwrap();
    assert_eq!(versions.len(), 3);
    for (n, selector) in ["file.txt", "./file.txt", "/file.txt"].iter().enumerate() {
        let out = f.root.path().join(format!("out{n}"));
        f.ok(&[
            "get",
            selector,
            "--version",
            &versions[2].object_id,
            "--out",
            out.to_str().unwrap(),
        ]);
        assert_eq!(std::fs::read(out.join("file.txt")).unwrap(), b"same bytes");
    }
}

/// Special files are receipts, and never opened as payload sources.
#[test]
fn fifo_is_skipped_without_opening_it() {
    let f = VersionFixture::new();
    let path = f.root.path().join("pipe");
    assert!(std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap()
        .success());
    let result = f.ok(&["put", path.to_str().unwrap()]);
    assert_eq!(result["receipts"][0]["event"], "skipped_unsupported");
    assert_eq!(result["receipts"][0]["kind"], "fifo");
}

#[test]
fn socket_is_skipped_without_opening_it() {
    let f = VersionFixture::new();
    let path = f.root.path().join("socket");
    let _socket = std::os::unix::net::UnixListener::bind(&path)
        .expect("socket fixture requires local bind permission");
    let result = f.ok(&["put", path.to_str().unwrap()]);
    assert_eq!(result["receipts"][0]["event"], "skipped_unsupported");
    assert_eq!(result["receipts"][0]["kind"], "socket");
}

/// Confirmation failures never reach a bootstrap write on a used cartridge.
#[test]
fn used_cartridge_requires_exact_clobber_confirmation() {
    use remanence_chaos::model::{Record, VirtualTape};
    for (options, succeeds, message) in [
        (vec![], false, "this cartridge holds LTFS data"),
        (
            vec!["--clobber-data"],
            false,
            "non-interactive clobber requires",
        ),
        (
            vec!["--clobber-data", "--confirm-clobber", "WRONG"],
            false,
            "did not match",
        ),
        (
            vec!["--clobber-data", "--confirm-clobber", "CLOBBER USED"],
            true,
            "",
        ),
    ] {
        let f = VersionFixture::new();
        let mut tape = VirtualTape::empty(256 * 1024 * 1024, 262144);
        tape.records = vec![
            Record::Block(b"<ltfslabel><creator>fixture</creator></ltfslabel>".to_vec()),
            Record::Filemark,
        ];
        f.world
            .lock()
            .unwrap()
            .put_tape_in_drive(0x100, "USED", None, tape);
        let before = f.writes();
        let mut args = vec!["tape", "init", "--label", "USED", "--generation", "L9"];
        args.extend(options);
        let (code, out, errors) = f.run(&args, true);
        assert_eq!(code == ExitCode::SUCCESS, succeeds, "{out}\n{errors}");
        if succeeds {
            assert!(errors.is_empty(), "{errors}");
            assert!(f.writes() > before);
            assert!(f.index().get_tape_by_voltag("USED").unwrap().is_some());
        } else {
            assert!(out.contains(message), "{out}");
            assert_eq!(f.writes(), before);
        }
    }
}

/// A Remanence identity unknown to the catalog is erased only when its exact
/// UUID is named alongside --clobber-data and the typed confirmation.
#[test]
fn unknown_remanence_tape_requires_exact_named_uuid_to_clobber() {
    use remanence_chaos::model::{Record, VirtualTape};
    let bot = "5b1f0c2e-8d4a-4c3b-9e7f-1a2b3c4d5e6f";
    let simple = bot.replace('-', "");
    let wrong = "0f0e0d0c-0b0a-4908-8706-050403020100";
    let hint = "tape provisioning conflict: observed BOT predecessor has no typed identity; no Bootstrap write admitted";
    let mismatch =
        format!("--clobber-unknown-tape {wrong} does not match BOT uuid {bot}; no write attempted");
    // An orphan instance has no tape-level pool authority.
    let copies = "pool assignment conflict: committed=unknown derived=default";
    let named = [
        "--clobber-data",
        "--clobber-unknown-tape",
        bot,
        "--confirm-clobber",
        "CLOBBER STRAY",
    ];
    for (options, seed_copy, succeeds, message, seed_label) in [
        (vec![], false, false, hint),
        (
            vec!["--clobber-data", "--confirm-clobber", "CLOBBER STRAY"],
            false,
            false,
            hint,
        ),
        (named.to_vec(), true, false, copies),
        (
            vec![
                "--clobber-data",
                "--clobber-unknown-tape",
                wrong,
                "--confirm-clobber",
                "CLOBBER STRAY",
            ],
            false,
            false,
            mismatch.as_str(),
        ),
        (
            vec!["--clobber-data", "--clobber-unknown-tape", bot],
            false,
            false,
            "non-interactive clobber requires",
        ),
        (
            vec![
                "--clobber-data",
                "--clobber-unknown-tape",
                bot,
                "--confirm-clobber",
                "WRONG",
            ],
            false,
            false,
            "did not match",
        ),
        (
            vec![
                "--clobber-data",
                "--clobber-unknown-tape",
                simple.as_str(),
                "--confirm-clobber",
                "CLOBBER STRAY",
            ],
            false,
            true,
            "",
        ),
    ]
    .into_iter()
    .map(|(options, seed_copy, succeeds, message)| (options, seed_copy, succeeds, message, false))
    .chain(std::iter::once((
        named.to_vec(),
        false,
        false,
        "label",
        true,
    ))) {
        let f = VersionFixture::new();
        let label_holder = if seed_label {
            f.new_tape("STRAY");
            f.ok(&["tape", "init", "--label", "STRAY", "--generation", "L9"]);
            Some(
                f.index()
                    .get_tape_by_voltag("STRAY")
                    .unwrap()
                    .unwrap()
                    .tape_uuid,
            )
        } else {
            None
        };
        let payload = remanence_api::build_tape_bootstrap(
            *uuid::Uuid::parse_str(bot).unwrap().as_bytes(),
            262144,
            remanence_api::ParityConfig::None,
            "2026-01-01T00:00:00Z",
            "remanence-test",
        );
        let mut block = vec![0u8; 262144];
        remanence_parity::bootstrap::write_bootstrap_block(&payload, &mut block).unwrap();
        let mut tape = VirtualTape::empty(256 * 1024 * 1024, 262144);
        tape.records = vec![Record::Block(block), Record::Filemark];
        f.world
            .lock()
            .unwrap()
            .put_tape_in_drive(0x100, "STRAY", None, tape);
        if seed_copy {
            // A committed instance on the BOT UUID with no tape row for it.
            let config = remanence_state::load_config(f.config()).unwrap();
            rusqlite::Connection::open(config.index.sqlite_path)
                .unwrap()
                .execute(
                    "insert into object_instances(object_id, tape_uuid, tape_file_number, status)
                     values('seeded-object', ?1, ?2, 'committed')",
                    rusqlite::params![
                        uuid::Uuid::parse_str(bot).unwrap().as_bytes().to_vec(),
                        1u64.to_be_bytes().to_vec()
                    ],
                )
                .unwrap();
        }
        let before = f.writes();
        let before_records = ruling24_library_records(&f.config());
        let mut args = vec!["tape", "init", "--label", "STRAY", "--generation", "L9"];
        args.extend(options.iter().copied());
        let (code, out, errors) = f.run(&args, true);
        assert_eq!(code == ExitCode::SUCCESS, succeeds, "{out}\n{errors}");
        let after_records = ruling24_library_records(&f.config());
        assert_eq!(
            &after_records[..before_records.len()],
            before_records.as_slice()
        );
        let added = &after_records[before_records.len()..];
        let provisions: Vec<_> = added.iter().filter_map(|r| r.reprovision()).collect();
        assert!(added
            .iter()
            .all(|r| r.tag() != remanence_state::library_log::Tag::Retire));
        if succeeds {
            assert!(errors.is_empty(), "{errors}");
            assert!(f.writes() > before);
            let result = VersionFixture::envelope(&out)["result"].clone();
            assert_eq!(result["clobbered_unknown_uuid"], bot, "{result}");
            assert_eq!(result["clobbered_identity"], "unknown-to-catalog");
            let tape = f.index().get_tape_by_voltag("STRAY").unwrap().unwrap();
            let fresh = uuid::Uuid::from_slice(&tape.tape_uuid).unwrap();
            assert_ne!(fresh.to_string(), bot);
            assert_eq!(result["tape_uuid"], fresh.to_string());
            assert_eq!(provisions.len(), 1);
            let record = provisions[0];
            assert_eq!(record.tape.uuid, *fresh.as_bytes());
            assert_eq!(
                record.mode,
                remanence_state::library_log::ProvisionMode::Initialize
            );
            assert_eq!(record.predecessor, None);
            assert_eq!(
                record.replaced_bot,
                Some(*uuid::Uuid::parse_str(bot).unwrap().as_bytes())
            );
        } else {
            assert!(out.contains(message), "{options:?}\n{out}");
            assert_eq!(f.writes(), before, "{options:?}");
            if let Some(holder) = label_holder {
                assert_eq!(
                    f.index()
                        .get_tape_by_voltag("STRAY")
                        .unwrap()
                        .unwrap()
                        .tape_uuid,
                    holder
                );
                assert!(
                    out.contains(&format!(
                        "label STRAY belongs to tape {}; choose a new label",
                        uuid::Uuid::from_slice(&holder).unwrap()
                    )),
                    "{out}"
                );
            } else {
                assert!(f.index().get_tape_by_voltag("STRAY").unwrap().is_none());
            }
            assert!(provisions.is_empty());
        }
    }
}

/// Encrypted newest versions require an explicit downgrade; other files continue.
#[test]
fn plaintext_downgrade_is_per_file_and_requires_override() {
    let f = VersionFixture::new();
    let source = f.root.path().join("secret.txt");
    let other = f.root.path().join("other.txt");
    std::fs::write(&source, b"secret").unwrap();
    std::fs::write(&other, b"ordinary").unwrap();
    let key = remanence_aead::RecipientPrivateKey::new([7; 16], "test", [7; 32]).unwrap();
    let recipient = f.root.path().join("test.remr");
    std::fs::write(&recipient, key.public_key(0).unwrap().serialize().unwrap()).unwrap();
    let recovery = f.root.path().join("recovery.remr");
    let recovery_key =
        remanence_aead::RecipientPrivateKey::new([8; 16], "recovery", [8; 32]).unwrap();
    std::fs::write(
        &recovery,
        recovery_key.public_key(1).unwrap().serialize().unwrap(),
    )
    .unwrap();
    let encrypted = f.ok(&[
        "put",
        source.to_str().unwrap(),
        "--recipient",
        recipient.to_str().unwrap(),
        "--recipient",
        recovery.to_str().unwrap(),
    ]);
    let (code, out, _) = f.run(
        &["put", source.to_str().unwrap(), other.to_str().unwrap()],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    let result = VersionFixture::envelope(&out)["result"].clone();
    assert_eq!(result["receipts"][0]["event"], "refused");
    assert_eq!(
        result["receipts"][0]["reason"],
        "would_store_plaintext_copy_of_encrypted"
    );
    assert_eq!(
        result["receipts"][0]["newest_version"],
        encrypted["receipts"][0]["object_id"]
    );
    assert_eq!(result["receipts"][1]["event"], "written");
    f.ok(&["pool", "new", "backup"]);
    f.new_tape("BACKUP");
    f.ok(&[
        "tape",
        "init",
        "--label",
        "BACKUP",
        "--generation",
        "L9",
        "--pool",
        "backup",
    ]);
    let before = f.writes();
    assert_ne!(
        f.run(&["put", source.to_str().unwrap()], true).0,
        ExitCode::SUCCESS
    );
    assert_eq!(before, f.writes());
    assert_eq!(
        f.ok(&["put", source.to_str().unwrap(), "--allow-plaintext-copy"])["receipts"][0]["event"],
        "written"
    );
}

/// A fence naming the label or the BOT identity refuses standalone init
/// before any media write, whatever override is passed, until it is released.
#[test]
fn standalone_tape_init_refuses_while_a_fence_names_the_label_or_bot_uuid() {
    let f = VersionFixture::new();
    let first = f.index().get_tape_by_voltag("FIRST").unwrap().unwrap();
    let first_uuid: [u8; 16] = first.tape_uuid.clone().try_into().unwrap();
    let by_uuid = f
        .index()
        .record_tape_io_fence(remanence_state::TapeIoFenceInput {
            tape_uuid: first_uuid,
            barcode: None,
            reason: "partial_batch".into(),
            evidence_json: None,
        })
        .unwrap();
    let before = f.writes();
    let (code, out, errors) = f.run(
        &[
            "tape",
            "init",
            "--label",
            "FIRST",
            "--generation",
            "L9",
            "--clobber-data",
            "--confirm-clobber",
            "CLOBBER FIRST",
        ],
        false,
    );
    assert_ne!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    assert!(
        errors.contains(&format!(
            "tape init refused before any media write: active tape-I/O fence {} (reason: partial_batch) names BOT uuid {}; release it with `rem tape quarantine release {} --after-settled-inventory --ack TEXT`",
            by_uuid.quarantine_id,
            uuid::Uuid::from_bytes(first_uuid),
            by_uuid.quarantine_id
        )),
        "{out}\n{errors}"
    );
    assert_eq!(before, f.writes());

    // A recycled cartridge: a fresh blank tape under a label a fence still names.
    f.new_tape("SECOND");
    let by_label = f
        .index()
        .record_tape_io_fence(remanence_state::TapeIoFenceInput {
            tape_uuid: [0x5e; 16],
            barcode: Some("SECOND".into()),
            reason: "position_mismatch".into(),
            evidence_json: None,
        })
        .unwrap();
    let before = f.writes();
    let (code, out, errors) = f.run(
        &["tape", "init", "--label", "SECOND", "--generation", "L9"],
        false,
    );
    assert_ne!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    assert!(
        errors.contains(&format!(
            "active tape-I/O fence {} (reason: position_mismatch) names barcode SECOND",
            by_label.quarantine_id
        )),
        "{out}\n{errors}"
    );
    assert_eq!(before, f.writes());
    assert!(f.index().get_tape_by_voltag("SECOND").unwrap().is_none());

    f.index()
        .release_tape_io_fence(&by_label.quarantine_id, "inventory settled")
        .unwrap()
        .unwrap();
    f.ok(&["tape", "init", "--label", "SECOND", "--generation", "L9"]);
    assert!(f.index().get_tape_by_voltag("SECOND").unwrap().is_some());
}

/// D-L2-CLI-1-1: rescue reads and the write block hold under a typed tape fence
/// such as a library daemon raises; the release half is ignored until ruling 29.
#[test]
fn fence_allows_rescue_blocks_writes_and_releases_with_audit() {
    let f = VersionFixture::new();
    let source = f.root.path().join("rescue.txt");
    std::fs::write(&source, b"rescue bytes").unwrap();
    let put = f.ok(&["put", source.to_str().unwrap()]);
    let tape = f.index().get_tape_by_voltag("FIRST").unwrap().unwrap();
    let tape_uuid = tape.tape_uuid.clone().try_into().unwrap();
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    l1b_raise(
        &state,
        tape_uuid,
        remanence_state::library_log::FenceCause::PartialBatch,
    );
    let mut fences = state.catalog().list_active_tape_io_fences().unwrap();
    drop(state);
    // D-L2-CLI-1-1 permits reopening if this handle has not projected the raise.
    if fences.is_empty() {
        let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
        fences = state.catalog().list_active_tape_io_fences().unwrap();
    }
    assert_eq!(fences.len(), 1, "D-L2-CLI-1-1: one typed tape fence");
    let fence = fences.pop().unwrap();
    assert_eq!(fence.tape_uuid, tape.tape_uuid);
    for args in [
        vec![
            "get".to_string(),
            put["receipts"][0]["object_id"].as_str().unwrap().into(),
            "--out".into(),
            f.root.path().join("get").display().to_string(),
        ],
        vec![
            "tape".into(),
            "restore".into(),
            "--scan".into(),
            "--out".into(),
            f.root.path().join("scan").display().to_string(),
        ],
    ] {
        let (code, out, errors) = f.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), true);
        assert_eq!(code, ExitCode::SUCCESS, "{out}\n{errors}");
        assert!(errors.contains("warning: active tape-I/O fences"));
        assert_eq!(
            VersionFixture::envelope(&out)["active_fences"][0]["quarantine_id"],
            fence.quarantine_id
        );
    }
    let before = f.writes();
    assert_ne!(
        f.run(&["put", source.to_str().unwrap()], true).0,
        ExitCode::SUCCESS
    );
    assert_eq!(before, f.writes());
    let listed = f.ok(&["tape", "quarantine", "list"]);
    assert_eq!(
        listed["active_fences"][0]["quarantine_id"],
        fence.quarantine_id
    );
    assert_eq!(
        listed["active_fences"][0]["tape_uuid"],
        uuid::Uuid::from_bytes(tape_uuid).to_string()
    );
}

/// A seeded hold blocks put, lists and releases without device work, then permits put.
#[test]
fn standalone_drive_hold_release_frees_the_drive() {
    use remanence_state::library_log as lib;
    let mut f = VersionFixture::new();
    f.home_default = true;
    let config = std::fs::read_to_string(f.config()).unwrap();
    std::fs::write(
        f.config(),
        format!("{config}\n[home]\ndrive_serial = \"HOME-DRIVE\"\n"),
    )
    .unwrap();
    let source = f.root.path().join("hold.txt");
    std::fs::write(&source, b"held drive bytes").unwrap();
    let raise_hold = |state: &remanence_state::StateHandle| {
        state
            .library_runtime()
            .append(|a, v| {
                a.fence_raised(
                    lib::FenceRaised {
                        kind: lib::FenceKind::DriveFault,
                        scope: lib::FenceScope::Drive(lib::DriveKey::Standalone(lib::Standalone {
                            drive_serial: "HOME-DRIVE".into(),
                        })),
                        cause: lib::FenceCause::TransferError,
                        evidence: None,
                        at: None,
                        operation: None,
                        detail: lib::Bounded(vec![lib::DiagnosticEntry(
                            "barcode".into(),
                            lib::DiagnosticValue::Text("FIRST".into()),
                        )]),
                    },
                    lib::AuditActor::System,
                    lib::SourceLayer::Layer4,
                    v,
                )
            })
            .unwrap()
            .sequence
    };
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    let sequence = raise_hold(&state);
    drop(state);
    let id = format!("library:{sequence}");
    let before = f.writes();
    let (code, out, errors) = f.run(&["put", source.to_str().unwrap()], true);
    assert_ne!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    assert_eq!(f.writes(), before);
    let text = format!("{out}\n{errors}");
    let prefix = format!("DriveFenced: drive HOME-DRIVE library:{sequence} TransferError");
    assert!(text.contains(&prefix), "{text}");
    let advice = format!("{prefix}; release the hold with `rem tape quarantine release {id} --device PATH --allow-device HOME-DRIVE --ack TEXT`");
    assert!(text.contains(&advice), "{text}");
    let commands = f.world.lock().unwrap().command_log.len();
    let row = serde_json::json!({"quarantine_id":id,"drive_serial":"HOME-DRIVE","cause":"TransferError","detail":{"barcode":"FIRST"},"state":"active"});
    let listed = f.ok(&["tape", "quarantine", "list"]);
    assert_eq!(listed["standalone_holds"], serde_json::json!([row]));
    assert_eq!(listed["active_fences"], serde_json::json!([]));
    let release_args = [
        "tape",
        "quarantine",
        "release",
        &id,
        "--device",
        "/dev/home-model",
        "--allow-device",
        "HOME-DRIVE",
        "--ack",
        "drive checked",
    ];
    let (code, out, errors) = f.run(&release_args, true);
    assert_eq!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    let mut released = row.clone();
    released["state"] = serde_json::json!("released");
    released["active_fences"] = serde_json::json!([]);
    assert_eq!(VersionFixture::envelope(&out)["result"], released);
    assert_eq!(
        f.ok(&["tape", "quarantine", "list"])["standalone_holds"],
        serde_json::json!([])
    );
    assert_eq!(f.world.lock().unwrap().command_log.len(), commands);
    f.ok(&["put", source.to_str().unwrap()]);
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    let tape = state
        .catalog()
        .get_tape_by_voltag("FIRST")
        .unwrap()
        .unwrap();
    l1b_raise(
        &state,
        tape.tape_uuid.try_into().unwrap(),
        lib::FenceCause::PartialBatch,
    );
    let tape_id = state.catalog().list_active_tape_io_fences().unwrap()[0]
        .quarantine_id
        .clone();
    let second = format!("library:{}", raise_hold(&state));
    drop(state);
    let (code, out, errors) = f.run(
        &[
            "tape",
            "quarantine",
            "release",
            &second,
            "--device",
            "/dev/home-model",
            "--allow-device",
            "HOME-DRIVE",
            "--ack",
            "drive checked",
        ],
        false,
    );
    assert_eq!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    assert!(out.contains(&tape_id), "{out}");
}

/// A failed first parity bootstrap fences its tape once and holds the drive across cartridges.
#[test]
fn standalone_endpoint_fence_releases_by_ack_with_audit() {
    use remanence_state::library_log as lib;
    let mut f = VersionFixture::new();
    f.new_tape("SECOND");
    f.ok(&["tape", "init", "--label", "SECOND", "--generation", "L9"]);
    f.ok(&["pool", "new", "offsite"]);
    f.world
        .lock()
        .unwrap()
        .drive_bays
        .insert(0x100, Some("FIRST".into()));
    let source = f.root.path().join("rescue.txt");
    std::fs::write(&source, b"rescue bytes").unwrap();
    f.fail_writes = true;
    let (code, out, errors) = f.run(&["put", source.to_str().unwrap()], true);
    assert_ne!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    let fences = f.index().list_active_tape_io_fences().unwrap();
    assert_eq!(
        fences.len(),
        1,
        "fresh parity bootstrap must leave exactly one tape fence"
    );
    assert_eq!(fences[0].barcode.as_deref(), Some("FIRST"));
    assert_eq!(fences[0].reason, "transfer_error");
    let listed = f.ok(&[
        "tape",
        "quarantine",
        "list",
        "--device",
        "/dev/home-model",
        "--allow-device",
        "HOME-DRIVE",
    ]);
    let holds = listed["standalone_holds"].as_array().unwrap();
    assert_eq!(
        holds.len(),
        1,
        "failed standalone put must list one drive hold"
    );
    let hold = &holds[0];
    assert_eq!(hold["drive_serial"], "HOME-DRIVE");
    assert_eq!(hold["cause"], "TransferError");
    assert_eq!(hold["detail"]["barcode"], "FIRST");
    assert_eq!(hold["state"], "active");
    let id = hold["quarantine_id"].as_str().unwrap();
    let sequence: u64 = id.strip_prefix("library:").unwrap().parse().unwrap();

    f.world
        .lock()
        .unwrap()
        .drive_bays
        .insert(0x100, Some("SECOND".into()));
    f.fail_writes = false;
    let before = f.writes();
    let (code, out, errors) = f.run(&["put", source.to_str().unwrap()], true);
    assert_ne!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    assert_eq!(f.writes(), before);
    let prefix = format!("DriveFenced: drive HOME-DRIVE {id} TransferError");
    let advice = format!("{prefix}; release the hold with `rem tape quarantine release {id} --device PATH --allow-device HOME-DRIVE --ack TEXT`");
    assert!(
        format!("{out}\n{errors}").contains(&advice),
        "{out}\n{errors}"
    );
    let pool = f
        .index()
        .get_tape_by_voltag("SECOND")
        .unwrap()
        .unwrap()
        .pool_id;
    let (code, out, errors) = f.run(&["tape", "assign-pool", "--pool", "offsite"], true);
    assert_ne!(
        code,
        ExitCode::SUCCESS,
        "held drive must refuse assign-pool: {out}\n{errors}"
    );
    assert!(
        format!("{out}\n{errors}").contains(&advice),
        "{out}\n{errors}"
    );
    assert_eq!(
        f.index()
            .get_tape_by_voltag("SECOND")
            .unwrap()
            .unwrap()
            .pool_id,
        pool
    );
    assert_eq!(f.writes(), before);
    f.ok(&["tape", "identify"]);

    let commands = f.world.lock().unwrap().command_log.len();
    let released = f.ok(&[
        "tape",
        "quarantine",
        "release",
        id,
        "--device",
        "/dev/home-model",
        "--allow-device",
        "HOME-DRIVE",
        "--ack",
        "drive checked",
    ]);
    assert_eq!(released["state"], "released");
    assert_eq!(released["active_fences"].as_array().unwrap().len(), 1);
    assert_eq!(
        released["active_fences"][0]["quarantine_id"],
        fences[0].quarantine_id
    );
    assert_eq!(
        f.world.lock().unwrap().command_log.len(),
        commands,
        "acknowledgement opens no device"
    );
    f.ok(&["put", source.to_str().unwrap()]);
    assert!(f.writes() > before);
    assert_eq!(f.index().list_active_tape_io_fences().unwrap(), fences);
    let records = ruling24_library_records(&f.config());
    let releases: Vec<_> = records
        .iter()
        .filter(|r| r.tag() == lib::Tag::FenceReleased)
        .collect();
    assert_eq!(releases.len(), 1);
    // Inspect canonical body fields as ruling24_reprovision_predecessor does.
    let (bytes, _) = lib::codec::encode(1, [0; 32], releases[0]).unwrap();
    let size = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let start = remanence_state::log_frame::PREFIX_LEN;
    let value: ciborium::Value = ciborium::from_reader(&bytes[start..start + size]).unwrap();
    let field = |value: &ciborium::Value, key: u64| {
        let ciborium::Value::Map(map) = value else {
            panic!("canonical map")
        };
        map.iter()
            .find(|(k, _)| *k == ciborium::Value::Integer(key.into()))
            .unwrap()
            .1
            .clone()
    };
    let body = field(&value, 1);
    assert_eq!(field(&body, 0), ciborium::Value::Integer(sequence.into()));
    assert_eq!(
        field(&body, 1),
        ciborium::Value::Text("drive checked".into())
    );
    assert_eq!(field(&body, 2), ciborium::Value::Bool(false));
}

/// The child runs production confirmation on a real terminal, with model media.
#[test]
#[ignore = "invoked by clobber_confirmation_accepts_a_real_pty with terminal stdin"]
fn clobber_pty_child() {
    use std::io::IsTerminal;
    assert!(
        std::io::stdin().is_terminal(),
        "child requires the parent PTY"
    );
    let mut f = VersionFixture::new();
    f.terminal_input = true;
    let mut tape = remanence_chaos::model::VirtualTape::empty(256 * 1024 * 1024, 262144);
    tape.records.push(remanence_chaos::model::Record::Block(
        b"<ltfslabel/>".to_vec(),
    ));
    f.world
        .lock()
        .unwrap()
        .put_tape_in_drive(0x100, "USED", None, tape);
    let before = f.writes();
    f.ok(&[
        "tape",
        "init",
        "--label",
        "USED",
        "--generation",
        "L9",
        "--clobber-data",
    ]);
    assert!(f.writes() > before);
}

/// PTY availability is required; failure is never reported as passing coverage.
#[test]
fn clobber_confirmation_accepts_a_real_pty() {
    use std::io::Write;
    use std::os::fd::FromRawFd;
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: valid output pointers; null optional termios/winsize request defaults.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        },
        0,
        "openpty: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: successful openpty returned two newly owned file descriptors.
    let mut master = unsafe { std::fs::File::from_raw_fd(master) };
    let slave = unsafe { std::fs::File::from_raw_fd(slave) };
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "clobber_pty_child", "--ignored", "--nocapture"])
        .stdin(slave)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    master.write_all(b"CLOBBER USED\n").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("PTY confirmation timed out");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let result = child.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

/// Init must inspect the old BOT identity before planning its replacement UUID.
/// The fence names no barcode, so only the post-BOT identity check can refuse.
#[test]
fn clobber_refuses_fenced_old_bot_on_another_endpoint() {
    let f = VersionFixture::new();
    let source = f.root.path().join("old.txt");
    std::fs::write(&source, b"old bytes").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    let tape = f.index().get_tape_by_voltag("FIRST").unwrap().unwrap();
    let fence = f
        .index()
        .record_tape_io_fence_at_endpoint(
            remanence_state::TapeIoFenceInput {
                tape_uuid: tape.tape_uuid.clone().try_into().unwrap(),
                barcode: None,
                reason: "test".into(),
                evidence_json: None,
            },
            Some(&remanence_library::DriveKey::Standalone {
                drive_serial: "OTHER".into(),
            }),
        )
        .unwrap();
    let before = f.writes();
    let (code, out, _) = f.run(
        &[
            "tape",
            "init",
            "--label",
            "FIRST",
            "--generation",
            "L9",
            "--clobber-data",
            "--confirm-clobber",
            "CLOBBER FIRST",
        ],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    // A standalone-raised fence is released without inventory settlement.
    assert!(
        out.contains(&format!(
            "tape init refused before any media write: active tape-I/O fence {} (reason: test) names BOT uuid {}; release it with `rem tape quarantine release {} --ack TEXT`",
            fence.quarantine_id,
            uuid::Uuid::from_slice(&tape.tape_uuid).unwrap(),
            fence.quarantine_id
        )),
        "{out}"
    );
    assert_eq!(before, f.writes());
}

/// Swapping cartridges does not erase an explicit endpoint fence, and historical
/// UUID-only fences do not prevent writing an unrelated cartridge in that drive.
#[test]
fn other_cartridge_write_depends_on_recorded_endpoint() {
    for endpoint_match in [false, true] {
        let f = VersionFixture::new();
        let old = f.index().get_tape_by_voltag("FIRST").unwrap().unwrap();
        f.new_tape("SECOND");
        f.ok(&["tape", "init", "--label", "SECOND", "--generation", "L9"]);
        let endpoint = remanence_library::DriveKey::Standalone {
            drive_serial: "HOME-DRIVE".into(),
        };
        f.index()
            .record_tape_io_fence_at_endpoint(
                remanence_state::TapeIoFenceInput {
                    tape_uuid: old.tape_uuid.try_into().unwrap(),
                    barcode: Some("FIRST".into()),
                    reason: "test".into(),
                    evidence_json: None,
                },
                endpoint_match.then_some(&endpoint),
            )
            .unwrap();
        let source = f.root.path().join("new.txt");
        std::fs::write(&source, b"new cartridge").unwrap();
        let before = f.writes();
        let (code, out, errors) = f.run(&["put", source.to_str().unwrap()], true);
        assert_eq!(
            code == ExitCode::SUCCESS,
            !endpoint_match,
            "{out}\n{errors}"
        );
        if endpoint_match {
            assert_eq!(before, f.writes());
        } else {
            assert!(f.writes() > before);
        }
    }
}

/// A confirmed overwrite reuses the catalog provisioning path and removes stale instances.
#[test]
fn clobber_catalogued_tape_and_refuse_another_label_owner() {
    let f = VersionFixture::new();
    let source = f.root.path().join("old.txt");
    std::fs::write(&source, b"old data").unwrap();
    let put = f.ok(&["put", source.to_str().unwrap()]);
    let old = f
        .index()
        .get_tape_by_voltag("FIRST")
        .unwrap()
        .unwrap()
        .tape_uuid;
    f.ok(&[
        "tape",
        "init",
        "--label",
        "FIRST",
        "--generation",
        "L9",
        "--clobber-data",
        "--confirm-clobber",
        "CLOBBER FIRST",
    ]);
    let new = f
        .index()
        .get_tape_by_voltag("FIRST")
        .unwrap()
        .unwrap()
        .tape_uuid;
    assert_ne!(old, new);
    let object = f
        .index()
        .get_native_object(put["receipts"][0]["object_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert!(!object.instances.iter().any(|c| c.status == "committed"));
    let mut foreign = remanence_chaos::model::VirtualTape::empty(256 * 1024 * 1024, 262144);
    foreign.records.push(remanence_chaos::model::Record::Block(
        b"foreign data".to_vec(),
    ));
    f.world
        .lock()
        .unwrap()
        .put_tape_in_drive(0x100, "OTHER", None, foreign);
    let before = f.writes();
    let (code, out, _) = f.run(
        &[
            "tape",
            "init",
            "--label",
            "FIRST",
            "--generation",
            "L9",
            "--clobber-data",
        ],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(out.contains("belongs to tape"), "{out}");
    assert!(out.contains("choose a new label"), "{out}");
    assert!(!out.contains("rebind"), "{out}");
    assert_eq!(f.writes(), before);

    // A blank replacement cannot be rebound to an uncatalogued BOT identity.
    // A new label is a usable recovery from the same label-ownership refusal.
    f.world.lock().unwrap().put_tape_in_drive(
        0x100,
        "BLANK",
        None,
        remanence_chaos::model::VirtualTape::empty(256 * 1024 * 1024, 262144),
    );
    let (code, out, _) = f.run(
        &["tape", "init", "--label", "FIRST", "--generation", "L9"],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(
        out.contains("choose a new label") && !out.contains("rebind"),
        "{out}"
    );
    assert_eq!(f.writes(), before);
    f.ok(&["tape", "init", "--label", "SECOND", "--generation", "L9"]);
}

/// A blank typed WORM cartridge is refused before bootstrap or filemark writes.
#[test]
fn blank_worm_init_refuses_before_writes() {
    let f = VersionFixture::new();
    let mut tape = remanence_chaos::model::VirtualTape::empty(256 * 1024 * 1024, 262144);
    tape.worm = true;
    f.world
        .lock()
        .unwrap()
        .put_tape_in_drive(0x100, "WORM", None, tape);
    let before = f.writes();
    let (code, out, errors) = f.run(
        &["tape", "init", "--label", "WORM", "--generation", "L9"],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    assert!(
        out.contains("tape init refused before any media write"),
        "{out}"
    );
    assert!(out.contains("ordinary Object writes require rewritable media; a WORM tape cannot replace an interrupted uncommitted Object tail"), "{out}");
    assert_eq!(f.writes(), before);
}

/// Untyped init requires positive rewritable evidence from the configuration page.
#[test]
fn untyped_init_resolves_media_before_writes() {
    use remanence_chaos::model::{MediumTypeReporting, VirtualTape};
    for (worm, reporting, refusal) in [
        (true, MediumTypeReporting::ConfigurationPage, Some("ordinary Object writes require rewritable media; a WORM tape cannot replace an interrupted uncommitted Object tail")),
        (false, MediumTypeReporting::Unsupported, Some("ordinary Object writes require media positively identified as rewritable; the loaded tape's WORM state is unknown")),
        (false, MediumTypeReporting::ConfigurationPage, None),
    ] {
        let f = VersionFixture::new();
        let mut tape = VirtualTape::empty(256 * 1024 * 1024, 262144);
        tape.worm = worm;
        {
            let mut world = f.world.lock().unwrap();
            world.put_tape_in_drive(0x100, "UNTYPED", None, tape);
            world.drive_states.get_mut(&0x100).unwrap().medium_type_reporting = reporting;
        }
        let before = f.writes();
        let (code, out, errors) = f.run(&["tape", "init", "--label", "UNTYPED", "--generation", "L9"], true);
        if let Some(message) = refusal {
            assert_ne!(code, ExitCode::SUCCESS, "{out}\n{errors}");
            assert!(out.contains("tape init refused before any media write"), "{out}");
            assert!(out.contains(message), "{out}");
            assert_eq!(f.writes(), before);
        } else {
            assert_eq!(code, ExitCode::SUCCESS, "{out}\n{errors}");
            assert!(f.writes() > before);
        }
    }
}

/// Both JSON surfaces preserve the independently decoded header and page evidence.
#[test]
fn diagnostics_capture_reports_both_worm_signals() {
    use remanence_chaos::model::{MediumTypeReporting, VirtualTape};
    for (worm, reporting, medium_type, header, page, wormm, verdict) in [
        (
            false,
            MediumTypeReporting::Header,
            "0x98",
            "not_worm",
            Some("not_worm"),
            Some(0),
            "not_worm",
        ),
        (
            true,
            MediumTypeReporting::Header,
            "0x9c",
            "worm",
            Some("worm"),
            Some(1),
            "worm",
        ),
        (
            true,
            MediumTypeReporting::ConfigurationPage,
            "0x00",
            "unknown",
            Some("worm"),
            Some(1),
            "worm",
        ),
        (
            false,
            MediumTypeReporting::Unsupported,
            "0x00",
            "unknown",
            None,
            None,
            "unknown",
        ),
    ] {
        let f = VersionFixture::new();
        let mut tape = VirtualTape::empty(256 * 1024 * 1024, 262144);
        tape.worm = worm;
        {
            let mut world = f.world.lock().unwrap();
            world.put_tape_in_drive(0x100, "DIAG", None, tape);
            world
                .drive_states
                .get_mut(&0x100)
                .unwrap()
                .medium_type_reporting = reporting;
        }
        let before = f.world.lock().unwrap().command_log.len();
        let archive = f.root.path().join("worm-diagnostics.tar");
        let result = f.ok(&["diagnostics", "capture", "--out", archive.to_str().unwrap()]);
        assert_eq!(
            result["worm"],
            serde_json::json!([{
                "device": "/dev/home-model",
                "header_medium_type": medium_type,
                "header": header,
                "wormm": wormm,
                "medium_configuration": page,
                "verdict": verdict,
            }])
        );
        let extracted = std::process::Command::new("tar")
            .arg("-xOf")
            .arg(&archive)
            .arg("./manifest.json")
            .output()
            .unwrap();
        assert!(
            extracted.status.success(),
            "{}",
            String::from_utf8_lossy(&extracted.stderr)
        );
        let manifest: serde_json::Value = serde_json::from_slice(&extracted.stdout).unwrap();
        assert_eq!(manifest["worm"], result["worm"]);
        let command = manifest["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["command"] == "mode-sense-medium-configuration")
            .expect("page command recorded");
        if page.is_none() {
            assert!(command["error"].is_string(), "{command}");
        } else {
            let raw = std::process::Command::new("tar")
                .arg("-xOf")
                .arg(&archive)
                .arg(format!("./{}", command["file"].as_str().unwrap()))
                .output()
                .unwrap();
            assert!(raw.status.success());
            assert_eq!(raw.stdout.len() as u64, command["bytes"].as_u64().unwrap());
        }
        assert!(f.world.lock().unwrap().command_log[before..]
            .iter()
            .all(|command| matches!(command.opcode, 0x12 | 0x1a | 0x4d)));
    }
}

/// Every init checks the partition page, including an explicitly confirmed clobber.
#[test]
fn partitioned_init_refuses_before_writes() {
    for additional in [0, 1] {
        for clobber in [false, true] {
            let f = VersionFixture::new();
            let mut tape = remanence_chaos::model::VirtualTape::empty(256 * 1024 * 1024, 262144);
            tape.additional_partitions = additional;
            f.world
                .lock()
                .unwrap()
                .put_tape_in_drive(0x100, "PART", None, tape);
            let before = f.writes();
            let mut args = vec!["tape", "init", "--label", "PART", "--generation", "L9"];
            if clobber {
                args.extend(["--clobber-data", "--confirm-clobber", "CLOBBER PART"]);
            }
            let (code, out, _) = f.run(&args, true);
            assert_eq!(code == ExitCode::SUCCESS, additional == 0, "{out}");
            if additional != 0 {
                assert!(out.contains("this cartridge has 2 partitions"), "{out}");
                assert!(out.contains("mkpartition 0"), "{out}");
                assert!(!out.contains("malformed MODE response"), "{out}");
                assert_eq!(before, f.writes());
            }
        }
    }
}

/// Discovery reads the catalog without competing with the write owner's state lock.
#[test]
fn discovery_succeeds_while_state_is_locked() {
    let f = VersionFixture::new();
    let config = remanence_state::load_config(f.config()).unwrap();
    let _owner = remanence_state::StateHandle::open_with_config(
        remanence_state::StatePaths::from_config(f.config(), &config),
        config,
    )
    .unwrap();
    let archive = f.root.path().join("diagnostics.tar");
    for args in [
        vec!["doctor"],
        vec!["drives"],
        vec!["diagnostics", "capture", "--out", archive.to_str().unwrap()],
    ] {
        let (code, out, errors) = f.run(&args, true);
        if args == ["doctor"] {
            assert_ne!(code, ExitCode::SUCCESS, "{out}\n{errors}");
            let report: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(report["result"]["catalog_fence_check"]["ok"], true);
        } else {
            assert_eq!(code, ExitCode::SUCCESS, "{out}\n{errors}");
        }
    }
}

/// Endpoint kind, not user-supplied reason, determines release authorization.
#[test]
fn standalone_cannot_release_a_library_fence() {
    for endpoint in [None, Some(remanence_library::DriveKey::new("LIB", 0x100))] {
        let f = VersionFixture::new();
        let fence = f
            .index()
            .record_tape_io_fence_at_endpoint(
                remanence_state::TapeIoFenceInput {
                    tape_uuid: [17; 16],
                    barcode: None,
                    reason: "standalone_misleading_reason".into(),
                    evidence_json: None,
                },
                endpoint.as_ref(),
            )
            .unwrap();
        let (code, out, _) = f.run(
            &[
                "tape",
                "quarantine",
                "release",
                &fence.quarantine_id,
                "--ack",
                "ok",
            ],
            true,
        );
        assert_ne!(code, ExitCode::SUCCESS);
        assert!(
            out.contains(
                "bare standalone release cannot release this fence: run rem tape quarantine release ID --after-settled-inventory --ack TEXT (add --force for native_log_behind_projection; put --config PATH after release for another configuration; not with --device); a session_suffix_contradiction or append_admission_refused fence is not released: use rem tape supersede-tail, or withdraw the tape with rem tape retire, passing --config with this configuration's path"
            ),
            "{out}"
        );
        assert_eq!(f.index().list_active_tape_io_fences().unwrap().len(), 1);
    }
}

/// Retirement cannot bypass the physical fresh-media gate or report false success.
#[test]
fn retired_nonblank_cartridge_cannot_bypass_fresh_media_gate() {
    let f = VersionFixture::new();
    let old: [u8; 16] = f
        .index()
        .get_tape_by_voltag("FIRST")
        .unwrap()
        .unwrap()
        .tape_uuid
        .try_into()
        .unwrap();
    let config = remanence_state::load_config(f.config()).unwrap();
    let mut state = remanence_state::StateHandle::open_with_config(
        remanence_state::StatePaths::from_config(f.config(), &config),
        config,
    )
    .unwrap();
    state
        .retire_tape(remanence_state::RetireTapeInput {
            tape_uuid: old,
            reason: "recycled".into(),
        })
        .unwrap();
    drop(state);
    let before = f.writes();
    let (code, out, _) = f.run(
        &["tape", "init", "--label", "FIRST", "--generation", "L9"],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(out.contains("--clobber-data"), "{out}");
    assert_eq!(before, f.writes());
    assert!(f.index().get_tape_by_voltag("FIRST").unwrap().is_none());
    assert_eq!(f.index().get_tape(&old).unwrap().unwrap().state, "retired");
    f.ok(&[
        "tape",
        "init",
        "--label",
        "FIRST",
        "--generation",
        "L9",
        "--clobber-data",
        "--confirm-clobber",
        "CLOBBER FIRST",
    ]);
    assert_ne!(
        f.index()
            .get_tape_by_voltag("FIRST")
            .unwrap()
            .unwrap()
            .tape_uuid,
        old
    );
    assert_eq!(f.index().get_tape(&old).unwrap().unwrap().state, "retired");
}

/// A stale catalog remains a visible failed doctor check without blocking discovery.
#[test]
fn doctor_reports_schema_mismatch() {
    use std::io::{Seek, SeekFrom, Write};
    let f = VersionFixture::new();
    let config = remanence_state::load_config(f.config()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(config.index.sqlite_path)
        .unwrap();
    // SQLite's header stores user_version as a big-endian integer at byte 60.
    file.seek(SeekFrom::Start(60)).unwrap();
    file.write_all(&999_u32.to_be_bytes()).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let (code, out, errors) = f.run(&["doctor"], true);
    assert_ne!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        report["result"]["catalog_fence_check"]["ok"], false,
        "{out}"
    );
    assert!(out.contains("999"), "{out}");
    assert!(errors.contains("cannot check catalog fences"), "{errors}");
}

/// Header access observes migration without accidentally opening the writable catalog.
fn catalog_schema(f: &VersionFixture, set: Option<u32>) -> u32 {
    use std::io::{Read, Seek, SeekFrom, Write};
    let config = remanence_state::load_config(f.config()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(config.index.sqlite_path)
        .unwrap();
    file.seek(SeekFrom::Start(60)).unwrap();
    if let Some(version) = set {
        file.write_all(&version.to_be_bytes()).unwrap();
        file.sync_all().unwrap();
        file.seek(SeekFrom::Start(60)).unwrap();
    }
    let mut bytes = [0; 4];
    file.read_exact(&mut bytes).unwrap();
    u32::from_be_bytes(bytes)
}

/// Home read/write admission refuses predecessor schemas without touching media.
#[test]
fn home_put_and_get_refuse_old_catalog_and_doctor_reports_reset_required() {
    let f = VersionFixture::new();
    let source = f.root.path().join("migrate.txt");
    std::fs::write(&source, b"migration payload").unwrap();
    assert_eq!(catalog_schema(&f, Some(19)), 19);
    let config = remanence_state::load_config(f.config()).unwrap();
    let before = std::fs::read(&config.index.sqlite_path).unwrap();
    let writes = f.writes();
    let dest = f.root.path().join("restored-migration");
    for args in [
        vec!["doctor"],
        vec!["put", source.to_str().unwrap()],
        vec!["get", "migrate.txt", "--out", dest.to_str().unwrap()],
    ] {
        let (code, out, errors) = f.run(&args, true);
        assert_ne!(code, ExitCode::SUCCESS, "{out} {errors}");
        assert!(
            format!("{out} {errors}").contains("declared state reset"),
            "{out} {errors}"
        );
        assert_eq!(catalog_schema(&f, None), 19);
        assert_eq!(f.writes(), writes);
        assert_eq!(std::fs::read(&config.index.sqlite_path).unwrap(), before);
    }
}

/// Real parser, catalog, tape transport, and filesystem sinks preserve member dates.
#[test]
fn restore_dates_listing_and_member_selection() {
    let mut f = VersionFixture::with_parity(false);
    let directory = f.root.path().join("photos");
    std::fs::create_dir(&directory).unwrap();
    let source = directory.join("a.txt");
    let date = std::time::UNIX_EPOCH + std::time::Duration::new(1_234_567_890, 123_456_789);
    for bytes in [b"first".as_slice(), b"second".as_slice()] {
        std::fs::write(&source, bytes).unwrap();
        std::fs::File::open(&source)
            .unwrap()
            .set_modified(date)
            .unwrap();
        f.ok(&["put", directory.to_str().unwrap()]);
    }
    let source_date = std::fs::metadata(&source).unwrap().modified().unwrap();
    let dest = f.root.path().join("get");
    f.ok(&["get", "photos/a.txt", "--out", dest.to_str().unwrap()]);
    assert_eq!(
        std::fs::metadata(dest.join("photos/a.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        source_date
    );
    assert!(!std::fs::read_dir(&dest).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".rem-staging-")));
    let before_io = f.world.lock().unwrap().command_log.len();
    let rows = f.ok(&["list"]);
    assert_eq!(
        f.world.lock().unwrap().command_log.len(),
        before_io,
        "catalog list performs no device IO"
    );
    assert_eq!(rows["rows"][0]["version_count"], 2);
    assert_eq!(rows["rows"][0]["path"], "photos/a.txt");
    assert_eq!(rows["rows"][0]["tapes"], serde_json::json!(["FIRST"]));
    assert!(f.ok(&["list", "--path-prefix", "absent"])["rows"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(f.ok(&["list", "--tape", "FIRST"])["rows"], rows["rows"]);
    let (code, table, errors) = f.run(&["list"], false);
    assert_eq!(code, ExitCode::SUCCESS, "{errors}");
    println!("CATALOG TABLE\n{table}");
    let no_output = f.root.path().join("list-output");
    let writes = f.writes();
    let listing = f.ok(&[
        "tape",
        "restore",
        "--list",
        "--out",
        no_output.to_str().unwrap(),
    ]);
    assert!(!no_output.exists());
    assert_eq!(f.writes(), writes);
    assert_eq!(listing["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(
        listing["candidates"][0]["manifest"]["rows"][0]["path"],
        "photos/a.txt"
    );
    assert_ne!(
        listing["candidates"][0]["manifest"]["object_id"],
        listing["candidates"][1]["manifest"]["object_id"]
    );
    let (code, transcript, errors) = f.run(&["tape", "restore", "--list"], false);
    assert_eq!(code, ExitCode::SUCCESS, "{errors}");
    println!("TAPE LIST TRANSCRIPT\n{transcript}");
    for (n, selector) in ["photos/", "photos/a.txt"].iter().enumerate() {
        let dest = f.root.path().join(format!("selected-{n}"));
        f.ok(&[
            "tape",
            "restore",
            "--out",
            dest.to_str().unwrap(),
            "--path",
            selector,
        ]);
        for candidate in ["candidate-1", "candidate-2"] {
            assert_eq!(
                std::fs::metadata(dest.join(candidate).join("photos/a.txt"))
                    .unwrap()
                    .modified()
                    .unwrap(),
                source_date
            );
        }
        assert_eq!(
            std::fs::read(dest.join("candidate-1/photos/a.txt")).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(dest.join("candidate-2/photos/a.txt")).unwrap(),
            b"second"
        );
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 2);
    }
    let (code, output, _) = f.run(
        &["tape", "restore", "--list", "--path", "missing.txt"],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(VersionFixture::envelope(&output)["error"]
        .as_str()
        .unwrap()
        .contains("missing.txt"));
    let identified = f.ok(&["tape", "identify"]);
    assert_eq!(identified["status"], "not_finalized");
    assert_eq!(identified["object_count"], 2);
    assert_eq!(identified["finalized"], false);
    assert_eq!(identified["pool"], "default");

    // Terminal replicas include physical separation extents; model enough media.
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("FIRST")
        .unwrap()
        .capacity_bytes = 3 * 1024 * 1024 * 1024;
    // Interrupt after durable request admission, before the transport writes.
    f.interrupt_finalize = true;
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.run(&["tape", "finalize", "--acknowledge-tape", "FIRST"], true)
    }));
    assert!(
        interrupted.is_err(),
        "fixture must reach finalization's first media write"
    );
    f.interrupt_finalize = false;
    let tape_uuid: [u8; 16] = f
        .index()
        .get_tape_by_voltag("FIRST")
        .unwrap()
        .unwrap()
        .tape_uuid
        .try_into()
        .unwrap();
    let accepted = f
        .index()
        .terminal_finalization(&tape_uuid)
        .unwrap()
        .expect("interrupted request was durable");
    let config = remanence_state::load_config(f.config()).unwrap();
    let intent = remanence_state::authority::fixtures::AuthorityBuilder::new(
        config.journal.dir.join("tapes"),
        tape_uuid,
    )
    .build()
    .unwrap()
    .terminal_finalization_intent()
    .unwrap()
    .expect("durable finalization intent");
    let manual = intent.manual.expect("operator close-out identity");
    assert_eq!(manual.reason, "finalized with rem");
    assert_eq!(
        manual.idempotency_key,
        *uuid::Uuid::new_v5(
            &uuid::Uuid::parse_str("c33a391e-7209-5b35-a198-5cab71b91ea4").unwrap(),
            &tape_uuid
        )
        .as_bytes()
    );
    // Opening the drive reconciles abandoned sessions; reads remain available.
    f.ok(&["tape", "identify"]);
    // C8-G2, DEC-2, D-C3a-2d-1: restart recovery no longer fences this
    // interrupted operation's tape. Its finalizing state refuses writes until
    // the same-key finalize completes it.
    let quarantine = f.ok(&["tape", "quarantine", "list"]);
    let fences = quarantine["active_fences"].as_array().unwrap();
    assert!(
        fences.is_empty(),
        "D-C3a-2d-1: no restart fence: {quarantine}"
    );
    let refused_source = f.root.path().join("while-finalizing.txt");
    std::fs::write(&refused_source, b"refused until finalize completes").unwrap();
    let (code, output, errors) = f.run(&["put", refused_source.to_str().unwrap()], true);
    assert_eq!(code, ExitCode::from(1), "D-C3a-2d-1: {output} {errors}");
    let refusal = VersionFixture::envelope(&output);
    let summary = &refusal["result"]["summary"];
    assert!(
        summary["failed"]["error"]
            .as_str()
            .unwrap()
            .contains("tape is not ready for writing: state=\"finalizing\""),
        "D-C3a-2d-1: {refusal}"
    );
    assert_eq!(summary["written"], 0, "D-C3a-2d-1: {refusal}");
    let finalized = f.ok(&["tape", "finalize", "--acknowledge-tape", "FIRST"]);
    assert_eq!(
        finalized["operation_id"],
        accepted.operation_id.unwrap().to_string()
    );
    let retried = f.ok(&["tape", "finalize", "--ack-tape-uuid", "FIRST"]);
    assert_eq!(finalized["operation_id"], retried["operation_id"]);
    assert_eq!(finalized["finalized"], true);
    assert!(finalized["completed_replicas"].is_number());
    let identified = f.ok(&["tape", "identify"]);
    assert_eq!(identified["finalized"], true);
    assert_eq!(identified["object_count"], 2);
    assert!(identified["bytes"].as_u64().unwrap() > 0);
    let verified = f.ok(&["tape", "verify"]);
    assert_eq!(verified["object_count"], 2);
    assert_eq!(verified["status"], "verified");
    let terminal_listing = f.ok(&["tape", "restore", "--list"]);
    assert_eq!(terminal_listing["terminal_index"], true);
    assert_eq!(
        terminal_listing["candidates"][0]["manifest"]["rows"][0]["path"],
        "photos/a.txt"
    );
    assert_eq!(f.ok(&["list"])["rows"][0]["finalized"], true);
}

/// Keyless listing reports identity; decrypted listing validates without extraction.
#[test]
fn encrypted_listing_and_staging_cleanup() {
    let f = VersionFixture::with_parity(false);
    let source = f.root.path().join("secret.txt");
    std::fs::write(&source, b"encrypted member").unwrap();
    let key = remanence_aead::RecipientPrivateKey::new([9; 16], "listing", [9; 32]).unwrap();
    let recipient = f.root.path().join("key.remr");
    let private = f.root.path().join("key.remp");
    std::fs::write(&recipient, key.public_key(0).unwrap().serialize().unwrap()).unwrap();
    std::fs::write(&private, key.serialize()).unwrap();
    let recovery = f.root.path().join("recovery.remr");
    let recovery_key =
        remanence_aead::RecipientPrivateKey::new([10; 16], "recovery", [10; 32]).unwrap();
    std::fs::write(
        &recovery,
        recovery_key.public_key(1).unwrap().serialize().unwrap(),
    )
    .unwrap();
    f.ok(&[
        "put",
        source.to_str().unwrap(),
        "--recipient",
        recipient.to_str().unwrap(),
        "--recipient",
        recovery.to_str().unwrap(),
    ]);
    let listing = f.ok(&["tape", "restore", "--list", "--path", "secret.txt"]);
    assert_eq!(listing["candidates"][0]["manifest"]["encrypted"], true);
    assert!(listing["candidates"][0]["manifest"]["message"]
        .as_str()
        .unwrap()
        .contains("--private-key"));
    let dest = f.root.path().join("not-created");
    let listing = f.ok(&[
        "tape",
        "restore",
        "--list",
        "--private-key",
        private.to_str().unwrap(),
        "--out",
        dest.to_str().unwrap(),
    ]);
    assert!(!dest.exists());
    assert_eq!(
        listing["candidates"][0]["manifest"]["rows"][0]["path"], "secret.txt",
        "{listing}"
    );
    let dest = f.root.path().join("get-error");
    let (code, _, _) = f.run(
        &["get", "secret.txt", "--out", dest.to_str().unwrap()],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    f.ok(&[
        "get",
        "secret.txt",
        "--out",
        dest.to_str().unwrap(),
        "--private-key",
        private.to_str().unwrap(),
    ]);
    assert_eq!(
        std::fs::metadata(dest.join("secret.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        std::fs::metadata(&source).unwrap().modified().unwrap()
    );
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 1);
}

/// A corrupt first object cannot conceal a later valid object's members.
#[test]
fn catalogless_listing_continues_after_invalid_metadata() {
    let f = VersionFixture::with_parity(false);
    let source = f.root.path().join("bad.txt");
    std::fs::write(&source, b"bad").unwrap();
    let written = f.ok(&["put", source.to_str().unwrap()]);
    let id = written["receipts"][0]["object_id"].as_str().unwrap();
    let object = f.index().get_native_object(id).unwrap().unwrap();
    let tape_file = object.instances[0].tape_file_number;
    let good = f.root.path().join("good.txt");
    std::fs::write(&good, b"good").unwrap();
    f.ok(&["put", good.to_str().unwrap()]);
    {
        let mut world = f.world.lock().unwrap();
        let tape = world.tapes.get_mut("FIRST").unwrap();
        let lba = tape.export_image().files[tape_file as usize].start_record;
        let remanence_chaos::model::Record::Block(block) = &mut tape.records[lba] else {
            panic!("object header must be a data block")
        };
        // Preserve discovery magic; break the canonical header checksum.
        block[100] ^= 1;
    }
    let listing = f.ok(&["tape", "restore", "--scan", "--list"]);
    let candidates = listing["candidates"].as_array().unwrap();
    assert!(
        candidates.iter().any(|c| c["status"] == "refused"),
        "{listing}"
    );
    assert!(
        candidates
            .iter()
            .any(|c| c["manifest"]["rows"][0]["path"] == "good.txt"),
        "{listing}"
    );
}

/// Selection never extracts unrequested objects or follows destination symlinks.
#[test]
fn selected_members_keep_destination_containment() {
    let f = VersionFixture::with_parity(false);
    for name in ["a.txt", "b.txt", "c.txt"] {
        let path = f.root.path().join(name);
        std::fs::write(&path, name).unwrap();
        f.ok(&["put", path.to_str().unwrap()]);
    }
    let dest = f.root.path().join("selection");
    f.ok(&[
        "tape",
        "restore",
        "--out",
        dest.to_str().unwrap(),
        "--path",
        "a.txt",
        "--path",
        "c.txt",
    ]);
    assert_eq!(
        std::fs::read(dest.join("candidate-1/a.txt")).unwrap(),
        b"a.txt"
    );
    assert!(!dest.join("candidate-2").exists());
    assert_eq!(
        std::fs::read(dest.join("candidate-3/c.txt")).unwrap(),
        b"c.txt"
    );
    let dest = f.root.path().join("no-match");
    let (code, output, _) = f.run(
        &[
            "tape",
            "restore",
            "--out",
            dest.to_str().unwrap(),
            "--path",
            "missing.txt",
        ],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(VersionFixture::envelope(&output)["error"]
        .as_str()
        .unwrap()
        .contains("missing.txt"));
    assert!(!dest.exists());
    let dest = f.root.path().join("containment");
    let outside = f.root.path().join("outside");
    std::fs::create_dir(&dest).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, dest.join("candidate-1")).unwrap();
    let (code, _, _) = f.run(
        &[
            "tape",
            "restore",
            "--out",
            dest.to_str().unwrap(),
            "--path",
            "a.txt",
        ],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 1);
    f.ok(&["pool", "new", "offsite", "--scheme", "none"]);
    f.new_tape("OFFSITE");
    f.ok(&[
        "tape",
        "init",
        "--label",
        "OFFSITE",
        "--pool",
        "offsite",
        "--generation",
        "L9",
    ]);
    f.ok(&["put", f.root.path().join("a.txt").to_str().unwrap()]);
    let inventory = f.ok(&["list", "--path-prefix", "a."]);
    let rows = inventory["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["pool"], "default");
    assert_eq!(rows[1]["pool"], "offsite");
    assert_eq!(rows[0]["tapes"], serde_json::json!(["FIRST"]));
    assert_eq!(rows[1]["tapes"], serde_json::json!(["OFFSITE"]));
    let offsite = f.ok(&["list", "--tape", "OFFSITE"]);
    assert_eq!(offsite["rows"], serde_json::json!([rows[1]]));
    let id = f.ok(&["tape", "identify"])["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(f.ok(&["list", "--tape", &id])["rows"], offsite["rows"]);
    assert_ne!(
        f.run(&["list", "--tape", "UNKNOWN"], true).0,
        ExitCode::SUCCESS
    );
}

/// The real audit CLI reads library records and prints the same tape subject in JSON and text.
#[test]
fn audit_history_through_daemon() {
    let f = VersionFixture::with_parity(false);
    let tape_uuid = f.ok(&["tape", "identify"])["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let socket = f.root.path().join("daemon.sock");
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let (handle, server) = {
        let _entered = runtime.enter();
        let (handle, state) = f.daemon_state(remanence_state::AppendStagingMode::Serial);
        let probe = std::os::unix::net::UnixListener::bind(&socket)
            .expect("daemon test requires Unix sockets");
        drop(probe);
        std::fs::remove_file(&socket).unwrap();
        let socket = socket.clone();
        let server = runtime.spawn(async move {
            remanence_daemon::serve(state, &socket, None, async {
                stopped.await.unwrap();
            })
            .await
            .unwrap()
        });
        (handle, server)
    };
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(socket.exists(), "daemon must start");
    let endpoint = format!("unix:{}", socket.display());
    let subject_filter = format!("subject_id={tape_uuid}");
    let run = |json: bool| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rem"));
        command
            .env("REM_TEST_NO_LIVE_SCSI", "1")
            .current_dir(f.root.path())
            .args([
                "audit",
                "query",
                "--since",
                "1970-01-01T00:00:00Z",
                "--until",
                "2100-01-01T00:00:00Z",
                "--filter",
                "event=Reprovision",
                "--filter",
                "subject_kind=tape",
                "--filter",
                &subject_filter,
                "--endpoint",
                &endpoint,
            ]);
        if json {
            command.arg("--json");
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let json = run(true);
    let entries: Vec<serde_json::Value> = json
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(!entries.is_empty(), "library history must reach the CLI");
    let text = run(false);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), entries.len());
    for (entry, line) in entries.iter().zip(lines) {
        assert_eq!(entry["detail"]["subject"]["kind"], "tape");
        assert_eq!(entry["detail"]["subject"]["id"], tape_uuid);
        assert_eq!(entry["event_kind"], "Reprovision");
        assert_eq!(
            line,
            format!(
                "{} {} Reprovision tape:{} {} build={}",
                entry["sequence"].as_u64().unwrap(),
                entry["timestamp"].as_str().unwrap(),
                tape_uuid,
                entry["actor"].as_str().unwrap(),
                entry["software_build"].as_str().unwrap(),
            )
        );
    }
    stop.send(()).unwrap();
    runtime.block_on(server).unwrap();
    drop(runtime);
    drop(handle);
}

/// Production CLI and daemon services preserve timestamps through both append modes.
#[test]
fn daemon_put_get_preserves_mtime() {
    for mode in [
        remanence_state::AppendStagingMode::Serial,
        remanence_state::AppendStagingMode::Overlap,
    ] {
        let f = VersionFixture::with_parity(false);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let socket = f.root.path().join("daemon.sock");
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let (handle, server) = {
            let _entered = runtime.enter();
            let (handle, state) = f.daemon_state(mode);
            // Fail loudly at the actual socket operation when sandbox policy forbids it.
            let probe = std::os::unix::net::UnixListener::bind(&socket)
                .expect("daemon test requires Unix sockets");
            drop(probe);
            std::fs::remove_file(&socket).unwrap();
            let socket = socket.clone();
            let server = runtime.spawn(async move {
                remanence_daemon::serve(state, &socket, None, async {
                    stopped.await.unwrap();
                })
                .await
                .unwrap()
            });
            (handle, server)
        };
        for _ in 0..100 {
            if socket.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(socket.exists(), "daemon must start");
        let input = f.root.path().join("dated.txt");
        std::fs::write(&input, b"daemon timestamp payload").unwrap();
        let date = std::time::UNIX_EPOCH + std::time::Duration::new(1_234_567_890, 123_456_789);
        std::fs::File::open(&input)
            .unwrap()
            .set_modified(date)
            .unwrap();
        let endpoint = format!("unix:{}", socket.display());
        let run = |args: &[&str]| {
            let result = std::process::Command::new(env!("CARGO_BIN_EXE_rem"))
                .env("REM_TEST_NO_LIVE_SCSI", "1")
                .current_dir(f.root.path())
                .args(args)
                .args(["--endpoint", &endpoint, "--json"])
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "stdout={} stderr={}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        };
        run(&["put", "dated.txt", "--pool", "default"]);
        let output = f.root.path().join("daemon-restored");
        run(&[
            "get",
            "dated.txt",
            "--caller-id",
            "--dest",
            output.to_str().unwrap(),
        ]);
        assert_eq!(
            std::fs::read(output.join("dated.txt")).unwrap(),
            b"daemon timestamp payload"
        );
        assert_eq!(
            std::fs::metadata(output.join("dated.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            date
        );
        stop.send(()).unwrap();
        runtime.block_on(server).unwrap();
        drop(runtime);
        drop(handle);
    }
}

/// Run the production CLI against a serial daemon while a separate in-process
/// client holds a session on the fixture's only drive.
struct SessionDaemon {
    fixture: VersionFixture,
    state: remanence_api::ApiState,
    endpoint: String,
}

async fn with_session_daemon(test: impl AsyncFnOnce(&SessionDaemon)) {
    let fixture = VersionFixture::with_parity(false);
    let (handle, state) = fixture.daemon_state(remanence_state::AppendStagingMode::Serial);
    let socket = fixture.root.path().join("daemon.sock");
    let daemon = SessionDaemon {
        fixture,
        state: state.clone(),
        endpoint: format!("unix:{}", socket.display()),
    };
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let path = socket.clone();
    let server = tokio::spawn(async move {
        remanence_daemon::serve(state, &path, None, async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(socket.exists(), "daemon must start");
    test(&daemon).await;
    stop.send(()).unwrap();
    server.await.unwrap();
    drop(daemon);
    drop(handle);
}

impl SessionDaemon {
    fn run(&self, args: &[&str], expected: i32) -> String {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        let mut child = Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_TEST_NO_LIVE_SCSI", "1")
            .current_dir(self.fixture.root.path())
            .args(args)
            .args(["--endpoint", &self.endpoint])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("rem {args:?} exceeded 30 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "rem {args:?} stdout={stdout} stderr={stderr}"
        );
        if expected == 0 {
            stdout
        } else {
            stderr
        }
    }

    fn session_json(
        &self,
        args: &[&str],
        expected: i32,
        schema: &str,
        kind: &str,
    ) -> serde_json::Value {
        let mut command = vec!["session"];
        command.extend_from_slice(args);
        command.push("--json");
        let text = self.run(&command, expected);
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value.get("schema").unwrap(), schema);
        assert_eq!(value.get("kind").unwrap(), kind);
        value
    }

    fn sessions(&self, flags: &[&str]) -> Vec<serde_json::Value> {
        let mut args = vec!["list"];
        args.extend_from_slice(flags);
        let list = self.session_json(&args, 0, "rem.session.list.v1", "list");
        list.get("data")
            .unwrap()
            .get("sessions")
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    }

    async fn open_read(&self, tape: uuid::Uuid) -> Vec<u8> {
        use remanence_api::pb::{self, read_session_service_server::ReadSessionService};
        self.state
            .read_session_service()
            .open_read_session(tonic::Request::new(pb::OpenReadSessionRequest {
                target: Some(pb::open_read_session_request::Target::TapeTarget(
                    pb::TapeTarget {
                        tape_uuid: tape.as_bytes().to_vec(),
                        mount_if_needed: true,
                        required_pool_id: "default".into(),
                        allow_unpooled: false,
                    },
                )),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner()
            .session_id
    }

    /// The put receipt identifies the exact tape and object for ReadFile.
    async fn put_and_open(&self, size: usize) -> (uuid::Uuid, remanence_api::pb::ReadFileRequest) {
        std::fs::write(self.fixture.root.path().join("payload"), vec![7; size]).unwrap();
        let receipt = self.run(&["put", "payload", "--pool", "default", "--json"], 0);
        let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
        let object = receipt.get("objects").unwrap().get(0).unwrap();
        let copy = object.get("copies").unwrap().get(0).unwrap();
        let tape = uuid::Uuid::parse_str(copy.get("tape_uuid").unwrap().as_str().unwrap()).unwrap();
        let object =
            uuid::Uuid::parse_str(object.get("object_id").unwrap().as_str().unwrap()).unwrap();
        (
            tape,
            remanence_api::pb::ReadFileRequest {
                session_id: self.open_read(tape).await,
                object_id: object.as_bytes().to_vec(),
                ..Default::default()
            },
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_list_and_close_free_a_silent_read_session() {
    use remanence_api::pb::{self, read_session_service_server::ReadSessionService};
    with_session_daemon(async |daemon| {
        let (tape, request) = daemon.put_and_open(1024).await;
        let id = uuid::Uuid::from_slice(&request.session_id)
            .unwrap()
            .to_string();
        let sessions = daemon.sessions(&[]);
        assert_eq!(sessions.len(), 1);
        let row = &sessions[0];
        assert_eq!(row.get("session_id").unwrap(), &id);
        assert_eq!(row.get("kind").unwrap(), "read");
        assert_eq!(row.get("state").unwrap(), "waiting");
        assert_eq!(row.get("library_serial").unwrap(), "UNEXPOSED");
        assert_eq!(row.get("bay").unwrap(), 256);
        assert_eq!(row.get("tape_uuid").unwrap(), &tape.to_string());
        assert!(row.get("opened_at").unwrap().is_string());
        for key in [
            "write_state",
            "last_checkpoint_at",
            "pending_checkpoint_objects",
            "pending_checkpoint_bytes",
            "objects_committed",
            "detail",
        ] {
            assert!(row.get(key).is_none(), "{key} in {row}");
        }
        let text = daemon.run(&["session", "list"], 0);
        assert_eq!(text.lines().count(), 1);
        assert!(
            text.starts_with(&format!("{id} read waiting library=UNEXPOSED bay=0x0100 ")),
            "{text}"
        );

        let closed = daemon.session_json(&["close", &id], 0, "rem.session.close.v1", "item");
        assert_eq!(
            closed.get("data").unwrap(),
            &serde_json::json!({
                "session_id": id, "kind": "read", "state": "closed",
                "library_serial": "UNEXPOSED", "bay": 256, "tape_uuid": tape.to_string(),
            })
        );
        assert_eq!(daemon.sessions(&[]).len(), 0);
        assert_eq!(daemon.run(&["session", "list"], 0), "(no sessions)\n");
        let reader = daemon.state.read_session_service();
        let error = reader
            .read_file(tonic::Request::new(request))
            .await
            .err()
            .expect("old session must be invalid");
        assert_eq!(error.code(), tonic::Code::NotFound);
        let session_id = daemon.open_read(tape).await;
        reader
            .close_read_session(tonic::Request::new(pb::CloseReadSessionRequest {
                session_id,
                ..Default::default()
            }))
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_close_refuses_a_write_session_and_leaves_it_open() {
    use remanence_api::pb::{self, write_session_service_server::WriteSessionService};
    with_session_daemon(async |daemon| {
        let writer = daemon.state.write_session_service();
        let session_id = writer
            .open_write_session(tonic::Request::new(pb::OpenWriteSessionRequest {
                target: Some(pb::open_write_session_request::Target::PoolTarget(
                    pb::TapePoolTarget {
                        pool_id: "default".into(),
                        mount_if_needed: true,
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner()
            .session_id;
        let id = uuid::Uuid::from_slice(&session_id).unwrap().to_string();
        let sessions = daemon.sessions(&[]);
        assert_eq!(sessions.len(), 1);
        let row = &sessions[0];
        assert_eq!(row.get("session_id").unwrap(), &id);
        assert_eq!(row.get("kind").unwrap(), "write");
        assert_eq!(row.get("state").unwrap(), "waiting");
        assert_eq!(row.get("write_state").unwrap(), "open");
        assert_eq!(row.get("pending_checkpoint_objects").unwrap(), 0);
        assert_eq!(row.get("pending_checkpoint_bytes").unwrap(), 0);
        assert_eq!(row.get("objects_committed").unwrap(), 0);
        assert!(row.get("last_checkpoint_at").unwrap().is_null());
        let error = daemon.session_json(&["close", &id], 1, "rem.error.v1", "error");
        assert_eq!(error.get("code").unwrap(), "write_session_not_closed");
        assert!(error
            .get("message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("restart rem-daemon"));
        assert_eq!(daemon.sessions(&[]), sessions);
        let session = writer
            .get_write_session(tonic::Request::new(pb::GetWriteSessionRequest {
                session_id: session_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            session.state(),
            pb::write_session::State::WriteSessionStateOpen
        );
        writer
            .close_write_session(tonic::Request::new(pb::CloseWriteSessionRequest {
                session_id,
                ..Default::default()
            }))
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_busy_is_listed_and_close_refused() {
    use remanence_api::pb::{self, read_session_service_server::ReadSessionService};
    use std::time::{Duration, Instant};
    use tokio::time::timeout;
    with_session_daemon(async |daemon| {
        let (tape, request) = daemon.put_and_open(5 * 1024 * 1024).await;
        let id = uuid::Uuid::from_slice(&request.session_id)
            .unwrap()
            .to_string();
        let reader = daemon.state.read_session_service();
        let get = pb::GetReadSessionRequest {
            session_id: request.session_id.clone(),
        };
        let stream = reader
            .read_file(tonic::Request::new(request))
            .await
            .unwrap()
            .into_inner();
        // ReadFile enqueues before it returns. A full stream blocks the next actor command.
        let probe = reader.get_read_session(tonic::Request::new(get.clone()));
        assert!(timeout(Duration::from_secs(1), probe).await.is_err());
        eprintln!("GetReadSession timed out after 1 s with the stream unconsumed");
        let start = Instant::now();
        let sessions = daemon.sessions(&["--busy-after", "1"]);
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(sessions.len(), 1);
        let row = &sessions[0];
        assert_eq!(row.get("state").unwrap(), "busy");
        assert!(row.get("kind").unwrap().is_null());
        assert_eq!(row.get("session_id").unwrap(), &id);
        assert_eq!(row.get("tape_uuid").unwrap(), &tape.to_string());
        let error = daemon.session_json(
            &["close", &id, "--busy-after", "1"],
            1,
            "rem.error.v1",
            "error",
        );
        assert_eq!(error.get("code").unwrap(), "session_busy");
        drop(stream);
        timeout(
            Duration::from_secs(10),
            reader.get_read_session(tonic::Request::new(get)),
        )
        .await
        .unwrap()
        .unwrap();
        let closed = daemon.session_json(&["close", &id], 0, "rem.session.close.v1", "item");
        assert_eq!(closed.get("data").unwrap().get("state").unwrap(), "closed");
    })
    .await;
}

/// Exact selectors and unresolved selectors must refuse before creating any output.
#[test]
fn selection_is_validated_before_output() {
    let f = VersionFixture::with_parity(false);
    let source = f.root.path().join("photos.txt");
    std::fs::write(&source, b"photo").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    for selectors in [vec!["photos"], vec!["photos.txt", "missing.txt"]] {
        let dest = f.root.path().join("no-output");
        let mut args = vec!["tape", "restore", "--out", dest.to_str().unwrap()];
        for selector in selectors {
            args.extend(["--path", selector]);
        }
        assert_ne!(f.run(&args, true).0, ExitCode::SUCCESS);
        assert!(!dest.exists());
    }
}

/// Keep the WAL writer in a separate process, as it is for inventory commands.
struct InventoryWriter(
    std::process::Child,
    std::io::BufReader<std::process::ChildStdout>,
);

impl Drop for InventoryWriter {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        use std::io::Read;
        self.1.read_to_end(&mut Vec::new()).unwrap();
        assert!(self.0.wait().unwrap().success(), "inventory writer failed");
    }
}

fn inventory_writer(f: &VersionFixture) -> InventoryWriter {
    use std::io::BufRead;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "catalog_inventory_writer_child", "--nocapture"])
        .env("REM_TEST_INVENTORY_WRITER", f.config())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    loop {
        let mut line = String::new();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "writer exited before ready"
        );
        if line.trim().ends_with("writer-ready") {
            break;
        }
    }
    InventoryWriter(child, output)
}

/// Child-process entrypoint; the parent keeps stdin open until reads finish.
#[test]
fn catalog_inventory_writer_child() {
    use std::io::{Read, Write};
    let Some(config) = std::env::var_os("REM_TEST_INVENTORY_WRITER") else {
        // The ordinary test invocation exercises the child entrypoint as well.
        let f = VersionFixture::with_parity(false);
        drop(inventory_writer(&f));
        return;
    };
    let config = remanence_state::load_config(config).unwrap();
    let mut writer = remanence_state::projector::open(&config.index.sqlite_path)
        .map(|catalog| catalog.write_handle())
        .unwrap();
    writer
        .upsert_tape_pool_projection(remanence_state::TapePoolProjectionInput {
            pool_id: "live-wal".into(),
            display_name: None,
            copy_class: None,
            content_class: None,
            created_at_utc: None,
        })
        .unwrap();
    println!("writer-ready");
    std::io::stdout().flush().unwrap();
    std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
}

/// Catalog inventory leaves every state byte and file timestamp unchanged.
#[test]
fn catalog_list_does_not_mutate_state() {
    fn snapshot(
        root: &std::path::Path,
    ) -> std::collections::BTreeMap<std::path::PathBuf, (Vec<u8>, std::time::SystemTime)> {
        let mut result = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                result.extend(snapshot(&entry.path()));
            } else {
                result.insert(
                    entry.path(),
                    (
                        std::fs::read(entry.path()).unwrap(),
                        entry.metadata().unwrap().modified().unwrap(),
                    ),
                );
            }
        }
        result
    }
    let f = VersionFixture::with_parity(false);
    // Keep WAL and shared memory live; listing must neither ignore the WAL
    // nor alter its read marks. The second pool exists only in the WAL.
    let _writer = inventory_writer(&f);
    let before = snapshot(&f.root.path().join("state"));
    let inventory = remanence_state::CatalogReader::open_inventory(
        &remanence_state::load_config(f.config())
            .unwrap()
            .index
            .sqlite_path,
    )
    .unwrap();
    assert!(inventory.get_tape_pool("live-wal").unwrap().is_some());
    drop(inventory);
    assert_eq!(snapshot(&f.root.path().join("state")), before);
    f.ok(&["list"]);
    assert_eq!(snapshot(&f.root.path().join("state")), before);
}

/// A subprocess isolates TMPDIR from parallel tests and exercises a complete get.
#[test]
fn standalone_get_ignores_tmpdir() {
    const CHILD: &str = "REM_TEST_RESTORE_TMPDIR_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let f = VersionFixture::with_parity(false);
        let source = f.root.path().join("input.txt");
        std::fs::write(&source, b"restore").unwrap();
        f.ok(&["put", source.to_str().unwrap()]);
        let dest = f.root.path().join("output");
        // VersionFixture needs a usable temp root; only restoration gets the bad TMPDIR.
        unsafe {
            std::env::set_var("TMPDIR", f.root.path().join("absent"));
        }
        f.ok(&["get", "input.txt", "--out", dest.to_str().unwrap()]);
        assert_eq!(std::fs::read(dest.join("input.txt")).unwrap(), b"restore");
    } else {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "standalone_get_ignores_tmpdir",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

/// The real daemon ingress and drive actor round trip a timestamp without a socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_process_daemon_append_preserves_mtime() {
    use remanence_api::pb::read_session_service_server::ReadSessionService;
    use remanence_api::pb::{self, write_session_service_server::WriteSessionService};
    use sha2::{Digest, Sha256};
    use tokio_stream::StreamExt;
    for mode in [
        remanence_state::AppendStagingMode::Serial,
        remanence_state::AppendStagingMode::Overlap,
    ] {
        let f = VersionFixture::with_parity(false);
        let (handle, state) = f.daemon_state(mode);
        let service = state.write_session_service();
        let session = service
            .open_write_session(tonic::Request::new(pb::OpenWriteSessionRequest {
                target: Some(pb::open_write_session_request::Target::PoolTarget(
                    pb::TapePoolTarget {
                        pool_id: "default".into(),
                        mount_if_needed: true,
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        let payload = b"daemon timestamp payload";
        let digest = Sha256::digest(payload).to_vec();
        let mtime = "1234567890.123456789";
        let messages = vec![
            pb::append_object_message::Payload::Start(pb::AppendObjectStart {
                session_id: session.session_id.clone(),
                caller_object_id: "dated.txt".into(),
                declared_size_bytes: Some(payload.len() as u64),
                expected_content_sha256: Some(digest.clone()),
                source_replay_capability: pb::SourceReplayCapability::ReplayFromStart as i32,
                mtime: Some(mtime.into()),
                ..Default::default()
            }),
            pb::append_object_message::Payload::Chunk(pb::AppendObjectChunk {
                session_id: session.session_id.clone(),
                data: payload.to_vec(),
            }),
            pb::append_object_message::Payload::Finish(pb::AppendObjectFinish {
                session_id: session.session_id.clone(),
                expected_content_sha256: Some(digest),
                ..Default::default()
            }),
        ]
        .into_iter()
        .map(|payload| {
            Ok(pb::AppendObjectMessage {
                payload: Some(payload),
            })
        });
        let record = service
            .append_object_from_stream(tonic::Request::new(tokio_stream::iter(messages)))
            .await
            .unwrap_or_else(|e| panic!("{mode:?}: {e}"))
            .into_inner();
        service
            .close_write_session(tonic::Request::new(pb::CloseWriteSessionRequest {
                session_id: session.session_id,
                ..Default::default()
            }))
            .await
            .unwrap();
        let object_id = uuid::Uuid::from_slice(&record.object_id)
            .unwrap()
            .to_string();
        let files = f.index().list_native_object_files(&object_id).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].mtime.as_deref(), Some(mtime));
        let reader = state.read_session_service();
        let read_session = reader
            .open_read_session(tonic::Request::new(pb::OpenReadSessionRequest {
                target: Some(pb::open_read_session_request::Target::TapeTarget(
                    pb::TapeTarget {
                        tape_uuid: session.tape_uuid.clone().expect("write session tape"),
                        mount_if_needed: true,
                        required_pool_id: "default".into(),
                        allow_unpooled: false,
                    },
                )),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        let mut stream = reader
            .read_file(tonic::Request::new(pb::ReadFileRequest {
                session_id: read_session.session_id.clone(),
                object_id: record.object_id,
                file_id: files[0].file_id.as_bytes().to_vec(),
                stream_chunk_bytes: 1024,
            }))
            .await
            .unwrap()
            .into_inner();
        let mut restored = Vec::new();
        while let Some(chunk) = stream.next().await {
            restored.extend(chunk.unwrap().data);
        }
        assert_eq!(restored, payload);
        reader
            .close_read_session(tonic::Request::new(pb::CloseReadSessionRequest {
                session_id: read_session.session_id,
                ..Default::default()
            }))
            .await
            .unwrap();
        state.shutdown_drive_pool().await.unwrap();
        drop(stream);
        drop(reader);
        drop(service);
        drop(state);
        drop(handle);
    }
}

/// Inventory must work with no writable temp directory, including uncheckpointed WAL rows.
#[test]
fn catalog_inventory_never_copies_to_tmpdir() {
    const CHILD: &str = "REM_TEST_INVENTORY_CHILD";
    if let Some(config) = std::env::var_os(CHILD) {
        let config = remanence_state::load_config(config).unwrap();
        let index =
            remanence_state::CatalogReader::open_inventory(&config.index.sqlite_path).unwrap();
        assert!(index.get_tape_pool("live-wal").unwrap().is_some());
    } else {
        let f = VersionFixture::with_parity(false);
        let mut writer = f.index();
        writer
            .upsert_tape_pool_projection(remanence_state::TapePoolProjectionInput {
                pool_id: "live-wal".into(),
                display_name: None,
                copy_class: None,
                content_class: None,
                created_at_utc: None,
            })
            .unwrap();
        let directory = writer.path().parent().unwrap().to_owned();
        let snapshot = || {
            std::fs::read_dir(&directory)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    (
                        e.file_name(),
                        (
                            std::fs::read(e.path()).unwrap(),
                            e.metadata().unwrap().modified().unwrap(),
                        ),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = snapshot();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "catalog_inventory_never_copies_to_tmpdir",
                "--nocapture",
            ])
            .env(CHILD, f.config())
            .env("TMPDIR", f.root.path().join("absent"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(snapshot(), before);
        drop(writer);
        // Also exercise the closed-catalog case, where SQLite must not create sidecars.
        let before = snapshot();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "catalog_inventory_never_copies_to_tmpdir",
                "--nocapture",
            ])
            .env(CHILD, f.config())
            .env("TMPDIR", f.root.path().join("absent"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(snapshot(), before);
    }
}

/// Resolve a caller-supplied symlink root while retaining member containment.
#[test]
fn standalone_get_accepts_symlink_destination() {
    let f = VersionFixture::with_parity(false);
    let source = f.root.path().join("input.txt");
    std::fs::write(&source, b"restore").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    let dest = f.root.path().join("output");
    std::fs::create_dir(&dest).unwrap();
    let link = f.root.path().join("output-link");
    std::os::unix::fs::symlink(&dest, &link).unwrap();
    f.ok(&["get", "input.txt", "--out", link.to_str().unwrap()]);
    assert_eq!(std::fs::read(dest.join("input.txt")).unwrap(), b"restore");
    std::fs::remove_file(dest.join("input.txt")).unwrap();
    let outside = f.root.path().join("outside.txt");
    std::fs::write(&outside, b"untouched").unwrap();
    std::os::unix::fs::symlink(&outside, dest.join("input.txt")).unwrap();
    assert_ne!(
        f.run(&["get", "input.txt", "--out", link.to_str().unwrap()], true)
            .0,
        ExitCode::SUCCESS
    );
    assert_eq!(std::fs::read(outside).unwrap(), b"untouched");
}

/// Setup uses fixture discovery and persists only an affirmative, unique choice.
#[test]
fn setup_selects_one_drive_and_refuses_zero_or_two() {
    use remanence_chaos::model::{DeviceRole, ModelTransport, VirtualWorld};
    use std::sync::{Arc, Mutex};
    for (count, incomplete, select) in [
        (0, false, false),
        (1, false, false),
        (2, false, false),
        (1, true, false),
        (2, false, true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let worlds: Vec<_> = (0..count)
            .map(|i| {
                Arc::new(Mutex::new(VirtualWorld::single_drive(
                    "HIDDEN",
                    0x100,
                    format!("DRIVE-{i}"),
                    0x400,
                    0,
                )))
            })
            .collect();
        let devices: Vec<_> = (0..count)
            .map(|i| remanence_library::DeviceAttachment {
                sg_path: format!("/dev/setup-{i}").into(),
                sysfs_path: format!("/sys/setup-{i}").into(),
            })
            .collect();
        let mut out = Vec::new();
        let mut errors = Vec::new();
        let mut args = vec!["rem", "setup", "--yes", "--json"];
        if select {
            args.extend(["--device", "/dev/setup-1"]);
        }
        let code = remanence_cli::run_with_standalone_test_enumeration(
            &args,
            root.path(),
            &root.path().join("state"),
            &root.path().join("absent"),
            &root.path().join("locks"),
            remanence_library::sysfs::DeviceEnumeration {
                devices,
                warnings: if incomplete {
                    vec![remanence_library::DiscoveryWarning::DeviceUnreachable {
                        path: "/dev/unreachable".into(),
                        source: remanence_library::IoErrorKind::from(&std::io::Error::from(
                            std::io::ErrorKind::PermissionDenied,
                        )),
                    }]
                } else {
                    vec![]
                },
            },
            |path| {
                let i: usize = path
                    .to_str()
                    .unwrap()
                    .rsplit('-')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                Ok(Box::new(ModelTransport::new(
                    worlds[i].clone(),
                    DeviceRole::Drive { bay: 0x100 },
                )))
            },
            &mut out,
            &mut errors,
        );
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let config_path = root.path().join("state/rem/config.toml");
        if count == 1 || select {
            assert_eq!(code, ExitCode::SUCCESS, "{value}");
            let saved: remanence_state::RemConfig =
                toml::from_str(&std::fs::read_to_string(config_path).unwrap()).unwrap();
            assert_eq!(
                saved.home.unwrap().drive_serial.as_deref(),
                Some(if select { "DRIVE-1" } else { "DRIVE-0" })
            );
            assert_eq!(saved.standalone_drives.len(), usize::from(incomplete));
            if incomplete {
                assert_eq!(saved.standalone_drives[0].serial, "DRIVE-0");
                assert!(!String::from_utf8_lossy(&errors).contains("[y/N]"));
            }
            assert!(
                saved.journal.require_trusted_volume,
                "diagnostics must not weaken saved durability policy"
            );
        } else {
            assert_ne!(code, ExitCode::SUCCESS, "{value}");
            assert!(
                !config_path.exists(),
                "ambiguous discovery must not save configuration"
            );
            assert!(value["error"].as_str().unwrap().contains(if count == 0 {
                "no standalone"
            } else {
                "exactly one"
            }));
        }
    }
}

/// Binary coverage is limited to help parsing, with an explicit route independent of host config.
#[test]
fn top_level_standalone_help_never_discovers() {
    for args in [
        vec!["tape", "--help"],
        vec!["help", "tape", "init"],
        vec!["tape", "help", "init"],
        vec!["put", "--help"],
    ] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_TEST_NO_LIVE_SCSI", "1")
            .args(["--device", "/dev/fixture"])
            .args(&args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8(result.stdout)
            .unwrap()
            .contains("--allow-device"));
    }
}

/// Saved authorization resolves by discovery and cannot authorize an explicit different path.
#[test]
fn saved_drive_defaults_feed_the_existing_device_gate() {
    let mut f = VersionFixture::new();
    f.ok(&["setup", "--yes"]);
    f.home_default = true;
    let identity = f.ok(&["tape", "identify"]);
    assert_eq!(identity["label"], "FIRST");
    let (code, out, _) = f.run(
        &["tape", "identify", "--allow-device", "ANOTHER-DRIVE"],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(VersionFixture::envelope(&out)["error"]
        .as_str()
        .unwrap()
        .contains("does not authorize"));
    let (code, out, _) = f.run(&["tape", "identify", "--device", "/dev/other"], true);
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(VersionFixture::envelope(&out)["error"]
        .as_str()
        .unwrap()
        .contains("explicit --allow-device"));
    let (code, out, _) = f.run(
        &[
            "tape",
            "identify",
            "--device",
            "/dev/other",
            "--allow-device",
            "HOME-DRIVE",
        ],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    let error = VersionFixture::envelope(&out)["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        error.contains("no SCSI device at /dev/other") && error.contains("/dev/home-model"),
        "{error}"
    );
}

/// Pin the public help output while checking every individual flag in parser tests.
#[test]
fn top_level_help_snapshot() {
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_rem"))
        .env("REM_TEST_NO_LIVE_SCSI", "1")
        .arg("--help")
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        include_str!("snapshots/rem-help.txt")
    );
}

/// Setup preserves unrelated bytes and supports reruns, replacement and pool creation.
#[test]
fn setup_preserves_config_and_reports_one_human_sentence() {
    let f = VersionFixture::new();
    let original = std::fs::read_to_string(f.config()).unwrap();
    let (code, out, errors) = f.run(&["setup", "--yes"], false);
    assert_eq!(code, ExitCode::SUCCESS, "{errors}");
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(
        out.starts_with("saved ") && out.ends_with("serial HOME-DRIVE as this host's drive\n"),
        "{out}"
    );
    assert!(!errors.contains("[y/N]"));
    let saved = std::fs::read_to_string(f.config()).unwrap();
    assert!(saved.starts_with(&original));
    let loaded = remanence_state::load_config(f.config()).unwrap();
    let roundtrip = remanence_state::parse_config_toml(&toml::to_string(&loaded).unwrap()).unwrap();
    assert_eq!(
        toml::to_string(&loaded).unwrap(),
        toml::to_string(&roundtrip).unwrap()
    );
    let edited = format!(
        "# operator comment\n{}",
        saved.replace("HOME-DRIVE", "OLD-DRIVE")
    );
    std::fs::write(f.config(), &edited).unwrap();
    let (code, out, errors) = f.run(&["setup", "--yes"], true);
    assert_eq!(code, ExitCode::SUCCESS, "{out} {errors}");
    assert_eq!(
        std::fs::read_to_string(f.config()).unwrap(),
        edited.replace("OLD-DRIVE", "HOME-DRIVE")
    );
    let (code, out, errors) = f.run(&["pool", "new", "offsite"], true);
    assert_eq!(code, ExitCode::SUCCESS, "{out} {errors}");
    let before = std::fs::read_to_string(f.config()).unwrap();
    let (code, out, errors) = f.run(&["setup", "--yes"], true);
    assert_eq!(code, ExitCode::SUCCESS, "{out} {errors}");
    assert_eq!(std::fs::read_to_string(f.config()).unwrap(), before);
}

/// A test-spawned production binary refuses discovery without an environment guard.
#[test]
fn cli_children_always_disable_live_scsi() {
    let home = tempfile::tempdir().unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_rem"))
        .env_remove("REM_TEST_NO_LIVE_SCSI")
        .env_remove("REM_TEST_LIVE_SCSI")
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", home.path())
        .args(["drives"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("live SCSI access is forbidden"),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

/// Pin the defaults at durable admission through the actual finalize dispatcher.
#[test]
#[ignore = "ruling 20 (next landing): unknown-generation adoption is refused until LtoGen::Unknown lands; the finalize defaults are pinned by restore_dates_listing_and_member_selection; D-L2-CLI-1-1"]
fn finalize_stores_literal_defaults_for_fixed_tape() {
    let mut f = VersionFixture::with_parity(false);
    let tape_uuid = *uuid::Uuid::parse_str("42424242-4242-4242-8242-424242424242")
        .unwrap()
        .as_bytes();
    {
        let mut world = f.world.lock().unwrap();
        let tape = world.tapes.get_mut("FIRST").unwrap();
        let remanence_chaos::model::Record::Block(block) = &mut tape.records[0] else {
            panic!("initialized tape must start with bootstrap");
        };
        let mut bootstrap = remanence_parity::bootstrap::parse_bootstrap_block(block).unwrap();
        bootstrap.tape_uuid = tape_uuid;
        block.fill(0);
        remanence_parity::bootstrap::write_bootstrap_block(&bootstrap, block).unwrap();
        tape.capacity_bytes = 3 * 1024 * 1024 * 1024;
    }
    f.ok(&["tape", "adopt", "--label", "FIXED", "--pool", "default"]);
    f.ok(&["tape", "set-generation", "--generation", "L9"]);
    let source = f.root.path().join("fixed.txt");
    std::fs::write(&source, b"fixed identity").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    f.interrupt_finalize = true;
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            f.run(&["tape", "finalize", "--acknowledge-tape", "FIXED"], true)
        }))
        .is_err(),
        "must reach the first terminal media write"
    );
    let config = remanence_state::load_config(f.config()).unwrap();
    let intent = remanence_state::authority::fixtures::AuthorityBuilder::new(
        config.journal.dir.join("tapes"),
        tape_uuid,
    )
    .build()
    .unwrap()
    .terminal_finalization_intent()
    .unwrap()
    .expect("durable request");
    let manual = intent.manual.unwrap();
    assert_eq!(manual.reason, "finalized with rem");
    assert_eq!(
        uuid::Uuid::from_bytes(manual.idempotency_key).to_string(),
        "ec179b67-8df5-5ebe-b713-079b6e7ef632"
    );
}

/// Explicit daemon selection must not suggest switching to standalone setup on failure.
#[test]
fn explicit_endpoint_connection_error_has_no_setup_hint() {
    let home = tempfile::tempdir().unwrap();
    let endpoint = format!("unix:{}", home.path().join("absent.sock").display());
    for endpoint_args in [
        vec!["--endpoint".to_string(), endpoint.clone()],
        vec![format!("--endpoint={endpoint}")],
    ] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_TEST_NO_LIVE_SCSI", "1")
            .env("HOME", home.path())
            .env("XDG_STATE_HOME", home.path())
            .args(["get", "42424242-4242-4242-8242-424242424242", "--out"])
            .arg(home.path().join("restore"))
            .args(endpoint_args)
            .output()
            .unwrap();
        assert!(!result.status.success());
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(error.contains("connect daemon at"), "{error}");
        assert!(!error.contains("rem setup"), "{error}");
    }
}

/// The public local rebuild command reconstructs tape-level verification from the typed verdict
/// record (D-C3a-2-1).
#[test]
fn rebuild_command_restores_tape_verification_record() {
    use remanence_state::{
        library_log::{AuditActor, VerificationOutcome},
        library_runtime::VerdictFacts,
    };
    let f = VersionFixture::with_parity(false);
    let tape = f.index().get_tape_by_voltag("FIRST").unwrap().unwrap();
    let text = std::fs::read_to_string(f.config())
        .unwrap()
        .replace("[journal]\n", "[journal]\nrequire_trusted_volume = false\n");
    std::fs::write(f.config(), text).unwrap();
    let config = remanence_state::load_config(f.config()).unwrap();
    let before_verdict = f.root.path().join("projection-before-verdict.sqlite");
    std::fs::copy(&config.index.sqlite_path, &before_verdict).unwrap();
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    let library_uuid = state.library_runtime().manifest().library_uuid();
    let operation = *uuid::Uuid::new_v4().as_bytes();
    state
        .library_runtime()
        .record_verification_verdict(
            operation,
            tape.tape_uuid.as_slice().try_into().unwrap(),
            VerdictFacts {
                native_reference: None,
                outcome: VerificationOutcome::VerifiedComplete,
                unprotected: None,
                modes: 0x7f,
                edition_digest: Some([0x67; 32]),
            },
            AuditActor::System,
        )
        .unwrap();
    drop(state);
    let records = library_records_read_only(&f.config(), library_uuid);
    let record = records
        .iter()
        .find(|record| {
            record
                .verification_verdict()
                .is_some_and(|verdict| verdict.operation == operation)
        })
        .unwrap();
    let expected_time = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(
        record.envelope.timestamp_unix_ns,
    ))
    .unwrap()
    .format(&time::format_description::well_known::Rfc3339)
    .unwrap();
    // Keep the typed authority but remove the projection made by the append.
    std::fs::copy(&before_verdict, &config.index.sqlite_path).unwrap();
    assert!(f
        .index()
        .get_tape(&tape.tape_uuid)
        .unwrap()
        .unwrap()
        .last_verified_at_utc
        .is_none());
    for _ in 0..2 {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_TEST_NO_LIVE_SCSI", "1")
            .args([
                "rebuild-catalog-from-journals",
                "--config",
                f.config().to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("rebuild-catalog-from-journals ok")
        );
        let rebuilt = f.index().get_tape(&tape.tape_uuid).unwrap().unwrap();
        assert_eq!(
            rebuilt.last_verified_at_utc.as_deref(),
            Some(expected_time.as_str())
        );
        assert_eq!(rebuilt.last_verification_state, Some(2));
        assert_eq!(rebuilt.last_verified_edition_digest, Some(vec![0x67; 32]));
    }
}

/// Run offline catalog commands through the public CLI spelling; discovery is forbidden.
fn offline_catalog_cli(args: &[&str]) -> (ExitCode, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = remanence_cli::run_offline_catalog_for_test(args, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}
fn authority_hashes(
    config: &remanence_state::RemConfig,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    use sha2::{Digest, Sha256};
    fn visit(path: &Path, hashes: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(&path, hashes);
            } else {
                hashes.insert(
                    path.clone(),
                    Sha256::digest(std::fs::read(path).unwrap()).to_vec(),
                );
            }
        }
    }
    let mut hashes = Default::default();
    visit(&config.journal.dir, &mut hashes);
    visit(&config.audit.dir, &mut hashes);
    hashes
}
/// Rebuild preserves typed library and tape authority byte for byte, including a torn final
/// library-log prefix and ambiguity markers (D-C3a-2-1).
#[test]
fn cli_projection_rebuild_hashes_logs_audit_and_ambiguity_markers_without_reset() {
    let f = VersionFixture::with_parity(false);
    let source = f.root.path().join("rebuild.txt");
    std::fs::write(&source, b"rebuild evidence").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    let config = remanence_state::load_config(f.config()).unwrap();
    let _tripwire = remanence_state::RejectResetHelpers::install();
    let before = authority_hashes(&config);
    let config_path = f.config();
    let args = [
        "rem",
        "rebuild-catalog-from-journals",
        "--config",
        config_path.to_str().unwrap(),
    ];
    let (code, out, err) = offline_catalog_cli(&args);
    assert_eq!(code, ExitCode::SUCCESS, "{err}");
    assert!(out.contains("tape logs: 1"), "{out}");
    assert_eq!(authority_hashes(&config), before);
    // Replay tolerates a torn trailing prefix in the final library-log segment; only explicit
    // tail repair rewrites it, so protected rebuild must leave it byte for byte.
    let library_path = before
        .keys()
        .find(|p| p.extension().is_some_and(|e| e == "remlib"))
        .unwrap();
    {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(library_path)
            .unwrap()
            .write_all(&[0, 0])
            .unwrap();
    }
    let torn = authority_hashes(&config);
    let (code, _, err) = offline_catalog_cli(&args);
    assert_eq!(code, ExitCode::SUCCESS, "{err}");
    assert_eq!(authority_hashes(&config), torn);
    let log = before
        .keys()
        .find(|p| p.extension().is_some_and(|e| e == "remtape"))
        .unwrap();
    std::fs::write(log.with_extension("ambiguous"), b"must survive rebuild").unwrap();
    let fenced = authority_hashes(&config);
    assert_ne!(offline_catalog_cli(&args).0, ExitCode::SUCCESS);
    assert_eq!(authority_hashes(&config), fenced);
}
#[test]
fn cli_projection_rebuild_does_not_create_an_audit_segment() {
    let f = VersionFixture::with_parity(false);
    let config = remanence_state::load_config(f.config()).unwrap();
    std::fs::remove_dir_all(&config.audit.dir).unwrap();
    std::fs::create_dir(&config.audit.dir).unwrap();
    let before = authority_hashes(&config);
    let _tripwire = remanence_state::RejectResetHelpers::install();
    let (code, _, err) = offline_catalog_cli(&[
        "rem",
        "rebuild-catalog-from-journals",
        "--config",
        f.config().to_str().unwrap(),
    ]);
    assert!(err.contains("RebuildWouldDropLibraryRecords"), "{err}");
    assert_eq!(code, ExitCode::from(1), "{err}");
    assert_eq!(authority_hashes(&config), before);
    assert_eq!(std::fs::read_dir(&config.audit.dir).unwrap().count(), 0);
    k94_sql_loss(&f);
    k94_success(&f);
    assert_eq!(std::fs::read_dir(&config.audit.dir).unwrap().count(), 0);
}

/// Declared reset of the schema-22 predecessor admits fresh I/O and leaves exactly one reset
/// boundary diagnostic as the first typed library-log record (D-C3a-2-1).
#[test]
fn harness_reset_schema22_predecessor_then_admit_write_and_read() {
    let f = VersionFixture::with_parity(false);
    let config = remanence_state::load_config(f.config()).unwrap();
    std::fs::remove_file(config.daemon.state_dir.join("authority-format")).unwrap();
    let db = rusqlite::Connection::open(&config.index.sqlite_path).unwrap();
    // Restore the predecessor's table shape as well as its version: reset
    // admission validates the historical instance table without migrating it.
    db.execute_batch("alter table object_instances rename to object_copies;
        alter table object_copies add column pool_id text;
        drop table tape_log_projection; drop table tape_log_object_commits; pragma user_version=22;").unwrap();
    drop(db);
    std::fs::create_dir_all(config.journal.dir.join("checkpoints")).unwrap();
    for path in [
        config.journal.dir.join("old.remjournal"),
        config.journal.dir.join("checkpoints/old.remcheckpoint"),
        config.journal.dir.join("checkpoints/old.init"),
    ] {
        std::fs::write(path, b"predecessor authority").unwrap();
    }
    let (code, _, err) = offline_catalog_cli(&[
        "rem",
        "reset-catalog",
        "--config",
        f.config().to_str().unwrap(),
        "--i-understand-this-erases-the-catalog",
    ]);
    assert_eq!(code, ExitCode::SUCCESS, "{err}");
    assert!(config.daemon.state_dir.join("authority-format").exists());
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    assert_eq!(
        state.catalog().schema_version().unwrap(),
        remanence_state::projector::index::SCHEMA_VERSION
    );
    drop(state);
    assert!(!config.journal.dir.join("checkpoints").exists());
    f.new_tape("AFTERRESET");
    f.ok(&[
        "tape",
        "init",
        "--label",
        "AFTERRESET",
        "--generation",
        "L9",
    ]);
    let source = f.root.path().join("after-reset.txt");
    std::fs::write(&source, b"after declared reset").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    let output = f.root.path().join("read-after-reset");
    f.ok(&["get", "after-reset.txt", "--out", output.to_str().unwrap()]);
    assert_eq!(
        std::fs::read(output.join("after-reset.txt")).unwrap(),
        b"after declared reset"
    );
    let records = ruling24_library_records(&f.config());
    let reset_positions: Vec<_> = records
        .iter()
        .enumerate()
        .filter_map(|(position, record)| {
            record.diagnostic().and_then(|diagnostic| {
                (diagnostic.event == remanence_state::library_log::DiagnosticEvent::RecoveryEvent
                    && diagnostic.subject_kind.as_str() == "authority-reset")
                    .then_some(position)
            })
        })
        .collect();
    assert_eq!(reset_positions.len(), 1);
    assert_eq!(reset_positions[0], 0);
}

/// Declared reset archives authority and admits fresh initialization and I/O.
/// No predecessor schema or row-preservation mechanism is needed for this
/// contract, which remains when the schema-22 transition test is removed.
#[test]
fn current_declared_reset_archives_authority_then_admits_fresh_write_and_read() {
    let f = VersionFixture::with_parity(false);
    let config = remanence_state::load_config(f.config()).unwrap();
    let before = authority_hashes(&config);
    let writes = f.writes();
    let (code, _, error) = offline_catalog_cli(&[
        "rem",
        "reset-catalog",
        "--config",
        f.config().to_str().unwrap(),
        "--i-understand-this-erases-the-catalog",
    ]);
    assert_eq!(code, ExitCode::SUCCESS, "{error}");
    assert_eq!(f.writes(), writes, "host reset issues no media writes");
    // Every old authority file must be present byte-for-byte in the archive.
    let mut archived = Vec::new();
    fn collect(path: &std::path::Path, files: &mut Vec<Vec<u8>>) {
        use sha2::{Digest, Sha256};
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(&path, files);
            } else {
                files.push(Sha256::digest(std::fs::read(path).unwrap()).to_vec());
            }
        }
    }
    collect(
        &config.daemon.state_dir.join("reset-archives"),
        &mut archived,
    );
    for bytes in before.values() {
        assert!(archived.contains(bytes), "reset retained authority bytes");
    }
    f.new_tape("B1RESET");
    f.ok(&["tape", "init", "--label", "B1RESET", "--generation", "L9"]);
    let source = f.root.path().join("b1-reset.txt");
    std::fs::write(&source, b"fresh authority after reset").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    let output = f.root.path().join("b1-reset-read");
    f.ok(&["get", "b1-reset.txt", "--out", output.to_str().unwrap()]);
    assert_eq!(
        std::fs::read(output.join("b1-reset.txt")).unwrap(),
        b"fresh authority after reset"
    );
}

/// Every file and directory below `root`, as relative paths, sorted.
fn state_tree(root: &Path) -> Vec<std::path::PathBuf> {
    fn visit(root: &Path, path: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap().path();
            out.push(entry.strip_prefix(root).unwrap().to_path_buf());
            if entry.is_dir() {
                visit(root, &entry, out);
            }
        }
    }
    let mut out = Vec::new();
    visit(root, root, &mut out);
    out.sort();
    out
}

/// Every row of every table, sorted: the logical content of a catalog. Opening state rewrites
/// pages without changing a row, so the file bytes are not the measure after an open.
fn sql_content(path: &Path) -> Vec<(String, Vec<String>)> {
    let connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    let tables: Vec<String> = connection
        .prepare("select name from sqlite_master where type = 'table' order by name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    tables
        .into_iter()
        .map(|table| {
            let mut statement = connection
                .prepare(&format!("select * from \"{table}\""))
                .unwrap();
            let columns = statement.column_count();
            let mut rows: Vec<String> = statement
                .query_map([], |row| {
                    Ok(format!(
                        "{:?}",
                        (0..columns)
                            .map(|i| row.get::<_, rusqlite::types::Value>(i).unwrap())
                            .collect::<Vec<_>>()
                    ))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows.sort();
            (table, rows)
        })
        .collect()
}

/// Test 32L(1), ruling 32-L1: `rem-debug tape-log repair-tail` on a tape with a damaged suffix
/// refuses with `TailRepairDeferred`, with and without `--confirm-discard-corrupt-tail`, before
/// it opens state. The configuration differs from the last accepted one, so an open would append
/// `ConfigurationAccepted` to the library log. SQL, the logs, the tree and the audit are unchanged.
#[test]
fn repair_tail_refuses_before_any_effect_with_and_without_confirmation() {
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.toml");
    let toml = format!(
        r#"
[daemon]
state_dir = "{0}"
default_idle_timeout_seconds = 1800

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
        root.path().display()
    );
    std::fs::write(&config_path, &toml).unwrap();
    // The first open accepts the configuration into the library log.
    drop(remanence_state::StateHandle::open_from_config_file(&config_path).unwrap());
    let config = remanence_state::load_config(&config_path).unwrap();
    let id = [0x5a; 16];
    let directory = config.journal.dir.join("tapes");
    let authority =
        remanence_state::TapeAuthority::open(&directory, id, &config.index.sqlite_path).unwrap();
    {
        let mut lease = authority.acquire_exclusive().unwrap();
        lease
            .publish_initialized(
                262144,
                None,
                remanence_parity::CommitCursor {
                    partition: 0,
                    lba: 2,
                },
            )
            .unwrap();
    }
    drop(authority);
    let log = directory.join(format!("{}.remtape", uuid::Uuid::from_bytes(id).simple()));
    std::fs::OpenOptions::new()
        .append(true)
        .open(&log)
        .unwrap()
        .write_all(&[0xff; 28])
        .unwrap();
    let report =
        remanence_state::tape_log::store::Store::open(&directory, id, &config.index.sqlite_path)
            .unwrap()
            .inspect_tail()
            .unwrap();
    assert!(report.damage.is_some(), "the suffix is damaged");
    let through = report.through_sequence;
    // A configuration that differs from the last accepted one.
    std::fs::write(
        &config_path,
        format!("{toml}\n[cleaning]\nvoltag_prefixes = [\"CLN\", \"CLX\"]\n"),
    )
    .unwrap();
    let snapshot = || {
        (
            std::fs::read(&config.index.sqlite_path).unwrap(),
            authority_hashes(&config),
            state_tree(root.path()),
        )
    };
    let before = snapshot();
    let uuid = uuid::Uuid::from_bytes(id).to_string();
    let through = through.to_string();
    for confirm in [false, true] {
        for rebuild in [false, true] {
            let mut args = vec![
                "rem-debug",
                "tape-log",
                "repair-tail",
                "--config",
                config_path.to_str().unwrap(),
                "--tape-uuid",
                &uuid,
                "--through-sequence",
                &through,
            ];
            if confirm {
                args.push("--confirm-discard-corrupt-tail");
            }
            if rebuild {
                args.push("--rebuild-projection");
            }
            let (code, out, error) = offline_catalog_cli(&args);
            assert_eq!(code, ExitCode::FAILURE, "{args:?}");
            assert!(out.is_empty(), "{args:?}: {out}");
            assert!(error.starts_with("TailRepairDeferred"), "{args:?}: {error}");
            assert!(
                !error.contains("requires --confirm-discard-corrupt-tail"),
                "the refusal does not depend on the flags: {error}"
            );
            assert!(
                snapshot() == before,
                "{args:?}: state, logs or tree changed"
            );
        }
    }
    let names: Vec<_> = state_tree(root.path())
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .all(|n| !n.contains("repair") && !n.contains("archive")),
        "no archive and no .repair-required: {names:?}"
    );
}

/// Hashes of every file under the native journal directory.
fn native_journal_hashes(
    config: &remanence_state::RemConfig,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    use sha2::{Digest, Sha256};
    fn visit(path: &Path, hashes: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(&path, hashes);
            } else {
                hashes.insert(
                    path.clone(),
                    Sha256::digest(std::fs::read(path).unwrap()).to_vec(),
                );
            }
        }
    }
    let mut hashes = Default::default();
    visit(&config.journal.dir, &mut hashes);
    hashes
}

/// Hashes of every file in the audit directory except the library log's `.remlib` segments: the
/// legacy `.remaudit` files and the lock. The library log is checked through its decoded records.
fn legacy_audit_hashes(
    config: &remanence_state::RemConfig,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    use sha2::{Digest, Sha256};
    std::fs::read_dir(&config.audit.dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file() && path.extension().is_none_or(|ext| ext != "remlib"))
        .map(|path| {
            let hash = Sha256::digest(std::fs::read(&path).unwrap()).to_vec();
            (path, hash)
        })
        .collect()
}

/// The library log's records, replayed without opening state, so that reading them cannot append.
fn library_records_read_only(
    config_path: &Path,
    library_uuid: [u8; 16],
) -> Vec<remanence_state::library_log::Record> {
    let config = remanence_state::load_config(config_path).unwrap();
    let paths = remanence_state::StatePaths::from_config(config_path, &config);
    let view = remanence_state::library_log::native_view::NativeTapeView::probe(
        &paths.journal_dir.join("tapes"),
        &paths.sqlite_path,
    )
    .unwrap();
    let mut records = Vec::new();
    remanence_state::library_log::store::replay_observed(
        &paths.audit_dir,
        library_uuid,
        &view,
        &mut |applied| {
            records.push(applied.record().clone());
            Ok(())
        },
    )
    .unwrap();
    records
}

/// A catalog's rows without the tables where the projection keeps its own books (which library
/// records it has applied, and how far it has got). A record it applies and projects nothing from
/// moves those and no other table.
fn without_projection_books(content: &[(String, Vec<String>)]) -> Vec<&(String, Vec<String>)> {
    const BOOKS: [&str; 6] = [
        "library_fold_progress",
        "library_projection_decisions",
        "library_projection_identity",
        "library_projection_progress",
        "library_projection_records",
        "projection_sources",
    ];
    content
        .iter()
        .filter(|(table, _)| !BOOKS.contains(&table.as_str()))
        .collect()
}

/// Test 32L(2), ruling 32-L1: `rem tape import-journals --from DIR` refuses with
/// `JournalImportDeferred` before it enumerates or opens any device, with and without an active
/// fence on the tape. The transport factory records zero calls, nothing appears under the
/// journal directory, and the native tape logs are byte-identical. The refusal is counted: the
/// library log gains one `RefusalRecorded` (code 14, naming no tape) and nothing else, and the
/// catalog changes only in the tables where the projection keeps its own books.
#[test]
fn import_journals_refuses_before_enumerating_or_opening_any_device() {
    let root = tempfile::tempdir().unwrap();
    let xdg = root.path().join("state");
    let run = |extra: &[&str], calls: &std::cell::Cell<usize>| {
        let mut args = vec!["rem", "--allow-untrusted-state-volume", "--json"];
        args.extend_from_slice(extra);
        let (mut out, mut errors) = (Vec::new(), Vec::new());
        let code = remanence_cli::run_with_standalone_test_io(
            &args,
            root.path(),
            &xdg,
            &root.path().join("absent"),
            &root.path().join("locks"),
            vec![remanence_library::DeviceAttachment {
                sg_path: "/dev/home-model".into(),
                sysfs_path: "/sys/home-model".into(),
            }],
            |_: &Path| {
                calls.set(calls.get() + 1);
                Err(remanence_library::IoErrorKind::from(&std::io::Error::from(
                    std::io::ErrorKind::NotFound,
                )))
            },
            &mut out,
            &mut errors,
        );
        let response: serde_json::Value = serde_json::from_slice(
            out.split(|b| *b == b'\n')
                .rfind(|line| !line.is_empty())
                .expect("response envelope"),
        )
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&errors)));
        (code, response)
    };
    let calls = std::cell::Cell::new(0);
    // A configuration exists after the first standalone command; the factory is not needed for it.
    let (code, response) = run(&["pool", "new", "archive", "--scheme", "none"], &calls);
    assert_eq!(code, ExitCode::SUCCESS, "{response}");
    let config_path = xdg.join("rem/config.toml");
    let config = remanence_state::load_config(&config_path).unwrap();
    let id = [0x41; 16];
    let library_uuid = {
        let mut state = remanence_state::StateHandle::open_from_config_file(&config_path).unwrap();
        state
            .provision_tape_with_media(
                remanence_state::ProvisionTapeInput {
                    tape_uuid: id,
                    voltag: "IMPORT1L9".into(),
                    block_size: 262144,
                    parity: remanence_parity::ParityConfig::None,
                    force: false,
                },
                remanence_state::LabelProvenance::Operator,
                remanence_state::MediaObservation::label_hint("IMPORT1L9"),
            )
            .unwrap();
        state.library_runtime().manifest().library_uuid()
    };
    // A source journal a previous host left: what a non-refusing import would publish.
    let from = root.path().join("backup");
    std::fs::create_dir_all(from.join("tapes")).unwrap();
    {
        let authority =
            remanence_state::TapeAuthority::open_fixture(from.join("tapes"), id).unwrap();
        let mut lease = authority.acquire_exclusive().unwrap();
        lease
            .publish_initialized(
                262144,
                None,
                remanence_parity::CommitCursor {
                    partition: 0,
                    lba: 2,
                },
            )
            .unwrap();
    }
    let from = from.to_str().unwrap().to_owned();
    let journal_dir = config.journal.dir.clone();
    for fenced in [false, true] {
        if fenced {
            remanence_state::projector::open(&config.index.sqlite_path)
                .map(|catalog| catalog.write_handle())
                .unwrap()
                .record_tape_io_fence(remanence_state::TapeIoFenceInput {
                    tape_uuid: id,
                    barcode: Some("IMPORT1L9".into()),
                    reason: "partial_batch".into(),
                    evidence_json: None,
                })
                .unwrap();
        }
        let tree = state_tree(&journal_dir);
        let sql = sql_content(&config.index.sqlite_path);
        let native = native_journal_hashes(&config);
        let legacy = legacy_audit_hashes(&config);
        let records = library_records_read_only(&config_path, library_uuid);
        let (code, response) = run(
            &[
                "--device",
                "/dev/home-model",
                "--allow-device",
                "HOME-DRIVE",
                "tape",
                "import-journals",
                "--from",
                &from,
            ],
            &calls,
        );
        assert_eq!(
            calls.get(),
            0,
            "fenced={fenced}: a device was opened: {response}"
        );
        assert_ne!(code, ExitCode::SUCCESS, "fenced={fenced}: {response}");
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .starts_with("JournalImportDeferred"),
            "fenced={fenced}: {response}"
        );
        assert_eq!(state_tree(&journal_dir), tree, "fenced={fenced}");
        assert_eq!(
            native_journal_hashes(&config),
            native,
            "fenced={fenced}: a native log changed"
        );
        assert_eq!(
            legacy_audit_hashes(&config),
            legacy,
            "fenced={fenced}: a legacy audit file changed"
        );
        assert!(
            !remanence_state::TapeAuthority::exists(journal_dir.join("tapes"), id).unwrap(),
            "fenced={fenced}: nothing was published"
        );
        // The library log is append-only, and the refusal is the one record it gained.
        let after = library_records_read_only(&config_path, library_uuid);
        assert_eq!(
            &after[..records.len()],
            records.as_slice(),
            "fenced={fenced}"
        );
        let added = &after[records.len()..];
        assert_eq!(added.len(), 1, "fenced={fenced}: {added:?}");
        let refusal = added[0].diagnostic().expect("the record is a diagnostic");
        assert_eq!(
            refusal.event,
            remanence_state::library_log::DiagnosticEvent::RefusalRecorded
        );
        assert_eq!(refusal.subject_kind.as_str(), "tape");
        assert!(refusal.subject_id.is_none(), "the request names no tape");
        assert_eq!(
            refusal
                .detail
                .0
                .iter()
                .map(|entry| (entry.0.as_str().to_owned(), entry.1.clone()))
                .collect::<Vec<_>>(),
            [
                (
                    "code".to_owned(),
                    remanence_state::library_log::DiagnosticValue::Unsigned(14)
                ),
                (
                    "name".to_owned(),
                    remanence_state::library_log::DiagnosticValue::Text(
                        "JournalImportDeferred".into()
                    )
                ),
            ],
            "fenced={fenced}"
        );
        // The catalog changes only where the projection keeps its own books, by that one record.
        let after_sql = sql_content(&config.index.sqlite_path);
        assert!(
            without_projection_books(&after_sql) == without_projection_books(&sql),
            "fenced={fenced}: SQL changed beyond the projection's books"
        );
        let applied = |content: &[(String, Vec<String>)]| {
            content
                .iter()
                .find(|(table, _)| table == "library_projection_records")
                .map(|(_, rows)| rows.len())
                .unwrap()
        };
        assert_eq!(applied(&after_sql), applied(&sql) + 1, "fenced={fenced}");
    }
}

#[test]
fn corrupt_seal_or_decision_cannot_be_repaired_or_superseded_to_writable() {
    use remanence_state::tape_log::{
        codec::Decoder,
        store::{Header, Store},
        Record,
    };
    let f = VersionFixture::with_parity(false);
    let source = f.root.path().join("sealed.txt");
    std::fs::write(&source, b"seal evidence").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("FIRST")
        .unwrap()
        .capacity_bytes = 3 * 1024 * 1024 * 1024;
    f.ok(&["tape", "finalize", "--acknowledge-tape", "FIRST"]);
    let config = remanence_state::load_config(f.config()).unwrap();
    let directory = config.journal.dir.join("tapes");
    let log = remanence_state::TapeAuthority::list_entries(&directory)
        .unwrap()
        .remove(0);
    let id = remanence_state::TapeAuthority::entry_tape_uuid(&log).unwrap();
    let original = std::fs::read(&log).unwrap();
    // Reuse one fully finalized physical tape; each damage case starts with
    // its original log and the unchanged sealed catalog row.
    for seal in [false, true] {
        let mut bytes = original.clone();
        let mut reader = std::io::Cursor::new(&bytes);
        Header::decode(&mut reader, id).unwrap();
        let offset = reader.position();
        let mut decoder = Decoder::at(reader, 1, offset);
        let mut cut = None;
        while let Some(frame) = decoder.next_frame().unwrap() {
            if (seal && matches!(frame.record, Record::Sealed { .. }))
                || (!seal && matches!(frame.record, Record::FinalizationDecided(_)))
            {
                cut = Some(frame.offset);
                break;
            }
        }
        drop(decoder);
        bytes[cut.unwrap() as usize + 28] ^= 0x80;
        std::fs::write(&log, &bytes).unwrap();
        let through = Store::open(&directory, id, &config.index.sqlite_path)
            .unwrap()
            .inspect_tail()
            .unwrap()
            .through_sequence;
        let uuid = uuid::Uuid::from_bytes(id).to_string();
        let (code, _, error) = offline_catalog_cli(&[
            "rem-debug",
            "tape-log",
            "repair-tail",
            "--config",
            f.config().to_str().unwrap(),
            "--tape-uuid",
            &uuid,
            "--through-sequence",
            &through.to_string(),
            "--confirm-discard-corrupt-tail",
            "--rebuild-projection",
        ]);
        assert_ne!(code, ExitCode::SUCCESS);
        assert!(error.starts_with("TailRepairDeferred"), "{error}");
        let writes = f.writes();
        let (code, _, _) = f.run(
            &[
                "tape",
                "supersede-tail",
                "--acknowledge-tape",
                "FIRST",
                "--confirm-supersede",
                "SUPERSEDE FIRST",
            ],
            true,
        );
        assert_ne!(code, ExitCode::SUCCESS);
        assert_eq!(f.writes(), writes);
        assert_eq!(std::fs::read(&log).unwrap(), bytes);
        assert_eq!(f.index().get_tape(&id).unwrap().unwrap().state, "sealed");
    }
}

/// Init has no durable write session, including at each observed modifying command.
fn ruling24_assert_no_init_session(config_path: &Path) {
    let config = remanence_state::load_config(config_path).unwrap();
    let sql = rusqlite::Connection::open(&config.index.sqlite_path).unwrap();
    let count: i64 = sql
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0, "standalone init must not create a SQL session");
    let segments: Vec<std::path::PathBuf> = match std::fs::read_dir(&config.audit.dir) {
        Ok(entries) => entries
            .map(|entry| entry.expect("read audit directory entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "remaudit"))
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!(
            "read audit directory {}: {error}",
            config.audit.dir.display()
        ),
    };
    assert!(
        segments.is_empty(),
        "standalone init must write no legacy audit segment: {segments:?}"
    );
}

/// Dispatch real standalone init over a persistent model, optionally cutting its first delimiter.
fn ruling24_run_init(
    root: &Path,
    world: &remanence_chaos::model::SharedVirtualWorld,
    exit: Option<std::path::PathBuf>,
    fault: bool,
    extra: &[&str],
) -> (ExitCode, String, String) {
    let mut args = vec![
        "rem",
        "--json",
        "--allow-untrusted-state-volume",
        "--device",
        "/dev/home-model",
        "--allow-device",
        "HOME-DRIVE",
        "tape",
        "init",
        "--label",
        "FIRST",
        "--generation",
        "L9",
    ];
    args.extend_from_slice(extra);
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let code = remanence_cli::run_with_standalone_test_io(
        &args,
        root,
        &root.join("state"),
        &root.join("absent"),
        &root.join("locks"),
        vec![remanence_library::DeviceAttachment {
            sg_path: "/dev/home-model".into(),
            sysfs_path: "/sys/home-model".into(),
        }],
        |_: &Path| {
            Ok(Box::new(RemovalTransport {
                inner: remanence_chaos::model::ModelTransport::new(
                    world.clone(),
                    remanence_chaos::model::DeviceRole::Drive { bay: 0x100 },
                ),
                config: root.join("state/rem/config.toml"),
                fail_writes: false,
                check_all_writes: true,
                writes_observed: 0,
                world: world.clone(),
                bootstrap_step: 0,
                init_probe: true,
                init_exit: exit.clone(),
                init_fault: fault,
            }) as Box<dyn remanence_library::SgTransport>)
        },
        &mut out,
        &mut errors,
    );
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(errors).unwrap(),
    )
}

/// Blank physical media for real CLI initialization, without an initial provision.
fn ruling24_blank_world() -> remanence_chaos::model::SharedVirtualWorld {
    use remanence_chaos::model::{VirtualTape, VirtualWorld};
    let mut world = VirtualWorld::single_drive("UNEXPOSED", 0x100, "HOME-DRIVE", 0x400, 0);
    world.put_tape_in_drive(
        0x100,
        "FIRST",
        None,
        VirtualTape::empty(256 * 1024 * 1024, 262144),
    );
    std::sync::Arc::new(std::sync::Mutex::new(world))
}

/// Replay authenticated library records through the existing public read-only APIs.
fn ruling24_library_records(config_path: &Path) -> Vec<remanence_state::library_log::Record> {
    let config = remanence_state::load_config(config_path).unwrap();
    let paths = remanence_state::StatePaths::from_config(config_path, &config);
    let state = remanence_state::StateHandle::open_with_config(paths.clone(), config).unwrap();
    let uuid = state.library_runtime().manifest().library_uuid();
    drop(state);
    let view = remanence_state::library_log::native_view::NativeTapeView::probe(
        &paths.journal_dir.join("tapes"),
        &paths.sqlite_path,
    )
    .unwrap();
    let mut records = Vec::new();
    remanence_state::library_log::store::replay_observed(
        &paths.audit_dir,
        uuid,
        &view,
        &mut |applied| {
            records.push(applied.record().clone());
            Ok(())
        },
    )
    .unwrap();
    records
}

/// Decode public canonical structural bytes for a G3 assertion before G4 adds its typed accessor.
fn ruling24_reprovision_predecessor(
    record: &remanence_state::library_log::Record,
) -> ciborium::Value {
    let (bytes, _) = remanence_state::library_log::codec::encode(1, [0; 32], record).unwrap();
    let size = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let start = remanence_state::log_frame::PREFIX_LEN;
    let value: ciborium::Value = ciborium::from_reader(&bytes[start..start + size]).unwrap();
    fn field(value: &ciborium::Value, key: u64) -> ciborium::Value {
        let ciborium::Value::Map(map) = value else {
            panic!("canonical map");
        };
        map.iter()
            .find(|(k, _)| *k == ciborium::Value::Integer(key.into()))
            .unwrap()
            .1
            .clone()
    }
    field(&field(&value, 1), 1)
}

/// A blank standalone init creates one identity and never a durable write session.
#[test]
fn ruling24_standalone_init_has_no_session() {
    let root = tempfile::tempdir().unwrap();
    let world = ruling24_blank_world();
    let (code, out, errors) = ruling24_run_init(root.path(), &world, None, false, &[]);
    assert_eq!(code, ExitCode::SUCCESS, "{out}\n{errors}");
    let config = root.path().join("state/rem/config.toml");
    ruling24_assert_no_init_session(&config);
    let records = ruling24_library_records(&config);
    let provisions: Vec<_> = records
        .iter()
        .filter(|r| r.tag() == remanence_state::library_log::Tag::Reprovision)
        .collect();
    assert_eq!(provisions.len(), 1);
    assert_eq!(
        ruling24_reprovision_predecessor(provisions[0]),
        ciborium::Value::Null
    );
}

/// An init cut after Bootstrap leaves no session/fence; the next init refuses the now-unknown BOT.
#[test]
fn ruling24_standalone_init_crash_requires_unknown_identity_confirmation() {
    const NAME: &str = "ruling24_standalone_init_crash_requires_unknown_identity_confirmation";
    if let Some(root) = std::env::var_os("R2A_INIT_CRASH_ROOT") {
        let root = std::path::PathBuf::from(root);
        let result = ruling24_run_init(
            &root,
            &ruling24_blank_world(),
            Some(root.join("media.json")),
            false,
            &[],
        );
        panic!("init crash cut was not reached: {result:?}");
    }
    let root = tempfile::tempdir().unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME, "--nocapture"])
        .env("R2A_INIT_CRASH_ROOT", root.path())
        .output()
        .unwrap();
    assert_eq!(
        child.status.code(),
        Some(86),
        "{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    let config_path = root.path().join("state/rem/config.toml");
    ruling24_assert_no_init_session(&config_path);
    let records = ruling24_library_records(&config_path);
    assert!(records
        .iter()
        .all(|r| r.tag() != remanence_state::library_log::Tag::Reprovision));
    let config = remanence_state::load_config(&config_path).unwrap();
    let state = remanence_state::StateHandle::open_with_config(
        remanence_state::StatePaths::from_config(&config_path, &config),
        config,
    )
    .unwrap();
    assert!(!state.library_runtime().motion_fenced());
    assert!(state
        .catalog()
        .list_active_tape_io_fences()
        .unwrap()
        .is_empty());
    drop(state);
    let media: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join("media.json")).unwrap()).unwrap();
    let saved: Vec<(u8, Vec<u8>, u32)> = serde_json::from_value(media["records"].clone()).unwrap();
    let world = ruling24_blank_world();
    {
        use remanence_chaos::model::Record;
        let mut w = world.lock().unwrap();
        let tape = w.tapes.get_mut("FIRST").unwrap();
        tape.records = saved
            .into_iter()
            .map(|(kind, bytes, size)| match kind {
                0 => Record::Block(bytes),
                1 => Record::ZeroBlock(size),
                2 => Record::Filemark,
                _ => panic!("saved media"),
            })
            .collect();
        tape.written_bytes = media["written_bytes"].as_u64().unwrap();
    }
    let before = world.lock().unwrap().tapes["FIRST"].records.clone();
    let (code, out, errors) = ruling24_run_init(root.path(), &world, None, false, &[]);
    assert_ne!(code, ExitCode::SUCCESS, "{out}");
    assert!(
        format!("{out} {errors}").contains("observed BOT predecessor has no typed identity"),
        "{out} {errors}"
    );
    assert!(world
        .lock()
        .unwrap()
        .command_log
        .iter()
        .all(|c| !matches!(c.opcode, 0x0a | 0x10 | 0x19)));
    assert_eq!(world.lock().unwrap().tapes["FIRST"].records, before);
    assert!(ruling24_library_records(&config_path)
        .iter()
        .all(|r| r.tag() != remanence_state::library_log::Tag::Reprovision));
}

/// A transport fault after the Bootstrap delimiter holds the drive without publishing identity;
/// after acknowledgement, a new invocation must name that unknown BOT before replacing it.
#[test]
fn ruling23_failed_standalone_init_requires_named_unknown_bot() {
    use remanence_state::library_log::{ProvisionMode, Tag};
    let root = tempfile::tempdir().unwrap();
    let world = ruling24_blank_world();
    let config = root.path().join("state/rem/config.toml");
    let (code, out, errors) = ruling24_run_init(root.path(), &world, None, true, &[]);
    assert_ne!(code, ExitCode::SUCCESS, "{out} {errors}");
    assert!(
        !format!("{out} {errors}").contains("cannot durably record standalone write uncertainty")
    );
    ruling24_assert_no_init_session(&config);
    let records = ruling24_library_records(&config);
    // Configuration precedes the failed write; its only new source is the drive hold.
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].tag(), Tag::ConfigurationAccepted);
    assert_eq!(records[1].tag(), Tag::FenceRaised);
    let (unknown, before) = {
        let w = world.lock().unwrap();
        let tape = &w.tapes["FIRST"];
        let remanence_chaos::model::Record::Block(bytes) = &tape.records[0] else {
            panic!("fault must follow Bootstrap write");
        };
        assert!(matches!(
            tape.records[1],
            remanence_chaos::model::Record::Filemark
        ));
        (
            remanence_parity::bootstrap::parse_bootstrap_block(bytes)
                .unwrap()
                .tape_uuid,
            tape.records.clone(),
        )
    };
    let holds = {
        let state = remanence_state::StateHandle::open_from_config_file(&config).unwrap();
        assert!(state
            .catalog()
            .list_active_tape_io_fences()
            .unwrap()
            .is_empty());
        state.library_runtime().standalone_drive_holds().unwrap()
    };
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].drive_serial, "HOME-DRIVE");
    let evidence: serde_json::Value = serde_json::from_str(
        &holds[0]
            .detail
            .iter()
            .find(|(k, _)| k == "evidence_json")
            .unwrap()
            .1,
    )
    .unwrap();
    assert_eq!(
        evidence["tape_uuid"],
        uuid::Uuid::from_bytes(unknown).to_string()
    );
    world.lock().unwrap().command_log.clear();
    let (code, out, errors) = ruling24_run_init(root.path(), &world, None, false, &[]);
    assert_ne!(code, ExitCode::SUCCESS, "{out} {errors}");
    assert!(
        format!("{out} {errors}").contains(&format!(
            "DriveFenced: drive HOME-DRIVE library:{}",
            holds[0].fence
        )),
        "{out} {errors}"
    );
    assert_eq!(world.lock().unwrap().tapes["FIRST"].records, before);
    assert!(world
        .lock()
        .unwrap()
        .command_log
        .iter()
        .all(|c| !matches!(c.opcode, 0x0a | 0x10 | 0x19 | 0x16)));
    {
        let state = remanence_state::StateHandle::open_from_config_file(&config).unwrap();
        assert!(state
            .library_runtime()
            .release_standalone_drive_hold(
                &format!("library:{}", holds[0].fence),
                "drive checked",
                remanence_state::AuditActor::local_user(),
            )
            .unwrap()
            .is_some());
    }
    let records = ruling24_library_records(&config);
    world.lock().unwrap().command_log.clear();
    let (code, out, errors) = ruling24_run_init(root.path(), &world, None, false, &[]);
    assert_ne!(code, ExitCode::SUCCESS, "{out}");
    assert!(
        format!("{out} {errors}").contains("observed BOT predecessor has no typed identity"),
        "{out} {errors}"
    );
    assert_eq!(world.lock().unwrap().tapes["FIRST"].records, before);
    assert!(world
        .lock()
        .unwrap()
        .command_log
        .iter()
        .all(|c| !matches!(c.opcode, 0x0a | 0x10 | 0x19)));
    assert_eq!(ruling24_library_records(&config), records);
    let unknown_text = uuid::Uuid::from_bytes(unknown).to_string();
    let (code, out, errors) = ruling24_run_init(
        root.path(),
        &world,
        None,
        false,
        &[
            "--clobber-data",
            "--clobber-unknown-tape",
            &unknown_text,
            "--confirm-clobber",
            "CLOBBER FIRST",
        ],
    );
    assert_eq!(code, ExitCode::SUCCESS, "{out} {errors}");
    ruling24_assert_no_init_session(&config);
    let records = ruling24_library_records(&config);
    assert!(records.iter().all(|r| r.tag() != Tag::Retire));
    let provisions: Vec<_> = records.iter().filter_map(|r| r.reprovision()).collect();
    assert_eq!(provisions.len(), 1);
    assert_eq!(provisions[0].mode, ProvisionMode::Initialize);
    assert_eq!(provisions[0].predecessor, None);
    assert_eq!(provisions[0].replaced_bot, Some(unknown));
    assert_ne!(provisions[0].tape.uuid, unknown);
}

fn l1b_raise(
    state: &remanence_state::StateHandle,
    id: [u8; 16],
    cause: remanence_state::library_log::FenceCause,
) {
    use remanence_state::library_log as lib;
    state
        .library_runtime()
        .append(|a, v| {
            a.fence_raised(
                lib::FenceRaised {
                    kind: lib::FenceKind::Write,
                    scope: lib::FenceScope::Tape(lib::TapeRef {
                        uuid: id,
                        incarnation: 1,
                    }),
                    cause,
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
        .unwrap();
}
fn l1b_refusals(f: &VersionFixture) -> Vec<remanence_state::library_log::Diagnostic> {
    ruling24_library_records(&f.config())
        .iter()
        .filter_map(|r| r.diagnostic())
        .filter(|d| d.event == remanence_state::library_log::DiagnosticEvent::RefusalRecorded)
        .cloned()
        .collect()
}
fn l1b_assert_refusal(d: &remanence_state::library_log::Diagnostic, id: [u8; 16], code: u64) {
    use remanence_state::library_log as lib;
    assert_eq!(d.subject_kind.as_str(), "tape");
    assert_eq!(
        d.subject_id.as_ref().unwrap().as_str(),
        uuid::Uuid::from_bytes(id).to_string()
    );
    assert_eq!(
        d.detail,
        lib::Bounded(vec![
            lib::DiagnosticEntry("code".into(), lib::DiagnosticValue::Unsigned(code)),
            lib::DiagnosticEntry(
                "name".into(),
                lib::DiagnosticValue::Text(
                    if code == 1 {
                        "TapeLogBehindProjection"
                    } else {
                        "ContradictedTapeAdmission"
                    }
                    .into()
                )
            )
        ])
    );
}
fn l1b_opcodes(f: &VersionFixture) -> Vec<u8> {
    f.world
        .lock()
        .unwrap()
        .command_log
        .iter()
        .map(|c| c.opcode)
        .collect()
}

/// Fenced and independently contradicted reads stop at mount, before RESERVE too.
#[test]
fn l1b_standalone_reads_refuse_before_reserve() {
    use remanence_state::{authority::TapeAuthorityView, library_log as lib};
    let f = VersionFixture::with_parity(false);
    let source = f.root.path().join("saved.txt");
    std::fs::write(&source, b"saved").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    f.ok(&["tape", "finalize", "--acknowledge-tape", "FIRST"]);
    let id: [u8; 16] = f
        .index()
        .list_tapes(None, remanence_state::TapeKindFilter::All)
        .unwrap()[0]
        .tape_uuid
        .clone()
        .try_into()
        .unwrap();
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    l1b_raise(&state, id, lib::FenceCause::NativeLogBehindProjection);
    drop(state);
    let dest = f.root.path().join("read-out");
    let verbs = vec![
        vec!["tape", "verify"],
        vec!["tape", "verify", "--full"],
        vec!["tape", "restore", "--out", dest.to_str().unwrap()],
        vec!["get", "saved.txt", "--out", dest.to_str().unwrap()],
        vec!["tape", "identify"],
    ];
    let mut mount_ops = None;
    for reserve in [false, true] {
        for verb in &verbs {
            let mut args = verb.clone();
            if reserve {
                args.push("--reserve");
            }
            f.world.lock().unwrap().command_log.clear();
            let before = l1b_refusals(&f).len();
            let (code, out, errors) = f.run(&args, true);
            assert_ne!(code, ExitCode::SUCCESS, "{args:?}");
            let envelope = VersionFixture::envelope(&out);
            assert!(
                envelope["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("TapeLogBehindProjection: "),
                "{out}\n{errors}"
            );
            let records = l1b_refusals(&f);
            assert_eq!(records.len(), before + 1);
            l1b_assert_refusal(records.last().unwrap(), id, 1);
            let ops = l1b_opcodes(&f);
            assert!(
                !ops.iter().any(|op| matches!(op, 0x16 | 0x17 | 0x0a | 0x10)),
                "{ops:?}"
            );
            if let Some(expected) = &mount_ops {
                assert_eq!(&ops, expected);
            } else {
                mount_ops = Some(ops);
            }
        }
    }
    // Identity inquiries, ready/rewind, block limits/mode, locate/position, BOT reads.
    assert_eq!(
        mount_ops.as_ref().unwrap().as_slice(),
        &[0x12, 0x12, 0x12, 0x12, 0x00, 0x01, 0x05, 0x1a, 0x92, 0x34, 0x08, 0x08]
    );
    // Ordinary fences remain advisory for data reads.
    let mut state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    let fence = state
        .write_handle()
        .list_active_tape_io_fences()
        .unwrap()
        .into_iter()
        .find(|f| f.reason == "native_log_behind_projection")
        .unwrap();
    state
        .release_tape_io_fence(&fence.quarantine_id, "test restored", true)
        .unwrap();
    l1b_raise(&state, id, lib::FenceCause::TransferError);
    drop(state);
    let before = l1b_refusals(&f).len();
    for verb in &verbs {
        if dest.exists() {
            std::fs::remove_dir_all(&dest).unwrap();
        }
        f.ok(verb);
    }
    assert_eq!(l1b_refusals(&f).len(), before);

    // Keep a satisfied higher floor, but claim earlier evidence that replay
    // contradicts. This isolates D3 without a cause-14 fence on every CLI open.
    struct EarlierEvidence(lib::TapeAt);
    impl lib::TapeView for EarlierEvidence {
        fn lookup(&self, at: &lib::TapeAt) -> Result<lib::TapeLookup, lib::FoldError> {
            assert_eq!(at, &self.0);
            Ok(lib::TapeLookup::Present {
                digest: at.record_digest,
                kind: remanence_state::tape_log::Tag::Initialized,
            })
        }
    }
    let mut state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    for fence in state.write_handle().list_active_tape_io_fences().unwrap() {
        state
            .release_tape_io_fence(&fence.quarantine_id, "isolate D3", false)
            .unwrap();
    }
    let config = remanence_state::load_config(f.config()).unwrap();
    let paths = remanence_state::StatePaths::from_config(f.config(), &config);
    let runtime = state.library_runtime();
    let latest = {
        let authority = remanence_state::TapeAuthority::open(
            paths.journal_dir.join("tapes"),
            id,
            &paths.sqlite_path,
        )
        .unwrap();
        let owner = authority.acquire_exclusive().unwrap();
        runtime.native_reference(&owner.freeze().unwrap()).unwrap()
    };
    assert!(latest.sequence > 1);
    let earlier = lib::TapeAt {
        sequence: 1,
        record_digest: [0xa5; 32],
        ..latest.clone()
    };
    let claimed = EarlierEvidence(earlier.clone());
    for (at, operation, stale) in [(latest, [0x71; 16], false), (earlier, [0x72; 16], true)] {
        runtime
            .append(|a, v| {
                let view: &dyn lib::TapeView = if stale { &claimed } else { v };
                a.verification_verdict(
                    lib::VerificationVerdict {
                        tape: at.tape,
                        at: Some(at),
                        outcome: lib::VerificationOutcome::VerifiedComplete,
                        operation,
                        damaged: lib::Bounded(vec![]),
                        unprotected: None,
                        modes: 1,
                        edition_digest: None,
                        progress: None,
                    },
                    lib::AuditActor::System,
                    lib::SourceLayer::Layer4,
                    view,
                )
            })
            .unwrap();
    }
    drop(runtime);
    drop(state);
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    assert!(state.library_runtime().contradicted(id));
    assert!(state
        .write_handle()
        .tape_io_admission_conflicts(&id, None)
        .unwrap()
        .is_empty());
    drop(state);
    for reserve in [false, true] {
        for verb in verbs
            .iter()
            .filter(|verb| !verb.starts_with(&["tape", "restore"]))
        {
            let mut args = verb.clone();
            if reserve {
                args.push("--reserve");
            }
            f.world.lock().unwrap().command_log.clear();
            let before = l1b_refusals(&f).len();
            let (code, out, errors) = f.run(&args, true);
            assert_ne!(code, ExitCode::SUCCESS, "{args:?}");
            assert!(
                VersionFixture::envelope(&out)["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("ContradictedTapeAdmission: "),
                "{out}\n{errors}"
            );
            let records = l1b_refusals(&f);
            assert_eq!(records.len(), before + 1);
            l1b_assert_refusal(records.last().unwrap(), id, 2);
            assert_eq!(&l1b_opcodes(&f), mount_ops.as_ref().unwrap());
            assert!(f
                .index()
                .tape_io_admission_conflicts(&id, None)
                .unwrap()
                .is_empty());
        }
    }
}

/// A new library knows the physical tape's identity but has no dependent records.
/// Scan rescue works with its native log absent; excluded evidence still refuses.
#[test]
fn l1b_standalone_scan_rescues_absent_log_but_not_contradiction() {
    use remanence_state::{authority::TapeAuthorityView, library_log as lib};
    let original = VersionFixture::with_parity(false);
    let source = original.root.path().join("rescued.txt");
    std::fs::write(&source, b"rescue bytes").unwrap();
    original.ok(&["put", source.to_str().unwrap()]);
    let id: [u8; 16] = original
        .index()
        .list_tapes(None, remanence_state::TapeKindFilter::All)
        .unwrap()[0]
        .tape_uuid
        .clone()
        .try_into()
        .unwrap();
    let mut f = VersionFixture::with_parity(false);
    f.world = original.world.clone();
    let mut state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    state
        .provision_tape(remanence_state::ProvisionTapeInput {
            tape_uuid: id,
            voltag: "RESCUEL9".into(),
            block_size: 262144,
            parity: remanence_parity::ParityConfig::None,
            force: false,
        })
        .unwrap();
    let config = remanence_state::load_config(f.config()).unwrap();
    let paths = remanence_state::StatePaths::from_config(f.config(), &config);
    let native = paths
        .journal_dir
        .join("tapes")
        .join(format!("{}.remtape", uuid::Uuid::from_bytes(id).simple()));
    // Capture a genuine initialized prefix for the later excluded dependency.
    let authority = remanence_state::TapeAuthority::open(
        paths.journal_dir.join("tapes"),
        id,
        &paths.sqlite_path,
    )
    .unwrap();
    let mut owner = authority.acquire_exclusive().unwrap();
    owner
        .publish_initialized(
            262144,
            None,
            remanence_state::tape_log::CommitCursor {
                partition: 0,
                lba: 2,
            },
        )
        .unwrap();
    let snapshot = owner.freeze().unwrap();
    let runtime = state.library_runtime();
    runtime.refresh_native(&snapshot).unwrap();
    let at = runtime.native_reference(&snapshot).unwrap();
    let bytes = std::fs::read(&native).unwrap();
    l1b_raise(&state, id, lib::FenceCause::NativeLogBehindProjection);
    drop(snapshot);
    drop(owner);
    drop(authority);
    drop(runtime);
    drop(state);
    std::fs::remove_file(&native).unwrap();
    let dest = f.root.path().join("rescue-out");
    let blocked = vec![
        vec!["tape", "verify"],
        vec!["tape", "verify", "--full"],
        vec!["tape", "restore", "--out", dest.to_str().unwrap()],
        vec!["get", "rescued.txt", "--out", dest.to_str().unwrap()],
        vec!["tape", "identify"],
    ];
    for verb in &blocked {
        let (code, out, errors) = f.run(verb, true);
        assert_ne!(code, ExitCode::SUCCESS);
        assert!(
            VersionFixture::envelope(&out)["error"]
                .as_str()
                .unwrap()
                .starts_with("TapeLogBehindProjection: "),
            "{out}\n{errors}"
        );
    }
    let records = l1b_refusals(&f);
    assert_eq!(records.len(), blocked.len());
    for record in &records {
        l1b_assert_refusal(record, id, 1);
    }
    f.world.lock().unwrap().command_log.clear();
    f.ok(&["tape", "restore", "--scan", "--out", dest.to_str().unwrap()]);
    let outputs: Vec<_> = std::fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(outputs.len(), 1);
    assert_eq!(
        std::fs::read(outputs[0].join("rescued.txt")).unwrap(),
        b"rescue bytes"
    );
    assert!(
        !l1b_opcodes(&f).iter().any(|op| matches!(op, 0x0a | 0x10)),
        "rescue wrote media"
    );
    assert_eq!(l1b_refusals(&f).len(), blocked.len());
    // Restore the same log, name it, then lose it again: D3 now applies.
    std::fs::write(&native, bytes).unwrap();
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    state
        .library_runtime()
        .append(|a, v| {
            a.verification_verdict(
                lib::VerificationVerdict {
                    tape: at.tape,
                    at: Some(at),
                    outcome: lib::VerificationOutcome::VerifiedComplete,
                    operation: [0x71; 16],
                    damaged: lib::Bounded(vec![]),
                    unprotected: None,
                    modes: 1,
                    edition_digest: None,
                    progress: None,
                },
                lib::AuditActor::System,
                lib::SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
    drop(state);
    std::fs::remove_file(&native).unwrap();
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    assert!(state.library_runtime().contradicted(id));
    // Isolate the independent contradiction gate using the fixture producer.
    for fence in state
        .write_handle()
        .tape_io_admission_conflicts(&id, None)
        .unwrap()
    {
        let n = fence
            .quarantine_id
            .strip_prefix("library:")
            .unwrap()
            .parse()
            .unwrap();
        state
            .library_runtime()
            .append(|a, v| {
                a.fence_released(
                    lib::FenceReleased {
                        fence: n,
                        evidence: "isolate D3".into(),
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
    drop(state);
    // The next open may re-raise cause 14; scan still reaches the D3 gate.
    let (code, out, errors) = f.run(
        &["tape", "restore", "--scan", "--out", dest.to_str().unwrap()],
        true,
    );
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(
        out.contains("ContradictedTapeAdmission:"),
        "{out}\n{errors}"
    );
    let records = l1b_refusals(&f);
    assert_eq!(records.len(), blocked.len() + 1);
    l1b_assert_refusal(records.last().unwrap(), id, 2);
}

// Rebuild completeness regressions use the real standalone dispatcher and logs.
type K94Files = std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>;
fn k94_config(f: &VersionFixture) -> remanence_state::RemConfig {
    remanence_state::load_config(f.config()).unwrap()
}
fn k94_segments(f: &VersionFixture) -> K94Files {
    std::fs::read_dir(k94_config(f).audit.dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "remlib"))
        .map(|p| {
            let b = std::fs::read(&p).unwrap();
            (p, b)
        })
        .collect()
}
fn k94_restore(f: &VersionFixture, files: &K94Files) {
    for p in k94_segments(f).keys() {
        std::fs::remove_file(p).unwrap();
    }
    for (p, b) in files {
        std::fs::write(p, b).unwrap();
    }
}
fn k94_rows(f: &VersionFixture) -> Vec<Vec<rusqlite::types::Value>> {
    let config = k94_config(f);
    if !config.index.sqlite_path.exists() {
        return Vec::new();
    }
    let conn = rusqlite::Connection::open_with_flags(
        config.index.sqlite_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut stmt=conn.prepare("select sequence,record_uuid,source_digest,tag,source_bytes from library_projection_records order by sequence").unwrap();
    let rows = stmt
        .query_map([], |r| (0..5).map(|i| r.get(i)).collect())
        .unwrap()
        .map(Result::unwrap)
        .collect();
    rows
}
fn k94_hashes(f: &VersionFixture) -> K94Files {
    authority_hashes(&k94_config(f))
        .into_iter()
        .filter(|(p, _)| {
            p.file_name().is_none_or(|n| n != "state.lock")
                && p.extension().is_none_or(|e| e != "lock")
        })
        .collect()
}
fn k94_sql_loss(f: &VersionFixture) {
    for suffix in ["", "-wal", "-shm"] {
        let path = std::path::PathBuf::from(format!(
            "{}{suffix}",
            k94_config(f).index.sqlite_path.display()
        ));
        if path.exists() {
            std::fs::remove_file(path).unwrap();
        }
    }
}
fn k94_rebuild(f: &VersionFixture) -> (ExitCode, String, String) {
    offline_catalog_cli(&[
        "rem",
        "rebuild-catalog-from-journals",
        "--config",
        f.config().to_str().unwrap(),
    ])
}
fn k94_refused(f: &VersionFixture, code: &str) -> String {
    let rows = k94_rows(f);
    let logs = k94_hashes(f);
    let (status, _, err) = k94_rebuild(f);
    assert!(err.contains(code), "expected {code}: {status:?}: {err}");
    assert_eq!(status, ExitCode::from(1), "{err}");
    assert_eq!(k94_rows(f), rows, "refusal changed catalog library rows");
    assert_eq!(k94_hashes(f), logs, "refusal changed authority bytes");
    err
}
fn k94_success(f: &VersionFixture) -> String {
    let logs = k94_hashes(f);
    let (code, out, err) = k94_rebuild(f);
    assert_eq!(code, ExitCode::SUCCESS, "{err}");
    assert_eq!(k94_hashes(f), logs);
    out
}
fn k94_id(f: &VersionFixture) -> [u8; 16] {
    f.index()
        .get_tape_by_voltag("FIRST")
        .unwrap()
        .unwrap()
        .tape_uuid
        .try_into()
        .unwrap()
}
/// As in cli_projection_rebuild_hashes_logs_audit_and_ambiguity_markers_without_reset,
/// put a file before taking a native-log copy: standalone init can leave it logless.
fn k94_with_file() -> VersionFixture {
    let f = VersionFixture::with_parity(false);
    let source = f.root.path().join("before-copy.txt");
    std::fs::write(&source, b"recorded before the log copy").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    f
}
fn k94_tape_path(f: &VersionFixture) -> std::path::PathBuf {
    k94_config(f).journal.dir.join("tapes").join(format!(
        "{}.remtape",
        uuid::Uuid::from_bytes(k94_id(f)).simple()
    ))
}
fn k94_diagnostic() -> remanence_state::library_log::Diagnostic {
    use remanence_state::library_log as lib;
    lib::Diagnostic {
        event: lib::DiagnosticEvent::RecoveryEvent,
        subject_kind: "rebuild-test".into(),
        subject_id: None,
        detail: lib::Bounded(vec![]),
    }
}
fn k94_append_diagnostic(f: &VersionFixture) {
    use remanence_state::library_log as lib;
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    state
        .library_runtime()
        .append(|a, v| {
            a.diagnostic(
                k94_diagnostic(),
                lib::AuditActor::System,
                lib::SourceLayer::Layer4,
                v,
            )
        })
        .unwrap();
}
fn k94_fence(f: &VersionFixture) {
    let id = k94_id(f);
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    l1b_raise(
        &state,
        id,
        remanence_state::library_log::FenceCause::PartialBatch,
    );
}
/// Probe H's standing changes, with the fence before retirement (a retired identity refuses a new fence).
fn k94_lost_standing(f: &VersionFixture) -> ([u8; 16], K94Files) {
    let old = k94_segments(f);
    let id = k94_id(f);
    {
        let mut state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
        l1b_raise(
            &state,
            id,
            remanence_state::library_log::FenceCause::PartialBatch,
        );
        state
            .retire_tape(remanence_state::RetireTapeInput {
                tape_uuid: id,
                reason: "withdrawn as damaged".into(),
            })
            .unwrap();
    }
    drop(remanence_state::StateHandle::open_from_config_file(f.config()).unwrap());
    let current = k94_segments(f);
    k94_restore(f, &old);
    (id, current)
}
/// Decode stored source envelopes independently to pin each refusal's sequence and UTC time.
fn k94_standing_line(
    f: &VersionFixture,
    kind: remanence_state::library_log::Tag,
    id: [u8; 16],
    reason: &str,
) -> String {
    use rusqlite::types::Value;
    for row in k94_rows(f) {
        if row[3] != Value::Integer(kind as i64) {
            continue;
        }
        let (Value::Blob(sequence), Value::Blob(bytes)) = (&row[0], &row[4]) else {
            panic!("source row");
        };
        let sequence = u64::from_be_bytes(sequence.as_slice().try_into().unwrap());
        let mut decoder =
            remanence_state::library_log::codec::Decoder::at(bytes.as_slice(), sequence, 0);
        let frame = decoder.next_frame().unwrap().unwrap();
        let at = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(
            frame.record.envelope.timestamp_unix_ns,
        ))
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
        return format!(
            "  record {sequence} {kind:?} tape {} at {at}: {reason}",
            uuid::Uuid::from_bytes(id)
        );
    }
    panic!("missing {kind:?}")
}
#[test]
fn k94_t1_t10_older_library_standing_and_restore_exit() {
    use remanence_state::library_log::Tag;
    let f = VersionFixture::with_parity(false);
    let (id, current) = k94_lost_standing(&f);
    let expected = [Tag::FenceRaised, Tag::Retire]
        .map(|tag| k94_standing_line(&f, tag, id, "not in the library log"));
    let err = k94_refused(&f, "RebuildWouldDropLibraryRecords");
    for line in expected {
        assert!(err.contains(&line), "{err}");
    }
    assert!(
        err.contains("Put back the library log this catalog was built from and run again."),
        "{err}"
    );
    assert!(
        err.contains("The declared reset is the only way to run sooner, and it erases them."),
        "{err}"
    );
    let source = f.root.path().join("new.txt");
    std::fs::write(&source, b"new after refusal").unwrap();
    let writes = f.writes();
    let (status, _, _) = f.run(&["put", source.to_str().unwrap()], false);
    assert_ne!(status, ExitCode::SUCCESS);
    assert_eq!(f.writes(), writes);
    k94_restore(&f, &current);
    k94_success(&f);
}
#[test]
fn k94_t2_same_length_different_record() {
    let f = VersionFixture::with_parity(false);
    let old = k94_segments(&f);
    k94_fence(&f);
    let rows = k94_rows(&f);
    let sequence = rows.len();
    // Keep the original catalogue while the replacement log is built against a fresh one.
    let mut saved = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let path = std::path::PathBuf::from(format!(
            "{}{suffix}",
            k94_config(&f).index.sqlite_path.display()
        ));
        if path.exists() {
            let moved = std::path::PathBuf::from(format!("{}.ca1-saved", path.display()));
            std::fs::rename(&path, &moved).unwrap();
            saved.push((path, moved));
        }
    }
    k94_restore(&f, &old);
    f.ok(&["pool", "new", "different", "--scheme", "none"]);
    drop(remanence_state::StateHandle::open_from_config_file(f.config()).unwrap());
    k94_sql_loss(&f);
    for (path, moved) in saved {
        std::fs::rename(moved, path).unwrap();
    }
    let error = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap_err();
    let expected = format!("library sequence {sequence}: the catalog holds a different record for this sequence or record identity than the library log; stop the service and run rem rebuild-catalog-from-journals");
    assert!(error.to_string().contains(&expected), "{error}");
    let inspected = remanence_state::ambiguity_recovery::inspect(f.config()).unwrap();
    assert_eq!(
        inspected["library_replay"]["last_sequence"].as_u64(),
        Some(sequence as u64)
    );
    let err = k94_refused(&f, "RebuildWouldDropLibraryRecords");
    assert!(
        err.contains(&format!("differs from the library log's record {sequence}")),
        "{err}"
    );
}
#[test]
fn k94_t3_ordinary_configuration_day() {
    let f = VersionFixture::with_parity(false);
    let old = k94_segments(&f);
    for name in ["day-one", "day-two"] {
        f.ok(&["pool", "new", name, "--scheme", "none"]);
        drop(remanence_state::StateHandle::open_from_config_file(f.config()).unwrap());
    }
    k94_restore(&f, &old);
    let err = k94_refused(&f, "RebuildWouldDropLibraryRecords");
    assert!(
        err.contains("  and 2 ConfigurationAccepted records"),
        "{err}"
    );
    assert!(!err.lines().any(|l| l.starts_with("  record ")), "{err}");
}
#[test]
fn k94_t4_diagnostic_exemption_and_next_append() {
    let f = VersionFixture::with_parity(false);
    let old = k94_segments(&f);
    k94_append_diagnostic(&f);
    k94_restore(&f, &old);
    k94_success(&f);
    let n = k94_rows(&f).len();
    k94_append_diagnostic(&f);
    assert_eq!(k94_rows(&f).len(), n + 1);
}
#[test]
fn k94_t4b_diagnostic_then_fence() {
    let f = VersionFixture::with_parity(false);
    let old = k94_segments(&f);
    k94_append_diagnostic(&f);
    k94_fence(&f);
    k94_restore(&f, &old);
    let err = k94_refused(&f, "RebuildWouldDropLibraryRecords");
    assert!(err.contains(" FenceRaised tape "), "{err}");
    assert!(!err.contains("Diagnostic"), "{err}");
}
#[test]
fn k94_t4c_fence_only() {
    let f = VersionFixture::with_parity(false);
    let old = k94_segments(&f);
    k94_fence(&f);
    k94_restore(&f, &old);
    let err = k94_refused(&f, "RebuildWouldDropLibraryRecords");
    assert!(err.contains(" FenceRaised tape "), "{err}");
}
#[test]
fn k94_t5_empty_library_log() {
    let f = VersionFixture::with_parity(false);
    k94_restore(&f, &K94Files::new());
    k94_refused(&f, "RebuildWouldDropLibraryRecords");
    assert!(k94_segments(&f).is_empty());
}
#[test]
fn k94_t6a_intact_twice() {
    let f = VersionFixture::with_parity(false);
    let rows = k94_rows(&f);
    for _ in 0..2 {
        assert!(!k94_success(&f).contains("  note:"));
        assert_eq!(k94_rows(&f), rows);
    }
}
#[test]
fn k94_t6b_catalog_behind() {
    let f = VersionFixture::with_parity(false);
    let path = k94_config(&f).index.sqlite_path;
    let old = std::fs::read(&path).unwrap();
    k94_fence(&f);
    let expected = k94_rows(&f);
    std::fs::write(&path, old).unwrap();
    k94_success(&f);
    assert_eq!(k94_rows(&f), expected);
}
#[test]
fn k94_t6c_no_witness_note() {
    for empty in [false, true] {
        let f = VersionFixture::with_parity(false);
        let records = if empty {
            k94_restore(&f, &K94Files::new());
            0
        } else {
            k94_rows(&f).len()
        };
        let expected_time = if empty {
            "no records".to_owned()
        } else {
            let rows = k94_rows(&f);
            let rusqlite::types::Value::Blob(bytes) = &rows.last().unwrap()[4] else {
                panic!("source bytes");
            };
            let mut decoder = remanence_state::library_log::codec::Decoder::at(
                bytes.as_slice(),
                records as u64,
                0,
            );
            let frame = decoder.next_frame().unwrap().unwrap();
            time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(
                frame.record.envelope.timestamp_unix_ns,
            ))
            .unwrap()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
        };
        k94_sql_loss(&f);
        let out = k94_success(&f);
        assert!(out.lines().any(|line| line == format!("  note: tape standing (withdrawals, fences, pools) is as of library record {records} ({expected_time}); there was no catalog to compare, so nothing on this host shows that this library log is the newest copy")), "{out}");
        assert!(out.contains(&format!("  note: tape standing (withdrawals, fences, pools) is as of library record {records} (")),"{out}");
        assert!(out.contains("there was no catalog to compare, so nothing on this host shows that this library log is the newest copy"),"{out}");
        if empty {
            assert!(out.contains("(no records)"), "{out}");
        }
        assert!(out.find("  tape logs:").unwrap() < out.find("  note:").unwrap());
    }
}
fn k94_recover(f: &VersionFixture) {
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_rem-debug"))
        .env("REM_TEST_NO_LIVE_SCSI", "1")
        .args([
            "library-log",
            "recover",
            "--config",
            f.config().to_str().unwrap(),
            "--confirm-clear-ambiguity",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
#[test]
fn k94_t6d_after_recovery() {
    let f = VersionFixture::with_parity(false);
    std::fs::write(k94_config(&f).audit.dir.join("library-log.ambiguous"), b"").unwrap();
    k94_recover(&f);
    let rows = k94_rows(&f);
    k94_success(&f);
    assert_eq!(k94_rows(&f), rows);
}
#[test]
fn k94_t6e_received_excluded_verdict() {
    use remanence_state::authority::TapeAuthorityView;
    use remanence_state::library_log as lib;
    let f = k94_with_file();
    let id = k94_id(&f);
    let path = k94_tape_path(&f);
    let prefix = std::fs::read(&path).unwrap();
    let source = f.root.path().join("verdict.txt");
    std::fs::write(&source, b"longer tape log").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    {
        let config = k94_config(&f);
        let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
        let authority = remanence_state::TapeAuthority::open(
            config.journal.dir.join("tapes"),
            id,
            &config.index.sqlite_path,
        )
        .unwrap();
        let snapshot = authority.freeze().unwrap();
        let at = state.library_runtime().native_reference(&snapshot).unwrap();
        state
            .library_runtime()
            .record_verification_verdict(
                *uuid::Uuid::new_v4().as_bytes(),
                id,
                remanence_state::library_runtime::VerdictFacts {
                    native_reference: Some(at),
                    outcome: lib::VerificationOutcome::VerifiedComplete,
                    unprotected: None,
                    modes: 0x7f,
                    edition_digest: Some([0x61; 32]),
                },
                lib::AuditActor::System,
            )
            .unwrap();
    }
    std::fs::write(path, prefix).unwrap();
    drop(remanence_state::StateHandle::open_from_config_file(f.config()).unwrap());
    assert!(!f.index().list_active_tape_io_fences().unwrap().is_empty());
    assert!(k94_rows(&f)
        .iter()
        .any(|r| r[3] == rusqlite::types::Value::Integer(lib::Tag::VerificationVerdict as i64)));
    k94_success(&f);
}
#[test]
fn k94_t6f_only_standalone_puts() {
    let f = VersionFixture::with_parity(false);
    let old = k94_segments(&f);
    let rows = k94_rows(&f);
    let source = f.root.path().join("ordinary.txt");
    std::fs::write(&source, b"ordinary write").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    assert_eq!(k94_rows(&f), rows);
    k94_restore(&f, &old);
    k94_success(&f);
}
#[test]
fn k94_t7_received_without_row() {
    for table in [
        "projection_sources",
        "library_projection_progress",
        "library_fold_progress",
    ] {
        let f = VersionFixture::with_parity(false);
        let end = k94_rows(&f).len() as u64;
        // No producer deliberately loses a row. Plant the stored position; normal open's
        // keep-newer branch is the production route that can preserve this evidence.
        let conn = rusqlite::Connection::open(k94_config(&f).index.sqlite_path).unwrap();
        let where_clause = if table == "projection_sources" {
            " where source='library'"
        } else {
            ""
        };
        conn.execute(
            &format!("update {table} set received=?1{where_clause}"),
            [(end + 2).to_be_bytes().as_slice()],
        )
        .unwrap();
        drop(conn);
        let err = k94_refused(&f, "RebuildWouldDropLibraryRecords");
        assert!(
            err.contains("  and 2 records received by the catalog with no catalog row"),
            "{err}"
        );
    }
}
#[test]
fn k94_t8_t10_header_restore_exit() {
    let f = k94_with_file();
    let path = k94_tape_path(&f);
    let id = k94_id(&f);
    let good = std::fs::read(&path).unwrap();
    let mut bad = good.clone();
    bad[0] ^= 1;
    std::fs::write(&path, bad).unwrap();
    k94_sql_loss(&f);
    let err = k94_refused(&f, "RebuildWouldDropTapeLog");
    assert!(
        err.contains(&format!(
            "tape {} log {}:",
            uuid::Uuid::from_bytes(id),
            path.display()
        )),
        "{err}"
    );
    assert!(
        err.contains(
            "restore that tape log from a copy and run again, or keep the state directory as it is"
        ),
        "{err}"
    );
    assert!(!err.contains("retire"), "{err}");
    std::fs::write(path, good).unwrap();
    k94_success(&f);
}
#[test]
fn k94_t8_middle_frame_crc() {
    let f = k94_with_file();
    let path = k94_tape_path(&f);
    let prefix_len = std::fs::metadata(&path).unwrap().len() as usize;
    let source = f.root.path().join("crc.txt");
    std::fs::write(&source, b"closed frames after init").unwrap();
    f.ok(&["put", source.to_str().unwrap()]);
    let mut bytes = std::fs::read(&path).unwrap();
    assert!(bytes.len() > prefix_len + 40);
    // First frame added by the completed put is followed by more closed frames.
    bytes[prefix_len + 20] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    k94_sql_loss(&f);
    k94_refused(&f, "RebuildWouldDropTapeLog");
}
#[test]
fn k94_t8_t10_marker_recovery_exit() {
    let f = k94_with_file();
    let path = k94_tape_path(&f);
    let marker = path.with_extension("ambiguous");
    let id = k94_id(&f);
    std::fs::remove_file(path).unwrap();
    std::fs::write(&marker, b"").unwrap();
    k94_sql_loss(&f);
    let err = k94_refused(&f, "RebuildWouldDropTapeLog");
    assert!(
        err.contains(&format!(
            "tape {} has only an ambiguity marker {}",
            uuid::Uuid::from_bytes(id),
            marker.display()
        )),
        "{err}"
    );
    let config = k94_config(&f);
    let paths = remanence_state::StatePaths::from_config(f.config(), &config);
    let hint = remanence_state::ambiguity_recovery::startup_hint(&paths).unwrap();
    assert!(err.trim_end().ends_with(&hint), "{err}");
    k94_recover(&f);
    k94_success(&f);
}
#[test]
fn k94_t9_both_clauses() {
    let f = k94_with_file();
    let path = k94_tape_path(&f);
    let old = k94_segments(&f);
    k94_fence(&f);
    k94_restore(&f, &old);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 1;
    std::fs::write(path, bytes).unwrap();
    let err = k94_refused(&f, "RebuildWouldDropLibraryRecords");
    assert!(err.contains("RebuildWouldDropTapeLog"), "{err}");
}
/// Rotate using the older-segment damage precedent in native_ambiguity_tests.
#[test]
fn k94_t12_damaged_library_precedes_comparison() {
    use remanence_state::library_log::{
        self as lib,
        store::{Clock, Origin, UuidSource},
    };
    struct Later;
    impl Clock for Later {
        fn now(&self) -> u64 {
            2_000_000_000_000_000_000
        }
    }
    impl UuidSource for Later {
        fn next(&self, _: u64) -> [u8; 16] {
            *uuid::Uuid::new_v4().as_bytes()
        }
    }
    let f = VersionFixture::with_parity(false);
    let config = k94_config(&f);
    let old = k94_segments(&f).keys().next().unwrap().clone();
    let state = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap();
    let id = state.library_runtime().manifest().library_uuid();
    drop(state);
    {
        let view = lib::native_view::NativeTapeView::probe(
            &config.journal.dir.join("tapes"),
            &config.index.sqlite_path,
        )
        .unwrap();
        let lease = std::sync::Arc::new(
            remanence_state::StateLockGuard::acquire(&config.daemon.state_dir).unwrap(),
        );
        let a = lib::authority::LibraryAuthority::open(
            &config.audit.dir,
            id,
            Origin {
                host: "test".into(),
                pid: 1,
                build: "test".into(),
            },
            Box::new(Later),
            Box::new(Later),
            true,
            &view,
            lease,
        )
        .unwrap();
        a.diagnostic(
            k94_diagnostic(),
            lib::AuditActor::System,
            lib::SourceLayer::Layer4,
            &view,
        )
        .unwrap();
    }
    assert_eq!(k94_segments(&f).len(), 2);
    let mut bytes = std::fs::read(&old).unwrap();
    bytes[90] ^= 1;
    std::fs::write(old, bytes).unwrap();
    let rows = k94_rows(&f);
    let logs = k94_hashes(&f);
    let (code, _, err) = k94_rebuild(&f);
    assert_eq!(code, ExitCode::from(1));
    assert!(!err.contains("RebuildWouldDropLibraryRecords"), "{err}");
    assert!(err.contains("LibraryLogRepairDeferred"), "{err}");
    assert!(
        err.contains("projection contradiction: typed rebuild source refused:"),
        "{err}"
    );
    assert_eq!(k94_rows(&f), rows);
    assert_eq!(k94_hashes(&f), logs);
}

impl VersionFixture {
    fn k94_daemon_open(
        &self,
        mode: remanence_state::AppendStagingMode,
    ) -> Result<(remanence_state::StateHandle, remanence_api::ApiState), String> {
        let f = self;
        // The daemon owns a real changer slot for mount and shutdown dismount.
        // Reset the fixture's counters before admission, which can itself refuse.
        {
            let mut world = f.world.lock().unwrap();
            let tape = world.tapes.remove("FIRST").unwrap();
            *world = remanence_chaos::model::VirtualWorld::single_drive(
                "UNEXPOSED",
                0x100,
                "HOME-DRIVE",
                0x400,
                1,
            );
            world.put_tape_in_drive(0x100, "FIRST", Some(0x400), tape);
        }
        let handle = remanence_state::StateHandle::open_from_config_file(f.config())
            .map_err(|e| e.to_string())?;
        let mut config = handle.config().clone();
        let library = f.world.lock().unwrap().library_snapshot();
        config.libraries = vec![remanence_state::LibraryConfig {
            serial: library.serial.clone(),
            allow_derived_drive_identity: false,
        }];
        config.standalone_drives.clear();
        config.daemon.append_staging_mode = mode;
        config.daemon.append_ring_bytes = 1024 * 1024;
        config.daemon.drive_idle_unload_seconds = 0;
        let spool = f.root.path().join("spool");
        std::fs::create_dir_all(&spool).unwrap();
        let world = f.world.clone();
        let state = remanence_api::ApiState::with_drive_pool_opener(
            handle.projection_client(),
            &config,
            remanence_library::DiscoveryReport {
                libraries: vec![library.clone()],
                unattached_drives: vec![],
                warnings: vec![],
                complete: true,
                incomplete_evidence: vec![],
            },
            remanence_library::StaticAllowlist::new([library.serial.as_str()]),
            spool,
            16 * 1024 * 1024,
            move |library, policy| {
                let world = world.clone();
                library.open_with(policy, move |path| {
                    let role = world
                        .lock()
                        .unwrap()
                        .role_for_path(path)
                        .expect("model device");
                    Ok(Box::new(remanence_chaos::model::ModelTransport::new(
                        world.clone(),
                        role,
                    )))
                })
            },
        )
        .map_err(|e| e.to_string())?;
        Ok((handle, state))
    }
}

/// The daemon fixture replaces its virtual world, so media writes are counted from zero.
fn k94_daemon_refuses(rebuild: bool) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let f = VersionFixture::with_parity(false);
    k94_lost_standing(&f);
    if rebuild {
        k94_refused(&f, "RebuildWouldDropLibraryRecords");
    }
    let rows = k94_rows(&f);
    let segments = k94_segments(&f);
    let tape_hashes: K94Files = k94_hashes(&f)
        .into_iter()
        .filter(|(p, _)| p.starts_with(&k94_config(&f).journal.dir))
        .collect();
    let opened = f.k94_daemon_open(remanence_state::AppendStagingMode::Serial);
    let error = match opened {
        Err(e) => e,
        Ok((_, state)) => {
            state.begin_shutdown();
            panic!("daemon open unexpectedly succeeded");
        }
    };
    assert!(error.contains("CatalogAheadOfLibraryLog:"), "{error}");
    assert_eq!(f.writes(), 0);
    assert_eq!(k94_rows(&f), rows);
    let after: K94Files = k94_hashes(&f)
        .into_iter()
        .filter(|(p, _)| p.starts_with(&k94_config(&f).journal.dir))
        .collect();
    assert_eq!(after, tape_hashes);
    assert_eq!(k94_segments(&f), segments);
}
#[test]
fn k94_t11_no_rebuild_daemon_refuses() {
    k94_daemon_refuses(false);
}
#[test]
fn k94_t11_after_refused_rebuild_daemon_refuses() {
    k94_daemon_refuses(true);
}

/// T8: the production assign-pool dispatcher can pin a tape while a normal open refuses its rules.
#[test]
fn assign_pool_pins_a_tape_while_the_rules_refuse() {
    use remanence_state::{library_log as lib, StateHandle};
    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.toml");
    let toml = format!(
        r#"[daemon]
state_dir = "{0}"
default_idle_timeout_seconds = 1800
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
[[tape_pools]]
id = "camera.copy-a"
[[tape_pools]]
id = "camera.copy-b"
[[tape_pool_rules]]
prefix = "ACM"
pool_id = "camera.copy-a"
"#,
        root.path().display()
    );
    std::fs::write(&config_path, &toml).unwrap();
    let mut state = StateHandle::open_from_config_file(&config_path).unwrap();
    let tape = [0x72; 16];
    state
        .provision_tape(remanence_state::ProvisionTapeInput {
            tape_uuid: tape,
            voltag: "ACM001L9".into(),
            block_size: 262144,
            parity: remanence_parity::ParityConfig::None,
            force: false,
        })
        .unwrap();
    let paths = state.paths().clone();
    assert!(!paths
        .journal_dir
        .join("tapes")
        .join(format!("{}.remtape", uuid::Uuid::from_bytes(tape).simple()))
        .exists());
    drop(state);
    let conn = rusqlite::Connection::open(&paths.sqlite_path).unwrap();
    conn.execute("insert into object_instances(object_id, tape_uuid, tape_file_number, status) values('seeded-object', ?1, ?2, 'committed')",
        rusqlite::params![tape.to_vec(), 1u64.to_be_bytes().to_vec()]).unwrap();
    drop(conn);
    std::fs::write(
        &config_path,
        toml.replace("pool_id = \"camera.copy-a\"", "pool_id = \"camera.copy-b\""),
    )
    .unwrap();
    let tape_text = uuid::Uuid::from_bytes(tape).to_string();
    let error = StateHandle::open_from_config_file(&config_path)
        .expect_err("T8(i): normal open must refuse the rule move");
    assert_eq!(error.to_string(), format!("tape pool assignment conflict: the barcode pool rules would move tapes that may hold data: tape {tape_text} (ACM001L9) recorded camera.copy-a derived camera.copy-b; restore the rule (and its pool, for \"recorded pool not configured\"), or pin each pinnable tape to its recorded pool with `rem tape assign-pool --tape UUID --pool RECORDED` (`--unassign` for <unassigned>) and start again"));
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let code = remanence_cli::run_with_standalone_test_io(
        &[
            "rem",
            "--config",
            config_path.to_str().unwrap(),
            "--allow-untrusted-state-volume",
            "--json",
            "tape",
            "assign-pool",
            "--tape",
            &tape_text,
            "--pool",
            "camera.copy-a",
        ],
        root.path(),
        &root.path().join("xdg"),
        &root.path().join("absent-system.toml"),
        &root.path().join("locks"),
        vec![],
        |_: &Path| panic!("assign-pool by UUID must not open a device"),
        &mut out,
        &mut errors,
    );
    assert_eq!(
        code,
        ExitCode::SUCCESS,
        "T8(ii): assign-pool must succeed: {}",
        String::from_utf8_lossy(&errors)
    );
    let state = StateHandle::open_from_config_file(&config_path).unwrap();
    let assigned = state.library_runtime().tape_state(tape).unwrap();
    assert_eq!(
        assigned.pool.as_ref().map(|p| p.as_str()),
        Some("camera.copy-a")
    );
    assert_eq!(
        assigned.pool_source,
        Some(lib::PoolSource::Operator(lib::Unit))
    );
}

/// An ahead catalogue refuses before any append and names the exact offline rebuild.
#[test]
fn ca1_t1_catalog_ahead_refuses_open_names_rebuild() {
    let f = VersionFixture::with_parity(false);
    let old = k94_segments(&f);
    k94_append_diagnostic(&f);
    k94_restore(&f, &old);
    let inspected = remanence_state::ambiguity_recovery::inspect(f.config()).unwrap();
    let log_end = inspected["library_replay"]["last_sequence"]
        .as_u64()
        .unwrap();
    let rows = k94_rows(&f);
    let rusqlite::types::Value::Blob(sequence) = &rows.last().unwrap()[0] else {
        panic!("sequence blob")
    };
    let catalog_end = u64::from_be_bytes(sequence.as_slice().try_into().unwrap());
    assert_eq!(catalog_end, log_end + 1);
    let expected = format!("CatalogAheadOfLibraryLog: the catalog holds library records the library log does not (library log ends at record {log_end}, catalog at record {catalog_end}). Stop the service and run rem rebuild-catalog-from-journals --config '{}'; it rebuilds the catalog, or lists what the catalog holds beyond the log and the way on.", f.config().display());
    let error = remanence_state::StateHandle::open_from_config_file(f.config()).unwrap_err();
    assert!(error.to_string().contains(&expected), "{error}");
    assert_eq!(k94_segments(&f), old);
    assert_eq!(k94_rows(&f), rows);
    k94_success(&f);
    drop(remanence_state::StateHandle::open_from_config_file(f.config()).unwrap());
    k94_append_diagnostic(&f);
}

/// Recovery clears ambiguity, then reports the ahead catalogue at its runtime reopen.
#[test]
fn ca1_t7_recovery_reopen_reports_catalog_ahead() {
    let f = VersionFixture::with_parity(false);
    let old = k94_segments(&f);
    k94_append_diagnostic(&f);
    k94_restore(&f, &old);
    let marker = k94_config(&f).audit.dir.join("library-log.ambiguous");
    std::fs::write(&marker, b"").unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_rem-debug"))
        .env("REM_TEST_NO_LIVE_SCSI", "1")
        .args([
            "library-log",
            "recover",
            "--config",
            f.config().to_str().unwrap(),
            "--confirm-clear-ambiguity",
        ])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success(), "{error}");
    assert!(error.contains("reopen after ambiguity recovery"), "{error}");
    assert!(error.contains("CatalogAheadOfLibraryLog"), "{error}");
    assert!(!marker.exists());
    k94_success(&f);
    drop(remanence_state::StateHandle::open_from_config_file(f.config()).unwrap());
    k94_append_diagnostic(&f);
}

/// Captured identities for the pre-suite-tag encrypted replay regression tests.
#[derive(serde::Serialize, serde::Deserialize)]
struct LegacyEncryptedExpected {
    tape_uuid: String,
    objects: Vec<LegacyEncryptedObject>,
    intent: LegacyEncryptedIntent,
    operation_id: String,
}

/// One pinned catalog object; its full row is read from the captured SQLite file.
#[derive(serde::Serialize, serde::Deserialize)]
struct LegacyEncryptedObject {
    object_id: String,
    representation: String,
}

/// Immutable terminal edition chosen before the interrupted first media write.
#[derive(serde::Serialize, serde::Deserialize)]
struct LegacyEncryptedIntent {
    edition_digest: String,
    edition_id: String,
    edition_sequence: u64,
    writer_version: String,
}

/// Enumerate regular evidence files in stable order, rejecting symlinks.
fn legacy_evidence_files(root: &Path) -> Vec<std::path::PathBuf> {
    fn visit(root: &Path, directory: &Path, files: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                visit(root, &entry.path(), files);
            } else {
                assert!(
                    kind.is_file(),
                    "not a regular file: {}",
                    entry.path().display()
                );
                files.push(entry.path().strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    let mut files = Vec::new();
    visit(root, root, &mut files);
    files.sort();
    files
}

/// Copy the state tree, preserving empty directories but excluding live lock/SQLite sidecars.
fn legacy_evidence_copy_state(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let name = entry.file_name();
        let target = destination.join(&name);
        if kind.is_dir() {
            legacy_evidence_copy_state(&entry.path(), &target);
        } else {
            assert!(
                kind.is_file(),
                "not a regular file: {}",
                entry.path().display()
            );
            let name = name.to_str().unwrap();
            if !name.ends_with(".lock") && !name.ends_with("-wal") && !name.ends_with("-shm") {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
}

/// SHA-256 used by both the export manifest and the immutable tape-log check.
fn legacy_evidence_sha256(path: &Path) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(std::fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Export model records without expanding sparse zero blocks or encoding any tape payload.
fn legacy_evidence_write_tape(path: &Path, tape: &remanence_chaos::model::VirtualTape) {
    use remanence_chaos::model::Record;
    use std::io::Write;
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(b"LGETAPE1").unwrap();
    for value in [
        tape.capacity_bytes,
        tape.written_bytes,
        tape.durable_frontier as u64,
    ] {
        file.write_all(&value.to_le_bytes()).unwrap();
    }
    file.write_all(&tape.block_size.to_le_bytes()).unwrap();
    file.write_all(&(tape.records.len() as u64).to_le_bytes())
        .unwrap();
    for record in &tape.records {
        match record {
            Record::Block(bytes) => {
                file.write_all(&[0]).unwrap();
                file.write_all(&u32::try_from(bytes.len()).unwrap().to_le_bytes())
                    .unwrap();
                file.write_all(bytes).unwrap();
            }
            Record::ZeroBlock(length) => {
                file.write_all(&[1]).unwrap();
                file.write_all(&length.to_le_bytes()).unwrap();
            }
            Record::Filemark => file.write_all(&[2]).unwrap(),
        }
    }
}

/// One-time capture through the production dispatcher, before Track 1 changes either codec.
/// Run only with the fixed machine id mounted and USER/LOGNAME unset (order T1-0 G1).
#[test]
#[ignore]
fn legacy_encrypted_evidence_export() {
    let Some(destination) = std::env::var_os("REM_LEGACY_EVIDENCE_EXPORT_DIR") else {
        return;
    };
    let destination = std::path::PathBuf::from(destination);
    std::fs::create_dir_all(&destination).unwrap();
    assert!(
        std::fs::read_dir(&destination).unwrap().next().is_none(),
        "export directory must be empty"
    );
    assert_eq!(
        std::fs::read_to_string("/etc/machine-id").unwrap().trim(),
        "0123456789abcdef0123456789abcdef"
    );
    assert!(std::env::var_os("USER").is_none());
    assert!(std::env::var_os("LOGNAME").is_none());

    let mut f = VersionFixture::with_parity(false);
    let keys = destination.join("keys");
    std::fs::create_dir(&keys).unwrap();
    let mut recipients = Vec::new();
    for (number, label, seed) in [(0, "legacy-primary", 9), (1, "legacy-recovery", 10)] {
        let key = remanence_aead::RecipientPrivateKey::new([seed; 16], label, [seed; 32]).unwrap();
        let public = keys.join(format!("{label}.remr"));
        std::fs::write(
            &public,
            key.public_key(number).unwrap().serialize().unwrap(),
        )
        .unwrap();
        std::fs::write(keys.join(format!("{label}.remp")), key.serialize()).unwrap();
        recipients.push(public);
    }
    let mut objects = Vec::new();
    for (name, contents, representation) in [
        ("secret-one.txt", "first encrypted evidence\n", "encrypted"),
        ("secret-two.txt", "second encrypted evidence\n", "encrypted"),
        ("plain.txt", "plaintext evidence\n", "plaintext"),
    ] {
        let source = f.root.path().join(name);
        std::fs::write(&source, contents).unwrap();
        let mut args = vec!["put", source.to_str().unwrap()];
        if representation == "encrypted" {
            for recipient in &recipients {
                args.extend(["--recipient", recipient.to_str().unwrap()]);
            }
        }
        let written = f.ok(&args);
        assert_eq!(written["summary"]["written"], 1);
        let object_id = written["receipts"][0]["object_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let object = f.index().get_native_object(&object_id).unwrap().unwrap();
        assert_eq!(object.instances.len(), 1);
        assert_eq!(object.instances[0].representation, representation);
        if representation == "encrypted" {
            assert_eq!(
                object.instances[0].recipient_epoch_ids,
                Some(vec!["09".repeat(16), "0a".repeat(16)])
            );
        }
        objects.push(LegacyEncryptedObject {
            object_id,
            representation: representation.into(),
        });
    }
    f.world
        .lock()
        .unwrap()
        .tapes
        .get_mut("FIRST")
        .unwrap()
        .capacity_bytes = 3 * 1024 * 1024 * 1024;
    f.interrupt_finalize = true;
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        f.run(&["tape", "finalize", "--acknowledge-tape", "FIRST"], true)
    }));
    assert!(
        interrupted.is_err(),
        "must reach the first terminal media write"
    );
    let tape_uuid: [u8; 16] = f
        .index()
        .get_tape_by_voltag("FIRST")
        .unwrap()
        .unwrap()
        .tape_uuid
        .try_into()
        .unwrap();
    let accepted = f
        .index()
        .terminal_finalization(&tape_uuid)
        .unwrap()
        .expect("durable accepted request");
    let config = remanence_state::load_config(f.config()).unwrap();
    let intent = remanence_state::authority::fixtures::AuthorityBuilder::new(
        config.journal.dir.join("tapes"),
        tape_uuid,
    )
    .build()
    .unwrap()
    .terminal_finalization_intent()
    .unwrap()
    .expect("durable finalization intent");
    assert_ne!(intent.edition_digest, [0; 32]);
    let expected = LegacyEncryptedExpected {
        tape_uuid: uuid::Uuid::from_bytes(tape_uuid).to_string(),
        objects,
        intent: LegacyEncryptedIntent {
            edition_digest: intent
                .edition_digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            edition_id: uuid::Uuid::from_bytes(intent.edition_id).to_string(),
            edition_sequence: intent.edition_sequence,
            writer_version: intent.writer_version,
        },
        operation_id: accepted
            .operation_id
            .expect("accepted operation id")
            .to_string(),
    };
    std::fs::write(
        destination.join("expected.json"),
        serde_json::to_vec_pretty(&expected).unwrap(),
    )
    .unwrap();

    // Close all catalog handles, checkpoint the configured database, then copy its main file.
    let connection = rusqlite::Connection::open(&config.index.sqlite_path).unwrap();
    let (busy, remaining, checkpointed): (i64, i64, i64) = connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!((busy, remaining, checkpointed), (0, 0, 0));
    connection.close().unwrap();
    legacy_evidence_copy_state(&f.root.path().join("state"), &destination.join("state"));
    let canonical_root = std::fs::canonicalize(f.root.path()).unwrap();
    for binding in ["config.toml", "authority-manifest.json", "authority-format"] {
        let path = destination.join("state/rem").join(binding);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(f.root.path().to_str().unwrap())
                || text.contains(canonical_root.to_str().unwrap()),
            "missing root in {binding}"
        );
        let text = text
            .replace(canonical_root.to_str().unwrap(), "@ROOT@")
            .replace(f.root.path().to_str().unwrap(), "@ROOT@");
        std::fs::write(path, text).unwrap();
    }
    legacy_evidence_write_tape(
        &destination.join("tape.records"),
        &f.world.lock().unwrap().tapes["FIRST"],
    );
    std::fs::write(
        destination.join("README.md"),
        concat!(
            "# Legacy encrypted tape-log evidence\n\n",
            "Captured standalone state and virtual FIRST tape, produced by\n",
            "`legacy_encrypted_evidence_export` against production commit `f4940717`.\n",
            "The production dispatcher wrote two encrypted objects (both to two fixed test\n",
            "recipient keys) and one plaintext object, then stopped at the first terminal\n",
            "media write after durable finalization admission. The keys are test keys only.\n\n",
            "The capture ran with `USER` and `LOGNAME` unset and the fixed machine id\n",
            "`0123456789abcdef0123456789abcdef` bound over `/etc/machine-id`, so the\n",
            "library log's origin records that id and no host's.\n\n",
            "`state/` holds the entire standalone state, excluding lock files (including\n",
            "`state.lock`) and SQLite `-wal`/`-shm` sidecars. The configured database at\n",
            "`state/rem/index/rem-state.sqlite` was checkpointed with\n",
            "`PRAGMA wal_checkpoint(TRUNCATE)` before copying.\n",
            "In `state/rem/config.toml`, `state/rem/authority-manifest.json` and\n",
            "`state/rem/authority-format`, `@ROOT@` replaces the VersionFixture temporary\n",
            "root (the parent of `state/`), both as given and canonical. The loader\n",
            "substitutes its new canonical root and sets `require_trusted_volume = false`\n",
            "under `[journal]` in the copy only. Other captured bytes are unchanged.\n\n",
            "`tape.records` is a model container, not a tape-log codec. All integers are\n",
            "unsigned little-endian. Its header is eight magic bytes `LGETAPE1`, then\n",
            "capacity_bytes (u64), written_bytes (u64), durable_frontier (u64),\n",
            "block_size (u32), and record count (u64). Records follow in physical order:\n",
            "tag 0 (u8), length (u32), exact Block bytes; tag 1 (u8), ZeroBlock length\n",
            "(u32), with no payload bytes; or tag 2 (u8), Filemark, with no length or\n",
            "payload. There is no trailer. Zero blocks remain sparse.\n\n",
            "`expected.json` pins tape/object identities and representations, the intent's\n",
            "edition digest (hex), edition id, sequence and writer version, and the accepted\n",
            "request's operation id. UUIDs use hyphenated text. `MANIFEST.tsv` lists the\n",
            "relative path, byte count and SHA-256 of every other file, including this README.\n\n",
            "This evidence is **never regenerated; later orders read it as it is**.\n"
        ),
    )
    .unwrap();
    let mut manifest = String::from("path\tbytes\tsha256\n");
    for relative in legacy_evidence_files(&destination) {
        let path = destination.join(&relative);
        manifest.push_str(&format!(
            "{}\t{}\t{}\n",
            relative.to_str().unwrap(),
            std::fs::metadata(&path).unwrap().len(),
            legacy_evidence_sha256(&path)
        ));
    }
    std::fs::write(destination.join("MANIFEST.tsv"), manifest).unwrap();
    println!("captured temporary root: {}", f.root.path().display());
    println!("captured canonical root: {}", canonical_root.display());
}

/// Resolve the immutable evidence independently of the test process's working directory.
fn legacy_evidence_directory() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/tape-log-legacy-encrypted")
}

/// Read the manifest and verify the complete file set before loading any captured state.
/// Return its pinned digests so the rebuild test can also check the replayed copy.
fn legacy_evidence_manifest(directory: &Path) -> std::collections::BTreeMap<String, String> {
    let manifest = std::fs::read_to_string(directory.join("MANIFEST.tsv")).unwrap();
    let mut lines = manifest.lines();
    assert_eq!(lines.next(), Some("path\tbytes\tsha256"));
    let mut digests = std::collections::BTreeMap::new();
    for line in lines {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields.len(), 3, "invalid manifest row: {line}");
        let name = fields[0];
        assert!(
            Path::new(name)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "invalid evidence path: {name}"
        );
        assert_ne!(name, "MANIFEST.tsv");
        let path = directory.join(name);
        let metadata =
            std::fs::symlink_metadata(&path).unwrap_or_else(|e| panic!("evidence {name}: {e}"));
        assert!(metadata.is_file(), "not a regular evidence file: {name}");
        assert_eq!(
            metadata.len(),
            fields[1].parse::<u64>().unwrap(),
            "evidence size mismatch: {name}"
        );
        assert_eq!(
            legacy_evidence_sha256(&path),
            fields[2],
            "evidence SHA-256 mismatch: {name}"
        );
        assert!(
            digests
                .insert(name.to_owned(), fields[2].to_owned())
                .is_none(),
            "duplicate evidence entry: {name}"
        );
    }
    let actual: std::collections::BTreeSet<_> = legacy_evidence_files(directory)
        .into_iter()
        .filter(|p| p != Path::new("MANIFEST.tsv"))
        .map(|p| p.to_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        actual,
        digests.keys().cloned().collect(),
        "evidence file set differs from MANIFEST.tsv"
    );
    digests
}

/// Restore the model container, retaining exact data bytes and sparse zero records.
fn legacy_evidence_read_tape(path: &Path) -> remanence_chaos::model::VirtualTape {
    use remanence_chaos::model::{Record, VirtualTape};
    use std::io::Read;
    fn take<const N: usize>(input: &mut &[u8]) -> [u8; N] {
        let mut bytes = [0; N];
        input
            .read_exact(&mut bytes)
            .expect("truncated tape.records");
        bytes
    }
    let bytes = std::fs::read(path).unwrap();
    let mut input = bytes.as_slice();
    assert_eq!(&take::<8>(&mut input), b"LGETAPE1");
    let capacity_bytes = u64::from_le_bytes(take(&mut input));
    let written_bytes = u64::from_le_bytes(take(&mut input));
    let durable_frontier = usize::try_from(u64::from_le_bytes(take(&mut input))).unwrap();
    let block_size = u32::from_le_bytes(take(&mut input));
    let count = usize::try_from(u64::from_le_bytes(take(&mut input))).unwrap();
    assert!(count <= input.len(), "truncated record tags");
    assert!(durable_frontier <= count, "invalid durable frontier");
    let mut tape = VirtualTape::empty(capacity_bytes, block_size);
    tape.written_bytes = written_bytes;
    tape.durable_frontier = durable_frontier;
    for _ in 0..count {
        tape.records.push(match take::<1>(&mut input)[0] {
            0 => {
                let length = usize::try_from(u32::from_le_bytes(take(&mut input))).unwrap();
                let block = input.get(..length).expect("truncated Block bytes").to_vec();
                input = &input[length..];
                Record::Block(block)
            }
            1 => Record::ZeroBlock(u32::from_le_bytes(take(&mut input))),
            2 => Record::Filemark,
            tag => panic!("unknown tape.records tag {tag}"),
        });
    }
    assert!(input.is_empty(), "trailing tape.records bytes");
    tape
}

impl VersionFixture {
    /// Load a verified copy of the pre-Track-1 evidence without initializing any media.
    fn from_legacy_encrypted_evidence() -> Self {
        let directory = legacy_evidence_directory();
        legacy_evidence_manifest(&directory);
        let root = tempfile::tempdir().unwrap();
        legacy_evidence_copy_state(&directory.join("state"), &root.path().join("state"));
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        for binding in ["config.toml", "authority-manifest.json", "authority-format"] {
            let path = root.path().join("state/rem").join(binding);
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("@ROOT@"), "missing root token in {binding}");
            let mut text = text.replace("@ROOT@", canonical_root.to_str().unwrap());
            if binding == "config.toml" {
                assert!(text.contains("[journal]\n"));
                text = text.replace("[journal]\n", "[journal]\nrequire_trusted_volume = false\n");
            }
            std::fs::write(path, text).unwrap();
        }
        let tape = legacy_evidence_read_tape(&directory.join("tape.records"));
        let mut world = remanence_chaos::model::VirtualWorld::single_drive(
            "UNEXPOSED",
            0x100,
            "HOME-DRIVE",
            0x400,
            0,
        );
        world.put_tape_in_drive(0x100, "FIRST", None, tape);
        Self {
            interrupt_finalize: false,
            fail_writes: false,
            home_default: false,
            terminal_input: false,
            fail_after_path: std::sync::Mutex::new(None),
            root,
            world: std::sync::Arc::new(std::sync::Mutex::new(world)),
        }
    }
}

/// Rebuilding the captured catalog must preserve every NativeObjectRecord field,
/// including encryption recipients and locators, and leave the authority bytes intact.
#[test]
fn legacy_encrypted_evidence_rebuilds_unchanged() {
    let f = VersionFixture::from_legacy_encrypted_evidence();
    let directory = legacy_evidence_directory();
    let expected: LegacyEncryptedExpected =
        serde_json::from_slice(&std::fs::read(directory.join("expected.json")).unwrap()).unwrap();
    assert_eq!(expected.objects.len(), 3);
    let before: Vec<_> = {
        let index = f.index();
        expected
            .objects
            .iter()
            .map(|object| {
                let record = index
                    .get_native_object(&object.object_id)
                    .unwrap()
                    .expect("pinned object");
                assert_eq!(record.instances.len(), 1, "{}", object.object_id);
                assert_eq!(record.instances[0].representation, object.representation);
                record
            })
            .collect()
    };
    let rebuilt = remanence_state::StateHandle::rebuild_projection_from_config_file(f.config());
    assert!(
        rebuilt.is_ok(),
        "legacy evidence rebuild failed: {rebuilt:?}"
    );
    assert_eq!(rebuilt.unwrap().object_instances_rebuilt, 3);
    let tape_log = format!(
        "state/rem/journals/tapes/{}.remtape",
        uuid::Uuid::parse_str(&expected.tape_uuid).unwrap().simple()
    );
    let manifest = legacy_evidence_manifest(&directory);
    assert_eq!(
        legacy_evidence_sha256(&f.root.path().join(&tape_log)),
        manifest[&tape_log],
        "rebuild changed tape-log bytes"
    );
    let index = f.index();
    for record in before {
        let after = index
            .get_native_object(&record.object_id)
            .unwrap()
            .expect("rebuilt object");
        assert_eq!(
            after, record,
            "rebuilt record differs: {}",
            record.object_id
        );
    }
}

/// Reassemble the pinned encrypted terminal rows, resume the accepted operation,
/// and prove that the resulting three-object tape seals and verifies.
#[test]
fn legacy_encrypted_finalization_resumes_to_seal() {
    // D-T1-0-1: match the capture's System actor without changing parallel tests' environment.
    const CHILD: &str = "REM_TEST_LEGACY_ENCRYPTED_FINALIZATION_CHILD";
    if std::env::var(CHILD).as_deref() != Ok("1") {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "legacy_encrypted_finalization_resumes_to_seal",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env_remove("USER")
            .env_remove("LOGNAME")
            .output()
            .unwrap();
        assert!(
            result.status.success()
                && String::from_utf8_lossy(&result.stdout).contains("test result: ok. 1 passed"),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let f = VersionFixture::from_legacy_encrypted_evidence();
    let expected: LegacyEncryptedExpected = serde_json::from_slice(
        &std::fs::read(legacy_evidence_directory().join("expected.json")).unwrap(),
    )
    .unwrap();
    f.ok(&["tape", "identify"]);
    let finalized = f.ok(&["tape", "finalize", "--acknowledge-tape", "FIRST"]);
    assert_eq!(finalized["finalized"], true);
    assert_eq!(finalized["operation_id"], expected.operation_id);
    let identified = f.ok(&["tape", "identify"]);
    assert_eq!(identified["finalized"], true);
    assert_eq!(identified["object_count"], 3);
    let verified = f.ok(&["tape", "verify"]);
    assert_eq!(verified["status"], "verified");
    assert_eq!(verified["object_count"], 3);
}
