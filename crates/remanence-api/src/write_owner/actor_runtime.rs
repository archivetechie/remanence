//! Drive/changer actor startup, command dispatch, health, and session audit.

#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[cfg(test)]
use ciborium::value::Value as CborValue;
use remanence_library::{ChangerHandle, DiscoveryReport, DriveHandle, StaticAllowlist};
use remanence_state::{
    AlarmRecord, AuditActor, CatalogIndex, CleaningConfig, DriveHealthSnapshotRecord, TapeIoConfig,
};
use tokio::sync::{mpsc, oneshot};
use tonic::Status;
use uuid::Uuid;

use super::actor_protocol::ReadResumeTarget;
use super::actor_protocol::{ChangerCommand, DriveCommand};
use super::read_session::handle_drive_open_read;
use super::readiness::{handle_drive_wait_ready_and_release, DriveReadinessPoll};
use super::reconcile::handle_reconcile;
use super::robotics::{
    clear_library_snapshot_persist_alarm, handle_robotics, observe_refreshed_library,
    publish_library_snapshot, record_library_observation_failure,
};
use super::terminal_finalize::handle_drive_finalize_tape;
use super::terminal_inventory::{handle_drive_tape_inventory, handle_drive_verify_tape_index};
use super::terminal_types::ManualFinalizeTapeMountRequest;
use super::write_session::handle_drive_open_write;
use super::{DriveKey, ExclusiveGuard, SelectedTape, WriteAdmissionCoordinator};
#[cfg(test)]
use crate::audit_projection::{
    alarm_audit_detail, append_and_project_audit, drive_health_audit_detail, ProjectedAuditInput,
};
use crate::pb;
use remanence_state::TapePoolConfig;

#[derive(Clone)]
pub(crate) struct WriteOwnerConfig {
    pub authority: super::terminal_types::TerminalAuthority,
    pub catalog: remanence_state::ProjectionClient,
    pub index_path: PathBuf,
    pub report: DiscoveryReport,
    pub policy: StaticAllowlist,
    pub reservations: Arc<HashMap<crate::drive_pool::DriveKey, AtomicBool>>,
    pub placement: super::ActorPlacement,
    pub snapshot_miss_alarm: u32,
    pub managed_library_serials: Arc<HashSet<String>>,
    pub cleaning: CleaningConfig,
    pub tape_io: TapeIoConfig,
    pub tape_pools: Vec<TapePoolConfig>,
    pub verification_route: remanence_parity::VerificationRoute,
    pub io_memory: Arc<crate::io_memory::IoMemoryReservation>,
    /// Cross-drive claims that make replay-key and canonical-UUID admission
    /// atomic through checkpoint projection.
    pub write_admissions: WriteAdmissionCoordinator,
    pub checkpoint_journal_dir: PathBuf,
    pub checkpoint_max_bytes: u64,
    pub checkpoint_max_objects: u64,
    pub checkpoint_max_age_seconds: u64,
    pub session_idle_seconds: u64,
    pub lifecycle: Option<crate::drive_pool::DrivePoolLifecycle>,
    /// How changer moves wait out a transient not-ready library (an open
    /// magazine or door). Every library handle the actors open carries it.
    pub changer_ready_wait: remanence_library::ChangerReadyWait,
    /// Durable calibration-control store for the wrap-map read-ordering lifecycle. The drive
    /// actors run the load harvest against it at session open when
    /// the open freshly mounted the cartridge.
    pub calibration_store: remanence_state::CalibrationControlStore,
}

impl WriteOwnerConfig {
    #[cfg(test)]
    pub(crate) fn fixture_audit(&self) -> &super::terminal_types::FixtureTerminalAudit {
        self.authority
            .historical_fixture()
            .expect("explicit historical fixture authority")
    }
    #[cfg(test)]
    pub(crate) fn fixture_audit_mut(&mut self) -> &mut super::terminal_types::FixtureTerminalAudit {
        match &mut self.authority {
            super::terminal_types::TerminalAuthority::HistoricalFixture(value) => value,
            _ => panic!("explicit historical fixture authority"),
        }
    }

    /// The configured changer wait, which also stops once `stop` is set.
    pub(crate) fn changer_ready_wait_for(
        &self,
        stop: Option<Arc<std::sync::atomic::AtomicBool>>,
        reason: &'static str,
    ) -> remanence_library::ChangerReadyWait {
        let wait = self.changer_ready_wait.clone();
        match stop {
            Some(flag) => wait.with_stop_signal(reason, flag),
            None => wait,
        }
    }

    /// Give a library handle the actors open for one operation the
    /// configured changer wait, stopped also by the operation's cancellation.
    pub(crate) fn configure_operation_library(
        &self,
        library: &mut remanence_library::LibraryHandle,
        handle: &crate::operations::OperationHandle,
    ) {
        if let Some(authority) = self.authority.runtime() {
            library.set_motion_authority(Arc::new(authority.clone()));
        }
        library.set_changer_ready_wait(
            self.changer_ready_wait_for(Some(handle.cancel_flag()), "operation cancelled"),
        );
    }
}

pub(crate) fn spawn_changer_actor(
    mut changer: ChangerHandle,
    cfg: WriteOwnerConfig,
) -> mpsc::Sender<ChangerCommand> {
    if let Some(authority) = cfg.authority.runtime() {
        changer.set_motion_authority(Arc::new(authority.clone()));
    }
    let (tx, rx) = mpsc::channel::<ChangerCommand>(16);
    let actor_name = format!("rem-changer-actor-{}", cfg.library().serial);
    std::thread::Builder::new()
        .name(actor_name)
        .spawn(move || changer_loop(&mut changer, cfg, rx))
        .expect("spawn changer actor thread");
    tx
}

/// Request reconciliation without blocking a transport owner or retaining the actor channel.
pub(crate) fn motion_reconcile_notifier(
    senders: &HashMap<String, mpsc::Sender<ChangerCommand>>,
) -> impl Fn(&str) + Send + Sync + 'static {
    let senders: HashMap<_, _> = senders
        .iter()
        .map(|(serial, sender)| {
            (
                serial.clone(),
                (sender.downgrade(), Arc::new(AtomicBool::new(false))),
            )
        })
        .collect();
    move |serial| {
        let Some((sender, pending)) = senders.get(serial) else {
            return;
        };
        if pending.load(Ordering::SeqCst) {
            tracing::debug!(
                library_serial = serial,
                "motion reconciliation already queued"
            );
            return;
        }
        let Some(sender) = sender.upgrade() else {
            tracing::debug!(
                library_serial = serial,
                "motion reconciliation actor unavailable"
            );
            return;
        };
        let permit = match sender.try_reserve() {
            Ok(permit) => permit,
            Err(error) => {
                tracing::debug!(library_serial = serial, %error, "motion reconciliation request skipped");
                return;
            }
        };
        if !pending.swap(true, Ordering::SeqCst) {
            permit.send(ChangerCommand::ReconcileMotion {
                pending: pending.clone(),
            });
        } else {
            drop(permit);
            tracing::debug!(
                library_serial = serial,
                "motion reconciliation request coalesced"
            );
        }
        drop(sender);
    }
}

#[cfg(test)]
/// Route only to the named actor, and allow shutdown with the notifier still alive.
#[test]
fn mr_b_notifier_routes_without_retaining_sender() {
    let (tx, mut rx) = mpsc::channel(1);
    let senders = HashMap::from([("L".to_string(), tx)]);
    let notify = motion_reconcile_notifier(&senders);
    notify("M");
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    notify("L");
    // A queued request must return immediately to a caller holding a transport.
    notify("L");
    let Ok(ChangerCommand::ReconcileMotion { pending }) = rx.try_recv() else {
        panic!("one reconciliation request");
    };
    pending.store(false, Ordering::SeqCst);
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    drop(senders);
    notify("L");
    assert!(rx.blocking_recv().is_none());
}

#[cfg(test)]
/// Coalesce queued reads, re-arm before handling, and preserve a wake-up on a full queue.
#[test]
fn mr_b_fr1_notifier_coalesces_and_retries_after_full_queue() {
    let (tx, mut rx) = mpsc::channel::<ChangerCommand>(16);
    let senders = HashMap::from([("L".to_string(), tx.clone())]);
    let notify = motion_reconcile_notifier(&senders);
    for _ in 0..20 {
        notify("L");
    }
    assert_eq!(tx.capacity(), 15, "exactly one re-check is queued");
    let Ok(ChangerCommand::ReconcileMotion { pending }) = rx.try_recv() else {
        panic!("one reconciliation request");
    };
    assert!(pending.load(Ordering::SeqCst));
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    pending.store(false, Ordering::SeqCst);
    notify("L");
    assert_eq!(tx.capacity(), 15);
    let Ok(ChangerCommand::ReconcileMotion { pending: next }) = rx.try_recv() else {
        panic!("re-armed reconciliation request");
    };
    assert!(Arc::ptr_eq(&pending, &next));
    next.store(false, Ordering::SeqCst);
    assert_eq!(tx.capacity(), 16);
    assert!(!pending.load(Ordering::SeqCst));
    for _ in 0..16 {
        assert!(tx
            .try_send(ChangerCommand::ReconcileMotion {
                pending: Arc::new(AtomicBool::new(false)),
            })
            .is_ok());
    }
    notify("L");
    assert_eq!(tx.capacity(), 0);
    assert!(
        !pending.load(Ordering::SeqCst),
        "a full queue leaves the flag clear"
    );
    assert!(rx.try_recv().is_ok());
    notify("L");
    assert_eq!(tx.capacity(), 0);
    let mut queued = 0;
    let mut flagged = 0;
    while let Ok(ChangerCommand::ReconcileMotion { pending }) = rx.try_recv() {
        queued += 1;
        flagged += usize::from(pending.load(Ordering::SeqCst));
    }
    assert_eq!(queued, 16);
    assert_eq!(
        flagged, 1,
        "the notifier retries after a slot becomes available"
    );
}

pub(crate) fn spawn_drive_actor(
    bay: u16,
    mut drive: DriveHandle,
    cfg: WriteOwnerConfig,
) -> mpsc::Sender<DriveCommand> {
    if let Some(authority) = cfg.authority.runtime() {
        drive.set_motion_authority(Arc::new(authority.clone()));
    }
    let (tx, rx) = mpsc::channel::<DriveCommand>(16);
    let actor_tx = tx.clone();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let actor_name = format!("rem-drive-actor-{}-{bay:04x}", cfg.library().serial);
    std::thread::Builder::new()
        .name(actor_name)
        .spawn(move || {
            tracing::dispatcher::with_default(&dispatch, || {
                drive_loop(bay, &mut drive, cfg, actor_tx, rx)
            })
        })
        .expect("spawn drive actor thread");
    tx
}

/// Own the physical mount until all actor-local leases and accumulators are gone.
pub(crate) fn spawn_mounted_actor(
    mut mounted: crate::MountedTape,
    cfg: WriteOwnerConfig,
) -> std::io::Result<(mpsc::Sender<DriveCommand>, std::thread::JoinHandle<()>)> {
    if let Some(authority) = cfg.authority.runtime() {
        mounted
            .drive
            .set_motion_authority(Arc::new(authority.clone()));
    }
    let (tx, rx) = mpsc::channel(16);
    let actor_tx = tx.clone();
    let audit_error = cfg.mounted().expect("mounted config").audit_error.clone();
    let name = format!("rem-mounted-{}", cfg.endpoint(0).encode());
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let thread = std::thread::Builder::new().name(name).spawn(move || {
        // Zero is only a dispatch ordinal for the legacy loop. Physical coordinates
        // always come from ActorPlacement; standalone sessions publish no bay.
        let finish = tracing::dispatcher::with_default(&dispatch, || {
            drive_loop(0, &mut mounted.drive, cfg, actor_tx, rx)
        });
        let cleanup = mounted
            .finish()
            .map_err(|e| Status::unavailable(e.to_string()));
        if let Some(finish) = finish {
            let audit = audit_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map_or(Ok(()), |e| {
                    Err(Status::internal(format!("drive audit failed: {e}")))
                });
            let _ = finish.reply.send(finish.result.and(cleanup).and(audit));
        }
    })?;
    Ok((tx, thread))
}

pub(super) fn changer_loop(
    changer: &mut ChangerHandle,
    cfg: WriteOwnerConfig,
    mut rx: mpsc::Receiver<ChangerCommand>,
) {
    let mut index = match Ok::<_, remanence_state::StateError>(cfg.catalog.write_handle()) {
        Ok(index) => index,
        Err(err) => {
            drain_failed_changer_commands(
                rx,
                format!("open catalog index: {err}"),
                cfg.reservations.clone(),
                cfg.library().serial.clone(),
            );
            return;
        }
    };
    if let Some(lifecycle) = &cfg.lifecycle {
        index.set_readiness_observer(lifecycle.readiness_wake.clone());
    }
    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            ChangerCommand::ReconcileMotion { pending } => {
                pending.store(false, Ordering::SeqCst);
                if cfg
                    .lifecycle
                    .as_ref()
                    .is_some_and(|lifecycle| lifecycle.shutting_down.load(Ordering::SeqCst))
                {
                    tracing::debug!(library_serial = %cfg.library().serial, "motion reconciliation skipped during shutdown");
                    continue;
                }
                let _ = reconcile_actor_motion(&mut index, &cfg, changer);
            }
            ChangerCommand::Move {
                src,
                dst,
                reply,
                recovery_guard,
                dismount_guard,
                after_unload,
                caller_gone,
            } => {
                changer.set_ready_wait(if after_unload {
                    cfg.changer_ready_wait.clone().without_stop_signals()
                } else {
                    cfg.changer_ready_wait_for(caller_gone, "caller gone")
                });
                let admission = reconcile_actor_motion(&mut index, &cfg, changer);
                let admitted = admission.is_ok();
                let result = admission
                    .map_err(|err| {
                        Status::failed_precondition(format!("reconcile library motion: {err}"))
                    })
                    .and_then(|_| {
                        super::robotics::admit_fenced_elements(
                            &index,
                            changer.library(),
                            &[src, dst],
                        )
                        .and_then(|()| {
                            let mut motion = crate::drive_pool::MotionAdmission::new(
                                cfg.lifecycle.clone(),
                                cfg.endpoint(dst),
                            );
                            changer
                                .move_medium_with_admission(src, dst, &cfg.policy, &mut || {
                                    if after_unload {
                                        Ok(())
                                    } else {
                                        motion.admit()
                                    }
                                })
                                .map_err(|err| {
                                    motion.refusal.take().unwrap_or_else(|| {
                                        Status::failed_precondition(format!("move medium: {err}"))
                                    })
                                })
                        })
                    });
                changer.set_ready_wait(cfg.changer_ready_wait.clone());
                if admitted {
                    match reconcile_actor_motion(&mut index, &cfg, changer) {
                        Ok(false) => {
                            match observe_refreshed_library(&mut index, &cfg, changer.library()) {
                                Ok(()) => clear_library_snapshot_persist_alarm(
                                    &mut index,
                                    &cfg,
                                    changer.library().serial.as_str(),
                                ),
                                Err(err) => record_library_observation_failure(
                                    &mut index,
                                    &cfg,
                                    changer.library(),
                                    err.message(),
                                ),
                            }
                            publish_library_snapshot(
                                &cfg.library().snapshot,
                                changer.library().clone(),
                            );
                        }
                        Ok(true) => {}
                        Err(err) => record_library_observation_failure(
                            &mut index,
                            &cfg,
                            changer.library(),
                            &err,
                        ),
                    }
                }
                drop(recovery_guard);
                drop(dismount_guard);
                let _ = reply.send(result);
            }
            ChangerCommand::Reconcile { tape_uuid, handle } => {
                let _exclusive_guard = ExclusiveGuard::from_reserved_library(
                    cfg.reservations.clone(),
                    cfg.library().serial.clone(),
                );
                handle_reconcile(&mut index, &cfg, tape_uuid, handle);
                refresh_actor_changer(changer, &cfg);
            }
            ChangerCommand::Robotics {
                library_serial,
                action,
                handle,
            } => {
                let _exclusive_guard = ExclusiveGuard::from_reserved_library(
                    cfg.reservations.clone(),
                    cfg.library().serial.clone(),
                );
                if let Err(err) = reconcile_actor_motion(&mut index, &cfg, changer) {
                    let outcome = super::robotics::RoboticsOutcome::Failed {
                        message: format!("reconcile library motion: {err}"),
                        phase: "admission",
                    };
                    drop(_exclusive_guard);
                    outcome.publish(&mut index, &cfg, &handle, &library_serial);
                    handle.wake_readiness();
                    continue;
                }
                let outcome = handle_robotics(&mut index, &cfg, &library_serial, action, &handle);
                finish_robotics_and_release(
                    &mut index,
                    &cfg,
                    changer,
                    &library_serial,
                    &handle,
                    outcome,
                    _exclusive_guard,
                );
            }
        }
    }
}

/// Publish only the fresh inventory accepted by the single motion reconciliation funnel.
fn reconcile_actor_motion(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    changer: &mut ChangerHandle,
) -> Result<bool, String> {
    match changer.reconcile_unowned_motion() {
        Ok(true) => {
            match observe_refreshed_library(index, cfg, changer.library()) {
                Ok(()) => clear_library_snapshot_persist_alarm(
                    index,
                    cfg,
                    changer.library().serial.as_str(),
                ),
                Err(err) => {
                    record_library_observation_failure(index, cfg, changer.library(), err.message())
                }
            }
            publish_library_snapshot(&cfg.library().snapshot, changer.library().clone());
            Ok(true)
        }
        Ok(false) => Ok(false),
        Err(err) => {
            tracing::warn!(library_serial = %cfg.library().serial, error = %err, "reconcile library motion failed");
            Err(err)
        }
    }
}

/// A terminal watcher can retry only after refreshed inventory and released ownership.
pub(super) fn finish_robotics_and_release(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    changer: &mut ChangerHandle,
    library_serial: &str,
    handle: &crate::operations::OperationHandle,
    outcome: super::robotics::RoboticsOutcome,
    guard: ExclusiveGuard,
) {
    if matches!(reconcile_actor_motion(index, cfg, changer), Ok(false)) {
        refresh_actor_changer(changer, cfg);
    }
    drop(guard);
    outcome.publish(index, cfg, handle, library_serial);
    handle.wake_readiness();
}

pub(super) fn refresh_actor_changer(changer: &mut ChangerHandle, cfg: &WriteOwnerConfig) {
    if changer.refresh().is_ok() {
        match Ok::<_, remanence_state::StateError>(cfg.catalog.write_handle()) {
            Ok(mut index) => {
                if let Err(err) = observe_refreshed_library(&mut index, cfg, changer.library()) {
                    tracing::warn!("failed to observe refreshed drive catalog: {err}");
                }
            }
            Err(err) => tracing::warn!("failed to open catalog for refreshed drive catalog: {err}"),
        }
        publish_library_snapshot(&cfg.library().snapshot, changer.library().clone());
    }
}

pub(super) fn drain_failed_changer_commands(
    mut rx: mpsc::Receiver<ChangerCommand>,
    message: String,
    reservations: Arc<HashMap<DriveKey, AtomicBool>>,
    library_serial: String,
) {
    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            ChangerCommand::ReconcileMotion { pending } => pending.store(false, Ordering::SeqCst),
            ChangerCommand::Move { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            ChangerCommand::Reconcile { handle, .. } | ChangerCommand::Robotics { handle, .. } => {
                crate::drive_pool::release_library_reservations(&reservations, &library_serial);
                handle.publish_failed(
                    message.as_str(),
                    &[("phase", "catalog"), ("state", "unknown")],
                );
            }
        }
    }
}

pub(crate) struct MountedFinish {
    pub reply: oneshot::Sender<Result<(), Status>>,
    pub result: Result<(), Status>,
}

pub(super) fn drive_loop(
    bay: u16,
    drive: &mut DriveHandle,
    mut cfg: WriteOwnerConfig,
    actor_tx: mpsc::Sender<DriveCommand>,
    mut rx: mpsc::Receiver<DriveCommand>,
) -> Option<MountedFinish> {
    // The mailbox must close when external owners and active sessions are gone.
    let weak_actor_tx = actor_tx.downgrade();
    drop(actor_tx);
    let actor_tx = weak_actor_tx;
    drive.set_command_deadline(cfg.lifecycle.as_ref().map(|l| l.shutdown_deadline.clone()));
    let mut index = match Ok::<_, remanence_state::StateError>(cfg.catalog.write_handle()) {
        Ok(index) => index,
        Err(err) => {
            drain_failed_drive_commands(rx, format!("open catalog index: {err}"));
            return None;
        }
    };
    if let Some(lifecycle) = &cfg.lifecycle {
        index.set_readiness_observer(lifecycle.readiness_wake.clone());
    }
    let mut snapshot_misses = 0u32;
    while let Some(cmd) = rx.blocking_recv() {
        // Maintenance stays owned through settlement; opens hand off to session ownership.
        let active = cfg
            .lifecycle
            .as_ref()
            .map(|l| l.actor_work.begin([0; 16], cfg.endpoint(bay)).0);

        match cmd {
            DriveCommand::OpenMountedWrite {
                host_only_recovery,
                pool_cfg,
                mut selected,
                reply,
            } => {
                let Some(actor_tx) = actor_tx.upgrade() else {
                    let _ = reply.send(Err(crate::drive_pool::DaemonShuttingDown::status()));
                    continue;
                };
                let Some(mounted) = cfg.mounted() else {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "mounted command on library actor",
                    )));
                    continue;
                };
                if selected.tape_uuid != mounted.tape_uuid {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "request differs from mounted tape",
                    )));
                    continue;
                }
                selected.standalone_endpoint = Some(mounted.endpoint.clone());
                match super::preflight_automatic_terminal_completion(
                    &mut index,
                    super::ManualFinalizePreflightConfig {
                        authority: super::terminal_types::TerminalAuthority::from(&cfg),
                        mounted_endpoint: Some(&mounted.endpoint),
                        checkpoint_journal_dir: &cfg.checkpoint_journal_dir,
                    },
                    &selected,
                    &pool_cfg,
                ) {
                    Ok(false) if !host_only_recovery => {}
                    Ok(completed) => {
                        let detail = if completed {
                            "terminal finalization completed during host-only open recovery; tape cannot accept Objects"
                        } else {
                            "terminal recovery authority changed; refusing Object admission without media access"
                        };
                        let _ = reply.send(Err(super::ActorFailure::attach(
                            Status::failed_precondition(detail),
                            crate::PoolWriteError::TerminalCloseRequired {
                                detail: detail.into(),
                            },
                        )));
                        continue;
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                }
                let before = drive.media_write_dispatch_count();
                let finish = handle_drive_open_write(
                    bay,
                    &mut index,
                    &cfg,
                    actor_tx.clone(),
                    &mut rx,
                    drive,
                    &mut snapshot_misses,
                    active,
                    OpenWriteActorRequest {
                        actor: mounted.actor.clone(),
                        pool_cfg,
                        selected,
                        target_kind:
                            pb::write_session::TargetKind::WriteSessionTargetKindPinnedTape,
                        needs_drive_load: false,
                        library_serial: match &mounted.endpoint {
                            remanence_library::DriveKey::Bay { library_serial, .. } => {
                                Some(library_serial.clone())
                            }
                            _ => None,
                        },
                        barcode: mounted.barcode.clone(),
                        source_slot: None,
                        drive_uuid: None,
                        drive_serial: match &mounted.endpoint {
                            remanence_library::DriveKey::Standalone { drive_serial } => {
                                Some(drive_serial.clone())
                            }
                            _ => None,
                        },
                        reply,
                    },
                );
                let audit = super::mounted_commands::settle_audit(&mut index, &cfg, drive, before);
                if let Some(mut finish) = finish {
                    finish.result = finish.result.and(audit);
                    rx.close();
                    drain_failed_drive_commands(rx, "mounted actor finished".into());
                    return Some(finish);
                }
                if let Err(error) = audit {
                    *cfg.mounted()
                        .expect("mounted session")
                        .audit_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(error.to_string());
                    tracing::error!(%error, "mounted session audit settlement failed");
                }
            }
            DriveCommand::FinishMountedInvocation { reply } => {
                if cfg.mounted().is_none() {
                    let _ = reply.send(Err(Status::failed_precondition(
                        "mounted command on library actor",
                    )));
                    continue;
                }
                let result = Ok(());
                rx.close();
                drain_failed_drive_commands(rx, "mounted actor finished".into());
                return Some(MountedFinish { reply, result });
            }
            DriveCommand::FinalizeMounted { request, reply } => {
                let result = super::mounted_commands::finalize(&mut index, &cfg, drive, request);
                let _ = reply.send(result);
            }
            DriveCommand::SupersedeMounted {
                request,
                phases,
                reply,
            } => {
                let result = super::mounted_commands::supersede(
                    &mut index, &mut cfg, drive, request, phases,
                );
                let _ = reply.send(result);
            }
            DriveCommand::WaitReady {
                operation_id,
                family,
                options,
                cartridge_in_drive,
                handle,
                reservation,
            } => handle_drive_wait_ready_and_release(
                &mut index,
                drive,
                DriveReadinessPoll {
                    bay,
                    operation_id,
                    family,
                    options,
                    cartridge_in_drive,
                    phase: "grpc_wait_ready",
                },
                &handle,
                Some(reservation),
            ),
            DriveCommand::OpenWrite {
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
            } => {
                let Some(actor_tx) = actor_tx.upgrade() else {
                    let _ = reply.send(Err(crate::drive_pool::DaemonShuttingDown::status()));
                    continue;
                };
                let _ = handle_drive_open_write(
                    bay,
                    &mut index,
                    &cfg,
                    actor_tx.clone(),
                    &mut rx,
                    drive,
                    &mut snapshot_misses,
                    active,
                    OpenWriteActorRequest {
                        actor,
                        pool_cfg,
                        selected,
                        target_kind,
                        needs_drive_load,
                        library_serial: Some(library_serial),
                        barcode,
                        source_slot,
                        drive_uuid,
                        drive_serial,
                        reply,
                    },
                );
            }
            DriveCommand::OpenRead {
                tape_uuid,
                needs_drive_load,
                library_serial,
                barcode,
                source_slot,
                drive_uuid,
                drive_serial,
                resume_target,
                daemon_epoch,
                reply,
            } => handle_drive_open_read(
                bay,
                &mut index,
                &cfg,
                &mut rx,
                drive,
                &mut snapshot_misses,
                active,
                OpenReadActorRequest {
                    tape_uuid,
                    needs_drive_load,
                    library_serial,
                    barcode,
                    source_slot,
                    drive_uuid,
                    drive_serial,
                    resume_target,
                    daemon_epoch,
                    reply,
                },
            ),
            DriveCommand::TapeInventory {
                tape_uuid,
                needs_drive_load,
                library_serial,
                barcode,
                source_slot,
                drive_serial,
                stream_tx,
                reply,
            } => {
                let result = handle_drive_tape_inventory(
                    bay,
                    &mut index,
                    &cfg,
                    drive,
                    tape_uuid,
                    needs_drive_load,
                    library_serial.as_str(),
                    barcode.as_deref(),
                    source_slot,
                    drive_serial.as_deref(),
                    &stream_tx,
                );
                if let Err(error) = &result {
                    let _ = stream_tx
                        .try_send(Err(Status::new(error.code(), error.message().to_string())));
                }
                let _ = reply.send(result);
            }
            DriveCommand::VerifyTapeIndex {
                handle,
                progress,
                tape_uuid,
                needs_drive_load,
                library_serial,
                barcode,
                source_slot,
                drive_serial,
                reply,
            } => {
                let result = handle_drive_verify_tape_index(
                    bay,
                    &mut index,
                    &cfg,
                    drive,
                    tape_uuid,
                    needs_drive_load,
                    library_serial.as_str(),
                    barcode.as_deref(),
                    source_slot,
                    drive_serial.as_deref(),
                    Some((&handle, progress)),
                );
                let _ = reply.send(result);
            }
            DriveCommand::CloseoutTape {
                permit,
                progress,
                tape_uuid,
                expected_pool,
                needs_drive_load,
                library_serial,
                barcode,
                source_slot,
                drive_serial,
                reply,
            } => {
                let result = super::closeout::handle(
                    &mut index,
                    &cfg,
                    drive,
                    super::closeout::CloseoutWork {
                        tape_uuid,
                        expected_pool: expected_pool.as_deref(),
                        progress: &progress,
                        permit,
                    },
                    |index, drive| {
                        super::readiness::session_open_short_probe_or_load(
                            index,
                            drive,
                            super::SessionOpenReadinessContext {
                                action: "closeout tape",
                                bay,
                                library_serial: &library_serial,
                                barcode: barcode.as_deref(),
                                source_slot,
                                drive_serial: drive_serial.as_deref(),
                                needs_drive_load,
                                load_continues_move: needs_drive_load,
                                lifecycle: cfg.lifecycle.as_ref(),
                            },
                        )
                    },
                );
                let _ = reply.send(result);
            }
            DriveCommand::SupersedeTail {
                request,
                actor,
                needs_drive_load,
                library_serial,
                barcode,
                source_slot,
                drive_serial,
                reply,
            } => {
                let result = (|| {
                    let tape_uuid = crate::catalog_conversion::decode_uuid_bytes(
                        &request.tape_uuid,
                        "tape_uuid",
                    )?;
                    if let Some(library) = cfg.authority.runtime() {
                        super::tail_recovery::refuse_incomplete(library, tape_uuid)?;
                        super::tail_recovery::refuse_damaged_filemark(library, tape_uuid)?;
                    }
                    super::readiness::session_open_short_probe_or_load_inner(
                        &mut index,
                        drive,
                        super::SessionOpenReadinessContext {
                            action: "supersede tape tail",
                            bay,
                            library_serial: &library_serial,
                            barcode: barcode.as_deref(),
                            source_slot,
                            drive_serial: drive_serial.as_deref(),
                            needs_drive_load,
                            load_continues_move: needs_drive_load,
                            lifecycle: cfg.lifecycle.as_ref(),
                        },
                        super::readiness::FenceAdmission::Recover(tape_uuid),
                    )?;
                    let tape = index
                        .get_tape(&tape_uuid)
                        .map_err(crate::status_from_state_error)?
                        .ok_or_else(|| Status::not_found("tape not found"))?;
                    let (size, _) = crate::pool_write::selected_tape_geometry(
                        &tape,
                        tape.pool_id.as_deref().unwrap_or("(unpooled)"),
                    )
                    .map_err(|e| Status::failed_precondition(e.to_string()))?;
                    super::write_session::prepare_drive_for_write(
                        drive,
                        &tape_uuid,
                        size,
                        Uuid::new_v4(),
                        super::write_session::WriteMediaPolicy::RewritableObject,
                    )?;
                    let generation = drive.identity_generation();
                    if needs_drive_load {
                        super::write_session::run_load_calibration_harvest(
                            &mut index,
                            drive,
                            &cfg,
                            &tape_uuid,
                            barcode.as_deref(),
                        );
                    }
                    let mut preview = None;
                    let result = crate::write_owner::supersede_mounted_tail(
                        &mut index,
                        &super::terminal_types::TerminalConfig::terminal_config(&cfg),
                        drive,
                        tape_uuid,
                        generation,
                        &Uuid::from_bytes(tape_uuid).to_string(),
                        actor,
                        request.confirm_supersede.is_some(),
                        Some(super::tail_recovery::RepairInput {
                            confirmation: request.repair.as_ref(),
                            _calibration_store: &cfg.calibration_store,
                            phases: None,
                        }),
                        |required, found, sequence| {
                            preview = Some(pb::SupersedeTailResponse {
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
                                Some(value)
                                    if value == required && request.expected_found == found =>
                                {
                                    Ok(())
                                }
                                _ => {
                                    Err("confirmation or physical tail differs from the preview"
                                        .into())
                                }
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
                        (
                            Ok(super::tail_recovery::SupersedeResult::Superseded(found)),
                            Some(mut response),
                        ) => {
                            response.found = found;
                            response.completed = true;
                            Ok(response)
                        }
                        (Err(_), Some(response)) if request.confirm_supersede.is_none() => {
                            Ok(response)
                        }
                        (Err(e), _) => Err(e),
                        _ => Err(Status::internal("supersede did not produce a preview")),
                    }
                })();
                let _ = reply.send(result);
            }
            DriveCommand::FinalizeTape {
                request,
                needs_drive_load,
                library_serial,
                barcode,
                source_slot,
                drive_uuid,
                drive_serial,
                reply,
            } => {
                let result = handle_drive_finalize_tape(
                    bay,
                    &mut index,
                    &cfg,
                    drive,
                    &mut snapshot_misses,
                    ManualFinalizeTapeMountRequest {
                        request,
                        needs_drive_load,
                        library_serial,
                        barcode,
                        source_slot,
                        drive_uuid,
                        drive_serial,
                    },
                );
                let _ = reply.send(result);
            }
            DriveCommand::PrepareRemoval { reply } => {
                let _ = reply.send(Ok(()));
            }
            DriveCommand::Unload {
                reply,
                continuation_return,
            } => {
                let result = unload_actor_drive_with_return(
                    drive,
                    std::path::Path::new(crate::mount_support::DEVICE_LOCK_ROOT),
                    cfg.lifecycle.as_ref(),
                    continuation_return,
                );
                if let Some(library) = drive.observed_library() {
                    let _ = observe_refreshed_library(&mut index, &cfg, &library);
                    publish_library_snapshot(&cfg.library().snapshot, library);
                }
                let _ = reply.send(result);
            }
            DriveCommand::PollHealth {
                ownership: _ownership,
                drive_uuid,
                trigger,
                session_id,
                tape_uuid,
                reply,
            } => {
                let result = collect_drive_health_snapshot(
                    &mut index,
                    &cfg,
                    drive,
                    DriveSnapshotRequest {
                        drive_uuid,
                        trigger,
                        session_id,
                        tape_uuid,
                    },
                );
                let _ = reply.send(result);
            }
            DriveCommand::Heartbeat {
                ownership: _ownership,
                reply,
            } => {
                let result = drive
                    .test_unit_ready()
                    .map(|_| ())
                    .map_err(|err| Status::unavailable(format!("drive heartbeat: {err}")));
                let _ = reply.send(result);
            }
            DriveCommand::AppendFinish {
                reply,
                source,
                session_id,
                ..
            } => {
                source.remove_completed_path();
                let sealed = cfg.lifecycle.as_ref().is_some_and(|l| {
                    l.ended_writes
                        .lock()
                        .unwrap()
                        .get(&session_id)
                        .is_some_and(|(_, sealed)| *sealed)
                });
                let error = if sealed {
                    super::SessionSealed.into()
                } else {
                    Status::failed_precondition("no active write session")
                };
                let _ = reply.send(Err(error));
            }
            DriveCommand::Checkpoint { reply, .. } => {
                if let Some(reply) = reply {
                    let _ = reply.send(Err(Status::not_found("no active write session")));
                }
            }
            DriveCommand::TimerIdleClose { .. } => {}
            DriveCommand::Get { reply, session_id } => {
                let ended = cfg.lifecycle.as_ref().and_then(|l| {
                    l.ended_writes
                        .lock()
                        .unwrap()
                        .get(&session_id)
                        .map(|(session, _)| session.clone())
                });
                let _ =
                    reply.send(ended.ok_or_else(|| Status::not_found("no active write session")));
            }
            DriveCommand::Close { reply, session_id }
            | DriveCommand::Abort {
                reply, session_id, ..
            }
            | DriveCommand::DisconnectWrite { reply, session_id } => {
                let ended = cfg.lifecycle.as_ref().and_then(|l| {
                    l.ended_writes
                        .lock()
                        .unwrap()
                        .get(&session_id)
                        .map(|(session, _)| session.clone())
                });
                let _ = reply.send(
                    ended
                        .map(|session| super::CloseWriteActorReply {
                            session,
                            diagnostics: Default::default(),
                        })
                        .ok_or_else(|| Status::not_found("no active write session")),
                );
            }
            DriveCommand::ReadFile { chunk_tx, .. }
            | DriveCommand::ReadObjectRange { chunk_tx, .. } => {
                chunk_tx
                    .set_shutdown_signal(cfg.lifecycle.as_ref().map(|l| l.shutting_down.clone()));
                let _ = chunk_tx.blocking_send(Err(Status::not_found("no active read session")));
            }
            DriveCommand::CloseRead { reply, .. } | DriveCommand::GetRead { reply, .. } => {
                let _ = reply.send(Err(Status::not_found("no active read session")));
            }
        }
    }
    None
}

pub(super) fn drain_failed_drive_commands(mut rx: mpsc::Receiver<DriveCommand>, message: String) {
    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            DriveCommand::FinishMountedInvocation { reply } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
                break;
            }
            DriveCommand::OpenMountedWrite { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::FinalizeMounted { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::SupersedeMounted { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::WaitReady {
                handle,
                reservation,
                ..
            } => {
                handle.publish_failed(
                    &message,
                    &[("phase", "drive_actor"), ("state", "dispatch_failed")],
                );
                drop(reservation);
                handle.wake_readiness();
            }
            DriveCommand::OpenWrite { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::OpenRead { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::TapeInventory { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::VerifyTapeIndex { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::CloseoutTape { reply, .. } => {
                let _ = reply.send(Err(Status::failed_precondition("drive is unavailable")));
            }
            DriveCommand::SupersedeTail { reply, .. } => {
                let _ = reply.send(Err(Status::unavailable("drive actor unavailable")));
            }
            DriveCommand::FinalizeTape { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::PrepareRemoval { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::Unload { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::PollHealth { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::Heartbeat { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::AppendFinish { reply, source, .. } => {
                source.remove_completed_path();
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::Checkpoint { reply, .. } => {
                if let Some(reply) = reply {
                    let _ = reply.send(Err(Status::internal(message.clone())));
                }
            }
            DriveCommand::TimerIdleClose { .. } => {}
            DriveCommand::Close { reply, .. }
            | DriveCommand::Abort { reply, .. }
            | DriveCommand::DisconnectWrite { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::Get { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::CloseRead { reply, .. } | DriveCommand::GetRead { reply, .. } => {
                let _ = reply.send(Err(Status::internal(message.clone())));
            }
            DriveCommand::ReadFile { chunk_tx, .. }
            | DriveCommand::ReadObjectRange { chunk_tx, .. } => {
                let _ = chunk_tx.blocking_send(Err(Status::internal(message.clone())));
            }
        }
    }
}

pub(super) struct OpenWriteActorRequest {
    pub(super) actor: remanence_state::AuditActor,
    pub(super) pool_cfg: TapePoolConfig,
    pub(super) selected: SelectedTape,
    pub(super) target_kind: pb::write_session::TargetKind,
    pub(super) needs_drive_load: bool,
    pub(super) library_serial: Option<String>,
    pub(super) barcode: Option<String>,
    pub(super) source_slot: Option<u16>,
    pub(super) drive_uuid: Option<Vec<u8>>,
    pub(super) drive_serial: Option<String>,
    pub(super) reply: oneshot::Sender<Result<pb::WriteSession, Status>>,
}

pub(super) struct OpenReadActorRequest {
    pub(super) tape_uuid: [u8; 16],
    pub(super) needs_drive_load: bool,
    pub(super) library_serial: String,
    pub(super) barcode: Option<String>,
    pub(super) source_slot: Option<u16>,
    pub(super) drive_uuid: Option<Vec<u8>>,
    pub(super) drive_serial: Option<String>,
    pub(super) resume_target: Option<ReadResumeTarget>,
    pub(super) daemon_epoch: u64,
    pub(super) reply: oneshot::Sender<Result<pb::ReadSession, Status>>,
}

/// Read-session producer facts, before persistence or projection.
pub(super) struct ReadSessionInput {
    pub session_id: Uuid,
    pub event: remanence_state::library_log::SessionEvent,
    pub tape_uuid: [u8; 16],
    pub endpoint: remanence_library::DriveKey,
    pub drive_uuid: Option<Vec<u8>>,
    pub drive_serial: Option<String>,
    pub reason: Option<String>,
}
pub(super) fn record_read_session(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    input: ReadSessionInput,
) -> Result<(), Status> {
    if let Some(runtime) = cfg.authority.runtime() {
        runtime
            .observe_session(
                *input.session_id.as_bytes(),
                remanence_state::library_log::SessionKind::Read,
                Some(&input.endpoint),
                Some(input.tape_uuid),
                input.event,
                input.reason,
                cfg.mounted()
                    .map_or(AuditActor::System, |mounted| mounted.actor.clone()),
                (
                    input
                        .drive_uuid
                        .as_deref()
                        .map(|id| {
                            <[u8; 16]>::try_from(id).map_err(|_| {
                                Status::failed_precondition("read session drive UUID is invalid")
                            })
                        })
                        .transpose()?,
                    input.drive_serial,
                ),
            )
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        return Ok(());
    }
    #[cfg(test)]
    {
        let (library_serial, drive_bay) = match &input.endpoint {
            remanence_library::DriveKey::Bay {
                library_serial,
                bay,
            } => (Some(library_serial.clone()), Some(*bay)),
            _ => (None, None),
        };
        record_session_event(
            index,
            cfg,
            SessionAuditInput {
                session_id: input.session_id,
                session_kind: "read",
                event: match input.event {
                    remanence_state::library_log::SessionEvent::Opened => AuditEvent::SessionOpened,
                    remanence_state::library_log::SessionEvent::Closed => AuditEvent::SessionClosed,
                    remanence_state::library_log::SessionEvent::Orphaned => {
                        AuditEvent::SessionOrphaned
                    }
                    remanence_state::library_log::SessionEvent::LostByRestart => {
                        AuditEvent::SessionLostByRestart
                    }
                },
                tape_uuid: Some(input.tape_uuid),
                library_serial,
                drive_bay,
                drive_uuid: input.drive_uuid,
                drive_serial: input.drive_serial,
                abort_reason: input.reason,
            },
        )
    }
    #[cfg(not(test))]
    {
        let _ = index;
        unreachable!("only typed authority exists in production")
    }
}

#[cfg(test)]
pub(super) struct SessionAuditInput {
    pub(super) session_id: Uuid,
    pub(super) session_kind: &'static str,
    pub(super) event: AuditEvent,
    pub(super) tape_uuid: Option<[u8; 16]>,
    pub(super) library_serial: Option<String>,
    pub(super) drive_bay: Option<u16>,
    pub(super) drive_uuid: Option<Vec<u8>>,
    pub(super) drive_serial: Option<String>,
    /// Only ever set for an aborted write session, and only when the caller
    /// supplied one.
    pub(super) abort_reason: Option<String>,
}

#[cfg(test)]
pub(super) fn record_session_event(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    mut input: SessionAuditInput,
) -> Result<(), Status> {
    let _guard = cfg
        .fixture_audit()
        .audit_append_lock
        .lock()
        .map_err(|_| Status::internal("session audit append lock poisoned"))?;
    std::fs::create_dir_all(cfg.fixture_audit().audit_dir.as_path()).map_err(|err| {
        Status::internal(format!(
            "create session audit directory {}: {err}",
            cfg.fixture_audit().audit_dir.display()
        ))
    })?;
    let mut detail = BTreeMap::new();
    if let Some(mounted) = cfg.mounted() {
        input.library_serial = None;
        input.drive_bay = None;
        input.drive_uuid = None;
        if let remanence_library::DriveKey::Bay {
            library_serial,
            bay,
        } = &mounted.endpoint
        {
            input.library_serial = Some(library_serial.clone());
            input.drive_bay = Some(*bay);
        }
        detail.insert(
            "endpoint_key".into(),
            CborValue::Text(mounted.endpoint.encode()),
        );
    }
    detail.insert(
        "session_kind".to_string(),
        CborValue::Text(input.session_kind.to_string()),
    );
    if let Some(tape_uuid) = input.tape_uuid {
        detail.insert(
            "tape_uuid".to_string(),
            CborValue::Bytes(tape_uuid.to_vec()),
        );
    }
    if let Some(library_serial) = input.library_serial {
        detail.insert(
            "library_serial".to_string(),
            CborValue::Text(library_serial),
        );
    }
    if let Some(drive_bay) = input.drive_bay {
        detail.insert(
            "drive_bay".to_string(),
            CborValue::Integer(u64::from(drive_bay).into()),
        );
    }
    if let Some(drive_uuid) = input.drive_uuid {
        detail.insert("drive_uuid".to_string(), CborValue::Bytes(drive_uuid));
    }
    if let Some(drive_serial) = input.drive_serial {
        detail.insert("drive_serial".to_string(), CborValue::Text(drive_serial));
    }
    if let Some(abort_reason) = input.abort_reason {
        detail.insert("abort_reason".to_string(), CborValue::Text(abort_reason));
    }
    let mut audit = FileAuditLog::open(
        cfg.fixture_audit().audit_dir.as_path(),
        cfg.fixture_audit().audit_fsync || cfg.mounted().is_some(),
    )
    .map_err(crate::status_from_state_error)?;
    let (_, record) = audit
        .append_and_return_record(AuditEventRecord {
            actor: cfg
                .mounted()
                .map_or(AuditActor::System, |m| m.actor.clone()),
            source_layer: SourceLayer::Layer5,
            operation_id: None,
            session_id: Some(input.session_id),
            idempotency_key: None,
            event: input.event,
            subject: AuditSubject {
                kind: input.session_kind.to_string(),
                id: Some(input.session_id.to_string()),
            },
            detail,
        })
        .map_err(crate::status_from_state_error)?;
    if let Some(mounted) = cfg.mounted() {
        *mounted
            .audit_session
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = if record.event == AuditEvent::SessionOpened {
            Some(input.session_id)
        } else {
            None
        };
    }
    index
        .project_audit_record(&record)
        .map_err(crate::status_from_state_error)
}

pub(super) struct DriveSnapshotRequest {
    drive_uuid: Vec<u8>,
    trigger: &'static str,
    session_id: Option<Uuid>,
    tape_uuid: Option<[u8; 16]>,
}

pub(super) fn collect_drive_health_snapshot(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    drive: &mut DriveHandle,
    request: DriveSnapshotRequest,
) -> Result<DriveHealthSnapshotRecord, Status> {
    let alerts = drive
        .read_tape_alerts()
        .map_err(|err| Status::unavailable(format!("read TapeAlert page: {err}")))?;
    let counters = drive
        .read_error_counters()
        .map_err(|err| Status::unavailable(format!("read error counter pages: {err}")))?;
    let tape_uuid_text = request
        .tape_uuid
        .map(|uuid| Uuid::from_bytes(uuid).to_string())
        .unwrap_or_default();
    let raw_pages = format!(
        "{{\"tape_uuid\":\"{}\",\"tape_alert\":true,\"write_error_counter\":true,\"read_error_counter\":true}}",
        tape_uuid_text
    );
    if let Some(runtime) = cfg.authority.runtime() {
        use remanence_state::library_log as lib;
        let trigger = match request.trigger {
            "session-close" => lib::HealthTrigger::SessionClose,
            "append-failure" => lib::HealthTrigger::AppendFailure,
            "read-failure" => lib::HealthTrigger::ReadFailure,
            "foreign-counter" => lib::HealthTrigger::ForeignCounter,
            "manual" => lib::HealthTrigger::Manual,
            other => {
                return Err(Status::failed_precondition(format!(
                    "unrepresentable health trigger {other}"
                )))
            }
        };
        let drive_uuid: [u8; 16] = request
            .drive_uuid
            .as_slice()
            .try_into()
            .map_err(|_| Status::invalid_argument("health drive UUID length"))?;
        let tape = request
            .tape_uuid
            .map(|uuid| {
                runtime
                    .tape_state(uuid)
                    .filter(|v| !v.retired)
                    .map(|v| v.tape)
                    .ok_or_else(|| Status::failed_precondition("health tape requires Reprovision"))
            })
            .transpose()?;
        let flags = alerts.active().iter().try_fold(0u64, |mask, flag| {
            if (1..=64).contains(flag) {
                Ok(mask | (1u64 << (*flag - 1)))
            } else {
                Err(Status::failed_precondition(
                    "TapeAlert flag outside typed mask",
                ))
            }
        })?;
        runtime
            .observe_drive_health(
                lib::DriveHealthObserved {
                    drive_uuid,
                    tape,
                    session_id: request.session_id.map(|v| *v.as_bytes()),
                    operation: None,
                    trigger,
                    tape_alert_flags: flags,
                    counters: lib::Counters {
                        write_corrected: counters.write_errors_corrected,
                        write_uncorrected: counters.write_errors_uncorrected,
                        read_corrected: counters.read_errors_corrected,
                        read_uncorrected: counters.read_errors_uncorrected,
                    },
                    raw_pages: Some(lib::Blob(raw_pages.into_bytes())),
                },
                AuditActor::System,
            )
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        let session = request.session_id.map(|v| v.to_string());
        return index
            .list_drive_health_snapshots(&request.drive_uuid)
            .map_err(crate::status_from_state_error)?
            .into_iter()
            .find(|v| v.session_id == session && v.trigger == request.trigger)
            .ok_or_else(|| Status::internal("typed health projection missing"));
    }
    #[cfg(test)]
    {
        let snapshot = index
            .record_drive_health_snapshot(DriveHealthSnapshotInput {
                drive_uuid: request.drive_uuid.clone(),
                trigger: request.trigger.to_string(),
                session_id: request.session_id.map(|uuid| uuid.to_string()),
                tape_alert_flags: Some(tape_alert_flags_json(alerts.active())),
                write_errors_corrected: counters.write_errors_corrected.and_then(u64_to_i64),
                write_errors_uncorrected: counters.write_errors_uncorrected.and_then(u64_to_i64),
                read_errors_corrected: counters.read_errors_corrected.and_then(u64_to_i64),
                read_errors_uncorrected: counters.read_errors_uncorrected.and_then(u64_to_i64),
                raw_pages: Some(raw_pages),
                at_utc: None,
            })
            .map_err(crate::status_from_state_error)?;
        if alerts.is_set(20) || alerts.is_set(21) {
            let due = if alerts.is_set(20) { "now" } else { "periodic" };
            index
                .observe_managed_drive_cleaning_due(&request.drive_uuid, due)
                .map_err(crate::status_from_state_error)?;
        }
        append_drive_health_evidence(index, cfg, &snapshot)?;
        Ok(snapshot)
    }
    #[cfg(not(test))]
    unreachable!("only typed authority exists in production")
}

/// Append the durable evidence twin for a just-committed health snapshot and
/// project that exact record through the same replay funnel used at rebuild.
#[cfg(test)]
pub(super) fn append_drive_health_evidence(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    snapshot: &DriveHealthSnapshotRecord,
) -> Result<(), Status> {
    let detail = drive_health_audit_detail(index, snapshot)?;
    append_and_project_audit(
        index,
        cfg.fixture_audit().audit_dir.as_path(),
        cfg.fixture_audit().audit_fsync,
        &cfg.fixture_audit().audit_append_lock,
        ProjectedAuditInput {
            actor: AuditActor::System,
            source_layer: SourceLayer::Layer4,
            operation_id: None,
            session_id: snapshot
                .session_id
                .as_deref()
                .and_then(|value| Uuid::parse_str(value).ok()),
            idempotency_key: None,
            event: AuditEvent::DriveHealthObserved,
            subject_kind: "drive",
            subject_id: Some(crate::bytes_to_hex(snapshot.drive_uuid.as_slice())),
            detail,
        },
    )?;
    Ok(())
}

pub(super) fn raise_alarm_with_evidence(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    condition_key: &str,
    kind: &str,
    severity: &str,
    alarm_detail: Option<&str>,
) -> Result<AlarmRecord, Status> {
    if let Some(runtime) = cfg.authority.runtime() {
        use remanence_state::library_log as lib;
        let kind = match kind {
            "drive-cleaning-abnormal-frequency" => lib::AlarmKind::DriveCleaningAbnormalFrequency,
            "cleaning-needs-operator" => lib::AlarmKind::CleaningNeedsOperator,
            "no-cln-cart" => lib::AlarmKind::NoClnCart,
            "cln-cart-expired" => lib::AlarmKind::ClnCartExpired,
            "cart-not-cleaning-behavior" => lib::AlarmKind::CartNotCleaningBehavior,
            "snapshot-persist-failing" => lib::AlarmKind::SnapshotPersistFailing,
            "checkpoint-barrier-overdue" => lib::AlarmKind::CheckpointBarrierOverdue,
            "foreign-drive-wants-cleaning" => lib::AlarmKind::ForeignDriveWantsCleaning,
            "kind-flip-refused" => lib::AlarmKind::KindFlipRefused,
            other => {
                return Err(Status::failed_precondition(format!(
                    "unrepresentable alarm kind {other}"
                )))
            }
        };
        let severity = match severity {
            "warning" => lib::Severity::Warning,
            "critical" => lib::Severity::Critical,
            "error" => lib::Severity::Error,
            other => {
                return Err(Status::failed_precondition(format!(
                    "unrepresentable alarm severity {other}"
                )))
            }
        };
        let reason = alarm_detail
            .ok_or_else(|| Status::failed_precondition("alarm producer omitted typed reason"))?;
        runtime
            .observe_alarm(
                condition_key,
                Some(lib::AlarmRaise {
                    kind,
                    severity,
                    reason: reason.into(),
                }),
                "",
            )
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        return index
            .get_alarm(condition_key)
            .map_err(crate::status_from_state_error)?
            .ok_or_else(|| Status::internal("typed alarm projection missing"));
    }
    #[cfg(test)]
    {
        let alarm = index
            .raise_alarm(condition_key, kind, severity, alarm_detail)
            .map_err(crate::status_from_state_error)
            .inspect_err(
                |error| tracing::warn!(condition_key, %error, "failed to raise catalog alarm"),
            )?;
        append_alarm_evidence(index, cfg, &alarm, AuditEvent::AlarmRaised).inspect_err(
            |error| tracing::warn!(condition_key, %error, "failed to append raised-alarm evidence"),
        )?;
        Ok(alarm)
    }
    #[cfg(not(test))]
    unreachable!("only typed authority exists in production")
}

pub(super) fn clear_alarm_with_evidence(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    condition_key: &str,
) -> Result<Option<AlarmRecord>, Status> {
    if let Some(runtime) = cfg.authority.runtime() {
        runtime
            .observe_alarm(condition_key, None, "condition cleared by its owner")
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        return index
            .get_alarm(condition_key)
            .map_err(crate::status_from_state_error);
    }
    #[cfg(test)]
    {
        let alarm = index
            .clear_alarm(condition_key)
            .map_err(crate::status_from_state_error)
            .inspect_err(
                |error| tracing::warn!(condition_key, %error, "failed to clear catalog alarm"),
            )?;
        if let Some(alarm) = alarm.as_ref() {
            append_alarm_evidence(index, cfg, alarm, AuditEvent::AlarmCleared).inspect_err(
            |error| {
                tracing::warn!(condition_key, %error, "failed to append cleared-alarm evidence")
            },
        )?;
        }
        Ok(alarm)
    }
    #[cfg(not(test))]
    unreachable!("only typed authority exists in production")
}

#[cfg(test)]
pub(super) fn append_alarm_evidence(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    alarm: &AlarmRecord,
    event: AuditEvent,
) -> Result<(), Status> {
    append_and_project_audit(
        index,
        cfg.fixture_audit().audit_dir.as_path(),
        cfg.fixture_audit().audit_fsync,
        &cfg.fixture_audit().audit_append_lock,
        ProjectedAuditInput {
            actor: AuditActor::System,
            source_layer: SourceLayer::Layer4,
            operation_id: None,
            session_id: None,
            idempotency_key: None,
            event,
            subject_kind: "alarm",
            subject_id: Some(alarm.condition_key.clone()),
            detail: alarm_audit_detail(alarm),
        },
    )?;
    Ok(())
}

pub(super) fn record_session_close_snapshot(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    drive: &mut DriveHandle,
    drive_uuid: Option<Vec<u8>>,
    session_id: Uuid,
    tape_uuid: [u8; 16],
    consecutive_misses: &mut u32,
) {
    record_session_snapshot(
        index,
        cfg,
        drive,
        drive_uuid,
        session_id,
        tape_uuid,
        "session-close",
        consecutive_misses,
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_session_snapshot(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    drive: &mut DriveHandle,
    drive_uuid: Option<Vec<u8>>,
    session_id: Uuid,
    tape_uuid: [u8; 16],
    trigger: &'static str,
    consecutive_misses: &mut u32,
) {
    let Some(drive_uuid) = drive_uuid else {
        return;
    };
    match collect_drive_health_snapshot(
        index,
        cfg,
        drive,
        DriveSnapshotRequest {
            drive_uuid: drive_uuid.clone(),
            trigger,
            session_id: Some(session_id),
            tape_uuid: Some(tape_uuid),
        },
    ) {
        Ok(_) => {
            clear_snapshot_persist_alarm(index, cfg, drive_uuid.as_slice());
            *consecutive_misses = 0;
        }
        Err(err) => {
            *consecutive_misses = consecutive_misses.saturating_add(1);
            tracing::warn!(
                "drive health snapshot missed session_id={} drive_uuid={} misses={} error={}",
                session_id,
                Uuid::from_slice(&drive_uuid)
                    .map(|uuid| uuid.to_string())
                    .unwrap_or_else(|_| crate::bytes_to_hex(&drive_uuid)),
                *consecutive_misses,
                err
            );
            if cfg.snapshot_miss_alarm > 0 && *consecutive_misses >= cfg.snapshot_miss_alarm {
                let condition_key = snapshot_persist_alarm_key(&drive_uuid);
                let detail = format!(
                    "{{\"session_id\":\"{}\",\"misses\":{},\"error\":\"{}\"}}",
                    session_id,
                    *consecutive_misses,
                    err.to_string().replace('"', "'")
                );
                if let Err(alarm_err) = raise_alarm_with_evidence(
                    index,
                    cfg,
                    condition_key.as_str(),
                    "snapshot-persist-failing",
                    "warning",
                    Some(detail.as_str()),
                ) {
                    tracing::warn!(
                        "failed to raise snapshot miss alarm condition_key={} error={}",
                        condition_key,
                        alarm_err
                    );
                }
            }
        }
    }
}

pub(super) fn snapshot_persist_alarm_key(drive_uuid: &[u8]) -> String {
    format!(
        "snapshot-persist-failing:{}",
        crate::bytes_to_hex(drive_uuid)
    )
}

pub(super) fn clear_snapshot_persist_alarm(
    index: &mut CatalogIndex,
    cfg: &WriteOwnerConfig,
    drive_uuid: &[u8],
) {
    let condition_key = snapshot_persist_alarm_key(drive_uuid);
    if let Err(err) = clear_alarm_with_evidence(index, cfg, condition_key.as_str()) {
        tracing::warn!(
            "failed to clear snapshot miss alarm condition_key={} error={}",
            condition_key,
            err
        );
    }
}

#[cfg(test)]
fn u64_to_i64(value: u64) -> Option<i64> {
    i64::try_from(value).ok()
}

#[cfg(test)]
pub(super) fn tape_alert_flags_json(flags: &std::collections::BTreeSet<u8>) -> String {
    let body = flags
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!("[{body}]")
}

/// Actor unload after the exclusion handshake has settled. Keep recovery's
/// device lock in the reply so a following changer MOVE remains protected.
#[cfg(test)]
pub(crate) fn unload_actor_drive(
    drive: &mut remanence_library::DriveHandle,
    lock_root: &std::path::Path,
    lifecycle: Option<&crate::drive_pool::DrivePoolLifecycle>,
) -> Result<super::DriveUnloadOutcome, Status> {
    unload_actor_drive_with_return(drive, lock_root, lifecycle, false)
}
fn unload_actor_drive_with_return(
    drive: &mut remanence_library::DriveHandle,
    lock_root: &std::path::Path,
    lifecycle: Option<&crate::drive_pool::DrivePoolLifecycle>,
    continuation_return: bool,
) -> Result<super::DriveUnloadOutcome, Status> {
    let started = Instant::now();
    let bay = drive
        .bay_address()
        .map_or_else(|| "unplaced".to_string(), |bay| format!("0x{bay:04x}"));
    let key = drive.endpoint().durable_key().cloned();
    let mut dismount_guard = None;
    let refusal = std::cell::RefCell::new(None);
    let mut admit = || {
        if dismount_guard.is_none() {
            dismount_guard = lifecycle
                .map(|l| {
                    let key = key.as_ref().expect("daemon drive has a durable key");
                    if continuation_return {
                        Ok(l.begin_continuation_return(key))
                    } else {
                        l.begin_dismount(key)
                    }
                })
                .transpose()
                .map_err(|error| {
                    let message = error.message().to_string();
                    *refusal.borrow_mut() = Some(error);
                    message
                })?;
        }
        Ok(())
    };
    let guard =
        crate::mount_support::unload_drive(drive, lock_root, &mut admit).map_err(|error| {
            if let Some(status) = refusal.borrow_mut().take() {
                return status;
            }
            let message = format!("unload drive bay {bay}: {error}");
            match error {
                crate::mount_support::DriveUnloadError::Drive(
                    remanence_library::DriveOpError {
                        kind: remanence_library::DriveOpErrorKind::UnloadAdmission(_),
                        ..
                    },
                ) => Status::unavailable(message),
                crate::mount_support::DriveUnloadError::Drive(
                    remanence_library::DriveOpError {
                        kind: remanence_library::DriveOpErrorKind::Inventory(_),
                        ..
                    },
                )
                | crate::mount_support::DriveUnloadError::Recovery(_) => {
                    Status::failed_precondition(message)
                }
                crate::mount_support::DriveUnloadError::Drive(_) => Status::internal(message),
            }
        })?;
    Ok(super::DriveUnloadOutcome {
        elapsed: started.elapsed(),
        dismount_guard,
        recovery_guard: guard,
    })
}

#[cfg(test)]
use remanence_state::{
    AuditEvent, AuditEventRecord, AuditSubject, DriveHealthSnapshotInput, FileAuditLog, SourceLayer,
};
