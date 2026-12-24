#![allow(clippy::type_complexity)]

use super::*;
use crate::error::{AuditOp, AuditOutcome, RescanError};
use crate::handle::tape_io::{MediaFamily, MediaReadinessWaitEvent, MediaReadinessWaitOptions};
use crate::model::{DriveBay, ElementLayout, IePort, InstalledDrive, Slot};
use crate::transport::{FixtureTransport, RecordingLog, RecordingTransport, TransferOutcome};
use crate::StaticAllowlist;
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Build a minimal Library with one drive bay (DvcidInline by
/// default) for the gate tests. Caller can post-mutate.
fn fake_library(serial: &str) -> Library {
    Library {
        serial: serial.to_string(),
        changer_sg: PathBuf::from("/dev/sg-mock"),
        changer_sysfs: PathBuf::from("/sys/class/scsi_device/mock"),
        changer_inquiry: remanence_scsi::Inquiry::parse(include_bytes!(
            "../../../../fixtures/inquiry/changer-msl-g3.bin"
        ))
        .unwrap(),
        chassis_designator: None,
        layout: ElementLayout {
            robot_address: 0,
            drive_start: 1,
            drive_count: 1,
            slot_start: 1000,
            slot_count: 0,
            ie_start: 0,
            ie_count: 0,
        },
        drive_bays: vec![DriveBay {
            element_address: 1,
            accessible: true,
            exception: None,
            installed: Some(InstalledDrive {
                serial: "DRIVE12345".into(),
                identity_source: IdentitySource::DvcidInline,
                vendor: None,
                product: None,
                revision: None,
                sg_path: None,
                sysfs_path: None,
            }),
            loaded: false,
            loaded_tape: None,
            source_slot: None,
        }],
        slots: vec![],
        ie_ports: vec![],
    }
}

/// Build a VPD 0x80 response buffer with the given serial (no
/// padding; the page-length byte is set to the string's length).
fn vpd80_response(serial: &str) -> Vec<u8> {
    let bytes = serial.as_bytes();
    let mut v = vec![0x08u8, 0x80, 0x00, bytes.len() as u8];
    v.extend_from_slice(bytes);
    v
}

/// Standard INQUIRY response for a medium-changer device, reused as
/// the revalidation answer in tests where revalidation should
/// succeed.
fn changer_inquiry_response() -> Vec<u8> {
    include_bytes!("../../../../fixtures/inquiry/changer-msl-g3.bin").to_vec()
}

/// Standard INQUIRY response for an LTO-9 tape drive — used by the
/// "device under cached path is no longer a changer" test.
fn tape_inquiry_response() -> Vec<u8> {
    include_bytes!("../../../../fixtures/inquiry/drive1-lto9.bin").to_vec()
}

/// Make a transport factory that returns a single FixtureTransport
/// pre-loaded with the given canned responses, boxed.
fn fixture_factory(
    responses: Vec<Vec<u8>>,
) -> impl FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind> {
    let mut once = Some(responses);
    move |_path: &Path| {
        let r = once.take().ok_or_else(|| IoErrorKind {
            kind: "Other",
            message: "transport already opened once".into(),
            raw_os_error: None,
        })?;
        Ok(Box::new(FixtureTransport::new().with_responses(r)))
    }
}

#[test]
fn open_succeeds_when_policy_allows_and_serial_matches() {
    let lib = fake_library("LIB001");
    let policy = StaticAllowlist::new(["LIB001"]);
    let factory = fixture_factory(vec![changer_inquiry_response(), vpd80_response("LIB001")]);
    let handle = lib
        .open_with(&policy, factory)
        .expect("open should succeed");
    assert_eq!(handle.library().serial, "LIB001");
}

#[test]
fn open_refuses_when_policy_does_not_allow() {
    let lib = fake_library("LIB001");
    let policy = StaticAllowlist::new(["OTHER_LIB"]);
    // Transport factory should never even be consulted.
    let factory = |_p: &Path| -> Result<Box<dyn SgTransport>, IoErrorKind> {
        panic!("transport opened despite policy refusal")
    };
    let err = lib.open_with(&policy, factory).unwrap_err();
    match err {
        OpenError::NotAllowed { serial } => assert_eq!(serial, "LIB001"),
        other => panic!("expected NotAllowed, got {other:?}"),
    }
}

#[test]
fn open_refuses_derived_identity_without_opt_in() {
    let mut lib = fake_library("LIB002");
    // Flip the bay's identity source to Derived.
    lib.drive_bays[0]
        .installed
        .as_mut()
        .unwrap()
        .identity_source = IdentitySource::Derived;
    let policy = StaticAllowlist::new(["LIB002"]);
    let factory = |_p: &Path| -> Result<Box<dyn SgTransport>, IoErrorKind> {
        panic!("transport opened despite derived-identity refusal")
    };
    let err = lib.open_with(&policy, factory).unwrap_err();
    match err {
        OpenError::DerivedIdentityNotOptedIn { serial } => {
            assert_eq!(serial, "DRIVE12345");
        }
        other => panic!("expected DerivedIdentityNotOptedIn, got {other:?}"),
    }
}

#[test]
fn open_succeeds_when_derived_identity_is_explicitly_allowed() {
    let mut lib = fake_library("LIB003");
    lib.drive_bays[0]
        .installed
        .as_mut()
        .unwrap()
        .identity_source = IdentitySource::Derived;
    let policy = StaticAllowlist::new(["LIB003"]).with_derived_allowed("LIB003");
    let factory = fixture_factory(vec![changer_inquiry_response(), vpd80_response("LIB003")]);
    let _handle = lib
        .open_with(&policy, factory)
        .expect("derived opt-in allows open");
}

#[test]
fn open_fails_with_identity_changed_when_serial_drifts() {
    let lib = fake_library("LIB004");
    let policy = StaticAllowlist::new(["LIB004"]);
    // The device at /dev/sg-mock is still a changer (std INQUIRY
    // shows MediumChanger) but now reports a different VPD 0x80
    // serial — kernel re-enumeration swapped a different changer
    // into this path since discovery.
    let factory = fixture_factory(vec![
        changer_inquiry_response(),
        vpd80_response("SOMEONE_ELSE"),
    ]);
    let err = lib.open_with(&policy, factory).unwrap_err();
    match err {
        OpenError::IdentityChanged {
            path,
            expected,
            actual,
        } => {
            assert_eq!(path, PathBuf::from("/dev/sg-mock"));
            assert_eq!(expected, "LIB004");
            assert_eq!(actual.as_deref(), Some("SOMEONE_ELSE"));
        }
        other => panic!("expected IdentityChanged, got {other:?}"),
    }
}

#[test]
fn open_fails_with_identity_changed_when_device_is_no_longer_a_changer() {
    // The cached /dev/sg-mock used to be the medium changer for
    // LIB008; after kernel re-enumeration it now points at a tape
    // drive. Standard INQUIRY reports DeviceType::SequentialAccess,
    // not MediumChanger, so revalidation refuses immediately —
    // before even asking for VPD 0x80.
    let lib = fake_library("LIB008");
    let policy = StaticAllowlist::new(["LIB008"]);
    // Only one canned response: revalidation should fail on
    // std INQUIRY and never reach VPD 0x80.
    let factory = fixture_factory(vec![tape_inquiry_response()]);
    let err = lib.open_with(&policy, factory).unwrap_err();
    match err {
        OpenError::IdentityChanged {
            path,
            expected,
            actual,
        } => {
            assert_eq!(path, PathBuf::from("/dev/sg-mock"));
            assert_eq!(expected, "LIB008");
            assert!(
                actual.is_none(),
                "tape device has no comparable changer serial"
            );
        }
        other => panic!("expected IdentityChanged, got {other:?}"),
    }
}

#[test]
fn open_fails_with_device_unavailable_when_transport_open_errs() {
    let lib = fake_library("LIB005");
    let policy = StaticAllowlist::new(["LIB005"]);
    let factory = |_p: &Path| -> Result<Box<dyn SgTransport>, IoErrorKind> {
        Err(IoErrorKind {
            kind: "PermissionDenied",
            message: "EACCES from mock".into(),
            raw_os_error: Some(13),
        })
    };
    let err = lib.open_with(&policy, factory).unwrap_err();
    match err {
        OpenError::DeviceUnavailable { path, cause } => {
            assert_eq!(path, PathBuf::from("/dev/sg-mock"));
            assert_eq!(cause.kind, "PermissionDenied");
            assert_eq!(cause.raw_os_error, Some(13));
        }
        other => panic!("expected DeviceUnavailable, got {other:?}"),
    }
}

// =====================================================================
//  move_medium — §7.3
// =====================================================================

/// Build a library with a slot pre-loaded with TAPE_A and one empty
/// drive bay, suitable for slot → drive-bay tests.
fn move_medium_test_lib(serial: &str) -> Library {
    Library {
        serial: serial.to_string(),
        changer_sg: PathBuf::from("/dev/sg-mock"),
        changer_sysfs: PathBuf::from("/sys/class/scsi_device/mock"),
        changer_inquiry: remanence_scsi::Inquiry::parse(include_bytes!(
            "../../../../fixtures/inquiry/changer-msl-g3.bin"
        ))
        .unwrap(),
        chassis_designator: None,
        layout: ElementLayout {
            robot_address: 0,
            drive_start: 0x0100,
            drive_count: 1,
            slot_start: 0x0400,
            slot_count: 1,
            ie_start: 0,
            ie_count: 0,
        },
        drive_bays: vec![DriveBay {
            element_address: 0x0100,
            accessible: true,
            exception: None,
            installed: Some(InstalledDrive {
                serial: "DRV_A".into(),
                identity_source: IdentitySource::DvcidAndInquiry,
                vendor: None,
                product: None,
                revision: None,
                sg_path: None,
                sysfs_path: None,
            }),
            loaded: false,
            loaded_tape: None,
            source_slot: None,
        }],
        slots: vec![Slot {
            element_address: 0x0400,
            accessible: true,
            exception: None,
            full: true,
            cartridge: Some("TAPE_A".into()),
        }],
        ie_ports: Vec::<IePort>::new(),
    }
}

/// Build a transport factory that returns the given seeded
/// FixtureTransport wrapped in a RecordingTransport. Captured-log
/// handle is returned for the test to inspect after.
#[allow(clippy::type_complexity)]
fn recording_factory(
    responses: Vec<Vec<u8>>,
) -> (
    impl FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>,
    RecordingLog,
) {
    let inner = FixtureTransport::new().with_responses(responses);
    let log: RecordingLog = RecordingLog::new();
    let recorded = RecordingTransport::with_log(inner, log.clone());
    let mut holder = Some(recorded);
    let factory = move |_path: &Path| -> Result<Box<dyn SgTransport>, IoErrorKind> {
        holder
            .take()
            .map(|t| Box::new(t) as Box<dyn SgTransport>)
            .ok_or_else(|| IoErrorKind {
                kind: "Other",
                message: "factory already produced its single transport".into(),
                raw_os_error: None,
            })
    };
    (factory, log)
}

/// Owned, comparable form of [`AuditEvent`] for test assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CapturedEvent {
    Started {
        op: AuditOp,
        cdb: Vec<u8>,
    },
    Refused {
        op: AuditOp,
        reason: &'static str,
    },
    FinishedSuccess {
        op: AuditOp,
        snapshot_patched: bool,
    },
    FinishedRecovered {
        op: AuditOp,
        sense: Vec<u8>,
    },
    FinishedScsiError {
        op: AuditOp,
        summary: String,
    },
    Warning {
        op: AuditOp,
        warning: crate::error::RescanWarning,
    },
}

fn capture_audit() -> (
    impl FnMut(&AuditEvent<'_>) + Send + 'static,
    Arc<Mutex<Vec<CapturedEvent>>>,
) {
    let captured: Arc<Mutex<Vec<CapturedEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_cl = Arc::clone(&captured);
    let hook = move |event: &AuditEvent<'_>| {
        let owned = match event {
            AuditEvent::Started { operation, cdb, .. } => CapturedEvent::Started {
                op: *operation,
                cdb: cdb.to_vec(),
            },
            AuditEvent::Refused {
                operation, reason, ..
            } => CapturedEvent::Refused {
                op: *operation,
                reason,
            },
            AuditEvent::Finished {
                operation, outcome, ..
            } => match outcome {
                AuditOutcome::Success {
                    snapshot_patched, ..
                } => CapturedEvent::FinishedSuccess {
                    op: *operation,
                    snapshot_patched: *snapshot_patched,
                },
                AuditOutcome::Recovered { sense, .. } => CapturedEvent::FinishedRecovered {
                    op: *operation,
                    sense: sense.clone(),
                },
                AuditOutcome::ScsiError { summary, .. } => CapturedEvent::FinishedScsiError {
                    op: *operation,
                    summary: summary.clone(),
                },
                AuditOutcome::Other { summary } => CapturedEvent::FinishedScsiError {
                    op: *operation,
                    summary: summary.clone(),
                },
            },
            AuditEvent::Warning {
                operation, warning, ..
            } => CapturedEvent::Warning {
                op: *operation,
                warning: warning.clone(),
            },
        };
        captured_cl.lock().unwrap().push(owned);
    };
    (hook, captured)
}

#[test]
fn move_medium_happy_path() {
    let lib = move_medium_test_lib("LIB_MM01");
    let policy = StaticAllowlist::new(["LIB_MM01"]);
    // Open responses (INQUIRY + VPD 0x80) then MOVE MEDIUM CDB
    // succeeds with no canned response needed (FixtureTransport
    // returns Ok(()) for execute_none).
    let (factory, log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/changer-msl-g3.bin").to_vec(),
        vpd80_response("LIB_MM01"),
    ]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("open");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    handle
        .move_medium(0x0400, 0x0100, &policy)
        .expect("move ok");

    // Snapshot patched.
    let lib_after = handle.library();
    let bay = &lib_after.drive_bays[0];
    assert!(bay.loaded);
    assert_eq!(bay.loaded_tape.as_deref(), Some("TAPE_A"));
    assert_eq!(bay.source_slot, Some(0x0400));
    let slot = &lib_after.slots[0];
    assert!(!slot.full);
    assert!(slot.cartridge.is_none());

    // MOVE MEDIUM CDB went out and matches the builder. Filter
    // out the open-time INQUIRY (0x12) probes.
    let move_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0xA5)
        .cloned()
        .collect();
    assert_eq!(move_cdbs.len(), 1, "exactly one MOVE MEDIUM CDB issued");
    assert_eq!(
        move_cdbs[0],
        vec![0xA5, 0x00, 0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00],
    );

    // Audit: Started → FinishedSuccess, both with operation=Move{src,dst}.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    match &events[0] {
        CapturedEvent::Started { op, cdb } => {
            assert_eq!(
                *op,
                AuditOp::Move {
                    src: 0x0400,
                    dst: 0x0100
                }
            );
            assert_eq!(cdb[0], 0xA5);
        }
        other => panic!("expected Started, got {other:?}"),
    }
    assert!(matches!(
        events[1],
        CapturedEvent::FinishedSuccess {
            op: AuditOp::Move {
                src: 0x0400,
                dst: 0x0100
            },
            snapshot_patched: true,
        }
    ));
}

#[test]
fn audit_hook_panic_does_not_permanently_poison_shared_state() {
    let lib = move_medium_test_lib("LIB_MM_POISON");
    let policy = StaticAllowlist::new(["LIB_MM_POISON"]);
    let (factory, _log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/changer-msl-g3.bin").to_vec(),
        vpd80_response("LIB_MM_POISON"),
    ]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("open");

    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fired_cl = fired.clone();
    handle.set_audit_hook(move |_event| {
        if !fired_cl.swap(true, std::sync::atomic::Ordering::SeqCst) {
            panic!("synthetic audit hook panic");
        }
    });

    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = handle.move_medium(0x0400, 0x0100, &policy);
    }));
    assert!(panic_result.is_err());

    assert!(
        !handle.is_dirty(),
        "started-event panic happens before a CDB is issued"
    );
    handle
        .move_medium(0x0400, 0x0100, &policy)
        .expect("poisoned shared state is recoverable");
    assert!(handle.library().drive_bays[0].loaded);
}

#[test]
fn changer_handle_is_usable_standalone() {
    let lib = move_medium_test_lib("LIB_CH01");
    let policy = StaticAllowlist::new(["LIB_CH01"]);
    let (factory, log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/changer-msl-g3.bin").to_vec(),
        vpd80_response("LIB_CH01"),
    ]);
    let handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("open");
    let mut changer = handle.into_changer();

    changer
        .move_medium(0x0400, 0x0100, &policy)
        .expect("changer move");

    let lib_after = changer.library();
    assert!(lib_after.drive_bays[0].loaded);
    assert_eq!(
        lib_after.drive_bays[0].loaded_tape.as_deref(),
        Some("TAPE_A")
    );
    assert_eq!(lib_after.drive_bays[0].source_slot, Some(0x0400));
    assert!(!lib_after.slots[0].full);
    assert!(lib_after.slots[0].cartridge.is_none());

    let move_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0xA5)
        .cloned()
        .collect();
    assert_eq!(move_cdbs.len(), 1, "standalone changer issued MOVE");
}

#[test]
fn changer_handle_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<ChangerHandle>();
}

#[test]
fn move_medium_preflight_refused_emits_refused_no_cdb() {
    // Source is the empty bay 0x0100 — SourceEmpty refuses
    // before any CDB.
    let lib = move_medium_test_lib("LIB_MM02");
    let policy = StaticAllowlist::new(["LIB_MM02"]);
    let (factory, log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/changer-msl-g3.bin").to_vec(),
        vpd80_response("LIB_MM02"),
    ]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("open");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    let snapshot_before = handle.library().clone();
    let err = handle
        .move_medium(0x0100, 0x0400, &policy)
        .expect_err("move should refuse");
    assert!(matches!(
        err,
        crate::MoveError {
            kind: crate::MoveErrorKind::SourceEmpty { addr: 0x0100 },
            ..
        }
    ));

    // Snapshot unchanged.
    assert_eq!(handle.library(), &snapshot_before);

    // No MOVE MEDIUM CDB issued.
    let move_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0xA5)
        .cloned()
        .collect();
    assert!(
        move_cdbs.is_empty(),
        "MOVE MEDIUM CDB must not be issued on preflight refusal"
    );

    // Exactly one Refused event, no Started / Finished.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    match &events[0] {
        CapturedEvent::Refused { op, reason } => {
            assert_eq!(
                *op,
                AuditOp::Move {
                    src: 0x0100,
                    dst: 0x0400
                }
            );
            assert_eq!(*reason, "SourceEmpty");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

#[test]
fn move_medium_refused_when_drive_is_derived_and_policy_disallows() {
    // Demote the drive's identity to Derived. Policy allows the
    // library at the *open* level (we have to opt-in to derived
    // for the open itself to succeed), but we then construct a
    // *second* policy that doesn't opt in to derived for the
    // move_medium call. That triggers the defense-in-depth
    // re-check at move time.
    let mut lib = move_medium_test_lib("LIB_MM03");
    lib.drive_bays[0]
        .installed
        .as_mut()
        .unwrap()
        .identity_source = IdentitySource::Derived;

    let permissive_for_open = StaticAllowlist::new(["LIB_MM03"]).with_derived_allowed("LIB_MM03");
    let strict_for_move = StaticAllowlist::new(["LIB_MM03"]); // no derived opt-in

    let (factory, log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/changer-msl-g3.bin").to_vec(),
        vpd80_response("LIB_MM03"),
    ]);
    let mut handle = lib.open_with(&permissive_for_open, factory).expect("open");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    let err = handle
        .move_medium(0x0400, 0x0100, &strict_for_move)
        .expect_err("derived bay + non-permissive policy must refuse");
    match err {
        crate::MoveError {
            kind: crate::MoveErrorKind::DerivedDriveBay { addr, serial },
            ..
        } => {
            // The drive bay address (0x0100), not the slot (0x0400).
            // The derived bay is the *destination* in this move.
            assert_eq!(addr, 0x0100);
            assert_eq!(serial, "DRV_A");
        }
        other => panic!("expected DerivedDriveBay, got {other:?}"),
    }

    // No MOVE MEDIUM CDB.
    let move_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0xA5)
        .cloned()
        .collect();
    assert!(move_cdbs.is_empty());

    // Audit: single Refused with DerivedDriveBay reason.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0],
        CapturedEvent::Refused {
            op: AuditOp::Move { .. },
            reason: "DerivedDriveBay",
        }
    ));
}

#[test]
fn move_medium_derived_source_reports_bay_addr_not_dest() {
    // Symmetric test: derived bay is the *source* this time
    // (drive → slot unload). Pre-load the bay so it has a tape
    // to unload, and flip the drive's identity source. The
    // resulting error must again carry the bay's address (0x0100),
    // not the destination slot's (0x0400).
    let mut lib = move_medium_test_lib("LIB_MM05");
    lib.drive_bays[0]
        .installed
        .as_mut()
        .unwrap()
        .identity_source = IdentitySource::Derived;
    lib.drive_bays[0].loaded = true;
    lib.drive_bays[0].loaded_tape = Some("ALREADY_IN_BAY".into());
    lib.slots[0].full = false;
    lib.slots[0].cartridge = None;

    let permissive_for_open = StaticAllowlist::new(["LIB_MM05"]).with_derived_allowed("LIB_MM05");
    let strict_for_move = StaticAllowlist::new(["LIB_MM05"]);

    let (factory, _log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/changer-msl-g3.bin").to_vec(),
        vpd80_response("LIB_MM05"),
    ]);
    let mut handle = lib.open_with(&permissive_for_open, factory).expect("open");

    let err = handle
        .move_medium(0x0100, 0x0400, &strict_for_move)
        .expect_err("derived source + non-permissive policy must refuse");
    match err {
        crate::MoveError {
            kind: crate::MoveErrorKind::DerivedDriveBay { addr, serial },
            ..
        } => {
            assert_eq!(addr, 0x0100, "bay address, not destination slot");
            assert_eq!(serial, "DRV_A");
        }
        other => panic!("expected DerivedDriveBay, got {other:?}"),
    }
}

#[test]
fn move_medium_succeeds_when_derived_is_explicitly_allowed() {
    // Same setup as the refused case, but the move-time policy
    // also opts derived in. CDB goes out; snapshot patches.
    let mut lib = move_medium_test_lib("LIB_MM04");
    lib.drive_bays[0]
        .installed
        .as_mut()
        .unwrap()
        .identity_source = IdentitySource::Derived;
    let policy = StaticAllowlist::new(["LIB_MM04"]).with_derived_allowed("LIB_MM04");

    let (factory, log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/changer-msl-g3.bin").to_vec(),
        vpd80_response("LIB_MM04"),
    ]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("open");
    handle
        .move_medium(0x0400, 0x0100, &policy)
        .expect("derived + opt-in → move ok");

    let bay = &handle.library().drive_bays[0];
    assert!(bay.loaded);

    let move_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0xA5)
        .cloned()
        .collect();
    assert_eq!(move_cdbs.len(), 1);
}

#[test]
fn open_fails_with_identity_changed_when_revalidation_response_is_malformed() {
    // The new device responds to INQUIRY but with a malformed VPD
    // 0x80 page (wrong page code byte). We treat that as
    // "unconfirmable identity" → IdentityChanged with actual=None.
    let lib = fake_library("LIB006");
    let policy = StaticAllowlist::new(["LIB006"]);
    // Page code 0x83 instead of 0x80 — UnitSerial::parse will reject.
    let mut malformed = vec![0x08u8, 0x83, 0x00, 0x04];
    malformed.extend_from_slice(b"GARB");
    let factory = fixture_factory(vec![changer_inquiry_response(), malformed]);
    let err = lib.open_with(&policy, factory).unwrap_err();
    match err {
        OpenError::IdentityChanged {
            expected, actual, ..
        } => {
            assert_eq!(expected, "LIB006");
            assert!(actual.is_none());
        }
        other => panic!("expected IdentityChanged, got {other:?}"),
    }
}

// =====================================================================
//  refresh — §7.4
// =====================================================================

/// Build a refresh-ready library from the in-tree real-MSL3040
/// full-DVCID RES capture: serial "DEC418146K_LL02", 2 drives, 40
/// slots, 0 IE. Pre-fills drive 0 (bay 0x0001) with sg_path and
/// vendor so the refresh test can confirm those are preserved.
fn real_msl3040_library() -> Library {
    let res = include_bytes!("../../../../fixtures/element-status/real-msl3040-full-dvcid.bin");
    let inq = include_bytes!("../../../../fixtures/inquiry/real/changer-msl3040.bin");
    let vpd80 = include_bytes!("../../../../fixtures/vpd-80/real/changer-msl3040.bin");

    let captures = crate::model::DeviceCaptures {
        changer_inquiry: remanence_scsi::Inquiry::parse(inq).unwrap(),
        unit_serial: remanence_scsi::UnitSerial::parse(vpd80)
            .unwrap()
            .as_str()
            .to_string(),
        device_id: None,
        element_status: remanence_scsi::read_element_status::parse(res).unwrap(),
        changer_sg: PathBuf::from("/dev/sg-mock"),
        changer_sysfs: PathBuf::from("/sys/class/scsi_device/mock"),
    };
    let mut lib = Library::from_captures(captures);

    // Simulate Layer 2a's tape-device join having bound /dev/sg0
    // + vendor for drive 0 (bay 0x0001 in the real capture).
    let bay = lib
        .drive_bays
        .iter_mut()
        .find(|b| b.element_address == 0x0001)
        .expect("bay 0x0001 in real capture");
    let inst = bay.installed.as_mut().expect("DVCID-inline drive");
    inst.identity_source = IdentitySource::DvcidAndInquiry;
    inst.sg_path = Some(PathBuf::from("/dev/sg0"));
    inst.vendor = Some("HPE".into());
    inst.product = Some("Ultrium 9-SCSI".into());
    inst.revision = Some("HH90".into());
    lib
}

#[test]
fn refresh_preserves_host_side_data_when_res_is_unchanged() {
    let lib = real_msl3040_library();
    let policy = StaticAllowlist::new([&lib.serial.clone()]);

    // FixtureTransport responses: 2 open-time responses, then
    // 2 for the refresh (8-byte probe + sized RES).
    let res_full =
        include_bytes!("../../../../fixtures/element-status/real-msl3040-full-dvcid.bin");
    let (factory, _log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/real/changer-msl3040.bin").to_vec(),
        include_bytes!("../../../../fixtures/vpd-80/real/changer-msl3040.bin").to_vec(),
        res_full[..8].to_vec(), // 8-byte probe → byte_count
        res_full.to_vec(),      // sized full read
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("open");

    handle.refresh().expect("refresh ok");

    assert!(
        !handle.is_dirty(),
        "snapshot is clean after successful refresh"
    );

    // Host-side fields preserved on bay 0x0001.
    let bay = handle
        .library()
        .drive_bays
        .iter()
        .find(|b| b.element_address == 0x0001)
        .unwrap();
    let inst = bay.installed.as_ref().unwrap();
    assert_eq!(inst.identity_source, IdentitySource::DvcidAndInquiry);
    assert_eq!(inst.sg_path.as_deref(), Some(Path::new("/dev/sg0")));
    assert_eq!(inst.vendor.as_deref(), Some("HPE"));
}

#[test]
fn refresh_shape_mismatch_sets_dirty_and_returns_ok() {
    // Open with a library that has 2 drives + 40 slots. Then
    // refresh against a synthesised RES that has only 1 drive →
    // shape mismatch → snapshot kept as-is, is_dirty=true, Ok,
    // AND one AuditEvent::Warning(ShapeMismatch) fires (the §5.3
    // soft-error path must still be operator-visible).
    let lib = real_msl3040_library();
    let serial = lib.serial.clone();
    let policy = StaticAllowlist::new([serial.as_str()]);

    // Build a small RES: just one DataTransfer element (no slots,
    // no IE). This will be wildly different shape from the
    // original 2-drive/40-slot snapshot.
    let mismatched = build_synthetic_es_one_drive();

    let (factory, _log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/real/changer-msl3040.bin").to_vec(),
        include_bytes!("../../../../fixtures/vpd-80/real/changer-msl3040.bin").to_vec(),
        mismatched[..8].to_vec(),
        mismatched.clone(),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("open");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);
    let before = handle.library().clone();

    handle
        .refresh()
        .expect("refresh returns Ok on shape mismatch");

    assert!(handle.is_dirty(), "shape mismatch sets is_dirty");
    // Snapshot left as-is — Layer 2b §5.3 contract.
    assert_eq!(handle.library(), &before);

    // §5.3 also requires the shape change be audit-visible.
    let events = audit.lock().unwrap().clone();
    assert_eq!(
        events.len(),
        1,
        "refresh fires exactly one Warning(ShapeMismatch) on the soft-error path"
    );
    match &events[0] {
        CapturedEvent::Warning {
            op: AuditOp::Rescan,
            warning: crate::error::RescanWarning::ShapeMismatch { summary },
        } => {
            assert!(
                summary.contains("differ from prior snapshot"),
                "summary should describe the mismatch, got {summary:?}"
            );
        }
        other => panic!("expected Warning(ShapeMismatch), got {other:?}"),
    }
}

// =====================================================================
//  rescan — §7.5
// =====================================================================

#[test]
fn rescan_happy_path_clears_dirty_and_emits_audit() {
    // Open the handle against the real-MSL3040 full-DVCID
    // capture, then call rescan() with the same capture as the
    // post-init RES. Expect: returns Ok, snapshot reconciled
    // (host-side data preserved on bay 0x0001 since serial
    // matches), is_dirty cleared, audit produces exactly one
    // Started{Move{0x07 INIT}} → Finished{Success} pair.
    let lib = real_msl3040_library();
    let policy = StaticAllowlist::new([&lib.serial.clone()]);

    let res_full =
        include_bytes!("../../../../fixtures/element-status/real-msl3040-full-dvcid.bin");
    let (factory, log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/real/changer-msl3040.bin").to_vec(),
        include_bytes!("../../../../fixtures/vpd-80/real/changer-msl3040.bin").to_vec(),
        // Rescan's post-init RES: two-phase probe (header + sized).
        res_full[..8].to_vec(),
        res_full.to_vec(),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("open");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    handle.rescan().expect("rescan ok");

    assert!(!handle.is_dirty(), "rescan clears is_dirty on success");

    // Host-side data preserved.
    let bay = handle
        .library()
        .drive_bays
        .iter()
        .find(|b| b.element_address == 0x0001)
        .unwrap();
    let inst = bay.installed.as_ref().unwrap();
    assert_eq!(inst.identity_source, IdentitySource::DvcidAndInquiry);
    assert_eq!(inst.sg_path.as_deref(), Some(Path::new("/dev/sg0")));

    // CDB log: 0x12 (INQUIRY x2 — std + VPD 0x80 at open time),
    // 0x07 (INIT), 0xb8 x2 (RES probe + sized). Filter for the
    // INIT opcode — there should be exactly one.
    let init_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0x07)
        .cloned()
        .collect();
    assert_eq!(init_cdbs.len(), 1, "exactly one INIT ELEMENT STATUS CDB");
    assert_eq!(init_cdbs[0], vec![0x07, 0x00, 0x00, 0x00, 0x00, 0x00]);

    // Audit events: Started{op=Rescan, cdb=0x07…} then
    // Finished{op=Rescan, Success}.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    match &events[0] {
        CapturedEvent::Started { op, cdb } => {
            assert_eq!(*op, AuditOp::Rescan);
            assert_eq!(cdb[0], 0x07);
        }
        other => panic!("expected Started, got {other:?}"),
    }
    assert!(matches!(
        events[1],
        CapturedEvent::FinishedSuccess {
            op: AuditOp::Rescan,
            snapshot_patched: true,
        }
    ));
}

#[test]
fn rescan_shape_mismatch_returns_error_and_audits_other() {
    // Open against the real MSL3040 capture (2 drives, 40 slots).
    // Hand rescan a one-drive synthetic RES → shape mismatch →
    // RescanError::SnapshotMismatch. Audit emits Finished{Other}.
    // is_dirty stays false (rescan returns hard error, doesn't
    // mutate the dirty flag — that's refresh's contract).
    let lib = real_msl3040_library();
    let serial = lib.serial.clone();
    let policy = StaticAllowlist::new([serial.as_str()]);

    let mismatched = build_synthetic_es_one_drive();
    let (factory, _log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/real/changer-msl3040.bin").to_vec(),
        include_bytes!("../../../../fixtures/vpd-80/real/changer-msl3040.bin").to_vec(),
        mismatched[..8].to_vec(),
        mismatched.clone(),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("open");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);
    let before = handle.library().clone();

    let err = handle.rescan().expect_err("shape mismatch is hard error");
    match err {
        RescanError::SnapshotMismatch(msg) => {
            assert!(
                msg.contains("differ from prior snapshot"),
                "msg should describe count or address mismatch, got {msg:?}"
            );
        }
        other => panic!("expected SnapshotMismatch, got {other:?}"),
    }

    // Snapshot left unchanged — rescan didn't mutate on the
    // hard-error path.
    assert_eq!(handle.library(), &before);
    // INIT succeeded → the changer's element state was re-derived,
    // so the cached snapshot is definitively stale. is_dirty=true
    // signals this to subsequent callers.
    assert!(
        handle.is_dirty(),
        "INIT-success + shape-mismatch must set is_dirty=true"
    );

    // Audit: Started, then Finished{Other(summary contains "shape mismatch")}.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    match &events[0] {
        CapturedEvent::Started { op, .. } => assert_eq!(*op, AuditOp::Rescan),
        other => panic!("expected Started, got {other:?}"),
    }
    match &events[1] {
        // AuditOutcome::Other maps to CapturedEvent::FinishedScsiError
        // in our test helper (it consolidates ScsiError + Other
        // into one variant).
        CapturedEvent::FinishedScsiError { op, summary } => {
            assert_eq!(*op, AuditOp::Rescan);
            assert!(
                summary.contains("shape mismatch"),
                "summary should name the outcome, got {summary:?}"
            );
        }
        other => panic!("expected Finished with Other outcome, got {other:?}"),
    }
}

#[test]
fn rescan_emits_warning_event_per_reconcile_warning() {
    // Open against the real-MSL3040 capture, then mutate bay
    // 0x0001's installed.serial to something that won't match the
    // RES we'll feed rescan. The reconcile result then carries a
    // DriveReplaced warning for that bay; the handle should fire
    // a corresponding AuditEvent::Warning between Started and
    // Finished.
    let mut lib = real_msl3040_library();
    // Force a serial that the new RES won't match.
    lib.drive_bays[0].installed.as_mut().unwrap().serial = "OLD_BAY1_SERIAL".into();
    let policy = StaticAllowlist::new([&lib.serial.clone()]);

    let res_full =
        include_bytes!("../../../../fixtures/element-status/real-msl3040-full-dvcid.bin");
    let (factory, _log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/real/changer-msl3040.bin").to_vec(),
        include_bytes!("../../../../fixtures/vpd-80/real/changer-msl3040.bin").to_vec(),
        res_full[..8].to_vec(),
        res_full.to_vec(),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("open");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    handle
        .rescan()
        .expect("rescan succeeds; warning is informational");

    // Post-rescan bay 0x0001 now carries the *new* serial
    // (the real one from the capture: 8031BDC7D1).
    let bay = handle
        .library()
        .drive_bays
        .iter()
        .find(|b| b.element_address == 0x0001)
        .unwrap();
    assert_eq!(bay.installed.as_ref().unwrap().serial, "8031BDC7D1");
    assert!(!handle.is_dirty());

    // Audit log: Started, Warning(DriveReplaced for bay 1), Finished.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 3, "expected Started + 1 Warning + Finished");
    assert!(matches!(
        events[0],
        CapturedEvent::Started {
            op: AuditOp::Rescan,
            ..
        }
    ));
    match &events[1] {
        CapturedEvent::Warning {
            op: AuditOp::Rescan,
            warning:
                crate::error::RescanWarning::DriveReplaced {
                    addr: 0x0001,
                    old_serial,
                    new_serial,
                },
        } => {
            assert_eq!(old_serial, "OLD_BAY1_SERIAL");
            assert_eq!(new_serial, "8031BDC7D1");
        }
        other => panic!("expected DriveReplaced Warning event, got {other:?}"),
    }
    assert!(matches!(
        events[2],
        CapturedEvent::FinishedSuccess {
            op: AuditOp::Rescan,
            snapshot_patched: true,
        }
    ));
}

#[test]
fn refresh_also_emits_warning_event_per_reconcile_warning() {
    // refresh() doesn't fire Started/Finished (read-only), but
    // reconciliation warnings still route to the audit log per
    // §5.2. The audit log should contain exactly one Warning
    // event after the refresh completes.
    let mut lib = real_msl3040_library();
    lib.drive_bays[0].installed.as_mut().unwrap().serial = "OLD_BAY1_SERIAL".into();
    let policy = StaticAllowlist::new([&lib.serial.clone()]);

    let res_full =
        include_bytes!("../../../../fixtures/element-status/real-msl3040-full-dvcid.bin");
    let (factory, _log) = recording_factory(vec![
        include_bytes!("../../../../fixtures/inquiry/real/changer-msl3040.bin").to_vec(),
        include_bytes!("../../../../fixtures/vpd-80/real/changer-msl3040.bin").to_vec(),
        res_full[..8].to_vec(),
        res_full.to_vec(),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("open");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    handle.refresh().expect("refresh ok");
    assert!(!handle.is_dirty());

    let events = audit.lock().unwrap().clone();
    assert_eq!(
        events.len(),
        1,
        "refresh fires only Warning events, no Started/Finished"
    );
    assert!(matches!(
        &events[0],
        CapturedEvent::Warning {
            op: AuditOp::Rescan,
            warning: crate::error::RescanWarning::DriveReplaced { addr: 0x0001, .. },
        }
    ));
}

// =====================================================================
//  §7.6 — open_drive + DriveHandle
// =====================================================================

use crate::error::DriveOpError;
use std::collections::HashMap;

/// Multi-path test factory: hands out a different
/// `RecordingTransport<FixtureTransport>` per `/dev/sgN`, all
/// sharing one CDB log. Used to drive `open_drive` tests where
/// the library handle's first open consumes the changer's
/// scripted responses and a later `open_drive` call consumes a
/// separate drive's responses.
#[allow(clippy::type_complexity)]
fn multi_recording_factory(
    scripts: Vec<(PathBuf, Vec<Vec<u8>>)>,
) -> (
    Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>>,
    RecordingLog,
) {
    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut bag: HashMap<PathBuf, FixtureTransport> = scripts
        .into_iter()
        .map(|(p, r)| (p, FixtureTransport::new().with_responses(r)))
        .collect();
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            let inner = bag.remove(path).ok_or_else(|| IoErrorKind {
                kind: "NotFound",
                message: format!("no fixture transport seeded for {path:?}"),
                raw_os_error: None,
            })?;
            let wrapped = RecordingTransport::with_log(inner, log_cl.clone());
            Ok(Box::new(wrapped) as Box<dyn SgTransport>)
        });
    (factory, log)
}

/// Build a fake library with a single drive bay at 0x0100 that
/// already has a bound sg_path — suitable for open_drive tests.
/// Drive serial defaults to "DRV_A".
fn open_drive_test_lib(library_serial: &str) -> Library {
    let mut lib = move_medium_test_lib(library_serial);
    let inst = lib.drive_bays[0].installed.as_mut().unwrap();
    inst.sg_path = Some(PathBuf::from("/dev/sg-drive-mock"));
    lib
}

fn lto9_inquiry() -> Vec<u8> {
    include_bytes!("../../../../fixtures/inquiry/drive1-lto9.bin").to_vec()
}

#[test]
fn standalone_drive_open_validates_explicit_sequential_device() {
    let transport = FixtureTransport::new()
        .with_responses(vec![lto9_inquiry(), vpd80_response("DRV_STANDALONE")]);
    let drive = DriveHandle::open_standalone_with_transport(
        Path::new("/dev/sg-standalone"),
        Box::new(transport),
        &crate::StaticAllowlist::new(["/dev/sg-standalone"]),
    )
    .expect("explicit sequential-access device opens");
    assert_eq!(drive.drive().serial, "DRV_STANDALONE");
    assert_eq!(
        drive.drive().sg_path.as_deref(),
        Some(Path::new("/dev/sg-standalone"))
    );
    assert_eq!(drive.library_serial(), None);
    assert_eq!(drive.bay_address(), None);
    assert!(
        matches!(drive.endpoint(), crate::MountEndpoint::Durable(crate::DriveKey::Standalone { drive_serial }) if drive_serial == "DRV_STANDALONE")
    );
}

#[test]
fn standalone_drive_open_rejects_non_tape_device() {
    let transport = FixtureTransport::new().with_responses(vec![changer_inquiry_response()]);
    let error = DriveHandle::open_standalone_with_transport(
        Path::new("/dev/sg-changer"),
        Box::new(transport),
        &crate::StaticAllowlist::new(["/dev/sg-changer"]),
    )
    .expect_err("explicit non-tape device must be refused");
    assert!(matches!(error, OpenError::IdentityChanged { .. }));
}

#[cfg(target_os = "linux")]
struct FailTurWithCheckCondition<T> {
    inner: T,
    sense: Vec<u8>,
    fired: bool,
}

#[cfg(target_os = "linux")]
impl<T: crate::transport::SgTransport> crate::transport::SgTransport
    for FailTurWithCheckCondition<T>
{
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_in(cdb, buf)
    }

    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.inner.execute_none(cdb)?;
        if cdb == [0, 0, 0, 0, 0, 0] && !self.fired {
            self.fired = true;
            Err(ScsiError::CheckCondition {
                sense: self.sense.clone(),
                bytes_transferred: 0,
            })
        } else {
            Ok(())
        }
    }

    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_out(cdb, buf)
    }

    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class)
    }
}

#[cfg(target_os = "linux")]
fn readiness_fixed_sense(key: u8, asc: u8, ascq: u8) -> Vec<u8> {
    let mut sense = vec![0u8; 32];
    sense[0] = 0x70;
    sense[2] = key & 0x0f;
    sense[7] = 24;
    sense[12] = asc;
    sense[13] = ascq;
    sense
}

#[test]
fn open_drive_succeeds_for_resolved_bay() {
    let lib = open_drive_test_lib("LIB_OD01");
    let policy = StaticAllowlist::new(["LIB_OD01"]);
    let (factory, _log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_OD01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let drive = handle.open_drive(0x0100, &policy).expect("drive opens");
    assert_eq!(drive.bay_address(), Some(0x0100));
    assert_eq!(drive.drive().serial, "DRV_A");
    assert_eq!(drive.library_serial(), Some("LIB_OD01"));
}

#[test]
fn two_drives_open_simultaneously() {
    let mut lib = open_drive_test_lib("LIB_OD10");
    lib.layout.drive_count = 2;
    lib.drive_bays.push(DriveBay {
        element_address: 0x0101,
        accessible: true,
        exception: None,
        installed: Some(InstalledDrive {
            serial: "DRV_B".into(),
            identity_source: IdentitySource::DvcidAndInquiry,
            vendor: None,
            product: None,
            revision: None,
            sg_path: Some(PathBuf::from("/dev/sg-drive-b-mock")),
            sysfs_path: None,
        }),
        loaded: false,
        loaded_tape: None,
        source_slot: None,
    });

    let policy = StaticAllowlist::new(["LIB_OD10"]);
    let (factory, _log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_OD10")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
        (
            PathBuf::from("/dev/sg-drive-b-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_B")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let drive_a = handle.open_drive(0x0100, &policy).expect("drive A opens");
    let drive_b = handle.open_drive(0x0101, &policy).expect("drive B opens");

    assert_eq!(drive_a.bay_address(), Some(0x0100));
    assert_eq!(drive_a.drive().serial, "DRV_A");
    assert_eq!(drive_b.bay_address(), Some(0x0101));
    assert_eq!(drive_b.drive().serial, "DRV_B");
    assert!(!handle.is_dirty());
}

#[test]
fn open_drive_refused_when_policy_does_not_allow_library() {
    // Open the LibraryHandle under a permissive policy, then call
    // open_drive with a *stricter* policy that doesn't allow this
    // library. open_drive must refuse with NotAllowed BEFORE
    // touching the drive transport. The factory has no entry for
    // the drive path; if open_drive incorrectly proceeded past
    // the policy check, the factory would fail with
    // DeviceUnavailable (NotFound), which is a different variant
    // — this test pins that the policy check fires first.
    let lib = open_drive_test_lib("LIB_OD09");
    let permissive = StaticAllowlist::new(["LIB_OD09"]);
    let denying = StaticAllowlist::new(["SOMEONE_ELSE"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        vec![changer_inquiry_response(), vpd80_response("LIB_OD09")],
    )]);
    let mut handle = lib
        .open_with(&permissive, factory)
        .expect("library opens under permissive policy");

    let err = handle.open_drive(0x0100, &denying).unwrap_err();
    match err {
        OpenError::NotAllowed { serial } => assert_eq!(serial, "LIB_OD09"),
        other => panic!("expected NotAllowed, got {other:?}"),
    }
}

#[test]
fn open_drive_refused_for_unknown_bay_address() {
    let lib = open_drive_test_lib("LIB_OD02");
    let policy = StaticAllowlist::new(["LIB_OD02"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        vec![changer_inquiry_response(), vpd80_response("LIB_OD02")],
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = handle.open_drive(0x9999, &policy).unwrap_err();
    match err {
        OpenError::BayNotFound { addr } => assert_eq!(addr, 0x9999),
        other => panic!("expected BayNotFound, got {other:?}"),
    }
}

#[test]
fn open_drive_refused_when_bay_is_unresolved() {
    let mut lib = open_drive_test_lib("LIB_OD03");
    lib.drive_bays[0].installed = None;
    let policy = StaticAllowlist::new(["LIB_OD03"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        vec![changer_inquiry_response(), vpd80_response("LIB_OD03")],
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = handle.open_drive(0x0100, &policy).unwrap_err();
    match err {
        OpenError::BayUnresolved { addr } => assert_eq!(addr, 0x0100),
        other => panic!("expected BayUnresolved, got {other:?}"),
    }
}

#[test]
fn open_drive_refused_when_bay_has_no_sg_path() {
    let mut lib = open_drive_test_lib("LIB_OD04");
    // Resolved identity (installed.is_some()) but no /dev/sgN bound.
    lib.drive_bays[0].installed.as_mut().unwrap().sg_path = None;
    let policy = StaticAllowlist::new(["LIB_OD04"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        vec![changer_inquiry_response(), vpd80_response("LIB_OD04")],
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = handle.open_drive(0x0100, &policy).unwrap_err();
    match err {
        OpenError::BayMissingDevice { addr, serial } => {
            assert_eq!(addr, 0x0100);
            assert_eq!(serial, "DRV_A");
        }
        other => panic!("expected BayMissingDevice, got {other:?}"),
    }
}

#[test]
fn open_drive_refused_on_drive_identity_mismatch() {
    // Drive's VPD 0x80 returns a serial that doesn't match the
    // snapshot's installed.serial — kernel re-enumeration swapped
    // a different drive into the path since discovery.
    let lib = open_drive_test_lib("LIB_OD05");
    let policy = StaticAllowlist::new(["LIB_OD05"]);
    let (factory, _log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_OD05")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_DIFFERENT")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = handle.open_drive(0x0100, &policy).unwrap_err();
    match err {
        OpenError::IdentityChanged {
            expected, actual, ..
        } => {
            assert_eq!(expected, "DRV_A");
            assert_eq!(actual.as_deref(), Some("DRV_DIFFERENT"));
        }
        other => panic!("expected IdentityChanged, got {other:?}"),
    }
}

#[test]
fn open_drive_refused_when_device_is_not_sequential_access() {
    // The device behind /dev/sg-drive-mock now responds as a
    // medium changer (or anything not SequentialAccess). Refuse
    // before VPD 0x80 is even asked for.
    let lib = open_drive_test_lib("LIB_OD06");
    let policy = StaticAllowlist::new(["LIB_OD06"]);
    let (factory, _log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_OD06")],
        ),
        (
            // Drive path returns a changer-class INQUIRY by mistake.
            PathBuf::from("/dev/sg-drive-mock"),
            vec![changer_inquiry_response()],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = handle.open_drive(0x0100, &policy).unwrap_err();
    assert!(
        matches!(err, OpenError::IdentityChanged { actual: None, .. }),
        "expected IdentityChanged{{actual=None}}, got {err:?}"
    );
}

#[test]
fn drive_handle_unload_issues_correct_cdb_and_audits() {
    let mut lib = open_drive_test_lib("LIB_OD07");
    crate::ops::apply_move(&mut lib, 0x0400, 0x0100).unwrap();
    let policy = StaticAllowlist::new(["LIB_OD07"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_OD07")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.unload().expect("unload ok");
    }

    // Exactly one 0x1B CDB with byte 4 = 0x00 (UNLOAD).
    let lu_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0x1B)
        .cloned()
        .collect();
    assert_eq!(lu_cdbs.len(), 1);
    assert_eq!(lu_cdbs[0], vec![0x1B, 0x00, 0x00, 0x00, 0x00, 0x00]);

    // Audit: Started{DriveUnload{0x0100}} + FinishedSuccess.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        CapturedEvent::Started {
            op: AuditOp::DriveUnload { bay: Some(0x0100) },
            cdb,
        } if cdb[0] == 0x1B && cdb[4] == 0x00
    ));
    assert!(matches!(
        events[1],
        CapturedEvent::FinishedSuccess {
            op: AuditOp::DriveUnload { bay: Some(0x0100) },
            snapshot_patched: false,
        }
    ));
}

#[test]
fn drive_handle_load_issues_correct_cdb_and_audits() {
    let lib = open_drive_test_lib("LIB_OD08");
    let policy = StaticAllowlist::new(["LIB_OD08"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_OD08")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.load().expect("load ok");
    }

    let lu_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0x1B)
        .cloned()
        .collect();
    assert_eq!(lu_cdbs.len(), 1);
    assert_eq!(lu_cdbs[0], vec![0x1B, 0x00, 0x00, 0x00, 0x01, 0x00]);

    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        CapturedEvent::Started {
            op: AuditOp::DriveLoad { bay: Some(0x0100) },
            cdb,
        } if cdb[0] == 0x1B && cdb[4] == 0x01
    ));
    assert!(matches!(
        events[1],
        CapturedEvent::FinishedSuccess {
            op: AuditOp::DriveLoad { bay: Some(0x0100) },
            snapshot_patched: false,
        }
    ));

    // Suppress dead-code warning on DriveOpError when no failure
    // test exercises it — the From<ScsiError> impl is reachable
    // through DriveHandle::issue_load_unload's error path.
    let _: fn(ScsiError) -> DriveOpError = DriveOpError::from;
}

#[test]
fn drive_handle_load_immediate_sets_immed_bit() {
    let lib = open_drive_test_lib("LIB_OD08I");
    let policy = StaticAllowlist::new(["LIB_OD08I"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_OD08I")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.load_immediate().expect("immediate load ok");
    }

    let lu_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0x1B)
        .cloned()
        .collect();
    assert_eq!(lu_cdbs.len(), 1);
    assert_eq!(lu_cdbs[0], vec![0x1B, 0x01, 0x00, 0x00, 0x01, 0x00]);
}

#[cfg(target_os = "linux")]
#[test]
fn drive_handle_load_transport_error_marks_parent_dirty() {
    // A direct DriveHandle::load() failing with a completion-
    // ambiguous transport error must leave the parent handle
    // with is_dirty() == true and dirty_cause() ==
    // CompletionUnknown — same signal the composed
    // LibraryHandle::load already produces.
    let lib = open_drive_test_lib("LIB_OD09");
    let policy = StaticAllowlist::new(["LIB_OD09"]);

    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_OD09")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                Ok(Box::new(recorded) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                // Drive's transport: identity-revalidation
                // responses succeed, then any state-changing
                // execute_none (the SSC LOAD) hits the fault
                // wrapper and returns TransportError.
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                let faulted = FailFirstNoneWithTransportError::new(recorded);
                Ok(Box::new(faulted) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    assert!(!handle.is_dirty(), "fresh handle is not dirty");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let err = drive.load().expect_err("SSC LOAD must fail at transport");
        match err {
            crate::DriveOpError {
                kind:
                    crate::DriveOpErrorKind::ScsiError(ScsiError::TransportError {
                        driver_status: 0x06,
                        ..
                    }),
                ..
            } => {}
            other => panic!("expected DriveOpError::ScsiError(TransportError), got {other:?}"),
        }
    }

    assert!(
        handle.is_dirty(),
        "direct DriveHandle::load() transport error must flip parent dirty bit"
    );
    assert_eq!(
        handle.dirty_cause(),
        Some(DirtyCause::CompletionUnknown),
        "completion-unknown transport error must categorise as CompletionUnknown"
    );

    // The SSC LOAD CDB (0x1B) went out via the drive's transport.
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(
        opcodes.contains(&0x1B),
        "SSC LOAD CDB went out: {opcodes:?}"
    );
}

// =====================================================================
//  Layer 3a Step 9.4 — DriveHandle::rewind + DriveHandle::position
// =====================================================================

use crate::handle::tape_io::TapeIoError;

/// Build a 32-byte READ POSITION long-form response. `lba`
/// goes into bytes 8..16; `flags` is byte 0; `partition` is a
/// u32 big-endian at bytes 4..8 per IBM Table 99.
fn rp_long_response(flags: u8, partition: u32, lba: u64) -> Vec<u8> {
    let mut v = vec![0u8; 32];
    v[0] = flags;
    v[4..8].copy_from_slice(&partition.to_be_bytes());
    v[8..16].copy_from_slice(&lba.to_be_bytes());
    v
}

#[test]
fn drive_handle_rewind_emits_cdb_and_audits_success() {
    let lib = open_drive_test_lib("LIB_RW01");
    let policy = StaticAllowlist::new(["LIB_RW01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_RW01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let (hook, captured) = capture_audit();
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    handle.set_audit_hook(Box::new(hook));

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.rewind().expect("REWIND ok");
    }

    // The REWIND CDB (0x01) went out via the drive's transport.
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(opcodes.contains(&0x01), "REWIND CDB went out: {opcodes:?}");

    // Snapshot is clean — REWIND completed cleanly.
    assert!(
        !handle.is_dirty(),
        "successful REWIND leaves snapshot clean"
    );

    // Audit emitted Started + FinishedSuccess for TapeRewind.
    let events = captured.lock().unwrap();
    let tape_events: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                CapturedEvent::Started {
                    op: AuditOp::TapeRewind { bay: Some(0x0100) },
                    ..
                } | CapturedEvent::FinishedSuccess {
                    op: AuditOp::TapeRewind { bay: Some(0x0100) },
                    ..
                }
            )
        })
        .collect();
    assert_eq!(tape_events.len(), 2, "Started + Finished: {tape_events:?}");
    assert!(matches!(
        &tape_events[1],
        CapturedEvent::FinishedSuccess {
            snapshot_patched: false,
            ..
        }
    ));
}

#[test]
fn drive_handle_rewind_transport_error_marks_parent_dirty() {
    let lib = open_drive_test_lib("LIB_RW02");
    let policy = StaticAllowlist::new(["LIB_RW02"]);

    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_RW02")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                Ok(Box::new(recorded) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                // REWIND is a no-data CDB → execute_none. Force
                // it to surface a transport error so we exercise
                // the dirty-flip path.
                let faulted = FailFirstNoneWithTransportError::new(recorded);
                Ok(Box::new(faulted) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    assert!(!handle.is_dirty());

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let err = drive.rewind().expect_err("REWIND must fail at transport");
        assert!(
            matches!(
                err,
                crate::TapeIoError {
                    kind: crate::TapeIoErrorKind::Transport(_),
                    ..
                }
            ),
            "expected Transport variant, got {err:?}"
        );
    }

    assert!(
        handle.is_dirty(),
        "REWIND transport error must flip parent dirty bit"
    );
    assert_eq!(handle.dirty_cause(), Some(DirtyCause::CompletionUnknown));

    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(opcodes.contains(&0x01), "REWIND CDB went out: {opcodes:?}");
}

#[test]
fn drive_handle_position_returns_parsed_lba() {
    let lib = open_drive_test_lib("LIB_RP01");
    let policy = StaticAllowlist::new(["LIB_RP01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_RP01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                // READ POSITION long-form response: BPEW=1, LBA=0xCAFEBABE.
                rp_long_response(0b0000_0001, 0, 0xCAFE_BABE),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let pos = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.position().expect("READ POSITION ok")
    };
    assert_eq!(pos.lba, 0xCAFE_BABE);
    assert!(pos.block_position_end_of_warning);
    assert!(!pos.beginning_of_partition);
    assert!(
        !handle.is_dirty(),
        "read-only position leaves snapshot clean"
    );

    // The READ POSITION CDB (0x34) went out.
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(
        opcodes.contains(&0x34),
        "READ POSITION CDB went out: {opcodes:?}"
    );
}

#[test]
fn drive_handle_position_maps_no_medium_from_sense() {
    // Wrap a fixture transport so that *the third* execute_in
    // (the READ POSITION) returns CHECK CONDITION with NOT-READY
    // sense. The first two execute_ins (INQUIRY + VPD 0x80) are
    // the drive identity revalidation and must succeed.
    struct FailNthInWithNotReady<T: SgTransport> {
        inner: T,
        count: usize,
        fail_at: usize,
    }
    impl<T: SgTransport> SgTransport for FailNthInWithNotReady<T> {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            self.count += 1;
            if self.count == self.fail_at {
                // Don't forward — synthesise NOT READY sense.
                let mut sense = vec![0u8; 32];
                sense[0] = 0x70;
                sense[2] = 0x02; // NOT READY
                sense[7] = 24;
                sense[12] = 0x3A; // MEDIUM NOT PRESENT
                sense[13] = 0x00;
                return Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred: 0,
                });
            }
            self.inner.execute_in(cdb, buf)
        }
        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            self.inner.execute_none(cdb)
        }
        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_out(cdb, buf)
        }
        fn set_timeout_for(&mut self, class: TimeoutClass) {
            self.inner.set_timeout_for(class);
        }
    }

    let lib = open_drive_test_lib("LIB_RP02");
    let policy = StaticAllowlist::new(["LIB_RP02"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_RP02")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                Ok(Box::new(inner) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                // 3rd execute_in fails — that's the READ POSITION
                // (the first two are open-time identity reads).
                let wrapped = FailNthInWithNotReady {
                    inner,
                    count: 0,
                    fail_at: 3,
                };
                Ok(Box::new(wrapped) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let err = drive.position().expect_err("READ POSITION must fail");
        assert!(
            matches!(
                err,
                crate::TapeIoError {
                    kind: crate::TapeIoErrorKind::NoMedium,
                    ..
                }
            ),
            "expected NoMedium, got {err:?}"
        );
    }

    // NoMedium is NOT a transport error — snapshot stays clean.
    assert!(
        !handle.is_dirty(),
        "NoMedium error must not mark snapshot dirty"
    );
}

// =====================================================================
//  Layer 3a Step 9.5 — DriveHandle::locate + DriveHandle::space
// =====================================================================

use crate::handle::tape_io::SpaceKind;

#[test]
fn drive_handle_locate_seeks_and_returns_position() {
    let lib = open_drive_test_lib("LIB_LC01");
    let policy = StaticAllowlist::new(["LIB_LC01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_LC01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rp_long_response(0, 0, 0x4242),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let pos = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.locate(0x4242).expect("LOCATE ok")
    };
    assert_eq!(pos.lba, 0x4242);
    assert!(!handle.is_dirty());

    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(
        opcodes.windows(2).any(|w| w == [0x92, 0x34]),
        "LOCATE then READ POSITION: {opcodes:?}"
    );
}

#[test]
fn drive_handle_space_short_count_uses_space6_and_returns_full_count() {
    let lib = open_drive_test_lib("LIB_SP01");
    let policy = StaticAllowlist::new(["LIB_SP01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_SP01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rp_long_response(0, 0, 100),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let result = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.space(100, SpaceKind::Blocks).expect("SPACE ok")
    };
    assert_eq!(result.units_traversed, 100);
    assert!(!result.stopped_at_boundary);
    assert_eq!(result.position_after.lba, 100);

    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(
        opcodes.contains(&0x11),
        "SPACE(6) opcode 0x11 went out: {opcodes:?}"
    );
    assert!(
        !opcodes.contains(&0x91),
        "SPACE(16) NOT used for short count: {opcodes:?}"
    );
}

#[test]
fn drive_handle_space_long_count_uses_space16() {
    let lib = open_drive_test_lib("LIB_SP02");
    let policy = StaticAllowlist::new(["LIB_SP02"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_SP02")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rp_long_response(0, 0, 9_000_000),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let result = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.space(9_000_000, SpaceKind::Blocks).expect("SPACE ok")
    };
    assert_eq!(result.units_traversed, 9_000_000);

    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(
        opcodes.contains(&0x91),
        "SPACE(16) opcode 0x91 went out: {opcodes:?}"
    );
}

#[test]
fn drive_handle_space_early_stop_at_filemark_returns_boundary_signal() {
    struct EarlyStopOnSpace<T: SgTransport> {
        inner: T,
    }
    impl<T: SgTransport> SgTransport for EarlyStopOnSpace<T> {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_in(cdb, buf)
        }
        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            if cdb[0] == 0x11 || cdb[0] == 0x91 {
                let mut sense = vec![0u8; 32];
                sense[0] = 0x80 | 0x70;
                sense[2] = 0x00;
                sense[3..7].copy_from_slice(&3u32.to_be_bytes());
                sense[7] = 24;
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred: 0,
                })
            } else {
                self.inner.execute_none(cdb)
            }
        }
        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_out(cdb, buf)
        }
        fn set_timeout_for(&mut self, class: TimeoutClass) {
            self.inner.set_timeout_for(class);
        }
    }

    let lib = open_drive_test_lib("LIB_SP03");
    let policy = StaticAllowlist::new(["LIB_SP03"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_SP03")]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rp_long_response(0, 0, 700),
    ]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                Ok(Box::new(inner) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(EarlyStopOnSpace { inner }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let result = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .space(10, SpaceKind::Filemarks)
            .expect("SPACE early-stop is success-with-boundary")
    };
    assert_eq!(result.units_traversed, 7, "10 requested - 3 residual = 7");
    assert!(result.stopped_at_boundary);
    assert_eq!(result.position_after.lba, 700);
    assert!(!handle.is_dirty(), "boundary stop is not a transport error");
}

#[test]
fn drive_handle_space_rejects_sequential_filemarks() {
    // IBM LTO drives only implement SPACE codes 0 / 1 / 3.
    // CODE 2 (SequentialFilemarks) is reserved — Layer 3a
    // rejects it at the API boundary.
    let lib = open_drive_test_lib("LIB_SP04");
    let policy = StaticAllowlist::new(["LIB_SP04"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_SP04")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let err = drive
            .space(5, SpaceKind::SequentialFilemarks)
            .expect_err("SequentialFilemarks must be refused");
        match err {
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(msg)),
                ..
            } => {
                assert!(
                    msg.contains("SequentialFilemarks"),
                    "error mentions the kind: {msg}"
                );
            }
            other => panic!("expected InvalidRequest(InvalidInput), got {other:?}"),
        }
    }

    // The SPACE CDBs (0x11 / 0x91) must NOT have gone out — the
    // rejection happens before the transport call.
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(
        !opcodes.contains(&0x11) && !opcodes.contains(&0x91),
        "no SPACE CDB on rejection: {opcodes:?}"
    );
}

#[test]
fn drive_handle_locate_transport_error_marks_parent_dirty() {
    let lib = open_drive_test_lib("LIB_LC02");
    let policy = StaticAllowlist::new(["LIB_LC02"]);

    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_LC02")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                Ok(Box::new(recorded) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                Ok(Box::new(FailFirstNoneWithTransportError::new(recorded))
                    as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let err = drive.locate(42).expect_err("LOCATE must fail at transport");
        assert!(
            matches!(
                err,
                crate::TapeIoError {
                    kind: crate::TapeIoErrorKind::Transport(_),
                    ..
                }
            ),
            "expected Transport, got {err:?}"
        );
    }
    assert!(handle.is_dirty());
    assert_eq!(handle.dirty_cause(), Some(DirtyCause::CompletionUnknown));
}

// =====================================================================
//  Layer 3a Step 9.6 — DriveHandle::read_block
// =====================================================================

/// FixtureTransport-like helper that returns custom bytes for
/// the first execute_in CDB matching `opcode`, then forwards.
/// Used to seed READ(6) responses with arbitrary byte content.
struct InjectBytesForOpcode<T: SgTransport> {
    inner: T,
    opcode: u8,
    payload: Option<Vec<u8>>,
}
impl<T: SgTransport> SgTransport for InjectBytesForOpcode<T> {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        if cdb[0] == self.opcode && self.payload.is_some() {
            let p = self.payload.take().unwrap();
            let n = p.len().min(buf.len());
            buf[..n].copy_from_slice(&p[..n]);
            return Ok(TransferOutcome::clean(n as u32));
        }
        self.inner.execute_in(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.inner.execute_none(cdb)
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_out(cdb, buf)
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}

/// Helper that fails the first READ(6) execute_in with a
/// custom CHECK CONDITION (sense + bytes_transferred), then
/// forwards subsequent calls.
struct FailFirstReadWithCheckCondition<T: SgTransport> {
    inner: T,
    sense: Option<Vec<u8>>,
    bytes_transferred: u32,
}
impl<T: SgTransport> SgTransport for FailFirstReadWithCheckCondition<T> {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        if cdb[0] == 0x08 && self.sense.is_some() {
            let sense = self.sense.take().unwrap();
            return Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: self.bytes_transferred,
            });
        }
        self.inner.execute_in(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.inner.execute_none(cdb)
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_out(cdb, buf)
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}

#[test]
fn drive_handle_read_block_happy_path_returns_full_count() {
    let lib = open_drive_test_lib("LIB_RD01");
    let policy = StaticAllowlist::new(["LIB_RD01"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_RD01")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    // Build the READ response payload: 1024 bytes of incrementing
    // pattern so the test can verify content.
    let payload: Vec<u8> = (0..1024).map(|i| (i & 0xFF) as u8).collect();
    let payload_clone = payload.clone();
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(InjectBytesForOpcode {
                    inner,
                    opcode: 0x08,
                    payload: Some(payload_clone.clone()),
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let mut buf = vec![0u8; 1024];
    let n = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.read_block(&mut buf).expect("READ ok")
    };
    assert_eq!(n, 1024);
    assert_eq!(&buf[..16], &payload[..16]);
    assert!(!handle.is_dirty());
}

#[test]
fn drive_handle_read_block_short_read_via_ili_positive_information() {
    // Variable-block: host buffer 4096, on-tape block 1024.
    // Drive raises CHECK CONDITION with VALID + ILI +
    // INFORMATION = +3072 (requested - actual). read_block must
    // return Ok(1024), NOT ReadBufferTooSmall.
    let lib = open_drive_test_lib("LIB_RD02");
    let policy = StaticAllowlist::new(["LIB_RD02"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_RD02")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    let mut sense = vec![0u8; 32];
    sense[0] = 0x80 | 0x70;
    sense[2] = 0x20; // ILI
    sense[3..7].copy_from_slice(&3072u32.to_be_bytes());
    sense[7] = 24;
    let sense_clone = sense.clone();
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(FailFirstReadWithCheckCondition {
                    inner,
                    sense: Some(sense_clone.clone()),
                    bytes_transferred: 1024,
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let mut buf = vec![0u8; 4096];
    let n = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.read_block(&mut buf).expect("short read is Ok")
    };
    assert_eq!(n, 1024, "actual = 4096 - 3072 = 1024");
    assert!(!handle.is_dirty());
}

#[test]
fn drive_handle_read_block_buffer_too_small_via_ili_negative_information() {
    // Variable-block: host buffer 1024, on-tape block 65536.
    // Drive raises CHECK CONDITION with VALID + ILI +
    // INFORMATION = -64512 (requested 1024 - actual 65536).
    // read_block must return ReadBufferTooSmall{ actual: 65536,
    // provided: 1024 }; snapshot stays clean.
    let lib = open_drive_test_lib("LIB_RD03");
    let policy = StaticAllowlist::new(["LIB_RD03"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_RD03")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    let mut sense = vec![0u8; 32];
    sense[0] = 0x80 | 0x70;
    sense[2] = 0x20; // ILI
    sense[3..7].copy_from_slice(&(-64_512i32 as u32).to_be_bytes());
    sense[7] = 24;
    let sense_clone = sense.clone();
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(FailFirstReadWithCheckCondition {
                    inner,
                    sense: Some(sense_clone.clone()),
                    bytes_transferred: 1024,
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let mut buf = vec![0u8; 1024];
    let err = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.read_block(&mut buf).expect_err("buffer too small")
    };
    match err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::ReadBufferTooSmall { actual, provided },
            ..
        } => {
            assert_eq!(actual, 65_536);
            assert_eq!(provided, 1024);
        }
        other => panic!("expected ReadBufferTooSmall, got {other:?}"),
    }
    assert!(
        !handle.is_dirty(),
        "ReadBufferTooSmall is not a transport error"
    );
}

#[test]
fn drive_handle_read_block_filemark_is_structured_boundary() {
    let lib = open_drive_test_lib("LIB_RD04");
    let policy = StaticAllowlist::new(["LIB_RD04"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_RD04")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    let mut sense = vec![0u8; 32];
    sense[0] = 0x80 | 0x70; // VALID + fixed-format current
    sense[2] = 0x80; // FILEMARK + NO SENSE
    sense[3..7].copy_from_slice(&1024u32.to_be_bytes()); // full residual at filemark
    sense[7] = 24;
    sense[12] = 0x00;
    sense[13] = 0x01;
    let sense_clone = sense.clone();

    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(FailFirstReadWithCheckCondition {
                    inner,
                    sense: Some(sense_clone.clone()),
                    bytes_transferred: 0,
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let mut buf = vec![0u8; 1024];
        drive.read_block(&mut buf).expect_err("filemark boundary")
    };

    assert!(matches!(
        err,
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::FilemarkEncountered,
            ..
        }
    ));
    assert!(
        !handle.is_dirty(),
        "READ filemark is a known boundary, not completion unknown"
    );
}

#[test]
fn drive_handle_rejects_client_side_cdb_bounds_before_dispatch() {
    let lib = open_drive_test_lib("LIB_LIMIT01");
    let policy = StaticAllowlist::new(["LIB_LIMIT01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_LIMIT01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let mut oversized_buf =
            vec![0u8; remanence_scsi::read_write::MAX_TRANSFER_LEN as usize + 1];

        assert_invalid_request_contains(
            drive
                .read_block(&mut oversized_buf)
                .expect_err("oversized READ buffer must be refused"),
            "READ(6)",
        );
        assert_invalid_request_contains(
            drive
                .write_block(&oversized_buf)
                .expect_err("oversized WRITE buffer must be refused"),
            "WRITE(6)",
        );
        assert_invalid_request_contains(
            drive
                .write_block_unpositioned(&oversized_buf)
                .expect_err("oversized unpositioned WRITE buffer must be refused"),
            "WRITE(6)",
        );
        assert_invalid_request_contains(
            drive
                .write_filemarks(remanence_scsi::write_filemarks::WRITE_FILEMARKS_6_MAX + 1)
                .expect_err("oversized WRITE FILEMARKS count must be refused"),
            "WRITE FILEMARKS(6)",
        );
    }

    let logged = log.borrow();
    assert!(
        !logged
            .iter()
            .any(|cdb| matches!(cdb.first().copied(), Some(0x08 | 0x0A | 0x10))),
        "limit failures must not dispatch tape data/filemark CDBs: {logged:?}"
    );
    assert!(
        !handle.is_dirty(),
        "client-side request validation is not a completion-unknown event"
    );
}

fn assert_invalid_request_contains(err: TapeIoError, needle: &str) {
    match err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(msg)),
            ..
        } => {
            assert!(msg.contains(needle), "{msg}");
        }
        other => panic!("expected InvalidRequest containing {needle:?}, got {other:?}"),
    }
}

// =====================================================================
//  Layer 3a Step 9.7 — DriveHandle::write_block + write_filemarks
// =====================================================================

/// Inject a CHECK CONDITION on the first WRITE(6) execute_out
/// (CDB 0x0A), then forward. Used to simulate near-EOM signals.
struct FailFirstWriteWithCheckCondition<T: SgTransport> {
    inner: T,
    sense: Option<Vec<u8>>,
    bytes_transferred: u32,
}
impl<T: SgTransport> SgTransport for FailFirstWriteWithCheckCondition<T> {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_in(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.inner.execute_none(cdb)
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        if cdb[0] == 0x0A && self.sense.is_some() {
            let sense = self.sense.take().unwrap();
            return Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: self.bytes_transferred,
            });
        }
        self.inner.execute_out(cdb, buf)
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}

#[test]
fn drive_handle_write_block_happy_path() {
    let lib = open_drive_test_lib("LIB_WR01");
    let policy = StaticAllowlist::new(["LIB_WR01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_WR01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rp_long_response(0, 0, 1),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let payload = vec![0xAAu8; 1_048_576]; // 1 MiB
    let outcome = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.write_block(&payload).expect("WRITE ok")
    };
    assert_eq!(outcome.bytes_written, 1_048_576);
    assert!(!outcome.early_warning);
    assert!(!outcome.end_of_medium);
    assert_eq!(outcome.position_after.lba, 1);

    // CDB log: 0x0A WRITE, then 0x34 READ POSITION.
    let logged = log.borrow();
    let opcodes: Vec<u8> = logged.iter().map(|c| c[0]).collect();
    assert!(opcodes.windows(2).any(|w| w == [0x0A, 0x34]));
    assert!(
        logged.windows(2).any(|w| {
            w[0] == remanence_scsi::read_write::build_write_variable_cdb(1_048_576)
                && w[1] == remanence_scsi::read_position::build_cdb_long().to_vec()
        }),
        "legacy single-block write must stay variable WRITE then inline RP: {logged:?}"
    );
    assert!(!handle.is_dirty());
}

fn fixed_residual_sense(residual: u32) -> Vec<u8> {
    let mut sense = vec![0u8; 32];
    sense[0] = 0x80 | 0x70;
    sense[2] = 0x00;
    sense[3..7].copy_from_slice(&residual.to_be_bytes());
    sense[7] = 24;
    sense
}

fn fixed_filemark_residual_sense(residual: u32) -> Vec<u8> {
    let mut sense = fixed_residual_sense(residual);
    sense[2] = 0x80;
    sense[12] = 0x00;
    sense[13] = 0x01;
    sense
}

fn fixed_ili_residual_sense(residual: u32) -> Vec<u8> {
    let mut sense = fixed_residual_sense(residual);
    sense[2] = 0x20;
    sense
}

enum HotWriteScript {
    Clean,
    CleanWithBytes(u32),
    CheckCondition(Vec<u8>),
    CheckConditionWithBytes(Vec<u8>, u32),
    Transport(&'static str),
}

enum HotPositionScript {
    Clean(u64),
    Transport(&'static str),
}

struct HotScriptTransport {
    identity_responses: VecDeque<Vec<u8>>,
    position_responses: VecDeque<HotPositionScript>,
    writes: VecDeque<HotWriteScript>,
    timeout: TimeoutClass,
    command_timeouts: Arc<Mutex<Vec<(Vec<u8>, TimeoutClass)>>>,
}

impl SgTransport for HotScriptTransport {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.command_timeouts
            .lock()
            .expect("timeout log")
            .push((cdb.to_vec(), self.timeout));
        if cdb[0] == 0x08 {
            return match self.writes.pop_front().expect("READ response scripted") {
                HotWriteScript::Clean => Ok(TransferOutcome::clean(buf.len() as u32)),
                HotWriteScript::CleanWithBytes(bytes_transferred) => {
                    Ok(TransferOutcome::clean(bytes_transferred))
                }
                HotWriteScript::CheckCondition(sense) => Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred: buf.len() as u32,
                }),
                HotWriteScript::CheckConditionWithBytes(sense, bytes_transferred) => {
                    Err(ScsiError::CheckCondition {
                        sense,
                        bytes_transferred,
                    })
                }
                HotWriteScript::Transport(message) => {
                    Err(ScsiError::Io(std::io::Error::other(message)))
                }
            };
        }
        let response = match cdb[0] {
            0x12 => self
                .identity_responses
                .pop_front()
                .expect("identity response scripted"),
            0x34 => match self
                .position_responses
                .pop_front()
                .expect("position response scripted")
            {
                HotPositionScript::Clean(lba) => rp_long_response(0, 0, lba),
                HotPositionScript::Transport(message) => {
                    return Err(ScsiError::Io(std::io::Error::other(message)))
                }
            },
            0x05 => rbl_response(0x00ff_ffff, 1),
            0x1a => mode_sense_response(4, false),
            _ => return Err(ScsiError::InvalidInput("unsupported scripted input CDB")),
        };
        let copied = response.len().min(buf.len());
        buf[..copied].copy_from_slice(&response[..copied]);
        Ok(TransferOutcome::clean(copied as u32))
    }

    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.command_timeouts
            .lock()
            .expect("timeout log")
            .push((cdb.to_vec(), self.timeout));
        if !matches!(cdb[0], 0x10 | 0x1e) {
            return Err(ScsiError::InvalidInput("unsupported scripted no-data CDB"));
        }
        match self.writes.pop_front().expect("no-data response scripted") {
            HotWriteScript::Clean => Ok(()),
            HotWriteScript::CleanWithBytes(_) => Ok(()),
            HotWriteScript::CheckCondition(sense) => Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: 0,
            }),
            HotWriteScript::CheckConditionWithBytes(sense, bytes_transferred) => {
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                })
            }
            HotWriteScript::Transport(message) => {
                Err(ScsiError::Io(std::io::Error::other(message)))
            }
        }
    }

    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.command_timeouts
            .lock()
            .expect("timeout log")
            .push((cdb.to_vec(), self.timeout));
        match self.writes.pop_front().expect("WRITE response scripted") {
            HotWriteScript::Clean => Ok(TransferOutcome::clean(buf.len() as u32)),
            HotWriteScript::CleanWithBytes(bytes_transferred) => {
                Ok(TransferOutcome::clean(bytes_transferred))
            }
            HotWriteScript::CheckCondition(sense) => Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: buf.len() as u32,
            }),
            HotWriteScript::CheckConditionWithBytes(sense, bytes_transferred) => {
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                })
            }
            HotWriteScript::Transport(message) => {
                Err(ScsiError::Io(std::io::Error::other(message)))
            }
        }
    }

    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.timeout = class;
    }
}

fn current_sense(key: u8, flags: u8, asc: u8, ascq: u8) -> Vec<u8> {
    let mut sense = vec![0u8; 32];
    sense[0] = 0x70;
    sense[2] = key | flags;
    sense[7] = 24;
    sense[12] = asc;
    sense[13] = ascq;
    sense
}

fn main_golden_commands(section: &str) -> Vec<(Vec<u8>, String, u64)> {
    let fixture: toml::Value = toml::from_str(include_str!(
        "../../../../fixtures/tape_io/main-v308b05e-command-streams.toml"
    ))
    .expect("main command-stream fixture parses");
    fixture[section]["commands"]
        .as_array()
        .expect("fixture section has commands")
        .iter()
        .map(|command| {
            let cdb = command["cdb"]
                .as_array()
                .expect("fixture command has cdb")
                .iter()
                .map(|byte| u8::try_from(byte.as_integer().expect("CDB byte integer")).unwrap())
                .collect();
            let class = command["timeout_class"]
                .as_str()
                .expect("fixture command has timeout class")
                .to_string();
            let timeout_ms = u64::try_from(
                command["current_timeout_ms"]
                    .as_integer()
                    .expect("fixture command has current timeout"),
            )
            .unwrap();
            (cdb, class, timeout_ms)
        })
        .collect()
}

#[test]
fn single_path_matches_main_golden_write_and_read_command_streams() {
    let config = TapeIoRuntimeConfig {
        write_batch_blocks: 4,
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut write_drive, write_log, _) = open_hot_script_drive(
        "LIB_MAIN_GOLDEN_WRITE",
        [10, 15],
        [HotWriteScript::Clean, HotWriteScript::Clean],
        config,
    );
    let write_cdb = remanence_scsi::read_write::build_write_fixed_cdb(4);
    write_drive
        .write_block_batch_pipelined(&[0xaa; 16], 4, &write_cdb)
        .expect("canonical fixed write");
    write_drive
        .write_filemarks_pipelined(1)
        .expect("canonical commit filemark");

    let (mut read_drive, read_log, _) = open_hot_script_drive(
        "LIB_MAIN_GOLDEN_READ",
        [20],
        [HotWriteScript::Clean],
        config,
    );
    let mut read_buffer = [0u8; 16];
    read_drive
        .read_block_batch(&mut read_buffer, 4, 4, 4)
        .expect("canonical fixed read");

    for (section, log) in [("write", write_log), ("read", read_log)] {
        let actual = log
            .lock()
            .expect("command log")
            .iter()
            .filter(|(cdb, _)| matches!(cdb[0], 0x08 | 0x0a | 0x10 | 0x34))
            .map(|(cdb, class)| {
                (
                    cdb.clone(),
                    format!("{class:?}"),
                    u64::from(class.duration_ms()),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, main_golden_commands(section), "{section} fixture");
    }
}

#[test]
fn pipelined_hot_loop_reasserts_tape_io_after_each_tripwire() {
    let config = TapeIoRuntimeConfig {
        staging_ring_buffers: 4,
        write_batch_blocks: 1,
        read_batch_blocks: 1,
        position_check_bytes: 4,
    };
    let (mut drive, timeouts, _) = open_hot_script_drive(
        "LIB_HOT_TIMEOUT",
        [10, 11, 12],
        [HotWriteScript::Clean, HotWriteScript::Clean],
        config,
    );
    let cdb = remanence_scsi::read_write::build_write_fixed_cdb(1);
    drive
        .write_block_batch_pipelined(&[1; 4], 4, &cdb)
        .expect("first hot write and tripwire");
    drive
        .write_block_batch_pipelined(&[2; 4], 4, &cdb)
        .expect("second hot write self-heals timeout after RP");

    let data_path = timeouts
        .lock()
        .expect("timeout log")
        .iter()
        .filter(|(cdb, _)| matches!(cdb[0], 0x0a | 0x34))
        .map(|(cdb, timeout)| (cdb[0], *timeout))
        .collect::<Vec<_>>();
    assert_eq!(
        data_path,
        vec![
            (0x34, TimeoutClass::TapeStatus),
            (0x0a, TimeoutClass::TapeIo),
            (0x34, TimeoutClass::TapeStatus),
            (0x0a, TimeoutClass::TapeIo),
            (0x34, TimeoutClass::TapeStatus),
        ]
    );
    assert_eq!(TimeoutClass::TapeIo.duration_ms(), 3_600_000);
    assert_eq!(drive.pipelined_write_diagnostics().good_commands, 2);
}

#[test]
fn pipelined_good_accounting_survives_tripwire_mismatch() {
    let config = TapeIoRuntimeConfig {
        write_batch_blocks: 1,
        read_batch_blocks: 1,
        position_check_bytes: 4,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_HOT_MISMATCH",
        [10, 12],
        [HotWriteScript::Clean],
        config,
    );
    let cdb = remanence_scsi::read_write::build_write_fixed_cdb(1);
    let err = drive
        .write_block_batch_pipelined(&[1; 4], 4, &cdb)
        .expect_err("tripwire mismatch follows a GOOD data completion");
    match err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::GoodWriteTripwire { outcome, cause },
            ..
        } => {
            assert_eq!(outcome.records_written, 1);
            assert!(cause.to_string().contains("position drift"));
        }
        other => panic!("expected split GOOD/tripwire outcome, got {other}"),
    }
    let diagnostics = drive.pipelined_write_diagnostics();
    assert_eq!(diagnostics.good_commands, 1);
    assert_eq!(diagnostics.good_records, 1);
    assert_eq!(diagnostics.good_bytes, 4);
    assert!(drive.expected_position.is_none());
    assert!(!drive.pending_pipeline_audits.is_empty());
}

#[test]
fn fixed_batch_good_short_residual_is_uncommittable_before_cursor_advance() {
    let config = TapeIoRuntimeConfig {
        write_batch_blocks: 4,
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };

    for pipelined in [false, true] {
        let serial = if pipelined {
            "LIB_SHORT_GOOD_PIPELINED"
        } else {
            "LIB_SHORT_GOOD_BATCH"
        };
        let (mut drive, _, audit) =
            open_hot_script_drive(serial, [10], [HotWriteScript::CleanWithBytes(15)], config);
        let cdb = remanence_scsi::read_write::build_write_fixed_cdb(4);
        let error = if pipelined {
            drive.write_block_batch_pipelined(&[0xA5; 16], 4, &cdb)
        } else {
            drive.write_block_batch(&[0xA5; 16], 4)
        }
        .expect_err("GOOD completion with a short residual must not advance the cursor");

        assert!(matches!(
            error,
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::PartialBatchUncommittable {
                    requested_records: 4,
                    written_records: 3,
                    requested_bytes: 16,
                    written_bytes: 15,
                    end_of_medium: false,
                    sense: None,
                },
                ..
            }
        ));
        assert!(
            drive.expected_position.is_none(),
            "short transfer must invalidate arithmetic position"
        );
        assert!(
            !drive.position_known,
            "short transfer leaves position unknown"
        );
        if pipelined {
            assert_eq!(
                drive.pipelined_write_diagnostics().good_commands,
                0,
                "short transfer must not enter GOOD pipeline accounting"
            );
            assert!(
                !drive.pending_pipeline_audits.is_empty(),
                "pipelined short transfer must retain its deferred error audit"
            );
        } else {
            let events = audit.lock().expect("audit events");
            assert!(matches!(
                events.as_slice(),
                [
                    CapturedEvent::Started {
                        op: AuditOp::TapeWrite { len: 16, .. },
                        ..
                    },
                    CapturedEvent::FinishedScsiError {
                        op: AuditOp::TapeWrite { len: 16, .. },
                        summary,
                    },
                ] if summary.contains("partial fixed batch uncommittable")
            ));
        }
    }
}

#[test]
fn unpositioned_write_rejects_nonexact_bytes_before_success_audit() {
    let config = TapeIoRuntimeConfig::default();
    for (serial, script, expect_sense, reported_bytes) in [
        (
            "LIB_SHORT_GOOD_UNPOSITIONED",
            HotWriteScript::CleanWithBytes(15),
            false,
            15,
        ),
        (
            "LIB_SHORT_EW_UNPOSITIONED",
            HotWriteScript::CheckConditionWithBytes(current_sense(0x00, 0x40, 0, 0), 15),
            true,
            15,
        ),
        (
            "LIB_OVERLONG_GOOD_UNPOSITIONED",
            HotWriteScript::CleanWithBytes(17),
            false,
            17,
        ),
        (
            "LIB_OVERLONG_EW_UNPOSITIONED",
            HotWriteScript::CheckConditionWithBytes(current_sense(0x00, 0x40, 0, 0), 17),
            true,
            17,
        ),
    ] {
        let (mut drive, _, audit) = open_hot_script_drive(serial, [], [script], config);
        let error = drive
            .write_block_unpositioned(&[0xA5; 16])
            .expect_err("nonexact unpositioned completion must fail");

        match error {
            crate::TapeIoError {
                kind:
                    crate::TapeIoErrorKind::PartialBatchUncommittable {
                        requested_records,
                        written_records,
                        requested_bytes,
                        written_bytes,
                        end_of_medium,
                        sense,
                    },
                ..
            } => {
                assert_eq!(requested_records, 1);
                assert_eq!(written_records, u32::from(reported_bytes >= 16));
                assert_eq!(requested_bytes, 16);
                assert_eq!(written_bytes, reported_bytes);
                assert!(!end_of_medium);
                assert_eq!(sense.is_some(), expect_sense);
            }
            other => panic!("expected partial completion error, got {other:?}"),
        }
        assert!(drive.expected_position.is_none());
        assert!(!drive.position_known);
        let events = audit.lock().expect("audit events");
        assert!(matches!(
            events.as_slice(),
            [
                CapturedEvent::Started {
                    op: AuditOp::TapeWrite { len: 16, .. },
                    ..
                },
                CapturedEvent::FinishedScsiError {
                    op: AuditOp::TapeWrite { len: 16, .. },
                    summary,
                },
            ] if summary.contains("partial fixed batch uncommittable")
        ));
    }

    let (mut drive, _, audit) = open_hot_script_drive(
        "LIB_FULL_EW_UNPOSITIONED",
        [],
        [HotWriteScript::CheckConditionWithBytes(
            current_sense(0x00, 0x40, 0, 0),
            16,
        )],
        config,
    );
    let outcome = drive
        .write_block_unpositioned(&[0x5A; 16])
        .expect("full-byte early warning remains successful");
    assert_eq!(outcome.bytes_written, 16);
    assert!(outcome.early_warning);
    assert!(!outcome.end_of_medium);
    assert!(matches!(
        audit.lock().expect("audit events").as_slice(),
        [
            CapturedEvent::Started {
                op: AuditOp::TapeWrite { len: 16, .. },
                ..
            },
            CapturedEvent::FinishedSuccess {
                op: AuditOp::TapeWrite { len: 16, .. },
                ..
            },
        ]
    ));
}

#[test]
fn recovered_error_matrix_preserves_current_success_and_rejects_terminal_or_deferred() {
    let config = TapeIoRuntimeConfig {
        write_batch_blocks: 4,
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let recovered = current_sense(0x01, 0, 0, 0);
    let (mut drive, _, audit) = open_hot_script_drive(
        "LIB_RECOVERED",
        [10],
        [HotWriteScript::CheckCondition(recovered.clone())],
        config,
    );
    let cdb = remanence_scsi::read_write::build_write_fixed_cdb(4);
    let outcome = drive
        .write_block_batch_pipelined(&[1; 16], 4, &cdb)
        .expect("plain current recovered error is successful");
    assert_eq!(outcome.records_written, 4);

    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_RECOVERED_EOM_PARTIAL",
        [50, 52],
        [HotWriteScript::CheckCondition(current_sense(
            0x01, 0x40, 0, 0,
        ))],
        config,
    );
    let err = drive
        .write_block_batch_pipelined(&[5; 16], 4, &cdb)
        .expect_err("partial recovered EOM is safety-relevant");
    assert!(err
        .to_string()
        .contains("partial fixed batch uncommittable"));
    assert!(audit
        .lock()
        .expect("audit")
        .iter()
        .any(|event| matches!(event, CapturedEvent::FinishedRecovered { sense, .. } if sense == &recovered)));

    let recovered_eom = current_sense(0x01, 0x40, 0, 0);
    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_RECOVERED_EOM",
        [20, 24],
        [HotWriteScript::CheckCondition(recovered_eom)],
        config,
    );
    let outcome = drive
        .write_block_batch_pipelined(&[2; 16], 4, &cdb)
        .expect("full recovered EOM is early warning");
    assert!(outcome.early_warning);
    assert!(!outcome.end_of_medium);
    assert_eq!(outcome.records_written, 4);

    for (serial, mut sense) in [
        ("LIB_RECOVERED_ILI", current_sense(0x01, 0x20, 0, 0)),
        ("LIB_RECOVERED_FM", current_sense(0x01, 0x80, 0, 1)),
    ] {
        sense[0] |= 0x80;
        let (mut drive, _, _) = open_hot_script_drive(
            serial,
            [30],
            [HotWriteScript::CheckCondition(sense)],
            config,
        );
        assert!(matches!(
            drive.write_block_batch_pipelined(&[3; 16], 4, &cdb),
            Err(crate::TapeIoError {
                kind: crate::TapeIoErrorKind::PartialBatchUncommittable { .. },
                ..
            })
        ));
    }

    for (serial, response_code) in [("LIB_DEFERRED_71", 0x71), ("LIB_DEFERRED_73", 0x73)] {
        let mut sense = current_sense(0x01, 0, 0, 0);
        sense[0] = response_code;
        let (mut drive, _, _) = open_hot_script_drive(
            serial,
            [40],
            [HotWriteScript::CheckCondition(sense)],
            config,
        );
        assert!(matches!(
            drive.write_block_batch_pipelined(&[4; 16], 4, &cdb),
            Err(crate::TapeIoError {
                kind: crate::TapeIoErrorKind::Transport(_),
                ..
            })
        ));
    }
}

#[test]
fn reset_unit_attention_same_handle_recovers_via_mode_and_position_reverification() {
    let config = TapeIoRuntimeConfig {
        write_batch_blocks: 1,
        read_batch_blocks: 1,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let reset = current_sense(0x06, 0, 0x29, 0x02);
    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_RESET_UA",
        [10, 11],
        [HotWriteScript::Clean, HotWriteScript::CheckCondition(reset)],
        config,
    );
    drive.validated_fixed_block_size = Some(4);
    let cdb = remanence_scsi::read_write::build_write_fixed_cdb(1);
    drive
        .write_block_batch_pipelined(&[1; 4], 4, &cdb)
        .expect("GOOD batch before reset");
    assert!(matches!(
        drive.write_block_batch_pipelined(&[2; 4], 4, &cdb),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::StateInvalidatingReset(_),
            ..
        })
    ));
    assert!(drive.expected_position.is_none());
    assert_eq!(drive.validated_fixed_block_size, None);
    assert_eq!(drive.mode_reverification_required, Some(4));
    assert!(drive.write_block_batch_pipelined(&[3; 4], 4, &cdb).is_err());

    drive
        .reverify_invalidated_state()
        .expect("same daemon-lifetime handle re-verifies MODE and position");
    assert_eq!(drive.mode_reverification_required, None);
    assert!(drive.position_known);
}

/// PREVENT and ALLOW must revoke the same cached state as a reset during data I/O.
fn check_removal_reset_recovery(prevent: bool) {
    // Exercise automatic recovery and both orders of partial recovery. Neither
    // mode nor position alone is sufficient to dispatch another data command.
    for mode_first in [None, Some(true), Some(false)] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let transport = HotScriptTransport {
            identity_responses: VecDeque::from([lto9_inquiry(), vpd80_response("DRV_RESET")]),
            position_responses: [10, 10, 10]
                .into_iter()
                .map(HotPositionScript::Clean)
                .collect(),
            writes: [
                HotWriteScript::CheckCondition(current_sense(0x06, 0, 0x29, 0x02)),
                HotWriteScript::Clean,
                HotWriteScript::Clean,
            ]
            .into_iter()
            // PREVENT owns an ALLOW even when its completion is uncertain.
            .chain(prevent.then_some(HotWriteScript::Clean))
            .collect(),
            timeout: TimeoutClass::Inquiry,
            command_timeouts: Arc::clone(&log),
        };
        let mut drive = DriveHandle::open_standalone_with_transport(
            Path::new("/dev/sg-reset"),
            Box::new(transport),
            &StaticAllowlist::new(["DRV_RESET"]),
        )
        .unwrap();
        drive.position_check_bytes = 0;
        drive.read_config().unwrap();
        drive.position().unwrap();
        let generation = drive.identity_generation();
        let result = if prevent {
            drive.prevent_medium_removal()
        } else {
            drive.allow_medium_removal()
        };
        assert!(matches!(
            result,
            Err(crate::DriveOpError {
                kind: crate::DriveOpErrorKind::ScsiError(ScsiError::CheckCondition { .. }),
                ..
            })
        ));
        assert!(drive.identity_generation() > generation);
        assert!(!drive.position_known);
        assert!(drive.expected_position.is_none());
        assert_eq!(drive.validated_fixed_block_size, None);
        assert_eq!(drive.mode_reverification_required, Some(4));

        let cdb = remanence_scsi::read_write::build_write_fixed_cdb(1);
        let assert_data_blocked = |drive: &mut DriveHandle| {
            // Even a fresh generation cannot bypass reset-invalidated state.
            drive
                .bind_identity_generation(drive.identity_generation())
                .unwrap();
            let before = log.lock().unwrap().len();
            assert!(matches!(
                drive.read_block_batch(&mut [0; 4], 4, 1, 1),
                Err(crate::TapeIoError {
                    kind: crate::TapeIoErrorKind::InvalidRequest(_),
                    ..
                })
            ));
            assert!(matches!(
                drive.write_block_batch_pipelined(&[0; 4], 4, &cdb),
                Err(crate::TapeIoError {
                    kind: crate::TapeIoErrorKind::InvalidRequest(_),
                    ..
                })
            ));
            assert_eq!(
                log.lock().unwrap().len(),
                before,
                "blocked data must not reach transport"
            );
        };
        assert_data_blocked(&mut drive);
        let recovery_start = log.lock().unwrap().len();
        match mode_first {
            None => drive.reverify_invalidated_state().unwrap(),
            Some(true) => {
                drive.read_config().unwrap();
                assert_data_blocked(&mut drive);
                drive.position().unwrap();
            }
            Some(false) => {
                drive.position().unwrap();
                assert_data_blocked(&mut drive);
                drive.reverify_invalidated_state().unwrap();
            }
        }
        assert_eq!(drive.mode_reverification_required, None);
        assert_eq!(drive.validated_fixed_block_size, Some(4));
        assert!(drive.position_known);
        let recovery_commands: Vec<_> = log.lock().unwrap()[recovery_start..]
            .iter()
            .map(|(cdb, _)| cdb[0])
            .collect();
        assert!(recovery_commands.contains(&0x1a), "MODE SENSE required");
        assert!(recovery_commands.contains(&0x34), "READ POSITION required");
        drive
            .bind_identity_generation(drive.identity_generation())
            .unwrap();
        drive.read_block_batch(&mut [0; 4], 4, 1, 1).unwrap();
        drive.write_block_batch_pipelined(&[0; 4], 4, &cdb).unwrap();
        let before_drop = log.lock().unwrap().len();
        drop(drive);
        let commands = log.lock().unwrap();
        assert_eq!(commands.len(), before_drop + usize::from(prevent));
        if prevent {
            assert_eq!(
                commands.last().unwrap().0,
                remanence_scsi::prevent_allow::build_cdb(false)
            );
        }
    }
}

#[test]
fn prevent_removal_reset_ua_requires_mode_and_position_reverification() {
    check_removal_reset_recovery(true);
}

#[test]
fn allow_removal_reset_ua_requires_mode_and_position_reverification() {
    check_removal_reset_recovery(false);
}

#[test]
fn completion_unknown_read_requires_explicit_position_proof_before_reuse() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 1,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_READ_TRANSPORT_RECOVERY",
        [10, 10],
        [
            HotWriteScript::Transport("first READ completion unknown"),
            HotWriteScript::Clean,
        ],
        config,
    );
    drive.validated_fixed_block_size = Some(4);
    let mut buffer = [0u8; 4];
    assert!(matches!(
        drive.read_block_batch(&mut buffer, 4, 1, 1),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::Transport(_),
            ..
        })
    ));
    assert_eq!(drive.mode_reverification_required, None);
    assert!(matches!(
        drive.read_block_batch(&mut buffer, 4, 1, 1),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::InvalidRequest(_),
            ..
        })
    ));
    drive.position().expect("explicit READ POSITION proof");
    let outcome = drive
        .read_block_batch(&mut buffer, 4, 1, 1)
        .expect("read resumes only after explicit position proof");
    assert_eq!(outcome.records_read, 1);
}

#[test]
fn fixed_read_ili_withholds_data_invalidates_cursor_and_blocks_cached_reuse() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut drive, commands, _) = open_hot_script_drive(
        "LIB_READ_ILI",
        [10, 12],
        [
            HotWriteScript::CheckCondition(fixed_ili_residual_sense(2)),
            HotWriteScript::Clean,
        ],
        config,
    );
    let mut buffer = [0xa5; 16];

    let error = drive.read_block_batch(&mut buffer, 4, 4, 4).unwrap_err();
    assert_eq!(error.check_condition_transfer().unwrap().1, 8);
    assert!(drive.expected_position.is_none());
    assert!(!drive.position_known);
    assert!(matches!(
        drive.read_block_batch(&mut buffer, 4, 4, 4),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::InvalidRequest(_),
            ..
        })
    ));
    assert_eq!(
        commands
            .lock()
            .expect("command log")
            .iter()
            .filter(|(cdb, _)| cdb[0] == 0x08)
            .count(),
        1,
        "no staged or cached-position READ may issue after ILI"
    );

    drive.position().expect("explicit device position proof");
    let outcome = drive
        .read_block_batch(&mut buffer, 4, 4, 4)
        .expect("read after explicit proof");
    assert_eq!(outcome.records_read, 4);
}

#[test]
fn fixed_read_ili_before_any_record_also_invalidates_and_stops() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut drive, commands, _) = open_hot_script_drive(
        "LIB_READ_ILI_ZERO",
        [10],
        [HotWriteScript::CheckCondition(fixed_ili_residual_sense(4))],
        config,
    );
    let mut buffer = [0xa5; 16];

    let error = drive.read_block_batch(&mut buffer, 4, 4, 4).unwrap_err();
    assert_eq!(error.check_condition_transfer().unwrap().1, 0);
    assert!(drive.expected_position.is_none());
    assert!(matches!(
        drive.read_block_batch(&mut buffer, 4, 4, 4),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::InvalidRequest(_),
            ..
        })
    ));
    assert_eq!(
        commands
            .lock()
            .expect("command log")
            .iter()
            .filter(|(cdb, _)| cdb[0] == 0x08)
            .count(),
        1
    );
}

#[test]
fn recovered_fixed_read_with_valid_nonzero_residual_is_completion_unknown() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let mut recovered = fixed_residual_sense(2);
    recovered[2] = 0x01;
    let (mut drive, _, audit) = open_hot_script_drive(
        "LIB_READ_RECOVERED_RESIDUAL",
        [10],
        [HotWriteScript::CheckCondition(recovered.clone())],
        config,
    );
    let mut buffer = [0xa5; 16];

    assert!(matches!(
        drive.read_block_batch(&mut buffer, 4, 4, 4),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::Transport(_),
            ..
        })
    ));
    assert!(!audit.lock().expect("audit").iter().any(|event| {
        matches!(event, CapturedEvent::FinishedRecovered { sense, .. } if sense == &recovered)
    }));
}

#[test]
fn deferred_recovered_fixed_read_is_always_completion_unknown() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    for (serial, response_code) in [
        ("LIB_READ_DEFERRED_71", 0x71),
        ("LIB_READ_DEFERRED_73", 0x73),
    ] {
        let mut sense = fixed_residual_sense(0);
        sense[0] = 0x80 | response_code;
        sense[2] = 0x01;
        let (mut drive, _, _) = open_hot_script_drive(
            serial,
            [10],
            [HotWriteScript::CheckCondition(sense)],
            config,
        );
        let mut buffer = [0xa5; 16];
        assert!(matches!(
            drive.read_block_batch(&mut buffer, 4, 4, 4),
            Err(crate::TapeIoError {
                kind: crate::TapeIoErrorKind::Transport(_),
                ..
            })
        ));
        assert!(drive.expected_position.is_none());
    }
}

#[test]
fn fixed_read_filemark_valid_residual_overrides_transport_count() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_READ_FILEMARK_BYTES",
        [10],
        [HotWriteScript::CheckConditionWithBytes(
            fixed_filemark_residual_sense(2),
            4,
        )],
        config,
    );
    let mut buffer = [0xa5; 16];

    let outcome = drive.read_block_batch(&mut buffer, 4, 4, 4).unwrap();
    assert_eq!(outcome.bytes_read, 8);
    assert_eq!(outcome.records_read, 2);
    assert!(outcome.filemark);
    assert_eq!(drive.known_position().unwrap().lba, 13);
}

#[test]
fn fixed_read_recovered_full_cannot_claim_bytes_transport_did_not_move() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_READ_RECOVERED_BYTES",
        [10],
        [HotWriteScript::CheckConditionWithBytes(
            current_sense(0x01, 0, 0, 0),
            12,
        )],
        config,
    );
    let mut buffer = [0xa5; 16];

    assert!(matches!(
        drive.read_block_batch(&mut buffer, 4, 4, 4),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::Transport(_),
            ..
        })
    ));
}

fn write_residual_claim_is_completion_unknown(
    serial: &'static str,
    pipelined: bool,
    sense: Vec<u8>,
    bytes_transferred: u32,
) -> bool {
    let config = TapeIoRuntimeConfig {
        write_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut drive, _, _) = open_hot_script_drive(
        serial,
        [10],
        [HotWriteScript::CheckConditionWithBytes(
            sense,
            bytes_transferred,
        )],
        config,
    );
    let result = if pipelined {
        let cdb = remanence_scsi::read_write::build_write_fixed_cdb(4);
        drive.write_block_batch_pipelined(&[0x5a; 16], 4, &cdb)
    } else {
        drive.write_block_batch(&[0x5a; 16], 4)
    };
    matches!(
        result,
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::Transport(_),
            ..
        })
    )
}

#[test]
fn both_write_funnels_reject_recovered_full_residual_claim_mismatch() {
    for (serial, pipelined) in [
        ("LIB_WRITE_RECOVERED_ORD", false),
        ("LIB_WRITE_RECOVERED_PIPE", true),
    ] {
        assert!(write_residual_claim_is_completion_unknown(
            serial,
            pipelined,
            current_sense(0x01, 0, 0, 0),
            12,
        ));
    }
}

/// Synthetic CHECK CONDITION: SG disagreement cannot replace valid sense;
/// partial writes still fail closed and report the sense-proved prefix.
#[test]
fn both_write_funnels_prefer_valid_sense_to_conflicting_host_counts() {
    for pipelined in [false, true] {
        for host_bytes in [0, 8] {
            let config = TapeIoRuntimeConfig {
                write_batch_blocks: 4,
                position_check_bytes: 0,
                ..TapeIoRuntimeConfig::default()
            };
            let (mut drive, _, _) = open_hot_script_drive(
                "LIB_WRITE_SENSE_PRIORITY",
                [10],
                [HotWriteScript::CheckConditionWithBytes(
                    fixed_residual_sense(1),
                    host_bytes,
                )],
                config,
            );
            let _context = drive.scoped_outcome_context(crate::outcome::OperationContext {
                phase: crate::outcome::Phase::Append,
                region: crate::outcome::Region::AtOrAfterCursor(10),
                ..Default::default()
            });
            let result = if pipelined {
                drive.write_block_batch_pipelined(
                    &[0x5a; 16],
                    4,
                    &remanence_scsi::read_write::build_write_fixed_cdb(4),
                )
            } else {
                drive.write_block_batch(&[0x5a; 16], 4)
            };
            let error = result.unwrap_err();
            assert!(matches!(
                error.kind,
                crate::TapeIoErrorKind::PartialBatchUncommittable {
                    written_records: 3,
                    written_bytes: 12,
                    ..
                }
            ));
            assert_eq!(
                error.outcome().evidence.host_transferred_bytes,
                Some(u64::from(host_bytes))
            );
            assert_eq!(error.outcome().evidence.transferred_bytes, Some(12));
            assert_eq!(
                error.outcome().effect,
                crate::outcome::Effect::WriteFence(crate::outcome::FenceCause::PartialBatch)
            );
        }
    }
}

#[test]
fn write_residual_helper_is_one_sided_and_entry_point_decisions_match() {
    for (suffix, sense, bytes_transferred) in [
        ("RECOVERED", current_sense(0x01, 0, 0, 0), 16),
        ("PARTIAL", fixed_residual_sense(1), 12),
    ] {
        let ordinary = write_residual_claim_is_completion_unknown(
            if suffix == "RECOVERED" {
                "LIB_WRITE_PASS_REC_ORD"
            } else {
                "LIB_WRITE_PASS_PART_ORD"
            },
            false,
            sense.clone(),
            bytes_transferred,
        );
        let pipelined = write_residual_claim_is_completion_unknown(
            if suffix == "RECOVERED" {
                "LIB_WRITE_PASS_REC_PIPE"
            } else {
                "LIB_WRITE_PASS_PART_PIPE"
            },
            true,
            sense,
            bytes_transferred,
        );
        assert_eq!(ordinary, pipelined, "helper parity for {suffix}");
        assert!(!ordinary, "valid one-sided claim must not spuriously fail");
    }
}

#[test]
fn fixed_read_recovered_full_with_unset_valid_passes_vacuously() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_READ_RECOVERED_VACUOUS",
        [10],
        [HotWriteScript::CheckConditionWithBytes(
            current_sense(0x01, 0, 0, 0),
            16,
        )],
        config,
    );
    let mut buffer = [0xa5; 16];

    let outcome = drive
        .read_block_batch(&mut buffer, 4, 4, 4)
        .expect("full recovered READ fits transport byte count");
    assert_eq!(outcome.records_read, 4);
    assert_eq!(outcome.bytes_read, 16);
}

#[test]
fn write_eom_position_arbitration_ignores_helper_mismatch_and_records_diagnostic() {
    let config = TapeIoRuntimeConfig {
        write_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    for (serial, pipelined) in [
        ("LIB_WRITE_EOM_DIAG_ORD", false),
        ("LIB_WRITE_EOM_DIAG_PIPE", true),
    ] {
        let (mut drive, _, _) = open_hot_script_drive(
            serial,
            [10, 14],
            [HotWriteScript::CheckConditionWithBytes(
                current_sense(0x01, 0x40, 0, 0),
                0,
            )],
            config,
        );
        let outcome = if pipelined {
            let cdb = remanence_scsi::read_write::build_write_fixed_cdb(4);
            drive
                .write_block_batch_pipelined(&[0x5a; 16], 4, &cdb)
                .expect("position-proven pipelined EOM remains landed")
        } else {
            drive
                .write_block_batch(&[0x5a; 16], 4)
                .expect("position-proven ordinary EOM remains landed")
        };
        assert_eq!(outcome.records_written, 4);
        assert!(outcome.early_warning);
        let evidence = &drive.last_command_outcome().unwrap().evidence;
        assert_eq!(evidence.host_transferred_bytes, Some(0));
        assert_eq!(evidence.transferred_bytes, Some(16));
        assert_eq!(evidence.records_transferred, Some(4));
        assert_eq!(
            drive
                .pipelined_write_diagnostics()
                .residual_claim_mismatches,
            1
        );
    }
}

#[test]
/// GOOD fixed reads must match the selected batch before any success accounting.
fn fixed_read_good_requires_exact_transfer_before_cursor_advance() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 8,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    for bytes_transferred in [0, 8, 15, 17, 16] {
        let (mut drive, commands, audit) = open_hot_script_drive(
            "LIB_READ_GOOD_LENGTH",
            [10],
            [HotWriteScript::CleanWithBytes(bytes_transferred)],
            config,
        );
        drive.position().expect("seed known cursor");
        audit.lock().expect("audit events").clear();
        let result = drive.read_block_batch(&mut [0xa5; 32], 4, 8, 4);
        let diagnostics = drive.pipelined_read_diagnostics();
        assert_eq!(diagnostics.ioctl_samples, 1);
        if bytes_transferred == 16 {
            let outcome = result.expect("exact selected transfer succeeds");
            assert_eq!(outcome.records_read, 4);
            assert_eq!(outcome.bytes_read, 16);
            assert_eq!(outcome.position_after.lba, 14);
            assert_eq!(drive.expected_position.expect("known cursor").lba, 14);
            assert!(drive.position_known);
            assert!(!lock_drive_shared(&drive.shared).dirty.is_dirty());
            assert_eq!(diagnostics.good_commands, 1);
            assert_eq!(diagnostics.good_records, 4);
            assert_eq!(diagnostics.good_bytes, 16);
            assert_eq!(diagnostics.accounting_samples, 1);
        } else {
            let error = result.expect_err("nonexact GOOD must fail closed");
            assert!(error.is_completion_unknown());
            assert!(matches!(
                error,
                crate::TapeIoError { kind: crate::TapeIoErrorKind::GoodReadLengthMismatch {
                    requested_bytes: 16,
                    bytes_transferred: actual,
                }, .. } if actual == bytes_transferred
            ));
            assert!(drive.expected_position.is_none());
            assert!(!drive.position_known);
            assert!(lock_drive_shared(&drive.shared).dirty.is_dirty());
            assert_eq!(drive.bytes_since_position_check, 0);
            assert_eq!(diagnostics.good_commands, 0);
            assert_eq!(diagnostics.good_records, 0);
            assert_eq!(diagnostics.good_bytes, 0);
            assert_eq!(diagnostics.accounting_samples, 0);
            assert!(matches!(
                audit.lock().expect("audit events").as_slice(),
                [
                    CapturedEvent::Started { op: AuditOp::TapeRead { len: 16, .. }, .. },
                    CapturedEvent::FinishedScsiError { op: AuditOp::TapeRead { len: 16, .. }, summary },
                ] if summary.contains("completion unknown")
            ));
            assert!(matches!(
                drive.read_block_batch(&mut [0; 16], 4, 4, 4),
                Err(crate::TapeIoError {
                    kind: crate::TapeIoErrorKind::InvalidRequest(_),
                    ..
                })
            ));
        }
        assert_eq!(
            commands
                .lock()
                .expect("command log")
                .iter()
                .filter(|(cdb, _)| cdb[0] == 0x08)
                .count(),
            1,
            "no retry or extra reader"
        );
    }
}

#[test]
fn fixed_read_cadence_histograms_and_batch_effectiveness_are_populated() {
    let config = TapeIoRuntimeConfig {
        read_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_READ_DIAGNOSTICS",
        [20],
        [HotWriteScript::Clean, HotWriteScript::Clean],
        config,
    );
    drive.reset_pipelined_diagnostics();
    let mut buffer = [0u8; 16];
    drive
        .read_block_batch(&mut buffer, 4, 4, 4)
        .expect("first batch");
    drive
        .read_block_batch(&mut buffer, 4, 4, 4)
        .expect("second batch");

    let diagnostics = drive.pipelined_read_diagnostics();
    assert_eq!(diagnostics.ioctl_samples, 2);
    assert_eq!(diagnostics.gap_samples, 1);
    assert_eq!(diagnostics.good_commands, 2);
    assert_eq!(diagnostics.good_records, 8);
    assert_eq!(diagnostics.good_bytes, 32);
    assert_eq!(diagnostics.accounting_samples, 2);
    assert_eq!(diagnostics.first_60s_ioctl_samples, 2);
    assert_eq!(diagnostics.steady_window_seconds, 5);
    assert_eq!(diagnostics.steady_threshold_percent, 80);
    assert_eq!(diagnostics.ramp_observation_seconds, 300);
    assert!(!diagnostics.steady_reached);
}

#[test]
fn pipeline_histogram_keeps_exact_mean_beside_bucketed_percentiles() {
    let mut histogram = PipelineHistogram::default();
    histogram.record(11);
    histogram.record(39);

    assert_eq!(histogram.mean(), 25);
    assert_eq!(histogram.percentile(50, 100), 25);
    assert_eq!(histogram.percentile(95, 100), 50);
}

#[test]
fn eom_write_with_failed_position_arbitration_preserves_write_audit_and_classification() {
    let config = TapeIoRuntimeConfig {
        write_batch_blocks: 4,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let sense = fixed_residual_sense(2);
    let mut eom_sense = sense.clone();
    eom_sense[2] |= 0x40;
    let (mut drive, _, audit) = open_hot_script_drive_with_positions(
        "LIB_EOM_RP_FAILURE",
        [
            HotPositionScript::Clean(10),
            HotPositionScript::Transport("arbitration READ POSITION failed"),
        ],
        [HotWriteScript::CheckCondition(eom_sense.clone())],
        config,
    );
    let cdb = remanence_scsi::read_write::build_write_fixed_cdb(4);
    let error = drive
        .write_block_batch_pipelined(&[7; 16], 4, &cdb)
        .expect_err("EOM WRITE and arbitration RP both fail");
    assert!(matches!(
        error,
        crate::TapeIoError { kind: crate::TapeIoErrorKind::WriteFailureWithPositionError { ref write_error, ref position_error }, .. }
            if matches!(write_error.as_ref(), crate::TapeIoError { kind: crate::TapeIoErrorKind::PartialBatchUncommittable {
                requested_records: 4,
                written_records: 2,
                ..
            }, .. }) && position_error.to_string().contains("arbitration READ POSITION failed")
    ));
    drive.flush_pending_pipeline_audit();
    let audit = audit.lock().expect("audit");
    assert!(audit.iter().any(|event| matches!(
        event,
        CapturedEvent::FinishedScsiError {
            op: AuditOp::TapeWrite { .. },
            summary,
        } if summary.contains("partial fixed batch uncommittable")
    )));
    let failed_operations = audit
        .iter()
        .filter_map(|event| match event {
            CapturedEvent::FinishedScsiError { op, .. } => Some(*op),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(matches!(
        failed_operations.as_slice(),
        [AuditOp::TapeWrite { .. }, AuditOp::TapeReadPosition { .. }]
    ));
}

#[test]
fn reset_and_nexus_loss_unit_attention_use_state_invalidating_class() {
    let config = TapeIoRuntimeConfig {
        write_batch_blocks: 1,
        read_batch_blocks: 1,
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let reset = current_sense(0x06, 0, 0x29, 0x07);
    let (mut read_drive, read_commands, _) = open_hot_script_drive(
        "LIB_RESET_READ",
        [5],
        [HotWriteScript::CheckCondition(reset.clone())],
        config,
    );
    read_drive.validated_fixed_block_size = Some(4);
    let mut buffer = [0u8; 4];
    assert!(matches!(
        read_drive.read_block_batch(&mut buffer, 4, 1, 1),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::StateInvalidatingReset(_),
            ..
        })
    ));
    assert!(read_drive.expected_position.is_none());
    assert_eq!(read_drive.mode_reverification_required, Some(4));
    assert!(read_drive.read_block_batch(&mut buffer, 4, 1, 1).is_err());
    assert_eq!(
        read_commands
            .lock()
            .expect("command log")
            .iter()
            .filter(|(cdb, _)| cdb[0] == 0x08)
            .count(),
        1,
        "reset-UA must cancel any next READ until MODE and position are re-proven"
    );

    let (mut filemark_drive, timeouts, _) = open_hot_script_drive(
        "LIB_RESET_FILEMARK",
        [],
        [HotWriteScript::CheckCondition(reset)],
        config,
    );
    filemark_drive.validated_fixed_block_size = Some(4);
    assert!(matches!(
        filemark_drive.write_filemarks_pipelined(1),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::StateInvalidatingReset(_),
            ..
        })
    ));
    assert!(filemark_drive.expected_position.is_none());
    assert_eq!(filemark_drive.mode_reverification_required, Some(4));
    assert!(!filemark_drive.pending_pipeline_audits.is_empty());
    assert!(timeouts
        .lock()
        .expect("timeout log")
        .iter()
        .any(|(cdb, timeout)| cdb[0] == 0x10 && *timeout == TimeoutClass::WriteFilemarks));
    assert_eq!(TimeoutClass::WriteFilemarks.duration_ms(), 3_600_000);
}

#[test]
fn pipelined_hard_eom_filemark_is_safety_relevant_with_sense_preserved() {
    let config = TapeIoRuntimeConfig {
        position_check_bytes: 0,
        ..TapeIoRuntimeConfig::default()
    };
    let sense = current_sense(0x0d, 0x40, 0, 0);
    let (mut drive, _, _) = open_hot_script_drive(
        "LIB_FILEMARK_HARD_EOM",
        [1],
        [HotWriteScript::CheckCondition(sense.clone())],
        config,
    );
    let err = drive
        .write_filemarks_pipelined(1)
        .expect_err("hard EOM filemark fences instead of committing the session");
    assert!(matches!(
        err,
        crate::TapeIoError { kind: crate::TapeIoErrorKind::HardEndOfMedium { sense: actual }, .. } if actual == sense
    ));
    assert!(!drive.pending_pipeline_audits.is_empty());
}

fn open_hot_script_drive(
    serial: &'static str,
    positions: impl IntoIterator<Item = u64>,
    writes: impl IntoIterator<Item = HotWriteScript>,
    config: TapeIoRuntimeConfig,
) -> (
    DriveHandle,
    Arc<Mutex<Vec<(Vec<u8>, TimeoutClass)>>>,
    Arc<Mutex<Vec<CapturedEvent>>>,
) {
    open_hot_script_drive_with_positions(
        serial,
        positions.into_iter().map(HotPositionScript::Clean),
        writes,
        config,
    )
}

fn open_hot_script_drive_with_positions(
    serial: &'static str,
    positions: impl IntoIterator<Item = HotPositionScript>,
    writes: impl IntoIterator<Item = HotWriteScript>,
    config: TapeIoRuntimeConfig,
) -> (
    DriveHandle,
    Arc<Mutex<Vec<(Vec<u8>, TimeoutClass)>>>,
    Arc<Mutex<Vec<CapturedEvent>>>,
) {
    let lib = open_drive_test_lib(serial);
    let policy = StaticAllowlist::new([serial]);
    let timeouts = Arc::new(Mutex::new(Vec::new()));
    let drive_timeouts = Arc::clone(&timeouts);
    let mut changer = Some(
        FixtureTransport::new()
            .with_responses([changer_inquiry_response(), vpd80_response(serial)]),
    );
    let mut drive = Some(HotScriptTransport {
        identity_responses: VecDeque::from([lto9_inquiry(), vpd80_response("DRV_A")]),
        position_responses: positions.into_iter().collect(),
        writes: writes.into_iter().collect(),
        timeout: TimeoutClass::Inquiry,
        command_timeouts: drive_timeouts,
    });
    let factory = move |path: &Path| -> Result<Box<dyn SgTransport>, IoErrorKind> {
        if path == Path::new("/dev/sg-mock") {
            return Ok(Box::new(changer.take().expect("changer opens once")));
        }
        if path == Path::new("/dev/sg-drive-mock") {
            return Ok(Box::new(drive.take().expect("drive opens once")));
        }
        Err(IoErrorKind {
            kind: "NotFound",
            message: format!("unknown path {path:?}"),
            raw_os_error: None,
        })
    };
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);
    let drive = handle
        .open_drive_with_tape_io(0x0100, &policy, config)
        .expect("drive opens");
    (drive, timeouts, audit)
}

#[test]
fn drive_handle_write_block_batch_uses_fixed_cdb_and_boundary_position_only() {
    let lib = open_drive_test_lib("LIB_TIO01");
    let policy = StaticAllowlist::new(["LIB_TIO01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_TIO01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rp_long_response(0, 0, 10),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let outcome = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .write_block_batch(&[0xAAu8; 16], 4)
            .expect("fixed batch write")
    };

    assert_eq!(outcome.records_written, 4);
    assert_eq!(outcome.bytes_written, 16);
    assert_eq!(outcome.position_after.lba, 14);
    assert!(matches!(
        outcome.position_evidence(),
        crate::handle::tape_io::PositionAfter::Computed(_)
    ));

    let logged = log.borrow();
    let writes: Vec<Vec<u8>> = logged
        .iter()
        .filter(|cdb| cdb[0] == 0x0A)
        .cloned()
        .collect();
    assert_eq!(writes, vec![vec![0x0A, 0x01, 0x00, 0x00, 0x04, 0x00]]);
    let rp_count = logged.iter().filter(|cdb| cdb[0] == 0x34).count();
    assert_eq!(
        rp_count, 1,
        "one boundary seed RP, no per-record RP: {logged:?}"
    );
    assert!(!handle.is_dirty());
}

#[test]
fn drive_handle_position_check_mismatch_reports_both_positions() {
    let lib = open_drive_test_lib("LIB_TIO07");
    let policy = StaticAllowlist::new(["LIB_TIO07"]);
    let (factory, _log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_TIO07")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rp_long_response(0, 0, 10),
                rp_long_response(0, 0, 12),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let mut drive = handle
        .open_drive_with_tape_io(
            0x0100,
            &policy,
            TapeIoRuntimeConfig {
                position_check_bytes: 4,
                write_batch_blocks: 4,
                read_batch_blocks: 4,
                ..TapeIoRuntimeConfig::default()
            },
        )
        .expect("drive opens");

    let err = drive
        .write_block_batch(&[0xAAu8; 4], 4)
        .expect_err("position tripwire must reject mismatched device position");

    let message = err.to_string();
    assert!(
        message.contains("position drift"),
        "unexpected drift error: {message}"
    );
    assert!(message.contains("expected_partition=0"), "{message}");
    assert!(message.contains("expected_lba=11"), "{message}");
    assert!(message.contains("device_partition=0"), "{message}");
    assert!(message.contains("device_lba=12"), "{message}");
}

#[test]
fn drive_handle_open_exposes_sg_reserved_buffer_clamped_batch() {
    struct ClampReserved<T> {
        inner: T,
        achieved_bytes: u32,
    }
    impl<T: SgTransport> SgTransport for ClampReserved<T> {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_in(cdb, buf)
        }
        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            self.inner.execute_none(cdb)
        }
        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_out(cdb, buf)
        }
        fn set_timeout_for(&mut self, class: TimeoutClass) {
            self.inner.set_timeout_for(class);
        }
        fn configure_reserved_buffer(&mut self, requested_bytes: u32) -> Result<u32, ScsiError> {
            assert_eq!(requested_bytes, 4 * 1024 * 1024);
            Ok(self.achieved_bytes)
        }
    }

    let lib = open_drive_test_lib("LIB_TIO06");
    let policy = StaticAllowlist::new(["LIB_TIO06"]);
    let mut changer_slot = Some(vec![
        changer_inquiry_response(),
        vpd80_response("LIB_TIO06"),
    ]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(ClampReserved {
                    inner,
                    achieved_bytes: 2 * 1024 * 1024,
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let drive = handle.open_drive(0x0100, &policy).expect("drive opens");

    assert_eq!(drive.requested_write_batch_blocks(), 16);
    assert_eq!(drive.requested_read_batch_blocks(), 16);
    assert_eq!(drive.sg_reserved_size_bytes(), 2 * 1024 * 1024);
    assert_eq!(drive.effective_write_batch_blocks(), 8);
    assert_eq!(drive.effective_read_batch_blocks(), 8);
}

#[test]
fn drive_handle_write_block_batch_decodes_valid_fixed_residual() {
    let lib = open_drive_test_lib("LIB_TIO02");
    let policy = StaticAllowlist::new(["LIB_TIO02"]);
    let log = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![
        changer_inquiry_response(),
        vpd80_response("LIB_TIO02"),
    ]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rp_long_response(0, 0, 7),
    ]);
    let sense = fixed_residual_sense(1);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                Ok(
                    Box::new(RecordingTransport::with_log(inner, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let failing = FailFirstWriteWithCheckCondition {
                    inner,
                    sense: Some(sense.clone()),
                    bytes_transferred: 12,
                };
                Ok(
                    Box::new(RecordingTransport::with_log(failing, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let error = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let error = drive
            .write_block_batch(&[0x11u8; 16], 4)
            .expect_err("partial fixed residual is uncommittable evidence");
        assert_eq!(drive.known_position(), None);
        error
    };

    assert!(
        matches!(error, crate::TapeIoError { kind: crate::TapeIoErrorKind::PartialBatchUncommittable {
        requested_records: 4,
        written_records: 3,
        requested_bytes: 16,
        written_bytes: 12,
        end_of_medium: false,
        sense: Some(ref raw),
    }, .. } if raw == &fixed_residual_sense(1))
    );
    let rp_count = log.borrow().iter().filter(|cdb| cdb[0] == 0x34).count();
    assert_eq!(rp_count, 1, "partial residual does not add a follow-up RP");
    assert!(!handle.is_dirty());
}

#[test]
fn drive_handle_write_block_batch_deferred_sense_is_completion_unknown_without_rp() {
    let lib = open_drive_test_lib("LIB_TIO03");
    let policy = StaticAllowlist::new(["LIB_TIO03"]);
    let log = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![
        changer_inquiry_response(),
        vpd80_response("LIB_TIO03"),
    ]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rp_long_response(0, 0, 3),
    ]);
    let mut sense = fixed_residual_sense(0);
    sense[0] = 0x80 | 0x71;
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                Ok(
                    Box::new(RecordingTransport::with_log(inner, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let failing = FailFirstWriteWithCheckCondition {
                    inner,
                    sense: Some(sense.clone()),
                    bytes_transferred: 0,
                };
                Ok(
                    Box::new(RecordingTransport::with_log(failing, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        assert!(matches!(
            drive.write_block_batch(&[0x22u8; 16], 4),
            Err(crate::TapeIoError {
                kind: crate::TapeIoErrorKind::Transport(_),
                ..
            })
        ));
    }

    let logged = log.borrow();
    let rp_count = logged.iter().filter(|cdb| cdb[0] == 0x34).count();
    assert_eq!(
        rp_count, 1,
        "only the pre-batch seed RP is allowed: {logged:?}"
    );
    assert!(handle.is_dirty());
}

#[test]
fn drive_handle_write_block_batch_transport_unknown_has_no_followup_rp() {
    struct TransportErrorOnFirstWrite<T> {
        inner: T,
        fired: bool,
    }
    impl<T: SgTransport> SgTransport for TransportErrorOnFirstWrite<T> {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_in(cdb, buf)
        }
        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            self.inner.execute_none(cdb)
        }
        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            if cdb[0] == 0x0A && !self.fired {
                self.fired = true;
                return Err(ScsiError::TransportError {
                    status: 0,
                    host_status: 0,
                    driver_status: 0x06,
                    info: 1,
                    sense: Vec::new(),
                });
            }
            self.inner.execute_out(cdb, buf)
        }
        fn set_timeout_for(&mut self, class: TimeoutClass) {
            self.inner.set_timeout_for(class);
        }
    }

    let lib = open_drive_test_lib("LIB_TIO05");
    let policy = StaticAllowlist::new(["LIB_TIO05"]);
    let log = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![
        changer_inquiry_response(),
        vpd80_response("LIB_TIO05"),
    ]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rp_long_response(0, 0, 30),
    ]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                Ok(
                    Box::new(RecordingTransport::with_log(inner, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let failing = TransportErrorOnFirstWrite {
                    inner,
                    fired: false,
                };
                Ok(
                    Box::new(RecordingTransport::with_log(failing, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        assert!(matches!(
            drive.write_block_batch(&[0x33u8; 16], 4),
            Err(crate::TapeIoError {
                kind: crate::TapeIoErrorKind::Transport(_),
                ..
            })
        ));
    }

    let logged = log.borrow();
    let rp_count = logged.iter().filter(|cdb| cdb[0] == 0x34).count();
    assert_eq!(
        rp_count, 1,
        "transport unknown allows only the pre-batch seed RP: {logged:?}"
    );
    let write_count = logged.iter().filter(|cdb| cdb[0] == 0x0A).count();
    assert_eq!(write_count, 1);
    assert!(handle.is_dirty());
}

#[test]
fn drive_handle_read_block_batch_clamps_to_file_remaining_and_filemark_adds_one() {
    let lib = open_drive_test_lib("LIB_TIO04");
    let policy = StaticAllowlist::new(["LIB_TIO04"]);
    let log = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![
        changer_inquiry_response(),
        vpd80_response("LIB_TIO04"),
    ]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rp_long_response(0, 0, 20),
    ]);
    let sense = fixed_filemark_residual_sense(2);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                Ok(
                    Box::new(RecordingTransport::with_log(inner, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let failing = FailFirstReadWithCheckCondition {
                    inner,
                    sense: Some(sense.clone()),
                    bytes_transferred: 8,
                };
                Ok(
                    Box::new(RecordingTransport::with_log(failing, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let mut buf = [0u8; 64];
    let outcome = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .read_block_batch(&mut buf, 4, 8, 4)
            .expect("filemark residual is decoded")
    };

    assert_eq!(outcome.records_read, 2);
    assert_eq!(outcome.bytes_read, 8);
    assert!(outcome.filemark);
    assert_eq!(outcome.position_after.lba, 23);
    let reads: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|cdb| cdb[0] == 0x08)
        .cloned()
        .collect();
    assert_eq!(reads, vec![vec![0x08, 0x01, 0x00, 0x00, 0x04, 0x00]]);
    assert!(!handle.is_dirty());
}

#[test]
fn drive_handle_write_block_near_eom_returns_early_warning() {
    let lib = open_drive_test_lib("LIB_WR02");
    let policy = StaticAllowlist::new(["LIB_WR02"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_WR02")]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rp_long_response(0b0000_0001, 0, 999_999), // BPEW + LBA
    ]);
    // Sense: NO SENSE (key=0) + EOM bit set.
    let mut sense = vec![0u8; 32];
    sense[0] = 0x70;
    sense[2] = 0x40; // EOM bit, key=0
    sense[7] = 24;
    let sense_clone = sense.clone();
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(FailFirstWriteWithCheckCondition {
                    inner,
                    sense: Some(sense_clone.clone()),
                    bytes_transferred: 1024,
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let payload = vec![0u8; 1024];
    let outcome = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.write_block(&payload).expect("EW is success")
    };
    assert_eq!(outcome.bytes_written, 1024);
    assert!(outcome.early_warning);
    assert!(!outcome.end_of_medium);
    assert!(outcome.position_after.block_position_end_of_warning);
    assert!(!handle.is_dirty(), "EW is not a transport error");
}

#[test]
fn drive_handle_write_block_volume_overflow_returns_end_of_medium() {
    let lib = open_drive_test_lib("LIB_WR03");
    let policy = StaticAllowlist::new(["LIB_WR03"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_WR03")]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rp_long_response(0, 0, 1_000_000),
    ]);
    let mut sense = vec![0u8; 32];
    sense[0] = 0x70;
    sense[2] = 0x40 | 0x0D; // EOM bit + VOLUME OVERFLOW key
    sense[7] = 24;
    let sense_clone = sense.clone();
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(FailFirstWriteWithCheckCondition {
                    inner,
                    sense: Some(sense_clone.clone()),
                    bytes_transferred: 0,
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let payload = vec![0u8; 1024];
    let outcome = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .write_block(&payload)
            .expect("VOLUME_OVERFLOW is EOM signal")
    };
    assert!(outcome.early_warning);
    assert!(outcome.end_of_medium);
    assert!(!handle.is_dirty());
}

#[test]
fn drive_handle_write_block_invalid_field_uses_cached_block_limit() {
    let lib = open_drive_test_lib("LIB_WR05");
    let policy = StaticAllowlist::new(["LIB_WR05"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_WR05")]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rbl_response(4096, 1),
        mode_sense_response(0, false),
    ]);
    let mut sense = vec![0u8; 32];
    sense[0] = 0x70;
    sense[2] = 0x05; // ILLEGAL REQUEST
    sense[7] = 24;
    sense[12] = 0x24; // INVALID FIELD IN CDB
    sense[13] = 0x00;
    let sense_clone = sense.clone();

    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(FailFirstWriteWithCheckCondition {
                    inner,
                    sense: Some(sense_clone.clone()),
                    bytes_transferred: 0,
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let cfg = drive.read_config().expect("read_config caches block limit");
        assert_eq!(cfg.max_block_size_bytes, 4096);
        let payload = vec![0u8; 8192];
        drive
            .write_block(&payload)
            .expect_err("WRITE invalid-field maps to BlockTooLarge")
    };
    match err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::BlockTooLarge { requested, limit },
            ..
        } => {
            assert_eq!(requested, 8192);
            assert_eq!(limit, 4096);
        }
        other => panic!("expected BlockTooLarge, got {other:?}"),
    }
    assert!(
        !handle.is_dirty(),
        "drive-rejected oversized block is not completion unknown"
    );
}

#[test]
fn drive_handle_write_filemarks_emits_cdb_and_returns_position() {
    let lib = open_drive_test_lib("LIB_WF01");
    let policy = StaticAllowlist::new(["LIB_WF01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_WF01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rp_long_response(0, 0, 5_000),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let outcome = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.write_filemarks(2).expect("WRITE FILEMARKS ok")
    };
    assert_eq!(outcome.position_after.lba, 5_000);
    assert!(!outcome.early_warning);
    assert!(!outcome.end_of_medium);

    let write_filemarks_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|cdb| cdb[0] == 0x10)
        .cloned()
        .collect();
    assert_eq!(
        write_filemarks_cdbs.len(),
        1,
        "expected exactly one WRITE FILEMARKS CDB: {write_filemarks_cdbs:?}"
    );
    assert_eq!(
        write_filemarks_cdbs[0].as_slice(),
        &[0x10, 0x00, 0x00, 0x00, 0x02, 0x00],
        "WRITE FILEMARKS must keep IMMED clear for the synchronous barrier"
    );
}

#[test]
fn drive_handle_write_filemarks_zero_count_syncs_buffer_with_immed_clear_cdb() {
    let lib = open_drive_test_lib("LIB_WF00");
    let policy = StaticAllowlist::new(["LIB_WF00"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_WF00")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rp_long_response(0, 0, 5_001),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let outcome = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.write_filemarks(0).expect("WRITE FILEMARKS sync ok")
    };
    assert_eq!(outcome.position_after.lba, 5_001);
    assert!(!outcome.early_warning);
    assert!(!outcome.end_of_medium);

    let write_filemarks_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|cdb| cdb[0] == 0x10)
        .cloned()
        .collect();
    assert_eq!(
        write_filemarks_cdbs.len(),
        1,
        "expected exactly one WRITE FILEMARKS CDB: {write_filemarks_cdbs:?}"
    );
    assert_eq!(
        write_filemarks_cdbs[0].as_slice(),
        &[0x10, 0x00, 0x00, 0x00, 0x00, 0x00],
        "WRITE FILEMARKS count=0 sync must keep IMMED clear and write no marks"
    );
}

#[test]
fn drive_handle_immediate_filemark_sets_immed_and_does_not_read_position() {
    let lib = open_drive_test_lib("LIB_WFI1");
    let policy = StaticAllowlist::new(["LIB_WFI1"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_WFI1")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .write_filemarks_immediate(1)
            .expect("advisory delimiter accepted");
    }

    let commands = log.borrow();
    assert!(commands
        .iter()
        .any(|cdb| cdb.as_slice() == [0x10, 0x01, 0x00, 0x00, 0x01, 0x00]));
    assert!(
        commands.iter().all(|cdb| cdb.first() != Some(&0x34)),
        "IMMED acknowledgement must not synthesize a durability proof"
    );
}

#[test]
fn deferred_filemark_check_condition_surfaces_at_zero_count_batch_barrier() {
    let deferred = current_sense(0x03, 0x00, 0x11, 0x00);
    let (mut drive, commands, _) = open_hot_script_drive(
        "LIB_WF_DEFERRED",
        [],
        [
            HotWriteScript::Clean,
            HotWriteScript::CheckCondition(deferred.clone()),
        ],
        TapeIoRuntimeConfig::default(),
    );
    drive.validated_fixed_block_size = Some(4);

    drive
        .write_filemarks_immediate(1)
        .expect("IMMED delimiter is only advisory");
    let error = drive
        .write_filemarks(0)
        .expect_err("deferred CHECK CONDITION must fail the barrier");

    assert!(matches!(
        error,
        crate::TapeIoError { kind: crate::TapeIoErrorKind::CheckCondition(ScsiError::CheckCondition { sense, .. }), .. }
            if sense == deferred
    ));
    let filemark_cdbs = commands
        .lock()
        .expect("command log")
        .iter()
        .filter(|(cdb, _)| cdb[0] == 0x10)
        .map(|(cdb, _)| cdb.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        filemark_cdbs,
        vec![
            vec![0x10, 0x01, 0x00, 0x00, 0x01, 0x00],
            vec![0x10, 0x00, 0x00, 0x00, 0x00, 0x00],
        ]
    );
}

/// Inject a CHECK CONDITION on the first execute_none for
/// WRITE FILEMARKS (CDB 0x10), then forward.
struct FailFirstWfWithCheckCondition<T: SgTransport> {
    inner: T,
    sense: Option<Vec<u8>>,
}
impl<T: SgTransport> SgTransport for FailFirstWfWithCheckCondition<T> {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_in(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        if cdb[0] == 0x10 && self.sense.is_some() {
            let sense = self.sense.take().unwrap();
            return Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: 0,
            });
        }
        self.inner.execute_none(cdb)
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_out(cdb, buf)
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}

#[test]
fn drive_handle_write_filemarks_near_eom_returns_early_warning() {
    // WRITE FILEMARKS
    // crossing PEWZ raises CHECK CONDITION with NO SENSE + EOM but
    // the marks ARE committed. Must surface as Ok(EW), not Err.
    let lib = open_drive_test_lib("LIB_WF02");
    let policy = StaticAllowlist::new(["LIB_WF02"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_WF02")]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rp_long_response(0b0000_0001, 0, 999_999),
    ]);
    let mut sense = vec![0u8; 32];
    sense[0] = 0x70;
    sense[2] = 0x40; // EOM bit, key=0 NO SENSE
    sense[7] = 24;
    let sense_clone = sense.clone();
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(FailFirstWfWithCheckCondition {
                    inner,
                    sense: Some(sense_clone.clone()),
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let outcome = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .write_filemarks(1)
            .expect("PEWZ during write_filemarks must be Ok-with-EW")
    };
    assert!(outcome.early_warning);
    assert!(!outcome.end_of_medium);
    assert!(outcome.position_after.block_position_end_of_warning);
    assert!(!handle.is_dirty(), "EW is not a transport-dirty event");
}

#[test]
fn drive_handle_write_filemarks_transport_error_marks_parent_dirty() {
    let lib = open_drive_test_lib("LIB_WF03");
    let policy = StaticAllowlist::new(["LIB_WF03"]);

    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_WF03")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                Ok(Box::new(recorded) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                Ok(Box::new(FailFirstNoneWithTransportError::new(recorded))
                    as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let err = drive.write_filemarks(1).expect_err("transport err on WF");
        assert!(
            matches!(
                err,
                crate::TapeIoError {
                    kind: crate::TapeIoErrorKind::Transport(_),
                    ..
                }
            ),
            "got {err:?}"
        );
    }
    assert!(handle.is_dirty());
    assert_eq!(handle.dirty_cause(), Some(DirtyCause::CompletionUnknown));
}

#[test]
fn drive_handle_write_block_transport_error_marks_parent_dirty() {
    struct FailFirstOut<T: SgTransport> {
        inner: T,
        fired: bool,
    }
    impl<T: SgTransport> SgTransport for FailFirstOut<T> {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_in(cdb, buf)
        }
        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            self.inner.execute_none(cdb)
        }
        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            if !self.fired {
                self.fired = true;
                return Err(ScsiError::TransportError {
                    status: 0,
                    host_status: 0,
                    driver_status: 0x06,
                    info: 1,
                    sense: Vec::new(),
                });
            }
            self.inner.execute_out(cdb, buf)
        }
        fn set_timeout_for(&mut self, class: TimeoutClass) {
            self.inner.set_timeout_for(class);
        }
    }

    let lib = open_drive_test_lib("LIB_WR04");
    let policy = StaticAllowlist::new(["LIB_WR04"]);

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_WR04")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(FailFirstOut {
                    inner,
                    fired: false,
                }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let payload = vec![0u8; 1024];
    let err = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.write_block(&payload).expect_err("transport err")
    };
    assert!(
        matches!(
            err,
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::Transport(_),
                ..
            }
        ),
        "got {err:?}"
    );
    assert!(handle.is_dirty());
    assert_eq!(handle.dirty_cause(), Some(DirtyCause::CompletionUnknown));
}

#[test]
fn drive_handle_write_refuses_until_position_reestablished_after_transport_error() {
    struct FailFirstWrite<T: SgTransport> {
        inner: T,
        fired: bool,
    }
    impl<T: SgTransport> SgTransport for FailFirstWrite<T> {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_in(cdb, buf)
        }
        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            self.inner.execute_none(cdb)
        }
        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            if cdb[0] == 0x0A && !self.fired {
                self.fired = true;
                return Err(ScsiError::TransportError {
                    status: 0,
                    host_status: 0,
                    driver_status: 0x06,
                    info: 1,
                    sense: Vec::new(),
                });
            }
            self.inner.execute_out(cdb, buf)
        }
        fn set_timeout_for(&mut self, class: TimeoutClass) {
            self.inner.set_timeout_for(class);
        }
    }

    let lib = open_drive_test_lib("LIB_WR06");
    let policy = StaticAllowlist::new(["LIB_WR06"]);
    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();

    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_WR06")]);
    let mut drive_slot = Some(vec![
        lto9_inquiry(),
        vpd80_response("DRV_A"),
        rp_long_response(0, 0, 123),
        rp_long_response(0, 0, 124),
    ]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let failing = FailFirstWrite {
                    inner,
                    fired: false,
                };
                Ok(
                    Box::new(RecordingTransport::with_log(failing, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        let payload = vec![0u8; 1024];
        assert!(matches!(
            drive.write_block(&payload),
            Err(crate::TapeIoError {
                kind: crate::TapeIoErrorKind::Transport(_),
                ..
            })
        ));

        let err = drive
            .write_block(&payload)
            .expect_err("write must be refused until position is known again");
        match err {
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(msg)),
                ..
            } => {
                assert!(msg.contains("position is unknown"), "{msg}");
            }
            other => panic!("expected InvalidRequest for unknown position, got {other:?}"),
        }

        let pos = drive.position().expect("READ POSITION reestablishes latch");
        assert_eq!(pos.lba, 123);
        assert!(matches!(
            drive.write_block(&payload),
            Err(crate::TapeIoError {
                kind: crate::TapeIoErrorKind::IdentityInvalidated { .. },
                ..
            })
        ));
        // The fixture stands in for a caller re-establishing identity evidence.
        drive
            .bind_identity_generation(drive.identity_generation())
            .unwrap();
        let outcome = drive
            .write_block(&payload)
            .expect("write allowed after position is known");
        assert_eq!(outcome.position_after.lba, 124);
    }

    let write_cdb_count = log.borrow().iter().filter(|cdb| cdb[0] == 0x0A).count();
    assert_eq!(
        write_cdb_count, 2,
        "first failed write and final allowed write issue CDBs; refused write does not"
    );
    assert!(handle.is_dirty());
    assert_eq!(handle.dirty_cause(), Some(DirtyCause::CompletionUnknown));
}

// =====================================================================
//  Layer 3a Step 9.7b — DriveHandle::read_config + write_config
// =====================================================================

use crate::handle::tape_io::{BlockSize, TapeConfig, WormMediaState};

fn mode_sense_response(block_length: u32, dce: bool) -> Vec<u8> {
    let mut buf = vec![0u8; 28];
    buf[0] = 27;
    buf[1] = 0x98;
    buf[2] = 0x10;
    buf[3] = 8;
    let bl = block_length.to_be_bytes();
    buf[9] = bl[1];
    buf[10] = bl[2];
    buf[11] = bl[3];
    buf[12] = 0x0F;
    buf[13] = 14;
    buf[14] = if dce { 0x80 } else { 0x00 };
    buf
}

fn rbl_response(max_block_length: u32, min_block_length: u16) -> Vec<u8> {
    let mut buf = vec![0u8; 6];
    let max = max_block_length.to_be_bytes();
    buf[1] = max[1];
    buf[2] = max[2];
    buf[3] = max[3];
    let min = min_block_length.to_be_bytes();
    buf[4] = min[0];
    buf[5] = min[1];
    buf
}

#[test]
fn drive_handle_read_config_combines_rbl_and_mode_sense() {
    let lib = open_drive_test_lib("LIB_RC01");
    let policy = StaticAllowlist::new(["LIB_RC01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_RC01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rbl_response(0x80_0000, 1),
                mode_sense_response(0, false),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let cfg = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.read_config().expect("read_config ok")
    };
    assert_eq!(cfg.block_size, BlockSize::Variable);
    assert!(!cfg.compression);
    assert_eq!(cfg.max_block_size_bytes, 0x80_0000);
    assert!(!cfg.write_protected);
    assert_eq!(cfg.worm, WormMediaState::NotWorm);
    assert!(!handle.is_dirty());

    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(
        opcodes.windows(2).any(|w| w == [0x05, 0x1A]),
        "READ BLOCK LIMITS then MODE SENSE: {opcodes:?}"
    );
}

#[test]
fn drive_handle_read_config_detects_fixed_block_and_compression() {
    let lib = open_drive_test_lib("LIB_RC02");
    let policy = StaticAllowlist::new(["LIB_RC02"]);
    let (factory, _log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_RC02")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rbl_response(0x80_0000, 1),
                mode_sense_response(65_536, true),
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let cfg = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.read_config().expect("read_config ok")
    };
    assert_eq!(cfg.block_size, BlockSize::Fixed { size_bytes: 65_536 });
    assert!(cfg.compression);
    assert!(!cfg.write_protected);
    assert_eq!(cfg.worm, WormMediaState::NotWorm);
}

#[test]
fn drive_handle_read_config_surfaces_wp_and_worm() {
    let lib = open_drive_test_lib("LIB_RC05");
    let policy = StaticAllowlist::new(["LIB_RC05"]);
    let mut mode = mode_sense_response(0, false);
    mode[1] = 0x9C;
    mode[2] = 0x90;
    let (factory, _log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_RC05")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rbl_response(0x80_0000, 1),
                mode,
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let cfg = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.read_config().expect("read_config ok")
    };
    assert!(cfg.write_protected);
    assert_eq!(cfg.worm, WormMediaState::Worm);
}

/// Queue exact input commands, including failed page reads, without device I/O.
struct ReadConfigScriptTransport {
    steps: VecDeque<(u8, Result<Vec<u8>, ScsiError>)>,
    timeout: TimeoutClass,
}

impl SgTransport for ReadConfigScriptTransport {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        let (opcode, response) = self
            .steps
            .pop_front()
            .expect("read_config script exhausted");
        assert_eq!(cdb[0], opcode, "unexpected read_config command: {cdb:02x?}");
        if cdb[0] == 0x1a && cdb[2] == 0x1d {
            assert_eq!(self.timeout, TimeoutClass::ModeConfig);
            assert_eq!(buf.len(), 255);
        }
        let response = response?;
        let len = response.len().min(buf.len());
        buf[..len].copy_from_slice(&response[..len]);
        Ok(TransferOutcome::clean(len as u32))
    }

    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        panic!("unexpected no-data command: {cdb:02x?}");
    }

    fn execute_out(&mut self, cdb: &[u8], _: &[u8]) -> Result<TransferOutcome, ScsiError> {
        panic!("unexpected output command: {cdb:02x?}");
    }

    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.timeout = class;
    }
}

/// Open with queued MODE SENSE answers and capture only the operation under test.
#[allow(clippy::type_complexity)]
fn read_config_fixture(
    medium_type: u8,
    page: Option<Result<Vec<u8>, ScsiError>>,
    reverify: bool,
) -> (DriveHandle, RecordingLog, Arc<Mutex<Vec<CapturedEvent>>>) {
    let lib = open_drive_test_lib("LIB_MEDIUM_CONFIG");
    let policy = StaticAllowlist::new(["LIB_MEDIUM_CONFIG"]);
    let mut mode = mode_sense_response(4, false);
    mode[1] = medium_type;
    let mut steps = VecDeque::from([
        (0x12, Ok(lto9_inquiry())),
        (0x12, Ok(vpd80_response("DRV_A"))),
        (0x05, Ok(rbl_response(0x80_0000, 1))),
        (0x1a, Ok(mode)),
    ]);
    if let Some(page) = page {
        steps.push_back((0x1a, page));
    }
    if reverify {
        steps.push_back((0x34, Ok(rp_long_response(0, 0, 0))));
    }
    let mut changer = Some(FixtureTransport::new().with_responses([
        changer_inquiry_response(),
        vpd80_response("LIB_MEDIUM_CONFIG"),
    ]));
    let mut transport = Some(ReadConfigScriptTransport {
        steps,
        timeout: TimeoutClass::TapeStatus,
    });
    let log = RecordingLog::new();
    let log_clone = log.clone();
    let factory = move |path: &Path| -> Result<Box<dyn SgTransport>, IoErrorKind> {
        if path == Path::new("/dev/sg-mock") {
            Ok(Box::new(changer.take().expect("changer opened once")))
        } else {
            assert_eq!(path, Path::new("/dev/sg-drive-mock"));
            Ok(Box::new(RecordingTransport::with_log(
                transport.take().expect("drive opened once"),
                log_clone.clone(),
            )))
        }
    };
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);
    let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
    if reverify {
        drive.mode_reverification_required = Some(4);
    }
    log.borrow_mut().clear();
    audit.lock().unwrap().clear();
    (drive, log, audit)
}

/// Script reset recovery's fixed mode and READ POSITION independently of normal config fixtures.
#[cfg(target_os = "linux")]
fn rra1_reverify_fixture(
    block_length: u32,
    position: Result<Vec<u8>, ScsiError>,
) -> (DriveHandle, RecordingLog) {
    let lib = open_drive_test_lib("LIB_RRA1");
    let policy = StaticAllowlist::new(["LIB_RRA1"]);
    let steps = VecDeque::from([
        (0x12, Ok(lto9_inquiry())),
        (0x12, Ok(vpd80_response("DRV_A"))),
        (0x05, Ok(rbl_response(0x80_0000, 1))),
        (0x1a, Ok(mode_sense_response(block_length, false))),
        (0x34, position),
    ]);
    let mut changer = Some(
        FixtureTransport::new()
            .with_responses([changer_inquiry_response(), vpd80_response("LIB_RRA1")]),
    );
    let mut transport = Some(ReadConfigScriptTransport {
        steps,
        timeout: TimeoutClass::TapeStatus,
    });
    let log = RecordingLog::new();
    let log_clone = log.clone();
    let factory = move |path: &Path| -> Result<Box<dyn SgTransport>, IoErrorKind> {
        if path == Path::new("/dev/sg-mock") {
            Ok(Box::new(changer.take().expect("changer opened once")))
        } else {
            assert_eq!(path, Path::new("/dev/sg-drive-mock"));
            Ok(Box::new(RecordingTransport::with_log(
                transport.take().expect("drive opened once"),
                log_clone.clone(),
            )))
        }
    };
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
    drive.mode_reverification_required = Some(4);
    log.borrow_mut().clear();
    (drive, log)
}

/// Supply the 44-byte Medium Configuration response used by the fallback.
fn read_config_medium_configuration_response(worm: bool) -> Vec<u8> {
    let mut response = vec![0; 44];
    response[0] = 43;
    response[3] = 8;
    response[12..18].copy_from_slice(&[0x1d, 0x1e, u8::from(worm), 0, 1, 2]);
    response
}

/// Each complete configuration read emits one Started and one Finished event.
fn assert_read_config_audit(audit: &Arc<Mutex<Vec<CapturedEvent>>>, success: bool) {
    let events = audit.lock().unwrap();
    let op = AuditOp::TapeReadConfig { bay: Some(0x0100) };
    let config_events = events
        .iter()
        .filter(|event| match event {
            CapturedEvent::Started { op: actual, .. }
            | CapturedEvent::Refused { op: actual, .. }
            | CapturedEvent::FinishedSuccess { op: actual, .. }
            | CapturedEvent::FinishedRecovered { op: actual, .. }
            | CapturedEvent::FinishedScsiError { op: actual, .. }
            | CapturedEvent::Warning { op: actual, .. } => *actual == op,
        })
        .collect::<Vec<_>>();
    assert_eq!(config_events.len(), 2, "one config audit pair: {events:?}");
    assert!(matches!(config_events[0], CapturedEvent::Started { cdb, .. } if cdb[0] == 0x05));
    if success {
        assert!(matches!(
            config_events[1],
            CapturedEvent::FinishedSuccess { .. }
        ));
    } else {
        assert!(matches!(
            config_events[1],
            CapturedEvent::FinishedScsiError { .. }
        ));
    }
}

/// A plain read never asks page 1Dh, even when the queued reply would type the cartridge.
#[test]
fn drive_handle_read_config_untyped_header_is_header_only() {
    let (mut drive, log, audit) = read_config_fixture(
        0x00,
        Some(Ok(read_config_medium_configuration_response(true))),
        false,
    );
    let config = drive.read_config().expect("header-only config");
    assert_eq!(
        log.borrow().iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x05, 0x1a]
    );
    assert_eq!(config.worm, WormMediaState::Unknown);
    assert_read_config_audit(&audit, true);
}

/// Both zero and unlisted medium types take the same WORMM fallback.
#[test]
fn drive_handle_read_config_resolves_untyped_medium() {
    for medium_type in [0x00, 0x02] {
        for (worm, expected) in [
            (false, WormMediaState::NotWorm),
            (true, WormMediaState::Worm),
        ] {
            let (mut drive, log, audit) = read_config_fixture(
                medium_type,
                Some(Ok(read_config_medium_configuration_response(worm))),
                false,
            );
            let config = drive
                .read_config_resolving_worm()
                .expect("page resolves WORM state");
            assert_eq!(config.worm, expected);
            let commands = log.borrow();
            assert_eq!(
                commands.iter().map(|c| c[0]).collect::<Vec<_>>(),
                [0x05, 0x1a, 0x1a]
            );
            assert_eq!(commands[2], [0x1a, 0, 0x1d, 0, 255, 0]);
            assert_read_config_audit(&audit, true);
        }
    }
}

/// Any current usable ILLEGAL REQUEST means the page is unsupported.
#[test]
fn drive_handle_read_config_unsupported_medium_configuration() {
    for sense in [
        current_sense(5, 0, 0x24, 0),
        current_sense(5, 0, 0x20, 1),
        vec![0x72, 5, 0x24, 0],
    ] {
        let (mut drive, log, audit) = read_config_fixture(
            0,
            Some(Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: 0,
            })),
            false,
        );
        assert_eq!(
            drive
                .read_config_resolving_worm()
                .expect("unsupported page is unknown")
                .worm,
            WormMediaState::Unknown
        );
        assert_eq!(
            log.borrow().iter().map(|c| c[0]).collect::<Vec<_>>(),
            [0x05, 0x1a, 0x1a]
        );
        assert_read_config_audit(&audit, true);
    }
}

/// A medium error must publish page 1Dh's evidence and finish the audit as failed.
#[test]
fn drive_handle_read_config_medium_configuration_error_outcome() {
    let sense = current_sense(3, 0, 0x11, 0);
    let (mut drive, log, audit) = read_config_fixture(
        0,
        Some(Err(ScsiError::CheckCondition {
            sense: sense.clone(),
            bytes_transferred: 0,
        })),
        false,
    );
    let error = drive
        .read_config_resolving_worm()
        .expect_err("medium error must propagate");
    let evidence = &error.outcome().evidence;
    assert_eq!(evidence.sense.as_ref(), Some(&sense));
    assert_eq!(evidence.requested_bytes, Some(255));
    assert_eq!(evidence.opcode, Some(0x1a));
    assert!(evidence.failed);
    assert_eq!(
        log.borrow().iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x05, 0x1a, 0x1a]
    );
    assert_read_config_audit(&audit, false);
}

/// Deferred and unusable sense cannot turn a failed command into an unsupported page.
#[test]
fn drive_handle_read_config_medium_configuration_unusable_or_deferred_error() {
    let mut deferred = current_sense(5, 0, 0x24, 0);
    deferred[0] = 0x71;
    for sense in [deferred, vec![0x73, 5, 0x24, 0], vec![0x70, 0, 5]] {
        let (mut drive, _, audit) = read_config_fixture(
            0,
            Some(Err(ScsiError::CheckCondition {
                sense,
                bytes_transferred: 0,
            })),
            false,
        );
        let error = drive
            .read_config_resolving_worm()
            .expect_err("sense does not prove unsupported page");
        assert_eq!(error.outcome().evidence.requested_bytes, Some(255));
        assert_read_config_audit(&audit, false);
    }
}

/// A short successful transfer cannot borrow WORMM from the zeroed allocation buffer.
#[test]
fn drive_handle_read_config_malformed_medium_configuration_is_unknown() {
    let mut page = read_config_medium_configuration_response(false);
    page.truncate(14);
    let (mut drive, _, audit) = read_config_fixture(0, Some(Ok(page)), false);
    assert_eq!(
        drive
            .read_config_resolving_worm()
            .expect("malformed page is unknown")
            .worm,
        WormMediaState::Unknown
    );
    assert_read_config_audit(&audit, true);
}

/// A recognized header remains authoritative and never requests page 1Dh.
#[test]
fn drive_handle_read_config_typed_medium_skips_configuration_page() {
    for read in [
        DriveHandle::read_config,
        DriveHandle::read_config_resolving_worm,
    ] {
        for (medium_type, expected) in [
            (0x98, WormMediaState::NotWorm),
            (0x9c, WormMediaState::Worm),
        ] {
            let (mut drive, log, audit) = read_config_fixture(medium_type, None, false);
            assert_eq!(read(&mut drive).expect("typed header").worm, expected);
            assert_eq!(
                log.borrow().iter().map(|c| c[0]).collect::<Vec<_>>(),
                [0x05, 0x1a]
            );
            assert_read_config_audit(&audit, true);
        }
    }
}

/// Reverify checks fixed mode and position; its outer boundary must never ask page 1Dh.
#[test]
fn drive_handle_read_config_reverify_skips_medium_configuration() {
    let (mut drive, log, audit) = read_config_fixture(0, None, true);
    drive
        .reverify_invalidated_state()
        .expect("mode and position reverified");
    assert_eq!(drive.mode_reverification_required, None);
    assert_eq!(drive.validated_fixed_block_size, Some(4));
    assert_eq!(drive.max_write_block_size_bytes, Some(0x80_0000));
    assert!(drive.position_known);
    assert_eq!(
        log.borrow().iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x05, 0x1a, 0x34]
    );
    assert_read_config_audit(&audit, true);
}

/// A reset mode mismatch keeps the dispatched MODE SENSE evidence and transient refusal.
#[cfg(target_os = "linux")]
#[test]
fn rra1_reverify_mode_mismatch_retains_mode_outcome() {
    use crate::outcome::{OutcomeReason, RetryCause};

    let (mut drive, log) = rra1_reverify_fixture(8, Ok(rp_long_response(0, 0, 0)));
    let error = drive
        .reverify_invalidated_state()
        .expect_err("mode mismatch");
    let outcome = error.outcome();
    assert_eq!(outcome.evidence.opcode, Some(0x1a));
    assert_eq!(outcome.reason, OutcomeReason::DeviceFailure);
    assert_eq!(outcome.retry, RetryCause::Transient);
    assert_eq!(
        log.borrow().iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x05, 0x1a]
    );
}

/// A failed reset position proof publishes READ POSITION's current medium-error evidence.
#[cfg(target_os = "linux")]
#[test]
fn rra1_reverify_position_error_retains_position_outcome() {
    use crate::outcome::RetryCause;

    let (mut drive, log) = rra1_reverify_fixture(
        4,
        Err(ScsiError::CheckCondition {
            sense: current_sense(0x03, 0, 0x11, 0x00),
            bytes_transferred: 0,
        }),
    );
    let error = drive
        .reverify_invalidated_state()
        .expect_err("position error");
    let outcome = error.outcome();
    assert_eq!(outcome.evidence.opcode, Some(0x34));
    let sense = outcome
        .evidence
        .decoded
        .expect("current medium-error sense");
    assert_eq!(sense.response_code, 0x70);
    assert_eq!(sense.key, 3);
    assert_eq!(outcome.retry, RetryCause::Media);
    assert_eq!(
        log.borrow().iter().map(|c| c[0]).collect::<Vec<_>>(),
        [0x05, 0x1a, 0x34]
    );
}

#[test]
fn drive_handle_read_config_surfaces_malformed_mode_response() {
    let lib = open_drive_test_lib("LIB_RC03");
    let policy = StaticAllowlist::new(["LIB_RC03"]);

    let mut bad = mode_sense_response(0, false);
    bad[3] = 0; // BDL=0
    let (factory, _log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_RC03")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                rbl_response(0x80_0000, 1),
                bad,
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.read_config().expect_err("malformed MODE response")
    };
    match err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::MalformedModeResponse(_),
            ..
        } => {}
        other => panic!("expected MalformedModeResponse, got {other:?}"),
    }
    assert!(!handle.is_dirty(), "parse failure is not a transport error");
}

#[test]
fn drive_handle_read_tape_alerts_parses_log_sense() {
    let lib = open_drive_test_lib("LIB_TA01");
    let policy = StaticAllowlist::new(["LIB_TA01"]);
    let flags = BTreeSet::from([7, 19]);
    let page = remanence_scsi::log_sense::synthesize_tape_alert_page(&flags);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_TA01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A"), page],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let alerts = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.read_tape_alerts().expect("read TapeAlert page")
    };

    assert_eq!(alerts.active(), &flags);
    assert!(alerts.is_set(7));
    assert!(!handle.is_dirty());
    let log = log.borrow();
    let cdb = log.iter().find(|cdb| cdb[0] == 0x4d).expect("LOG SENSE");
    assert_eq!(cdb[2], 0x6e);
    assert_eq!(&cdb[7..9], &[0x01, 0x44]);
}

#[test]
fn drive_handle_read_tape_alerts_rejects_short_successful_transfer() {
    let lib = open_drive_test_lib("LIB_TA02");
    let policy = StaticAllowlist::new(["LIB_TA02"]);
    let short_page =
        remanence_scsi::log_sense::synthesize_tape_alert_page(&BTreeSet::from([20]))[..8].to_vec();
    let (factory, _log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_TA02")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A"), short_page],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .read_tape_alerts()
            .expect_err("short TapeAlert page is malformed")
    };

    assert!(matches!(
        err,
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::MalformedResponse(_),
            ..
        }
    ));
    assert!(!handle.is_dirty(), "parse failure is not a transport error");
}

#[test]
fn drive_handle_read_error_counters_reads_pages_02_and_03() {
    let lib = open_drive_test_lib("LIB_EC01");
    let policy = StaticAllowlist::new(["LIB_EC01"]);
    let write_page = remanence_scsi::log_sense::synthesize_error_counter_page(0x02, 11, 1);
    let read_page = remanence_scsi::log_sense::synthesize_error_counter_page(0x03, 22, 2);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_EC01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![
                lto9_inquiry(),
                vpd80_response("DRV_A"),
                write_page,
                read_page,
            ],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let counters = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.read_error_counters().expect("read error counters")
    };

    assert_eq!(counters.write_errors_corrected, Some(11));
    assert_eq!(counters.write_errors_uncorrected, Some(1));
    assert_eq!(counters.read_errors_corrected, Some(22));
    assert_eq!(counters.read_errors_uncorrected, Some(2));
    assert!(!handle.is_dirty());
    let log = log.borrow();
    let log_sense_pages = log
        .iter()
        .filter(|cdb| cdb[0] == 0x4d)
        .map(|cdb| cdb[2] & 0x3f)
        .collect::<Vec<_>>();
    assert_eq!(log_sense_pages, vec![0x02, 0x03]);
}

#[test]
fn drive_handle_test_unit_ready_issues_tur() {
    let lib = open_drive_test_lib("LIB_TUR01");
    let policy = StaticAllowlist::new(["LIB_TUR01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_TUR01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.test_unit_ready().expect("test unit ready");
    }

    assert!(!handle.is_dirty());
    let log = log.borrow();
    assert!(
        log.iter().any(|cdb| cdb.as_slice() == [0, 0, 0, 0, 0, 0]),
        "TEST UNIT READY CDB was not issued"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn drive_handle_probe_media_readiness_classifies_lto9_initializing() {
    let lib = open_drive_test_lib("LIB_TUR02");
    let policy = StaticAllowlist::new(["LIB_TUR02"]);
    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![
        changer_inquiry_response(),
        vpd80_response("LIB_TUR02"),
    ]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                Ok(
                    Box::new(RecordingTransport::with_log(inner, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let failing = FailTurWithCheckCondition {
                    inner,
                    sense: readiness_fixed_sense(0x02, 0x04, 0x01),
                    fired: false,
                };
                Ok(
                    Box::new(RecordingTransport::with_log(failing, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let readiness = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.probe_media_readiness(MediaFamily::Lto9OrLater)
    };

    assert_eq!(
        readiness,
        crate::MediaReadiness::new(crate::MediaReadinessKind::BecomingReady {
            ascq: 0x01,
            media_initializing: true
        })
    );
    assert!(!handle.is_dirty(), "TUR CHECK CONDITION is not dirty");
    let log = log.borrow();
    assert!(
        log.iter().any(|cdb| cdb.as_slice() == [0, 0, 0, 0, 0, 0]),
        "readiness probe did not issue TEST UNIT READY"
    );
    assert!(
        !log.iter().any(|cdb| matches!(
            cdb[0],
            0x01 | 0x05
                | 0x08
                | 0x0A
                | 0x10
                | 0x11
                | 0x15
                | 0x1A
                | 0x1B
                | 0x2B
                | 0x34
                | 0x4D
                | 0x91
                | 0x92
        )),
        "readiness probe issued a forbidden media/config command: {log:02x?}"
    );
}

/// Drive model for an unthreaded cartridge: TEST UNIT READY answers NOT
/// READY / INITIALIZING COMMAND REQUIRED (02/04/02) until an SSC LOAD
/// arrives. With `load_threads` false the LOAD is accepted but the drive
/// keeps asking, which pins the bound on LOAD attempts.
#[cfg(target_os = "linux")]
struct NeedsInitializingLoad<T> {
    inner: T,
    threaded: bool,
    load_threads: bool,
    tur_count: u32,
}

#[cfg(target_os = "linux")]
impl<T: crate::transport::SgTransport> crate::transport::SgTransport for NeedsInitializingLoad<T> {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_in(cdb, buf)
    }

    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.inner.execute_none(cdb)?;
        match cdb.first().copied() {
            Some(0x00) => {
                self.tur_count += 1;
                if self.threaded {
                    Ok(())
                } else {
                    Err(ScsiError::CheckCondition {
                        sense: readiness_fixed_sense(0x02, 0x04, 0x02),
                        bytes_transferred: 0,
                    })
                }
            }
            Some(0x1b) if cdb.get(4).is_some_and(|byte| byte & 0x01 != 0) => {
                if self.load_threads {
                    self.threaded = true;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_out(cdb, buf)
    }

    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class)
    }
}

#[cfg(target_os = "linux")]
fn needs_initializing_load_handle(
    library_serial: &str,
    load_threads: bool,
) -> (LibraryHandle, RecordingLog) {
    let lib = open_drive_test_lib(library_serial);
    let policy = StaticAllowlist::new([library_serial]);
    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(vec![
        changer_inquiry_response(),
        vpd80_response(library_serial),
    ]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            let drained = |what: &str| IoErrorKind {
                kind: "Other",
                message: format!("{what} drained"),
                raw_os_error: None,
            };
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new()
                    .with_responses(changer_slot.take().ok_or_else(|| drained("changer"))?);
                Ok(
                    Box::new(RecordingTransport::with_log(inner, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner = FixtureTransport::new()
                    .with_responses(drive_slot.take().ok_or_else(|| drained("drive"))?);
                let drive = NeedsInitializingLoad {
                    inner,
                    threaded: false,
                    load_threads,
                    tur_count: 0,
                };
                Ok(
                    Box::new(RecordingTransport::with_log(drive, log_cl.clone()))
                        as Box<dyn SgTransport>,
                )
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let handle = lib.open_with(&policy, factory).expect("library opens");
    (handle, log)
}

#[cfg(target_os = "linux")]
fn readiness_control_cdbs(log: &RecordingLog) -> Vec<(u8, u8, u8)> {
    log.borrow()
        .iter()
        .filter(|cdb| matches!(cdb.first(), Some(0x00 | 0x1b)))
        .map(|cdb| (cdb[0], cdb[1], cdb[4]))
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn readiness_wait_sends_one_load_when_drive_asks_for_initializing_command() {
    use std::time::Duration;
    let (mut handle, log) = needs_initializing_load_handle("LIB_INIT01", true);
    let policy = StaticAllowlist::new(["LIB_INIT01"]);
    let mut events = Vec::new();
    let poll = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .wait_for_media_readiness_with_initializing_load(
                MediaFamily::Lto9OrLater,
                None,
                MediaReadinessWaitOptions {
                    wait: true,
                    timeout: Duration::from_secs(60),
                    poll_interval: Duration::from_secs(30),
                },
                crate::MEDIA_READINESS_MAX_INITIALIZING_LOADS,
                || None,
                |event| {
                    events.push(match event {
                        MediaReadinessWaitEvent::Poll(poll) => {
                            format!("poll:{:?}", poll.readiness.sense())
                        }
                        MediaReadinessWaitEvent::InitializingLoad(poll) => {
                            format!("load:{:?}", poll.readiness.sense())
                        }
                        MediaReadinessWaitEvent::InitializingLoadFailed { detail, .. } => {
                            format!("load-failed:{detail}")
                        }
                        MediaReadinessWaitEvent::Cancelled(reason) => format!("cancel:{reason}"),
                    });
                    Ok(())
                },
            )
            .expect("readiness wait completes")
    };

    assert!(poll.readiness.is_ready(), "{poll:?}");
    assert!(!poll.timed_out);
    assert_eq!(
        readiness_control_cdbs(&log),
        vec![(0x00, 0x00, 0x00), (0x1b, 0x01, 0x01), (0x00, 0x00, 0x00)],
        "one TUR, one LOAD IMMED, one TUR"
    );
    assert_eq!(
        events,
        vec![
            "poll:Some((2, 4, 2))".to_string(),
            "load:Some((2, 4, 2))".to_string(),
            "poll:None".to_string(),
        ]
    );
}

/// Recording is a write-ahead boundary in the same trace as the drive commands.
#[cfg(target_os = "linux")]
#[test]
fn readiness_wait_records_attempt_before_load_in_scsi_order() {
    let (mut handle, log) = needs_initializing_load_handle("LIB_RECORD", true);
    let policy = StaticAllowlist::new(["LIB_RECORD"]);
    let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
    log.borrow_mut().clear();
    let poll = drive
        .wait_for_media_readiness_with_initializing_load(
            MediaFamily::Lto9OrLater,
            None,
            MediaReadinessWaitOptions {
                wait: true,
                timeout: std::time::Duration::from_secs(1),
                poll_interval: std::time::Duration::ZERO,
            },
            1,
            || None,
            |event| {
                if matches!(event, MediaReadinessWaitEvent::InitializingLoad(_)) {
                    // FF marks the recorder in the transport's ordered trace.
                    log.borrow_mut().push(vec![0xff]);
                }
                Ok(())
            },
        )
        .expect("wait completes");
    assert!(poll.readiness.is_ready());
    assert_eq!(
        log.borrow().iter().map(|cdb| cdb[0]).collect::<Vec<_>>(),
        vec![0x00, 0xff, 0x1b, 0x00]
    );
}

/// A failed attempt record prevents the state-changing command.
#[cfg(target_os = "linux")]
#[test]
fn readiness_wait_recorder_failure_prevents_load() {
    let (mut handle, log) = needs_initializing_load_handle("LIB_RECORD_FAIL", true);
    let policy = StaticAllowlist::new(["LIB_RECORD_FAIL"]);
    let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
    let error = drive
        .wait_for_media_readiness_with_initializing_load(
            MediaFamily::Lto9OrLater,
            None,
            MediaReadinessWaitOptions {
                wait: true,
                timeout: std::time::Duration::from_secs(1),
                poll_interval: std::time::Duration::ZERO,
            },
            1,
            || None,
            |event| {
                if matches!(event, MediaReadinessWaitEvent::InitializingLoad(_)) {
                    return Err("attempt recorder unavailable".to_string());
                }
                Ok(())
            },
        )
        .expect_err("record failure stops the wait");
    assert_eq!(error, "attempt recorder unavailable");
    assert_eq!(readiness_control_cdbs(&log), vec![(0x00, 0x00, 0x00)]);
}

#[cfg(target_os = "linux")]
#[test]
fn readiness_wait_bounds_initializing_loads_to_its_budget() {
    use std::time::Duration;
    let policy = StaticAllowlist::new(["LIB_INIT02"]);
    let options = MediaReadinessWaitOptions {
        wait: true,
        timeout: Duration::from_millis(50),
        poll_interval: Duration::from_millis(10),
    };

    // The drive keeps asking after the LOAD: the wait sends exactly one and
    // then polls until its deadline.
    let (mut handle, log) = needs_initializing_load_handle("LIB_INIT02", false);
    let poll = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .wait_for_media_readiness_with_initializing_load(
                MediaFamily::Lto9OrLater,
                None,
                options,
                crate::MEDIA_READINESS_MAX_INITIALIZING_LOADS,
                || None,
                |_| Ok(()),
            )
            .expect("readiness wait completes")
    };
    assert!(poll.timed_out, "{poll:?}");
    assert!(poll.readiness.requires_initializing_command());
    let loads = readiness_control_cdbs(&log)
        .into_iter()
        .filter(|(opcode, ..)| *opcode == 0x1b)
        .count();
    assert_eq!(loads, 1, "one LOAD per budget");

    // A spent budget and the plain wait never send LOAD at all.
    for use_plain_wait in [false, true] {
        let (mut handle, log) = needs_initializing_load_handle("LIB_INIT02", true);
        let poll = {
            let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
            if use_plain_wait {
                drive.wait_for_media_readiness(
                    MediaFamily::Lto9OrLater,
                    None,
                    options,
                    || None,
                    |_| Ok(()),
                )
            } else {
                drive.wait_for_media_readiness_with_initializing_load(
                    MediaFamily::Lto9OrLater,
                    None,
                    options,
                    0,
                    || None,
                    |_| Ok(()),
                )
            }
            .expect("readiness wait completes")
        };
        assert!(poll.timed_out, "{poll:?}");
        assert!(
            readiness_control_cdbs(&log)
                .iter()
                .all(|(opcode, ..)| *opcode == 0x00),
            "no LOAD without budget"
        );
    }

    // A single observation (no wait) is read-only even with budget.
    let (mut handle, log) = needs_initializing_load_handle("LIB_INIT02", true);
    let poll = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .wait_for_media_readiness_with_initializing_load(
                MediaFamily::Lto9OrLater,
                None,
                MediaReadinessWaitOptions {
                    wait: false,
                    ..options
                },
                crate::MEDIA_READINESS_MAX_INITIALIZING_LOADS,
                || None,
                |_| Ok(()),
            )
            .expect("readiness observation completes")
    };
    assert!(poll.readiness.requires_initializing_command());
    assert_eq!(readiness_control_cdbs(&log), vec![(0x00, 0x00, 0x00)]);
}

#[test]
fn drive_handle_write_config_rejects_fixed_block_size_zero() {
    // BlockSize::Fixed
    // { size_bytes: 0 } is invalid per model.rs §4.2 and must
    // be rejected at the API boundary, no CDB on the wire.
    let lib = open_drive_test_lib("LIB_WC02");
    let policy = StaticAllowlist::new(["LIB_WC02"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_WC02")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let bad = TapeConfig {
        density_code: None,
        block_size: BlockSize::Fixed { size_bytes: 0 },
        compression: false,
        max_block_size_bytes: 0,
        write_protected: false,
        worm: WormMediaState::Unknown,
    };
    let err = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.write_config(bad).expect_err("size_bytes=0 rejected")
    };
    match err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(msg)),
            ..
        } => {
            assert!(msg.contains("size_bytes: 0"), "{msg}");
        }
        other => panic!("expected InvalidRequest(InvalidInput), got {other:?}"),
    }
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(
        !opcodes.contains(&0x15),
        "no MODE SELECT on rejection: {opcodes:?}"
    );
}

#[test]
fn drive_handle_write_config_rejects_fixed_block_size_above_24_bits() {
    // size_bytes > 0x00FF_FFFF doesn't fit the 3-byte block-
    // descriptor field. Silent truncation would let 0x0100_0000
    // become variable-block.
    let lib = open_drive_test_lib("LIB_WC03");
    let policy = StaticAllowlist::new(["LIB_WC03"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_WC03")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let bad = TapeConfig {
        density_code: None,
        block_size: BlockSize::Fixed {
            size_bytes: 0x0100_0000,
        },
        compression: false,
        max_block_size_bytes: 0,
        write_protected: false,
        worm: WormMediaState::Unknown,
    };
    let err = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .write_config(bad)
            .expect_err("size_bytes > 24-bit rejected")
    };
    match err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(msg)),
            ..
        } => {
            assert!(msg.contains("24-bit"), "{msg}");
        }
        other => panic!("expected InvalidRequest(InvalidInput), got {other:?}"),
    }
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(!opcodes.contains(&0x15));
}

#[test]
fn drive_handle_read_config_rejects_short_rbl_response() {
    // read_config slices
    // the RBL buffer to bytes_transferred before
    // parse_response, so a 4-byte transfer surfaces as
    // MalformedModeResponse instead of being silently parsed
    // with fabricated trailing zeros.
    struct ShortRblTransport<T: SgTransport> {
        inner: T,
    }
    impl<T: SgTransport> SgTransport for ShortRblTransport<T> {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            if cdb[0] == 0x05 {
                buf[..4].copy_from_slice(&[0x00, 0x80, 0x00, 0x00]);
                return Ok(TransferOutcome::clean(4));
            }
            self.inner.execute_in(cdb, buf)
        }
        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            self.inner.execute_none(cdb)
        }
        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_out(cdb, buf)
        }
        fn set_timeout_for(&mut self, class: TimeoutClass) {
            self.inner.set_timeout_for(class);
        }
    }

    let lib = open_drive_test_lib("LIB_RC04");
    let policy = StaticAllowlist::new(["LIB_RC04"]);
    let mut changer_slot = Some(vec![changer_inquiry_response(), vpd80_response("LIB_RC04")]);
    let mut drive_slot = Some(vec![lto9_inquiry(), vpd80_response("DRV_A")]);
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                Ok(Box::new(FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                )) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                Ok(Box::new(ShortRblTransport { inner }) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive
            .read_config()
            .expect_err("short RBL must surface as malformed")
    };
    match err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::MalformedModeResponse(msg),
            ..
        } => {
            assert!(msg.contains("READ BLOCK LIMITS"), "{msg}");
        }
        other => panic!("expected MalformedModeResponse, got {other:?}"),
    }
    assert!(!handle.is_dirty());
}

#[test]
fn drive_handle_write_config_emits_mode_select() {
    let lib = open_drive_test_lib("LIB_WC01");
    let policy = StaticAllowlist::new(["LIB_WC01"]);
    let (factory, log) = multi_recording_factory(vec![
        (
            PathBuf::from("/dev/sg-mock"),
            vec![changer_inquiry_response(), vpd80_response("LIB_WC01")],
        ),
        (
            PathBuf::from("/dev/sg-drive-mock"),
            vec![lto9_inquiry(), vpd80_response("DRV_A")],
        ),
    ]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let cfg = TapeConfig {
        density_code: None,
        block_size: BlockSize::Variable,
        compression: false,
        max_block_size_bytes: 0,
        write_protected: false,
        worm: WormMediaState::Unknown,
    };
    {
        let mut drive = handle.open_drive(0x0100, &policy).expect("drive opens");
        drive.write_config(cfg).expect("write_config ok");
    }
    assert!(!handle.is_dirty());

    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(
        opcodes.contains(&0x15),
        "MODE SELECT CDB 0x15 went out: {opcodes:?}"
    );
}

// =====================================================================
//  §7.7 — composed load / unload / export / import
// =====================================================================

use crate::error::{LoadError, UnloadError};

/// Build a library with one bay (drive A, sg_path /dev/sg-drive),
/// two slots (0x0400 full / 0x0401 empty), and TWO IE ports
/// (0x0300 empty, 0x0301 empty) — wider than the move_medium
/// test rig because export/import need IE ports to target.
pub(super) fn composed_test_lib(serial: &str) -> Library {
    let mut lib = open_drive_test_lib(serial);
    lib.layout.ie_start = 0x0300;
    lib.layout.ie_count = 2;
    lib.ie_ports = vec![
        IePort {
            element_address: 0x0300,
            accessible: true,
            exception: None,
            full: false,
            cartridge: None,
            import_enabled: true,
            export_enabled: true,
        },
        IePort {
            element_address: 0x0301,
            accessible: true,
            exception: None,
            full: false,
            cartridge: None,
            import_enabled: true,
            export_enabled: true,
        },
    ];
    lib
}

/// Standard 4-response open-time script for the changer.
pub(super) fn open_script(serial: &str) -> Vec<Vec<u8>> {
    vec![changer_inquiry_response(), vpd80_response(serial)]
}

pub(super) fn drive_script() -> Vec<Vec<u8>> {
    vec![lto9_inquiry(), vpd80_response("DRV_A")]
}

#[test]
fn load_happy_path_audits_with_load_op_context() {
    let lib = composed_test_lib("LIB_LD01");
    let policy = StaticAllowlist::new(["LIB_LD01"]);
    let (factory, log) = multi_recording_factory(vec![
        (PathBuf::from("/dev/sg-mock"), open_script("LIB_LD01")),
        (PathBuf::from("/dev/sg-drive-mock"), drive_script()),
    ]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    handle
        .load(0x0400, 0x0100, &policy)
        .expect("composed load ok");

    // Snapshot patched: bay loaded, slot empty.
    let bay = &handle.library().drive_bays[0];
    assert!(bay.loaded);
    assert_eq!(bay.loaded_tape.as_deref(), Some("TAPE_A"));
    assert_eq!(bay.source_slot, Some(0x0400));
    assert!(!handle.library().slots[0].full);
    assert!(!handle.is_dirty(), "successful load leaves snapshot clean");

    // CDB log: one 0xA5 (MOVE), one 0x1B (SSC LOAD).
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(opcodes.contains(&0xA5));
    assert!(opcodes.contains(&0x1B));

    // Audit: 4 events, all tagged AuditOp::Load{slot, bay}.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 4);
    let expected_op = AuditOp::Load {
        slot: 0x0400,
        bay: 0x0100,
    };
    for (i, e) in events.iter().enumerate() {
        let op = match e {
            CapturedEvent::Started { op, .. } => *op,
            CapturedEvent::FinishedSuccess { op, .. } => *op,
            other => panic!("event[{i}] unexpected: {other:?}"),
        };
        assert_eq!(op, expected_op, "every event tagged Load{{slot,bay}}");
    }
    // CDB on the first Started is 0xA5 (changer MOVE), second is 0x1B (SSC LOAD).
    match &events[0] {
        CapturedEvent::Started { cdb, .. } => assert_eq!(cdb[0], 0xA5),
        _ => panic!(),
    }
    match &events[2] {
        CapturedEvent::Started { cdb, .. } => assert_eq!(cdb[0], 0x1B),
        _ => panic!(),
    }
}

#[test]
fn load_returns_move_phase_error_on_preflight_fail() {
    let lib = composed_test_lib("LIB_LD02");
    let policy = StaticAllowlist::new(["LIB_LD02"]);
    let (factory, log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_LD02"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");

    // Source bay is empty (the bay starts unloaded in this lib).
    let err = handle
        .load(0x0100 /* not a slot, the bay */, 0x0100, &policy)
        .unwrap_err();
    // SameElement triggers because src == dst.
    assert!(matches!(
        err,
        LoadError::Move(crate::MoveError {
            kind: crate::MoveErrorKind::SameElement { addr: 0x0100 },
            ..
        })
    ));

    // No 0xA5 / 0x1B CDBs.
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(!opcodes.contains(&0xA5));
    assert!(!opcodes.contains(&0x1B));

    // Snapshot unchanged.
    assert!(!handle.is_dirty());
    assert!(!handle.library().drive_bays[0].loaded);
}

#[test]
fn unload_happy_path_uses_source_slot_when_no_destination_given() {
    // Pre-load bay 0x0100 from slot 0x0400; then unload without
    // an explicit destination → should go back to 0x0400.
    let lib = composed_test_lib("LIB_UL01");
    let policy = StaticAllowlist::new(["LIB_UL01"]);
    // First setup discarded — we re-build the factory below with
    // repeat_drive_factory so the drive path can be opened twice
    // (once for load(), once for unload()).
    let (factory, log) = multi_recording_factory(vec![
        (PathBuf::from("/dev/sg-mock"), open_script("LIB_UL01")),
        (PathBuf::from("/dev/sg-drive-mock"), drive_script()),
    ]);
    let handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    // To allow the second open_drive (for unload), we need to
    // build a fresh factory. Re-do the setup with both load and
    // unload scripted.
    drop(handle);
    let (factory, _log_unused) = multi_recording_factory(vec![
        (PathBuf::from("/dev/sg-mock"), open_script("LIB_UL01")),
        // Drive opened TWICE: once for load(), once for unload().
        // Each open consumes std INQUIRY + VPD 0x80, but the
        // multi_recording_factory only returns each path once.
        // Use a fresh drive path entry per phase by mutating the
        // library between phases — keep it simple: seed enough
        // responses to drain over both opens. multi_recording_factory
        // serves a path *once*, so we need a different path each time.
        // Simplest: open drive twice on the same path by using a
        // factory that yields a single drive open with enough
        // canned responses for *both* phases.
        //
        // Actually multi_recording_factory takes a path -> Vec
        // mapping where the Vec is the entire response queue for
        // that path. The path is served once. After that the
        // factory errors with NotFound. So we can't open the same
        // drive path twice through this factory.
        //
        // Workaround: build a custom factory in this test that
        // serves /dev/sg-drive-mock twice, each time returning a
        // freshly-seeded FixtureTransport.
        (PathBuf::from("/dev/sg-drive-mock"), drive_script()),
    ]);
    let (factory, log) = repeat_drive_factory(
        factory,
        PathBuf::from("/dev/sg-drive-mock"),
        drive_script(),
        log,
    );
    // Re-open the library with the new factory.
    let lib = composed_test_lib("LIB_UL01");
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library reopens");

    // Now load + unload.
    handle.load(0x0400, 0x0100, &policy).expect("load ok");
    assert_eq!(handle.library().drive_bays[0].source_slot, Some(0x0400));

    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);
    handle
        .unload(0x0100, /* destination */ None, &policy)
        .expect("unload ok (uses source_slot)");

    // After: slot 0x0400 is full again, bay 0x0100 is empty.
    assert!(handle.library().slots[0].full);
    assert!(!handle.library().drive_bays[0].loaded);
    assert!(!handle.is_dirty());

    // Audit: 4 events, all tagged AuditOp::Unload{bay,
    // dst:Some(0x0400)}. First Started has SSC UNLOAD CDB (0x1B
    // byte4=0), second has MOVE (0xA5).
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 4, "audit has 4 events for composed unload");
    let expected_op = AuditOp::Unload {
        bay: 0x0100,
        dst: Some(0x0400),
    };
    for e in &events {
        let op = match e {
            CapturedEvent::Started { op, .. } => *op,
            CapturedEvent::FinishedSuccess { op, .. } => *op,
            other => panic!("event unexpected: {other:?}"),
        };
        assert_eq!(op, expected_op);
    }
    match &events[0] {
        CapturedEvent::Started { cdb, .. } => assert_eq!(cdb[0], 0x1B), // SSC UNLOAD first
        _ => panic!(),
    }
    match &events[2] {
        CapturedEvent::Started { cdb, .. } => assert_eq!(cdb[0], 0xA5), // MOVE second
        _ => panic!(),
    }

    // sanity for log usage to silence unused-mut warnings if any.
    let _ = &log;
}

/// Wrap an existing factory so that the given path is served TWICE
/// (with a fresh seeded script each time). Used to test composed
/// flows that open the same drive twice.
#[allow(clippy::type_complexity)]
fn repeat_drive_factory(
    mut inner: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>>,
    repeat_path: PathBuf,
    second_script: Vec<Vec<u8>>,
    log: RecordingLog,
) -> (
    Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>>,
    RecordingLog,
) {
    let log_cl = log.clone();
    let mut second_slot = Some(second_script);
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| match inner(path) {
            Ok(t) => Ok(t),
            Err(_) if path == repeat_path => {
                let script = second_slot.take().ok_or_else(|| IoErrorKind {
                    kind: "Other",
                    message: "repeat slot exhausted".into(),
                    raw_os_error: None,
                })?;
                let inner_t = FixtureTransport::new().with_responses(script);
                let wrapped = RecordingTransport::with_log(inner_t, log_cl.clone());
                Ok(Box::new(wrapped) as Box<dyn SgTransport>)
            }
            Err(e) => Err(e),
        });
    (factory, log)
}

#[test]
fn unload_with_unknown_bay_returns_address_unknown() {
    // Pre-fix this returned UnloadError::Move(MoveError::SourceEmpty)
    // — same as a known bay with no source_slot. Now: unknown bay
    // address surfaces distinctly as AddressUnknown, matching §3.1.
    let lib = composed_test_lib("LIB_UL03");
    let policy = StaticAllowlist::new(["LIB_UL03"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_UL03"),
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    // 0x9999 is not in the library's drive_bays.
    let err = handle.unload(0x9999, None, &policy).unwrap_err();
    match err {
        UnloadError::Move(crate::MoveError {
            kind: crate::MoveErrorKind::AddressUnknown { library, addr },
            ..
        }) => {
            assert_eq!(library, "LIB_UL03");
            assert_eq!(addr, 0x9999);
        }
        other => panic!("expected AddressUnknown, got {other:?}"),
    }

    // Single Refused audit event tagged AddressUnknown, not
    // SourceEmpty — the two cases must be distinguishable.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        CapturedEvent::Refused {
            op: AuditOp::Unload {
                bay: 0x9999,
                dst: None
            },
            reason: "AddressUnknown",
        }
    ));
}

#[test]
fn load_returns_open_drive_error_after_move_marks_dirty() {
    // Factory has the changer entry only — no drive entry. The
    // composed load() succeeds at MOVE MEDIUM (against the
    // changer) but then fails at open_drive (factory returns
    // NotFound for /dev/sg-drive-mock → DeviceUnavailable). Per
    // §5.1: snapshot is *patched* (cartridge in bay), is_dirty
    // becomes true.
    let lib = composed_test_lib("LIB_LD03");
    let policy = StaticAllowlist::new(["LIB_LD03"]);
    let (factory, log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_LD03"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");

    let err = handle.load(0x0400, 0x0100, &policy).unwrap_err();
    match err {
        LoadError::OpenDrive(OpenError::DeviceUnavailable { path, .. }) => {
            assert_eq!(path, PathBuf::from("/dev/sg-drive-mock"));
        }
        other => panic!("expected OpenDrive(DeviceUnavailable), got {other:?}"),
    }

    // MOVE went out (changer received the CDB)…
    let move_count = log.borrow().iter().filter(|c| c[0] == 0xA5).count();
    assert_eq!(move_count, 1, "MOVE MEDIUM went out before the open failed");
    // …and patched the snapshot.
    let bay = &handle.library().drive_bays[0];
    assert!(bay.loaded);
    assert_eq!(bay.loaded_tape.as_deref(), Some("TAPE_A"));
    assert!(!handle.library().slots[0].full);
    // Per §5.1: load partial failure marks the snapshot dirty.
    assert!(
        handle.is_dirty(),
        "MOVE ok + downstream fail must set is_dirty=true"
    );
}

/// Transport wrapper that fails the first `execute_none` call
/// with a synthetic [`ScsiError::TransportError`] shaped like a
/// driver-timeout (`driver_status = 0x06`). Subsequent calls
/// pass through. Used to exercise the
/// "transport-error-on-state-changing-CDB → is_dirty = true"
/// path without needing a real flaky device.
#[cfg(target_os = "linux")]
struct FailFirstNoneWithTransportError<T: SgTransport> {
    inner: T,
    fired: bool,
}

#[cfg(target_os = "linux")]
impl<T: SgTransport> FailFirstNoneWithTransportError<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            fired: false,
        }
    }
}

#[cfg(target_os = "linux")]
impl<T: SgTransport> SgTransport for FailFirstNoneWithTransportError<T> {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_in(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        // Forward the CDB so it's recorded by any wrapping
        // RecordingTransport (mirrors reality — the kernel saw
        // the CDB before the driver bailed).
        self.inner.execute_none(cdb)?;
        if !self.fired {
            self.fired = true;
            Err(ScsiError::TransportError {
                status: 0,
                host_status: 0,
                driver_status: 0x06, // SG_ERR_DRIVER_TIMEOUT
                info: 0x1,           // SG_INFO_CHECK
                sense: Vec::new(),
            })
        } else {
            Ok(())
        }
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_out(cdb, buf)
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class)
    }
}

/// Transport wrapper that fails on the (succeed_n + 1)-th call to
/// `execute_none` with a synthetic CheckCondition. Used to test
/// partial-failure paths in composed ops where a real SCSI error
/// after some CDBs have already gone out is the interesting case.
/// `execute_in` calls are forwarded unchanged.
struct FailExecuteNoneAfter<T: SgTransport> {
    inner: T,
    succeed_n: usize,
    count: usize,
}

impl<T: SgTransport> FailExecuteNoneAfter<T> {
    fn new(inner: T, succeed_n: usize) -> Self {
        Self {
            inner,
            succeed_n,
            count: 0,
        }
    }
}

impl<T: SgTransport> SgTransport for FailExecuteNoneAfter<T> {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_in(cdb, buf)
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        // Forward first so the CDB is recorded — mirrors reality
        // (the kernel saw the CDB, the device replied CHECK
        // CONDITION). Then synthesise the failure if we're past
        // the threshold.
        self.inner.execute_none(cdb)?;
        self.count += 1;
        if self.count > self.succeed_n {
            Err(ScsiError::CheckCondition {
                sense: vec![
                    0x70, 0, 0x05, 0, 0, 0, 0, 0x0a, 0, 0, 0, 0, 0x24, 0, 0, 0, 0, 0,
                ],
                bytes_transferred: 0,
            })
        } else {
            Ok(())
        }
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_out(cdb, buf)
    }
}

#[test]
fn unload_returns_move_error_after_unload_keeps_snapshot() {
    // Drive UNLOAD succeeds, then the changer's MOVE fails. Per
    // §5.1: snapshot stays unchanged (the cartridge is still in
    // the bay from the snapshot's perspective AND in reality —
    // the drive released the cartridge mechanically but it
    // hasn't physically moved). is_dirty stays false.
    //
    // Construction: pre-load the bay so unload(bay, None) can
    // resolve a destination via source_slot. The changer
    // transport fails on its first execute_none call (the MOVE),
    // *after* the drive's UNLOAD execute_none has succeeded.
    let mut lib = composed_test_lib("LIB_UL04");
    lib.drive_bays[0].loaded = true;
    lib.drive_bays[0].loaded_tape = Some("TAPE_PRELOADED".into());
    lib.drive_bays[0].source_slot = Some(0x0400);
    lib.slots[0].full = false;
    lib.slots[0].cartridge = None;
    let policy = StaticAllowlist::new(["LIB_UL04"]);

    // Custom factory: changer wrapped in FailExecuteNoneAfter(0)
    // so its first execute_none (the MOVE) fails; drive
    // unwrapped so its UNLOAD succeeds.
    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(open_script("LIB_UL04"));
    let mut drive_slot = Some(drive_script());
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                // Fail on the very first execute_none (the MOVE).
                let faulted = FailExecuteNoneAfter::new(recorded, 0);
                Ok(Box::new(faulted) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                Ok(Box::new(recorded) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    let snapshot_before = handle.library().clone();

    let err = handle.unload(0x0100, None, &policy).unwrap_err();
    match err {
        UnloadError::Move(crate::MoveError {
            kind: crate::MoveErrorKind::ScsiError(_),
            ..
        }) => {}
        other => panic!("expected UnloadError::Move(ScsiError), got {other:?}"),
    }

    // Both CDBs went out: drive UNLOAD (0x1B) and the failing
    // changer MOVE (0xA5).
    let log_ref = log.borrow();
    let opcodes: Vec<u8> = log_ref.iter().map(|c| c[0]).collect();
    assert!(opcodes.contains(&0x1B), "SSC UNLOAD went out: {opcodes:?}");
    assert!(opcodes.contains(&0xA5), "MOVE MEDIUM went out: {opcodes:?}");
    drop(log_ref);

    // Per §5.1: snapshot unchanged on this path. is_dirty stays
    // as it was (false).
    assert_eq!(handle.library(), &snapshot_before);
    assert!(!handle.is_dirty());
}

#[test]
fn unload_refuses_when_no_destination_and_no_source_slot() {
    // Bay is loaded but source_slot is None (e.g., cartridge came
    // from IE port; no natural home). unload() with no explicit
    // destination has nothing to do.
    let mut lib = composed_test_lib("LIB_UL02");
    lib.drive_bays[0].loaded = true;
    lib.drive_bays[0].loaded_tape = Some("ORPHAN".into());
    lib.drive_bays[0].source_slot = None;
    let policy = StaticAllowlist::new(["LIB_UL02"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_UL02"),
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    let err = handle.unload(0x0100, None, &policy).unwrap_err();
    assert!(matches!(
        err,
        UnloadError::Move(crate::MoveError {
            kind: crate::MoveErrorKind::SourceEmpty { addr: 0x0100 },
            ..
        })
    ));

    // Snapshot unchanged; is_dirty unchanged.
    assert!(handle.library().drive_bays[0].loaded);
    assert!(!handle.is_dirty());

    // Single Refused audit event with op = Unload{bay, dst: None}.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        CapturedEvent::Refused {
            op: AuditOp::Unload {
                bay: 0x0100,
                dst: None,
            },
            reason: "SourceEmpty",
        }
    ));
}

#[test]
fn ie_endpoint_move_marks_snapshot_dirty() {
    // Move slot → IE port. The CDB succeeded, but per the §7.10
    // live finding, IE-port destinations are vendor-specific:
    // HPE physical libraries park the cartridge in the IE port,
    // Quadstor's VTL vaults the cartridge immediately (IE port
    // returns to empty). We can't trust the snapshot patch, so
    // is_dirty must be set on success when either endpoint is
    // an IE port.
    let lib = composed_test_lib("LIB_IE_DIRTY");
    let policy = StaticAllowlist::new(["LIB_IE_DIRTY"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_IE_DIRTY"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);
    assert!(!handle.is_dirty(), "starts clean");

    // Slot 0x0400 (full) → IE port 0x0300 (empty).
    handle
        .move_medium(0x0400, 0x0300, &policy)
        .expect("move ok");

    // Snapshot was still patched (slot empty, IE full) — that
    // matches HPE behavior. But is_dirty=true because the patch
    // may not match Quadstor or other vendors.
    assert!(!handle.library().slots[0].full);
    assert!(handle.library().ie_ports[0].full);
    assert!(
        handle.is_dirty(),
        "IE-endpoint moves mark snapshot dirty (vendor-specific behavior)"
    );

    // Audit Finished{Success} carries dirty=true so consumers
    // filtering on dirty can pick this up without re-reading
    // is_dirty().
    let events = audit.lock().unwrap().clone();
    match events.last().expect("at least one event") {
        CapturedEvent::FinishedSuccess { .. } => {
            // CapturedEvent::FinishedSuccess in the test helper
            // doesn't surface the `dirty` field; verify via the
            // handle's is_dirty() (above).
        }
        other => panic!("expected FinishedSuccess, got {other:?}"),
    }
}

#[test]
fn ie_to_slot_move_also_marks_dirty() {
    // Symmetric: IE port → slot. Same vendor-specific concerns
    // for the source side.
    let mut lib = composed_test_lib("LIB_IE_DIRTY2");
    // Pre-occupy IE 0x0300 and empty slot 0x0400.
    lib.ie_ports[0].full = true;
    lib.ie_ports[0].cartridge = Some("INBOUND".into());
    lib.slots[0].full = false;
    lib.slots[0].cartridge = None;
    let policy = StaticAllowlist::new(["LIB_IE_DIRTY2"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_IE_DIRTY2"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    assert!(!handle.is_dirty());

    handle
        .move_medium(0x0300, 0x0400, &policy)
        .expect("move ok");
    assert!(
        handle.is_dirty(),
        "IE-endpoint moves (either side) mark dirty"
    );
}

#[test]
fn slot_to_bay_move_does_not_mark_dirty() {
    // Sanity: a move with NEITHER endpoint an IE port leaves
    // dirty unchanged. Pin this so the IE-dirty logic doesn't
    // accidentally over-fire.
    let lib = composed_test_lib("LIB_CLEAN");
    let policy = StaticAllowlist::new(["LIB_CLEAN"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_CLEAN"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    // slot 0x0400 (full) → bay 0x0100 (empty). Neither endpoint
    // is an IE port.
    handle
        .move_medium(0x0400, 0x0100, &policy)
        .expect("move ok");
    assert!(
        !handle.is_dirty(),
        "non-IE moves don't touch the dirty flag"
    );
}

#[test]
fn export_uses_first_available_ie_port() {
    // First IE port (0x0300) is full, second (0x0301) is empty.
    // export(slot=0x0400) should target 0x0301.
    let mut lib = composed_test_lib("LIB_EX01");
    lib.ie_ports[0].full = true;
    lib.ie_ports[0].cartridge = Some("OCCUPIED".into());
    let policy = StaticAllowlist::new(["LIB_EX01"]);
    let (factory, log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_EX01"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    handle.export(0x0400, &policy).expect("export ok");
    // Slot empty, IE 0x0301 now full with TAPE_A.
    assert!(!handle.library().slots[0].full);
    assert!(handle.library().ie_ports[1].full);
    assert_eq!(
        handle.library().ie_ports[1].cartridge.as_deref(),
        Some("TAPE_A")
    );

    // Audit: Started{Export{slot, ie:Some(0x0301)}} + Finished.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    let expected_op = AuditOp::Export {
        slot: 0x0400,
        ie: Some(0x0301),
    };
    for e in &events {
        let op = match e {
            CapturedEvent::Started { op, .. } => *op,
            CapturedEvent::FinishedSuccess { op, .. } => *op,
            _ => panic!(),
        };
        assert_eq!(op, expected_op);
    }
    // One 0xA5 MOVE went out.
    let move_count = log.borrow().iter().filter(|c| c[0] == 0xA5).count();
    assert_eq!(move_count, 1);
}

#[test]
fn export_refused_when_all_ie_ports_full() {
    let mut lib = composed_test_lib("LIB_EX02");
    for ie in &mut lib.ie_ports {
        ie.full = true;
        ie.cartridge = Some("FULL".into());
    }
    let policy = StaticAllowlist::new(["LIB_EX02"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_EX02"),
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    let err = handle.export(0x0400, &policy).unwrap_err();
    assert!(matches!(
        err,
        crate::MoveError {
            kind: crate::MoveErrorKind::DestinationFull { .. },
            ..
        }
    ));

    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        CapturedEvent::Refused {
            op: AuditOp::Export {
                slot: 0x0400,
                ie: None
            },
            reason: "DestinationFull",
        }
    ));
}

#[test]
fn import_uses_first_occupied_ie_port() {
    let mut lib = composed_test_lib("LIB_IM01");
    // Pre-occupy IE port 0x0301 (not 0x0300) — import should
    // target the first FULL one it finds (0x0301).
    lib.ie_ports[1].full = true;
    lib.ie_ports[1].cartridge = Some("INBOUND".into());
    // Make the destination slot empty.
    lib.slots[0].full = false;
    lib.slots[0].cartridge = None;
    let policy = StaticAllowlist::new(["LIB_IM01"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_IM01"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    handle.import(0x0400, &policy).expect("import ok");
    assert!(handle.library().slots[0].full);
    assert_eq!(
        handle.library().slots[0].cartridge.as_deref(),
        Some("INBOUND")
    );
    assert!(!handle.library().ie_ports[1].full);

    let events = audit.lock().unwrap().clone();
    let expected_op = AuditOp::Import {
        ie: Some(0x0301),
        slot: 0x0400,
    };
    for e in &events {
        let op = match e {
            CapturedEvent::Started { op, .. } => *op,
            CapturedEvent::FinishedSuccess { op, .. } => *op,
            _ => panic!(),
        };
        assert_eq!(op, expected_op);
    }
}

#[test]
fn import_refused_when_no_ie_port_occupied() {
    // All IE ports empty.
    let lib = composed_test_lib("LIB_IM02");
    // composed_test_lib leaves slot 0x0400 full — make it empty
    // so the destination is plausible (not required for the
    // refusal path, but keeps the snapshot internally consistent).
    let mut lib = lib;
    lib.slots[0].full = false;
    lib.slots[0].cartridge = None;
    let policy = StaticAllowlist::new(["LIB_IM02"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_IM02"),
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    let err = handle.import(0x0400, &policy).unwrap_err();
    assert!(matches!(
        err,
        crate::MoveError {
            kind: crate::MoveErrorKind::SourceEmpty { .. },
            ..
        }
    ));

    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        CapturedEvent::Refused {
            op: AuditOp::Import {
                ie: None,
                slot: 0x0400
            },
            reason: "SourceEmpty",
        }
    ));

    // Silence dead-code warning on LoadError / UnloadError if no
    // other test in this file uses these specific variants.
    let _: fn(MoveError) -> LoadError = LoadError::Move;
    let _: fn(OpenError) -> LoadError = LoadError::OpenDrive;
    let _: fn(DriveOpError) -> LoadError = LoadError::DriveLoad;
    let _: fn(OpenError) -> UnloadError = UnloadError::OpenDrive;
    let _: fn(DriveOpError) -> UnloadError = UnloadError::DriveUnload;
    let _: fn(MoveError) -> UnloadError = UnloadError::Move;
}

// =====================================================================
//  §7.8 — lock_removal / allow_removal + RemovalLockGuard
// =====================================================================

#[test]
fn lock_removal_issues_correct_cdb_and_audits() {
    let lib = composed_test_lib("LIB_LK01");
    let policy = StaticAllowlist::new(["LIB_LK01"]);
    let (factory, log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_LK01"),
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    // Hold the guard explicitly — don't auto-drop yet, so we can
    // observe just the PREVENT half before the ALLOW fires.
    {
        let _guard = handle.lock_removal().expect("lock ok");
        // Verify the PREVENT CDB went out.
        let pa_cdbs: Vec<Vec<u8>> = log
            .borrow()
            .iter()
            .filter(|c| c[0] == 0x1E)
            .cloned()
            .collect();
        assert_eq!(pa_cdbs.len(), 1, "exactly one PREVENT/ALLOW CDB so far");
        assert_eq!(pa_cdbs[0], vec![0x1E, 0x00, 0x00, 0x00, 0x01, 0x00]);

        let events = audit.lock().unwrap().clone();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            CapturedEvent::Started {
                op: AuditOp::LockRemoval,
                cdb,
            } if cdb[0] == 0x1E && cdb[4] == 0x01
        ));
        assert!(matches!(
            events[1],
            CapturedEvent::FinishedSuccess {
                op: AuditOp::LockRemoval,
                snapshot_patched: false,
            }
        ));
    }
    // Guard dropped here — best-effort ALLOW fires automatically.
    // After Drop, the log should contain a second 0x1E CDB with
    // byte 4 = 0x00 (ALLOW).
    let pa_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0x1E)
        .cloned()
        .collect();
    assert_eq!(pa_cdbs.len(), 2, "PREVENT then ALLOW after Drop");
    assert_eq!(pa_cdbs[0], vec![0x1E, 0x00, 0x00, 0x00, 0x01, 0x00]);
    assert_eq!(pa_cdbs[1], vec![0x1E, 0x00, 0x00, 0x00, 0x00, 0x00]);

    let events = audit.lock().unwrap().clone();
    // Started{Lock} + Finished{Lock} + Started{Allow} + Finished{Allow}
    assert_eq!(events.len(), 4);
    assert!(matches!(
        events[2],
        CapturedEvent::Started {
            op: AuditOp::AllowRemoval,
            ..
        }
    ));
    assert!(matches!(
        events[3],
        CapturedEvent::FinishedSuccess {
            op: AuditOp::AllowRemoval,
            snapshot_patched: false,
        }
    ));
}

#[test]
fn allow_removal_direct_issues_correct_cdb_and_audits() {
    let lib = composed_test_lib("LIB_LK02");
    let policy = StaticAllowlist::new(["LIB_LK02"]);
    let (factory, log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_LK02"),
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    // Direct call — no guard involved. Useful in daemon code that
    // tracks lock state separately.
    handle.allow_removal().expect("allow ok");

    let cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0x1E)
        .cloned()
        .collect();
    assert_eq!(cdbs.len(), 1);
    assert_eq!(cdbs[0], vec![0x1E, 0x00, 0x00, 0x00, 0x00, 0x00]);

    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        CapturedEvent::Started {
            op: AuditOp::AllowRemoval,
            cdb,
        } if cdb[0] == 0x1E && cdb[4] == 0x00
    ));
    assert!(matches!(
        events[1],
        CapturedEvent::FinishedSuccess {
            op: AuditOp::AllowRemoval,
            ..
        }
    ));
}

#[test]
fn guard_release_returns_result_and_suppresses_drop() {
    // release() consumes the guard and returns the ALLOW result.
    // After that, Drop must NOT fire a second ALLOW.
    let lib = composed_test_lib("LIB_LK03");
    let policy = StaticAllowlist::new(["LIB_LK03"]);
    let (factory, log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_LK03"),
    )]);
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let guard = handle.lock_removal().expect("lock ok");
    guard.release().expect("release ok");

    // Total: one PREVENT + one ALLOW. NOT two ALLOWs.
    let pa_cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0x1E)
        .cloned()
        .collect();
    assert_eq!(pa_cdbs.len(), 2, "exactly one PREVENT + one ALLOW");
    assert_eq!(pa_cdbs[0][4], 0x01, "first is PREVENT");
    assert_eq!(pa_cdbs[1][4], 0x00, "second is ALLOW");
}

#[test]
fn guard_supports_protected_move_via_deref_mut() {
    // The critical-section test: lock_removal → call move_medium
    // through the guard → guard drops → ALLOW fires. While the
    // guard is alive, the operator must be able to do moves. The
    // CDB sequence must be exactly:
    //   PREVENT (0x1E byte4=0x01) → MOVE MEDIUM (0xA5) → ALLOW
    //   (0x1E byte4=0x00)
    // — and ALL THREE must show up in the log, with MOVE between
    // PREVENT and ALLOW.
    let lib = composed_test_lib("LIB_LK05");
    let policy = StaticAllowlist::new(["LIB_LK05"]);
    let (factory, log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_LK05"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");

    {
        let mut guard = handle.lock_removal().expect("lock ok");
        // Call move_medium directly on the guard — DerefMut makes
        // every ChangerHandle method available. composed_test_lib
        // ships with one slot 0x0400 (full) and one IE port
        // 0x0300 (empty); move slot → IE.
        guard
            .move_medium(0x0400, 0x0300, &policy)
            .expect("move ok inside lock");
    } // guard drops here → ALLOW fires

    // Filter the CDB log down to the two opcodes we care about
    // and confirm the order.
    let interesting: Vec<u8> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0x1E || c[0] == 0xA5)
        .map(|c| if c[0] == 0x1E { c[4] } else { 0xA5 })
        .collect();
    // Coding: PREVENT = 0x01, MOVE = 0xA5, ALLOW = 0x00.
    assert_eq!(
        interesting,
        vec![0x01, 0xA5, 0x00],
        "PREVENT → MOVE → ALLOW in order"
    );

    // Snapshot was patched by the move.
    assert!(!handle.library().slots[0].full);
    assert!(handle.library().ie_ports[0].full);
    assert_eq!(
        handle.library().ie_ports[0].cartridge.as_deref(),
        Some("TAPE_A")
    );
}

#[test]
fn lock_removal_returns_scsi_error_when_cdb_fails() {
    // Custom factory: changer's execute_none fails on first call
    // (which is PREVENT). Caller sees Err. No guard is returned.
    let lib = composed_test_lib("LIB_LK04");
    let policy = StaticAllowlist::new(["LIB_LK04"]);
    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(open_script("LIB_LK04"));
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                let faulted = FailExecuteNoneAfter::new(recorded, 0);
                Ok(Box::new(faulted) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    let err = handle.lock_removal().unwrap_err();
    // The synthetic failure is a CheckCondition.
    assert!(matches!(err, ScsiError::CheckCondition { .. }));

    // CDB was attempted (recorded) — the failure is at the
    // device layer, not at the build layer.
    let cdbs: Vec<Vec<u8>> = log
        .borrow()
        .iter()
        .filter(|c| c[0] == 0x1E)
        .cloned()
        .collect();
    assert_eq!(cdbs.len(), 1, "the PREVENT CDB went out before failing");

    // Audit: Started{LockRemoval} + Finished{ScsiError}.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        CapturedEvent::Started {
            op: AuditOp::LockRemoval,
            ..
        }
    ));
    assert!(matches!(
        &events[1],
        CapturedEvent::FinishedScsiError {
            op: AuditOp::LockRemoval,
            ..
        }
    ));

    // Silence dead-code on RemovalLockGuard's Debug impl: at
    // least one test surfaces it via the lock-removal sequence.
    // The struct is also re-exported at crate::RemovalLockGuard,
    // so this is just defensive.
    let _ = std::any::type_name::<RemovalLockGuard<'_>>();
}

// -- Operation-class timeouts + completion-unknown failures ------

#[test]
fn timeout_class_durations_match_operational_reality() {
    // Lock the numbers so a refactor that picks a too-short
    // window for the slow ops surfaces as a test failure
    // rather than as a real-hardware timeout in production.
    use crate::transport::TimeoutClass;
    assert_eq!(TimeoutClass::Inquiry.duration_ms(), 60_000);
    assert_eq!(TimeoutClass::PreventAllow.duration_ms(), 60_000);
    assert_eq!(TimeoutClass::ReadElementStatus.duration_ms(), 60_000);
    // MSL3040 MOVE is 8-20s in practice; window must allow
    // ~6× the typical so retries don't get torn down.
    assert_eq!(TimeoutClass::Move.duration_ms(), 120_000);
    // INIT and LOAD/UNLOAD can run to minutes on big libraries
    // / cold drives.
    assert_eq!(TimeoutClass::InitElementStatus.duration_ms(), 600_000);
    assert_eq!(TimeoutClass::LoadUnload.duration_ms(), 600_000);
}

#[cfg(target_os = "linux")]
#[test]
fn move_with_transport_error_marks_snapshot_dirty() {
    // Inject a driver-timeout-shaped TransportError on the MOVE
    // CDB. Completion is ambiguous (the robot may have moved
    // the cartridge even though we didn't get the status back),
    // so is_dirty must be true and the snapshot patch must NOT
    // have been applied.
    let lib = composed_test_lib("LIB_TX01");
    let policy = StaticAllowlist::new(["LIB_TX01"]);
    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(open_script("LIB_TX01"));
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            assert_eq!(path, Path::new("/dev/sg-mock"));
            let inner =
                FixtureTransport::new().with_responses(changer_slot.take().ok_or_else(|| {
                    IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    }
                })?);
            let recorded = RecordingTransport::with_log(inner, log_cl.clone());
            let faulted = FailFirstNoneWithTransportError::new(recorded);
            Ok(Box::new(faulted) as Box<dyn SgTransport>)
        });
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    let snapshot_before = handle.library().clone();
    let (hook, audit) = capture_audit();
    handle.set_audit_hook(hook);

    let err = handle
        .move_medium(0x0400, 0x0100, &policy)
        .expect_err("MOVE must fail with the injected transport error");
    match err {
        crate::MoveError {
            kind:
                crate::MoveErrorKind::ScsiError(ScsiError::TransportError {
                    driver_status: 0x06,
                    ..
                }),
            ..
        } => {}
        other => panic!("expected MoveError::ScsiError(TransportError), got {other:?}"),
    }

    // Snapshot patch was NOT applied (slot still full, bay still
    // empty), but is_dirty IS set because the CDB outcome is
    // ambiguous — the cartridge might actually be mid-flight.
    assert_eq!(handle.library().slots, snapshot_before.slots);
    assert_eq!(handle.library().drive_bays, snapshot_before.drive_bays);
    assert!(
        handle.is_dirty(),
        "transport-error MOVE must mark snapshot dirty (completion unknown)"
    );

    // CDB log: the MOVE went out before the synthetic failure.
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(opcodes.contains(&0xA5), "MOVE CDB went out: {opcodes:?}");

    // Audit: Started{Move} + Finished{ScsiError, dirty=true}.
    let events = audit.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    match &events[1] {
        CapturedEvent::FinishedScsiError { summary, .. } => {
            assert!(
                summary.contains("transport error"),
                "summary names the transport error: {summary}"
            );
        }
        other => panic!("expected FinishedScsiError, got {other:?}"),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn rescan_with_init_transport_error_marks_snapshot_dirty() {
    // INITIALIZE ELEMENT STATUS times out mid-walk: the
    // changer's internal element-state cache may be partially
    // re-derived. Snapshot must be marked dirty alongside the
    // hard error so the caller doesn't keep trusting the
    // pre-INIT view.
    let lib = composed_test_lib("LIB_TX02");
    let policy = StaticAllowlist::new(["LIB_TX02"]);
    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(open_script("LIB_TX02"));
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            assert_eq!(path, Path::new("/dev/sg-mock"));
            let inner =
                FixtureTransport::new().with_responses(changer_slot.take().ok_or_else(|| {
                    IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    }
                })?);
            let recorded = RecordingTransport::with_log(inner, log_cl.clone());
            let faulted = FailFirstNoneWithTransportError::new(recorded);
            Ok(Box::new(faulted) as Box<dyn SgTransport>)
        });
    let mut handle = lib.open_with(&policy, factory).expect("library opens");

    let err = handle
        .rescan()
        .expect_err("INIT must fail with the injected transport error");
    match err {
        RescanError::ScsiError(ScsiError::TransportError {
            driver_status: 0x06,
            ..
        }) => {}
        other => panic!("expected RescanError::ScsiError(TransportError), got {other:?}"),
    }
    assert!(
        handle.is_dirty(),
        "transport-error INIT must mark snapshot dirty (changer state may be partial)"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn composed_unload_with_drive_transport_error_marks_dirty() {
    // SSC UNLOAD times out on the drive (before the changer
    // MOVE phase). Per the new semantics, the drive may have
    // actually ejected the cartridge mechanically — bay state
    // is no longer trustworthy. Snapshot marked dirty even
    // though the composed unload's MOVE never ran.
    let mut lib = composed_test_lib("LIB_TX03");
    lib.drive_bays[0].loaded = true;
    lib.drive_bays[0].loaded_tape = Some("TAPE_TX03".into());
    lib.drive_bays[0].source_slot = Some(0x0400);
    lib.slots[0].full = false;
    lib.slots[0].cartridge = None;
    let policy = StaticAllowlist::new(["LIB_TX03"]);

    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(open_script("LIB_TX03"));
    let mut drive_slot = Some(drive_script());
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                Ok(Box::new(recorded) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                let faulted = FailFirstNoneWithTransportError::new(recorded);
                Ok(Box::new(faulted) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");

    let err = handle.unload(0x0100, None, &policy).unwrap_err();
    match err {
        UnloadError::DriveUnload(crate::DriveOpError {
            kind:
                crate::DriveOpErrorKind::ScsiError(ScsiError::TransportError {
                    driver_status: 0x06,
                    ..
                }),
            ..
        }) => {}
        other => panic!("expected DriveUnload(ScsiError::TransportError), got {other:?}"),
    }
    assert!(
        handle.is_dirty(),
        "transport-error SSC UNLOAD must mark snapshot dirty (bay state ambiguous)"
    );

    // Only the drive UNLOAD CDB went out — no changer MOVE.
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(opcodes.contains(&0x1B), "SSC UNLOAD went out: {opcodes:?}");
    assert!(
        !opcodes.contains(&0xA5),
        "changer MOVE must NOT have been attempted: {opcodes:?}"
    );
}

// -- DirtyCause reporting ----------------------------------------

#[cfg(target_os = "linux")]
#[test]
fn move_transport_error_records_completion_unknown_cause() {
    // The same scenario as
    // move_with_transport_error_marks_snapshot_dirty above —
    // re-run to assert the cause label, not just is_dirty.
    let lib = composed_test_lib("LIB_CAUSE01");
    let policy = StaticAllowlist::new(["LIB_CAUSE01"]);
    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(open_script("LIB_CAUSE01"));
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            assert_eq!(path, Path::new("/dev/sg-mock"));
            let inner =
                FixtureTransport::new().with_responses(changer_slot.take().ok_or_else(|| {
                    IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    }
                })?);
            let recorded = RecordingTransport::with_log(inner, log_cl.clone());
            let faulted = FailFirstNoneWithTransportError::new(recorded);
            Ok(Box::new(faulted) as Box<dyn SgTransport>)
        });
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    let _ = handle
        .move_medium(0x0400, 0x0100, &policy)
        .expect_err("MOVE must fail");
    assert_eq!(
        handle.dirty_cause(),
        Some(DirtyCause::CompletionUnknown),
        "transport-error MOVE should report CompletionUnknown"
    );
}

#[test]
fn ie_endpoint_move_records_vendor_semantics_cause() {
    let mut lib = composed_test_lib("LIB_CAUSE02");
    lib.slots[0].full = true;
    lib.slots[0].cartridge = Some("CART_C2".into());
    let policy = StaticAllowlist::new(["LIB_CAUSE02"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_CAUSE02"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    handle
        .move_medium(0x0400, 0x0300, &policy)
        .expect("slot → IE move succeeds against fixture");
    assert_eq!(
        handle.dirty_cause(),
        Some(DirtyCause::VendorSemantics),
        "successful IE-touching move should report VendorSemantics"
    );
}

#[test]
fn composed_load_partial_failure_records_partial_failure_cause() {
    // The same setup as
    // composed_load_partial_failure_sets_is_dirty above:
    // MOVE succeeds against the changer, then open_drive
    // fails because /dev/sg-drive-mock isn't in the factory
    // bag. The composed `load`'s post-MOVE phase failed →
    // PartialFailure.
    let lib = composed_test_lib("LIB_CAUSE03");
    let policy = StaticAllowlist::new(["LIB_CAUSE03"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_CAUSE03"),
    )]);
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");
    let _ = handle
        .load(0x0400, 0x0100, &policy)
        .expect_err("load must fail at open_drive");
    assert_eq!(
        handle.dirty_cause(),
        Some(DirtyCause::PartialFailure),
        "post-MOVE composed-op failure should report PartialFailure"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn composed_load_drive_transport_error_records_completion_unknown() {
    // MOVE succeeds, drive opens, SSC LOAD then fails with a
    // synthetic transport timeout. Per the post-MOVE
    // classification: cartridge moved AND drive may have
    // actually loaded — `CompletionUnknown`, not the
    // collapsed-to-PartialFailure label.
    let lib = composed_test_lib("LIB_CAUSE05");
    let policy = StaticAllowlist::new(["LIB_CAUSE05"]);

    let log: RecordingLog = RecordingLog::new();
    let log_cl = log.clone();
    let mut changer_slot = Some(open_script("LIB_CAUSE05"));
    let mut drive_slot = Some(drive_script());
    #[allow(clippy::type_complexity)]
    let factory: Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>> =
        Box::new(move |path: &Path| {
            if path == Path::new("/dev/sg-mock") {
                let inner = FixtureTransport::new().with_responses(
                    changer_slot.take().ok_or_else(|| IoErrorKind {
                        kind: "Other",
                        message: "changer drained".into(),
                        raw_os_error: None,
                    })?,
                );
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                Ok(Box::new(recorded) as Box<dyn SgTransport>)
            } else if path == Path::new("/dev/sg-drive-mock") {
                let inner =
                    FixtureTransport::new().with_responses(drive_slot.take().ok_or_else(|| {
                        IoErrorKind {
                            kind: "Other",
                            message: "drive drained".into(),
                            raw_os_error: None,
                        }
                    })?);
                let recorded = RecordingTransport::with_log(inner, log_cl.clone());
                let faulted = FailFirstNoneWithTransportError::new(recorded);
                Ok(Box::new(faulted) as Box<dyn SgTransport>)
            } else {
                Err(IoErrorKind {
                    kind: "NotFound",
                    message: format!("unknown path {path:?}"),
                    raw_os_error: None,
                })
            }
        });
    let mut handle = lib
        .open_with(&policy, with_inventory(&lib, factory))
        .expect("library opens");

    let err = handle
        .load(0x0400, 0x0100, &policy)
        .expect_err("load must fail at SSC LOAD");
    match err {
        LoadError::DriveLoad(crate::DriveOpError {
            kind:
                crate::DriveOpErrorKind::ScsiError(ScsiError::TransportError {
                    driver_status: 0x06,
                    ..
                }),
            ..
        }) => {}
        other => panic!("expected DriveLoad(ScsiError::TransportError), got {other:?}"),
    }
    assert_eq!(
        handle.dirty_cause(),
        Some(DirtyCause::CompletionUnknown),
        "drive-LOAD transport error must report CompletionUnknown, not PartialFailure"
    );

    // Both CDBs went out: MOVE (0xA5) and SSC LOAD (0x1B).
    let opcodes: Vec<u8> = log.borrow().iter().map(|c| c[0]).collect();
    assert!(opcodes.contains(&0xA5), "MOVE CDB went out: {opcodes:?}");
    assert!(
        opcodes.contains(&0x1B),
        "SSC LOAD CDB went out: {opcodes:?}"
    );
}

#[test]
fn fresh_handle_has_no_dirty_cause() {
    let lib = composed_test_lib("LIB_CAUSE04");
    let policy = StaticAllowlist::new(["LIB_CAUSE04"]);
    let (factory, _log) = multi_recording_factory(vec![(
        PathBuf::from("/dev/sg-mock"),
        open_script("LIB_CAUSE04"),
    )]);
    let handle = lib.open_with(&policy, factory).expect("library opens");
    assert!(!handle.is_dirty());
    assert_eq!(handle.dirty_cause(), None);
}

/// Build raw RES bytes for a 1-drive, 0-slot, 0-IE library —
/// guaranteed to mismatch the real-MSL3040 fixture's shape.
fn build_synthetic_es_one_drive() -> Vec<u8> {
    // SMC-3 layout:
    //   8-byte Element Status Data header:
    //     first_element_address = 0x0001, num_elements = 1,
    //     reserved, byte_count = 0x14 (= 8 page header + 12 desc)
    //   8-byte Page header:
    //     element_type = 0x04 (DataTransfer), flags = 0,
    //     desc_len = 0x000c, reserved, byte_count = 0x0c
    //   12-byte Element descriptor:
    //     address = 0x0001, flags = 0 (empty), remaining 10 zeros
    let mut bytes = vec![
        // Element Status Data header
        0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x14, // Page header
        0x04, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x0c,
        // Element descriptor: address 0x0001, flags = 0
        0x00, 0x01,
    ];
    bytes.extend_from_slice(&[0u8; 10]);
    bytes
}

/// Standalone control commands use the SSC builder and VPD audit authority.
#[test]
fn standalone_removal_commands_audit_the_drive_and_release_invalidates_proof() {
    let path = Path::new("/dev/sg-standalone");
    let transport =
        FixtureTransport::new().with_responses([lto9_inquiry(), vpd80_response("DRV_STANDALONE")]);
    let mut drive = DriveHandle::open_standalone_with_transport(
        path,
        Box::new(transport),
        &StaticAllowlist::new(["DRV_STANDALONE"]),
    )
    .unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    drive.set_audit_hook(move |event| {
        if let AuditEvent::Started { subject, cdb, .. } = event {
            captured.lock().unwrap().push((
                subject.kind().to_string(),
                subject.id().map(str::to_string),
                cdb.to_vec(),
            ));
        }
    });
    let generation = drive.identity_generation();
    drive.prevent_medium_removal().unwrap();
    assert_eq!(drive.identity_generation(), generation);
    drive.allow_medium_removal().unwrap();
    assert!(drive.identity_generation() > generation);
    assert!(matches!(
        drive.write_block_with_identity_generation(&[0; 64], generation),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::IdentityInvalidated { .. },
            ..
        })
    ));
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 2);
    for (index, (kind, serial, cdb)) in events.iter().enumerate() {
        assert_eq!(kind, "drive");
        assert_eq!(serial.as_deref(), Some("DRV_STANDALONE"));
        assert_eq!(*cdb, remanence_scsi::prevent_allow::build_cdb(index == 0));
    }
}

/// Missing serial permission does not replace the ordinary device allowlist.
#[test]
fn standalone_policy_denies_unlisted_devices_and_ephemeral_audit_authority() {
    let path = Path::new("/dev/sg-standalone");
    let fixture = || FixtureTransport::new().with_responses([lto9_inquiry(), Vec::new()]);
    let policy = StaticAllowlist::default().with_unserialized_device_allowed(path);
    assert!(matches!(
        DriveHandle::open_standalone_with_transport(path, Box::new(fixture()), &policy),
        Err(OpenError::DeviceNotAllowed { .. })
    ));
    let policy =
        StaticAllowlist::new(["/dev/sg-standalone"]).with_unserialized_device_allowed(path);
    let mut drive =
        DriveHandle::open_standalone_with_transport(path, Box::new(fixture()), &policy).unwrap();
    assert!(drive.drive().serial.is_empty());
    drive.set_audit_hook(|_| panic!("ephemeral devices have no persistent audit authority"));
    drive.prevent_medium_removal().unwrap();
    assert!(matches!(
        drive.write_block(&[0; 64]),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::EphemeralReadOnly,
            ..
        })
    ));
    assert!(matches!(
        drive.write_filemarks(1),
        Err(crate::TapeIoError {
            kind: crate::TapeIoErrorKind::EphemeralReadOnly,
            ..
        })
    ));
}

/// Supply live RES responses for command fixtures, updating only on successful moves.
pub(super) fn with_inventory<F>(
    library: &Library,
    mut factory: F,
) -> impl FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>
where
    F: FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind> + 'static,
{
    let library = library.clone();
    move |path| {
        let inner = factory(path)?;
        if path == library.changer_sg {
            Ok(Box::new(InventoryFixture {
                inner,
                library: library.clone(),
            }) as Box<dyn SgTransport>)
        } else {
            Ok(inner)
        }
    }
}

/// Independent fixture inventory answers the same wire command as a changer.
struct InventoryFixture {
    inner: Box<dyn SgTransport>,
    library: Library,
}
impl SgTransport for InventoryFixture {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        if cdb[0] != 0xb8 {
            return self.inner.execute_in(cdb, buf);
        }
        assert_ne!(cdb[1] & 0x10, 0, "RES requests volume tags");
        let response = inventory_bytes(&self.library);
        let len = buf.len().min(response.len());
        buf[..len].copy_from_slice(&response[..len]);
        Ok(TransferOutcome {
            bytes_transferred: len as u32,
            sense: None,
        })
    }
    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        self.inner.execute_none(cdb)?;
        if cdb[0] == 0xa5 {
            let src = u16::from_be_bytes([cdb[4], cdb[5]]);
            let dst = u16::from_be_bytes([cdb[6], cdb[7]]);
            crate::ops::apply_move(&mut self.library, src, dst).unwrap();
        }
        Ok(())
    }
    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        self.inner.execute_out(cdb, buf)
    }
    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.inner.set_timeout_for(class);
    }
}

/// Encode occupancy, volume tags, source slots and drive identities in RES pages.
fn inventory_bytes(library: &Library) -> Vec<u8> {
    let mut out = vec![0; 8];
    let mut count = 0u16;
    let mut element = |kind: u8,
                       addr: u16,
                       full: bool,
                       tag: Option<&str>,
                       source: Option<u16>,
                       serial: Option<&str>| {
        let len = if serial.is_some() { 84u16 } else { 48u16 };
        out.extend_from_slice(&[kind, 0x80, 0, len as u8, 0, 0, 0, len as u8]);
        let mut desc = vec![0; usize::from(len)];
        desc[..2].copy_from_slice(&addr.to_be_bytes());
        desc[2] = 8 | u8::from(full);
        if kind == 3 {
            let port = library
                .ie_ports
                .iter()
                .find(|p| p.element_address == addr)
                .unwrap();
            desc[2] |=
                (u8::from(port.export_enabled) * 0x10) | (u8::from(port.import_enabled) * 0x20);
        }
        if let Some(source) = source {
            desc[9] = 0x80;
            desc[10..12].copy_from_slice(&source.to_be_bytes());
        }
        desc[12..48].fill(b' ');
        if let Some(tag) = tag {
            desc[12..12 + tag.len()].copy_from_slice(tag.as_bytes());
        }
        if let Some(serial) = serial {
            desc[48..52].copy_from_slice(&[2, 0, 0, 32]);
            desc[52..84].fill(b' ');
            desc[52..52 + serial.len()].copy_from_slice(serial.as_bytes());
        }
        out.extend_from_slice(&desc);
        count += 1;
    };
    element(1, library.layout.robot_address, false, None, None, None);
    for slot in &library.slots {
        element(
            2,
            slot.element_address,
            slot.full,
            slot.cartridge.as_deref(),
            None,
            None,
        );
    }
    for port in &library.ie_ports {
        element(
            3,
            port.element_address,
            port.full,
            port.cartridge.as_deref(),
            None,
            None,
        );
    }
    for bay in &library.drive_bays {
        element(
            4,
            bay.element_address,
            bay.loaded,
            bay.loaded_tape.as_deref(),
            bay.source_slot,
            bay.installed.as_ref().map(|d| d.serial.as_str()),
        );
    }
    out[2..4].copy_from_slice(&count.to_be_bytes());
    let bytes = ((out.len() - 8) as u32).to_be_bytes();
    out[5..8].copy_from_slice(&bytes[1..]);
    out
}

/// Drive removal scripts exercise the public release routes without a real device.
#[cfg(target_os = "linux")]
mod removal_wait_tests {
    use super::*;

    #[derive(Clone)]
    enum Reply {
        Good,
        Check(Vec<u8>),
        HostTimeout,
    }

    impl Reply {
        fn result(&self, attempt: usize) -> Result<(), ScsiError> {
            match self {
                Self::Good => Ok(()),
                Self::Check(sense) => Err(ScsiError::CheckCondition {
                    sense: sense.clone(),
                    bytes_transferred: 0,
                }),
                Self::HostTimeout => Err(ScsiError::TransportError {
                    status: 0x02,
                    host_status: 0x0003,
                    driver_status: 0x08,
                    // Distinguish each attempt so returning an earlier error fails.
                    info: u32::try_from(attempt).unwrap(),
                    sense: Vec::new(),
                }),
            }
        }
    }

    /// Identity reads use FixtureTransport; only no-data answers are scripted here.
    struct RemovalTransport {
        identity: FixtureTransport,
        replies: Arc<Mutex<VecDeque<Reply>>>,
        commands: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl SgTransport for RemovalTransport {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            self.identity.execute_in(cdb, buf)
        }

        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            let attempt = {
                let mut commands = self.commands.lock().unwrap();
                commands.push(cdb.to_vec());
                commands.len()
            };
            let reply = {
                let mut replies = self.replies.lock().unwrap();
                // Keep the final answer forever, including on Drop after a failure.
                if replies.len() > 1 {
                    replies.pop_front().unwrap()
                } else {
                    replies.front().cloned().unwrap_or(Reply::Good)
                }
            };
            reply.result(attempt)
        }

        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            self.identity.execute_out(cdb, buf)
        }

        fn set_timeout_for(&mut self, class: TimeoutClass) {
            self.identity.set_timeout_for(class);
        }
    }

    fn open(
        replies: impl IntoIterator<Item = Reply>,
    ) -> (
        DriveHandle,
        Arc<Mutex<VecDeque<Reply>>>,
        Arc<Mutex<Vec<Vec<u8>>>>,
    ) {
        let replies = Arc::new(Mutex::new(replies.into_iter().collect()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let transport = RemovalTransport {
            identity: FixtureTransport::new()
                .with_responses([lto9_inquiry(), vpd80_response("DRV_REMOVAL_WAIT")]),
            replies: Arc::clone(&replies),
            commands: Arc::clone(&commands),
        };
        let drive = DriveHandle::open_standalone_with_transport(
            Path::new("/virtual/removal-wait"),
            Box::new(transport),
            &StaticAllowlist::new(["DRV_REMOVAL_WAIT"]),
        )
        .unwrap();
        (drive, replies, commands)
    }

    fn busy() -> Reply {
        Reply::Check(current_sense(2, 0, 4, 7))
    }

    fn set_replies(replies: &Mutex<VecDeque<Reply>>, next: impl IntoIterator<Item = Reply>) {
        *replies.lock().unwrap() = next.into_iter().collect();
    }

    fn attempts(commands: &Mutex<Vec<Vec<u8>>>) -> usize {
        commands.lock().unwrap().len()
    }

    /// Retry attempts preserve the existing per-command audit pairs.
    #[test]
    fn allow_waits_for_a_busy_drive_and_audits_each_attempt() {
        let (mut drive, _, commands) = open([busy(), busy(), Reply::Good]);
        let audit = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&audit);
        drive.set_audit_hook(move |event| match event {
            AuditEvent::Started {
                operation: AuditOp::AllowRemoval,
                ..
            } => {
                captured.lock().unwrap().push(true);
            }
            AuditEvent::Finished {
                operation: AuditOp::AllowRemoval,
                ..
            } => {
                captured.lock().unwrap().push(false);
            }
            _ => {}
        });
        let result = drive.allow_medium_removal();
        assert_eq!(attempts(&commands), 3);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            *commands.lock().unwrap(),
            vec![remanence_scsi::prevent_allow::build_cdb(false).to_vec(); 3]
        );
        assert_eq!(
            *audit.lock().unwrap(),
            vec![true, false, true, false, true, false]
        );
    }

    /// Expiry returns the final transport error, including its unchanged classification.
    #[test]
    fn allow_timeout_returns_the_last_attempt_error_unchanged() {
        let (mut drive, _, commands) = open([Reply::HostTimeout]);
        let result = drive.allow_medium_removal();
        let count = attempts(&commands);
        assert!(count > 1, "attempts={count}");
        let error = result.unwrap_err();
        let expected = Reply::HostTimeout.result(count).unwrap_err();
        assert_eq!(
            format!("{:?}", error.kind),
            format!("{:?}", crate::DriveOpErrorKind::ScsiError(expected))
        );
        assert_eq!(
            error.to_string(),
            format!(
                "SCSI error on drive: {}",
                Reply::HostTimeout.result(count).unwrap_err()
            )
        );

        // PREVENT supplies today's one-attempt classification for the same completion.
        let (mut reference, replies, reference_commands) = open([Reply::HostTimeout]);
        let reference_result = reference.prevent_medium_removal();
        assert_eq!(attempts(&reference_commands), 1);
        let reference_error = reference_result.unwrap_err();
        set_replies(&replies, [Reply::Good]);
        assert_eq!(error.outcome(), reference_error.outcome());
    }

    /// Ordinary refusal, no medium, a different qualifier and deferred busy sense stop now.
    #[test]
    fn allow_non_retryable_errors_return_after_one_attempt() {
        let mut deferred = current_sense(2, 0, 4, 7);
        deferred[0] = 0x71;
        for sense in [
            current_sense(5, 0, 0x24, 0),
            current_sense(2, 0, 0x3a, 0),
            current_sense(0x0b, 0, 0x4e, 1),
            deferred,
        ] {
            let reply = Reply::Check(sense.clone());
            let (mut drive, _, commands) = open([reply.clone()]);
            let result = drive.allow_medium_removal();
            assert_eq!(attempts(&commands), 1, "sense={sense:02x?}");
            let error = result.unwrap_err();
            let expected = reply.result(1).unwrap_err();
            assert_eq!(
                format!("{:?}", error.kind),
                format!("{:?}", crate::DriveOpErrorKind::ScsiError(expected))
            );
            assert_eq!(
                error.completion_evidence().sense.as_deref(),
                Some(sense.as_slice())
            );
            assert_eq!(
                error.outcome().completion,
                if sense[0] == 0x71 {
                    crate::outcome::Completion::Unknown
                } else {
                    crate::outcome::Completion::Known
                }
            );
        }
    }

    /// PREVENT never enters the release wait, even for current busy sense.
    #[test]
    fn prevent_busy_returns_after_one_attempt() {
        let (mut drive, replies, commands) = open([busy()]);
        let result = drive.prevent_medium_removal();
        assert_eq!(attempts(&commands), 1);
        let error = result.unwrap_err();
        assert_eq!(
            error.completion_evidence().sense,
            Some(current_sense(2, 0, 4, 7))
        );
        assert_eq!(
            *commands.lock().unwrap(),
            vec![remanence_scsi::prevent_allow::build_cdb(true).to_vec()]
        );
        set_replies(&replies, [Reply::Good]);
    }

    /// Only one exhausted wait is spent until a successful ALLOW clears it.
    #[test]
    fn exhausted_release_wait_is_not_repeated_and_success_rearms_it() {
        let (mut drive, replies, commands) = open([Reply::Good]);
        let result = drive.prevent_medium_removal();
        assert_eq!(attempts(&commands), 1);
        assert!(result.is_ok());
        set_replies(&replies, [busy()]);
        let before = attempts(&commands);
        let result = drive.release_medium_removal_guard();
        let first = attempts(&commands) - before;
        assert!(first > 1, "attempts={first}");
        let first_error = result.unwrap_err();

        let before = attempts(&commands);
        let result = drive.release_medium_removal_guard();
        assert_eq!(
            attempts(&commands) - before,
            1,
            "second release must not wait"
        );
        let error = result.unwrap_err();
        assert_eq!(error.to_string(), first_error.to_string());
        assert_eq!(error.outcome(), first_error.outcome());

        set_replies(&replies, [Reply::Good]);
        let before = attempts(&commands);
        let result = drive.release_medium_removal_guard();
        assert_eq!(attempts(&commands) - before, 1);
        assert!(result.is_ok(), "{result:?}");

        set_replies(&replies, [busy(), Reply::Good]);
        let before = attempts(&commands);
        let result = drive.allow_medium_removal();
        assert_eq!(attempts(&commands) - before, 2);
        assert!(result.is_ok(), "{result:?}");
    }

    /// Every allowed ASC/ASCQ pattern retries; the full qualifier ranges are intentional.
    #[test]
    fn allow_retries_current_operation_in_progress_sense_patterns() {
        for (key, asc, ascq) in [
            (2, 4, 0),
            (2, 4, 0xff),
            (0x0b, 0x4e, 0),
            (0x0b, 0x4b, 0),
            (0x0b, 0x4b, 0xff),
        ] {
            let (mut drive, _, commands) =
                open([Reply::Check(current_sense(key, 0, asc, ascq)), Reply::Good]);
            let result = drive.allow_medium_removal();
            assert_eq!(
                attempts(&commands),
                2,
                "sense={key:02x}/{asc:02x}/{ascq:02x}"
            );
            assert!(result.is_ok(), "{result:?}");
        }
    }
}

/// PLR-2bG: standalone motion observations use current command evidence and
/// publish confirmation only for the pairs authorized by the recovery contract.
#[cfg(target_os = "linux")]
mod recovery_confirmation_tests {
    use super::*;
    use crate::motion::{
        LoadConfirmation, MotionAuthority, MotionAuthorityError, MotionAuthorityFailure,
        MotionCommand, MotionContext, MotionTicket, PendingMotion,
    };
    use crate::outcome::CompletionEvidence;

    #[derive(Clone, Copy)]
    enum Reply {
        Good,
        Check(u8, u8, u8),
    }

    impl Reply {
        fn answer(self) -> Result<(), ScsiError> {
            match self {
                Self::Good => Ok(()),
                Self::Check(key, asc, ascq) => Err(ScsiError::CheckCondition {
                    sense: readiness_fixed_sense(key, asc, ascq),
                    bytes_transferred: 0,
                }),
            }
        }
    }

    /// Forward discovery and motion; script only the two independent observations.
    struct Observations {
        inner: FixtureTransport,
        tur: VecDeque<Reply>,
        position: Option<Reply>,
    }

    impl SgTransport for Observations {
        fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
            if cdb.first() == Some(&0x34) {
                self.position.take().expect("one READ POSITION").answer()?;
            }
            self.inner.execute_in(cdb, buf)
        }

        fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
            if cdb.first() == Some(&0) {
                return self.tur.pop_front().expect("scripted TUR").answer();
            }
            self.inner.execute_none(cdb)
        }

        fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
            self.inner.execute_out(cdb, buf)
        }
    }

    #[derive(Default)]
    struct MotionState {
        pending: Option<MotionCommand>,
        queries: Vec<MotionCommand>,
        confirmed: usize,
        unconfirmed: usize,
        reconciled: usize,
    }

    /// Startup queries are scoped by endpoint, irrespective of the pending direction.
    #[derive(Default)]
    struct Authority(Mutex<MotionState>);

    fn endpoint(command: &MotionCommand) -> &DriveKey {
        match command {
            MotionCommand::Load(key) | MotionCommand::Unload(key) => key,
            MotionCommand::Move { .. } => panic!("standalone fixture has no changer motion"),
        }
    }

    impl MotionAuthority for Authority {
        fn requires_reconciliation(&self, command: &MotionCommand) -> bool {
            let mut state = self.0.lock().unwrap();
            state.queries.push(command.clone());
            state
                .pending
                .as_ref()
                .is_some_and(|pending| endpoint(pending) == endpoint(command))
        }

        fn reconcile_standalone(&self, key: &DriveKey) -> Result<(), MotionAuthorityError> {
            let mut state = self.0.lock().unwrap();
            assert_eq!(
                endpoint(state.pending.as_ref().expect("pending startup intent")),
                key
            );
            state.reconciled += 1;
            state.pending = None;
            Ok(())
        }

        fn intent(
            &self,
            command: &MotionCommand,
            context: &MotionContext,
        ) -> Result<MotionTicket, MotionAuthorityError> {
            assert_eq!(context.load_confirmation, LoadConfirmation::Inventory);
            let mut state = self.0.lock().unwrap();
            assert!(state.pending.is_none());
            state.pending = Some(command.clone());
            Ok(MotionTicket {
                sequence: 1,
                record_uuid: [1; 16],
            })
        }

        fn failed(
            &self,
            _: MotionTicket,
            _: &CompletionEvidence,
        ) -> Result<(), MotionAuthorityError> {
            panic!("fixture LOAD/UNLOAD completes successfully");
        }

        fn unconfirmed(&self, pending: &PendingMotion) -> Result<(), MotionAuthorityError> {
            let mut state = self.0.lock().unwrap();
            assert_eq!(state.pending.as_ref(), Some(&pending.command));
            state.unconfirmed += 1;
            Ok(())
        }

        fn confirm_inventory(
            &self,
            _: &PendingMotion,
            _: &Library,
        ) -> Result<(), MotionAuthorityError> {
            panic!("standalone confirmation must not use changer inventory");
        }

        fn confirm_standalone(&self, pending: &PendingMotion) -> Result<(), MotionAuthorityError> {
            let mut state = self.0.lock().unwrap();
            assert_eq!(state.pending.as_ref(), Some(&pending.command));
            state.confirmed += 1;
            state.pending = None;
            Ok(())
        }

        fn confirm_readiness(
            &self,
            _: &PendingMotion,
            _: &crate::MediaReadiness,
            _: Duration,
        ) -> Result<(), MotionAuthorityError> {
            panic!("fixture motion is inventory-owned");
        }

        fn ensure_motion_allowed(&self) -> Result<(), MotionAuthorityError> {
            Ok(())
        }
    }

    fn open(
        tur: impl IntoIterator<Item = Reply>,
        position: Reply,
    ) -> (DriveHandle, Arc<Authority>, RecordingLog) {
        let inner = FixtureTransport::new().with_responses([
            lto9_inquiry(),
            vpd80_response("DRV_STANDALONE"),
            rp_long_response(0, 0, 10),
        ]);
        let (transport, log) = RecordingTransport::new(Observations {
            inner,
            tur: tur.into_iter().collect(),
            position: Some(position),
        });
        let mut drive = DriveHandle::open_standalone_with_transport(
            Path::new("/fixture/plr-2bg-motion"),
            Box::new(transport),
            &StaticAllowlist::new(["DRV_STANDALONE"]),
        )
        .unwrap();
        let authority = Arc::new(Authority::default());
        drive.set_motion_authority(authority.clone());
        (drive, authority, log)
    }

    fn count(log: &RecordingLog, opcode: u8) -> usize {
        log.borrow()
            .iter()
            .filter(|cdb| cdb.first() == Some(&opcode))
            .count()
    }

    fn assert_counts(
        authority: &Authority,
        confirmed: usize,
        unconfirmed: usize,
        reconciled: usize,
    ) {
        let state = authority.0.lock().unwrap();
        assert_eq!(
            (state.confirmed, state.unconfirmed, state.reconciled),
            (confirmed, unconfirmed, reconciled)
        );
    }

    fn assert_evidence_failure(result: Result<(), DriveOpError>) {
        let error = result.expect_err("motion observations must remain unconfirmed");
        assert!(
            matches!(
                error.kind,
                crate::DriveOpErrorKind::MotionAuthority(MotionAuthorityError {
                    kind: MotionAuthorityFailure::EvidenceFailure,
                    ..
                })
            ),
            "{error:?}"
        );
    }

    /// M1: a medium-change attention permits exactly one additional confirmation TUR.
    #[test]
    fn m1_load_after_medium_change() {
        let (mut drive, authority, log) =
            open([Reply::Check(6, 0x28, 0), Reply::Good], Reply::Good);
        let result = drive.load();
        assert!(
            result.is_ok(),
            "M1 LOAD must confirm after the second TUR: {result:?}"
        );
        assert_eq!(count(&log, 0), 2);
        assert_eq!(count(&log, 0x34), 1);
        assert_eq!(count(&log, 0x1b), 1);
        assert_counts(&authority, 1, 0, 0);
    }

    /// M2: a reset attention then two NoMedium observations confirms UNLOAD.
    #[test]
    fn m2_unload_after_reset() {
        let (mut drive, authority, log) = open(
            [Reply::Check(6, 0x29, 0), Reply::Check(2, 0x3a, 0)],
            Reply::Check(2, 0x3a, 0),
        );
        let result = drive.unload();
        assert!(
            result.is_ok(),
            "M2 UNLOAD must confirm NoMedium after reset: {result:?}"
        );
        assert_eq!(count(&log, 0), 2);
        assert_eq!(count(&log, 0x34), 1);
        assert_counts(&authority, 1, 0, 0);
    }

    /// M3: a repeated attention is unconfirmed after exactly two TURs.
    #[test]
    fn m3_second_attention_is_unconfirmed() {
        let (mut drive, authority, log) = open(
            [Reply::Check(6, 0x28, 0), Reply::Check(6, 0x28, 0)],
            Reply::Good,
        );
        assert_evidence_failure(drive.load());
        assert_eq!(count(&log, 0), 2, "M3 must use exactly two TURs");
        assert_eq!(count(&log, 0x34), 1);
        assert_counts(&authority, 0, 1, 0);
    }

    /// M4: the wider changer ready-transition set is not a confirmation retry set.
    #[test]
    fn m4_other_attention_is_not_retried() {
        let (mut drive, authority, log) =
            open([Reply::Check(6, 0x3b, 0x12), Reply::Good], Reply::Good);
        let result = drive.load();
        assert_eq!(count(&log, 0), 1, "M4 must not retry 06/3B/12");
        assert_evidence_failure(result);
        assert_counts(&authority, 0, 1, 0);
    }

    /// M5: two unthreaded observations confirm the pending UNLOAD.
    #[test]
    fn m5_unload_unthreaded_confirms() {
        let (mut drive, authority, log) = open([Reply::Check(2, 4, 2)], Reply::Check(2, 4, 2));
        let result = drive.unload();
        assert!(
            result.is_ok(),
            "M5 UNLOAD must confirm two unthreaded observations: {result:?}"
        );
        assert_eq!(count(&log, 0), 1);
        assert_eq!(count(&log, 0x34), 1);
        assert_counts(&authority, 1, 0, 0);
    }

    /// M6: the same unthreaded observations cannot confirm a pending LOAD.
    #[test]
    fn m6_load_unthreaded_is_unconfirmed() {
        let (mut drive, authority, log) = open([Reply::Check(2, 4, 2)], Reply::Check(2, 4, 2));
        assert_evidence_failure(drive.load());
        assert_eq!(count(&log, 0), 1);
        assert_counts(&authority, 0, 1, 0);
    }

    /// M7: an unthreaded TUR and a missing-medium position are not an agreeing pair.
    #[test]
    fn m7_unload_mixed_observations_are_unconfirmed() {
        let (mut drive, authority, log) = open([Reply::Check(2, 4, 2)], Reply::Check(2, 0x3a, 0));
        assert_evidence_failure(drive.unload());
        assert_eq!(count(&log, 0), 1);
        assert_eq!(count(&log, 0x34), 1);
        assert_counts(&authority, 0, 1, 0);
    }

    /// M8: startup observes once; it does not use live motion's repeated TUR.
    #[test]
    fn m8_startup_attention_is_not_retried() {
        let (mut drive, authority, log) =
            open([Reply::Check(6, 0x28, 0), Reply::Good], Reply::Good);
        let key = drive.endpoint.durable_key().unwrap().clone();
        authority.0.lock().unwrap().pending = Some(MotionCommand::Load(key));
        let result = drive.reconcile_startup_motion();
        assert_eq!(count(&log, 0), 1, "M8 startup must issue only one TUR");
        let error = result.expect_err("startup attention leaves the intent unresolved");
        assert!(error.starts_with("startup TUR/READ POSITION did not establish inventory:"));
        assert_eq!(count(&log, 0x34), 1);
        assert_counts(&authority, 0, 0, 0);
        assert!(authority.0.lock().unwrap().pending.is_some());
    }

    /// M9/U1: startup accepts an agreeing unthreaded pair for either pending direction.
    fn assert_startup_unthreaded(unload: bool) {
        // Mixed cases run first so the TUR-only mutation fails at their result.
        for (position, accepted) in [
            (Reply::Check(2, 0x3a, 0), false),
            (Reply::Good, false),
            (Reply::Check(2, 4, 2), true),
        ] {
            let (mut drive, authority, log) = open([Reply::Check(2, 4, 2)], position);
            let key = drive.endpoint.durable_key().unwrap().clone();
            let command = if unload {
                MotionCommand::Unload(key.clone())
            } else {
                MotionCommand::Load(key.clone())
            };
            authority.0.lock().unwrap().pending = Some(command.clone());
            let result = drive.reconcile_startup_motion();
            if accepted {
                assert!(
                    result.is_ok(),
                    "M9 startup must reconcile the agreeing unthreaded pair: {result:?}"
                );
            } else {
                let error = result.expect_err("M9 startup must reject mixed observations");
                assert!(error.starts_with("startup TUR/READ POSITION did not establish inventory:"));
            }
            assert_eq!(count(&log, 0), 1);
            assert_eq!(count(&log, 0x34), 1);
            assert_counts(&authority, 0, 0, usize::from(accepted));
            let state = authority.0.lock().unwrap();
            assert_eq!(state.queries, vec![MotionCommand::Load(key)]);
            assert_eq!(state.pending, if accepted { None } else { Some(command) });
        }
    }

    #[test]
    fn m9_startup_pending_load() {
        assert_startup_unthreaded(false);
    }

    #[test]
    fn m9_startup_pending_unload() {
        assert_startup_unthreaded(true);
    }
    mod swap {
        use super::*;
        // These tests share tracing callsites with thread-local subscribers.
        // Keep capture registration and observation in one serialized fixture.
        static TEST_LOCK: Mutex<()> = Mutex::new(());
        use crate::{MoveErrorKind, RescanWarning};
        const BAY: u16 = 0x100;
        const SLOT: u16 = 0x400;
        fn policy() -> StaticAllowlist {
            StaticAllowlist::new(["SWAP"])
        }
        fn initial() -> Library {
            open_drive_test_lib("SWAP")
        }
        fn replaced(lib: &Library) -> Library {
            let mut other = lib.clone();
            other.drive_bays[0].installed.as_mut().unwrap().serial = "DRV_B".into();
            other
        }

        // A live changer independent of the handle's cache. Advance scripted
        // changes only between complete reads, never between header and payload.
        struct World {
            inquiry: FixtureTransport,
            physical: Arc<Mutex<Library>>,
            next: VecDeque<Library>,
            failure: Option<Vec<u8>>,
        }
        impl SgTransport for World {
            fn execute_in(
                &mut self,
                cdb: &[u8],
                buf: &mut [u8],
            ) -> Result<TransferOutcome, ScsiError> {
                if cdb[0] != 0xb8 {
                    return self.inquiry.execute_in(cdb, buf);
                }
                let mut lib = self.physical.lock().unwrap();
                let bytes = inventory_bytes(&lib);
                let n = buf.len().min(bytes.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                if n == bytes.len() {
                    if let Some(next) = self.next.pop_front() {
                        *lib = next;
                    }
                }
                Ok(TransferOutcome::clean(n as u32))
            }
            fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
                if cdb[0] == 0xa5 {
                    if let Some(sense) = self.failure.take() {
                        return Err(ScsiError::CheckCondition {
                            sense,
                            bytes_transferred: 0,
                        });
                    }
                    ops::apply_move(
                        &mut self.physical.lock().unwrap(),
                        u16::from_be_bytes([cdb[4], cdb[5]]),
                        u16::from_be_bytes([cdb[6], cdb[7]]),
                    )
                    .unwrap();
                }
                Ok(())
            }
            fn execute_out(&mut self, _: &[u8], _: &[u8]) -> Result<TransferOutcome, ScsiError> {
                panic!("unexpected data-out")
            }
        }
        fn fixture(
            lib: &Library,
            live: Library,
            next: Vec<Library>,
            failure: Option<Vec<u8>>,
        ) -> (LibraryHandle, Arc<Mutex<Library>>, RecordingLog) {
            let physical = Arc::new(Mutex::new(live));
            let mut world = Some(World {
                inquiry: FixtureTransport::new()
                    .with_responses([changer_inquiry_response(), vpd80_response("SWAP")]),
                physical: physical.clone(),
                next: next.into(),
                failure,
            });
            let log = RecordingLog::new();
            let record = log.clone();
            let handle = lib
                .open_with(&policy(), move |_| {
                    if let Some(changer) = world.take() {
                        return Ok(
                            Box::new(RecordingTransport::with_log(changer, record.clone()))
                                as Box<dyn SgTransport>,
                        );
                    }
                    Ok(Box::new(RecordingTransport::with_log(
                        FixtureTransport::new()
                            .with_responses([lto9_inquiry(), vpd80_response("DRV_A")]),
                        record.clone(),
                    )))
                })
                .unwrap();
            (handle, physical, log)
        }
        fn count(log: &RecordingLog, opcode: u8) -> usize {
            log.borrow().iter().filter(|c| c[0] == opcode).count()
        }
        fn refused(error: MoveError) {
            assert_eq!(error.outcome().retry, crate::outcome::RetryCause::Operator);
            assert!(
                matches!(
                    error.kind,
                    MoveErrorKind::InventoryChanged { addr: BAY, .. }
                ),
                "{error:?}"
            );
            assert_eq!(
                error.completion_evidence().dispatch,
                crate::outcome::Dispatch::NotIssued
            );
            assert_eq!(
                error.to_string(),
                r#"element 0x0100 changes: expected drive bay serial "DRV_A", found drive serial "DRV_B". Stop the tape service, check the drives, restart it and verify the serial; command refused"#
            );
        }
        fn exchanged(src: u16, dst: u16) {
            let mut lib = initial();
            if src == BAY {
                ops::apply_move(&mut lib, SLOT, BAY).unwrap();
            }
            let b = replaced(&lib);
            let (mut h, physical, log) = fixture(&lib, b.clone(), vec![], None);
            let (hook, events) = capture_audit();
            h.set_audit_hook(hook);
            let mut admissions = 0;
            let result =
                h.changer_mut()
                    .move_medium_with_admission(src, dst, &policy(), &mut || {
                        admissions += 1;
                        Ok(())
                    });
            assert_eq!(count(&log, 0xa5), 0, "MOVE sent to exchanged drive");
            refused(result.unwrap_err());
            assert_eq!(admissions, 0);
            assert_eq!(count(&log, 0xb8), 2);
            assert_eq!(physical.lock().unwrap().drive_bays, b.drive_bays);
            assert_eq!(physical.lock().unwrap().slots, b.slots);
            assert_eq!(
                *events.lock().unwrap(),
                vec![
                    CapturedEvent::Warning {
                        op: AuditOp::Rescan,
                        warning: RescanWarning::DriveReplaced {
                            addr: BAY,
                            old_serial: "DRV_A".into(),
                            new_serial: "DRV_B".into()
                        }
                    },
                    CapturedEvent::Refused {
                        op: AuditOp::Move { src, dst },
                        reason: "InventoryChanged"
                    }
                ]
            );
            let found = h.library().drive_bays[0].installed.as_ref().unwrap();
            assert_eq!(found.serial, "DRV_B");
            assert!(found.sg_path.is_none());
            let authority = Arc::new(Authority::default());
            h.set_motion_authority(authority.clone());
            refused(h.move_medium(src, dst, &policy()).unwrap_err());
            assert!(authority.0.lock().unwrap().pending.is_none());
            assert_eq!(count(&log, 0xa5), 0);
            assert_eq!(events.lock().unwrap().len(), 3);
        }
        /// Authority fixture for successful inventory-owned bay confirmation.
        #[derive(Default)]
        struct BayAuthority(Mutex<MotionState>);
        impl MotionAuthority for BayAuthority {
            fn requires_reconciliation(&self, command: &MotionCommand) -> bool {
                let mut state = self.0.lock().unwrap();
                state.queries.push(command.clone());
                state
                    .pending
                    .as_ref()
                    .is_some_and(|pending| endpoint(pending) == endpoint(command))
            }

            fn reconcile_standalone(&self, key: &DriveKey) -> Result<(), MotionAuthorityError> {
                let mut state = self.0.lock().unwrap();
                assert_eq!(
                    endpoint(state.pending.as_ref().expect("pending startup intent")),
                    key
                );
                state.reconciled += 1;
                state.pending = None;
                Ok(())
            }

            fn intent(
                &self,
                command: &MotionCommand,
                context: &MotionContext,
            ) -> Result<MotionTicket, MotionAuthorityError> {
                assert_eq!(context.load_confirmation, LoadConfirmation::Inventory);
                let mut state = self.0.lock().unwrap();
                assert!(state.pending.is_none());
                state.pending = Some(command.clone());
                Ok(MotionTicket {
                    sequence: 1,
                    record_uuid: [1; 16],
                })
            }

            fn failed(
                &self,
                _: MotionTicket,
                _: &CompletionEvidence,
            ) -> Result<(), MotionAuthorityError> {
                panic!("fixture LOAD/UNLOAD completes successfully");
            }

            fn unconfirmed(&self, pending: &PendingMotion) -> Result<(), MotionAuthorityError> {
                let mut state = self.0.lock().unwrap();
                assert_eq!(state.pending.as_ref(), Some(&pending.command));
                state.unconfirmed += 1;
                Ok(())
            }

            fn confirm_inventory(
                &self,
                pending: &PendingMotion,
                observed: &Library,
            ) -> Result<(), MotionAuthorityError> {
                assert_eq!(
                    observed.drive_bays[0].installed.as_ref().unwrap().serial,
                    "DRV_A"
                );
                self.confirm_standalone(pending)
            }

            fn confirm_standalone(
                &self,
                pending: &PendingMotion,
            ) -> Result<(), MotionAuthorityError> {
                let mut state = self.0.lock().unwrap();
                assert_eq!(state.pending.as_ref(), Some(&pending.command));
                state.confirmed += 1;
                state.pending = None;
                Ok(())
            }

            fn confirm_readiness(
                &self,
                _: &PendingMotion,
                _: &crate::MediaReadiness,
                _: Duration,
            ) -> Result<(), MotionAuthorityError> {
                panic!("fixture motion is inventory-owned");
            }

            fn ensure_motion_allowed(&self) -> Result<(), MotionAuthorityError> {
                Ok(())
            }
        }
        /// FR1: rejected layouts must neither warn nor rearm warning history.
        #[test]
        fn swap_r1_rejected_layout_has_no_transition() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for route in 0..3 {
                let a = initial();
                let (mut h, physical, _) = fixture(&a, a.clone(), vec![], None);
                let mut invalid = a.clone();
                invalid.slots[0].element_address += 1;
                invalid.drive_bays[0].installed = None;
                *physical.lock().unwrap() = invalid;
                match route {
                    0 => {
                        h.refresh().unwrap();
                    }
                    1 => {
                        assert!(h.rescan().is_err());
                    }
                    _ => {
                        assert!(h.changer_mut().check_elements(&[SLOT]).is_err());
                    }
                }
                assert!(
                    !h.changer.baseline.bays[0].2.load(Ordering::Relaxed),
                    "rejected route {route} recorded absence"
                );
            }
        }

        /// FR1: an issued command confirms on occupancy if only DVCID is missing.
        #[test]
        fn swap_r1_missing_serial_confirms_issued_command() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut a = initial();
            ops::apply_move(&mut a, SLOT, BAY).unwrap();
            let mut missing = a.clone();
            missing.drive_bays[0].installed = None;
            for load in [true, false] {
                let (live, next) = if load {
                    (missing.clone(), vec![])
                } else {
                    (a.clone(), vec![missing.clone()])
                };
                let (mut h, _, log) = fixture(&a, live, next, None);
                let authority = Arc::new(BayAuthority::default());
                h.set_motion_authority(authority.clone());
                let mut d = h.open_drive(BAY, &policy()).unwrap();
                if load { d.load() } else { d.unload() }.unwrap();
                assert_eq!(authority.0.lock().unwrap().confirmed, 1);
                assert_eq!(authority.0.lock().unwrap().unconfirmed, 0);
                assert_eq!(count(&log, 0x1b), 1);
                assert_eq!(
                    d.observed_library().unwrap().drive_bays[0].installed,
                    a.drive_bays[0].installed
                );
            }
        }

        /// FR1: a persistent changer cannot resurrect a binding discarded by a drive.
        #[test]
        fn swap_r1_hold_uses_shared_prior() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            for rescan in [false, true] {
                let a = initial();
                let (mut h, physical, _) = fixture(&a, replaced(&a), vec![], None);
                let d = h.open_drive(BAY, &policy()).unwrap();
                assert!(check_shared_elements(
                    &d.shared,
                    d.baseline.as_deref().unwrap(),
                    &[BAY],
                    true,
                    None
                )
                .is_err());
                let b = d.observed_library().unwrap().drive_bays[0]
                    .installed
                    .clone();
                assert_eq!(b.as_ref().unwrap().serial, "DRV_B");
                assert!(b.as_ref().unwrap().sg_path.is_none());
                let mut missing = a.clone();
                missing.drive_bays[0].installed = None;
                *physical.lock().unwrap() = missing;
                if rescan {
                    h.rescan().unwrap();
                } else {
                    h.refresh().unwrap();
                }
                assert_eq!(h.library().drive_bays[0].installed, b);
            }
        }

        /// FR1: failure to read an unresolved bay preserves its original refusal.
        #[test]
        fn swap_r1_unresolved_read_failure_keeps_error() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut a = initial();
            a.drive_bays[0].installed = None;
            let (mut h, _, _) = fixture(&a, a.clone(), vec![], None);
            *h.changer.transport.lock().unwrap() = Box::new(FixtureTransport::new());
            let error = h.move_medium(SLOT, BAY, &policy()).unwrap_err();
            assert!(
                matches!(error.kind, MoveErrorKind::DriveBayUnresolved { addr: BAY }),
                "{error}"
            );
            assert!(h.is_dirty());
        }

        /// FR1: inspecting a fresh handle leaves baseline installation available.
        #[test]
        fn swap_r1_read_only_access_keeps_install_available() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let a = initial();
            let (h, _, _) = fixture(&a, a.clone(), vec![], None);
            assert_eq!(h.changer().library().serial, "SWAP");
            assert_eq!(h.library().serial, "SWAP");
            assert!(h
                .with_drive_baseline(DriveBaseline::from_library(&a))
                .is_ok());
        }

        #[test]
        fn swap_r1_empty_destination() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            exchanged(SLOT, BAY)
        }
        #[test]
        fn swap_r1_seated_source() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            exchanged(BAY, SLOT)
        }

        #[test]
        fn swap_r1_baseline_installation() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let a = initial();
            let fresh = || fixture(&a, a.clone(), vec![], None).0;
            let baseline = DriveBaseline::from_library(&a);
            let pinned = fresh().with_drive_baseline(baseline.clone()).unwrap();
            assert!(pinned.with_drive_baseline(baseline.clone()).is_err());
            let mut observed = fresh();
            observed.refresh().unwrap();
            assert!(observed.with_drive_baseline(baseline.clone()).is_err());
            let exposed = fresh();
            let _ = exposed.library();
            assert!(exposed.with_drive_baseline(baseline.clone()).is_ok());
            let mut used = fresh();
            drop(used.open_drive(BAY, &policy()).unwrap());
            assert!(used.with_drive_baseline(baseline).is_err());
            let mut different = a.clone();
            different.serial.push('2');
            assert!(fresh()
                .with_drive_baseline(DriveBaseline::from_library(&different))
                .is_err());
            different = a.clone();
            different.drive_bays[0].element_address += 1;
            assert!(fresh()
                .with_drive_baseline(DriveBaseline::from_library(&different))
                .is_err());
        }

        #[test]
        fn swap_r1_adoption_does_not_authorize_replacement() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let a = initial();
            let (mut h, physical, log) = fixture(&a, replaced(&a), vec![], None);
            h.changer_mut().check_elements(&[SLOT]).unwrap();
            assert_eq!(
                h.library().drive_bays[0].installed.as_ref().unwrap().serial,
                "DRV_B"
            );
            refused(h.move_medium(SLOT, BAY, &policy()).unwrap_err());
            h.refresh().unwrap();
            refused(h.move_medium(SLOT, BAY, &policy()).unwrap_err());
            h.rescan().unwrap();
            refused(h.move_medium(SLOT, BAY, &policy()).unwrap_err());
            assert_eq!(count(&log, 0xa5), 0);
            *physical.lock().unwrap() = a;
            h.move_medium(SLOT, BAY, &policy()).unwrap();
            assert_eq!(count(&log, 0xa5), 1);
            assert!(h.library().drive_bays[0]
                .installed
                .as_ref()
                .unwrap()
                .sg_path
                .is_none());
        }

        #[test]
        fn swap_r1_address_order_and_endpoint_precedence() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut a = initial();
            let mut other = a.drive_bays[0].clone();
            other.element_address += 1;
            other.installed.as_mut().unwrap().serial = "OTHER".into();
            a.drive_bays.push(other);
            a.layout.drive_count += 1;
            let mut live = a.clone();
            live.drive_bays[1].installed.as_mut().unwrap().serial = "NEW".into();
            live.drive_bays.reverse();
            let (mut h, physical, log) = fixture(&a, live, vec![], None);
            h.move_medium(SLOT, BAY, &policy()).unwrap();
            assert_eq!(count(&log, 0xb8), 2);
            {
                let mut live = physical.lock().unwrap();
                live.drive_bays[1].installed.as_mut().unwrap().serial = "DRV_B".into();
                live.drive_bays[1].loaded_tape = Some("NEW_TAG".into());
            }
            refused(h.move_medium(BAY, BAY + 1, &policy()).unwrap_err());
            assert_eq!(count(&log, 0xa5), 1);
        }

        #[test]
        fn swap_r1_unresolved_and_appearance() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let a = initial();
            let mut unknown = a.clone();
            unknown.drive_bays[0].installed = None;
            let (mut h, physical, log) = fixture(&unknown, unknown.clone(), vec![], None);
            let (hook, events) = capture_audit();
            h.set_audit_hook(hook);
            assert!(matches!(
                h.move_medium(SLOT, BAY, &policy()).unwrap_err().kind,
                MoveErrorKind::DriveBayUnresolved { addr: BAY }
            ));
            *physical.lock().unwrap() = replaced(&a);
            for _ in 0..2 {
                let err = h.move_medium(SLOT, BAY, &policy()).unwrap_err();
                assert!(matches!(
                    err.kind,
                    MoveErrorKind::InventoryChanged { addr: BAY, .. }
                ));
                assert!(err.to_string().contains(
                    "expected drive bay serial unresolved, found drive serial \"DRV_B\""
                ));
            }
            assert!(matches!(
                &events.lock().unwrap()[1],
                CapturedEvent::Warning {
                    op: AuditOp::Rescan,
                    warning: RescanWarning::DriveAppeared { addr: BAY, serial }
                } if serial == "DRV_B"
            ));
            assert_eq!(count(&log, 0xa5), 0);
            assert_eq!(count(&log, 0xb8), 6);

            let (h, _, log) = fixture(&unknown, a.clone(), vec![], None);
            let mut h = h
                .with_drive_baseline(DriveBaseline::from_library(&a))
                .unwrap();
            h.move_medium(SLOT, BAY, &policy()).unwrap();
            assert_eq!(count(&log, 0xb8), 2);
            assert_eq!(count(&log, 0xa5), 1);
        }

        #[test]
        fn swap_r1_missing_serial_holds_binding_and_merges_occupancy() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let a = initial();
            let mut missing = a.clone();
            ops::apply_move(&mut missing, SLOT, BAY).unwrap();
            missing.drive_bays[0].installed = None;
            let (mut h, physical, log) = fixture(&a, missing, vec![], None);
            let (hook, events) = capture_audit();
            h.set_audit_hook(hook);
            let err = h.move_medium(SLOT, BAY, &policy()).unwrap_err();
            assert!(err.to_string().contains("found drive serial unresolved"));
            assert_eq!(count(&log, 0xa5), 0);
            let held = |h: &LibraryHandle, loaded: bool| {
                let check = |lib: &Library| {
                    let bay = &lib.drive_bays[0];
                    assert_eq!(bay.installed, a.drive_bays[0].installed);
                    assert_eq!(bay.loaded, loaded);
                    assert_eq!(bay.loaded_tape.as_deref(), loaded.then_some("TAPE_A"));
                    assert_eq!(bay.source_slot, loaded.then_some(SLOT));
                    assert_eq!(lib.slots[0].full, !loaded);
                };
                check(h.library());
                check(
                    lock_drive_shared(&h.changer.shared)
                        .inventory
                        .as_ref()
                        .unwrap(),
                );
            };
            held(&h, true);
            let mut empty = a.clone();
            empty.drive_bays[0].installed = None;
            *physical.lock().unwrap() = empty;
            h.refresh().unwrap();
            held(&h, false);
            h.rescan().unwrap();
            held(&h, false);
            let vanished = CapturedEvent::Warning {
                op: AuditOp::Rescan,
                warning: RescanWarning::DriveVanished {
                    addr: BAY,
                    old_serial: "DRV_A".into(),
                },
            };
            assert_eq!(
                events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| **e == vanished)
                    .count(),
                3
            );
            *physical.lock().unwrap() = a.clone();
            h.move_medium(SLOT, BAY, &policy()).unwrap();
            held(&h, true);
        }

        struct Warnings(Arc<Mutex<usize>>);
        impl tracing::Subscriber for Warnings {
            fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
                *m.level() == tracing::Level::WARN
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                let fields = event.metadata().fields();
                if fields.field("baseline_serial").is_some() {
                    assert!(
                        fields.field("library_serial").is_some() && fields.field("bay").is_some()
                    );
                    *self.0.lock().unwrap() += 1;
                }
            }
        }

        #[test]
        fn swap_r1_missing_trace_transitions() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let a = initial();
            let mut missing = a.clone();
            missing.drive_bays[0].installed = None;
            let warnings = Arc::new(Mutex::new(0));
            let _guard = tracing::subscriber::set_default(Warnings(warnings.clone()));
            let (mut h, physical, log) = fixture(&a, missing.clone(), vec![], None);
            assert!(h.move_medium(SLOT, BAY, &policy()).is_err());
            assert_eq!(*warnings.lock().unwrap(), 1);
            h.refresh().unwrap();
            assert_eq!(*warnings.lock().unwrap(), 1);
            *physical.lock().unwrap() = replaced(&a);
            h.rescan().unwrap();
            assert_eq!(*warnings.lock().unwrap(), 1);
            *physical.lock().unwrap() = missing;
            h.changer_mut().check_elements(&[SLOT]).unwrap();
            assert_eq!(*warnings.lock().unwrap(), 2);
            assert_eq!(count(&log, 0xa5), 0);
            assert_eq!(
                h.library().drive_bays[0].installed.as_ref().unwrap().serial,
                "DRV_B"
            );
        }

        #[test]
        fn swap_r1_one_missing_then_good_and_poll_only() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let a = initial();
            let mut missing = a.clone();
            missing.drive_bays[0].installed = None;
            let (mut h, _, log) = fixture(&a, missing.clone(), vec![a.clone()], None);
            let error = h.move_medium(SLOT, BAY, &policy()).unwrap_err();
            assert!(matches!(
                error.kind,
                MoveErrorKind::InventoryChanged { addr: BAY, .. }
            ));
            assert_eq!(count(&log, 0xa5), 0);
            h.move_medium(SLOT, BAY, &policy()).unwrap();
            assert_eq!(count(&log, 0xa5), 1);

            let warnings = Arc::new(Mutex::new(0));
            let _guard = tracing::subscriber::set_default(Warnings(warnings.clone()));
            let (mut h, _, log) = fixture(
                &a,
                a.clone(),
                vec![missing, a.clone()],
                Some(readiness_fixed_sense(2, 4, 1)),
            );
            h.set_changer_ready_wait(
                changer_ready::ChangerReadyWait::bounded(Duration::from_secs(3))
                    .with_poll_interval(Duration::from_millis(100)),
            );
            h.move_medium(SLOT, BAY, &policy()).unwrap();
            assert_eq!(*warnings.lock().unwrap(), 1);
            assert_eq!(count(&log, 0xa5), 2);
            assert_eq!(
                h.library().drive_bays[0].installed,
                a.drive_bays[0].installed
            );
        }

        #[test]
        fn swap_r1_pre_unload_refuses_before_unthreading() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut a = initial();
            ops::apply_move(&mut a, SLOT, BAY).unwrap();
            for step in 0..3 {
                let (live, next) = if step == 2 {
                    (a.clone(), vec![replaced(&a)])
                } else {
                    (replaced(&a), vec![])
                };
                let (mut h, _, log) = fixture(&a, live, next, None);
                let (hook, events) = capture_audit();
                h.set_audit_hook(hook);
                let inventory = |err: DriveOpError| match err.kind {
                    crate::DriveOpErrorKind::Inventory(e) => e,
                    other => panic!("{other:?}"),
                };
                let e = if step == 0 {
                    inventory(h.open_drive(BAY, &policy()).unwrap().unload().unwrap_err())
                } else {
                    match h.unload(BAY, Some(SLOT), &policy()).unwrap_err() {
                        UnloadError::Move(e) if step == 1 => e,
                        UnloadError::DriveUnload(e) if step == 2 => inventory(e),
                        e => panic!("{e:?}"),
                    }
                };
                refused(e);
                assert_eq!(count(&log, 0x1b), 0);
                assert_eq!(count(&log, 0xa5), 0);
                assert!(matches!(
                    &events.lock().unwrap()[..],
                    [
                        CapturedEvent::Warning { .. },
                        CapturedEvent::Refused {
                            reason: "InventoryChanged",
                            ..
                        }
                    ]
                ));
            }
        }

        #[test]
        fn swap_r1_issued_drive_confirmation_is_unconfirmed() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut a = initial();
            ops::apply_move(&mut a, SLOT, BAY).unwrap();
            for load in [true, false] {
                let (live, next) = if load {
                    (replaced(&a), vec![])
                } else {
                    (a.clone(), vec![replaced(&a)])
                };
                let (mut h, _, log) = fixture(&a, live, next, None);
                let authority = Arc::new(Authority::default());
                h.set_motion_authority(authority.clone());
                let (hook, events) = capture_audit();
                h.set_audit_hook(hook);
                let mut d = h.open_drive(BAY, &policy()).unwrap();
                let result = if load { d.load() } else { d.unload() };
                assert!(matches!(
                    result.unwrap_err().kind,
                    crate::DriveOpErrorKind::MotionAuthority(MotionAuthorityError {
                        kind: MotionAuthorityFailure::EvidenceFailure,
                        ..
                    })
                ));
                assert_eq!(authority.0.lock().unwrap().unconfirmed, 1);
                assert_eq!(count(&log, 0x1b), 1);
                assert_eq!(count(&log, 0xb8), if load { 2 } else { 4 });
                assert!(!events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, CapturedEvent::Refused { .. })));
            }
        }

        #[test]
        fn swap_r1_wait_rechecks_fresh_serial() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let a = initial();
            for restored in [false, true] {
                let last = if restored { a.clone() } else { replaced(&a) };
                let (mut h, _, log) = fixture(
                    &a,
                    a.clone(),
                    vec![replaced(&a), last],
                    Some(readiness_fixed_sense(2, 4, 1)),
                );
                h.set_changer_ready_wait(
                    changer_ready::ChangerReadyWait::bounded(Duration::from_secs(3))
                        .with_poll_interval(Duration::from_millis(100)),
                );
                let result = h.move_medium(SLOT, BAY, &policy());
                if restored {
                    result.unwrap();
                } else {
                    refused(result.unwrap_err());
                }
                assert_eq!(count(&log, 0xb8), 6);
                assert_eq!(count(&log, 0xa5), if restored { 2 } else { 1 });
            }
        }

        #[test]
        fn swap_r1_issued_move_keeps_evidence() {
            let _fixture_guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let a = initial();
            for ascq in [0x0d, 0x0e, 0x11] {
                let (mut h, _, log) = fixture(
                    &a,
                    a.clone(),
                    vec![replaced(&a)],
                    Some(readiness_fixed_sense(5, 0x3b, ascq)),
                );
                let (hook, events) = capture_audit();
                h.set_audit_hook(hook);
                let e = h.move_medium(SLOT, BAY, &policy()).unwrap_err();
                assert_eq!(e.completion_evidence().opcode, Some(0xa5));
                assert_eq!(e.completion_evidence().decoded.unwrap().ascq, ascq);
                assert!(matches!(
                    (ascq, e.kind),
                    (0x0d, MoveErrorKind::DestinationFull { .. })
                        | (0x0e, MoveErrorKind::SourceEmpty { .. })
                        | (0x11, MoveErrorKind::ScsiError(_))
                ));
                assert_eq!(count(&log, 0xa5), 1);
                assert_eq!(count(&log, 0xb8), 4);
                assert!(matches!(
                    &events.lock().unwrap()[..],
                    [
                        CapturedEvent::Started { .. },
                        CapturedEvent::FinishedScsiError { .. },
                        CapturedEvent::Warning {
                            warning: RescanWarning::DriveReplaced { .. },
                            ..
                        }
                    ]
                ));
            }
        }
    }
}
