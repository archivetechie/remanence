//! Mounted one-shot commands compose today's admission, finalization and recovery primitives.

use super::{terminal_types::TerminalConfig, WriteOwnerConfig};
use remanence_library::DriveHandle;
use remanence_state::{AuditEvent, CatalogIndex};
use tonic::Status;
use uuid::Uuid;

pub(super) fn open_audit(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    id: Uuid,
) -> Result<(), Status> {
    let mounted = cfg
        .mounted()
        .ok_or_else(|| Status::failed_precondition("mounted command requires mounted ownership"))?;
    if let Some(error) = mounted
        .audit_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        return Err(Status::internal(format!("drive audit failed: {error}")));
    }
    event(index, cfg, id, AuditEvent::SessionOpened)
}
/// Record successful media work even when open returns a terminal-close refusal.
pub(super) fn close_audit(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    id: Uuid,
) -> Result<(), Status> {
    event(index, cfg, id, AuditEvent::SessionClosed)
}
fn event(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    id: Uuid,
    event: AuditEvent,
) -> Result<(), Status> {
    let _ = (index, id);
    let mounted = cfg.mounted().expect("mounted operation");
    let library = cfg.authority.runtime().ok_or_else(|| {
        Status::failed_precondition("mounted write requires shared LibraryAuthority")
    })?;
    library
        .ensure_motion_allowed()
        .map_err(|e| Status::internal(e.to_string()))?;
    *mounted
        .audit_session
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = (event == AuditEvent::SessionOpened).then_some(id);
    #[cfg(test)]
    super::tests::plr2bw_audit(id, &event);
    Ok(())
}

/// Settle an open whose caller disappeared or whose command failed before normal close.
pub(super) fn settle_audit(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    drive: &mut DriveHandle,
    before: u64,
) -> Result<(), Status> {
    let Some(mounted) = cfg.mounted() else {
        return Ok(());
    };
    let id = *mounted
        .audit_session
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(id) = id else {
        return Ok(());
    };
    let uncertain = before != drive.media_write_dispatch_count();
    // The fold binds these raises to the current tape incarnation. A repair
    // owns its own failure handling even when its projection is unavailable.
    let repair_fenced = cfg.authority.runtime().is_some_and(|library| {
        library
            .active_tape_fences(mounted.tape_uuid)
            .iter()
            .any(|(_, raise)| {
                raise.kind == remanence_state::library_log::FenceKind::Write
                    && super::tail_recovery::refusal_kind(raise)
                        == Some(super::tail_recovery::RefusalKind::Repair)
            })
    });
    let supersede_fenced = repair_fenced
        || index
            .tape_io_admission_conflicts(&mounted.tape_uuid, mounted.barcode.as_deref())
            .map_err(crate::status_from_state_error)?
            .iter()
            .any(|fence| fence.reason == "supersede_tail_failed");
    let applied_this_invocation = drive.media_failure_outcome_after(before).is_some()
        && drive.media_failure_outcome_applied();
    if uncertain && !supersede_fenced && !applied_this_invocation {
        let outcome = match drive.media_failure_outcome_after(before).filter(|outcome| {
            // D2 preserves issued write results, including R6's definite rejection.
            // A local adapter refusal cannot account for the preceding media writes.
            outcome.write_context
                && outcome.evidence.dispatch == remanence_library::outcome::Dispatch::Issued
        }) {
            Some(outcome) => outcome.clone(),
            None => remanence_library::outcome::finish_abandoned_write(
                remanence_library::outcome::OperationContext {
                    phase: remanence_library::outcome::Phase::Append,
                    region: remanence_library::outcome::Region::Unknown,
                    mounted: true,
                    ..Default::default()
                },
            ),
        };
        drive.retain_operation_failure(before, outcome.clone());
        if let remanence_library::outcome::Effect::WriteFence(cause) = outcome.effect {
            super::write_session::raise_tape_io_fence(
                index,
                cfg,
                remanence_state::TapeIoFenceInput {
                    tape_uuid: mounted.tape_uuid,
                    barcode: mounted.barcode.clone(),
                    reason: cause.reason().into(),
                    evidence_json: Some(
                        "{\"reason\":\"mounted operation ended without durable close\"}".into(),
                    ),
                },
                Some(&mounted.endpoint),
                Some(&outcome.evidence),
            )
            .map_err(crate::status_from_state_error)?;
        }
        drive.mark_media_failure_outcome_applied();
    }
    event(
        index,
        cfg,
        id,
        if uncertain {
            AuditEvent::SessionOrphaned
        } else {
            AuditEvent::SessionClosed
        },
    )
}

pub(super) fn with_evidence<T>(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    drive: &mut DriveHandle,
    operation: impl FnOnce(&mut CatalogIndex, &mut DriveHandle) -> Result<T, Status>,
) -> Result<T, Status> {
    let id = Uuid::new_v4();
    open_audit(index, cfg, id)?;
    let before = drive.media_write_dispatch_count();
    let result =
        operation(index, drive).and_then(|value| cfg.mounted_audit_ready().map(|()| value));
    // A modeled process cut must not execute post-crash failure settlement.
    #[cfg(test)]
    if result
        .as_ref()
        .err()
        .is_some_and(|error| error.metadata().contains_key("remanence-test-crash-cut"))
    {
        return result;
    }
    let audit = if result.is_ok() {
        event(index, cfg, id, AuditEvent::SessionClosed)
    } else {
        settle_audit(index, cfg, drive, before)
    };
    if let Err(error) = &audit {
        *cfg.mounted()
            .expect("mounted evidence")
            .audit_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(error.to_string());
    }
    match (result, audit) {
        (Err(primary), Err(audit)) => Err(super::ActorFailure::preserve(
            &primary,
            Status::new(
                primary.code(),
                format!(
                    "{}; additionally failed to settle session audit: {}",
                    primary.message(),
                    audit.message()
                ),
            ),
        )),
        (Err(error), Ok(())) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) => Err(error),
    }
}

pub(super) fn finalize(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    drive: &mut DriveHandle,
    input: crate::StandaloneFinalizeRequest,
) -> Result<remanence_state::TerminalFinalizationProjection, Status> {
    let mounted = cfg
        .mounted()
        .ok_or_else(|| Status::failed_precondition("mounted command requires mounted ownership"))?;
    if input.tape_uuid != mounted.tape_uuid || input.acknowledge_tape != mounted.tape_uuid {
        return Err(Status::failed_precondition(
            "--tape and --acknowledge-tape must match the mounted BOT UUID",
        ));
    }
    if input.reason.trim().is_empty()
        || input.idempotency_key.is_nil()
        || input
            .expected_pool_id
            .as_ref()
            .is_some_and(|p| p.is_empty() || p.trim() != p)
    {
        return Err(Status::invalid_argument(
            "finalize requires a reason, non-nil idempotency key and canonical expected pool",
        ));
    }
    cfg.mounted_admission(index, drive)?;
    let actor_fingerprint = crate::catalog_conversion::audit_actor_fingerprint(&mounted.actor);
    let request_fingerprint = crate::catalog_conversion::manual_finalize_request_fingerprint(
        input.tape_uuid,
        input.expected_pool_id.as_deref(),
        &actor_fingerprint,
        input.reason.as_bytes(),
    );

    let (tape, mut request) = crate::mount::prepare_manual_finalize_request(
        index,
        crate::mount::ManualFinalizeTapeAdmission {
            candidate_operation_id: Uuid::new_v4(),
            actor: mounted.actor.clone(),
            actor_fingerprint,
            idempotency_key: input.idempotency_key,
            request_fingerprint,
            tape_uuid: input.tape_uuid,
            expected_pool_id: input.expected_pool_id,
            reason: input.reason,
        },
        |id| {
            cfg.tape_pools
                .iter()
                .find(|p| p.id == id)
                .cloned()
                .ok_or_else(|| Status::failed_precondition("unconfigured pool"))
        },
    )?;
    with_evidence(index, cfg, drive, |index, drive| {
        let terminal = cfg.terminal_config();
        let prefix = None;
        if let Some(reply) = super::preflight_manual_finalize_with_prefix(
            index,
            super::ManualFinalizePreflightConfig {
                authority: terminal.authority.clone(),
                mounted_endpoint: Some(&mounted.endpoint),
                checkpoint_journal_dir: &terminal.checkpoint_journal_dir,
            },
            tape.voltag.as_deref(),
            &mut request,
            prefix.as_ref(),
        )? {
            return Ok(reply.projection);
        }

        super::terminal_finalize::finalize_mounted_tape(
            index,
            &terminal,
            drive,
            &request,
            tape.voltag.as_deref(),
            |index, drive| {
                cfg.mounted_ready(index, drive)?;
                super::write_session::prepare_drive_for_write(
                    drive,
                    &request.tape_uuid,
                    request.block_size,
                    request.candidate_operation_id,
                    super::write_session::WriteMediaPolicy::TerminalAppend,
                )
            },
            |_, _| {},
        )
        .map(|reply| reply.projection)
    })
}

pub(super) fn supersede(
    index: &mut CatalogIndex,
    cfg: &mut WriteOwnerConfig,
    drive: &mut DriveHandle,
    request: crate::pb::SupersedeTailRequest,
    phases: Option<crate::standalone_write::SupersedePhase>,
) -> Result<crate::pb::SupersedeTailResponse, Status> {
    let mounted = cfg
        .mounted()
        .ok_or_else(|| Status::failed_precondition("mounted command requires mounted ownership"))?;
    if request.tape_uuid != mounted.tape_uuid {
        return Err(Status::failed_precondition(
            "supersede must name mounted tape",
        ));
    }
    if request.ack_tape_uuid != mounted.tape_uuid {
        return Err(Status::invalid_argument(
            "supersede requires acknowledgement",
        ));
    }
    if mounted.cartridge_generation.is_none() {
        return Err(Status::failed_precondition(
            "tape generation is required before superseding a tail",
        ));
    }
    if let Some(library) = cfg.authority.runtime() {
        super::tail_recovery::refuse_incomplete(library, mounted.tape_uuid)?;
        super::tail_recovery::refuse_damaged_filemark(library, mounted.tape_uuid)?;
    }
    cfg.mounted_recovery_ready(index, drive)?;
    let super::ActorPlacement::Mounted(mounted) = &mut cfg.placement else {
        unreachable!("checked mounted ownership")
    };
    mounted.identity_generation = drive.identity_generation();
    let mounted = cfg.mounted().expect("checked mounted ownership");
    with_evidence(index, cfg, drive, |index, drive| {
        let tape = index
            .get_tape(&mounted.tape_uuid)
            .map_err(crate::status_from_state_error)?
            .ok_or_else(|| Status::not_found("tape not found"))?;
        let (size, _) = crate::pool_write::selected_tape_geometry(
            &tape,
            tape.pool_id.as_deref().unwrap_or("(unpooled)"),
        )
        .map_err(|e| Status::failed_precondition(e.to_string()))?;
        super::write_session::prepare_drive_for_write(
            drive,
            &mounted.tape_uuid,
            size,
            Uuid::new_v4(),
            super::write_session::WriteMediaPolicy::RewritableObject,
        )?;
        let generation = drive.identity_generation();
        let mut preview = None;
        let result = crate::write_owner::supersede_mounted_tail(
            index,
            &cfg.terminal_config(),
            drive,
            mounted.tape_uuid,
            generation,
            &Uuid::from_bytes(mounted.tape_uuid).to_string(),
            mounted.actor.clone(),
            request.confirm_supersede.is_some(),
            Some(super::tail_recovery::RepairInput {
                confirmation: request.repair.as_ref(),
                _calibration_store: &cfg.calibration_store,
                phases,
            }),
            |required, found, sequence| {
                preview = Some(crate::pb::SupersedeTailResponse {
                    found: found.to_vec(),
                    required_confirmation: required.into(),
                    tape_log_sequence: sequence,
                    completed: false,
                    inspection: None,
                });
                if request.confirm_supersede.is_some()
                    && request.observed_tape_log_sequence != Some(sequence)
                {
                    return Err(match request.observed_tape_log_sequence { Some(expected) => format!("TailPreviewStale: tape-log sequence changed from {expected} to {sequence}; preview supersede-tail again."), None => "observed_tape_log_sequence is required when confirming supersede-tail".into() });
                }
                match request.confirm_supersede.as_deref() {
                    None => Err("confirmation required".into()),
                    Some(value) if value == required && request.expected_found == found => Ok(()),
                    _ => Err("confirmation or physical tail differs from the preview".into()),
                }
            },
        );
        match (result, preview) {
            (
                Ok(super::tail_recovery::SupersedeResult::Repaired {
                    inspection,
                    sequence,
                }),
                Some(mut response),
            ) => {
                response.completed = true;
                response.inspection = Some(inspection);
                response.tape_log_sequence = sequence;
                Ok(response)
            }

            (
                Ok(super::tail_recovery::SupersedeResult::InspectionOnly {
                    inspection,
                    required_confirmation,
                    sequence,
                }),
                _,
            ) => Ok(crate::pb::SupersedeTailResponse {
                inspection: Some(inspection),
                found: Vec::new(),
                required_confirmation,
                completed: false,
                tape_log_sequence: sequence,
            }),
            (Ok(super::tail_recovery::SupersedeResult::Superseded(found)), Some(mut response)) => {
                response.found = found;
                response.completed = true;
                Ok(response)
            }
            (Err(_), Some(response)) if request.confirm_supersede.is_none() => Ok(response),
            (Err(error), _) => Err(error),
            _ => Err(Status::internal("supersede did not produce a preview")),
        }
    })
}
