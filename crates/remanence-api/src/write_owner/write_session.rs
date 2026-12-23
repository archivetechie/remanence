//! Write-session state, append handling, close, and media preparation.

use crate::closeout_obligation::RetryCauseExt as _;
use remanence_state::authority::TapeAuthorityView;
use std::time::{Duration as StdDuration, Instant};

use remanence_library::{DriveHandle, DriveHandleSink, DriveHandleSource, TapeConfig};
use remanence_parity::DriveHandleRawSink;
use remanence_state::{
    CatalogIndex, TapeIoFenceRecord, TapePoolConfig, TerminalFinalizationOutcome,
    TerminalFinalizationProjectionInput,
};
use tokio::sync::{mpsc, oneshot};
use tonic::Status;
use uuid::Uuid;

use super::actor_protocol::DriveCommand;
use super::actor_runtime::{
    record_session_close_snapshot, record_session_snapshot, OpenWriteActorRequest, WriteOwnerConfig,
};
use super::checkpoint::{
    arm_checkpoint_idle_close, arm_checkpoint_timer, extend_durable_checkpoint_records,
    fence_failed_parity_raw_write, open_parity_actor_session, park_timer_closed_session,
    perform_checkpoint_barrier, project_checkpoint_authority_bounded,
    validate_parity_actor_authority, ParityActorSession, PendingCheckpointBatch, SessionAppendGate,
};
use super::read_session::session_open_reject_tape_io_fences;
use super::readiness::session_open_short_probe_or_load;
use super::restore::{
    now_rfc3339, session_proto, status_from_selected_write_error, WriteSessionProtoInput,
};
use super::terminal_finalize::{finalize_terminal_no_parity, finalize_terminal_with_parity};
use super::terminal_types::TerminalFinalizeSpec;
use super::{
    retain_committed_receipt, send_checkpoint_actor_reply, validate_provisional_replay_guards,
    AppendFinishOutcome, CheckpointTrigger, CloseWriteActorDiagnostics, CloseWriteActorReply,
    SelectedTape, SessionOpenReadinessContext, TapeUuid,
};
use crate::{
    pb, status_from_state_error, verify_tape_identity, PoolWriteError, WriteObjectToPoolRequest,
};

/// Logged in place of the `checkpoint-barrier-overdue` SQL alarm, which has no library-log
/// record yet, and counted in the library log by `record_barrier_alarm_unrecorded`; the barrier,
/// its timing and the idle-close arming are unchanged.
pub(super) const CHECKPOINT_BARRIER_ALARM_UNRECORDED: &str = "CheckpointBarrierAlarmUnrecorded: the checkpoint-barrier-overdue alarm is not recorded until the library log records it; no alarm was raised";

/// Count one occurrence of the unrecorded checkpoint-barrier alarm in the library log: one
/// `RefusalRecorded` naming the session's tape. Both occurrences call this, after their log line.
/// A configuration without a library runtime (a unit-test fixture) records nothing.
fn record_barrier_alarm_unrecorded(cfg: &WriteOwnerConfig, tape_uuid: TapeUuid) {
    if let Some(runtime) = cfg.authority.runtime() {
        runtime.record_refusal(
            remanence_state::library_log::RefusalCode::CheckpointBarrierAlarmUnrecorded,
            remanence_state::library_runtime::RefusalSubject::Tape(Some(tape_uuid)),
            remanence_state::AuditActor::System,
        );
    }
}

pub(super) struct CloseWriteActorInput<'a> {
    index: &'a mut CatalogIndex,
    cfg: &'a WriteOwnerConfig,
    drive: &'a mut DriveHandle,
    drive_uuid: &'a Option<Vec<u8>>,
    snapshot_misses: &'a mut u32,
    session_id: Uuid,
    tape_uuid: TapeUuid,
    target_kind: pb::write_session::TargetKind,
    bay: u16,
    objects_committed: u64,
    bytes_committed: u64,
    opened_at_utc: &'a str,
    last_checkpoint_at_utc: Option<&'a str>,
    state: pb::write_session::State,
    append_commit_diagnostics: crate::pool_write::AppendCommitDiagnostics,
    checkpointed_objects: &'a [pb::ObjectRecord],
}

pub(super) fn close_write_actor(
    input: CloseWriteActorInput<'_>,
) -> Result<CloseWriteActorReply, Status> {
    let mut diagnostics = CloseWriteActorDiagnostics {
        filemark_write_drain: input.append_commit_diagnostics.filemark_write_drain,
        catalog_journal_fsync: input.append_commit_diagnostics.catalog_journal_fsync,
        ..CloseWriteActorDiagnostics::default()
    };

    let snapshot_started = Instant::now();
    if !input.drive.command_deadline_expired() {
        record_session_close_snapshot(
            input.index,
            input.cfg,
            input.drive,
            input.drive_uuid.clone(),
            input.session_id,
            input.tape_uuid,
            input.snapshot_misses,
        );
    }
    diagnostics.drive_snapshot = snapshot_started.elapsed();

    let mut session = session_proto(WriteSessionProtoInput {
        session_id: input.session_id,
        tape_uuid: &input.tape_uuid,
        target_kind: input.target_kind,
        state: input.state,
        objects_committed: input.objects_committed,
        bytes_committed: input.bytes_committed,
        opened_at_utc: input.opened_at_utc,
        last_checkpoint_at_utc: input.last_checkpoint_at_utc,
        drive_element_address: input.cfg.wire_bay(input.bay),
        pending_batch: None,
    });
    session.checkpointed_objects = input.checkpointed_objects.to_vec();
    session.committed_copies = input
        .checkpointed_objects
        .iter()
        .flat_map(|object| object.copies.iter().cloned())
        .collect();

    Ok(CloseWriteActorReply {
        session,
        diagnostics,
    })
}

/// Mutable authority owned by one drive actor for the lifetime of an open
/// write session. Command handlers borrow this state so each transition's
/// inputs and mutations remain local and visible to the borrow checker.
type DeferredWriteCloseReply = (
    oneshot::Sender<Result<CloseWriteActorReply, Status>>,
    CloseWriteActorReply,
);

type FinishRequest = (
    oneshot::Sender<Result<(), Status>>,
    oneshot::Receiver<Result<CloseWriteActorReply, Status>>,
);

/// Weak waiters retain no receipt after the corresponding append reply is dropped.
type AppendReceiptWaiters = std::collections::HashMap<
    Vec<u8>,
    Vec<std::sync::Weak<std::sync::Mutex<Option<pb::ObjectRecord>>>>,
>;

/// A failed mounted append retains its evidence and caller until the ending decides its fence.
struct PendingMountedAppendFailure {
    classified: remanence_library::outcome::ClassifiedOutcome,
    original_error: String,
    caller_object_id: String,
    batch: Option<PendingCheckpointBatch>,
    typed_status: Status,
    status: Status,
    reply: Option<oneshot::Sender<Result<AppendFinishOutcome, Status>>>,
}

pub(super) struct WriteSessionState<'a> {
    closing_error: Option<Status>,
    closing_work: Option<crate::drive_pool::ClosingGuard>,
    end_reason: remanence_state::tape_log::SessionEndReason,
    ended_durably: bool,
    pending_mounted_append_failure: Option<PendingMountedAppendFailure>,
    abort_reason: Option<String>,
    tail: super::session_tail::SessionTail,
    timers: super::timers::SessionTimers,
    finish_request: Option<FinishRequest>,
    bay: u16,
    index: &'a mut CatalogIndex,
    cfg: &'a WriteOwnerConfig,
    actor_tx: mpsc::Sender<DriveCommand>,
    drive: &'a mut DriveHandle,
    snapshot_misses: &'a mut u32,
    pool_cfg: TapePoolConfig,
    selected: SelectedTape,
    target_kind: pb::write_session::TargetKind,
    drive_uuid: Option<Vec<u8>>,
    session_id: Uuid,
    tape_uuid: TapeUuid,
    opened_at_utc: String,
    objects_committed: u64,
    bytes_committed: u64,
    last_checkpoint_at_utc: Option<String>,
    checkpoint_lease: remanence_state::TapeAuthorityLease,
    durable_checkpoint_records: Vec<remanence_state::authority::AuthorityCommit>,
    parity_session: Option<ParityActorSession>,
    next_batched_append: Option<crate::pool_write::BatchedNoParityAppendContext>,
    checkpoint_ordinal: u64,
    tape_committed_object_count: u64,
    pending_batch: Option<PendingCheckpointBatch>,
    committed_receipts: Vec<pb::ObjectRecord>,
    append_receipts: AppendReceiptWaiters,
    timer_checkpoint_waiting: Option<Uuid>,
    append_gate: SessionAppendGate,
    append_commit_diagnostics: crate::pool_write::AppendCommitDiagnostics,
    deferred_close_reply: Option<DeferredWriteCloseReply>,
}

impl WriteSessionState<'_> {
    /// Keep only live append waiters, independently of the batch claim contract.
    fn append_receipt(
        &mut self,
        record: &pb::ObjectRecord,
    ) -> std::sync::Arc<std::sync::Mutex<Option<pb::ObjectRecord>>> {
        self.append_receipts.retain(|_, waiters| {
            waiters.retain(|w| w.strong_count() != 0);
            !waiters.is_empty()
        });
        let committed = record
            .append_commit_info
            .as_ref()
            .is_none_or(|info| info.durability != pb::AppendDurability::Written as i32);
        let receipt = std::sync::Arc::new(std::sync::Mutex::new(committed.then(|| record.clone())));
        if !committed {
            self.append_receipts
                .entry(record.object_id.clone())
                .or_default()
                .push(std::sync::Arc::downgrade(&receipt));
        }
        receipt
    }

    fn begin_closing_work(&mut self) {
        if self.closing_work.is_none() {
            if let Some(lifecycle) = &self.cfg.lifecycle {
                let (guard, error) = lifecycle
                    .closing
                    .begin(self.tape_uuid, self.cfg.endpoint(self.bay));
                self.closing_work = Some(guard);
                self.closing_error = error;
            }
        }
    }

    /// Retain durable receipts and accounting before any fallible context renewal.
    fn retain_checkpoint_outcome(&mut self, outcome: &super::checkpoint::BarrierOutcome) {
        extend_durable_checkpoint_records(&mut self.durable_checkpoint_records, outcome);
        let clear = || self.tail.committed(outcome.checkpoint_record.next_file);
        #[cfg(not(test))]
        let cleared = clear();
        #[cfg(test)]
        let cleared = if self
            .cfg
            .io_memory
            .epoch_test_action
            .load(std::sync::atomic::Ordering::Relaxed)
            == 12
        {
            Err(std::io::Error::other(
                "injected committed-tail cleanup failure",
            ))
        } else {
            clear()
        };
        if let Err(error) = cleared {
            tracing::error!(%error, "failed to clear committed tail evidence");
            self.append_gate.record_failure();
            self.end_reason = remanence_state::tape_log::SessionEndReason::FailedAppend;
            self.begin_closing_work();
        }
        for record in &outcome.committed_objects {
            if let Some(waiters) = self.append_receipts.remove(&record.object_id) {
                for waiter in waiters.into_iter().filter_map(|w| w.upgrade()) {
                    *waiter.lock().expect("append receipt lock") = Some(record.clone());
                }
            }
            retain_committed_receipt(&mut self.committed_receipts, record);
        }
        self.objects_committed = self.objects_committed.saturating_add(outcome.object_count);
        self.bytes_committed = self.bytes_committed.saturating_add(outcome.logical_bytes);
        self.last_checkpoint_at_utc =
            Some(now_rfc3339().unwrap_or_else(|_| self.opened_at_utc.clone()));
        self.append_commit_diagnostics
            .accumulate(crate::pool_write::AppendCommitDiagnostics {
                filemark_write_drain: outcome.filemark_drain,
                catalog_journal_fsync: outcome.journal_projection,
            });
        if outcome.sealed_after_write {
            self.append_gate.record_sealed();
            self.begin_closing_work();
        }
    }

    /// Dispatch commands until a close transition releases the drive actor.
    ///
    /// Durable receipts precede post-reply closeout and native session ending.
    fn run(&mut self, rx: &mut mpsc::Receiver<DriveCommand>) {
        while let Some(command) = rx.blocking_recv() {
            match command {
                DriveCommand::FinishMountedInvocation { reply } => {
                    if self.cfg.mounted().is_none() {
                        let _ = reply.send(Err(Status::failed_precondition(
                            "mounted command on library actor",
                        )));
                        continue;
                    }
                    let (close_tx, close_rx) = oneshot::channel();
                    self.handle_close(DriveCommand::Close {
                        session_id: self.session_id,
                        reply: close_tx,
                    });
                    self.finish_request = Some((reply, close_rx));
                    break;
                }
                DriveCommand::OpenMountedWrite { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::FinalizeMounted { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::SupersedeMounted { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                command @ DriveCommand::AppendFinish { .. } => {
                    self.handle_append_finish(command);
                    if self.append_gate.poisoned || self.append_gate.sealed {
                        if self.append_gate.sealed && !self.append_gate.poisoned {
                            self.end_reason =
                                remanence_state::tape_log::SessionEndReason::CleanClose;
                        }
                        break;
                    }
                }
                command @ DriveCommand::Checkpoint { .. } => {
                    self.handle_checkpoint(command);
                    if self.append_gate.poisoned || self.append_gate.sealed {
                        if self.append_gate.sealed && !self.append_gate.poisoned {
                            self.end_reason =
                                remanence_state::tape_log::SessionEndReason::CleanClose;
                        }
                        break;
                    }
                }
                command @ DriveCommand::TimerIdleClose { .. } => {
                    if self.handle_timer_idle_close(command) {
                        break;
                    }
                }
                command @ DriveCommand::Close { .. } => {
                    if self.handle_close(command) || self.append_gate.poisoned {
                        break;
                    }
                }
                DriveCommand::DisconnectWrite { session_id, reply } => {
                    let owns = session_id == self.session_id;
                    self.handle_abort(DriveCommand::Abort {
                        session_id,
                        reason: None,
                        reply,
                    });
                    if owns {
                        self.end_reason =
                            remanence_state::tape_log::SessionEndReason::ClientDisconnected;
                        break;
                    }
                }
                command @ DriveCommand::Abort { .. } => {
                    if self.handle_abort(command) {
                        break;
                    }
                }
                command @ DriveCommand::Get { .. } => {
                    self.handle_get(command);
                }
                DriveCommand::OpenWrite { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::OpenRead { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::TapeInventory { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::VerifyTapeIndex { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::CloseoutTape { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition("session already active")));
                }
                DriveCommand::SupersedeTail { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "drive has an active session",
                    )));
                }
                DriveCommand::FinalizeTape { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::WaitReady {
                    handle,
                    reservation,
                    ..
                } => {
                    handle
                        .publish_failed("write session already active", &[("phase", "admission")]);
                    drop(reservation);
                    handle.wake_readiness();
                }
                DriveCommand::PrepareRemoval { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "drive has an active session",
                    )));
                }
                DriveCommand::Unload { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::PollHealth { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::Heartbeat { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "write session already active",
                    )));
                }
                DriveCommand::ReadFile { chunk_tx, .. }
                | DriveCommand::ReadObjectRange { chunk_tx, .. } => {
                    let _ = chunk_tx.blocking_send(Err(Status::failed_precondition(
                        "active session is a write session",
                    )));
                }
                DriveCommand::CloseRead { reply, .. } | DriveCommand::GetRead { reply, .. } => {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "active session is a write session",
                    )));
                }
            }
        }
        if self.end_reason == remanence_state::tape_log::SessionEndReason::CleanClose
            && self
                .cfg
                .lifecycle
                .as_ref()
                .is_some_and(|l| l.shutting_down.load(std::sync::atomic::Ordering::SeqCst))
        {
            self.end_reason = remanence_state::tape_log::SessionEndReason::GracefulShutdown;
        }
        self.begin_closing_work();
        let ending_result = self.finish_session();
        if let Some(failed) = self.pending_mounted_append_failure.take() {
            let ending =
                super::checkpoint::live_ending_outcome(&failed.classified, self.ended_durably);
            let (fenced_status, persisted) = fence_failed_parity_raw_write(
                self.index,
                self.cfg,
                &self.selected,
                "object_append",
                Some(&failed.caller_object_id),
                failed.batch.as_ref(),
                &ending,
                &failed.original_error,
                failed.status.clone(),
            );
            if persisted {
                self.drive.mark_media_failure_outcome_applied();
            }
            // A failed batch keeps its all-objects retry message, as at the failure site.
            let status = if failed.batch.is_some() {
                failed.status
            } else {
                fenced_status
            };
            let reply = failed
                .reply
                .expect("mounted append wrapper retained its reply");
            let _ = reply.send(Err(super::ActorFailure::preserve(
                &failed.typed_status,
                status,
            )));
        }
        if let Err(error) = ending_result {
            if !self.ended_durably {
                let outcome = super::checkpoint::ambiguous_authority_outcome();
                let remanence_library::outcome::Effect::WriteFence(cause) = outcome.effect else {
                    unreachable!("ambiguous publication is fenced")
                };
                // Even a host failure before append leaves the ending unproved.
                super::checkpoint::record_closeout_fence(
                    self.index,
                    self.cfg,
                    self.tape_uuid,
                    cause.reason(),
                    serde_json::json!({"session_id":self.session_id,"error":error.to_string()})
                        .to_string(),
                );
            }
            tracing::error!(%error, session_id=%self.session_id, "write session ending failed");
        }
        self.drive.clear_append_admission();
    }

    /// Report deadline interruption once even when native ending or tail cleanup fails.
    fn finish_session(&mut self) -> Result<(), Status> {
        let result = self.finish_session_inner();
        if self.drive.command_deadline_expired() {
            let summary = self.checkpoint_lease.freeze().ok();
            let closeout_due = summary.as_ref().map(|s| s.tape_summary().closeout_due());
            let finalization_due = self
                .checkpoint_lease
                .pending_finalization()
                .ok()
                .flatten()
                .is_some();
            let tail_files = summary.as_ref().and_then(|s| {
                s.tape_summary()
                    .last_session_end
                    .as_ref()
                    .map(|end| end.tail_file_count)
            });
            tracing::warn!(tape_uuid = %Uuid::from_bytes(self.tape_uuid), session_id = %self.session_id,
                ?closeout_due, ?tail_files, finalization_due,
                left_due = if !self.ended_durably { "crash recovery; native ending unavailable" }
                    else if finalization_due { "accepted finalization" }
                    else if closeout_due == Some(true) { "closeout and named tail reconciliation" }
                    else if tail_files.is_some_and(|count| count > 0) { "named tail reconciliation" }
                    else { "none; ending completed after deadline" },
                "shutdown close deadline interrupted session");
        }
        result
    }

    fn finish_session_inner(&mut self) -> Result<(), Status> {
        use remanence_state::tape_log::SessionEndReason;
        // A deferred success contains already durable receipts. No host cleanup,
        // lease query, or later publication may turn them into an error.
        if let Some((reply, result)) = self.deferred_close_reply.take() {
            let _ = reply.send(Ok(result));
        }
        if let Some(error) = self.closing_error.take() {
            return Err(error);
        }
        #[cfg(test)]
        if self
            .cfg
            .io_memory
            .epoch_test_action
            .load(std::sync::atomic::Ordering::Relaxed)
            == 13
        {
            return Err(Status::internal("injected ending lease query failure"));
        }
        self.checkpoint_lease
            .cancel_staged_report()
            .map_err(status_from_state_error)?;
        if self.tail.drive_failed() {
            self.end_reason = SessionEndReason::DriveError;
        }
        let clean = !self.append_gate.poisoned
            && self
                .tail
                .files()
                .map_err(|e| Status::internal(e.to_string()))?
                .next()
                .is_none()
            && matches!(
                self.end_reason,
                SessionEndReason::CleanClose
                    | SessionEndReason::ClientStall
                    | SessionEndReason::GracefulShutdown
            );
        let finalization = self
            .checkpoint_lease
            .pending_finalization()
            .map_err(status_from_state_error)?;
        if clean && !self.drive.command_deadline_expired() {
            let closeout_due = self
                .checkpoint_lease
                .freeze()
                .map_err(status_from_state_error)?
                .tape_summary()
                .closeout_due();
            let result = if finalization.is_some() {
                Ok(None)
            } else {
                super::checkpoint::closeout(
                    self.index,
                    self.drive,
                    self.cfg,
                    &self.selected,
                    &mut self.checkpoint_lease,
                    self.parity_session.take(),
                    None,
                )
            };
            match result {
                Ok(_) if closeout_due && finalization.is_none() => {
                    let last = self
                        .checkpoint_lease
                        .latest_commit()
                        .map_err(status_from_state_error)?;
                    self.tail
                        .committed(last.as_ref().map_or(1, |c| c.next_file))
                        .map_err(|e| Status::internal(e.to_string()))?;
                }
                Ok(_) => {}
                Err(error) => {
                    self.checkpoint_lease
                        .ensure_abandonment_allowed()
                        .map_err(status_from_state_error)?;
                    tracing::warn!(%error, "post-reply closeout failed");
                    self.end_reason = SessionEndReason::CloseoutFailed;
                }
            }
        }
        if self.drive.command_deadline_expired() {
            // A shutdown cutoff cannot erase an already recorded failure.
            if !matches!(
                self.end_reason,
                SessionEndReason::FailedAppend
                    | SessionEndReason::DriveError
                    | SessionEndReason::CloseoutFailed
            ) {
                self.end_reason = SessionEndReason::GracefulShutdown;
            }
            if self.drive.command_completion_unknown() {
                return Err(Status::unavailable(
                    "shutdown command completion unknown; crash recovery required",
                ));
            }
        }
        self.drive.set_media_dispatch_observer(None);
        let next_file = self
            .checkpoint_lease
            .latest_commit()
            .map_err(status_from_state_error)?
            .map_or(1, |c| c.next_file);
        let files = self
            .tail
            .files()
            .map_err(|e| Status::internal(e.to_string()))?
            .filter(move |file| {
                file.as_ref()
                    .is_ok_and(|file| file.tape_file_number >= next_file)
                    || file.is_err()
            });
        #[cfg(test)]
        if self
            .cfg
            .io_memory
            .epoch_test_action
            .load(std::sync::atomic::Ordering::Relaxed)
            == 12
        {
            return Err(Status::internal(
                "injected end failure after tail cleanup failure",
            ));
        }
        self.checkpoint_lease
            .end_session(
                *self.session_id.as_bytes(),
                now_rfc3339().map_err(|e| Status::internal(e.to_string()))?,
                self.end_reason,
                None,
                files,
            )
            .map_err(status_from_state_error)?;
        self.ended_durably = true;
        if let Some(mounted) = self.cfg.mounted() {
            *mounted
                .audit_session
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
        let snapshot = self
            .checkpoint_lease
            .freeze()
            .map_err(status_from_state_error)?;
        if let Some(library) = self.cfg.authority.runtime() {
            library
                .refresh_native(&snapshot)
                .map_err(|e| Status::failed_precondition(e.to_string()))?;
        }
        let audit_result: Result<(), Status> = Ok(());
        if let Some(lifecycle) = &self.cfg.lifecycle {
            let mut session = session_proto(WriteSessionProtoInput {
                session_id: self.session_id,
                tape_uuid: &self.tape_uuid,
                target_kind: self.target_kind,
                state: if clean {
                    pb::write_session::State::WriteSessionStateClosed
                } else {
                    pb::write_session::State::WriteSessionStateAborted
                },
                objects_committed: self.objects_committed,
                bytes_committed: self.bytes_committed,
                opened_at_utc: &self.opened_at_utc,
                last_checkpoint_at_utc: self.last_checkpoint_at_utc.as_deref(),
                drive_element_address: self.cfg.wire_bay(self.bay),
                pending_batch: None,
            });
            session.checkpointed_objects = self.committed_receipts.clone();
            session.committed_copies = self
                .committed_receipts
                .iter()
                .flat_map(|object| object.copies.iter().cloned())
                .collect();
            let mut ended = lifecycle.ended_writes.lock().unwrap();
            if ended.len() >= 1024 {
                if let Some(id) = lifecycle.ended_write_order.lock().unwrap().pop_front() {
                    ended.remove(&id);
                }
            }
            ended.insert(self.session_id, (session, finalization.is_some()));
            lifecycle
                .ended_write_order
                .lock()
                .unwrap()
                .push_back(self.session_id);
        }
        self.pending_batch = None;
        if self.drive.command_deadline_expired() {
            return audit_result.map(|_| ());
        }
        let mut parity = self.parity_session.take();
        let permit = parity.as_mut().and_then(|session| session.permit.take());
        if let Some(intent) = finalization {
            let previous = self
                .checkpoint_lease
                .latest_commit()
                .map_err(status_from_state_error)?
                .ok_or_else(|| Status::internal("finalization lacks committed boundary"))?;
            let spec =
                TerminalFinalizeSpec::automatic(&self.selected, &self.pool_cfg, intent.trigger);
            self.drive.test_unit_ready().map_err(|e| {
                super::restore::attach_outcome_retry(
                    e.outcome(),
                    Status::unavailable(format!("terminal readiness: {e}")),
                )
            })?;
            prepare_drive_for_write(
                self.drive,
                &self.tape_uuid,
                self.selected.block_size,
                self.session_id,
                WriteMediaPolicy::RewritableObject,
            )?;
            let config = self.drive.read_config_resolving_worm().map_err(|e| {
                super::restore::attach_outcome_retry(
                    e.outcome(),
                    Status::unavailable(e.to_string()),
                )
            })?;
            let rewritable = matches!(config.worm, remanence_library::WormMediaState::NotWorm);
            self.checkpoint_lease.finish_structural_scope();
            match self.selected.parity_config {
                remanence_parity::ParityConfig::None => finalize_terminal_no_parity(
                    self.index,
                    self.cfg,
                    self.drive,
                    &mut self.checkpoint_lease,
                    &previous,
                    Some(intent),
                    &spec,
                    &self.selected,
                    None,
                    rewritable,
                ),
                remanence_parity::ParityConfig::Scheme(_) => finalize_terminal_with_parity(
                    self.index,
                    self.cfg,
                    self.drive,
                    &mut self.checkpoint_lease,
                    &previous,
                    Some(intent),
                    &spec,
                    &self.selected,
                    None,
                    rewritable,
                    parity.and_then(|mut session| session.sink_state.take()),
                    permit,
                ),
            }?;
            return audit_result.map(|_| ());
        }
        drop(parity);
        if !clean && self.end_reason != SessionEndReason::DriveError && !self.tail.drive_failed() {
            self.checkpoint_lease.finish_structural_scope();
            super::checkpoint::closeout(
                self.index,
                self.drive,
                self.cfg,
                &self.selected,
                &mut self.checkpoint_lease,
                None,
                permit,
            )?;
        }
        audit_result.map(|_| ())
    }

    /// Complete one accepted append and advance provisional checkpoint state.
    fn handle_append_finish(&mut self, mut command: DriveCommand) {
        let DriveCommand::AppendFinish { reply, .. } = &mut command else {
            unreachable!("append handler received another drive command");
        };
        let (inner_reply, mut rx) = oneshot::channel();
        let reply = std::mem::replace(reply, inner_reply);
        self.handle_append_finish_inner(command);
        let outcome = rx
            .try_recv()
            .unwrap_or_else(|_| Err(Status::internal("append omitted its reply")));
        if self.append_gate.poisoned || self.append_gate.sealed {
            self.begin_closing_work();
        }
        if let Some(failed) = self.pending_mounted_append_failure.as_mut() {
            failed.reply = Some(reply);
        } else {
            let _ = reply.send(outcome);
        }
    }

    fn handle_append_finish_inner(&mut self, command: DriveCommand) {
        let DriveCommand::AppendFinish {
            session_id: requested,
            source,
            archive_path,
            caller_object_id,
            expected_content_sha256,
            expected_object_id,
            input_kind,
            representation,
            live_write_counter,
            reply,
        } = command
        else {
            unreachable!("append handler received another drive command");
        };
        if let Err(error) = self.cfg.mounted_audit_ready() {
            source.remove_completed_path();
            let _ = reply.send(Err(error));
            return;
        }
        let cfg = self.cfg;
        let pool_cfg = self.pool_cfg.clone();
        let selected = self.selected.clone();
        let drive_uuid = self.drive_uuid.clone();
        let session_id = self.session_id;
        let tape_uuid = self.tape_uuid;
        let opened_at_utc = self.opened_at_utc.clone();
        if requested != session_id {
            source.remove_completed_path();
            let _ = reply.send(Err(Status::not_found("write session not found")));
            return;
        }
        if let Err(status) = self.append_gate.check() {
            source.remove_completed_path();
            let _ = reply.send(Err(status));
            return;
        }
        // Any accepted append call is session activity, including a
        // catalog idempotency replay; invalidate a prior timer-close.
        self.timer_checkpoint_waiting = None;
        let source_size = source.size_bytes().unwrap_or(0);
        let stream_control = source.stream_control();
        let (staging_mode, staging_reason) = match &source {
            crate::WriteObjectSource::Streamed(_) => ("overlap", "configured_overlap"),
            crate::WriteObjectSource::Spool { staging_reason, .. } => ("serial", *staging_reason),
            _ => ("serial", "completed_path"),
        };
        let cleanup_path =
            match &source {
                crate::WriteObjectSource::Path(path)
                | crate::WriteObjectSource::Spool { path, .. } => Some(path.clone()),
                crate::WriteObjectSource::Streamed(_)
                | crate::WriteObjectSource::PreparedPath(_) => None,
            };
        let current_caller_object_id = caller_object_id.clone();
        if let Some((provisional_index, pending)) = self.pending_batch.as_ref().and_then(|batch| {
            batch
                .objects
                .iter()
                .enumerate()
                .find(|(_, pending)| pending.object.caller_object_id == caller_object_id)
                .map(|(index, pending)| (index, (batch.batch_id, pending)))
        }) {
            let (batch_id, pending) = pending;
            let (label, recipients) = crate::pool_write::requested_copy_identity(&representation);
            if pending.checkpoint_projection().is_none_or(|p| {
                p.instance.representation != label || p.instance.recipient_epoch_ids != recipients
            }) {
                source.remove_completed_path();
                let _ = reply.send(Err(status_from_selected_write_error(
                    &selected,
                    crate::PoolWriteError::CallerObjectIdRepresentationConflict {
                        pool_id: pool_cfg.id.clone(),
                        caller_object_id,
                        existing_representations: pending
                            .checkpoint_projection()
                            .map(|p| {
                                vec![format!(
                                    "{} {:?}",
                                    p.instance.representation, p.instance.recipient_epoch_ids
                                )]
                            })
                            .unwrap_or_default(),
                        requested_representation: label,
                        requested_recipient_epoch_ids: recipients,
                    },
                )));
                return;
            }

            let pending_archive_path =
                if pending.input_kind() == crate::WriteObjectInputKind::LogicalFile {
                    match pending
                        .checkpoint_projection()
                        .map(|projection| projection.files.as_slice())
                    {
                        Some([file]) => Some(file.path.as_str()),
                        _ => {
                            source.remove_completed_path();
                            let _ = reply.send(Err(Status::internal(
                                "pending logical-file replay has an invalid member-path projection",
                            )));
                            return;
                        }
                    }
                } else {
                    None
                };
            let requested_hash = source.content_sha256();
            source.remove_completed_path();
            match requested_hash {
                Ok(hash) => match validate_provisional_replay_guards(
                    &caller_object_id,
                    pending.input_kind(),
                    pending_archive_path,
                    pending.object.object_id,
                    pending.object.content_sha256,
                    input_kind,
                    &archive_path,
                    expected_object_id,
                    expected_content_sha256,
                    hash,
                ) {
                    Ok(()) => {
                        let provisional_ordinal = provisional_index as u64 + 1;
                        let record = pending
                            .object
                            .to_written_proto(batch_id, provisional_ordinal);
                        let native_record = pending.object.clone();
                        let _ = reply.send(Ok(AppendFinishOutcome {
                            native_record,
                            durable_receipt: self.append_receipt(&record),
                            record,
                            replay: true,
                        }));
                    }
                    Err(status) => {
                        let _ = reply.send(Err(status));
                    }
                },
                Err(err) => {
                    let _ = reply.send(Err(status_from_selected_write_error(&selected, err)));
                }
            }
            return;
        }
        let request = WriteObjectToPoolRequest {
            pool_id: pool_cfg.id.clone(),
            source,
            archive_path,
            caller_object_id,
            expected_content_sha256,
            expected_object_id,
            representation,
            input_kind,
        };
        if let Some(fault) = cfg.mounted().and_then(|m| m.direct_replay_fault.as_ref()) {
            if let Err(error) = fault.require_object(self.tape_uuid, &request.caller_object_id) {
                request.source.remove_completed_path();
                let _ = reply.send(Err(status_from_selected_write_error(
                    &selected,
                    PoolWriteError::InvalidInput(error),
                )));
                return;
            }
        }
        let mut write_admission = match cfg.write_admissions.reserve(
            pool_cfg.id.as_str(),
            request.caller_object_id.as_str(),
            request.expected_object_id,
        ) {
            Ok(reservation) => Some(reservation),
            Err(status) => {
                request.source.remove_completed_path();
                let _ = reply.send(Err(status));
                return;
            }
        };
        let append_started = Instant::now();
        let mut parity_raw_write_attempted = false;
        let mounted_dispatches = self
            .cfg
            .mounted()
            .map(|_| self.drive.media_write_dispatch_count());
        let result = match crate::pool_write::maybe_replay_pool_write(
            self.index, &pool_cfg, &request,
        ) {
            Ok(Some(result)) => Ok(result),
            Ok(None) => {
                if let Some(parity_session) = self.parity_session.as_mut() {
                    let mut raw = DriveHandleRawSink::new(self.drive);
                    match self.checkpoint_lease.structural_mut() {
                            Some(parity_journal) => {
                                crate::pool_write::write_batched_parity_to_selected_tape_after_replay_check(
                                    self.index,
                                    &mut raw,
                                    parity_journal,
                                    &mut parity_session.sink_state,
                                    &pool_cfg,
                                    request,
                                    selected.clone(),
                                    &cfg.io_memory,
                                    &mut parity_raw_write_attempted,
                                    Some(&self.tail),
                                    live_write_counter,
                                )
                            }
                            None => Err(PoolWriteError::InvalidInput(
                                "active parity session has no append journal".to_string(),
                            )),
                        }
                } else {
                    let mut sink = DriveHandleSink(self.drive);
                    if let Some(append) = self.next_batched_append.clone() {
                        self.next_batched_append = Some(append.clone());
                        crate::pool_write::write_batched_to_selected_tape_after_replay_check(
                            self.index,
                            &super::terminal_types::TerminalConfig::terminal_config(cfg),
                            &mut sink,
                            &pool_cfg,
                            request,
                            selected.clone(),
                            live_write_counter,
                            append,
                            Some(&self.tail),
                        )
                    } else {
                        Err(PoolWriteError::InvalidInput(
                            "checkpoint append context is unavailable".to_string(),
                        ))
                    }
                }
            }
            Err(err) => Err(err),
        };
        let append_elapsed = append_started.elapsed();
        if let Some(path) = cleanup_path {
            let _ = std::fs::remove_file(path);
        }
        match result {
            Ok(result) => {
                let feed_wait = stream_control
                    .as_ref()
                    .map_or(result.transfer_feed_wait, |control| control.feed_wait());
                let native_record = result.object.clone();
                let logical_size = result.object.logical_size_bytes;
                let replay = result.is_replay();
                self.append_commit_diagnostics
                    .accumulate(result.append_commit_diagnostics());
                let response_record = if !replay {
                    if let Some(previous) = self.next_batched_append.as_ref() {
                        let next_context =
                            match crate::pool_write::next_batched_append_context(previous, &result)
                            {
                                Ok(context) => context,
                                Err(err) => {
                                    self.append_gate.record_failure();
                                    self.end_reason =
                                        remanence_state::tape_log::SessionEndReason::FailedAppend;
                                    self.begin_closing_work();
                                    let _ = reply.send(Err(status_from_selected_write_error(
                                        &selected, err,
                                    )));
                                    return;
                                }
                            };
                        self.next_batched_append = Some(next_context);
                    }
                    let new_batch = self.pending_batch.is_none();
                    let batch = self.pending_batch.get_or_insert_with(|| {
                        PendingCheckpointBatch::new(StdDuration::from_secs(
                            cfg.checkpoint_max_age_seconds,
                        ))
                    });
                    let provisional_ordinal = batch.objects.len() as u64 + 1;
                    let written = result
                        .object
                        .to_written_proto(batch.batch_id, provisional_ordinal);
                    let object_id = result.object.object_id;
                    let batch_id = batch.batch_id;
                    batch.push(
                        logical_size,
                        result,
                        write_admission
                            .take()
                            .expect("new tape write retains its admission through checkpoint"),
                    );
                    batch.early_warning |= self.tail.write_warning();
                    let timer_arm_failed = if new_batch {
                        match arm_checkpoint_timer(
                            &mut self.timers,
                            self.actor_tx.clone(),
                            session_id,
                            batch_id,
                            StdDuration::from_secs(cfg.checkpoint_max_age_seconds),
                        ) {
                            Ok(()) => false,
                            Err(err) => {
                                tracing::error!(
                                    session_id = %session_id,
                                    batch_id = %batch_id,
                                    error = %err,
                                    "checkpoint timer could not start; forcing an immediate barrier"
                                );
                                true
                            }
                        }
                    } else {
                        false
                    };
                    if timer_arm_failed || batch.should_checkpoint(cfg) {
                        let outcome = perform_checkpoint_barrier(
                            self.index,
                            self.drive,
                            &mut self.checkpoint_lease,
                            tape_uuid,
                            &mut self.checkpoint_ordinal,
                            &mut self.tape_committed_object_count,
                            batch,
                            self.parity_session.as_mut(),
                            &selected,
                            &pool_cfg,
                            cfg,
                        );
                        match outcome {
                            Ok(outcome) => {
                                self.retain_checkpoint_outcome(&outcome);
                                if let Some(previous) = self.next_batched_append.as_ref() {
                                    let checkpoint_context = match crate::pool_write::batched_append_context_after_checkpoint(
                                        previous,
                                        &outcome.checkpoint_record,
                                    ) {
                                        Ok(context) => context,
                                        Err(err) => {
                                            self.append_gate.record_failure();
                                            self.end_reason = remanence_state::tape_log::SessionEndReason::FailedAppend;
                                            self.begin_closing_work();
                                            self.pending_batch = None;
                                            tracing::warn!(%err, "durable append; next context unavailable");
                                            let record = outcome.committed_objects.iter().find(|r| r.object_id == object_id).cloned().expect("durable append receipt");
                                            let _ = reply.send(Ok(AppendFinishOutcome {
                                                native_record,
                                                durable_receipt: self.append_receipt(&record), record, replay,
                                            }));
                                            return;
                                        }
                                    };
                                    self.next_batched_append = Some(checkpoint_context);
                                }
                                let committed = outcome
                                    .committed_objects
                                    .iter()
                                    .find(|record| record.object_id == object_id)
                                    .cloned()
                                    .expect("threshold checkpoint returns current object");
                                self.pending_batch = None;
                                committed
                            }
                            Err(mut failure) => {
                                let durable = failure.durable_outcome.take();
                                let quarantine_identities = failure.requires_identity_quarantine();
                                let status = failure.status;
                                self.append_gate.record_failure();
                                self.end_reason =
                                    remanence_state::tape_log::SessionEndReason::FailedAppend;
                                self.begin_closing_work();
                                if quarantine_identities {
                                    self.pending_batch
                                        .as_mut()
                                        .expect("checkpoint failure retains its pending batch")
                                        .quarantine_write_admissions_until_restart();
                                }
                                self.pending_batch = None;
                                if let Some(outcome) = durable {
                                    self.retain_checkpoint_outcome(&outcome);
                                    let record = outcome
                                        .committed_objects
                                        .iter()
                                        .find(|r| r.object_id == object_id)
                                        .cloned()
                                        .expect("durable threshold checkpoint includes append");
                                    let _ = reply.send(Ok(AppendFinishOutcome {
                                        native_record,
                                        durable_receipt: self.append_receipt(&record),
                                        record,
                                        replay,
                                    }));
                                } else {
                                    let _ = reply.send(Err(status));
                                }
                                return;
                            }
                        }
                    } else {
                        written
                    }
                } else {
                    if !replay {
                        self.objects_committed = self.objects_committed.saturating_add(1);
                        self.bytes_committed = self.bytes_committed.saturating_add(logical_size);
                        self.last_checkpoint_at_utc =
                            Some(now_rfc3339().unwrap_or_else(|_| opened_at_utc.clone()));
                    }
                    result.object.to_proto()
                };
                tracing::info!(
                    target: "remanence_write_diag",
                    phase = "drive_append_total",
                    staging_mode,
                    staging_reason,
                    prefill_lead_bytes = stream_control.as_ref().map_or(0, |control| control.prefill_lead_bytes()),
                    open_path = "full",
                    session_id = %session_id,
                    tape_uuid = %Uuid::from_bytes(tape_uuid),
                    object_id = %Uuid::from_slice(&response_record.object_id).unwrap_or(Uuid::nil()),
                    caller_object_id = %current_caller_object_id,
                    feed_wait_ms = crate::diagnostics::duration_ms(feed_wait),
                    feed_wait_measure = if stream_control.is_some() { "ring_consumer_wait" } else { "between_write_calls" },
                    payload_bytes = source_size,
                    block_size_bytes = selected.block_size,
                    replay,
                    elapsed_ms = crate::diagnostics::duration_ms(append_elapsed),
                    throughput_mib_s = if replay {
                        0.0
                    } else {
                        crate::diagnostics::mib_per_s(logical_size, append_elapsed)
                    },
                    "remanence_write_diag",
                );
                if replay {
                    retain_committed_receipt(&mut self.committed_receipts, &response_record);
                }
                let _ = reply.send(Ok(AppendFinishOutcome {
                    native_record,
                    durable_receipt: self.append_receipt(&response_record),
                    record: response_record,
                    replay,
                }));
            }
            Err(err) => {
                let terminal_trigger = match &err {
                    PoolWriteError::TerminalCloseRequired { .. } => {
                        Some(remanence_state::TerminalFinalizationTrigger::NoPendingObjectFits)
                    }
                    _ => None,
                };
                if let Some(terminal_trigger) =
                    terminal_trigger.filter(|_| self.pending_batch.is_none())
                {
                    let original_error = err.to_string();
                    let terminal_reason = match terminal_trigger {
                        remanence_state::TerminalFinalizationTrigger::NoPendingObjectFits => {
                            "whole-Object terminal-capacity rollover"
                        }
                        _ => "automatic terminal finalization",
                    };
                    if self.durable_checkpoint_records.is_empty() {
                        let status = Status::resource_exhausted(format!(
                            "{terminal_reason} rejected the Object on a fresh tape; no Object was written and the tape may accept a smaller object: {original_error}"
                        ));
                        let _ = reply.send(Err(status));
                        return;
                    }
                    let spec =
                        TerminalFinalizeSpec::automatic(&selected, &pool_cfg, terminal_trigger);
                    let previous = self
                        .durable_checkpoint_records
                        .last()
                        .expect("rollover checkpoint")
                        .clone();
                    let result = self
                        .checkpoint_lease
                        .with_structural(|checkpoint, rows| {
                            super::terminal_finalize::decide_live_finalization(
                                self.index,
                                self.drive,
                                checkpoint,
                                &previous,
                                &spec,
                                &selected,
                                self.parity_session.as_mut(),
                                rows,
                            )
                        })
                        .map_err(status_from_state_error)
                        .and_then(|result| result);
                    match result {
                        Ok(()) => {
                            self.append_gate.record_sealed();
                            self.begin_closing_work();
                            let _ = reply.send(Err(Status::resource_exhausted(format!(
                                "{terminal_reason} was reached before Object tape motion; terminal finalization is decided, reopen against the pool to roll placement: {original_error}"))));
                        }
                        Err(error) => {
                            self.append_gate.record_failure();
                            self.end_reason =
                                remanence_state::tape_log::SessionEndReason::FailedAppend;
                            self.begin_closing_work();
                            let _ = reply.send(Err(error));
                        }
                    }
                    return;
                }
                let tape_started = if let Some(before) = mounted_dispatches {
                    // Host-only mounted refusals must not create an abandonment
                    // delimiter or fence. The direct path used this same boundary.
                    self.drive.media_write_dispatch_count() != before
                } else if self.parity_session.is_some() {
                    parity_raw_write_attempted
                } else {
                    // This one typed refusal is proved to precede every object
                    // WRITE. Other library nonparity errors retain the fallback.
                    !matches!(err, PoolWriteError::AdmissionContentMismatch { .. })
                        && stream_control
                            .as_ref()
                            .map(|control| control.tape_started())
                            .unwrap_or(true)
                };
                if tape_started {
                    self.append_gate.record_failure();
                    self.end_reason = remanence_state::tape_log::SessionEndReason::FailedAppend;
                    self.begin_closing_work();
                }
                let original_error = err.to_string();
                let mut status = status_from_selected_write_error(&selected, err);
                let typed_status = status.clone();
                if tape_started {
                    let mut mounted_failure = None;
                    if let Some(before) = mounted_dispatches {
                        let classified =
                            super::checkpoint::write_failure_outcome(self.drive, before, None);
                        mounted_failure = Some(classified);
                    }
                    let failed_batch = self.pending_batch.take();
                    if let Some(batch) = failed_batch.as_ref() {
                        status = Status::unavailable(format!(
                            "checkpoint batch {} failed while appending {}; re-send all {} prior WRITTEN objects and the current object: {original_error}",
                            batch.batch_id,
                            current_caller_object_id,
                            batch.objects.len(),
                        ));
                    }
                    if let Some(classified) = mounted_failure {
                        self.pending_mounted_append_failure = Some(PendingMountedAppendFailure {
                            classified,
                            original_error: original_error.clone(),
                            caller_object_id: current_caller_object_id.clone(),
                            batch: failed_batch,
                            typed_status: typed_status.clone(),
                            status: status.clone(),
                            reply: None,
                        });
                    }
                    self.end_reason = if self.tail.drive_failed() {
                        remanence_state::tape_log::SessionEndReason::DriveError
                    } else if stream_control
                        .as_ref()
                        .and_then(|c| c.failure_message())
                        .is_some_and(|m| m.contains("AppendIngressDeadline"))
                    {
                        remanence_state::tape_log::SessionEndReason::ClientStall
                    } else if stream_control
                        .as_ref()
                        .and_then(|c| c.failure_message())
                        .is_some_and(|m| {
                            m.contains("client disconnected during append")
                                || m.contains("append stream failed:")
                                || m.contains("append stream must end with Finish")
                        })
                    {
                        remanence_state::tape_log::SessionEndReason::ClientDisconnected
                    } else {
                        remanence_state::tape_log::SessionEndReason::FailedAppend
                    };
                }
                tracing::info!(
                    target: "remanence_write_diag",
                    phase = "drive_append_total",
                    staging_mode,
                    staging_reason,
                    prefill_lead_bytes = stream_control.as_ref().map_or(0, |control| control.prefill_lead_bytes()),
                    open_path = "full",
                    session_id = %session_id,
                    tape_uuid = %Uuid::from_bytes(tape_uuid),
                    payload_bytes = source_size,
                    block_size_bytes = selected.block_size,
                    caller_object_id = %current_caller_object_id,
                    feed_wait_ms = stream_control.as_ref().map(|control| crate::diagnostics::duration_ms(control.feed_wait())),
                    feed_wait_measure = if stream_control.is_some() { "ring_consumer_wait" } else { "unavailable" },
                    status = "error",
                    error = %status,
                    elapsed_ms = crate::diagnostics::duration_ms(append_elapsed),
                    throughput_mib_s = crate::diagnostics::mib_per_s(source_size, append_elapsed),
                    "remanence_write_diag",
                );
                record_session_snapshot(
                    self.index,
                    cfg,
                    self.drive,
                    drive_uuid.clone(),
                    session_id,
                    tape_uuid,
                    "append-failure",
                    self.snapshot_misses,
                );
                let _ = reply.send(Err(super::ActorFailure::preserve(&typed_status, status)));
            }
        }
    }

    /// Commit the pending checkpoint batch, preserving timer-trigger behavior.
    fn handle_checkpoint(&mut self, command: DriveCommand) {
        let DriveCommand::Checkpoint {
            session_id: requested,
            trigger,
            expected_batch_id,
            reply,
        } = command
        else {
            unreachable!("checkpoint handler received another drive command");
        };
        let bay = self.bay;
        let cfg = self.cfg;
        let pool_cfg = self.pool_cfg.clone();
        let selected = self.selected.clone();
        let target_kind = self.target_kind;
        let session_id = self.session_id;
        let tape_uuid = self.tape_uuid;
        let opened_at_utc = self.opened_at_utc.clone();
        if requested != session_id {
            if let Some(reply) = reply {
                let _ = reply.send(Err(Status::not_found("write session not found")));
            }
            return;
        }
        let Some(batch) = self.pending_batch.as_ref() else {
            if let Some(reply) = reply {
                let session = session_proto(WriteSessionProtoInput {
                    session_id,
                    tape_uuid: &tape_uuid,
                    target_kind,
                    state: pb::write_session::State::WriteSessionStateCheckpointed,
                    objects_committed: self.objects_committed,
                    bytes_committed: self.bytes_committed,
                    opened_at_utc: opened_at_utc.as_str(),
                    last_checkpoint_at_utc: self.last_checkpoint_at_utc.as_deref(),
                    drive_element_address: cfg.wire_bay(bay),
                    pending_batch: None,
                });
                send_checkpoint_actor_reply(reply, session, &mut self.committed_receipts, trigger);
            }
            return;
        };
        // A failed audit blocks another durability barrier, but already-committed
        // receipts above remain claimable without any device or journal writes.
        if let Err(error) = self.cfg.mounted_audit_ready() {
            if let Some(reply) = reply {
                let _ = reply.send(Err(error));
            }
            return;
        }
        if expected_batch_id.is_some_and(|expected| expected != batch.batch_id) {
            return;
        }
        let timer_batch_id = batch.batch_id;
        if trigger == CheckpointTrigger::Timer
            && Instant::now() > batch.deadline + StdDuration::from_secs(1)
        {
            tracing::warn!(
                session_id = %session_id,
                batch_id = %batch.batch_id,
                cause = "deadline_overrun",
                deadline_overrun_seconds = Instant::now()
                    .saturating_duration_since(batch.deadline)
                    .as_secs(),
                "{CHECKPOINT_BARRIER_ALARM_UNRECORDED}"
            );
            record_barrier_alarm_unrecorded(cfg, tape_uuid);
        }
        match perform_checkpoint_barrier(
            self.index,
            self.drive,
            &mut self.checkpoint_lease,
            tape_uuid,
            &mut self.checkpoint_ordinal,
            &mut self.tape_committed_object_count,
            batch,
            self.parity_session.as_mut(),
            &selected,
            &pool_cfg,
            cfg,
        ) {
            Ok(outcome) => {
                self.retain_checkpoint_outcome(&outcome);
                if let Some(previous) = self.next_batched_append.as_ref() {
                    let checkpoint_context =
                        match crate::pool_write::batched_append_context_after_checkpoint(
                            previous,
                            &outcome.checkpoint_record,
                        ) {
                            Ok(context) => context,
                            Err(err) => {
                                self.append_gate.record_failure();
                                self.end_reason =
                                    remanence_state::tape_log::SessionEndReason::FailedAppend;
                                self.begin_closing_work();
                                self.pending_batch = None;
                                let status = status_from_selected_write_error(&selected, err);
                                if let Some(reply) = reply {
                                    let session = session_proto(WriteSessionProtoInput {
                                        session_id,
                                        tape_uuid: &tape_uuid,
                                        target_kind,
                                        state:
                                            pb::write_session::State::WriteSessionStateCheckpointed,
                                        objects_committed: self.objects_committed,
                                        bytes_committed: self.bytes_committed,
                                        opened_at_utc: &opened_at_utc,
                                        last_checkpoint_at_utc: self
                                            .last_checkpoint_at_utc
                                            .as_deref(),
                                        drive_element_address: cfg.wire_bay(bay),
                                        pending_batch: None,
                                    });
                                    send_checkpoint_actor_reply(
                                        reply,
                                        session,
                                        &mut self.committed_receipts,
                                        trigger,
                                    );
                                }
                                tracing::error!(session_id = %session_id, error = %status, "checkpoint committed but next append context failed");
                                return;
                            }
                        };
                    self.next_batched_append = Some(checkpoint_context);
                }
                self.pending_batch = None;
                if trigger == CheckpointTrigger::Timer {
                    self.timer_checkpoint_waiting = Some(timer_batch_id);
                    if let Err(err) = arm_checkpoint_idle_close(
                        &mut self.timers,
                        self.actor_tx.clone(),
                        session_id,
                        timer_batch_id,
                        StdDuration::from_secs(cfg.session_idle_seconds),
                    ) {
                        tracing::error!(
                            session_id = %session_id,
                            batch_id = %timer_batch_id,
                            cause = "idle_close_timer",
                            error = %err,
                            "{CHECKPOINT_BARRIER_ALARM_UNRECORDED}"
                        );
                        record_barrier_alarm_unrecorded(cfg, tape_uuid);
                    }
                }
                let session = session_proto(WriteSessionProtoInput {
                    session_id,
                    tape_uuid: &tape_uuid,
                    target_kind,
                    state: pb::write_session::State::WriteSessionStateCheckpointed,
                    objects_committed: self.objects_committed,
                    bytes_committed: self.bytes_committed,
                    opened_at_utc: opened_at_utc.as_str(),
                    last_checkpoint_at_utc: self.last_checkpoint_at_utc.as_deref(),
                    drive_element_address: cfg.wire_bay(bay),
                    pending_batch: None,
                });
                if let Some(reply) = reply {
                    send_checkpoint_actor_reply(
                        reply,
                        session,
                        &mut self.committed_receipts,
                        trigger,
                    );
                }
            }
            Err(mut failure) => {
                if let Err(error) = self.checkpoint_lease.cancel_staged_report() {
                    tracing::warn!(%error, "provisional tape-log rollback failed; abandonment remains fenced");
                }
                let quarantine_identities = failure.requires_identity_quarantine();
                let durable = failure.durable_outcome.is_some();
                if durable {
                    if let Some(outcome) = failure.durable_outcome.take() {
                        self.retain_checkpoint_outcome(&outcome);
                    }
                    tracing::warn!(error = %failure.status, session_id = %self.session_id,
                        "checkpoint durable; retaining receipts despite host failure");
                }
                let status = failure.status;
                self.append_gate.record_failure();
                self.end_reason = remanence_state::tape_log::SessionEndReason::FailedAppend;
                self.begin_closing_work();
                if quarantine_identities {
                    self.pending_batch
                        .as_mut()
                        .expect("checkpoint failure retains its pending batch")
                        .quarantine_write_admissions_until_restart();
                }
                self.pending_batch = None;
                if let Some(reply) = reply {
                    if durable {
                        let session = session_proto(WriteSessionProtoInput {
                            session_id,
                            tape_uuid: &tape_uuid,
                            target_kind,
                            state: pb::write_session::State::WriteSessionStateCheckpointed,
                            objects_committed: self.objects_committed,
                            bytes_committed: self.bytes_committed,
                            opened_at_utc: &opened_at_utc,
                            last_checkpoint_at_utc: self.last_checkpoint_at_utc.as_deref(),
                            drive_element_address: cfg.wire_bay(bay),
                            pending_batch: None,
                        });
                        send_checkpoint_actor_reply(
                            reply,
                            session,
                            &mut self.committed_receipts,
                            trigger,
                        );
                    } else {
                        let _ = reply.send(Err(status));
                    }
                } else {
                    tracing::error!(
                        session_id = %session_id,
                        batch_id = %timer_batch_id,
                        error = %status,
                        "timer-fired checkpoint barrier failed"
                    );
                }
            }
        }
    }

    /// Close an idle session only when the timer still names its latest batch.
    fn handle_timer_idle_close(&mut self, command: DriveCommand) -> bool {
        let DriveCommand::TimerIdleClose {
            session_id: requested,
            checkpoint_batch_id,
        } = command
        else {
            unreachable!("idle-close handler received another drive command");
        };
        let bay = self.bay;
        let cfg = self.cfg;
        let target_kind = self.target_kind;
        let drive_uuid = self.drive_uuid.clone();
        let session_id = self.session_id;
        let tape_uuid = self.tape_uuid;
        let opened_at_utc = self.opened_at_utc.clone();
        if requested != session_id
            || self.timer_checkpoint_waiting != Some(checkpoint_batch_id)
            || self.pending_batch.is_some()
        {
            return false;
        }
        let result = close_write_actor(CloseWriteActorInput {
            index: self.index,
            cfg,
            drive: self.drive,
            drive_uuid: &drive_uuid,
            snapshot_misses: self.snapshot_misses,
            session_id,
            tape_uuid,
            target_kind,
            bay,
            objects_committed: self.objects_committed,
            bytes_committed: self.bytes_committed,
            opened_at_utc: opened_at_utc.as_str(),
            last_checkpoint_at_utc: self.last_checkpoint_at_utc.as_deref(),
            state: pb::write_session::State::WriteSessionStateClosed,
            append_commit_diagnostics: self.append_commit_diagnostics,
            checkpointed_objects: &self.committed_receipts,
        });
        if let Err(err) = result {
            tracing::error!(session_id = %session_id, error = %err, "idle checkpoint close failed");
            return false;
        }
        self.end_reason = remanence_state::tape_log::SessionEndReason::ClientStall;
        true
    }

    /// Flush any pending batch and perform a normal session close.
    fn handle_close(&mut self, command: DriveCommand) -> bool {
        let DriveCommand::Close {
            session_id: requested,
            reply,
        } = command
        else {
            unreachable!("close handler received another drive command");
        };
        if let Err(error) = self.cfg.mounted_audit_ready() {
            let _ = reply.send(Err(error));
            return false;
        }
        let bay = self.bay;
        let cfg = self.cfg;
        let pool_cfg = self.pool_cfg.clone();
        let selected = self.selected.clone();
        let target_kind = self.target_kind;
        let drive_uuid = self.drive_uuid.clone();
        let session_id = self.session_id;
        let tape_uuid = self.tape_uuid;
        let opened_at_utc = self.opened_at_utc.clone();
        if requested != session_id {
            let _ = reply.send(Err(Status::not_found("write session not found")));
            return false;
        }
        if let Some(batch) = self.pending_batch.as_ref() {
            match perform_checkpoint_barrier(
                self.index,
                self.drive,
                &mut self.checkpoint_lease,
                tape_uuid,
                &mut self.checkpoint_ordinal,
                &mut self.tape_committed_object_count,
                batch,
                self.parity_session.as_mut(),
                &selected,
                &pool_cfg,
                cfg,
            ) {
                Ok(outcome) => {
                    self.retain_checkpoint_outcome(&outcome);
                    self.pending_batch = None;
                }
                Err(mut failure) => {
                    let quarantine_identities = failure.requires_identity_quarantine();
                    if let Some(outcome) = failure.durable_outcome.take() {
                        self.retain_checkpoint_outcome(&outcome);
                        tracing::warn!(error = %failure.status, session_id = %self.session_id,
                            "final commit durable; returning receipts despite host failure");
                    }
                    let durable = failure.journal_durable && !failure.authority_uncertain;
                    let status = failure.status;
                    self.append_gate.record_failure();
                    self.end_reason = remanence_state::tape_log::SessionEndReason::FailedAppend;
                    self.begin_closing_work();
                    if quarantine_identities {
                        self.pending_batch
                            .as_mut()
                            .expect("checkpoint failure retains its pending batch")
                            .quarantine_write_admissions_until_restart();
                    }
                    self.pending_batch = None;
                    if !durable {
                        let _ = reply.send(Err(status));
                        return false;
                    }
                }
            }
        }
        let result = close_write_actor(CloseWriteActorInput {
            index: self.index,
            cfg,
            drive: self.drive,
            drive_uuid: &drive_uuid,
            snapshot_misses: self.snapshot_misses,
            session_id,
            tape_uuid,
            target_kind,
            bay,
            objects_committed: self.objects_committed,
            bytes_committed: self.bytes_committed,
            opened_at_utc: opened_at_utc.as_str(),
            last_checkpoint_at_utc: self.last_checkpoint_at_utc.as_deref(),
            state: pb::write_session::State::WriteSessionStateClosed,
            append_commit_diagnostics: self.append_commit_diagnostics,
            checkpointed_objects: &self.committed_receipts,
        });
        match result {
            Ok(result) => {
                if !self.append_gate.poisoned {
                    self.end_reason = remanence_state::tape_log::SessionEndReason::CleanClose;
                }
                self.deferred_close_reply = Some((reply, result));
                true
            }
            Err(err) => {
                let _ = reply.send(Err(err));
                false
            }
        }
    }

    /// Close the actor in the aborted state without committing new work.
    fn handle_abort(&mut self, command: DriveCommand) -> bool {
        let DriveCommand::Abort {
            session_id: requested,
            reason,
            reply,
        } = command
        else {
            unreachable!("abort handler received another drive command");
        };
        let bay = self.bay;
        let cfg = self.cfg;
        let target_kind = self.target_kind;
        let drive_uuid = self.drive_uuid.clone();
        let session_id = self.session_id;
        let tape_uuid = self.tape_uuid;
        let opened_at_utc = self.opened_at_utc.clone();
        if requested != session_id {
            let _ = reply.send(Err(Status::not_found("write session not found")));
            return false;
        }
        let end_reason = if reason
            .as_deref()
            .is_some_and(|r| r.starts_with("AppendIngressDeadline:"))
        {
            remanence_state::tape_log::SessionEndReason::ClientStall
        } else {
            remanence_state::tape_log::SessionEndReason::Abort
        };
        self.abort_reason = reason;
        self.pending_batch = None;
        let result = close_write_actor(CloseWriteActorInput {
            index: self.index,
            cfg,
            drive: self.drive,
            drive_uuid: &drive_uuid,
            snapshot_misses: self.snapshot_misses,
            session_id,
            tape_uuid,
            target_kind,
            bay,
            objects_committed: self.objects_committed,
            bytes_committed: self.bytes_committed,
            opened_at_utc: opened_at_utc.as_str(),
            last_checkpoint_at_utc: self.last_checkpoint_at_utc.as_deref(),
            state: pb::write_session::State::WriteSessionStateAborted,
            append_commit_diagnostics: self.append_commit_diagnostics,
            checkpointed_objects: &self.committed_receipts,
        });
        match result {
            Ok(result) => {
                self.end_reason = end_reason;
                self.deferred_close_reply = Some((reply, result));
                true
            }
            Err(err) => {
                let _ = reply.send(Err(err));
                false
            }
        }
    }

    /// Report the current write-session projection without mutating it.
    fn handle_get(&mut self, command: DriveCommand) {
        let DriveCommand::Get {
            session_id: requested,
            reply,
        } = command
        else {
            unreachable!("get handler received another drive command");
        };
        let bay = self.bay;
        let target_kind = self.target_kind;
        let session_id = self.session_id;
        let tape_uuid = self.tape_uuid;
        let opened_at_utc = self.opened_at_utc.clone();
        let status = if requested == session_id {
            Ok(session_proto(WriteSessionProtoInput {
                session_id,
                tape_uuid: &tape_uuid,
                target_kind,
                state: if self.pending_batch.is_none() && self.last_checkpoint_at_utc.is_some() {
                    pb::write_session::State::WriteSessionStateCheckpointed
                } else {
                    pb::write_session::State::WriteSessionStateOpen
                },
                objects_committed: self.objects_committed,
                bytes_committed: self.bytes_committed,
                opened_at_utc: opened_at_utc.as_str(),
                last_checkpoint_at_utc: self.last_checkpoint_at_utc.as_deref(),
                drive_element_address: self.cfg.wire_bay(bay),
                pending_batch: self.pending_batch.as_ref(),
            }))
        } else {
            Err(Status::not_found("write session not found"))
        };
        let _ = reply.send(status);
    }
}

/// Publish open refusals after later-declared journal leases leave scope.
struct OpenWriteReply {
    sender: Option<oneshot::Sender<Result<pb::WriteSession, Status>>>,
    refusal: Option<Status>,
}

impl OpenWriteReply {
    fn send(&mut self, result: Result<pb::WriteSession, Status>) -> Result<(), ()> {
        match result {
            Err(error) => {
                self.refusal = Some(error);
                Ok(())
            }
            Ok(session) => self
                .sender
                .take()
                .expect("open reply sender")
                .send(Ok(session))
                .map_err(|_| ()),
        }
    }
}

impl Drop for OpenWriteReply {
    fn drop(&mut self) {
        if let (Some(sender), Some(error)) = (self.sender.take(), self.refusal.take()) {
            let _ = sender.send(Err(error));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_drive_open_write(
    bay: u16,
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    actor_tx: mpsc::Sender<DriveCommand>,
    rx: &mut mpsc::Receiver<DriveCommand>,
    drive: &mut DriveHandle,
    snapshot_misses: &mut u32,
    admission_work: Option<crate::drive_pool::ClosingGuard>,
    request: OpenWriteActorRequest,
) -> Option<super::actor_runtime::MountedFinish> {
    let _outcome_context =
        drive.scoped_outcome_context(remanence_library::outcome::OperationContext {
            phase: remanence_library::outcome::Phase::Append,
            region: remanence_library::outcome::Region::Unknown,
            mounted: cfg.mounted().is_some(),
            ..Default::default()
        });
    // Direct session fixtures use this entry without the actor dispatch loop.
    // Both entries bind the same shared cutoff; setting it is idempotent.
    drive.set_command_deadline(cfg.lifecycle.as_ref().map(|l| l.shutdown_deadline.clone()));
    let OpenWriteActorRequest {
        actor,
        pool_cfg,
        selected,
        target_kind,
        needs_drive_load,
        library_serial,
        barcode,
        source_slot,
        drive_uuid,
        drive_serial,
        reply,
    } = request;
    if drive.drive().serial.trim().is_empty() {
        let _ = reply.send(Err(Status::failed_precondition(
            "The drive reports no serial number and cannot record archive writes.",
        )));
        return None;
    }
    // Declare before leases so refusal publication follows their release.
    let mut reply = OpenWriteReply {
        sender: Some(reply),
        refusal: None,
    };
    let actor_open_started = Instant::now();
    let session_id = Uuid::new_v4();
    if let (Some(lifecycle), Some(library_serial)) = (&cfg.lifecycle, &library_serial) {
        lifecycle.set_holder(
            &crate::drive_pool::DriveKey::new(library_serial, bay),
            drive_serial.as_deref(),
            "write session",
            session_id,
        );
    }
    let tape_uuid = selected.tape_uuid;
    let _session_span = tracing::warn_span!("write_session",
        session_id = %session_id, tape_uuid = %Uuid::from_bytes(tape_uuid))
    .entered();
    if let Err(status) = session_open_reject_tape_io_fences(
        index,
        &tape_uuid,
        barcode.as_deref(),
        "open write session",
        false,
    ) {
        let _ = reply.send(Err(status));
        return None;
    }

    let endpoint = cfg.endpoint(bay);
    match index.tape_io_is_fenced(Some(&tape_uuid), barcode.as_deref(), Some(&endpoint)) {
        Ok(false) => {}
        result => {
            let status = match result {
                Err(error) => status_from_state_error(error),
                _ => Status::failed_precondition("session blocked by active tape-I/O fence"),
            };
            let _ = reply.send(Err(status));
            return None;
        }
    }
    // Recovery authority must be complete and mutually consistent before any
    // load, rewind, locate, drive-mode change, or write preparation. Keep both
    // journal leases across the later media work so another writer cannot
    // change the validated prefix in between.
    let checkpoint_journal = match remanence_state::TapeAuthority::open(
        cfg.checkpoint_journal_dir.as_path(),
        tape_uuid,
        index.path(),
    ) {
        Ok(journal) => journal,
        Err(err) => {
            let _ = reply.send(Err(status_from_state_error(err)));
            return None;
        }
    };
    let pending_terminal_intent = match checkpoint_journal.pending_finalization() {
        Ok(intent) => intent,
        Err(err) => {
            let _ = reply.send(Err(status_from_state_error(err)));
            return None;
        }
    };
    if pending_terminal_intent
        .as_ref()
        .is_some_and(|intent| intent.manual.is_some())
    {
        let _ = reply.send(Err(Status::failed_precondition(format!(
            "tape {} has an operator-owned terminal finalization in progress; retry FinalizeTape with its original idempotency key",
            Uuid::from_bytes(tape_uuid)
        ))));
        return None;
    }
    let (mut checkpoint_lease, pending_terminal_intent) = if pending_terminal_intent.is_some() {
        let lease = match checkpoint_journal.acquire_exclusive_for_terminal_recovery() {
            Ok(lease) => lease,
            Err(err) => {
                let _ = reply.send(Err(status_from_state_error(err)));
                return None;
            }
        };
        let intent = match lease.pending_finalization() {
            Ok(intent) => intent,
            Err(err) => {
                let _ = reply.send(Err(status_from_state_error(err)));
                return None;
            }
        };
        (lease, intent)
    } else {
        let lease = match checkpoint_journal.acquire_exclusive() {
            Ok(lease) => lease,
            Err(err) => {
                let _ = reply.send(Err(status_from_state_error(err)));
                return None;
            }
        };
        (lease, None)
    };
    let mut durable_checkpoint_records =
        match project_checkpoint_authority_bounded(index, &checkpoint_lease) {
            Ok(records) => records,
            Err(err) => {
                let _ = reply.send(Err(status_from_state_error(err)));
                return None;
            }
        };
    if durable_checkpoint_records
        .last()
        .is_some_and(|record| record.sealed)
    {
        let _ = reply.send(Err(Status::failed_precondition(format!(
            "checkpoint authority records tape {} as terminal and sealed",
            Uuid::from_bytes(tape_uuid)
        ))));
        return None;
    }
    if pending_terminal_intent.is_none() {
        if let Err(err) = crate::pool_write::ensure_empty_checkpoint_matches_catalog_freshness(
            index,
            &selected,
            &durable_checkpoint_records,
        ) {
            let _ = reply.send(Err(status_from_selected_write_error(&selected, err)));
            return None;
        }
        if let Err(err) = crate::pool_write::ensure_selected_tape_accepts_session_write(
            index, &pool_cfg, &selected,
        ) {
            let _ = reply.send(Err(status_from_selected_write_error(&selected, err)));
            return None;
        }
    }

    // A cold open can know its memory obligation from host authority alone.
    // Each intersecting Object owns at least one ordinal, so this extent bound
    // is conservative without materializing any prefix or issuing drive commands.
    let mut preflight_rebuild_permit =
        if let remanence_parity::ParityConfig::Scheme(scheme) = &selected.parity_config {
            let extents = durable_checkpoint_records
                .last()
                .map_or(0, |last| (last.total - last.protected).min(last.next_file));
            match super::checkpoint::reserve_closeout_memory(
                cfg,
                scheme,
                selected.block_size,
                usize::try_from(extents).unwrap_or(usize::MAX),
                tape_uuid,
            ) {
                Ok(permit) => Some(permit),
                Err(status) => {
                    let _ = reply.send(Err(status));
                    return None;
                }
            }
        } else {
            None
        };

    if let Err(status) = if cfg.mounted().is_some() {
        cfg.mounted_ready(index, drive)
    } else {
        session_open_short_probe_or_load(
            index,
            drive,
            SessionOpenReadinessContext {
                action: "open write session",
                bay,
                library_serial: library_serial.as_deref().expect("library session"),
                barcode: barcode.as_deref(),
                source_slot,
                drive_serial: drive_serial.as_deref(),
                needs_drive_load,
                load_continues_move: needs_drive_load,
                lifecycle: cfg.lifecycle.as_ref(),
            },
        )
    } {
        let _ = reply.send(Err(status));
        return None;
    }

    if cfg.mounted().is_some() {
        if let Err(error) = super::mounted_commands::open_audit(index, cfg, session_id) {
            let _ = reply.send(Err(error));
            return None;
        }
        // Preserve the mounted session's readiness boundary after durable open
        // evidence, before consuming the caller's prepared source or writing media.
        if let Err(error) = cfg.mounted_ready(index, drive) {
            let _ = reply.send(Err(error));
            return None;
        }
    }
    let media_policy = if pending_terminal_intent.is_some() {
        WriteMediaPolicy::TerminalAppend
    } else {
        WriteMediaPolicy::RewritableObject
    };
    if let Err(status) = prepare_drive_for_write(
        drive,
        &tape_uuid,
        selected.block_size,
        session_id,
        media_policy,
    ) {
        let _ = reply.send(Err(status));
        return None;
    }
    // Load-time wrap-map harvest + fence install, one act (design
    // §6.5): only when this open freshly mounted the cartridge — a
    // session on an already-seated tape is the same load, and
    // re-issuing REOWP mid-load would return a snapshot a write may
    // already have invalidated. Runs after identity is proven (the
    // fence binds this tape_uuid) and before any media-modifying CDB
    // of the load can dispatch.
    if needs_drive_load {
        run_load_calibration_harvest(index, drive, cfg, &tape_uuid, barcode.as_deref());
    }
    let seal_due = durable_checkpoint_records
        .last()
        .and_then(|commit| commit.seal_due);
    if pending_terminal_intent.is_some() || seal_due.is_some() {
        if pending_terminal_intent
            .as_ref()
            .is_some_and(|intent| intent.manual.is_some())
        {
            let _ = reply.send(Err(Status::failed_precondition(format!(
                "tape {} has an operator-owned terminal finalization in progress; retry FinalizeTape with its original idempotency key",
                Uuid::from_bytes(tape_uuid)
            ))));
            return None;
        }
        let drive_config = match drive.read_config_resolving_worm() {
            Ok(config) => config,
            Err(error) => {
                let _ = reply.send(Err(Status::unavailable(format!(
                    "read automatic terminal-recovery drive config: {error}"
                ))));
                return None;
            }
        };
        if drive_config.write_protected {
            let _ = reply.send(Err(Status::failed_precondition(
                "tape is write-protected and automatic terminal recovery cannot continue",
            )));
            return None;
        }
        let rewritable = matches!(
            drive_config.worm,
            remanence_library::WormMediaState::NotWorm
        );
        let mut spec = if let Some(intent) = pending_terminal_intent.as_ref() {
            TerminalFinalizeSpec::resume(intent, selected.block_size, &pool_cfg)
        } else {
            let trigger = seal_due.expect("automatic recovery requires durable seal due");
            TerminalFinalizeSpec::automatic(&selected, &pool_cfg, trigger)
        };
        spec.actor = actor.clone();
        if let Some(intent) = pending_terminal_intent.as_ref() {
            if let Err(error) =
                index.project_terminal_finalization(TerminalFinalizationProjectionInput {
                    tape_uuid,
                    trigger: intent.trigger,
                    operation_id: None,
                    progress: intent.progress,
                    edition_digest: intent.edition_digest,
                    layout_digest: intent.layout.layout_digest,
                    outcome: if intent.recovery_required {
                        TerminalFinalizationOutcome::RecoveryRequired
                    } else {
                        TerminalFinalizationOutcome::InProgress
                    },
                    updated_at_utc: None,
                })
            {
                let _ = reply.send(Err(status_from_state_error(error)));
                return None;
            }
        }
        let Some(previous) = durable_checkpoint_records.last() else {
            let _ = reply.send(Err(Status::failed_precondition(
                "seal due has no checkpoint authority",
            )));
            return None;
        };
        let result = match &selected.parity_config {
            remanence_parity::ParityConfig::None => finalize_terminal_no_parity(
                index,
                cfg,
                drive,
                &mut checkpoint_lease,
                previous,
                pending_terminal_intent,
                &spec,
                &selected,
                None,
                rewritable,
            ),
            remanence_parity::ParityConfig::Scheme(_) => finalize_terminal_with_parity(
                index,
                cfg,
                drive,
                &mut checkpoint_lease,
                previous,
                pending_terminal_intent,
                &spec,
                &selected,
                None,
                rewritable,
                None,
                preflight_rebuild_permit.take(),
            ),
        };
        match result {
            Ok(result) if result.final_record.is_some() => {
                if cfg.mounted().is_some() {
                    if let Err(error) = super::mounted_commands::close_audit(index, cfg, session_id)
                    {
                        let _ = reply.send(Err(error));
                        return None;
                    }
                }
                let _ = reply.send(Err(Status::failed_precondition(format!(
                    "tape {} completes terminal finalization (the due automatic seal) during open recovery; retry OpenWriteSession against the pool to select another tape",
                    Uuid::from_bytes(tape_uuid)
                ))));
            }
            Ok(_) => {
                let _ = reply.send(Err(Status::unavailable(format!(
                    "tape {} still requires terminal recovery and cannot accept Objects",
                    Uuid::from_bytes(tape_uuid)
                ))));
            }
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
        return None;
    }
    tracing::info!(
        target: "remanence_write_diag",
        phase = "drive_open_actor",
        session_id = %session_id,
        tape_uuid = %Uuid::from_bytes(tape_uuid),
        needs_drive_load,
        block_size_bytes = selected.block_size,
        elapsed_ms = crate::diagnostics::duration_ms(actor_open_started.elapsed()),
        "remanence_write_diag",
    );

    let parity_authority = if pending_terminal_intent.is_none()
        && matches!(
            selected.parity_config,
            remanence_parity::ParityConfig::Scheme(_)
        ) {
        match validate_parity_actor_authority(&selected, &mut checkpoint_lease) {
            Ok(authority) => Some(authority),
            Err(status) => {
                let _ = reply.send(Err(status));
                return None;
            }
        }
    } else {
        None
    };

    let snapshot_before_open = match checkpoint_lease.freeze() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let _ = reply.send(Err(status_from_state_error(error)));
            return None;
        }
    };
    let closeout_progress = match crate::closeout_progress::CloseoutProgress::for_owner(
        &cfg.authority,
        tape_uuid,
        snapshot_before_open.tape_summary().closeout_due(),
    ) {
        Ok(progress) => progress,
        Err(status) => {
            let _ = reply.send(Err(status));
            return None;
        }
    };
    closeout_progress.bind(snapshot_before_open.tape_summary(), "rebuilt");
    closeout_progress.phase("rebuilding");
    let closeout_due = snapshot_before_open.tape_summary().closeout_due();
    if closeout_due {
        if let Some(permit) = &preflight_rebuild_permit {
            closeout_progress.reserved(permit.bytes());
        }
        if let Err(status) = closeout_progress.record(
            index,
            &cfg.authority,
            crate::closeout_progress::CloseoutEvent::Started,
            None,
        ) {
            let _ = reply.send(Err(status));
            return None;
        }
    }
    // Existing-tape reconstruction is read-only, reserved before drive work,
    // and precedes the suffix proof so a torn closeout can be compared exactly.
    let (mut parity_session, fresh_parity_authority) = if durable_checkpoint_records.is_empty() {
        (None, parity_authority)
    } else {
        let parity_session = if let Some(authority) = parity_authority {
            match open_parity_actor_session(
                index,
                drive,
                cfg,
                &selected,
                &durable_checkpoint_records,
                authority,
                &mut checkpoint_lease,
                preflight_rebuild_permit.take(),
            ) {
                Ok(session) => Some(session),
                Err(status) => {
                    if closeout_due {
                        let _ = closeout_progress.record(
                            index,
                            &cfg.authority,
                            crate::closeout_progress::CloseoutEvent::Failed,
                            Some(&status),
                        );
                    }
                    let _ = reply.send(Err(status));
                    return None;
                }
            }
        } else {
            None
        };
        (parity_session, None)
    };
    let mut prepared_closeout = if snapshot_before_open.tape_summary().closeout_due() {
        let Some(session) = parity_session.take() else {
            let _ = reply.send(Err(Status::failed_precondition(
                "catalog parity geometry disagrees with native closeout scheme",
            )));
            return None;
        };
        match super::checkpoint::prepare_closeout(
            session,
            durable_checkpoint_records.last().expect("closeout commit"),
        ) {
            Ok(prepared) => Some(prepared),
            Err(error) => {
                if closeout_due {
                    let _ = closeout_progress.record(
                        index,
                        &cfg.authority,
                        crate::closeout_progress::CloseoutEvent::Failed,
                        Some(&error),
                    );
                }
                let _ = reply.send(Err(error));
                return None;
            }
        }
    } else {
        None
    };
    let last = durable_checkpoint_records.last();
    let ctx = crate::append_admission::context(
        tape_uuid,
        selected.block_size,
        last.map_or(0, |r| r.cursor.partition),
        last.map_or(0, |r| r.cursor.lba),
    );
    let authority = last.map_or(crate::append_admission::AppendAuthority::Fresh, |_| {
        crate::append_admission::AppendAuthority::Session {
            snapshot: &snapshot_before_open,
            closeout: prepared_closeout.as_ref().map(|p| &p.encoded),
        }
    });
    let mut admission = match crate::append_admission::admit_append_boundary(drive, authority, ctx)
    {
        Ok(admission) => admission,
        Err(error) => {
            if matches!(
                error,
                crate::append_admission::AdmissionError {
                    kind: crate::append_admission::AdmissionErrorKind::Io(_),
                    ..
                } | crate::append_admission::AdmissionError {
                    kind: crate::append_admission::AdmissionErrorKind::Unproved(_),
                    ..
                }
            ) {
                let range = index.get_tape(&tape_uuid).ok().flatten().map(|tape| {
                    (
                        tape.highest_protected_ordinal,
                        tape.total_committed_ordinals,
                    )
                });
                if super::checkpoint::fence_admission_contradiction(
                    index,
                    cfg,
                    tape_uuid,
                    selected.block_size,
                    range,
                    &error,
                ) {
                    let _ = reply.send(Err(super::restore::attach_outcome_retry(
                        &crate::append_admission::admission_error_outcome(&error),
                        Status::failed_precondition(error.to_string()),
                    )));
                    return None;
                }
            }
            let status = {
                let outcome = crate::append_admission::admission_error_outcome(&error);
                crate::append_admission::daemon_admission_error(
                    actor.clone(),
                    index,
                    &super::terminal_types::TerminalConfig::terminal_config(cfg),
                    tape_uuid,
                    error,
                    &outcome,
                )
            };
            if closeout_due {
                let _ = closeout_progress.record(
                    index,
                    &cfg.authority,
                    crate::closeout_progress::CloseoutEvent::Failed,
                    Some(&status),
                );
            }
            let _ = reply.send(Err(status));
            return None;
        }
    };
    let opened_at_utc = now_rfc3339().unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string());
    let objects_committed = 0u64;
    let bytes_committed = 0u64;
    let last_checkpoint_at_utc = None;
    let mut last_durable_checkpoint = durable_checkpoint_records.last().cloned();
    let bootstrap_dispatch_before = drive.media_write_dispatch_count();
    if let Some(authority) = fresh_parity_authority {
        parity_session = match open_parity_actor_session(
            index,
            drive,
            cfg,
            &selected,
            &durable_checkpoint_records,
            authority,
            &mut checkpoint_lease,
            preflight_rebuild_permit.take(),
        ) {
            Ok(session) => Some(session),
            Err(error) => {
                let _ = reply.send(Err(error));
                return None;
            }
        };
    }
    if durable_checkpoint_records.is_empty() {
        let bootstrap = (|| -> Result<(), Status> {
            if parity_session.is_none() {
                drive.locate_admitted_append(0).map_err(|e| {
                    super::restore::attach_outcome_retry(
                        e.outcome(),
                        Status::unavailable(format!("locate fresh BOT: {e}")),
                    )
                })?;
                let identity = remanence_state::audit::writer_identity(env!("CARGO_PKG_VERSION"));
                crate::pool_write::write_no_parity_bootstrap(
                    &mut DriveHandleSink(drive),
                    tape_uuid,
                    selected.block_size,
                    &identity,
                )
                .map_err(|e| status_from_selected_write_error(&selected, e))?;
            }
            let barrier = drive.write_filemarks(0).map_err(|e| {
                super::restore::attach_outcome_retry(
                    e.outcome(),
                    Status::unavailable(format!("bootstrap barrier failed: {e}")),
                )
            })?;
            if barrier.end_of_medium {
                return Err(Status::failed_precondition(
                    "bootstrap barrier reached end of medium",
                ));
            }
            let position = drive.position().map_err(|e| {
                super::restore::attach_outcome_retry(
                    e.outcome(),
                    Status::unavailable(format!("bootstrap barrier position: {e}")),
                )
            })?;
            let cursor = remanence_parity::CommitCursor {
                partition: position.partition,
                lba: position.lba,
            };
            checkpoint_lease
                .publish_initialized(
                    selected.block_size,
                    parity_session.as_ref().map(|p| p.scheme.clone()),
                    cursor,
                )
                .map_err(status_from_state_error)?;
            drive
                .advance_append_commit(
                    crate::append_admission::context(
                        tape_uuid,
                        selected.block_size,
                        cursor.partition,
                        cursor.lba,
                    )
                    .boundary,
                )
                .map_err(|e| {
                    Status::failed_precondition(format!("bootstrap append boundary: {e}"))
                })?;
            if let Some(state) = parity_session.as_mut().and_then(|p| p.sink_state.as_mut()) {
                state.acknowledge_publication();
            }
            durable_checkpoint_records =
                project_checkpoint_authority_bounded(index, &checkpoint_lease)
                    .map_err(status_from_state_error)?;
            last_durable_checkpoint = durable_checkpoint_records.last().cloned();
            Ok(())
        })();
        if let Err(status) = bootstrap {
            let status = if drive.media_write_dispatch_count() == bootstrap_dispatch_before {
                status
            } else {
                let error = status.to_string();
                fence_failed_parity_raw_write(
                    index,
                    cfg,
                    &selected,
                    "fresh_bootstrap",
                    None,
                    None,
                    &super::checkpoint::write_failure_outcome(
                        drive,
                        bootstrap_dispatch_before,
                        None,
                    ),
                    &error,
                    status,
                )
                .0
            };
            drive.mark_media_failure_outcome_applied();
            let _ = reply.send(Err(status));
            return None;
        }
    }
    let ready = (|| -> Result<(), Status> {
        if let Some(eod) = admission.ended_tail_eod {
            checkpoint_lease
                .record_session_tail_eod(eod)
                .map_err(status_from_state_error)?;
        }
        let snapshot = checkpoint_lease.freeze().map_err(status_from_state_error)?;
        if let Some(open) = &snapshot.tape_summary().open_session {
            checkpoint_lease
                .end_session(
                    open.session_id,
                    now_rfc3339().map_err(|e| Status::internal(e.to_string()))?,
                    remanence_state::tape_log::SessionEndReason::CrashRecovered,
                    None,
                    admission
                        .recovered_tail
                        .take()
                        .ok_or_else(|| Status::internal("missing crash tail proof"))?
                        .files()
                        .map_err(|e| Status::internal(e.to_string()))?,
                )
                .map_err(status_from_state_error)?;
        }
        if snapshot.tape_summary().closeout_due() {
            let permit = super::checkpoint::write_closeout(
                index,
                drive,
                cfg,
                &selected,
                &mut checkpoint_lease,
                prepared_closeout
                    .take()
                    .ok_or_else(|| Status::internal("missing checked closeout"))?,
                &closeout_progress,
            )?;
            durable_checkpoint_records =
                project_checkpoint_authority_bounded(index, &checkpoint_lease)
                    .map_err(status_from_state_error)?;
            last_durable_checkpoint = durable_checkpoint_records.last().cloned();
            checkpoint_lease.finish_structural_scope();
            let authority = validate_parity_actor_authority(&selected, &mut checkpoint_lease)?;
            parity_session = Some(open_parity_actor_session(
                index,
                drive,
                cfg,
                &selected,
                &durable_checkpoint_records,
                authority,
                &mut checkpoint_lease,
                permit,
            )?);
        }
        Ok(())
    })();
    if let Err(status) = ready {
        super::checkpoint::fence_ambiguous_authority(
            index,
            cfg,
            &checkpoint_lease,
            tape_uuid,
            "recover_session",
            &status,
        );
        if closeout_due {
            let _ = closeout_progress.record(
                index,
                &cfg.authority,
                crate::closeout_progress::CloseoutEvent::Failed,
                Some(&status),
            );
        }
        let _ = reply.send(Err(status));
        return None;
    }
    let next_batched_append = if parity_session.is_none() {
        match crate::pool_write::first_batched_append_context(
            index,
            &selected,
            &durable_checkpoint_records,
        ) {
            Ok(context) => Some(context),
            Err(err) => {
                let _ = reply.send(Err(status_from_selected_write_error(&selected, err)));
                return None;
            }
        }
    } else {
        None
    };
    let checkpoint_ordinal = last_durable_checkpoint
        .as_ref()
        .map_or(0, |record| record.ordinal);
    let tape_committed_object_count = last_durable_checkpoint
        .as_ref()
        .map_or(0, |record| record.object_count);
    let pending_batch: Option<PendingCheckpointBatch> = None;
    let committed_receipts = Vec::<pb::ObjectRecord>::new();
    let timer_checkpoint_waiting: Option<Uuid> = None;
    let open_reply = session_proto(WriteSessionProtoInput {
        session_id,
        tape_uuid: &tape_uuid,
        target_kind,
        state: pb::write_session::State::WriteSessionStateOpen,
        objects_committed,
        bytes_committed,
        opened_at_utc: opened_at_utc.as_str(),
        last_checkpoint_at_utc: last_checkpoint_at_utc.as_deref(),
        drive_element_address: cfg.wire_bay(bay),
        pending_batch: None,
    });
    let tail = match super::session_tail::SessionTail::new(
        tape_uuid,
        selected.block_size,
        last_durable_checkpoint.as_ref().map_or(1, |c| c.next_file),
    ) {
        Ok(tail) => tail,
        Err(error) => {
            let _ = reply.send(Err(Status::internal(format!(
                "create session tail spool: {error}"
            ))));
            return None;
        }
    };
    #[cfg(feature = "field-kit")]
    let tail = tail.with_field_barcode(
        index
            .get_tape(&tape_uuid)
            .ok()
            .flatten()
            .and_then(|t| t.voltag),
    );
    let installed = drive.drive();
    let serial = installed.serial.trim().to_owned();
    let recorded_drive_uuid = match cfg.authority.runtime() {
        Some(runtime) => match runtime.active_drive_uuid_for_serial(&serial) {
            Ok(identity) => identity,
            Err(error) => {
                tracing::warn!(
                    drive_serial = %serial,
                    %error,
                    "drive attribution unavailable; recording serial without catalogue identity"
                );
                None
            }
        },
        None => None,
    };
    let session_drive = remanence_state::tape_log::SessionDrive {
        serial,
        vendor: installed
            .vendor
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned),
        product: installed
            .product
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned),
        endpoint: (&cfg.endpoint(bay)).into(),
        drive_uuid: recorded_drive_uuid,
    };
    if let Err(error) =
        checkpoint_lease.open_session(*session_id.as_bytes(), opened_at_utc.clone(), session_drive)
    {
        let status = status_from_state_error(error);
        super::checkpoint::fence_ambiguous_authority(
            index,
            cfg,
            &checkpoint_lease,
            tape_uuid,
            "session_opened",
            &status,
        );
        let _ = reply.send(Err(status));
        return None;
    }
    if let Some(library) = cfg.authority.runtime() {
        match checkpoint_lease.freeze() {
            Ok(snapshot) => {
                if let Err(error) = library.refresh_native(&snapshot) {
                    let _ = reply.send(Err(Status::failed_precondition(error.to_string())));
                    return None;
                }
            }
            Err(error) => {
                let _ = reply.send(Err(status_from_state_error(error)));
                return None;
            }
        }
    }
    drive.set_media_dispatch_observer(Some(Box::new(tail.clone())));
    let open_reply_lost = reply.send(Ok(open_reply)).is_err();
    let mut session_state = WriteSessionState {
        closing_error: None,
        closing_work: None,
        end_reason: remanence_state::tape_log::SessionEndReason::ClientDisconnected,
        ended_durably: false,
        pending_mounted_append_failure: None,
        abort_reason: None,
        tail,
        timers: super::timers::SessionTimers::default(),
        finish_request: None,
        bay,
        index,
        cfg,
        actor_tx,
        drive,
        snapshot_misses,
        pool_cfg,
        selected,
        target_kind,
        drive_uuid,
        session_id,
        tape_uuid,
        opened_at_utc,
        objects_committed,
        bytes_committed,
        last_checkpoint_at_utc,
        checkpoint_lease,
        durable_checkpoint_records,
        parity_session,
        next_batched_append,
        checkpoint_ordinal,
        tape_committed_object_count,
        pending_batch,
        committed_receipts,
        append_receipts: Default::default(),
        timer_checkpoint_waiting,
        append_gate: SessionAppendGate::default(),
        append_commit_diagnostics: crate::pool_write::AppendCommitDiagnostics::default(),
        deferred_close_reply: None,
    };
    if open_reply_lost {
        session_state.begin_closing_work();
        if let Err(error) = session_state.finish_session() {
            if !session_state.ended_durably {
                let outcome = super::checkpoint::ambiguous_authority_outcome();
                let remanence_library::outcome::Effect::WriteFence(cause) = outcome.effect else {
                    unreachable!("ambiguous publication is fenced")
                };
                super::checkpoint::record_closeout_fence(
                    session_state.index,
                    cfg,
                    tape_uuid,
                    cause.reason(),
                    serde_json::json!({"session_id": session_id, "error": error.to_string()})
                        .to_string(),
                );
            }
            tracing::error!(%error, "lost open reply ending failed");
        }
    } else {
        // The open reply hands live ownership to the session manager.
        drop(admission_work);
        session_state.run(rx);
    }
    let finish_request = session_state.finish_request.take();
    let closing_work = session_state.closing_work.take();
    session_state.drive.set_media_dispatch_observer(None);
    drop(session_state);
    if let Err(error) = park_timer_closed_session(cfg, session_id) {
        tracing::error!(%error, "ended session ownership cleanup failed");
    }
    drop(closing_work);
    finish_request.map(|(reply, mut closed)| super::actor_runtime::MountedFinish {
        reply,
        result: closed
            .try_recv()
            .map_err(|_| Status::internal("session close reply lost"))
            .and_then(|result| result.map(|_| ())),
    })
}

/// Map the established write-fence reasons without interpreting diagnostic text.
pub(crate) fn write_fence_cause(reason: &str) -> Option<remanence_state::library_log::FenceCause> {
    use remanence_state::library_log as lib;
    Some(match reason {
        "partial_batch" => lib::FenceCause::PartialBatch,
        "transfer_error" => lib::FenceCause::TransferError,
        "closeout_check_mismatch" | "CloseoutCheckMismatch" => {
            lib::FenceCause::CloseoutCheckMismatch
        }
        "supersede_tail_failed" => lib::FenceCause::SupersedeTailFailed,
        "standalone_write_lost_by_restart" => lib::FenceCause::StandaloneWriteLostByRestart,
        "append_admission_refused" => lib::FenceCause::AppendAdmissionRefused,
        "reset_unit_attention" => lib::FenceCause::ResetUnitAttention,
        "position_drift" => lib::FenceCause::PositionDrift,
        "authority_ambiguous" | "AuthorityAmbiguous" => lib::FenceCause::AuthorityAmbiguous,
        "session_suffix_contradiction" | "SessionSuffixContradiction" => {
            lib::FenceCause::SessionSuffixContradiction
        }
        "closeout_read_contradiction" | "CloseoutReadContradiction" => {
            lib::FenceCause::CloseoutReadContradiction
        }
        "checkpoint_barrier_failed" => lib::FenceCause::CheckpointBarrierFailed,
        _ => return None,
    })
}

/// Publish the typed write fence before applying its quarantine effect. The
/// shared runtime latches a failed publication independently of native endings.
pub(crate) fn raise_tape_io_fence(
    index: &mut CatalogIndex,
    cfg: &impl super::terminal_types::TerminalConfig,
    input: remanence_state::TapeIoFenceInput,
    endpoint: Option<&remanence_library::DriveKey>,
    completion: Option<&remanence_library::outcome::CompletionEvidence>,
) -> Result<TapeIoFenceRecord, remanence_state::StateError> {
    use remanence_state::library_log as lib;
    let cfg = cfg.terminal_config();
    let invalid = |message: String| remanence_state::StateError::IndexCorrupt(message);
    let library = cfg
        .authority
        .runtime()
        .ok_or_else(|| invalid("write fence requires shared LibraryAuthority".into()))?;
    let attempt = (|| {
        let tape = library
            .tape_state(input.tape_uuid)
            .ok_or_else(|| invalid("write fence requires Reprovision identity".into()))?;
        let cause = write_fence_cause(&input.reason)
            .ok_or_else(|| invalid(format!("unrepresented write fence cause: {}", input.reason)))?;
        let evidence = completion.map(|evidence| lib::CompletionEvidence {
            dispatch: match evidence.dispatch {
                remanence_library::outcome::Dispatch::Issued => lib::Dispatch::Issued,
                remanence_library::outcome::Dispatch::NotIssued => lib::Dispatch::NotIssued,
            },
            completion: match evidence.completion {
                remanence_library::outcome::Completion::Known => lib::Completion::Known,
                remanence_library::outcome::Completion::Unknown => lib::Completion::Unknown,
            },
            scsi_status: evidence.scsi_status,
            host_status: evidence.host_status,
            driver_status: evidence.driver_status,
            sense: evidence.sense.clone().map(lib::Blob),
            residual: evidence.residual,
        });
        let at = library
            .current_native_reference(input.tape_uuid)
            .map_err(|e| invalid(e.to_string()))?;
        library
            .append(|authority, view| {
                authority.fence_raised(
                    lib::FenceRaised {
                        detail: crate::append_admission::tape_fence_detail(
                            input.barcode.as_deref(),
                            input.evidence_json.as_deref(),
                        ),
                        kind: lib::FenceKind::Write,
                        scope: lib::FenceScope::Tape(tape.tape),
                        cause,
                        evidence,
                        at,
                        operation: None,
                    },
                    lib::AuditActor::System,
                    lib::SourceLayer::Layer5,
                    view,
                )
            })
            .map_err(|e| invalid(e.to_string()))
    })();
    hold_standalone_write_drive(
        &cfg,
        endpoint,
        input.tape_uuid,
        &input.reason,
        input.barcode.as_deref(),
        input.evidence_json.as_deref(),
    );
    let receipt = attempt?;
    index
        .tape_io_fence_by_quarantine_id(&format!("library:{}", receipt.sequence))?
        .ok_or_else(|| invalid("typed fence projection missing after acknowledgement".into()))
}

/// Publish the independent drive obligation after a tape-fence attempt, preserving its result.
pub(super) fn hold_standalone_write_drive(
    cfg: &super::TerminalWriteConfig,
    endpoint: Option<&remanence_library::DriveKey>,
    tape: crate::TapeUuid,
    reason: &str,
    barcode: Option<&str>,
    evidence_json: Option<&str>,
) {
    let Some(endpoint @ remanence_library::DriveKey::Standalone { drive_serial }) = endpoint else {
        return;
    };
    let (Some(library), Some(cause)) = (cfg.authority.runtime(), super::write_fence_cause(reason))
    else {
        return;
    };
    if let Err(error) = library.raise_standalone_drive_hold(
        endpoint,
        tape,
        cause,
        crate::append_admission::tape_fence_detail(barcode, evidence_json),
    ) {
        eprintln!("error: cannot record the hold on standalone drive {drive_serial}: {error}; motion is fenced and recovery is required");
        tracing::error!(%error, %drive_serial, "cannot record standalone drive hold; motion is fenced and recovery is required");
    }
}

/// Run the load-time wrap-map harvest for a freshly mounted cartridge
/// (design §6.5): install the volume's real media-write fence and
/// harvest REOWP in one act, via
/// `calibration::harvest_and_install_calibration`. Ordering is an
/// optimisation, so no harvest outcome fails the session open; the
/// result is durably recorded in the calibration store and logged
/// here. The one exception is enforced elsewhere: once the fence is
/// installed, a write whose durable epoch advance cannot be recorded
/// is refused by the media gate itself.
pub(super) fn run_load_calibration_harvest(
    index: &mut CatalogIndex,
    drive: &mut DriveHandle,
    cfg: &WriteOwnerConfig,
    tape_uuid: &TapeUuid,
    barcode: Option<&str>,
) {
    use crate::calibration::HarvestOutcome;
    let outcome = crate::calibration::harvest_and_install_calibration(
        drive,
        index,
        &cfg.calibration_store,
        *tape_uuid,
        barcode,
    );
    let tape = Uuid::from_bytes(*tape_uuid);
    match outcome {
        HarvestOutcome::Calibrated {
            write_epoch,
            calibration_generation,
            wrap_count,
        } => tracing::info!(
            target: "remanence_calibration",
            tape_uuid = %tape,
            write_epoch,
            calibration_generation,
            wrap_count,
            "wrap-map harvest calibrated the volume"
        ),
        HarvestOutcome::UnsupportedFormat {
            calibration_generation,
            detail,
        } => tracing::info!(
            target: "remanence_calibration",
            tape_uuid = %tape,
            calibration_generation,
            detail = detail.as_str(),
            "wrap-map harvest: unsupported format for this load"
        ),
        HarvestOutcome::Uncalibrated {
            calibration_generation,
            detail,
        } => tracing::warn!(
            target: "remanence_calibration",
            tape_uuid = %tape,
            calibration_generation,
            detail = detail.as_str(),
            "wrap-map harvest left the volume uncalibrated"
        ),
        HarvestOutcome::StoreUnavailable { detail } => tracing::warn!(
            target: "remanence_calibration",
            tape_uuid = %tape,
            detail = detail.as_str(),
            "calibration store unavailable during load harvest; volume state unchanged"
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteMediaPolicy {
    RewritableObject,
    TerminalAppend,
}

pub(super) fn validate_write_media_policy(
    current_cfg: TapeConfig,
    media_policy: WriteMediaPolicy,
) -> Result<(), Status> {
    if media_policy == WriteMediaPolicy::TerminalAppend {
        return if current_cfg.write_protected {
            Err(crate::closeout_obligation::RetryCause::Operator
                .attach(Status::failed_precondition("tape is write-protected")))
        } else {
            Ok(())
        };
    }
    crate::pool_write::require_rewritable_object_media(current_cfg).map_err(|error| {
        crate::closeout_obligation::RetryCause::Operator
            .attach(Status::failed_precondition(error.to_string()))
    })
}

pub(crate) fn prepare_drive_for_write(
    drive: &mut DriveHandle,
    tape_uuid: &TapeUuid,
    block_size: u32,
    session_id: Uuid,
    media_policy: WriteMediaPolicy,
) -> Result<(), Status> {
    prepare_drive_for_write_observing_identity(
        drive,
        tape_uuid,
        block_size,
        session_id,
        media_policy,
        |_| {},
    )
}

/// Report a typed identity refusal before write preparation converts it to RPC status.
pub(super) fn prepare_drive_for_write_observing_identity(
    drive: &mut DriveHandle,
    tape_uuid: &TapeUuid,
    block_size: u32,
    session_id: Uuid,
    media_policy: WriteMediaPolicy,
    mut identity_error: impl FnMut(&crate::pool_write::TapeIdentityError),
) -> Result<(), Status> {
    drive.clear_append_admission();
    let prepare_started = Instant::now();
    drive.reverify_invalidated_state().map_err(|err| {
        crate::closeout_obligation::RetryCause::tape_io(&err).attach(Status::failed_precondition(
            format!("reverify drive state: {err}"),
        ))
    })?;
    let rewind_verify_started = Instant::now();
    drive.rewind().map_err(|err| {
        crate::closeout_obligation::RetryCause::tape_io(&err).attach(Status::internal(format!(
            "rewind before write verify: {err}"
        )))
    })?;
    let rewind_verify_elapsed = rewind_verify_started.elapsed();
    let identity_generation = drive.identity_generation();
    let verify_started = Instant::now();
    {
        let mut source = DriveHandleSource(drive);
        verify_tape_identity(&mut source, tape_uuid).map_err(|err| {
            identity_error(&err);
            crate::closeout_obligation::RetryCause::identity(&err)
                .attach(Status::failed_precondition(format!("tape identity: {err}")))
        })?;
    }
    let verify_elapsed = verify_started.elapsed();
    let rewind_write_started = Instant::now();
    drive.rewind().map_err(|err| {
        crate::closeout_obligation::RetryCause::tape_io(&err)
            .attach(Status::internal(format!("rewind before write: {err}")))
    })?;
    let rewind_write_elapsed = rewind_write_started.elapsed();
    let read_config_started = Instant::now();
    let current_cfg = if media_policy == WriteMediaPolicy::RewritableObject {
        drive.read_config_resolving_worm()
    } else {
        drive.read_config()
    }
    .map_err(|err| {
        crate::closeout_obligation::RetryCause::tape_io(&err).attach(Status::internal(format!(
            "read drive config before write: {err}"
        )))
    })?;
    let read_config_elapsed = read_config_started.elapsed();
    validate_write_media_policy(current_cfg, media_policy)?;
    let write_config_started = Instant::now();
    let (target_cfg, verified_cfg) =
        crate::drive_mode::configure_fixed_uncompressed_write(drive, current_cfg, block_size)
            .map_err(|err| {
                super::restore::attach_outcome_retry(
                    err.outcome(),
                    Status::failed_precondition(format!("verify fixed-block write config: {err}")),
                )
            })?;
    drive
        .bind_identity_generation(identity_generation)
        .map_err(|err| {
            crate::closeout_obligation::RetryCause::tape_io(&err)
                .attach(Status::failed_precondition(format!("tape identity: {err}")))
        })?;
    let staging_ring_buffers = drive.staging_ring_buffers();
    let effective_batch_blocks = drive.requested_write_batch_blocks().min(
        drive
            .sg_reserved_size_bytes()
            .checked_div(block_size.max(1))
            .unwrap_or(1)
            .max(1),
    );
    let effective_ring_bytes = u64::from(staging_ring_buffers)
        .saturating_mul(u64::from(effective_batch_blocks))
        .saturating_mul(u64::from(block_size));
    tracing::info!(
        target: "remanence_write_diag",
        phase = "drive_prepare",
        session_id = %session_id,
        tape_uuid = %Uuid::from_bytes(*tape_uuid),
        selected_block_size_bytes = block_size,
        prior_block_size = ?current_cfg.block_size,
        prior_compression = current_cfg.compression,
        target_block_size = ?target_cfg.block_size,
        target_compression = target_cfg.compression,
        verified_block_size = ?verified_cfg.block_size,
        verified_compression = verified_cfg.compression,
        staging_ring_buffers,
        effective_batch_blocks,
        effective_ring_bytes,
        rewind_verify_ms = crate::diagnostics::duration_ms(rewind_verify_elapsed),
        verify_bootstrap_ms = crate::diagnostics::duration_ms(verify_elapsed),
        rewind_write_ms = crate::diagnostics::duration_ms(rewind_write_elapsed),
        read_config_ms = crate::diagnostics::duration_ms(read_config_elapsed),
        write_config_ms = crate::diagnostics::duration_ms(write_config_started.elapsed()),
        elapsed_ms = crate::diagnostics::duration_ms(prepare_started.elapsed()),
        "remanence_write_diag",
    );
    Ok(())
}

#[cfg(test)]
mod reply_tests {
    use super::*;

    /// A failed open becomes observable only after its later-declared lease releases.
    #[test]
    fn write_open_refusal_waits_for_checkpoint_lease_release() {
        let temp = tempfile::tempdir().unwrap();
        let journal =
            remanence_state::authority::fixtures::AuthorityBuilder::new(temp.path(), [94; 16])
                .build()
                .unwrap();
        let (sender, mut receiver) = oneshot::channel();
        {
            let mut reply = OpenWriteReply {
                sender: Some(sender),
                refusal: None,
            };
            let _lease = journal.acquire_exclusive().unwrap();
            reply
                .send(Err(Status::failed_precondition("open refused")))
                .unwrap();
            assert!(matches!(
                receiver.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
        }
        assert_eq!(
            receiver.try_recv().unwrap().unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
        journal
            .acquire_exclusive()
            .expect("refusal releases lease before caller resumes");
    }
}
