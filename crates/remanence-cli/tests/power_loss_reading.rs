//! PLR-1b production CLI probes on cloned model media and matching host state.
use remanence_chaos::model::{
    DeviceRole, DriveProfile, ModelTransport, SharedVirtualWorld, VirtualTape, VirtualWorld,
};
use remanence_library::{
    transport::TransferOutcome, DeviceAttachment, DriveHandle, ScsiError, SgTransport,
    StaticAllowlist, TimeoutClass,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex},
};

const DEVICE: &str = "/virtual/plr-drive";
const SERIAL: &str = "PLR-CLI-DRIVE";
const TAPE: &str = "PLR001L9";
const BAY: u16 = 0x100;

#[derive(Clone)]
struct Snapshot {
    world: VirtualWorld,
    disk: BTreeMap<PathBuf, Vec<u8>>,
}
fn disk(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, path: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        if !path.exists() {
            return;
        }
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, files)
            } else if path.extension().is_none_or(|x| x != "lock")
                && !path.to_string_lossy().ends_with("-shm")
            {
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
#[derive(Default, Clone, Debug)]
struct IoTrace {
    commands: Vec<Vec<u8>>,
    missing_reads: usize,
    measured_missing_reads: usize,
    fault_at: Option<u64>,
    eod_succeeded: bool,
    late_armed: bool,
    truncate_after_probe: Option<u64>,
}
fn missing_signature(error: &ScsiError) -> bool {
    matches!(error, ScsiError::CheckCondition { sense, .. }
        if sense.len() >= 14 && sense[0] & 0x7f == 0x70 && sense[2] & 0xf == 3 && sense[12] == 0x14 && matches!(sense[13], 0 | 3))
}
/// The measured profile's READ reports 03/11/00 at the lost mark.
fn measured_missing_signature(error: &ScsiError) -> bool {
    matches!(error, ScsiError::CheckCondition { sense, .. }
        if sense.len() >= 14 && sense[0] == 0xf0 && sense[2] == 3 && sense[12] == 0x11 && sense[13] == 0)
}
struct CaptureTransport {
    inner: ModelTransport,
    world: SharedVirtualWorld,
    root: PathBuf,
    capture: Arc<Mutex<Option<Snapshot>>>,
    trace: Arc<Mutex<IoTrace>>,
}
impl SgTransport for CaptureTransport {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.trace.lock().unwrap().commands.push(cdb.to_vec());
        let mut result = self.inner.execute_in(cdb, buf);
        if cdb.first() == Some(&0x08) && result.as_ref().is_err_and(missing_signature) {
            self.trace.lock().unwrap().missing_reads += 1;
        }
        if cdb.first() == Some(&0x08) && result.as_ref().is_err_and(measured_missing_signature) {
            // A10 also needs a failed variable READ with a zero residual.
            // The model supplies the partial case only (n < transfer_len).
            if self.world.lock().unwrap().tapes[TAPE].torn_read_bytes == Some(buf.len() as u32) {
                if let Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                    ..
                }) = &mut result
                {
                    sense[3..7].fill(0);
                    *bytes_transferred = buf.len() as u32;
                    buf.fill(0);
                }
            }
            self.trace.lock().unwrap().measured_missing_reads += 1;
        }
        result
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        let mut trace = self.trace.lock().unwrap();
        trace.commands.push(cdb.to_vec());
        if trace.eod_succeeded
            && !trace.late_armed
            && cdb.first() == Some(&0x92)
            && cdb.get(4..12) == Some(&[0; 8])
        {
            if let Some(at) = trace.fault_at {
                trace.late_armed = true;
                let mut world = self.world.lock().unwrap();
                let state = world.drive_states.get_mut(&BAY).unwrap();
                state.read_sense_at = Some((at, (3, 0x14, 0)));
                state.space_sense_at = Some((at, (3, 0x14, 0)));
            }
        }
        let result = self.inner.execute_none(cdb);
        if cdb[0] == 0x11 {
            if let Some(c) = trace.truncate_after_probe.take() {
                let mut world = self.world.lock().unwrap();
                let tape = world.tapes.get_mut(TAPE).unwrap();
                tape.records.truncate(c as usize);
                tape.torn_read_bytes = None;
                assert!(tape.missing_eod_sense.is_some());
            }
        }
        if cdb.first() == Some(&0x11) && cdb[1] & 7 == 3 && result.is_ok() {
            trace.eod_succeeded = true;
        }
        if trace.late_armed
            && cdb.first() == Some(&0x11)
            && result.as_ref().is_err_and(missing_signature)
        {
            self.world
                .lock()
                .unwrap()
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .position_unknown = true;
        }
        result
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.trace.lock().unwrap().commands.push(cdb.to_vec());
        let result = self.inner.execute_out(cdb, buf);
        if result.is_ok() && matches!(cdb.first(), Some(0x0a | 0x8a)) {
            let mut capture = self.capture.lock().unwrap();
            if capture.is_none() {
                *capture = Some(Snapshot {
                    world: self.world.lock().unwrap().clone(),
                    disk: disk(&self.root),
                });
            }
        }
        result
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class)
    }
}
#[derive(Debug)]
struct Output {
    code: ExitCode,
    out: String,
    err: String,
    trace: IoTrace,
}
fn run(
    root: &Path,
    world: &SharedVirtualWorld,
    args: &[&str],
    capture: Arc<Mutex<Option<Snapshot>>>,
) -> Output {
    run_with_fault(root, world, args, capture, None)
}
fn run_with_fault(
    root: &Path,
    world: &SharedVirtualWorld,
    args: &[&str],
    capture: Arc<Mutex<Option<Snapshot>>>,
    fault_at: Option<u64>,
) -> Output {
    run_traced(
        root,
        world,
        args,
        capture,
        IoTrace {
            fault_at,
            ..Default::default()
        },
    )
}
fn run_traced(
    root: &Path,
    world: &SharedVirtualWorld,
    args: &[&str],
    capture: Arc<Mutex<Option<Snapshot>>>,
    observations: IoTrace,
) -> Output {
    let trace = Arc::new(Mutex::new(observations));
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = remanence_cli::run_with_standalone_test_io(
        args,
        &root.join("home"),
        &root.join("xdg-state"),
        &root.join("absent-config.toml"),
        &root.join("locks"),
        vec![DeviceAttachment {
            sg_path: DEVICE.into(),
            sysfs_path: "/virtual/plr-sys".into(),
        }],
        |path| {
            assert_eq!(path, Path::new(DEVICE));
            Ok(Box::new(CaptureTransport {
                inner: ModelTransport::new(world.clone(), DeviceRole::Drive { bay: BAY }),
                world: world.clone(),
                root: root.into(),
                capture: capture.clone(),
                trace: trace.clone(),
            }) as Box<dyn SgTransport>)
        },
        &mut out,
        &mut err,
    );
    let trace = trace.lock().unwrap().clone();
    Output {
        trace,
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}
fn command(root: &Path, world: &SharedVirtualWorld, args: &[&str]) -> Output {
    let mut full = vec!["rem", "--allow-untrusted-state-volume", "--json"];
    full.extend_from_slice(args);
    full.extend(["--device", DEVICE, "--allow-device", SERIAL]);
    run(root, world, &full, Arc::new(Mutex::new(None)))
}
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    committed: Snapshot,
    torn: Snapshot,
    fourth_start: u64,
}
impl Fixture {
    fn new() -> Self {
        Self::with_plain_pool(false)
    }
    /// A plain pool leaves a named object, rather than a sidecar, in the stretch.
    fn with_plain_pool(plain: bool) -> Self {
        Self::with_prefix(plain, |_| {})
    }

    fn with_prefix(plain: bool, mut save_prefix: impl FnMut(&Path)) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let mut world = VirtualWorld::single_drive("PLR-LIB", BAY, SERIAL, 0x400, 0);
        world.put_tape_in_drive(BAY, TAPE, None, VirtualTape::empty(1 << 30, 262144));
        let world = Arc::new(Mutex::new(world));
        let mut init = vec!["tape", "init", "--label", TAPE, "--generation", "L9"];
        if plain {
            let output = run(
                &root,
                &world,
                &[
                    "rem",
                    "--allow-untrusted-state-volume",
                    "--json",
                    "pool",
                    "new",
                    "plain",
                    "--scheme",
                    "none",
                ],
                Arc::new(Mutex::new(None)),
            );
            assert_eq!(output.code, ExitCode::SUCCESS, "{output:?}");
            init.extend(["--pool", "plain"]);
        }
        let output = command(&root, &world, &init);
        assert_eq!(output.code, ExitCode::SUCCESS, "init: {output:?}");
        for n in 0..3 {
            if n == 1 {
                save_prefix(&root);
            }
            let path = root.join(format!("file-{n}.txt"));
            std::fs::write(&path, format!("committed file {n}: distinct bytes\n")).unwrap();
            let output = command(&root, &world, &["put", path.to_str().unwrap()]);
            assert_eq!(output.code, ExitCode::SUCCESS, "commit {n}: {output:?}");
        }
        let committed = Snapshot {
            world: world.lock().unwrap().clone(),
            disk: disk(&root),
        };
        let fourth_start = committed.world.tapes[TAPE].records.len() as u64;
        let path = root.join("file-3.txt");
        std::fs::write(&path, b"uncommitted fourth payload\n").unwrap();
        let capture = Arc::new(Mutex::new(None));
        let output = run(
            &root,
            &world,
            &[
                "rem",
                "--allow-untrusted-state-volume",
                "--json",
                "put",
                path.to_str().unwrap(),
                "--device",
                DEVICE,
                "--allow-device",
                SERIAL,
            ],
            capture.clone(),
        );
        assert_eq!(output.code, ExitCode::SUCCESS, "capture fourth: {output:?}");
        let torn = capture
            .lock()
            .unwrap()
            .take()
            .expect("fourth data WRITE captured");
        assert!(torn.world.tapes[TAPE].records.len() as u64 > fourth_start);
        assert!(torn.world.tapes[TAPE].durable_frontier <= fourth_start as usize);
        Self {
            _temp: temp,
            root,
            committed,
            torn,
            fourth_start,
        }
    }
    fn reset(&self, torn: bool, missing: bool) -> SharedVirtualWorld {
        self.reset_snapshot(if torn { &self.torn } else { &self.committed }, missing)
    }
    fn reset_snapshot(&self, snapshot: &Snapshot, missing: bool) -> SharedVirtualWorld {
        self.reset_snapshot_profile(snapshot, missing, DriveProfile::Generic)
    }
    /// Set the profile before the cut; the measured drive has no reset attention.
    fn reset_measured(&self, torn: bool) -> SharedVirtualWorld {
        self.reset_snapshot_profile(
            if torn { &self.torn } else { &self.committed },
            true,
            DriveProfile::MeasuredHpLto6,
        )
    }
    fn reset_snapshot_profile(
        &self,
        snapshot: &Snapshot,
        missing: bool,
        profile: DriveProfile,
    ) -> SharedVirtualWorld {
        for entry in std::fs::read_dir(&self.root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap()
            } else {
                std::fs::remove_file(path).unwrap()
            }
        }
        for (path, data) in &snapshot.disk {
            let path = self.root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        let mut world = snapshot.world.clone();
        world.drive_states.get_mut(&BAY).unwrap().profile = profile;
        let keep = world.tapes[TAPE].records.len();
        assert!(keep >= world.tapes[TAPE].durable_frontier);
        if missing {
            world.power_cut_during_write(BAY, keep).unwrap()
        } else {
            world.power_cut(BAY, keep).unwrap()
        }
        let world = Arc::new(Mutex::new(world));
        let mut drive = DriveHandle::open_standalone_with_transport(
            Path::new(DEVICE),
            Box::new(ModelTransport::new(
                world.clone(),
                DeviceRole::Drive { bay: BAY },
            )),
            &StaticAllowlist::new([SERIAL]),
        )
        .unwrap();
        if profile == DriveProfile::Generic {
            assert!(drive.test_unit_ready().is_err());
        }
        drive.test_unit_ready().unwrap();
        drive.locate(0).unwrap();
        if profile == DriveProfile::MeasuredHpLto6 {
            let world = world.lock().unwrap();
            assert_eq!(
                world.tapes[TAPE].records,
                snapshot.world.tapes[TAPE].records
            );
            assert_eq!(world.tapes[TAPE].durable_frontier, keep);
            assert_eq!(world.tapes[TAPE].short_erased_end, None);
            assert_eq!(world.tapes[TAPE].missing_eod_sense, Some((3, 0x14, 0)));
            assert!(!world.drive_states[&BAY].reset_unit_attention);
            assert!(!world.drive_states[&BAY].position_unknown);
        }
        world.lock().unwrap().command_log.clear();
        world
    }
}
#[test]
fn marked_goldens() {
    let f = Fixture::new();
    println!("independent fourth_start={}", f.fourth_start);
    for torn in [false, true] {
        for args in [
            vec!["tape", "identify"],
            vec!["tape", "restore", "--list"],
            vec!["tape", "restore", "--scan", "--list"],
        ] {
            let world = f.reset(torn, false);
            let output = command(&f.root, &world, &args);
            println!(
                "marked torn={torn} args={args:?} stdout={} stderr={}",
                output.out, output.err
            );
            assert_eq!(output.code, ExitCode::SUCCESS, "marked golden: {output:?}");
        }
        for scan in [false, true] {
            let world = f.reset(torn, false);
            let out = f.root.join("restore-out");
            let mut args = vec!["tape", "restore", "--out", out.to_str().unwrap()];
            if scan {
                args.push("--scan");
            }
            let output = command(&f.root, &world, &args);
            println!(
                "marked extraction torn={torn} scan={scan} stdout={} stderr={}",
                output.out, output.err
            );
            assert_eq!(
                output.code,
                if torn {
                    ExitCode::from(1)
                } else {
                    ExitCode::SUCCESS
                },
                "marked extraction: {output:?}"
            );
            for n in 0..3 {
                assert_eq!(
                    std::fs::read(
                        out.join(format!("candidate-{}", n + 1))
                            .join(format!("file-{n}.txt"))
                    )
                    .unwrap(),
                    format!("committed file {n}: distinct bytes\n").as_bytes()
                );
            }
            assert!(!out.join("candidate-4/file-3.txt").exists());
        }
    }
}

fn envelope(output: &Output) -> serde_json::Value {
    serde_json::from_str(
        output
            .out
            .lines()
            .rev()
            .find(|line| line.starts_with('{'))
            .expect("JSON envelope"),
    )
    .unwrap()
}
fn report(output: &Output) -> serde_json::Value {
    let value = envelope(output);
    if value["ok"] == true {
        value["result"].clone()
    } else {
        serde_json::from_str(
            value["error"]
                .as_str()
                .unwrap()
                .strip_prefix("restore incomplete: ")
                .expect("extraction reached incomplete report"),
        )
        .unwrap()
    }
}
fn assert_files(root: &Path) {
    for n in 0..3 {
        assert_eq!(
            std::fs::read(
                root.join(format!("candidate-{}", n + 1))
                    .join(format!("file-{n}.txt"))
            )
            .unwrap(),
            format!("committed file {n}: distinct bytes\n").as_bytes()
        );
    }
    assert!(!root.join("candidate-4/file-3.txt").exists());
}
fn assert_mark(report: &serde_json::Value, position: u64) {
    assert_eq!(report["end_of_data_mark"], "not_found");
    assert_eq!(
        report["unresolved_from"],
        serde_json::json!({"partition":0,"lba":position.to_string()}),
        "report preserves independently captured unresolved position"
    );
}
/// Reject every media-writing opcode, including ERASE, in refusal evidence.
fn trace_has_no_writes(trace: &IoTrace) -> bool {
    !trace
        .commands
        .iter()
        .any(|c| matches!(c.first(), Some(0x0a | 0x8a | 0x10 | 0x80 | 0x19)))
}
fn no_write(output: &Output) {
    assert!(
        trace_has_no_writes(&output.trace),
        "new put refused before WRITE/WFM/ERASE: {} {}",
        output.out,
        output.err
    );
}

#[test]
fn no_write_predicate_rejects_erase_trace() {
    let trace = IoTrace {
        commands: vec![vec![0x19]],
        ..Default::default()
    };
    assert!(!trace_has_no_writes(&trace), "ERASE is a media write");
}
fn config(root: &Path) -> PathBuf {
    root.join("xdg-state/rem/config.toml")
}
fn index(root: &Path) -> remanence_state::CatalogIndex {
    let cfg = remanence_state::load_config(config(root)).unwrap();
    remanence_state::projector::open(cfg.index.sqlite_path)
        .unwrap()
        .write_handle()
}

#[test]
fn missing_mark_identify_succeeds() {
    let f = Fixture::new();
    for torn in [false, true] {
        let world = f.reset(torn, true);
        let output = command(&f.root, &world, &["tape", "identify"]);
        assert_eq!(
            output.code,
            ExitCode::SUCCESS,
            "identify succeeds: {} {}",
            output.out,
            output.err
        );
        let value = envelope(&output);
        assert_eq!(value["ok"], true);
        let result = &value["result"];
        assert_eq!(result["status"], "end_of_data_not_found");
        assert_eq!(result["end_of_data_mark"], "not_found");
        assert_eq!(result["finalized"], false);
        assert_eq!(result["object_count"], 3);
        assert_eq!(result["bytes"], 2359296);
        assert_eq!(result["inventory_source"], "catalog");
        for warning in [
            "drive reports no end-of-data mark",
            "power loss during writing can cause this",
            "committed files remain readable",
            "rem tape restore --scan --list",
            "not the actual end",
        ] {
            assert!(output.err.contains(warning), "{output:?}");
        }
        let world = f.reset(torn, true);
        let human = run(
            &f.root,
            &world,
            &[
                "rem",
                "--allow-untrusted-state-volume",
                "tape",
                "identify",
                "--device",
                DEVICE,
                "--allow-device",
                SERIAL,
            ],
            Arc::new(Mutex::new(None)),
        );
        assert_eq!(human.code, ExitCode::SUCCESS);
        assert!(human.err.contains("drive reports no end-of-data mark"));
        assert!(human.out.contains("end_of_data_not_found"));
    }
}

#[test]
fn missing_mark_scan_restore_produces_report() {
    let f = Fixture::new();
    for torn in [false, true] {
        for scan in [false, true] {
            let world = f.reset(torn, true);
            let mut args = vec!["tape", "restore", "--list"];
            if scan {
                args.push("--scan");
            }
            let output = command(&f.root, &world, &args);
            assert_eq!(
                output.code,
                ExitCode::SUCCESS,
                "scan restore produces report: {} {}",
                output.out,
                output.err
            );
            let report = report(&output);
            assert_mark(&report, f.fourth_start);
            assert_eq!(report["terminal_index"], false);
            let rows = report["candidates"].as_array().unwrap();
            assert_eq!(rows.len(), 3 + usize::from(torn));
            for (n, row) in rows.iter().take(3).enumerate() {
                assert_eq!(row["status"], "listed");
                assert_eq!(row["manifest"]["rows"][0]["path"], format!("file-{n}.txt"));
                assert_eq!(row["manifest"]["rows"][0]["size"], 33);
            }
            if torn {
                assert_eq!(rows[3]["status"], "refused");
                assert_eq!(rows[3]["error"],"incomplete candidate; closing filemark could not be established; remaining tape unresolved");
            }
        }
    }
}

#[test]
fn missing_mark_extraction_and_committed_get_keep_bytes() {
    let f = Fixture::new();
    for torn in [false, true] {
        for scan in [false, true] {
            let world = f.reset(torn, true);
            let destination = f.root.join("extracted");
            let mut args = vec!["tape", "restore", "--out", destination.to_str().unwrap()];
            if scan {
                args.push("--scan");
            }
            let output = command(&f.root, &world, &args);
            assert_eq!(
                output.code,
                if torn {
                    ExitCode::from(1)
                } else {
                    ExitCode::SUCCESS
                },
                "{} {}",
                output.out,
                output.err
            );
            assert_mark(&report(&output), f.fourth_start);
            assert_files(&destination);
        }
        for n in 0..3 {
            let world = f.reset(torn, true);
            let destination = f.root.join("get");
            let name = format!("file-{n}.txt");
            let output = command(
                &f.root,
                &world,
                &["get", &name, "--out", destination.to_str().unwrap()],
            );
            assert_eq!(
                output.code,
                ExitCode::SUCCESS,
                "{} {}",
                output.out,
                output.err
            );
            assert_eq!(
                std::fs::read(destination.join(&name)).unwrap(),
                format!("committed file {n}: distinct bytes\n").as_bytes()
            );
        }
    }
}

#[test]
fn new_put_finalize_and_supersede_refuse_missing_mark() {
    let f = Fixture::new();
    for action in ["put", "finalize", "supersede-tail"] {
        let world = f.reset(false, true);
        let catalog = index(&f.root);
        assert!(catalog.list_active_tape_io_fences().unwrap().is_empty());
        assert_eq!(
            catalog
                .get_tape_by_voltag(TAPE)
                .unwrap()
                .unwrap()
                .pool_id
                .as_deref(),
            Some("default")
        );
        drop(catalog);
        assert!(!world.lock().unwrap().tapes[TAPE].write_protected);
        let new = f.root.join("new-request-distinct-content.txt");
        std::fs::write(&new, b"PLR fresh content that is not already stored").unwrap();
        let ack = format!("SUPERSEDE {TAPE}");
        let args = match action {
            "put" => vec!["put", new.to_str().unwrap()],
            "finalize" => vec!["tape", "finalize", "--acknowledge-tape", TAPE],
            _ => vec![
                "tape",
                "supersede-tail",
                "--acknowledge-tape",
                TAPE,
                "--confirm-supersede",
                &ack,
            ],
        };
        let output = command(&f.root, &world, &args);
        assert_eq!(
            output.code,
            ExitCode::from(1),
            "new put refused before WRITE/WFM: {} {}",
            output.out,
            output.err
        );
        no_write(&output);
        for line in output.out.lines().filter(|line| line.starts_with('{')) {
            let item: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_ne!(
                item["event"], "already_stored",
                "fresh content cannot take already_stored shortcut"
            );
            if item["event"] == "summary" {
                assert_eq!(item["already_stored"], 0);
            }
        }
        println!(
            "admission {action}: missing_reads={} output={} stderr={}",
            output.trace.missing_reads, output.out, output.err
        );
        // Put and supersede-tail are refusal-only evidence: identity invalidation
        // refuses first. Finalize reaches the append-suffix guard.
        if action == "put" {
            assert!(
                output
                    .trace
                    .commands
                    .iter()
                    .any(|c| c.first() == Some(&0x08)),
                "read admission reached media"
            );
            assert!(
                output.trace.missing_reads >= 1,
                "put reads the missing mark"
            );
            let summary = output
                .out
                .lines()
                .filter(|line| line.starts_with('{'))
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|item| item["event"] == "summary")
                .expect("put emits its failed-item summary");
            let error = summary["failed"]["error"]
                .as_str()
                .expect("failed put item names its error");
            assert!(
                error.contains("tape identity invalidated"),
                "put refused by identity invalidation: {error}"
            );
        } else {
            let envelope = envelope(&output);
            let error = envelope["error"].as_str().unwrap();
            if action == "finalize" {
                assert!(
                    error.contains("append suffix"),
                    "finalize refused by append suffix: {error}"
                );
            } else {
                assert!(error.contains(&format!("TornTailIneligible: the session ended at LBA {} naming no files after it, as happens after a restore from an older copy of the state; supersede-tail cannot repair it. The tape stays readable and closed for writing. Keep it so, withdraw it with rem tape retire, or start the service from a newer copy of the state directory.", f.fourth_start)), "supersede-tail refuses the empty ended tail: {error}");
            }
        }
    }
}

#[test]
fn standalone_verification_initial_and_post_damage_refuse() {
    let f = Fixture::new();
    for (full, after_damage) in [(false, false), (true, false), (true, true)] {
        let world = f.reset(false, true);
        if after_damage {
            world
                .lock()
                .unwrap()
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .normal_eod_spaces = 1;
        }
        let mut args = vec!["tape", "verify"];
        if full {
            args.push("--full");
        }
        let output = command(&f.root, &world, &args);
        assert_eq!(output.code, ExitCode::from(1));
        no_write(&output);
        let eods: Vec<_> = output
            .trace
            .commands
            .iter()
            .enumerate()
            .filter(|(_, c)| c.first() == Some(&0x11) && c[1] & 7 == 3)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(eods.len(), if after_damage { 2 } else { 1 });
        assert!(
            !output.trace.commands[eods.last().unwrap() + 1..]
                .iter()
                .any(|c| matches!(c.first(), Some(0x92 | 0x2b | 0x08 | 0x11))),
            "no positioning after refused SPACE"
        );
        let error = envelope(&output)["error"].as_str().unwrap().to_owned();
        if full {
            assert!(error.contains("SPACE(EOD)"));
            assert!(
                error.contains("drive reports no end-of-data mark"),
                "diagnostic names missing mark: {error}"
            );
            if after_damage {
                assert!(
                    error.contains("sense=[70, 00, 03, 00, 00, 00, 00, 18, 00, 00, 00, 00, 14, 00"),
                    "post-damage refusal preserves drive sense: {error}"
                );
            }
        } else {
            assert_eq!(
                error,
                "verification failed: no usable terminal index; end_of_data_not_found"
            );
        }
    }
}

#[test]
fn finalized_catalog_override_and_late_prefix_verification() {
    let f = Fixture::new();
    let world = f.reset(false, false);
    let output = command(
        &f.root,
        &world,
        &["tape", "finalize", "--acknowledge-tape", TAPE],
    );
    assert_eq!(
        output.code,
        ExitCode::SUCCESS,
        "finalized fixture: {} {}",
        output.out,
        output.err
    );
    let finalized = Snapshot {
        world: world.lock().unwrap().clone(),
        disk: disk(&f.root),
    };
    let world = f.reset_snapshot(&finalized, true);
    let output = command(&f.root, &world, &["tape", "identify"]);
    assert_eq!(output.code, ExitCode::SUCCESS);
    let v = envelope(&output);
    assert_eq!(v["result"]["finalized"], true);
    assert_eq!(v["result"]["end_of_data_mark"], "not_found");
    assert_eq!(v["result"]["physical_status"], "end_of_data_not_found");
    assert_eq!(v["result"]["object_count"], 3);
    let world = f.reset_snapshot(&finalized, false);
    let output = run_with_fault(
        &f.root,
        &world,
        &[
            "rem",
            "--allow-untrusted-state-volume",
            "--json",
            "tape",
            "verify",
            "--full",
            "--device",
            DEVICE,
            "--allow-device",
            SERIAL,
        ],
        Arc::new(Mutex::new(None)),
        Some(3),
    );
    assert!(
        output.trace.eod_succeeded && output.trace.late_armed,
        "layout selection precedes prefix fault"
    );
    assert_eq!(output.code, ExitCode::from(1));
    let e = envelope(&output)["error"].as_str().unwrap().to_owned();
    assert!(
        e.contains("physical prefix walk failed"),
        "prefix error variant: {e}"
    );
    assert!(
        e.contains("drive reports no end-of-data mark"),
        "diagnostic names missing mark: {e}"
    );
    let world = f.reset_snapshot(&finalized, true);
    let path = f.root.join("fresh-finalized.txt");
    std::fs::write(&path, b"new finalized refusal content").unwrap();
    let output = command(&f.root, &world, &["put", path.to_str().unwrap()]);
    assert_eq!(output.code, ExitCode::from(1));
    no_write(&output);
}

#[test]
fn fenced_rescue_keeps_fence_and_write_refusal() {
    use remanence_state::library_log as lib;
    let f = Fixture::new();
    for cause in [
        lib::FenceCause::PartialBatch,
        lib::FenceCause::NativeLogBehindProjection,
    ] {
        let world = f.reset(false, true);
        let state = remanence_state::StateHandle::open_from_config_file(config(&f.root)).unwrap();
        let tape = state.catalog().get_tape_by_voltag(TAPE).unwrap().unwrap();
        let id = tape.tape_uuid.as_slice().try_into().unwrap();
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
        drop(state);
        let before = index(&f.root).list_active_tape_io_fences().unwrap();
        assert_eq!(before.len(), 1);
        let snapshot = Snapshot {
            world: world.lock().unwrap().clone(),
            disk: disk(&f.root),
        };
        for scan in [false, true] {
            let world = f.reset_snapshot(&snapshot, true);
            let mut args = vec!["tape", "restore", "--list"];
            if scan {
                args.push("--scan");
            }
            let output = command(&f.root, &world, &args);
            let admitted = scan || cause != lib::FenceCause::NativeLogBehindProjection;
            assert_eq!(
                output.code,
                if admitted {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                },
                "rescue admission preserved: {} {}",
                output.out,
                output.err
            );
            if admitted {
                assert_mark(&report(&output), f.fourth_start);
            } else {
                assert!(envelope(&output)["error"]
                    .as_str()
                    .unwrap()
                    .contains("native_log_behind_projection"));
            }
            assert_eq!(
                format!("{:?}", index(&f.root).list_active_tape_io_fences().unwrap()),
                format!("{before:?}")
            );
        }
        let world = f.reset_snapshot(&snapshot, true);
        let fresh = f.root.join("new-fenced-request.txt");
        std::fs::write(&fresh, b"new fenced payload").unwrap();
        let output = command(&f.root, &world, &["put", fresh.to_str().unwrap()]);
        assert_eq!(output.code, ExitCode::from(1));
        no_write(&output);
        assert_eq!(
            format!("{:?}", index(&f.root).list_active_tape_io_fences().unwrap()),
            format!("{before:?}")
        );
    }
}

// Profile copies retain the original conclusions and production CLI funnel.
#[test]
fn measured_missing_mark_identify_succeeds() {
    let f = Fixture::new();
    for torn in [false, true] {
        let world = f.reset_measured(torn);
        let output = command(&f.root, &world, &["tape", "identify"]);
        println!(
            "measured identify torn={torn}; output={output:?}; command_log={:?}",
            world.lock().unwrap().command_log
        );
        assert_eq!(
            output.code,
            ExitCode::SUCCESS,
            "identify succeeds: {} {}",
            output.out,
            output.err
        );
        let value = envelope(&output);
        assert_eq!(value["ok"], true);
        let result = &value["result"];
        assert_eq!(result["status"], "end_of_data_not_found");
        assert_eq!(result["end_of_data_mark"], "not_found");
        assert_eq!(result["finalized"], false);
        assert_eq!(result["object_count"], 3);
        assert_eq!(result["bytes"], 2359296);
        assert_eq!(result["inventory_source"], "catalog");
        for warning in [
            "drive reports no end-of-data mark",
            "power loss during writing can cause this",
            "committed files remain readable",
            "rem tape restore --scan --list",
            "not the actual end",
        ] {
            assert!(output.err.contains(warning), "{output:?}");
        }
        let world = f.reset_measured(torn);
        let human = run(
            &f.root,
            &world,
            &[
                "rem",
                "--allow-untrusted-state-volume",
                "tape",
                "identify",
                "--device",
                DEVICE,
                "--allow-device",
                SERIAL,
            ],
            Arc::new(Mutex::new(None)),
        );
        assert_eq!(human.code, ExitCode::SUCCESS);
        assert!(human.err.contains("drive reports no end-of-data mark"));
        assert!(human.out.contains("end_of_data_not_found"));
    }
}

#[test]
fn measured_missing_mark_scan_restore_produces_report() {
    let f = Fixture::new();
    for torn in [false, true] {
        for scan in [false, true] {
            let world = f.reset_measured(torn);
            let mut args = vec!["tape", "restore", "--list"];
            if scan {
                args.push("--scan");
            }
            let output = command(&f.root, &world, &args);
            println!(
                "measured command args={args:?}; output={output:?}; command_log={:?}",
                world.lock().unwrap().command_log
            );
            assert_eq!(
                output.code,
                ExitCode::SUCCESS,
                "scan restore produces report: {} {}",
                output.out,
                output.err
            );
            let report = report(&output);
            assert_mark(&report, f.fourth_start);
            assert_eq!(report["terminal_index"], false);
            let rows = report["candidates"].as_array().unwrap();
            assert_eq!(rows.len(), 3 + usize::from(torn));
            for (n, row) in rows.iter().take(3).enumerate() {
                assert_eq!(row["status"], "listed");
                assert_eq!(row["manifest"]["rows"][0]["path"], format!("file-{n}.txt"));
                assert_eq!(row["manifest"]["rows"][0]["size"], 33);
            }
            if torn {
                assert_eq!(rows[3]["status"], "refused");
                assert_eq!(rows[3]["error"],"incomplete candidate; closing filemark could not be established; remaining tape unresolved");
            }
        }
    }
}

#[test]
fn measured_new_put_finalize_and_supersede_refuse_missing_mark() {
    let f = Fixture::new();
    for action in ["put", "finalize", "supersede-tail"] {
        let world = f.reset_measured(false);
        let catalog = index(&f.root);
        assert!(catalog.list_active_tape_io_fences().unwrap().is_empty());
        assert_eq!(
            catalog
                .get_tape_by_voltag(TAPE)
                .unwrap()
                .unwrap()
                .pool_id
                .as_deref(),
            Some("default")
        );
        drop(catalog);
        assert!(!world.lock().unwrap().tapes[TAPE].write_protected);
        let new = f.root.join("new-request-distinct-content.txt");
        std::fs::write(&new, b"PLR fresh content that is not already stored").unwrap();
        let ack = format!("SUPERSEDE {TAPE}");
        let args = match action {
            "put" => vec!["put", new.to_str().unwrap()],
            "finalize" => vec!["tape", "finalize", "--acknowledge-tape", TAPE],
            _ => vec![
                "tape",
                "supersede-tail",
                "--acknowledge-tape",
                TAPE,
                "--confirm-supersede",
                &ack,
            ],
        };
        let output = command(&f.root, &world, &args);
        println!(
            "measured command args={args:?}; output={output:?}; command_log={:?}",
            world.lock().unwrap().command_log
        );
        assert_eq!(
            output.code,
            ExitCode::from(1),
            "new put refused before WRITE/WFM: {} {}",
            output.out,
            output.err
        );
        no_write(&output);
        for line in output.out.lines().filter(|line| line.starts_with('{')) {
            let item: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_ne!(
                item["event"], "already_stored",
                "fresh content cannot take already_stored shortcut"
            );
            if item["event"] == "summary" {
                assert_eq!(item["already_stored"], 0);
            }
        }
        println!(
            "admission {action}: missing_reads={} output={} stderr={}",
            output.trace.measured_missing_reads, output.out, output.err
        );
        // Put and supersede-tail are refusal-only evidence: identity invalidation
        // refuses first. Finalize reaches the append-suffix guard.
        if action == "put" {
            assert!(
                output
                    .trace
                    .commands
                    .iter()
                    .any(|c| c.first() == Some(&0x08)),
                "read admission reached media"
            );
            assert!(
                output.trace.measured_missing_reads >= 1,
                "put reads the missing mark"
            );
            let summary = output
                .out
                .lines()
                .filter(|line| line.starts_with('{'))
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|item| item["event"] == "summary")
                .expect("put emits its failed-item summary");
            let error = summary["failed"]["error"]
                .as_str()
                .expect("failed put item names its error");
            assert!(
                error.contains("tape identity invalidated"),
                "put refused by identity invalidation: {error}"
            );
        } else {
            let envelope = envelope(&output);
            let error = envelope["error"].as_str().unwrap();
            if action == "finalize" {
                assert!(
                    error.contains("append suffix"),
                    "finalize refused by append suffix: {error}"
                );
            } else {
                assert!(error.contains(&format!("TornTailIneligible: the session ended at LBA {} naming no files after it, as happens after a restore from an older copy of the state; supersede-tail cannot repair it. The tape stays readable and closed for writing. Keep it so, withdraw it with rem tape retire, or start the service from a newer copy of the state directory.", f.fourth_start)), "supersede-tail refuses the empty ended tail: {error}");
            }
        }
    }
}

#[test]
fn measured_standalone_verification_initial_and_post_damage_refuse() {
    let f = Fixture::new();
    for (full, after_damage) in [(false, false), (true, false), (true, true)] {
        let world = f.reset_measured(false);
        if after_damage {
            world
                .lock()
                .unwrap()
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .normal_eod_spaces = 1;
        }
        let mut args = vec!["tape", "verify"];
        if full {
            args.push("--full");
        }
        let output = command(&f.root, &world, &args);
        println!(
            "measured command args={args:?}; output={output:?}; command_log={:?}",
            world.lock().unwrap().command_log
        );
        assert_eq!(output.code, ExitCode::from(1));
        no_write(&output);
        let eods: Vec<_> = output
            .trace
            .commands
            .iter()
            .enumerate()
            .filter(|(_, c)| c.first() == Some(&0x11) && c[1] & 7 == 3)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(eods.len(), if after_damage { 2 } else { 1 });
        assert!(
            !output.trace.commands[eods.last().unwrap() + 1..]
                .iter()
                .any(|c| matches!(c.first(), Some(0x92 | 0x2b | 0x08 | 0x11))),
            "no positioning after refused SPACE"
        );
        let error = envelope(&output)["error"].as_str().unwrap().to_owned();
        if full {
            assert!(error.contains("SPACE(EOD)"));
            assert!(
                error.contains("drive reports no end-of-data mark"),
                "diagnostic names missing mark: {error}"
            );
            if after_damage {
                assert!(
                    error.contains("sense=[70, 00, 03, 00, 00, 00, 00, 18, 00, 00, 00, 00, 14, 00"),
                    "post-damage refusal preserves drive sense: {error}"
                );
            }
        } else {
            assert_eq!(
                error,
                "verification failed: no usable terminal index; end_of_data_not_found"
            );
        }
    }
}

/// An interrupted fourth put is reported as an inspection, never as a discard.
fn plr2a2b_assert_inspection(
    output: &Output,
    expected_error: &str,
    f: &Fixture,
) -> serde_json::Value {
    let c = f.fourth_start;
    assert_eq!(output.code, ExitCode::from(1), "{output:?}");
    let value = envelope(output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["status"], "inspection_only");
    assert_eq!(value["error"], expected_error);
    let inspection = &value["result"]["inspection"];
    assert_eq!(value["result"]["mark_measured"], true, "{value}");
    assert_eq!(inspection["shape"], "torn_file");
    assert_eq!(inspection["path"], "repair");
    assert_eq!(
        inspection["stretch"],
        serde_json::json!({
            "first_position":c-2,"position_count":2,"files":[{
                "name":"parity_sidecar file 6","condition":"parity","copy_tape":null,"copy_verified_at":null
            }]
        })
    );
    assert_eq!(
        value["result"]["inspection"]["named_files"],
        serde_json::json!([])
    );
    assert_eq!(value["result"]["inspection"].as_object().unwrap().len(), 16);
    assert_eq!(
        inspection.get("rerun"),
        Some(&serde_json::Value::Bool(false))
    );
    assert!(value["result"].get("inspection_error").is_none());
    let cfg = remanence_state::load_config(config(&f.root)).unwrap();
    let id = uuid::Uuid::parse_str(value["result"]["tape_uuid"].as_str().unwrap()).unwrap();
    let snapshot = remanence_state::tape_log::store::Store::open(
        cfg.journal.dir.join("tapes"),
        *id.as_bytes(),
        &cfg.index.sqlite_path,
    )
    .unwrap()
    .snapshot()
    .unwrap();
    let summary = snapshot.summary();
    let sequence = summary.last_closed_sequence;
    let digest = snapshot.record_evidence(sequence).unwrap().unwrap().digest;
    let session = summary.open_session.as_ref().unwrap().session_id;
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    assert_eq!(
        inspection["native_reference"],
        serde_json::json!({
            "sequence":sequence, "record_digest":hex(&digest),
            "binding":{"session_id":hex(&session), "cursor_partition":summary.cursor.partition,"cursor_lba":c}
        })
    );
    assert_eq!(value["result"]["tape_log_sequence"], sequence);
    assert_eq!(summary.cursor.lba, c);
    assert_eq!(
        output
            .trace
            .commands
            .iter()
            .filter(|cmd| cmd[0] == 0x11)
            .count(),
        1
    );

    assert!(!output.out.contains("discarded_object_ids"));
    assert!(!output.err.contains("discarded_object_ids"));
    no_write(output);
    value
}

#[test]
fn plr2a2b_u1_json_inspection() {
    let f = Fixture::new();
    let world = f.reset_measured(true);
    let output = command(
        &f.root,
        &world,
        &["tape", "supersede-tail", "--acknowledge-tape", TAPE],
    );
    let value = plr2a2b_assert_inspection(
        &output,
        "inspection only: nothing was written; supply --confirm-supersede \"SUPERSEDE PLR001L9\"",
        &f,
    );
    let site = value["result"]["inspection"]["site"].as_str().unwrap();
    println!("U1 inspection site={site}");
    assert_eq!(site, "inspection", "{value}");

    // S3 uses the same catalogue identity as the service wire test.
    let world = f.reset_measured(true);
    let cfg = remanence_state::load_config(config(&f.root)).unwrap();
    let conn = rusqlite::Connection::open(cfg.index.sqlite_path).unwrap();
    let updated = conn
        .execute(
            "update tape_files set kind='object', object_id=?1
         where tape_file_number=X'0000000000000006'",
            ["left\nmiddle\u{2028}right"],
        )
        .unwrap();
    assert_eq!(updated, 1);
    drop(conn);
    let output = command(
        &f.root,
        &world,
        &["tape", "supersede-tail", "--acknowledge-tape", TAPE],
    );
    let value = envelope(&output);
    assert_eq!(
        value["result"]["inspection"]["stretch"]["files"][0]["name"],
        "object left\nmiddle\u{2028}right",
        "{value}"
    );
    no_write(&output);
}

#[test]
fn plr2a2b_u2_json_inspection_refuses_confirmation() {
    let f = Fixture::new();
    let world = f.reset_measured(true);
    let output = command(
        &f.root,
        &world,
        &[
            "tape",
            "supersede-tail",
            "--acknowledge-tape",
            TAPE,
            "--confirm-supersede",
            "SUPERSEDE PLR001L9",
        ],
    );
    plr2a2b_assert_inspection(
        &output,
        "inspection only: nothing was written; supply --restored-state no or yes",
        &f,
    );
}

#[test]
fn plr2a2b_u3_human_inspection() {
    let f = Fixture::new();
    let world = f.reset_measured(true);
    let state = remanence_state::StateHandle::open_from_config_file(config(&f.root)).unwrap();
    let tape = state.catalog().get_tape_by_voltag(TAPE).unwrap().unwrap();
    let uuid = uuid::Uuid::from_slice(&tape.tape_uuid).unwrap();
    drop(state);
    let output = run(
        &f.root,
        &world,
        &[
            "rem",
            "--allow-untrusted-state-volume",
            "tape",
            "supersede-tail",
            "--acknowledge-tape",
            TAPE,
            "--device",
            DEVICE,
            "--allow-device",
            SERIAL,
        ],
        Arc::new(Mutex::new(None)),
    );
    assert_eq!(output.code, ExitCode::from(1), "{output:?}");
    assert_eq!(
        output.out.lines().next().unwrap(),
        format!("Tape {uuid}: inspection only; this command wrote nothing to the tape and discarded nothing.")
    );
    let c = f.fourth_start;
    let lines = output.out.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 18, "{}", output.out);
    let object = lines[5]
        .strip_prefix("Head observed: object ")
        .unwrap()
        .strip_suffix('.')
        .unwrap();
    assert!(uuid::Uuid::parse_str(object).is_ok());
    assert_eq!(output.out,format!("Tape {uuid}: inspection only; this command wrote nothing to the tape and discarded nothing.
Site: inspection.
Committed boundary: partition 0, block {c}.
Read at the boundary: one READ at block {c} read a whole block; sense none.
That READ: bytes accounted 262144; bytes the host reported transferred 262144.
Head observed: object {object}.
Files the tape log names after the boundary (from the log, not read from the tape): none.
Shape: a torn file at the boundary.
Saved stretch before the boundary: 2 positions from block {}, all read back.
Files with data in the stretch:
  parity_sidecar file 6: parity data; needs no other copy.
Path a repair would take: repair.
One SPACE probed for the closing filemark and crossed none.
C is the committed boundary at block {c}. The repair will record the end of data again after the filemark at C−1, discarding everything from C onwards.
If an orchestrator wrote this tape, the repair runs on your statement only.
Looking after C on each call, a READ and a SPACE can each take up to 3,600 s. Reload time is unmeasured.
The repair also rewinds and locates the tape several times, 30-77 s each, measured near BOT on one drive.
The final SPACE to end of data can take up to 3,600 s. Allow several hours and do not interrupt the command.\n",c-2));
    assert!(output.out.ends_with('\n'));
    assert_eq!(
        output.err.lines().last().unwrap(),
        "error: inspection only: nothing was written; supply --confirm-supersede \"SUPERSEDE PLR001L9\""
    );
    no_write(&output);
}

#[test]
fn plr2a2b_u4_put_guidance_preserves_suffix_diagnostic() {
    let f = Fixture::new();
    let world = f.reset_measured(true);
    let path = f.root.join("plr2a2b-new-file.txt");
    std::fs::write(&path, b"new put after the interrupted fourth put").unwrap();
    let output = command(&f.root, &world, &["put", path.to_str().unwrap()]);
    assert_eq!(output.code, ExitCode::from(1), "{output:?}");
    let value = envelope(&output);
    let sentence = ". If the drive lost power during a write, `rem tape supersede-tail --acknowledge-tape <label|uuid>`, run with the same drive and state options as this command (such as `--config`, `--device` and `--allow-device`), inspects the tape's suffix at the committed boundary and reports what it finds.";
    let error = value["result"]["summary"]["failed"]["error"]
        .as_str()
        .unwrap();
    let original = error
        .strip_suffix(sentence)
        .expect("marked put carries inspection guidance");
    assert!(original.contains("append suffix at LBA"), "{original}");
    assert!(value["error"].as_str().unwrap().ends_with(sentence));
    no_write(&output);
}

/// An explicitly empty confirmation is still refused on the standalone route.
#[test]
fn plr2a2b_u2b_json_inspection_refuses_empty_confirmation() {
    let f = Fixture::new();
    let world = f.reset_measured(true);
    let output = command(
        &f.root,
        &world,
        &[
            "tape",
            "supersede-tail",
            "--acknowledge-tape",
            TAPE,
            "--confirm-supersede",
            "",
        ],
    );
    plr2a2b_assert_inspection(
        &output,
        "inspection only: nothing was written; supply --confirm-supersede \"SUPERSEDE PLR001L9\"",
        &f,
    );
}

#[test]
fn plr2bw_a10_standalone_read_counts_and_probe() {
    let f = Fixture::new();
    for bytes in [262144, 91484] {
        let world = f.reset_measured(true);
        {
            let mut w = world.lock().unwrap();
            let tape = w.tapes.get_mut(TAPE).unwrap();
            tape.records.truncate(f.fourth_start as usize);
            tape.torn_read_bytes = Some(bytes);
        }
        let output = run(
            &f.root,
            &world,
            &[
                "rem",
                "--allow-untrusted-state-volume",
                "tape",
                "supersede-tail",
                "--acknowledge-tape",
                TAPE,
                "--device",
                DEVICE,
                "--allow-device",
                SERIAL,
            ],
            Arc::new(Mutex::new(None)),
        );
        assert_eq!(output.code, ExitCode::FAILURE, "{output:?}");
        no_write(&output);
        assert!(
            output.out.contains(&format!(
                "READ at block {} failed after accounting for {bytes} bytes; sense 03/11/00.",
                f.fourth_start
            )),
            "{output:?}"
        );
        assert!(output
            .out
            .contains("One SPACE probed for the closing filemark and crossed none."));
        assert!(
            !output.out.contains("part of a block") && !output.out.contains("After that block")
        );
    }
}

#[test]
fn plr2bw_a10_reference() {
    let reference = include_str!("../../../docs/reference-cli.md");
    assert!(reference.contains("One SPACE probed for the closing filemark and crossed none."));
    assert!(reference.contains("failed after accounting for <count> bytes"));
    assert!(reference.contains("An unlabelled copy tape prints its UUID"));
    assert!(reference.contains("only when \x60copy_tape\x60 is null"));
}

#[test]
fn plr2bw_a7_standalone_repair_completes() {
    let f = Fixture::new();
    let world = f.reset_measured(true);
    let output = command(
        &f.root,
        &world,
        &[
            "tape",
            "supersede-tail",
            "--acknowledge-tape",
            TAPE,
            "--confirm-supersede",
            "SUPERSEDE PLR001L9",
            "--restored-state",
            "no",
        ],
    );
    plr2bw_cli_repaired(&output, f.fourth_start);
}

/// Re-run a marked inner test with real process streams and a bounded lifetime.
/// Output files keep pipe capacity from masquerading as a drive-actor deadlock.
fn plr2bw_fr1_child(inner: &str, terminal_stdin: bool) -> (String, String) {
    use std::{
        fs::File,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let output = tempfile::tempdir().unwrap();
    let stdout = output.path().join("stdout");
    let stderr = output.path().join("stderr");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", inner, "--nocapture", "--test-threads=1"])
        .env("PLR2BW_FR1_CHILD", inner)
        .stdout(File::create(&stdout).unwrap())
        .stderr(File::create(&stderr).unwrap());
    let terminal = terminal_stdin.then(plr2bw_fr1_terminal);
    if let Some((_, slave)) = &terminal {
        command.stdin(slave.try_clone().unwrap());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break (status, false);
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            break (child.wait().unwrap(), true);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = std::fs::read_to_string(stdout).unwrap();
    let stderr = std::fs::read_to_string(stderr).unwrap();
    assert!(
        !timed_out,
        "{inner} timed out after 120 s\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        status.success(),
        "{inner}: {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    (stdout, stderr)
}

/// Exercise exactly the live stream arrangement with an actor-thread phase line.
#[test]
fn plr2bw_fr1_live_writers() {
    let (stdout, stderr) = plr2bw_fr1_child("plr2bw_fr1_live_writers_inner", false);
    let result: serde_json::Value = serde_json::from_str(
        stdout
            .lines()
            .find_map(|line| line.find('{').map(|at| &line[at..]))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["status"], "inspection_only");
    assert_eq!(result["ok"], false);
    assert!(
        stderr.contains("Looking after the committed boundary."),
        "{stderr}"
    );
}

#[test]
fn plr2bw_fr1_live_writers_inner() {
    if std::env::var("PLR2BW_FR1_CHILD").as_deref() != Ok("plr2bw_fr1_live_writers_inner") {
        return;
    }
    let f = Fixture::new();
    let world = f.reset_measured(true);
    let trace = Arc::new(Mutex::new(IoTrace::default()));
    let code = remanence_cli::run_with_standalone_test_process_io(
        &[
            "rem",
            "--allow-untrusted-state-volume",
            "--json",
            "tape",
            "supersede-tail",
            "--acknowledge-tape",
            TAPE,
            "--device",
            DEVICE,
            "--allow-device",
            SERIAL,
        ],
        &f.root.join("home"),
        &f.root.join("xdg-state"),
        &f.root.join("absent-config.toml"),
        &f.root.join("locks"),
        vec![DeviceAttachment {
            sg_path: DEVICE.into(),
            sysfs_path: "/virtual/plr-sys".into(),
        }],
        |_| {
            Ok(Box::new(CaptureTransport {
                inner: ModelTransport::new(world.clone(), DeviceRole::Drive { bay: BAY }),
                world: world.clone(),
                root: f.root.clone(),
                capture: Arc::new(Mutex::new(None)),
                trace: trace.clone(),
            }) as Box<dyn SgTransport>)
        },
    );
    assert_eq!(code, ExitCode::FAILURE);
    let trace = trace.lock().unwrap();
    assert_eq!(
        trace.commands.iter().filter(|cmd| cmd[0] == 0x11).count(),
        1
    );
    assert!(!trace
        .commands
        .iter()
        .any(|cmd| matches!(cmd[0], 0x0a | 0x10 | 0x19)));
}

/// Keep an unwritten PTY master alive while the child sees a terminal on stdin.
fn plr2bw_fr1_terminal() -> (std::fs::File, std::fs::File) {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: this opens a new descriptor, transferred to File immediately below.
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    assert!(master >= 0, "{}", std::io::Error::last_os_error());
    // SAFETY: master is a new, owned descriptor.
    let master = unsafe { std::fs::File::from_raw_fd(master) };
    // SAFETY: the live descriptor denotes the PTY master just opened.
    assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
    // SAFETY: same master descriptor; unlockpt prepares its slave for opening.
    assert_eq!(unsafe { libc::unlockpt(master.as_raw_fd()) }, 0);
    let mut name = [0 as libc::c_char; 256];
    // SAFETY: name is a live writable buffer of the supplied length.
    assert_eq!(
        unsafe { libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) },
        0
    );
    // SAFETY: ptsname_r succeeded and terminated the name within the buffer.
    let slave = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    assert!(slave >= 0, "{}", std::io::Error::last_os_error());
    // SAFETY: slave is a new, owned descriptor.
    (master, unsafe { std::fs::File::from_raw_fd(slave) })
}

#[test]
fn plr2bw_fr1_test_input_on_terminal() {
    let (stdout, _) = plr2bw_fr1_child("plr2bw_fr1_test_input_on_terminal_inner", true);
    assert!(stdout.contains("T5(a) terminal input complete"), "{stdout}");
}

/// The test entry's input policy suppresses prompts even with a terminal stdin.
#[test]
fn plr2bw_fr1_test_input_on_terminal_inner() {
    if std::env::var("PLR2BW_FR1_CHILD").as_deref() != Ok("plr2bw_fr1_test_input_on_terminal_inner")
    {
        return;
    }
    use std::io::IsTerminal;
    assert!(std::io::stdin().is_terminal());
    let f = Fixture::new();
    let world = f.reset_measured(true);
    let output = command(
        &f.root,
        &world,
        &["tape", "supersede-tail", "--acknowledge-tape", TAPE],
    );
    plr2a2b_assert_inspection(
        &output,
        "inspection only: nothing was written; supply --confirm-supersede \"SUPERSEDE PLR001L9\"",
        &f,
    );
    println!("T5(a) terminal input complete");
}

/// A bare original id reaches the repair; omitting it sends only the preview.
#[test]
fn plr2bw_fr1_original_held_statement() {
    let f = Fixture::with_plain_pool(true);
    let args = [
        "tape",
        "supersede-tail",
        "--acknowledge-tape",
        TAPE,
        "--confirm-supersede",
        "SUPERSEDE PLR001L9",
        "--restored-state",
        "no",
    ];
    let world = f.reset_measured(true);
    let output = command(&f.root, &world, &args);
    no_write(&output);
    assert_eq!(output.code, ExitCode::FAILURE, "{output:?}");
    let value = envelope(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["status"], "inspection_only");
    let error = value["error"].as_str().unwrap();
    assert!(
        error.starts_with("inspection only: nothing was written; "),
        "{value}"
    );
    assert!(error.contains("--original-held"), "{value}");
    let inspection = &value["result"]["inspection"];
    assert_eq!(inspection["path"], "repair");
    let files = inspection["stretch"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["condition"], "statement_needed");
    let id = files[0]["name"]
        .as_str()
        .unwrap()
        .strip_prefix("object ")
        .unwrap();
    assert_eq!(
        output
            .trace
            .commands
            .iter()
            .filter(|cmd| cmd[0] == 0x11)
            .count(),
        1
    );
    let world = f.reset_measured(true);
    let mut args = args.to_vec();
    args.extend(["--original-held", id]);
    let output = command(&f.root, &world, &args);
    plr2bw_cli_repaired(&output, f.fourth_start);
}

fn plr2bw_cli_repaired(output: &Output, c: u64) {
    assert_eq!(output.code, ExitCode::SUCCESS, "{output:?}");
    let value = envelope(output);
    assert_eq!(value["ok"], true);
    let result = &value["result"];
    assert_eq!(result["repaired"], true);
    assert_eq!(result["inspection"]["cursor_lba"], c);
    assert_eq!(result["inspection"]["path"], "repair");
    assert_eq!(
        result["tape_log_sequence"],
        result["inspection"]["native_reference"]["sequence"]
    );
    assert_eq!(
        output
            .trace
            .commands
            .iter()
            .filter(|cmd| cmd[0] == 0x11)
            .count(),
        3
    );
    let writes = output
        .trace
        .commands
        .iter()
        .filter(|cmd| matches!(cmd[0], 0x0a | 0x8a | 0x10 | 0x80 | 0x19))
        .map(Vec::as_slice)
        .collect::<Vec<_>>();
    assert_eq!(writes, [[0x10, 0, 0, 0, 1, 0]]);
}

#[test]
fn plr2bw_c2_shape_change_and_fresh_put() {
    let f = Fixture::new();
    let world = f.reset_measured(true);
    let output = run_traced(
        &f.root,
        &world,
        &[
            "rem",
            "--allow-untrusted-state-volume",
            "tape",
            "supersede-tail",
            "--acknowledge-tape",
            TAPE,
            "--confirm-supersede",
            "SUPERSEDE PLR001L9",
            "--restored-state",
            "no",
            "--device",
            DEVICE,
            "--allow-device",
            SERIAL,
        ],
        Arc::new(Mutex::new(None)),
        IoTrace {
            truncate_after_probe: Some(f.fourth_start),
            ..Default::default()
        },
    );
    assert_eq!(output.code, ExitCode::SUCCESS, "{output:?}");
    assert!(output.out.contains("Tape tail repaired. Append is available. The shape changed from a torn file to nothing readable at the boundary."),"{output:?}");
    assert_eq!(
        output
            .trace
            .commands
            .iter()
            .filter(|cmd| cmd[0] == 0x10)
            .map(Vec::as_slice)
            .collect::<Vec<_>>(),
        [[0x10, 0, 0, 0, 1, 0]]
    );
    let file = f.root.join("after-repair.txt");
    std::fs::write(&file, b"new payload on a fresh mount").unwrap();
    let next = command(&f.root, &world, &["put", file.to_str().unwrap()]);
    assert_eq!(next.code, ExitCode::SUCCESS, "{next:?}");
    assert!(next
        .trace
        .commands
        .iter()
        .any(|cmd| matches!(cmd[0], 0x0a | 0x8a)));
}

/// Plant a pre-acknowledgement interruption on the fixture's committed prefix.
fn plr2br_whole_end(f: &Fixture, world: &SharedVirtualWorld) {
    use remanence_chaos::model::Record;
    use remanence_state::library_log::{self as lib, DiagnosticEntry as E, DiagnosticValue as V};
    use sha2::{Digest, Sha256};
    let c = f.fourth_start;
    let digest = {
        let mut w = world.lock().unwrap();
        let tape = w.tapes.get_mut(TAPE).unwrap();
        tape.records.truncate(c as usize);
        tape.missing_eod_sense = None;
        let [Record::Block(block), Record::Filemark] = &tape.records[c as usize - 2..] else {
            panic!()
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
    let state = remanence_state::StateHandle::open_from_config_file(config(&f.root)).unwrap();
    let tape = state.catalog().get_tape_by_voltag(TAPE).unwrap().unwrap();
    let id = tape.tape_uuid.as_slice().try_into().unwrap();
    let snapshot = remanence_state::tape_log::store::Store::open(
        state.paths().journal_dir.join("tapes"),
        id,
        &state.paths().sqlite_path,
    )
    .unwrap()
    .snapshot()
    .unwrap();
    let summary = snapshot.summary();
    assert_eq!(summary.cursor.lba, c);
    let session = summary.open_session.as_ref().unwrap().session_id;
    let rt = state.library_runtime();
    let identity = rt.tape_state(id).unwrap().tape;
    rt.append(|a, v| {
        a.fence_raised(
            lib::FenceRaised {
                kind: lib::FenceKind::Write,
                scope: lib::FenceScope::Tape(identity),
                cause: lib::FenceCause::AppendAdmissionRefused,
                at: None,
                evidence: None,
                operation: None,
                detail: lib::Bounded(vec![
                    E("boundary_lba".into(), V::Unsigned(c)),
                    E("boundary_partition".into(), V::Unsigned(0)),
                    E("kind".into(), V::Text("repair".into())),
                    E("session_id".into(), V::Bytes(lib::Blob(session.to_vec()))),
                    E(
                        "stretch_digest".into(),
                        V::Bytes(lib::Blob(digest.to_vec())),
                    ),
                    E("stretch_first_position".into(), V::Unsigned(c - 2)),
                    E("stretch_position_count".into(), V::Unsigned(2)),
                ]),
            },
            lib::AuditActor::System,
            lib::SourceLayer::Layer5,
            v,
        )
    })
    .unwrap();
}

#[test]
fn plr2br_t8_standalone_reruns() {
    // Capture the phase callback's real stderr in addition to the test IO buffers.
    if std::env::var_os("PLR2BR_EOD_CHILD").is_none() {
        let captured = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "plr2br_t8_standalone_reruns", "--nocapture"])
            .env("PLR2BR_EOD_CHILD", "1")
            .output()
            .unwrap();
        let err = String::from_utf8(captured.stderr).unwrap();
        assert!(captured.status.success(), "{err}");
        let eod = err.split_once("PLR2BR measured EOD").unwrap().1;
        for claim in [
            "was not measured",
            "SPACE probed",
            "Reload time",
            "30-77 s",
            "final SPACE",
        ] {
            assert!(!eod.contains(claim), "{eod}");
        }
        return;
    }
    let f = Fixture::new();
    for whole in [false, true] {
        let world = f.reset_measured(true);
        let mut args = vec!["tape", "supersede-tail", "--acknowledge-tape", TAPE];
        let phrase = ["--confirm-supersede", "SUPERSEDE PLR001L9"];
        let state = ["--restored-state", "no"];
        if whole {
            plr2br_whole_end(&f, &world);
        } else {
            world
                .lock()
                .unwrap()
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .rewrite_fault = Some(remanence_chaos::model::RewriteFault::CutAfterBoth);
            let mut first = args.clone();
            first.extend(phrase);
            first.extend(state);
            let cut = command(&f.root, &world, &first);
            assert_eq!(cut.code, ExitCode::FAILURE);
            assert!(cut.out.contains("TornTailRepairFailed"), "{cut:?}");
            assert_eq!(
                cut.trace.commands.iter().filter(|c| c[0] == 0x10).count(),
                1
            );
            args.extend(phrase);
        }
        eprintln!("PLR2BR measured EOD");
        let decline = command(&f.root, &world, &args);
        no_write(&decline);
        let json = envelope(&decline);
        assert_eq!(json["status"], "inspection_only", "{json}");
        assert_eq!(json["result"]["inspection"]["rerun"], true);
        assert_eq!(
            json["result"].get("mark_measured"),
            Some(&serde_json::Value::Bool(false))
        );
        assert_eq!(
            json["result"]["inspection"]["path"],
            if whole { "whole_end" } else { "completion" }
        );
        let mut human = vec![
            "rem",
            "--allow-untrusted-state-volume",
            "--device",
            DEVICE,
            "--allow-device",
            SERIAL,
        ];
        human.extend(args);
        for proceed in [false, true] {
            if proceed {
                human.extend(if whole { phrase } else { state });
            }
            let output = run(&f.root, &world, &human, Arc::new(Mutex::new(None)));
            no_write(&output);
            let out = &output.out;
            assert_eq!(
                out.matches("inspection only;").count(),
                1,
                "single preview {output:?}"
            );
            assert!(out.contains(if whole {
                "This is a rerun of an interrupted repair. It will take the whole-end path."
            } else {
                "This is a rerun of an interrupted repair. It will take the completion path."
            }));
            assert!(out.contains("The READ measured end of data at the committed boundary."));
            for stream in [out, &output.err] {
                for claim in [
                    "was not measured",
                    "SPACE probed",
                    "Reload time",
                    "30-77 s",
                    "final SPACE",
                ] {
                    assert!(!stream.contains(claim), "{stream}");
                }
            }
            if proceed {
                let success = if whole {
                    "Tape tail superseded. Append is available."
                } else {
                    "Tape tail repaired. Append is available."
                };
                assert_eq!(
                    out.matches(success).count(),
                    1,
                    "missing {success}: {output:?}"
                );
                assert_eq!(output.code, ExitCode::SUCCESS, "{output:?}");
                assert!(!out.contains("discarded_object_ids"));
            } else {
                assert_eq!(output.code, ExitCode::FAILURE);
                assert!(
                    output.err.contains(if whole {
                        "--confirm-supersede"
                    } else {
                        "--restored-state"
                    }),
                    "{output:?}"
                );
                assert_eq!(output.trace.commands, decline.trace.commands);
                let reads = output
                    .trace
                    .commands
                    .iter()
                    .filter(|cmd| {
                        cmd[0] == 0x92
                            && u64::from_be_bytes(cmd[4..12].try_into().unwrap())
                                == f.fourth_start - 2
                    })
                    .count();
                assert_eq!(reads, 1, "decline must not start a second inspection");
                assert!(!index(&f.root)
                    .list_active_tape_io_fences()
                    .unwrap()
                    .is_empty());
            }
        }
        assert!(index(&f.root)
            .list_active_tape_io_fences()
            .unwrap()
            .is_empty());
    }
}

use remanence_api::engine::drive_adapter::repair_fixture;
use remanence_state::StateHandle;
use std::process::Command;

struct Replay {
    fixture: Fixture,
    tape: [u8; 16],
    positions: u64,
}

impl Replay {
    // These are tape-log and catalogue identities only. Retain the measured
    // cut's actual blocks as opaque data. PAX cannot encode these control ids.
    fn new(ids: [&str; 2]) -> Self {
        use remanence_state::{
            authority::{TapeAuthority, TapeAuthorityView, TapeAuthorityWriter},
            tape_log::{store::Store, SessionEndReason},
        };
        let mut prefix = BTreeMap::new();
        let mut f = Fixture::with_prefix(true, |root| prefix = disk(root));
        f.reset_measured(true);
        let cfg = remanence_state::load_config(config(&f.root)).unwrap();
        let tape = index(&f.root)
            .get_tape_by_voltag(TAPE)
            .unwrap()
            .unwrap()
            .tape_uuid
            .try_into()
            .unwrap();
        let logs = cfg.journal.dir.join("tapes");
        let store = || Store::open(&logs, tape, &cfg.index.sqlite_path).unwrap();
        let authority = || TapeAuthority::open(&logs, tape, &cfg.index.sqlite_path).unwrap();
        let mut reports = authority().replay_commits().unwrap();
        assert_eq!(reports.len(), 3);
        let suffix = store()
            .snapshot()
            .unwrap()
            .summary()
            .open_session
            .clone()
            .unwrap();
        assert_eq!(suffix.cursor.lba, f.fourth_start);
        let first = reports[0].cursor.lba;
        let positions = f.fourth_start - first;
        assert!(f.fourth_start > positions + 1);

        // Start from the saved prefix and its own projection floor. Append
        // through the native writer, which derives the plain file row too.
        f.torn.disk = prefix;
        f.reset_measured(true);
        {
            let mut writer = authority().acquire_exclusive().unwrap();
            for (report, id) in reports[1..].iter_mut().zip(ids) {
                let [object] = report.payloads.as_mut_slice() else {
                    panic!("one object per put")
                };
                assert!(object.block_count > 0 && !object.files.is_empty());
                object.object.object_id = id.into();
                object.instance.object_id = id.into();
                object.object_recovery_row.object_id = Some(id.as_bytes().to_vec());
                for member in &mut object.files {
                    member.object_id = id.into();
                }
                let session = report.session_id.unwrap();
                writer
                    .open_session(
                        session,
                        report.committed_at_utc.clone(),
                        suffix.drive.clone(),
                    )
                    .unwrap();
                writer.publish_report(report).unwrap();
                writer
                    .end_session(
                        session,
                        report.committed_at_utc.clone(),
                        SessionEndReason::CleanClose,
                        None,
                        [],
                    )
                    .unwrap();
            }
            writer
                .open_session(suffix.session_id, suffix.opened_at_utc, suffix.drive)
                .unwrap();
        }
        StateHandle::rebuild_projection_from_config_file(config(&f.root)).unwrap();
        {
            let state = StateHandle::open_from_config_file(config(&f.root)).unwrap();
            let snapshot = store().snapshot().unwrap();
            assert_eq!(snapshot.summary().cursor.lba, f.fourth_start);
            assert_eq!(
                snapshot.summary().open_session.as_ref().unwrap().session_id,
                suffix.session_id
            );
            let mut native = Vec::new();
            snapshot
                .visit_file_rows(|row| {
                    if row.physical_start_hint.unwrap() >= first {
                        let id = row.object_id.clone().unwrap();
                        assert_eq!(
                            row.object_recovery_row
                                .as_ref()
                                .unwrap()
                                .object_id
                                .as_deref(),
                            Some(id.as_bytes())
                        );
                        native.push(id);
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(native, ids);
            let rows = state.catalog().list_tape_files(&tape).unwrap();
            assert_eq!(rows.len(), 4);
            let projected = rows[2..]
                .iter()
                .map(|r| r.object_id.as_deref().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(projected, ids);
            assert_eq!(
                positions,
                rows[2..].iter().map(|r| r.block_count + 1).sum::<u64>()
            );
            for id in ids {
                assert!(state.catalog().get_native_object(id).unwrap().is_some());
                let members = state.catalog().list_native_object_files(id).unwrap();
                assert!(!members.is_empty() && members.iter().all(|m| m.object_id == id));
            }
            eprintln!(
                "Replayed native {native:?} projected {projected:?} C={} positions={positions}",
                f.fourth_start
            );
        }
        f.torn.disk = disk(&f.root);
        // Give the daemon a source slot for dismount without changing the cut.
        let mut library = VirtualWorld::single_drive("PLR-LIB", BAY, SERIAL, 0x400, 1);
        library.put_tape_in_drive(BAY, TAPE, Some(0x400), f.torn.world.tapes[TAPE].clone());
        f.torn.world = library;
        Self {
            fixture: f,
            tape,
            positions,
        }
    }

    fn reset(&self) -> (SharedVirtualWorld, repair_fixture::Fixture) {
        (
            self.fixture.reset_measured(true),
            repair_fixture::Fixture::install(self.tape, self.positions),
        )
    }

    fn transport(
        root: &Path,
        world: &SharedVirtualWorld,
        trace: &Arc<Mutex<IoTrace>>,
    ) -> Box<dyn SgTransport> {
        Box::new(CaptureTransport {
            inner: ModelTransport::new(world.clone(), DeviceRole::Drive { bay: BAY }),
            world: world.clone(),
            root: root.into(),
            capture: Arc::new(Mutex::new(None)),
            trace: trace.clone(),
        })
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct ConsentEvidence {
    status: i32,
    requests: Vec<Option<Vec<String>>>,
    writes: Vec<Vec<u8>>,
    first: u64,
    positions: u64,
}

impl Replay {
    fn evidence(
        &self,
        status: i32,
        fixture: repair_fixture::Fixture,
        trace: &Mutex<IoTrace>,
    ) -> ConsentEvidence {
        let requests = fixture
            .requests()
            .into_iter()
            .map(|r| {
                assert_eq!(r.tape_uuid, self.tape);
                assert_eq!(r.ack_tape_uuid, self.tape);
                assert_eq!(
                    r.confirm_supersede.as_deref(),
                    r.repair.as_ref().map(|_| "SUPERSEDE PLR001L9")
                );
                assert_eq!(r.observed_tape_log_sequence.is_some(), r.repair.is_some());
                r.repair.map(|answer| {
                    assert_eq!(answer.path(), remanence_api::pb::SupersedePath::Repair);
                    answer.originals_held
                })
            })
            .collect();
        let writes = trace
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|cmd| matches!(cmd[0], 0x0a | 0x8a | 0x10 | 0x80 | 0x19))
            .cloned()
            .collect();
        ConsentEvidence {
            status,
            requests,
            writes,
            first: self.fixture.fourth_start - self.positions,
            positions: self.positions,
        }
    }
}

#[derive(Clone, Copy)]
struct Pair {
    raw: [&'static str; 2],
    shown: [&'static str; 2],
}

const PAIRS: [Pair; 4] = [
    Pair {
        raw: ["a?b", "a\nb"],
        shown: [r#""a?b""#, r#""a\u{a}b""#],
    },
    Pair {
        raw: ["a?b", "a\u{2028}b"],
        shown: [r#""a?b""#, r#""a\u{2028}b""#],
    },
    Pair {
        raw: ["a?b", "a\u{2029}b"],
        shown: [r#""a?b""#, r#""a\u{2029}b""#],
    },
    Pair {
        raw: ["a\nb", r"a\u{a}b"],
        shown: [r#""a\u{a}b""#, r#""a\\u{a}b""#],
    },
];

const PHRASE: &str = "Type \"SUPERSEDE PLR001L9\" to confirm this repair. ";
const RESTORED: &str = "Was the state restored from an older copy? (no/yes) ";
fn question(id: &str) -> String {
    format!("Do you hold the original of object {id}? (yes/no) ")
}

struct Transcript {
    out: String,
    err: String,
    exchanges: Vec<(String, String)>,
    status: i32,
}

// Only a complete, flushed question including its final space earns a reply.
// In particular two identical questions necessarily get the same answer.
fn respond(command: &mut Command, pair: Pair, mut both: bool) -> Transcript {
    use std::{
        io::{BufRead, BufReader, IsTerminal, Read, Write},
        process::Stdio,
        time::{Duration, Instant},
    };
    let (mut master, slave) = plr2bw_fr1_terminal();
    assert!(slave.is_terminal());
    let mut child = command
        .stdin(slave)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let output = std::thread::spawn(move || {
        let mut out = String::new();
        stdout.read_to_string(&mut out).unwrap();
        out
    });
    let dialogue = std::thread::spawn(move || {
        let mut err = Vec::new();
        let mut start = 0;
        let mut exchanges = Vec::new();
        while stderr.read_until(b' ', &mut err).unwrap() != 0 {
            let text = std::str::from_utf8(&err[start..]).unwrap();
            // The standalone child resets the same snapshot between calls.
            if text.contains("PLR-ID-BOTH\n") {
                both = true;
            }
            let prompt = text.rsplit('\n').next().unwrap();
            let reply = match prompt {
                PHRASE => "SUPERSEDE PLR001L9",
                RESTORED => "no",
                p if p.starts_with("Do you hold the original of object ")
                    && p.ends_with("? (yes/no) ") =>
                {
                    let held = if both {
                        pair.shown.iter().any(|id| p == question(id))
                    } else {
                        p == question("a?b") || p == question(r#""a?b""#)
                    };
                    if held {
                        "yes"
                    } else {
                        "no"
                    }
                }
                _ => continue,
            };
            exchanges.push((prompt.to_owned(), reply.to_owned()));
            writeln!(master, "{reply}").unwrap();
            start = err.len();
        }
        (String::from_utf8(err).unwrap(), exchanges)
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = output.join().unwrap();
    let (err, exchanges) = dialogue.join().unwrap();
    println!("process={status:?}\nstdout:\n{out}\nstderr:\n{err}\nanswers={exchanges:?}");
    let status = status
        .expect("PTY child timed out after 120 seconds")
        .code()
        .unwrap();
    Transcript {
        out,
        err,
        exchanges,
        status,
    }
}

fn check_consent(
    pair: Pair,
    both: bool,
    json: bool,
    out: &str,
    err: &str,
    exchanges: &[(String, String)],
    evidence: ConsentEvidence,
) {
    println!("observed {evidence:?}");
    let preview = if json { err } else { out };
    assert_eq!(
        preview.matches("Files with data in the stretch:").count(),
        1
    );
    let reason = "no copy on another tape that a repair may rely on; a repair would need your statement about it.";
    let stretch = format!("Saved stretch before the boundary: {} positions from block {}, all read back.\nFiles with data in the stretch:\n",evidence.positions,evidence.first);
    assert_eq!(preview.matches(&stretch).count(), 1);
    let files = preview
        .split_once(&stretch)
        .unwrap()
        .1
        .split_once("Path a repair would take: repair.\n")
        .unwrap()
        .0;
    assert_eq!(files.lines().count(), 2);
    assert!(files
        .lines()
        .all(|l| l.starts_with("  object ") && l.ends_with(reason)));
    assert_eq!(exchanges.len(), 4);
    assert_eq!(exchanges[0], (PHRASE.into(), "SUPERSEDE PLR001L9".into()));
    assert_eq!(exchanges[1], (RESTORED.into(), "no".into()));
    assert_ne!(
        exchanges[2].0, exchanges[3].0,
        "different retained objects asked the identical question"
    );
    let mut expected = String::new();
    let mut missing = String::new();
    for ((id, token), (asked, answer)) in pair.raw.into_iter().zip(pair.shown).zip(&exchanges[2..])
    {
        expected.push_str(&format!("  object {token}: {reason}\n"));
        assert_eq!(asked, &question(token));
        let yes = both || id == "a?b";
        assert_eq!(answer, if yes { "yes" } else { "no" });
        if !yes {
            missing.push_str(&format!(" --original-held {token}"));
        }
    }
    assert_eq!(files, expected);
    if both {
        assert_eq!(evidence.status, 0);
        assert!(out.contains("Tape tail repaired. Append is available."));
        assert_eq!(
            evidence.requests,
            [None, Some(pair.raw.map(String::from).to_vec())]
        );
        assert_eq!(evidence.writes, [[0x10, 0, 0, 0, 1, 0]]);
    } else {
        assert_eq!(evidence.status, 1);
        assert_eq!(evidence.requests, [None]);
        assert!(evidence.writes.is_empty());
        let advice = format!("inspection only: nothing was written; the repair needs your statement that you hold the original of object {}. Copy each object you do not hold off this tape first with rem get <id> --out <DIR>, then run this command again: answer yes on a terminal, or supply{missing} (pass raw ids, without display quoting or escapes)", missing.strip_prefix(" --original-held ").unwrap().replace(" --original-held ", ", object "));
        assert_eq!(
            err.matches("--original-held").count(),
            missing.matches("--original-held").count()
        );
        if json {
            let value: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(
                value["error"],
                "inspection only: nothing was written; supply --original-held a?b"
            );
            assert_eq!(value["ok"], false);
            assert_eq!(value["status"], "inspection_only");
            let inspection = &value["result"]["inspection"];
            assert_eq!(inspection["path"], "repair");
            assert_eq!(inspection["stretch"]["files"], serde_json::json!(pair.raw.map(|id|
                serde_json::json!({"name":format!("object {id}"),"condition":"statement_needed","copy_tape":null,"copy_verified_at":null}))));
            assert!(err.ends_with(&format!("{advice}\n")));
        } else {
            assert!(err.ends_with(&format!("error: {advice}\n")));
        }
    }
}

impl Replay {
    fn standalone(&self, json: bool) -> ConsentEvidence {
        use std::io::IsTerminal;
        assert!(std::io::stdin().is_terminal());
        let root = &self.fixture.root;
        let (world, fixture) = self.reset();
        let trace = Arc::new(Mutex::new(IoTrace::default()));
        let mut args = vec!["rem", "--allow-untrusted-state-volume"];
        if json {
            args.push("--json");
        }
        args.extend([
            "tape",
            "supersede-tail",
            "--acknowledge-tape",
            TAPE,
            "--device",
            DEVICE,
            "--allow-device",
            SERIAL,
        ]);
        let code = remanence_cli::run_with_standalone_test_input(
            &args,
            &root.join("home"),
            &root.join("xdg-state"),
            &root.join("absent-config.toml"),
            &root.join("locks"),
            vec![DeviceAttachment {
                sg_path: DEVICE.into(),
                sysfs_path: "/virtual/plr-sys".into(),
            }],
            |path| {
                assert_eq!(path, Path::new(DEVICE));
                Ok(Self::transport(root, &world, &trace))
            },
            &mut std::io::stdout(),
            &mut std::io::stderr(),
            true,
        );
        let status = if code == ExitCode::SUCCESS {
            0
        } else {
            assert_eq!(code, ExitCode::FAILURE);
            1
        };
        self.evidence(status, fixture, &trace)
    }

    async fn library(&self, pair: Pair, both: bool) {
        use std::time::Duration;
        let (world, fixture) = self.reset();
        let root = &self.fixture.root;
        let handle = StateHandle::open_from_config_file(config(root)).unwrap();
        let mut cfg = handle.config().clone();
        let library = world.lock().unwrap().library_snapshot();
        cfg.libraries = vec![remanence_state::LibraryConfig {
            serial: library.serial.clone(),
            allow_derived_drive_identity: false,
        }];
        cfg.standalone_drives.clear();
        cfg.daemon.append_staging_mode = remanence_state::AppendStagingMode::Serial;
        cfg.daemon.append_ring_bytes = 1024 * 1024;
        cfg.daemon.drive_idle_unload_seconds = 0;
        let spool = root.join("spool");
        std::fs::create_dir_all(&spool).unwrap();
        let trace = Arc::new(Mutex::new(IoTrace::default()));
        let commands = trace.clone();
        let base = root.clone();
        let state = remanence_api::ApiState::with_drive_pool_opener(
            handle.projection_client(),
            &cfg,
            remanence_library::DiscoveryReport {
                libraries: vec![library.clone()],
                unattached_drives: vec![],
                warnings: vec![],
                complete: true,
                incomplete_evidence: vec![],
            },
            StaticAllowlist::new([library.serial.as_str()]),
            spool,
            16 * 1024 * 1024,
            move |library, policy| {
                let (world, commands, base) = (world.clone(), commands.clone(), base.clone());
                library.open_with(policy, move |path| {
                    let role = world.lock().unwrap().role_for_path(path).unwrap();
                    Ok(match role {
                        DeviceRole::Changer => Box::new(ModelTransport::new(world.clone(), role)),
                        DeviceRole::Drive { bay: BAY } => Self::transport(&base, &world, &commands),
                        _ => panic!("unexpected drive"),
                    })
                })
            },
        )
        .unwrap();
        let socket = root.join("daemon.sock");
        let path = socket.clone();
        let (stop, stopped) = tokio::sync::oneshot::channel();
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
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(socket.exists(), "daemon must start");
        let uuid = uuid::Uuid::from_bytes(self.tape).to_string();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rem"));
        command
            .env("REM_TEST_NO_LIVE_SCSI", "1")
            .current_dir(root)
            .args([
                "tape",
                "supersede-tail",
                "--tape-uuid",
                &uuid,
                "--ack-tape-uuid",
                &uuid,
                "--endpoint",
                &format!("unix:{}", socket.display()),
            ]);
        let result = tokio::task::spawn_blocking(move || respond(&mut command, pair, both)).await;
        stop.send(()).unwrap();
        server.await.unwrap();
        drop(handle);
        let t = result.unwrap();
        check_consent(
            pair,
            both,
            false,
            &t.out,
            &t.err,
            &t.exchanges,
            self.evidence(t.status, fixture, &trace),
        );
    }
}

#[test]
fn supersede_replayed_id_consent_pty_library() {
    for pair in PAIRS {
        let replay = Replay::new(pair.raw);
        for both in [false, true] {
            // Drain the daemon's remaining tasks before restoring the same
            // paths. A surviving catalogue client would reuse its connection.
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap()
                .block_on(replay.library(pair, both));
            let cfg = remanence_state::load_config(config(&replay.fixture.root)).unwrap();
            retake_state_lock(&cfg.daemon.state_dir);
        }
    }
}

/// Take the state lock again after the daemon's runtime is dropped. Its actor threads
/// release their runtime owners asynchronously, so wait for them within a bound.
fn retake_state_lock(state_dir: &std::path::Path) {
    let start = std::time::Instant::now();
    let deadline = start + std::time::Duration::from_secs(10);
    loop {
        match remanence_state::StateLockGuard::acquire(state_dir) {
            Ok(lock) => {
                drop(lock);
                return;
            }
            Err(error) if error.is_state_lock_held() && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => panic!(
                "state root still locked {:?} after the daemon was dropped: {error:?}",
                start.elapsed()
            ),
        }
    }
}

#[test]
fn supersede_replayed_id_consent_pty_standalone() {
    const CHILD: &str = "PLR_ID_STANDALONE_CHILD";
    const START: &str = "PLR-ID-BEGIN\n";
    const END: &str = "PLR-ID-END ";
    if let Ok(index) = std::env::var(CHILD) {
        let i = index.parse::<usize>().unwrap();
        let replay = Replay::new(PAIRS[i].raw);
        for (both, json) in [(false, false), (false, true), (true, false)] {
            if json && i != 0 {
                continue;
            }
            if both {
                eprintln!("PLR-ID-BOTH");
            }
            print!("\n{START}");
            eprint!("{START}");
            let evidence = replay.standalone(json);
            println!("{END}{}", serde_json::to_string(&evidence).unwrap());
            eprintln!("{END}");
        }
        println!("PLR-ID-CHILD-COMPLETE");
        return;
    }
    for (i, pair) in PAIRS.into_iter().enumerate() {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "supersede_replayed_id_consent_pty_standalone",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, i.to_string());
        let t = respond(&mut child, pair, false);
        assert_eq!(t.status, 0);
        assert!(t.out.contains("PLR-ID-CHILD-COMPLETE"));
        let mut outputs = t.out.split(START).skip(1);
        let mut errors = t.err.split(START).skip(1);
        let mut exchanges = t.exchanges.chunks(4);
        for (both, json) in [(false, false), (false, true), (true, false)] {
            if json && i != 0 {
                continue;
            }
            let (out, proof) = outputs.next().unwrap().split_once(END).unwrap();
            let err = errors.next().unwrap().split_once(END).unwrap().0;
            let evidence = serde_json::from_str(proof.lines().next().unwrap()).unwrap();
            check_consent(
                pair,
                both,
                json,
                out,
                err,
                exchanges.next().unwrap(),
                evidence,
            );
        }
        assert!(outputs.next().is_none() && errors.next().is_none() && exchanges.next().is_none());
    }
}
