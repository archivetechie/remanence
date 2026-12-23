//! Shared API state construction, service factories, and core catalog accessors.

#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[cfg(test)]
use ciborium::value::Value as CborValue;
use remanence_format_driver::ForeignFormatRegistry;
#[cfg(test)]
use remanence_state::AuditEvent;
use remanence_state::{
    AuditActor, CalibrationControlStore, MediaReadinessOperationRecord, RemConfig, StateError,
    TapePoolConfig,
};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tonic::Status;
use uuid::Uuid;

#[cfg(test)]
use crate::audit_projection::append_operation_audit;
#[cfg(test)]
use crate::audit_projection::OperationAuditInput;
use crate::audit_query_service::AuditApi;
use crate::catalog_conversion::alarm_record_to_proto;
use crate::daemon_catalog_services::{CatalogService, DaemonService};
use crate::drive_collection::{
    drive_managed_library_serials, observe_drive_catalog_from_libraries,
    spawn_drive_collection_workers,
};
#[cfg(test)]
use crate::hex_encoding::bytes_to_hex;
use crate::library::LibraryServiceApi;
use crate::live_status::{DriveByteCounters, LibrarySnapshot, LiveStatusState};
use crate::pb;
use crate::read_plan::ReadPlanApi;
use crate::read_session_service::ReadSessionApi;
use crate::startup_checkpoint::{
    default_audit_dir_for_index, default_calibration_dir_for_index,
    default_checkpoint_journal_dir_for_index, live_status_config_from,
    open_calibration_store_for_config, replay_checkpoint_journal_projections_with_audit,
};
use crate::startup_guard::{reject_active_tape_io_fences_on_startup, tape_io_runtime_config};
use crate::startup_media_readiness::{
    media_readiness_state_requires_release, reconcile_library_media_readiness_on_startup,
    status_from_state_error,
};
use crate::write_session_ingress::WriteSessionApi;

/// Reads the free space, in bytes, of the filesystem that holds the given spool directory.
pub(crate) type SpoolFreeBytesReader = Arc<dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync>;

/// How the append spool directory is limited.
#[derive(Clone, Default)]
pub(crate) enum SpoolLimit {
    /// A per-file budget and an I/O memory permit for each chunk: a spool on tmpfs,
    /// and every state that was not told its spool is on a disk.
    #[default]
    Memory,
    /// Free space of the spool's filesystem less a reserve; no memory is reserved.
    Disk {
        reserve_bytes: u64,
        free_bytes: SpoolFreeBytesReader,
    },
}

/// Shared state for the initial Layer 5 service implementations.
#[derive(Clone)]
pub struct ApiState {
    pub(crate) catalog: remanence_state::ProjectionClient,
    pub(crate) index_path: Arc<PathBuf>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) audit_dir: Arc<PathBuf>,
    // Read only by the legacy audit funnel, now test-only; deleted with the funnel at L3.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) audit_fsync: bool,
    pub(crate) audit_append_lock: Arc<std::sync::Mutex<()>>,
    pub(crate) readiness_shutdown: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) operations: crate::operations::OperationRegistry,
    pub(crate) pool_configs: Arc<HashMap<String, TapePoolConfig>>,
    pub(crate) managed_library_serials: Arc<HashSet<String>>,
    pub(crate) drive_pool: Option<crate::write_owner::DrivePool>,
    pub(crate) spool_dir: Option<Arc<PathBuf>>,
    pub(crate) local_source_roots: Arc<crate::LocalSourceRoots>,
    pub(crate) spool_budget_bytes: Option<u64>,
    pub(crate) spool_limit: SpoolLimit,
    /// Bytes that disk-spool appends were admitted for and have not yet written, daemon-wide.
    /// Every clone of the state shares it; it is read and changed only under its lock.
    pub(crate) spool_arriving_bytes: Arc<std::sync::Mutex<u64>>,
    pub(crate) io_memory: Arc<crate::io_memory::IoMemoryReservation>,
    pub(crate) append_staging_mode: remanence_state::AppendStagingMode,
    pub(crate) append_ingress_idle_secs: u64,
    pub(crate) shutdown_close_deadline_secs: u64,
    pub(crate) closeout_alarm_after_secs: u64,
    pub(crate) closeout_work: Arc<crate::closeout_obligation::WorkList>,
    pub(crate) append_ring_bytes: u64,
    pub(crate) append_overlap_min_bytes: u64,
    pub(crate) append_ring_high_pct: u8,
    pub(crate) append_ring_low_pct: u8,
    pub(crate) checkpoint_journal_dir: Arc<PathBuf>,
    pub(crate) checkpoint_max_bytes: u64,
    pub(crate) checkpoint_max_objects: u64,
    pub(crate) checkpoint_max_age_seconds: u64,
    pub(crate) verification_route: remanence_parity::VerificationRoute,
    pub(crate) default_library_serial: Option<Arc<String>>,
    pub(crate) library_snapshot: Option<Arc<RwLock<Arc<LibrarySnapshot>>>>,
    pub(crate) live_status: Arc<LiveStatusState>,
    pub(crate) drive_idle_unload_seconds: u64,
    /// Libraries whose changer a move is currently waiting on.
    pub(crate) changer_waits: crate::live_status::ChangerWaitBoard,
    pub(crate) daemon_epoch: u64,
    pub(crate) daemon_version: String,
    pub(crate) api_version: String,
    pub(crate) rust_target: String,
    pub(crate) foreign_formats: ForeignFormatRegistry,
    /// Durable calibration-control store handle for wrap-map read ordering. One instance per
    /// process; clones share state.
    pub(crate) calibration_store: CalibrationControlStore,
}

/// How the drive catalog answered for a changer-reported bay.
///
/// The variants exist so a caller cannot silently skip the "no answer" case:
/// the previous code returned `Option<DriveRecord>` and simply did nothing on
/// `None`, which left the projected row carrying an empty identity that looked
/// like a value.
pub(crate) enum BayResolution {
    /// One active catalog row claims the bay.
    Resolved(remanence_state::DriveRecord),
    /// The bay's only claimant is retired. Identity is known; the drive is
    /// excluded from every selection path by `state`.
    Retired(remanence_state::DriveRecord),
    /// The changer reports the bay; the catalog holds no row for it.
    Uncatalogued,
    /// More than one row claims the bay. The chosen row is the preferred one.
    Ambiguous(remanence_state::DriveRecord),
}

/// The daemon's changer not-ready wait: `[daemon] changer_not_ready_wait_seconds`,
/// reported to live status through `board`. Shutdown cuts ordinary move waits.
/// A MOVE following UNLOAD removes this stop signal and retains the time bound.
pub(crate) fn changer_ready_wait_from_config(
    config: &RemConfig,
    board: &crate::live_status::ChangerWaitBoard,
    shutting_down: Arc<std::sync::atomic::AtomicBool>,
) -> remanence_library::ChangerReadyWait {
    remanence_library::ChangerReadyWait::bounded(std::time::Duration::from_secs(
        config.daemon.changer_not_ready_wait_seconds,
    ))
    .with_observer(board.observer())
    .with_stop_signal("daemon shutdown", shutting_down)
}

pub(crate) fn readiness_holds(
    rows: Result<Vec<MediaReadinessOperationRecord>, StateError>,
) -> Option<pb::ReadinessHolds> {
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not read live status readiness holds");
            return None;
        }
    };
    let holds = rows
        .into_iter()
        .filter(|row| media_readiness_state_requires_release(row.state.trim()))
        .map(|row| pb::ReadinessHold {
            operation_id: Uuid::parse_str(&row.operation_id)
                .ok()
                .map(|id| id.as_bytes().to_vec()),
            state: Some(row.state.trim().to_owned()),
            library_serial: row.endpoint.library_serial().map(str::to_owned),
            bay: row.endpoint.bay().map(u32::from),
            drive_serial: row.drive_serial,
            barcode: row.barcode,
        })
        .collect();
    Some(pb::ReadinessHolds { holds })
}

impl ApiState {
    pub(crate) fn daemon_capabilities(&self) -> Vec<String> {
        if self.drive_pool.is_some() {
            vec!["library_control".into()]
        } else {
            vec!["read_only".into()]
        }
    }
    pub(crate) fn observed_endpoints(&self) -> Vec<pb::ObservedEndpoint> {
        let Some(snapshot) = &self.library_snapshot else {
            return Vec::new();
        };
        let snapshot = snapshot.read().unwrap_or_else(|e| e.into_inner());
        crate::observed_endpoint_json(&snapshot.report)
            .iter()
            .map(|v| pb::ObservedEndpoint {
                kind: v["kind"].as_str().unwrap_or_default().into(),
                serial: v["serial"]
                    .as_str()
                    .or_else(|| v["drive_serial"].as_str())
                    .map(str::to_owned),
                path: v["path"].as_str().map(str::to_owned),
                ownership: v["ownership"].as_str().unwrap_or("library").into(),
                bay: v["bay"].as_u64().map(|b| b as u32),
                library_serial: v["library_serial"].as_str().map(str::to_owned),
            })
            .collect()
    }

    /// Build service state around an already-opened rebuildable catalog index.
    pub fn new(catalog: remanence_state::ProjectionClient) -> Self {
        Self::new_with_pool_configs(catalog, Vec::new())
    }

    /// Build service state with operator-resolved tape-pool selection config.
    /// Call once at daemon startup under state ownership, before admitting any
    /// sessions: prior sessions on configured library bays are marked lost.
    pub fn new_with_config(
        catalog: remanence_state::ProjectionClient,
        config: &RemConfig,
    ) -> Result<Self, Status> {
        let mut index = catalog.write_handle();
        remanence_state::authority_layout::validate_owned_config_layout(config)
            .map_err(status_from_state_error)?;
        remanence_state::state::recover_library_sessions_after_restart(&mut index, config)
            .map_err(status_from_state_error)?;
        let audit_append_lock = Arc::new(std::sync::Mutex::new(()));
        if let Some(runtime) = index.library_runtime() {
            runtime
                .catch_up()
                .map_err(|e| Status::failed_precondition(e.to_string()))?;
        } else {
            #[cfg(test)]
            remanence_state::fence::reconcile(&mut index, &config.audit.dir)
                .map_err(status_from_state_error)?;
            #[cfg(not(test))]
            return Err(Status::failed_precondition(
                "configured service requires shared LibraryAuthority",
            ));
        }
        reject_active_tape_io_fences_on_startup(&index)?;
        replay_checkpoint_journal_projections_with_audit(
            &mut index,
            config.journal.dir.join("tapes").as_path(),
            config.audit.dir.as_path(),
            &audit_append_lock,
        )?;
        let index_path = catalog.path().to_path_buf();
        let pool_configs = config
            .tape_pools
            .clone()
            .into_iter()
            .map(|pool| (pool.id.trim().to_string(), pool))
            .collect();
        let calibration_store = open_calibration_store_for_config(config)?;
        let mut state = Self::new_with_pool_configs_inner(
            catalog,
            index_path,
            pool_configs,
            // Configured-or-daemon-operated set (never raw config.drives —
            // its empty default would trip library_is_managed's empty⇒all
            // fallback and mark foreign libraries managed).
            drive_managed_library_serials(config),
            config.audit.dir.clone(),
            config.audit.fsync,
            audit_append_lock,
            live_status_config_from(&config.livestatus),
            calibration_store,
        );
        state.append_staging_mode = config.daemon.append_staging_mode;
        state.append_ingress_idle_secs = config.daemon.append_ingress_idle_secs;
        state.shutdown_close_deadline_secs = config.daemon.shutdown_close_deadline_secs;
        state.closeout_alarm_after_secs = config.daemon.closeout_alarm_after_secs;
        state.append_ring_bytes = config.daemon.append_ring_bytes;
        state.append_overlap_min_bytes = config.daemon.append_overlap_min_bytes();
        state.append_ring_high_pct = config.daemon.append_ring_high_pct;
        state.append_ring_low_pct = config.daemon.append_ring_low_pct;
        state.checkpoint_journal_dir = Arc::new(config.journal.dir.join("tapes"));
        state.checkpoint_max_bytes = config.daemon.checkpoint_max_bytes;
        state.checkpoint_max_objects = config.daemon.checkpoint_max_objects;
        state.checkpoint_max_age_seconds = config.daemon.checkpoint_max_age_seconds;
        state.verification_route = config.verification.route;
        Ok(state)
    }

    /// Build service state with explicit tape-pool selection config.
    pub fn new_with_pool_configs(
        catalog: remanence_state::ProjectionClient,
        pool_configs: impl IntoIterator<Item = TapePoolConfig>,
    ) -> Self {
        let index_path = catalog.path().to_path_buf();
        let pool_configs = pool_configs
            .into_iter()
            .map(|pool| (pool.id.trim().to_string(), pool))
            .collect();
        let audit_dir = default_audit_dir_for_index(index_path.as_path());
        let calibration_store =
            CalibrationControlStore::open(default_calibration_dir_for_index(index_path.as_path()))
                .expect("open calibration-control store beside the index");
        Self::new_with_pool_configs_inner(
            catalog,
            index_path,
            pool_configs,
            HashSet::new(),
            audit_dir,
            false,
            Arc::new(std::sync::Mutex::new(())),
            live_status_config_from(&remanence_state::LiveStatusConfig::default()),
            calibration_store,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_pool_configs_inner(
        catalog: remanence_state::ProjectionClient,
        index_path: PathBuf,
        pool_configs: HashMap<String, TapePoolConfig>,
        managed_library_serials: HashSet<String>,
        audit_dir: PathBuf,
        audit_fsync: bool,
        audit_append_lock: Arc<std::sync::Mutex<()>>,
        live_status_interval: Duration,
        calibration_store: CalibrationControlStore,
    ) -> Self {
        let daemon_epoch = Uuid::new_v4().as_u128() as u64;
        let checkpoint_journal_dir = default_checkpoint_journal_dir_for_index(index_path.as_path());
        Self {
            catalog,
            index_path: Arc::new(index_path),
            audit_dir: Arc::new(audit_dir),
            audit_fsync,
            audit_append_lock,
            readiness_shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            operations: crate::operations::OperationRegistry::default(),
            pool_configs: Arc::new(pool_configs),
            managed_library_serials: Arc::new(managed_library_serials),
            drive_pool: None,
            spool_dir: None,
            local_source_roots: Arc::default(),
            spool_budget_bytes: None,
            spool_limit: SpoolLimit::default(),
            spool_arriving_bytes: Arc::default(),
            io_memory: crate::io_memory::IoMemoryReservation::new(
                remanence_state::DEFAULT_IO_MEMORY_CEILING_BYTES,
            )
            .expect("nonzero default I/O memory ceiling"),
            append_staging_mode: remanence_state::AppendStagingMode::default(),
            append_ingress_idle_secs: remanence_state::DEFAULT_APPEND_INGRESS_IDLE_SECS,
            shutdown_close_deadline_secs: remanence_state::DEFAULT_SHUTDOWN_CLOSE_DEADLINE_SECS,
            closeout_alarm_after_secs: remanence_state::DEFAULT_CLOSEOUT_ALARM_AFTER_SECS,
            closeout_work: Arc::default(),
            append_ring_bytes: remanence_state::DEFAULT_APPEND_RING_BYTES,
            append_overlap_min_bytes: remanence_state::DEFAULT_APPEND_RING_BYTES,
            append_ring_high_pct: 90,
            append_ring_low_pct: 25,
            checkpoint_journal_dir: Arc::new(checkpoint_journal_dir),
            checkpoint_max_bytes: remanence_state::DEFAULT_CHECKPOINT_MAX_BYTES,
            checkpoint_max_objects: remanence_state::DEFAULT_CHECKPOINT_MAX_OBJECTS,
            checkpoint_max_age_seconds: remanence_state::DEFAULT_CHECKPOINT_MAX_AGE_SECONDS,
            verification_route: remanence_parity::VerificationRoute::Walk,
            default_library_serial: None,
            library_snapshot: None,
            live_status: Arc::new(LiveStatusState::new(live_status_interval)),
            drive_idle_unload_seconds: remanence_state::DEFAULT_DRIVE_IDLE_UNLOAD_SECONDS,
            changer_waits: crate::live_status::ChangerWaitBoard::default(),
            daemon_epoch,
            daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            api_version: "v1-draft".to_string(),
            rust_target: format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
            foreign_formats: ForeignFormatRegistry::default(),
            calibration_store,
        }
    }

    /// Durable calibration-control store handle (cloneable).
    pub(crate) fn calibration_store(&self) -> &CalibrationControlStore {
        &self.calibration_store
    }

    /// Attach the read-only foreign formats linked by this distribution.
    pub fn with_foreign_formats(mut self, registry: ForeignFormatRegistry) -> Self {
        self.foreign_formats = registry;
        self
    }

    /// Limit the append spool by the free space of its filesystem instead of by memory.
    ///
    /// For a spool directory on a disk. `free_bytes` reads the free space of the filesystem
    /// that holds the spool directory it is given; `reserve_bytes` is the room required
    /// beyond an object's declared size before the object is admitted.
    pub fn with_disk_spool(
        mut self,
        reserve_bytes: u64,
        free_bytes: impl Fn(&Path) -> std::io::Result<u64> + Send + Sync + 'static,
    ) -> Self {
        self.spool_limit = SpoolLimit::Disk {
            reserve_bytes,
            free_bytes: Arc::new(free_bytes),
        };
        self
    }

    /// Install the exact directory handles checked before writable startup.
    pub fn with_local_source_roots(mut self, roots: crate::LocalSourceRoots) -> Self {
        self.local_source_roots = Arc::new(roots);
        self
    }

    /// Build service state with a live changer/drive actor pool.
    /// The caller retains state ownership from startup through service shutdown.
    pub fn with_drive_pool(
        catalog: remanence_state::ProjectionClient,
        config: &RemConfig,
        report: remanence_library::DiscoveryReport,
        policy: remanence_library::StaticAllowlist,
        spool_dir: PathBuf,
        spool_budget_bytes: u64,
    ) -> Result<Self, Status> {
        Self::with_drive_pool_opener(
            catalog,
            config,
            report,
            policy,
            spool_dir,
            spool_budget_bytes,
            |library, policy| library.open(policy),
        )
    }

    /// Construct the same daemon runtime with an injected library transport opener.
    /// All discovery, admission, reconciliation, and actor setup remain shared.
    /// The caller holds state ownership and admits no sessions before construction.
    pub fn with_drive_pool_opener(
        catalog: remanence_state::ProjectionClient,
        config: &RemConfig,
        report: remanence_library::DiscoveryReport,
        policy: remanence_library::StaticAllowlist,
        spool_dir: PathBuf,
        spool_budget_bytes: u64,
        open: impl FnMut(
                &remanence_library::Library,
                &remanence_library::StaticAllowlist,
            )
                -> Result<remanence_library::LibraryHandle, remanence_library::OpenError>
            + Send
            + 'static,
    ) -> Result<Self, Status> {
        let open = crate::write_owner::LibraryActorContext::shared_opener(open);
        let authority = match catalog.library_runtime() {
            Some(runtime) => crate::write_owner::TerminalAuthority::Typed(runtime),
            #[cfg(test)]
            None => crate::write_owner::TerminalAuthority::fixture(
                None,
                &config.audit.dir,
                config.audit.fsync,
                &Arc::new(std::sync::Mutex::new(())),
            ),
            #[cfg(not(test))]
            None => {
                return Err(Status::failed_precondition(
                    "drive-pool ownership requires shared LibraryAuthority",
                ))
            }
        };
        let mut index = catalog.write_handle();
        let index_path = catalog.path().to_path_buf();
        // The daemon retains state ownership across this constructor and serve.
        // Recover its predecessor before actors or startup tasks can admit work.
        remanence_state::authority_layout::validate_owned_config_layout(config)
            .map_err(status_from_state_error)?;
        remanence_state::state::recover_library_sessions_after_restart(&mut index, config)
            .map_err(status_from_state_error)?;
        let pool_configs: HashMap<String, TapePoolConfig> = config
            .tape_pools
            .iter()
            .map(|pool| (pool.id.trim().to_string(), pool.clone()))
            .collect();
        let default_library_serial = match config.libraries.as_slice() {
            [library] => Some(Arc::new(library.serial.clone())),
            _ => None,
        };
        let audit_append_lock = Arc::new(std::sync::Mutex::new(()));
        if let Some(runtime) = authority.runtime() {
            runtime
                .catch_up()
                .map_err(|error| Status::failed_precondition(error.to_string()))?;
        }
        #[cfg(test)]
        if authority.runtime().is_none() {
            remanence_state::fence::reconcile(&mut index, &config.audit.dir)
                .map_err(status_from_state_error)?;
        }
        reject_active_tape_io_fences_on_startup(&index)?;
        let library_snapshot = Arc::new(RwLock::new(Arc::new(LibrarySnapshot {
            report: report.clone(),
            captured_at: OffsetDateTime::now_utc(),
        })));
        if config.libraries.is_empty() {
            return Err(Status::invalid_argument(
                "drive-pool daemon mode requires at least one configured library",
            ));
        }
        let (timer_park_tx, timer_park_rx) = tokio::sync::mpsc::unbounded_channel();
        let drive_pool_lifecycle =
            crate::write_owner::DrivePoolLifecycle::with_timer_park_sender(timer_park_tx);
        let changer_waits = crate::live_status::ChangerWaitBoard::default();
        let changer_ready_wait = changer_ready_wait_from_config(
            config,
            &changer_waits,
            Arc::clone(&drive_pool_lifecycle.cut_changer_wait),
        );
        let mut opened_libraries = Vec::new();
        for configured in &config.libraries {
            let library_serial = configured.serial.trim();
            let discovered = report.library(library_serial).ok_or_else(|| {
                Status::not_found(format!(
                    "configured library {library_serial} not found in discovery report"
                ))
            })?;
            let mut library = open.lock().unwrap_or_else(|e| e.into_inner())(discovered, &policy)
                .map_err(|err| {
                Status::internal(format!("open library {library_serial}: {err}"))
            })?;
            library.set_changer_ready_wait(changer_ready_wait.clone());
            if let Some(runtime) = index.library_runtime() {
                library.set_motion_authority(Arc::new(runtime));
                library.reconcile_startup_motion().map_err(|e| {
                    Status::failed_precondition(format!("startup motion reconciliation: {e}"))
                })?;
            }
            let mut opened_drives = Vec::new();
            for bay in library.library().drive_bays.clone() {
                let Some(installed) = bay.installed.as_ref() else {
                    continue;
                };
                if installed.sg_path.is_none() {
                    continue;
                }
                let bay_addr = bay.element_address;
                let drive = library
                    .open_drive_with_tape_io(
                        bay_addr,
                        &policy,
                        tape_io_runtime_config(&config.tape_io),
                    )
                    .map_err(|err| {
                        Status::internal(format!(
                            "open library {library_serial} drive bay 0x{bay_addr:04x}: {err}"
                        ))
                    })?;
                opened_drives.push((bay_addr, drive));
            }
            if opened_drives.is_empty() {
                return Err(Status::failed_precondition(format!(
                    "configured library {library_serial} has no openable drives"
                )));
            }
            reconcile_library_media_readiness_on_startup(
                &mut index,
                library.library(),
                &mut opened_drives,
            )?;
            if index.library_runtime().is_some() {
                if let Err(error) = library.reconcile_startup_motion() {
                    tracing::warn!(
                        library_serial,
                        %error,
                        "reconcile library motion after startup readiness"
                    );
                }
            }
            opened_libraries.push((library_serial.to_string(), library, opened_drives));
        }
        replay_checkpoint_journal_projections_with_audit(
            &mut index,
            config.journal.dir.join("tapes").as_path(),
            config.audit.dir.as_path(),
            &audit_append_lock,
        )?;
        let reservations = Arc::new(
            opened_libraries
                .iter()
                .flat_map(|(library_serial, _, drives)| {
                    drives.iter().map(|(bay, _)| {
                        (
                            crate::drive_pool::DriveKey::new(library_serial.clone(), *bay),
                            AtomicBool::new(false),
                        )
                    })
                })
                .collect::<HashMap<_, _>>(),
        );
        let managed_library_serials = drive_managed_library_serials(config);
        let io_memory = crate::io_memory::IoMemoryReservation::new(config.daemon.io_memory_ceiling)
            .map_err(Status::invalid_argument)?;
        let calibration_store = open_calibration_store_for_config(config)?;
        let base_cfg = crate::write_owner::WriteOwnerConfig {
            authority,
            catalog: catalog.clone(),
            index_path: index_path.clone(),
            report: report.clone(),
            policy,
            reservations: reservations.clone(),
            placement: crate::write_owner::ActorPlacement::Library(
                crate::write_owner::LibraryActorContext {
                    serial: String::new(),
                    snapshot: library_snapshot.clone(),
                    opener: open.clone(),
                },
            ),
            snapshot_miss_alarm: config.drives.snapshot_miss_alarm,
            managed_library_serials: Arc::new(managed_library_serials),
            cleaning: config.cleaning.clone(),
            tape_io: config.tape_io.clone(),
            tape_pools: config.tape_pools.clone(),
            verification_route: config.verification.route,
            io_memory: Arc::clone(&io_memory),
            write_admissions: crate::write_owner::WriteAdmissionCoordinator::default(),
            checkpoint_journal_dir: config.journal.dir.join("tapes"),
            checkpoint_max_bytes: config.daemon.checkpoint_max_bytes,
            checkpoint_max_objects: config.daemon.checkpoint_max_objects,
            checkpoint_max_age_seconds: config.daemon.checkpoint_max_age_seconds,
            session_idle_seconds: config.daemon.default_idle_timeout_seconds,
            lifecycle: Some(drive_pool_lifecycle.clone()),
            changer_ready_wait: changer_ready_wait.clone(),
            calibration_store: calibration_store.clone(),
        };
        let mut drive_txs = HashMap::new();
        let mut changer_txs = HashMap::new();
        for (library_serial, library, opened_drives) in opened_libraries {
            let mut actor_cfg = base_cfg.clone();
            actor_cfg.placement = crate::write_owner::ActorPlacement::Library(
                crate::write_owner::LibraryActorContext {
                    serial: library_serial.clone(),
                    snapshot: library_snapshot.clone(),
                    opener: open.clone(),
                },
            );
            for (bay_addr, drive) in opened_drives {
                let key = crate::drive_pool::DriveKey::new(library_serial.clone(), bay_addr);
                let tx = crate::write_owner::spawn_drive_actor(bay_addr, drive, actor_cfg.clone());
                drive_txs.insert(key, tx);
            }
            let changer_tx =
                crate::write_owner::spawn_changer_actor(library.into_changer(), actor_cfg);
            changer_txs.insert(library_serial, changer_tx);
        }
        if let Some(runtime) = base_cfg.authority.runtime() {
            runtime.set_motion_reconcile_notifier(crate::write_owner::motion_reconcile_notifier(
                &changer_txs,
            ));
        }
        let drive_pool = crate::write_owner::DrivePool::new_with_lifecycle(
            changer_txs,
            drive_txs,
            reservations.clone(),
            drive_pool_lifecycle,
        );
        let mut state = Self::new_with_pool_configs_inner(
            catalog,
            index_path.clone(),
            pool_configs,
            // Same rule as the write_owner cfg above: configured-or-daemon-
            // operated, never the raw (default-empty) config list — empty
            // trips library_is_managed's empty⇒all fallback.
            drive_managed_library_serials(config),
            config.audit.dir.clone(),
            config.audit.fsync,
            audit_append_lock,
            live_status_config_from(&config.livestatus),
            calibration_store,
        );
        state.drive_pool = Some(drive_pool.clone());
        state.spool_dir = Some(Arc::new(spool_dir));
        state.spool_budget_bytes = Some(spool_budget_bytes);
        state.io_memory = io_memory;
        state.append_staging_mode = config.daemon.append_staging_mode;
        state.append_ingress_idle_secs = config.daemon.append_ingress_idle_secs;
        state.shutdown_close_deadline_secs = config.daemon.shutdown_close_deadline_secs;
        state.closeout_alarm_after_secs = config.daemon.closeout_alarm_after_secs;
        state.append_ring_bytes = config.daemon.append_ring_bytes;
        state.append_overlap_min_bytes = config.daemon.append_overlap_min_bytes();
        state.append_ring_high_pct = config.daemon.append_ring_high_pct;
        state.append_ring_low_pct = config.daemon.append_ring_low_pct;
        state.checkpoint_journal_dir = Arc::new(config.journal.dir.join("tapes"));
        state.checkpoint_max_bytes = config.daemon.checkpoint_max_bytes;
        state.checkpoint_max_objects = config.daemon.checkpoint_max_objects;
        state.checkpoint_max_age_seconds = config.daemon.checkpoint_max_age_seconds;
        state.verification_route = config.verification.route;
        state.default_library_serial = default_library_serial;
        state.library_snapshot = Some(library_snapshot);
        state.drive_idle_unload_seconds = config.daemon.drive_idle_unload_seconds;
        state.changer_waits = changer_waits;
        crate::mount::spawn_timer_idle_dismount_listener(state.clone(), timer_park_rx);
        state.reconcile_drive_catalog_from_report(config, &report)?;
        crate::mount::register_startup_seated_cartridges(&state, &report);
        crate::readiness_wait::spawn_auto_resume(state.clone());
        crate::mount::spawn_startup_terminal_recoveries(state.clone());
        spawn_drive_collection_workers(
            state.catalog.clone(),
            report,
            config,
            drive_pool,
            Arc::clone(&state.audit_append_lock),
        );
        Ok(state)
    }

    /// Stop drive admission, new idle dismounts, and readiness polling before gRPC drains.
    pub fn begin_shutdown(&self) {
        // Never wait for catalog/audit work under readiness_start before
        // closing motion admission. Already-admitted work keeps its ownership.
        if let Some(pool) = &self.drive_pool {
            pool.begin_shutdown();
        }
        self.readiness_shutdown
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(pool) = &self.drive_pool {
            pool.shutdown_deadline.get_or_init(|| {
                std::time::Instant::now()
                    + std::time::Duration::from_secs(self.shutdown_close_deadline_secs)
            });
            pool.shutdown_notify.notify_waiters();
            pool.readiness_wake.notify.notify_one();
        }
    }

    /// Absolute deadline shared by all write sessions after shutdown admission.
    pub fn shutdown_close_deadline(&self) -> Option<std::time::Instant> {
        self.drive_pool
            .as_ref()
            .and_then(|pool| pool.shutdown_deadline.get().copied())
    }

    /// Close sessions and settle in-flight motion, leaving cartridges seated.
    pub async fn shutdown_drive_pool(&self) -> Result<(), Status> {
        self.begin_shutdown();
        crate::mount::shutdown_drive_pool(self).await
    }

    /// Inject inventory without starting device actors in cross-crate contract tests.
    #[cfg(feature = "test-support")]
    pub fn with_test_inventory(mut self, report: remanence_library::DiscoveryReport) -> Self {
        self.library_snapshot = Some(Arc::new(std::sync::RwLock::new(Arc::new(
            crate::live_status::LibrarySnapshot {
                report,
                captured_at: OffsetDateTime::now_utc(),
            },
        ))));
        self
    }

    /// Return the daemon service implementation.
    pub fn daemon_service(&self) -> DaemonService {
        DaemonService {
            state: self.clone(),
        }
    }

    /// Return the catalog service implementation.
    pub fn catalog_service(&self) -> CatalogService {
        CatalogService {
            state: self.clone(),
        }
    }

    /// Return the write-session service implementation.
    pub fn write_session_service(&self) -> WriteSessionApi {
        WriteSessionApi {
            state: self.clone(),
        }
    }

    /// Return the read-session service implementation.
    pub fn read_session_service(&self) -> ReadSessionApi {
        ReadSessionApi {
            state: self.clone(),
        }
    }

    /// Return the read-plan service implementation (`PlanBatchRead`).
    pub fn read_plan_service(&self) -> ReadPlanApi {
        ReadPlanApi {
            state: self.clone(),
        }
    }

    /// Return the read-only append-log query service implementation.
    pub fn audit_service(&self) -> AuditApi {
        AuditApi {
            state: self.clone(),
        }
    }

    /// Return the library-inspection service implementation.
    pub fn library_service(&self) -> LibraryServiceApi {
        LibraryServiceApi {
            state: self.clone(),
        }
    }

    pub(crate) fn index(&self) -> Result<remanence_state::CatalogReader, Status> {
        remanence_state::CatalogReader::open(self.index_path.as_ref())
            .map_err(|err| Status::internal(err.to_string()))
    }

    /// Current inventory snapshot. S6b republishes into the shared cell.
    pub(crate) fn current_library_snapshot(&self) -> Option<Arc<LibrarySnapshot>> {
        self.library_snapshot
            .as_ref()
            .map(|cell| cell.read().unwrap_or_else(|err| err.into_inner()).clone())
    }

    pub(crate) fn busy_drive_bays(&self, library_serial: &str) -> std::collections::HashSet<u16> {
        self.drive_pool
            .as_ref()
            .map(|pool| pool.busy_bays(library_serial))
            .unwrap_or_default()
    }

    /// What the drive pool holds now: its busy drives and its sessions.
    pub(crate) fn pool_observation(&self) -> crate::live_status::PoolObservation {
        let Some(pool) = self.drive_pool.as_ref() else {
            return Default::default();
        };
        crate::live_status::PoolObservation {
            busy: pool.busy_drives(),
            sessions: pool
                .sessions_by_drive()
                .into_iter()
                .map(|(drive, (session_id, _))| (drive, session_id))
                .collect(),
        }
    }

    /// The open session's id on each bay of a library, from the drive pool.
    ///
    /// A drive's live `session_id` comes from the pool's session map, the map
    /// `drive_assignments` reads, not from the catalog's `sessions` rows: a write
    /// session's row names no drive, because the native tape log records none.
    /// Its `status` comes from the pool's reservation map. A cached response is
    /// served only while neither map has changed since it was built, so the two
    /// fields describe one moment. Both live-status paths call this, so a fresh
    /// build and a cached refresh cannot answer differently.
    pub(crate) fn open_session_ids_by_bay(&self, library_serial: &str) -> HashMap<u16, Vec<u8>> {
        self.drive_pool
            .as_ref()
            .map(|pool| pool.session_ids_by_bay(library_serial))
            .unwrap_or_default()
    }

    pub(crate) fn operates_library(&self, library_serial: &str) -> bool {
        if let Some(pool) = self.drive_pool.as_ref() {
            return pool.operates_library(library_serial);
        }
        self.default_library_serial
            .as_deref()
            .is_some_and(|serial| serial.as_str() == library_serial)
    }

    /// What the drive catalog knows about the drive occupying a changer bay.
    ///
    /// Retired rows are deliberately included. A retired drive is still bolted
    /// into the library and still reported by the changer, so excluding it from
    /// the lookup does not make it disappear — it makes it appear as a row with
    /// no identity, which is strictly worse than reporting it as retired.
    /// Exclusion from *use* is enforced where it belongs, in mount resolution
    /// and in `get_actionable_drive_at`, both of which gate on `state`.
    pub(crate) fn resolve_drive_at_bay(
        &self,
        library_serial: &str,
        bay: u16,
    ) -> Result<BayResolution, Status> {
        let index = self.index()?;
        let mut claimants: Vec<remanence_state::DriveRecord> = index
            .list_drives(true, true)
            .map_err(status_from_state_error)?
            .into_iter()
            .filter(|drive| {
                drive.last_library_serial.as_deref() == Some(library_serial)
                    && drive.last_element_address == Some(i64::from(bay))
            })
            .collect();
        if claimants.is_empty() {
            return Ok(BayResolution::Uncatalogued);
        }
        // Prefer an active row, then the most recently seen: a bay reclaimed by
        // a replacement drive should report the replacement, not its predecessor.
        claimants.sort_by(|a, b| {
            let active = |d: &remanence_state::DriveRecord| d.state == "active";
            active(b)
                .cmp(&active(a))
                .then_with(|| b.last_seen_utc.cmp(&a.last_seen_utc))
        });
        let ambiguous = claimants.len() > 1;
        let chosen = claimants.swap_remove(0);
        if ambiguous {
            return Ok(BayResolution::Ambiguous(chosen));
        }
        if chosen.state == "retired" {
            return Ok(BayResolution::Retired(chosen));
        }
        Ok(BayResolution::Resolved(chosen))
    }

    pub(crate) fn library_is_managed(&self, library_serial: &str) -> bool {
        self.managed_library_serials.is_empty()
            || self.managed_library_serials.contains(library_serial.trim())
    }

    pub(crate) fn drive_counters(&self, drive_uuid: &[u8]) -> Arc<DriveByteCounters> {
        self.live_status
            .get_or_create_counters(self.daemon_epoch, drive_uuid)
    }

    pub(crate) fn record_drive_bytes(
        &self,
        drive_uuid: Option<&[u8]>,
        bytes: u64,
        kind: &'static str,
    ) {
        let Some(drive_uuid) = drive_uuid.filter(|drive_uuid| !drive_uuid.is_empty()) else {
            tracing::warn!(kind, bytes, "skipping byte accounting for unresolved drive");
            return;
        };
        let counters = self.drive_counters(drive_uuid);
        match kind {
            "read" => {
                counters.record_read_bytes(bytes);
            }
            "write" => {
                counters.record_write_bytes(bytes);
            }
            _ => unreachable!("byte-accounting kind must be read or write"),
        }
    }

    pub(crate) fn record_drive_read_bytes(&self, drive_uuid: Option<&[u8]>, bytes: u64) {
        self.record_drive_bytes(drive_uuid, bytes, "read");
    }

    #[cfg(test)]
    pub(crate) fn record_drive_write_bytes(&self, drive_uuid: Option<&[u8]>, bytes: u64) {
        self.record_drive_bytes(drive_uuid, bytes, "write");
    }

    pub(crate) async fn live_status_response(&self) -> Result<pb::GetLiveStatusResponse, Status> {
        let state = self.clone();
        tokio::task::spawn_blocking(move || state.live_status_response_inner(true))
            .await
            .map_err(|e| Status::internal(format!("live status task: {e}")))?
    }

    pub(crate) async fn fresh_live_status_response(
        &self,
    ) -> Result<pb::GetLiveStatusResponse, Status> {
        let state = self.clone();
        tokio::task::spawn_blocking(move || state.live_status_response_inner(false))
            .await
            .map_err(|e| Status::internal(format!("live status task: {e}")))?
    }

    /// Read the shared authority latch without attempting another source append.
    /// Both Health and live status use this view, including cached status replies.
    pub(crate) fn library_authority_health(&self) -> Option<pb::ComponentHealth> {
        self.catalog
            .library_runtime()
            .map(|runtime| pb::ComponentHealth {
                component: "library_authority".into(),
                status: if runtime.motion_fenced() {
                    pb::component_health::Status::ReadOnly as i32
                } else {
                    pb::component_health::Status::Healthy as i32
                },
                other_status: String::new(),
            })
    }

    pub(crate) fn live_status_response_inner(
        &self,
        allow_cached: bool,
    ) -> Result<pb::GetLiveStatusResponse, Status> {
        let snapshot_at = OffsetDateTime::now_utc();
        if allow_cached {
            if let Some(cached) = self
                .live_status
                .cache
                .read()
                .unwrap_or_else(|err| err.into_inner())
                .clone()
            {
                // A change in the pool's busy drives or sessions is a miss: the
                // cached `status` came from the first and `session_id` from the
                // second, and a hit would pair a fresh one with a stale one.
                if snapshot_at - cached.0 < self.live_status.min_poll_interval
                    && cached.2 == self.pool_observation()
                {
                    let mut response = cached.1;
                    response.library_authority_health = self.library_authority_health();
                    self.refresh_live_observations(&mut response);
                    let index = self.index()?;
                    response.active_tape_io_fences = index
                        .list_active_tape_io_fences()
                        .map_err(status_from_state_error)?
                        .into_iter()
                        .map(crate::daemon_catalog_services::tape_io_fence_to_proto)
                        .collect();
                    response.active_tape_io_fence_count =
                        response.active_tape_io_fences.len() as u64;
                    response.readiness_holds =
                        readiness_holds(index.list_active_media_readiness_operations(None));
                    response.drive_assignments = self.drive_assignments(&response.libraries)?;
                    self.refresh_closeout_surfaces(&mut response)?;
                    return Ok(response);
                }
            }
        }

        // Observed before the build reads the pool, so a change during the build
        // leaves the cached observation behind the pool and costs one rebuild.
        let pool_observation = self.pool_observation();
        let snapshot = self
            .current_library_snapshot()
            .ok_or_else(|| Status::not_found("library not found"))?;
        let index = self.index()?;
        let voltags = crate::library::voltag_uuid_map(&index)?;
        let active_clean_run_drive_uuids = index
            .list_clean_runs(false)
            .map_err(status_from_state_error)?
            .into_iter()
            .filter(|run| !matches!(run.phase.as_str(), "done" | "failed" | "needs-operator"))
            .map(|run| run.drive_uuid)
            .collect::<HashSet<_>>();

        let mut libraries = Vec::new();
        for library in &snapshot.report.libraries {
            let busy_bays = self.busy_drive_bays(&library.serial);
            let session_ids = self.open_session_ids_by_bay(&library.serial);
            let mut state = crate::library::project_library_state(
                library,
                &snapshot.captured_at,
                &voltags,
                &busy_bays,
                &HashSet::new(),
                self.changer_waits.get(library.serial.as_str()),
            );
            state.managed = if self.library_is_managed(library.serial.as_str()) {
                "rem".to_string()
            } else {
                "foreign".to_string()
            };

            for drive in state.drives.iter_mut() {
                if let Some(tape_uuid) = drive.loaded_tape_uuid.as_deref() {
                    if let Some(tape) = index
                        .get_tape(tape_uuid)
                        .map_err(crate::status_from_state_error)?
                    {
                        if tape.scheme_id.is_some()
                            && tape.highest_protected_ordinal < tape.total_committed_ordinals
                        {
                            drive.open_epoch_start = Some(tape.highest_protected_ordinal);
                            drive.open_epoch_end = Some(tape.total_committed_ordinals);
                        }
                    }
                }
                self.live_status
                    .observe_mount(library.serial.as_str(), drive);
                let bay = drive
                    .element_address
                    .ok_or_else(|| Status::internal("changer-projected drive has no bay"))
                    .and_then(|address| {
                        u16::try_from(address).map_err(|_| {
                            Status::invalid_argument("drive element address overflows u16")
                        })
                    })?;
                // Absent means no open session, which is not session zero.
                drive.session_id = session_ids.get(&bay).cloned();
                // Every arm is handled explicitly. The bug this replaces was a
                // missing `else`: an unresolved bay kept the zero-seeded row and
                // reported an empty identity as though it were a value.
                match self.resolve_drive_at_bay(library.serial.as_str(), bay)? {
                    BayResolution::Resolved(record) => {
                        self.enrich_live_drive(
                            drive,
                            &record,
                            active_clean_run_drive_uuids.contains(&record.drive_uuid),
                        );
                        drive.catalog_state = pb::DriveCatalogState::Cataloged as i32;
                    }
                    BayResolution::Retired(record) => {
                        // Identity and history are reported so the operator can
                        // see WHICH drive is retired in a bay that is still
                        // physically occupied. Selection paths gate on state, so
                        // reporting it here cannot cause it to be used.
                        self.enrich_live_drive(
                            drive,
                            &record,
                            active_clean_run_drive_uuids.contains(&record.drive_uuid),
                        );
                        drive.catalog_state = pb::DriveCatalogState::Retired as i32;
                    }
                    BayResolution::Ambiguous(record) => {
                        self.enrich_live_drive(
                            drive,
                            &record,
                            active_clean_run_drive_uuids.contains(&record.drive_uuid),
                        );
                        drive.catalog_state = pb::DriveCatalogState::Ambiguous as i32;
                    }
                    BayResolution::Uncatalogued => {
                        drive.catalog_state = pb::DriveCatalogState::Uncatalogued as i32;
                    }
                }
            }
            libraries.push(state);
        }

        let operations = index
            .list_operations()
            .map_err(status_from_state_error)?
            .into_iter()
            .filter_map(|operation| {
                Uuid::parse_str(operation.operation_id.as_str())
                    .ok()
                    .map(|operation_id| pb::OperationRef {
                        operation_id: operation_id.as_bytes().to_vec(),
                    })
            })
            .collect::<Vec<_>>();
        let alarms = index
            .list_alarms(false)
            .map_err(status_from_state_error)?
            .into_iter()
            .map(alarm_record_to_proto)
            .collect::<Vec<_>>();
        let snapshot_at_utc = snapshot_at
            .format(&Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string());
        let drive_assignments = self.drive_assignments(&libraries)?;
        let fences = index
            .list_active_tape_io_fences()
            .map_err(status_from_state_error)?;
        let response = pb::GetLiveStatusResponse {
            readiness_holds: readiness_holds(index.list_active_media_readiness_operations(None)),
            library_authority_health: self.library_authority_health(),
            active_tape_io_fence_count: fences.len() as u64,
            active_tape_io_fences: fences
                .into_iter()
                .map(crate::daemon_catalog_services::tape_io_fence_to_proto)
                .collect(),
            libraries,
            operations,
            alarms,
            snapshot_at_utc,
            daemon_epoch: self.daemon_epoch,
            drive_assignments,
            closeout_debt: Vec::new(),
        };
        let mut response = response;
        self.refresh_closeout_surfaces(&mut response)?;
        *self
            .live_status
            .cache
            .write()
            .unwrap_or_else(|err| err.into_inner()) =
            Some((snapshot_at, response.clone(), pool_observation));
        Ok(response)
    }

    pub(crate) fn refresh_live_observations(&self, response: &mut pb::GetLiveStatusResponse) {
        for library_state in &mut response.libraries {
            let library_serial = library_state
                .library
                .as_ref()
                .map(|library| library.library_serial.as_str())
                .unwrap_or_default();
            library_state.changer_wait = self.changer_waits.get(library_serial);
            let session_ids = self.open_session_ids_by_bay(library_serial);
            for drive in &mut library_state.drives {
                // Same source as the fresh build, so a cached response cannot
                // keep naming a session the pool no longer holds.
                drive.session_id = drive
                    .element_address
                    .and_then(|address| u16::try_from(address).ok())
                    .and_then(|bay| session_ids.get(&bay).cloned());
                self.live_status.observe_mount(library_serial, drive);
                self.enrich_live_counters(drive);
            }
        }
    }

    /// Project the live reservation atomics without making them a policy gate.
    pub(crate) fn drive_assignments(
        &self,
        libraries: &[pb::LibraryState],
    ) -> Result<Vec<pb::DriveAssignment>, Status> {
        let Some(drive_pool) = self.drive_pool.as_ref() else {
            return Ok(Vec::new());
        };
        let busy_drives = drive_pool.busy_drives();
        let sessions_by_drive = drive_pool.sessions_by_drive();
        let mut assignments = Vec::new();
        for library_state in libraries {
            let Some(library) = library_state.library.as_ref() else {
                continue;
            };
            if !drive_pool.operates_library(&library.library_serial) {
                continue;
            }
            for drive in &library_state.drives {
                let bay = drive
                    .element_address
                    .ok_or_else(|| Status::internal("changer-projected drive has no bay"))
                    .and_then(|address| {
                        u16::try_from(address).map_err(|_| {
                            Status::invalid_argument("drive element address overflows u16")
                        })
                    })?;
                let drive_key =
                    crate::drive_pool::DriveKey::new(library.library_serial.clone(), bay);
                let is_busy = busy_drives.contains(&drive_key);
                let session = if is_busy {
                    sessions_by_drive.get(&drive_key)
                } else {
                    None
                };
                assignments.push(pb::DriveAssignment {
                    library_serial: library.library_serial.clone(),
                    bay: u32::from(bay),
                    drive_uuid: drive.drive_uuid.clone(),
                    state: if is_busy {
                        pb::drive_assignment::State::DriveAssignmentStateActive as i32
                    } else {
                        pb::drive_assignment::State::DriveAssignmentStateIdle as i32
                    },
                    // Absent means idle, not "session zero".
                    current_session_id: session
                        .map(|(session_id, _)| session_id.as_bytes().to_vec()),
                    // Prefer the session's tape; fall back to whatever the
                    // changer saw seated. If neither knows, say so.
                    loaded_tape_uuid: session
                        .map(|(_, mounted)| mounted.tape_uuid.to_vec())
                        .or_else(|| drive.loaded_tape_uuid.clone()),
                });
            }
        }
        assignments.sort_by(|left, right| {
            (&left.library_serial, left.bay).cmp(&(&right.library_serial, right.bay))
        });
        Ok(assignments)
    }

    pub(crate) fn enrich_live_drive(
        &self,
        drive: &mut pb::Drive,
        record: &remanence_state::DriveRecord,
        cleaning_active: bool,
    ) {
        let drive_uuid = record.drive_uuid.clone();
        drive.drive_uuid = Some(drive_uuid.clone());
        drive.cleaning_due = Some(if record.managed == "foreign" {
            "none".to_string()
        } else {
            record.cleaning_due.clone()
        });
        drive.fenced = Some(record.fenced);
        drive.active_alert_names = if cleaning_active {
            vec!["cleaning".to_string()]
        } else {
            Vec::new()
        };
        self.enrich_live_counters(drive);
        if cleaning_active {
            drive.status = pb::drive::Status::DriveStatusCleaning as i32;
        } else if drive.fenced.unwrap_or(false) || record.fenced {
            drive.status = pb::drive::Status::DriveStatusFenced as i32;
        }
    }

    /// Fill in live counters and transfer telemetry, where they exist.
    ///
    /// Note what this function does NOT have: an `else`. When no counters are
    /// registered for a drive, every telemetry field is simply left as the
    /// projection set it. That used to be zero, so a drive nobody was measuring
    /// reported perfect numbers -- a 0us I/O gap, a flawless cadence -- and an
    /// operator had no way to tell a well-behaved idle drive from one that was
    /// never instrumented. The missing `else` was invisible precisely because
    /// the value it failed to write was already a plausible value.
    ///
    /// Now the projection leaves `None`, so the same missing branch reports
    /// "not measured", which is what was true all along.
    pub(crate) fn enrich_live_counters(&self, drive: &mut pb::Drive) {
        let Some(drive_uuid) = drive.drive_uuid.clone() else {
            return;
        };
        let counters = self
            .live_status
            .drive_counters
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(&drive_uuid)
            .cloned();
        drive.counter_epoch = Some(counters.as_ref().map_or_else(
            || LiveStatusState::counter_epoch(self.daemon_epoch, drive_uuid.as_slice()),
            |counters| counters.counter_epoch,
        ));
        if let Some(counters) = counters {
            drive.lifetime_read_bytes = Some(counters.read_bytes.load(Ordering::Relaxed));
            drive.lifetime_write_bytes = Some(counters.write_bytes.load(Ordering::Relaxed));
            drive.tape_io_staging_ring_buffers = Some(
                counters
                    .tape_io_staging_ring_buffers
                    .load(Ordering::Relaxed) as u32,
            );
            drive.tape_io_effective_batch_blocks = Some(
                counters
                    .tape_io_effective_batch_blocks
                    .load(Ordering::Relaxed) as u32,
            );
            drive.tape_io_gap_p50_us = Some(counters.tape_io_gap_p50_us.load(Ordering::Relaxed));
            drive.tape_io_gap_p95_us = Some(counters.tape_io_gap_p95_us.load(Ordering::Relaxed));
            drive.tape_io_gap_max_us = Some(counters.tape_io_gap_max_us.load(Ordering::Relaxed));
            drive.tape_io_ioctl_p50_us =
                Some(counters.tape_io_ioctl_p50_us.load(Ordering::Relaxed));
            drive.tape_io_ioctl_p95_us =
                Some(counters.tape_io_ioctl_p95_us.load(Ordering::Relaxed));
            drive.tape_io_ioctl_max_us =
                Some(counters.tape_io_ioctl_max_us.load(Ordering::Relaxed));
            drive.tape_io_cadence_us = Some(counters.tape_io_cadence_us.load(Ordering::Relaxed));
            drive.tape_io_effective_feed_bytes_per_second = Some(
                counters
                    .tape_io_effective_feed_bytes_per_second
                    .load(Ordering::Relaxed),
            );
            drive.tape_io_window_feed_bytes_per_second =
                Some(counters.window_feed_bytes_per_second());
        }
    }

    pub(crate) fn index_path(&self) -> PathBuf {
        self.index_path.as_ref().clone()
    }

    pub(crate) fn spool_dir(&self) -> Result<&Path, Status> {
        self.spool_dir
            .as_deref()
            .map(PathBuf::as_path)
            .ok_or_else(|| Status::unavailable("daemon has no write spool (read-only mode)"))
    }

    pub(crate) fn validate_spool_budget(&self, cap_bytes: u64) -> Result<(), Status> {
        let budget_bytes = self
            .spool_budget_bytes
            .ok_or_else(|| Status::unavailable("daemon has no write spool (read-only mode)"))?;
        if cap_bytes > budget_bytes {
            let spool_dir = self
                .spool_dir
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "(unconfigured)".to_string());
            return Err(Status::resource_exhausted(format!(
                "append spool request {cap_bytes} bytes exceeds effective daemon.spool_tmpfs_ram_budget {budget_bytes} bytes for {spool_dir}; overflow-to-disk is not implemented"
            )));
        }
        Ok(())
    }

    /// Admit one append to a disk spool before its spool file is made.
    ///
    /// `Ok(None)` on a memory spool, which this rule does not govern. On a disk spool the
    /// free-space read, the check and the addition to the shared count are one step under
    /// the count's lock; the returned hold releases what it still holds when dropped.
    pub(crate) fn admit_disk_spool(
        &self,
        declared_size_bytes: Option<u64>,
    ) -> Result<Option<crate::append_request::DiskSpoolHold>, Status> {
        let SpoolLimit::Disk {
            reserve_bytes,
            free_bytes,
        } = &self.spool_limit
        else {
            return Ok(None);
        };
        let spool_dir = self.spool_dir()?;
        let declared = declared_size_bytes.unwrap_or(0);
        let mut arriving = crate::append_request::lock_spool_arriving(&self.spool_arriving_bytes);
        let free = free_bytes(spool_dir).map_err(|err| {
            Status::internal(format!(
                "read free space of append spool {}: {err}",
                spool_dir.display()
            ))
        })?;
        let admitted =
            crate::append_request::disk_spool_admits(declared, *reserve_bytes, free, *arriving)
                .then(|| arriving.checked_add(declared))
                .flatten();
        let Some(next_arriving) = admitted else {
            return Err(Status::resource_exhausted(format!(
                "append spool has no room: object of {declared} bytes plus daemon.spool_disk_reserve of {reserve_bytes} bytes exceeds {free} bytes free in {} ({} bytes of other appends still arriving)",
                spool_dir.display(),
                *arriving
            )));
        };
        *arriving = next_arriving;
        drop(arriving);
        Ok(Some(crate::append_request::DiskSpoolHold::new(
            Arc::clone(&self.spool_arriving_bytes),
            declared,
        )))
    }

    pub(crate) fn reserve_io_memory(
        &self,
        bytes: u64,
    ) -> Result<crate::io_memory::IoMemoryPermit, Status> {
        self.io_memory.try_reserve(bytes).ok_or_else(|| {
            Status::resource_exhausted(format!(
                "append spool growth of {bytes} bytes exceeds remaining daemon.io_memory_ceiling capacity; active parity operations [{}]", self.io_memory.active_parity_diagnostics()
            ))
        })
    }

    pub(crate) fn drive_pool(&self) -> Result<&crate::write_owner::DrivePool, Status> {
        self.drive_pool
            .as_ref()
            .ok_or_else(|| Status::unavailable("daemon has no drive pool (read-only mode)"))
    }

    pub(crate) fn pool_config(&self, pool_id: &str) -> Result<TapePoolConfig, Status> {
        let pool_id = pool_id.trim();
        self.pool_configs
            .get(pool_id)
            .cloned()
            .ok_or_else(|| Status::invalid_argument(format!("unknown tape pool {pool_id}")))
    }

    pub(crate) fn reconcile_drive_catalog_from_report(
        &self,
        config: &RemConfig,
        report: &remanence_library::DiscoveryReport,
    ) -> Result<(), Status> {
        let mut index = {
            let mut index = self.catalog.write_handle();
            if let Some(pool) = &self.drive_pool {
                index.set_readiness_observer(pool.readiness_wake.clone());
            }
            index
        };
        observe_drive_catalog_from_libraries(
            &mut index,
            report.libraries.iter(),
            &drive_managed_library_serials(config),
        )
    }

    /// Accept an actual owner request with its caller-computed fingerprint.
    /// The returned writer identity is threaded into registry and actor dispatch.
    pub(crate) fn accept_owner_request(
        &self,
        actor: AuditActor,
        operation_kind: &str,
        subject_kind: &str,
        subject: String,
        fingerprint: [u8; 32],
    ) -> Result<Uuid, Status> {
        if let Some(runtime) = self.catalog.library_runtime() {
            use remanence_state::library_log as lib;
            let actor_fingerprint = crate::catalog_conversion::audit_actor_fingerprint(&actor);
            let (id, _) = runtime
                .accept_operation(
                    crate::operation_source::kind(operation_kind)?,
                    lib::Accepted {
                        actor_fingerprint: actor_fingerprint.as_str().into(),
                        idempotency_key: None,
                        request_fingerprint: fingerprint,
                        subject: Some(subject.as_str().into()),
                    },
                    actor,
                )
                .map_err(|e| Status::failed_precondition(e.to_string()))?;
            return Ok(Uuid::from_bytes(id));
        }
        #[cfg(test)]
        {
            let id = Uuid::new_v4();
            let mut index = self.catalog.write_handle();
            append_operation_audit(
                &mut index,
                self.audit_dir.as_ref(),
                self.audit_fsync,
                &self.audit_append_lock,
                OperationAuditInput {
                    actor,
                    operation_id: id,
                    operation_kind,
                    event: AuditEvent::RequestReceived,
                    subject_kind,
                    subject_id: Some(subject),
                    idempotency_key: None,
                    detail: BTreeMap::new(),
                },
            )?;
            Ok(id)
        }
        #[cfg(not(test))]
        {
            let _ = subject_kind;
            Err(Status::failed_precondition(
                "operation owner requires shared LibraryAuthority",
            ))
        }
    }

    pub(crate) fn record_cancel_requested(
        &self,
        actor: AuditActor,
        operation_id: Uuid,
        operation_kind: &str,
    ) -> Result<(), Status> {
        if let Some(runtime) = self.catalog.library_runtime() {
            use remanence_state::library_log as lib;
            // A daemon readiness wait runs under its readiness operation's id, and no typed
            // operation exists for that id, so a typed `CancelRequested` has nothing to attach
            // to. The cancel is recorded on the readiness chain, which is where it is durable.
            if operation_kind == "media_readiness_wait" {
                return self.record_readiness_wait_cancel(&actor, operation_id);
            }
            return runtime
                .record_operation_event(
                    *operation_id.as_bytes(),
                    crate::operation_source::kind(operation_kind)?,
                    lib::OperationEvent::CancelRequested(lib::Unit),
                    actor,
                )
                .map_err(|e| Status::failed_precondition(e.to_string()));
        }
        #[cfg(test)]
        {
            let mut index = self.catalog.write_handle();
            append_operation_audit(
                &mut index,
                self.audit_dir.as_ref(),
                self.audit_fsync,
                &self.audit_append_lock,
                OperationAuditInput {
                    actor,
                    operation_id,
                    operation_kind,
                    event: AuditEvent::CancelRequested,
                    subject_kind: "operation",
                    subject_id: Some(operation_id.to_string()),
                    idempotency_key: None,
                    detail: BTreeMap::new(),
                },
            )
        }
        #[cfg(not(test))]
        {
            Err(Status::failed_precondition(
                "operation cancellation requires shared LibraryAuthority",
            ))
        }
    }

    /// Record an accepted operator cancel of a daemon readiness wait as an open observation on the
    /// wait's readiness chain, so the cancel is durable even when the wait exits before its next
    /// boundary. The wait records the same observation itself, which is then an exact retry.
    ///
    /// A cancel is a pause: only a row still waiting has one to take. A row the wait has already
    /// settled (a fence, Ready or Released) has nothing to pause, so the cancel records nothing
    /// and the request still succeeds: the flag is set and the wait is ending.
    fn record_readiness_wait_cancel(
        &self,
        actor: &AuditActor,
        operation_id: Uuid,
    ) -> Result<(), Status> {
        let mut index = self.catalog.write_handle();
        let record = index
            .media_readiness_operation(operation_id)
            .map_err(crate::startup_media_readiness::status_from_state_error)?
            .ok_or_else(|| Status::not_found("media-readiness operation not found"))?;
        if !crate::readiness_wait::is_resumable(&record.state) {
            return Ok(());
        }
        let who = match actor {
            AuditActor::System => "system",
            AuditActor::User(name) | AuditActor::Service(name) => name.as_str(),
        };
        let transition = crate::startup_media_readiness::operator_cancel_readiness_transition(
            &record,
            operation_id,
            Some(who),
        );
        match index.record_media_readiness_transition(transition) {
            Ok(_) => Ok(()),
            Err(error) => {
                // The wait may have settled the row between the read and the append; then
                // there is nothing left to pause.
                let settled = index
                    .media_readiness_operation(operation_id)
                    .ok()
                    .flatten()
                    .is_some_and(|row| !crate::readiness_wait::is_resumable(&row.state));
                if settled {
                    Ok(())
                } else {
                    Err(Status::failed_precondition(error.to_string()))
                }
            }
        }
    }

    pub(crate) fn record_operation_failed(
        &self,
        operation_id: Uuid,
        operation_kind: &str,
        error_summary: &str,
    ) -> Result<(), Status> {
        if let Some(runtime) = self.catalog.library_runtime() {
            use remanence_state::library_log as lib;
            return runtime
                .record_operation_event(
                    *operation_id.as_bytes(),
                    crate::operation_source::kind(operation_kind)?,
                    lib::OperationEvent::Failed(lib::Failed {
                        retry: None,
                        refusal_code: None,
                        summary: error_summary.into(),
                    }),
                    AuditActor::System,
                )
                .map_err(|e| Status::failed_precondition(e.to_string()));
        }
        #[cfg(test)]
        {
            let mut index = self.catalog.write_handle();
            let mut detail = BTreeMap::new();
            detail.insert(
                "error_summary".to_string(),
                CborValue::Text(error_summary.to_string()),
            );
            append_operation_audit(
                &mut index,
                self.audit_dir.as_ref(),
                self.audit_fsync,
                &self.audit_append_lock,
                OperationAuditInput {
                    actor: AuditActor::System,
                    operation_id,
                    operation_kind,
                    event: AuditEvent::OperationFailed,
                    subject_kind: "operation",
                    subject_id: Some(operation_id.to_string()),
                    idempotency_key: None,
                    detail,
                },
            )
        }
        #[cfg(not(test))]
        {
            Err(Status::failed_precondition(
                "operation failure requires shared LibraryAuthority",
            ))
        }
    }

    #[cfg(test)]
    pub(crate) fn record_alarm_acked(
        &self,
        actor: AuditActor,
        condition_key: &str,
    ) -> Result<(), Status> {
        let mut index = self.catalog.write_handle();
        append_operation_audit(
            &mut index,
            self.audit_dir.as_ref(),
            self.audit_fsync,
            &self.audit_append_lock,
            OperationAuditInput {
                actor,
                operation_id: Uuid::new_v4(),
                operation_kind: "ack_alarm",
                event: AuditEvent::AlarmAcked,
                subject_kind: "alarm",
                subject_id: Some(condition_key.to_string()),
                idempotency_key: None,
                detail: BTreeMap::new(),
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn record_drive_audit(
        &self,
        actor: AuditActor,
        event: AuditEvent,
        drive_uuid: &[u8],
        detail: BTreeMap<String, CborValue>,
    ) -> Result<(), Status> {
        let mut index = self.catalog.write_handle();
        append_operation_audit(
            &mut index,
            self.audit_dir.as_ref(),
            self.audit_fsync,
            &self.audit_append_lock,
            OperationAuditInput {
                actor,
                operation_id: Uuid::new_v4(),
                operation_kind: "drive_stewardship",
                event,
                subject_kind: "drive",
                subject_id: Some(bytes_to_hex(drive_uuid)),
                idempotency_key: None,
                detail,
            },
        )
    }
}
