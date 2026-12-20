use super::*;
use b6b_fix_tests::native_records_in;
use remanence_library::{transport::TransferOutcome, LibraryHandle, ScsiError};
use remanence_state::tape_log::{Record as Native, SessionEndReason, TailIdentity};
use std::io::Write as _;

const OVERREPORTED: u8 = 0xfc;
const IMMEDIATE_HARD: u8 = 0xfd;
const SHORT: u8 = 0xfe;
const RESIDUAL: u8 = 0xff;
const OTHER: TapeUuid = [0x12; 16];
const FULL: &str = "Tape DUR001L9 is full. Parity closeout failed. Keep this tape for recovery. Make another writable tape available in pool durability.";

// Script the next WRITE or selected WFM. Lowercase commands are clean.
#[derive(Default, Debug)]
struct Script {
    write: Option<u8>,
    mark: Option<u8>,
    trace: String,
}
type Shared = Arc<Mutex<Script>>;
struct Probe(ModelTransport, Shared);

fn warning(key: u8, bytes_transferred: u32) -> ScsiError {
    let soft = matches!(key, RESIDUAL | OVERREPORTED);
    let mut sense = readiness_fixed_sense(if soft { 0 } else { key }, 0, 0);
    sense[6] = u8::from(key == RESIDUAL);
    if key != OVERREPORTED {
        sense[0] |= 0x80;
    }
    sense[2] |= 0x40;
    ScsiError::CheckCondition {
        sense,
        bytes_transferred,
    }
}
impl SgTransport for Probe {
    fn execute_in(&mut self, c: &[u8], b: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.0.execute_in(c, b)
    }
    fn execute_out(&mut self, c: &[u8], b: &[u8]) -> Result<TransferOutcome, ScsiError> {
        let mut result = self.0.execute_out(c, b);
        if c[0] == 10 {
            let mut s = self.1.lock().unwrap();
            if let Some(k) = s.write.take() {
                result = if k == SHORT {
                    Ok(TransferOutcome::clean(1))
                } else {
                    Err(warning(k, b.len() as u32 + u32::from(k == OVERREPORTED)))
                };
            }
            let cmd = if c[1] & 1 == 1 { 'f' } else { 'w' };
            let clean = result
                .as_ref()
                .is_ok_and(|r| r.bytes_transferred as usize == b.len());
            s.trace
                .push(if clean { cmd } else { cmd.to_ascii_uppercase() });
        }
        result
    }
    fn execute_none(&mut self, c: &[u8]) -> Result<(), ScsiError> {
        self.0.execute_none(c)?;
        if c[0] == 16 {
            let mut s = self.1.lock().unwrap();
            if c[1] & 1 == 1 {
                if s.mark == Some(IMMEDIATE_HARD) {
                    s.mark = None;
                    s.trace.push('D');
                    return Err(warning(13, 0));
                }
                s.trace.push('d');
            } else if let Some(k) = s.mark.take() {
                s.trace.push('B');
                return Err(warning(k, 0));
            } else {
                s.trace.push('b');
            }
        }
        Ok(())
    }
}
fn library(world: Arc<Mutex<VirtualWorld>>, script: &Shared) -> LibraryHandle {
    let model = world.lock().unwrap().library_snapshot();
    let script = script.clone();
    let policy = remanence_library::StaticAllowlist::new([LIBRARY]);
    model
        .open_with(&policy, move |path| {
            let role = world.lock().unwrap().role_for_path(path).unwrap();
            let model = ModelTransport::new(world.clone(), role);
            let probe = Probe(model, script.clone());
            Ok::<Box<dyn SgTransport>, remanence_library::IoErrorKind>(Box::new(probe))
        })
        .unwrap()
}

async fn admit(
    root: &DurabilityRoot,
    mut lib: LibraryHandle,
    bays: u16,
) -> (crate::ApiState, Result<pb::WriteSession, Status>) {
    let mut state = root.api_state();
    let mut cfg = root.config(&lib);
    assert!(cfg.checkpoint_max_bytes > u64::from(BLOCK) * 5);
    let mut p = pool();
    p.watermark_low = 0.92;
    cfg.tape_pools = vec![p.clone()];
    state.pool_configs = Arc::new(HashMap::from([(POOL.into(), p)]));
    state.library_snapshot = Some(library_snapshot_cell(lib.library().clone()));
    let lifecycle = DrivePoolLifecycle::default();
    cfg.lifecycle = Some(lifecycle.clone());
    let keys = (BAY..BAY + bays).map(|b| DriveKey::new(LIBRARY, b));
    cfg.reservations = Arc::new(keys.map(|k| (k, AtomicBool::new(false))).collect());
    let mut drives = HashMap::new();
    for b in BAY..BAY + bays {
        let d = lib.open_drive(b, &cfg.policy).unwrap();
        drives.insert(
            DriveKey::new(LIBRARY, b),
            spawn_drive_actor(b, d, cfg.clone()),
        );
    }
    let (changer, _rx) = mpsc::channel(2);
    state.drive_pool = Some(DrivePool::new_with_lifecycle(
        HashMap::from([(LIBRARY.into(), changer)]),
        drives,
        cfg.reservations,
        lifecycle,
    ));
    let target = crate::mount::WriteSessionTarget::Pool {
        pool_id: POOL.into(),
    };
    let result = crate::mount::open_write_session(AuditActor::System, &state, target, None).await;
    (state, result)
}

async fn object(parity: bool) {
    use remanence_state::TerminalFinalizationTrigger::HardwareEarlyWarning;
    let root = DurabilityRoot::new(BARCODE, parity);
    let world = model_world(BARCODE, parity);
    let script = Shared::default();
    let (state, session) = admit(&root, library(world.clone(), &script), 1).await;
    let id = Uuid::from_slice(&session.unwrap().session_id).unwrap();
    let pool = state.drive_pool().unwrap();
    let tx = pool.drive_tx(&DriveKey::new(LIBRARY, BAY)).unwrap();
    {
        let mut media = world.lock().unwrap();
        media.tapes.get_mut(BARCODE).unwrap().capacity_bytes = BLOCK.into();
    }
    script.lock().unwrap().trace.clear();
    let source = root.path().join("first");
    let payload = vec![1; BLOCK as usize * 5];
    let outcome = append_actor_test_file_result(&tx, id, source, "first", "first", &payload).await;
    let trace = script.lock().unwrap().trace.clone();
    writeln!(std::io::stderr(), "parity={parity} receipt trace {trace}").unwrap();
    let info = outcome.unwrap().record.append_commit_info.unwrap();
    assert_eq!(info.durability, pb::AppendDurability::Checkpointed as i32);
    assert_eq!(info.sealed_after_write, Some(true));
    assert!(trace.contains("db"));
    if parity {
        assert!(trace.starts_with("WW"))
    } else {
        assert!(trace.starts_with("Fdb"))
    }
    let next = root.path().join("second");
    let second = append_actor_test_file_result(&tx, id, next, "new", "new", b"x").await;
    let error = second.unwrap_err();
    assert!(error.message().contains("SessionSealed"), "{error}");
    state.shutdown_drive_pool().await.unwrap();
    let records = native_records_in(&root.tape_dir());
    let events: String = records
        .iter()
        .filter_map(|r| match r {
            Native::Committed(c) if c.seal_due == Some(HardwareEarlyWarning) => Some('w'),
            Native::FinalizationDecided(p) if p.trigger == HardwareEarlyWarning => Some('d'),
            Native::TerminalPrefix { .. } => Some('p'),
            Native::ComponentWritten { component: 4, .. } => Some('c'),
            Native::Sealed { .. } => Some('s'),
            _ => None,
        })
        .collect();
    writeln!(
        std::io::stderr(),
        "parity={parity} native {events}, {error}"
    )
    .unwrap();
    assert_eq!(events, if parity { "wdpcs" } else { "wdcs" });
    let tape = root.state.write_handle().get_tape(&TAPE).unwrap().unwrap();
    assert_eq!(tape.state, "sealed");
    let s = crate::closeout_obligation::summary(&state, TAPE).unwrap();
    assert!(!s.closeout_due());
}
#[tokio::test]
async fn a1_parity() {
    object(true).await
}
#[tokio::test]
async fn a2_fixed() {
    object(false).await
}

async fn closeout(write: Option<u8>, mark: Option<u8>) -> (DurabilityRoot, String) {
    let root = DurabilityRoot::new(BARCODE, true);
    let script = Shared::default();
    let lib = library(model_world(BARCODE, true), &script);
    let path = root.path().join("log");
    let log = std::fs::File::create(&path).unwrap();
    crate::tests::ensure_log_capture_anchor();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || log.try_clone().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(sub);
    let (tx, id, thread) = root
        .writer(lib, selected(), |cfg, p| {
            cfg.checkpoint_max_objects = 1;
            p.watermark_low = 0.92;
        })
        .await;
    let id = id.unwrap();
    let path = root.path().join("saved");
    let receipt = append_actor_test_file(&tx, id, path, "saved", "saved", b"saved")
        .await
        .record;
    let info = receipt.append_commit_info.unwrap();
    assert_eq!(info.durability, pb::AppendDurability::Checkpointed as i32);
    if write == Some(SHORT) || mark == Some(IMMEDIATE_HARD) {
        // A malformed barcode fails lookup. A NULL barcode is simply absent.
        let sql = if mark == Some(IMMEDIATE_HARD) {
            "update tapes set voltag = X'FF' where tape_uuid = ?1"
        } else {
            "update tapes set voltag = null, voltag_source = null where tape_uuid = ?1"
        };
        rusqlite::Connection::open(&root.state.paths().sqlite_path)
            .unwrap()
            .execute(sql, [TAPE.as_slice()])
            .unwrap();
    }
    *script.lock().unwrap() = Script {
        write,
        mark,
        ..Default::default()
    };
    close_writer(&tx, id, thread).await;
    let trace = script.lock().unwrap().trace.clone();
    writeln!(std::io::stderr(), "post-receipt {write:?}/{mark:?} {trace}").unwrap();
    let index = root.state.write_handle();
    let saved = index
        .get_native_object_by_unique_caller_object_id("saved")
        .unwrap()
        .unwrap();
    let uuid = Uuid::from_slice(&receipt.object_id).unwrap();
    assert_eq!(saved.object_id, uuid.to_string());
    (root, trace)
}

#[tokio::test]
async fn a3_warn_closeout() {
    let (root, trace) = closeout(Some(0), Some(1)).await;
    assert!(trace.starts_with("Ww") && trace.ends_with("dB"), "{trace}");
    let s = crate::closeout_obligation::summary(&root.api_state(), TAPE).unwrap();
    assert_eq!(s.protected, s.total);
    assert_eq!(s.last_session_end.unwrap().tail_file_count, 0);
    assert!(native_records_in(&root.tape_dir())
        .iter()
        .any(|r| matches!(r, Native::ClosedOut(_))));
    let log = std::fs::read_to_string(root.path().join("log")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("WARN") && l.contains(BARCODE) && l.contains("early warning"))
            .count(),
        1,
        "{log}"
    );
}

#[tokio::test]
async fn a5_closeout_failure() {
    let mut messages = vec![];
    let uuid = Uuid::from_bytes(TAPE).to_string();
    for (write, mark) in [
        (Some(13), None),
        (None, Some(13)),
        (Some(SHORT), None),
        (None, Some(IMMEDIATE_HARD)),
    ] {
        let (root, trace) = closeout(write, mark).await;
        let expected = match mark {
            Some(IMMEDIATE_HARD) => 'D',
            Some(_) => 'B',
            None => 'W',
        };
        assert!(trace.ends_with(expected), "{trace}");
        let a =
            TapeAuthority::open(root.tape_dir(), TAPE, &root.state.paths().sqlite_path).unwrap();
        let snap = a.freeze().unwrap();
        let s = snap.tape_summary();
        assert!(s.closeout_due());
        let end = s.last_session_end.as_ref().unwrap();
        assert_eq!(end.reason, SessionEndReason::CloseoutFailed);
        assert_eq!(end.tail_file_count, 1);
        snap.visit_session_tail(&mut |f| {
            assert!(matches!(f.identity, TailIdentity::Sidecar(_)));
            Ok(())
        })
        .unwrap();
        let ops = root.state.write_handle().list_operations().unwrap();
        let failed = ops
            .into_iter()
            .find(|op| op.state == "failed" && op.operation_kind == "tape_closeout")
            .unwrap();
        let message = failed.error_summary.unwrap();
        if mark == Some(IMMEDIATE_HARD) {
            assert_eq!(message, FULL.replace(BARCODE, &uuid));
            let log = std::fs::read_to_string(root.path().join("log")).unwrap();
            assert!(
                log.lines().any(|l| l.contains("ERROR")
                    && l.contains("closeout barcode lookup failed")
                    && l.contains(&uuid)),
                "missing barcode lookup diagnostic for {uuid}"
            );
        } else {
            messages.push(message);
        }
    }
    let short = format!("Tape {} could not finish parity closeout. The drive reported a short write. Keep this tape for recovery.", Uuid::from_bytes(TAPE));
    assert_eq!(messages, [FULL, FULL, &short]);
}

#[tokio::test]
async fn a6_reselect() {
    let mut results = vec![];
    for alternative in [false, true] {
        let label = "ZZZ002L9";
        let root = if alternative {
            DurabilityRoot::with_tapes(&[(TAPE, BARCODE), (OTHER, label)], &[TAPE, OTHER], true)
        } else {
            DurabilityRoot::new(BARCODE, true)
        };
        let world = model_world(BARCODE, true);
        if alternative {
            let mut w = world.lock().unwrap();
            let mut tape = w.tapes[BARCODE].clone();
            let parity = selected().parity_config;
            let boot =
                crate::build_tape_bootstrap(OTHER, BLOCK, parity, "2026-11-03T00:00:00Z", "test");
            let Record::Block(block) = &mut tape.records[0] else {
                unreachable!()
            };
            write_bootstrap_block(&boot, block).unwrap();
            w.drive_serials.insert(BAY + 1, "second".into());
            w.drive_states.insert(BAY + 1, Default::default());
            w.drive_alert_flags.insert(BAY + 1, Default::default());
            w.element_layout.drive_count += 1;
            w.put_tape_in_drive(BAY + 1, label, Some(0x401), tape);
        }
        typed_due_tape(&root, world.clone()).await;
        let script = Shared::default();
        script.lock().unwrap().write = Some(13);
        let (state, result) =
            admit(&root, library(world, &script), 1 + u16::from(alternative)).await;
        assert!(script.lock().unwrap().trace.starts_with('W'));
        assert!(crate::closeout_obligation::summary(&state, TAPE)
            .unwrap()
            .closeout_due());
        results.push(result.map(|s| s.tape_uuid));
        state.shutdown_drive_pool().await.unwrap();
    }
    writeln!(std::io::stderr(), "admission {results:?}").unwrap();
    let error = results[0].as_ref().unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(error.message(), FULL);
    assert_eq!(error.metadata().get("remanence-retry").unwrap(), "operator");
    assert_eq!(results.pop().unwrap().unwrap(), Some(OTHER.to_vec()));
}

#[test]
fn a4_arbitration() {
    use crate::write_owner::session_tail::SessionTail;
    use remanence_library::{MediaDispatchObserver, StaticAllowlist};
    use remanence_state::tape_log::TailFilemark::*;
    let block = vec![0; BLOCK as usize];
    let cdb = remanence_scsi::read_write::build_write_fixed_cdb(1);
    let drive = || {
        let script = Shared::default();
        let mut lib = library(model_world(BARCODE, false), &script);
        let mut d = lib
            .open_drive(BAY, &StaticAllowlist::new([LIBRARY]))
            .unwrap();
        let tail = SessionTail::new(TAPE, BLOCK, 1).unwrap();
        tail.object("test", None).unwrap();
        d.set_media_dispatch_observer(Some(Box::new(tail.clone())));
        (lib, d, tail, script)
    };
    for count in [0, 1] {
        let (_lib, mut d, tail, s) = drive();
        let warn = || s.lock().unwrap().write = Some(0);
        warn();
        d.write_block_batch(&block, BLOCK).unwrap();
        warn();
        d.write_block_batch_pipelined(&block, BLOCK, &cdb).unwrap();
        warn();
        d.write_block(&block).unwrap();
        warn();
        d.write_block_unpositioned(&block).unwrap();
        s.lock().unwrap().mark = Some(1);
        if count == 1 {
            d.write_filemarks_pipelined(1).unwrap();
        } else {
            d.write_filemarks(0).unwrap();
        }
        assert!(!tail.drive_failed());
        let f = tail.files().unwrap().next().unwrap().unwrap();
        assert_eq!(
            (f.known_blocks, f.unknown_blocks, f.synchronized_blocks),
            (4, 0, 4)
        );
        assert_eq!(f.synchronized_filemark, count == 1);
        assert_eq!(f.filemark, if count == 1 { Present } else { Absent });
        d.write_filemarks(0).unwrap();
    }
    for fault in [
        "hard",
        "short",
        "short warning",
        "residual",
        "wrong bytes",
        "wrong cdb",
        "overreported",
        "pipelined overreport",
        "mark",
        "barrier",
    ] {
        let (_lib, mut d, mut tail, s) = drive();
        let mark = matches!(fault, "mark" | "barrier");
        if mark {
            d.write_block(&block).unwrap();
            s.lock().unwrap().mark = Some(13);
            assert!(
                d.write_filemarks(u32::from(fault == "mark"))
                    .unwrap()
                    .end_of_medium
            );
        } else {
            s.lock().unwrap().write = Some(match fault {
                "hard" => 13,
                "short" => SHORT,
                "overreported" | "pipelined overreport" => OVERREPORTED,
                _ => RESIDUAL,
            });
            if matches!(fault, "short" | "short warning") {
                let out = d.write_block(&block).unwrap();
                assert_eq!(out.early_warning, fault == "short warning");
                assert!(!out.end_of_medium);
                assert_eq!(
                    out.bytes_written,
                    if out.early_warning { BLOCK - 1 } else { 1 }
                );
            } else if fault == "pipelined overreport" {
                d.write_block_batch_pipelined(&block, BLOCK, &cdb).unwrap();
            } else {
                d.write_block_batch(&block, BLOCK).unwrap();
            }
        }
        if matches!(fault, "short warning" | "wrong cdb" | "wrong bytes") {
            assert_eq!(tail.pending_dispatch(), Some(1), "{fault}");
        }
        // Each unmatched correction must face fresh evidence because it consumes the slot.
        match fault {
            "hard" => tail.soft_warning_completed(0, &cdb, BLOCK),
            "wrong bytes" => tail.soft_warning_completed(1, &cdb, BLOCK - 1),
            "wrong cdb" => tail.soft_warning_completed(
                1,
                &remanence_scsi::read_write::build_write_fixed_cdb(2),
                BLOCK,
            ),
            _ => tail.soft_warning_completed(99, &cdb, BLOCK),
        }
        assert!(!tail.write_warning(), "{fault}");
        assert!(tail.drive_failed(), "{fault}");
        assert!(d.write_filemarks(0).is_err());
        let f = tail.files().unwrap().next().unwrap().unwrap();
        assert_eq!(
            (f.known_blocks, f.unknown_blocks),
            (mark as u64, (!mark) as u64)
        );
        assert_eq!(f.synchronized_blocks, 0);
        assert_eq!(f.filemark, if fault == "mark" { Unknown } else { Absent });
    }
}
