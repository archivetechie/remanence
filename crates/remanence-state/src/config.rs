//! Operator configuration loading and validation.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{de, Deserialize, Deserializer, Serialize};

use crate::error::StateError;

/// Default fixed tape block size for newly initialized tapes.
pub const DEFAULT_TAPE_BLOCK_SIZE_BYTES: u64 = 256 * 1024;

/// Default fixed ceiling shared by append spools and read reservoirs.
pub const DEFAULT_IO_MEMORY_CEILING_BYTES: u64 = 24 * 1024 * 1024 * 1024;
/// Default room a disk spool requires beyond an object's declared size.
pub const DEFAULT_SPOOL_DISK_RESERVE_BYTES: u64 = 1024 * 1024 * 1024;
/// Default target size of one overlap append's receive ring.
pub const DEFAULT_APPEND_RING_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Default limit on client inactivity while receiving an append stream.
pub const DEFAULT_APPEND_INGRESS_IDLE_SECS: u64 = 300;
/// Graceful shutdown budget before stopping new session drive commands.
pub const DEFAULT_SHUTDOWN_CLOSE_DEADLINE_SECS: u64 = 300;
/// Age at which uncovered parity debt raises an operator notification.
pub const DEFAULT_CLOSEOUT_ALARM_AFTER_SECS: u64 = 259200;
/// Default target size of one restore stream's read reservoir.
pub const DEFAULT_READ_RESERVOIR_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Default ranged-read device-position proof cadence.
pub const DEFAULT_RANGED_POSITION_CHECK_BYTES: u64 = 256 * 1024 * 1024;
/// Default delay before an idle library drive is rewound and unloaded.
pub const DEFAULT_DRIVE_IDLE_UNLOAD_SECONDS: u64 = 300;
/// Default bound on waiting out a transient changer not-ready MOVE failure.
pub const DEFAULT_CHANGER_NOT_READY_WAIT_SECONDS: u64 = 600;
/// Largest accepted `daemon.changer_not_ready_wait_seconds`.
pub const MAX_CHANGER_NOT_READY_WAIT_SECONDS: u64 = 3600;
/// Default byte threshold for a batched filemark checkpoint.
pub const DEFAULT_CHECKPOINT_MAX_BYTES: u64 = 32 * 1024 * 1024 * 1024;
/// Default object threshold for a batched filemark checkpoint.
pub const DEFAULT_CHECKPOINT_MAX_OBJECTS: u64 = 200;
/// Default age threshold for a batched filemark checkpoint.
pub const DEFAULT_CHECKPOINT_MAX_AGE_SECONDS: u64 = 300;

/// Top-level Remanence daemon configuration.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RemConfig {
    /// Saved home-mode selection used by `rem setup` and shared-verb routing.
    #[serde(default)]
    pub home: Option<HomeConfig>,
    /// Daemon-wide settings.
    pub daemon: DaemonConfig,
    /// Allowed tape libraries.
    #[serde(default)]
    pub libraries: Vec<LibraryConfig>,
    /// Explicit serial pins for standalone ownership on partially discoverable hosts.
    #[serde(default)]
    pub standalone_drives: Vec<StandaloneDriveConfig>,
    /// Operator-defined tape eligibility pools.
    #[serde(default)]
    pub tape_pools: Vec<TapePoolConfig>,
    /// Barcode-prefix rules that derive tape pool membership from voltags.
    #[serde(default)]
    pub tape_pool_rules: Vec<TapePoolRuleConfig>,
    /// Drive stewardship collection settings.
    #[serde(default)]
    pub drives: DrivesConfig,
    /// Cleaning policy settings.
    #[serde(default)]
    pub cleaning: CleaningConfig,
    /// Live-status serving settings.
    #[serde(default)]
    pub livestatus: LiveStatusConfig,
    /// Tape I/O batching and position-proof settings.
    #[serde(default)]
    pub tape_io: TapeIoConfig,
    /// Full tape verification route.
    #[serde(default)]
    pub verification: VerificationConfig,
    /// Layer 3c journal settings.
    pub journal: JournalConfig,
    /// Library-log settings under the compatibility `[audit]` table.
    pub audit: AuditConfig,
    /// Rebuildable SQLite index settings.
    pub index: IndexConfig,
    /// Rebuildable tape-catalog cache settings.
    pub cache: CacheConfig,
}

/// Daemon full-verification scheduling. Unknown route names fail deserialization.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VerificationConfig {
    /// The walk remains the default until operators opt into one forward pass.
    #[serde(default)]
    pub route: remanence_parity::VerificationRoute,
}

/// Home-mode defaults; `rem setup` saves the selected drive serial here.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HomeConfig {
    /// VPD serial of the selected standalone drive.
    pub drive_serial: Option<String>,
}

/// Daemon-wide settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    /// Root directory for mutable daemon state.
    pub state_dir: PathBuf,
    /// Directory for pre-commit append spool files. Absent → `<state_dir>/spool`.
    #[serde(default)]
    pub spool_dir: Option<PathBuf>,
    /// Allowed directories for finished local objects. Empty disables local ingestion.
    #[serde(default)]
    pub local_source_roots: Vec<PathBuf>,
    /// Required operator acknowledgment when `spool_dir` is RAM-backed tmpfs.
    #[serde(default, deserialize_with = "deserialize_optional_byte_size")]
    pub spool_tmpfs_ram_budget: Option<u64>,
    /// Room required beyond an object's declared size before a disk spool admits it.
    #[serde(
        default = "default_spool_disk_reserve",
        deserialize_with = "deserialize_byte_size"
    )]
    pub spool_disk_reserve: u64,
    /// Fixed aggregate budget for spool, overlap-ring, and read-reservoir memory.
    #[serde(
        default = "default_io_memory_ceiling",
        deserialize_with = "deserialize_byte_size"
    )]
    pub io_memory_ceiling: u64,
    /// Append receive strategy. Qualifying large objects use overlap by default.
    #[serde(default)]
    pub append_staging_mode: AppendStagingMode,
    /// Target byte capacity of one overlap append receive ring.
    #[serde(
        default = "default_append_ring_bytes",
        deserialize_with = "deserialize_byte_size"
    )]
    pub append_ring_bytes: u64,
    /// Minimum declared size for overlap; absent uses the configured ring capacity.
    #[serde(default, deserialize_with = "deserialize_optional_byte_size")]
    pub append_overlap_min_bytes: Option<u64>,
    /// Start or resume tape submission at this ring occupancy percentage.
    #[serde(default = "default_append_ring_high_pct")]
    pub append_ring_high_pct: u8,
    /// Pause tape submission at this ring occupancy percentage.
    #[serde(default = "default_append_ring_low_pct")]
    pub append_ring_low_pct: u8,
    /// Maximum pending logical bytes before a batched checkpoint barrier.
    #[serde(
        default = "default_checkpoint_max_bytes",
        deserialize_with = "deserialize_byte_size"
    )]
    pub checkpoint_max_bytes: u64,
    /// Maximum pending objects before a batched checkpoint barrier.
    #[serde(default = "default_checkpoint_max_objects")]
    pub checkpoint_max_objects: u64,
    /// Maximum age of the oldest pending object before a barrier is requested.
    #[serde(default = "default_checkpoint_max_age_seconds")]
    pub checkpoint_max_age_seconds: u64,
    /// Write-session idle-close interval after an automatic age-triggered checkpoint.
    /// The session closes if no append follows before it expires. Opening a session
    /// or taking a client-, size- or count-triggered checkpoint starts no idle timer.
    /// Read sessions have no idle timeout; append-stream stalls use append_ingress_idle_secs.
    pub default_idle_timeout_seconds: u64,
    /// Client inactivity limit; counts only waits for append messages, excluding backpressure.
    #[serde(default = "default_append_ingress_idle_secs")]
    pub append_ingress_idle_secs: u64,
    /// Shared graceful shutdown budget for final barriers and session endings.
    #[serde(default = "default_shutdown_close_deadline_secs")]
    pub shutdown_close_deadline_secs: u64,
    /// Notify once per debt age when uncovered parity remains this long.
    #[serde(default = "default_closeout_alarm_after_secs")]
    pub closeout_alarm_after_secs: u64,
    /// Delay before a seated cartridge in an idle drive is returned home.
    /// Zero keeps idle cartridges seated until eviction or explicit unload.
    /// Graceful shutdown leaves cartridges seated; startup restarts the idle timer.
    #[serde(default = "default_drive_idle_unload_seconds")]
    pub drive_idle_unload_seconds: u64,
    /// Longest wait for a changer MOVE MEDIUM that failed because the library
    /// was transiently not ready (an open magazine or door) before the move
    /// fails. Zero fails such a move at once.
    #[serde(default = "default_changer_not_ready_wait_seconds")]
    pub changer_not_ready_wait_seconds: u64,
    /// Whether state-changing operations must be rejected.
    #[serde(default)]
    pub read_only: bool,
    /// Unix-domain socket the daemon listens on (dev transport). Absent →
    /// `<state_dir>/rem.sock`.
    #[serde(default)]
    pub socket_path: Option<PathBuf>,
    /// TCP listen address for the mTLS endpoint, e.g. "0.0.0.0:8443".
    /// Requires `tls`. Absent means Unix socket only.
    #[serde(default)]
    pub listen: Option<String>,
    /// Mutual-TLS material for the TCP listener. Requires `listen`.
    #[serde(default)]
    pub tls: Option<DaemonTlsConfig>,
}

/// Daemon policy for Layer 5 append receive staging.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AppendStagingMode {
    /// Receive the complete object into the legacy spool before tape writing.
    Serial,
    /// Use a bounded live receive ring when the caller supplies every proof.
    #[default]
    Overlap,
}

impl DaemonConfig {
    /// Resolve the overlap threshold against this daemon's ring capacity.
    pub fn append_overlap_min_bytes(&self) -> u64 {
        self.append_overlap_min_bytes
            .unwrap_or(self.append_ring_bytes)
    }

    /// Resolve the listen socket: explicit `socket_path`, else `<state_dir>/rem.sock`.
    pub fn socket_path_or_default(&self) -> PathBuf {
        self.socket_path
            .clone()
            .unwrap_or_else(|| self.state_dir.join("rem.sock"))
    }

    /// Resolve the append spool directory: explicit `spool_dir`, else `<state_dir>/spool`.
    pub fn spool_dir_or_default(&self) -> PathBuf {
        self.spool_dir
            .clone()
            .unwrap_or_else(|| self.state_dir.join("spool"))
    }
}

/// Server-side mutual-TLS material for the daemon's TCP listener.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DaemonTlsConfig {
    /// Server identity certificate PEM.
    pub cert: PathBuf,
    /// Server private key PEM.
    pub key: PathBuf,
    /// CA PEM whose signature a client certificate must carry.
    pub client_ca: PathBuf,
}

/// Per-library operator allowlist entry.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LibraryConfig {
    /// Library serial number.
    pub serial: String,
    /// Whether derived drive identity is allowed for this explicit library.
    #[serde(default)]
    pub allow_derived_drive_identity: bool,
}

/// Operator assertion of standalone ownership, never a library bay mapping.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StandaloneDriveConfig {
    /// VPD 0x80 drive serial.
    pub serial: String,
}

/// Operator-defined pool for tape eligibility and placement by an orchestrator.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TapePoolConfig {
    /// Default parity geometry for new standalone cartridges.
    #[serde(default)]
    pub scheme: Option<String>,
    /// Stable daemon-local pool id.
    pub id: String,
    /// Optional human-readable label.
    pub display_name: Option<String>,
    /// Optional copy segregation axis, such as `copy-a`.
    pub copy_class: Option<String>,
    /// Optional content segregation axis, such as `camera`.
    pub content_class: Option<String>,
    /// Within-pool tape-selection policy.
    #[serde(default)]
    pub selection_policy: PoolSelectionPolicyName,
    /// Fill target. Tapes are sealed when actual used bytes reach this fraction.
    #[serde(default = "default_watermark_low")]
    pub watermark_low: f64,
    /// Usable capacity cap, below physical end-of-media.
    #[serde(default = "default_watermark_high")]
    pub watermark_high: f64,
    /// Optional conservative capacity basis. When set, it must be nonzero and
    /// strictly below each selected cartridge's detected raw capacity.
    #[serde(
        default,
        rename = "capacity_cap",
        deserialize_with = "deserialize_optional_byte_size"
    )]
    pub capacity_cap_bytes: Option<u64>,
    /// Fixed tape block size to record when initializing fresh tapes in this pool.
    #[serde(
        default = "default_tape_block_size",
        rename = "block_size",
        deserialize_with = "deserialize_byte_size"
    )]
    pub block_size_bytes: u64,
    /// An orchestrator's declared minimum object/bundle floor in bytes.
    #[serde(
        default,
        rename = "min_object_size",
        deserialize_with = "deserialize_byte_size"
    )]
    pub min_object_size_bytes: u64,
}

/// Configured within-pool tape-selection policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PoolSelectionPolicyName {
    /// Default two-tier complete-or-fill policy.
    #[default]
    CompleteOrFill,
    /// Compatibility first-fit-by-barcode policy.
    FillOldest,
}

impl Serialize for PoolSelectionPolicyName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl PoolSelectionPolicyName {
    /// Return the stable config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CompleteOrFill => "complete-or-fill",
            Self::FillOldest => "fill-oldest",
        }
    }
}

impl<'de> Deserialize<'de> for PoolSelectionPolicyName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.trim() {
            "complete-or-fill" => Ok(Self::CompleteOrFill),
            "fill-oldest" => Ok(Self::FillOldest),
            other => Err(de::Error::custom(format!(
                "unknown selection_policy {other:?}; expected complete-or-fill or fill-oldest"
            ))),
        }
    }
}

/// Barcode-prefix rule that derives one tape's pool from its voltag.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TapePoolRuleConfig {
    /// Barcode prefix to match. Longest matching prefix wins.
    pub prefix: String,
    /// Pool id from `[[tape_pools]]`.
    pub pool_id: String,
}

/// Drive stewardship collection settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct DrivesConfig {
    /// Library serials Remanence may actively manage. Empty means daemon-operated libraries.
    pub managed_libraries: Vec<String>,
    /// Cadence for foreign-drive error-counter polling.
    pub foreign_counter_poll: String,
    /// Opt-in to foreign TapeAlert page reads.
    pub foreign_tapealert: bool,
    /// Managed-drive liveness heartbeat cadence.
    pub heartbeat: String,
    /// Consecutive missed snapshots before raising an alarm.
    pub snapshot_miss_alarm: u32,
}

impl Default for DrivesConfig {
    fn default() -> Self {
        Self {
            managed_libraries: Vec::new(),
            foreign_counter_poll: "60m".to_string(),
            foreign_tapealert: false,
            heartbeat: "1h".to_string(),
            snapshot_miss_alarm: 3,
        }
    }
}

/// Cleaning policy settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CleaningConfig {
    /// Whether automatic cleaning is enabled.
    pub auto: bool,
    /// Voltag prefixes considered cleaning cartridges.
    pub voltag_prefixes: Vec<String>,
    /// Warning threshold for cartridge use count.
    pub use_warn: u32,
    /// Maximum cleaning run duration.
    pub complete_timeout: String,
    /// Minimum plausible completed cleaning-cycle duration.
    pub min_cycle_duration: String,
    /// Minimum interval between automatic cleans for one drive.
    pub min_interval: String,
    /// Weekly automatic-cleaning cap per drive.
    pub weekly_cap: u32,
}

impl Default for CleaningConfig {
    fn default() -> Self {
        Self {
            auto: true,
            voltag_prefixes: vec!["CLN".to_string()],
            use_warn: 45,
            complete_timeout: "10m".to_string(),
            min_cycle_duration: "60s".to_string(),
            min_interval: "12h".to_string(),
            weekly_cap: 4,
        }
    }
}

/// Live-status serving settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct LiveStatusConfig {
    /// Minimum poll interval enforced by the daemon.
    pub min_poll_interval: String,
    /// Foreign changer inventory poll cadence while live-status clients are active.
    pub foreign_changer_poll: String,
    /// Recency lease defining an active live-status consumer.
    pub foreign_poll_lease: String,
}

impl Default for LiveStatusConfig {
    fn default() -> Self {
        Self {
            min_poll_interval: "250ms".to_string(),
            foreign_changer_poll: "60s".to_string(),
            foreign_poll_lease: "5m".to_string(),
        }
    }
}

/// Tape I/O batching and position-proof settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct TapeIoConfig {
    /// Number of page-aligned buffers in each active drive's staging ring.
    pub staging_ring_buffers: u32,
    /// Requested fixed records per WRITE(6), before sg/HBA clamping.
    pub write_batch_blocks: u32,
    /// Requested fixed records per READ(6), before sg/HBA clamping.
    pub read_batch_blocks: u32,
    /// Drift tripwire cadence in bytes. Zero disables mid-stream checks.
    #[serde(deserialize_with = "deserialize_byte_size")]
    pub position_check_bytes: u64,
    /// Target byte capacity of one restore stream's host-RAM reservoir.
    #[serde(deserialize_with = "deserialize_byte_size")]
    pub read_reservoir_bytes: u64,
    /// Stop issuing reads at this percentage of effective reservoir capacity.
    pub read_reservoir_high_pct: u8,
    /// Resume issuing reads at this percentage of effective reservoir capacity.
    pub read_reservoir_low_pct: u8,
    /// Device-position proof cadence for hash-less ranged reads.
    #[serde(deserialize_with = "deserialize_byte_size")]
    pub position_check_bytes_ranged: u64,
}

impl Default for TapeIoConfig {
    fn default() -> Self {
        Self {
            staging_ring_buffers: remanence_library::DEFAULT_TAPE_IO_STAGING_RING_BUFFERS,
            write_batch_blocks: remanence_library::DEFAULT_TAPE_IO_BATCH_BLOCKS,
            read_batch_blocks: remanence_library::DEFAULT_TAPE_IO_BATCH_BLOCKS,
            position_check_bytes: remanence_library::DEFAULT_TAPE_IO_POSITION_CHECK_BYTES,
            read_reservoir_bytes: DEFAULT_READ_RESERVOIR_BYTES,
            read_reservoir_high_pct: 90,
            read_reservoir_low_pct: 25,
            position_check_bytes_ranged: DEFAULT_RANGED_POSITION_CHECK_BYTES,
        }
    }
}

const fn default_io_memory_ceiling() -> u64 {
    DEFAULT_IO_MEMORY_CEILING_BYTES
}

const fn default_spool_disk_reserve() -> u64 {
    DEFAULT_SPOOL_DISK_RESERVE_BYTES
}

const fn default_append_ring_bytes() -> u64 {
    DEFAULT_APPEND_RING_BYTES
}

const fn default_closeout_alarm_after_secs() -> u64 {
    DEFAULT_CLOSEOUT_ALARM_AFTER_SECS
}

const fn default_shutdown_close_deadline_secs() -> u64 {
    DEFAULT_SHUTDOWN_CLOSE_DEADLINE_SECS
}

const fn default_append_ingress_idle_secs() -> u64 {
    DEFAULT_APPEND_INGRESS_IDLE_SECS
}

const fn default_append_ring_high_pct() -> u8 {
    90
}

const fn default_append_ring_low_pct() -> u8 {
    25
}

const fn default_drive_idle_unload_seconds() -> u64 {
    DEFAULT_DRIVE_IDLE_UNLOAD_SECONDS
}

const fn default_changer_not_ready_wait_seconds() -> u64 {
    DEFAULT_CHANGER_NOT_READY_WAIT_SECONDS
}

const fn default_checkpoint_max_bytes() -> u64 {
    DEFAULT_CHECKPOINT_MAX_BYTES
}

const fn default_checkpoint_max_objects() -> u64 {
    DEFAULT_CHECKPOINT_MAX_OBJECTS
}

const fn default_checkpoint_max_age_seconds() -> u64 {
    DEFAULT_CHECKPOINT_MAX_AGE_SECONDS
}

/// Layer 3c journal configuration.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JournalConfig {
    /// Directory containing native per-tape authority logs.
    pub dir: PathBuf,
    /// Whether startup rejects untrusted flush volumes.
    #[serde(default = "default_require_trusted_volume")]
    pub require_trusted_volume: bool,
}

/// Library-log configuration under the compatibility `[audit]` table.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuditConfig {
    /// Directory containing `*.remlib` segments and library-log lock/fence markers.
    pub dir: PathBuf,
    /// Controls sync for legacy audit appends. Library-log records always sync
    /// before returning, regardless of this compatibility setting.
    #[serde(default = "default_true")]
    pub fsync: bool,
    /// Accepted and range-validated; production does not read this setting.
    #[serde(default = "default_clock_forward_tolerance_seconds")]
    pub clock_forward_tolerance_seconds: u64,
}

/// SQLite projection configuration.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IndexConfig {
    /// Path to the rebuildable SQLite index file.
    pub sqlite_path: PathBuf,
}

/// Rebuildable cache configuration.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    /// Directory containing per-tape catalog cache files.
    pub tape_catalog_dir: PathBuf,
}

fn default_require_trusted_volume() -> bool {
    true
}

fn default_true() -> bool {
    true
}

fn default_clock_forward_tolerance_seconds() -> u64 {
    300
}

fn default_watermark_low() -> f64 {
    0.92
}

fn default_watermark_high() -> f64 {
    0.97
}

fn default_tape_block_size() -> u64 {
    DEFAULT_TAPE_BLOCK_SIZE_BYTES
}

/// Load and validate a TOML configuration file.
pub fn load_config(path: impl AsRef<Path>) -> Result<RemConfig, StateError> {
    let path = path.as_ref();
    let text =
        fs::read_to_string(path).map_err(|err| StateError::io_at("read config", path, err))?;
    parse_config_toml(&text)
}

/// Parse and validate a TOML configuration string.
pub fn parse_config_toml(text: &str) -> Result<RemConfig, StateError> {
    let document: toml::Value =
        toml::from_str(text).map_err(|err| StateError::ConfigInvalid(err.to_string()))?;
    if document
        .get("daemon")
        .and_then(toml::Value::as_table)
        .is_some_and(|daemon| daemon.contains_key("checkpoint_mode"))
    {
        return Err(StateError::ConfigInvalid(
            "checkpoint_mode was removed 2026-07-21; batched is the only mode".to_string(),
        ));
    }
    if let Some(tape_io) = document.get("tape_io").and_then(toml::Value::as_table) {
        for removed in ["pipelined_submission", "legacy_single_block"] {
            if tape_io.contains_key(removed) {
                return Err(StateError::ConfigInvalid(format!(
                    "tape_io.{removed} was removed; the pipelined fixed-block path is now the only tape I/O path"
                )));
            }
        }
    }
    let config: RemConfig =
        toml::from_str(text).map_err(|err| StateError::ConfigInvalid(err.to_string()))?;
    validate_config(&config)?;
    Ok(config)
}

/// Validate a parsed configuration.
pub fn validate_config(config: &RemConfig) -> Result<(), StateError> {
    require_absolute("daemon.state_dir", &config.daemon.state_dir)?;
    if let Some(spool_dir) = &config.daemon.spool_dir {
        require_absolute("daemon.spool_dir", spool_dir)?;
    }
    for root in &config.daemon.local_source_roots {
        require_absolute("daemon.local_source_roots", root)?;
    }
    if let Some(socket_path) = &config.daemon.socket_path {
        require_absolute("daemon.socket_path", socket_path)?;
    }
    match (&config.daemon.listen, &config.daemon.tls) {
        (Some(listen), Some(tls)) => {
            listen.parse::<std::net::SocketAddr>().map_err(|_| {
                StateError::ConfigInvalid(format!(
                    "daemon.listen {listen:?} must be a valid socket address (e.g. 0.0.0.0:8443)"
                ))
            })?;
            require_absolute("daemon.tls.cert", &tls.cert)?;
            require_absolute("daemon.tls.key", &tls.key)?;
            require_absolute("daemon.tls.client_ca", &tls.client_ca)?;
        }
        (None, None) => {}
        _ => {
            return Err(StateError::ConfigInvalid(
                "daemon.listen and daemon.tls must be set together".to_string(),
            ));
        }
    }
    require_absolute("journal.dir", &config.journal.dir)?;
    require_absolute("audit.dir", &config.audit.dir)?;
    require_absolute("index.sqlite_path", &config.index.sqlite_path)?;
    require_absolute("cache.tape_catalog_dir", &config.cache.tape_catalog_dir)?;

    if config.daemon.default_idle_timeout_seconds == 0 {
        return Err(StateError::ConfigInvalid(
            "daemon.default_idle_timeout_seconds must be non-zero".to_string(),
        ));
    }
    if config.daemon.closeout_alarm_after_secs == 0 {
        return Err(StateError::ConfigInvalid(
            "daemon.closeout_alarm_after_secs must be greater than zero".to_string(),
        ));
    }
    if config.daemon.shutdown_close_deadline_secs == 0 {
        return Err(StateError::ConfigInvalid(
            "daemon.shutdown_close_deadline_secs must be non-zero".to_string(),
        ));
    }
    if config.daemon.append_ingress_idle_secs == 0 {
        return Err(StateError::ConfigInvalid(
            "daemon.append_ingress_idle_secs must be non-zero".to_string(),
        ));
    }
    if config.daemon.changer_not_ready_wait_seconds > MAX_CHANGER_NOT_READY_WAIT_SECONDS {
        return Err(StateError::ConfigInvalid(format!(
            "daemon.changer_not_ready_wait_seconds must be at most {MAX_CHANGER_NOT_READY_WAIT_SECONDS}"
        )));
    }
    if config.daemon.spool_tmpfs_ram_budget == Some(0) {
        return Err(StateError::ConfigInvalid(
            "daemon.spool_tmpfs_ram_budget must be non-zero when set".to_string(),
        ));
    }
    if config.daemon.io_memory_ceiling == 0 {
        return Err(StateError::ConfigInvalid(
            "daemon.io_memory_ceiling must be non-zero".to_string(),
        ));
    }
    if config.daemon.append_ring_bytes == 0 {
        return Err(StateError::ConfigInvalid(
            "daemon.append_ring_bytes must be non-zero".to_string(),
        ));
    }
    if config.daemon.append_staging_mode == AppendStagingMode::Overlap
        && config.daemon.append_ring_bytes > config.daemon.io_memory_ceiling
    {
        return Err(StateError::ConfigInvalid(
            "daemon.append_ring_bytes must not exceed daemon.io_memory_ceiling".into(),
        ));
    }
    if config.daemon.append_overlap_min_bytes() < 1024 * 1024 {
        let setting = if config.daemon.append_overlap_min_bytes.is_some() {
            "append_overlap_min_bytes"
        } else {
            "append_ring_bytes"
        };
        return Err(StateError::ConfigInvalid(format!(
            "daemon.{setting} must be at least one slab (1 MiB)"
        )));
    }
    if config.daemon.append_ring_low_pct == 0
        || config.daemon.append_ring_low_pct >= config.daemon.append_ring_high_pct
        || config.daemon.append_ring_high_pct > 100
    {
        return Err(StateError::ConfigInvalid(
            "daemon append ring watermarks require 0 < low < high <= 100".to_string(),
        ));
    }
    if config.daemon.checkpoint_max_bytes == 0 {
        return Err(StateError::ConfigInvalid(
            "daemon.checkpoint_max_bytes must be non-zero".to_string(),
        ));
    }
    if config.daemon.checkpoint_max_objects == 0 {
        return Err(StateError::ConfigInvalid(
            "daemon.checkpoint_max_objects must be non-zero".to_string(),
        ));
    }
    if config.daemon.checkpoint_max_age_seconds == 0 {
        return Err(StateError::ConfigInvalid(
            "daemon.checkpoint_max_age_seconds must be non-zero".to_string(),
        ));
    }
    if config
        .daemon
        .spool_tmpfs_ram_budget
        .is_some_and(|budget| budget > config.daemon.io_memory_ceiling)
    {
        return Err(StateError::ConfigInvalid(
            "daemon.spool_tmpfs_ram_budget must not exceed daemon.io_memory_ceiling".to_string(),
        ));
    }
    if config.audit.clock_forward_tolerance_seconds > i64::MAX as u64 {
        return Err(StateError::ConfigInvalid(
            "audit.clock_forward_tolerance_seconds is too large".to_string(),
        ));
    }
    if config.tape_io.write_batch_blocks == 0 {
        return Err(StateError::ConfigInvalid(
            "tape_io.write_batch_blocks must be non-zero".to_string(),
        ));
    }
    if config.tape_io.read_batch_blocks == 0 {
        return Err(StateError::ConfigInvalid(
            "tape_io.read_batch_blocks must be non-zero".to_string(),
        ));
    }
    if config.tape_io.read_reservoir_bytes == 0
        || config.tape_io.read_reservoir_bytes > config.daemon.io_memory_ceiling
    {
        return Err(StateError::ConfigInvalid(
            "tape_io.read_reservoir_bytes must be non-zero and not exceed daemon.io_memory_ceiling"
                .to_string(),
        ));
    }
    if config.tape_io.read_reservoir_low_pct == 0
        || config.tape_io.read_reservoir_low_pct >= config.tape_io.read_reservoir_high_pct
        || config.tape_io.read_reservoir_high_pct > 100
    {
        return Err(StateError::ConfigInvalid(
            "tape_io reservoir watermarks require 0 < read_reservoir_low_pct < read_reservoir_high_pct <= 100"
                .to_string(),
        ));
    }
    if config.tape_io.position_check_bytes_ranged == 0 {
        return Err(StateError::ConfigInvalid(
            "tape_io.position_check_bytes_ranged must be non-zero".to_string(),
        ));
    }
    if !(remanence_library::MIN_TAPE_IO_STAGING_RING_BUFFERS
        ..=remanence_library::MAX_TAPE_IO_STAGING_RING_BUFFERS)
        .contains(&config.tape_io.staging_ring_buffers)
    {
        return Err(StateError::ConfigInvalid(format!(
            "tape_io.staging_ring_buffers must be in {}..={}",
            remanence_library::MIN_TAPE_IO_STAGING_RING_BUFFERS,
            remanence_library::MAX_TAPE_IO_STAGING_RING_BUFFERS,
        )));
    }

    let mut serials = HashSet::new();
    for library in &config.libraries {
        let serial = library.serial.trim();
        if serial.is_empty() {
            return Err(StateError::ConfigInvalid(
                "library serial must not be empty".to_string(),
            ));
        }
        if !serials.insert(serial.to_string()) {
            return Err(StateError::ConfigInvalid(format!(
                "duplicate library serial {serial}"
            )));
        }
    }

    let mut pool_ids = HashSet::new();
    for pool in &config.tape_pools {
        if let Some(scheme) = &pool.scheme {
            remanence_parity::parse_parity_arg(scheme)
                .map_err(|e| StateError::ConfigInvalid(format!("pool {} scheme: {e}", pool.id)))?;
        }
        let pool_id = validate_pool_id(pool.id.as_str())?;
        validate_block_size(pool.block_size_bytes)
            .map_err(|error| StateError::ConfigInvalid(format!("tape pool {pool_id} {error}")))?;
        validate_tape_pool_selection_config(pool)?;
        if !pool_ids.insert(pool_id.to_string()) {
            return Err(StateError::ConfigInvalid(format!(
                "duplicate tape pool id {pool_id}"
            )));
        }
    }
    validate_tape_pool_rules(&config.tape_pool_rules, &pool_ids)?;

    validate_trusted_volume_paths(config)?;

    Ok(())
}

/// Derive a tape pool from a barcode using longest-prefix matching.
///
/// Prefix and voltag matching is ASCII case-insensitive. Validation rejects
/// duplicate normalized prefixes, so ties are not meaningful for valid config.
pub fn derive_tape_pool_from_voltag<'a>(
    voltag: &str,
    rules: &'a [TapePoolRuleConfig],
) -> Option<&'a str> {
    tape_pool_rule_for_voltag(voltag, rules).map(|r| r.pool_id.as_str())
}

/// Select the longest matching barcode rule with the same normalization as provisioning.
pub(crate) fn tape_pool_rule_for_voltag<'a>(
    voltag: &str,
    rules: &'a [TapePoolRuleConfig],
) -> Option<&'a TapePoolRuleConfig> {
    let voltag = normalize_rule_match_text(voltag)?;
    rules
        .iter()
        .filter_map(|rule| {
            let prefix = normalize_rule_match_text(&rule.prefix)?;
            voltag
                .starts_with(prefix.as_str())
                .then_some((prefix.len(), rule))
        })
        .max_by_key(|(prefix_len, _)| *prefix_len)
        .map(|(_, rule)| rule)
}

/// Validate a configured fixed tape block size.
pub fn validate_block_size(block_size_bytes: u64) -> Result<(), String> {
    const ALLOWED: [u64; 3] = [256 * 1024, 512 * 1024, 1024 * 1024];
    if !ALLOWED.contains(&block_size_bytes) {
        return Err("block_size must be one of 256KiB, 512KiB, or 1MiB".to_string());
    }
    Ok(())
}

/// Validate the static, capacity-independent selection settings for one pool.
pub fn validate_tape_pool_selection_config(pool: &TapePoolConfig) -> Result<(), StateError> {
    validate_watermark("watermark_low", pool.watermark_low)?;
    validate_watermark("watermark_high", pool.watermark_high)?;
    if pool.watermark_low.partial_cmp(&pool.watermark_high) != Some(std::cmp::Ordering::Less) {
        return Err(StateError::ConfigInvalid(format!(
            "tape pool {} requires 0 < watermark_low < watermark_high <= 1",
            pool.id
        )));
    }
    if pool.capacity_cap_bytes == Some(0) {
        return Err(StateError::ConfigInvalid(format!(
            "tape pool {} capacity_cap must be greater than zero",
            pool.id
        )));
    }
    Ok(())
}

fn validate_tape_pool_rules(
    rules: &[TapePoolRuleConfig],
    pool_ids: &HashSet<String>,
) -> Result<(), StateError> {
    let mut prefixes = HashMap::new();
    for rule in rules {
        let prefix = validate_tape_pool_rule_prefix(&rule.prefix)?;
        let pool_id = validate_pool_id(rule.pool_id.as_str())?;
        if !pool_ids.contains(pool_id) {
            return Err(StateError::ConfigInvalid(format!(
                "tape pool rule prefix {prefix:?} references unknown pool id {pool_id}"
            )));
        }
        if let Some(existing_pool) = prefixes.insert(prefix.to_string(), pool_id.to_string()) {
            return Err(StateError::ConfigInvalid(format!(
                "ambiguous tape pool rule prefix {prefix:?}: maps to both {existing_pool} and {pool_id}"
            )));
        }
    }
    Ok(())
}

fn validate_tape_pool_rule_prefix(value: &str) -> Result<String, StateError> {
    let prefix = normalize_rule_match_text(value).ok_or_else(|| {
        StateError::ConfigInvalid("tape pool rule prefix must be non-empty ASCII".to_string())
    })?;
    if !prefix.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(StateError::ConfigInvalid(format!(
            "tape pool rule prefix {value:?} must use only ASCII letters and digits"
        )));
    }
    Ok(prefix)
}

fn normalize_rule_match_text(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    Some(trimmed.to_ascii_uppercase())
}

/// Validate the watermark-band invariant once the pool's tape capacity is known.
pub fn validate_tape_pool_capacity_invariant(
    pool: &TapePoolConfig,
    capacity_bytes: u64,
) -> Result<(), StateError> {
    let capacity_bytes = effective_tape_pool_capacity_bytes(pool, capacity_bytes)?;
    let low_bytes = watermark_floor_bytes(capacity_bytes, pool.watermark_low)?;
    let high_bytes = watermark_floor_bytes(capacity_bytes, pool.watermark_high)?;
    let band_bytes = high_bytes.saturating_sub(low_bytes);
    if band_bytes < pool.min_object_size_bytes {
        return Err(StateError::ConfigInvalid(format!(
            "tape pool {} watermark band {band_bytes} bytes is smaller than min_object_size {} bytes for capacity {capacity_bytes}",
            pool.id, pool.min_object_size_bytes
        )));
    }
    Ok(())
}

/// Resolve the single conservative capacity basis `C` for one pool/cartridge.
///
/// A configured cap is deliberately downward-only. Equality and upward caps
/// are rejected instead of being silently treated as no-ops, so a test or
/// operator profile cannot overclaim that it exercised a reduced capacity.
pub fn effective_tape_pool_capacity_bytes(
    pool: &TapePoolConfig,
    raw_capacity_bytes: u64,
) -> Result<u64, StateError> {
    match pool.capacity_cap_bytes {
        None => Ok(raw_capacity_bytes),
        Some(0) => Err(StateError::ConfigInvalid(format!(
            "tape pool {} capacity_cap must be greater than zero",
            pool.id
        ))),
        Some(capacity_cap_bytes) if capacity_cap_bytes >= raw_capacity_bytes => {
            Err(StateError::ConfigInvalid(format!(
                "tape pool {} capacity_cap {capacity_cap_bytes} must be strictly below detected raw capacity {raw_capacity_bytes}",
                pool.id
            )))
        }
        Some(capacity_cap_bytes) => Ok(raw_capacity_bytes.min(capacity_cap_bytes)),
    }
}

/// Convert a capacity fraction into the byte threshold used by selection.
pub fn watermark_floor_bytes(capacity_bytes: u64, watermark: f64) -> Result<u64, StateError> {
    validate_watermark("watermark", watermark)?;
    Ok(((capacity_bytes as f64) * watermark).floor() as u64)
}

/// Validate configured journal and audit volumes when trust checks are enabled.
pub fn validate_trusted_volume_paths(config: &RemConfig) -> Result<(), StateError> {
    if config.journal.require_trusted_volume {
        for path in trusted_volume_paths(config) {
            validate_trusted_path(path)?;
        }
    }
    Ok(())
}

fn trusted_volume_paths(config: &RemConfig) -> Vec<&Path> {
    let mut paths = vec![
        config.daemon.state_dir.as_path(),
        config.journal.dir.as_path(),
        config.audit.dir.as_path(),
        config.index.sqlite_path.as_path(),
        config.cache.tape_catalog_dir.as_path(),
    ];
    if let Some(socket_path) = &config.daemon.socket_path {
        paths.push(socket_path.as_path());
    }
    paths
}

fn require_absolute(name: &str, path: &Path) -> Result<(), StateError> {
    if !path.is_absolute() {
        return Err(StateError::ConfigInvalid(format!(
            "{name} must be an absolute path: {}",
            path.display()
        )));
    }
    Ok(())
}

fn validate_pool_id(value: &str) -> Result<&str, StateError> {
    let pool_id = value.trim();
    if pool_id.is_empty() {
        return Err(StateError::ConfigInvalid(
            "tape pool id must not be empty".to_string(),
        ));
    }
    if !pool_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':'))
    {
        return Err(StateError::ConfigInvalid(format!(
            "tape pool id {pool_id:?} must use only ASCII letters, digits, '.', '_', '-', or ':'"
        )));
    }
    Ok(pool_id)
}

fn validate_watermark(field: &str, value: f64) -> Result<(), StateError> {
    if value.is_finite() && value > 0.0 && value <= 1.0 {
        Ok(())
    } else {
        Err(StateError::ConfigInvalid(format!(
            "{field} must be finite and satisfy 0 < {field} <= 1"
        )))
    }
}

fn deserialize_byte_size<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    struct ByteSizeVisitor;

    impl de::Visitor<'_> for ByteSizeVisitor {
        type Value = u64;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a byte count integer or a string like \"2GiB\"")
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
            Ok(value)
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            u64::try_from(value).map_err(|_| E::custom("byte size must not be negative"))
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            parse_byte_size(value).map_err(E::custom)
        }
    }

    deserializer.deserialize_any(ByteSizeVisitor)
}

fn deserialize_optional_byte_size<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct ByteSizeValue(#[serde(deserialize_with = "deserialize_byte_size")] u64);

    Ok(Option::<ByteSizeValue>::deserialize(deserializer)?.map(|value| value.0))
}

fn parse_byte_size(value: &str) -> Result<u64, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("byte size must not be empty".to_string());
    }
    let split_at = value
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, unit) = value.split_at(split_at);
    if digits.is_empty() {
        return Err(format!("byte size {value:?} must start with digits"));
    }
    let amount = digits
        .parse::<u64>()
        .map_err(|err| format!("byte size {value:?} has invalid number: {err}"))?;
    let multiplier = match unit.trim() {
        "" | "B" | "b" => 1u64,
        "KiB" | "K" | "KB" => 1024,
        "MiB" | "M" | "MB" => 1024u64.pow(2),
        "GiB" | "G" | "GB" => 1024u64.pow(3),
        "TiB" | "T" | "TB" => 1024u64.pow(4),
        "PiB" | "P" | "PB" => 1024u64.pow(5),
        other => return Err(format!("unsupported byte-size unit {other:?}")),
    };
    amount
        .checked_mul(multiplier)
        .ok_or_else(|| format!("byte size {value:?} overflows u64"))
}

fn validate_trusted_path(path: &Path) -> Result<(), StateError> {
    let probe = nearest_existing_ancestor(path)?;
    reject_untrusted_volume(path, &probe)
}

fn nearest_existing_ancestor(path: &Path) -> Result<PathBuf, StateError> {
    let mut current = path;
    loop {
        if current.exists() {
            return Ok(current.to_path_buf());
        }
        current = current.parent().ok_or_else(|| {
            StateError::ConfigInvalid(format!(
                "no existing ancestor for trusted-volume check: {}",
                path.display()
            ))
        })?;
    }
}

#[cfg(target_os = "linux")]
fn reject_untrusted_volume(configured: &Path, probe: &Path) -> Result<(), StateError> {
    let stats = nix::sys::statfs::statfs(probe).map_err(|err| {
        StateError::io_at(
            "statfs trusted-volume probe",
            probe,
            std::io::Error::from(err),
        )
    })?;
    let fs_type = stats.filesystem_type().0 as u64;
    const TMPFS_MAGIC: u64 = 0x0102_1994;
    const NFS_SUPER_MAGIC: u64 = 0x6969;
    const SMB_SUPER_MAGIC: u64 = 0x517B;
    const CIFS_MAGIC_NUMBER: u64 = 0xFF53_4D42;
    const OVERLAYFS_SUPER_MAGIC: u64 = 0x794C_7630;
    const RAMFS_MAGIC: u64 = 0x8584_58F6;

    let kind = match fs_type {
        TMPFS_MAGIC => Some("tmpfs"),
        NFS_SUPER_MAGIC => Some("nfs"),
        SMB_SUPER_MAGIC => Some("smb"),
        CIFS_MAGIC_NUMBER => Some("cifs"),
        OVERLAYFS_SUPER_MAGIC => Some("overlayfs"),
        RAMFS_MAGIC => Some("ramfs"),
        _ => None,
    };

    if let Some(kind) = kind {
        return Err(StateError::UntrustedStateVolume(format!(
            "{} is on {kind} via {}",
            configured.display(),
            probe.display()
        )));
    }

    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn reject_untrusted_volume(_configured: &Path, _probe: &Path) -> Result<(), StateError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Default and explicit routes round-trip; unknown route names and keys fail.
    #[test]
    fn verification_routes_are_validated() {
        use remanence_parity::VerificationRoute;
        assert_eq!(
            parse_config_toml(&valid_config())
                .unwrap()
                .verification
                .route,
            VerificationRoute::Walk
        );
        for (name, route) in [
            ("walk", VerificationRoute::Walk),
            ("one_pass", VerificationRoute::OnePass),
        ] {
            let config = parse_config_toml(&format!(
                "{}\n[verification]\nroute = \"{}\"\n",
                valid_config(),
                name
            ))
            .unwrap();
            assert_eq!(config.verification.route, route);
            assert_eq!(
                parse_config_toml(&toml::to_string(&config).unwrap()).unwrap(),
                config
            );
        }
        for extra in [r#"route = "fast""#, "unknown = true"] {
            assert!(
                parse_config_toml(&format!("{}\n[verification]\n{extra}\n", valid_config()))
                    .is_err()
            );
        }
    }

    fn valid_config() -> String {
        let root = std::env::temp_dir().join("remanence-state-config-test");
        format!(
            r#"
[daemon]
state_dir = "{0}"
default_idle_timeout_seconds = 1800
read_only = false

[[libraries]]
serial = "LIB001"
allow_derived_drive_identity = false

[journal]
dir = "{0}/journals"
require_trusted_volume = false

[audit]
dir = "{0}/audit"
fsync = true

[index]
sqlite_path = "{0}/index/rem-state.sqlite"

[cache]
tape_catalog_dir = "{0}/cache/tapes"
"#,
            root.display()
        )
    }

    fn with_daemon_lines(extra: &str) -> String {
        valid_config().replace(
            "read_only = false\n",
            &format!("read_only = false\n{extra}"),
        )
    }

    /// Append ingress has its own nonzero client-idle budget, independent of session idle.
    #[test]
    fn append_ingress_idle_default_explicit_and_zero_refusal() {
        let config = parse_config_toml(&valid_config()).unwrap();
        assert_eq!(config.daemon.append_ingress_idle_secs, 300);
        let config =
            parse_config_toml(&with_daemon_lines("append_ingress_idle_secs = 17\n")).unwrap();
        assert_eq!(config.daemon.append_ingress_idle_secs, 17);
        assert_eq!(config.daemon.default_idle_timeout_seconds, 1800);
        let error =
            parse_config_toml(&with_daemon_lines("append_ingress_idle_secs = 0\n")).unwrap_err();
        let StateError::ConfigInvalid(message) = error else {
            panic!("expected configuration validation refusal");
        };
        assert_eq!(message, "daemon.append_ingress_idle_secs must be non-zero");
    }

    #[test]
    fn closeout_alarm_default_override_and_zero_refusal() {
        assert_eq!(
            parse_config_toml(&valid_config())
                .unwrap()
                .daemon
                .closeout_alarm_after_secs,
            259200
        );
        assert_eq!(
            parse_config_toml(&with_daemon_lines("closeout_alarm_after_secs = 17\n"))
                .unwrap()
                .daemon
                .closeout_alarm_after_secs,
            17
        );
        let StateError::ConfigInvalid(message) =
            parse_config_toml(&with_daemon_lines("closeout_alarm_after_secs = 0\n")).unwrap_err()
        else {
            panic!("configuration refusal");
        };
        assert_eq!(
            message,
            "daemon.closeout_alarm_after_secs must be greater than zero"
        );
    }

    /// Shutdown has one nonzero budget, independent of ingress and session idle.
    #[test]
    fn shutdown_close_deadline_default_override_and_zero_refusal() {
        let config = parse_config_toml(&valid_config()).unwrap();
        assert_eq!(config.daemon.shutdown_close_deadline_secs, 300);
        let config =
            parse_config_toml(&with_daemon_lines("shutdown_close_deadline_secs = 17\n")).unwrap();
        assert_eq!(config.daemon.shutdown_close_deadline_secs, 17);
        let error = parse_config_toml(&with_daemon_lines("shutdown_close_deadline_secs = 0\n"))
            .unwrap_err();
        let StateError::ConfigInvalid(message) = error else {
            panic!("configuration refusal expected");
        };
        assert_eq!(
            message,
            "daemon.shutdown_close_deadline_secs must be non-zero"
        );
    }

    /// Serialization retains a fully populated typed configuration and loader validation.
    #[test]
    fn populated_config_roundtrips_through_loader() {
        let mut config = parse_config_toml(&valid_config()).unwrap();
        config.home = Some(HomeConfig {
            drive_serial: Some("HOME-DRIVE".into()),
        });
        config.standalone_drives = vec![StandaloneDriveConfig {
            serial: "HOME-DRIVE".into(),
        }];
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(parse_config_toml(&text).unwrap(), config);
    }

    #[test]
    fn rejects_duplicate_library_serials() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[libraries]]
serial = "LIB001"
"#,
        );

        let err = parse_config_toml(&text).expect_err("duplicate serial must fail");
        assert!(err.to_string().contains("duplicate library serial"));
    }

    #[test]
    fn rejects_duplicate_tape_pool_ids() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.copy-a"

[[tape_pools]]
id = "camera.copy-a"
"#,
        );

        let err = parse_config_toml(&text).expect_err("duplicate pool must fail");
        assert!(err.to_string().contains("duplicate tape pool id"));
    }

    #[test]
    fn rejects_invalid_tape_pool_ids() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera copy a"
"#,
        );

        let err = parse_config_toml(&text).expect_err("invalid pool must fail");
        assert!(err.to_string().contains("tape pool id"));
    }

    #[test]
    fn rejects_unknown_keys() {
        let text = valid_config().replace("[daemon]\n", "[daemon]\nunsupported_setting = true\n");

        let err = parse_config_toml(&text).expect_err("unknown key must fail");
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn daemon_socket_path_defaults_and_parses() {
        let config = parse_config_toml(&valid_config()).expect("valid config");
        assert_eq!(config.daemon.socket_path, None);
        assert_eq!(
            config.daemon.drive_idle_unload_seconds,
            DEFAULT_DRIVE_IDLE_UNLOAD_SECONDS
        );
        assert_eq!(
            config.daemon.changer_not_ready_wait_seconds,
            DEFAULT_CHANGER_NOT_READY_WAIT_SECONDS
        );
        for (value, accepted) in [(0, true), (3600, true), (3601, false)] {
            let text = valid_config().replace(
                "default_idle_timeout_seconds = 1800",
                &format!(
                    "default_idle_timeout_seconds = 1800\nchanger_not_ready_wait_seconds = {value}"
                ),
            );
            match parse_config_toml(&text) {
                Ok(config) => {
                    assert!(accepted, "{value} accepted");
                    assert_eq!(config.daemon.changer_not_ready_wait_seconds, value);
                }
                Err(err) => {
                    assert!(!accepted, "{value}: {err}");
                    assert!(err.to_string().contains("changer_not_ready_wait_seconds"));
                }
            }
        }
        assert_eq!(
            config.daemon.socket_path_or_default(),
            config.daemon.state_dir.join("rem.sock")
        );

        let text = valid_config().replace(
            "default_idle_timeout_seconds = 1800",
            "default_idle_timeout_seconds = 1800\nsocket_path = \"/run/rem/rem.sock\"",
        );
        let config = parse_config_toml(&text).expect("valid config with socket_path");
        assert_eq!(
            config.daemon.socket_path_or_default(),
            std::path::PathBuf::from("/run/rem/rem.sock")
        );
    }

    #[test]
    fn daemon_drive_idle_unload_timeout_accepts_zero_and_positive_values() {
        let disabled = with_daemon_lines("drive_idle_unload_seconds = 0\n");
        let config = parse_config_toml(&disabled).expect("zero disables idle unload");
        assert_eq!(config.daemon.drive_idle_unload_seconds, 0);

        let configured = with_daemon_lines("drive_idle_unload_seconds = 45\n");
        let config = parse_config_toml(&configured).expect("positive idle unload timeout");
        assert_eq!(config.daemon.drive_idle_unload_seconds, 45);
    }

    #[test]
    fn daemon_spool_dir_defaults_and_parses_tmpfs_budget_ack() {
        let config = parse_config_toml(&valid_config()).expect("valid config");
        assert_eq!(config.daemon.spool_dir, None);
        assert_eq!(
            config.daemon.spool_dir_or_default(),
            config.daemon.state_dir.join("spool")
        );
        assert_eq!(config.daemon.spool_tmpfs_ram_budget, None);

        let text = valid_config().replace(
            "default_idle_timeout_seconds = 1800",
            "default_idle_timeout_seconds = 1800\nspool_dir = \"/mnt/rem-spool\"\nspool_tmpfs_ram_budget = \"16GiB\"",
        );
        let config = parse_config_toml(&text).expect("valid config with spool_dir");
        assert_eq!(
            config.daemon.spool_dir_or_default(),
            std::path::PathBuf::from("/mnt/rem-spool")
        );
        assert_eq!(
            config.daemon.spool_tmpfs_ram_budget,
            Some(16 * 1024 * 1024 * 1024)
        );
    }

    /// Local roots default off; config loading rejects relative entries before startup.
    #[test]
    fn daemon_local_source_roots_default_parse_and_require_absolute_paths() {
        assert!(parse_config_toml(&valid_config())
            .unwrap()
            .daemon
            .local_source_roots
            .is_empty());
        let config = parse_config_toml(&with_daemon_lines(
            "local_source_roots = [\"/source-a\", \"/source-b\"]\n",
        ))
        .unwrap();
        assert_eq!(
            config.daemon.local_source_roots,
            vec![PathBuf::from("/source-a"), PathBuf::from("/source-b")]
        );
        let error = parse_config_toml(&with_daemon_lines(
            "local_source_roots = [\"/source-a\", \"relative/source\"]\n",
        ))
        .unwrap_err();
        println!("local_source config refusal: {error}");
        let StateError::ConfigInvalid(message) = error else {
            panic!("expected a configuration validation refusal");
        };
        assert_eq!(
            message,
            "daemon.local_source_roots must be an absolute path: relative/source"
        );
    }

    #[test]
    fn daemon_spool_disk_reserve_defaults_parses_and_unknown_keys_stay_refused() {
        let config = parse_config_toml(&valid_config()).expect("valid config");
        assert_eq!(config.daemon.spool_disk_reserve, 1024 * 1024 * 1024);
        assert_eq!(
            config.daemon.spool_disk_reserve,
            DEFAULT_SPOOL_DISK_RESERVE_BYTES
        );

        let configured = with_daemon_lines("spool_disk_reserve = \"64 GiB\"\n");
        let config = parse_config_toml(&configured).expect("spool_disk_reserve parses");
        assert_eq!(config.daemon.spool_disk_reserve, 64 * 1024 * 1024 * 1024);

        let misspelt = with_daemon_lines("spool_disk_reserved = \"64 GiB\"\n");
        let err = parse_config_toml(&misspelt).expect_err("unknown daemon key must fail");
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn daemon_relative_spool_dir_and_zero_tmpfs_budget_are_rejected() {
        let text = valid_config().replace(
            "default_idle_timeout_seconds = 1800",
            "default_idle_timeout_seconds = 1800\nspool_dir = \"relative/spool\"",
        );
        let err = parse_config_toml(&text).expect_err("relative spool_dir must fail");
        assert!(err.to_string().contains("daemon.spool_dir"), "{err}");

        let text = valid_config().replace(
            "default_idle_timeout_seconds = 1800",
            "default_idle_timeout_seconds = 1800\nspool_tmpfs_ram_budget = 0",
        );
        let err = parse_config_toml(&text).expect_err("zero tmpfs budget must fail");
        assert!(err.to_string().contains("spool_tmpfs_ram_budget"), "{err}");
    }

    #[test]
    fn daemon_listen_and_tls_parse_together() {
        let text = with_daemon_lines(
            r#"listen = "0.0.0.0:8443"

[daemon.tls]
cert = "/etc/rem/s.crt"
key = "/etc/rem/s.key"
client_ca = "/etc/rem/ca.crt"
"#,
        );
        let config = parse_config_toml(&text).expect("valid config with listen+tls");
        assert_eq!(config.daemon.listen.as_deref(), Some("0.0.0.0:8443"));
        assert_eq!(
            config.daemon.tls.as_ref().unwrap().client_ca,
            std::path::PathBuf::from("/etc/rem/ca.crt")
        );
    }

    #[test]
    fn daemon_listen_without_tls_is_rejected() {
        let text = with_daemon_lines(
            r#"listen = "0.0.0.0:8443"
"#,
        );
        let err = parse_config_toml(&text).expect_err("listen without tls");
        assert!(err.to_string().contains("must be set together"), "{err}");
    }

    #[test]
    fn daemon_tls_without_listen_is_rejected() {
        let text = with_daemon_lines(
            r#"
[daemon.tls]
cert = "/c"
key = "/k"
client_ca = "/ca"
"#,
        );
        let err = parse_config_toml(&text).expect_err("tls without listen");
        assert!(err.to_string().contains("must be set together"), "{err}");
    }

    #[test]
    fn daemon_unparseable_listen_is_rejected() {
        let text = with_daemon_lines(
            r#"listen = "not-an-addr"

[daemon.tls]
cert = "/c"
key = "/k"
client_ca = "/ca"
"#,
        );
        let err = parse_config_toml(&text).expect_err("bad listen");
        assert!(err.to_string().contains("daemon.listen"), "{err}");
    }

    #[test]
    fn daemon_relative_tls_path_is_rejected() {
        let text = with_daemon_lines(
            r#"listen = "0.0.0.0:8443"

[daemon.tls]
cert = "rel/s.crt"
key = "/k"
client_ca = "/ca"
"#,
        );
        let err = parse_config_toml(&text).expect_err("relative cert");
        assert!(err.to_string().contains("daemon.tls.cert"), "{err}");
    }

    #[test]
    fn rejects_relative_paths() {
        let text = valid_config().replace("state_dir = \"/", "state_dir = \"relative/");

        let err = parse_config_toml(&text).expect_err("relative path must fail");
        assert!(err.to_string().contains("daemon.state_dir"));
    }

    #[test]
    fn parses_minimum_config() {
        let config = parse_config_toml(&valid_config()).expect("valid config");
        assert_eq!(config.libraries[0].serial, "LIB001");
        assert!(config.audit.fsync);
        assert_eq!(config.daemon.spool_dir, None);
        assert_eq!(config.daemon.spool_tmpfs_ram_budget, None);
        assert_eq!(
            config.daemon.io_memory_ceiling,
            DEFAULT_IO_MEMORY_CEILING_BYTES
        );
        assert_eq!(
            config.daemon.append_staging_mode,
            AppendStagingMode::Overlap
        );
        assert_eq!(config.daemon.append_ring_bytes, DEFAULT_APPEND_RING_BYTES);
        assert_eq!(config.daemon.append_ring_high_pct, 90);
        assert_eq!(config.daemon.append_ring_low_pct, 25);
        assert_eq!(
            config.daemon.checkpoint_max_bytes,
            DEFAULT_CHECKPOINT_MAX_BYTES
        );
        assert_eq!(
            config.daemon.checkpoint_max_objects,
            DEFAULT_CHECKPOINT_MAX_OBJECTS
        );
        assert_eq!(
            config.daemon.checkpoint_max_age_seconds,
            DEFAULT_CHECKPOINT_MAX_AGE_SECONDS
        );
        assert!(config.tape_pools.is_empty());
        assert!(config.tape_pool_rules.is_empty());
        assert_eq!(
            config.tape_io.staging_ring_buffers,
            remanence_library::DEFAULT_TAPE_IO_STAGING_RING_BUFFERS
        );
        assert_eq!(
            config.tape_io.write_batch_blocks,
            remanence_library::DEFAULT_TAPE_IO_BATCH_BLOCKS
        );
        assert_eq!(
            config.tape_io.read_batch_blocks,
            remanence_library::DEFAULT_TAPE_IO_BATCH_BLOCKS
        );
        assert_eq!(
            config.tape_io.position_check_bytes,
            remanence_library::DEFAULT_TAPE_IO_POSITION_CHECK_BYTES
        );
    }

    #[test]
    fn overlap_append_config_parses_and_rejects_invalid_bounds() {
        let configured = with_daemon_lines(
            "io_memory_ceiling = \"12GiB\"\nappend_staging_mode = \"overlap\"\nappend_ring_bytes = \"4GiB\"\nappend_ring_high_pct = 80\nappend_ring_low_pct = 20\n",
        );
        let config = parse_config_toml(&configured).expect("overlap append config");
        assert_eq!(
            config.daemon.append_staging_mode,
            AppendStagingMode::Overlap
        );
        assert_eq!(config.daemon.append_ring_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(config.daemon.append_ring_high_pct, 80);
        assert_eq!(config.daemon.append_ring_low_pct, 20);

        let serial = configured.replace(
            "append_staging_mode = \"overlap\"",
            "append_staging_mode = \"serial\"",
        );
        assert_eq!(
            parse_config_toml(&serial)
                .unwrap()
                .daemon
                .append_staging_mode,
            AppendStagingMode::Serial
        );

        let bad_mode = configured.replace(
            "append_staging_mode = \"overlap\"",
            "append_staging_mode = \"auto\"",
        );
        assert!(
            parse_config_toml(&bad_mode).is_err(),
            "v0.1 must not invent auto policy"
        );

        let bad_watermarks =
            configured.replace("append_ring_high_pct = 80", "append_ring_high_pct = 20");
        let error =
            parse_config_toml(&bad_watermarks).expect_err("equal append watermarks must reject");
        assert!(
            error.to_string().contains("append ring watermarks"),
            "{error}"
        );

        let over_ceiling = configured.replace(
            "append_ring_bytes = \"4GiB\"",
            "append_ring_bytes = \"16GiB\"",
        );
        assert!(parse_config_toml(&over_ceiling)
            .unwrap_err()
            .to_string()
            .contains("io_memory_ceiling"));
        assert_eq!(
            config.daemon.append_overlap_min_bytes(),
            config.daemon.append_ring_bytes
        );
        for value in ["0", "1048575"] {
            let text = configured.replace(
                "append_ring_high_pct = 80",
                &format!("append_ring_high_pct = 80\nappend_overlap_min_bytes = {value}"),
            );
            assert!(parse_config_toml(&text)
                .unwrap_err()
                .to_string()
                .contains("append_overlap_min_bytes"));
        }
        for value in [1048576, 2 * 1024 * 1024 * 1024, u64::MAX] {
            let text = configured.replace(
                "append_ring_high_pct = 80",
                &format!("append_ring_high_pct = 80\nappend_overlap_min_bytes = \"{value}\""),
            );
            assert_eq!(
                parse_config_toml(&text)
                    .unwrap()
                    .daemon
                    .append_overlap_min_bytes(),
                value
            );
        }
    }

    /// Serial mode does not reserve a ring; inferred bounds name the written setting.
    #[test]
    fn overlap_validation_scopes_ceiling_and_names_inferred_ring_bound() {
        let mut serial =
            with_daemon_lines("append_staging_mode = \"serial\"\nio_memory_ceiling = \"1GiB\"\n");
        serial.push_str("\n[tape_io]\nread_reservoir_bytes = \"1GiB\"\n");
        let config = parse_config_toml(&serial).expect("serial allows the unused default ring");
        assert!(config.daemon.append_ring_bytes > config.daemon.io_memory_ceiling);
        let overlap = serial.replace(
            "append_staging_mode = \"serial\"",
            "append_staging_mode = \"overlap\"",
        );
        assert!(parse_config_toml(&overlap)
            .unwrap_err()
            .to_string()
            .contains("io_memory_ceiling"));
        let small = with_daemon_lines("append_ring_bytes = \"512KiB\"\n");
        let error = parse_config_toml(&small).unwrap_err().to_string();
        assert!(error.contains("daemon.append_ring_bytes"), "{error}");
        assert!(!error.contains("append_overlap_min_bytes"), "{error}");
        let explicit = with_daemon_lines("append_overlap_min_bytes = \"512KiB\"\n");
        assert!(parse_config_toml(&explicit)
            .unwrap_err()
            .to_string()
            .contains("append_overlap_min_bytes"));
        let inferred =
            parse_config_toml(&with_daemon_lines("append_ring_bytes = \"2MiB\"\n")).unwrap();
        assert_eq!(inferred.daemon.append_overlap_min_bytes(), 2 * 1024 * 1024);
    }

    #[test]
    fn read_reservoir_and_shared_ceiling_parse_and_reject_degenerate_values() {
        let mut configured = with_daemon_lines("io_memory_ceiling = \"12GiB\"\n");
        configured.push_str(
            "\n[tape_io]\nread_reservoir_bytes = \"4GiB\"\nread_reservoir_high_pct = 80\nread_reservoir_low_pct = 20\nposition_check_bytes_ranged = \"128MiB\"\n",
        );
        let config = parse_config_toml(&configured).expect("reservoir config");
        assert_eq!(config.daemon.io_memory_ceiling, 12 * 1024 * 1024 * 1024);
        assert_eq!(config.tape_io.read_reservoir_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(config.tape_io.read_reservoir_high_pct, 80);
        assert_eq!(config.tape_io.read_reservoir_low_pct, 20);
        assert_eq!(
            config.tape_io.position_check_bytes_ranged,
            128 * 1024 * 1024
        );

        let bad_watermarks = configured.replace(
            "read_reservoir_high_pct = 80",
            "read_reservoir_high_pct = 20",
        );
        assert!(parse_config_toml(&bad_watermarks)
            .expect_err("equal watermarks rejected")
            .to_string()
            .contains("watermarks"));

        let over_ceiling = configured.replace(
            "read_reservoir_bytes = \"4GiB\"",
            "read_reservoir_bytes = \"16GiB\"",
        );
        assert!(parse_config_toml(&over_ceiling)
            .expect_err("reservoir above ceiling rejected")
            .to_string()
            .contains("io_memory_ceiling"));
    }

    #[test]
    fn tape_io_config_parses_and_rejects_zero_batches() {
        let mut text = valid_config();
        text.push_str(
            r#"
[tape_io]
staging_ring_buffers = 8
write_batch_blocks = 8
read_batch_blocks = 6
position_check_bytes = "16MiB"
"#,
        );
        let config = parse_config_toml(&text).expect("valid tape_io config");
        assert_eq!(config.tape_io.staging_ring_buffers, 8);
        assert_eq!(config.tape_io.write_batch_blocks, 8);
        assert_eq!(config.tape_io.read_batch_blocks, 6);
        assert_eq!(config.tape_io.position_check_bytes, 16 * 1024 * 1024);

        let mut zero_write = valid_config();
        zero_write.push_str(
            r#"
[tape_io]
write_batch_blocks = 0
"#,
        );
        let err = parse_config_toml(&zero_write).expect_err("zero write batch rejects");
        assert!(err.to_string().contains("write_batch_blocks"), "{err}");

        let mut zero_read = valid_config();
        zero_read.push_str(
            r#"
[tape_io]
read_batch_blocks = 0
"#,
        );
        let err = parse_config_toml(&zero_read).expect_err("zero read batch rejects");
        assert!(err.to_string().contains("read_batch_blocks"), "{err}");

        for invalid_ring in [0, 1, 17] {
            let mut invalid = valid_config();
            invalid.push_str(&format!(
                "\n[tape_io]\nstaging_ring_buffers = {invalid_ring}\n"
            ));
            let err = parse_config_toml(&invalid).expect_err("invalid ring depth rejects");
            assert!(err.to_string().contains("staging_ring_buffers"), "{err}");
        }
    }

    #[test]
    fn tape_io_removed_mode_keys_fail_with_migration_message() {
        for removed in ["pipelined_submission", "legacy_single_block"] {
            let mut text = valid_config();
            text.push_str(&format!("\n[tape_io]\n{removed} = true\n"));
            let err = parse_config_toml(&text).expect_err("removed mode key must reject");
            let message = err.to_string();
            assert!(message.contains(&format!("tape_io.{removed}")), "{message}");
            assert!(message.contains("was removed"), "{message}");
            assert!(message.contains("only tape I/O path"), "{message}");
        }
    }

    #[test]
    fn parses_tape_pool_config() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.copy-a"
display_name = "Camera copy A"
copy_class = "copy-a"
content_class = "camera"
selection_policy = "fill-oldest"
watermark_low = 0.90
watermark_high = 0.95
capacity_cap = "5TiB"
block_size = "512KiB"
min_object_size = "2GiB"

[[tape_pool_rules]]
prefix = "ACM"
pool_id = "camera.copy-a"
"#,
        );

        let config = parse_config_toml(&text).expect("valid pool config");
        assert_eq!(config.tape_pools.len(), 1);
        assert_eq!(config.tape_pool_rules.len(), 1);
        assert_eq!(config.tape_pools[0].id, "camera.copy-a");
        assert_eq!(
            config.tape_pools[0].display_name.as_deref(),
            Some("Camera copy A")
        );
        assert_eq!(config.tape_pools[0].copy_class.as_deref(), Some("copy-a"));
        assert_eq!(
            config.tape_pools[0].content_class.as_deref(),
            Some("camera")
        );
        assert_eq!(
            config.tape_pools[0].selection_policy,
            PoolSelectionPolicyName::FillOldest
        );
        assert_eq!(config.tape_pools[0].watermark_low, 0.90);
        assert_eq!(config.tape_pools[0].watermark_high, 0.95);
        assert_eq!(
            config.tape_pools[0].capacity_cap_bytes,
            Some(5 * 1024_u64.pow(4))
        );
        assert_eq!(config.tape_pools[0].block_size_bytes, 512 * 1024);
        assert_eq!(
            config.tape_pools[0].min_object_size_bytes,
            2 * 1024 * 1024 * 1024
        );
        assert_eq!(config.tape_pool_rules[0].prefix, "ACM");
        assert_eq!(config.tape_pool_rules[0].pool_id, "camera.copy-a");
        assert_eq!(
            derive_tape_pool_from_voltag("acm001l9", &config.tape_pool_rules),
            Some("camera.copy-a")
        );
    }

    #[test]
    fn tape_pool_rules_use_longest_prefix() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.default"

[[tape_pools]]
id = "camera.copy-a"

[[tape_pool_rules]]
prefix = "AC"
pool_id = "camera.default"

[[tape_pool_rules]]
prefix = "ACM"
pool_id = "camera.copy-a"
"#,
        );

        let config = parse_config_toml(&text).expect("valid pool rules");
        assert_eq!(
            derive_tape_pool_from_voltag("ACM001L9", &config.tape_pool_rules),
            Some("camera.copy-a")
        );
        assert_eq!(
            derive_tape_pool_from_voltag("ACX001L9", &config.tape_pool_rules),
            Some("camera.default")
        );
        assert_eq!(
            derive_tape_pool_from_voltag("BCM001L9", &config.tape_pool_rules),
            None
        );
    }

    #[test]
    fn rejects_tape_pool_rule_for_unknown_pool() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pool_rules]]
prefix = "ACM"
pool_id = "camera.copy-a"
"#,
        );

        let err = parse_config_toml(&text).expect_err("unknown rule pool must fail");
        assert!(err.to_string().contains("unknown pool id"));
    }

    #[test]
    fn rejects_ambiguous_equal_length_tape_pool_rule_prefixes() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.copy-a"

[[tape_pools]]
id = "camera.copy-b"

[[tape_pool_rules]]
prefix = "ACM"
pool_id = "camera.copy-a"

[[tape_pool_rules]]
prefix = "acm"
pool_id = "camera.copy-b"
"#,
        );

        let err = parse_config_toml(&text).expect_err("duplicate normalized prefix must fail");
        assert!(err.to_string().contains("ambiguous tape pool rule prefix"));
    }

    #[test]
    fn rejects_invalid_tape_pool_rule_prefix() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.copy-a"

[[tape_pool_rules]]
prefix = "AC M"
pool_id = "camera.copy-a"
"#,
        );

        let err = parse_config_toml(&text).expect_err("invalid prefix must fail");
        assert!(err.to_string().contains("tape pool rule prefix"));
    }

    #[test]
    fn tape_pool_selection_config_defaults() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.copy-a"
"#,
        );

        let config = parse_config_toml(&text).expect("valid pool defaults");
        let pool = &config.tape_pools[0];
        assert_eq!(
            pool.selection_policy,
            PoolSelectionPolicyName::CompleteOrFill
        );
        assert_eq!(pool.watermark_low, default_watermark_low());
        assert_eq!(pool.watermark_high, default_watermark_high());
        assert_eq!(pool.capacity_cap_bytes, None);
        assert_eq!(pool.block_size_bytes, DEFAULT_TAPE_BLOCK_SIZE_BYTES);
        assert_eq!(pool.min_object_size_bytes, 0);
    }

    #[test]
    fn capacity_cap_is_strictly_downward_and_defines_effective_c() {
        let mut text = valid_config();
        text.push_str("\n[[tape_pools]]\nid = \"capacity.test\"\n");
        let config = parse_config_toml(&text).expect("default pool config");
        let mut pool = config.tape_pools[0].clone();
        let raw_capacity = 18_000_000_000_000;

        assert_eq!(
            effective_tape_pool_capacity_bytes(&pool, raw_capacity).expect("uncapped C"),
            raw_capacity
        );
        pool.capacity_cap_bytes = Some(6_000_000_000_000);
        assert_eq!(
            effective_tape_pool_capacity_bytes(&pool, raw_capacity).expect("downward C"),
            6_000_000_000_000
        );
        pool.capacity_cap_bytes = Some(0);
        assert!(effective_tape_pool_capacity_bytes(&pool, raw_capacity).is_err());
        pool.capacity_cap_bytes = Some(raw_capacity);
        assert!(effective_tape_pool_capacity_bytes(&pool, raw_capacity).is_err());
        pool.capacity_cap_bytes = Some(raw_capacity + 1);
        assert!(effective_tape_pool_capacity_bytes(&pool, raw_capacity).is_err());
    }

    #[test]
    fn rejects_invalid_watermark_ordering() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.copy-a"
watermark_low = 0.97
watermark_high = 0.92
"#,
        );

        let err = parse_config_toml(&text).expect_err("invalid watermarks must fail");
        assert!(err.to_string().contains("watermark_low"));
    }

    #[test]
    fn rejects_unknown_pool_selection_policy() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.copy-a"
selection_policy = "most-free"
"#,
        );

        let err = parse_config_toml(&text).expect_err("unknown policy must fail");
        assert!(err.to_string().contains("unknown selection_policy"));
    }

    #[test]
    fn rejects_invalid_min_object_size_string() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.copy-a"
min_object_size = "2XB"
"#,
        );

        let err = parse_config_toml(&text).expect_err("invalid byte size must fail");
        assert!(err.to_string().contains("unsupported byte-size unit"));
    }

    #[test]
    fn rejects_invalid_tape_pool_block_sizes() {
        for block_size in ["0", "384KiB", "17MiB"] {
            let mut text = valid_config();
            text.push_str(&format!(
                r#"
[[tape_pools]]
id = "camera.copy-a"
block_size = {block_size:?}
"#
            ));

            let err = parse_config_toml(&text).expect_err("invalid block size must fail");
            assert!(err.to_string().contains("256KiB, 512KiB, or 1MiB"), "{err}");
        }
    }

    #[test]
    fn rejects_removed_checkpoint_mode_and_rejects_zero_limits() {
        for removed in ["per_object", "batched"] {
            let err = parse_config_toml(&with_daemon_lines(&format!(
                "checkpoint_mode = {removed:?}\n"
            )))
            .expect_err("removed checkpoint mode must reject");
            assert!(
                err.to_string()
                    .contains("checkpoint_mode was removed 2026-07-21; batched is the only mode"),
                "{err}"
            );
        }
        let config = parse_config_toml(&with_daemon_lines(
            "checkpoint_max_bytes = \"64GiB\"\ncheckpoint_max_objects = 17\ncheckpoint_max_age_seconds = 42\n",
        ))
        .expect("valid checkpoint limits");
        assert_eq!(config.daemon.checkpoint_max_bytes, 64 * 1024 * 1024 * 1024);
        assert_eq!(config.daemon.checkpoint_max_objects, 17);
        assert_eq!(config.daemon.checkpoint_max_age_seconds, 42);

        for line in [
            "checkpoint_max_bytes = \"0\"",
            "checkpoint_max_objects = 0",
            "checkpoint_max_age_seconds = 0",
        ] {
            let err = parse_config_toml(&with_daemon_lines(&format!("{line}\n")))
                .expect_err("zero checkpoint limit must reject");
            assert!(err.to_string().contains("must be non-zero"), "{err}");
        }
    }

    #[test]
    fn trusted_volume_policy_covers_all_local_state_paths() {
        let text = with_daemon_lines("socket_path = \"/var/lib/rem/rem.sock\"\n");
        let config = parse_config_toml(&text).expect("valid config");
        let paths = trusted_volume_paths(&config)
            .into_iter()
            .map(|path| path.to_path_buf())
            .collect::<Vec<_>>();

        assert!(paths.contains(&config.daemon.state_dir));
        assert!(paths.contains(&config.daemon.socket_path.clone().unwrap()));
        assert!(paths.contains(&config.journal.dir));
        assert!(paths.contains(&config.audit.dir));
        assert!(paths.contains(&config.index.sqlite_path));
        assert!(paths.contains(&config.cache.tape_catalog_dir));
    }

    #[test]
    fn validates_watermark_band_invariant_boundary() {
        let mut text = valid_config();
        text.push_str(
            r#"
[[tape_pools]]
id = "camera.copy-a"
watermark_low = 0.80
watermark_high = 0.90
min_object_size = 100
"#,
        );
        let config = parse_config_toml(&text).expect("boundary config parses");
        let pool = &config.tape_pools[0];

        validate_tape_pool_capacity_invariant(pool, 1000)
            .expect("band equal to min_object_size is valid");

        let mut too_large = pool.clone();
        too_large.min_object_size_bytes = 101;
        let err = validate_tape_pool_capacity_invariant(&too_large, 1000)
            .expect_err("narrow band must fail");
        assert!(err.to_string().contains("watermark band 100 bytes"));
    }
}
