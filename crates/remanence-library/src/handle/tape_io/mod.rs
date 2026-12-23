//! Layer 3a — tape I/O methods on [`DriveHandle`](super::DriveHandle).
//!
//! This module is a **child** of `handle` (not a sibling), which lets it see the
//! private fields of `LibraryHandle` and `DriveHandle` — necessary
//! for the data-path methods (`rewind`, `locate`, `space`, `position`,
//! `read_block`, `write_block`, `write_filemarks`, `read_config`,
//! `write_config`) to issue CDBs through `DriveHandle::transport`,
//! emit audit events on the parent's hook, and flip the parent's
//! dirty bit via `DriveHandle`'s shared state on transport errors.
//!
//! It implements positioning, readiness, block I/O, filemark operations,
//! media fencing, and the pipelined transfer paths used by higher layers.

/// The media-dispatch gate and pre-dispatch write fence.
pub mod media_gate;
pub mod model;
/// Media readiness classification for TEST UNIT READY probes.
pub mod readiness;
mod transfer;
pub use transfer::{verification_read_completion, VerificationReadCompletion};

use transfer::map_transfer_scsi;
pub(crate) use transfer::{transfer_bytes_from_evidence, transfer_bytes_from_sense};

use std::collections::BTreeSet;
use std::time::{Duration, Instant, SystemTime};

use remanence_scsi::{
    decode_usable_sense,
    log_sense::{ErrorCounterPage, TapeAlerts},
    ScsiError,
};
use thiserror::Error;

use super::{
    fire_audit, lock_drive_shared, DirtyCause, PipelineDiagnostics, PIPELINE_FIRST_WINDOW_SECONDS,
    PIPELINE_RAMP_OBSERVATION_SECONDS, PIPELINE_STEADY_THRESHOLD_PERCENT,
    PIPELINE_STEADY_WINDOW_SECONDS,
};
use crate::error::{AuditEvent, AuditOp, AuditOutcome};
use crate::transport::TimeoutClass;

use media_gate::MediaDispatchError;
pub use media_gate::{
    wrap_map_is_servable, InMemoryCalibrationControl, MediaDispatchObserver, MediaWriteFence,
    MediaWriteFenceError, NoCalibrationControl,
};
pub use model::{
    combine_worm_evidence, BlockSize, ComputedPosition, DevicePositionProof,
    PipelinedReadDiagnostics, PipelinedWriteDiagnostics, PositionAfter, ReadBatchOutcome,
    ReadBuffer, ReadBufferHandoff, ReadDelivery, ReadHandoffOutcome, ReadTerminalFlags,
    SequencedHandoff, SpaceKind, SpaceResult, TapeConfig, TapePosition, TapePositionReport,
    WormMediaState, WormVerdict, WriteBatchOutcome, WriteFilemarksOutcome, WriteOutcome,
    WriteUnpositionedOutcome,
};
pub use readiness::{
    classify_media_readiness_error, classify_media_readiness_error_ref,
    media_readiness_poll_interval, media_readiness_sense_label, media_readiness_sense_name,
    MediaFamily, MediaReadiness, MediaReadinessKind, MediaReadinessPoll, MediaReadinessWaitEvent,
    MediaReadinessWaitOptions, MEDIA_READINESS_MAX_INITIALIZING_LOADS,
};

/// Pause between the TEST UNIT READY that asked for an initializing command
/// and the SSC LOAD the readiness wait sends, matching the settle the
/// session-open and initialization LOAD paths use.
const INITIALIZING_LOAD_SETTLE: Duration = Duration::from_secs(1);

#[cfg(not(test))]
fn sleep_media_readiness_poll(duration: Duration) {
    std::thread::sleep(duration);
}

#[cfg(test)]
fn sleep_media_readiness_poll(_duration: Duration) {}

fn completion_unknown_check_condition(sense: Vec<u8>, bytes_transferred: u32) -> TapeIoError {
    crate::TapeIoError::pending(crate::TapeIoErrorKind::Transport(
        ScsiError::CheckCondition {
            sense,
            bytes_transferred,
        },
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResidualClaimMismatch;

/// Validate the one-sided claim that complete fixed records fit inside the
/// completion byte count, including the sense residue when the kernel reports
/// no residue.
fn validate_residual_claim(
    records_claimed: u32,
    block_size_bytes: u32,
    bytes_transferred: u32,
) -> Result<(), ResidualClaimMismatch> {
    let claimed_bytes = u64::from(records_claimed) * u64::from(block_size_bytes);
    if claimed_bytes > u64::from(bytes_transferred) {
        Err(ResidualClaimMismatch)
    } else {
        Ok(())
    }
}

/// Low-level session lifetime for the append funnel. Dropping it revokes every
/// adapter on the handle. Physical classification belongs to the API admission
/// funnel, which owns this value inside its opaque proof.
#[derive(Debug)]
#[must_use = "hold the admission for the entire write session"]
pub struct AppendSession {
    tape_uuid: [u8; 16],
    partition: u32,
    lba: u64,
    identity_generation: u64,
    _session: std::sync::Arc<()>,
}

impl AppendSession {
    /// Identity and initial physical boundary proved for this session.
    pub fn boundary(&self) -> ([u8; 16], u32, u64, u64) {
        (
            self.tape_uuid,
            self.partition,
            self.lba,
            self.identity_generation,
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct AppendProof {
    position_proved: bool,
    tape_uuid: [u8; 16],
    partition: u32,
    lba: u64,
    identity_generation: u64,
}

impl TapeIoError {
    /// Sense and transferred bytes for a known CHECK CONDITION. READ/WRITE
    /// completions use the sense residue when the kernel reports no residue.
    /// The source `ScsiError` retains its kernel-reported count.
    pub fn check_condition_transfer(&self) -> Option<(&[u8], u32)> {
        match self {
            crate::TapeIoError {
                kind:
                    crate::TapeIoErrorKind::CheckCondition(ScsiError::CheckCondition {
                        sense,
                        bytes_transferred,
                    }),
                ..
            } => Some((sense, *bytes_transferred)),
            crate::TapeIoError {
                kind:
                    crate::TapeIoErrorKind::CheckConditionWithResidue {
                        source: ScsiError::CheckCondition { sense, .. },
                        bytes_transferred,
                    },
                ..
            } => Some((sense, *bytes_transferred)),
            _ => None,
        }
    }

    /// Whether the issued READ or SPACE itself reported a missing EOD mark.
    pub fn is_end_of_data_not_found(&self, issued_opcode: u8) -> bool {
        self.completion_evidence()
            .is_end_of_data_not_found(issued_opcode)
    }

    /// Only a current, zero-transfer BLANK CHECK 00/05 proves physical EOD.
    pub fn is_physical_eod(&self) -> bool {
        self.check_condition_transfer().is_some()
            && self.completion_evidence().boundary.physical_eod
    }
}

/// A consumed capability supplied by the physical append-admission funnel.
/// Safe code cannot implement this contract to install an unchecked boundary.
///
/// # Safety
/// Implementors must be opaque, non-cloneable proof types constructed only after
/// the append funnel validates the entire physical suffix, restores the exact
/// write position and proves the unchanged load identity. The capability must
/// be consumed immediately on that same exclusively held drive; no media or
/// positioning operations may intervene. Fabricating a proof permits irreversible
/// overwriting of committed tape data. This contract protects media integrity.
pub unsafe trait AppendBoundaryProof {
    /// Consume the proof, yielding tape UUID, partition, LBA and load generation.
    fn into_boundary(self) -> ([u8; 16], u32, u64, u64);
}

/// A consumed proof authorizing the torn-end repair's one WRITE FILEMARKS at C-1.
/// Safe code cannot install an unchecked recovery boundary.
///
/// # Safety
/// Only the torn-end repair's own classification, reload and proof may implement
/// this contract. Implementors must be opaque, non-cloneable proofs of the exact
/// partition, C-1 position and unchanged load identity, consumed immediately on
/// that same exclusively held drive without intervening media or positioning
/// operations. A fabricated proof permits one irreversible WRITE FILEMARKS inside
/// committed data. This contract protects media integrity.
pub unsafe trait RecoveryWriteProof {
    /// Consume the proof, yielding tape UUID, partition, LBA C-1 and load generation.
    fn into_recovery_boundary(self) -> ([u8; 16], u32, u64, u64);
}

impl super::DriveHandle {
    /// Start a new append session without inheriting an earlier session's proof.
    pub fn clear_append_admission(&mut self) {
        self.append_admission = None;
    }

    /// Install the funnel's consumed proof and return a revocable session capability.
    /// Raw boundary arguments cannot authorize a media write.
    ///
    /// ```compile_fail
    /// fn unchecked(drive: &mut remanence_library::DriveHandle) {
    ///     drive.install_append_admission([0; 16], 0, 2, 0);
    /// }
    /// ```
    pub fn install_append_admission(
        &mut self,
        proof: impl AppendBoundaryProof,
    ) -> Result<AppendSession, TapeIoError> {
        let (tape_uuid, partition, lba, identity_generation) = proof.into_boundary();
        self.transport
            .check_identity_generation(identity_generation)?;
        let position = self.known_position().ok_or_else(|| {
            crate::TapeIoError::new(crate::TapeIoErrorKind::OperationFailed(
                "append admission requires a proved position".into(),
            ))
        })?;
        if position.partition != partition || position.lba != lba {
            return Err(crate::TapeIoError::new(
                crate::TapeIoErrorKind::OperationFailed(
                    "append admission position mismatch".into(),
                ),
            ));
        }
        let session = std::sync::Arc::new(());
        self.append_admission = Some((
            AppendProof {
                position_proved: true,
                tape_uuid,
                partition,
                lba,
                identity_generation,
            },
            self.media_write_dispatch_count(),
            std::sync::Arc::downgrade(&session),
        ));
        self.transport.disarm_recovery_permit();
        Ok(AppendSession {
            tape_uuid,
            partition,
            lba,
            identity_generation,
            _session: session,
        })
    }

    /// Install the repair's consumed proof for one synchronous filemark at C-1.
    /// Success replaces any recovery permit and revokes append admission.
    ///
    /// ```compile_fail
    /// fn unchecked(drive: &mut remanence_library::DriveHandle) {
    ///     let _ = drive.install_recovery_permit(([0; 16], 0, 2, 0));
    /// }
    /// ```
    pub fn install_recovery_permit(
        &mut self,
        proof: impl RecoveryWriteProof,
    ) -> Result<(), TapeIoError> {
        let (tape_uuid, partition, lba, identity_generation) = proof.into_recovery_boundary();
        self.transport
            .check_identity_generation(identity_generation)?;
        let position = self.known_position().ok_or_else(|| {
            crate::TapeIoError::new(crate::TapeIoErrorKind::OperationFailed(
                "recovery permit requires a proved position".into(),
            ))
        })?;
        if position.partition != partition || position.lba != lba {
            return Err(crate::TapeIoError::new(
                crate::TapeIoErrorKind::OperationFailed("recovery permit position mismatch".into()),
            ));
        }
        self.transport
            .arm_recovery_permit(tape_uuid, partition, lba, identity_generation);
        self.append_admission = None;
        Ok(())
    }

    /// Re-prove C after read-back or recovery motion, retaining the session's
    /// lifetime but never retaining its permission to write across a locate.
    #[doc(hidden)]
    pub fn prove_cursor(
        &mut self,
        expected: TapePosition,
        block_size: u32,
        generation: u64,
    ) -> Result<crate::cursor::CursorProof, TapeIoError> {
        self.invalidate_append_position();
        self.transport.check_identity_generation(generation)?;
        if let Some((admission, _, session)) = &self.append_admission {
            if session.upgrade().is_none()
                || admission.identity_generation != generation
                || admission.partition != expected.partition
                || admission.lba != expected.lba
            {
                return Err(crate::TapeIoError::new(
                    crate::TapeIoErrorKind::OperationFailed(
                        "append cursor must equal the session's current committed position".into(),
                    ),
                ));
            }
        }
        let proof = crate::cursor::prove_cursor(self, expected, block_size)?;
        self.transport
            .check_identity_generation(proof.identity_generation)?;
        if let Some((admission, _, _)) = &mut self.append_admission {
            if admission.identity_generation == proof.identity_generation
                && admission.partition == proof.position.partition
                && admission.lba == proof.position.lba
            {
                admission.position_proved = true;
            }
        }
        Ok(proof)
    }

    /// Advance C only after durable commit publication or acceptance of a
    /// complete terminal component. This records authority, never re-arms writes.
    #[doc(hidden)]
    pub fn advance_append_commit(&mut self, position: TapePosition) -> Result<(), TapeIoError> {
        let (admission, _, session) = self.append_admission.as_mut().ok_or_else(|| {
            crate::TapeIoError::new(crate::TapeIoErrorKind::OperationFailed(
                "commit requires a live append admission".into(),
            ))
        })?;
        self.transport
            .check_identity_generation(admission.identity_generation)?;
        if session.upgrade().is_none()
            || position.partition != admission.partition
            || position.lba < admission.lba
        {
            return Err(crate::TapeIoError::new(
                crate::TapeIoErrorKind::OperationFailed(
                    "commit cannot move the admitted cursor backwards or across partitions".into(),
                ),
            ));
        }
        admission.lba = position.lba;
        Ok(())
    }

    fn invalidate_append_position(&mut self) {
        if let Some((admission, _, _)) = &mut self.append_admission {
            admission.position_proved = false;
        }
    }

    /// Whether this admitted session dispatched any media writes.
    pub fn append_session_has_dispatched_writes(&self) -> Result<bool, TapeIoError> {
        let (_, initial, _) = self.append_admission.as_ref().ok_or_else(|| {
            crate::TapeIoError::new(crate::TapeIoErrorKind::OperationFailed(
                "abandonment requires a live append admission".into(),
            ))
        })?;
        Ok(self.media_write_dispatch_count() != *initial)
    }

    /// Reuse the unchanged initial proof, or locate and re-prove the predecessor
    /// before any append/recovery repositioning. Raw LOCATE never grants writes.
    pub fn locate_admitted_append(&mut self, lba: u64) -> Result<TapePosition, TapeIoError> {
        let partition = match &self.append_admission {
            Some((admission, _, _)) if admission.lba == lba => admission.partition,
            _ => {
                self.invalidate_append_position();
                return Err(crate::TapeIoError::new(
                    crate::TapeIoErrorKind::OperationFailed(
                        "append locate must equal the session's current committed position".into(),
                    ),
                ));
            }
        };
        if let Some((admission, dispatches, _)) = self.append_admission.as_ref() {
            if *dispatches == self.media_write_dispatch_count()
                && admission.lba == lba
                && self.check_append_admission().is_ok()
            {
                return Ok(self
                    .known_position()
                    .expect("admission checked the exact cursor"));
            }
        }
        let generation = self.identity_generation();
        let config = self.read_config()?;
        let crate::BlockSize::Fixed { size_bytes } = config.block_size else {
            return Err(crate::TapeIoError::new(
                crate::TapeIoErrorKind::OperationFailed(
                    "append cursor requires fixed block mode".into(),
                ),
            ));
        };
        let expected = TapePosition {
            partition,
            lba,
            beginning_of_partition: false,
            end_of_partition: false,
            block_position_end_of_warning: false,
        };
        Ok(self
            .prove_cursor(expected, size_bytes, generation)?
            .position)
    }

    /// Return the identity of the currently live admitted write session.
    pub fn admitted_tape_uuid(&self) -> Result<[u8; 16], TapeIoError> {
        self.check_append_admission()?;
        Ok(self
            .append_admission
            .as_ref()
            .expect("checked admission")
            .0
            .tape_uuid)
    }

    /// Shared adapter gate: every motion/read revokes the cursor proof, including
    /// after earlier writes. The first write also checks the admitted position.
    pub fn check_append_admission(&self) -> Result<(), TapeIoError> {
        let (admission, initial_dispatches, session) =
            self.append_admission.as_ref().ok_or_else(|| {
                crate::TapeIoError::new(crate::TapeIoErrorKind::OperationFailed(
                    "media write refused: missing append admission".into(),
                ))
            })?;
        if !admission.position_proved {
            return Err(crate::TapeIoError::new(
                crate::TapeIoErrorKind::OperationFailed(
                    "media write refused: cursor proof invalidated by motion or read".into(),
                ),
            ));
        }
        if session.upgrade().is_none() {
            return Err(crate::TapeIoError::new(
                crate::TapeIoErrorKind::OperationFailed(
                    "media write refused: expired append session".into(),
                ),
            ));
        }
        self.transport
            .check_identity_generation(admission.identity_generation)?;
        if self.media_write_dispatch_count() == *initial_dispatches {
            let position = self.known_position().ok_or_else(|| {
                crate::TapeIoError::new(crate::TapeIoErrorKind::OperationFailed(
                    "append admission requires a proved position".into(),
                ))
            })?;
            if position.partition != admission.partition || position.lba != admission.lba {
                return Err(crate::TapeIoError::new(
                    crate::TapeIoErrorKind::OperationFailed(
                        "append admission position mismatch".into(),
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// Render corrected and kernel counts without embedding the source display.
fn format_residue_check_condition(source: &ScsiError, corrected: u32) -> String {
    match source {
        ScsiError::CheckCondition { sense, bytes_transferred } => format!(
            "drive rejected the command: SCSI check condition (bytes_transferred={corrected}; kernel reported {bytes_transferred}): sense={sense:02x?}"
        ),
        other => format!("drive rejected the command (bytes_transferred={corrected}): {other}"),
    }
}

/// Errors a Layer 3a tape I/O operation can return. Preserves Layer
/// 2b's dirty-state vocabulary: completion-unknown errors mark the parent
/// `LibraryHandle` dirty with cause `CompletionUnknown` (via
/// `DriveHandle`'s shared dirty state); `CheckCondition` leaves it
/// clean (physical state is known).
/// An error kind together with the immutable outcome of its final public result.
pub struct TapeIoError {
    /// Original error detail; exposed for mechanical, behavior-preserving matching.
    pub kind: TapeIoErrorKind,
    classification: Option<Box<crate::outcome::ClassifiedOutcome>>,
}
impl std::fmt::Debug for TapeIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.kind, f)
    }
}
impl std::fmt::Display for TapeIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.kind.fmt(f)
    }
}
impl std::error::Error for TapeIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&self.kind)
    }
}
impl TapeIoError {
    /// Finish a synthetic error without borrowing a handle's last command.
    pub fn new(kind: TapeIoErrorKind) -> Self {
        let mut error = Self::pending(kind);
        error.finish_synthetic();
        error
    }
    /// Finish a new adapter fact with its owner's explicit command and authority context.
    pub fn new_with_context(
        kind: TapeIoErrorKind,
        class: crate::outcome::CommandClass,
        context: crate::outcome::OperationContext,
    ) -> Self {
        let outcome = crate::outcome::finish_tapeioerror(&kind, class, context);
        let mut error = Self::pending(kind);
        error.set_outcome(outcome);
        error
    }
    /// Finish a new write-barrier failure detected by an adapter after a completed barrier.
    /// This is a distinct host fact; it does not reclassify the successful underlying CDB.
    pub fn new_barrier_failure(kind: TapeIoErrorKind) -> Self {
        Self::new_with_context(
            kind,
            crate::outcome::CommandClass::WriteFilemarks {
                count: 0,
                immediate: false,
            },
            crate::outcome::OperationContext {
                phase: crate::outcome::Phase::Barrier,
                ..Default::default()
            },
        )
    }
    /// Construct an intermediate error while its command is still being arbitrated.
    pub(crate) fn pending(kind: TapeIoErrorKind) -> Self {
        Self {
            kind,
            classification: None,
        }
    }
    /// The outcome belonging to this error, independent of later handle activity.
    pub fn outcome(&self) -> &crate::outcome::ClassifiedOutcome {
        self.classification
            .as_deref()
            .expect("error returned before final classification")
    }
    /// Already-normalized evidence; this accessor never decodes or classifies.
    pub fn completion_evidence(&self) -> crate::outcome::CompletionEvidence {
        self.outcome().evidence.clone()
    }
    /// Copy a retained READ failure without normalizing or classifying it again.
    /// Only the owned sense/length forms used by verification replay are copyable;
    /// other errors (including host I/O errors) must retain their original owner.
    pub fn clone_read_failure(&self) -> Option<Self> {
        let classification = self.classification.as_ref()?.clone();
        let kind = match &self.kind {
            TapeIoErrorKind::CheckCondition(ScsiError::CheckCondition {
                sense,
                bytes_transferred,
            }) => TapeIoErrorKind::CheckCondition(ScsiError::CheckCondition {
                sense: sense.clone(),
                bytes_transferred: *bytes_transferred,
            }),
            TapeIoErrorKind::CheckConditionWithResidue {
                source:
                    ScsiError::CheckCondition {
                        sense,
                        bytes_transferred: host_bytes,
                    },
                bytes_transferred,
            } => TapeIoErrorKind::CheckConditionWithResidue {
                source: ScsiError::CheckCondition {
                    sense: sense.clone(),
                    bytes_transferred: *host_bytes,
                },
                bytes_transferred: *bytes_transferred,
            },
            TapeIoErrorKind::ReadBufferTooSmall { actual, provided } => {
                TapeIoErrorKind::ReadBufferTooSmall {
                    actual: *actual,
                    provided: *provided,
                }
            }
            _ => return None,
        };
        Some(Self {
            kind,
            classification: Some(classification),
        })
    }
    pub(crate) fn set_outcome(&mut self, outcome: crate::outcome::ClassifiedOutcome) {
        match &mut self.kind {
            TapeIoErrorKind::WriteFailureWithPositionError { write_error, .. }
            | TapeIoErrorKind::PartitionProbeFailed(write_error) => {
                write_error.set_outcome(outcome.clone());
            }
            _ => {}
        }
        self.classification = Some(Box::new(outcome));
    }
    pub(crate) fn finish_synthetic(&mut self) {
        if self.classification.is_none() {
            self.set_outcome(crate::outcome::finish_tapeioerror(
                &self.kind,
                crate::outcome::CommandClass::OtherControl,
                crate::outcome::OperationContext::default(),
            ));
        }
    }
}

/// Original error detail, retained without a policy decision.
#[derive(Debug, Error)]
pub enum TapeIoErrorKind {
    /// A record at C-1 contradicts the committed cursor's required filemark.
    #[error("commit cursor predecessor is not exactly a filemark")]
    CursorPredecessorNotFilemark,
    /// Cooperative cancellation; no command dispatch and no medium damage.
    #[error("tape verification cancelled")]
    Cancelled,
    /// No command dispatched: the caller's proof belongs to an earlier medium state.
    #[error("tape identity invalidated: proved generation {proved}, current generation {current}; re-establish media proof before writing")]
    IdentityInvalidated {
        /// Generation under which identity was proved.
        proved: u64,
        /// Current transport generation.
        current: u64,
    },
    /// An unserialized device has no durable write authority.
    #[error("ephemeral drive endpoints are read-only")]
    EphemeralReadOnly,
    /// The drive returned CHECK CONDITION with sense data we could
    /// parse. Physical state is known; this is **not** a dirty
    /// signal. Caller should consult the sense bytes.
    #[error("drive rejected the command: {0}")]
    CheckCondition(ScsiError),

    /// READ/WRITE CHECK CONDITION with a valid sense residue and no kernel
    /// residue. Physical state is known, as for `CheckCondition`.
    #[error("{}", format_residue_check_condition(source, *bytes_transferred))]
    CheckConditionWithResidue {
        /// Original sense and kernel-reported transferred-byte count.
        #[source]
        source: ScsiError,
        /// Requested bytes minus sense residue, converted from blocks for
        /// FIXED commands and clamped to the requested byte range.
        bytes_transferred: u32,
    },

    /// The drive returned a target status such as BUSY or RESERVATION
    /// CONFLICT without CHECK CONDITION. The target did not accept the
    /// command, so this is not a completion-unknown dirty signal.
    #[error("drive returned target status: {0}")]
    UnexpectedStatus(ScsiError),

    /// The caller supplied a value Layer 3a rejects before issuing any
    /// CDB. No command reached the target, so this is not a CHECK
    /// CONDITION and does not imply device state changed.
    #[error("invalid tape I/O request: {0}")]
    InvalidRequest(ScsiError),

    /// SG_IO transport-level failure (timeout, kernel I/O error,
    /// driver-level disconnect). Completion is **unknown** —
    /// snapshot is marked dirty with cause `CompletionUnknown`.
    /// Caller should refresh / rescan before re-issuing.
    #[error("transport error (completion unknown): {0}")]
    Transport(ScsiError),

    /// GOOD on a fixed READ cannot prove record completion when the transport
    /// byte count disagrees with the requested batch. No records are credited,
    /// and position knowledge is invalidated just as for ambiguous residuals.
    #[error(
        "GOOD fixed READ length mismatch (completion unknown): requested_bytes={requested_bytes} bytes_transferred={bytes_transferred}"
    )]
    GoodReadLengthMismatch {
        /// Bytes required by the selected fixed records.
        requested_bytes: u32,
        /// Actual byte count reported by the transport.
        bytes_transferred: u32,
    },

    /// MODE SENSE / MODE SELECT returned bytes we couldn't parse —
    /// the drive is reporting a mode page we don't recognise, or a
    /// malformed page. Distinct from `CheckCondition` because the
    /// CDB succeeded; the payload was wrong.
    #[error("malformed MODE response: {0}")]
    MalformedModeResponse(String),
    /// Initialization cannot safely proceed on a partitioned cartridge.
    #[error("this cartridge has {count} partitions (LTFS formats tapes this way); Remanence needs a single-partition cartridge. Install mt-st (`sudo apt install mt-st` on Debian/Ubuntu or `sudo dnf install mt-st` on Fedora). To repartition it, erasing everything on it, run: `sudo mt -f {device} stsetoptions can-partitions`, then `mt -f {device} mkpartition 0` (find N with `ls /sys/class/scsi_generic/<sg>/device/scsi_tape/`). Re-run `rem tape init`; add --clobber-data only if it still reports data at the beginning")]
    MultiPartitionMedium {
        /// Number of configured partitions.
        count: u16,
        /// Non-rewinding tape device to use for repartitioning.
        device: String,
    },
    /// Initialization failed to establish the medium partition layout.
    #[error("cannot determine cartridge partitions; initialization refused: {0}")]
    PartitionProbeFailed(Box<TapeIoError>),

    /// A non-MODE SCSI response parser found malformed bytes after a
    /// successful command. This is distinct from CHECK CONDITION: the
    /// target did not reject the command, but the returned payload was
    /// unusable.
    #[error("malformed SCSI response: {0}")]
    MalformedResponse(ScsiError),

    /// A tape-operation adapter failed above the SCSI command layer and
    /// needs to preserve an owned diagnostic string. This variant carries no
    /// sense data and is not a completion-unknown transport signal; true
    /// transport failures must use [`Self::Transport`].
    #[error("tape operation failed: {0}")]
    OperationFailed(String),

    /// An independent device position contradicted the predicted cursor.
    #[error("tape operation failed: position drift: expected_partition={expected_partition} expected_lba={expected_lba} device_partition={device_partition} device_lba={device_lba}")]
    PositionDrift {
        /// Predicted partition.
        expected_partition: u32,
        /// Predicted logical block.
        expected_lba: u64,
        /// Observed partition.
        device_partition: u32,
        /// Observed logical block.
        device_lba: u64,
    },

    /// Current UNIT ATTENTION 06/29/00..04. The command did not execute,
    /// but reset invalidated the arithmetic cursor and volatile mode trust.
    #[error("reset UNIT ATTENTION invalidated drive position and mode state: {0}")]
    StateInvalidatingReset(ScsiError),

    /// A fixed WRITE returned inconsistent completion accounting, accepted
    /// fewer records or bytes than requested, or reached hard EOM. The raw
    /// current sense is retained when the drive supplied it.
    #[error(
        "partial fixed batch uncommittable: requested_records={requested_records} written_records={written_records} requested_bytes={requested_bytes} written_bytes={written_bytes} end_of_medium={end_of_medium}"
    )]
    PartialBatchUncommittable {
        /// Records encoded in the fixed WRITE CDB.
        requested_records: u32,
        /// Complete records implied by completion accounting; position-proven
        /// on paths that arbitrate with READ POSITION.
        written_records: u32,
        /// Bytes encoded by the requested fixed records.
        requested_bytes: u64,
        /// Bytes credited by completion accounting.
        written_bytes: u64,
        /// Whether the drive reported hard EOM.
        end_of_medium: bool,
        /// Raw current-sense bytes, when present.
        sense: Option<Vec<u8>>,
    },

    /// A command completed at hard end-of-medium. The active uncommitted
    /// session must be fenced even when the terminal filemark was accepted.
    #[error("hard end-of-medium requires a durable tape-I/O fence")]
    HardEndOfMedium {
        /// Raw current-sense bytes.
        sense: Vec<u8>,
    },

    /// A fixed WRITE completed and was recorded, then its independent
    /// position tripwire failed. The completed data accounting is retained.
    #[error("GOOD fixed WRITE followed by tripwire failure: {cause}")]
    GoodWriteTripwire {
        /// Completed data command outcome, recorded before the tripwire.
        outcome: WriteBatchOutcome,
        /// Independent READ POSITION failure or drift mismatch.
        cause: Box<TapeIoError>,
    },

    /// A non-GOOD WRITE remains primary when its arbitration READ POSITION
    /// also fails; both failures are retained for fencing and audit evidence.
    #[error("{write_error}; secondary READ POSITION arbitration failure: {position_error}")]
    WriteFailureWithPositionError {
        /// WRITE outcome used for fence classification and WRITE audit sense.
        write_error: Box<TapeIoError>,
        /// Failed READ POSITION issued only to arbitrate the WRITE outcome.
        position_error: Box<TapeIoError>,
    },

    /// WRITE buffer exceeded the drive's per-block limit. Surfaced
    /// from sense key 5 / ASC `0x24` / ASCQ `0x00` (INVALID FIELD
    /// IN CDB; IBM LTO SCSI Reference Annex B Table B.6) with the
    /// drive's `MAXIMUM BLOCK LENGTH LIMIT` value (see READ BLOCK
    /// LIMITS, §5.2.17.1 / Table 78). Caller should chunk smaller.
    #[error("write block exceeds drive limit: {requested} > {limit}")]
    BlockTooLarge {
        /// Buffer length the caller passed.
        requested: u32,
        /// Drive's per-block maximum. Sourced from READ BLOCK
        /// LIMITS at session open (`read_config()`); the
        /// `BlockTooLarge` error is synthesised by Layer 3a after
        /// observing INVALID FIELD IN CDB on the WRITE.
        limit: u32,
    },

    /// READ buffer was too small for the block on tape. The drive
    /// **consumed the block** (the head advanced past it) and set
    /// ILI in sense data. Per IBM LTO SCSI Reference §4.12.1 /
    /// Table 17, in variable-block mode the sense INFORMATION
    /// field carries `requested_length - actual_length` in two's-
    /// complement form (negative when the on-tape block was
    /// larger than the host buffer — the ILI-causing case for
    /// rem). Layer 3a's `read_block` computes
    /// `actual = provided as i64 - signed_information` and
    /// stuffs that into `actual` below. Caller must
    /// `space(-1, Blocks)` to back up before retrying with a
    /// larger buffer.
    #[error("read buffer too small for block: needed {actual}, got {provided}")]
    ReadBufferTooSmall {
        /// On-tape block size in bytes, decoded from the sense
        /// INFORMATION field via the formula above.
        actual: u32,
        /// Buffer length the caller supplied.
        provided: u32,
    },

    /// READ encountered and consumed a filemark boundary instead of
    /// returning data. The tape head is positioned after the filemark;
    /// callers that need data from the preceding tape file must space
    /// backward over the filemark before retrying.
    #[error("read encountered filemark")]
    FilemarkEncountered,

    /// The drive is not loaded with a tape. SCSI returns NOT READY;
    /// rem maps it to a distinct variant because the recovery action
    /// ("call Layer 2b's `load()`") is different from any other
    /// CHECK CONDITION.
    #[error("drive has no medium loaded")]
    NoMedium,

    /// Cartridge is write-protected (the tape's physical switch).
    #[error("medium is write-protected")]
    WriteProtected,

    /// Sense key `0x0D` — DATA PROTECT — drive refused write for a
    /// reason other than the WP switch (encryption mismatch, WORM
    /// violation, etc.). Caller reads sense for specifics.
    #[error("data protect: {0}")]
    DataProtect(ScsiError),

    /// The pre-dispatch media-write fence could not durably advance
    /// the loaded volume's `write_epoch`, so the media-modifying CDB
    /// was refused before dispatch. **No command reached the drive**: position and mode
    /// state are unchanged, the snapshot stays clean, and this is not
    /// a completion-unknown signal. Retrying the write re-runs the
    /// fence.
    #[error("media-write fence refused dispatch (CDB not sent): {0}")]
    WriteFenceNotDurable(media_gate::MediaWriteFenceError),
}

/// Cumulative drive error counters from LOG SENSE pages 02h and 03h.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DriveErrorCounters {
    /// Write page parameter 0x0003.
    pub write_errors_corrected: Option<u64>,
    /// Write page parameter 0x0006.
    pub write_errors_uncorrected: Option<u64>,
    /// Read page parameter 0x0003.
    pub read_errors_corrected: Option<u64>,
    /// Read page parameter 0x0006.
    pub read_errors_uncorrected: Option<u64>,
}

impl TapeIoError {
    /// True iff this error is "completion unknown" in the sense of
    /// `DirtyCause::CompletionUnknown`. Layer 3a method bodies use
    /// this to decide whether to flip the parent `LibraryHandle`'s
    /// shared dirty state. Transport failures and inconsistent GOOD fixed READ
    /// lengths qualify, including when wrapped by a write arbitration error.
    /// Ordinary `CheckCondition` leaves the snapshot clean.
    pub fn is_completion_unknown(&self) -> bool {
        let evidence = &self.outcome().evidence;
        evidence.completion == crate::outcome::Completion::Unknown
            || evidence
                .post_transfer
                .as_ref()
                .is_some_and(|proof| proof.completion == crate::outcome::Completion::Unknown)
    }
    /// Internal arbitration precedes attachment of the final outcome.
    fn completion_unknown_before_finish(&self) -> bool {
        match self {
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::Transport(_),
                ..
            }
            | crate::TapeIoError {
                kind: crate::TapeIoErrorKind::GoodReadLengthMismatch { .. },
                ..
            } => true,
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::GoodWriteTripwire { cause, .. },
                ..
            } => cause.completion_unknown_before_finish(),
            crate::TapeIoError {
                kind:
                    crate::TapeIoErrorKind::WriteFailureWithPositionError {
                        write_error,
                        position_error,
                    },
                ..
            } => {
                write_error.completion_unknown_before_finish()
                    || position_error.completion_unknown_before_finish()
            }
            _ => false,
        }
    }
}

/// Convert a low-level [`ScsiError`] into a Layer 3a [`TapeIoError`].
/// Sense bytes are decoded to surface `NoMedium` / `WriteProtected` /
/// `DataProtect` as their own variants — everything else falls
/// through to [`crate::TapeIoErrorKind::CheckCondition`],
/// [`crate::TapeIoErrorKind::UnexpectedStatus`], or [`crate::TapeIoErrorKind::Transport`].
pub(crate) fn map_scsi(err: ScsiError) -> TapeIoError {
    match err {
        ScsiError::Cancelled => crate::TapeIoError::pending(crate::TapeIoErrorKind::Cancelled),
        #[cfg(target_os = "linux")]
        ScsiError::CheckCondition {
            ref sense,
            bytes_transferred,
        } => {
            if decode_usable_sense(sense).is_none() {
                return completion_unknown_check_condition(sense.clone(), bytes_transferred);
            }
            if sense_is_deferred(sense) {
                return completion_unknown_check_condition(sense.clone(), bytes_transferred);
            }
            if is_reset_unit_attention(sense) {
                return crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::StateInvalidatingReset(err),
                );
            }
            match decode_sense_key_asc(sense) {
                // NOT READY / MEDIUM NOT PRESENT — drive is loaded with no
                // tape. IBM LTO SCSI Reference Annex B Table B.3.
                Some((0x02, 0x3A, _)) => {
                    crate::TapeIoError::pending(crate::TapeIoErrorKind::NoMedium)
                }
                // DATA PROTECT / WRITE PROTECTED — the cartridge's
                // physical write-protect switch is on. Annex B Table B.6.
                Some((0x07, 0x27, _)) => {
                    crate::TapeIoError::pending(crate::TapeIoErrorKind::WriteProtected)
                }
                // DATA PROTECT — any other reason (encryption mismatch,
                // WORM violation, etc.).
                Some((0x07, _, _)) => {
                    crate::TapeIoError::pending(crate::TapeIoErrorKind::DataProtect(err))
                }
                _ => crate::TapeIoError::pending(crate::TapeIoErrorKind::CheckCondition(err)),
            }
        }
        #[cfg(target_os = "linux")]
        ScsiError::UnexpectedStatus { .. } => {
            crate::TapeIoError::pending(crate::TapeIoErrorKind::UnexpectedStatus(err))
        }
        #[cfg(target_os = "linux")]
        ScsiError::TransportError { .. } => {
            crate::TapeIoError::pending(crate::TapeIoErrorKind::Transport(err))
        }
        #[cfg(target_os = "linux")]
        ScsiError::Io(_) => crate::TapeIoError::pending(crate::TapeIoErrorKind::Transport(err)),
        ScsiError::Truncated { .. } | ScsiError::InvalidResponse { .. } => {
            crate::TapeIoError::pending(crate::TapeIoErrorKind::MalformedResponse(err))
        }
        ScsiError::InvalidInput(_) | ScsiError::HostCapacityRefused(_) => {
            crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(err))
        }
    }
}

/// Preserve a failed fixed WRITE's validated partial count as error evidence.
/// A residual is not a successful credit; without a consistent count even the
/// command's completion is unknown. Both batch paths use this mapping.
fn failed_fixed_write_error(
    sense: Vec<u8>,
    bytes_transferred: u32,
    records: u32,
    block_size_bytes: u32,
    completion_bytes: u32,
) -> TapeIoError {
    match fixed_records_transferred_from_sense(&sense, records) {
        Some(records_written)
            if validate_residual_claim(records_written, block_size_bytes, completion_bytes)
                .is_ok() =>
        {
            crate::TapeIoError::pending(crate::TapeIoErrorKind::PartialBatchUncommittable {
                requested_records: records,
                written_records: records_written,
                requested_bytes: u64::from(records) * u64::from(block_size_bytes),
                written_bytes: u64::from(records_written) * u64::from(block_size_bytes),
                end_of_medium: false,
                sense: Some(sense),
            })
        }
        _ => completion_unknown_check_condition(sense, bytes_transferred),
    }
}

/// Extract sense key + ASC + ASCQ from fixed-format or descriptor-format
/// SCSI sense.
fn decode_sense_key_asc(sense: &[u8]) -> Option<(u8, u8, u8)> {
    decode_usable_sense(sense).map(|decoded| (decoded.key, decoded.asc, decoded.ascq))
}

fn sense_is_deferred(sense: &[u8]) -> bool {
    decode_usable_sense(sense)
        .map(|decoded| matches!(decoded.response_code, 0x71 | 0x73))
        .unwrap_or(false)
}

/// Build an [`AuditOutcome::ScsiError`] from a [`TapeIoError`],
/// pulling sense bytes out of the inner [`ScsiError`] when the
/// variant carries them. Mirrors `super::scsi_outcome` for the
/// Layer 3a error shape.
fn tape_outcome(err: &TapeIoError, dirty: bool) -> AuditOutcome {
    let sense = match err {
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::CheckCondition(inner),
            ..
        }
        | crate::TapeIoError {
            kind: crate::TapeIoErrorKind::CheckConditionWithResidue { source: inner, .. },
            ..
        }
        | crate::TapeIoError {
            kind: crate::TapeIoErrorKind::Transport(inner),
            ..
        }
        | crate::TapeIoError {
            kind: crate::TapeIoErrorKind::DataProtect(inner),
            ..
        }
        | crate::TapeIoError {
            kind: crate::TapeIoErrorKind::StateInvalidatingReset(inner),
            ..
        } => extract_sense(inner),
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::PartialBatchUncommittable { sense, .. },
            ..
        } => sense.clone(),
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::HardEndOfMedium { sense },
            ..
        } => Some(sense.clone()),
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::GoodWriteTripwire { cause, .. },
            ..
        } => match cause.as_ref() {
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::CheckCondition(inner),
                ..
            }
            | crate::TapeIoError {
                kind: crate::TapeIoErrorKind::CheckConditionWithResidue { source: inner, .. },
                ..
            }
            | crate::TapeIoError {
                kind: crate::TapeIoErrorKind::Transport(inner),
                ..
            }
            | crate::TapeIoError {
                kind: crate::TapeIoErrorKind::DataProtect(inner),
                ..
            }
            | crate::TapeIoError {
                kind: crate::TapeIoErrorKind::StateInvalidatingReset(inner),
                ..
            } => extract_sense(inner),
            _ => None,
        },
        crate::TapeIoError {
            kind: crate::TapeIoErrorKind::WriteFailureWithPositionError { write_error, .. },
            ..
        } => match write_error.as_ref() {
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::PartialBatchUncommittable { sense, .. },
                ..
            } => sense.clone(),
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::HardEndOfMedium { sense },
                ..
            } => Some(sense.clone()),
            _ => None,
        },
        _ => None,
    };
    AuditOutcome::ScsiError {
        sense,
        summary: err.to_string(),
        dirty,
    }
}

fn extract_sense(err: &ScsiError) -> Option<Vec<u8>> {
    match err {
        #[cfg(target_os = "linux")]
        ScsiError::CheckCondition { sense, .. } => Some(sense.clone()),
        #[cfg(target_os = "linux")]
        ScsiError::TransportError { sense, .. } => Some(sense.clone()),
        _ => None,
    }
}

/// Parse READ POSITION long form. IBM LTO SCSI Reference GA32-0928-08,
/// section 5.2.22.3, Table 99: byte 0 bits 7/6/3/2/0 are BOP/EOP/MPU/LONU/BPEW;
/// bytes 4..8 hold the partition, 8..16 the logical object number, and 16..24
/// the logical file identifier, all big endian. LONU invalidates both the logical
/// object number and partition; MPU invalidates only the file identifier.
/// Short responses are malformed.
fn parse_read_position_long(buf: &[u8]) -> Result<TapePositionReport, TapeIoError> {
    const RPL_RESPONSE_LEN: usize = 32;
    const BOP_BIT: u8 = 1 << 7;
    const EOP_BIT: u8 = 1 << 6;
    const LONU_BIT: u8 = 1 << 2;
    const MPU_BIT: u8 = 1 << 3;
    const BPEW_BIT: u8 = 1 << 0;

    if buf.len() < RPL_RESPONSE_LEN {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::MalformedResponse(ScsiError::Truncated {
                got: buf.len(),
                need: RPL_RESPONSE_LEN,
            }),
        ));
    }
    let flags = buf[0];
    let partition_bytes: [u8; 4] = buf[4..8]
        .try_into()
        .expect("32-byte slice contains 4 bytes at offset 4");
    let partition = u32::from_be_bytes(partition_bytes);
    let lba_bytes: [u8; 8] = buf[8..16]
        .try_into()
        .expect("32-byte slice contains 8 bytes at offset 8");
    let lba = u64::from_be_bytes(lba_bytes);

    Ok(TapePositionReport {
        position: TapePosition {
            lba,
            partition,
            beginning_of_partition: (flags & BOP_BIT) != 0,
            end_of_partition: (flags & EOP_BIT) != 0,
            block_position_end_of_warning: (flags & BPEW_BIT) != 0,
        },
        logical_file_identifier: u64::from_be_bytes(
            buf[16..24].try_into().expect("file identifier"),
        ),
        logical_object_number_unknown: flags & LONU_BIT != 0,
        mark_position_unknown: flags & MPU_BIT != 0,
    })
}

impl super::DriveHandle {
    /// Finalize control and parser results at their public return boundary.
    /// Nested adapters share their CDB; distinct dispatched commands still each
    /// publish one outcome, including position proof after a transfer.
    fn with_command_outcome<T>(
        &mut self,
        class: crate::outcome::CommandClass,
        command: impl FnOnce(&mut Self) -> Result<T, TapeIoError>,
    ) -> Result<T, TapeIoError> {
        let boundary = self.transport.outcomes.begin(class);
        let generation = self.identity_generation();
        let mut result = command(self);
        self.finish_command_outcome(boundary, result.as_mut().err(), None, generation);
        result
    }

    /// Publish one transfer result after all completion and cursor arbitration.
    fn finish_command_outcome(
        &mut self,
        boundary: usize,
        error: Option<&mut TapeIoError>,
        transferred: Option<(u32, u64)>,
        generation_before: u64,
    ) {
        use crate::outcome::PositionEffect;
        let position = match self.known_position() {
            Some(position) => PositionEffect::Advanced(position.lba),
            None if self.identity_generation() != generation_before => PositionEffect::Invalidated,
            None => PositionEffect::Forgotten,
        };
        self.transport
            .outcomes
            .finish(boundary, error, transferred, position);
    }

    /// Supply operation authority for commands issued while this guard is held.
    pub fn scoped_outcome_context(
        &self,
        context: crate::outcome::OperationContext,
    ) -> crate::outcome::ContextGuard {
        self.transport.outcomes.scope(context)
    }

    /// Finish a new fact detected by an adapter above this drive using the current owner context.
    pub fn finish_adapter_error(
        &mut self,
        kind: TapeIoErrorKind,
        class: crate::outcome::CommandClass,
    ) -> TapeIoError {
        let error = TapeIoError::new_with_context(kind, class, self.transport.outcomes.context());
        self.retain_operation_failure(0, error.outcome().clone());
        error
    }

    /// Last issued command's classified result, including successful control commands.
    pub fn last_command_outcome(&self) -> Option<&crate::outcome::ClassifiedOutcome> {
        self.transport.outcomes.last()
    }

    /// Failed modifying command after this invocation's dispatch watermark.
    pub fn media_failure_outcome_after(
        &self,
        before: u64,
    ) -> Option<&crate::outcome::ClassifiedOutcome> {
        self.transport.outcomes.media_failure_after(before)
    }

    /// Retain an already-classified final adapter or host failure for subsequent audit settlement.
    /// A watermark keeps the observation within the invocation that actually dispatched media.
    pub fn retain_operation_failure(
        &mut self,
        before: u64,
        outcome: crate::outcome::ClassifiedOutcome,
    ) {
        let dispatches = self.media_write_dispatch_count();
        if dispatches > before {
            self.transport.outcomes.retain_failure(dispatches, outcome);
        }
    }

    /// Whether this failed command's consequence has already been submitted.
    pub fn media_failure_outcome_applied(&self) -> bool {
        self.transport.outcomes.applied()
    }

    /// Mark an outcome consumed only after its persistence attempt has completed.
    pub fn mark_media_failure_outcome_applied(&mut self) {
        self.transport.outcomes.mark_applied();
    }

    /// Generation invalidated by any UA, failed readiness check or uncertain state.
    pub fn identity_generation(&self) -> u64 {
        self.transport.identity_generation()
    }

    /// Bind every subsequent media dispatch (including batches and filemarks)
    /// to the generation under which the caller established BOT identity,
    /// readiness, removal prevention, fence, mode and append position.
    pub fn bind_identity_generation(&mut self, generation: u64) -> Result<(), TapeIoError> {
        self.transport.bind_identity_generation(generation)
    }

    /// Write one block using explicit identity evidence; stale evidence sends no CDB.
    pub fn write_block_with_identity_generation(
        &mut self,
        buf: &[u8],
        generation: u64,
    ) -> Result<WriteOutcome, TapeIoError> {
        self.bind_identity_generation(generation)?;
        self.write_block(buf)
    }

    fn fire_tape_started(&self, operation: AuditOp, cdb: &[u8]) {
        fire_audit(
            &mut lock_drive_shared(&self.shared).audit_hook,
            &AuditEvent::Started {
                subject: self.audit_subject(),
                operation,
                cdb,
                at: SystemTime::now(),
            },
        );
    }

    fn finish_tape_success(&self, operation: AuditOp, duration: Duration) {
        fire_audit(
            &mut lock_drive_shared(&self.shared).audit_hook,
            &AuditEvent::Finished {
                subject: self.audit_subject(),
                operation,
                outcome: AuditOutcome::Success {
                    duration,
                    snapshot_patched: false,
                    dirty: false,
                },
                at: SystemTime::now(),
            },
        );
    }

    fn finish_tape_recovered(&self, operation: AuditOp, duration: Duration, sense: Vec<u8>) {
        fire_audit(
            &mut lock_drive_shared(&self.shared).audit_hook,
            &AuditEvent::Finished {
                subject: self.audit_subject(),
                operation,
                outcome: AuditOutcome::Recovered {
                    duration,
                    sense,
                    summary: "current-sense recovered error; command completed".to_string(),
                },
                at: SystemTime::now(),
            },
        );
    }

    fn finish_tape_error(&mut self, operation: AuditOp, err: &TapeIoError) {
        // A failed command may move the head beyond the cached cursor (LOCATE
        // past EOD returns BLANK CHECK at EOD); require a fresh device position.
        // Filemark refusals moved nothing; dispatch already consumes the permit.
        if self.transport.recovery_permit().is_some()
            && !matches!(operation, AuditOp::TapeWriteFilemarks { .. })
        {
            self.forget_position();
        }
        // A usable variable-WRITE failure may still leave acceptance unproved.
        // Keep its typed sense error, while the command evidence invalidates trust.
        let uncertain = matches!(operation, AuditOp::TapeWrite { .. })
            && self
                .transport
                .outcomes
                .current_evidence()
                .is_some_and(|evidence| {
                    evidence.dispatch == crate::outcome::Dispatch::Issued
                        && evidence.opcode == Some(0x0a)
                        && evidence.block_size.is_none()
                        && evidence.failed
                        && !evidence.current_sense().is_some_and(|sense| {
                            sense.eom
                                && !sense.ili
                                && !sense.filemark
                                && matches!(sense.key, 0 | 1 | 0x0d)
                        })
                        && !evidence.definitely_rejected()
                });
        if matches!(
            err,
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::StateInvalidatingReset(_),
                ..
            }
        ) {
            self.invalidate_for_reset_unit_attention();
        }
        let dirty = uncertain || err.completion_unknown_before_finish();
        if dirty {
            self.mark_position_unknown();
            lock_drive_shared(&self.shared)
                .dirty
                .mark(DirtyCause::CompletionUnknown);
        }
        let outcome = tape_outcome(err, dirty);
        fire_audit(
            &mut lock_drive_shared(&self.shared).audit_hook,
            &AuditEvent::Finished {
                subject: self.audit_subject(),
                operation,
                outcome,
                at: SystemTime::now(),
            },
        );
    }

    fn defer_pipeline_error_audit(&mut self, operation: AuditOp, err: &TapeIoError) {
        // A failed command may move the head beyond the cached cursor (LOCATE
        // past EOD returns BLANK CHECK at EOD); require a fresh device position.
        // Filemark refusals moved nothing; dispatch already consumes the permit.
        if self.transport.recovery_permit().is_some()
            && !matches!(operation, AuditOp::TapeWriteFilemarks { .. })
        {
            self.forget_position();
        }
        if matches!(
            err,
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::StateInvalidatingReset(_),
                ..
            }
        ) {
            self.invalidate_for_reset_unit_attention();
        }
        let dirty = err.completion_unknown_before_finish();
        if dirty {
            self.mark_position_unknown();
            lock_drive_shared(&self.shared)
                .dirty
                .mark(DirtyCause::CompletionUnknown);
        }
        self.pending_pipeline_audits
            .push(super::PendingPipelineAudit {
                operation,
                outcome: tape_outcome(err, dirty),
            });
    }

    fn finish_or_defer_pipeline_error(
        &mut self,
        operation: AuditOp,
        error: &TapeIoError,
        defer: bool,
    ) {
        if defer {
            self.defer_pipeline_error_audit(operation, error);
        } else {
            self.finish_tape_error(operation, error);
        }
    }

    /// Flush one safety-relevant audit completion after its durable fence.
    pub fn flush_pending_pipeline_audit(&mut self) {
        for pending in std::mem::take(&mut self.pending_pipeline_audits) {
            fire_audit(
                &mut lock_drive_shared(&self.shared).audit_hook,
                &AuditEvent::Finished {
                    subject: self.audit_subject(),
                    operation: pending.operation,
                    outcome: pending.outcome,
                    at: SystemTime::now(),
                },
            );
        }
    }

    /// Emit the coalesced window Started event. This is also the planned-CDB
    /// intent marker and therefore runs before the first window ioctl.
    pub fn begin_pipelined_write_window(
        &self,
        command_count: u32,
        bytes: u64,
        first_records: u32,
        last_records: u32,
    ) {
        let operation = AuditOp::TapeWriteWindow {
            bay: self.bay_address(),
            command_count,
            bytes,
            first_records,
            last_records,
        };
        self.fire_tape_started(operation, &[]);
    }

    /// Finish a successful coalesced write-window span.
    pub fn finish_pipelined_write_window_success(
        &self,
        command_count: u32,
        bytes: u64,
        first_records: u32,
        last_records: u32,
        duration: Duration,
    ) {
        self.finish_tape_success(
            AuditOp::TapeWriteWindow {
                bay: self.bay_address(),
                command_count,
                bytes,
                first_records,
                last_records,
            },
            duration,
        );
    }

    /// Finish a failed coalesced write-window span after safety persistence.
    pub fn finish_pipelined_write_window_error(
        &mut self,
        command_count: u32,
        bytes: u64,
        first_records: u32,
        last_records: u32,
        err: &TapeIoError,
    ) {
        self.finish_tape_error(
            AuditOp::TapeWriteWindow {
                bay: self.bay_address(),
                command_count,
                bytes,
                first_records,
                last_records,
            },
            err,
        );
    }

    /// Issue SSC `REWIND` (CDB `0x01`). The drive moves to BOT on
    /// partition 0; IMMED is **not** set so this call returns only
    /// after the head reaches BOT. Transport errors mark the parent
    /// `LibraryHandle` dirty with cause
    /// [`DirtyCause::CompletionUnknown`]; CHECK CONDITION (including
    /// the [`crate::TapeIoErrorKind::NoMedium`] mapping) leaves the snapshot
    /// clean because the physical state is known.
    pub fn rewind(&mut self) -> Result<(), TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Position, |drive| {
            drive.invalidate_append_position();
            let op = AuditOp::TapeRewind {
                bay: drive.bay_address(),
            };
            let cdb = remanence_scsi::rewind::build_cdb();

            drive.fire_tape_started(op, &cdb);

            drive.transport.set_timeout_for(TimeoutClass::Rewind);
            let started = Instant::now();
            match drive.transport.execute_none_nonmedia(&cdb) {
                Ok(()) => {
                    drive.record_device_position(TapePosition {
                        lba: 0,
                        partition: 0,
                        beginning_of_partition: true,
                        end_of_partition: false,
                        block_position_end_of_warning: false,
                    });
                    drive.finish_tape_success(op, started.elapsed());
                    Ok(())
                }
                Err(e) => {
                    let mapped = map_scsi(e);
                    drive.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })
    }

    /// Issue READ POSITION long-form (service action 6, CDB `0x34`).
    /// Returns the drive's current tape position including BPEW. The
    /// long form fits the full 64-bit LBA — Layer 3a does not expose
    /// the short form. Read-only: never marks the snapshot dirty on
    /// success; transport errors do, same as any other Layer 3a
    /// method.
    pub fn position(&mut self) -> Result<TapePosition, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Position, |drive| {
            drive.position_report().and_then(|report| {
                if report.logical_object_number_unknown {
                    Err(crate::TapeIoError::pending(
                        crate::TapeIoErrorKind::OperationFailed(
                            "READ POSITION reports unknown logical object number".into(),
                        ),
                    ))
                } else {
                    Ok(report.position)
                }
            })
        })
    }

    /// Issue READ POSITION and preserve the long-form validity and file fields.
    pub fn position_report(&mut self) -> Result<TapePositionReport, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Position, |drive| {
            let op = AuditOp::TapeReadPosition {
                bay: drive.bay_address(),
            };
            let cdb = remanence_scsi::read_position::build_cdb_long();

            drive.fire_tape_started(op, &cdb);

            let started = Instant::now();
            match drive.read_position_report_with_cdb(&cdb) {
                Ok(pos) => {
                    drive.finish_tape_success(op, started.elapsed());
                    Ok(pos)
                }
                Err(mapped) => {
                    drive.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })
    }

    /// Query the drive's current TapeAlert flags via LOG SENSE page 0x2E.
    ///
    /// This is a read-only status command. Malformed LOG SENSE payloads surface
    /// as [`crate::TapeIoErrorKind::MalformedResponse`] so callers can distinguish a
    /// successful CDB with unusable medium-sourced bytes from CHECK CONDITION or
    /// transport failure.
    pub fn read_tape_alerts(&mut self) -> Result<TapeAlerts, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::SenseStatus, |drive| {
            let op = AuditOp::TapeReadAlerts {
                bay: drive.bay_address(),
            };
            let cdb = remanence_scsi::log_sense::build_tape_alert_cdb(
                remanence_scsi::log_sense::TAPE_ALERT_RESPONSE_LEN,
            );
            drive.fire_tape_started(op, &cdb);

            let started = Instant::now();
            drive.transport.set_timeout_for(TimeoutClass::TapeStatus);
            let mut buf = [0u8; remanence_scsi::log_sense::TAPE_ALERT_RESPONSE_LEN as usize];
            match drive.transport.execute_in(&cdb, &mut buf) {
                Ok(outcome) => {
                    let bytes = (outcome.bytes_transferred as usize).min(buf.len());
                    match remanence_scsi::log_sense::parse_response(&buf[..bytes]) {
                        Ok(alerts) => {
                            drive.finish_tape_success(op, started.elapsed());
                            Ok(alerts)
                        }
                        Err(err) => {
                            let err = crate::TapeIoError::pending(
                                crate::TapeIoErrorKind::MalformedResponse(err),
                            );
                            drive.finish_tape_error(op, &err);
                            Err(err)
                        }
                    }
                }
                Err(e) => {
                    let mapped = map_scsi(e);
                    drive.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })
    }

    /// Query cumulative write/read error counters via LOG SENSE pages 02h/03h.
    pub fn read_error_counters(&mut self) -> Result<DriveErrorCounters, TapeIoError> {
        let write = self.read_error_counter_page(
            remanence_scsi::log_sense::PAGE_WRITE_ERROR_COUNTER,
            remanence_scsi::log_sense::build_write_error_counter_cdb,
        )?;
        let read = self.read_error_counter_page(
            remanence_scsi::log_sense::PAGE_READ_ERROR_COUNTER,
            remanence_scsi::log_sense::build_read_error_counter_cdb,
        )?;
        Ok(DriveErrorCounters {
            write_errors_corrected: write.errors_corrected,
            write_errors_uncorrected: write.errors_uncorrected,
            read_errors_corrected: read.errors_corrected,
            read_errors_uncorrected: read.errors_uncorrected,
        })
    }

    /// Issue READ END OF WRAP POSITION (`A3h/1Fh/45h`, long form) and
    /// parse the response — the wrap-map harvest read.
    ///
    /// Read-direction only; issuing it never modifies media or drive
    /// state. The returned data is the drive's **load snapshot**: valid
    /// at load, stale after any write in the same load, and not
    /// refreshed by re-issuing the command. Harvest timing and cache
    /// lifecycle live in the calibration layer above; this method does
    /// nothing about them.
    ///
    /// Error mapping, load-bearing for the §6.5 transitions:
    /// - [`crate::TapeIoErrorKind::CheckCondition`] — the drive rejected the
    ///   command (the runtime unsupported-format path);
    /// - [`crate::TapeIoErrorKind::Transport`] — completion unknown;
    /// - [`crate::TapeIoErrorKind::MalformedResponse`] — the CDB succeeded but the
    ///   response bytes failed wire validation.
    ///
    /// The latter two are the "transport or parse failure" arm: the
    /// layer above leaves the volume uncalibrated rather than serving
    /// an old map.
    pub fn read_end_of_wrap_position(
        &mut self,
    ) -> Result<remanence_scsi::read_end_of_wrap_position::EndOfWrapPositions, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::OtherControl, |drive| {
            use remanence_scsi::read_end_of_wrap_position as reowp;
            let op = AuditOp::TapeReadWrapPositions {
                bay: drive.bay_address(),
            };
            let cdb = reowp::build_cdb(reowp::ALLOC_LEN);
            drive.fire_tape_started(op, &cdb);

            let started = Instant::now();
            drive.transport.set_timeout_for(TimeoutClass::TapeStatus);
            let mut buf = vec![0u8; reowp::ALLOC_LEN as usize];
            match drive.transport.execute_in(&cdb, &mut buf) {
                Ok(outcome) => {
                    let bytes = (outcome.bytes_transferred as usize).min(buf.len());
                    match reowp::parse_response(&buf[..bytes]) {
                        Ok(positions) => {
                            drive.finish_tape_success(op, started.elapsed());
                            Ok(positions)
                        }
                        Err(err) => {
                            let err = crate::TapeIoError::pending(
                                crate::TapeIoErrorKind::MalformedResponse(err),
                            );
                            drive.finish_tape_error(op, &err);
                            Err(err)
                        }
                    }
                }
                Err(e) => {
                    let mapped = map_scsi(e);
                    drive.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })
    }

    /// Probe REPORT SUPPORTED OPERATION CODES for READ END OF WRAP
    /// POSITION support (`A3h/001Fh`).
    ///
    /// The design detects REOWP capability by this probe rather than an
    /// INQUIRY-derived generation table, so a drive that surprises us
    /// degrades instead of erroring. The probe keys on `(A3h, 001Fh)` —
    /// RSOC has no room for the `45h` qualifier, so a drive that
    /// affirms the pair but still rejects the qualifier at runtime is
    /// handled by [`Self::read_end_of_wrap_position`]'s rejection path.
    ///
    /// Like TEST UNIT READY, this pure capability query fires no audit
    /// events.
    pub fn probe_read_end_of_wrap_position_support(
        &mut self,
    ) -> Result<remanence_scsi::report_supported_opcodes::OpcodeSupport, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::OtherControl, |drive| {
            use remanence_scsi::read_end_of_wrap_position as reowp;
            use remanence_scsi::report_supported_opcodes as rsoc;
            const PROBE_ALLOC_LEN: u32 = 64;
            let cdb = reowp::capability_probe_cdb(PROBE_ALLOC_LEN);
            drive.transport.set_timeout_for(TimeoutClass::TapeStatus);
            let mut buf = [0u8; PROBE_ALLOC_LEN as usize];
            match drive.transport.execute_in(&cdb, &mut buf) {
                Ok(outcome) => {
                    let bytes = (outcome.bytes_transferred as usize).min(buf.len());
                    rsoc::parse_one_command_response(&buf[..bytes]).map_err(|value| {
                        crate::TapeIoError::pending(crate::TapeIoErrorKind::MalformedResponse(
                            value,
                        ))
                    })
                }
                Err(e) => Err(map_scsi(e)),
            }
        })
    }

    /// Issue TEST UNIT READY as a read-only liveness probe.
    pub fn test_unit_ready(&mut self) -> Result<(), TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::SenseStatus, |drive| {
            let cdb = [0u8; 6];
            drive.transport.set_timeout_for(TimeoutClass::TapeStatus);
            drive
                .transport
                .execute_none_nonmedia(&cdb)
                .map_err(map_scsi)
        })
    }

    /// Issue TEST UNIT READY and classify media readiness without sending any
    /// media-access or configuration command.
    pub fn probe_media_readiness(&mut self, family: MediaFamily) -> MediaReadiness {
        let cdb = [0u8; 6];
        self.transport.set_timeout_for(TimeoutClass::TapeStatus);
        let boundary = self
            .transport
            .outcomes
            .begin(crate::outcome::CommandClass::SenseStatus);
        let mut result = self
            .transport
            .execute_none_nonmedia(&cdb)
            .map_err(|err| crate::DriveOpError::pending(crate::DriveOpErrorKind::ScsiError(err)));
        self.transport
            .outcomes
            .finish_control(boundary, result.as_mut().err());
        match result {
            Ok(()) => MediaReadiness::pending(crate::MediaReadinessKind::Ready).with_outcome(
                self.transport
                    .outcomes
                    .last()
                    .expect("readiness completion")
                    .clone(),
            ),
            Err(error) => classify_media_readiness_error_ref(&error, family),
        }
    }

    /// Poll TEST UNIT READY with the shared bounded readiness state machine.
    ///
    /// `initial` lets a caller feed an observation it already issued into the
    /// same epoch without sending a duplicate command. The event callback is
    /// invoked for every observation and cancellation before this method
    /// returns, allowing higher layers to durably record fences and publish
    /// progress without reimplementing the polling rules.
    ///
    /// This form never sends SSC LOAD; see
    /// [`Self::wait_for_media_readiness_with_initializing_load`].
    pub fn wait_for_media_readiness(
        &mut self,
        family: MediaFamily,
        initial: Option<MediaReadiness>,
        options: MediaReadinessWaitOptions,
        cancellation: impl FnMut() -> Option<String>,
        event: impl for<'a> FnMut(MediaReadinessWaitEvent<'a>) -> Result<(), String>,
    ) -> Result<MediaReadinessPoll, String> {
        self.wait_for_media_readiness_with_initializing_load(
            family,
            initial,
            options,
            0,
            cancellation,
            event,
        )
    }

    /// Poll TEST UNIT READY like [`Self::wait_for_media_readiness`], and send
    /// up to `load_budget` SSC LOAD (IMMED) commands while the drive answers
    /// `NOT READY / INITIALIZING COMMAND REQUIRED` (`02/04/02`).
    ///
    /// A drive holding an unthreaded cartridge, for example after an SSC
    /// UNLOAD that no changer move followed, answers `02/04/02` until a host
    /// sends LOAD; polling alone never ends that state. Callers pass a
    /// non-zero budget only when changer inventory shows the cartridge
    /// physically in this drive, and derive the budget from the operation's
    /// durable history so that a resumed operation does not repeat the LOAD
    /// (see [`MEDIA_READINESS_MAX_INITIALIZING_LOADS`]).
    ///
    /// The LOAD is sent only in waiting mode (`options.wait`). Before it the
    /// loop emits [`MediaReadinessWaitEvent::InitializingLoad`] so the caller
    /// can record the attempt, and after it the loop probes TEST UNIT READY
    /// again at once. A failed LOAD emits
    /// [`MediaReadinessWaitEvent::InitializingLoadFailed`]; the wait keeps
    /// polling when the failure classifies as a retryable readiness state and
    /// otherwise returns that classification.
    pub fn wait_for_media_readiness_with_initializing_load(
        &mut self,
        family: MediaFamily,
        initial: Option<MediaReadiness>,
        options: MediaReadinessWaitOptions,
        load_budget: u32,
        cancellation: impl FnMut() -> Option<String>,
        event: impl for<'a> FnMut(MediaReadinessWaitEvent<'a>) -> Result<(), String>,
    ) -> Result<MediaReadinessPoll, String> {
        self.wait_for_media_readiness_with_load_admission(
            family,
            initial,
            options,
            load_budget,
            cancellation,
            event,
            &mut || Ok(()),
        )
    }

    /// Like the initializing-load wait, with final admission after the event
    /// callback and drive audit. Refusal sends no LOAD.
    #[allow(clippy::too_many_arguments)]
    pub fn wait_for_media_readiness_with_load_admission(
        &mut self,
        family: MediaFamily,
        initial: Option<MediaReadiness>,
        options: MediaReadinessWaitOptions,
        load_budget: u32,
        mut cancellation: impl FnMut() -> Option<String>,
        mut event: impl for<'a> FnMut(MediaReadinessWaitEvent<'a>) -> Result<(), String>,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<MediaReadinessPoll, String> {
        const CANCEL_SLEEP_SLICE: Duration = Duration::from_millis(250);

        let started = Instant::now();
        let mut attempts = 0_u64;
        let mut initial = initial;
        let mut loads_remaining = load_budget;
        let mut unit_attention_seen = BTreeSet::<(u8, u8)>::new();
        loop {
            if let Some(reason) = cancellation() {
                event(MediaReadinessWaitEvent::Cancelled(reason.as_str()))?;
                return Err(format!("media readiness interrupted by {reason}"));
            }

            attempts = attempts.saturating_add(1);
            let mut readiness = initial
                .take()
                .unwrap_or_else(|| self.probe_media_readiness(family));
            if let crate::MediaReadiness {
                kind: crate::MediaReadinessKind::UnitAttention { asc, ascq },
                ..
            } = &readiness
            {
                if !unit_attention_seen.insert((*asc, *ascq)) {
                    readiness = crate::MediaReadiness::pending(
                        crate::MediaReadinessKind::RepeatedUnitAttention {
                            asc: *asc,
                            ascq: *ascq,
                        },
                    )
                    .with_outcome(readiness.outcome().clone());
                }
            }
            let elapsed = started.elapsed();
            let load_now =
                options.wait && loads_remaining > 0 && readiness.requires_initializing_command();
            let terminal = readiness.is_ready() || !options.wait || !readiness.is_retryable_wait();
            let timed_out = !terminal && !load_now && elapsed >= options.timeout;
            let poll = MediaReadinessPoll {
                readiness,
                attempts,
                elapsed,
                timed_out,
            };
            event(MediaReadinessWaitEvent::Poll(&poll))?;
            if load_now {
                sleep_media_readiness_poll(INITIALIZING_LOAD_SETTLE);
                if let Some(reason) = cancellation() {
                    event(MediaReadinessWaitEvent::Cancelled(reason.as_str()))?;
                    return Err(format!("media readiness interrupted by {reason}"));
                }
                event(MediaReadinessWaitEvent::InitializingLoad(&poll))?;
                loads_remaining -= 1;
                // A LOAD is a new load boundary: the drive may report the
                // same unit attention it reported before the cartridge was
                // threaded, which is not a repeat within this epoch.
                unit_attention_seen.clear();
                if let Err(error) = self.load_immediate_with_admission(admit) {
                    let crate::DriveOpError {
                        kind: crate::DriveOpErrorKind::ScsiError(_),
                        ..
                    } = &error
                    else {
                        return Err(error.to_string());
                    };
                    let failure = classify_media_readiness_error_ref(&error, family);
                    let detail = error.to_string();
                    event(MediaReadinessWaitEvent::InitializingLoadFailed {
                        readiness: &failure,
                        detail: detail.as_str(),
                    })?;
                    if !failure.is_retryable_wait() {
                        return Ok(MediaReadinessPoll {
                            readiness: failure,
                            attempts,
                            elapsed: started.elapsed(),
                            timed_out: false,
                        });
                    }
                }
                continue;
            }
            if terminal || timed_out {
                self.complete_readiness_loads(&poll.readiness, options.timeout)
                    .map_err(|error| error.to_string())?;
                return Ok(poll);
            }

            let sleep_for = media_readiness_poll_interval(elapsed, options.poll_interval);
            let mut remaining = std::cmp::min(sleep_for, options.timeout.saturating_sub(elapsed));
            while remaining > Duration::ZERO {
                if let Some(reason) = cancellation() {
                    event(MediaReadinessWaitEvent::Cancelled(reason.as_str()))?;
                    return Err(format!("media readiness interrupted by {reason}"));
                }
                let chunk = std::cmp::min(CANCEL_SLEEP_SLICE, remaining);
                sleep_media_readiness_poll(chunk);
                remaining = remaining.saturating_sub(chunk);
            }
        }
    }

    fn read_error_counter_page(
        &mut self,
        page_code: u8,
        build_cdb: fn(u16) -> [u8; 10],
    ) -> Result<ErrorCounterPage, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::SenseStatus, |drive| {
            let op = AuditOp::TapeReadAlerts {
                bay: drive.bay_address(),
            };
            let cdb = build_cdb(remanence_scsi::log_sense::ERROR_COUNTER_RESPONSE_LEN);
            drive.fire_tape_started(op, &cdb);

            let started = Instant::now();
            drive.transport.set_timeout_for(TimeoutClass::TapeStatus);
            let mut buf = [0u8; remanence_scsi::log_sense::ERROR_COUNTER_RESPONSE_LEN as usize];
            match drive.transport.execute_in(&cdb, &mut buf) {
                Ok(outcome) => {
                    let bytes = (outcome.bytes_transferred as usize).min(buf.len());
                    match remanence_scsi::log_sense::parse_error_counter_response(
                        &buf[..bytes],
                        page_code,
                    ) {
                        Ok(page) => {
                            drive.finish_tape_success(op, started.elapsed());
                            Ok(page)
                        }
                        Err(err) => {
                            let err = crate::TapeIoError::pending(
                                crate::TapeIoErrorKind::MalformedResponse(err),
                            );
                            drive.finish_tape_error(op, &err);
                            Err(err)
                        }
                    }
                }
                Err(err) => {
                    let mapped = map_scsi(err);
                    drive.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })
    }

    /// Issue LOCATE(16) (CDB `0x92`) — seek to `lba` in partition 0.
    /// Heads block until the seek completes. Follows with an inline
    /// READ POSITION so the caller learns where the head actually
    /// settled without a second round-trip. Transport errors flip
    /// the parent dirty bit with cause
    /// [`DirtyCause::CompletionUnknown`].
    pub fn locate(&mut self, lba: u64) -> Result<TapePosition, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Position, |drive| {
            drive.invalidate_append_position();
            let op = AuditOp::TapeLocate {
                bay: drive.bay_address(),
                lba,
            };
            let cdb = remanence_scsi::locate::build_cdb(lba);

            drive.fire_tape_started(op, &cdb);

            drive.transport.set_timeout_for(TimeoutClass::Positioning);
            let started = Instant::now();
            let result = drive.transport.execute_none_nonmedia(&cdb);
            match result {
                Ok(()) => match drive.read_position_inline() {
                    Ok(pos) => {
                        drive.finish_tape_success(op, started.elapsed());
                        Ok(pos)
                    }
                    Err(mapped) => {
                        drive.finish_tape_error(op, &mapped);
                        Err(mapped)
                    }
                },
                Err(e) => {
                    let mapped = map_scsi(e);
                    drive.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })
    }

    /// Issue SPACE (`0x11` 6-byte or `0x91` 16-byte form) for
    /// relative motion. `count` is signed (negative is backward);
    /// `kind` selects motion type. The short form is used when
    /// `count` fits in 24-bit signed (±8 388 607), the long form
    /// otherwise — this is internal to `space()`.
    ///
    /// SPACE can stop short of the requested count when it hits a
    /// file mark, EOD, BOP, or EOM. SSC-5 surfaces that as CHECK
    /// CONDITION with VALID + INFORMATION carrying the residual; it
    /// is **not** a Layer 3a error — the operation succeeded with a
    /// boundary signal. [`SpaceResult::stopped_at_boundary`] is set
    /// and `units_traversed = count - residual`.
    ///
    /// Transport errors flip the parent dirty bit with
    /// [`DirtyCause::CompletionUnknown`], same as the other Layer 3a
    /// methods.
    pub fn space(&mut self, count: i64, kind: SpaceKind) -> Result<SpaceResult, TapeIoError> {
        self.invalidate_append_position();
        self.space_with_error_audit(count, kind, false)
    }

    /// Pipeline-ordered SPACE whose error completion is deferred until the
    /// caller persists the durable tape-I/O fence.
    pub fn space_pipelined(
        &mut self,
        count: i64,
        kind: SpaceKind,
    ) -> Result<SpaceResult, TapeIoError> {
        self.space_with_error_audit(count, kind, true)
    }

    fn space_with_error_audit(
        &mut self,
        count: i64,
        kind: SpaceKind,
        defer_error_audit: bool,
    ) -> Result<SpaceResult, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Position, |drive| {
            drive.invalidate_append_position();
            use remanence_scsi::space::{self as sp, SpaceCode};

            // IBM LTO drives only implement CODE 0 (Blocks), 1
            // (Filemarks), and 3 (End of Data) per the IBM LTO SCSI
            // Reference SPACE table; CODE 2 (sequential filemarks) is
            // listed as reserved. Issuing it would yield INVALID FIELD
            // IN CDB at runtime on hardware — reject at the API
            // boundary so the failure is locatable.
            let scsi_code = match kind {
                SpaceKind::Blocks => SpaceCode::Blocks,
                SpaceKind::Filemarks => SpaceCode::Filemarks,
                SpaceKind::EndOfData => SpaceCode::EndOfData,
                SpaceKind::SequentialFilemarks => {
                    return Err(crate::TapeIoError::pending(
                        crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                            "SpaceKind::SequentialFilemarks (CODE 2) is reserved on IBM LTO; \
                     issue separate Filemarks / Blocks space() calls instead",
                        )),
                    ));
                }
            };

            // SPACE(EndOfData) ignores `count`. For the other kinds, pick
            // SPACE(6) when the count fits in 24-bit signed, SPACE(16)
            // otherwise. The CDB-builder layer handles encoding; we hand
            // it a reference-sized slice via the matching arm.
            let op = AuditOp::TapeSpace {
                bay: drive.bay_address(),
                count,
                kind,
            };

            let cdb6_buf;
            let cdb16_buf;
            let cdb: &[u8] = if matches!(kind, SpaceKind::EndOfData) {
                // EndOfData with count=0 always fits SPACE(6); save 10
                // bytes on the wire.
                cdb6_buf = sp::build_cdb_6(scsi_code, 0);
                &cdb6_buf
            } else if sp::fits_in_space6(count) {
                cdb6_buf = sp::build_cdb_6(scsi_code, count as i32);
                &cdb6_buf
            } else {
                cdb16_buf = sp::build_cdb_16(scsi_code, count);
                &cdb16_buf
            };

            drive.fire_tape_started(op, cdb);

            drive.transport.set_timeout_for(TimeoutClass::Space);
            let started = Instant::now();
            let result = drive.transport.execute_none_nonmedia(cdb);

            // Detect "spaced to boundary" early-stop. Per SSC-5 §6.10 the
            // drive raises CHECK CONDITION (key = NO SENSE 0 or BLANK
            // CHECK 8) with VALID + INFORMATION = residual count. That's
            // a successful operation with a stop signal, not an error.
            let (units_traversed, stopped_at_boundary) = match &result {
                Ok(()) => (
                    // EndOfData drove all the way; the drive doesn't
                    // report distance traversed. units_traversed is 0
                    // for EndOfData; for the other kinds, full count.
                    if matches!(kind, SpaceKind::EndOfData) {
                        0
                    } else {
                        count
                    },
                    false,
                ),
                Err(ScsiError::CheckCondition { sense, .. }) => {
                    if let Some(residual) = space_residual_if_early_stop(sense) {
                        (units_traversed_from_space_residual(count, residual), true)
                    } else {
                        // Not an early-stop; will surface via the
                        // normal error path below.
                        (0, false)
                    }
                }
                _ => (0, false),
            };

            match result {
                Ok(()) => match drive.read_position_inline() {
                    Ok(position_after) => {
                        drive.finish_tape_success(op, started.elapsed());
                        Ok(SpaceResult::from_device_position(
                            units_traversed,
                            stopped_at_boundary,
                            position_after,
                        ))
                    }
                    Err(mapped) => {
                        drive.finish_or_defer_pipeline_error(op, &mapped, defer_error_audit);
                        Err(mapped)
                    }
                },
                Err(e) => {
                    // CHECK CONDITION with VALID+residual = early-stop
                    // boundary success. Read position and return
                    // SpaceResult. Otherwise treat as a normal error.
                    if stopped_at_boundary {
                        match drive.read_position_inline() {
                            Ok(position_after) => {
                                drive.finish_tape_success(op, started.elapsed());
                                return Ok(SpaceResult::from_device_position(
                                    units_traversed,
                                    true,
                                    position_after,
                                ));
                            }
                            Err(rp_err) => {
                                // The SPACE succeeded with a boundary
                                // signal, but the inline RP failed.
                                // That's an RP-side failure; preserve
                                // the dirty-flip semantics of RP.
                                drive.finish_or_defer_pipeline_error(
                                    op,
                                    &rp_err,
                                    defer_error_audit,
                                );
                                return Err(rp_err);
                            }
                        }
                    }
                    let mapped = map_scsi(e);
                    drive.finish_or_defer_pipeline_error(op, &mapped, defer_error_audit);
                    Err(mapped)
                }
            }
        })
    }

    /// Issue fixed-mode WRITE(6) for one contiguous batch of records.
    ///
    /// `buf.len()` must be an exact multiple of `block_size_bytes`.
    /// The resulting CDB sets FIXED=1 and uses transfer length =
    /// record count, not bytes. Clean completion advances the
    /// arithmetic cursor without a READ POSITION; EW/EOM current
    /// sense performs one post-event READ POSITION and uses its delta
    /// as the accepted-record arbiter.
    pub fn write_block_batch(
        &mut self,
        buf: &[u8],
        block_size_bytes: u32,
    ) -> Result<WriteBatchOutcome, TapeIoError> {
        let boundary = self
            .transport
            .outcomes
            .begin(crate::outcome::CommandClass::Write);
        let generation = self.identity_generation();
        let mut result = (|| {
            self.ensure_data_command_state_valid(true)?;
            let records = validate_fixed_batch("write_block_batch", buf.len(), block_size_bytes)?;
            let effective_batch = self.effective_write_batch_blocks_for(block_size_bytes);
            if records > effective_batch {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "write_block_batch: record count exceeds effective sg/HBA batch size",
                    )),
                ));
            }

            let position_before = self.seed_expected_position()?;
            let len_u32 = u32::try_from(buf.len()).map_err(|_| {
                crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(
                    ScsiError::InvalidInput(
                        "write_block_batch: transfer exceeds u32 byte accounting",
                    ),
                ))
            })?;
            let op = AuditOp::TapeWrite {
                bay: self.bay_address(),
                len: len_u32,
            };
            let cdb = remanence_scsi::read_write::build_write_fixed_cdb(records);

            self.fire_tape_started(op, &cdb);
            self.transport.set_timeout_for(TimeoutClass::TapeIo);
            let started = Instant::now();
            let result = match self.transport.dispatch_media_out(&cdb, buf) {
                Ok(outcome) => Ok(outcome),
                Err(MediaDispatchError::NotDispatched(err)) => {
                    // The media gate refused pre-dispatch (fence not
                    // durable): no CDB was issued, physical state is
                    // unchanged. Pair the started audit and stop.
                    self.finish_tape_error(op, &err);
                    return Err(err);
                }
                Err(MediaDispatchError::Scsi(err)) => Err(err),
            };

            match result {
                Ok(outcome) => {
                    if outcome.bytes_transferred != len_u32 {
                        let written_records =
                            (outcome.bytes_transferred / block_size_bytes).min(records);
                        let mapped = crate::TapeIoError::pending(
                            crate::TapeIoErrorKind::PartialBatchUncommittable {
                                requested_records: records,
                                written_records,
                                requested_bytes: u64::from(len_u32),
                                written_bytes: u64::from(outcome.bytes_transferred),
                                end_of_medium: false,
                                sense: None,
                            },
                        );
                        self.mark_position_unknown();
                        self.finish_tape_error(op, &mapped);
                        return Err(mapped);
                    }
                    let position_after =
                        match self.advance_expected_position(records, 0, buf.len() as u64) {
                            Ok(position_after) => position_after.position(),
                            Err(err) => {
                                self.mark_position_unknown();
                                self.finish_tape_error(op, &err);
                                return Err(err);
                            }
                        };
                    self.finish_tape_success(op, started.elapsed());
                    Ok(WriteBatchOutcome::from_computed_position(
                        records,
                        len_u32,
                        false,
                        false,
                        position_after,
                    ))
                }
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                }) => {
                    let completion_bytes = transfer_bytes_from_sense(
                        &sense,
                        bytes_transferred,
                        len_u32,
                        Some(block_size_bytes),
                    );
                    if is_reset_unit_attention(&sense) {
                        self.invalidate_for_reset_unit_attention();
                    }
                    if sense_is_deferred(&sense) {
                        let mapped = completion_unknown_check_condition(sense, bytes_transferred);
                        self.finish_tape_error(op, &mapped);
                        return Err(mapped);
                    }

                    if let Some(signal) = write_eom_signal(&sense) {
                        match self.read_position_inline() {
                            Ok(position_after) => {
                                let records_written = match records_delta_between(
                                    position_before,
                                    position_after,
                                    records,
                                ) {
                                    Some(delta) => delta,
                                    None => {
                                        let mapped = completion_unknown_check_condition(
                                            sense,
                                            bytes_transferred,
                                        );
                                        self.finish_tape_error(op, &mapped);
                                        return Err(mapped);
                                    }
                                };
                                let bytes_written =
                                    records_written.saturating_mul(block_size_bytes);
                                if validate_residual_claim(
                                    records_written,
                                    block_size_bytes,
                                    completion_bytes,
                                )
                                .is_err()
                                {
                                    self.pipeline_diagnostics.residual_claim_mismatches = self
                                        .pipeline_diagnostics
                                        .residual_claim_mismatches
                                        .saturating_add(1);
                                } else if records_written == records
                                    && completion_bytes == len_u32
                                    && !signal.end_of_medium
                                {
                                    self.transport.soft_warning_completed(&cdb, len_u32);
                                }
                                if sense_is_current_recovered(&sense) {
                                    self.finish_tape_recovered(op, started.elapsed(), sense);
                                } else {
                                    self.finish_tape_success(op, started.elapsed());
                                }
                                return Ok(WriteBatchOutcome::from_device_position(
                                    records_written,
                                    bytes_written,
                                    signal.early_warning,
                                    signal.end_of_medium,
                                    position_after,
                                ));
                            }
                            Err(rp_err) => {
                                self.finish_tape_error(op, &rp_err);
                                return Err(rp_err);
                            }
                        }
                    }

                    if sense_is_current_recovered_without_terminal_flags(&sense) {
                        if validate_residual_claim(records, block_size_bytes, completion_bytes)
                            .is_err()
                        {
                            let mapped =
                                completion_unknown_check_condition(sense, bytes_transferred);
                            self.finish_tape_error(op, &mapped);
                            return Err(mapped);
                        }
                        let position_after =
                            match self.advance_expected_position(records, 0, u64::from(len_u32)) {
                                Ok(position_after) => position_after.position(),
                                Err(err) => {
                                    self.mark_position_unknown();
                                    self.finish_tape_error(op, &err);
                                    return Err(err);
                                }
                            };
                        self.finish_tape_recovered(op, started.elapsed(), sense);
                        return Ok(WriteBatchOutcome::from_computed_position(
                            records,
                            len_u32,
                            false,
                            false,
                            position_after,
                        ));
                    }

                    let mapped = failed_fixed_write_error(
                        sense,
                        bytes_transferred,
                        records,
                        block_size_bytes,
                        completion_bytes,
                    );
                    self.mark_position_unknown();
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
                Err(e) => {
                    let mapped = map_scsi(e);
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })();
        let transferred = result
            .as_ref()
            .ok()
            .map(|value| (value.records_written, u64::from(value.bytes_written)));
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        result
    }

    /// Issue one prebuilt fixed-mode WRITE(6) from the pipelined submitter.
    /// Clean data completions are audit-free and are recorded in-place before
    /// cursor arithmetic and before an independent tripwire operation.
    pub fn write_block_batch_pipelined(
        &mut self,
        buf: &[u8],
        block_size_bytes: u32,
        cdb: &[u8],
    ) -> Result<WriteBatchOutcome, TapeIoError> {
        let boundary = self
            .transport
            .outcomes
            .begin(crate::outcome::CommandClass::Write);
        let generation = self.identity_generation();
        let mut result = (|| {
            self.ensure_data_command_state_valid(true)?;
            let records =
                validate_fixed_batch("write_block_batch_pipelined", buf.len(), block_size_bytes)?;
            let effective_batch = self.effective_write_batch_blocks_for(block_size_bytes);
            if records > effective_batch {
                return Err(crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                    "write_block_batch_pipelined: record count exceeds effective sg/HBA batch size",
                ))));
            }
            let expected_cdb = remanence_scsi::read_write::build_write_fixed_cdb(records);
            if cdb != expected_cdb {
                return Err(crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                "write_block_batch_pipelined: prebuilt CDB does not encode the buffer record count",
            ))));
            }

            let position_before = self.seed_expected_position()?;
            let len_u32 = u32::try_from(buf.len()).map_err(|_| {
                crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(
                    ScsiError::InvalidInput(
                        "write_block_batch_pipelined: transfer exceeds u32 byte accounting",
                    ),
                ))
            })?;
            let operation = AuditOp::TapeWrite {
                bay: self.bay_address(),
                len: len_u32,
            };

            self.transport.set_timeout_for(TimeoutClass::TapeIo);
            let ioctl_started = Instant::now();
            if let Some(previous_completion) = self.pipeline_diagnostics.previous_completion {
                self.pipeline_diagnostics.gap_us.record(duration_us(
                    ioctl_started.duration_since(previous_completion),
                ));
            }
            self.pipeline_diagnostics
                .first_submit
                .get_or_insert(ioctl_started);
            let result = match self.transport.dispatch_media_out(cdb, buf) {
                Ok(outcome) => Ok(outcome),
                Err(MediaDispatchError::NotDispatched(err)) => {
                    // The media gate refused pre-dispatch (fence not
                    // durable): no ioctl happened, so no pipeline
                    // accounting and — like the pre-dispatch validation
                    // failures above — no audit events on this path.
                    return Err(err);
                }
                Err(MediaDispatchError::Scsi(err)) => Err(err),
            };
            let completed_at = Instant::now();
            self.record_pipeline_ioctl(ioctl_started, completed_at);

            match result {
                Ok(outcome) => {
                    if outcome.bytes_transferred != len_u32 {
                        let written_records =
                            (outcome.bytes_transferred / block_size_bytes).min(records);
                        let mapped = crate::TapeIoError::pending(
                            crate::TapeIoErrorKind::PartialBatchUncommittable {
                                requested_records: records,
                                written_records,
                                requested_bytes: u64::from(len_u32),
                                written_bytes: u64::from(outcome.bytes_transferred),
                                end_of_medium: false,
                                sense: None,
                            },
                        );
                        self.mark_position_unknown();
                        self.fire_tape_started(operation, cdb);
                        self.defer_pipeline_error_audit(operation, &mapped);
                        return Err(mapped);
                    }
                    self.record_pipeline_good(records, len_u32, completed_at);
                    let position_after =
                        self.advance_expected_position_arithmetic(records, 0, u64::from(len_u32))?;
                    let outcome = WriteBatchOutcome::from_computed_position(
                        records,
                        len_u32,
                        false,
                        false,
                        position_after,
                    );
                    if self.pipeline_tripwire_due() {
                        if let Err(cause) = self.run_pipelined_position_tripwire(position_after) {
                            self.record_pipeline_accounting(completed_at);
                            return Err(crate::TapeIoError::pending(
                                crate::TapeIoErrorKind::GoodWriteTripwire {
                                    outcome,
                                    cause: Box::new(cause),
                                },
                            ));
                        }
                    }
                    self.record_pipeline_accounting(completed_at);
                    Ok(outcome)
                }
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                }) => {
                    let completion_bytes = transfer_bytes_from_sense(
                        &sense,
                        bytes_transferred,
                        len_u32,
                        Some(block_size_bytes),
                    );
                    if sense_is_deferred(&sense) {
                        let mapped = completion_unknown_check_condition(sense, bytes_transferred);
                        self.fire_tape_started(operation, cdb);
                        self.defer_pipeline_error_audit(operation, &mapped);
                        return Err(mapped);
                    }
                    if is_reset_unit_attention(&sense) {
                        self.invalidate_for_reset_unit_attention();
                        let mapped = map_transfer_scsi(
                            ScsiError::CheckCondition {
                                sense,
                                bytes_transferred,
                            },
                            len_u32,
                            Some(block_size_bytes),
                        );
                        self.fire_tape_started(operation, cdb);
                        self.defer_pipeline_error_audit(operation, &mapped);
                        return Err(mapped);
                    }

                    if let Some(signal) = write_eom_signal(&sense) {
                        self.fire_tape_started(operation, cdb);
                        let position_after = match self.position_pipelined() {
                            Ok(position) => position,
                            Err(position_error) => {
                                let written_records =
                                    fixed_records_transferred_from_sense(&sense, records)
                                        .unwrap_or(0);
                                let write_error = crate::TapeIoError::pending(
                                    crate::TapeIoErrorKind::PartialBatchUncommittable {
                                        requested_records: records,
                                        written_records,
                                        requested_bytes: u64::from(records)
                                            * u64::from(block_size_bytes),
                                        written_bytes: u64::from(written_records)
                                            * u64::from(block_size_bytes),
                                        end_of_medium: signal.end_of_medium,
                                        sense: Some(sense),
                                    },
                                );
                                let position_audit = self.pending_pipeline_audits.pop();
                                self.defer_pipeline_error_audit(operation, &write_error);
                                if let Some(position_audit) = position_audit {
                                    self.pending_pipeline_audits.push(position_audit);
                                }
                                return Err(crate::TapeIoError::pending(
                                    crate::TapeIoErrorKind::WriteFailureWithPositionError {
                                        write_error: Box::new(write_error),
                                        position_error: Box::new(position_error),
                                    },
                                ));
                            }
                        };
                        let Some(records_written) =
                            records_delta_between(position_before, position_after, records)
                        else {
                            let mapped =
                                completion_unknown_check_condition(sense, bytes_transferred);
                            self.defer_pipeline_error_audit(operation, &mapped);
                            return Err(mapped);
                        };
                        let bytes_written = records_written.saturating_mul(block_size_bytes);
                        if validate_residual_claim(
                            records_written,
                            block_size_bytes,
                            completion_bytes,
                        )
                        .is_err()
                        {
                            self.pipeline_diagnostics.residual_claim_mismatches = self
                                .pipeline_diagnostics
                                .residual_claim_mismatches
                                .saturating_add(1);
                        } else if records_written == records
                            && completion_bytes == len_u32
                            && !signal.end_of_medium
                        {
                            self.transport.soft_warning_completed(cdb, len_u32);
                        }
                        let recovered = sense_is_current_recovered(&sense);
                        if records_written != records || signal.end_of_medium {
                            let mapped = crate::TapeIoError::pending(
                                crate::TapeIoErrorKind::PartialBatchUncommittable {
                                    requested_records: records,
                                    written_records: records_written,
                                    requested_bytes: u64::from(records)
                                        * u64::from(block_size_bytes),
                                    written_bytes: u64::from(bytes_written),
                                    end_of_medium: signal.end_of_medium,
                                    sense: Some(sense),
                                },
                            );
                            self.defer_pipeline_error_audit(operation, &mapped);
                            return Err(mapped);
                        }
                        let outcome = WriteBatchOutcome::from_device_position(
                            records_written,
                            bytes_written,
                            signal.early_warning,
                            false,
                            position_after,
                        );
                        if recovered {
                            self.finish_tape_recovered(operation, ioctl_started.elapsed(), sense);
                        } else {
                            self.finish_tape_success(operation, ioctl_started.elapsed());
                        }
                        Ok(outcome)
                    } else if sense_is_current_recovered_without_terminal_flags(&sense) {
                        if validate_residual_claim(records, block_size_bytes, completion_bytes)
                            .is_err()
                        {
                            let mapped =
                                completion_unknown_check_condition(sense, bytes_transferred);
                            self.fire_tape_started(operation, cdb);
                            self.defer_pipeline_error_audit(operation, &mapped);
                            return Err(mapped);
                        }
                        self.record_pipeline_good(records, len_u32, completed_at);
                        let position_after = self.advance_expected_position_arithmetic(
                            records,
                            0,
                            u64::from(len_u32),
                        )?;
                        let outcome = WriteBatchOutcome::from_computed_position(
                            records,
                            len_u32,
                            false,
                            false,
                            position_after,
                        );
                        self.fire_tape_started(operation, cdb);
                        self.finish_tape_recovered(operation, ioctl_started.elapsed(), sense);
                        if self.pipeline_tripwire_due() {
                            if let Err(cause) = self.run_pipelined_position_tripwire(position_after)
                            {
                                self.record_pipeline_accounting(completed_at);
                                return Err(crate::TapeIoError::pending(
                                    crate::TapeIoErrorKind::GoodWriteTripwire {
                                        outcome,
                                        cause: Box::new(cause),
                                    },
                                ));
                            }
                        }
                        self.record_pipeline_accounting(completed_at);
                        Ok(outcome)
                    } else {
                        let mapped = failed_fixed_write_error(
                            sense,
                            bytes_transferred,
                            records,
                            block_size_bytes,
                            completion_bytes,
                        );
                        self.mark_position_unknown();
                        self.fire_tape_started(operation, cdb);
                        self.defer_pipeline_error_audit(operation, &mapped);
                        Err(mapped)
                    }
                }
                Err(err) => {
                    let mapped = map_scsi(err);
                    self.fire_tape_started(operation, cdb);
                    self.defer_pipeline_error_audit(operation, &mapped);
                    Err(mapped)
                }
            }
        })();
        let transferred = result
            .as_ref()
            .ok()
            .map(|value| (value.records_written, u64::from(value.bytes_written)));
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        result
    }

    /// Strict fixed READ fast path for verification. Only a full GOOD transfer
    /// without informational sense is accepted; all other completions are audited
    /// and returned as errors. Before arranging a single-record redo, callers
    /// must check [`Self::verification_single_fallback_allowed`]; errors needing
    /// reset/mode recovery must propagate unchanged without a fallback LOCATE.
    /// The restore batch reader retains its independent completion policy.
    pub fn read_block_batch_for_verification(
        &mut self,
        buf: &mut [u8],
        block_size_bytes: u32,
        requested_records: u32,
        remaining_records_in_file: u32,
    ) -> Result<ReadBatchOutcome, TapeIoError> {
        self.read_verification_batch(
            buf,
            block_size_bytes,
            requested_records,
            remaining_records_in_file,
            true,
        )
        .1
    }

    /// Strict forward file READ. The file reader verifies position at the
    /// filemark, so successful batches carry arithmetic positions without a
    /// periodic READ POSITION. Completion validation is shared with verification.
    /// The first result is the issued record count, including on CHECK CONDITION;
    /// zero means no READ command reaches the transport.
    pub fn read_block_batch_for_file_verification(
        &mut self,
        buf: &mut [u8],
        block_size_bytes: u32,
        requested_records: u32,
    ) -> (u32, Result<ReadBatchOutcome, TapeIoError>) {
        #[cfg(any(test, feature = "outcome-census"))]
        if let Some(error) = crate::verification_io::b3b_test_support::take() {
            return (requested_records, Err(error));
        }
        self.read_verification_batch(
            buf,
            block_size_bytes,
            requested_records,
            requested_records,
            false,
        )
    }

    fn read_verification_batch(
        &mut self,
        buf: &mut [u8],
        block_size_bytes: u32,
        requested_records: u32,
        remaining_records_in_file: u32,
        periodic_position_check: bool,
    ) -> (u32, Result<ReadBatchOutcome, TapeIoError>) {
        let boundary = self
            .transport
            .outcomes
            .begin(crate::outcome::CommandClass::Read);
        let generation = self.identity_generation();
        self.invalidate_append_position();
        let mut issued = 0;
        let mut result = (|| {
            self.ensure_data_command_state_valid(true)?;
            if block_size_bytes == 0 || requested_records == 0 || remaining_records_in_file == 0 {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "verification batch requires nonzero block size and record counts",
                    )),
                ));
            }
            let records = requested_records
                .min(remaining_records_in_file)
                .min(self.effective_read_batch_blocks_for(block_size_bytes));
            let transfer_len =
                fixed_batch_len_bytes("verification batch", records, block_size_bytes)?;
            if buf.len() < transfer_len as usize {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "verification batch buffer is smaller than the selected transfer",
                    )),
                ));
            }
            self.seed_expected_position()?;
            let op = AuditOp::TapeRead {
                bay: self.bay_address(),
                len: transfer_len,
            };
            let cdb = remanence_scsi::read_write::build_read_fixed_cdb(records);
            self.fire_tape_started(op, &cdb);
            self.transport.set_timeout_for(TimeoutClass::TapeIo);
            let started = Instant::now();
            issued = records;
            let result = self
                .transport
                .execute_in(&cdb, &mut buf[..transfer_len as usize]);
            let result = match result {
                Ok(transfer)
                    if transfer.bytes_transferred == transfer_len && transfer.sense.is_none() =>
                {
                    let position = if periodic_position_check {
                        self.advance_expected_position(records, 0, u64::from(transfer_len))
                    } else {
                        self.advance_expected_position_arithmetic(
                            records,
                            0,
                            u64::from(transfer_len),
                        )
                        .map(|position| {
                            PositionAfter::Computed(ComputedPosition::from_position(position))
                        })
                    };
                    position.map(|position| {
                        ReadBatchOutcome::from_position_evidence(
                            records,
                            transfer.bytes_transferred,
                            false,
                            position,
                        )
                    })
                }
                Ok(transfer) => Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::OperationFailed(format!(
                "unclean verification batch: transferred {} of {transfer_len} bytes, sense {:?}",
                transfer.bytes_transferred, transfer.sense,
            )),
                )),
                Err(error) => Err(map_transfer_scsi(
                    error,
                    transfer_len,
                    Some(block_size_bytes),
                )),
            };
            match &result {
                Ok(_) => self.finish_tape_success(op, started.elapsed()),
                Err(error) => {
                    self.mark_position_unknown();
                    self.finish_tape_error(op, error);
                }
            }
            result
        })();
        let transferred = result
            .as_ref()
            .ok()
            .map(|value| (value.records_read, u64::from(value.bytes_read)));
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        (issued, result)
    }

    /// Whether verification may arrange a LOCATE and one single-record fallback
    /// after a rejected batch, without concealing a required reset/mode recovery.
    pub fn verification_single_fallback_allowed(&self, error: &TapeIoError) -> bool {
        // StateInvalidatingReset (current UNIT ATTENTION 06/29/00..04 and 06/29/07) is final
        // even when no fixed mode was previously validated. For every other
        // TapeIoError variant, mode_reverification_required also forbids a redo,
        // including InvalidRequest from an already-blocked handle: the guard
        // ensure_data_command_state_valid(false), used by read_block, refuses it.
        // position_known=false / expected_position=None alone are recoverable
        // by the fallback LOCATE; read_block's guard does not require position.
        // This includes Transport and ordinary CheckCondition errors, which may
        // invalidate the cursor without invalidating mode. The shared dirty bit
        // is audit evidence, not an additional data-command guard.
        !matches!(
            error,
            crate::TapeIoError {
                kind: crate::TapeIoErrorKind::StateInvalidatingReset(_),
                ..
            } | crate::TapeIoError {
                kind: crate::TapeIoErrorKind::Cancelled,
                ..
            }
        ) && self.ensure_data_command_state_valid(false).is_ok()
    }

    /// Issue fixed-mode READ(6) for a batch that is clamped to the
    /// caller's remaining records in the current tape file.
    ///
    /// The CDB sets SILI=0, FIXED=1. The transfer length is
    /// `min(requested_records, remaining_records_in_file,
    /// effective_read_batch_blocks)`, so the method never
    /// intentionally crosses a tape-file boundary.
    pub fn read_block_batch(
        &mut self,
        buf: &mut [u8],
        block_size_bytes: u32,
        requested_records: u32,
        remaining_records_in_file: u32,
    ) -> Result<ReadBatchOutcome, TapeIoError> {
        let boundary = self
            .transport
            .outcomes
            .begin(crate::outcome::CommandClass::Read);
        let generation = self.identity_generation();
        let mut result = (|| {
            self.invalidate_append_position();
            self.ensure_data_command_state_valid(true)?;
            if requested_records == 0 || remaining_records_in_file == 0 {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "read_block_batch: requested and remaining record counts must be nonzero",
                    )),
                ));
            }
            if block_size_bytes == 0 {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "read_block_batch: block_size_bytes must be nonzero",
                    )),
                ));
            }
            let records = requested_records
                .min(remaining_records_in_file)
                .min(self.effective_read_batch_blocks_for(block_size_bytes));
            let transfer_len =
                fixed_batch_len_bytes("read_block_batch", records, block_size_bytes)?;
            if buf.len() < transfer_len as usize {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "read_block_batch: buffer is smaller than selected fixed batch",
                    )),
                ));
            }

            let _position_before = self.seed_expected_position()?;
            let op = AuditOp::TapeRead {
                bay: self.bay_address(),
                len: transfer_len,
            };
            let cdb = remanence_scsi::read_write::build_read_fixed_cdb(records);

            self.fire_tape_started(op, &cdb);
            self.transport.set_timeout_for(TimeoutClass::TapeIo);
            let started = Instant::now();
            if let Some(previous_completion) = self.pipeline_diagnostics.previous_completion {
                self.pipeline_diagnostics
                    .gap_us
                    .record(duration_us(started.duration_since(previous_completion)));
            }
            self.pipeline_diagnostics
                .first_submit
                .get_or_insert(started);
            let result = self
                .transport
                .execute_in(&cdb, &mut buf[..transfer_len as usize]);
            let completed_at = Instant::now();
            self.record_pipeline_ioctl(started, completed_at);

            match result {
                Ok(transfer) => {
                    // Validate at the outcome funnel, before crediting any records
                    // or allowing an owned buffer to reach the restore decoder.
                    if transfer.bytes_transferred != transfer_len {
                        let error = crate::TapeIoError::pending(
                            crate::TapeIoErrorKind::GoodReadLengthMismatch {
                                requested_bytes: transfer_len,
                                bytes_transferred: transfer.bytes_transferred,
                            },
                        );
                        self.finish_tape_error(op, &error);
                        return Err(error);
                    }
                    self.record_pipeline_good(records, transfer_len, completed_at);
                    let position_evidence =
                        match self.advance_expected_position(records, 0, transfer_len as u64) {
                            Ok(position_after) => position_after,
                            Err(err) => {
                                self.mark_position_unknown();
                                self.finish_tape_error(op, &err);
                                return Err(err);
                            }
                        };
                    self.finish_tape_success(op, started.elapsed());
                    let outcome = ReadBatchOutcome::from_position_evidence(
                        records,
                        transfer_len,
                        false,
                        position_evidence,
                    );
                    self.record_pipeline_accounting(completed_at);
                    Ok(outcome)
                }
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                }) => {
                    let completion_bytes = transfer_bytes_from_sense(
                        &sense,
                        bytes_transferred,
                        transfer_len,
                        Some(block_size_bytes),
                    );
                    if is_reset_unit_attention(&sense) {
                        self.invalidate_for_reset_unit_attention();
                    }
                    if sense_is_deferred(&sense) {
                        let mapped = completion_unknown_check_condition(sense, bytes_transferred);
                        self.finish_tape_error(op, &mapped);
                        return Err(mapped);
                    }
                    if sense_has_current_ili(&sense) {
                        self.mark_position_unknown();
                        let mapped = map_transfer_scsi(
                            ScsiError::CheckCondition {
                                sense,
                                bytes_transferred,
                            },
                            transfer_len,
                            Some(block_size_bytes),
                        );
                        self.finish_tape_error(op, &mapped);
                        return Err(mapped);
                    }
                    if read_filemark_signal(&sense) {
                        let records_read =
                            match fixed_records_transferred_from_sense(&sense, records) {
                                Some(records_read) => records_read,
                                None => {
                                    let mapped = completion_unknown_check_condition(
                                        sense,
                                        bytes_transferred,
                                    );
                                    self.finish_tape_error(op, &mapped);
                                    return Err(mapped);
                                }
                            };
                        if validate_residual_claim(records_read, block_size_bytes, completion_bytes)
                            .is_err()
                        {
                            let mapped =
                                completion_unknown_check_condition(sense, bytes_transferred);
                            self.finish_tape_error(op, &mapped);
                            return Err(mapped);
                        }
                        let bytes_read = records_read.saturating_mul(block_size_bytes);
                        if records_read != 0 {
                            self.record_pipeline_good(records_read, bytes_read, completed_at);
                        }
                        let position_evidence = match self.advance_expected_position(
                            records_read,
                            1,
                            bytes_read as u64,
                        ) {
                            Ok(position_after) => position_after,
                            Err(err) => {
                                self.mark_position_unknown();
                                self.finish_tape_error(op, &err);
                                return Err(err);
                            }
                        };
                        self.finish_tape_success(op, started.elapsed());
                        let outcome = ReadBatchOutcome::from_position_evidence(
                            records_read,
                            bytes_read,
                            true,
                            position_evidence,
                        );
                        self.record_pipeline_accounting(completed_at);
                        return Ok(outcome);
                    }
                    if sense_is_current_recovered_without_terminal_flags(&sense) {
                        if valid_fixed_residual_from_sense(&sense)
                            .is_some_and(|residual| residual != 0)
                        {
                            let mapped =
                                completion_unknown_check_condition(sense, bytes_transferred);
                            self.finish_tape_error(op, &mapped);
                            return Err(mapped);
                        }
                        let records_read = fixed_records_transferred_from_sense(&sense, records)
                            .unwrap_or(records);
                        if validate_residual_claim(records_read, block_size_bytes, completion_bytes)
                            .is_err()
                        {
                            let mapped =
                                completion_unknown_check_condition(sense, bytes_transferred);
                            self.finish_tape_error(op, &mapped);
                            return Err(mapped);
                        }
                        let bytes_read = records_read.saturating_mul(block_size_bytes);
                        self.record_pipeline_good(records_read, bytes_read, completed_at);
                        let position_evidence = match self.advance_expected_position(
                            records_read,
                            0,
                            u64::from(bytes_read),
                        ) {
                            Ok(position_after) => position_after,
                            Err(err) => {
                                self.mark_position_unknown();
                                self.finish_tape_error(op, &err);
                                return Err(err);
                            }
                        };
                        self.finish_tape_recovered(op, started.elapsed(), sense);
                        let outcome = ReadBatchOutcome::from_position_evidence(
                            records_read,
                            bytes_read,
                            false,
                            position_evidence,
                        );
                        self.record_pipeline_accounting(completed_at);
                        return Ok(outcome);
                    }
                    if !sense_is_deferred(&sense)
                        && decode_sense_key_asc(&sense).is_some_and(|(key, _, _)| key == 0x08)
                    {
                        self.forget_position();
                    } else {
                        self.mark_position_unknown();
                    }
                    let mapped = map_transfer_scsi(
                        ScsiError::CheckCondition {
                            sense,
                            bytes_transferred,
                        },
                        transfer_len,
                        Some(block_size_bytes),
                    );
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
                Err(e) => {
                    if matches!(e, ScsiError::UnexpectedStatus { .. }) {
                        self.mark_position_unknown();
                    }
                    let mapped = map_scsi(e);
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })();
        let transferred = result
            .as_ref()
            .ok()
            .map(|value| (value.records_read, u64::from(value.bytes_read)));
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        result
    }

    /// Issue READ(6) in variable-block mode (CDB `0x08`, FIXED=0,
    /// SILI=0). The drive returns one block of up to `buf.len()`
    /// bytes; the return value is the number of bytes actually
    /// delivered.
    ///
    /// Transferred bytes prefer a usable current sense residual over the kernel
    /// count. The residual is subtracted in command units (bytes for variable
    /// mode, blocks times block size for fixed mode), saturating at zero.
    /// Missing, invalid or deferred sense retains the kernel count. With current
    /// valid sense, a negative variable-mode ILI residual keeps the requested
    /// byte count and describes an oversized record, not a negative transfer.
    ///
    /// Buffer sizing per IBM LTO SCSI Reference §4.12.1 / Table 17:
    /// in variable-block mode the drive raises CHECK CONDITION with
    /// the ILI bit + VALID + INFORMATION = `requested - actual` in
    /// two's-complement form whenever on-tape block size ≠ host
    /// buffer length. `read_block` distinguishes the two ILI cases:
    ///
    /// - INFORMATION ≥ 0 (block smaller than buffer): a normal
    ///   short read. Returns `Ok(actual)` using the transferred-byte rule above.
    /// - INFORMATION < 0 (block larger than buffer): the drive
    ///   consumed the block (the head advanced past it). Returns
    ///   [`TapeIoErrorKind::ReadBufferTooSmall { actual, provided }`](crate::TapeIoErrorKind::ReadBufferTooSmall)
    ///   where `actual = (requested as i64) - signed_information`.
    ///   The caller MUST `space(-1, Blocks)` to back up before
    ///   retrying with a larger buffer.
    ///
    /// Transport errors flip the parent dirty bit; CHECK CONDITION
    /// without ILI (NOT READY, etc.) maps via the usual `map_scsi`.
    pub fn read_block(&mut self, buf: &mut [u8]) -> Result<usize, TapeIoError> {
        let boundary = self
            .transport
            .outcomes
            .begin(crate::outcome::CommandClass::Read);
        let generation = self.identity_generation();
        let mut result = (|| {
            self.invalidate_append_position();
            self.ensure_data_command_state_valid(false)?;
            // Drive's 24-bit READ(6) transfer-length field caps at
            // MAX_TRANSFER_LEN (16 MiB - 1). Bail before the CDB build's
            // debug_assert can fire.
            let len_u32 = if buf.len() > remanence_scsi::read_write::MAX_TRANSFER_LEN as usize {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "read_block: buffer exceeds READ(6) 24-bit transfer-length max",
                    )),
                ));
            } else {
                buf.len() as u32
            };

            let op = AuditOp::TapeRead {
                bay: self.bay_address(),
                len: len_u32,
            };
            let cdb = remanence_scsi::read_write::build_read_variable_cdb(len_u32);

            self.fire_tape_started(op, &cdb);

            self.transport.set_timeout_for(TimeoutClass::TapeIo);
            let started = Instant::now();
            let result = self.transport.execute_in(&cdb, buf);
            if result.is_err()
                && self.verification_context().is_verifying()
                && self
                    .transport
                    .outcomes
                    .current_evidence()
                    .is_some_and(|evidence| {
                        crate::verification_io::exact_recovered_evidence(
                            &result,
                            buf.len(),
                            evidence,
                        )
                    })
            {
                if let Err(error) = self.advance_known_single_read_position(buf.len()) {
                    self.finish_tape_error(op, &error);
                    return Err(error);
                }
                if let Err(ScsiError::CheckCondition { sense, .. }) = result {
                    self.finish_tape_recovered(op, started.elapsed(), sense);
                }
                return Ok(buf.len());
            }
            match result {
                Ok(outcome) => {
                    let bytes = (outcome.bytes_transferred as usize).min(buf.len());
                    if let Err(error) = self.advance_known_single_read_position(bytes) {
                        self.finish_tape_error(op, &error);
                        return Err(error);
                    }
                    self.finish_tape_success(op, started.elapsed());
                    Ok(bytes)
                }
                Err(e) => {
                    // Variable-block ILI handling. If the drive raised
                    // CHECK CONDITION with ILI + VALID, the sense's
                    // INFORMATION field tells us the on-tape vs host
                    // buffer size delta.
                    if let ScsiError::CheckCondition {
                        ref sense,
                        bytes_transferred,
                    } = e
                    {
                        if is_reset_unit_attention(sense) {
                            self.invalidate_for_reset_unit_attention();
                        }
                        if read_filemark_signal(sense)
                            && transfer_bytes_from_sense(sense, bytes_transferred, len_u32, None)
                                == 0
                        {
                            self.forget_position();
                            let mapped = crate::TapeIoError::pending(
                                crate::TapeIoErrorKind::FilemarkEncountered,
                            );
                            self.finish_tape_error(op, &mapped);
                            return Err(mapped);
                        }
                        if let Some(signed_info) = ili_signed_information(sense) {
                            if signed_info >= 0 {
                                // A short record uses the valid sense residual;
                                // SG's count remains diagnostic evidence.
                                let actual_usize = (transfer_bytes_from_sense(
                                    sense,
                                    bytes_transferred,
                                    len_u32,
                                    None,
                                ) as usize)
                                    .min(buf.len());
                                if let Err(error) =
                                    self.advance_known_single_read_position(actual_usize)
                                {
                                    self.finish_tape_error(op, &error);
                                    return Err(error);
                                }
                                self.finish_tape_success(op, started.elapsed());
                                return Ok(actual_usize);
                            } else {
                                // Block larger than buffer — drive
                                // consumed it; caller must space(-1)
                                // before retrying.
                                let actual_i64 = (len_u32 as i64) - signed_info;
                                let actual_u32 = actual_i64.clamp(0, u32::MAX as i64) as u32;
                                self.forget_position();
                                let mapped = crate::TapeIoError::pending(
                                    crate::TapeIoErrorKind::ReadBufferTooSmall {
                                        actual: actual_u32,
                                        provided: len_u32,
                                    },
                                );
                                self.finish_tape_error(op, &mapped);
                                return Err(mapped);
                            }
                        }
                    }
                    if matches!(&e, ScsiError::CheckCondition { sense, .. }
                    if !sense_is_deferred(sense) && decode_sense_key_asc(sense).is_some_and(|(key, _, _)| key == 0x08))
                    {
                        self.forget_position();
                    } else {
                        self.mark_position_unknown();
                    }
                    let mapped = map_transfer_scsi(e, len_u32, None);
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })();
        let transferred = result.as_ref().ok().map(|value| (1, *value as u64));
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        result
    }

    /// Issue WRITE(6) in variable-block mode (CDB `0x0A`, FIXED=0).
    /// The drive writes exactly `buf.len()` bytes as one logical
    /// block. Returns a [`WriteOutcome`] carrying the bytes
    /// actually committed plus the post-write position (via inline
    /// READ POSITION), so the caller can record the LBA of the
    /// block it just wrote without a second round-trip.
    ///
    /// Near-EOM behaviour per IBM LTO SCSI Reference: when the
    /// drive crosses the early-warning point it raises CHECK
    /// CONDITION with NO SENSE (sense key 0), the EOM bit set,
    /// and VALID with INFORMATION carrying the residual. The
    /// block has been written; the drive is signalling that
    /// tape is filling up. `write_block` surfaces this as
    /// `Ok(WriteOutcome)` with `early_warning = true` rather
    /// than an error. Sense key 0x0D (VOLUME OVERFLOW)
    /// escalates to `end_of_medium = true`, meaning further
    /// writes will fail.
    ///
    /// Hard transport errors flip the parent dirty bit with cause
    /// [`DirtyCause::CompletionUnknown`]; CHECK CONDITION mappings
    /// (WriteProtected, DataProtect, NoMedium, BlockTooLarge) leave
    /// the snapshot clean.
    pub fn write_block(&mut self, buf: &[u8]) -> Result<WriteOutcome, TapeIoError> {
        let boundary = self
            .transport
            .outcomes
            .begin(crate::outcome::CommandClass::Write);
        let generation = self.identity_generation();
        let mut result = (|| {
            self.ensure_data_command_state_valid(true)?;
            let len_u32 = if buf.len() > remanence_scsi::read_write::MAX_TRANSFER_LEN as usize {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "write_block: buffer exceeds WRITE(6) 24-bit transfer-length max",
                    )),
                ));
            } else {
                buf.len() as u32
            };

            let op = AuditOp::TapeWrite {
                bay: self.bay_address(),
                len: len_u32,
            };
            let cdb = remanence_scsi::read_write::build_write_variable_cdb(len_u32);

            self.fire_tape_started(op, &cdb);

            self.transport.set_timeout_for(TimeoutClass::TapeIo);
            let started = Instant::now();
            let result = match self.transport.dispatch_media_out(&cdb, buf) {
                Ok(outcome) => Ok(outcome),
                Err(MediaDispatchError::NotDispatched(err)) => {
                    // Fence refused pre-dispatch: no CDB was issued.
                    self.finish_tape_error(op, &err);
                    return Err(err);
                }
                Err(MediaDispatchError::Scsi(err)) => Err(err),
            };

            match result {
                Ok(outcome) => {
                    let bytes_written = outcome.bytes_transferred;
                    // Inline READ POSITION so the caller learns the LBA
                    // of the block it just wrote.
                    match self.read_position_inline() {
                        Ok(position_after) => {
                            self.finish_tape_success(op, started.elapsed());
                            Ok(WriteOutcome::from_device_position(
                                bytes_written,
                                false,
                                false,
                                position_after,
                            ))
                        }
                        Err(rp_err) => {
                            self.finish_tape_error(op, &rp_err);
                            Err(rp_err)
                        }
                    }
                }
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                }) => {
                    if is_reset_unit_attention(&sense) {
                        self.invalidate_for_reset_unit_attention();
                    }
                    // Near-EOM informational CHECK CONDITION. If the
                    // drive set EOM/VALID + a "soft" key, this is
                    // success-with-EW (and possibly hard EOM via
                    // VOLUME OVERFLOW). Otherwise reconstruct the
                    // CheckCondition and map normally.
                    if let Some(signal) = write_eom_signal(&sense) {
                        let bytes_written =
                            transfer_bytes_from_sense(&sense, bytes_transferred, len_u32, None);
                        match self.read_position_inline() {
                            Ok(position_after) => {
                                if !signal.end_of_medium && bytes_written == len_u32 {
                                    self.transport.soft_warning_completed(&cdb, bytes_written);
                                }
                                self.finish_tape_success(op, started.elapsed());
                                return Ok(WriteOutcome::from_device_position(
                                    bytes_written,
                                    signal.early_warning,
                                    signal.end_of_medium,
                                    position_after,
                                ));
                            }
                            Err(rp_err) => {
                                self.finish_tape_error(op, &rp_err);
                                return Err(rp_err);
                            }
                        }
                    }
                    // INVALID FIELD IN CDB on WRITE means the drive's
                    // per-block limit was exceeded. If read_config()
                    // has already learned that limit from READ BLOCK
                    // LIMITS, surface the purpose-built variant.
                    let key_asc = decode_sense_key_asc(&sense);
                    let mapped = if matches!(key_asc, Some((0x05, 0x24, 0x00))) {
                        match self.max_write_block_size_bytes {
                            Some(limit) => {
                                crate::TapeIoError::pending(crate::TapeIoErrorKind::BlockTooLarge {
                                    requested: len_u32,
                                    limit,
                                })
                            }
                            None => map_transfer_scsi(
                                ScsiError::CheckCondition {
                                    sense,
                                    bytes_transferred,
                                },
                                len_u32,
                                None,
                            ),
                        }
                    } else {
                        map_transfer_scsi(
                            ScsiError::CheckCondition {
                                sense,
                                bytes_transferred,
                            },
                            len_u32,
                            None,
                        )
                    };
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
                Err(e) => {
                    let mapped = map_scsi(e);
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })();
        let transferred = result
            .as_ref()
            .ok()
            .map(|value| (1, u64::from(value.bytes_written)));
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        result
    }

    /// Issue WRITE(6) in variable-block mode without an inline READ
    /// POSITION on clean success. This is for higher layers that
    /// already maintain a sequential physical cursor and need to avoid
    /// doubling the CDB count on fixed-block streaming paths. EW/EOM
    /// handling and all error mapping matches [`Self::write_block`].
    pub fn write_block_unpositioned(
        &mut self,
        buf: &[u8],
    ) -> Result<WriteUnpositionedOutcome, TapeIoError> {
        let boundary = self
            .transport
            .outcomes
            .begin(crate::outcome::CommandClass::Write);
        let generation = self.identity_generation();
        let mut result = (|| {
            self.ensure_data_command_state_valid(true)?;
            let len_u32 = if buf.len() > remanence_scsi::read_write::MAX_TRANSFER_LEN as usize {
                return Err(crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                    "write_block_unpositioned: buffer exceeds WRITE(6) 24-bit transfer-length max",
                ))));
            } else {
                buf.len() as u32
            };

            let op = AuditOp::TapeWrite {
                bay: self.bay_address(),
                len: len_u32,
            };
            let cdb = remanence_scsi::read_write::build_write_variable_cdb(len_u32);

            self.fire_tape_started(op, &cdb);

            self.transport.set_timeout_for(TimeoutClass::TapeIo);
            let started = Instant::now();
            let result = match self.transport.dispatch_media_out(&cdb, buf) {
                Ok(outcome) => Ok(outcome),
                Err(MediaDispatchError::NotDispatched(err)) => {
                    // Fence refused pre-dispatch: no CDB was issued.
                    self.finish_tape_error(op, &err);
                    return Err(err);
                }
                Err(MediaDispatchError::Scsi(err)) => Err(err),
            };

            match result {
                Ok(outcome) => {
                    let bytes_written = outcome.bytes_transferred;
                    if bytes_written != len_u32 {
                        let mapped = crate::TapeIoError::pending(
                            crate::TapeIoErrorKind::PartialBatchUncommittable {
                                requested_records: 1,
                                written_records: u32::from(bytes_written >= len_u32),
                                requested_bytes: u64::from(len_u32),
                                written_bytes: u64::from(bytes_written),
                                end_of_medium: false,
                                sense: None,
                            },
                        );
                        self.mark_position_unknown();
                        self.finish_tape_error(op, &mapped);
                        return Err(mapped);
                    }
                    self.finish_tape_success(op, started.elapsed());
                    Ok(WriteUnpositionedOutcome {
                        bytes_written,
                        early_warning: false,
                        end_of_medium: false,
                    })
                }
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                }) => {
                    if is_reset_unit_attention(&sense) {
                        self.invalidate_for_reset_unit_attention();
                    }
                    if let Some(signal) = write_eom_signal(&sense) {
                        let bytes_written =
                            transfer_bytes_from_sense(&sense, bytes_transferred, len_u32, None);
                        if bytes_written != len_u32 {
                            let mapped = crate::TapeIoError::pending(
                                crate::TapeIoErrorKind::PartialBatchUncommittable {
                                    requested_records: 1,
                                    written_records: u32::from(bytes_written >= len_u32),
                                    requested_bytes: u64::from(len_u32),
                                    written_bytes: u64::from(bytes_written),
                                    end_of_medium: signal.end_of_medium,
                                    sense: Some(sense),
                                },
                            );
                            self.mark_position_unknown();
                            self.finish_tape_error(op, &mapped);
                            return Err(mapped);
                        }
                        if !signal.end_of_medium {
                            self.transport.soft_warning_completed(&cdb, bytes_written);
                        }
                        self.finish_tape_success(op, started.elapsed());
                        return Ok(WriteUnpositionedOutcome {
                            bytes_written,
                            early_warning: signal.early_warning,
                            end_of_medium: signal.end_of_medium,
                        });
                    }

                    let key_asc = decode_sense_key_asc(&sense);
                    let mapped = if matches!(key_asc, Some((0x05, 0x24, 0x00))) {
                        match self.max_write_block_size_bytes {
                            Some(limit) => {
                                crate::TapeIoError::pending(crate::TapeIoErrorKind::BlockTooLarge {
                                    requested: len_u32,
                                    limit,
                                })
                            }
                            None => map_transfer_scsi(
                                ScsiError::CheckCondition {
                                    sense,
                                    bytes_transferred,
                                },
                                len_u32,
                                None,
                            ),
                        }
                    } else {
                        map_transfer_scsi(
                            ScsiError::CheckCondition {
                                sense,
                                bytes_transferred,
                            },
                            len_u32,
                            None,
                        )
                    };
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
                Err(e) => {
                    let mapped = map_scsi(e);
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })();
        let transferred = result
            .as_ref()
            .ok()
            .map(|value| (1, u64::from(value.bytes_written)));
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        result
    }

    /// Issue WRITE FILEMARKS(6) (CDB `0x10`) with the given count.
    /// IMMED is **not** set — the call returns only after the marks
    /// are committed to media. Returns a
    /// [`WriteFilemarksOutcome`] carrying the post-mark position
    /// plus early-warning / end-of-medium flags.
    ///
    /// Near-EOM behaviour mirrors [`Self::write_block`]: per IBM
    /// LTO SCSI Reference §4.8, WRITE FILEMARKS can cross the
    /// programmable early-warning zone (PEWZ) and the drive
    /// raises CHECK CONDITION with NO SENSE + EOM bit at
    /// completion. The marks **are committed**; surfacing this as
    /// Err would lead callers to retry and double-write filemarks.
    /// `write_filemarks` therefore reuses the same EOM-signal
    /// helper as [`Self::write_block`] and returns success-with-EW;
    /// sense key
    /// `0x0D` (VOLUME OVERFLOW) escalates to `end_of_medium = true`.
    /// A CHECK CONDITION reporting committed marks and early warning
    /// must return a successful outcome to prevent duplicate writes on retry.
    ///
    /// Transport errors flip the parent dirty bit with cause
    /// [`DirtyCause::CompletionUnknown`].
    pub fn write_filemarks(&mut self, count: u32) -> Result<WriteFilemarksOutcome, TapeIoError> {
        let boundary =
            self.transport
                .outcomes
                .begin(crate::outcome::CommandClass::WriteFilemarks {
                    count,
                    immediate: false,
                });
        let generation = self.identity_generation();
        let mut result = (|| {
            self.ensure_data_command_state_valid(true)?;
            if count > remanence_scsi::write_filemarks::WRITE_FILEMARKS_6_MAX {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "write_filemarks: count exceeds WRITE FILEMARKS(6) 24-bit max",
                    )),
                ));
            }

            if let Some((_, partition, lba, _)) = self.transport.recovery_permit() {
                if !self
                    .known_position()
                    .is_some_and(|position| position.partition == partition && position.lba == lba)
                {
                    return Err(crate::TapeIoError::pending(
                        crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                            "write_filemarks: a recovery permit is armed and the drive is not at its position",
                        )),
                    ));
                }
            }

            let op = AuditOp::TapeWriteFilemarks {
                bay: self.bay_address(),
                count,
            };
            let cdb = remanence_scsi::write_filemarks::build_cdb_6(count);

            self.fire_tape_started(op, &cdb);

            self.transport.set_timeout_for(TimeoutClass::WriteFilemarks);
            let started = Instant::now();
            let result = match self.transport.dispatch_media_none(&cdb) {
                Ok(()) => Ok(()),
                Err(MediaDispatchError::NotDispatched(err)) => {
                    // Fence refused pre-dispatch: no CDB was issued.
                    self.finish_tape_error(op, &err);
                    return Err(err);
                }
                Err(MediaDispatchError::Scsi(err)) => Err(err),
            };
            match result {
                Ok(()) => match self.read_position_inline() {
                    Ok(pos) => {
                        self.finish_tape_success(op, started.elapsed());
                        Ok(WriteFilemarksOutcome::from_device_position(
                            false, false, pos,
                        ))
                    }
                    Err(rp_err) => {
                        self.finish_tape_error(op, &rp_err);
                        Err(rp_err)
                    }
                },
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                }) => {
                    if is_reset_unit_attention(&sense) {
                        self.invalidate_for_reset_unit_attention();
                    }
                    // Informational EW / EOM signal: the marks are
                    // committed. Read position, return success.
                    if let Some(signal) = write_eom_signal(&sense) {
                        match self.read_position_inline() {
                            Ok(position_after) => {
                                if !signal.end_of_medium {
                                    self.transport.soft_warning_completed(&cdb, 0);
                                }
                                self.finish_tape_success(op, started.elapsed());
                                return Ok(WriteFilemarksOutcome::from_device_position(
                                    signal.early_warning,
                                    signal.end_of_medium,
                                    position_after,
                                ));
                            }
                            Err(rp_err) => {
                                self.finish_tape_error(op, &rp_err);
                                return Err(rp_err);
                            }
                        }
                    }
                    let mapped = map_scsi(ScsiError::CheckCondition {
                        sense,
                        bytes_transferred,
                    });
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
                Err(e) => {
                    let mapped = map_scsi(e);
                    self.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })();
        let transferred = None;
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        result
    }

    /// Issue WRITE FILEMARKS(6) with IMMED=1 for a provisional delimiter.
    ///
    /// A successful return means only that the drive accepted the command.
    /// The next synchronous zero-count WRITE FILEMARKS owns deferred-error
    /// attribution and establishes the batch durability boundary.
    pub fn write_filemarks_immediate(&mut self, count: u32) -> Result<(), TapeIoError> {
        let boundary =
            self.transport
                .outcomes
                .begin(crate::outcome::CommandClass::WriteFilemarks {
                    count,
                    immediate: true,
                });
        let generation = self.identity_generation();
        let mut result = (|| {
            self.ensure_data_command_state_valid(true)?;
            if count > remanence_scsi::write_filemarks::WRITE_FILEMARKS_6_MAX {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "write_filemarks_immediate: count exceeds WRITE FILEMARKS(6) 24-bit max",
                    )),
                ));
            }
            let operation = AuditOp::TapeWriteFilemarks {
                bay: self.bay_address(),
                count,
            };
            let cdb = remanence_scsi::write_filemarks::build_cdb_6_immediate(count);
            self.fire_tape_started(operation, &cdb);
            self.transport.set_timeout_for(TimeoutClass::WriteFilemarks);
            let started = Instant::now();
            match self.transport.dispatch_media_none(&cdb) {
                Ok(()) => {
                    self.finish_tape_success(operation, started.elapsed());
                    Ok(())
                }
                Err(MediaDispatchError::NotDispatched(err)) => {
                    // Fence refused pre-dispatch: no CDB was issued.
                    self.finish_tape_error(operation, &err);
                    Err(err)
                }
                Err(MediaDispatchError::Scsi(error)) => {
                    let mapped = map_scsi(error);
                    self.finish_tape_error(operation, &mapped);
                    Err(mapped)
                }
            }
        })();
        let transferred = None;
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        result
    }

    /// Pipelined-session WRITE FILEMARKS with safety-relevant completion
    /// evidence deferred until the Layer 5 fence callback has completed.
    pub fn write_filemarks_pipelined(
        &mut self,
        count: u32,
    ) -> Result<WriteFilemarksOutcome, TapeIoError> {
        let boundary =
            self.transport
                .outcomes
                .begin(crate::outcome::CommandClass::WriteFilemarks {
                    count,
                    immediate: false,
                });
        let generation = self.identity_generation();
        let mut result = (|| {
            self.ensure_data_command_state_valid(true)?;
            if count > remanence_scsi::write_filemarks::WRITE_FILEMARKS_6_MAX {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "write_filemarks: count exceeds WRITE FILEMARKS(6) 24-bit max",
                    )),
                ));
            }
            if self.transport.recovery_permit().is_some() {
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                        "write_filemarks_pipelined: a recovery permit is armed",
                    )),
                ));
            }
            let operation = AuditOp::TapeWriteFilemarks {
                bay: self.bay_address(),
                count,
            };
            let cdb = remanence_scsi::write_filemarks::build_cdb_6(count);
            self.fire_tape_started(operation, &cdb);
            self.transport.set_timeout_for(TimeoutClass::WriteFilemarks);
            let started = Instant::now();
            let result = match self.transport.dispatch_media_none(&cdb) {
                Ok(()) => Ok(()),
                Err(MediaDispatchError::NotDispatched(err)) => {
                    // Fence refused pre-dispatch: no CDB was issued, so
                    // there is no completion evidence to defer. Pair the
                    // started audit immediately and stop.
                    self.finish_tape_error(operation, &err);
                    return Err(err);
                }
                Err(MediaDispatchError::Scsi(err)) => Err(err),
            };
            match result {
                Ok(()) => match self.read_position_inline() {
                    Ok(position) => {
                        self.finish_tape_success(operation, started.elapsed());
                        Ok(WriteFilemarksOutcome::from_device_position(
                            false, false, position,
                        ))
                    }
                    Err(error) => {
                        self.defer_pipeline_error_audit(operation, &error);
                        Err(error)
                    }
                },
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                }) => {
                    if is_reset_unit_attention(&sense) {
                        self.invalidate_for_reset_unit_attention();
                        let error = map_scsi(ScsiError::CheckCondition {
                            sense,
                            bytes_transferred,
                        });
                        self.defer_pipeline_error_audit(operation, &error);
                        return Err(error);
                    }
                    if let Some(signal) = write_eom_signal(&sense) {
                        return match self.read_position_inline() {
                            Ok(position) => {
                                if signal.end_of_medium {
                                    let error = crate::TapeIoError::pending(
                                        crate::TapeIoErrorKind::HardEndOfMedium { sense },
                                    );
                                    self.defer_pipeline_error_audit(operation, &error);
                                    return Err(error);
                                }
                                self.transport.soft_warning_completed(&cdb, 0);
                                if sense_is_current_recovered(&sense) {
                                    self.finish_tape_recovered(operation, started.elapsed(), sense);
                                } else {
                                    self.finish_tape_success(operation, started.elapsed());
                                }
                                Ok(WriteFilemarksOutcome::from_device_position(
                                    signal.early_warning,
                                    signal.end_of_medium,
                                    position,
                                ))
                            }
                            Err(error) => {
                                self.defer_pipeline_error_audit(operation, &error);
                                Err(error)
                            }
                        };
                    }
                    if sense_is_current_recovered_without_terminal_flags(&sense) {
                        return match self.read_position_inline() {
                            Ok(position) => {
                                self.finish_tape_recovered(operation, started.elapsed(), sense);
                                Ok(WriteFilemarksOutcome::from_device_position(
                                    false, false, position,
                                ))
                            }
                            Err(error) => {
                                self.defer_pipeline_error_audit(operation, &error);
                                Err(error)
                            }
                        };
                    }
                    let error = map_scsi(ScsiError::CheckCondition {
                        sense,
                        bytes_transferred,
                    });
                    self.defer_pipeline_error_audit(operation, &error);
                    Err(error)
                }
                Err(error) => {
                    let error = map_scsi(error);
                    self.defer_pipeline_error_audit(operation, &error);
                    Err(error)
                }
            }
        })();
        let transferred = None;
        self.finish_command_outcome(boundary, result.as_mut().err(), transferred, generation);
        result
    }

    /// Read SSC Medium Partition page 0x11; refuse multi-partition cartridges
    /// before initialization can dispatch any destructive media command.
    pub fn require_single_partition(&mut self) -> Result<(), TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Mode, |drive| {
            let cdb = remanence_scsi::mode::build_mode_sense6_cdb(
                remanence_scsi::mode::PageControl::Current,
                0x11,
                255,
            );
            drive.transport.set_timeout_for(TimeoutClass::ModeConfig);
            let mut data = [0u8; 255];
            let op = AuditOp::TapeReadConfig {
                bay: drive.bay_address(),
            };
            drive.fire_tape_started(op, &cdb);
            let started = Instant::now();
            let result = match drive.transport.execute_in(&cdb, &mut data) {
                Ok(outcome) => medium_partition_count(
                    &data[..(outcome.bytes_transferred as usize).min(data.len())],
                ),
                Err(ScsiError::CheckCondition { ref sense, .. })
                    if !sense_is_deferred(sense)
                        && decode_sense_key_asc(sense) == Some((0x05, 0x24, 0x00)) =>
                {
                    Ok(1)
                }
                Err(error) => Err(map_scsi(error)),
            };
            let count = match result {
                Ok(count) => {
                    drive.finish_tape_success(op, started.elapsed());
                    count
                }
                Err(error) => {
                    drive.finish_tape_error(op, &error);
                    return Err(crate::TapeIoError::pending(
                        crate::TapeIoErrorKind::PartitionProbeFailed(Box::new(error)),
                    ));
                }
            };
            if count > 1 {
                let device = drive
                    .drive
                    .sg_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|name| {
                        std::fs::read_dir(
                            std::path::Path::new("/sys/class/scsi_generic")
                                .join(name)
                                .join("device/scsi_tape"),
                        )
                        .ok()
                    })
                    .and_then(|entries| {
                        entries.filter_map(Result::ok).find_map(|entry| {
                            let name = entry.file_name().to_string_lossy().into_owned();
                            name.strip_prefix("st")
                                .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
                                .map(|n| format!("/dev/nst{n}"))
                        })
                    })
                    .unwrap_or_else(|| "/dev/nstN".into());
                return Err(crate::TapeIoError::pending(
                    crate::TapeIoErrorKind::MultiPartitionMedium { count, device },
                ));
            }
            Ok(())
        })
    }

    /// Read the drive's current block-size + compression
    /// configuration plus its reported maximum block size. Issues
    /// **two CDBs**; WORM evidence comes only from the header:
    ///
    /// 1. READ BLOCK LIMITS (CDB `0x05`) for
    ///    [`TapeConfig::max_block_size_bytes`]. MODE SENSE pages do
    ///    not carry the per-block size limit.
    /// 2. MODE SENSE(6) (CDB `0x1A`) for page `0x0F` (Data
    ///    Compression) with `DBD=0` so the response includes the
    ///    block descriptor — block size comes from the
    ///    descriptor's 3-byte BLOCK LENGTH field; compression
    ///    comes from the page's DCE bit.
    ///
    /// Malformed block-limit or compression responses surface as
    /// [`crate::TapeIoErrorKind::MalformedModeResponse`] (a CDB-succeeded /
    /// payload-wrong condition, distinct from CHECK CONDITION).
    pub fn read_config(&mut self) -> Result<TapeConfig, TapeIoError> {
        self.read_config_internal(false)
    }

    /// Read configuration and resolve an inconclusive header's WORM state using
    /// MODE SENSE(6) page 0x1D (Medium Configuration). Typed headers need no page.
    /// Unsupported or malformed page data leaves WORM state unknown. Other
    /// failures return the page command's own outcome, within the same
    /// `TapeReadConfig` audit pair as the header read.
    pub fn read_config_resolving_worm(&mut self) -> Result<TapeConfig, TapeIoError> {
        self.read_config_internal(true)
    }

    /// Resolve WORM state only for the write routes' resolving read; the plain read and the reverify
    /// outcome boundary pass `false` and keep the header's evidence alone.
    fn read_config_internal(&mut self, resolve_worm: bool) -> Result<TapeConfig, TapeIoError> {
        let (op, started, max_block_size_bytes, mut mode) =
            self.with_command_outcome(crate::outcome::CommandClass::Mode, |drive| {
                let op = AuditOp::TapeReadConfig {
                    bay: drive.bay_address(),
                };
                let cdb_rbl = remanence_scsi::read_block_limits::build_cdb();
                drive.fire_tape_started(op, &cdb_rbl);

                let started = Instant::now();

                // 1. READ BLOCK LIMITS.
                drive.transport.set_timeout_for(TimeoutClass::TapeStatus);
                let mut rbl_buf = [0u8; 6];
                let max_block_size_bytes = drive.with_command_outcome(
                    crate::outcome::CommandClass::OtherControl,
                    |drive| {
                        let max_block_size_bytes = match drive
                            .transport
                            .execute_in(&cdb_rbl, &mut rbl_buf)
                        {
                            Ok(outcome) => {
                                // Slice to
                                // bytes_transferred so a short successful transfer
                                // isn't accepted with fabricated trailing zeros
                                // from the zero-initialised buffer — mirrors the
                                // MODE SENSE path below.
                                let bytes = (outcome.bytes_transferred as usize).min(rbl_buf.len());
                                match remanence_scsi::read_block_limits::parse_response(
                                    &rbl_buf[..bytes],
                                ) {
                                    Some(limits) => limits.max_block_length,
                                    None => {
                                        let err = crate::TapeIoError::pending(
                                            crate::TapeIoErrorKind::MalformedModeResponse(format!(
                            "READ BLOCK LIMITS response too short: got {bytes} bytes"
                        )),
                                        );
                                        drive.finish_tape_error(op, &err);
                                        return Err(err);
                                    }
                                }
                            }
                            Err(e) => {
                                let mapped = map_scsi(e);
                                drive.finish_tape_error(op, &mapped);
                                return Err(mapped);
                            }
                        };
                        Ok(max_block_size_bytes)
                    },
                )?;

                // 2. MODE SENSE(6) page 0x0F.
                let cdb_ms = remanence_scsi::mode::build_mode_sense6_cdb(
                    remanence_scsi::mode::PageControl::Current,
                    remanence_scsi::mode::PAGE_DATA_COMPRESSION,
                    64,
                );
                drive.transport.set_timeout_for(TimeoutClass::ModeConfig);
                let mut ms_buf = [0u8; 64];
                let mode = match drive.transport.execute_in(&cdb_ms, &mut ms_buf) {
                    Ok(outcome) => {
                        let bytes = (outcome.bytes_transferred as usize).min(ms_buf.len());
                        match parse_mode_sense_data_compression(&ms_buf[..bytes]) {
                            Ok(parsed) => parsed,
                            Err(err) => {
                                drive.finish_tape_error(op, &err);
                                return Err(err);
                            }
                        }
                    }
                    Err(e) => {
                        let mapped = map_scsi(e);
                        drive.finish_tape_error(op, &mapped);
                        return Err(mapped);
                    }
                };

                Ok((op, started, max_block_size_bytes, mode))
            })?;

        // The page has its own top-level result boundary so a failure carries
        // its own evidence, not the compression page's successful completion.
        if resolve_worm && mode.worm == WormMediaState::Unknown {
            let page = self.with_command_outcome(crate::outcome::CommandClass::Mode, |drive| {
                let cdb = remanence_scsi::mode::build_mode_sense6_cdb(
                    remanence_scsi::mode::PageControl::Current,
                    remanence_scsi::mode::PAGE_MEDIUM_CONFIGURATION,
                    255,
                );
                drive.transport.set_timeout_for(TimeoutClass::ModeConfig);
                let mut data = [0u8; 255];
                match drive.transport.execute_in(&cdb, &mut data) {
                    Ok(outcome) => {
                        let bytes = (outcome.bytes_transferred as usize).min(data.len());
                        Ok(worm_state_from_medium_configuration(&data[..bytes]))
                    }
                    Err(ScsiError::CheckCondition { ref sense, .. })
                        if !sense_is_deferred(sense)
                            && matches!(decode_sense_key_asc(sense), Some((0x05, _, _))) =>
                    {
                        Ok(WormMediaState::Unknown)
                    }
                    Err(error) => {
                        let mapped = map_scsi(error);
                        drive.finish_tape_error(op, &mapped);
                        Err(mapped)
                    }
                }
            })?;
            mode.worm = combine_worm_evidence(mode.worm, Some(page)).media_state();
        }

        self.finish_tape_success(op, started.elapsed());

        self.max_write_block_size_bytes = Some(max_block_size_bytes);
        if let BlockSize::Fixed { size_bytes } = mode.block_size {
            self.validated_fixed_block_size = Some(size_bytes);
            if self.mode_reverification_required == Some(size_bytes) {
                self.mode_reverification_required = None;
            }
        }

        Ok(TapeConfig {
            density_code: mode.density_code,
            block_size: mode.block_size,
            compression: mode.compression,
            max_block_size_bytes,
            write_protected: mode.write_protected,
            worm: mode.worm,
        })
    }

    /// Re-establish reset-invalidated fixed mode and device position before
    /// any identity probe or data command reuses this daemon-lifetime handle.
    pub fn reverify_invalidated_state(&mut self) -> Result<(), TapeIoError> {
        let Some(required_block_size) = self.mode_reverification_required else {
            return Ok(());
        };
        self.with_command_outcome(crate::outcome::CommandClass::Mode, |drive| {
            let config = drive.read_config_internal(false)?;
            if config.block_size
                != (BlockSize::Fixed {
                    size_bytes: required_block_size,
                })
            {
                return Err(crate::TapeIoError::pending(crate::TapeIoErrorKind::OperationFailed(format!(
                    "reset recovery MODE SENSE block-size mismatch: expected {required_block_size}, got {:?}",
                    config.block_size
                ))));
            }
            Ok(())
        })?;
        self.position()?;
        Ok(())
    }

    /// Write a new block-size + compression configuration via
    /// MODE SELECT(6) (CDB `0x15`) with `PF=1, SP=0` so the
    /// values are volatile (apply for this session only).
    /// `max_block_size_bytes` from `cfg` is ignored — the drive's
    /// own cap always wins and is returned through `read_config()`.
    pub fn write_config(&mut self, cfg: TapeConfig) -> Result<(), TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Mode, |drive| {
            // Reject invalid block-size values BEFORE building the
            // CDB so the failure is locatable (and matches our public
            // contract — model.rs §4.2 says "size_bytes: zero is
            // invalid; multi-MiB values must fit in the drive's
            // documented maximum"). Without validation, the descriptor
            // would silently truncate 0x0100_0000 to 0 (variable mode)
            // and accept Fixed{0}.
            if let BlockSize::Fixed { size_bytes } = cfg.block_size {
                if size_bytes == 0 {
                    return Err(crate::TapeIoError::pending(
                        crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                            "write_config: BlockSize::Fixed { size_bytes: 0 } is invalid; \
                     use BlockSize::Variable for variable-block mode",
                        )),
                    ));
                }
                if size_bytes > 0x00FF_FFFF {
                    return Err(crate::TapeIoError::pending(
                        crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                            "write_config: BlockSize::Fixed.size_bytes exceeds 24-bit \
                     block-descriptor field width (max 0x00FF_FFFF)",
                        )),
                    ));
                }
            }

            let op = AuditOp::TapeWriteConfig {
                bay: drive.bay_address(),
            };
            let param_list = build_compression_param_list(&cfg);
            let cdb = remanence_scsi::mode::build_mode_select6_cdb(
                /* pf */ true,
                /* save_pages */ false,
                param_list.len() as u8,
            );

            drive.fire_tape_started(op, &cdb);

            drive.transport.set_timeout_for(TimeoutClass::ModeConfig);
            let started = Instant::now();
            // MODE SELECT routes through the media gate as a
            // write-direction CDB, but the gate classifies it
            // configuration-only: it never modifies recorded media, so it
            // must not trip the write fence (the parity read/recovery
            // path sets block size through here).
            let result = match drive.transport.dispatch_media_out(&cdb, &param_list) {
                Ok(outcome) => Ok(outcome),
                Err(MediaDispatchError::NotDispatched(err)) => {
                    drive.finish_tape_error(op, &err);
                    return Err(err);
                }
                Err(MediaDispatchError::Scsi(err)) => Err(err),
            };
            match result {
                Ok(_) => {
                    if drive.mode_reverification_required.is_none() {
                        drive.validated_fixed_block_size = match cfg.block_size {
                            BlockSize::Fixed { size_bytes } => Some(size_bytes),
                            BlockSize::Variable => None,
                        };
                    }
                    drive.finish_tape_success(op, started.elapsed());
                    Ok(())
                }
                Err(e) => {
                    let mapped = map_scsi(e);
                    drive.finish_tape_error(op, &mapped);
                    Err(mapped)
                }
            }
        })
    }

    /// Install the durable calibration-control fence for the current load. The layer that
    /// harvests the wrap map at load binds the loaded volume's
    /// durable control row to a [`MediaWriteFence`] and installs it
    /// here — Layer 3a never learns a `tape_uuid`. Installation
    /// re-arms the once-per-load flag, so the first media-modifying
    /// CDB after installation advances the epoch even if this handle
    /// already wrote under a previous fence.
    ///
    /// Until this is called, the default [`NoCalibrationControl`]
    /// fence is installed; see its docs for why that is sound before
    /// a harvest has happened.
    pub fn install_media_write_fence(&mut self, fence: Box<dyn MediaWriteFence>) {
        self.transport.install_media_write_fence(fence);
    }

    /// Number of media-modifying commands not explicitly refused before issue.
    /// Unlike the per-load fence flag, this survives proof invalidation and
    /// distinguishes an input refusal from an uncertain write after a checkpoint.
    pub fn media_write_dispatch_count(&self) -> u64 {
        self.transport.media_write_dispatch_count()
    }

    /// Install the session shutdown budget at every drive dispatch boundary.
    /// Issued commands retain their transport timeout and are always awaited.
    pub fn set_command_deadline(
        &mut self,
        deadline: Option<std::sync::Arc<std::sync::OnceLock<std::time::Instant>>>,
    ) {
        self.transport.set_command_deadline(deadline);
    }

    /// Whether graceful shutdown has exhausted the session's command budget.
    pub fn command_deadline_expired(&self) -> bool {
        self.transport.deadline_expired()
    }

    /// A transport loss prevents a truthful live ending until crash recovery.
    pub fn command_completion_unknown(&self) -> bool {
        self.transport.command_completion_unknown()
    }

    /// Attach or detach the active session's dispatch evidence collector.
    /// The owner must settle outstanding commands before replacing it.
    pub fn set_media_dispatch_observer(
        &mut self,
        observer: Option<Box<dyn MediaDispatchObserver>>,
    ) {
        self.transport.set_dispatch_observer(observer);
    }

    /// Whether the media-write fence has run — and therefore a
    /// media-modifying CDB has been handed to the transport — in the
    /// current load. Startup/orphan recovery uses this to decide
    /// whether a load may have modified media.
    pub fn media_write_fenced_this_load(&self) -> bool {
        self.transport.media_write_fenced_this_load()
    }

    pub(super) fn mark_position_unknown(&mut self) {
        self.transport.invalidate_identity();
        self.forget_position();
    }

    // A normal filemark/EOD or consumed oversized record loses the arithmetic
    // cursor, but is not evidence that cartridge identity changed.
    fn forget_position(&mut self) {
        self.position_known = false;
        self.expected_position = None;
    }

    pub(super) fn invalidate_for_reset_unit_attention(&mut self) {
        self.mark_position_unknown();
        if let Some(block_size) = self.validated_fixed_block_size.take() {
            self.mode_reverification_required = Some(block_size);
        }
        // A reset may sit on a load boundary (power cycle, medium
        // change). Re-arm the media-write fence: the next
        // media-modifying CDB re-advances the epoch — false
        // invalidation at worst, never a missed one.
        self.transport.reset_media_write_fence_for_load_boundary();
    }

    fn ensure_data_command_state_valid(
        &self,
        require_known_position: bool,
    ) -> Result<(), TapeIoError> {
        if require_known_position && !self.position_known {
            return Err(crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                "drive position is unknown after a completion-unknown transport error or reset; \
                 call position(), locate(), rewind(), or space() before the next data command",
            ))));
        }
        if self.mode_reverification_required.is_some() {
            return Err(crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                "fixed block mode was invalidated by reset UNIT ATTENTION; re-admit readiness and reverify the tape-sourced block size with MODE SENSE",
            ))));
        }
        Ok(())
    }

    fn effective_write_batch_blocks_for(&self, block_size_bytes: u32) -> u32 {
        effective_batch_blocks_for(
            self.requested_write_batch_blocks,
            self.sg_reserved_size_bytes,
            block_size_bytes,
        )
    }

    fn effective_read_batch_blocks_for(&self, block_size_bytes: u32) -> u32 {
        effective_batch_blocks_for(
            self.requested_read_batch_blocks,
            self.sg_reserved_size_bytes,
            block_size_bytes,
        )
    }

    fn seed_expected_position(&mut self) -> Result<TapePosition, TapeIoError> {
        if let Some(position) = self.expected_position {
            return Ok(position);
        }
        self.read_position_inline()
    }

    /// Last established cursor, only while its cartridge identity remains valid.
    /// This accessor never issues a command or supplies new positioning proof.
    pub fn known_position(&self) -> Option<TapePosition> {
        (self.position_known && self.position_generation == self.identity_generation())
            .then_some(self.expected_position)
            .flatten()
    }

    fn record_device_position(&mut self, position: TapePosition) {
        self.position_generation = self.identity_generation();
        self.position_known = true;
        self.expected_position = Some(position);
        self.bytes_since_position_check = 0;
    }

    fn advance_expected_position(
        &mut self,
        records: u32,
        filemarks: u32,
        bytes: u64,
    ) -> Result<PositionAfter, TapeIoError> {
        self.transport.outcomes.transfer_counts(records, bytes);
        self.with_command_outcome(crate::outcome::CommandClass::Position, |drive| {
            let position_after =
                drive.advance_expected_position_arithmetic(records, filemarks, bytes)?;
            if drive.pipeline_tripwire_due() {
                let device_position = drive.read_position_inline()?;
                if device_position.lba != position_after.lba
                    || device_position.partition != position_after.partition
                {
                    drive.mark_position_unknown();
                    return Err(position_drift_error(position_after, device_position));
                }
                return Ok(PositionAfter::Device(
                    model::DevicePositionProof::from_device_position(device_position),
                ));
            }
            Ok(PositionAfter::Computed(
                model::ComputedPosition::from_position(position_after),
            ))
        })
    }

    fn advance_expected_position_arithmetic(
        &mut self,
        records: u32,
        filemarks: u32,
        bytes: u64,
    ) -> Result<TapePosition, TapeIoError> {
        let before = self.seed_expected_position()?;
        let units = u64::from(records)
            .checked_add(u64::from(filemarks))
            .ok_or_else(position_overflow_error)?;
        let lba = before
            .lba
            .checked_add(units)
            .ok_or_else(position_overflow_error)?;
        let position_after = TapePosition {
            lba,
            partition: before.partition,
            beginning_of_partition: lba == 0,
            end_of_partition: false,
            block_position_end_of_warning: before.block_position_end_of_warning,
        };
        self.expected_position = Some(position_after);
        self.bytes_since_position_check = self.bytes_since_position_check.saturating_add(bytes);
        Ok(position_after)
    }

    /// Keep a seeded batch cursor current across variable single-record reads.
    /// Do not seed or run a tripwire here: the next batch retains the accumulated
    /// byte count and performs its usual check, without extra healthy-path I/O.
    fn advance_known_single_read_position(&mut self, bytes: usize) -> Result<(), TapeIoError> {
        if self.expected_position.is_some() {
            if let Err(error) = self.advance_expected_position_arithmetic(1, 0, bytes as u64) {
                self.mark_position_unknown();
                return Err(error);
            }
        }
        Ok(())
    }

    fn pipeline_tripwire_due(&self) -> bool {
        self.position_check_bytes != 0
            && self.bytes_since_position_check >= self.position_check_bytes
    }

    fn record_pipeline_ioctl(&mut self, started: Instant, completed_at: Instant) {
        let elapsed_us = duration_us(completed_at.duration_since(started));
        self.pipeline_diagnostics.ioctl_us.record(elapsed_us);
        if self.pipeline_diagnostics.reset_at.is_some_and(|reset_at| {
            started.duration_since(reset_at).as_secs() < PIPELINE_FIRST_WINDOW_SECONDS
        }) {
            self.pipeline_diagnostics
                .first_60s_ioctl_us
                .record(elapsed_us);
        }
        self.pipeline_diagnostics.previous_completion = Some(completed_at);
        self.pipeline_diagnostics.last_completion = Some(completed_at);
    }

    fn record_pipeline_good(&mut self, records: u32, bytes: u32, completed_at: Instant) {
        self.pipeline_diagnostics.good_commands =
            self.pipeline_diagnostics.good_commands.saturating_add(1);
        self.pipeline_diagnostics.good_records = self
            .pipeline_diagnostics
            .good_records
            .saturating_add(u64::from(records));
        self.pipeline_diagnostics.good_bytes = self
            .pipeline_diagnostics
            .good_bytes
            .saturating_add(u64::from(bytes));
        if let Some(reset_at) = self.pipeline_diagnostics.reset_at {
            let second = completed_at.duration_since(reset_at).as_secs() as usize;
            if let Some(bucket) = self.pipeline_diagnostics.ramp_bytes.get_mut(second) {
                *bucket = bucket.saturating_add(u64::from(bytes));
            }
        }
    }

    fn record_pipeline_accounting(&mut self, completed_at: Instant) {
        self.pipeline_diagnostics
            .accounting_us
            .record(duration_us(completed_at.elapsed()));
    }

    /// Pipeline-ordered READ POSITION whose error completion is deferred until
    /// the caller persists the durable tape-I/O fence.
    pub fn position_pipelined(&mut self) -> Result<TapePosition, TapeIoError> {
        self.read_position_pipelined_expected(None)
    }

    /// Pipeline-ordered READ POSITION that must match the supplied read cursor.
    pub fn prove_read_position_pipelined(
        &mut self,
        expected: TapePosition,
    ) -> Result<DevicePositionProof, TapeIoError> {
        self.read_position_pipelined_expected(Some(expected))
            .map(DevicePositionProof::from_device_position)
    }

    fn run_pipelined_position_tripwire(
        &mut self,
        expected: TapePosition,
    ) -> Result<TapePosition, TapeIoError> {
        self.read_position_pipelined_expected(Some(expected))
    }

    fn read_position_pipelined_expected(
        &mut self,
        expected: Option<TapePosition>,
    ) -> Result<TapePosition, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Position, |drive| {
            let operation = AuditOp::TapeReadPosition {
                bay: drive.bay_address(),
            };
            let cdb = remanence_scsi::read_position::build_cdb_long();
            drive.fire_tape_started(operation, &cdb);
            let started = Instant::now();
            let position = match drive.read_position_inline_with_cdb(&cdb) {
                Ok(position) => position,
                Err(error) => {
                    drive.defer_pipeline_error_audit(operation, &error);
                    return Err(error);
                }
            };
            if let Some(expected) = expected {
                if position.lba != expected.lba || position.partition != expected.partition {
                    drive.mark_position_unknown();
                    let err = position_drift_error(expected, position);
                    drive.defer_pipeline_error_audit(operation, &err);
                    return Err(err);
                }
            }
            drive.finish_tape_success(operation, started.elapsed());
            Ok(position)
        })
    }

    /// Return the current fixed-bucket hot-submitter telemetry.
    pub fn pipelined_write_diagnostics(&self) -> PipelinedWriteDiagnostics {
        let elapsed_us = self
            .pipeline_diagnostics
            .first_submit
            .zip(self.pipeline_diagnostics.last_completion)
            .map(|(first, last)| duration_us(last.duration_since(first)))
            .unwrap_or(0);
        let commands = self.pipeline_diagnostics.ioctl_us.samples;
        let effective_feed_bytes_per_second = if elapsed_us == 0 {
            0
        } else {
            self.pipeline_diagnostics
                .good_bytes
                .saturating_mul(1_000_000)
                .checked_div(elapsed_us)
                .unwrap_or(u64::MAX)
        };
        let observed_seconds = self
            .pipeline_diagnostics
            .reset_at
            .zip(self.pipeline_diagnostics.last_completion)
            .map(|(reset, last)| last.duration_since(reset).as_secs() as usize)
            .unwrap_or(0)
            .min(PIPELINE_RAMP_OBSERVATION_SECONDS);
        let time_to_steady_ms = pipeline_time_to_steady_ms(
            &self.pipeline_diagnostics.ramp_bytes,
            observed_seconds,
            effective_feed_bytes_per_second,
        );
        PipelinedWriteDiagnostics {
            gap_samples: self.pipeline_diagnostics.gap_us.samples,
            ioctl_samples: self.pipeline_diagnostics.ioctl_us.samples,
            good_commands: self.pipeline_diagnostics.good_commands,
            good_records: self.pipeline_diagnostics.good_records,
            good_bytes: self.pipeline_diagnostics.good_bytes,
            residual_claim_mismatches: self.pipeline_diagnostics.residual_claim_mismatches,
            gap_p50_us: self.pipeline_diagnostics.gap_us.percentile(50, 100),
            gap_p95_us: self.pipeline_diagnostics.gap_us.percentile(95, 100),
            gap_max_us: self.pipeline_diagnostics.gap_us.max,
            gap_mean_us: self.pipeline_diagnostics.gap_us.mean(),
            ioctl_p50_us: self.pipeline_diagnostics.ioctl_us.percentile(50, 100),
            ioctl_p95_us: self.pipeline_diagnostics.ioctl_us.percentile(95, 100),
            ioctl_max_us: self.pipeline_diagnostics.ioctl_us.max,
            ioctl_mean_us: self.pipeline_diagnostics.ioctl_us.mean(),
            first_60s_ioctl_samples: self.pipeline_diagnostics.first_60s_ioctl_us.samples,
            first_60s_ioctl_p50_us: self
                .pipeline_diagnostics
                .first_60s_ioctl_us
                .percentile(50, 100),
            first_60s_ioctl_p95_us: self
                .pipeline_diagnostics
                .first_60s_ioctl_us
                .percentile(95, 100),
            first_60s_ioctl_max_us: self.pipeline_diagnostics.first_60s_ioctl_us.max,
            first_60s_ioctl_mean_us: self.pipeline_diagnostics.first_60s_ioctl_us.mean(),
            accounting_samples: self.pipeline_diagnostics.accounting_us.samples,
            accounting_p50_us: self.pipeline_diagnostics.accounting_us.percentile(50, 100),
            accounting_p95_us: self.pipeline_diagnostics.accounting_us.percentile(95, 100),
            accounting_max_us: self.pipeline_diagnostics.accounting_us.max,
            accounting_mean_us: self.pipeline_diagnostics.accounting_us.mean(),
            cadence_us: elapsed_us.checked_div(commands.max(1)).unwrap_or(0),
            effective_feed_bytes_per_second,
            time_to_first_ioctl_ms: self
                .pipeline_diagnostics
                .reset_at
                .zip(self.pipeline_diagnostics.first_submit)
                .map(|(reset, first)| duration_ms(first.duration_since(reset)))
                .unwrap_or(0),
            steady_reached: time_to_steady_ms.is_some(),
            time_to_steady_ms: time_to_steady_ms.unwrap_or(0),
            steady_window_seconds: PIPELINE_STEADY_WINDOW_SECONDS as u32,
            steady_threshold_percent: PIPELINE_STEADY_THRESHOLD_PERCENT as u32,
            ramp_observation_seconds: PIPELINE_RAMP_OBSERVATION_SECONDS as u32,
        }
    }

    /// Reset cadence counters at the start of one field-measured transfer.
    pub fn reset_pipelined_diagnostics(&mut self) {
        self.pipeline_diagnostics = PipelineDiagnostics {
            reset_at: Some(Instant::now()),
            ..PipelineDiagnostics::default()
        };
    }

    /// Return read-submitter telemetry using the shared cadence schema.
    pub fn pipelined_read_diagnostics(&self) -> PipelinedReadDiagnostics {
        self.pipelined_write_diagnostics()
    }

    /// Inline READ POSITION used by [`Self::locate`] and
    /// [`Self::space`] to fill `position_after`. Sets the TapeStatus
    /// timeout, issues the long-form CDB, parses the 32-byte
    /// response. Does **not** fire its own audit events — the
    /// wrapping operation's audit covers it.
    pub(crate) fn read_position_inline(&mut self) -> Result<TapePosition, TapeIoError> {
        let cdb = remanence_scsi::read_position::build_cdb_long();
        self.read_position_inline_with_cdb(&cdb)
    }

    fn read_position_inline_with_cdb(&mut self, cdb: &[u8]) -> Result<TapePosition, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Position, |drive| {
            drive.read_position_report_with_cdb(cdb).and_then(|report| {
                if report.logical_object_number_unknown {
                    Err(crate::TapeIoError::pending(
                        crate::TapeIoErrorKind::OperationFailed(
                            "READ POSITION reports unknown logical object number".into(),
                        ),
                    ))
                } else {
                    Ok(report.position)
                }
            })
        })
    }

    fn read_position_report_with_cdb(
        &mut self,
        cdb: &[u8],
    ) -> Result<TapePositionReport, TapeIoError> {
        self.with_command_outcome(crate::outcome::CommandClass::Position, |drive| {
            drive.transport.set_timeout_for(TimeoutClass::TapeStatus);
            let mut buf = [0u8; 32];
            match drive.transport.execute_in(cdb, &mut buf) {
                Ok(outcome) => {
                    let bytes = (outcome.bytes_transferred as usize).min(buf.len());
                    match parse_read_position_long(&buf[..bytes]) {
                        Ok(position) => {
                            if position.logical_object_number_unknown {
                                drive.mark_position_unknown();
                            } else {
                                drive.record_device_position(position.position);
                            }
                            Ok(position)
                        }
                        Err(err) => {
                            drive.mark_position_unknown();
                            Err(err)
                        }
                    }
                }
                Err(e) => {
                    drive.mark_position_unknown();
                    Err(map_scsi(e))
                }
            }
        })
    }
}

fn effective_batch_blocks_for(requested: u32, reserved_bytes: u32, block_size_bytes: u32) -> u32 {
    if block_size_bytes == 0 {
        return 1;
    }
    let by_reserved = reserved_bytes / block_size_bytes;
    by_reserved.max(1).min(requested.max(1))
}

fn validate_fixed_batch(
    operation: &'static str,
    bytes: usize,
    block_size_bytes: u32,
) -> Result<u32, TapeIoError> {
    if block_size_bytes == 0 {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                "fixed batch block_size_bytes must be nonzero",
            )),
        ));
    }
    if bytes == 0 {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                "fixed batch buffer must contain at least one record",
            )),
        ));
    }
    let block_size = block_size_bytes as usize;
    if !bytes.is_multiple_of(block_size) {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                "fixed batch buffer length must be an exact multiple of block_size_bytes",
            )),
        ));
    }
    let records = bytes / block_size;
    if records > remanence_scsi::read_write::MAX_TRANSFER_LEN as usize {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                "fixed batch record count exceeds READ/WRITE(6) 24-bit transfer-length max",
            )),
        ));
    }
    u32::try_from(records).map_err(|_| {
        crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(
            ScsiError::InvalidInput(match operation {
                "write_block_batch" => "write_block_batch: record count exceeds u32",
                _ => "fixed batch record count exceeds u32",
            }),
        ))
    })
}

fn fixed_batch_len_bytes(
    operation: &'static str,
    records: u32,
    block_size_bytes: u32,
) -> Result<u32, TapeIoError> {
    if records == 0 {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(
                "fixed batch record count must be nonzero",
            )),
        ));
    }
    records.checked_mul(block_size_bytes).ok_or({
        crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(
            ScsiError::InvalidInput(match operation {
                "read_block_batch" => {
                    "read_block_batch: selected transfer byte count overflowed u32"
                }
                _ => "fixed batch transfer byte count overflowed u32",
            }),
        ))
    })
}

fn fixed_records_transferred_from_sense(sense: &[u8], requested: u32) -> Option<u32> {
    let residual = valid_fixed_residual_from_sense(sense)?;
    if residual > requested {
        return None;
    }
    Some(requested - residual)
}

fn valid_fixed_residual_from_sense(sense: &[u8]) -> Option<u32> {
    let decoded = decode_usable_sense(sense)?;
    if decoded.response_code != 0x70 || !decoded.valid {
        return None;
    }
    let info_bytes: [u8; 4] = sense.get(3..7)?.try_into().ok()?;
    Some(u32::from_be_bytes(info_bytes))
}

fn records_delta_between(
    position_before: TapePosition,
    position_after: TapePosition,
    requested: u32,
) -> Option<u32> {
    if position_before.partition != position_after.partition {
        return None;
    }
    let delta = position_after.lba.checked_sub(position_before.lba)?;
    if delta > u64::from(requested) {
        return None;
    }
    u32::try_from(delta).ok()
}

fn duration_us(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn pipeline_time_to_steady_ms(
    ramp_bytes: &[u64],
    observed_seconds: usize,
    final_feed_bytes_per_second: u64,
) -> Option<u64> {
    if final_feed_bytes_per_second == 0 || observed_seconds < PIPELINE_STEADY_WINDOW_SECONDS {
        return None;
    }
    let observed_seconds = observed_seconds.min(ramp_bytes.len());
    let threshold_bytes = u128::from(final_feed_bytes_per_second)
        .saturating_mul(PIPELINE_STEADY_WINDOW_SECONDS as u128)
        .saturating_mul(u128::from(PIPELINE_STEADY_THRESHOLD_PERCENT))
        .div_ceil(100);
    ramp_bytes[..observed_seconds]
        .windows(PIPELINE_STEADY_WINDOW_SECONDS)
        .position(|window| {
            window.iter().fold(0u128, |total, bytes| {
                total.saturating_add(u128::from(*bytes))
            }) >= threshold_bytes
        })
        .map(|start| {
            u64::try_from(start.saturating_add(PIPELINE_STEADY_WINDOW_SECONDS))
                .unwrap_or(u64::MAX)
                .saturating_mul(1_000)
        })
}

fn position_drift_error(expected: TapePosition, device: TapePosition) -> TapeIoError {
    crate::TapeIoError::pending(crate::TapeIoErrorKind::PositionDrift {
        expected_partition: expected.partition,
        expected_lba: expected.lba,
        device_partition: device.partition,
        device_lba: device.lba,
    })
}

pub(super) fn is_reset_unit_attention(sense: &[u8]) -> bool {
    decode_usable_sense(sense).is_some_and(|decoded| {
        !decoded.is_deferred()
            && decoded.key == 0x06
            && decoded.asc == 0x29
            && (decoded.ascq <= 0x04 || decoded.ascq == 0x07)
    })
}

fn sense_is_current_recovered(sense: &[u8]) -> bool {
    decode_usable_sense(sense).is_some_and(|decoded| !decoded.is_deferred() && decoded.key == 0x01)
}

fn sense_is_current_recovered_without_terminal_flags(sense: &[u8]) -> bool {
    decode_usable_sense(sense).is_some_and(|decoded| {
        !decoded.is_deferred()
            && decoded.key == 0x01
            && !decoded.eom
            && !decoded.ili
            && !decoded.filemark
    })
}

fn sense_has_current_ili(sense: &[u8]) -> bool {
    decode_usable_sense(sense).is_some_and(|decoded| !decoded.is_deferred() && decoded.ili)
}

fn position_overflow_error() -> TapeIoError {
    crate::TapeIoError::pending(crate::TapeIoErrorKind::InvalidRequest(
        ScsiError::InvalidInput("tape position arithmetic overflowed u64 LBA"),
    ))
}

/// Parse a MODE SENSE(6) response that asked for page `0x0F`
/// (Data Compression) with `DBD=0`. Layout per SPC-5 §6.10 + SSC:
///
/// - byte 0: Mode Data Length
/// - byte 1: Medium Type
/// - byte 2: Device-Specific Parameter (WP bit etc.)
/// - byte 3: Block Descriptor Length (BDL — typically 8 for tape)
/// - bytes 4..4+BDL: Block Descriptor; for tape:
///   - byte 4: Density Code
///   - bytes 5..8: Number of Blocks (3 BE)
///   - byte 8: Reserved
///   - bytes 9..12: BLOCK LENGTH (3 BE) — 0 = variable, else
///     fixed-block of that size
/// - bytes 4+BDL..: mode pages, starting with page 0x0F:
///   - byte 0: PS|SPF|PAGE_CODE (low 6 bits = 0x0F)
///   - byte 1: PAGE LENGTH (= 14)
///   - byte 2: DCE (bit 7) — compression-enabled
///   - ... remaining fields (algorithms etc.) ignored by Layer 3a
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModeSenseDataCompression {
    density_code: Option<u8>,
    block_size: BlockSize,
    compression: bool,
    write_protected: bool,
    worm: WormMediaState,
    medium_type: u8,
}

fn parse_mode_sense_data_compression(buf: &[u8]) -> Result<ModeSenseDataCompression, TapeIoError> {
    if buf.len() < 4 {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::MalformedModeResponse(format!(
                "response too short for parameter header: got {}",
                buf.len()
            )),
        ));
    }
    let medium_type = buf[1];
    let write_protected = (buf[2] & 0x80) != 0;
    let bdl = buf[3] as usize;
    if bdl != 8 {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::MalformedModeResponse(format!(
                "expected 8-byte block descriptor, got BDL={bdl}"
            )),
        ));
    }
    if buf.len() < 4 + bdl {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::MalformedModeResponse(format!(
                "response too short for block descriptor: got {} bytes, need {}",
                buf.len(),
                4 + bdl
            )),
        ));
    }
    // BLOCK LENGTH is a 3-byte big-endian field at offset 9..12.
    let block_length = ((buf[9] as u32) << 16) | ((buf[10] as u32) << 8) | (buf[11] as u32);
    let block_size = if block_length == 0 {
        BlockSize::Variable
    } else {
        BlockSize::Fixed {
            size_bytes: block_length,
        }
    };

    let pages_start = 4 + bdl;
    if buf.len() < pages_start + 2 {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::MalformedModeResponse(format!(
                "response too short for mode page header: got {}, need {}",
                buf.len(),
                pages_start + 2
            )),
        ));
    }
    let page_code = buf[pages_start] & 0x3F;
    if page_code != remanence_scsi::mode::PAGE_DATA_COMPRESSION {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::MalformedModeResponse(format!(
                "expected page 0x0F, got 0x{page_code:02X}"
            )),
        ));
    }
    let page_length = buf[pages_start + 1] as usize;
    let dce_offset = pages_start + 2;
    if buf.len() < dce_offset + 1 || page_length < 1 {
        return Err(crate::TapeIoError::pending(
            crate::TapeIoErrorKind::MalformedModeResponse(format!(
                "page 0x0F too short: length {page_length}, buf {}",
                buf.len()
            )),
        ));
    }
    let compression = (buf[dce_offset] & 0x80) != 0;

    Ok(ModeSenseDataCompression {
        density_code: Some(buf[4]),
        block_size,
        compression,
        write_protected,
        worm: worm_state_from_medium_type(medium_type),
        medium_type,
    })
}

/// Read WORMM from a MODE SENSE(6) Medium Configuration page. Missing,
/// truncated or unrelated page data cannot establish that media is rewritable.
pub fn worm_state_from_medium_configuration(response: &[u8]) -> WormMediaState {
    if response.len() < 4 {
        return WormMediaState::Unknown;
    }
    let usable_length = response.len().min(response[0] as usize + 1);
    let page_start = 4 + response[3] as usize;
    if page_start + 2 >= usable_length {
        return WormMediaState::Unknown;
    }
    if response[page_start] & 0x3F != remanence_scsi::mode::PAGE_MEDIUM_CONFIGURATION
        || response[page_start] & 0x40 != 0
        || response[page_start + 1] < 1
        || page_start + 2 + response[page_start + 1] as usize > usable_length
    {
        return WormMediaState::Unknown;
    }
    if response[page_start + 2] & 1 != 0 {
        WormMediaState::Worm
    } else {
        WormMediaState::NotWorm
    }
}

/// Decode the cartridge medium-type byte; unlisted codes provide no WORM evidence.
pub fn worm_state_from_medium_type(medium_type: u8) -> WormMediaState {
    match medium_type {
        0x00 => WormMediaState::Unknown,
        0x01 | 0x3C | 0x4C | 0x5C | 0x6C | 0x7C | 0x8C | 0x9C => WormMediaState::Worm,
        0x38 | 0x48 | 0x58 | 0x68 | 0x78 | 0x88 | 0x98 => WormMediaState::NotWorm,
        _ => WormMediaState::Unknown,
    }
}

/// Build a MODE SELECT(6) parameter list carrying the 4-byte
/// mode parameter header, an 8-byte block descriptor, and page
/// 0x0F (Data Compression). `cfg.max_block_size_bytes` is ignored
/// — the drive's own cap always wins.
///
/// **Important non-changeable field rules per IBM Table 345**:
/// DCC is non-changeable 1,
/// DDE is non-changeable 1, and the compression / decompression
/// algorithm fields must be `0x00000001`. Sending any other value
/// for these non-changeable fields makes the drive return CHECK
/// CONDITION 5/2600 (INVALID FIELD IN PARAMETER LIST) and refuse
/// to apply any of the requested changes — including changes to
/// the unrelated DCE bit. Layer 3a only toggles DCE per
/// `cfg.compression` and pins the rest to their accepted values.
fn build_compression_param_list(cfg: &TapeConfig) -> Vec<u8> {
    let mut buf = Vec::with_capacity(28);

    // 4-byte mode parameter header. On MODE SELECT, byte 0 (Mode
    // Data Length) must be 0 per SPC; the drive recomputes it.
    //
    // Byte 2 is the **Device-Specific Parameter** on sequential-
    // access devices (IBM Table 330, §4.7.1.1) — bits 4..6 carry
    // BUFFERED MODE (default 001b, changeable shared field) and
    // bits 0..3 carry SPEED. IBM 4.7.1.1 + Table 14: changed
    // changeable fields update the drive's current value, so a
    // byte-2-of-0 payload would silently demote BUFFERED MODE
    // from 001b to 000b across every write_config() call,
    // changing write-completion semantics + throughput for any
    // initiator sharing the drive. We emit 0x10 = BUFFERED MODE
    // 001b, SPEED 0 — the IBM-documented default — so
    // write_config() touches only block size + compression as
    // intended.
    buf.extend_from_slice(&[
        0,    // Mode Data Length (reserved on SELECT)
        0,    // Medium Type
        0x10, // Device-Specific Parameter: BUFFERED MODE=001b, SPEED=0
        8,    // Block Descriptor Length
    ]);

    // 8-byte block descriptor. Density Code 0 = retain current
    // density; Number of Blocks 0 = apply to all blocks; Block
    // Length 0 = variable-block, else fixed-block of size_bytes.
    // size_bytes is API-validated to fit in 24-bit unsigned at
    // the write_config entry, so the high byte is always 0.
    let block_length: u32 = match cfg.block_size {
        BlockSize::Variable => 0,
        BlockSize::Fixed { size_bytes } => size_bytes,
    };
    let bl_bytes = block_length.to_be_bytes();
    buf.extend_from_slice(&[
        0, // Density Code (0 = retain)
        0,
        0,
        0, // Number of Blocks = 0
        0, // Reserved
        bl_bytes[1],
        bl_bytes[2],
        bl_bytes[3], // Block Length (24-bit BE)
    ]);

    // 16-byte page 0x0F (Data Compression). DCE per
    // cfg.compression; DCC = 1 and DDE = 1 always (non-changeable
    // per IBM Table 345); algorithms always 1 (also non-changeable).
    // Sending DCC=0, DDE=0, or algorithms=0 in the compression-off path would
    // surface as 5/2600 on real IBM drives.
    let byte_2 = if cfg.compression { 0xC0 } else { 0x40 }; // DCE | DCC=1
    let byte_3 = 0x80; // DDE = 1
    let algo: u32 = 1;
    let algo_bytes = algo.to_be_bytes();
    buf.extend_from_slice(&[
        remanence_scsi::mode::PAGE_DATA_COMPRESSION, // PS=0, SPF=0, page code
        14,                                          // PAGE LENGTH (n-2)
        byte_2,                                      // DCE | DCC=1 | reserved
        byte_3,                                      // DDE=1 | RED | reserved
        algo_bytes[0],
        algo_bytes[1],
        algo_bytes[2],
        algo_bytes[3], // COMPRESSION ALGORITHM = 1
        algo_bytes[0],
        algo_bytes[1],
        algo_bytes[2],
        algo_bytes[3], // DECOMPRESSION ALGORITHM
        0,
        0,
        0,
        0, // reserved
    ]);

    buf
}

/// Informational EOM signal extracted from CHECK CONDITION sense
/// after a WRITE near end-of-medium. `early_warning` mirrors the decoded
/// EOM flag (the drive is past the EW point); `end_of_medium` is set when
/// sense key is `VOLUME OVERFLOW` (0x0D) — the drive will refuse further
/// writes.
struct WriteEomSignal {
    early_warning: bool,
    end_of_medium: bool,
}

/// Decode CHECK CONDITION sense for an informational EOM/EW
/// signal during WRITE. Returns `Some(signal)` when the sense
/// indicates "write completed but tape is filling up"; returns
/// `None` for real errors (caller maps via `map_scsi`).
///
/// Per IBM LTO SCSI Reference: near-EOM WRITEs raise CHECK CONDITION with
/// EOM set and sense key in {0 NO_SENSE — approaching EOM (EW),
/// 0x0D VOLUME_OVERFLOW — tape full}. The block has been committed.
fn write_eom_signal(sense: &[u8]) -> Option<WriteEomSignal> {
    let decoded = decode_usable_sense(sense)?;
    if decoded.is_deferred() || !decoded.eom {
        return None;
    }
    if decoded.ili || decoded.filemark {
        return None;
    }
    match decoded.key {
        0x00 | 0x01 => Some(WriteEomSignal {
            early_warning: true,
            end_of_medium: false,
        }),
        0x0D => Some(WriteEomSignal {
            early_warning: true,
            end_of_medium: true,
        }),
        _ => None,
    }
}

fn read_filemark_signal(sense: &[u8]) -> bool {
    let Some(decoded) = decode_usable_sense(sense) else {
        return false;
    };
    !decoded.is_deferred() && decoded.filemark && !decoded.ili && matches!(decoded.key, 0x00 | 0x01)
}

/// Extract the signed INFORMATION field from a CHECK CONDITION
/// where the drive set the ILI (Incorrect Length Indicator) bit
/// per IBM LTO SCSI Reference §4.12.1 / Table 17. Returns
/// `Some(signed_info)` when:
///
/// - response code is fixed-format (0x70 or 0x71)
/// - VALID bit (byte 0 bit 7) is set — INFORMATION is meaningful
/// - ILI bit (byte 2 bit 5) is set
///
/// The returned value is `requested - actual` in two's-complement;
/// positive means the on-tape block was smaller than the host
/// buffer, negative means it was larger.
fn ili_signed_information(sense: &[u8]) -> Option<i64> {
    let decoded = decode_usable_sense(sense)?;
    if !decoded.is_fixed_format()
        || !decoded.valid
        || !decoded.ili
        || matches!(decoded.response_code, 0x71 | 0x73)
        || !matches!(decoded.key, 0 | 1)
    {
        return None;
    }
    let info_bytes: [u8; 4] = sense.get(3..7)?.try_into().ok()?;
    Some(i32::from_be_bytes(info_bytes) as i64)
}

/// Extract the signed residual count from a CHECK CONDITION that
/// SSC-5 §6.10 calls "spaced to boundary". Returns `Some(residual)`
/// when sense indicates a successful early-stop:
///
/// - response code is fixed-format (0x70 or 0x71)
/// - VALID bit (byte 0 bit 7) is set — INFORMATION is meaningful
/// - sense key is `NO SENSE` (0) or `BLANK CHECK` (8) — anything
///   else is a real failure
///
/// The returned residual is `count - units_actually_moved`; the
/// caller computes traversed = `requested - residual`. Sign matches
/// the request: backward SPACE returns a negative residual when it
/// stops short.
fn space_residual_if_early_stop(sense: &[u8]) -> Option<i64> {
    let decoded = decode_usable_sense(sense)?;
    if !decoded.is_fixed_format() || !decoded.valid {
        return None;
    }
    // SSC-5 stops at boundary report sense key 0 (NO SENSE) or 8
    // (BLANK CHECK, when SPACE on Blocks crosses EOD). Anything
    // else is a hard error and the caller treats it via map_scsi.
    if decoded.key != 0x00 && decoded.key != 0x08 {
        return None;
    }
    let info_bytes: [u8; 4] = sense.get(3..7)?.try_into().ok()?;
    let residual = i32::from_be_bytes(info_bytes) as i64;
    Some(residual)
}

fn units_traversed_from_space_residual(count: i64, residual: i64) -> i64 {
    let traversed = count.saturating_sub(residual);
    if count >= 0 {
        traversed.clamp(0, count)
    } else {
        traversed.clamp(count, 0)
    }
}

#[cfg(test)]
mod completion_evidence_tests;
#[cfg(test)]
mod media_gate_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod transfer_tests;

/// Decode the page's Additional Partitions Defined field, including block descriptors.
fn medium_partition_count(data: &[u8]) -> Result<u16, TapeIoError> {
    let invalid = || {
        crate::TapeIoError::pending(crate::TapeIoErrorKind::MalformedModeResponse(
            "missing or truncated Medium Partition page 0x11".into(),
        ))
    };
    if data.len() < 4 {
        return Err(invalid());
    }
    let end = usize::from(data[0]) + 1;
    if end > data.len() || end < 4 {
        return Err(invalid());
    }
    let page = data
        .get(4 + usize::from(data[3])..end)
        .ok_or_else(invalid)?;
    if page.len() < 4
        || page[0] & 0x3f != 0x11
        || page[0] & 0x40 != 0
        || page[1] < 6
        || usize::from(page[1]) + 2 > page.len()
    {
        return Err(invalid());
    }
    Ok(u16::from(page[3]) + 1)
}
