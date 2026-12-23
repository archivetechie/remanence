//! Changer motion, load sequencing, snapshot publication, and library-operation audit.
use remanence_state::library_log as lib;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use ciborium::value::Value as CborValue;
use remanence_library::{
    classify_media_readiness_error_ref, LoadError, MediaFamily, MediaReadiness,
    MediaReadinessWaitOptions,
};
#[cfg(test)]
use remanence_state::AuditEvent;
use remanence_state::{AuditActor, CatalogIndex};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use tonic::Status;

use super::actor_protocol::RoboticsAction;
use super::actor_runtime::{
    clear_alarm_with_evidence, raise_alarm_with_evidence, WriteOwnerConfig,
};
use super::cleaning::run_cleaning_sequence;
use super::readiness::{
    poll_drive_media_readiness, record_session_open_readiness_poll_transition,
    session_open_media_family, session_open_readiness_state, session_open_readiness_summary,
    DriveReadinessPoll,
};
use super::reconcile::publish_running;
use super::{LOAD_READY_POLL_INTERVAL, LOAD_READY_TIMEOUT};
#[cfg(test)]
use crate::audit_projection::{append_operation_audit, OperationAuditInput};
use crate::drive_collection::observe_drive_catalog_from_libraries;
use crate::pb;

/// Defer every terminal path until the changer actor releases library ownership.
pub(crate) enum RoboticsOutcome {
    Completed {
        action: Result<(), String>,
        observation: Result<(), String>,
    },
    Failed {
        message: String,
        phase: &'static str,
    },
    Cancelled,
}

impl RoboticsOutcome {
    /// Persist and publish an outcome after the actor refresh and guard release.
    pub(crate) fn publish(
        self,
        index: &mut CatalogIndex,
        cfg: &WriteOwnerConfig,
        handle: &crate::operations::OperationHandle,
        library_serial: &str,
    ) {
        match self {
            Self::Completed {
                action,
                observation,
            } => finish_library_operation(index, cfg, handle, library_serial, action, observation),
            Self::Failed { message, phase } => fail_library_operation(
                index,
                cfg,
                handle,
                library_serial,
                &message,
                &[("phase", phase)],
            ),
            Self::Cancelled => cancel_library_operation(
                index,
                cfg,
                handle,
                library_serial,
                "cancelled before dispatch",
            ),
        }
    }
}

pub(crate) fn handle_robotics(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    library_serial: &str,
    action: RoboticsAction,
    handle: &crate::operations::OperationHandle,
) -> RoboticsOutcome {
    handle_robotics_with_opener(
        index,
        cfg,
        library_serial,
        action,
        handle,
        |lib, _policy| cfg.library().opener.open(lib, &cfg.policy),
    )
}

/// Execute the same robotics route with a caller-supplied library opener for model tests.
fn handle_robotics_with_opener(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    library_serial: &str,
    action: RoboticsAction,
    handle: &crate::operations::OperationHandle,
    open: impl FnOnce(
        &remanence_library::Library,
        &dyn remanence_library::AccessPolicy,
    ) -> Result<remanence_library::LibraryHandle, remanence_library::OpenError>,
) -> RoboticsOutcome {
    if library_serial != cfg.library().serial {
        return RoboticsOutcome::Failed {
            message: format!(
                "robotics request for library {library_serial} reached actor for {}",
                cfg.library().serial
            ),
            phase: "routing",
        };
    }
    if handle.is_cancelled() {
        return RoboticsOutcome::Cancelled;
    }
    publish_running(handle, &[("phase", "open")]);
    if let Err(err) = record_library_operation(
        index,
        cfg,
        handle,
        library_serial,
        lib::OperationEvent::Started(lib::Unit),
        robotics_detail(&action),
    ) {
        return RoboticsOutcome::Failed {
            message: format!("record operation start audit: {err}"),
            phase: "audit",
        };
    }

    let snapshot = cfg
        .library()
        .snapshot
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let lib = match snapshot.report.library(library_serial) {
        Some(lib) => lib,
        None => {
            return RoboticsOutcome::Failed {
                message: format!("library {library_serial} not found in discovery report"),
                phase: "open",
            }
        }
    };
    let elements = match &action {
        RoboticsAction::Refresh => Vec::new(),
        RoboticsAction::Move { src, dst } => vec![*src, *dst],
        RoboticsAction::Load { slot, bay, .. } => vec![*slot, *bay],
        RoboticsAction::Unload { bay, destination } => {
            std::iter::once(*bay).chain(*destination).collect()
        }
        RoboticsAction::Clean { drive_uuid, .. } => match index.get_drive_by_uuid(drive_uuid) {
            Ok(Some(drive)) => drive
                .last_element_address
                .and_then(|b| u16::try_from(b).ok())
                .into_iter()
                .collect(),
            _ => {
                return RoboticsOutcome::Failed {
                    message: "cannot resolve cleaning drive".into(),
                    phase: "admission",
                }
            }
        },
    };
    if let Err(error) = admit_fenced_elements(index, lib, &elements) {
        return RoboticsOutcome::Failed {
            message: error.to_string(),
            phase: "admission",
        };
    }
    // Keep the live snapshot for planning, but never let publication
    // authorize a replacement drive for the next operation.
    let Some(discovered) = cfg.report.library(library_serial) else {
        return RoboticsOutcome::Failed {
            message: format!("library {library_serial} not found in startup discovery report"),
            phase: "open",
        };
    };
    let mut library = match open(lib, &cfg.policy)
        .map_err(|err| err.to_string())
        .and_then(|handle| cfg.library().opener.attach(handle, discovered))
    {
        Ok(handle) => handle,
        Err(err) => {
            return RoboticsOutcome::Failed {
                message: format!("open library: {err}"),
                phase: "open",
            }
        }
    };
    cfg.configure_operation_library(&mut library, handle);

    publish_running(handle, &[("phase", "execute")]);
    let action = match &action {
        RoboticsAction::Refresh => library.refresh().map_err(|err| err.to_string()),
        RoboticsAction::Move { src, dst } => {
            let mut motion =
                crate::drive_pool::MotionAdmission::new(cfg.lifecycle.clone(), cfg.endpoint(*dst));
            library
                .changer_mut()
                .with_motion_context(
                    remanence_library::motion::MotionContext {
                        parent_operation: Some(*handle.op_id_uuid().as_bytes()),
                        ..Default::default()
                    },
                    |changer| {
                        changer.move_medium_with_admission(*src, *dst, &cfg.policy, &mut || {
                            motion.admit()
                        })
                    },
                )
                .map_err(|err| err.to_string())
        }
        RoboticsAction::Load {
            slot,
            bay,
            wait_ready,
        } => run_load_sequence(index, cfg, handle, &mut library, *slot, *bay, *wait_ready),
        RoboticsAction::Unload { bay, destination } => {
            // PrepareRemoval has finished; admit only at physical UNLOAD dispatch,
            // after all inventory checks. Keep the guard through MOVE and retries.
            let mut dismount = None;
            let mut admit = || {
                if dismount.is_none() {
                    dismount = cfg
                        .lifecycle
                        .as_ref()
                        .map(|l| l.begin_dismount(&cfg.endpoint(*bay)))
                        .transpose()
                        .map_err(|error| error.message().to_string())?;
                }
                Ok(())
            };
            library.set_changer_ready_wait(cfg.changer_ready_wait.clone().without_stop_signals());
            library
                .with_motion_context(
                    remanence_library::motion::MotionContext {
                        parent_operation: Some(*handle.op_id_uuid().as_bytes()),
                        ..Default::default()
                    },
                    |library| {
                        crate::mount_support::unload_library_bay_with_admission(
                            library,
                            *bay,
                            *destination,
                            &cfg.policy,
                            None,
                            std::path::Path::new(crate::mount_support::DEVICE_LOCK_ROOT),
                            &mut admit,
                        )
                    },
                )
                .map(|_| ())
                .map_err(|err| err.to_string())
        }
        RoboticsAction::Clean {
            drive_uuid,
            trigger,
        } => match run_cleaning_sequence(
            index,
            cfg,
            handle,
            &mut library,
            drive_uuid.as_slice(),
            trigger.as_str(),
        ) {
            Err(error) if crate::drive_pool::DaemonShuttingDown::is_status(&error) => {
                return RoboticsOutcome::Failed {
                    message: error.message().into(),
                    phase: "shutdown",
                };
            }
            result => result.map_err(|error| error.to_string()),
        },
    };

    let observation = observe_refreshed_library(index, cfg, library.library())
        .map_err(|err| err.message().to_string());
    publish_library_snapshot(&cfg.library().snapshot, library.library().clone());
    RoboticsOutcome::Completed {
        action,
        observation,
    }
}

/// Persist the robotics outcome before publishing its terminal status.
pub(crate) fn finish_library_operation(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    handle: &crate::operations::OperationHandle,
    library_serial: &str,
    action_result: Result<(), String>,
    observe_result: Result<(), String>,
) {
    match (action_result, observe_result) {
        (Ok(()), Ok(())) => {
            if let Err(err) = record_library_operation(
                index,
                cfg,
                handle,
                library_serial,
                lib::OperationEvent::Finished(lib::Response {
                    response_fingerprint: None,
                }),
                BTreeMap::new(),
            ) {
                fail_library_operation(
                    index,
                    cfg,
                    handle,
                    library_serial,
                    &format!("record operation finish audit: {err}"),
                    &[("phase", "audit")],
                );
                return;
            }
            let progress = library_operation_progress(index, handle, &[("phase", "done")]);
            handle.publish(crate::operations::status_with_error(
                handle.op_id_uuid(),
                handle.operation_kind(),
                pb::OperationState::Succeeded,
                progress,
                "",
            ));
        }
        (Ok(()), Err(message)) => {
            fail_library_operation(
                index,
                cfg,
                handle,
                library_serial,
                &format!("observe refreshed drive catalog: {message}"),
                &[("phase", "catalog")],
            );
        }
        (Err(message), _) if message.contains(crate::readiness_wait::SHUTDOWN_REASON) => {
            fail_library_operation(
                index,
                cfg,
                handle,
                library_serial,
                &message,
                &[("phase", "shutdown")],
            );
        }
        (Err(message), _) => {
            fail_library_operation(
                index,
                cfg,
                handle,
                library_serial,
                message.as_str(),
                &[("phase", "execute")],
            );
        }
    }
}

pub(crate) fn run_load_sequence(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    handle: &crate::operations::OperationHandle,
    library: &mut remanence_library::LibraryHandle,
    slot: u16,
    bay: u16,
    wait_ready: bool,
) -> Result<(), String> {
    let result = library.with_motion_context(
        remanence_library::motion::MotionContext {
            parent_operation: Some(*handle.op_id_uuid().as_bytes()),
            load_confirmation: if wait_ready {
                remanence_library::motion::LoadConfirmation::Readiness
            } else {
                remanence_library::motion::LoadConfirmation::Inventory
            },
            ..Default::default()
        },
        |library| run_load_sequence_owned(index, cfg, handle, library, slot, bay, wait_ready),
    );
    // A failed second drive open leaves its readiness LOAD on this library handle.
    if wait_ready && !handle.is_shutting_down() {
        if let Err(error) = library.abandon_handed_off_loads(bay) {
            tracing::warn!(operation_id = %handle.op_id_uuid(), bay, %error, "abandon handed-off LOADs failed");
        }
    }
    result
}

fn run_load_sequence_owned(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    handle: &crate::operations::OperationHandle,
    library: &mut remanence_library::LibraryHandle,
    slot: u16,
    bay: u16,
    wait_ready: bool,
) -> Result<(), String> {
    let mut motion =
        crate::drive_pool::MotionAdmission::new(cfg.lifecycle.clone(), cfg.endpoint(bay));
    if !wait_ready {
        return library
            .load_with_admission(slot, bay, &cfg.policy, &mut || motion.admit())
            .map_err(|error| error.to_string());
    }

    let barcode = library
        .library()
        .slots
        .iter()
        .find(|candidate| candidate.element_address == slot)
        .and_then(|candidate| candidate.cartridge.clone());
    let drive_bay = library
        .library()
        .drive_bays
        .iter()
        .find(|candidate| candidate.element_address == bay);
    let drive_serial = drive_bay
        .and_then(|candidate| candidate.installed.as_ref())
        .map(|drive| drive.serial.clone());
    let drive_sg = drive_bay
        .and_then(|candidate| candidate.installed.as_ref())
        .and_then(|drive| drive.sg_path.as_ref())
        .map(|path| path.display().to_string());
    let observation = index
        .readiness_media_observation(barcode.as_deref())
        .map_err(|e| e.to_string())?;
    let family = session_open_media_family(observation);

    let operation_id = handle.op_id_uuid();
    let endpoint = remanence_state::DriveKey::new(library.library().serial.clone(), bay);
    let changer_sg = library.library().changer_sg.display().to_string();
    let mut readiness_begun = false;
    // Begin only at the drive LOAD's admission, after MOVE and drive-open can refuse.
    let mut load_admit = || {
        index
            .record_media_readiness_operation(remanence_state::MediaReadinessOperationInput {
                operation_id,
                run_id: None,
                endpoint: endpoint.clone(),
                changer_sg: Some(changer_sg.clone()),
                drive_sg: drive_sg.clone(),
                drive_serial: drive_serial.clone(),
                barcode: barcode.clone(),
                source_slot: Some(slot),
                media_generation: observation.map(|o| o.generation.generation_number()),
                media_family: observation.map(|o| o.generation),
                phase: "load_drive_readiness".to_string(),
                state: "planned".to_string(),
                dirty_scope: Some("drive+tape".to_string()),
                deadline_at_utc: OffsetDateTime::now_utc()
                    .checked_add(Duration::seconds(i64::from(
                        crate::readiness_wait::DEFAULT_READY_TIMEOUT_SECONDS,
                    )))
                    .and_then(|deadline| deadline.format(&Rfc3339).ok()),
                evidence_path: None,
            })
            .map_err(|error| format!("record load media-readiness operation: {error}"))?;
        readiness_begun = true;
        Ok(())
    };
    let retryable_load_completion = match library.load_with_admissions(
        slot,
        bay,
        &cfg.policy,
        &mut || motion.admit(),
        &mut load_admit,
    ) {
        Ok(()) => None,
        Err(error) if readiness_begun => {
            match retryable_readiness_from_load_error(&error, family) {
                Some(readiness) => Some(readiness),
                None => return Err(error.to_string()),
            }
        }
        Err(error) => return Err(error.to_string()),
    };

    if let Some(readiness) = retryable_load_completion.as_ref() {
        record_session_open_readiness_poll_transition(
            index,
            operation_id,
            "load_drive_completion",
            readiness,
            false,
        )
        .map_err(|error| format!("record LOAD readiness transition: {error}"))?;
    }

    handle.publish_state(
        pb::OperationState::Running,
        &[("phase", "readiness_poll"), ("state", "starting")],
    );
    let mut drive = library
        .open_drive(bay, &cfg.policy)
        .map_err(|error| format!("open drive 0x{bay:04x} for readiness wait: {error}"))?;
    // The changer just moved the cartridge into this bay, so it is
    // physically in the drive.
    let poll = poll_drive_media_readiness(
        index,
        &mut drive,
        DriveReadinessPoll {
            bay,
            operation_id,
            family,
            options: MediaReadinessWaitOptions {
                wait: true,
                timeout: LOAD_READY_TIMEOUT,
                poll_interval: LOAD_READY_POLL_INTERVAL,
            },
            cartridge_in_drive: true,
            phase: "load_drive_readiness",
        },
        handle,
    )
    .map_err(|error| error.to_string())?;
    if !poll.readiness.is_ready() {
        let state = if poll.timed_out {
            "timeout_unknown"
        } else {
            session_open_readiness_state(&poll.readiness)
        };
        return Err(format!(
            "load drive 0x{bay:04x} did not reach READY (state={state}): {}",
            session_open_readiness_summary(&poll.readiness)
        ));
    }
    library
        .refresh()
        .map_err(|error| format!("refresh inventory after READY: {error}"))
}

pub(crate) fn retryable_readiness_from_load_error(
    error: &LoadError,
    family: MediaFamily,
) -> Option<MediaReadiness> {
    let LoadError::DriveLoad(
        error @ remanence_library::DriveOpError {
            kind: remanence_library::DriveOpErrorKind::ScsiError(_),
            ..
        },
    ) = error
    else {
        return None;
    };
    let readiness = classify_media_readiness_error_ref(error, family);
    readiness.is_retryable_wait().then_some(readiness)
}

pub(crate) fn observe_refreshed_library(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    library: &remanence_library::Library,
) -> Result<(), Status> {
    observe_drive_catalog_from_libraries(
        index,
        std::iter::once(library),
        &cfg.managed_library_serials,
    )
}

pub(crate) fn library_snapshot_persist_alarm_key(library_serial: &str) -> String {
    format!("snapshot-persist-failing:library:{library_serial}")
}

pub(crate) fn record_library_observation_failure(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    library: &remanence_library::Library,
    error: &str,
) {
    tracing::warn!(
        "failed to observe refreshed drive catalog library_serial={} error={}",
        library.serial,
        error
    );
    let condition_key = library_snapshot_persist_alarm_key(library.serial.as_str());
    let detail = format!(
        "{{\"library_serial\":\"{}\",\"error\":\"{}\"}}",
        library.serial.replace('"', "'"),
        error.replace('"', "'")
    );
    if let Err(err) = raise_alarm_with_evidence(
        index,
        cfg,
        condition_key.as_str(),
        "snapshot-persist-failing",
        "warning",
        Some(detail.as_str()),
    ) {
        tracing::warn!(
            "failed to raise library snapshot alarm condition_key={} error={}",
            condition_key,
            err
        );
    }
}

pub(crate) fn clear_library_snapshot_persist_alarm(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    library_serial: &str,
) {
    let condition_key = library_snapshot_persist_alarm_key(library_serial);
    if let Err(err) = clear_alarm_with_evidence(index, cfg, condition_key.as_str()) {
        tracing::warn!(
            "failed to clear library snapshot alarm condition_key={} error={}",
            condition_key,
            err
        );
    }
}

pub(crate) fn publish_library_snapshot(
    cell: &RwLock<Arc<crate::LibrarySnapshot>>,
    updated: remanence_library::Library,
) {
    let mut snapshot_guard = cell.write().unwrap_or_else(|err| err.into_inner());
    let mut report = snapshot_guard.report.clone();
    match report
        .libraries
        .iter_mut()
        .find(|library| library.serial == updated.serial)
    {
        Some(slot) => *slot = updated,
        None => report.libraries.push(updated),
    }
    let snapshot = Arc::new(crate::LibrarySnapshot {
        report,
        captured_at: OffsetDateTime::now_utc(),
    });
    *snapshot_guard = snapshot;
}

pub(crate) fn record_library_operation(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    handle: &crate::operations::OperationHandle,
    library_serial: &str,
    event: lib::OperationEvent,
    detail: BTreeMap<String, CborValue>,
) -> Result<(), Status> {
    if let Some(runtime) = cfg.authority.runtime() {
        return runtime
            .record_operation_event(
                *handle.op_id_uuid().as_bytes(),
                crate::operation_source::kind(handle.operation_kind())?,
                event,
                AuditActor::System,
            )
            .map_err(|e| Status::failed_precondition(e.to_string()));
    }
    #[cfg(test)]
    {
        record_library_event(
            index,
            cfg,
            handle,
            library_serial,
            crate::operation_source::fixture_event(&event),
            detail,
        )
    }
    #[cfg(not(test))]
    {
        let _ = (index, library_serial, detail);
        unreachable!("only typed authority exists in production")
    }
}

#[cfg(test)]
pub(crate) fn record_library_event(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    handle: &crate::operations::OperationHandle,
    library_serial: &str,
    event: AuditEvent,
    mut detail: BTreeMap<String, CborValue>,
) -> Result<(), Status> {
    if cfg.authority.runtime().is_some() {
        return Ok(());
    }
    detail.insert(
        "library_serial".to_string(),
        CborValue::Text(library_serial.to_string()),
    );
    append_operation_audit(
        index,
        cfg.fixture_audit().audit_dir.as_path(),
        cfg.fixture_audit().audit_fsync,
        &cfg.fixture_audit().audit_append_lock,
        OperationAuditInput {
            actor: AuditActor::System,
            operation_id: handle.op_id_uuid(),
            operation_kind: handle.operation_kind(),
            event,
            subject_kind: "library",
            subject_id: Some(library_serial.to_string()),
            idempotency_key: None,
            detail,
        },
    )
}

/// Load completion carries the last durable classification, including its sense keys.
fn library_operation_progress(
    index: &CatalogIndex,
    handle: &crate::operations::OperationHandle,
    progress: &[(&str, &str)],
) -> std::collections::HashMap<String, String> {
    let mut progress: std::collections::HashMap<String, String> = progress
        .iter()
        .map(|(key, value)| ((*key).into(), (*value).into()))
        .collect();
    if handle.operation_kind() == "load_drive" {
        match index.media_readiness_operation(handle.op_id_uuid()) {
            Ok(Some(record)) => {
                progress.extend(super::readiness::durable_readiness_progress(&record))
            }
            result => {
                if let Err(error) = result {
                    tracing::warn!(%error, "read load readiness at completion");
                }
                progress.insert("state".into(), "unknown".into());
            }
        }
    }
    progress
}

pub(crate) fn fail_library_operation(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    handle: &crate::operations::OperationHandle,
    library_serial: &str,
    error_summary: &str,
    progress: &[(&str, &str)],
) {
    if progress.contains(&("phase", "shutdown")) {
        tracing::info!(
            target: "remanence_library_operation",
            operation_id = %handle.op_id_uuid(),
            operation_kind = %handle.operation_kind(),
            library_serial,
            error_summary,
            "library operation stops for shutdown"
        );
    } else {
        tracing::error!(
            target: "remanence_library_operation",
            operation_id = %handle.op_id_uuid(),
            operation_kind = %handle.operation_kind(),
            library_serial,
            error_summary,
            "library operation failed"
        );
    }
    let progress = library_operation_progress(index, handle, progress);
    let mut detail = BTreeMap::new();
    detail.insert(
        "error_summary".to_string(),
        CborValue::Text(error_summary.to_string()),
    );
    if let Err(err) = record_library_operation(
        index,
        cfg,
        handle,
        library_serial,
        lib::OperationEvent::Failed(lib::Failed {
            retry: None,
            refusal_code: None,
            summary: error_summary.into(),
        }),
        detail,
    ) {
        let audit_error = format!("{error_summary}; audit record failed: {err}");
        handle.publish(crate::operations::status_with_error(
            handle.op_id_uuid(),
            handle.operation_kind(),
            pb::OperationState::Failed,
            progress,
            &audit_error,
        ));
    } else {
        handle.publish(crate::operations::status_with_error(
            handle.op_id_uuid(),
            handle.operation_kind(),
            pb::OperationState::Failed,
            progress,
            error_summary,
        ));
    }
}

pub(crate) fn cancel_library_operation(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    handle: &crate::operations::OperationHandle,
    library_serial: &str,
    detail_message: &str,
) {
    let mut detail = BTreeMap::new();
    detail.insert(
        "cancel_detail".to_string(),
        CborValue::Text(detail_message.to_string()),
    );
    if let Err(err) = record_library_operation(
        index,
        cfg,
        handle,
        library_serial,
        lib::OperationEvent::CancelledBeforeDispatch(lib::Unit),
        detail,
    ) {
        let audit_error = format!("{detail_message}; audit record failed: {err}");
        handle.publish(crate::operations::status_with_error(
            handle.op_id_uuid(),
            handle.operation_kind(),
            pb::OperationState::Failed,
            library_operation_progress(index, handle, &[("phase", "audit")]),
            &audit_error,
        ));
    } else {
        handle.publish(crate::operations::status_with_error(
            handle.op_id_uuid(),
            handle.operation_kind(),
            pb::OperationState::Cancelled,
            library_operation_progress(
                index,
                handle,
                &[("phase", "cancelled"), ("detail", detail_message)],
            ),
            "",
        ));
    }
}

pub(crate) fn robotics_detail(action: &RoboticsAction) -> BTreeMap<String, CborValue> {
    let mut detail = BTreeMap::new();
    match action {
        RoboticsAction::Refresh => {}
        RoboticsAction::Move { src, dst } => {
            detail.insert(
                "src".to_string(),
                CborValue::Integer(u64::from(*src).into()),
            );
            detail.insert(
                "dst".to_string(),
                CborValue::Integer(u64::from(*dst).into()),
            );
        }
        RoboticsAction::Load {
            slot,
            bay,
            wait_ready,
        } => {
            detail.insert(
                "slot".to_string(),
                CborValue::Integer(u64::from(*slot).into()),
            );
            detail.insert(
                "bay".to_string(),
                CborValue::Integer(u64::from(*bay).into()),
            );
            detail.insert("wait_ready".to_string(), CborValue::Bool(*wait_ready));
        }
        RoboticsAction::Unload { bay, destination } => {
            detail.insert(
                "bay".to_string(),
                CborValue::Integer(u64::from(*bay).into()),
            );
            if let Some(dst) = destination {
                detail.insert(
                    "destination".to_string(),
                    CborValue::Integer(u64::from(*dst).into()),
                );
            }
        }
        RoboticsAction::Clean {
            drive_uuid,
            trigger,
        } => {
            detail.insert(
                "drive_uuid".to_string(),
                CborValue::Bytes(drive_uuid.clone()),
            );
            detail.insert("trigger".to_string(), CborValue::Text(trigger.clone()));
            detail.insert(
                "component".to_string(),
                CborValue::Text("cleaning".to_string()),
            );
        }
    }
    detail
}

/// Refuse motion involving a fenced cartridge or endpoint using current catalog state.
pub(super) fn admit_fenced_elements(
    index: &CatalogIndex,
    library: &remanence_library::Library,
    elements: &[u16],
) -> Result<(), Status> {
    for element in elements {
        let bay = library
            .drive_bays
            .iter()
            .find(|bay| bay.element_address == *element);
        let barcode = bay
            .and_then(|bay| bay.loaded_tape.as_deref())
            .or_else(|| {
                library
                    .slots
                    .iter()
                    .find(|slot| slot.element_address == *element)
                    .and_then(|slot| slot.cartridge.as_deref())
            })
            .or_else(|| {
                library
                    .ie_ports
                    .iter()
                    .find(|slot| slot.element_address == *element)
                    .and_then(|slot| slot.cartridge.as_deref())
            });
        let endpoint = bay.map(|_| remanence_state::DriveKey::new(&library.serial, *element));
        let rows = index
            .tape_io_matching_fences(None, barcode, endpoint.as_ref())
            .map_err(crate::status_from_state_error)?;
        if crate::tape_admission::tape_io_rows_block(
            &rows,
            index.library_runtime().as_ref(),
            None,
            remanence_state::library_runtime::TapeIoPass::Motion,
        ) {
            return Err(Status::failed_precondition(
                "robotics blocked by active tape-I/O fence",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "robotics_drive_fence_tests.rs"]
mod drive_fence_tests;
