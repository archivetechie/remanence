//! Remanence Layer 2 — logical-library discovery, identity, and
//! policy-gated handles.
//!
//! Discovery is read-only and returns a [`DiscoveryReport`]. [`LibraryHandle`]
//! gates state-changing operations behind an [`AccessPolicy`] check and live
//! identity revalidation against the changer's VPD 0x80 serial.
//!
//! The crate exposes the library value model, pure capture builder, live Linux
//! discovery, policy-gated changer and drive handles, tape I/O, and hot-plug
//! observation. The public architecture and configuration contracts are in the
//! repository's `docs/architecture-overview.md` and
//! `docs/reference-configuration.md`.

#![warn(missing_docs)]

pub use remanence_scsi as scsi;

#[cfg(feature = "field-kit")]
#[doc(hidden)]
pub mod field_trace;

pub mod block_io;
mod command_trace;
#[doc(hidden)]
pub mod cursor;
pub mod discovery;
pub mod durability;
pub mod endpoint;
pub mod error;
pub use endpoint::{DriveKey, MountEndpoint};
pub mod handle;
pub mod model;
pub mod ops;
pub mod outcome;
pub mod physical_io;
pub mod sysfs;
pub mod transport;
pub mod verification_io;
pub mod watch;

pub use block_io::{
    BlockRead, BlockSink, BlockSource, DriveHandleSink, DriveHandleSource, FileBlockSink,
    FileBlockSource, VecBlockSink, VecBlockSource, VecBlockSourceCall,
};
#[cfg(target_os = "linux")]
pub use discovery::discover;
pub use discovery::{discover_enumerated_with, discover_with};
pub use error::{
    AuditEvent, AuditOp, AuditOutcome, AuditSubject, DiscoveryError, DiscoveryWarning,
    DriveOpError, DriveOpErrorKind, IoErrorKind, LoadError, MoveError, MoveErrorKind, OpenError,
    RescanError, RescanWarning, UnloadError,
};
pub use handle::changer_ready::{
    changer_sense_name, classify_changer_not_ready, classify_changer_ready_transition,
    is_transient_element_exception, ChangerNotReady, ChangerReadyWait, ChangerWaitEvent,
    ChangerWaitObserver, ChangerWaitPhase, CHANGER_BUSY_POLLS, DEFAULT_CHANGER_NOT_READY_POLL,
    DEFAULT_CHANGER_NOT_READY_PROGRESS, DEFAULT_CHANGER_NOT_READY_RETRIES,
    DEFAULT_CHANGER_NOT_READY_WAIT, MAX_CHANGER_NOT_READY_WAIT, MIN_CHANGER_NOT_READY_POLL,
};
pub use handle::tape_io::{
    classify_media_readiness_error_ref, combine_worm_evidence, media_readiness_poll_interval,
    media_readiness_sense_label, media_readiness_sense_name, verification_read_completion,
    worm_state_from_medium_configuration, worm_state_from_medium_type, wrap_map_is_servable,
    AppendBoundaryProof, AppendSession, BlockSize, ComputedPosition, DevicePositionProof,
    DriveErrorCounters, InMemoryCalibrationControl, MediaDispatchObserver, MediaFamily,
    MediaReadiness, MediaReadinessKind, MediaReadinessPoll, MediaReadinessWaitEvent,
    MediaReadinessWaitOptions, MediaWriteFence, MediaWriteFenceError, NoCalibrationControl,
    PipelinedReadDiagnostics, PipelinedWriteDiagnostics, PositionAfter, ReadBatchOutcome,
    ReadBuffer, ReadBufferHandoff, ReadDelivery, ReadHandoffOutcome, ReadTerminalFlags,
    RecoveryWriteProof, SequencedHandoff, SpaceKind, SpaceResult, TapeConfig, TapeIoError,
    TapeIoErrorKind, TapePosition, TapePositionReport, VerificationReadCompletion, WormMediaState,
    WormVerdict, WriteBatchOutcome, WriteFilemarksOutcome, WriteOutcome, WriteUnpositionedOutcome,
    MEDIA_READINESS_MAX_INITIALIZING_LOADS,
};
pub use handle::{
    ChangerHandle, DirtyCause, DriveHandle, LibraryHandle, RemovalLockGuard, TapeIoRuntimeConfig,
    DEFAULT_TAPE_IO_BATCH_BLOCKS, DEFAULT_TAPE_IO_POSITION_CHECK_BYTES,
    DEFAULT_TAPE_IO_STAGING_RING_BUFFERS, MAX_TAPE_IO_STAGING_RING_BUFFERS,
    MIN_TAPE_IO_STAGING_RING_BUFFERS,
};
pub use model::{
    resolve_load_target, AccessPolicy, DeviceCaptures, DiscoveryReport, DriveBay, DriveOwnership,
    ElementException, ElementLayout, IdentitySource, IePort, InstalledDrive, Library, LoadPlan,
    Slot, StaticAllowlist, UnattachedDrive,
};
pub use ops::{apply_move, MovePatch};
pub use physical_io::{
    DriveHandlePhysicalSource, PhysicalFilemarkSpace, PhysicalReadOutcome, PhysicalTapePosition,
    PhysicalTapeSource,
};
pub use remanence_scsi::decode_sense as decode_scsi_sense;
pub use remanence_scsi::log_sense as drive_log_sense;
pub use remanence_scsi::log_sense::{flag_name as tape_alert_flag_name, TapeAlerts};
pub use remanence_scsi::ScsiError;
pub use sysfs::DeviceAttachment;
#[cfg(target_os = "linux")]
pub use transport::LinuxSgTransport;
pub use transport::{
    FixtureTransport, ForeignDriveTransport, RecordingLog, RecordingTransport, SgTransport,
    TimeoutClass,
};

/// Operator-facing explanation shared by CLI discovery and daemon startup logs.
pub fn drive_mapping_message(warning: &DiscoveryWarning) -> Option<String> {
    match warning {
        DiscoveryWarning::DriveMappingUnavailable { library, bays } => Some(format!(
            "changer {library}, bays {bays:?}: this changer did not report drive identities; see docs/status.md#tested-hardware"
        )),
        _ => None,
    }
}

/// Operation progress keys for the raw readiness sense and its readable name.
pub const MEDIA_READINESS_SENSE_PROGRESS_KEYS: (&str, &str) = ("sense", "sense_name");

/// Shared append and directory durability seam.
pub mod durable_file;

/// Durable per-CDB motion publication boundary.
pub mod motion;
