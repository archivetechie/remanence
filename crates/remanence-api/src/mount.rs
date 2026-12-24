//! Hardware mount bridge shared by CLI and Layer 5 actor orchestration.

use crate::closeout_obligation::RetryCauseExt as _;
use remanence_library::{
    resolve_load_target, AccessPolicy, DriveHandle, Library, LibraryHandle, LoadError, LoadPlan,
};
use remanence_state::authority::TapeAuthorityView;
use remanence_state::{CatalogIndex, StateError};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;
use uuid::Uuid;

use crate::api_state::ApiState;
use crate::hex_encoding::bytes_to_hex;
use crate::pb;
use crate::pool_write::TapeUuid;
use crate::startup_media_readiness::status_from_state_error;

/// Error variants from `load_tape_by_uuid`.
#[derive(Debug)]
pub enum LoadByUuidError {
    /// The tape UUID is not known to the catalog.
    UnknownTape {
        /// Canonical lowercase hex tape UUID bytes.
        tape_uuid_hex: String,
    },
    /// The tape's cataloged voltag does not appear anywhere in the library inventory.
    NotInLibrary {
        /// Human-readable barcode/volume tag.
        voltag: String,
    },
    /// The tape is in a slot but there is no free drive bay to load it into.
    NoFreeDrive {
        /// Human-readable barcode/volume tag.
        voltag: String,
    },
    /// The changer MOVE or drive LOAD failed.
    LoadFailed {
        /// Human-readable barcode/volume tag.
        voltag: String,
        /// Underlying library load failure.
        cause: LoadError,
    },
    /// Opening the drive bay (identity revalidation) failed.
    OpenDriveFailed {
        /// SCSI drive bay element address.
        bay: u16,
        /// Underlying drive-open failure.
        cause: remanence_library::OpenError,
    },
    /// Typed drive admission refused the endpoint before loading or opening it.
    DriveFenced(String),
    /// The catalog returned an error.
    State(StateError),
}

impl std::fmt::Display for LoadByUuidError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownTape { tape_uuid_hex } => {
                write!(
                    f,
                    "tape UUID {tape_uuid_hex} is not registered in the catalog"
                )
            }
            Self::NotInLibrary { voltag } => {
                write!(
                    f,
                    "cartridge {voltag} not found in library inventory (slot or drive)"
                )
            }
            Self::NoFreeDrive { voltag } => {
                write!(f, "no free drive bay available to load cartridge {voltag}")
            }
            Self::LoadFailed { voltag, cause } => {
                write!(f, "load cartridge {voltag} failed: {cause}")
            }
            Self::OpenDriveFailed { bay, cause } => {
                write!(f, "open drive bay 0x{bay:04x} failed: {cause}")
            }
            Self::DriveFenced(refusal) => f.write_str(refusal),
            Self::State(err) => write!(f, "catalog error: {err}"),
        }
    }
}

impl std::error::Error for LoadByUuidError {}

impl From<StateError> for LoadByUuidError {
    fn from(err: StateError) -> Self {
        Self::State(err)
    }
}

/// Locate the cartridge for `tape_uuid` in the library, load it if needed,
/// and return an open `DriveHandle`.
pub fn load_tape_by_uuid(
    state: &CatalogIndex,
    library: &mut LibraryHandle,
    policy: &dyn AccessPolicy,
    tape_uuid: &TapeUuid,
) -> Result<DriveHandle, LoadByUuidError> {
    load_tape_by_uuid_with_admission(state, library, policy, tape_uuid, &mut || Ok(()))
}

/// Daemon composed load: resolve first, then admit at the library CDB boundary.
pub(crate) fn load_tape_by_uuid_with_admission(
    state: &CatalogIndex,
    library: &mut LibraryHandle,
    policy: &dyn AccessPolicy,
    tape_uuid: &TapeUuid,
    admit: &mut dyn FnMut() -> Result<(), String>,
) -> Result<DriveHandle, LoadByUuidError> {
    if let Some(authority) = state.library_runtime() {
        library.set_motion_authority(std::sync::Arc::new(authority));
    }

    let tape = state
        .get_tape(tape_uuid)
        .map_err(LoadByUuidError::State)?
        .ok_or_else(|| {
            let hex = bytes_to_hex(tape_uuid);
            LoadByUuidError::UnknownTape { tape_uuid_hex: hex }
        })?;

    let voltag = tape
        .voltag
        .clone()
        .unwrap_or_else(|| "<no-voltag>".to_string());

    // Clone the inventory snapshot so resolving the load plan does not hold a
    // borrow into `library` when the live load/open calls happen below.
    let lib_snapshot = library.library().clone();
    let unmasked = resolve_load_target(&lib_snapshot, voltag.as_str());
    let plan = if let Some(runtime) = state.library_runtime() {
        let admit_bay = |bay| {
            runtime
                .admit_drive_data(
                    &remanence_state::DriveKey::new(&lib_snapshot.serial, bay),
                    remanence_state::library_runtime::RefusalSubject::Tape(Some(*tape_uuid)),
                    remanence_state::library_log::AuditActor::System,
                )
                .map_err(|refusal| LoadByUuidError::DriveFenced(refusal.to_string()))
        };
        if let Some(bay) = lib_snapshot
            .drive_bays
            .iter()
            .find(|bay| bay.loaded && bay.loaded_tape.as_deref() == Some(voltag.as_str()))
        {
            admit_bay(bay.element_address)?;
        }
        let fenced = drive_fenced_bays(&runtime, &lib_snapshot);
        let masked = library_with_pool_busy_bays_hidden(&lib_snapshot, &fenced);
        match resolve_load_target(&masked, voltag.as_str()) {
            Ok(plan) => Ok(plan),
            Err(_) => {
                if let Ok(LoadPlan::AlreadyLoaded { bay } | LoadPlan::Load { bay, .. }) = &unmasked
                {
                    admit_bay(*bay)?;
                }
                unmasked
            }
        }
    } else {
        unmasked
    };
    let plan = plan.map_err(|err| match err {
        LoadError::NotInLibrary => LoadByUuidError::NotInLibrary {
            voltag: voltag.clone(),
        },
        LoadError::NoFreeDrive => LoadByUuidError::NoFreeDrive {
            voltag: voltag.clone(),
        },
        _ => LoadByUuidError::LoadFailed {
            voltag: voltag.clone(),
            cause: err,
        },
    })?;
    drop(lib_snapshot);

    let bay = match plan {
        LoadPlan::AlreadyLoaded { bay } => bay,
        LoadPlan::Load { slot, bay } => {
            library
                .load_with_admission(slot, bay, policy, admit)
                .map_err(|err| LoadByUuidError::LoadFailed {
                    voltag: voltag.clone(),
                    cause: err,
                })?;
            bay
        }
    };

    library
        .open_drive(bay, policy)
        .map_err(|err| LoadByUuidError::OpenDriveFailed { bay, cause: err })
}

/// Write-session target: pool-mode selection or an operator-pinned tape.
///
/// Both variants converge on the same reserve → mount → drive-actor open
/// path below; pinning changes only tape *selection* and never bypasses
/// *admission* (writability, fences, batch eligibility), media readiness,
/// BOT identity proof, or session audit recording. The pinned variant's
/// pool guard is validated in [`admit_pinned_tape_for_write_session`]:
/// pools carry copy-class segregation, so a guard mismatch is a refusal.
#[derive(Clone, Debug)]
pub(crate) enum WriteSessionTarget {
    Pool {
        pool_id: String,
    },
    PinnedTape {
        tape_uuid: TapeUuid,
        required_pool_id: String,
    },
}

impl WriteSessionTarget {
    fn pool_id(&self) -> &str {
        match self {
            Self::Pool { pool_id } => pool_id,
            Self::PinnedTape {
                required_pool_id, ..
            } => required_pool_id,
        }
    }

    fn kind(&self) -> pb::write_session::TargetKind {
        match self {
            Self::Pool { .. } => pb::write_session::TargetKind::WriteSessionTargetKindPool,
            Self::PinnedTape { .. } => {
                pb::write_session::TargetKind::WriteSessionTargetKindPinnedTape
            }
        }
    }
}

pub(crate) async fn open_write_session(
    actor: remanence_state::AuditActor,
    state: &ApiState,
    target: WriteSessionTarget,
    library_constraint: Option<String>,
) -> Result<pb::WriteSession, Status> {
    let state = state.clone();
    // The critical task outlives a dropped handler (a client that goes away)
    // so cleanup completes. The flag tells its load move not to wait out a
    // not-ready library for a session nobody will hold.
    let caller = CallerPresence::new();
    let caller_gone = caller.flag();
    let result = await_critical_task(
        "open_write_session",
        tokio::spawn(async move {
            open_write_session_critical(actor, state, target, library_constraint, caller_gone).await
        }),
    )
    .await;
    caller.finish();
    result
}

/// Sets its flag when dropped before [`Self::finish`], that is, when the
/// handler future holding it is dropped mid-await.
struct CallerPresence {
    gone: Arc<AtomicBool>,
    finished: bool,
}

impl CallerPresence {
    fn new() -> Self {
        Self {
            gone: Arc::new(AtomicBool::new(false)),
            finished: false,
        }
    }

    fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.gone)
    }

    fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for CallerPresence {
    fn drop(&mut self) {
        if !self.finished {
            self.gone.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

async fn open_write_session_critical(
    actor: remanence_state::AuditActor,
    state: ApiState,
    target: WriteSessionTarget,
    library_constraint: Option<String>,
    caller_gone: Arc<AtomicBool>,
) -> Result<pb::WriteSession, Status> {
    let pool = state.drive_pool()?.clone();
    open_write_session_reserved_for_caller(
        actor,
        &state,
        &pool,
        target,
        library_constraint,
        Some(caller_gone),
    )
    .await
}

/// The reserved open without a caller-presence signal, for tests.
#[cfg(test)]
async fn open_write_session_reserved(
    actor: remanence_state::AuditActor,
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    target: WriteSessionTarget,
    library_constraint: Option<String>,
) -> Result<pb::WriteSession, Status> {
    open_write_session_reserved_for_caller(actor, state, pool, target, library_constraint, None)
        .await
}

async fn open_write_session_reserved_for_caller(
    actor: remanence_state::AuditActor,
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    target: WriteSessionTarget,
    library_constraint: Option<String>,
    caller_gone: Option<Arc<AtomicBool>>,
) -> Result<pb::WriteSession, Status> {
    enum ReservedWriteDisposition {
        Writable {
            selected: crate::SelectedTape,
            reservation: crate::write_owner::TapeReservation,
        },
        HostOnlyTerminalRecovery {
            selected: crate::SelectedTape,
            reservation: crate::write_owner::TapeReservation,
        },
    }

    let located_tapes = if matches!(target, WriteSessionTarget::Pool { .. }) {
        located_tapes_in_operated_libraries(state, pool, library_constraint.as_deref())?
    } else {
        Default::default()
    };
    let mut allowed_tape_uuids = located_tapes.keys().copied().collect::<HashSet<_>>();
    let mut route_error = None;
    let select_started = Instant::now();
    let mut select_attempts = 0u64;
    'admission: loop {
        let pool_cfg = state.pool_config(target.pool_id())?;
        let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
            .map_err(|err| Status::internal(err.to_string()))?;
        let index = if let Some(library) = state.catalog.library_runtime() {
            index.with_library_runtime(library)
        } else {
            index
        };
        let mut deciding_skips = crate::pool_write::SelectionSkips::default();
        let disposition = match &target {
            WriteSessionTarget::Pool { .. } => {
                let mut waited_for = None;
                loop {
                    select_attempts = select_attempts.saturating_add(1);
                    let mut holds = pool.tape_selection_holds();
                    for tape in state.closeout_work.parked_tapes() {
                        holds
                            .0
                            .entry(tape)
                            .or_insert(crate::pool_write::TapeSelectionHold::ParkedDebt);
                    }
                    let mut skips = crate::pool_write::SelectionSkips::default();
                    let recheck_scope = waited_for.map(|id| HashSet::from([id]));
                    let selected =
                        match crate::pool_write::select_tape_in_pool_for_write_session_scoped(
                            &index,
                            &pool_cfg,
                            0,
                            &holds,
                            state.checkpoint_journal_dir.as_path(),
                            recheck_scope.as_ref().unwrap_or(&allowed_tape_uuids),
                            &mut skips,
                        ) {
                            Ok(selected) => selected,
                            // Reselection must not erase the actionable route/fence
                            // diagnostic when no reachable alternative remains.
                            Err(error) => {
                                let reserved = matches!(
                                    error,
                                    crate::SelectTapeError::NoUnreservedWritableTapes { .. }
                                );
                                let no_writable =
                                    matches!(error, crate::SelectTapeError::NoWritableTapes { .. });
                                let mut status =
                                    crate::write_owner::status_from_select_tape_error(error);
                                // Preserve B7's watchable Busy for a finalizing
                                // owner in this pool and physical scope.
                                for (tape, hold) in &holds.0 {
                                    if reserved
                                        && matches!(
                                            hold,
                                            crate::pool_write::TapeSelectionHold::Finalizing
                                        )
                                        && recheck_scope
                                            .as_ref()
                                            .unwrap_or(&allowed_tape_uuids)
                                            .contains(tape)
                                        && index
                                            .get_tape(tape)
                                            .map_err(crate::status_from_state_error)?
                                            .is_some_and(|t| {
                                                t.pool_id.as_deref() == Some(pool_cfg.id.as_str())
                                                    && t.state != "sealed"
                                            })
                                    {
                                        if let Err(busy) = pool.check_finalizing(*tape) {
                                            status = busy;
                                            break;
                                        }
                                    }
                                }
                                if let Some(tape_uuid) = waited_for.take() {
                                    tracing::info!(pool_id = %pool_cfg.id, tape_uuid = %Uuid::from_bytes(tape_uuid), reason = %status, "pool selection skipped tape after closeout; selecting again");
                                    allowed_tape_uuids.remove(&tape_uuid);
                                    route_error = Some(status);
                                    continue;
                                }
                                // A parked refusal can also project recovery_required.
                                // Preserve its diagnostic without relaxing admission gates.
                                for (tape, hold) in &holds.0 {
                                    if no_writable
                                        && matches!(
                                            hold,
                                            crate::pool_write::TapeSelectionHold::ParkedDebt
                                        )
                                        && allowed_tape_uuids.contains(tape)
                                        && index
                                            .get_tape(tape)
                                            .map_err(crate::status_from_state_error)?
                                            .is_some_and(|t| {
                                                t.pool_id.as_deref() == Some(pool_cfg.id.as_str())
                                            })
                                    {
                                        if let Some(refusal) =
                                            state.closeout_work.parked_refusal(*tape)
                                        {
                                            status = refusal;
                                            break;
                                        }
                                    }
                                }
                                skips.log(&pool_cfg.id);
                                return Err(route_error.unwrap_or(status));
                            }
                        };
                    if let Some(hold) = holds.0.get(&selected.tape_uuid).filter(|h| h.waitable()) {
                        tracing::info!(pool_id = %pool_cfg.id, tape_uuid = %Uuid::from_bytes(selected.tape_uuid), reason = hold.reason(), "pool selection waiting for tape closeout");
                        pool.wait_tape_closeout(selected.tape_uuid).await;
                        // Re-enter the same funnel with only the chosen tape. The
                        // closeout may have fenced it or consumed its capacity.
                        waited_for = Some(selected.tape_uuid);
                        continue;
                    }
                    if let Some(library) = located_tapes.get(&selected.tape_uuid) {
                        if let Err(error) = resolve_actor_mount(
                            state,
                            library,
                            &selected.tape_uuid,
                            &HashSet::new(),
                        ) {
                            tracing::info!(pool_id = %pool_cfg.id, tape_uuid = %Uuid::from_bytes(selected.tape_uuid), reason = %error, "pool selection skipped unreachable tape");
                            route_error = Some(error);
                            allowed_tape_uuids.remove(&selected.tape_uuid);
                            waited_for = None;
                            continue;
                        }
                    }
                    // Deterministically exercise the recheck/reservation race.
                    #[cfg(test)]
                    if waited_for.is_some() {
                        let hook = pool.post_wait_reservation_hook.lock().unwrap().take();
                        if let Some(hook) = hook {
                            hook(pool);
                        }
                    }
                    match pool.reserve_tape(selected.tape_uuid) {
                        Ok(reservation) => {
                            deciding_skips = skips;
                            break ReservedWriteDisposition::Writable {
                                selected,
                                reservation,
                            };
                        }
                        Err(err) if crate::drive_pool::TapeBusy::from_status(&err).is_some() => {
                            tracing::info!(pool_id = %pool_cfg.id, tape_uuid = %Uuid::from_bytes(selected.tape_uuid), reason = %err, "pool selection skipped tape after closeout; selecting again");
                            allowed_tape_uuids.remove(&selected.tape_uuid);
                            waited_for = None;
                            route_error = Some(err);
                            continue;
                        }
                        Err(err)
                            if err.code() == tonic::Code::FailedPrecondition
                                && err.message() == "tape is already mounted" =>
                        {
                            continue
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            WriteSessionTarget::PinnedTape {
                tape_uuid,
                required_pool_id,
            } => {
                select_attempts = 1;
                refuse_sealed_tape(&index, *tape_uuid)?;
                // A pinned request joins the same bounded closeout hold as a
                // selected pool tape, but cannot reselect if admission changes.
                pool.wait_tape_closeout(*tape_uuid).await;
                // Own the exact tape before consulting the exceptional post-C
                // admission path. Recovery in this runtime uses the same owner,
                // so it cannot finalize the tape between admission and preflight.
                let reservation = pool.reserve_tape_after_closeout(*tape_uuid).await?;
                let disposition = crate::pool_write::admit_pinned_tape_for_write_session(
                    &index,
                    *tape_uuid,
                    required_pool_id,
                    &pool_cfg,
                    state.checkpoint_journal_dir.as_path(),
                )
                .map_err(crate::write_owner::status_from_pinned_tape_error)?;
                match disposition {
                    crate::pool_write::PinnedWriteDisposition::Writable(selected) => {
                        ReservedWriteDisposition::Writable {
                            selected,
                            reservation,
                        }
                    }
                    crate::pool_write::PinnedWriteDisposition::HostOnlyTerminalRecovery(
                        selected,
                    ) => ReservedWriteDisposition::HostOnlyTerminalRecovery {
                        selected,
                        reservation,
                    },
                }
            }
        };
        let select_elapsed = select_started.elapsed();
        let selected = match &disposition {
            ReservedWriteDisposition::Writable { selected, .. }
            | ReservedWriteDisposition::HostOnlyTerminalRecovery { selected, .. } => selected,
        };
        let tape_uuid = selected.tape_uuid;
        drop(index);
        let mut host_index = Ok::<_, remanence_state::StateError>(state.catalog.write_handle())
            .map_err(|error| Status::internal(error.to_string()))?;
        let host_completion = crate::write_owner::preflight_automatic_terminal_completion(
            &mut host_index,
            crate::write_owner::ManualFinalizePreflightConfig {
                authority: crate::write_owner::TerminalAuthority::from_api(state)?,
                mounted_endpoint: None,
                checkpoint_journal_dir: state.checkpoint_journal_dir.as_path(),
            },
            selected,
            &pool_cfg,
        )?;
        drop(host_index);
        let (selected, _tape_reservation) = match (disposition, host_completion) {
            (
                ReservedWriteDisposition::Writable {
                    selected,
                    reservation,
                },
                false,
            ) => (selected, reservation),
            (ReservedWriteDisposition::Writable { .. }, true)
            | (ReservedWriteDisposition::HostOnlyTerminalRecovery { .. }, true) => {
                return Err(Status::failed_precondition(format!(
                "tape {} completed terminal finalization during host-only open recovery and cannot accept Objects",
                Uuid::from_bytes(tape_uuid)
            )));
            }
            (ReservedWriteDisposition::HostOnlyTerminalRecovery { reservation, .. }, false) => {
                drop(reservation);
                return Err(Status::failed_precondition(format!(
                "tape {} terminal recovery authority changed during host-only preflight; refusing Object admission without media access",
                Uuid::from_bytes(tape_uuid)
            )));
            }
        };
        let library_serial = resolve_tape_library_serial(state, pool, &tape_uuid)?;
        if let Some(expected) = library_constraint.as_deref() {
            if library_serial != expected {
                return Err(Status::failed_precondition(format!(
                "selected tape is in library {library_serial}, not constrained library {expected}"
            )));
            }
        }
        let open_started = Instant::now();
        let resolve_started = Instant::now();
        let (mount, drive_reservation) =
            resolve_and_reserve_actor_mount(state, pool, &library_serial, &tape_uuid).await?;
        let resolve_elapsed = resolve_started.elapsed();
        let drive = pool.drive_tx(&mount.drive_key())?;
        let pool_id_for_diag = pool_cfg.id.clone();
        let mut changer_move_ms = 0.0;
        if let Some(slot) = mount.source_slot {
            let changer_started = Instant::now();
            changer_move_for_caller(
                pool,
                &mount.library_serial,
                slot,
                mount.bay,
                caller_gone.clone(),
            )
            .await?;
            changer_move_ms = crate::diagnostics::duration_ms(changer_started.elapsed());
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        let actor_open_started = Instant::now();
        let open_result: Result<pb::WriteSession, Status> = async {
            drive
                .send(crate::write_owner::DriveCommand::OpenWrite {
                    actor: actor.clone(),
                    pool_cfg,
                    selected,
                    target_kind: target.kind(),
                    needs_drive_load: mount.needs_drive_load,
                    library_serial: mount.library_serial.clone(),
                    barcode: mount.barcode.clone(),
                    source_slot: mount.source_slot,
                    drive_uuid: mount.drive_uuid.clone(),
                    drive_serial: mount.drive_serial.clone(),
                    reply: reply_tx,
                })
                .await
                .map_err(|_| Status::internal("drive actor unavailable"))?;
            reply_rx
                .await
                .map_err(|_| Status::internal("drive actor dropped reply"))?
        }
        .await;
        let actor_open_elapsed = actor_open_started.elapsed();
        let session = match open_result {
            Ok(session) => session,
            Err(err) => {
                if should_compensate_open_mount(&err) {
                    compensate_open_mount_with_return(
                        pool,
                        &mount,
                        crate::motion_status::continuation_return(&err),
                    )
                    .await;
                }
                if matches!(target, WriteSessionTarget::Pool { .. })
                    && !crate::closeout_obligation::transient(&err)
                {
                    tracing::info!(pool_id = %pool_id_for_diag, tape_uuid = %Uuid::from_bytes(tape_uuid), reason = %err, "pool selection skipped tape after admission refusal; selecting again");
                    allowed_tape_uuids.remove(&tape_uuid);
                    route_error = Some(err);
                    drop(drive_reservation);
                    drop(_tape_reservation);
                    continue 'admission;
                }
                return Err(err);
            }
        };
        deciding_skips.log(&pool_id_for_diag);
        let open_elapsed = open_started.elapsed();
        let session_id = uuid_from_proto(&session.session_id, "session_id")?;
        tracing::info!(
            target: "remanence_write_diag",
            phase = "mount_open",
            session_id = %session_id,
            pool_id = %pool_id_for_diag,
            tape_uuid = %Uuid::from_bytes(tape_uuid),
            bay = mount.bay,
            needs_drive_load = mount.needs_drive_load,
            selection_attempts = select_attempts,
            selection_ms = crate::diagnostics::duration_ms(select_elapsed),
            resolve_ms = crate::diagnostics::duration_ms(resolve_elapsed),
            changer_move_ms,
            actor_open_ms = crate::diagnostics::duration_ms(actor_open_elapsed),
            elapsed_ms = crate::diagnostics::duration_ms(open_elapsed),
            "remanence_write_diag",
        );
        pool.set_holder(
            &mount.drive_key(),
            mount.drive_serial.as_deref(),
            "write session",
            session_id,
        );
        pool.record_session(
            session_id,
            crate::write_owner::MountedSession {
                bay: mount.bay,
                library_serial: mount.library_serial.clone(),
                barcode: mount.barcode.clone(),
                home_slot: mount.home_slot,
                tape_uuid,
                drive_uuid: mount.drive_uuid.clone(),
            },
        );
        drive_reservation.disarm();
        // The critical task outlives its RPC handler. Receiving the actor reply here
        // is not evidence that the caller still exists to receive the session ID.
        if caller_gone
            .as_ref()
            .is_some_and(|gone| gone.load(std::sync::atomic::Ordering::SeqCst))
        {
            disconnect_write_session(state, session_id).await?;
            return Err(Status::cancelled("write session open caller disconnected"));
        }
        return Ok(session);
    }
}

/// Inventory constraint used to select the mount for a read-session open.
///
/// Both variants converge on the same drive-actor open path below; the pinned
/// variant changes only mount selection and never bypasses readiness, media
/// fencing, BOT identity proof, or session audit recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReadSessionTarget {
    Tape {
        tape_uuid: TapeUuid,
    },
    LoadedDrive {
        tape_uuid: TapeUuid,
        library_serial: String,
        bay: u16,
    },
}

/// Authenticated manual close-out request before catalog assignment is reread
/// under the shared per-tape owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManualFinalizeTapeAdmission {
    pub(crate) candidate_operation_id: Uuid,
    pub(crate) actor: remanence_state::AuditActor,
    pub(crate) actor_fingerprint: String,
    pub(crate) idempotency_key: Uuid,
    pub(crate) request_fingerprint: [u8; 32],
    pub(crate) tape_uuid: TapeUuid,
    pub(crate) expected_pool_id: Option<String>,
    pub(crate) reason: String,
}

/// Read the terminal index of one exact tape under the same tape/drive owner
/// used by ordinary read sessions. The actor performs only readiness, identity,
/// fixed-read configuration, and read/position commands.
pub(crate) async fn tape_inventory(
    state: &ApiState,
    tape_uuid: TapeUuid,
) -> Result<ReceiverStream<Result<pb::TapeInventoryStreamItem, Status>>, Status> {
    state.drive_pool()?;
    let (stream_tx, stream_rx) = mpsc::channel(16);
    let state = state.clone();
    tokio::spawn(async move {
        let error_tx = stream_tx.clone();
        if let Err(error) = tape_inventory_critical(state, tape_uuid, stream_tx).await {
            let _ = error_tx.send(Err(error)).await;
        }
    });
    Ok(ReceiverStream::new(stream_rx))
}

async fn tape_inventory_critical(
    state: ApiState,
    tape_uuid: TapeUuid,
    stream_tx: mpsc::Sender<Result<pb::TapeInventoryStreamItem, Status>>,
) -> Result<(), Status> {
    let pool = state.drive_pool()?.clone();
    pool.wait_tape_closeout(tape_uuid).await;
    let _tape_reservation = pool.reserve_tape(tape_uuid)?;
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|error| Status::internal(error.to_string()))?;
    let tape = index
        .get_tape(&tape_uuid)
        .map_err(crate::startup_media_readiness::status_from_state_error)?
        .ok_or_else(|| Status::not_found("tape not found"))?;
    if tape.kind != "data" {
        return Err(Status::failed_precondition(format!(
            "tape is a {} cartridge, not a data tape",
            tape.kind
        )));
    }
    let library_serial = resolve_tape_library_serial(&state, &pool, &tape_uuid)?;
    let (mount, drive_reservation) =
        resolve_and_reserve_actor_mount(&state, &pool, &library_serial, &tape_uuid).await?;
    pool.set_internal_holder(
        &mount.drive_key(),
        mount.drive_serial.as_deref(),
        "inventory",
    );
    let drive = pool.drive_tx(&mount.drive_key())?;
    if let Some(slot) = mount.source_slot {
        if let Err(error) = changer_move(&pool, &mount.library_serial, slot, mount.bay).await {
            drop(drive_reservation);
            return Err(error);
        }
    }
    let (reply, response) = oneshot::channel();
    if drive
        .send(crate::write_owner::DriveCommand::TapeInventory {
            tape_uuid,
            needs_drive_load: mount.needs_drive_load,
            library_serial: mount.library_serial.clone(),
            barcode: mount.barcode.clone(),
            source_slot: mount.source_slot,
            drive_serial: mount.drive_serial.clone(),
            stream_tx,
            reply,
        })
        .await
        .is_err()
    {
        compensate_open_mount(&pool, &mount).await;
        drop(drive_reservation);
        return Err(Status::unavailable("drive actor is unavailable"));
    }
    let result = response
        .await
        .map_err(|_| Status::unavailable("drive actor stopped during tape inventory"))?;
    // An error after a slot move can park a load that never harvested.
    if result.is_err() && mount.source_slot.is_some() {
        if let Err(err) = state
            .calibration_store()
            .record_possible_write_recovery(tape_uuid)
        {
            tracing::warn!(
                target: "remanence_calibration",
                tape_uuid = %Uuid::from_bytes(tape_uuid),
                error = %err,
                "tape_inventory_critical parked-cartridge calibration invalidation failed"
            );
        }
    }
    if let Some(home_slot) = mount.home_slot {
        let parked = pool.park_cartridge(crate::write_owner::SeatedCartridge {
            bay: mount.bay,
            library_serial: mount.library_serial,
            barcode: mount.barcode,
            home_slot,
            tape_uuid: Some(tape_uuid),
            prior_session_id: None,
        });
        schedule_idle_dismount(state, parked);
    }
    drop(drive_reservation);
    result
}

/// Run the slow measured-prefix/full-terminal verification under the exact
/// tape owner. Unlike [`tape_inventory`], this walks from BOT and reads every
/// record in all three replicas and both separation extents.
pub(crate) async fn verify_tape_index(
    state: &ApiState,
    tape_uuid: TapeUuid,
    handle: crate::operations::OperationHandle,
    progress: crate::tape_verification::Progress,
) -> Result<crate::write_owner::terminal_inventory::VerifiedTapeIndex, Status> {
    let state = state.clone();
    await_critical_task(
        "verify_tape_index",
        tokio::spawn(async move {
            verify_tape_index_critical(state, tape_uuid, handle, progress).await
        }),
    )
    .await
}

async fn verify_tape_index_critical(
    state: ApiState,
    tape_uuid: TapeUuid,
    handle: crate::operations::OperationHandle,
    progress: crate::tape_verification::Progress,
) -> Result<crate::write_owner::terminal_inventory::VerifiedTapeIndex, Status> {
    let pool = state.drive_pool()?.clone();
    pool.wait_tape_closeout(tape_uuid).await;
    let _tape_reservation = pool.reserve_tape(tape_uuid)?;
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|error| Status::internal(error.to_string()))?;
    let tape = index
        .get_tape(&tape_uuid)
        .map_err(crate::startup_media_readiness::status_from_state_error)?
        .ok_or_else(|| Status::not_found("tape not found"))?;
    if tape.kind != "data" {
        return Err(Status::failed_precondition(format!(
            "tape is a {} cartridge, not a data tape",
            tape.kind
        )));
    }
    let library_serial = resolve_tape_library_serial(&state, &pool, &tape_uuid)?;
    let (mount, drive_reservation) =
        resolve_and_reserve_actor_mount(&state, &pool, &library_serial, &tape_uuid).await?;
    crate::tape_verification::check_cancelled(&handle)?;
    progress.mounted(mount.drive_serial.as_deref(), mount.bay);
    pool.set_holder(
        &mount.drive_key(),
        mount.drive_serial.as_deref(),
        "tape_verification",
        handle.op_id_uuid(),
    );
    let drive = pool.drive_tx(&mount.drive_key())?;
    if let Some(slot) = mount.source_slot {
        if let Err(error) = changer_move(&pool, &mount.library_serial, slot, mount.bay).await {
            drop(drive_reservation);
            return Err(error);
        }
    }
    let (reply, response) = oneshot::channel();
    if drive
        .send(crate::write_owner::DriveCommand::VerifyTapeIndex {
            handle,
            progress,
            tape_uuid,
            needs_drive_load: mount.needs_drive_load,
            library_serial: mount.library_serial.clone(),
            barcode: mount.barcode.clone(),
            source_slot: mount.source_slot,
            drive_serial: mount.drive_serial.clone(),
            reply,
        })
        .await
        .is_err()
    {
        compensate_open_mount(&pool, &mount).await;
        drop(drive_reservation);
        return Err(Status::unavailable("drive actor is unavailable"));
    }
    let result = response
        .await
        .map_err(|_| Status::unavailable("drive actor stopped during tape index verification"))?;
    // D-2b-3: the verdict's `at` names the native reference as it stood when the verification
    // ran. Only the holder of the tape can name it: native writes need the reservation held
    // here, so a reference read after the release could include a write the verification never
    // read. Captured only for a state that records a verdict.
    let result = result.and_then(|(report, mut evidence)| {
        if crate::tape_verification::verdict_outcome(report.state).is_some() {
            if let Some(runtime) = state.catalog.library_runtime() {
                evidence.native_reference = runtime
                    .current_native_reference(tape_uuid)
                    .map_err(|e| Status::failed_precondition(e.to_string()))?;
            }
        }
        Ok((report, evidence))
    });
    // An error after a slot move can park a load that never harvested.
    if result.is_err() && mount.source_slot.is_some() {
        if let Err(err) = state
            .calibration_store()
            .record_possible_write_recovery(tape_uuid)
        {
            tracing::warn!(
                target: "remanence_calibration",
                tape_uuid = %Uuid::from_bytes(tape_uuid),
                error = %err,
                "verify_tape_index_critical parked-cartridge calibration invalidation failed"
            );
        }
    }
    if let Some(home_slot) = mount.home_slot {
        let parked = pool.park_cartridge(crate::write_owner::SeatedCartridge {
            bay: mount.bay,
            library_serial: mount.library_serial,
            barcode: mount.barcode,
            home_slot,
            tape_uuid: Some(tape_uuid),
            prior_session_id: None,
        });
        schedule_idle_dismount(state, parked);
    }
    drop(drive_reservation);
    result
}

/// Shared no-motion admission for daemon and standalone finalization.
pub(crate) fn prepare_manual_finalize_request(
    index: &CatalogIndex,
    mut admission: ManualFinalizeTapeAdmission,
    pool_config: impl Fn(&str) -> Result<remanence_state::TapePoolConfig, Status>,
) -> Result<
    (
        remanence_state::TapeRecord,
        crate::write_owner::ManualFinalizeTapeActorRequest,
    ),
    Status,
> {
    if let Some(runtime) = index.library_runtime() {
        if let Some(accepted) = runtime
            .manual_acceptance_by_request(
                &admission.actor_fingerprint,
                *admission.idempotency_key.as_bytes(),
            )
            .map_err(|e| Status::failed_precondition(format!("manual acceptance lookup: {e}")))?
        {
            if accepted.value.request_fingerprint != admission.request_fingerprint
                || accepted.value.at.tape.uuid != admission.tape_uuid
            {
                return Err(Status::already_exists(
                    crate::write_owner::FINALIZE_TAPE_IDEMPOTENCY_CONFLICT,
                ));
            }
            if accepted.status
                != remanence_state::library_runtime::terminal::ManualAcceptanceStatus::Applied
            {
                return Err(Status::failed_precondition(format!(
                    "manual acceptance is {:?}; no physical work is admitted",
                    accepted.status
                )));
            }
            runtime
                .ensure_manual_operation_continuable(
                    accepted.value.operation,
                    admission.actor.clone(),
                )
                .map_err(|e| Status::failed_precondition(e.to_string()))?;
            admission.candidate_operation_id = Uuid::from_bytes(accepted.value.operation);
        }
    }
    let tape = index
        .get_tape(&admission.tape_uuid)
        .map_err(crate::startup_media_readiness::status_from_state_error)?
        .ok_or_else(|| Status::not_found("tape not found"))?;
    if tape.kind != "data" {
        return Err(Status::failed_precondition(format!(
            "tape is a {} cartridge, not a data tape",
            tape.kind
        )));
    }
    let assignment = index
        .get_tape_assignment_snapshot(&admission.tape_uuid)
        .map_err(crate::startup_media_readiness::status_from_state_error)?
        .ok_or_else(|| Status::not_found("tape assignment vanished"))?;
    match (&assignment.pool_id, &admission.expected_pool_id) {
        (Some(actual), Some(expected)) if actual == expected => {}
        (None, None) => {}
        (Some(actual), None) => {
            return Err(Status::invalid_argument(format!(
                "expected_pool_id is required for pooled tape assigned to {actual:?}"
            )));
        }
        (actual, expected) => {
            return Err(Status::failed_precondition(format!(
                "expected_pool_id {expected:?} does not match current assignment {actual:?}"
            )));
        }
    }
    if index.library_runtime().is_none() {
        if let Some(scope) = index
            .idempotency_scope_record(
                admission.actor_fingerprint.as_str(),
                "finalize_tape",
                admission.idempotency_key,
            )
            .map_err(crate::startup_media_readiness::status_from_state_error)?
        {
            if scope.request_fingerprint.as_slice() != admission.request_fingerprint {
                return Err(Status::already_exists(
                    crate::write_owner::FINALIZE_TAPE_IDEMPOTENCY_CONFLICT,
                ));
            }
            admission.candidate_operation_id = scope.operation_id;
        }
    }
    if !matches!(
        tape.state.as_str(),
        "ready"
            | "ingested"
            | "finalizing"
            | "finalized"
            | "sealed"
            | "finalized_degraded"
            | "recovery_required"
    ) {
        return Err(Status::failed_precondition(format!(
            "tape state {:?} cannot be terminally finalized",
            tape.state
        )));
    }
    let geometry_label = assignment.pool_id.as_deref().unwrap_or("(unpooled)");
    let (block_size, parity_config) =
        crate::pool_write::selected_tape_geometry(&tape, geometry_label)
            .map_err(crate::write_owner::status_from_select_tape_error)?;
    let pool_config = match assignment.pool_id.as_deref() {
        Some(pool_id) => Some(pool_config(pool_id)?),
        None => None,
    };
    let actor_request = crate::write_owner::ManualFinalizeTapeActorRequest {
        candidate_operation_id: admission.candidate_operation_id,
        actor: admission.actor,
        actor_fingerprint: admission.actor_fingerprint,
        idempotency_key: admission.idempotency_key,
        request_fingerprint: admission.request_fingerprint,
        tape_uuid: admission.tape_uuid,
        expected_pool_id: admission.expected_pool_id,
        assignment_generation: assignment.assignment_generation,
        reason: admission.reason,
        block_size,
        parity_config,
        pool_config,
    };
    Ok((tape, actor_request))
}

/// Acquire the same exact-tape owner used by append and dispatch terminal
/// close-out only after the pool assignment and generation have been captured.
/// A conflicting Object/read session therefore returns busy before audit,
/// intent publication, changer motion, or tape motion.
pub(crate) async fn manual_finalize_tape(
    state: &ApiState,
    admission: ManualFinalizeTapeAdmission,
) -> Result<crate::write_owner::ManualFinalizeTapeResult, Status> {
    manual_finalize_tape_with_budget(
        state,
        admission,
        Duration::from_secs(crate::readiness_wait::DEFAULT_OPERATION_READY_WAIT_SECONDS),
    )
    .await
}

/// Share the bounded admission path with deterministic readiness tests.
async fn manual_finalize_tape_with_budget(
    state: &ApiState,
    admission: ManualFinalizeTapeAdmission,
    ready_wait: Duration,
) -> Result<crate::write_owner::ManualFinalizeTapeResult, Status> {
    let (reply, received) = oneshot::channel();
    let state = state.clone();
    tokio::spawn(async move {
        let result = manual_finalize_tape_critical(&state, admission, &reply, ready_wait).await;
        let _ = reply.send(result);
    });
    received
        .await
        .map_err(|_| Status::unavailable("finalization admission task stopped"))?
}

/// Retain physical ownership across caller cancellation until planning cleanup ends.
async fn manual_finalize_tape_critical(
    state: &ApiState,
    admission: ManualFinalizeTapeAdmission,
    reply: &oneshot::Sender<Result<crate::write_owner::ManualFinalizeTapeResult, Status>>,
    _ready_wait: Duration,
) -> Result<crate::write_owner::ManualFinalizeTapeResult, Status> {
    let pool = state.drive_pool()?.clone();
    if pool.mounted_tape_uuids().contains(&admission.tape_uuid) {
        if let Some(reply) = rejoin_accepted_manual_finalization(state, &admission)? {
            return Ok(crate::write_owner::ManualFinalizeTapeResult::Accepted(
                reply,
            ));
        }
    }
    let tape_reservation = match pool.reserve_tape_after_closeout(admission.tape_uuid).await {
        Ok(reservation) => reservation,
        Err(error)
            if (error.code() == tonic::Code::FailedPrecondition
                && error.message() == "tape is already mounted")
                || crate::drive_pool::TapeBusy::from_status(&error).is_some() =>
        {
            if let Some(reply) = rejoin_accepted_manual_finalization(state, &admission)? {
                return Ok(crate::write_owner::ManualFinalizeTapeResult::Accepted(
                    reply,
                ));
            }
            return Ok(crate::write_owner::ManualFinalizeTapeResult::Busy {
                operation_id: crate::drive_pool::TapeBusy::from_status(&error).map(|busy| busy.0),
            });
        }
        Err(error) => return Err(error),
    };
    let tape_reservation = std::sync::Arc::new(tape_reservation);
    let (accepted, actor_request, handle, finalizing) = {
        let _admission = state.operations.readiness_start.lock().unwrap();
        if state
            .readiness_shutdown
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(crate::drive_pool::DaemonShuttingDown::status());
        }
        let mut index = Ok::<_, remanence_state::StateError>(state.catalog.write_handle())
            .map_err(|error| Status::internal(error.to_string()))?;
        let (tape, mut actor_request) =
            prepare_manual_finalize_request(&index, admission, |pool_id| {
                state.pool_config(pool_id)
            })?;
        let prefix = None;
        if reply.is_closed() {
            return Err(Status::cancelled(
                "finalization request dropped before acceptance",
            ));
        }
        if let Some(reply) = crate::write_owner::preflight_manual_finalize_cancellable(
            &mut index,
            crate::write_owner::ManualFinalizePreflightConfig {
                authority: crate::write_owner::TerminalAuthority::from_api(state)?,
                mounted_endpoint: None,
                checkpoint_journal_dir: state.checkpoint_journal_dir.as_path(),
            },
            tape.voltag.as_deref(),
            &mut actor_request,
            prefix.as_ref(),
            || reply.is_closed(),
        )? {
            return Ok(crate::write_owner::ManualFinalizeTapeResult::Accepted(
                reply,
            ));
        }
        let projection = index
            .terminal_finalization(&actor_request.tape_uuid)
            .map_err(crate::startup_media_readiness::status_from_state_error)?
            .ok_or_else(|| {
                Status::internal("durably accepted FinalizeTape has no finalization projection")
            })?;
        let accepted = crate::write_owner::ManualFinalizeTapeActorReply {
            operation_id: actor_request.candidate_operation_id,
            projection,
        };
        drop(index);

        let handle = publish_finalize_attempt(state, &actor_request)?;
        let finalizing = pool.begin_finalizing(
            actor_request.tape_uuid,
            actor_request.candidate_operation_id,
        );
        (accepted, actor_request, handle, finalizing)
    };
    let worker_state = state.clone();
    tokio::spawn(async move {
        let tape_uuid = actor_request.tape_uuid;
        let operation_id = actor_request.candidate_operation_id;
        if let Err(error) = run_started_manual_finalize_worker(
            worker_state,
            pool,
            tape_reservation,
            actor_request,
            Duration::from_secs(crate::readiness_wait::DEFAULT_OPERATION_READY_WAIT_SECONDS),
            handle,
            &finalizing,
        )
        .await
        {
            tracing::error!(
                tape_uuid = %Uuid::from_bytes(tape_uuid),
                %operation_id,
                %error,
                "accepted manual terminal finalization worker stopped before completion"
            );
        }
    });
    Ok(crate::write_owner::ManualFinalizeTapeResult::Accepted(
        accepted,
    ))
}

/// Rejoin only an exact, durably accepted manual operation while its worker
/// owns the tape. Unrelated owners retain the typed BUSY/no-motion result.
fn rejoin_accepted_manual_finalization(
    state: &ApiState,
    admission: &ManualFinalizeTapeAdmission,
) -> Result<Option<crate::write_owner::ManualFinalizeTapeActorReply>, Status> {
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|error| Status::internal(error.to_string()))?;
    let Some(scope) = index
        .idempotency_scope_record(
            admission.actor_fingerprint.as_str(),
            "finalize_tape",
            admission.idempotency_key,
        )
        .map_err(crate::startup_media_readiness::status_from_state_error)?
    else {
        return Ok(None);
    };
    if scope.request_fingerprint.as_slice() != admission.request_fingerprint {
        return Err(Status::already_exists(
            crate::write_owner::FINALIZE_TAPE_IDEMPOTENCY_CONFLICT,
        ));
    }
    let Some(projection) = index
        .terminal_finalization(&admission.tape_uuid)
        .map_err(crate::startup_media_readiness::status_from_state_error)?
    else {
        return Ok(None);
    };
    if projection.operation_id != Some(scope.operation_id) {
        return Ok(None);
    }
    Ok(Some(crate::write_owner::ManualFinalizeTapeActorReply {
        operation_id: scope.operation_id,
        projection,
    }))
}

/// Exercise a manual-finalization worker with a deterministic readiness budget.
#[cfg(test)]
async fn run_manual_finalize_worker_with_budget(
    state: ApiState,
    pool: crate::write_owner::DrivePool,
    _tape_reservation: std::sync::Arc<crate::write_owner::TapeReservation>,
    actor_request: crate::write_owner::ManualFinalizeTapeActorRequest,
    ready_wait: Duration,
) -> Result<(), Status> {
    let handle = start_finalize_attempt(&state, &actor_request)?;
    let finalizing = pool.begin_finalizing(
        actor_request.tape_uuid,
        actor_request.candidate_operation_id,
    );
    run_started_manual_finalize_worker(
        state,
        pool,
        _tape_reservation,
        actor_request,
        ready_wait,
        handle,
        &finalizing,
    )
    .await
}

/// Publish the new attempt before returning acceptance or launching its worker.
#[cfg(test)]
fn start_finalize_attempt(
    state: &ApiState,
    request: &crate::write_owner::ManualFinalizeTapeActorRequest,
) -> Result<crate::operations::OperationHandle, Status> {
    let _admission = state.operations.readiness_start.lock().unwrap();
    if state
        .readiness_shutdown
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err(crate::drive_pool::DaemonShuttingDown::status());
    }
    publish_finalize_attempt(state, request)
}

/// Publish under the caller's shared shutdown admission guard.
fn publish_finalize_attempt(
    state: &ApiState,
    request: &crate::write_owner::ManualFinalizeTapeActorRequest,
) -> Result<crate::operations::OperationHandle, Status> {
    start_accepted_finalize_attempt(state, request)?;
    let handle = state
        .operations
        .register(request.candidate_operation_id, "finalize_tape");
    handle.publish_state(pb::OperationState::Running, &[]);
    Ok(handle)
}

/// Resume an open manual operation without appending Started over a later event.
fn start_accepted_finalize_attempt(
    state: &ApiState,
    request: &crate::write_owner::ManualFinalizeTapeActorRequest,
) -> Result<(), Status> {
    use remanence_state::library_log as lib;
    if let Some(runtime) = state.catalog.library_runtime() {
        let head = runtime
            .start_accepted_finalize_attempt(*request.candidate_operation_id.as_bytes())
            .map_err(|error| Status::failed_precondition(error.to_string()))?
            .ok_or_else(|| {
                Status::failed_precondition("manual finalization operation has no source head")
            })?;
        require_continuable_finalize_head(Some(head))?;
        return Ok(());
    }
    let head = continuable_finalize_head(state, request.candidate_operation_id)?;
    if matches!(head, Some(lib::OperationEvent::Accepted(_)) | None) {
        record_finalize_attempt(
            state,
            request,
            lib::OperationEvent::Started(lib::Unit),
            None,
        )?;
    }
    Ok(())
}

/// Both attempt publishers and recovery admission use the runtime's source head.
fn finalize_operation_head(
    state: &ApiState,
    id: Uuid,
) -> Result<Option<remanence_state::library_log::OperationEvent>, Status> {
    // With no runtime, the existing event recorder refuses production admission.
    // Its test fixtures keep their existing append path; there is no alternate head reader.
    let Some(runtime) = state.catalog.library_runtime() else {
        return Ok(None);
    };
    runtime
        .operation_head(*id.as_bytes())
        .map_err(|error| Status::failed_precondition(error.to_string()))?
        .map(Some)
        .ok_or_else(|| {
            Status::failed_precondition("manual finalization operation has no source head")
        })
}

/// A closed operation cannot authorize another attempt or overwrite its live result.
fn continuable_finalize_head(
    state: &ApiState,
    id: Uuid,
) -> Result<Option<remanence_state::library_log::OperationEvent>, Status> {
    require_continuable_finalize_head(finalize_operation_head(state, id)?)
}

/// Apply the same terminal refusal to a head read or an atomic Started decision.
fn require_continuable_finalize_head(
    head: Option<remanence_state::library_log::OperationEvent>,
) -> Result<Option<remanence_state::library_log::OperationEvent>, Status> {
    use remanence_state::library_log::OperationEvent;
    if matches!(
        head,
        None | Some(
            OperationEvent::Accepted(_)
                | OperationEvent::Started(_)
                | OperationEvent::CancelRequested(_)
                | OperationEvent::CancellationRejected(_)
        )
    ) {
        Ok(head)
    } else {
        Err(
            crate::closeout_obligation::RetryCause::Operator.attach(Status::failed_precondition(
                format!("manual finalization operation is already terminal: {head:?}"),
            )),
        )
    }
}

/// Run an attempt whose durable and live RUNNING state is already visible.
async fn run_started_manual_finalize_worker(
    state: ApiState,
    pool: crate::write_owner::DrivePool,
    _tape_reservation: std::sync::Arc<crate::write_owner::TapeReservation>,
    actor_request: crate::write_owner::ManualFinalizeTapeActorRequest,
    ready_wait: Duration,
    handle: crate::operations::OperationHandle,
    finalizing: &crate::drive_pool::ClosingGuard,
) -> Result<(), Status> {
    let id = actor_request.candidate_operation_id;
    let mut deadline = None;
    let result: Result<(), Status> = async {
        loop {
            match manual_finalize_attempt(state.clone(), pool.clone(), actor_request.clone()).await
            {
                Ok(()) => break Ok(()),
                Err(error) => {
                    crate::readiness_wait::wait_after_refusal(
                        &state,
                        &handle,
                        error,
                        ready_wait,
                        &mut deadline,
                    )
                    .await?
                }
            }
        }
    }
    .await;
    finalizing.clear_finalizing();
    let head = match finalize_operation_head(&state, id) {
        Ok(head) => head,
        Err(error) => {
            tracing::warn!(operation_id = %id, %error, "manual finalization head read failed after attempt");
            if result.is_ok() {
                let summary = format!(
                    "the attempt ended, but the finalization's state could not be read: {}. Rerun with the same idempotency key to follow it.",
                    error.message()
                );
                handle.publish_failed(&summary, &[("attempt", "unread")]);
                return Err(error);
            }
            // Preserve the stopped attempt's code, details and retry metadata below.
            None
        }
    };
    match &head {
        Some(
            remanence_state::library_log::OperationEvent::Finished(_)
            | remanence_state::library_log::OperationEvent::CompletedAfterCancel(_),
        ) => {
            if let Err(error) = result {
                tracing::warn!(operation_id = %id, %error, "manual finalization attempt errored after durable completion");
            }
            handle.publish_state(pb::OperationState::Succeeded, &[]);
            return Ok(());
        }
        Some(
            remanence_state::library_log::OperationEvent::Failed(_)
            | remanence_state::library_log::OperationEvent::CancelledBeforeDispatch(_),
        ) => {
            let summary = format!("manual finalization operation is already closed: {head:?}");
            let error = result
                .err()
                .unwrap_or_else(|| Status::failed_precondition(summary.clone()));
            handle.publish_failed(&summary, &[]);
            return Err(crate::closeout_obligation::RetryCause::Operator.attach(error));
        }
        _ => {}
    }
    if matches!(
        head,
        Some(remanence_state::library_log::OperationEvent::CompletionUnknown(_))
    ) {
        let reason = result
            .as_ref()
            .err()
            .map_or("the terminal tail could not be proved", |error| {
                error.message()
            });
        let summary = format!(
            "finalization completion is unknown: {reason}. The tape needs operator recovery."
        );
        handle.publish_completion_unknown(&summary, &[]);
        return result.map_err(|error| {
            crate::closeout_obligation::RetryCause::Operator.attach(
                Status::with_details_and_metadata(
                    error.code(),
                    summary,
                    error.details().to_vec().into(),
                    error.metadata().clone(),
                ),
            )
        });
    }
    match result {
        Ok(()) => {
            handle.publish_state(pb::OperationState::Succeeded, &[]);
            Ok(())
        }
        Err(error) => {
            let summary = format!(
                "this attempt stopped: {}. The finalization stays accepted; the daemon retries when a drive is ready. Rerun with the same idempotency key to follow it.",
                error.message()
            );
            handle.publish_failed(&summary, &[("attempt", "stopped")]);
            Err(Status::with_details_and_metadata(
                error.code(),
                summary,
                error.details().to_vec().into(),
                error.metadata().clone(),
            ))
        }
    }
}

/// Persist attempt state independently of the durable finalization intent.
fn record_finalize_attempt(
    state: &ApiState,
    request: &crate::write_owner::ManualFinalizeTapeActorRequest,
    event: remanence_state::library_log::OperationEvent,
    summary: Option<&str>,
) -> Result<(), Status> {
    if let Some(runtime) = state.catalog.library_runtime() {
        return runtime
            .record_operation_event(
                *request.candidate_operation_id.as_bytes(),
                remanence_state::library_log::OperationKind::FinalizeTape,
                event,
                remanence_state::AuditActor::System,
            )
            .map_err(|error| Status::failed_precondition(error.to_string()));
    }
    #[cfg(not(test))]
    {
        let _ = summary;
        Err(Status::failed_precondition(
            "manual finalization requires shared library authority",
        ))
    }
    #[cfg(test)]
    {
        let event = crate::operation_source::fixture_event(&event);
        let mut detail = std::collections::BTreeMap::from([
            (
                "finalize_attempt".into(),
                ciborium::value::Value::Bool(true),
            ),
            (
                "tape_uuid".into(),
                ciborium::value::Value::Bytes(request.tape_uuid.to_vec()),
            ),
            (
                "actor_fingerprint".into(),
                ciborium::value::Value::Text(request.actor_fingerprint.clone()),
            ),
        ]);
        if let Some(summary) = summary {
            detail.insert(
                "error_summary".into(),
                ciborium::value::Value::Text(summary.into()),
            );
        }
        crate::audit_projection::append_operation_audit(
            &mut {
                let mut index = state.catalog.write_handle();
                if let Some(pool) = &state.drive_pool {
                    index.set_readiness_observer(pool.readiness_wake.clone());
                }
                index
            },
            state.audit_dir.as_ref(),
            state.audit_fsync,
            &state.audit_append_lock,
            crate::audit_projection::OperationAuditInput {
                actor: remanence_state::AuditActor::System,
                operation_id: request.candidate_operation_id,
                operation_kind: "finalize_tape",
                event,
                subject_kind: "tape",
                subject_id: Some(Uuid::from_bytes(request.tape_uuid).to_string()),
                idempotency_key: Some(request.idempotency_key),
                detail,
            },
        )
    }
}

/// Try the session open and physical finalization with one drive reservation.
async fn manual_finalize_attempt(
    state: ApiState,
    pool: crate::write_owner::DrivePool,
    mut actor_request: crate::write_owner::ManualFinalizeTapeActorRequest,
) -> Result<(), Status> {
    let mut bay_reserved = false;
    let result = async {
        let tape_uuid = actor_request.tape_uuid;
        let mut index = Ok::<_, remanence_state::StateError>(state.catalog.write_handle())
            .map_err(|error| Status::internal(error.to_string()))?;
        let barcode = index
            .get_tape(&tape_uuid)
            .map_err(crate::startup_media_readiness::status_from_state_error)?
            .and_then(|tape| tape.voltag);
        if crate::write_owner::preflight_manual_finalize_tape(
            &mut index,
            crate::write_owner::ManualFinalizePreflightConfig {
                authority: crate::write_owner::TerminalAuthority::from_api(&state)?,
                mounted_endpoint: None,
                checkpoint_journal_dir: state.checkpoint_journal_dir.as_path(),
            },
            barcode.as_deref(),
            &mut actor_request,
        )?
        .is_some()
        {
            return Ok(());
        }
        drop(index);
        let library_serial = resolve_tape_library_serial(&state, &pool, &tape_uuid)?;
        let (mount, drive_reservation, ()) = resolve_and_reserve_actor_mount_with_resource_inner(
            &state,
            &pool,
            library_serial.as_str(),
            &tape_uuid,
            || Ok(()),
            None,
            Some(&mut bay_reserved),
        )
        .await?;
        pool.set_holder(
            &mount.drive_key(),
            mount.drive_serial.as_deref(),
            "finalize_tape",
            actor_request.candidate_operation_id,
        );
        let drive = pool.drive_tx(&mount.drive_key())?;
        if let Some(slot) = mount.source_slot {
            if let Err(error) = changer_move(&pool, &mount.library_serial, slot, mount.bay).await {
                drop(drive_reservation);
                return Err(error);
            }
        }
        let (reply, response) = oneshot::channel();
        let command = crate::write_owner::DriveCommand::FinalizeTape {
            request: actor_request,
            needs_drive_load: mount.needs_drive_load,
            library_serial: mount.library_serial.clone(),
            barcode: mount.barcode.clone(),
            source_slot: mount.source_slot,
            drive_uuid: mount.drive_uuid.clone(),
            drive_serial: mount.drive_serial.clone(),
            reply,
        };
        if drive.send(command).await.is_err() {
            compensate_open_mount(&pool, &mount).await;
            drop(drive_reservation);
            return Err(Status::unavailable("drive actor is unavailable"));
        }
        let result = response
            .await
            .map_err(|_| Status::unavailable("drive actor stopped during tape finalization"))?;
        if let Some(home_slot) = mount.home_slot {
            let parked = pool.park_cartridge(crate::write_owner::SeatedCartridge {
                bay: mount.bay,
                library_serial: mount.library_serial,
                barcode: mount.barcode,
                home_slot,
                tape_uuid: Some(tape_uuid),
                prior_session_id: None,
            });
            schedule_idle_dismount(state.clone(), parked);
        }
        drop(drive_reservation);
        result.map(|_| ())
    }
    .await;
    result.map_err(|error| {
        if bay_reserved
            && error.metadata().get("remanence-retry").is_none()
            && crate::readiness_wait::ReadinessFence::from_status(&error).is_none()
            && crate::drive_pool::TapeBusy::from_status(&error).is_none()
            && !crate::drive_pool::DaemonShuttingDown::is_status(&error)
            && crate::closeout_obligation::transient(&error)
        {
            crate::closeout_obligation::RetryCause::Media.attach(error)
        } else {
            error
        }
    })
}

/// Resume every terminal finalization that was durable when the process
/// stopped, including accepted manual operations whose callers disconnected.
pub(crate) fn spawn_startup_terminal_recoveries(state: ApiState) {
    crate::closeout_obligation::spawn(state);
}

/// Recheck merged debt under native ownership, then reuse the existing actor routes.
pub(crate) async fn service_closeout_obligation(
    state: &ApiState,
    tape_uuid: TapeUuid,
    incarnation: u64,
) -> Result<(), Status> {
    let preparing = state.clone();
    let prepared = tokio::task::spawn_blocking(move || -> Result<_, Status> {
        let state = &preparing;
        let pool = state.drive_pool()?.clone();
        let (_closing, tape_reservation) =
            pool.reserve_worker_tape(tape_uuid).inspect_err(|error| {
                if !crate::drive_pool::DaemonShuttingDown::is_status(error) {
                    tracing::warn!(tape_uuid = %Uuid::from_bytes(tape_uuid), %error,
                    "closeout worker reservation refused; skipping attempt");
                }
            })?;
        let mut index = {
            let mut index = state.catalog.write_handle();
            if let Some(pool) = &state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        };
        if index
            .get_tape(&tape_uuid)
            .map_err(status_from_state_error)?
            .is_none_or(|t| t.state == "retired")
        {
            return Ok(None);
        }
        if index
            .tape_io_is_fenced(Some(&tape_uuid), None, None)
            .map_err(status_from_state_error)?
        {
            return Err(crate::closeout_obligation::RetryCause::Operator.attach(
                Status::failed_precondition("terminal recovery blocked by active tape-I/O fence"),
            ));
        }
        // Resolve only within configured library/drive ownership, before dispatch.
        let library = resolve_tape_library_serial(state, &pool, &tape_uuid)?;
        let _library_attempt = state.closeout_work.reserve_library(&library)?;
        let route = resolve_actor_mount(state, &library, &tape_uuid, &HashSet::new())?;
        let mount = match &route {
            ActorMountPlan::Ready(mount) | ActorMountPlan::Evict { mount, .. } => mount,
        };
        pool.drive_tx(&mount.drive_key())?;
        let journal = remanence_state::TapeAuthority::open(
            state.checkpoint_journal_dir.as_ref(),
            tape_uuid,
            state.index_path.as_ref(),
        )
        .map_err(status_from_state_error)?;
        let mut lease = journal
            .acquire_exclusive_for_terminal_recovery()
            .map_err(status_from_state_error)?;
        let snapshot = lease.freeze().map_err(status_from_state_error)?;
        let summary = snapshot.tape_summary();
        if summary.incarnation != incarnation {
            return Ok(None);
        }
        let closeout = summary.closeout_due();
        let finalize = !summary.sealed
            && (summary.seal_due.is_some()
                || summary.finalization.as_ref().is_some_and(|p| !p.prepared));
        let intent =
            remanence_state::authority::TapeAuthoritySnapshot::finalization(&snapshot).cloned();
        index
            .project_tape_log(&snapshot)
            .map_err(status_from_state_error)?;
        // A scan can queue this tape while a request owns finalization. Once
        // sealed, its retained manual intent must not restart the operation.
        // The dispatcher refreshes native debt and removes the stale entry.
        if summary.sealed {
            return Ok(None);
        }
        // Cold replay may have overlapped shutdown. Reconciliation can retire or
        // accept a native preparation even before any motion or attempt.
        if state
            .readiness_shutdown
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(crate::drive_pool::DaemonShuttingDown::status());
        }
        if let Some(intent) = intent.as_ref().filter(|i| i.manual.is_some()) {
            if !crate::write_owner::reconcile_manual_terminal_acceptance(
                &index, &mut lease, intent,
            )? {
                return Ok(None);
            }
        }
        let _admission = state.operations.readiness_start.lock().unwrap();
        if state
            .readiness_shutdown
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(crate::drive_pool::DaemonShuttingDown::status());
        }
        let mut _finalization_operation = None;
        let terminal_handle = if finalize || intent.as_ref().is_some_and(|i| i.manual.is_some()) {
            let id = intent
                .as_ref()
                .and_then(|i| i.manual.as_ref())
                .map_or_else(Uuid::new_v4, |m| Uuid::from_bytes(m.operation_id));
            if intent.as_ref().is_some_and(|i| i.manual.is_some()) {
                continuable_finalize_head(state, id)?;
            }
            _finalization_operation = Some(
                journal
                    .finalization_operation(id)
                    .map_err(status_from_state_error)?,
            );
            _closing.finalizing(id);
            let handle = state.operations.register(id, "finalize_tape");
            handle.publish_state(pb::OperationState::Running, &[("phase", "recovery")]);
            Some(handle)
        } else {
            None
        };
        drop(_admission);
        #[cfg(test)]
        run_startup_terminal_lease_hook(tape_uuid);
        drop(lease);
        drop(index);
        Ok(Some((
            pool,
            _closing,
            tape_reservation,
            _library_attempt,
            _finalization_operation,
            terminal_handle,
            intent,
            finalize,
            closeout,
        )))
    })
    .await
    .map_err(|e| Status::internal(format!("maintenance admission task: {e}")))??;
    let Some((
        pool,
        _closing,
        tape_reservation,
        _library_attempt,
        _finalization_operation,
        terminal_handle,
        intent,
        finalize,
        closeout,
    )) = prepared
    else {
        return Ok(());
    };
    if finalize || intent.as_ref().is_some_and(|i| i.manual.is_some()) {
        let result = if let Some(intent) = intent.as_ref().filter(|i| i.manual.is_some()) {
            recover_manual_terminal_tape(
                state,
                &pool,
                tape_reservation,
                intent,
                terminal_handle.as_ref().unwrap().clone(),
                &_closing,
            )
            .await
        } else {
            recover_automatic_terminal_tape(state, &pool, tape_reservation, tape_uuid).await
        };
        _closing.clear_finalizing();
        // Manual recovery publishes its terminal state itself. Early recovery
        // refusals and automatic recovery still need this outer publication.
        if let Some(handle) = terminal_handle.filter(|_| {
            state.operations.is_live(
                &intent
                    .as_ref()
                    .and_then(|i| i.manual.as_ref())
                    .map_or_else(Uuid::nil, |m| Uuid::from_bytes(m.operation_id)),
            ) || intent.as_ref().is_none_or(|i| i.manual.is_none())
        }) {
            match &result {
                Ok(()) => {
                    handle.publish_state(pb::OperationState::Succeeded, &[("phase", "complete")])
                }
                Err(error) => handle.publish_failed(error.message(), &[("phase", "recovery")]),
            }
        }
        result
    } else if closeout {
        closeout_worker_attempt(state, tape_uuid, Some(tape_reservation)).await
    } else {
        Ok(())
    }
}

/// Pair each worker closeout attempt, including failures before actor dispatch.
pub(crate) async fn closeout_worker_attempt(
    state: &ApiState,
    tape_uuid: TapeUuid,
    tape_reservation: Option<crate::write_owner::TapeReservation>,
) -> Result<(), Status> {
    let progress = {
        let _admission = state.operations.readiness_start.lock().unwrap();
        if state
            .readiness_shutdown
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(crate::drive_pool::DaemonShuttingDown::status());
        }
        let progress = crate::closeout_progress::CloseoutProgress::for_owner(
            &crate::write_owner::TerminalAuthority::from_api(state)?,
            tape_uuid,
            true,
        )?;
        progress.record(
            &mut {
                let mut index = state.catalog.write_handle();
                if let Some(pool) = &state.drive_pool {
                    index.set_readiness_observer(pool.readiness_wake.clone());
                }
                index
            },
            &crate::write_owner::TerminalAuthority::from_api(state)?,
            crate::closeout_progress::CloseoutEvent::Started,
            None,
        )?;
        progress
    };
    let result =
        closeout_tape_reserved(state, tape_uuid, None, progress.clone(), tape_reservation).await;
    let (event, reason) = match &result {
        Ok(()) => (crate::closeout_progress::CloseoutEvent::Finished, None),
        Err(error) => (crate::closeout_progress::CloseoutEvent::Failed, Some(error)),
    };
    let audit = ({
        let mut index = state.catalog.write_handle();
        if let Some(pool) = &state.drive_pool {
            index.set_readiness_observer(pool.readiness_wake.clone());
        }
        Ok::<_, tonic::Status>(index)
    })
    .and_then(|mut index| {
        progress.record(
            &mut index,
            &crate::write_owner::TerminalAuthority::from_api(state)?,
            event,
            reason,
        )
    });
    if let Err(error) = &audit {
        tracing::warn!(%error, operation_id = %progress.id, "closeout terminal audit failed");
    }
    result.and(audit)
}

/// One-shot pause for one tape, taken while startup recovery holds that
/// tape's exclusive log lease. A process-wide slot, because startup recovery
/// runs on whichever runtime worker the scheduler picks.
#[cfg(test)]
type StartupTerminalLeaseHook = (TapeUuid, Box<dyn FnOnce() + Send>);

#[cfg(test)]
static STARTUP_TERMINAL_LEASE_HOOK: std::sync::Mutex<Option<StartupTerminalLeaseHook>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn run_startup_terminal_lease_hook(tape_uuid: TapeUuid) {
    let hook = {
        let mut slot = STARTUP_TERMINAL_LEASE_HOOK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match slot.take() {
            Some((hooked, hook)) if hooked == tape_uuid => Some(hook),
            other => {
                *slot = other;
                None
            }
        }
    };
    if let Some(hook) = hook {
        hook();
    }
}

/// Reconstruct an accepted manual operation exclusively from durable intent
/// and current guarded catalog/config data, then resume its physical tail
/// under the exact-tape ownership startup recovery took before its log peek.
async fn recover_manual_terminal_tape(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    tape_reservation: crate::write_owner::TapeReservation,
    intent: &remanence_state::authority::AuthorityFinalization,
    handle: crate::operations::OperationHandle,
    finalizing: &crate::drive_pool::ClosingGuard,
) -> Result<(), Status> {
    let request = manual_finalize_request_from_intent(state, intent)?;
    start_accepted_finalize_attempt(state, &request)?;
    run_started_manual_finalize_worker(
        state.clone(),
        pool.clone(),
        std::sync::Arc::new(tape_reservation),
        request,
        Duration::from_secs(crate::readiness_wait::DEFAULT_OPERATION_READY_WAIT_SECONDS),
        handle,
        finalizing,
    )
    .await
}

/// Rehydrate the original exact request without trusting transient process
/// memory or synthesizing a new operation identity.
fn manual_finalize_request_from_intent(
    state: &ApiState,
    intent: &remanence_state::authority::AuthorityFinalization,
) -> Result<crate::write_owner::ManualFinalizeTapeActorRequest, Status> {
    let manual = intent.manual.as_ref().ok_or_else(|| {
        Status::failed_precondition("startup manual recovery intent has no operation identity")
    })?;
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|error| Status::internal(error.to_string()))?;
    let tape = index
        .get_tape(&intent.tape_uuid)
        .map_err(crate::startup_media_readiness::status_from_state_error)?
        .ok_or_else(|| Status::not_found("manual terminal-recovery tape not found"))?;
    let assignment = index
        .get_tape_assignment_snapshot(&intent.tape_uuid)
        .map_err(crate::startup_media_readiness::status_from_state_error)?
        .ok_or_else(|| Status::not_found("manual terminal-recovery assignment vanished"))?;
    if assignment.pool_id != manual.assigned_pool_id
        || assignment.assignment_generation != manual.assignment_generation
    {
        return Err(Status::failed_precondition(
            "manual terminal-recovery assignment no longer matches durable admission",
        ));
    }
    let geometry_label = assignment.pool_id.as_deref().unwrap_or("(unpooled)");
    let (block_size, parity_config) =
        crate::pool_write::selected_tape_geometry(&tape, geometry_label)
            .map_err(crate::write_owner::status_from_select_tape_error)?;
    let pool_config = match manual.expected_pool_id.as_deref() {
        Some(pool_id) => Some(state.pool_config(pool_id)?),
        None => None,
    };
    Ok(crate::write_owner::ManualFinalizeTapeActorRequest {
        candidate_operation_id: Uuid::from_bytes(manual.operation_id),
        actor: remanence_state::AuditActor::System,
        actor_fingerprint: manual.actor_fingerprint.clone(),
        idempotency_key: Uuid::from_bytes(manual.idempotency_key),
        request_fingerprint: manual.request_fingerprint,
        tape_uuid: intent.tape_uuid,
        expected_pool_id: manual.expected_pool_id.clone(),
        assignment_generation: manual.assignment_generation,
        reason: manual.reason.clone(),
        block_size,
        parity_config,
        pool_config,
    })
}

async fn recover_automatic_terminal_tape(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    _tape_reservation: crate::write_owner::TapeReservation,
    tape_uuid: TapeUuid,
) -> Result<(), Status> {
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|error| Status::internal(error.to_string()))?;
    if index
        .tape_io_is_fenced(Some(&tape_uuid), None, None)
        .map_err(status_from_state_error)?
    {
        return Err(crate::closeout_obligation::RetryCause::Operator.attach(
            Status::failed_precondition("terminal recovery blocked by active tape-I/O fence"),
        ));
    }
    let tape = index
        .get_tape(&tape_uuid)
        .map_err(crate::startup_media_readiness::status_from_state_error)?
        .ok_or_else(|| Status::not_found("terminal-recovery tape not found"))?;
    let pool_id = tape.pool_id.as_deref().ok_or_else(|| {
        Status::failed_precondition(
            "automatic terminal recovery requires the original pool assignment",
        )
    })?;
    let pool_cfg = state.pool_config(pool_id)?;
    let (block_size, parity_config) = crate::pool_write::selected_tape_geometry(&tape, pool_id)
        .map_err(crate::write_owner::status_from_select_tape_error)?;
    let selected = crate::SelectedTape {
        standalone_endpoint: None,
        pool_id: pool_id.to_string(),
        tape_uuid,
        block_size,
        parity_config,
    };
    drop(index);
    let mut host_index = Ok::<_, remanence_state::StateError>(state.catalog.write_handle())
        .map_err(|error| Status::internal(error.to_string()))?;
    if crate::write_owner::preflight_automatic_terminal_completion(
        &mut host_index,
        crate::write_owner::ManualFinalizePreflightConfig {
            authority: crate::write_owner::TerminalAuthority::from_api(state)?,
            mounted_endpoint: None,
            checkpoint_journal_dir: state.checkpoint_journal_dir.as_path(),
        },
        &selected,
        &pool_cfg,
    )? {
        return Ok(());
    }
    drop(host_index);
    let library_serial = resolve_tape_library_serial(state, pool, &tape_uuid)?;
    let (mount, drive_reservation) =
        resolve_and_reserve_actor_mount(state, pool, &library_serial, &tape_uuid).await?;
    let drive = pool.drive_tx(&mount.drive_key())?;
    if let Some(slot) = mount.source_slot {
        if let Err(error) = changer_move(pool, &mount.library_serial, slot, mount.bay).await {
            drop(drive_reservation);
            return Err(error);
        }
    }
    let (reply, response) = oneshot::channel();
    if drive
        .send(crate::write_owner::DriveCommand::OpenWrite {
            actor: remanence_state::AuditActor::System,
            pool_cfg,
            selected,
            target_kind: pb::write_session::TargetKind::WriteSessionTargetKindPinnedTape,
            needs_drive_load: mount.needs_drive_load,
            library_serial: mount.library_serial.clone(),
            barcode: mount.barcode.clone(),
            source_slot: mount.source_slot,
            drive_uuid: mount.drive_uuid.clone(),
            drive_serial: mount.drive_serial.clone(),
            reply,
        })
        .await
        .is_err()
    {
        compensate_open_mount(pool, &mount).await;
        drop(drive_reservation);
        return Err(Status::unavailable(
            "drive actor is unavailable for automatic terminal recovery",
        ));
    }
    let actor_result = response.await.map_err(|_| {
        Status::unavailable("drive actor stopped during automatic terminal recovery")
    })?;
    if let Some(home_slot) = mount.home_slot {
        let parked = pool.park_cartridge(crate::write_owner::SeatedCartridge {
            bay: mount.bay,
            library_serial: mount.library_serial,
            barcode: mount.barcode,
            home_slot,
            tape_uuid: Some(tape_uuid),
            prior_session_id: None,
        });
        schedule_idle_dismount(state.clone(), parked);
    }
    drop(drive_reservation);

    let projection = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|error| Status::internal(error.to_string()))?
        .terminal_finalization(&tape_uuid)
        .map_err(crate::startup_media_readiness::status_from_state_error)?;
    if projection.is_some_and(|projection| {
        projection.outcome == remanence_state::TerminalFinalizationOutcome::Finalized
    }) {
        return Ok(());
    }
    match actor_result {
        Ok(_) => Err(Status::internal(
            "automatic terminal recovery unexpectedly opened an Object session",
        )),
        Err(error) => Err(error),
    }
}

impl ReadSessionTarget {
    pub(crate) fn tape_uuid(&self) -> TapeUuid {
        match self {
            Self::Tape { tape_uuid } | Self::LoadedDrive { tape_uuid, .. } => *tape_uuid,
        }
    }
}

pub(crate) async fn open_read_session(
    state: &ApiState,
    target: ReadSessionTarget,
    resume_target: Option<crate::write_owner::ReadResumeTarget>,
) -> Result<pb::ReadSession, Status> {
    let state = state.clone();
    await_critical_task(
        "open_read_session",
        tokio::spawn(async move { open_read_session_critical(state, target, resume_target).await }),
    )
    .await
}

async fn open_read_session_critical(
    state: ApiState,
    target: ReadSessionTarget,
    resume_target: Option<crate::write_owner::ReadResumeTarget>,
) -> Result<pb::ReadSession, Status> {
    let pool = state.drive_pool()?.clone();
    let tape_uuid = target.tape_uuid();
    pool.wait_tape_closeout(tape_uuid).await;
    let _tape_reservation = pool.reserve_tape(tape_uuid)?;
    let (mount, drive_reservation) = match target {
        ReadSessionTarget::Tape { .. } => {
            let library_serial = resolve_tape_library_serial(&state, &pool, &tape_uuid)?;
            resolve_and_reserve_actor_mount(&state, &pool, &library_serial, &tape_uuid).await?
        }
        ReadSessionTarget::LoadedDrive {
            library_serial,
            bay,
            ..
        } => {
            let drive_key = crate::drive_pool::DriveKey::new(library_serial.clone(), bay);
            let reservation = pool.reserve_drive(&drive_key)?;
            let mount = resolve_pinned_actor_mount(&state, &library_serial, bay, &tape_uuid)?;
            ensure_actor_mount_media_readiness_admitted(&state, &library_serial, &mount)?;
            (mount, reservation)
        }
    };
    open_read_session_on_mount(
        &state,
        &pool,
        mount,
        drive_reservation,
        tape_uuid,
        resume_target,
    )
    .await
}

async fn open_read_session_on_mount(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    mount: ActorMount,
    drive_reservation: crate::write_owner::DriveReservation,
    tape_uuid: TapeUuid,
    resume_target: Option<crate::write_owner::ReadResumeTarget>,
) -> Result<pb::ReadSession, Status> {
    let drive = pool.drive_tx(&mount.drive_key())?;
    if let Some(slot) = mount.source_slot {
        changer_move(pool, &mount.library_serial, slot, mount.bay).await?;
    }
    let (reply_tx, reply_rx) = oneshot::channel();
    let open_result: Result<pb::ReadSession, Status> = async {
        drive
            .send(crate::write_owner::DriveCommand::OpenRead {
                tape_uuid,
                needs_drive_load: mount.needs_drive_load,
                library_serial: mount.library_serial.clone(),
                barcode: mount.barcode.clone(),
                source_slot: mount.source_slot,
                drive_uuid: mount.drive_uuid.clone(),
                drive_serial: mount.drive_serial.clone(),
                resume_target,
                daemon_epoch: state.daemon_epoch,
                reply: reply_tx,
            })
            .await
            .map_err(|_| Status::internal("drive actor unavailable"))?;
        reply_rx
            .await
            .map_err(|_| Status::internal("drive actor dropped reply"))?
    }
    .await;
    let session = match open_result {
        Ok(session) => session,
        Err(err) => {
            if should_compensate_open_mount(&err) {
                compensate_open_mount_with_return(
                    pool,
                    &mount,
                    crate::motion_status::continuation_return(&err),
                )
                .await;
            }
            return Err(err);
        }
    };
    let session_id = uuid_from_proto(&session.session_id, "session_id")?;
    pool.set_holder(
        &mount.drive_key(),
        mount.drive_serial.as_deref(),
        "read session",
        session_id,
    );
    pool.record_session(
        session_id,
        crate::write_owner::MountedSession {
            bay: mount.bay,
            library_serial: mount.library_serial.clone(),
            barcode: mount.barcode.clone(),
            home_slot: mount.home_slot,
            tape_uuid,
            drive_uuid: mount.drive_uuid.clone(),
        },
    );
    drive_reservation.disarm();
    Ok(session)
}

pub(crate) struct AppendFinishRequest {
    pub(crate) spool_path: std::path::PathBuf,
    pub(crate) content_sha256: [u8; 32],
    pub(crate) received_bytes: u64,
    pub(crate) staging_reason: &'static str,
    pub(crate) mtime: Option<String>,
    pub(crate) archive_path: std::path::PathBuf,
    pub(crate) caller_object_id: String,
    pub(crate) expected_content_sha256: Option<[u8; 32]>,
    pub(crate) expected_object_id: Option<[u8; 16]>,
    pub(crate) input_kind: crate::WriteObjectInputKind,
}

pub(crate) async fn append_finish(
    state: &ApiState,
    session_id: Uuid,
    request: AppendFinishRequest,
) -> Result<pb::ObjectRecord, Status> {
    let pool = state.drive_pool()?.clone();
    let mounted = pool.append_session(session_id)?;
    let drive = pool.drive_tx(&mounted.drive_key())?;
    let live_write_counter = mounted
        .drive_uuid
        .as_deref()
        .map(|drive_uuid| state.drive_counters(drive_uuid));
    let (reply_tx, reply_rx) = oneshot::channel();
    drive
        .send(crate::write_owner::DriveCommand::AppendFinish {
            session_id,
            source: crate::WriteObjectSource::Spool {
                path: request.spool_path,
                mtime: request.mtime,
                content_sha256: request.content_sha256,
                received_bytes: request.received_bytes,
                staging_reason: request.staging_reason,
            },
            archive_path: request.archive_path,
            caller_object_id: request.caller_object_id,
            expected_content_sha256: request.expected_content_sha256,
            expected_object_id: request.expected_object_id,
            representation: crate::PoolWriteRepresentation::Plaintext,
            input_kind: request.input_kind,
            live_write_counter,
            reply: reply_tx,
        })
        .await
        .map_err(|_| Status::internal("drive actor unavailable"))?;
    let outcome = reply_rx
        .await
        .map_err(|_| Status::internal("drive actor dropped reply"))??;
    Ok(outcome.record)
}

pub(crate) async fn append_streamed(
    state: &ApiState,
    session_id: Uuid,
    source: crate::StreamedWriteSource,
    archive_path: std::path::PathBuf,
    caller_object_id: String,
    expected_content_sha256: [u8; 32],
) -> Result<crate::write_owner::AppendFinishOutcome, Status> {
    let pool = state.drive_pool()?.clone();
    let mounted = pool.append_session(session_id)?;
    let drive = pool.drive_tx(&mounted.drive_key())?;
    let live_write_counter = mounted
        .drive_uuid
        .as_deref()
        .map(|drive_uuid| state.drive_counters(drive_uuid));
    let (reply_tx, reply_rx) = oneshot::channel();
    drive
        .send(crate::write_owner::DriveCommand::AppendFinish {
            session_id,
            source: crate::WriteObjectSource::Streamed(source),
            archive_path,
            caller_object_id,
            expected_content_sha256: Some(expected_content_sha256),
            expected_object_id: None,
            representation: crate::PoolWriteRepresentation::Plaintext,
            input_kind: crate::WriteObjectInputKind::LogicalFile,
            live_write_counter,
            reply: reply_tx,
        })
        .await
        .map_err(|_| Status::internal("drive actor unavailable"))?;
    reply_rx
        .await
        .map_err(|_| Status::internal("drive actor dropped reply"))?
}

pub(crate) async fn get_write_session(
    state: &ApiState,
    session_id: Uuid,
) -> Result<pb::WriteSession, Status> {
    let pool = state.drive_pool()?.clone();
    if let Some(ended) = pool.ended_write(session_id) {
        return Ok(ended);
    }
    let mounted = pool.session(session_id)?;
    let drive = pool.drive_tx(&mounted.drive_key())?;
    let (reply_tx, reply_rx) = oneshot::channel();
    drive
        .send(crate::write_owner::DriveCommand::Get {
            session_id,
            reply: reply_tx,
        })
        .await
        .map_err(|_| Status::internal("drive actor unavailable"))?;
    let result = reply_rx
        .await
        .map_err(|_| Status::internal("drive actor dropped reply"))?;
    result.or_else(|error| pool.ended_write(session_id).ok_or(error))
}

pub(crate) async fn checkpoint_write_session(
    state: &ApiState,
    session_id: Uuid,
    trigger: crate::write_owner::CheckpointTrigger,
) -> Result<crate::write_owner::CheckpointActorReply, Status> {
    let pool = state.drive_pool()?.clone();
    let mounted = pool.session(session_id)?;
    let drive = pool.drive_tx(&mounted.drive_key())?;
    let (reply_tx, reply_rx) = oneshot::channel();
    drive
        .send(crate::write_owner::DriveCommand::Checkpoint {
            session_id,
            trigger,
            expected_batch_id: None,
            reply: Some(reply_tx),
        })
        .await
        .map_err(|_| Status::internal("drive actor unavailable"))?;
    reply_rx
        .await
        .map_err(|_| Status::internal("drive actor dropped reply"))?
}

/// How a write session is being ended. An abort carries the caller's reason
/// when it gave one; a close cannot carry one, which is why this is an enum
/// and not the `abort: bool` plus a reason field it replaced.
pub(crate) enum SessionDisposition {
    Close,
    Abort { reason: Option<String> },
}

impl SessionDisposition {
    fn is_abort(&self) -> bool {
        matches!(self, SessionDisposition::Abort { .. })
    }
}

/// End a known disconnected owner, retaining drive work through native publication.
pub(crate) async fn disconnect_write_session(
    state: &ApiState,
    session_id: Uuid,
) -> Result<(), Status> {
    let pool = state.drive_pool()?;
    let mounted = match pool.session(session_id) {
        Ok(mounted) => mounted,
        Err(error) => return pool.ended_write(session_id).map(|_| ()).ok_or(error),
    };
    let drive = pool.drive_tx(&mounted.drive_key())?;
    let (reply, ended) = oneshot::channel();
    drive
        .send(crate::write_owner::DriveCommand::DisconnectWrite { session_id, reply })
        .await
        .map_err(|_| {
            Status::unavailable("drive actor unavailable during disconnected session cleanup")
        })?;
    ended.await.map_err(|_| {
        Status::unavailable("drive actor stopped during disconnected session cleanup")
    })??;
    pool.wait_tape_closeout(mounted.tape_uuid).await;
    Ok(())
}

pub(crate) async fn close_write_session(
    state: &ApiState,
    session_id: Uuid,
) -> Result<pb::WriteSession, Status> {
    close_write_like(state, session_id, SessionDisposition::Close).await
}

pub(crate) async fn abort_write_session(
    state: &ApiState,
    session_id: Uuid,
    reason: Option<String>,
) -> Result<pb::WriteSession, Status> {
    close_write_like(state, session_id, SessionDisposition::Abort { reason }).await
}

async fn close_write_like(
    state: &ApiState,
    session_id: Uuid,
    disposition: SessionDisposition,
) -> Result<pb::WriteSession, Status> {
    let state = state.clone();
    await_critical_task(
        "close_write_session",
        tokio::spawn(
            async move { close_write_like_critical(state, session_id, disposition).await },
        ),
    )
    .await
}

async fn close_write_like_critical(
    state: ApiState,
    session_id: Uuid,
    disposition: SessionDisposition,
) -> Result<pb::WriteSession, Status> {
    let abort = disposition.is_abort();
    let pool = state.drive_pool()?.clone();
    let mounted = match pool.session(session_id) {
        Ok(mounted) => mounted,
        Err(error) => return pool.ended_write(session_id).ok_or(error),
    };
    let drive = pool.drive_tx(&mounted.drive_key())?;
    let (reply_tx, reply_rx) = oneshot::channel();
    let close_started = Instant::now();
    let actor_close_started = Instant::now();
    ensure_mounted_session_media_readiness_admitted(&state, "close session", &mounted)?;
    if let SessionDisposition::Abort { reason } = disposition {
        drive
            .send(crate::write_owner::DriveCommand::Abort {
                session_id,
                reason,
                reply: reply_tx,
            })
            .await
            .map_err(|_| Status::internal("drive actor unavailable"))?;
    } else {
        drive
            .send(crate::write_owner::DriveCommand::Close {
                session_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| Status::internal("drive actor unavailable"))?;
    }
    let actor_reply = reply_rx
        .await
        .map_err(|_| Status::internal("drive actor dropped reply"))??;
    let actor_close_elapsed = actor_close_started.elapsed();
    let actor_attributed = actor_reply
        .diagnostics
        .drive_snapshot
        .saturating_add(actor_reply.diagnostics.rewind)
        .saturating_add(actor_reply.diagnostics.ssc_unload)
        .saturating_add(actor_reply.diagnostics.session_audit_projection);
    let actor_unattributed = actor_close_elapsed.saturating_sub(actor_attributed);
    let finish_started = Instant::now();
    // The actor releases ownership after its post-reply closeout and end record.
    let finish_elapsed = finish_started.elapsed();
    let close_elapsed = close_started.elapsed();
    tracing::info!(
        target: "remanence_write_diag",
        phase = "close_unmount",
        session_id = %session_id,
        abort,
        unload = "skipped",
        commit_phases_completed_before_close = true,
        commit_phase_scope = "session_accumulated_append_finish",
        append_commits = actor_reply.session.objects_committed,
        filemark_write_drain_ms = crate::diagnostics::duration_ms(
            actor_reply.diagnostics.filemark_write_drain
        ),
        catalog_journal_fsync_ms = crate::diagnostics::duration_ms(
            actor_reply.diagnostics.catalog_journal_fsync
        ),
        drive_snapshot_ms = crate::diagnostics::duration_ms(
            actor_reply.diagnostics.drive_snapshot
        ),
        rewind_ms = crate::diagnostics::duration_ms(actor_reply.diagnostics.rewind),
        separate_rewind_command = false,
        ssc_unload_ms = crate::diagnostics::duration_ms(actor_reply.diagnostics.ssc_unload),
        ssc_unload_includes_rewind = false,
        session_audit_projection_ms = crate::diagnostics::duration_ms(
            actor_reply.diagnostics.session_audit_projection
        ),
        actor_unattributed_ms = crate::diagnostics::duration_ms(actor_unattributed),
        actor_close_ms = crate::diagnostics::duration_ms(actor_close_elapsed),
        park_ms = crate::diagnostics::duration_ms(finish_elapsed),
        changer_move_home_ms = 0.0,
        finish_mount_ms = 0.0,
        elapsed_ms = crate::diagnostics::duration_ms(close_elapsed),
        "remanence_write_diag",
    );
    Ok(actor_reply.session)
}

pub(crate) async fn get_read_session(
    state: &ApiState,
    session_id: Uuid,
) -> Result<pb::ReadSession, Status> {
    let pool = state.drive_pool()?.clone();
    let mounted = pool.session(session_id)?;
    let drive = pool.drive_tx(&mounted.drive_key())?;
    let (reply_tx, reply_rx) = oneshot::channel();
    drive
        .send(crate::write_owner::DriveCommand::GetRead {
            session_id,
            reply: reply_tx,
        })
        .await
        .map_err(|_| Status::internal("drive actor unavailable"))?;
    reply_rx
        .await
        .map_err(|_| Status::internal("drive actor dropped reply"))?
}

pub(crate) async fn close_read_session(
    state: &ApiState,
    session_id: Uuid,
) -> Result<pb::ReadSession, Status> {
    let state = state.clone();
    await_critical_task(
        "close_read_session",
        tokio::spawn(async move { close_read_session_critical(state, session_id).await }),
    )
    .await
}

async fn close_read_session_critical(
    state: ApiState,
    session_id: Uuid,
) -> Result<pb::ReadSession, Status> {
    let pool = state.drive_pool()?.clone();
    let mounted = pool.session(session_id)?;
    let drive = pool.drive_tx(&mounted.drive_key())?;
    let (reply_tx, reply_rx) = oneshot::channel();
    ensure_mounted_session_media_readiness_admitted(&state, "close read session", &mounted)?;
    drive
        .send(crate::write_owner::DriveCommand::CloseRead {
            session_id,
            reply: reply_tx,
        })
        .await
        .map_err(|_| Status::internal("drive actor unavailable"))?;
    let session = reply_rx
        .await
        .map_err(|_| Status::internal("drive actor dropped reply"))??;
    finish_mounted_session(&state, &pool, session_id, mounted);
    tracing::info!(
        target: "remanence_read_diag",
        phase = "close_unmount",
        session_id = %session_id,
        unload = "skipped",
        "remanence_read_diag",
    );
    Ok(session)
}

async fn await_critical_task<T>(
    name: &'static str,
    task: tokio::task::JoinHandle<Result<T, Status>>,
) -> Result<T, Status>
where
    T: Send + 'static,
{
    // Tonic may drop the handler future on disconnect. The spawned task owns
    // the mount/session guards so open/close cleanup still runs to completion.
    task.await
        .map_err(|err| Status::internal(format!("{name} task failed: {err}")))?
}

pub(crate) async fn read_file(
    state: &ApiState,
    session_id: Uuid,
    object_id: String,
    file_id: Vec<u8>,
    stream_chunk_bytes: u32,
    chunk_tx: crate::read_core::ReadStreamSender,
) -> Result<(), Status> {
    let pool = state.drive_pool()?.clone();
    let mounted = pool.session(session_id)?;
    let drive = pool.drive_tx(&mounted.drive_key())?;
    drive
        .send(crate::write_owner::DriveCommand::ReadFile {
            session_id,
            object_id,
            file_id,
            stream_chunk_bytes,
            chunk_tx,
        })
        .await
        .map_err(|_| Status::internal("drive actor unavailable"))
}

pub(crate) struct ReadObjectRangeDispatch {
    pub(crate) session_id: Uuid,
    pub(crate) object_id: String,
    pub(crate) file_id: String,
    pub(crate) start_byte: u64,
    pub(crate) end_byte: u64,
    pub(crate) stream_chunk_bytes: u32,
}

pub(crate) async fn read_object_range(
    state: &ApiState,
    request: ReadObjectRangeDispatch,
    chunk_tx: crate::read_core::ReadStreamSender,
) -> Result<(), Status> {
    let pool = state.drive_pool()?.clone();
    let mounted = pool.session(request.session_id)?;
    let drive = pool.drive_tx(&mounted.drive_key())?;
    drive
        .send(crate::write_owner::DriveCommand::ReadObjectRange {
            session_id: request.session_id,
            object_id: request.object_id,
            file_id: request.file_id,
            start_byte: request.start_byte,
            end_byte: request.end_byte,
            stream_chunk_bytes: request.stream_chunk_bytes,
            chunk_tx,
        })
        .await
        .map_err(|_| Status::internal("drive actor unavailable"))
}

fn finish_mounted_session(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    session_id: Uuid,
    mounted: crate::write_owner::MountedSession,
) {
    if let Some(parked) = pool.finish_session(session_id, mounted) {
        schedule_idle_dismount(state.clone(), parked);
    }
}

async fn changer_move(
    pool: &crate::write_owner::DrivePool,
    library_serial: &str,
    src: u16,
    dst: u16,
) -> Result<(), Status> {
    changer_move_guarded(pool, library_serial, src, dst, None, None).await
}

/// A move whose not-ready wait stops once `caller_gone` is set.
async fn changer_move_for_caller(
    pool: &crate::write_owner::DrivePool,
    library_serial: &str,
    src: u16,
    dst: u16,
    caller_gone: Option<Arc<AtomicBool>>,
) -> Result<(), Status> {
    changer_move_guarded(pool, library_serial, src, dst, None, caller_gone).await
}

/// Transfer removal recovery's flock into the queued MOVE, so cancellation of
/// this future cannot release it while the changer still owns the operation.
pub(crate) async fn changer_move_after_unload(
    pool: &crate::write_owner::DrivePool,
    library_serial: &str,
    src: u16,
    dst: u16,
    unloaded: crate::write_owner::DriveUnloadOutcome,
) -> Result<(), Status> {
    changer_move_guarded(pool, library_serial, src, dst, Some(unloaded), None).await
}

async fn changer_move_guarded(
    pool: &crate::write_owner::DrivePool,
    library_serial: &str,
    src: u16,
    dst: u16,
    unloaded: Option<crate::write_owner::DriveUnloadOutcome>,
    caller_gone: Option<Arc<AtomicBool>>,
) -> Result<(), Status> {
    let after_unload = unloaded.is_some();
    let (recovery_guard, mut dismount_guard) = unloaded
        .map(|u| (u.recovery_guard, u.dismount_guard))
        .unwrap_or_default();
    let changer = pool.changer_tx(library_serial)?;
    #[cfg(test)]
    {
        let hook = pool.motion_admission_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }
    let (reply_tx, reply_rx) = oneshot::channel();
    let channel = changer
        .reserve()
        .await
        .map_err(|_| Status::internal("changer actor unavailable"))?;
    if !after_unload {
        dismount_guard =
            Some(pool.begin_motion(&crate::drive_pool::DriveKey::new(library_serial, dst))?);
    }
    channel.send(crate::write_owner::ChangerCommand::Move {
        src,
        dst,
        recovery_guard,
        dismount_guard,
        after_unload,
        caller_gone,
        reply: reply_tx,
    });
    reply_rx
        .await
        .map_err(|_| Status::internal("changer actor dropped reply"))?
}

async fn compensate_open_mount(pool: &crate::write_owner::DrivePool, mount: &ActorMount) {
    compensate_open_mount_with_return(pool, mount, false).await;
}
async fn compensate_open_mount_with_return(
    pool: &crate::write_owner::DrivePool,
    mount: &ActorMount,
    continuation_return: bool,
) {
    if let Some(slot) = mount.source_slot {
        if let Ok(unloaded) =
            drive_unload_with_return(pool, &mount.drive_key(), continuation_return).await
        {
            let _ =
                changer_move_after_unload(pool, &mount.library_serial, mount.bay, slot, unloaded)
                    .await;
        }
    }
}

fn should_compensate_open_mount(err: &Status) -> bool {
    if let Some(kind) = crate::motion_status::classified(err) {
        return kind == remanence_library::motion::MotionAuthorityFailure::SemanticRefusal;
    }
    !err.message().contains("media_readiness_state=")
}

async fn drive_unload(
    pool: &crate::write_owner::DrivePool,
    drive_key: &crate::drive_pool::DriveKey,
) -> Result<crate::write_owner::DriveUnloadOutcome, Status> {
    drive_unload_with_return(pool, drive_key, false).await
}
async fn drive_unload_with_return(
    pool: &crate::write_owner::DrivePool,
    drive_key: &crate::drive_pool::DriveKey,
    continuation_return: bool,
) -> Result<crate::write_owner::DriveUnloadOutcome, Status> {
    if pool.is_shutting_down() && !continuation_return {
        return Err(crate::drive_pool::DaemonShuttingDown::with_message(
            "daemon shutdown before UNLOAD; cartridge stays seated",
        ));
    }
    let drive = pool.drive_tx(drive_key)?;
    let (reply_tx, reply_rx) = oneshot::channel();
    drive
        .send(crate::write_owner::DriveCommand::Unload {
            reply: reply_tx,
            continuation_return,
        })
        .await
        .map_err(|_| Status::internal("drive actor unavailable"))?;
    reply_rx
        .await
        .map_err(|_| Status::internal("drive actor dropped reply"))?
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DismountReason {
    Evicted,
    IdleTimeout,
}

const SHUTDOWN_RESERVATION_WAIT: Duration = Duration::from_secs(600);

impl DismountReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Evicted => "evicted",
            Self::IdleTimeout => "idle_timeout",
        }
    }
}

/// Perform the one canonical rewind/unload/move-home tail while the caller
/// holds the bay reservation. Session close only parks the cartridge; eviction
/// and idle expiry converge here. Shutdown starts no new dismounts.
///
/// The SSC UNLOAD and the changer move form one unit with respect to
/// shutdown. A cartridge unloaded but never moved stays unthreaded in the
/// drive, which then answers NOT READY / INITIALIZING COMMAND REQUIRED
/// (`02/04/02`) until a host sends LOAD, and every later readiness wait on it
/// stalls. So:
///
/// - The pair runs on a detached task that owns the bay reservation.
///   Dropping the caller's future (an eviction inside an RPC whose client
///   disconnects) cannot separate the UNLOAD from the move, and no other
///   operation can reserve the bay until the move has finished.
/// - An idle or eviction dismount does not start its UNLOAD once shutdown
///   has begun. Shutdown waits for the reservation the task releases only
///   after the move, so a graceful stop never exits between the two commands.
///
/// A hard kill between commands can leave a cartridge unthreaded. After a failed
/// move, fresh element status determines whether it remains in the drive.
///
/// On success the reservation returns to the caller; on failure it is
/// released once the task has finished with the drive.
async fn dismount_reserved_cartridge(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    seated: &crate::write_owner::SeatedCartridge,
    reason: DismountReason,
    reservation: crate::write_owner::DriveReservation,
) -> Result<crate::write_owner::DriveReservation, Status> {
    let holder_kind = match reason {
        DismountReason::Evicted => "eviction_dismount",
        DismountReason::IdleTimeout => "parked_dismount",
    };
    pool.set_internal_holder(&seated.drive_key(), None, holder_kind);
    ensure_seated_cartridge_media_readiness_admitted(state, seated, reason)?;
    ensure_seated_cartridge_matches_snapshot(state, seated)?;

    let pool = pool.clone();
    let seated = seated.clone();
    let bay = seated.bay;
    tokio::spawn(async move {
        dismount_pair(&pool, &seated, reason).await?;
        Ok(reservation)
    })
    .await
    .map_err(|err| Status::internal(format!("dismount task for drive bay 0x{bay:04x}: {err}")))?
}

/// The SSC UNLOAD and changer move of [`dismount_reserved_cartridge`], run
/// on its detached task while that task owns the bay reservation.
async fn dismount_pair(
    pool: &crate::write_owner::DrivePool,
    seated: &crate::write_owner::SeatedCartridge,
    reason: DismountReason,
) -> Result<(), Status> {
    if pool.is_shutting_down() {
        return Err(crate::drive_pool::DaemonShuttingDown::with_message(format!(
            "daemon shutdown began before the {} dismount of drive bay 0x{:04x} started its unload; the cartridge stays seated",
            reason.as_str(),
            seated.bay
        )));
    }
    let started = Instant::now();
    let unloaded = drive_unload(pool, &seated.drive_key()).await?;
    let ssc_unload = unloaded.elapsed;
    let move_started = Instant::now();
    if let Err(err) = changer_move_after_unload(
        pool,
        &seated.library_serial,
        seated.bay,
        seated.home_slot,
        unloaded,
    )
    .await
    {
        tracing::error!(
            library_serial = %seated.library_serial,
            bay = seated.bay,
            home_slot = seated.home_slot,
            barcode = seated.barcode.as_deref().unwrap_or("(unknown)"),
            unload = reason.as_str(),
            error = %err,
            "drive unload succeeds but the move home fails; inspect refreshed inventory before recovery"
        );
        return Err(Status::new(
            err.code(),
            format!(
                "drive bay 0x{:04x} unloaded but the move to slot 0x{:04x} failed; cartridge {} location requires refreshed inventory: {}",
                seated.bay,
                seated.home_slot,
                seated.barcode.as_deref().unwrap_or("(unknown)"),
                err.message()
            ),
        ));
    }
    let changer_move = move_started.elapsed();
    if let Some(parked) = pool.parked_at(&seated.drive_key()) {
        pool.forget_parked(&parked);
    }
    let session_id = seated
        .prior_session_id
        .map(|session_id| session_id.to_string())
        .unwrap_or_else(|| "(startup)".to_string());
    tracing::info!(
        target: "remanence_write_diag",
        phase = "close_unmount",
        session_id = %session_id,
        library_serial = %seated.library_serial,
        bay = seated.bay,
        home_slot = seated.home_slot,
        barcode = seated.barcode.as_deref().unwrap_or("(unknown)"),
        unload = reason.as_str(),
        rewind_ms = 0.0,
        separate_rewind_command = false,
        ssc_unload_ms = crate::diagnostics::duration_ms(ssc_unload),
        ssc_unload_includes_rewind = true,
        changer_move_home_ms = crate::diagnostics::duration_ms(changer_move),
        elapsed_ms = crate::diagnostics::duration_ms(started.elapsed()),
        "remanence_write_diag",
    );
    Ok(())
}

fn ensure_seated_cartridge_media_readiness_admitted(
    state: &ApiState,
    seated: &crate::write_owner::SeatedCartridge,
    reason: DismountReason,
) -> Result<(), Status> {
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|err| Status::internal(err.to_string()))?;
    crate::startup_media_readiness::ensure_media_readiness_admitted(
        &index,
        state.catalog.library_runtime().as_ref(),
        reason.as_str(),
        seated.library_serial.as_str(),
        Some(seated.bay),
        seated.barcode.as_deref(),
        true,
    )
}

fn ensure_seated_cartridge_matches_snapshot(
    state: &ApiState,
    seated: &crate::write_owner::SeatedCartridge,
) -> Result<(), Status> {
    let snapshot = state
        .current_library_snapshot()
        .ok_or_else(|| Status::not_found("library not found"))?;
    let bay = snapshot
        .report
        .libraries
        .iter()
        .find(|library| library.serial == seated.library_serial)
        .and_then(|library| {
            library
                .drive_bays
                .iter()
                .find(|bay| bay.element_address == seated.bay)
        })
        .ok_or_else(|| {
            Status::not_found(format!(
                "drive bay 0x{:04x} not found in library {}",
                seated.bay, seated.library_serial
            ))
        })?;
    if !bay.loaded || bay.loaded_tape != seated.barcode || bay.source_slot != Some(seated.home_slot)
    {
        return Err(Status::failed_precondition(format!(
            "drive bay 0x{:04x} seated cartridge changed before dismount",
            seated.bay
        )));
    }
    Ok(())
}

fn schedule_idle_dismount(state: ApiState, parked: crate::write_owner::ParkedCartridge) {
    let timeout_seconds = state.drive_idle_unload_seconds;
    if timeout_seconds == 0 {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        tracing::warn!(
            bay = parked.seated.bay,
            "cannot schedule idle drive unload without a Tokio runtime"
        );
        return;
    };
    let Ok(pool) = state.drive_pool().cloned() else {
        return;
    };
    let key = parked.seated.drive_key();
    let mut timers = pool.parked.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(previous) = timers.idle_timers.remove(&key) {
        previous.abort();
    }
    let task = runtime.spawn(async move {
        let pool = match state.drive_pool() {
            Ok(pool) => pool.clone(),
            Err(_) => return,
        };
        if idle_interval_cut_by_shutdown(&pool, timeout_seconds).await {
            return;
        }
        loop {
            if pool.is_shutting_down() || !pool.parked_is_current(&parked) {
                return;
            }
            if state
                .index()
                .and_then(|index| {
                    index
                        .tape_io_matching_fences(
                            parked.seated.tape_uuid.as_ref(),
                            parked.seated.barcode.as_deref(),
                            Some(&parked.seated.drive_key()),
                        )
                        .map(|rows| {
                            crate::tape_admission::tape_io_rows_block(
                                &rows,
                                state.catalog.library_runtime().as_ref(),
                                parked.seated.tape_uuid.as_ref(),
                                remanence_state::library_runtime::TapeIoPass::Motion,
                            )
                        })
                        .map_err(status_from_state_error)
                })
                .unwrap_or(true)
            {
                if idle_interval_cut_by_shutdown(&pool, timeout_seconds).await {
                    return;
                }
                continue;
            }
            let reservation = match pool.reserve_drive(&parked.seated.drive_key()) {
                Ok(reservation) => reservation,
                Err(error) if crate::drive_pool::DaemonShuttingDown::is_status(&error) => return,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            pool.set_internal_holder(&parked.seated.drive_key(), None, "parked_dismount");
            if !pool.parked_is_current(&parked) {
                drop(reservation);
                return;
            }
            if let Err(err) = ensure_seated_cartridge_matches_snapshot(&state, &parked.seated) {
                tracing::warn!(
                    bay = parked.seated.bay,
                    error = %err,
                    "discarding stale idle drive record after inventory changed"
                );
                pool.forget_parked(&parked);
                drop(reservation);
                return;
            }
            match dismount_reserved_cartridge(
                &state,
                &pool,
                &parked.seated,
                DismountReason::IdleTimeout,
                reservation,
            )
            .await
            {
                Ok(_reservation) => return,
                Err(_) if pool.is_shutting_down() => return,
                Err(err) if err.code() == tonic::Code::FailedPrecondition => {
                    tracing::warn!(bay = parked.seated.bay, error = %err,
                        "idle unload stops after inventory refusal");
                    pool.forget_parked(&parked);
                    return;
                }
                Err(err) => tracing::warn!(
                    bay = parked.seated.bay,
                    error = %err,
                    "idle drive unload failed; retrying after the configured timeout"
                ),
            }
            if idle_interval_cut_by_shutdown(&pool, timeout_seconds).await {
                return;
            }
        }
    });
    timers.idle_timers.insert(key, task.abort_handle());
}

/// Wait out one idle-unload interval. True when shutdown began first, which ends the timer:
/// its loop returns on a shutting-down pool anyway, but only at its next wake, an interval
/// later, and the task holds the service state (catalog, library runtime, pool) until then.
async fn idle_interval_cut_by_shutdown(
    pool: &crate::write_owner::DrivePool,
    timeout_seconds: u64,
) -> bool {
    tokio::select! {
        () = pool.wait_shutdown() => true,
        () = tokio::time::sleep(Duration::from_secs(timeout_seconds)) => false,
    }
}

pub(crate) fn spawn_timer_idle_dismount_listener(
    state: ApiState,
    mut parked_rx: tokio::sync::mpsc::UnboundedReceiver<crate::write_owner::ParkedCartridge>,
) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        tracing::error!("cannot start timer-close idle-dismount listener without a Tokio runtime");
        return;
    };
    runtime.spawn(async move {
        // The listener is a loop that holds the service state (catalog, library runtime, drive
        // pool) and so, through the pool, the actors' senders, while the actors hold the
        // senders this receiver waits on. Once shutdown begins it arms nothing (an idle timer
        // returns at once on a shutting-down pool), so it lets go of both there. It keeps
        // receiving, and discarding, so a session that closes during shutdown can still send.
        let mut pool = state.drive_pool().ok().cloned();
        let mut state = Some(state);
        loop {
            tokio::select! {
                parked = parked_rx.recv() => match (parked, &state) {
                    (None, _) => break,
                    (Some(parked), Some(state)) => schedule_idle_dismount(state.clone(), parked),
                    (Some(_), None) => {}
                },
                () = async {
                    match &pool {
                        Some(pool) => pool.wait_shutdown().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    pool = None;
                    state = None;
                }
            }
        }
    });
}

pub(crate) fn register_startup_seated_cartridges(
    state: &ApiState,
    report: &remanence_library::DiscoveryReport,
) {
    let Ok(pool) = state.drive_pool() else {
        return;
    };
    let voltags = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|err| Status::internal(err.to_string()))
        .and_then(|index| crate::library::voltag_uuid_map(&index))
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "cannot join startup seated cartridges to tape UUIDs");
            Default::default()
        });
    for library in report
        .libraries
        .iter()
        .filter(|library| pool.operates_library(&library.serial))
    {
        for bay in &library.drive_bays {
            let Some(home_slot) = bay.source_slot.filter(|_| bay.loaded) else {
                continue;
            };
            let drive_key =
                crate::drive_pool::DriveKey::new(library.serial.clone(), bay.element_address);
            if pool.drive_tx(&drive_key).is_err() {
                continue;
            }
            let tape_uuid = bay
                .loaded_tape
                .as_ref()
                .and_then(|barcode| voltags.get(barcode))
                .and_then(|bytes| <[u8; 16]>::try_from(bytes.as_slice()).ok());
            if state
                .index()
                .and_then(|index| {
                    index
                        .tape_io_matching_fences(
                            tape_uuid.as_ref(),
                            bay.loaded_tape.as_deref(),
                            Some(&drive_key),
                        )
                        .map(|rows| {
                            crate::tape_admission::tape_io_rows_block(
                                &rows,
                                state.catalog.library_runtime().as_ref(),
                                tape_uuid.as_ref(),
                                remanence_state::library_runtime::TapeIoPass::Read,
                            )
                        })
                        .map_err(status_from_state_error)
                })
                .unwrap_or(true)
            {
                continue;
            }
            // Design §6.5, startup/orphan-recovery row: a cartridge
            // already seated when the daemon starts is a load this
            // process never harvested — sessions can open on it with
            // no fresh mount, so no load harvest will run and no real
            // fence gets installed for it. Its fence state is
            // therefore uncertain, and the uncertainty is resolved as
            // false invalidation: durably advance the epoch and leave
            // the volume uncalibrated until a genuine next-load
            // harvest. An old cached map can then never be served for
            // it, whatever happens during this load.
            if let Some(tape_uuid) = tape_uuid {
                if let Err(err) = state
                    .calibration_store()
                    .record_possible_write_recovery(tape_uuid)
                {
                    tracing::warn!(
                        target: "remanence_calibration",
                        tape_uuid = %Uuid::from_bytes(tape_uuid),
                        error = %err,
                        "startup seated-cartridge calibration invalidation failed"
                    );
                }
            }
            let parked = pool.park_cartridge(crate::write_owner::SeatedCartridge {
                bay: bay.element_address,
                library_serial: library.serial.clone(),
                barcode: bay.loaded_tape.clone(),
                home_slot,
                tape_uuid,
                prior_session_id: None,
            });
            schedule_idle_dismount(state.clone(), parked);
        }
    }
}

/// Complete one mounted owner's ending, including every error/reply-loss path.
async fn shutdown_mounted_session(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    session_id: Uuid,
    mounted: crate::write_owner::MountedSession,
) -> Vec<String> {
    let mut failures = Vec::new();
    let drive = match pool.drive_tx(&mounted.drive_key()) {
        Ok(drive) => drive,
        Err(err) => {
            failures.push(format!(
                "session {session_id}: drive unavailable for shutdown checkpoint: {err}"
            ));
            pool.wait_tape_closeout(mounted.tape_uuid).await;
            return failures;
        }
    };
    let (checkpoint_tx, checkpoint_rx) = oneshot::channel();
    if drive
        .send(crate::write_owner::DriveCommand::Checkpoint {
            session_id,
            trigger: crate::write_owner::CheckpointTrigger::Shutdown,
            expected_batch_id: None,
            reply: Some(checkpoint_tx),
        })
        .await
        .is_err()
    {
        failures.push(format!(
            "session {session_id}: drive actor unavailable for shutdown checkpoint"
        ));
        pool.wait_tape_closeout(mounted.tape_uuid).await;
        return failures;
    }
    match checkpoint_rx.await {
        Ok(Ok(_)) => {
            let (close_tx, close_rx) = oneshot::channel();
            if drive
                .send(crate::write_owner::DriveCommand::Close {
                    session_id,
                    reply: close_tx,
                })
                .await
                .is_err()
            {
                failures.push(format!(
                    "session {session_id}: drive actor unavailable for shutdown close"
                ));
                pool.wait_tape_closeout(mounted.tape_uuid).await;
                return failures;
            }
            match close_rx.await {
                Ok(Ok(_)) => pool.wait_tape_closeout(mounted.tape_uuid).await,
                Ok(Err(err)) => failures.push(format!(
                    "session {session_id}: shutdown close failed: {err}"
                )),
                Err(_) => failures.push(format!(
                    "session {session_id}: drive actor dropped shutdown close reply"
                )),
            }
        }
        Ok(Err(err))
            if err.code() == tonic::Code::FailedPrecondition
                && err.message() == "active session is a read session" =>
        {
            let (reply, received) = oneshot::channel();
            if drive
                .send(crate::write_owner::DriveCommand::CloseRead { session_id, reply })
                .await
                .is_err()
            {
                failures.push(format!(
                    "session {session_id}: drive actor unavailable for shutdown read close"
                ));
                pool.wait_tape_closeout(mounted.tape_uuid).await;
                return failures;
            }
            match received.await {
                Ok(Ok(_)) => finish_mounted_session(state, pool, session_id, mounted.clone()),
                Ok(Err(err)) => failures.push(format!(
                    "session {session_id}: shutdown read close failed: {err}"
                )),
                Err(_) => failures.push(format!(
                    "session {session_id}: drive actor dropped shutdown read close reply"
                )),
            }
        }
        Ok(Err(err)) if err.code() == tonic::Code::NotFound => {
            pool.wait_tape_closeout(mounted.tape_uuid).await;
            if pool.session(session_id).is_ok() {
                failures.push(format!(
                    "session {session_id}: shutdown checkpoint failed: {err}"
                ));
            }
        }
        Ok(Err(err)) => failures.push(format!(
            "session {session_id}: shutdown checkpoint failed: {err}"
        )),
        Err(_) => failures.push(format!(
            "session {session_id}: drive actor dropped shutdown checkpoint reply"
        )),
    }
    pool.wait_tape_closeout(mounted.tape_uuid).await;
    failures
}

/// Stop admission, close sessions, and settle existing motion while leaving media seated.
pub(crate) async fn shutdown_drive_pool(state: &ApiState) -> Result<(), Status> {
    state.begin_shutdown();
    let Ok(pool) = state.drive_pool() else {
        return Ok(());
    };
    pool.begin_shutdown();
    let mut failures = Vec::new();
    let sessions = pool.sessions_by_drive();
    let mut ending_ids = sessions.values().map(|(id, _)| *id).collect::<HashSet<_>>();
    let mut endings = tokio::task::JoinSet::new();
    for (_, (session_id, mounted)) in sessions {
        let state = state.clone();
        let pool = pool.clone();
        endings.spawn(
            async move { shutdown_mounted_session(&state, &pool, session_id, mounted).await },
        );
    }
    while let Some(result) = endings.join_next().await {
        match result {
            Ok(errors) => failures.extend(errors),
            Err(error) => failures.push(format!("shutdown session worker failed: {error}")),
        }
    }
    for drive_key in pool.drive_keys() {
        let remanence_state::DriveKey::Bay {
            library_serial,
            bay,
        } = &drive_key
        else {
            continue; // Standalone endpoints have no daemon changer motion to settle.
        };
        let mut reservation_wait_started = tokio::time::Instant::now();
        let reservation = loop {
            match pool.reserve_drive_for_shutdown(&drive_key) {
                Ok(reservation) => break Some(reservation),
                Err(err) => {
                    if pool.drive_is_closing(&drive_key) {
                        pool.wait_drive_closeout(&drive_key).await;
                        reservation_wait_started = tokio::time::Instant::now();
                        continue;
                    }
                    // An opener can finish actor admission after the initial
                    // session snapshot. Its reservation keeps this handoff visible.
                    if let Some((id, mounted)) = pool.sessions_by_drive().get(&drive_key).cloned() {
                        if ending_ids.insert(id) {
                            failures
                                .extend(shutdown_mounted_session(state, pool, id, mounted).await);
                            continue;
                        }
                    }
                    if err.code() == tonic::Code::NotFound
                        || pool.sessions_by_drive().contains_key(&drive_key)
                    {
                        failures.push(format!("{} bay 0x{:04x}: {err}", *library_serial, *bay));
                        break None;
                    }
                    if pool.dismount_in_progress(&drive_key) {
                        // Physical motion has no reservation deadline. Start a
                        // fresh bounded wait for any work that retains the bay
                        // after the MOVE reply has been sent.
                        reservation_wait_started = tokio::time::Instant::now();
                    } else if reservation_wait_started.elapsed() >= SHUTDOWN_RESERVATION_WAIT {
                        failures.push(format!(
                            "{} bay 0x{:04x}: timed out waiting for an idle drive reservation",
                            *library_serial, *bay
                        ));
                        break None;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        };
        let Some(reservation) = reservation else {
            continue;
        };
        // Wait for existing work (including UNLOAD then MOVE) to release its
        // reservation. Acquiring it here issues no drive or changer commands.
        drop(reservation);
    }

    // A library-exclusive operation may have released a bay while its actor
    // still owns a physical pair. Never exit while that pair is in progress.
    while pool.has_dismounts() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Parking releases the bay just before dropping its closing guard. Also
    // settle that final ownership handoff before the daemon can exit.
    pool.wait_closeouts().await;
    if failures.is_empty() {
        Ok(())
    } else {
        Err(Status::internal(format!(
            "daemon shutdown could not close every session or settle in-flight work: {}",
            failures.join("; ")
        )))
    }
}

#[derive(Debug)]
struct ActorMount {
    bay: u16,
    barcode: Option<String>,
    source_slot: Option<u16>,
    home_slot: Option<u16>,
    needs_drive_load: bool,
    library_serial: String,
    drive_uuid: Option<Vec<u8>>,
    drive_serial: Option<String>,
}

impl ActorMount {
    fn drive_key(&self) -> crate::drive_pool::DriveKey {
        crate::drive_pool::DriveKey::new(self.library_serial.clone(), self.bay)
    }
}

fn library_contains_barcode(library: &remanence_library::Library, barcode: &str) -> bool {
    library
        .drive_bays
        .iter()
        .any(|bay| bay.loaded && bay.loaded_tape.as_deref() == Some(barcode))
        || library
            .slots
            .iter()
            .any(|slot| slot.full && slot.cartridge.as_deref() == Some(barcode))
}

/// Resolve media ownership from the current physical inventory. Tape UUIDs are
/// global, but changer motion must always be routed to exactly one operated
/// logical library.
pub(crate) fn resolve_tape_library_serial(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    tape_uuid: &TapeUuid,
) -> Result<String, Status> {
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|error| Status::internal(error.to_string()))?;
    let tape = index
        .get_tape(tape_uuid)
        .map_err(status_from_state_error)?
        .ok_or_else(|| Status::not_found("tape not found"))?;
    let barcode = tape.voltag.as_deref().ok_or_else(|| {
        Status::failed_precondition("tape has no catalogued voltag and cannot be located")
    })?;
    let snapshot = state
        .current_library_snapshot()
        .ok_or_else(|| Status::not_found("library snapshot unavailable"))?;
    let mut matches = snapshot
        .report
        .libraries
        .iter()
        .filter(|library| pool.operates_library(&library.serial))
        .filter(|library| library_contains_barcode(library, barcode))
        .map(|library| library.serial.clone())
        .collect::<Vec<_>>();
    matches.sort();
    matches.dedup();
    match matches.as_slice() {
        [library_serial] => Ok(library_serial.clone()),
        [] => Err(Status::not_found(format!(
            "cartridge {barcode} is not present in any library operated by this daemon"
        ))),
        _ => Err(Status::failed_precondition(format!(
            "cartridge {barcode} appears in multiple operated libraries: {}",
            matches.join(", ")
        ))),
    }
}

pub(crate) fn located_tapes_in_operated_libraries(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    library_constraint: Option<&str>,
) -> Result<HashMap<TapeUuid, String>, Status> {
    if let Some(library_serial) = library_constraint {
        if !pool.operates_library(library_serial) {
            return Err(Status::failed_precondition(format!(
                "library {library_serial} is not operated by this daemon"
            )));
        }
    }
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|error| Status::internal(error.to_string()))?;
    let voltags = crate::library::voltag_uuid_map(&index)?;
    let snapshot = state
        .current_library_snapshot()
        .ok_or_else(|| Status::not_found("library snapshot unavailable"))?;
    let mut locations = HashMap::new();
    for library in snapshot.report.libraries.iter().filter(|library| {
        pool.operates_library(&library.serial)
            && library_constraint.is_none_or(|expected| expected == library.serial)
    }) {
        let barcodes = library
            .drive_bays
            .iter()
            .filter(|bay| {
                bay.loaded
                    && pool
                        .drive_tx(&crate::drive_pool::DriveKey::new(
                            &library.serial,
                            bay.element_address,
                        ))
                        .is_ok()
            })
            .filter_map(|bay| bay.loaded_tape.as_deref())
            .chain(
                library
                    .slots
                    .iter()
                    .filter(|slot| slot.full)
                    .filter_map(|slot| slot.cartridge.as_deref()),
            );
        for barcode in barcodes {
            let Some(tape_uuid) = voltags
                .get(barcode)
                .and_then(|bytes| <TapeUuid>::try_from(bytes.as_slice()).ok())
            else {
                continue;
            };
            if let Some(previous) = locations.insert(tape_uuid, library.serial.clone()) {
                if previous != library.serial {
                    return Err(Status::failed_precondition(format!(
                        "catalogued cartridge {barcode} appears in multiple operated libraries: {previous}, {}",
                        library.serial
                    )));
                }
            }
        }
    }
    Ok(locations)
}

#[derive(Debug)]
enum ActorMountPlan {
    Ready(ActorMount),
    Evict {
        mount: ActorMount,
        seated: crate::write_owner::SeatedCartridge,
    },
}

impl ActorMountPlan {
    fn mount_mut(&mut self) -> &mut ActorMount {
        match self {
            Self::Ready(mount) | Self::Evict { mount, .. } => mount,
        }
    }
}

async fn resolve_and_reserve_actor_mount(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    library_serial: &str,
    tape_uuid: &TapeUuid,
) -> Result<(ActorMount, crate::write_owner::DriveReservation), Status> {
    resolve_and_reserve_actor_mount_inner(state, pool, library_serial, tape_uuid, None).await
}

/// Carry the supersede's identity through the same reservation and readiness path.
async fn resolve_and_reserve_actor_mount_inner(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    library_serial: &str,
    tape_uuid: &TapeUuid,
    recovering_tape: Option<TapeUuid>,
) -> Result<(ActorMount, crate::write_owner::DriveReservation), Status> {
    let (mount, drive, ()) = resolve_and_reserve_actor_mount_with_resource_inner(
        state,
        pool,
        library_serial,
        tape_uuid,
        || Ok(()),
        recovering_tape,
        None,
    )
    .await?;
    Ok((mount, drive))
}

/// Resource admission happens after securing a drive and before eviction or any
/// other media command. A closeout never holds memory while waiting for a drive.
async fn resolve_and_reserve_actor_mount_with_resource<R>(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    library_serial: &str,
    tape_uuid: &TapeUuid,
    resource: impl FnOnce() -> Result<R, Status>,
) -> Result<(ActorMount, crate::write_owner::DriveReservation, R), Status> {
    resolve_and_reserve_actor_mount_with_resource_inner(
        state,
        pool,
        library_serial,
        tape_uuid,
        resource,
        None,
        None,
    )
    .await
}

/// The optional recovery identity changes only the tape-fence decision at G1.
async fn resolve_and_reserve_actor_mount_with_resource_inner<R>(
    state: &ApiState,
    pool: &crate::write_owner::DrivePool,
    library_serial: &str,
    tape_uuid: &TapeUuid,
    resource: impl FnOnce() -> Result<R, Status>,
    recovering_tape: Option<TapeUuid>,
    mut bay_reserved: Option<&mut bool>,
) -> Result<(ActorMount, crate::write_owner::DriveReservation, R), Status> {
    let mut resource = Some(resource);
    loop {
        let busy_bays = pool.busy_bays(library_serial);
        #[cfg(test)]
        {
            let hook = pool.mount_busy_snapshot_hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(pool);
            }
        }
        let resolved = resolve_actor_mount_inner(
            state,
            library_serial,
            tape_uuid,
            &busy_bays,
            recovering_tape,
        );
        if resolved.as_ref().is_err_and(|error| {
            error.code() == tonic::Code::FailedPrecondition
                && (error.message().contains("busy") || error.message().contains("no free drive"))
        }) {
            let specific = resolved.as_ref().err().and_then(|error| {
                busy_bays
                    .iter()
                    .copied()
                    .find(|bay| error.message() == format!("drive bay 0x{bay:04x} is busy"))
            });
            // Cleanup can release both the reservation and its closing guard
            // after our busy snapshot, leaving no owner for the wait to join.
            // Replan on that release instead of returning the stale refusal.
            if pool.wait_busy_closeout(library_serial, specific).await
                || !busy_bays.is_subset(&pool.busy_bays(library_serial))
            {
                continue;
            }
        }
        let plan = resolved.map_err(|error| {
            if error.code() == tonic::Code::FailedPrecondition
                && (error.message().contains("busy") || error.message().contains("no free drive"))
            {
                let specific = busy_bays
                    .iter()
                    .copied()
                    .find(|bay| error.message() == format!("drive bay 0x{bay:04x} is busy"));
                pool.append_holders(error, |key| {
                    key.library_serial() == Some(library_serial)
                        && specific.is_none_or(|bay| key.bay() == Some(bay))
                })
            } else {
                error
            }
        })?;
        let bay = match &plan {
            ActorMountPlan::Ready(mount) | ActorMountPlan::Evict { mount, .. } => mount.bay,
        };
        let drive_key = crate::drive_pool::DriveKey::new(library_serial.to_string(), bay);
        pool.wait_drive_closeout(&drive_key).await;
        match pool.reserve_drive(&drive_key) {
            Ok(reservation) => {
                // Report reservation even when eviction fails before returning the mount.
                if let Some(reserved) = bay_reserved.as_deref_mut() {
                    *reserved = true;
                }
                let resource = resource.take().expect("resource admitted once")()?;
                match plan {
                    ActorMountPlan::Ready(mount) => {
                        ensure_actor_mount_media_readiness_admitted_inner(
                            state,
                            library_serial,
                            &mount,
                            recovering_tape.filter(|_| mount.source_slot.is_none()),
                        )?;
                        return Ok((mount, reservation, resource));
                    }
                    ActorMountPlan::Evict { mount, mut seated } => {
                        ensure_actor_mount_media_readiness_admitted_inner(
                            state,
                            library_serial,
                            &mount,
                            None,
                        )?;
                        if let Some(parked) = pool.parked_at(&seated.drive_key()) {
                            if parked.seated.library_serial == seated.library_serial
                                && parked.seated.barcode == seated.barcode
                                && parked.seated.home_slot == seated.home_slot
                            {
                                seated.tape_uuid = parked.seated.tape_uuid;
                                seated.prior_session_id = parked.seated.prior_session_id;
                            }
                        }
                        let reservation = dismount_reserved_cartridge(
                            state,
                            pool,
                            &seated,
                            DismountReason::Evicted,
                            reservation,
                        )
                        .await?;
                        return Ok((mount, reservation, resource));
                    }
                }
            }
            Err(err)
                if err.code() == tonic::Code::FailedPrecondition
                    && err.message().split("; held by: ").next()
                        == Some(format!("{} is busy", drive_key.label()).as_str()) =>
            {
                // The owner can also finish between a failed reservation and
                // the closeout wait; only a still-held bay justifies refusal.
                if pool.wait_busy_closeout(library_serial, Some(bay)).await
                    || !pool.busy_bays(library_serial).contains(&bay)
                {
                    continue;
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        }
    }
}

fn resolve_actor_mount(
    state: &ApiState,
    library_serial: &str,
    tape_uuid: &TapeUuid,
    busy_bays: &HashSet<u16>,
) -> Result<ActorMountPlan, Status> {
    resolve_actor_mount_inner(state, library_serial, tape_uuid, busy_bays, None)
}

/// Planning applies the same supersede-only suffix exception as reserved mounting.
fn resolve_actor_mount_inner(
    state: &ApiState,
    library_serial: &str,
    tape_uuid: &TapeUuid,
    busy_bays: &HashSet<u16>,
    recovering_tape: Option<TapeUuid>,
) -> Result<ActorMountPlan, Status> {
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|err| Status::internal(err.to_string()))?;
    let tape = index
        .get_tape(tape_uuid)
        .map_err(status_from_state_error)?
        .ok_or_else(|| {
            Status::not_found(format!(
                "tape UUID {} is not registered in the catalog",
                bytes_to_hex(tape_uuid)
            ))
        })?;
    let barcode = tape.voltag.clone();
    let voltag = barcode.clone().unwrap_or_else(|| "<no-voltag>".to_string());
    let snapshot = state
        .current_library_snapshot()
        .ok_or_else(|| Status::not_found("library not found"))?;
    let library = snapshot
        .report
        .libraries
        .iter()
        .find(|library| library.serial == library_serial)
        .ok_or_else(|| Status::not_found(format!("library {library_serial} not found")))?;
    // Only configured actor drives participate in maintenance or session placement.
    // A cartridge seated in an excluded drive is not movable by this owner.
    if let Some(pool) = &state.drive_pool {
        if let Some(bay) = library.drive_bays.iter().find(|bay| {
            bay.loaded
                && bay.loaded_tape.as_deref() == Some(voltag.as_str())
                && pool
                    .drive_tx(&crate::drive_pool::DriveKey::new(
                        library_serial,
                        bay.element_address,
                    ))
                    .is_err()
        }) {
            return Err(Status::failed_precondition(format!("cartridge {voltag} is seated in out-of-scope bay 0x{:04x} of library {library_serial}", bay.element_address)));
        }
    }
    if let Some(pool) = &state.drive_pool {
        if let Some(bay) = library.drive_bays.iter().find(|bay| {
            bay.loaded
                && bay.loaded_tape.as_deref() == Some(voltag.as_str())
                && pool
                    .drive_tx(&crate::drive_pool::DriveKey::new(
                        library_serial,
                        bay.element_address,
                    ))
                    .is_ok_and(|tx| tx.is_closed())
        }) {
            return Err(Status::unavailable(format!(
                "drive actor is unavailable in bay 0x{:04x} of library {library_serial}",
                bay.element_address
            )));
        }
    }
    let mut scoped = library.clone();
    if let Some(pool) = &state.drive_pool {
        scoped.drive_bays.retain(|bay| {
            pool.drive_tx(&crate::drive_pool::DriveKey::new(
                library_serial,
                bay.element_address,
            ))
            .is_ok_and(|tx| !tx.is_closed())
        });
    }
    let library = &scoped;
    // Validate inventory before a library-wide fence masks a missing cartridge.
    // Ignore reservations here so a readiness owner still yields its fence id.
    resolve_actor_mount_plan_from_library(library, voltag.as_str(), &HashSet::new())?;
    // Surface the fence identity even when its readiness waiter owns the bay.
    let seated = library
        .drive_bays
        .iter()
        .find(|bay| bay.loaded && bay.loaded_tape.as_deref() == Some(voltag.as_str()));
    // Drive admission precedes readiness. Keep the unmasked error when fencing
    // did not prevent an otherwise valid plan, including existing reservations.
    let plan = if let Some(runtime) = state.catalog.library_runtime() {
        let admit_bay = |bay| {
            runtime
                .admit_drive_data(
                    &remanence_state::DriveKey::new(library_serial, bay),
                    remanence_state::library_runtime::RefusalSubject::Tape(Some(*tape_uuid)),
                    remanence_state::library_log::AuditActor::System,
                )
                .map_err(|refusal| Status::failed_precondition(refusal.to_string()))
        };
        if let Some(seated) = seated {
            admit_bay(seated.element_address)?;
        }
        let mut excluded = busy_bays.clone();
        excluded.extend(drive_fenced_bays(&runtime, library));
        match resolve_actor_mount_plan_from_library(library, voltag.as_str(), &excluded) {
            Ok(plan) => Ok(plan),
            Err(_) => {
                let mut unmasked =
                    resolve_actor_mount_plan_from_library(library, voltag.as_str(), busy_bays);
                if let Ok(plan) = &mut unmasked {
                    admit_bay(plan.mount_mut().bay)?;
                }
                unmasked
            }
        }
    } else {
        resolve_actor_mount_plan_from_library(library, voltag.as_str(), busy_bays)
    };
    // D7: recovered only while in a drive; next landing: the supersede's own MOVE.
    crate::startup_media_readiness::ensure_media_readiness_admitted_inner(
        &index,
        state.catalog.library_runtime().as_ref(),
        "open session",
        library_serial,
        seated.map(|bay| bay.element_address),
        barcode.as_deref(),
        seated.is_none_or(|bay| bay.source_slot.is_some()),
        recovering_tape.filter(|_| seated.is_some()),
    )?;
    let mut plan = plan?;
    let mount = plan.mount_mut();
    mount.library_serial = library_serial.to_string();
    mount.barcode = barcode;
    enrich_actor_mount_from_catalog(&index, library_serial, mount)?;
    if mount.drive_serial.is_none() {
        mount.drive_serial = library
            .drive_bays
            .iter()
            .find(|drive| drive.element_address == mount.bay)
            .and_then(|drive| drive.installed.as_ref())
            .map(|drive| drive.serial.clone());
    }
    if let ActorMountPlan::Evict { seated, .. } = &mut plan {
        seated.library_serial = library_serial.to_string();
    }
    Ok(plan)
}

fn resolve_pinned_actor_mount(
    state: &ApiState,
    library_serial: &str,
    bay: u16,
    tape_uuid: &TapeUuid,
) -> Result<ActorMount, Status> {
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|err| Status::internal(err.to_string()))?;
    let tape = index
        .get_tape(tape_uuid)
        .map_err(status_from_state_error)?
        .ok_or_else(|| Status::not_found("tape not found"))?;
    let expected_barcode = tape.voltag.ok_or_else(|| {
        Status::failed_precondition(format!(
            "drive bay 0x{bay:04x} tape identity cannot be proven: catalog tape has no barcode"
        ))
    })?;
    let snapshot = state
        .current_library_snapshot()
        .ok_or_else(|| Status::not_found("library not found"))?;
    let library = snapshot
        .report
        .libraries
        .iter()
        .find(|library| library.serial == library_serial)
        .ok_or_else(|| Status::not_found(format!("library {library_serial} not found")))?;
    let drive_bay = library
        .drive_bays
        .iter()
        .find(|candidate| candidate.element_address == bay)
        .ok_or_else(|| Status::not_found(format!("drive bay 0x{bay:04x} not found")))?;
    if !drive_bay.loaded {
        return Err(Status::failed_precondition(format!(
            "drive bay 0x{bay:04x} is empty"
        )));
    }
    let observed_barcode = drive_bay.loaded_tape.as_deref().ok_or_else(|| {
        Status::failed_precondition(format!(
            "drive bay 0x{bay:04x} tape identity cannot be proven: loaded media has no readable barcode"
        ))
    })?;
    if observed_barcode != expected_barcode {
        return Err(Status::failed_precondition(format!(
            "drive bay 0x{bay:04x} tape identity cannot be proven: expected barcode {expected_barcode}, observed {observed_barcode}"
        )));
    }
    if let Some(runtime) = state.catalog.library_runtime() {
        runtime
            .admit_drive_data(
                &remanence_state::DriveKey::new(library_serial, bay),
                remanence_state::library_runtime::RefusalSubject::Tape(Some(*tape_uuid)),
                remanence_state::library_log::AuditActor::System,
            )
            .map_err(|refusal| Status::failed_precondition(refusal.to_string()))?;
    }
    let mut mount = ActorMount {
        bay,
        barcode: Some(observed_barcode.to_string()),
        source_slot: None,
        home_slot: drive_bay.source_slot,
        needs_drive_load: false,
        library_serial: library_serial.to_string(),
        drive_uuid: None,
        drive_serial: None,
    };
    enrich_actor_mount_from_catalog(&index, library_serial, &mut mount)?;
    Ok(mount)
}

fn enrich_actor_mount_from_catalog(
    index: &CatalogIndex,
    library_serial: &str,
    mount: &mut ActorMount,
) -> Result<(), Status> {
    if index
        .list_drives(true, true)
        .map_err(status_from_state_error)?
        .into_iter()
        .any(|drive| {
            drive.last_library_serial.as_deref() == Some(library_serial)
                && drive.last_element_address == Some(i64::from(mount.bay))
                && drive.state == "retired"
        })
    {
        return Err(Status::failed_precondition(
            "resolved drive is retired and excluded from mount resolution",
        ));
    }
    if let Some(drive) = index
        .get_actionable_drive_at(library_serial, i64::from(mount.bay))
        .map_err(status_from_state_error)?
    {
        mount.drive_uuid = Some(drive.drive_uuid);
        // Already an Option on the mount; it just used to be filled from a
        // String that was sometimes empty, so "no serial" arrived as Some("").
        mount.drive_serial = drive.serial;
    }
    Ok(())
}

fn ensure_actor_mount_media_readiness_admitted(
    state: &ApiState,
    library_serial: &str,
    mount: &ActorMount,
) -> Result<(), Status> {
    ensure_actor_mount_media_readiness_admitted_inner(state, library_serial, mount, None)
}

/// Resolve G1 against the state's runtime even though this catalog reader is raw.
fn ensure_actor_mount_media_readiness_admitted_inner(
    state: &ApiState,
    library_serial: &str,
    mount: &ActorMount,
    recovering_tape: Option<TapeUuid>,
) -> Result<(), Status> {
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|err| Status::internal(err.to_string()))?;
    crate::startup_media_readiness::ensure_media_readiness_admitted_inner(
        &index,
        state.catalog.library_runtime().as_ref(),
        "open session",
        library_serial,
        Some(mount.bay),
        mount.barcode.as_deref(),
        actor_mount_may_use_library_robotics(mount),
        recovering_tape,
    )
}

fn actor_mount_may_use_library_robotics(mount: &ActorMount) -> bool {
    mount.source_slot.is_some() || mount.home_slot.is_some()
}

fn ensure_mounted_session_media_readiness_admitted(
    state: &ApiState,
    action: &str,
    mounted: &crate::write_owner::MountedSession,
) -> Result<(), Status> {
    let index = remanence_state::CatalogReader::open(state.index_path.as_ref())
        .map_err(|err| Status::internal(err.to_string()))?;
    crate::startup_media_readiness::ensure_media_readiness_unconflicted(
        &index,
        state.catalog.library_runtime().as_ref(),
        action,
        mounted.library_serial.as_str(),
        Some(mounted.bay),
        mounted.barcode.as_deref(),
        mounted.home_slot.is_some(),
    )
}

fn resolve_actor_mount_plan_from_library(
    library: &Library,
    voltag: &str,
    busy_bays: &HashSet<u16>,
) -> Result<ActorMountPlan, Status> {
    if let Some(bay) = library
        .drive_bays
        .iter()
        .find(|bay| {
            bay.loaded
                && bay.loaded_tape.as_deref() == Some(voltag)
                && busy_bays.contains(&bay.element_address)
        })
        .map(|bay| bay.element_address)
    {
        return Err(Status::failed_precondition(format!(
            "drive bay 0x{bay:04x} is busy"
        )));
    }

    let masked_library;
    let resolution_library = if busy_bays.is_empty() {
        library
    } else {
        masked_library = library_with_pool_busy_bays_hidden(library, busy_bays);
        &masked_library
    };

    match resolve_load_target(resolution_library, voltag) {
        Ok(LoadPlan::AlreadyLoaded { bay }) => {
            let home_slot = library
                .drive_bays
                .iter()
                .find(|drive| drive.element_address == bay)
                .and_then(|drive| drive.source_slot);
            Ok(ActorMountPlan::Ready(ActorMount {
                bay,
                barcode: Some(voltag.to_string()),
                source_slot: None,
                home_slot,
                needs_drive_load: false,
                library_serial: String::new(),
                drive_uuid: None,
                drive_serial: None,
            }))
        }
        Ok(LoadPlan::Load { slot, bay }) => {
            ensure_target_bay_can_receive(library, bay)?;
            Ok(ActorMountPlan::Ready(ActorMount {
                bay,
                barcode: Some(voltag.to_string()),
                source_slot: Some(slot),
                home_slot: Some(slot),
                needs_drive_load: true,
                library_serial: String::new(),
                drive_uuid: None,
                drive_serial: None,
            }))
        }
        Err(LoadError::NotInLibrary) => Err(Status::not_found(format!(
            "cartridge {voltag} not found in library inventory (slot or drive)"
        ))),
        Err(LoadError::NoFreeDrive) => {
            let source_slot = library
                .slots
                .iter()
                .find(|slot| slot.cartridge.as_deref() == Some(voltag))
                .map(|slot| slot.element_address)
                .ok_or_else(|| {
                    Status::not_found(format!(
                        "cartridge {voltag} not found in library inventory (slot or drive)"
                    ))
                })?;
            let candidate = library.drive_bays.iter().find(|bay| {
                bay.loaded
                    && !busy_bays.contains(&bay.element_address)
                    && bay
                        .installed
                        .as_ref()
                        .and_then(|drive| drive.sg_path.as_ref())
                        .is_some()
                    && bay.source_slot.is_some_and(|home_slot| {
                        library.slots.iter().any(|slot| {
                            slot.element_address == home_slot
                                && slot.accessible
                                && slot.exception.is_none()
                                && !slot.full
                        })
                    })
            });
            let Some(candidate) = candidate else {
                return Err(Status::failed_precondition(format!(
                    "no free drive bay available to load cartridge {voltag}"
                )));
            };
            let home_slot = candidate
                .source_slot
                .expect("eviction candidate must have an empty home slot");
            Ok(ActorMountPlan::Evict {
                mount: ActorMount {
                    bay: candidate.element_address,
                    barcode: Some(voltag.to_string()),
                    source_slot: Some(source_slot),
                    home_slot: Some(source_slot),
                    needs_drive_load: true,
                    library_serial: String::new(),
                    drive_uuid: None,
                    drive_serial: None,
                },
                seated: crate::write_owner::SeatedCartridge {
                    bay: candidate.element_address,
                    library_serial: String::new(),
                    barcode: candidate.loaded_tape.clone(),
                    home_slot,
                    tape_uuid: None,
                    prior_session_id: None,
                },
            })
        }
        Err(err) => Err(Status::internal(format!(
            "resolve load target for cartridge {voltag}: {err}"
        ))),
    }
}

#[cfg(test)]
fn resolve_actor_mount_from_library(
    library: &Library,
    voltag: &str,
    busy_bays: &HashSet<u16>,
) -> Result<ActorMount, Status> {
    match resolve_actor_mount_plan_from_library(library, voltag, busy_bays)? {
        ActorMountPlan::Ready(mount) => Ok(mount),
        ActorMountPlan::Evict { .. } => Err(Status::failed_precondition(format!(
            "no free drive bay available to load cartridge {voltag}"
        ))),
    }
}

/// Planning exclusions read typed endpoint fences without recording a refusal.
fn drive_fenced_bays(
    runtime: &remanence_state::library_runtime::LibraryRuntime,
    library: &Library,
) -> HashSet<u16> {
    library
        .drive_bays
        .iter()
        .filter(|bay| {
            runtime
                .drive_fenced(&remanence_state::DriveKey::new(
                    &library.serial,
                    bay.element_address,
                ))
                .is_some()
        })
        .map(|bay| bay.element_address)
        .collect()
}

fn library_with_pool_busy_bays_hidden(library: &Library, busy_bays: &HashSet<u16>) -> Library {
    let mut masked = library.clone();
    for bay in &mut masked.drive_bays {
        if busy_bays.contains(&bay.element_address) {
            bay.loaded = true;
            bay.loaded_tape = Some("<pool-reserved>".to_string());
        }
    }
    masked
}

fn ensure_target_bay_can_receive(
    library: &remanence_library::Library,
    target_bay: u16,
) -> Result<(), Status> {
    let bay = library
        .drive_bays
        .iter()
        .find(|drive| drive.element_address == target_bay)
        .ok_or_else(|| Status::not_found(format!("drive bay 0x{target_bay:04x} not found")))?;
    if bay.loaded {
        return Err(Status::failed_precondition(format!(
            "drive bay 0x{target_bay:04x} is not empty"
        )));
    }
    Ok(())
}

fn uuid_from_proto(value: &[u8], field: &str) -> Result<Uuid, Status> {
    Uuid::from_slice(value).map_err(|_| Status::invalid_argument(format!("{field} must be a UUID")))
}

/// Reserve the exact tape and drive for the shared explicit recovery operation.
/// The spawned owner retains reservations even if the RPC client disconnects.
pub(crate) async fn supersede_tail(
    state: &ApiState,
    request: crate::pb::SupersedeTailRequest,
    actor: remanence_state::AuditActor,
) -> Result<crate::pb::SupersedeTailResponse, Status> {
    let state = state.clone();
    tokio::spawn(async move {
        let tape_uuid =
            crate::catalog_conversion::decode_uuid_bytes(&request.tape_uuid, "tape_uuid")?;
        let pool = state.drive_pool()?.clone();
        pool.wait_tape_closeout(tape_uuid).await;
        let _tape_reservation = pool.reserve_tape(tape_uuid)?;
        let library_serial = resolve_tape_library_serial(&state, &pool, &tape_uuid)?;
        let (mount, _drive_reservation) = resolve_and_reserve_actor_mount_inner(
            &state,
            &pool,
            &library_serial,
            &tape_uuid,
            Some(tape_uuid),
        )
        .await?;
        pool.set_internal_holder(
            &mount.drive_key(),
            mount.drive_serial.as_deref(),
            "supersede_tail",
        );
        let drive = pool.drive_tx(&mount.drive_key())?;
        if let Some(slot) = mount.source_slot {
            changer_move(&pool, &mount.library_serial, slot, mount.bay).await?;
        }
        let (reply, response) = oneshot::channel();
        let command = crate::write_owner::DriveCommand::SupersedeTail {
            request,
            actor,
            needs_drive_load: mount.needs_drive_load,
            library_serial: mount.library_serial.clone(),
            barcode: mount.barcode.clone(),
            source_slot: mount.source_slot,
            drive_serial: mount.drive_serial.clone(),
            reply,
        };
        if drive.send(command).await.is_err() {
            compensate_open_mount(&pool, &mount).await;
            return Err(Status::unavailable("drive actor is unavailable"));
        }
        let result = response
            .await
            .map_err(|_| Status::unavailable("drive actor stopped during tail recovery"))?;
        // An error after a slot move can park a load that never harvested.
        if result.is_err() && mount.source_slot.is_some() {
            if let Err(err) = state
                .calibration_store()
                .record_possible_write_recovery(tape_uuid)
            {
                tracing::warn!(
                    target: "remanence_calibration",
                    tape_uuid = %Uuid::from_bytes(tape_uuid),
                    error = %err,
                    "supersede_tail parked-cartridge calibration invalidation failed"
                );
            }
        }
        if let Some(home_slot) = mount.home_slot {
            let parked = pool.park_cartridge(crate::write_owner::SeatedCartridge {
                bay: mount.bay,
                library_serial: mount.library_serial,
                barcode: mount.barcode,
                home_slot,
                tape_uuid: Some(tape_uuid),
                prior_session_id: None,
            });
            schedule_idle_dismount(state.clone(), parked);
        }
        // Wake only after releasing ownership, so the worker can claim immediately.
        drop(_drive_reservation);
        drop(_tape_reservation);
        if result.as_ref().is_ok_and(|response| response.completed) {
            state.closeout_work.wake_tape(tape_uuid);
        }
        result
    })
    .await
    .map_err(|e| Status::internal(e.to_string()))?
}

/// A completed durable seal takes precedence over transient ownership. This
/// read-only check leaves incomplete host-only projection repair to admission.
pub(crate) fn refuse_sealed_tape(index: &CatalogIndex, tape: TapeUuid) -> Result<(), Status> {
    if index
        .get_tape(&tape)
        .map_err(crate::status_from_state_error)?
        .is_some_and(|row| row.state == "sealed")
    {
        return Err(Status::failed_precondition("tape is sealed"));
    }
    Ok(())
}

/// Observe the reservation at the worker handoff, isolated by library and tape.
#[cfg(test)]
pub(crate) mod before_closeout_wake {
    type Key = ([u8; 16], super::TapeUuid);
    type Observers = std::collections::HashMap<Key, std::sync::mpsc::Sender<bool>>;
    static OBSERVERS: std::sync::LazyLock<std::sync::Mutex<Observers>> =
        std::sync::LazyLock::new(Default::default);

    pub(crate) fn observe(key: Key) -> std::sync::mpsc::Receiver<bool> {
        let (send, receive) = std::sync::mpsc::channel();
        assert!(OBSERVERS.lock().unwrap().insert(key, send).is_none());
        receive
    }

    pub(super) fn check(state: &super::ApiState, tape: super::TapeUuid) {
        if let Some(runtime) = state.catalog.library_runtime() {
            let key = (runtime.manifest().library_uuid(), tape);
            let observer = OBSERVERS.lock().unwrap().remove(&key);
            if let Some(send) = observer {
                let acquired = state
                    .drive_pool
                    .as_ref()
                    .unwrap()
                    .reserve_tape(tape)
                    .is_ok();
                send.send(acquired).unwrap();
            }
        }
    }
}

/// Maintenance owns the exact tape and drive through the closeout barrier and
/// publication; a disconnected operation watcher does not release ownership.
pub(crate) async fn closeout_tape(
    state: &ApiState,
    tape_uuid: [u8; 16],
    expected_pool: Option<String>,
    progress: crate::closeout_progress::CloseoutProgress,
) -> Result<(), Status> {
    let reservation = if let Some(pool) = &state.drive_pool {
        Some(pool.reserve_tape_after_closeout(tape_uuid).await?)
    } else {
        None
    };
    // Resolve the fence with a short-lived reader before reserving any bay.
    // Even a catalog failure must wake the worker after the operator attempt.
    let fenced = state.index().and_then(|index| {
        index
            .tape_io_is_fenced(Some(&tape_uuid), None, None)
            .map_err(status_from_state_error)
    });
    let result = match fenced {
        Err(error) => {
            drop(reservation);
            Err(error)
        }
        Ok(true) => {
            drop(reservation);
            Err(crate::closeout_obligation::RetryCause::Operator.attach(
                Status::failed_precondition("terminal recovery blocked by active tape-I/O fence"),
            ))
        }
        Ok(false) => {
            closeout_tape_reserved(state, tape_uuid, expected_pool, progress, reservation).await
        }
    };
    #[cfg(test)]
    before_closeout_wake::check(state, tape_uuid);
    state.closeout_work.wake_tape(tape_uuid);
    result
}

/// Retain the worker's original reservation through dispatch; never create an
/// unowned gap or wait for our own hold.
async fn closeout_tape_reserved(
    state: &ApiState,
    tape_uuid: [u8; 16],
    expected_pool: Option<String>,
    progress: crate::closeout_progress::CloseoutProgress,
    _tape: Option<crate::write_owner::TapeReservation>,
) -> Result<(), Status> {
    let (scheme, block_size, extent_count) = {
        let index = state.index()?;
        let tape = index
            .get_tape(&tape_uuid)
            .map_err(crate::status_from_state_error)?
            .ok_or_else(|| Status::not_found("tape not found"))?;
        if expected_pool
            .as_deref()
            .is_some_and(|p| tape.pool_id.as_deref() != Some(p))
        {
            return Err(Status::failed_precondition(
                "CloseoutTape expected_pool_id does not match the tape's assigned pool",
            ));
        }
        let authority = remanence_state::TapeAuthority::open(
            state.checkpoint_journal_dir.as_ref(),
            tape_uuid,
            index.path(),
        )
        .map_err(crate::status_from_state_error)?;
        let lease = authority
            .acquire_exclusive()
            .map_err(crate::status_from_state_error)?;
        let snapshot = lease.freeze().map_err(crate::status_from_state_error)?;
        progress.bind(snapshot.tape_summary(), "rebuilt");
        drop(index);
        progress.record(
            &mut {
                let mut index = state.catalog.write_handle();
                if let Some(pool) = &state.drive_pool {
                    index.set_readiness_observer(pool.readiness_wake.clone());
                }
                index
            },
            &crate::write_owner::TerminalAuthority::from_api(state)?,
            crate::closeout_progress::CloseoutEvent::Started,
            None,
        )?;
        if snapshot
            .has_closeout_operation(*progress.id.as_bytes())
            .map_err(crate::status_from_state_error)?
            || !snapshot.tape_summary().closeout_due()
        {
            return Ok(());
        }
        let summary = snapshot.tape_summary();
        let scheme = summary
            .scheme
            .as_ref()
            .ok_or_else(|| Status::internal("closeout lacks scheme"))?;
        (scheme.clone(), summary.block_size, summary.uncovered.len())
    };
    let pool = state.drive_pool()?.clone();
    let library_serial = resolve_tape_library_serial(state, &pool, &tape_uuid)?;
    let (mount, _drive, permit) = resolve_and_reserve_actor_mount_with_resource(
        state,
        &pool,
        &library_serial,
        &tape_uuid,
        || {
            state
                .io_memory
                .reserve_closeout(&scheme, block_size, extent_count, tape_uuid)
        },
    )
    .await?;
    progress.reserved(permit.bytes());
    pool.set_internal_holder(
        &mount.drive_key(),
        mount.drive_serial.as_deref(),
        "tape_closeout",
    );
    let drive = pool.drive_tx(&mount.drive_key())?;
    if let Some(slot) = mount.source_slot {
        changer_move(&pool, &mount.library_serial, slot, mount.bay).await?;
    }
    let (reply, response) = oneshot::channel();
    let result = async {
        drive
            .send(crate::write_owner::DriveCommand::CloseoutTape {
                permit,
                progress,
                tape_uuid,
                expected_pool,
                needs_drive_load: mount.needs_drive_load,
                library_serial: mount.library_serial.clone(),
                barcode: mount.barcode.clone(),
                source_slot: mount.source_slot,
                drive_serial: mount.drive_serial.clone(),
                reply,
            })
            .await
            .map_err(|_| Status::unavailable("drive actor is unavailable"))?;
        response
            .await
            .map_err(|_| Status::unavailable("drive actor stopped during closeout"))?
    }
    .await;
    // An error after a slot move can park a load that never harvested.
    if result.is_err() && mount.source_slot.is_some() {
        if let Err(err) = state
            .calibration_store()
            .record_possible_write_recovery(tape_uuid)
        {
            tracing::warn!(
                target: "remanence_calibration",
                tape_uuid = %Uuid::from_bytes(tape_uuid),
                error = %err,
                "closeout_tape_reserved parked-cartridge calibration invalidation failed"
            );
        }
    }
    if let Some(home_slot) = mount.home_slot {
        let parked = pool.park_cartridge(crate::write_owner::SeatedCartridge {
            bay: mount.bay,
            library_serial: mount.library_serial,
            barcode: mount.barcode,
            home_slot,
            tape_uuid: Some(tape_uuid),
            prior_session_id: None,
        });
        schedule_idle_dismount(state.clone(), parked);
    }
    result
}

/// Run the full pinned write open, as a handler would, with a caller-gone
/// flag the test controls.
#[cfg(test)]
pub(crate) async fn test_open_write_for_caller(
    state: &ApiState,
    tape_uuid: TapeUuid,
    pool_id: &str,
    caller_gone: Arc<AtomicBool>,
) -> Result<pb::WriteSession, Status> {
    let pool = state.drive_pool()?.clone();
    open_write_session_reserved_for_caller(
        remanence_state::AuditActor::System,
        state,
        &pool,
        WriteSessionTarget::PinnedTape {
            tape_uuid,
            required_pool_id: pool_id.to_string(),
        },
        None,
        Some(caller_gone),
    )
    .await
}

/// Run a write open's mount resolution with model actors: any eviction
/// (unload, move home), then the load move. Returns the bay and source slot.
#[cfg(test)]
pub(crate) async fn test_mount_for_write(
    state: &ApiState,
    library_serial: &str,
    tape_uuid: &TapeUuid,
) -> Result<(u16, Option<u16>), Status> {
    let pool = state.drive_pool()?;
    let (mount, reservation) =
        resolve_and_reserve_actor_mount(state, pool, library_serial, tape_uuid).await?;
    if let Some(slot) = mount.source_slot {
        changer_move(pool, &mount.library_serial, slot, mount.bay).await?;
    }
    drop(reservation);
    Ok((mount.bay, mount.source_slot))
}

/// Exercise the real idle timer and eviction removal entry points with model actors.
#[cfg(test)]
pub(crate) async fn test_remove_seated_cartridge(
    state: &ApiState,
    path: &str,
    seated: crate::write_owner::SeatedCartridge,
) {
    let pool = state.drive_pool().unwrap();
    if path == "idle" {
        let parked = pool.parked_at(&seated.drive_key()).unwrap();
        schedule_idle_dismount(state.clone(), parked.clone());
        tokio::time::timeout(Duration::from_secs(10), async {
            while pool.parked_is_current(&parked) {
                if state
                    .index()
                    .unwrap()
                    .tape_io_is_fenced(
                        seated.tape_uuid.as_ref(),
                        seated.barcode.as_deref(),
                        Some(&seated.drive_key()),
                    )
                    .unwrap()
                {
                    if let Ok(reservation) = pool.reserve_drive(&seated.drive_key()) {
                        drop(reservation);
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("idle removal finishes");
    } else {
        let reservation = pool.reserve_drive(&seated.drive_key()).unwrap();
        if let Err(error) =
            dismount_reserved_cartridge(state, pool, &seated, DismountReason::Evicted, reservation)
                .await
        {
            assert!(
                state
                    .index()
                    .unwrap()
                    .tape_io_is_fenced(
                        seated.tape_uuid.as_ref(),
                        seated.barcode.as_deref(),
                        Some(&seated.drive_key())
                    )
                    .unwrap(),
                "{error}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use remanence_library::scsi::{DeviceType, Inquiry};
    use remanence_library::{
        DriveBay, ElementLayout, IdentitySource, IePort, InstalledDrive, Slot,
    };
    use remanence_parity::{
        FileRowsKind, FileRowsReport, ParityConfig, TapeFileEntry, TapeFileKind,
    };
    use remanence_state::{
        CommitFixture, NativeObjectInstanceProjectionInput, NativeObjectProjectionInput,
        ObjectProjectionFixture, ObjectRecoveryFixture, ObjectRecoveryFixtureRepresentation,
        PoolSelectionPolicyName, ProvisionTapeInput, TapeJournalIndexInput, TapePoolConfig,
        TapePoolProjectionInput,
    };
    use std::path::{Path, PathBuf};

    /// Own the exact tape as startup recovery does, then run the automatic route.
    async fn recover_automatic_owned(state: &ApiState, tape_uuid: TapeUuid) -> Result<(), Status> {
        let pool = state.drive_pool()?.clone();
        let tape_reservation = pool.reserve_tape(tape_uuid)?;
        recover_automatic_terminal_tape(state, &pool, tape_reservation, tape_uuid).await
    }

    #[test]
    fn batched_selection_avoids_no_free_bay_failure_for_loaded_fresh_tape() {
        const LEGACY_UUID: [u8; 16] = [1; 16];
        const FRESH_UUID: [u8; 16] = [2; 16];
        const BLOCK_SIZE: u32 = 256 * 1024;

        let temp = tempfile::tempdir().expect("temporary mixed-estate catalog");
        let mut index = remanence_state::projector::open(temp.path().join("state.sqlite"))
            .map(|catalog| catalog.write_handle())
            .expect("open mixed-estate catalog");
        index
            .upsert_tape_pool_projection(TapePoolProjectionInput {
                pool_id: "camera.copy-a".to_string(),
                display_name: None,
                copy_class: None,
                content_class: None,
                created_at_utc: None,
            })
            .expect("project pool");
        for (tape_uuid, voltag) in [(LEGACY_UUID, "LEG001L9"), (FRESH_UUID, "NEW002L9")] {
            index
                .provision_tape(ProvisionTapeInput {
                    tape_uuid,
                    voltag: voltag.to_string(),
                    block_size: BLOCK_SIZE,
                    parity: ParityConfig::None,
                    force: false,
                })
                .expect("provision pool tape");
            index
                .project_tape_pool_membership(tape_uuid, "camera.copy-a")
                .expect("assign pool tape");
        }
        index
            .project_committed_tape_file_bundle(
                TapeJournalIndexInput {
                    tape_uuid: LEGACY_UUID,
                    block_size: BLOCK_SIZE,
                    scheme: None,
                    journal_offset_bytes: 0,
                },
                &FileRowsReport {
                    kind: FileRowsKind::Object,
                    entries: vec![TapeFileEntry {
                        tape_file_number: 1,
                        kind: TapeFileKind::Object,
                        block_count: 3,
                        physical_start_hint: Some(0),
                        object_id: None,
                        first_parity_data_ordinal: None,
                        epoch_id: None,
                        protected_ordinal_start: None,
                        protected_ordinal_end_exclusive: None,
                        canonical_metadata_hash: None,
                        object_recovery_row: None,
                    }],
                    highest_protected_ordinal: 0,
                    total_committed_ordinals: 3,
                },
            )
            .expect("project legacy tape usage");
        let cfg = TapePoolConfig {
            scheme: None,
            id: "camera.copy-a".to_string(),
            display_name: None,
            copy_class: None,
            content_class: None,
            selection_policy: PoolSelectionPolicyName::CompleteOrFill,
            watermark_low: 0.92,
            watermark_high: 0.97,
            capacity_cap_bytes: None,
            block_size_bytes: u64::from(BLOCK_SIZE),
            min_object_size_bytes: 0,
        };

        let batched = crate::select_tape_in_pool_for_write_session(
            &index,
            &cfg,
            0,
            &HashSet::new(),
            &temp.path().join("tapes"),
        )
        .expect("batched selection should choose the loaded fresh tape");
        assert_eq!(batched.tape_uuid, FRESH_UUID);

        let mut fresh_bay = drive_bay(0x0101, true, Some("NEW002L9"));
        fresh_bay.source_slot = None;
        let mut occupied_bay = drive_bay(0x0102, true, Some("OTHER1L9"));
        occupied_bay.source_slot = None;
        let library = test_library(
            vec![fresh_bay, occupied_bay],
            vec![slot(0x0401, "LEG001L9")],
        );
        let mount = resolve_actor_mount_from_library(&library, "NEW002L9", &HashSet::new())
            .expect("already-loaded fresh tape should not require a free bay");
        assert_eq!(mount.bay, 0x0101);
        assert!(!mount.needs_drive_load);
    }

    #[test]
    fn actor_mount_resolution_skips_pool_busy_bay_for_slot_load() {
        let library = test_library(
            vec![
                drive_bay(0x0101, false, None),
                drive_bay(0x0102, false, None),
            ],
            vec![slot(0x0401, "RMN001L9")],
        );
        let mount =
            resolve_actor_mount_from_library(&library, "RMN001L9", &HashSet::from([0x0101]))
                .expect("resolve mount");

        assert_eq!(mount.bay, 0x0102);
        assert_eq!(mount.source_slot, Some(0x0401));
        assert_eq!(mount.home_slot, Some(0x0401));
        assert!(actor_mount_may_use_library_robotics(&mount));
        assert!(mount.needs_drive_load);
    }

    #[test]
    fn already_loaded_actor_mount_with_home_slot_may_use_robotics_on_close() {
        let library = test_library(
            vec![drive_bay(0x0101, true, Some("RMN001L9"))],
            vec![slot(0x0401, "OTHERL9")],
        );
        let mount = resolve_actor_mount_from_library(&library, "RMN001L9", &HashSet::new())
            .expect("resolve loaded mount");

        assert_eq!(mount.bay, 0x0101);
        assert_eq!(mount.source_slot, None);
        assert_eq!(mount.home_slot, Some(0x0401));
        assert!(actor_mount_may_use_library_robotics(&mount));
        assert!(!mount.needs_drive_load);
    }

    #[test]
    fn tape_location_resolution_selects_the_unique_operated_library() {
        const TAPE_UUID: TapeUuid = [0xA1; 16];
        let typed = crate::tests::TypedRoot::open_with_tapes(&[(TAPE_UUID, "LOC001L9")]);
        let mut state = typed.api_state();
        let library_a = test_library(vec![], vec![slot(0x0401, "OTHER1L9")]);
        let mut library_b = test_library(vec![], vec![slot(0x0401, "LOC001L9")]);
        library_b.serial = "LIB002".to_string();
        state.library_snapshot = Some(std::sync::Arc::new(std::sync::RwLock::new(
            std::sync::Arc::new(crate::live_status::LibrarySnapshot {
                report: remanence_library::DiscoveryReport {
                    unattached_drives: Vec::new(),
                    complete: true,
                    incomplete_evidence: Vec::new(),
                    libraries: vec![library_a, library_b],
                    warnings: Vec::new(),
                },
                captured_at: time::OffsetDateTime::UNIX_EPOCH,
            }),
        )));
        let (changer_a, _) = tokio::sync::mpsc::channel(1);
        let (changer_b, _) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new_with_lifecycle(
            HashMap::from([
                ("LIB001".to_string(), changer_a),
                ("LIB002".to_string(), changer_b),
            ]),
            HashMap::new(),
            std::sync::Arc::new(HashMap::new()),
            crate::drive_pool::DrivePoolLifecycle::default(),
        );

        assert_eq!(
            resolve_tape_library_serial(&state, &pool, &TAPE_UUID)
                .expect("resolve unique physical location"),
            "LIB002"
        );
    }

    #[test]
    fn tape_location_resolution_rejects_duplicate_operated_locations() {
        const TAPE_UUID: TapeUuid = [0xA2; 16];
        let typed = crate::tests::TypedRoot::open_with_tapes(&[(TAPE_UUID, "DUP001L9")]);
        let mut state = typed.api_state();
        let library_a = test_library(vec![], vec![slot(0x0401, "DUP001L9")]);
        let mut library_b = test_library(vec![], vec![slot(0x0401, "DUP001L9")]);
        library_b.serial = "LIB002".to_string();
        state.library_snapshot = Some(std::sync::Arc::new(std::sync::RwLock::new(
            std::sync::Arc::new(crate::live_status::LibrarySnapshot {
                report: remanence_library::DiscoveryReport {
                    unattached_drives: Vec::new(),
                    complete: true,
                    incomplete_evidence: Vec::new(),
                    libraries: vec![library_a, library_b],
                    warnings: Vec::new(),
                },
                captured_at: time::OffsetDateTime::UNIX_EPOCH,
            }),
        )));
        let (changer_a, _) = tokio::sync::mpsc::channel(1);
        let (changer_b, _) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new_with_lifecycle(
            HashMap::from([
                ("LIB001".to_string(), changer_a),
                ("LIB002".to_string(), changer_b),
            ]),
            HashMap::new(),
            std::sync::Arc::new(HashMap::new()),
            crate::drive_pool::DrivePoolLifecycle::default(),
        );

        let err = resolve_tape_library_serial(&state, &pool, &TAPE_UUID)
            .expect_err("duplicate physical location must fail closed");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(err.message().contains("LIB001, LIB002"), "{err}");
    }

    #[test]
    fn actor_mount_resolution_rejects_already_loaded_busy_bay() {
        let library = test_library(
            vec![
                drive_bay(0x0101, true, Some("RMN001L9")),
                drive_bay(0x0102, false, None),
            ],
            vec![],
        );

        let err = resolve_actor_mount_from_library(&library, "RMN001L9", &HashSet::from([0x0101]))
            .expect_err("busy loaded bay must not be reused");

        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(err.message().contains("busy"), "{err}");
    }

    #[test]
    fn actor_mount_plan_evicts_only_an_idle_cart_with_an_empty_home_slot() {
        let mut loaded = drive_bay(0x0101, true, Some("OLD001L9"));
        loaded.source_slot = Some(0x0401);
        let library = test_library(
            vec![loaded],
            vec![empty_slot(0x0401), slot(0x0402, "RMN002L9")],
        );

        let plan = resolve_actor_mount_plan_from_library(&library, "RMN002L9", &HashSet::new())
            .expect("idle seated cart should be evictable");
        let ActorMountPlan::Evict { mount, seated } = plan else {
            panic!("expected an eviction plan");
        };
        assert_eq!(mount.bay, 0x0101);
        assert_eq!(mount.source_slot, Some(0x0402));
        assert!(mount.needs_drive_load);
        assert_eq!(seated.barcode.as_deref(), Some("OLD001L9"));
        assert_eq!(seated.home_slot, 0x0401);

        let err =
            resolve_actor_mount_plan_from_library(&library, "RMN002L9", &HashSet::from([0x0101]))
                .expect_err("a reserved seated cart must never be evicted");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(err.message().contains("no free drive"), "{err}");
    }

    const POOL_A: &str = "fieldtest-a";
    const POOL_B: &str = "fieldtest-b";
    const POOL_TAPE_A: TapeUuid = [0xA1; 16];
    const POOL_TAPE_B: TapeUuid = [0xB1; 16];

    /// Motion committed before shutdown completes, but the same reserved bay
    /// cannot be used to start another mount after the cutoff.
    #[tokio::test]
    async fn shutdown_gate_finishes_admitted_mount_and_refuses_new_motion() {
        let mut harness = three_bay_two_pool_harness(
            vec![drive_bay(0x0101, false, None)],
            vec![slot(0x0401, "FTA001L9")],
        );
        let state = harness.state.clone();
        let task =
            tokio::spawn(async move { test_mount_for_write(&state, "LIB001", &POOL_TAPE_A).await });
        let command = tokio::time::timeout(Duration::from_secs(5), harness.changer_rx.recv())
            .await
            .unwrap()
            .unwrap();
        harness.state.begin_shutdown();
        let crate::write_owner::ChangerCommand::Move {
            reply,
            dismount_guard,
            ..
        } = command
        else {
            panic!("expected mount MOVE");
        };
        drop(dismount_guard);
        reply.send(Ok(())).unwrap();
        assert!(task.await.unwrap().is_ok(), "admitted mount completes");
        let error = test_mount_for_write(&harness.state, "LIB001", &POOL_TAPE_A)
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);
        // A caller retaining a previous reservation must also pass motion admission.
        let next = changer_move(&harness.pool, "LIB001", 0x0401, 0x0101);
        tokio::pin!(next);
        tokio::select! {
            result = &mut next => {
                let error = result.unwrap_err();
                assert_eq!(error.metadata().get("remanence-shutdown").unwrap(), "true");
            }
            command = harness.changer_rx.recv() => panic!("new MOVE after shutdown: {}", command.is_some()),
        }
        assert!(harness.changer_rx.try_recv().is_err());
    }

    /// Shutdown must publish its cutoff even while a readiness caller owns the
    /// old admission mutex; that caller may be waiting on catalog or audit I/O.
    #[test]
    fn shutdown_gate_does_not_wait_for_readiness_admission() {
        let harness = dismount_harness(0);
        let guard = harness.state.operations.readiness_start.lock().unwrap();
        let (done, received) = std::sync::mpsc::channel();
        let state = harness.state.clone();
        let thread = std::thread::spawn(move || {
            state.begin_shutdown();
            done.send(()).unwrap();
        });
        let result = received.recv_timeout(Duration::from_secs(2));
        // Always release/join even on the base revision, so failure cannot leak a thread.
        drop(guard);
        thread.join().unwrap();
        assert!(
            result.is_ok(),
            "shutdown cutoff was delayed by readiness admission"
        );
        assert!(harness.pool.is_shutting_down());
    }

    struct ThreeBayHarness {
        typed: crate::tests::TypedRoot,
        state: ApiState,
        pool: crate::write_owner::DrivePool,
        drive_rxs: HashMap<u16, mpsc::Receiver<crate::write_owner::DriveCommand>>,
        changer_rx: mpsc::Receiver<crate::write_owner::ChangerCommand>,
    }

    /// Three drive bays in LIB001 and one catalogued cartridge for each of two
    /// pools: FTA001L9 in fieldtest-a and FTB001L9 in fieldtest-b. The caller
    /// places the cartridges in the snapshot.
    fn three_bay_two_pool_harness(drive_bays: Vec<DriveBay>, slots: Vec<Slot>) -> ThreeBayHarness {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        const BLOCK_SIZE: u32 = 256 * 1024;
        let typed = crate::tests::TypedRoot::open_with_tapes(&[
            (POOL_TAPE_A, "FTA001L9"),
            (POOL_TAPE_B, "FTB001L9"),
        ]);
        let mut index = typed.catalog().write_handle();
        let mut pool_configs = Vec::new();
        for (pool_id, tape_uuid) in [(POOL_A, POOL_TAPE_A), (POOL_B, POOL_TAPE_B)] {
            index
                .upsert_tape_pool_projection(TapePoolProjectionInput {
                    pool_id: pool_id.to_string(),
                    display_name: None,
                    copy_class: None,
                    content_class: None,
                    created_at_utc: None,
                })
                .expect("project pool");
            index
                .project_tape_pool_membership(tape_uuid, pool_id)
                .expect("assign pool tape");
            pool_configs.push(TapePoolConfig {
                scheme: None,
                id: pool_id.to_string(),
                display_name: None,
                copy_class: None,
                content_class: None,
                selection_policy: PoolSelectionPolicyName::CompleteOrFill,
                watermark_low: 0.92,
                watermark_high: 0.97,
                capacity_cap_bytes: None,
                block_size_bytes: u64::from(BLOCK_SIZE),
                min_object_size_bytes: 0,
            });
        }
        let mut state = ApiState::new_with_pool_configs(typed.catalog(), pool_configs);
        state.checkpoint_journal_dir = Arc::new(typed.paths().journal_dir.join("tapes"));
        state.default_library_serial = Some(Arc::new("LIB001".to_string()));
        state.library_snapshot = Some(Arc::new(std::sync::RwLock::new(Arc::new(
            crate::live_status::LibrarySnapshot {
                report: remanence_library::DiscoveryReport {
                    unattached_drives: Vec::new(),
                    complete: true,
                    incomplete_evidence: Vec::new(),
                    libraries: vec![test_library(drive_bays, slots)],
                    warnings: Vec::new(),
                },
                captured_at: time::OffsetDateTime::UNIX_EPOCH,
            },
        ))));
        let mut drive_txs = HashMap::new();
        let mut drive_rxs = HashMap::new();
        let mut reservations = HashMap::new();
        for bay in [0x0101, 0x0102, 0x0103] {
            let (tx, rx) = mpsc::channel(1);
            drive_txs.insert(bay, tx);
            drive_rxs.insert(bay, rx);
            reservations.insert(bay, AtomicBool::new(false));
        }
        let (changer_tx, changer_rx) = mpsc::channel(1);
        let pool =
            crate::write_owner::DrivePool::new(changer_tx, drive_txs, Arc::new(reservations));
        state.drive_pool = Some(pool.clone());
        ThreeBayHarness {
            typed,
            state,
            pool,
            drive_rxs,
            changer_rx,
        }
    }

    /// A completed closeout must not strand the busy snapshot used by eviction.
    #[tokio::test]
    async fn mount_evicts_when_closeout_releases_after_busy_snapshot() {
        for actor_work in [false, true] {
            let mut harness = three_bay_two_pool_harness(
                vec![drive_bay(0x0101, true, Some("FTA001L9"))],
                vec![empty_slot(0x0401), slot(0x0402, "FTB001L9")],
            );
            let key = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
            let reservation = harness.pool.reserve_drive(&key).unwrap();
            let closing = if actor_work {
                harness.pool.test_begin_actor_work(key)
            } else {
                harness.pool.test_begin_closing(POOL_TAPE_A, key)
            };
            *harness.pool.mount_busy_snapshot_hook.lock().unwrap() = Some(Box::new(move |pool| {
                assert_eq!(pool.busy_bays("LIB001"), HashSet::from([0x0101]));
                // Match actor cleanup: release the reservation before its watchable hold.
                drop(reservation);
                drop(closing);
                assert!(pool.busy_bays("LIB001").is_empty());
            }));
            let mut drive_rx = harness.drive_rxs.remove(&0x0101).unwrap();
            let mut changer_rx = harness.changer_rx;
            let commands = tokio::spawn(async move {
                let crate::write_owner::DriveCommand::Unload { reply, .. } =
                    drive_rx.recv().await.unwrap()
                else {
                    panic!("eviction unloads the spare");
                };
                reply.send(Ok(Duration::ZERO.into())).unwrap();
                let crate::write_owner::ChangerCommand::Move {
                    src, dst, reply, ..
                } = changer_rx.recv().await.unwrap()
                else {
                    panic!("eviction moves the spare home");
                };
                assert_eq!((src, dst), (0x0101, 0x0401));
                reply.send(Ok(())).unwrap();
            });
            let (mount, _reservation) = tokio::time::timeout(
                Duration::from_secs(2),
                resolve_and_reserve_actor_mount(
                    &harness.state,
                    &harness.pool,
                    "LIB001",
                    &POOL_TAPE_B,
                ),
            )
            .await
            .unwrap()
            .expect("released closeout allows eviction and admission");
            assert_eq!(mount.bay, 0x0101);
            assert_eq!(mount.source_slot, Some(0x0402));
            assert!(mount.needs_drive_load);
            commands.await.unwrap();
        }
    }

    /// Mount contention joins a worker's drive-side command before retrying.
    #[tokio::test]
    async fn b10_fix_mount_waits_for_worker_actor() {
        let harness =
            three_bay_two_pool_harness(vec![drive_bay(0x0101, true, Some("FTA001L9"))], vec![]);
        let key = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
        let reservation = harness.pool.reserve_drive(&key).unwrap();
        let work = harness.pool.test_begin_actor_work(key);
        let caller = harness.state.clone();
        let mut task = tokio::spawn(async move {
            resolve_and_reserve_actor_mount(
                &caller,
                caller.drive_pool().unwrap(),
                "LIB001",
                &POOL_TAPE_A,
            )
            .await
        });
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut task)
            .await
            .is_err());
        drop(reservation);
        drop(work);
        let (mount, _reservation) = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(mount.bay, 0x0101);
    }

    /// An unrelated post-reply owner never blocks an idle drive in the same pool/library.
    #[tokio::test]
    async fn unrelated_closing_drive_allows_read_and_same_pool_write_open() {
        for write in [false, true] {
            let mut harness = three_bay_two_pool_harness(
                vec![
                    drive_bay(0x0101, true, Some("FTA001L9")),
                    drive_bay(0x0102, true, Some("FTB001L9")),
                    drive_bay(0x0103, false, None),
                ],
                vec![],
            );
            {
                let mut index = harness.state.catalog.write_handle();
                if let Some(pool) = &harness.state.drive_pool {
                    index.set_readiness_observer(pool.readiness_wake.clone());
                }
                index
            }
            .project_tape_pool_membership(POOL_TAPE_B, POOL_A)
            .unwrap();
            let key = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
            let _reservation = harness.pool.reserve_drive(&key).unwrap();
            harness.pool.record_session(
                Uuid::new_v4(),
                crate::write_owner::MountedSession {
                    bay: 0x0101,
                    library_serial: "LIB001".into(),
                    barcode: Some("FTA001L9".into()),
                    home_slot: None,
                    tape_uuid: POOL_TAPE_A,
                    drive_uuid: None,
                },
            );
            let closing = harness.pool.test_begin_closing(POOL_TAPE_A, key);
            let state = harness.state.clone();
            let task = tokio::spawn(async move {
                if write {
                    open_write_session(
                        remanence_state::AuditActor::System,
                        &state,
                        WriteSessionTarget::Pool {
                            pool_id: POOL_A.into(),
                        },
                        None,
                    )
                    .await
                    .map(|_| ())
                } else {
                    open_read_session(
                        &state,
                        ReadSessionTarget::Tape {
                            tape_uuid: POOL_TAPE_B,
                        },
                        None,
                    )
                    .await
                    .map(|_| ())
                }
            });
            let command = tokio::time::timeout(
                Duration::from_secs(2),
                harness.drive_rxs.get_mut(&0x0102).unwrap().recv(),
            )
            .await
            .expect("idle drive proceeds while closing guard remains held")
            .unwrap();
            match command {
                crate::write_owner::DriveCommand::OpenWrite {
                    reply, selected, ..
                } => {
                    assert!(write);
                    assert_eq!(selected.tape_uuid, POOL_TAPE_B);
                    reply.send(write_session_reply(Uuid::new_v4())).unwrap();
                }
                crate::write_owner::DriveCommand::OpenRead { reply, .. } => {
                    assert!(!write);
                    reply
                        .send(Ok(pb::ReadSession {
                            session_id: Uuid::new_v4().as_bytes().to_vec(),
                            ..Default::default()
                        }))
                        .unwrap();
                }
                _ => panic!("open command"),
            }
            task.await.unwrap().unwrap();
            assert!(harness
                .pool
                .drive_is_closing(&crate::drive_pool::DriveKey::new("LIB001", 0x0101)));
            drop(closing);
        }
    }

    /// A write open's caller presence flips only when the handler is dropped
    /// before the critical task's result arrives.
    #[test]
    fn caller_presence_marks_a_dropped_handler_gone() {
        let finished = CallerPresence::new();
        let flag = finished.flag();
        finished.finish();
        assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
        let dropped = CallerPresence::new();
        let flag = dropped.flag();
        drop(dropped);
        assert!(flag.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// Element status reports the slots of an open magazine empty and
    /// inaccessible with exception 3B/12 (as the chaos model does). Location
    /// keeps working for the rest of the library; the hidden cartridge is not
    /// located, so pool selection cannot pick it until the magazine is back.
    #[test]
    fn open_magazine_slots_leave_the_rest_of_the_library_located() {
        let mut open = empty_slot(0x0401);
        open.accessible = false;
        open.exception = Some(remanence_library::ElementException {
            asc: 0x3b,
            ascq: 0x12,
        });
        let harness = three_bay_two_pool_harness(
            vec![
                drive_bay(0x0101, false, None),
                drive_bay(0x0102, false, None),
                drive_bay(0x0103, false, None),
            ],
            vec![open, slot(0x0402, "FTB001L9")],
        );
        let located = located_tapes_in_operated_libraries(&harness.state, &harness.pool, None)
            .expect("an open magazine does not fail location");
        assert_eq!(
            located.into_keys().collect::<HashSet<_>>(),
            HashSet::from([POOL_TAPE_B])
        );
    }

    /// RPC lifecycle retains the exact actor verdict, releases ownership and replays freshness.
    /// Busy diagnostics preserve the bay-full refusal when no reservation caused it.
    #[tokio::test]
    async fn bay_full_refusal_has_no_false_holder_list() {
        let harness = three_bay_two_pool_harness(
            vec![
                drive_bay(0x0101, true, Some("FTA001L9")),
                drive_bay(0x0102, true, Some("OTHER2")),
                drive_bay(0x0103, true, Some("OTHER3")),
            ],
            vec![slot(0x0402, "FTB001L9")],
        );
        let error =
            resolve_and_reserve_actor_mount(&harness.state, &harness.pool, "LIB001", &POOL_TAPE_B)
                .await
                .unwrap_err();
        assert_eq!(
            error.message(),
            "no free drive bay available to load cartridge FTB001L9"
        );
    }

    /// Sutradhara's writing window matches these refusals whole (its
    /// `media_readiness.py`, Update 10 item 35): a changed word or code makes it
    /// count a wait for a restore as a failed write. Change both sides together.
    #[tokio::test]
    async fn refusals_the_archive_window_reads_keep_their_words() {
        // Letters in the bays and ids: the window reads both in lower case.
        let bays = [0x010a_u16, 0x010b, 0x010c];
        let harness = three_bay_two_pool_harness(
            vec![
                drive_bay(bays[0], true, Some("FTA001L9")),
                drive_bay(bays[1], true, Some("OTHER2")),
                drive_bay(bays[2], true, Some("OTHER3")),
            ],
            vec![slot(0x0402, "FTB001L9")],
        );
        let (changer_tx, _changer_rx) = mpsc::channel(1);
        let (mut drive_txs, mut drive_rxs) = (HashMap::new(), HashMap::new());
        let mut flags = HashMap::new();
        for bay in bays {
            let drive = crate::drive_pool::DriveKey::new("LIB001", bay);
            let (tx, rx) = mpsc::channel(1);
            drive_txs.insert(drive.clone(), tx);
            drive_rxs.insert(bay, rx);
            flags.insert(drive, AtomicBool::new(false));
        }
        let pool = crate::write_owner::DrivePool::new_with_lifecycle(
            HashMap::from([("LIB001".to_string(), changer_tx)]),
            drive_txs,
            std::sync::Arc::new(flags),
            crate::drive_pool::DrivePoolLifecycle::default(),
        );
        // Each drive is opened as a restore opens it, so the holder's word is the product's own.
        for (bay, serial, id) in [
            (bays[0], Some("FIXDRV01"), 0xabcdef01_u128),
            (bays[1], Some("FIXDRV02"), 0xabcdef02),
            (bays[2], None, 0xabcdef03),
        ] {
            let mount = ActorMount {
                bay,
                barcode: None,
                source_slot: None,
                home_slot: None,
                needs_drive_load: false,
                library_serial: "LIB001".into(),
                drive_uuid: None,
                drive_serial: serial.map(str::to_owned),
            };
            let reservation = pool.reserve_drive(&mount.drive_key()).unwrap();
            let rx = drive_rxs.get_mut(&bay).unwrap();
            let (opened, ()) = tokio::join!(
                open_read_session_on_mount(
                    &harness.state,
                    &pool,
                    mount,
                    reservation,
                    POOL_TAPE_A,
                    None,
                ),
                async {
                    let Some(crate::write_owner::DriveCommand::OpenRead { reply, .. }) =
                        rx.recv().await
                    else {
                        panic!("open command");
                    };
                    reply
                        .send(Ok(pb::ReadSession {
                            session_id: Uuid::from_u128(id).as_bytes().to_vec(),
                            ..Default::default()
                        }))
                        .unwrap();
                }
            );
            opened.unwrap();
        }
        let error = resolve_and_reserve_actor_mount(&harness.state, &pool, "LIB001", &POOL_TAPE_B)
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            error.message(),
            "no free drive bay available to load cartridge FTB001L9; held by: \
             bay 0x010c of library LIB001 held by read session 00000000-0000-0000-0000-0000abcdef03, \
             drive FIXDRV01 held by read session 00000000-0000-0000-0000-0000abcdef01, \
             drive FIXDRV02 held by read session 00000000-0000-0000-0000-0000abcdef02"
        );

        let error = crate::write_owner::status_from_select_tape_error(
            crate::SelectTapeError::NoUnreservedWritableTapes {
                pool_id: "backup-tape".to_string(),
                reserved_tape_count: 1,
            },
        );
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        assert_eq!(
            error.message(),
            "pool backup-tape has no unreserved writable tapes (1 reserved by live write session(s))"
        );
    }

    /// Inventory and tail recovery publish their internal identity before actor work.
    #[tokio::test]
    async fn inventory_and_supersede_tail_reservations_name_holders() {
        let mut harness = three_bay_two_pool_harness(
            vec![
                drive_bay(0x0101, true, Some("FTA001L9")),
                drive_bay(0x0102, false, None),
                drive_bay(0x0103, false, None),
            ],
            vec![slot(0x0402, "FTB001L9")],
        );
        for kind in ["inventory", "supersede_tail"] {
            let state = harness.state.clone();
            let task = tokio::spawn(async move {
                if kind == "inventory" {
                    let (tx, _rx) = mpsc::channel(1);
                    tape_inventory_critical(state, POOL_TAPE_A, tx).await
                } else {
                    supersede_tail(
                        &state,
                        pb::SupersedeTailRequest {
                            repair: None,
                            observed_tape_log_sequence: None,
                            tape_uuid: POOL_TAPE_A.to_vec(),
                            ..Default::default()
                        },
                        remanence_state::AuditActor::System,
                    )
                    .await
                    .map(|_| ())
                }
            });
            let command = harness
                .drive_rxs
                .get_mut(&0x0101)
                .unwrap()
                .recv()
                .await
                .unwrap();
            let error = harness
                .pool
                .reserve_drive(&crate::drive_pool::DriveKey::new("LIB001", 0x0101))
                .unwrap_err();
            assert!(
                error.message().contains(&format!("held by {kind}")),
                "{error}"
            );
            assert!(!error.message().contains("admission or cleanup"));
            match command {
                crate::write_owner::DriveCommand::TapeInventory { reply, .. } => {
                    reply.send(Ok(())).unwrap()
                }
                crate::write_owner::DriveCommand::SupersedeTail { reply, .. } => reply
                    .send(Ok(pb::SupersedeTailResponse::default()))
                    .unwrap(),
                _ => panic!("unexpected actor command"),
            }
            task.await.unwrap().unwrap();
            assert!(harness.pool.busy_bays("LIB001").is_empty());
        }
    }

    /// The timer retains its named holder through both halves of dismount.
    #[tokio::test]
    async fn parked_dismount_reservation_names_holder() {
        let mut harness = dismount_harness(1);
        let parked = harness.pool.park_cartridge(harness.seated.clone());
        schedule_idle_dismount(harness.state.clone(), parked);
        let command = tokio::time::timeout(Duration::from_secs(3), harness.drive_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let error = harness
            .pool
            .reserve_drive(&harness.seated.drive_key())
            .unwrap_err();
        assert!(
            error.message().contains("held by parked_dismount"),
            "{error}"
        );
        let crate::write_owner::DriveCommand::Unload { reply, .. } = command else {
            panic!("unload")
        };
        reply.send(Ok(Duration::ZERO.into())).unwrap();
        let crate::write_owner::ChangerCommand::Move { reply, .. } =
            harness.changer_rx.recv().await.unwrap()
        else {
            panic!("move")
        };
        let error = harness
            .pool
            .reserve_drive(&harness.seated.drive_key())
            .unwrap_err();
        assert!(error.message().contains("held by parked_dismount"));
        reply.send(Ok(())).unwrap();
    }

    #[tokio::test]
    async fn verification_operation_result_cancel_release_and_replay() {
        use crate::pb::catalog_server::Catalog;
        use crate::pb::daemon_server::Daemon;
        use tokio_stream::StreamExt;
        let mut harness = three_bay_two_pool_harness(
            vec![
                drive_bay(0x0101, true, Some("FTA001L9")),
                drive_bay(0x0102, false, None),
                drive_bay(0x0103, false, None),
            ],
            vec![slot(0x0402, "FTB001L9")],
        );
        let service = harness.state.catalog_service();
        let expected = pb::TapeIndexVerification {
            tape_uuid: POOL_TAPE_A.to_vec(),
            state: pb::TapeIndexVerificationState::VerifiedComplete as i32,
            edition_digest: Some(vec![7; 32]),
            ..Default::default()
        };
        let cancel_request = |id: Uuid| {
            let mut request = tonic::Request::new(pb::CancelOperationRequest {
                operation_id: id.as_bytes().to_vec(),
                idempotency_key: None,
                force: false,
            });
            request
                .metadata_mut()
                .insert("x-remanence-actor", "operator-a".parse().unwrap());
            request
        };
        let mut cancelled_operation = None;
        for cancelled in [true, false] {
            let operation = service
                .start_tape_verification(tonic::Request::new(pb::StartTapeVerificationRequest {
                    tape_uuid: POOL_TAPE_A.to_vec(),
                }))
                .await
                .unwrap()
                .into_inner();
            let id = Uuid::from_slice(&operation.operation_id).unwrap();
            let mut watch = harness.state.operations.watch(&id).unwrap();
            let command = harness
                .drive_rxs
                .get_mut(&0x0101)
                .unwrap()
                .recv()
                .await
                .unwrap();
            let crate::write_owner::DriveCommand::VerifyTapeIndex { handle, reply, .. } = command
            else {
                panic!("verification command")
            };
            assert_eq!(
                service
                    .get_tape_verification(tonic::Request::new(pb::GetOperationRequest {
                        operation_id: operation.operation_id.clone()
                    }))
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::FailedPrecondition
            );
            let refusal = harness
                .pool
                .reserve_drive(&crate::drive_pool::DriveKey::new("LIB001", 0x0101))
                .unwrap_err();
            assert!(refusal
                .message()
                .contains(&format!("tape_verification {id}")));
            let other_reservations = [0x0102, 0x0103].map(|bay| {
                harness
                    .pool
                    .reserve_drive(&crate::drive_pool::DriveKey::new("LIB001", bay))
                    .unwrap()
            });
            let read_refusal = open_read_session(
                &harness.state,
                ReadSessionTarget::Tape {
                    tape_uuid: POOL_TAPE_B,
                },
                None,
            )
            .await
            .unwrap_err();
            assert!(
                read_refusal
                    .message()
                    .contains(&format!("tape_verification {id}")),
                "{read_refusal}"
            );
            assert!(read_refusal.message().contains("DRV0101"));
            let write_refusal = open_write_session(
                remanence_state::AuditActor::System,
                &harness.state,
                WriteSessionTarget::PinnedTape {
                    tape_uuid: POOL_TAPE_B,
                    required_pool_id: POOL_B.into(),
                },
                None,
            )
            .await
            .unwrap_err();
            assert!(
                write_refusal
                    .message()
                    .contains(&format!("tape_verification {id}")),
                "{write_refusal}"
            );
            assert!(write_refusal.message().contains("DRV0101"));
            drop(other_reservations);
            // The typed worker records the actor verdict with its measured-EOD evidence.
            let evidence = || crate::write_owner::terminal_inventory::VerdictEvidence {
                modes: remanence_state::library_runtime::verification_modes::EOD_MEASURED,
                unprotected: None,
                native_reference: None,
            };
            if cancelled {
                cancelled_operation = Some(id);
                harness
                    .state
                    .daemon_service()
                    .cancel_operation(cancel_request(id))
                    .await
                    .unwrap();
                assert!(handle.is_cancelled());
                // A late cancellation still suppresses an actor's completed verdict.
                reply.send(Ok((expected.clone(), evidence()))).unwrap();
            } else {
                reply.send(Ok((expected.clone(), evidence()))).unwrap();
            }
            let terminal = loop {
                let status = watch.next().await.unwrap().unwrap();
                if crate::operations::is_terminal(&status) {
                    break status;
                }
            };
            assert_eq!(
                terminal.state,
                if cancelled {
                    pb::OperationState::Cancelled
                } else {
                    pb::OperationState::Succeeded
                } as i32
            );
            assert!(harness.pool.busy_bays("LIB001").is_empty());
            harness
                .state
                .daemon_service()
                .cancel_operation(cancel_request(id))
                .await
                .unwrap();
            let durable = harness
                .state
                .index()
                .unwrap()
                .get_operation(&id.to_string())
                .unwrap()
                .unwrap();
            assert_eq!(
                durable.state,
                if cancelled {
                    "cancelled_before_dispatch"
                } else {
                    "finished"
                }
            );
            let tape = harness
                .state
                .index()
                .unwrap()
                .get_tape(&POOL_TAPE_A)
                .unwrap()
                .unwrap();
            let fetched = service
                .get_tape_verification(tonic::Request::new(pb::GetOperationRequest {
                    operation_id: operation.operation_id,
                }))
                .await;
            if cancelled {
                assert!(tape.last_verified_at_utc.is_none());
                assert_eq!(fetched.unwrap_err().code(), tonic::Code::FailedPrecondition);
            } else {
                assert!(tape.last_verified_at_utc.is_some());
                assert_eq!(fetched.unwrap().into_inner(), expected);
            }
        }
        let unary = tokio::spawn(async move {
            service
                .verify_tape_index(tonic::Request::new(pb::VerifyTapeIndexRequest {
                    tape_uuid: POOL_TAPE_A.to_vec(),
                }))
                .await
        });
        let command = harness
            .drive_rxs
            .get_mut(&0x0101)
            .unwrap()
            .recv()
            .await
            .unwrap();
        let crate::write_owner::DriveCommand::VerifyTapeIndex { reply, .. } = command else {
            panic!("verification command")
        };
        reply
            .send(Ok((
                expected.clone(),
                crate::write_owner::terminal_inventory::VerdictEvidence {
                    modes: remanence_state::library_runtime::verification_modes::EOD_MEASURED,
                    unprotected: None,
                    native_reference: None,
                },
            )))
            .unwrap();
        assert_eq!(unary.await.unwrap().unwrap().into_inner(), expected);
        // Verification parks the cartridge and arms an idle timer. Shutdown
        // releases that task's state clone before the library log is replayed.
        harness.state.begin_shutdown();
        let ThreeBayHarness {
            mut typed,
            state,
            pool,
            drive_rxs,
            changer_rx,
        } = harness;
        drop((state, pool, drive_rxs, changer_rx));
        let chain = typed.operation_chain(cancelled_operation.unwrap()).await;
        assert!(chain.iter().any(|r| r.event
            == remanence_state::library_log::OperationEvent::CancelledBeforeDispatch(
                remanence_state::library_log::Unit
            )));
        // As in write_owner::tests::replayed_tape_row, rebuild a fresh projection
        // so the digest must come from the library log rather than retained SQL.
        for suffix in ["", "-wal", "-shm"] {
            let path = PathBuf::from(format!("{}{suffix}", typed.paths().sqlite_path.display()));
            match std::fs::remove_file(&path) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => panic!("remove disposable catalog {}: {error}", path.display()),
            }
        }
        let mut owner =
            remanence_state::StateHandle::open_with_config(typed.paths().clone(), typed.config())
                .unwrap();
        owner.rebuild_projection_from_tape_logs().unwrap();
        let tape = owner.catalog().get_tape(&POOL_TAPE_A).unwrap().unwrap();
        assert_eq!(tape.last_verified_edition_digest, Some(vec![7; 32]));
    }

    fn spawn_pool_open(
        state: &ApiState,
        pool_id: &str,
    ) -> tokio::task::JoinHandle<Result<pb::WriteSession, Status>> {
        let state = state.clone();
        let target = WriteSessionTarget::Pool {
            pool_id: pool_id.to_string(),
        };
        tokio::spawn(async move {
            open_write_session(remanence_state::AuditActor::System, &state, target, None).await
        })
    }

    /// Wait for the drive actor of one bay to receive a write open and return
    /// the selected tape with the reply channel, which the caller holds.
    async fn expect_open_write(
        rx: &mut mpsc::Receiver<crate::write_owner::DriveCommand>,
    ) -> (TapeUuid, oneshot::Sender<Result<pb::WriteSession, Status>>) {
        let command = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("drive actor receives the open within five seconds")
            .expect("drive command channel stays open");
        let crate::write_owner::DriveCommand::OpenWrite {
            selected, reply, ..
        } = command
        else {
            panic!("the drive actor must receive a write open");
        };
        (selected.tape_uuid, reply)
    }

    fn write_session_reply(session_id: Uuid) -> Result<pb::WriteSession, Status> {
        Ok(pb::WriteSession {
            session_id: session_id.as_bytes().to_vec(),
            ..Default::default()
        })
    }

    /// What live status reports for the drive in `bay`, from the production
    /// `GetLiveStatus` handler: the drive's status, the session id on the drive,
    /// and the session id on that bay's assignment.
    type LiveDrive = (i32, Option<Vec<u8>>, Option<Vec<u8>>);

    const DRIVE_BUSY: i32 = pb::drive::Status::DriveStatusBusy as i32;
    /// The harness seats a cartridge in bay 0x0101, so an idle drive reads Loaded.
    const DRIVE_LOADED: i32 = pb::drive::Status::DriveStatusLoaded as i32;

    async fn live_session_ids(state: &ApiState, bay: u16) -> LiveDrive {
        use pb::library_service_server::LibraryService;
        let status = state
            .library_service()
            .get_live_status(tonic::Request::new(pb::GetLiveStatusRequest {}))
            .await
            .unwrap()
            .into_inner();
        let drive = status
            .libraries
            .iter()
            .flat_map(|library| &library.drives)
            .find(|drive| drive.element_address == Some(u32::from(bay)))
            .expect("live status lists the drive");
        let assignment = status
            .drive_assignments
            .iter()
            .find(|assignment| assignment.bay == u32::from(bay))
            .expect("live status lists the assignment");
        (
            drive.status,
            drive.session_id.clone(),
            assignment.current_session_id.clone(),
        )
    }

    /// Open a session on bay 0x0101 through the production open path, with the
    /// drive actor answering for itself, and return its id.
    async fn open_session_on_first_bay(harness: &mut ThreeBayHarness, write: bool) -> Uuid {
        let id = Uuid::new_v4();
        if write {
            let caller = spawn_pool_open(&harness.state, POOL_A);
            let (_, reply) = expect_open_write(harness.drive_rxs.get_mut(&0x0101).unwrap()).await;
            reply.send(write_session_reply(id)).unwrap();
            caller.await.unwrap().unwrap();
        } else {
            let state = harness.state.clone();
            let caller = tokio::spawn(async move {
                open_read_session(
                    &state,
                    ReadSessionTarget::Tape {
                        tape_uuid: POOL_TAPE_A,
                    },
                    None,
                )
                .await
            });
            let command = tokio::time::timeout(
                Duration::from_secs(5),
                harness.drive_rxs.get_mut(&0x0101).unwrap().recv(),
            )
            .await
            .expect("drive actor receives the open within five seconds")
            .expect("drive command channel stays open");
            let crate::write_owner::DriveCommand::OpenRead { reply, .. } = command else {
                panic!("the drive actor must receive a read open");
            };
            reply
                .send(Ok(pb::ReadSession {
                    session_id: id.as_bytes().to_vec(),
                    ..Default::default()
                }))
                .unwrap();
            caller.await.unwrap().unwrap();
        }
        id
    }

    /// Close it. A read close is the production `close_read_session`. The
    /// production write close sends `Close` and leaves the release to the drive
    /// actor (`park_timer_closed_session`, after its reply), so the write close
    /// here is `pool.finish_session` as a stand-in for that release. That the
    /// real release empties the pool's session map is shown in
    /// `write_owner::tests::durability_tests`.
    async fn close_session_on_first_bay(harness: &mut ThreeBayHarness, write: bool, id: Uuid) {
        if write {
            let mounted = harness.pool.session(id).unwrap();
            harness.pool.finish_session(id, mounted);
        } else {
            let state = harness.state.clone();
            let caller = tokio::spawn(async move { close_read_session(&state, id).await });
            let command = tokio::time::timeout(
                Duration::from_secs(5),
                harness.drive_rxs.get_mut(&0x0101).unwrap().recv(),
            )
            .await
            .expect("drive actor receives the close within five seconds")
            .expect("drive command channel stays open");
            let crate::write_owner::DriveCommand::CloseRead { reply, .. } = command else {
                panic!("the drive actor must receive a read close");
            };
            reply
                .send(Ok(pb::ReadSession {
                    session_id: id.as_bytes().to_vec(),
                    ..Default::default()
                }))
                .unwrap();
            caller.await.unwrap().unwrap();
        }
    }

    fn live_status_harness(interval: &str) -> ThreeBayHarness {
        let mut harness =
            three_bay_two_pool_harness(vec![drive_bay(0x0101, true, Some("FTA001L9"))], vec![]);
        harness.state.live_status = Arc::new(crate::live_status::LiveStatusState::new(
            crate::startup_checkpoint::live_status_config_from(
                &remanence_state::LiveStatusConfig {
                    min_poll_interval: interval.to_string(),
                    ..Default::default()
                },
            ),
        ));
        harness
    }

    fn record_live_readiness(
        state: &ApiState,
    ) -> (Uuid, remanence_state::MediaReadinessOperationRecord) {
        observe_readiness_drive(state, 0x0101);
        let operation_id = start_readiness_owner(state);
        let mut index = state.catalog.write_handle();
        let row = index
            .record_media_readiness_operation(remanence_state::MediaReadinessOperationInput {
                operation_id,
                run_id: None,
                endpoint: remanence_state::DriveKey::new("LIB001", 0x0101),
                changer_sg: None,
                drive_sg: None,
                drive_serial: Some("DRV0101".into()),
                barcode: Some("FTA001L9".into()),
                source_slot: Some(0x0401),
                media_generation: Some(9),
                media_family: Some(remanence_state::LtoGen::Lto9),
                phase: "session_open_short_probe".into(),
                state: "becoming_ready".into(),
                dirty_scope: Some("drive+tape".into()),
                deadline_at_utc: None,
                evidence_path: None,
            })
            .unwrap();
        (operation_id, row)
    }

    #[test]
    fn live_status_readiness_rows() {
        use crate::api_state::readiness_holds;
        use remanence_state::DriveKey;

        let harness = live_status_harness("0ms");
        let (_, template) = record_live_readiness(&harness.state);
        let expected = [
            "aborted_unknown",
            "timeout_unknown",
            "transport_unknown",
            "terminal_error",
            "reservation_conflict",
            "terminal_error",
            "timeout_unknown",
        ];
        let waiting = [
            "planned",
            "pre_ready_loading",
            "media_initializing",
            "becoming_ready",
            "target_busy",
            "unit_attention",
        ];
        let mut rows = Vec::new();
        for (i, state) in expected.into_iter().chain(waiting).enumerate() {
            let mut row = template.clone();
            row.state = state.into();
            row.operation_id = Uuid::from_u128(100 - i as u128).to_string();
            row.endpoint = DriveKey::new(format!("LIB{i}"), i as u16);
            row.drive_serial = Some(format!("DRV{i}"));
            row.barcode = Some(format!("TAPE{i}"));
            rows.push(row);
        }
        rows[1].state = " timeout_unknown ".into();
        rows[1].endpoint = DriveKey::Standalone {
            drive_serial: "DRV1".into(),
        };
        rows[2].drive_serial = None;
        rows[5].barcode = None;
        rows[6].operation_id = "invalid".into();

        let holds = readiness_holds(Ok(rows)).unwrap().holds;
        assert_eq!(holds.len(), 7);
        for (i, state) in expected.into_iter().enumerate() {
            assert_eq!(
                holds[i],
                pb::ReadinessHold {
                    operation_id: (i != 6).then(|| (100 - i as u128).to_be_bytes().to_vec()),
                    state: Some(state.into()),
                    library_serial: (i != 1).then(|| format!("LIB{i}")),
                    bay: (i != 1).then_some(i as u32),
                    drive_serial: (i != 2).then(|| format!("DRV{i}")),
                    barcode: (i != 5).then(|| format!("TAPE{i}")),
                }
            );
        }
        assert_eq!(
            readiness_holds(Err(StateError::IndexCorrupt("test".into()))),
            None
        );
    }

    #[tokio::test]
    async fn live_status_readiness_transitions() {
        async fn status(state: &ApiState, cached_at: Option<&str>) -> pb::GetLiveStatusResponse {
            use pb::library_service_server::LibraryService;
            let response = state
                .library_service()
                .get_live_status(tonic::Request::new(pb::GetLiveStatusRequest {}))
                .await
                .unwrap()
                .into_inner();
            if let Some(timestamp) = cached_at {
                assert_eq!(response.snapshot_at_utc, timestamp);
            }
            response
        }

        for interval in ["0ms", "1h"] {
            let harness = live_status_harness(interval);
            let state = &harness.state;
            let warm = status(state, None).await;
            let cached_at = (interval == "1h").then_some(warm.snapshot_at_utc.as_str());
            let empty = Some(pb::ReadinessHolds::default());
            assert_eq!(warm.readiness_holds, empty);
            let (operation_id, row) = record_live_readiness(state);
            assert_eq!(status(state, cached_at).await.readiness_holds, empty);

            let mut index = state.catalog.write_handle();
            let quarantine_id = Some(format!("mrq-{operation_id}"));
            let mut timeout =
                crate::startup_media_readiness::startup_media_readiness_probe_transition(
                    operation_id,
                    &initializing_model_probe(),
                );
            timeout.phase = Some("wait_ready_tur".into());
            timeout.state = "timeout_unknown".into();
            timeout.quarantine_id = quarantine_id.clone();
            index.record_media_readiness_transition(timeout).unwrap();
            let response = status(state, cached_at).await;
            let holds = response.readiness_holds.unwrap().holds;
            assert_eq!(holds.len(), 1, "{interval}: timeout_unknown");
            assert_eq!(
                holds[0],
                pb::ReadinessHold {
                    operation_id: Some(operation_id.as_bytes().to_vec()),
                    state: Some("timeout_unknown".into()),
                    library_serial: Some("LIB001".into()),
                    bay: Some(0x0101),
                    drive_serial: Some("DRV0101".into()),
                    barcode: Some("FTA001L9".into()),
                }
            );

            if interval == "1h" {
                // Break only the scratch projection's endpoint decoding, then restore it.
                let db = rusqlite::Connection::open(state.index_path()).unwrap();
                let update =
                    "update media_readiness_ops set endpoint_key = ?1 where operation_id = ?2";
                db.execute(update, ["invalid", &row.operation_id]).unwrap();
                assert!(index.list_active_media_readiness_operations(None).is_err());
                assert_eq!(status(state, cached_at).await.readiness_holds, None);
                db.execute(update, [row.endpoint.encode(), row.operation_id])
                    .unwrap();
            }

            index
                .record_media_readiness_transition(remanence_state::MediaReadinessTransitionInput {
                    completion_evidence: None,
                    operation_id,
                    phase: Some("quarantine_release".into()),
                    state: "released".into(),
                    dirty_scope: Some("none".into()),
                    last_cdb_opcode: None,
                    last_sense_raw: None,
                    last_sense_key: None,
                    last_asc: None,
                    last_ascq: None,
                    last_host_status: None,
                    last_driver_status: None,
                    target_status: None,
                    transport_class: None,
                    cancel_source: Some("operator".into()),
                    signal: None,
                    evidence_path: None,
                    last_error_json: Some(r#"{"ack":"checked"}"#.into()),
                    quarantine_id,
                })
                .unwrap();
            assert_eq!(status(state, cached_at).await.readiness_holds, empty);
        }
    }

    /// A busy drive's live `session_id` is the open session's id, whether the
    /// session is a write or a read. The drive's id and its assignment's id come
    /// from one pool map and must agree, and the drive reads busy while it holds
    /// the session.
    ///
    /// The drive actor is a stand-in, and so is the write close (see
    /// `close_session_on_first_bay`). The opens and the read close run the
    /// production `open_*_session` and `close_read_session` paths, and the status
    /// is the production `GetLiveStatus` handler. The interval pins the
    /// live-status cache: "0ms" makes every call a fresh build, "1h" lets a call
    /// after the first be served from the cache unless the pool changed, so both
    /// paths must answer from the pool, and `status` must change with it.
    async fn assert_live_status_names_open_session(write: bool) {
        for interval in ["0ms", "1h"] {
            let mut harness = live_status_harness(interval);
            // Warm the cache idle, so the open lands on a cached response.
            assert_eq!(
                live_session_ids(&harness.state, 0x0101).await,
                (DRIVE_LOADED, None, None),
                "write={write} {interval}: idle"
            );
            let id = open_session_on_first_bay(&mut harness, write).await;
            let named = Some(id.as_bytes().to_vec());
            assert_eq!(
                live_session_ids(&harness.state, 0x0101).await,
                (DRIVE_BUSY, named.clone(), named),
                "write={write} {interval}: session open"
            );
        }
    }

    /// Once the session closes, the drive and its assignment show no session
    /// and the drive is no longer busy, including after a cached response that
    /// named the session.
    async fn assert_live_status_drops_closed_session(write: bool) {
        for interval in ["0ms", "1h"] {
            let mut harness = live_status_harness(interval);
            // The first call builds the response the cache keeps, and it names
            // the session. The close must clear it.
            let id = open_session_on_first_bay(&mut harness, write).await;
            let named = Some(id.as_bytes().to_vec());
            assert_eq!(
                live_session_ids(&harness.state, 0x0101).await,
                (DRIVE_BUSY, named.clone(), named),
                "write={write} {interval}: session open"
            );
            close_session_on_first_bay(&mut harness, write, id).await;
            assert_eq!(
                live_session_ids(&harness.state, 0x0101).await,
                (DRIVE_LOADED, None, None),
                "write={write} {interval}: session closed"
            );
        }
    }

    #[tokio::test]
    async fn live_status_names_the_open_write_session_on_its_busy_drive() {
        assert_live_status_names_open_session(true).await;
    }

    #[tokio::test]
    async fn live_status_names_the_open_read_session_on_its_busy_drive() {
        assert_live_status_names_open_session(false).await;
    }

    #[tokio::test]
    async fn live_status_drops_the_session_id_when_a_write_session_closes() {
        assert_live_status_drops_closed_session(true).await;
    }

    #[tokio::test]
    async fn live_status_drops_the_session_id_when_a_read_session_closes() {
        assert_live_status_drops_closed_session(false).await;
    }

    /// A dropped handler cannot strand the session returned to its detached task.
    #[tokio::test]
    async fn cancelled_open_handler_dispatches_disconnect_after_actor_reply() {
        let mut harness =
            three_bay_two_pool_harness(vec![drive_bay(0x0101, true, Some("FTA001L9"))], vec![]);
        let caller = spawn_pool_open(&harness.state, POOL_A);
        let (_, reply) = expect_open_write(harness.drive_rxs.get_mut(&0x0101).unwrap()).await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let id = Uuid::new_v4();
        reply.send(write_session_reply(id)).unwrap();
        let command = tokio::time::timeout(
            Duration::from_secs(5),
            harness.drive_rxs.get_mut(&0x0101).unwrap().recv(),
        )
        .await
        .unwrap()
        .unwrap();
        let crate::write_owner::DriveCommand::DisconnectWrite { session_id, reply } = command
        else {
            panic!("detached open must end the session it could not deliver");
        };
        assert_eq!(session_id, id);
        let mounted = harness.pool.session(id).unwrap();
        harness.pool.finish_session(id, mounted);
        reply
            .send(Ok(crate::write_owner::CloseWriteActorReply {
                session: pb::WriteSession {
                    session_id: id.as_bytes().to_vec(),
                    ..Default::default()
                },
                diagnostics: Default::default(),
            }))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(lease) = harness.pool.reserve_tape(POOL_TAPE_A) {
                    drop(lease);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(harness.pool.session(id).is_err());
    }

    /// Two pool opens on different pools in flight together: while the first
    /// still holds bay 0x0101 inside its drive actor, the second takes the
    /// next idle empty bay rather than the held one.
    #[tokio::test]
    async fn concurrent_pool_opens_on_different_pools_take_different_idle_bays() {
        let mut harness = three_bay_two_pool_harness(
            vec![
                drive_bay(0x0101, false, None),
                drive_bay(0x0102, false, None),
                drive_bay(0x0103, false, None),
            ],
            vec![slot(0x0401, "FTA001L9"), slot(0x0402, "FTB001L9")],
        );
        let moves = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut changer_rx = harness.changer_rx;
        let changer = tokio::spawn({
            let moves = moves.clone();
            async move {
                while let Some(command) = changer_rx.recv().await {
                    let crate::write_owner::ChangerCommand::Move {
                        src, dst, reply, ..
                    } = command
                    else {
                        panic!("pool opens only move media");
                    };
                    moves.lock().expect("moves lock").push((src, dst));
                    reply.send(Ok(())).expect("move reply receiver");
                }
            }
        });

        let open_a = spawn_pool_open(&harness.state, POOL_A);
        let (tape_a, reply_a) =
            expect_open_write(harness.drive_rxs.get_mut(&0x0101).expect("bay 0x0101")).await;
        assert_eq!(tape_a, POOL_TAPE_A);
        assert_eq!(
            harness.pool.busy_bays("LIB001"),
            HashSet::from([0x0101]),
            "the first open holds its bay while its drive actor opens"
        );

        let open_b = spawn_pool_open(&harness.state, POOL_B);
        let (tape_b, reply_b) =
            expect_open_write(harness.drive_rxs.get_mut(&0x0102).expect("bay 0x0102")).await;
        assert_eq!(tape_b, POOL_TAPE_B);
        let session_b = Uuid::new_v4();
        reply_b
            .send(write_session_reply(session_b))
            .expect("open b reply receiver");
        open_b
            .await
            .expect("open b task joins")
            .expect("open b lands on an idle bay");

        let session_a = Uuid::new_v4();
        reply_a
            .send(write_session_reply(session_a))
            .expect("open a reply receiver");
        open_a
            .await
            .expect("open a task joins")
            .expect("open a keeps its bay");

        assert_eq!(
            harness.pool.session(session_a).expect("session a").bay,
            0x0101
        );
        assert_eq!(
            harness.pool.session(session_b).expect("session b").bay,
            0x0102
        );
        assert_eq!(
            harness.pool.busy_bays("LIB001"),
            HashSet::from([0x0101, 0x0102])
        );
        assert!(
            harness
                .drive_rxs
                .get_mut(&0x0103)
                .expect("bay 0x0103")
                .try_recv()
                .is_err(),
            "the third bay stays idle"
        );
        changer.abort();
        assert_eq!(
            *moves.lock().expect("moves lock"),
            vec![(0x0401, 0x0101), (0x0402, 0x0102)]
        );
    }

    /// The field shape behind "drive bay 0x0001 is busy": a session-open
    /// readiness fence on one drive refuses another pool's open before any
    /// robot motion, although other bays are idle and empty. The refusal
    /// names the fenced drive's operation and says robot moves wait for it.
    #[tokio::test]
    async fn readiness_fence_on_one_drive_refuses_a_robot_open_on_an_idle_bay() {
        let mut fenced = drive_bay(0x0101, true, Some("FTA001L9"));
        fenced.source_slot = Some(0x0401);
        let mut harness = three_bay_two_pool_harness(
            vec![
                fenced,
                drive_bay(0x0102, false, None),
                drive_bay(0x0103, false, None),
            ],
            vec![empty_slot(0x0401), slot(0x0402, "FTB001L9")],
        );
        observe_readiness_drive(&harness.state, 0x0101);
        let operation_id = start_readiness_owner(&harness.state);
        harness
            .state
            .catalog
            .write_handle()
            .record_media_readiness_operation(remanence_state::MediaReadinessOperationInput {
                operation_id,
                run_id: None,
                endpoint: crate::drive_pool::DriveKey::new("LIB001", 0x0101),
                changer_sg: None,
                drive_sg: None,
                drive_serial: Some("DRV0101".to_string()),
                barcode: Some("FTA001L9".to_string()),
                source_slot: Some(0x0401),
                media_generation: Some(9),
                media_family: Some(remanence_state::LtoGen::Lto9),
                phase: "session_open_short_probe".to_string(),
                state: "becoming_ready".to_string(),
                dirty_scope: Some("drive+tape".to_string()),
                deadline_at_utc: None,
                evidence_path: None,
            })
            .expect("record session-open readiness fence");
        harness
            .state
            .catalog
            .write_handle()
            .record_media_readiness_transition(
                crate::startup_media_readiness::startup_media_readiness_probe_transition(
                    operation_id,
                    &initializing_model_probe(),
                ),
            )
            .expect("record the fence's last sense");

        let error = spawn_pool_open(&harness.state, POOL_B)
            .await
            .expect("open b task joins")
            .expect_err("the readiness fence refuses an open that needs the robot");

        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        let message = error.message();
        assert!(
            message.contains(&format!("operation={operation_id}")),
            "{message}"
        );
        assert!(message.contains("drive=0x0101"), "{message}");
        assert!(
            message.contains("robot moves in library LIB001 are refused"),
            "{message}"
        );
        assert!(
            message.contains("even when other drive bays are idle"),
            "{message}"
        );
        assert!(
            message.contains(" sense=02/04/02 (initializing command required); robot moves"),
            "{message}"
        );
        assert!(
            harness.pool.busy_bays("LIB001").is_empty(),
            "the refused open releases the idle bay it planned to use"
        );
        assert!(harness.changer_rx.try_recv().is_err(), "no robot motion");
        for rx in harness.drive_rxs.values_mut() {
            assert!(rx.try_recv().is_err(), "no drive actor command");
        }
    }

    #[tokio::test]
    async fn canonical_dismount_tail_unloads_then_moves_home() {
        let harness = dismount_harness(0);
        let parked = harness.pool.park_cartridge(harness.seated.clone());
        let responder = tokio::spawn(reply_to_dismount_commands(
            harness.drive_rx,
            harness.changer_rx,
        ));
        let reservation = harness
            .pool
            .reserve_drive(&crate::drive_pool::DriveKey::new("LIB001", 0x0101))
            .expect("reserve idle bay");
        let _reservation = dismount_reserved_cartridge(
            &harness.state,
            &harness.pool,
            &harness.seated,
            DismountReason::IdleTimeout,
            reservation,
        )
        .await
        .expect("dismount succeeds");
        responder.await.expect("mock actors join");
        assert!(!harness.pool.parked_is_current(&parked));
    }

    /// A physical unload failure prevents unsafe changer motion.
    #[tokio::test]
    async fn physical_unload_failure_keeps_cartridge_out_of_the_changer_queue() {
        let mut harness = dismount_harness(0);
        let pool = harness.pool.clone();
        let seated = harness.seated.clone();
        let task =
            tokio::spawn(
                async move { dismount_pair(&pool, &seated, DismountReason::Evicted).await },
            );
        let Some(crate::write_owner::DriveCommand::Unload { reply, .. }) =
            harness.drive_rx.recv().await
        else {
            panic!("dismount starts at the drive actor");
        };
        reply
            .send(Err(Status::unavailable("physical unload fails")))
            .unwrap();
        assert!(task.await.unwrap().is_err());
        assert!(harness.changer_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn idle_timeout_dispatches_the_canonical_dismount_tail() {
        let harness = dismount_harness(1);
        let parked = harness.pool.park_cartridge(harness.seated.clone());
        schedule_idle_dismount(harness.state.clone(), parked.clone());
        tokio::time::timeout(
            Duration::from_secs(2),
            reply_to_dismount_commands(harness.drive_rx, harness.changer_rx),
        )
        .await
        .expect("idle timeout must dispatch unload within two seconds");
        tokio::time::timeout(Duration::from_secs(1), async {
            while harness.pool.parked_is_current(&parked) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("idle dismount must clear parked state");
        assert!(!harness.pool.parked_is_current(&parked));
    }

    /// Re-parking renews one timer even when the cartridge generation stays unchanged.
    #[tokio::test]
    async fn repark_renews_idle_deadline_without_duplicate_timer() {
        let mut harness = dismount_harness(1);
        let first = harness.pool.park_cartridge(harness.seated.clone());
        schedule_idle_dismount(harness.state.clone(), first.clone());
        tokio::time::sleep(Duration::from_millis(650)).await;
        let second = harness.pool.park_cartridge(harness.seated.clone());
        assert_eq!(first.generation, second.generation);
        schedule_idle_dismount(harness.state.clone(), second);
        assert_eq!(harness.pool.parked.lock().unwrap().idle_timers.len(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(600), harness.drive_rx.recv())
                .await
                .is_err(),
            "the old deadline must not unload the re-parked cartridge"
        );
        tokio::time::timeout(
            Duration::from_secs(2),
            reply_to_dismount_commands(harness.drive_rx, harness.changer_rx),
        )
        .await
        .expect("renewed timer dispatches once");
    }

    /// Shutdown leaves an idle cartridge and dispatches no actor command.
    #[tokio::test]
    async fn daemon_shutdown_leaves_idle_cartridge_seated_without_motion() {
        let mut harness = dismount_harness(0);
        let parked = harness.pool.park_cartridge(harness.seated.clone());
        tokio::time::timeout(Duration::from_secs(2), shutdown_drive_pool(&harness.state))
            .await
            .expect("shutdown must not hang")
            .expect("shutdown succeeds");
        assert!(harness.pool.parked_is_current(&parked));
        assert!(harness.drive_rx.try_recv().is_err());
        assert!(harness.changer_rx.try_recv().is_err());
    }

    /// An idle timer asleep on a long interval ends when shutdown begins and drops the service
    /// state it holds, rather than waiting out the interval to see the flag. It dispatches nothing.
    #[tokio::test]
    async fn idle_timer_ends_when_shutdown_begins_during_its_interval() {
        let mut harness = dismount_harness(3600);
        let key = harness.seated.drive_key();
        let parked = harness.pool.park_cartridge(harness.seated.clone());
        let held = std::sync::Arc::strong_count(&harness.state.index_path);
        schedule_idle_dismount(harness.state.clone(), parked);
        let timer = harness
            .pool
            .parked
            .lock()
            .unwrap()
            .idle_timers
            .get(&key)
            .cloned()
            .expect("the idle timer is armed");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!timer.is_finished(), "the timer sleeps its interval");
        assert_eq!(
            std::sync::Arc::strong_count(&harness.state.index_path),
            held + 1,
            "the sleeping timer holds a clone of the service state"
        );

        harness.state.begin_shutdown();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !timer.is_finished()
                || std::sync::Arc::strong_count(&harness.state.index_path) != held
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the idle timer must end, and drop its state clone, within 2 s of shutdown");
        assert!(harness.drive_rx.try_recv().is_err());
        assert!(harness.changer_rx.try_recv().is_err());
    }

    /// The timer-park listener holds the service state and a pool clone only until shutdown
    /// begins. It keeps receiving, so a timer-closed session that closes during shutdown can
    /// still send its parked cartridge.
    #[tokio::test]
    async fn timer_park_listener_lets_go_of_the_state_at_shutdown_and_keeps_receiving() {
        let harness = dismount_harness(3600);
        let state_held = std::sync::Arc::strong_count(&harness.state.index_path);
        let pool_held = std::sync::Arc::strong_count(&harness.pool.shutdown_notify);
        let (park_tx, park_rx) = tokio::sync::mpsc::unbounded_channel();
        spawn_timer_idle_dismount_listener(harness.state.clone(), park_rx);
        assert_eq!(
            std::sync::Arc::strong_count(&harness.state.index_path),
            state_held + 1,
            "the listener holds a clone of the service state"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            std::sync::Arc::strong_count(&harness.pool.shutdown_notify) > pool_held,
            "and, through it, of the pool"
        );

        harness.state.begin_shutdown();
        tokio::time::timeout(Duration::from_secs(2), async {
            while std::sync::Arc::strong_count(&harness.state.index_path) != state_held
                || std::sync::Arc::strong_count(&harness.pool.shutdown_notify) != pool_held
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the listener must drop its state and pool clones within 2 s of shutdown");

        let parked = harness.pool.park_cartridge(harness.seated.clone());
        park_tx
            .send(parked)
            .expect("the listener still receives after shutdown");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!park_tx.is_closed(), "the listener is still receiving");
        assert!(
            harness.pool.parked.lock().unwrap().idle_timers.is_empty(),
            "a cartridge parked during shutdown arms no idle timer"
        );
    }

    /// A refused changer move names the tape without claiming its location.
    #[tokio::test]
    async fn failed_move_after_unload_names_cartridge_and_releases_reservation() {
        let mut harness = dismount_harness(0);
        let drive_key = harness.seated.drive_key();
        let reservation = harness.pool.reserve_drive(&drive_key).expect("reserve bay");
        let (state, pool, seated) = (
            harness.state.clone(),
            harness.pool.clone(),
            harness.seated.clone(),
        );
        let caller = tokio::spawn(async move {
            dismount_reserved_cartridge(
                &state,
                &pool,
                &seated,
                DismountReason::Evicted,
                reservation,
            )
            .await
        });
        let Some(crate::write_owner::DriveCommand::Unload { reply, .. }) =
            tokio::time::timeout(Duration::from_secs(1), harness.drive_rx.recv())
                .await
                .expect("unload deadline")
        else {
            panic!("unload command")
        };
        reply
            .send(Ok(Duration::from_millis(7).into()))
            .expect("unload reply");
        let Some(crate::write_owner::ChangerCommand::Move {
            src, dst, reply, ..
        }) = tokio::time::timeout(Duration::from_secs(1), harness.changer_rx.recv())
            .await
            .expect("move deadline")
        else {
            panic!("move command")
        };
        assert_eq!((src, dst), (0x0101, 0x0401));
        assert!(harness.pool.reserve_drive(&drive_key).is_err());
        reply
            .send(Err(Status::failed_precondition(
                "destination slot unavailable",
            )))
            .expect("move reply");
        let error = tokio::time::timeout(Duration::from_secs(1), caller)
            .await
            .expect("dismount deadline")
            .expect("dismount joins")
            .expect_err("move fails");
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        for text in [
            "OLD001L9",
            "location requires refreshed inventory",
            "0x0101",
            "0x0401",
            "destination slot unavailable",
        ] {
            assert!(error.message().contains(text), "missing {text}: {error}");
        }
        drop(
            harness
                .pool
                .reserve_drive(&drive_key)
                .expect("failed move releases bay"),
        );
        assert!(
            harness.drive_rx.try_recv().is_err(),
            "no extra drive command"
        );
        assert!(
            harness.changer_rx.try_recv().is_err(),
            "no extra changer command"
        );
    }

    #[tokio::test]
    async fn dismount_does_not_start_its_unload_once_shutdown_has_begun() {
        let drive_key = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
        for reason in [DismountReason::IdleTimeout, DismountReason::Evicted] {
            let mut harness = dismount_harness(0);
            let reservation = harness
                .pool
                .reserve_drive(&drive_key)
                .expect("reserve idle bay");
            harness.state.begin_shutdown();

            let err = tokio::time::timeout(
                Duration::from_secs(1),
                dismount_reserved_cartridge(
                    &harness.state,
                    &harness.pool,
                    &harness.seated,
                    reason,
                    reservation,
                ),
            )
            .await
            .expect("shutdown guard completes within the deadline")
            .expect_err("no new dismount starts once shutdown has begun");

            assert_eq!(err.code(), tonic::Code::Unavailable, "{err}");
            assert!(
                harness.drive_rx.try_recv().is_err(),
                "{reason:?} dismount must not send SSC UNLOAD after shutdown began"
            );
            assert!(harness.changer_rx.try_recv().is_err());
            drop(
                harness
                    .pool
                    .reserve_drive_for_shutdown(&drive_key)
                    .expect("the refused dismount releases the bay for the shutdown pass"),
            );
        }
    }

    #[tokio::test]
    async fn dismount_finishes_its_move_when_the_caller_goes_away() {
        let drive_key = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
        let mut harness = dismount_harness(0);
        let reservation = harness
            .pool
            .reserve_drive(&drive_key)
            .expect("reserve idle bay");
        let (state, pool, seated) = (
            harness.state.clone(),
            harness.pool.clone(),
            harness.seated.clone(),
        );
        let caller = tokio::spawn(async move {
            dismount_reserved_cartridge(
                &state,
                &pool,
                &seated,
                DismountReason::Evicted,
                reservation,
            )
            .await
        });
        let Some(crate::write_owner::DriveCommand::Unload { reply, .. }) =
            tokio::time::timeout(Duration::from_secs(1), harness.drive_rx.recv())
                .await
                .expect("unload arrives within the deadline")
        else {
            panic!("dismount must issue drive unload first");
        };

        // The eviction's RPC goes away while the drive is unloading.
        caller.abort();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), caller)
                .await
                .expect("cancelled caller joins")
                .is_err(),
            "caller future was cancelled"
        );
        reply
            .send(Ok(Duration::from_millis(7).into()))
            .expect("the detached dismount still awaits the unload");

        let Some(crate::write_owner::ChangerCommand::Move {
            src, dst, reply, ..
        }) = tokio::time::timeout(Duration::from_secs(1), harness.changer_rx.recv())
            .await
            .expect("move arrives within the deadline")
        else {
            panic!("the move home must follow the unload");
        };
        assert_eq!((src, dst), (0x0101, 0x0401));
        assert!(
            harness.pool.reserve_drive(&drive_key).is_err(),
            "the bay stays reserved until the move finishes"
        );
        reply.send(Ok(())).expect("move reply receiver");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Ok(reservation) = harness.pool.reserve_drive(&drive_key) {
                    drop(reservation);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the finished dismount releases the bay");
    }

    /// Ordinary reservations keep their deadline; only physical pairs extend it.
    #[tokio::test(start_paused = true)]
    async fn shutdown_bounds_reservations_without_an_unload_move_pair() {
        let harness = dismount_harness(0);
        let _reservation = harness
            .pool
            .reserve_drive(&harness.seated.drive_key())
            .unwrap();
        let state = harness.state.clone();
        let shutdown = tokio::spawn(async move { shutdown_drive_pool(&state).await });
        tokio::task::yield_now().await;
        tokio::time::advance(SHUTDOWN_RESERVATION_WAIT + Duration::from_secs(1)).await;
        let error = shutdown.await.unwrap().unwrap_err();
        assert!(error.message().contains("timed out waiting"));
    }

    /// Open compensation also refuses to queue an UNLOAD after shutdown admission.
    #[tokio::test]
    async fn shutdown_before_open_compensation_leaves_cartridge_seated() {
        let mut harness = dismount_harness(0);
        harness.state.begin_shutdown();
        compensate_open_mount(
            &harness.pool,
            &ActorMount {
                bay: harness.seated.bay,
                barcode: harness.seated.barcode.clone(),
                source_slot: Some(harness.seated.home_slot),
                home_slot: Some(harness.seated.home_slot),
                needs_drive_load: false,
                library_serial: harness.seated.library_serial.clone(),
                drive_uuid: None,
                drive_serial: None,
            },
        )
        .await;
        assert!(harness.drive_rx.try_recv().is_err());
        assert!(harness.changer_rx.try_recv().is_err());
    }

    /// The same coordinator keeps the typed authority distinction across its
    /// actor reply and grants shutdown continuation only to the healthy refusal.
    #[tokio::test]
    async fn typed_load_refusal_compensation_crosses_shutdown_but_store_failure_does_not() {
        use remanence_library::motion::{MotionAuthorityError, MotionAuthorityFailure};
        for kind in [
            MotionAuthorityFailure::SemanticRefusal,
            MotionAuthorityFailure::StoreFailure,
            MotionAuthorityFailure::ProjectionFailure,
        ] {
            let mut harness = dismount_harness(0);
            harness.state.begin_shutdown();
            let status = crate::motion_status::status(
                &MotionAuthorityError {
                    kind,
                    message: "media_readiness_state=pre_ready_loading".into(),
                },
                true,
            );
            if !should_compensate_open_mount(&status) {
                assert_ne!(kind, MotionAuthorityFailure::SemanticRefusal);
                assert!(harness.drive_rx.try_recv().is_err());
                assert!(harness.changer_rx.try_recv().is_err());
                continue;
            }
            let pool = harness.pool.clone();
            let mount = ActorMount {
                bay: harness.seated.bay,
                barcode: harness.seated.barcode.clone(),
                source_slot: Some(harness.seated.home_slot),
                home_slot: Some(harness.seated.home_slot),
                needs_drive_load: true,
                library_serial: harness.seated.library_serial.clone(),
                drive_uuid: None,
                drive_serial: None,
            };
            let task = tokio::spawn(async move {
                compensate_open_mount_with_return(
                    &pool,
                    &mount,
                    crate::motion_status::continuation_return(&status),
                )
                .await
            });
            let Some(crate::write_owner::DriveCommand::Unload {
                reply,
                continuation_return,
            }) = harness.drive_rx.recv().await
            else {
                panic!("expected continuation UNLOAD")
            };
            assert!(continuation_return);
            reply
                .send(Ok(crate::write_owner::DriveUnloadOutcome {
                    elapsed: Duration::ZERO,
                    recovery_guard: None,
                    dismount_guard: None,
                }))
                .unwrap();
            let Some(crate::write_owner::ChangerCommand::Move {
                src,
                dst,
                after_unload,
                reply,
                ..
            }) = harness.changer_rx.recv().await
            else {
                panic!("expected return MOVE")
            };
            assert!(after_unload);
            assert_eq!((src, dst), (harness.seated.bay, harness.seated.home_slot));
            reply.send(Ok(())).unwrap();
            task.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_an_in_flight_dismount_to_finish_its_move() {
        let drive_key = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
        let mut harness = dismount_harness(0);
        let reservation = harness
            .pool
            .reserve_drive(&drive_key)
            .expect("reserve idle bay");
        let (state, pool, seated) = (
            harness.state.clone(),
            harness.pool.clone(),
            harness.seated.clone(),
        );
        let idle = tokio::spawn(async move {
            dismount_reserved_cartridge(
                &state,
                &pool,
                &seated,
                DismountReason::IdleTimeout,
                reservation,
            )
            .await
            .map(drop)
        });
        let Some(crate::write_owner::DriveCommand::Unload { reply, .. }) =
            harness.drive_rx.recv().await
        else {
            panic!("dismount must issue drive unload first");
        };

        let dismount_guard = harness.lifecycle.begin_dismount(&drive_key).unwrap();
        // SIGTERM arrives while the drive is unloading.
        let shutdown_state = harness.state.clone();
        let shutdown = tokio::spawn(async move { shutdown_drive_pool(&shutdown_state).await });
        tokio::task::yield_now().await;
        tokio::time::advance(SHUTDOWN_RESERVATION_WAIT + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(
            !shutdown.is_finished(),
            "shutdown must not finish between the unload and the move"
        );

        reply
            .send(Ok(crate::write_owner::DriveUnloadOutcome {
                elapsed: Duration::from_millis(7),
                recovery_guard: None,
                dismount_guard: Some(dismount_guard),
            }))
            .expect("unload reply receiver");
        let Some(crate::write_owner::ChangerCommand::Move {
            src,
            dst,
            reply,
            dismount_guard,
            after_unload,
            ..
        }) = harness.changer_rx.recv().await
        else {
            panic!("the move home must follow the unload");
        };
        assert!(after_unload);
        assert!(dismount_guard.is_some());
        tokio::time::advance(SHUTDOWN_RESERVATION_WAIT + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(
            !shutdown.is_finished(),
            "shutdown must wait beyond the reservation deadline for MOVE"
        );
        assert_eq!((src, dst), (0x0101, 0x0401));
        // The changer actor publishes the moved inventory before it replies.
        let home = test_library(
            vec![drive_bay(0x0101, false, None)],
            vec![slot(0x0401, "OLD001L9")],
        );
        *harness
            .state
            .library_snapshot
            .as_ref()
            .expect("library snapshot")
            .write()
            .expect("snapshot lock") = std::sync::Arc::new(crate::live_status::LibrarySnapshot {
            report: remanence_library::DiscoveryReport {
                unattached_drives: Vec::new(),
                complete: true,
                incomplete_evidence: Vec::new(),
                libraries: vec![home],
                warnings: Vec::new(),
            },
            captured_at: time::OffsetDateTime::UNIX_EPOCH,
        });
        drop(dismount_guard);
        reply.send(Ok(())).expect("move reply receiver");

        idle.await
            .expect("idle dismount task joins")
            .expect("idle dismount finishes");
        tokio::time::timeout(Duration::from_secs(2), shutdown)
            .await
            .expect("shutdown finishes once the move is done")
            .expect("shutdown task joins")
            .expect("shutdown succeeds");
        assert!(
            harness.drive_rx.try_recv().is_err(),
            "shutdown must not unload the cartridge a second time"
        );
    }

    #[test]
    fn startup_parking_is_scoped_to_the_configured_library_serial() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let typed = crate::tests::TypedRoot::open();
        let mut state = typed.api_state();
        state.default_library_serial = Some(Arc::new("LIB001".to_string()));
        state.drive_idle_unload_seconds = 0;
        let (drive_tx, _drive_rx) = tokio::sync::mpsc::channel(1);
        let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new(
            changer_tx,
            std::collections::HashMap::from([(0x0101, drive_tx)]),
            Arc::new(std::collections::HashMap::from([(
                0x0101,
                AtomicBool::new(false),
            )])),
        );
        state.drive_pool = Some(pool.clone());
        let managed = test_library(
            vec![drive_bay(0x0101, true, Some("MAIN01L9"))],
            vec![empty_slot(0x0401)],
        );
        let mut foreign = test_library(
            vec![drive_bay(0x0101, true, Some("D2T001L9"))],
            vec![empty_slot(0x0401)],
        );
        foreign.serial = "D2LIB".to_string();
        let report = remanence_library::DiscoveryReport {
            unattached_drives: Vec::new(),
            complete: true,
            incomplete_evidence: Vec::new(),
            libraries: vec![foreign, managed],
            warnings: Vec::new(),
        };

        register_startup_seated_cartridges(&state, &report);

        let parked = pool
            .parked_at(&crate::drive_pool::DriveKey::new("LIB001", 0x0101))
            .expect("managed cartridge parked");
        assert_eq!(parked.seated.library_serial, "LIB001");
        assert_eq!(parked.seated.barcode.as_deref(), Some("MAIN01L9"));
    }

    #[tokio::test]
    async fn manual_finalize_returns_typed_busy_before_state_or_motion() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let typed = crate::tests::TypedRoot::open();
        let index_path = typed.paths().sqlite_path.clone();
        let mut state = typed.api_state();
        let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
        let (changer_tx, mut changer_rx) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new(
            changer_tx,
            std::collections::HashMap::from([(0x0101, drive_tx)]),
            Arc::new(std::collections::HashMap::from([(
                0x0101,
                AtomicBool::new(false),
            )])),
        );
        state.drive_pool = Some(pool.clone());
        let tape_uuid = [0xB5; 16];
        let _active_object_owner = pool.reserve_tape(tape_uuid).expect("reserve exact tape");

        let result = manual_finalize_tape(
            &state,
            ManualFinalizeTapeAdmission {
                candidate_operation_id: Uuid::from_u128(0xB501),
                actor: remanence_state::AuditActor::User("busy@example.invalid".to_string()),
                actor_fingerprint: "sha256:busy".to_string(),
                idempotency_key: Uuid::from_u128(0xB502),
                request_fingerprint: [0xB5; 32],
                tape_uuid,
                expected_pool_id: Some("busy.pool".to_string()),
                reason: "operator close-out while Object is active".to_string(),
            },
        )
        .await
        .expect("busy is a typed result");

        assert_eq!(
            result,
            crate::write_owner::ManualFinalizeTapeResult::Busy { operation_id: None }
        );
        assert!(
            drive_rx.try_recv().is_err(),
            "busy must issue no drive command"
        );
        assert!(
            changer_rx.try_recv().is_err(),
            "busy must issue no changer command"
        );
        let reopened = remanence_state::CatalogReader::open(&index_path).expect("reopen catalog");
        assert!(reopened
            .idempotency_scope_record("sha256:busy", "finalize_tape", Uuid::from_u128(0xB502))
            .expect("query idempotency")
            .is_none());
    }

    #[tokio::test]
    async fn finalize_tape_busy_response_carries_no_fabricated_progress() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let typed = crate::tests::TypedRoot::open();
        let mut state = typed.api_state();
        let (drive_tx, _drive_rx) = tokio::sync::mpsc::channel(1);
        let (changer_tx, _changer_rx) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new(
            changer_tx,
            std::collections::HashMap::from([(0x0101, drive_tx)]),
            Arc::new(std::collections::HashMap::from([(
                0x0101,
                AtomicBool::new(false),
            )])),
        );
        state.drive_pool = Some(pool.clone());
        let tape_uuid = [0xB6; 16];
        let _active_object_owner = pool.reserve_tape(tape_uuid).expect("reserve exact tape");

        let response =
            <crate::CatalogService as crate::pb::catalog_server::Catalog>::finalize_tape(
                &state.catalog_service(),
                tonic::Request::new(crate::pb::FinalizeTapeRequest {
                    tape_uuid: tape_uuid.to_vec(),
                    expected_pool_id: None,
                    reason: "operator close-out while Object is active".to_string(),
                    idempotency_key: Some(crate::pb::IdempotencyKey {
                        value: Uuid::from_u128(0xB602).as_bytes().to_vec(),
                    }),
                }),
            )
            .await
            .expect("busy is a typed response")
            .into_inner();

        assert_eq!(
            response.outcome,
            crate::pb::TapeFinalizationOutcome::Busy as i32
        );
        assert_eq!(response.tape_uuid, tape_uuid.to_vec());
        // The daemon never read this tape: no operation, progress or digests.
        assert_eq!(response.operation_id, None);
        assert_eq!(response.completed_replicas, None);
        assert_eq!(response.edition_digest, None);
        assert_eq!(response.layout_digest, None);
    }

    /// Build the smallest ordinary checkpoint authority that can be closed by
    /// the asynchronous manual-finalization admission path.
    fn manual_finalize_checkpoint(tape_uuid: TapeUuid, block_size: u32) -> CommitFixture {
        let object_id = Uuid::from_u128(0xA501).to_string();
        CommitFixture {
            ordinal: 1,
            committed_object_count: 1,
            eod_partition: 0,
            eod_lba: 6,
            tape_uuid,
            batch_id: *Uuid::from_u128(0xA502).as_bytes(),
            next_tape_file_number: 2,
            block_size,
            objects: vec![ObjectProjectionFixture {
                object: NativeObjectProjectionInput {
                    object_id: object_id.clone(),
                    caller_object_id: Some("async-finalize-object".to_string()),
                    body_format: "rem-object-v1".to_string(),
                    logical_size_bytes: Some(3 * u64::from(block_size)),
                    content_hash: Some(vec![0xA5; 32]),
                    metadata_hash: Some(vec![0xA6; 32]),
                    created_at_utc: Some("2026-08-09T00:00:00Z".to_string()),
                },
                files: Vec::new(),
                instance: NativeObjectInstanceProjectionInput {
                    object_id: object_id.clone(),
                    tape_uuid,
                    tape_file_number: 1,
                    first_body_lba: 1,
                    first_parity_data_ordinal: None,
                    protected_until_ordinal: None,
                    status: "committed".to_string(),
                    representation: "plaintext".to_string(),
                    recipient_epoch_ids: None,
                    metadata_frame_len: None,
                    plaintext_digest: Some(vec![0xA7; 32]),
                    stored_digest: Some(vec![0xA7; 32]),
                },
                block_size,
                block_count: 3,
                fresh_tape: true,
                total_committed_ordinals: 3,
                object_recovery_row: ObjectRecoveryFixture {
                    tape_file_number: 1,
                    stored_block_count: 3,
                    object_id: object_id.into_bytes(),
                    representation: ObjectRecoveryFixtureRepresentation::Plaintext {
                        manifest_first_chunk_lba: 1,
                        manifest_size_bytes: 1,
                        manifest_chunk_count: 1,
                        manifest_sha256: [0xA8; 32],
                    },
                },
            }],
            scheme: None,
            object_tape_file_bundles: Vec::new(),
            barrier_bundle: None,
            terminal_finalization: None,
            sealed_after_write: false,
            seal_due: None,
        }
    }

    /// Seed automatic post-C intents only after typed provisioning, assignment and root binding.
    fn seed_automatic_after_replica_c(
        tapes: &[(TapeUuid, &str)],
        pool_id: &str,
        block_size: u32,
    ) -> (
        crate::tests::TypedRoot,
        remanence_state::StateHandle,
        TapePoolConfig,
    ) {
        let pool_config = TapePoolConfig {
            scheme: None,
            id: pool_id.to_string(),
            display_name: None,
            copy_class: None,
            content_class: None,
            selection_policy: PoolSelectionPolicyName::CompleteOrFill,
            watermark_low: 0.92,
            watermark_high: 0.97,
            capacity_cap_bytes: None,
            block_size_bytes: u64::from(block_size),
            min_object_size_bytes: 0,
        };
        let (typed, handle, _config) = pooled_no_parity_root(tapes, &pool_config);
        let checkpoint_dir = handle.paths().journal_dir.join("tapes");
        let mut index = handle.write_handle();
        for (tape_uuid, _) in tapes {
            let checkpoint = automatic_after_c_checkpoint(*tape_uuid, block_size);
            let journal = remanence_state::authority::fixtures::AuthorityBuilder::new(
                &checkpoint_dir,
                *tape_uuid,
            )
            .build()
            .expect("open host-only route checkpoint");
            journal
                .append(&checkpoint)
                .expect("append host-only route checkpoint");
            index
                .project_checkpoint_record(&checkpoint)
                .expect("project host-only route checkpoint");
            seed_automatic_after_c_intent(&mut index, &journal, &checkpoint);
        }
        (typed, handle, pool_config)
    }

    /// Give each host-only route its own object identity in the same native checkpoint.
    fn automatic_after_c_checkpoint(tape_uuid: TapeUuid, block_size: u32) -> CommitFixture {
        let mut checkpoint = manual_finalize_checkpoint(tape_uuid, block_size);
        let object_id = Uuid::from_bytes(tape_uuid).to_string();
        checkpoint.objects[0]
            .object
            .object_id
            .clone_from(&object_id);
        checkpoint.objects[0]
            .instance
            .object_id
            .clone_from(&object_id);
        checkpoint.objects[0].object_recovery_row.object_id = object_id.into_bytes();
        checkpoint
    }

    /// Leave an automatic native finalization after replica C with recovery required,
    /// projecting the same terminal progress for historical and typed route fixtures.
    fn seed_automatic_after_c_intent(
        index: &mut CatalogIndex,
        journal: &remanence_state::TapeAuthority,
        checkpoint: &CommitFixture,
    ) {
        let tape_uuid = checkpoint.tape_uuid;
        let block_size = checkpoint.block_size;
        let mut lease = journal
            .acquire_exclusive()
            .expect("acquire host-only route checkpoint");
        let mut source = remanence_state::TerminalIndexSource::new_replay_backed_no_parity(&lease)
            .expect("reconstruct host-only route rows");
        let summary = source.summary();
        let replica =
            remanence_parity::checked_tape_index_replica_layout(block_size, summary.counts)
                .expect("plan host-only route replica");
        let layout = remanence_parity::TerminalTailLayout::new(
            0,
            block_size,
            summary.scope.covered_prefix_tape_file_count,
            checkpoint.eod_lba,
            replica.replica_record_count,
            remanence_parity::index_separation_records(
                block_size,
                remanence_parity::DEFAULT_INDEX_SEPARATION_BYTES,
            )
            .expect("plan host-only route gaps"),
        )
        .expect("plan host-only route layout");
        let edition_id = *Uuid::new_v4().as_bytes();
        let edition = remanence_parity::plan_tape_index_edition(
            remanence_parity::TapeIndexEditionDescriptor {
                tape_uuid,
                edition_id,
                edition_sequence: checkpoint.ordinal + 1,
                scope: summary.scope,
                counts: summary.counts,
                block_size,
                compression_enabled: false,
                writer_version: "mount-host-only-test".to_string(),
                write_timestamp: "2026-08-09T00:00:00Z".to_string(),
                terminal_layout: layout,
            },
            &mut source,
        )
        .expect("plan host-only route edition");
        drop(source);
        let intent = remanence_state::TerminalFinalizationIntent {
            tape_uuid,
            trigger: remanence_state::TerminalFinalizationTrigger::ReachedLowWatermark,
            manual: None,
            progress: remanence_state::TerminalFinalizationProgress::BeforeReplicaA,
            recovery_required: false,
            edition_id,
            edition_sequence: edition.descriptor.edition_sequence,
            edition_digest: edition.edition_digest,
            writer_version: edition.descriptor.writer_version,
            write_timestamp: edition.descriptor.write_timestamp,
            terminal_prefix: None,
            layout: remanence_state::TerminalFinalizationLayout::try_from(layout)
                .expect("persist host-only route layout"),
        };
        lease
            .begin_terminal_finalization(&intent)
            .expect("begin host-only route finalization");
        for (expected, next) in [
            (
                remanence_state::TerminalFinalizationProgress::BeforeReplicaA,
                remanence_state::TerminalFinalizationProgress::AfterReplicaA,
            ),
            (
                remanence_state::TerminalFinalizationProgress::AfterReplicaA,
                remanence_state::TerminalFinalizationProgress::AfterSeparationAb,
            ),
            (
                remanence_state::TerminalFinalizationProgress::AfterSeparationAb,
                remanence_state::TerminalFinalizationProgress::AfterReplicaB,
            ),
            (
                remanence_state::TerminalFinalizationProgress::AfterReplicaB,
                remanence_state::TerminalFinalizationProgress::AfterSeparationBc,
            ),
            (
                remanence_state::TerminalFinalizationProgress::AfterSeparationBc,
                remanence_state::TerminalFinalizationProgress::AfterReplicaC,
            ),
        ] {
            lease
                .advance_terminal_finalization(expected, next)
                .expect("advance host-only route finalization");
        }
        let current = lease
            .mark_terminal_recovery_required()
            .expect("classify host-only route recovery");
        index
            .project_terminal_finalization(remanence_state::TerminalFinalizationProjectionInput {
                tape_uuid,
                trigger: current.trigger,
                operation_id: None,
                progress: current.progress,
                edition_digest: current.edition_digest,
                layout_digest: current.layout.layout_digest,
                outcome: remanence_state::TerminalFinalizationOutcome::RecoveryRequired,
                updated_at_utc: None,
            })
            .expect("project host-only route recovery");
    }

    #[tokio::test]
    async fn open_and_automatic_after_c_routes_complete_before_actor_capabilities() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        const BLOCK_SIZE: u32 = 256 * 1024;
        const OPEN_TAPE: TapeUuid = [0xB1; 16];
        const STARTUP_TAPE: TapeUuid = [0xB2; 16];
        const STALE_COMPANION_TAPE: TapeUuid = [0xB3; 16];
        const OWNED_TAPE: TapeUuid = [0xB4; 16];
        const SEALED_NO_COMPANION_TAPE: TapeUuid = [0xB5; 16];
        let pool_id = "after-c-host-only";
        let (root, root_handle, pool_config) = seed_automatic_after_replica_c(
            &[
                (OPEN_TAPE, "HST001L9"),
                (STALE_COMPANION_TAPE, "HST003L9"),
                (OWNED_TAPE, "HST004L9"),
                (SEALED_NO_COMPANION_TAPE, "HST005L9"),
            ],
            pool_id,
            BLOCK_SIZE,
        );
        let index_path = root.paths().sqlite_path.clone();
        let mut state =
            ApiState::new_with_pool_configs(root_handle.projection_client(), [pool_config.clone()]);
        state.checkpoint_journal_dir = Arc::new(root.paths().journal_dir.join("tapes"));
        let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(1);
        let (changer_tx, mut changer_rx) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new(
            changer_tx,
            std::collections::HashMap::from([(0x0101, drive_tx)]),
            Arc::new(std::collections::HashMap::from([(
                0x0101,
                AtomicBool::new(false),
            )])),
        );
        state.drive_pool = Some(pool.clone());

        let competing_owner = pool
            .reserve_tape(OWNED_TAPE)
            .expect("reserve exact tape for concurrent recovery");
        let busy = open_write_session_reserved(
            remanence_state::AuditActor::System,
            &state,
            &pool,
            WriteSessionTarget::PinnedTape {
                tape_uuid: OWNED_TAPE,
                required_pool_id: pool_id.to_string(),
            },
            None,
        )
        .await
        .expect_err("pinned open must lose to the existing exact-tape owner");
        assert_eq!(busy.code(), tonic::Code::FailedPrecondition);
        assert!(
            remanence_state::authority::fixtures::AuthorityBuilder::new(
                state.checkpoint_journal_dir.as_path(),
                OWNED_TAPE,
            )
            .build()
            .expect("open owned-tape checkpoint")
            .pending_finalization()
            .map(|intent| intent
                .as_ref()
                .map(remanence_state::TerminalFinalizationIntent::from))
            .expect("read owned-tape intent")
            .is_some(),
            "busy refusal must happen before host preflight changes authority"
        );
        drop(competing_owner);

        let open_error = open_write_session_reserved(
            remanence_state::AuditActor::System,
            &state,
            &pool,
            WriteSessionTarget::PinnedTape {
                tape_uuid: OPEN_TAPE,
                required_pool_id: pool_id.to_string(),
            },
            None,
        )
        .await
        .expect_err("host-only open recovery must reject later Object admission");
        assert_eq!(open_error.code(), tonic::Code::FailedPrecondition);
        assert!(
            open_error.message().contains("host-only open recovery"),
            "{open_error}"
        );
        assert!(
            drive_rx.try_recv().is_err(),
            "open route reached drive actor"
        );
        assert!(
            changer_rx.try_recv().is_err(),
            "open route reached changer actor"
        );

        let stale_journal = remanence_state::authority::fixtures::AuthorityBuilder::new(
            state.checkpoint_journal_dir.as_path(),
            STALE_COMPANION_TAPE,
        )
        .build()
        .expect("open stale-companion checkpoint");
        let saved_companion =
            remanence_state::authority::fixtures::save_finalization(&stale_journal)
                .expect("save exact companion bytes");
        recover_automatic_owned(&state, STALE_COMPANION_TAPE)
            .await
            .expect("first automatic completion seals the checkpoint");
        let sealed_before_retry = stale_journal
            .replay()
            .expect("read sealed authority before retained-companion retry");
        saved_companion
            .restore()
            .expect("restore exact post-fsync stale companion");
        let selected_stale = crate::SelectedTape {
            standalone_endpoint: None,
            pool_id: pool_id.to_string(),
            tape_uuid: STALE_COMPANION_TAPE,
            block_size: BLOCK_SIZE,
            parity_config: ParityConfig::None,
        };
        let projection_failure_path = root
            .paths()
            .state_dir
            .join("stale-companion-projection-failure.sqlite");
        let mut projection_failure_index =
            remanence_state::projector::open(&projection_failure_path)
                .expect("open empty projection-failure catalog")
                .with_library_runtime(root_handle.library_runtime())
                .write_handle();
        rusqlite::Connection::open(&projection_failure_path).unwrap()
            .execute_batch("create trigger fail_native_projection before insert on tape_log_projection begin select raise(abort, 'injected projection failure'); end;").unwrap();
        let status = crate::write_owner::preflight_automatic_terminal_completion(
            &mut projection_failure_index,
            crate::write_owner::ManualFinalizePreflightConfig {
                authority: crate::write_owner::TerminalAuthority::from_api(&state).unwrap(),
                mounted_endpoint: None,
                checkpoint_journal_dir: state.checkpoint_journal_dir.as_path(),
            },
            &selected_stale,
            &pool_config,
        )
        .expect_err("failed sealed projection must not consume retry authority");
        assert!(
            status.message().contains("injected projection failure"),
            "unexpected preflight error: {}",
            status.message()
        );
        let pending = stale_journal
            .finalization_status()
            .map(|intent| {
                intent
                    .as_ref()
                    .map(remanence_state::TerminalFinalizationIntent::from)
            })
            .expect("read companion after projection failure")
            .expect("projection failure retains the exact companion");

        let stale_index_path = root.paths().state_dir.join("stale-companion-state.sqlite");
        let stale_catalog = remanence_state::projector::open(&stale_index_path)
            .expect("open stale recovery catalog")
            .with_library_runtime(root_handle.library_runtime());
        let mut stale_index = stale_catalog.write_handle();
        stale_index
            .upsert_tape_pool_projection(TapePoolProjectionInput {
                pool_id: pool_id.to_string(),
                display_name: None,
                copy_class: None,
                content_class: None,
                created_at_utc: None,
            })
            .expect("project stale recovery pool");
        stale_index
            .provision_tape(ProvisionTapeInput {
                tape_uuid: STALE_COMPANION_TAPE,
                voltag: "HST003L9".to_string(),
                block_size: BLOCK_SIZE,
                parity: ParityConfig::None,
                force: false,
            })
            .expect("provision stale recovery tape");
        stale_index
            .project_tape_pool_membership(STALE_COMPANION_TAPE, pool_id)
            .expect("assign stale recovery tape");
        stale_index
            .project_checkpoint_record(
                sealed_before_retry
                    .first()
                    .expect("sealed history retains ordinary authority"),
            )
            .expect("project ordinary authority into stale catalog");
        stale_index
            .project_terminal_finalization(remanence_state::TerminalFinalizationProjectionInput {
                tape_uuid: STALE_COMPANION_TAPE,
                trigger: pending.trigger,
                operation_id: None,
                progress: pending.progress,
                edition_digest: pending.edition_digest,
                layout_digest: pending.layout.layout_digest,
                outcome: remanence_state::TerminalFinalizationOutcome::RecoveryRequired,
                updated_at_utc: None,
            })
            .expect("project stale recovery-required catalog state");
        let mut stale_state = ApiState::new_with_pool_configs(stale_catalog, [pool_config.clone()]);
        stale_state.checkpoint_journal_dir = state.checkpoint_journal_dir.clone();
        stale_state.drive_pool = Some(pool.clone());
        let stale_error = open_write_session_reserved(
            remanence_state::AuditActor::System,
            &stale_state,
            &pool,
            WriteSessionTarget::PinnedTape {
                tape_uuid: STALE_COMPANION_TAPE,
                required_pool_id: pool_id.to_string(),
            },
            None,
        )
        .await
        .expect_err("stale companion retry must finish host-only and refuse Objects");
        assert_eq!(stale_error.code(), tonic::Code::FailedPrecondition);
        assert!(
            stale_journal
                .pending_finalization()
                .map(|intent| intent
                    .as_ref()
                    .map(remanence_state::TerminalFinalizationIntent::from))
                .expect("read companion after retry")
                .is_none(),
            "exact sealed replay must retire the stale companion"
        );
        assert_eq!(
            stale_journal
                .replay()
                .expect("read sealed authority after retry"),
            sealed_before_retry,
            "host-only retry must not duplicate the sealed checkpoint"
        );
        assert_eq!(
            remanence_state::projector::open(&stale_index_path)
                .map(|catalog| catalog.write_handle())
                .expect("reopen healed stale catalog")
                .terminal_finalization(&STALE_COMPANION_TAPE)
                .expect("read healed stale projection")
                .expect("healed stale projection")
                .outcome,
            remanence_state::TerminalFinalizationOutcome::Finalized,
            "sealed retry must repair stale catalog authority before cleanup"
        );
        assert!(
            drive_rx.try_recv().is_err(),
            "stale-companion route reached drive actor"
        );
        assert!(
            changer_rx.try_recv().is_err(),
            "stale-companion route reached changer actor"
        );

        // Recreate the permitted uninterrupted-owner window: the sealed
        // checkpoint is durable and its companion is gone, but SQLite/audit
        // bookkeeping has not completed. A same-process pinned retry must
        // route that sealed record through host-only preflight without media.
        recover_automatic_owned(&state, SEALED_NO_COMPANION_TAPE)
            .await
            .expect("seed sealed automatic authority without a companion");
        let sealed_no_companion_journal =
            remanence_state::authority::fixtures::AuthorityBuilder::new(
                state.checkpoint_journal_dir.as_path(),
                SEALED_NO_COMPANION_TAPE,
            )
            .build()
            .expect("open sealed no-companion checkpoint");
        assert!(
            sealed_no_companion_journal
                .pending_finalization()
                .map(|intent| intent
                    .as_ref()
                    .map(remanence_state::TerminalFinalizationIntent::from))
                .expect("read retired no-companion intent")
                .is_none(),
            "sealed completion must have retired its companion"
        );
        rusqlite::Connection::open(&index_path)
            .expect("open no-companion projection fixture")
            .execute(
                "update tapes set state = 'finalizing', finalization_outcome = 'in_progress' where tape_uuid = ?1",
                rusqlite::params![SEALED_NO_COMPANION_TAPE.to_vec()],
            )
            .expect("downgrade only the no-companion SQLite projection");
        // The fixture's raw SQL edit must also invalidate the typed projector's
        // in-memory completion marker. Re-publish the same row through the
        // normal terminal writer; no source or projected value changes here.
        // Precedent: library_runtime::prefix_hash_tests::direct_funnels_forget_projection_markers.
        let mut index = state.catalog.write_handle();
        let downgraded = index
            .terminal_finalization(&SEALED_NO_COMPANION_TAPE)
            .unwrap()
            .unwrap();
        let updated_at_utc = index
            .get_tape(&SEALED_NO_COMPANION_TAPE)
            .unwrap()
            .unwrap()
            .updated_at_utc;
        index
            .project_terminal_finalization(remanence_state::TerminalFinalizationProjectionInput {
                tape_uuid: SEALED_NO_COMPANION_TAPE,
                trigger: downgraded.trigger,
                operation_id: downgraded.operation_id,
                progress: downgraded.progress,
                edition_digest: downgraded.edition_digest,
                layout_digest: downgraded.layout_digest,
                outcome: downgraded.outcome,
                updated_at_utc: Some(updated_at_utc),
            })
            .expect("publish the unchanged stale terminal projection through its owner");
        drop(index);
        let no_companion_error = open_write_session_reserved(
            remanence_state::AuditActor::System,
            &state,
            &pool,
            WriteSessionTarget::PinnedTape {
                tape_uuid: SEALED_NO_COMPANION_TAPE,
                required_pool_id: pool_id.to_string(),
            },
            None,
        )
        .await
        .expect_err("sealed no-companion retry must repair host-only and refuse Objects");
        assert_eq!(no_companion_error.code(), tonic::Code::FailedPrecondition);
        assert!(
            no_companion_error
                .message()
                .contains("host-only open recovery"),
            "{no_companion_error}"
        );
        assert_eq!(
            remanence_state::projector::open(&index_path)
                .map(|catalog| catalog.write_handle())
                .expect("reopen no-companion catalog")
                .terminal_finalization(&SEALED_NO_COMPANION_TAPE)
                .expect("read no-companion terminal result")
                .expect("no-companion terminal result")
                .outcome,
            remanence_state::TerminalFinalizationOutcome::Finalized
        );
        assert!(
            drive_rx.try_recv().is_err(),
            "sealed no-companion route reached drive actor"
        );
        assert!(
            changer_rx.try_recv().is_err(),
            "sealed no-companion route reached changer actor"
        );

        // Startup recovery uses its own typed identity, assignment and tape log.
        let mut typed = crate::tests::TypedRoot::open_with_tapes(&[(STARTUP_TAPE, "HST002L9")]);
        let mut config = typed.config();
        config.tape_pools.push(pool_config.clone());
        typed.release();
        let mut handle =
            remanence_state::StateHandle::open_with_config(typed.paths().clone(), config).unwrap();
        let generation = handle
            .library_runtime()
            .tape_state(STARTUP_TAPE)
            .unwrap()
            .assignment_generation;
        handle
            .assign_tape_pool(STARTUP_TAPE, generation, Some(pool_id))
            .expect("assign typed startup tape");
        let checkpoint_dir = handle.paths().journal_dir.join("tapes");
        let checkpoint = automatic_after_c_checkpoint(STARTUP_TAPE, BLOCK_SIZE);
        let journal = remanence_state::authority::fixtures::AuthorityBuilder::new(
            &checkpoint_dir,
            STARTUP_TAPE,
        )
        .build()
        .expect("open typed startup checkpoint");
        journal
            .append(&checkpoint)
            .expect("append typed startup checkpoint");
        seed_automatic_after_c_intent(&mut handle.write_handle(), &journal, &checkpoint);

        let mut lowered = pool_config;
        lowered.capacity_cap_bytes = Some(u64::from(BLOCK_SIZE));
        let mut lowered_state =
            ApiState::new_with_pool_configs(handle.projection_client(), [lowered]);
        lowered_state.checkpoint_journal_dir = Arc::new(checkpoint_dir.clone());
        lowered_state.drive_pool = Some(pool);
        let fence_config = crate::write_owner::TerminalWriteConfig {
            authority: crate::write_owner::TerminalAuthority::Typed(handle.library_runtime()),
            io_memory: crate::io_memory::IoMemoryReservation::new(1024).unwrap(),
            mounted_endpoint: None,
            checkpoint_journal_dir: checkpoint_dir.clone(),
        };
        let fence = crate::write_owner::raise_tape_io_fence(
            &mut handle.write_handle(),
            &fence_config,
            remanence_state::TapeIoFenceInput {
                tape_uuid: STARTUP_TAPE,
                barcode: None,
                reason: "transfer_error".into(),
                evidence_json: None,
            },
            None,
            None,
        )
        .unwrap();
        let before = lowered_state
            .index()
            .unwrap()
            .terminal_finalization(&STARTUP_TAPE)
            .unwrap();
        spawn_startup_terminal_recoveries(lowered_state.clone());
        lowered_state
            .closeout_work
            .wait_for_fence_refusal(STARTUP_TAPE)
            .await;
        assert_eq!(
            lowered_state
                .index()
                .unwrap()
                .terminal_finalization(&STARTUP_TAPE)
                .unwrap(),
            before
        );
        assert!(drive_rx.try_recv().is_err());
        assert!(changer_rx.try_recv().is_err());
        <crate::LibraryServiceApi as pb::library_service_server::LibraryService>::release_tape_io_fence(
            &lowered_state.library_service(),
            tonic::Request::new(pb::ReleaseTapeIoFenceRequest {
                force: false,
                quarantine_id: fence.quarantine_id,
                acknowledgment: "checked terminal state".into(),
            }),
        )
        .await
        .unwrap();
        recover_automatic_owned(&lowered_state, STARTUP_TAPE)
            .await
            .expect("automatic route seals after C despite a newly lowered capacity cap");
        assert!(
            drive_rx.try_recv().is_err(),
            "automatic route reached drive actor"
        );
        assert!(
            changer_rx.try_recv().is_err(),
            "automatic route reached changer actor"
        );
        let final_index = remanence_state::projector::open(&index_path)
            .map(|catalog| catalog.write_handle())
            .expect("read host-only route results");
        let startup_index = handle.write_handle();
        for tape_uuid in [
            OPEN_TAPE,
            STARTUP_TAPE,
            STALE_COMPANION_TAPE,
            SEALED_NO_COMPANION_TAPE,
        ] {
            let result_index = if tape_uuid == STARTUP_TAPE {
                &startup_index
            } else {
                &final_index
            };
            assert_eq!(
                result_index
                    .terminal_finalization(&tape_uuid)
                    .expect("read terminal result")
                    .expect("terminal result")
                    .outcome,
                remanence_state::TerminalFinalizationOutcome::Finalized
            );
        }
    }

    /// A retired identity keeps its pending terminal intent as history. Startup
    /// recovery neither resumes it nor reports an error for it.
    #[test]
    fn startup_terminal_recovery_skips_a_retired_identity_with_a_pending_intent() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        const BLOCK_SIZE: u32 = 256 * 1024;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let tape_uuid = [0xA7; 16];
        let pool_id = "retired-finalize";
        let pool_config = TapePoolConfig {
            scheme: None,
            id: pool_id.to_string(),
            display_name: None,
            copy_class: None,
            content_class: None,
            selection_policy: PoolSelectionPolicyName::CompleteOrFill,
            watermark_low: 0.92,
            watermark_high: 0.97,
            capacity_cap_bytes: None,
            block_size_bytes: u64::from(BLOCK_SIZE),
            min_object_size_bytes: 0,
        };
        let (_typed, root_handle, _config) =
            pooled_manual_finalize_root(tape_uuid, "RET001L9", pool_config.clone());
        let index_path = root_handle.paths().sqlite_path.clone();
        let checkpoint_dir = root_handle.paths().journal_dir.join("tapes");
        root_handle
            .write_handle()
            .project_checkpoint_record(&manual_finalize_checkpoint(tape_uuid, BLOCK_SIZE))
            .expect("project checkpoint");
        let mut state =
            ApiState::new_with_pool_configs(root_handle.projection_client(), [pool_config]);
        state.checkpoint_journal_dir = Arc::new(checkpoint_dir.clone());
        state.default_library_serial = Some(Arc::new("LIB001".to_string()));
        let mut loaded = drive_bay(0x0101, true, Some("RET001L9"));
        loaded.source_slot = None;
        state.library_snapshot = Some(Arc::new(std::sync::RwLock::new(Arc::new(
            crate::live_status::LibrarySnapshot {
                report: remanence_library::DiscoveryReport {
                    unattached_drives: Vec::new(),
                    complete: true,
                    incomplete_evidence: Vec::new(),
                    libraries: vec![test_library(vec![loaded], vec![])],
                    warnings: Vec::new(),
                },
                captured_at: time::OffsetDateTime::UNIX_EPOCH,
            },
        ))));
        let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(2);
        let (changer_tx, mut changer_rx) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new(
            changer_tx,
            std::collections::HashMap::from([(0x0101, drive_tx)]),
            Arc::new(std::collections::HashMap::from([(
                0x0101,
                AtomicBool::new(false),
            )])),
        );
        state.drive_pool = Some(pool.clone());
        let admission = ManualFinalizeTapeAdmission {
            candidate_operation_id: Uuid::from_u128(0xA703),
            actor: remanence_state::AuditActor::User("retired@example.invalid".to_string()),
            actor_fingerprint: "sha256:retired-finalize".to_string(),
            idempotency_key: Uuid::from_u128(0xA704),
            request_fingerprint: [0xA7; 32],
            tape_uuid,
            expected_pool_id: Some(pool_id.to_string()),
            reason: "finalize before recycle".to_string(),
        };

        // Accept a manual finalization, then lose its worker before any media
        // write, leaving the durable intent pending.
        runtime.block_on(async {
            let accepted = manual_finalize_tape(&state, admission)
                .await
                .expect("durable acceptance");
            assert!(matches!(
                accepted,
                crate::write_owner::ManualFinalizeTapeResult::Accepted(_)
            ));
            let command = tokio::time::timeout(Duration::from_secs(1), drive_rx.recv())
                .await
                .expect("accepted worker dispatches")
                .expect("drive command");
            match command {
                crate::write_owner::DriveCommand::FinalizeTape { reply, .. } => drop(reply),
                _ => panic!("unexpected worker command"),
            }
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if let Ok(probe) = pool.reserve_tape(tape_uuid) {
                        drop(probe);
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("lost worker releases exact-tape ownership");
        });
        let retired = {
            let mut index = state.catalog.write_handle();
            if let Some(pool) = &state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        }
        .retire_tape(remanence_state::RetireTapeInput {
            tape_uuid,
            reason: "recycled".into(),
        })
        .expect("retire the identity");
        assert!(retired.newly_retired);
        let journal_path = remanence_state::TapeAuthority::list_entries(&checkpoint_dir)
            .unwrap()
            .pop()
            .unwrap();
        let journal_before = std::fs::read(&journal_path).unwrap();
        let pending = |state: &ApiState| {
            remanence_state::TapeAuthority::open(&checkpoint_dir, tape_uuid, &index_path)
                .unwrap()
                .pending_finalization()
                .unwrap()
                .map(|intent| {
                    (
                        remanence_state::TerminalFinalizationIntent::from(&intent),
                        state
                            .index()
                            .unwrap()
                            .terminal_finalization(&tape_uuid)
                            .unwrap(),
                    )
                })
        };
        let before = pending(&state).expect("retired identity keeps its pending intent");

        let warnings = crate::tests::capture_warnings(|| {
            runtime.block_on(async {
                spawn_startup_terminal_recoveries(state.clone());
                tokio::time::sleep(Duration::from_millis(100)).await;
            })
        });
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(
            drive_rx.try_recv().is_err(),
            "retired intent never relaunches"
        );
        assert!(changer_rx.try_recv().is_err());
        assert_eq!(std::fs::read(&journal_path).unwrap(), journal_before);
        assert_eq!(pending(&state), Some(before));
        assert!(state
            .index()
            .unwrap()
            .list_active_tape_io_fences()
            .unwrap()
            .is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_terminal_recovery_owns_the_tape_so_same_key_finalize_rejoins() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        const BLOCK_SIZE: u32 = 256 * 1024;
        let tape_uuid = [0xA9; 16];
        let pool_id = "startup-owner-finalize";
        let pool_config = TapePoolConfig {
            scheme: None,
            id: pool_id.to_string(),
            display_name: None,
            copy_class: None,
            content_class: None,
            selection_policy: PoolSelectionPolicyName::CompleteOrFill,
            watermark_low: 0.92,
            watermark_high: 0.97,
            capacity_cap_bytes: None,
            block_size_bytes: u64::from(BLOCK_SIZE),
            min_object_size_bytes: 0,
        };
        let (_typed, root_handle, _config) =
            pooled_manual_finalize_root(tape_uuid, "OWN001L9", pool_config.clone());
        let checkpoint_dir = root_handle.paths().journal_dir.join("tapes");
        root_handle
            .write_handle()
            .project_checkpoint_record(&manual_finalize_checkpoint(tape_uuid, BLOCK_SIZE))
            .expect("project checkpoint");
        let mut state =
            ApiState::new_with_pool_configs(root_handle.projection_client(), [pool_config]);
        state.checkpoint_journal_dir = Arc::new(checkpoint_dir.clone());
        state.default_library_serial = Some(Arc::new("LIB001".to_string()));
        let mut loaded = drive_bay(0x0101, true, Some("OWN001L9"));
        loaded.source_slot = None;
        state.library_snapshot = Some(Arc::new(std::sync::RwLock::new(Arc::new(
            crate::live_status::LibrarySnapshot {
                report: remanence_library::DiscoveryReport {
                    unattached_drives: Vec::new(),
                    complete: true,
                    incomplete_evidence: Vec::new(),
                    libraries: vec![test_library(vec![loaded], vec![])],
                    warnings: Vec::new(),
                },
                captured_at: time::OffsetDateTime::UNIX_EPOCH,
            },
        ))));
        let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(2);
        let (changer_tx, mut changer_rx) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new(
            changer_tx,
            std::collections::HashMap::from([(0x0101, drive_tx)]),
            Arc::new(std::collections::HashMap::from([(
                0x0101,
                AtomicBool::new(false),
            )])),
        );
        state.drive_pool = Some(pool.clone());
        let admission = ManualFinalizeTapeAdmission {
            candidate_operation_id: Uuid::from_u128(0xA903),
            actor: remanence_state::AuditActor::User("owner@example.invalid".to_string()),
            actor_fingerprint: "sha256:startup-owner-finalize".to_string(),
            idempotency_key: Uuid::from_u128(0xA904),
            request_fingerprint: [0xA9; 32],
            tape_uuid,
            expected_pool_id: Some(pool_id.to_string()),
            reason: "finalize across a restart".to_string(),
        };

        // Accept a manual finalization, then lose its worker before any media
        // write, leaving the durable intent pending as a restart would.
        let accepted = manual_finalize_tape(&state, admission.clone())
            .await
            .expect("durable acceptance");
        let crate::write_owner::ManualFinalizeTapeResult::Accepted(accepted) = accepted else {
            panic!("durable admission must not return BUSY");
        };
        match tokio::time::timeout(Duration::from_secs(1), drive_rx.recv())
            .await
            .expect("accepted worker dispatches")
            .expect("drive command")
        {
            crate::write_owner::DriveCommand::FinalizeTape { reply, .. } => drop(reply),
            _ => panic!("unexpected worker command"),
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Ok(probe) = pool.reserve_tape(tape_uuid) {
                    drop(probe);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("lost worker releases exact-tape ownership");

        // Pause startup recovery while it holds the tape's exclusive log
        // lease, and send the operator's same-key FinalizeTape in that window.
        let (leased_tx, leased_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();
        let hook_pool = pool.clone();
        *STARTUP_TERMINAL_LEASE_HOOK
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some((
            tape_uuid,
            Box::new(move || {
                let lease_owner_owns_tape = hook_pool.reserve_tape(tape_uuid).is_err();
                let _ = leased_tx.send(lease_owner_owns_tape);
                let _ = resume_rx.recv_timeout(Duration::from_secs(10));
            }),
        ));
        spawn_startup_terminal_recoveries(state.clone());
        let lease_owner_owns_tape = tokio::time::timeout(Duration::from_secs(5), leased_rx)
            .await
            .expect("startup recovery takes the tape-log lease")
            .expect("lease hook reports exact-tape ownership");
        let replay = tokio::time::timeout(
            Duration::from_secs(1),
            manual_finalize_tape(&state, admission.clone()),
        )
        .await
        .expect("same-key retry must return while recovery is held")
        .unwrap();
        let crate::write_owner::ManualFinalizeTapeResult::Accepted(replay) = replay else {
            panic!("same-key retry must rejoin, never Busy");
        };
        assert_eq!(replay.operation_id, accepted.operation_id);
        let busy = pool
            .reserve_tape_after_closeout(tape_uuid)
            .await
            .unwrap_err();
        assert_eq!(
            crate::drive_pool::TapeBusy::from_status(&busy).unwrap().0,
            accepted.operation_id
        );
        resume_tx.send(()).expect("resume startup recovery");
        assert!(
            lease_owner_owns_tape,
            "startup recovery must own the tape before taking its log lease"
        );

        // Startup recovery remains the only owner: it dispatches exactly one
        // tail for the original operation after the same-key caller rejoins.
        let reply = match tokio::time::timeout(Duration::from_secs(30), drive_rx.recv())
            .await
            .expect("startup recovery dispatches")
            .expect("drive command")
        {
            crate::write_owner::DriveCommand::FinalizeTape { request, reply, .. } => {
                assert_eq!(request.candidate_operation_id, accepted.operation_id);
                reply
            }
            _ => panic!("unexpected startup recovery command"),
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(200), drive_rx.recv())
                .await
                .is_err(),
            "same-key FinalizeTape duplicated tail dispatch"
        );
        assert!(
            changer_rx.try_recv().is_err(),
            "loaded-tape tail moved media"
        );
        drop(reply);
        tokio::time::timeout(Duration::from_secs(2), async {
            while pool.mounted_tape_uuids().contains(&tape_uuid) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        use tokio_stream::StreamExt;
        let mut watch = state.operations.watch(&accepted.operation_id).unwrap();
        let mut terminal = 0;
        while let Some(status) = watch.next().await {
            let status = status.unwrap();
            if status.state == pb::OperationState::Failed as i32
                || status.state == pb::OperationState::Succeeded as i32
            {
                terminal += 1;
            }
        }
        assert_eq!(
            terminal, 1,
            "resumed finalization publishes its ending once"
        );
        assert_eq!(
            state
                .operations
                .terminal_publications_for_test(&accepted.operation_id),
            1
        );
    }

    /// Provision and assign all parity-off tapes before any native fixture makes them nonempty.
    /// The released TypedRoot retains the directory while StateHandle owns its bound runtime.
    fn pooled_no_parity_root(
        tapes: &[(TapeUuid, &str)],
        pool: &TapePoolConfig,
    ) -> (
        crate::tests::TypedRoot,
        remanence_state::StateHandle,
        remanence_state::RemConfig,
    ) {
        let mut typed =
            crate::tests::TypedRoot::open_with_tape_inputs(tapes.iter().map(|(tape, label)| {
                (
                    ProvisionTapeInput {
                        tape_uuid: *tape,
                        voltag: (*label).into(),
                        block_size: u32::try_from(pool.block_size_bytes).unwrap(),
                        parity: ParityConfig::None,
                        force: false,
                    },
                    remanence_state::LabelProvenance::Changer,
                    remanence_state::MediaObservation::label_hint(label),
                )
            }));
        let mut config = typed.config();
        config.tape_pools.push(pool.clone());
        typed.release();
        let mut handle =
            remanence_state::StateHandle::open_with_config(typed.paths().clone(), config.clone())
                .expect("open pooled typed root");
        for (tape, _) in tapes {
            let generation = handle
                .library_runtime()
                .tape_state(*tape)
                .unwrap()
                .assignment_generation;
            handle
                .assign_tape_pool(*tape, generation, Some(&pool.id))
                .expect("assign typed pool");
        }
        (typed, handle, config)
    }

    /// A pooled typed root with the manual-finalization checkpoint in its native tape log.
    /// Assignment uses library authority before the checkpoint makes the tape nonempty.
    fn pooled_manual_finalize_root(
        tape: TapeUuid,
        label: &str,
        pool: TapePoolConfig,
    ) -> (
        crate::tests::TypedRoot,
        remanence_state::StateHandle,
        remanence_state::RemConfig,
    ) {
        let (typed, handle, config) = pooled_no_parity_root(&[(tape, label)], &pool);
        let checkpoint_dir = handle.paths().journal_dir.join("tapes");
        remanence_state::authority::fixtures::AuthorityBuilder::new(&checkpoint_dir, tape)
            .build()
            .expect("open checkpoint journal")
            .append(&manual_finalize_checkpoint(
                tape,
                pool.block_size_bytes as u32,
            ))
            .expect("append checkpoint");
        (typed, handle, config)
    }

    #[tokio::test]
    async fn manual_finalize_accepts_rejoins_redispatches_and_restarts_without_duplicates() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        const BLOCK_SIZE: u32 = 256 * 1024;
        let tape_uuid = [0xA5; 16];
        let pool_id = "async-finalize";
        let pool_config = TapePoolConfig {
            scheme: None,
            id: pool_id.to_string(),
            display_name: None,
            copy_class: None,
            content_class: None,
            selection_policy: PoolSelectionPolicyName::CompleteOrFill,
            watermark_low: 0.92,
            watermark_high: 0.97,
            capacity_cap_bytes: None,
            block_size_bytes: u64::from(BLOCK_SIZE),
            min_object_size_bytes: 0,
        };
        let (typed, root_handle, _config) =
            pooled_manual_finalize_root(tape_uuid, "ASY001L9", pool_config.clone());
        let checkpoint_dir = root_handle.paths().journal_dir.join("tapes");
        let mut state =
            ApiState::new_with_pool_configs(root_handle.projection_client(), [pool_config]);
        state.checkpoint_journal_dir = Arc::new(checkpoint_dir);
        state.default_library_serial = Some(Arc::new("LIB001".to_string()));
        let mut loaded = drive_bay(0x0101, true, Some("ASY001L9"));
        loaded.source_slot = None;
        state.library_snapshot = Some(Arc::new(std::sync::RwLock::new(Arc::new(
            crate::live_status::LibrarySnapshot {
                report: remanence_library::DiscoveryReport {
                    unattached_drives: Vec::new(),
                    complete: true,
                    incomplete_evidence: Vec::new(),
                    libraries: vec![test_library(vec![loaded], vec![])],
                    warnings: Vec::new(),
                },
                captured_at: time::OffsetDateTime::UNIX_EPOCH,
            },
        ))));
        let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(2);
        let (changer_tx, mut changer_rx) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new(
            changer_tx,
            std::collections::HashMap::from([(0x0101, drive_tx)]),
            Arc::new(std::collections::HashMap::from([(
                0x0101,
                AtomicBool::new(false),
            )])),
        );
        state.drive_pool = Some(pool.clone());
        let admission = ManualFinalizeTapeAdmission {
            candidate_operation_id: Uuid::from_u128(0xA503),
            actor: remanence_state::AuditActor::User("async@example.invalid".to_string()),
            actor_fingerprint: "sha256:async-finalize".to_string(),
            idempotency_key: Uuid::from_u128(0xA504),
            request_fingerprint: [0xA5; 32],
            tape_uuid,
            expected_pool_id: Some(pool_id.to_string()),
            reason: "ship accepted tape".to_string(),
        };

        let accepted = manual_finalize_tape(&state, admission.clone())
            .await
            .expect("durable acceptance");
        let crate::write_owner::ManualFinalizeTapeResult::Accepted(accepted) = accepted else {
            panic!("durable admission must not return BUSY");
        };
        let operation = accepted.operation_id;
        let acceptance = root_handle
            .library_runtime()
            .manual_acceptance_by_request(
                &admission.actor_fingerprint,
                *admission.idempotency_key.as_bytes(),
            )
            .unwrap()
            .expect("typed acceptance for the caller's key");
        assert_eq!(
            acceptance.status,
            remanence_state::library_runtime::terminal::ManualAcceptanceStatus::Applied
        );
        assert_eq!(Uuid::from_bytes(acceptance.value.operation), operation);
        assert_eq!(
            state
                .catalog
                .write_handle()
                .idempotency_scope_record(
                    &admission.actor_fingerprint,
                    "finalize_tape",
                    admission.idempotency_key,
                )
                .unwrap()
                .unwrap()
                .operation_id,
            operation
        );
        let journal = remanence_state::TapeAuthority::open(
            state.checkpoint_journal_dir.as_ref(),
            tape_uuid,
            state.index_path.as_ref(),
        )
        .unwrap();
        let lease = journal.acquire_exclusive_for_terminal_recovery().unwrap();
        let intent = lease.pending_finalization().unwrap().unwrap();
        assert_eq!(
            Uuid::from_bytes(intent.manual.as_ref().unwrap().operation_id),
            operation
        );
        let incarnation = acceptance.value.at.tape.incarnation;
        drop((lease, journal));
        assert!(matches!(
            closed_retry_tests::operation_events_in_log(typed.paths(), operation).as_slice(),
            [
                remanence_state::library_log::OperationEvent::Accepted(_),
                remanence_state::library_log::OperationEvent::Started(_),
            ]
        ));
        assert_eq!(
            accepted.projection.outcome,
            remanence_state::TerminalFinalizationOutcome::InProgress
        );

        let first_command = tokio::time::timeout(Duration::from_secs(1), drive_rx.recv())
            .await
            .expect("accepted worker dispatches")
            .expect("drive command");
        let first_reply = match first_command {
            crate::write_owner::DriveCommand::FinalizeTape { request, reply, .. } => {
                assert_eq!(request.candidate_operation_id, accepted.operation_id);
                reply
            }
            _ => panic!("unexpected worker command"),
        };
        let readiness_id = Uuid::from_bytes(
            state
                .catalog
                .library_runtime()
                .unwrap()
                .start_owned_operation(
                    remanence_state::library_log::OperationKind::MediaReadinessWait,
                    remanence_state::AuditActor::System,
                )
                .expect("start the typed readiness owner"),
        );
        {
            let mut index = state.catalog.write_handle();
            if let Some(pool) = &state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        }
        .record_media_readiness_operation(remanence_state::MediaReadinessOperationInput {
            operation_id: readiness_id,
            run_id: None,
            endpoint: remanence_state::DriveKey::new("LIB001", 0x0101),
            changer_sg: None,
            drive_sg: None,
            drive_serial: None,
            barcode: Some("ASY001L9".into()),
            source_slot: None,
            media_generation: Some(9),
            media_family: Some(remanence_state::LtoGen::Lto9),
            phase: "session_open_short_probe".into(),
            state: "becoming_ready".into(),
            dirty_scope: Some("drive+tape".into()),
            deadline_at_utc: None,
            evidence_path: None,
        })
        .unwrap();
        first_reply
            .send(Err(crate::readiness_wait::ReadinessFence(readiness_id)
                .status("finalize session open: drive becomes ready")))
            .unwrap();
        crate::readiness_wait::spawn_auto_resume(state.clone());
        let wait = tokio::time::timeout(Duration::from_secs(2), drive_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let crate::write_owner::DriveCommand::WaitReady {
            handle,
            reservation,
            ..
        } = wait
        else {
            panic!("automatic readiness command");
        };
        assert_eq!(
            state
                .operations
                .latest(&accepted.operation_id)
                .unwrap()
                .progress["phase"],
            "readiness"
        );
        {
            let mut index = state.catalog.write_handle();
            if let Some(pool) = &state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        }
        .record_media_readiness_transition({
            let mut transition =
                crate::startup_media_readiness::startup_media_readiness_probe_transition(
                    readiness_id,
                    &remanence_library::MediaReadiness::new(
                        remanence_library::MediaReadinessKind::Ready,
                    ),
                );
            // The model actor's successful TUR is the source of Ready.
            transition.completion_evidence =
                Some((&remanence_library::outcome::CompletionEvidence::success()).into());
            transition
        })
        .unwrap();
        handle.publish_state(pb::OperationState::Succeeded, &[("state", "ready")]);
        drop(reservation);
        let crate::write_owner::DriveCommand::FinalizeTape {
            reply: first_reply, ..
        } = tokio::time::timeout(Duration::from_secs(2), drive_rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("retry finalize open");
        };
        // Stop only the readiness discovery worker; this fixture continues
        // admitting manual-finalization retries and has not shut down the pool.
        state
            .readiness_shutdown
            .store(true, std::sync::atomic::Ordering::Release);
        state
            .drive_pool()
            .unwrap()
            .readiness_wake
            .notify
            .notify_one();
        // Let discovery observe its stop signal before another attempt.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let polled =
            <crate::CatalogService as crate::pb::catalog_server::Catalog>::get_tape_finalization(
                &state.catalog_service(),
                tonic::Request::new(crate::pb::GetTapeFinalizationRequest {
                    tape_uuid: tape_uuid.to_vec(),
                }),
            )
            .await
            .expect("poll accepted operation")
            .into_inner();
        assert_eq!(
            polled.operation_id.as_deref(),
            Some(accepted.operation_id.as_bytes().as_slice())
        );
        assert_eq!(
            polled.completed_replicas,
            Some(0),
            "an accepted operation before replica A reports a present zero"
        );
        assert_eq!(polled.edition_digest.as_ref().map(Vec::len), Some(32));
        assert_eq!(polled.layout_digest.as_ref().map(Vec::len), Some(32));
        assert_eq!(
            polled.outcome,
            crate::pb::TapeFinalizationOutcome::Finalizing as i32
        );

        // The first worker is blocked on its drive reply. An exact replay must
        // rejoin the durable operation and must not dispatch a second tail.
        let replay = manual_finalize_tape(&state, admission.clone())
            .await
            .expect("same-key replay rejoins");
        let crate::write_owner::ManualFinalizeTapeResult::Accepted(replay) = replay else {
            panic!("same-key replay must not degrade to BUSY");
        };
        assert_eq!(replay, accepted);
        assert!(
            drive_rx.try_recv().is_err(),
            "replay duplicated tail dispatch"
        );
        assert!(
            changer_rx.try_recv().is_err(),
            "loaded-tape tail moved media"
        );

        // The same durable key cannot be hidden behind BUSY while its worker
        // owns the tape. A changed request fingerprint remains a typed
        // idempotency conflict and cannot dispatch another tail or motion.
        let mut conflict = admission.clone();
        conflict.request_fingerprint = [0xA6; 32];
        conflict.reason = "changed request".to_string();
        let conflict = manual_finalize_tape(&state, conflict)
            .await
            .expect_err("same-key changed request must conflict while worker owns tape");
        assert_eq!(conflict.code(), tonic::Code::AlreadyExists);
        assert_eq!(
            conflict.message(),
            "FinalizeTape idempotency key is already bound to a different request"
        );
        assert!(
            drive_rx.try_recv().is_err(),
            "idempotency conflict duplicated tail dispatch"
        );
        assert!(
            changer_rx.try_recv().is_err(),
            "idempotency conflict moved media"
        );

        // Dropping the actor reply stops this attempt and keeps its accepted operation open.
        drop(first_reply);
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Ok(probe) = pool.reserve_tape(tape_uuid) {
                    drop(probe);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed worker releases exact-tape ownership");
        let failed = state
            .index()
            .unwrap()
            .get_operation(&accepted.operation_id.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(failed.state, "running");
        assert!(failed.error_summary.is_none());
        let live = state.operations.latest(&operation).unwrap();
        assert_eq!(live.state, pb::OperationState::Failed as i32);
        assert_eq!(
            live.progress.get("attempt").map(String::as_str),
            Some("stopped")
        );
        let summary = live.error_summary;
        assert!(summary.starts_with("this attempt stopped:"));
        assert!(summary.contains(
            "The finalization stays accepted; the daemon retries when a drive is ready."
        ));
        let polled =
            <crate::CatalogService as crate::pb::catalog_server::Catalog>::get_tape_finalization(
                &state.catalog_service(),
                tonic::Request::new(pb::GetTapeFinalizationRequest {
                    tape_uuid: tape_uuid.to_vec(),
                }),
            )
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            polled.outcome,
            pb::TapeFinalizationOutcome::Finalizing as i32
        );
        assert_eq!(polled.detail, summary);
        // A fresh registry uses the durable audit projection for GetOperation.
        let mut reopened = ApiState::new(root_handle.projection_client());
        reopened.checkpoint_journal_dir = state.checkpoint_journal_dir.clone();
        let stored = <crate::DaemonService as crate::pb::daemon_server::Daemon>::get_operation(
            &reopened.daemon_service(),
            tonic::Request::new(pb::GetOperationRequest {
                operation_id: accepted.operation_id.as_bytes().to_vec(),
            }),
        )
        .await
        .unwrap()
        .into_inner();
        assert_eq!(stored.state, pb::OperationState::Running as i32);
        assert!(stored.error_summary.is_empty());
        state
            .readiness_shutdown
            .store(false, std::sync::atomic::Ordering::Release);

        let chain = closed_retry_tests::operation_events_in_log(typed.paths(), operation);
        assert!(
            matches!(
                chain.as_slice(),
                [
                    remanence_state::library_log::OperationEvent::Accepted(_),
                    remanence_state::library_log::OperationEvent::Started(_),
                ]
            ),
            "stopped attempt leaves the chain open: {chain:?}"
        );
        let retry = manual_finalize_tape(&state, admission.clone())
            .await
            .unwrap();
        let crate::write_owner::ManualFinalizeTapeResult::Accepted(retry) = retry else {
            panic!("same-key retry accepted");
        };
        assert_eq!(retry.operation_id, operation);
        let crate::write_owner::DriveCommand::FinalizeTape {
            mut request, reply, ..
        } = tokio::time::timeout(Duration::from_secs(2), drive_rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("same-key retry dispatches its retained tail");
        };
        // The same model progress sequence as closed_retry_tests::advance_tail.
        {
            use remanence_state::TerminalFinalizationProgress::*;
            let authority = remanence_state::TapeAuthority::open(
                state.checkpoint_journal_dir.as_ref(),
                tape_uuid,
                state.index_path.as_ref(),
            )
            .unwrap();
            let mut lease = authority.acquire_exclusive_for_terminal_recovery().unwrap();
            for (before, after) in [
                (BeforeReplicaA, AfterReplicaA),
                (AfterReplicaA, AfterSeparationAb),
                (AfterSeparationAb, AfterReplicaB),
                (AfterReplicaB, AfterSeparationBc),
                (AfterSeparationBc, AfterReplicaC),
            ] {
                let current = lease.advance_terminal_finalization(before, after).unwrap();
                state
                    .catalog
                    .write_handle()
                    .project_terminal_finalization(
                        remanence_state::TerminalFinalizationProjectionInput {
                            tape_uuid,
                            trigger: current.trigger,
                            operation_id: Some(operation),
                            progress: current.progress,
                            edition_digest: current.edition_digest,
                            layout_digest: current.layout.layout_digest,
                            outcome: remanence_state::TerminalFinalizationOutcome::InProgress,
                            updated_at_utc: None,
                        },
                    )
                    .unwrap();
            }
        }
        let completed = crate::write_owner::preflight_manual_finalize_tape(
            &mut state.catalog.write_handle(),
            crate::write_owner::ManualFinalizePreflightConfig {
                authority: crate::write_owner::TerminalAuthority::from_api(&state).unwrap(),
                mounted_endpoint: None,
                checkpoint_journal_dir: state.checkpoint_journal_dir.as_path(),
            },
            Some("ASY001L9"),
            &mut request,
        )
        .unwrap()
        .unwrap();
        reply.send(Ok(completed)).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.operations.latest(&operation).unwrap().state
                != pb::OperationState::Succeeded as i32
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(drive_rx.try_recv().is_err(), "no duplicate tail");
        assert!(
            changer_rx.try_recv().is_err(),
            "loaded retry moves no media"
        );
        let finished = closed_retry_tests::operation_events_in_log(typed.paths(), operation);
        assert!(
            matches!(
                finished.as_slice(),
                [
                    remanence_state::library_log::OperationEvent::Accepted(_),
                    remanence_state::library_log::OperationEvent::Started(_),
                    remanence_state::library_log::OperationEvent::Finished(_),
                ]
            ),
            "{finished:?}"
        );
        let before = closed_retry_tests::durable_bytes(typed.paths());
        // A later scan sees the seal and appends nothing.
        loop {
            if let Ok(guard) = pool.reserve_tape(tape_uuid) {
                drop(guard);
                break;
            }
            tokio::task::yield_now().await;
        }
        service_closeout_obligation(&state, tape_uuid, incarnation)
            .await
            .unwrap();
        assert_eq!(closed_retry_tests::durable_bytes(typed.paths()), before);
    }

    /// Mint the live readiness owner before publishing its source observation,
    /// as manual_finalize_accepts_rejoins_redispatches_and_restarts_without_duplicates does.
    fn start_readiness_owner(state: &ApiState) -> Uuid {
        Uuid::from_bytes(
            state
                .catalog
                .library_runtime()
                .unwrap()
                .start_owned_operation(
                    remanence_state::library_log::OperationKind::MediaReadinessWait,
                    remanence_state::AuditActor::System,
                )
                .expect("start the typed readiness owner"),
        )
    }

    /// Record the same inline DVCID identity exposed by `drive_bay` before readiness names it.
    fn observe_readiness_drive(state: &ApiState, bay: u16) {
        state
            .catalog
            .write_handle()
            .observe_drive(remanence_state::DriveObservationInput {
                serial: format!("DRV{bay:04x}"),
                identity_source: "DvcidInline".into(),
                vendor: Some("HPE".into()),
                product: Some("Ultrium 9-SCSI".into()),
                firmware_rev: Some("R1.0".into()),
                managed: "rem".into(),
                library_serial: Some("LIB001".into()),
                element_address: Some(i64::from(bay)),
                observed_at_utc: None,
            })
            .expect("observe the readiness drive through typed authority");
    }

    /// Issue a model TUR against an unthreaded cartridge, preserving its exact 02/04/02 sense.
    fn initializing_model_probe() -> remanence_library::MediaReadiness {
        use remanence_chaos::model::{ModelTransport, VirtualTape, VirtualWorld};
        let mut world = VirtualWorld::single_drive("LIB001", 0x0101, "DRV0101", 0x0401, 2);
        world.put_tape_in_drive(0x0101, "FTA001L9", Some(0x0401), VirtualTape::default());
        world.leave_cartridge_unthreaded(0x0101);
        let world = Arc::new(std::sync::Mutex::new(world));
        let library = world.lock().unwrap().library_snapshot();
        let policy = remanence_library::StaticAllowlist::new(["LIB001"]);
        let mut library = library
            .open_with(&policy, move |path| {
                let role = world
                    .lock()
                    .unwrap()
                    .role_for_path(path)
                    .expect("model path");
                Ok(Box::new(ModelTransport::new(Arc::clone(&world), role)))
            })
            .expect("open model readiness library");
        library
            .open_drive(0x0101, &policy)
            .unwrap()
            .probe_media_readiness(remanence_library::MediaFamily::Lto9OrLater)
    }

    /// An unrelated fence does not hide a catalogued cartridge absent from inventory.
    #[test]
    fn absent_tape_precedes_library_readiness_fence() {
        let harness = dismount_harness(0);
        let tape_uuid = [0x91; 16];
        let mut index = {
            let mut index = harness.state.catalog.write_handle();
            if let Some(pool) = &harness.state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        };
        index
            .provision_tape(remanence_state::ProvisionTapeInput {
                tape_uuid,
                voltag: "ABSENTL9".into(),
                block_size: 262144,
                parity: ParityConfig::None,
                force: false,
            })
            .unwrap();
        index
            .record_media_readiness_operation(remanence_state::MediaReadinessOperationInput {
                operation_id: start_readiness_owner(&harness.state),
                run_id: None,
                endpoint: remanence_state::DriveKey::new("LIB001", 0x101),
                changer_sg: None,
                drive_sg: None,
                drive_serial: None,
                barcode: Some("OLD001L9".into()),
                source_slot: Some(0x401),
                media_generation: Some(9),
                media_family: Some(remanence_state::LtoGen::Lto9),
                phase: "readiness_poll".into(),
                state: "becoming_ready".into(),
                dirty_scope: Some("drive+tape".into()),
                deadline_at_utc: None,
                evidence_path: None,
            })
            .unwrap();
        let error = resolve_actor_mount(
            &harness.state,
            "LIB001",
            &tape_uuid,
            &HashSet::from([0x101]),
        )
        .unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
        assert!(crate::readiness_wait::ReadinessFence::from_status(&error).is_none());
    }

    #[path = "mount_planning_tests.rs"]
    mod planning_tests;

    #[path = "drive_fence_tests.rs"]
    mod drive_fence_tests;

    struct DismountHarness {
        _typed: crate::tests::TypedRoot,
        lifecycle: crate::drive_pool::DrivePoolLifecycle,
        state: ApiState,
        pool: crate::write_owner::DrivePool,
        seated: crate::write_owner::SeatedCartridge,
        drive_rx: tokio::sync::mpsc::Receiver<crate::write_owner::DriveCommand>,
        changer_rx: tokio::sync::mpsc::Receiver<crate::write_owner::ChangerCommand>,
    }

    /// Build a one-drive library whose actor channels expose dismount ordering.
    fn dismount_harness(drive_idle_unload_seconds: u64) -> DismountHarness {
        dismount_harness_with_root(drive_idle_unload_seconds, crate::tests::TypedRoot::open())
    }

    /// Keep a caller-provisioned typed root alive for the dismount actors.
    fn dismount_harness_with_root(
        drive_idle_unload_seconds: u64,
        typed: crate::tests::TypedRoot,
    ) -> DismountHarness {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let mut state = typed.api_state();
        state.checkpoint_journal_dir = Arc::new(typed.paths().journal_dir.join("tapes"));
        state.default_library_serial = Some(Arc::new("LIB001".to_string()));
        state.drive_idle_unload_seconds = drive_idle_unload_seconds;
        let mut loaded = drive_bay(0x0101, true, Some("OLD001L9"));
        loaded.source_slot = Some(0x0401);
        let library = test_library(vec![loaded], vec![empty_slot(0x0401)]);
        state.library_snapshot = Some(Arc::new(std::sync::RwLock::new(Arc::new(
            crate::live_status::LibrarySnapshot {
                report: remanence_library::DiscoveryReport {
                    unattached_drives: Vec::new(),
                    complete: true,
                    incomplete_evidence: Vec::new(),
                    libraries: vec![library],
                    warnings: Vec::new(),
                },
                captured_at: time::OffsetDateTime::UNIX_EPOCH,
            },
        ))));
        let (drive_tx, drive_rx) = tokio::sync::mpsc::channel(1);
        let (changer_tx, changer_rx) = tokio::sync::mpsc::channel(1);
        let lifecycle = crate::drive_pool::DrivePoolLifecycle::default();
        let key = crate::drive_pool::DriveKey::new("LIB001", 0x0101);
        let pool = crate::write_owner::DrivePool::new_with_lifecycle(
            std::collections::HashMap::from([("LIB001".into(), changer_tx)]),
            std::collections::HashMap::from([(key.clone(), drive_tx)]),
            Arc::new(std::collections::HashMap::from([(
                key,
                AtomicBool::new(false),
            )])),
            lifecycle.clone(),
        );
        state.drive_pool = Some(pool.clone());
        DismountHarness {
            _typed: typed,
            lifecycle,
            state,
            pool,
            seated: crate::write_owner::SeatedCartridge {
                bay: 0x0101,
                library_serial: "LIB001".to_string(),
                barcode: Some("OLD001L9".to_string()),
                home_slot: 0x0401,
                tape_uuid: None,
                prior_session_id: None,
            },
            drive_rx,
            changer_rx,
        }
    }

    /// Startup registration and already-armed idle timers leave fenced cartridges alone.
    #[tokio::test]
    async fn fenced_startup_and_idle_timer_do_not_dispatch() {
        let mut harness = dismount_harness(1);
        let fence = {
            let mut index = harness.state.catalog.write_handle();
            if let Some(pool) = &harness.state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        }
        .record_tape_io_fence_at_endpoint(
            remanence_state::TapeIoFenceInput {
                tape_uuid: [0; 16],
                barcode: harness.seated.barcode.clone(),
                reason: "transfer_error".into(),
                evidence_json: None,
            },
            Some(&harness.seated.drive_key()),
        )
        .unwrap();
        register_startup_seated_cartridges(
            &harness.state,
            &harness.state.current_library_snapshot().unwrap().report,
        );
        assert!(harness
            .pool
            .parked_at(&harness.seated.drive_key())
            .is_none());
        let parked = harness.pool.park_cartridge(harness.seated.clone());
        schedule_idle_dismount(harness.state.clone(), parked);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(harness.drive_rx.try_recv().is_err());
        assert!(harness.changer_rx.try_recv().is_err());
        assert_eq!(
            harness
                .state
                .index()
                .unwrap()
                .list_active_tape_io_fences()
                .unwrap()[0]
                .quarantine_id,
            fence.quarantine_id
        );
        harness.state.begin_shutdown();
    }

    async fn reply_to_dismount_commands(
        mut drive_rx: tokio::sync::mpsc::Receiver<crate::write_owner::DriveCommand>,
        mut changer_rx: tokio::sync::mpsc::Receiver<crate::write_owner::ChangerCommand>,
    ) {
        let crate::write_owner::DriveCommand::Unload { reply, .. } =
            drive_rx.recv().await.expect("unload command")
        else {
            panic!("dismount must issue drive unload first");
        };
        reply
            .send(Ok(Duration::from_millis(7).into()))
            .expect("unload reply receiver");
        let crate::write_owner::ChangerCommand::Move {
            src, dst, reply, ..
        } = changer_rx.recv().await.expect("move-home command")
        else {
            panic!("dismount must use the changer move command");
        };
        assert_eq!((src, dst), (0x0101, 0x0401));
        reply.send(Ok(())).expect("move reply receiver");
    }

    /// A client can reuse the ready fenced bay while finalize mounts a slot tape in another bay.
    #[tokio::test]
    async fn finalize_waits_for_another_drive_fence_then_uses_free_bay() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        const BLOCK_SIZE: u32 = 256 * 1024;
        let tape_uuid = [0xA5; 16];
        let pool_id = "async-finalize";
        let pool_config = TapePoolConfig {
            scheme: None,
            id: pool_id.to_string(),
            display_name: None,
            copy_class: None,
            content_class: None,
            selection_policy: PoolSelectionPolicyName::CompleteOrFill,
            watermark_low: 0.92,
            watermark_high: 0.97,
            capacity_cap_bytes: None,
            block_size_bytes: u64::from(BLOCK_SIZE),
            min_object_size_bytes: 0,
        };
        let (_typed, root_handle, _config) =
            pooled_manual_finalize_root(tape_uuid, "ASY001L9", pool_config.clone());
        let checkpoint_dir = root_handle.paths().journal_dir.join("tapes");
        root_handle
            .write_handle()
            .project_checkpoint_record(&manual_finalize_checkpoint(tape_uuid, BLOCK_SIZE))
            .expect("project checkpoint");
        let mut state =
            ApiState::new_with_pool_configs(root_handle.projection_client(), [pool_config]);
        state.checkpoint_journal_dir = Arc::new(checkpoint_dir.clone());
        state.default_library_serial = Some(Arc::new("LIB001".to_string()));
        let mut loaded = drive_bay(0x0101, false, None);
        loaded.source_slot = None;
        state.library_snapshot = Some(Arc::new(std::sync::RwLock::new(Arc::new(
            crate::live_status::LibrarySnapshot {
                report: remanence_library::DiscoveryReport {
                    unattached_drives: Vec::new(),
                    complete: true,
                    incomplete_evidence: Vec::new(),
                    libraries: vec![test_library(
                        vec![drive_bay(0x0100, true, Some("OTHERL9")), loaded],
                        vec![slot(0x0401, "ASY001L9")],
                    )],
                    warnings: Vec::new(),
                },
                captured_at: time::OffsetDateTime::UNIX_EPOCH,
            },
        ))));
        let (drive_tx, mut drive_rx) = tokio::sync::mpsc::channel(2);
        let (changer_tx, mut changer_rx) = tokio::sync::mpsc::channel(1);
        let (foreign_tx, _foreign_rx) = tokio::sync::mpsc::channel(1);
        let pool = crate::write_owner::DrivePool::new(
            changer_tx,
            std::collections::HashMap::from([(0x0100, foreign_tx), (0x0101, drive_tx)]),
            Arc::new(std::collections::HashMap::from([
                (0x0100, AtomicBool::new(false)),
                (0x0101, AtomicBool::new(false)),
            ])),
        );
        state.drive_pool = Some(pool.clone());
        let admission = ManualFinalizeTapeAdmission {
            candidate_operation_id: Uuid::from_u128(0xA503),
            actor: remanence_state::AuditActor::User("async@example.invalid".to_string()),
            actor_fingerprint: "sha256:async-finalize".to_string(),
            idempotency_key: Uuid::from_u128(0xA504),
            request_fingerprint: [0xA5; 32],
            tape_uuid,
            expected_pool_id: Some(pool_id.to_string()),
            reason: "ship accepted tape".to_string(),
        };

        state.drive_idle_unload_seconds = 0;
        let readiness_id = start_readiness_owner(&state);
        observe_readiness_drive(&state, 0x0100);
        {
            let mut index = state.catalog.write_handle();
            if let Some(pool) = &state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        }
        .record_media_readiness_operation(remanence_state::MediaReadinessOperationInput {
            operation_id: readiness_id,
            run_id: None,
            endpoint: remanence_state::DriveKey::new("LIB001", 0x100),
            changer_sg: None,
            drive_sg: None,
            drive_serial: Some("DRV0100".into()),
            barcode: Some("OTHERL9".into()),
            source_slot: None,
            media_generation: Some(9),
            media_family: Some(remanence_state::LtoGen::Lto9),
            phase: "session_open_short_probe".into(),
            state: "becoming_ready".into(),
            dirty_scope: Some("drive+tape".into()),
            deadline_at_utc: None,
            evidence_path: None,
        })
        .unwrap();
        let key = remanence_state::DriveKey::new("LIB001", 0x100);
        let readiness_reservation = pool.reserve_drive(&key).unwrap();
        pool.set_holder(&key, None, "media_readiness_wait", readiness_id);
        let result = manual_finalize_tape(&state, admission.clone())
            .await
            .unwrap();
        let crate::write_owner::ManualFinalizeTapeResult::Accepted(accepted) = result else {
            panic!("accept")
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while !state
                .operations
                .latest(&accepted.operation_id)
                .is_some_and(|s| {
                    s.progress.get("readiness_operation_id") == Some(&readiness_id.to_string())
                })
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // This bay has only a command channel, not a model transport. Match
        // closed_retry_tests::u7_ready's issued-success completion evidence.
        let mut ready = crate::startup_media_readiness::startup_media_readiness_probe_transition(
            readiness_id,
            &remanence_library::MediaReadiness::new(remanence_library::MediaReadinessKind::Ready),
        );
        ready.completion_evidence =
            Some((&remanence_library::outcome::CompletionEvidence::success()).into());
        {
            let mut index = state.catalog.write_handle();
            if let Some(pool) = &state.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        }
        .record_media_readiness_transition(ready)
        .unwrap();
        drop(readiness_reservation);
        let _client = pool.reserve_drive(&key).unwrap();
        pool.set_holder(&key, None, "read_session", Uuid::new_v4());
        let command = tokio::time::timeout(Duration::from_secs(2), changer_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let crate::write_owner::ChangerCommand::Move {
            src, dst, reply, ..
        } = command
        else {
            panic!("move")
        };
        assert_eq!((src, dst), (0x401, 0x101));
        reply.send(Ok(())).unwrap();
        let command = tokio::time::timeout(Duration::from_secs(1), drive_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let crate::write_owner::DriveCommand::FinalizeTape {
            request,
            needs_drive_load,
            reply,
            ..
        } = command
        else {
            panic!("finalize")
        };
        assert!(needs_drive_load);
        assert_eq!(request.candidate_operation_id, accepted.operation_id);
        let operation_id = accepted.operation_id;
        reply.send(Ok(accepted)).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while state.operations.latest(&operation_id).unwrap().state
                != pb::OperationState::Succeeded as i32
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    fn test_library(drive_bays: Vec<DriveBay>, slots: Vec<Slot>) -> Library {
        Library {
            serial: "LIB001".to_string(),
            changer_sg: PathBuf::from("/dev/sg0"),
            changer_sysfs: PathBuf::from("/sys/test"),
            changer_inquiry: Inquiry {
                device_type: DeviceType::MediumChanger,
                peripheral_qualifier: 0,
                removable: true,
                version: 7,
                response_data_format: 2,
                additional_length: 31,
                vendor: *b"HPE     ",
                product: *b"MSL3040         ",
                revision: *b"6.40",
            },
            chassis_designator: None,
            layout: ElementLayout {
                robot_address: 0,
                drive_start: 0x0101,
                drive_count: drive_bays.len() as u16,
                slot_start: 0x0401,
                slot_count: slots.len() as u16,
                ie_start: 0x0010,
                ie_count: 0,
            },
            drive_bays,
            slots,
            ie_ports: Vec::<IePort>::new(),
        }
    }

    fn drive_bay(element_address: u16, loaded: bool, loaded_tape: Option<&str>) -> DriveBay {
        DriveBay {
            element_address,
            accessible: true,
            exception: None,
            installed: Some(InstalledDrive {
                serial: format!("DRV{element_address:04x}"),
                identity_source: IdentitySource::DvcidInline,
                vendor: Some("HPE".to_string()),
                product: Some("Ultrium 9-SCSI".to_string()),
                revision: Some("R1.0".to_string()),
                sg_path: Some(PathBuf::from(format!("/dev/sg{element_address}"))),
                sysfs_path: None,
            }),
            loaded,
            loaded_tape: loaded_tape.map(str::to_string),
            source_slot: Some(0x0401),
        }
    }

    fn slot(element_address: u16, cartridge: &str) -> Slot {
        Slot {
            element_address,
            accessible: true,
            exception: None,
            full: true,
            cartridge: Some(cartridge.to_string()),
        }
    }

    fn empty_slot(element_address: u16) -> Slot {
        Slot {
            element_address,
            accessible: true,
            exception: None,
            full: false,
            cartridge: None,
        }
    }
    mod closed_retry_tests;
    mod finalization_publication_tests;
}

#[cfg(test)]
mod typed_attempt_tests {
    use super::*;

    /// The real attempt publisher uses the accepted source identity. Closing an
    /// attempt cannot reopen its operation or fall through to a legacy writer.
    #[test]
    fn typed_manual_attempts_and_deferred_audit_guard_preserve_namespace() {
        use remanence_state::library_log as lib;
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                r#"[daemon]
state_dir="{0}/state"
default_idle_timeout_seconds=1800
[journal]
dir="{0}/native"
require_trusted_volume=false
[audit]
dir="{0}/library"
[index]
sqlite_path="{0}/catalog.sqlite"
[cache]
tape_catalog_dir="{0}/cache"
"#,
                root.path().display()
            ),
        )
        .unwrap();
        let mut owner = remanence_state::StateHandle::open_from_config_file(&config).unwrap();
        let tape = [0x71; 16];
        owner
            .provision_tape(remanence_state::ProvisionTapeInput {
                tape_uuid: tape,
                voltag: "ATT001L9".into(),
                block_size: 4096,
                parity: remanence_parity::ParityConfig::None,
                force: false,
            })
            .unwrap();
        let runtime = owner.library_runtime();
        let key = Uuid::new_v4();
        let operation = runtime
            .begin_manual_finalization(
                lib::Accepted {
                    actor_fingerprint: "operator".into(),
                    idempotency_key: Some(*key.as_bytes()),
                    request_fingerprint: [0x72; 32],
                    subject: Some(Uuid::from_bytes(tape).to_string().as_str().into()),
                },
                lib::AuditActor::User("operator".into()),
            )
            .unwrap();
        let request = crate::write_owner::ManualFinalizeTapeActorRequest {
            candidate_operation_id: Uuid::from_bytes(operation),
            actor: lib::AuditActor::User("operator".into()),
            actor_fingerprint: "operator".into(),
            idempotency_key: key,
            request_fingerprint: [0x72; 32],
            tape_uuid: tape,
            expected_pool_id: None,
            assignment_generation: 1,
            reason: "close".into(),
            block_size: 4096,
            parity_config: remanence_parity::ParityConfig::None,
            pool_config: None,
        };
        let api = ApiState::new(owner.projection_client());
        publish_finalize_attempt(&api, &request).unwrap();
        record_finalize_attempt(
            &api,
            &request,
            lib::OperationEvent::Failed(lib::Failed {
                retry: None,
                refusal_code: None,
                summary: "actual attempt failed".into(),
            }),
            Some("actual attempt failed"),
        )
        .unwrap();
        let paths = owner.paths().clone();
        let uuid = runtime.manifest().library_uuid();
        let files = || {
            std::fs::read_dir(&paths.audit_dir)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    (e.file_name(), std::fs::read(e.path()).unwrap())
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = files();
        assert!(
            publish_finalize_attempt(&api, &request).is_err(),
            "closed failure must not admit physical continuation"
        );
        let mut index = owner.write_handle();
        assert!(crate::audit_projection::append_operation_audit(
            &mut index,
            &paths.audit_dir,
            true,
            &Arc::new(std::sync::Mutex::new(())),
            crate::audit_projection::OperationAuditInput {
                actor: lib::AuditActor::System,
                operation_id: Uuid::new_v4(),
                operation_kind: "tape_verification",
                event: remanence_state::AuditEvent::OperationStarted,
                subject_kind: "tape",
                subject_id: Some(Uuid::from_bytes(tape).to_string()),
                idempotency_key: None,
                detail: std::collections::BTreeMap::new(),
            }
        )
        .is_err());
        assert_eq!(
            files(),
            before,
            "deferred producer cannot add or alter namespace bytes"
        );
        drop(index);
        drop(api);
        drop(runtime);
        drop(owner);
        let view = lib::native_view::NativeTapeView::probe(
            &paths.journal_dir.join("tapes"),
            &paths.sqlite_path,
        )
        .unwrap();
        let mut events = Vec::new();
        lib::store::replay_observed(&paths.audit_dir, uuid, &view, &mut |record| {
            if let Some(value) = record.record().operation_recorded() {
                if value.operation == operation {
                    events.push(value.event.clone());
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(events.len(), 3);
        assert!(matches!(events[0], lib::OperationEvent::Accepted(_)));
        assert!(matches!(events[1], lib::OperationEvent::Started(_)));
        assert!(matches!(events[2], lib::OperationEvent::Failed(_)));
        let reopened = remanence_state::StateHandle::open_from_config_file(&config).unwrap();
        assert!(reopened
            .library_runtime()
            .record_operation_event(
                operation,
                lib::OperationKind::FinalizeTape,
                lib::OperationEvent::Started(lib::Unit),
                lib::AuditActor::System
            )
            .is_err());
    }

    /// The daemon's own admission wrappers (open session, close session, seated-cartridge
    /// dismount) hand the process's typed runtime to the endpoint check, so a bay whose LOAD is
    /// open refuses all three while another bay does not.
    #[test]
    fn daemon_admission_wrappers_refuse_the_endpoints_own_unresolved_motion() {
        use remanence_library::motion::{MotionAuthority, MotionCommand, MotionContext};
        const SERIAL: &str = "LIB-WRAP";
        let root = crate::tests::TypedRoot::open();
        let state = root.api_state();
        let runtime = root.catalog().library_runtime().expect("typed runtime");
        let mount = |bay| ActorMount {
            bay,
            barcode: None,
            source_slot: None,
            home_slot: None,
            needs_drive_load: false,
            library_serial: SERIAL.into(),
            drive_uuid: None,
            drive_serial: None,
        };
        let mounted = |bay| crate::write_owner::MountedSession {
            bay,
            library_serial: SERIAL.into(),
            barcode: None,
            home_slot: None,
            tape_uuid: [0x77; 16],
            drive_uuid: None,
        };
        let seated = |bay| crate::write_owner::SeatedCartridge {
            bay,
            library_serial: SERIAL.into(),
            barcode: None,
            home_slot: 0x400,
            tape_uuid: None,
            prior_session_id: None,
        };
        let all = |bay| {
            [
                ensure_actor_mount_media_readiness_admitted(&state, SERIAL, &mount(bay)),
                ensure_mounted_session_media_readiness_admitted(
                    &state,
                    "close session",
                    &mounted(bay),
                ),
                ensure_seated_cartridge_media_readiness_admitted(
                    &state,
                    &seated(bay),
                    DismountReason::Evicted,
                ),
            ]
        };
        for result in all(0x100) {
            result.unwrap();
        }
        MotionAuthority::intent(
            &runtime,
            &MotionCommand::Load(remanence_state::DriveKey::new(SERIAL, 0x100)),
            &MotionContext::default(),
        )
        .unwrap();
        for (result, action) in
            all(0x100)
                .into_iter()
                .zip(["open session", "close session", "evicted"])
        {
            let refused = result.unwrap_err();
            assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
            assert_eq!(
                refused.message(),
                format!("{action} blocked: a LOAD or UNLOAD on LIB-WRAP drive bay 0x0100 has not finished; retry when it has; if none is running, restart the daemon")
            );
        }
        for result in all(0x101) {
            result.unwrap();
        }
    }

    /// The pool-mode open (`resolve_actor_mount`) admits through the same funnel: a cartridge
    /// seated in a bay whose own LOAD is open is refused with the endpoint's unresolved-motion
    /// text, and the same open on a library with no such intent resolves a plan.
    #[test]
    fn resolve_actor_mount_refuses_a_seated_cartridge_on_an_unresolved_bay() {
        use remanence_chaos::model::{VirtualTape, VirtualWorld};
        use remanence_library::motion::{MotionAuthority, MotionCommand, MotionContext};
        const SERIAL: &str = "LIB-RESOLVE";
        const TAPE: [u8; 16] = [0x7a; 16];
        let root = crate::tests::TypedRoot::open_with_tapes(&[(TAPE, "RSLV01L9")]);
        let mut state = root.api_state();
        let mut world = VirtualWorld::single_drive(SERIAL, 0x100, "DRV-RESOLVE", 0x400, 1);
        world.put_tape_in_drive(0x100, "RSLV01L9", Some(0x400), VirtualTape::default());
        state.library_snapshot = Some(Arc::new(std::sync::RwLock::new(Arc::new(
            crate::LibrarySnapshot {
                report: remanence_library::DiscoveryReport {
                    libraries: vec![world.library_snapshot()],
                    unattached_drives: vec![],
                    complete: true,
                    incomplete_evidence: vec![],
                    warnings: vec![],
                },
                captured_at: time::OffsetDateTime::UNIX_EPOCH,
            },
        ))));
        resolve_actor_mount(&state, SERIAL, &TAPE, &HashSet::new()).unwrap();
        let runtime = root.catalog().library_runtime().expect("typed runtime");
        MotionAuthority::intent(
            &runtime,
            &MotionCommand::Load(remanence_state::DriveKey::new(SERIAL, 0x100)),
            &MotionContext::default(),
        )
        .unwrap();
        let refused = match resolve_actor_mount(&state, SERIAL, &TAPE, &HashSet::new()) {
            Err(refused) => refused,
            Ok(_) => panic!("the seated bay's own LOAD is open"),
        };
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            refused.message(),
            "open session blocked: a LOAD or UNLOAD on LIB-RESOLVE drive bay 0x0100 has not finished; retry when it has; if none is running, restart the daemon"
        );
    }
}
