//! `LibraryHandle` + `Library::open(policy)` — the policy and identity safety
//! boundary for library operations.
//!
//! A [`LibraryHandle`] is the *only* type from which Layer 2b will hang
//! state-changing operations. Acquiring one requires, in order:
//!
//! 1. **Policy check.** The provided [`AccessPolicy`] must allow the
//!    library's serial. Discovery surfaces every library on the host;
//!    `open()` is what makes one targetable.
//!
//! 2. **Derived-identity check.** If any drive bay in the library has
//!    `IdentitySource::Derived` (drive serial inferred from topology
//!    rather than read inline from RES DVCID), the policy must
//!    explicitly opt this library into derived mappings via
//!    [`AccessPolicy::allows_derived_drive_identity`]. Default-denied.
//!
//! 3. **Device open + identity revalidation.** Open the changer's
//!    cached `/dev/sgN` (read/write — see `LinuxSgTransport::open_rw`,
//!    since the handle is the state-changing path) and reissue
//!    *standard* INQUIRY followed by VPD 0x80. The device must
//!    (a) still be a `MediumChanger`, and (b) return the *same*
//!    VPD 0x80 serial we recorded at discovery time. Anything else
//!    (kernel re-enumeration, hot-plug, cable churn, the SG node now
//!    pointing at a tape drive) is [`OpenError::IdentityChanged`] —
//!    the caller should re-run `discover()`.
//!
//! State-changing operations include direct media movement, composed
//! `load` / `unload` / `export` / `import` flows, and the `rescan` /
//! `refresh` lifecycle. Every state-changing operation routes through this
//! handle so the two
//! safety properties (policy gate + identity revalidation) are
//! non-skippable by construction.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use remanence_scsi::{
    initialize_element_status as init_cdb, inquiry, move_medium as move_medium_cdb, vpd,
    DeviceType, Inquiry, ScsiError, UnitSerial,
};

use crate::error::{
    AuditEvent, AuditOp, AuditOutcome, DriveOpError, IoErrorKind, LoadError, MoveError, OpenError,
    RescanError, UnloadError,
};
use crate::model::{AccessPolicy, IdentitySource, InstalledDrive, Library, StaticAllowlist};
use crate::ops;
use crate::transport::{SgTransport, TimeoutClass};
use crate::{DriveKey, MountEndpoint};

// Layer 3a — child module so its `impl DriveHandle { ... }` block
// can see this module's private fields. Public so the value
// types + error enum re-export cleanly at the crate root.
pub mod tape_io;

// Bounded wait-and-retry for transient changer not-ready MOVE failures.
pub mod changer_ready;
use changer_ready::{GaveUp, WaitOutcome};

/// Audit hook type alias. The hook is called synchronously with a
/// short-lived `&AuditEvent<'_>` reference and may not retain it; it
/// can copy fields it wants to keep. `Send` makes the hook callable
/// from worker threads in the daemon.
type AuditHook = Box<dyn FnMut(&AuditEvent<'_>) + Send>;

/// Transport factory type alias. Stored on [`LibraryHandle`] so
/// [`LibraryHandle::open_drive`] can reuse the same opening
/// mechanism that produced the changer's transport — for tests,
/// the closure routes per-`/dev/sgN` requests to canned fixture
/// transports; for production, it wraps
/// [`crate::transport::LinuxSgTransport::open_rw`]. The `'static`
/// bound is so the closure can outlive the `open_with` call that
/// constructed the handle.
type TransportFactory = Box<dyn FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind>>;

/// Default fixed-record batch size for tape READ/WRITE CDBs.
pub const DEFAULT_TAPE_IO_BATCH_BLOCKS: u32 = 16;
/// Default number of page-aligned write buffers in the pipelined staging ring.
pub const DEFAULT_TAPE_IO_STAGING_RING_BUFFERS: u32 = 4;
/// Smallest supported staging ring. A depth of one is not a pipeline.
pub const MIN_TAPE_IO_STAGING_RING_BUFFERS: u32 = 2;
/// Largest supported staging ring, bounding per-drive locked working memory.
pub const MAX_TAPE_IO_STAGING_RING_BUFFERS: u32 = 16;
const DEFAULT_TAPE_IO_RECORD_BYTES_FOR_RESERVED_BUFFER: u32 = 256 * 1024;
/// Default arithmetic-position drift tripwire cadence.
pub const DEFAULT_TAPE_IO_POSITION_CHECK_BYTES: u64 = 1024 * 1024 * 1024;

const PIPELINE_HISTOGRAM_UPPER_US: [u64; 12] = [
    10,
    25,
    50,
    100,
    250,
    500,
    1_000,
    2_500,
    5_000,
    10_000,
    50_000,
    u64::MAX,
];
const PIPELINE_FIRST_WINDOW_SECONDS: u64 = 60;
const PIPELINE_STEADY_WINDOW_SECONDS: usize = 5;
const PIPELINE_STEADY_THRESHOLD_PERCENT: u64 = 80;
const PIPELINE_RAMP_OBSERVATION_SECONDS: usize = 300;

#[derive(Debug, Default)]
struct PipelineHistogram {
    buckets: [u64; PIPELINE_HISTOGRAM_UPPER_US.len()],
    samples: u64,
    sum_us: u64,
    max: u64,
}

impl PipelineHistogram {
    fn record(&mut self, sample_us: u64) {
        let bucket = PIPELINE_HISTOGRAM_UPPER_US
            .iter()
            .position(|upper| sample_us <= *upper)
            .unwrap_or(PIPELINE_HISTOGRAM_UPPER_US.len() - 1);
        self.buckets[bucket] = self.buckets[bucket].saturating_add(1);
        self.samples = self.samples.saturating_add(1);
        self.sum_us = self.sum_us.saturating_add(sample_us);
        self.max = self.max.max(sample_us);
    }

    fn mean(&self) -> u64 {
        self.sum_us.checked_div(self.samples.max(1)).unwrap_or(0)
    }

    fn percentile(&self, numerator: u64, denominator: u64) -> u64 {
        if self.samples == 0 {
            return 0;
        }
        let wanted = self
            .samples
            .saturating_mul(numerator)
            .saturating_add(denominator - 1)
            / denominator;
        let mut seen = 0u64;
        for (count, upper) in self.buckets.iter().zip(PIPELINE_HISTOGRAM_UPPER_US) {
            seen = seen.saturating_add(*count);
            if seen >= wanted {
                return if upper == u64::MAX { self.max } else { upper };
            }
        }
        self.max
    }
}

#[derive(Debug)]
struct PipelineDiagnostics {
    gap_us: PipelineHistogram,
    ioctl_us: PipelineHistogram,
    first_60s_ioctl_us: PipelineHistogram,
    accounting_us: PipelineHistogram,
    good_commands: u64,
    good_records: u64,
    good_bytes: u64,
    residual_claim_mismatches: u64,
    reset_at: Option<Instant>,
    first_submit: Option<Instant>,
    previous_completion: Option<Instant>,
    last_completion: Option<Instant>,
    ramp_bytes: [u64; PIPELINE_RAMP_OBSERVATION_SECONDS],
}

impl Default for PipelineDiagnostics {
    fn default() -> Self {
        Self {
            gap_us: PipelineHistogram::default(),
            ioctl_us: PipelineHistogram::default(),
            first_60s_ioctl_us: PipelineHistogram::default(),
            accounting_us: PipelineHistogram::default(),
            good_commands: 0,
            good_records: 0,
            good_bytes: 0,
            residual_claim_mismatches: 0,
            reset_at: None,
            first_submit: None,
            previous_completion: None,
            last_completion: None,
            ramp_bytes: [0; PIPELINE_RAMP_OBSERVATION_SECONDS],
        }
    }
}

struct PendingPipelineAudit {
    operation: AuditOp,
    outcome: AuditOutcome,
}

/// Runtime tape-I/O settings applied when a drive handle is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TapeIoRuntimeConfig {
    /// Number of buffers in the write-side staging ring.
    pub staging_ring_buffers: u32,
    /// Requested fixed records per WRITE(6) before sg/HBA clamping.
    pub write_batch_blocks: u32,
    /// Requested fixed records per READ(6) before sg/HBA clamping.
    pub read_batch_blocks: u32,
    /// Bytes advanced between arithmetic-position tripwire READ POSITIONs.
    /// Zero disables mid-stream tripwires.
    pub position_check_bytes: u64,
}

impl Default for TapeIoRuntimeConfig {
    fn default() -> Self {
        Self {
            staging_ring_buffers: DEFAULT_TAPE_IO_STAGING_RING_BUFFERS,
            write_batch_blocks: DEFAULT_TAPE_IO_BATCH_BLOCKS,
            read_batch_blocks: DEFAULT_TAPE_IO_BATCH_BLOCKS,
            position_check_bytes: DEFAULT_TAPE_IO_POSITION_CHECK_BYTES,
        }
    }
}

fn effective_batch_blocks_from_reserved(
    reserved_bytes: u32,
    block_size_bytes: u32,
    requested_batch_blocks: u32,
) -> u32 {
    if block_size_bytes == 0 {
        return 1;
    }
    (reserved_bytes / block_size_bytes).clamp(1, requested_batch_blocks.max(1))
}

/// Drive identities fixed at discovery for one library. Only the diagnostic
/// bits change, shared by every handle opened for the same daemon lifetime.
pub struct DriveBaseline {
    library_serial: String,
    // Preserve discovery order, but always join observations by address.
    bays: Vec<(u16, Option<String>, AtomicBool)>,
}

impl DriveBaseline {
    /// Capture discovery independently of later inventory publication.
    pub fn from_library(library: &Library) -> Arc<DriveBaseline> {
        Arc::new(Self {
            library_serial: library.serial.clone(),
            bays: library
                .drive_bays
                .iter()
                .map(|bay| {
                    (
                        bay.element_address,
                        bay.installed.as_ref().map(|drive| drive.serial.clone()),
                        AtomicBool::new(false),
                    )
                })
                .collect(),
        })
    }

    fn observe(&self, status: &remanence_scsi::ElementStatusData) {
        for (addr, serial, warned) in &self.bays {
            let Some(serial) = serial else { continue };
            let Some(element) = status
                .by_type(remanence_scsi::ElementType::DataTransfer)
                .find(|element| element.address == *addr)
            else {
                continue;
            };
            let missing = element.drive_serial.is_none();
            if !warned.swap(missing, Ordering::Relaxed) && missing {
                tracing::warn!(
                    library_serial = %self.library_serial, bay = %format_args!("0x{addr:04x}"), baseline_serial = %serial,
                    "drive serial missing from element status"
                );
            }
        }
    }

    fn check(
        &self,
        found: &Library,
        addresses: &[u16],
        allow_missing: bool,
    ) -> Result<(), MoveError> {
        for &addr in addresses {
            let Some((_, expected, _)) = self.bays.iter().find(|(bay, ..)| *bay == addr) else {
                continue;
            };
            // Reconciliation has already verified the full address set.
            let bay = found
                .drive_bays
                .iter()
                .find(|bay| bay.element_address == addr)
                .expect("reconciled drive bay");
            let actual = bay.installed.as_ref().map(|drive| drive.serial.as_str());
            if actual != expected.as_deref()
                && !(allow_missing && actual.is_none() && expected.is_some())
            {
                let describe = |serial: Option<&str>| match serial {
                    Some(serial) => format!("{serial:?}"),
                    None => "unresolved".to_owned(),
                };
                return Err(MoveError::new(crate::MoveErrorKind::InventoryChanged {
                    addr,
                    expected: format!("drive bay serial {}", describe(expected.as_deref())),
                    found: if actual.is_none() && expected.is_some() {
                        "drive serial unresolved. Retry; if it persists, check that the drive is powered and reports its serial, then restart the tape service".into()
                    } else {
                        format!("drive serial {}. Stop the tape service, check the drives, restart it and verify the serial", describe(actual))
                    },
                }));
            }
        }
        Ok(())
    }

    // Only after comparing the fresh serial. Preserve the last installed
    // record, never reconstruct a discarded host binding from discovery.
    fn retain_missing(&self, prior: &Library, found: &mut Library) {
        for bay in &mut found.drive_bays {
            if bay.installed.is_none()
                && self
                    .bays
                    .iter()
                    .any(|(addr, serial, _)| *addr == bay.element_address && serial.is_some())
            {
                bay.installed = prior
                    .drive_bays
                    .iter()
                    .find(|old| old.element_address == bay.element_address)
                    .and_then(|old| old.installed.clone());
            }
        }
    }
}

/// The library's medium changer plus its inventory snapshot.
///
/// This handle owns the changer transport and issues changer CDBs
/// (`MOVE MEDIUM`, `READ/INITIALIZE ELEMENT STATUS`, and
/// `PREVENT/ALLOW MEDIUM REMOVAL`). It also owns the shared audit and
/// dirty-state cell cloned into drive handles opened by the
/// [`LibraryHandle`] facade.
pub struct ChangerHandle {
    baseline: Arc<DriveBaseline>,
    motion_context: crate::motion::MotionContext,
    pending_motion: Vec<crate::motion::PendingMotion>,
    /// Snapshot of the library at the time of `open()`. Re-validated
    /// before this value is constructed; safe to read for operator
    /// display, allowlist comparisons, etc.
    library: Library,
    /// Open transport to the changer's `/dev/sgN`. Stored boxed so the
    /// handle type doesn't carry a transport type parameter; the cost
    /// is one dyn dispatch per CDB, which is dwarfed by the SG_IO
    /// kernel round-trip.
    transport: Arc<Mutex<Box<dyn SgTransport>>>,
    /// Shared audit hook + dirty state cloned into drive handles.
    /// This lifts the old borrowed `DriveHandle` shape while preserving
    /// one unified audit stream and dirty bit for library + drive ops.
    shared: Arc<Mutex<DriveShared>>,
    /// How MOVE MEDIUM waits out a transient not-ready changer. Disabled
    /// unless the owner enables it.
    ready_wait: changer_ready::ChangerReadyWait,
    /// Fullness of any medium transport element in the last `refresh` RES read.
    /// Set before `ops::reconcile`, including when a shape mismatch keeps the old snapshot.
    refresh_transport_full: bool,
}

/// A policy-gated, identity-revalidated facade for one library.
///
/// Hold this for the duration of a session against the library. The
/// internal [`SgTransport`] is the *same* transport identity
/// revalidation succeeded on, so subsequent CDBs cannot be sent to a
/// silently-swapped device. If a hot-plug event redirects `/dev/sgN`
/// mid-session, the next CDB through this handle will fail (and the
/// caller should re-discover).
pub struct LibraryHandle {
    baseline_fixed: AtomicBool,
    /// Pure-changer core: robot transport, inventory snapshot, audit,
    /// and dirty-state handling.
    changer: ChangerHandle,
    /// The transport factory the handle was constructed with. Reused
    /// by [`Self::open_drive`] to open the drive's own `/dev/sgN`
    /// without the caller having to re-supply a factory. Carries a
    /// `'static` bound (see [`TransportFactory`]) so the handle owns
    /// it outright.
    transport_factory: TransportFactory,
    /// Readiness-owned LOADs that [`Self::load_with_admission`] completed on a
    /// drive handle it then dropped, keyed by bay. The next drive handle opened
    /// for that bay takes them, so the readiness poll on it can close them.
    handed_off_motion: std::collections::HashMap<u16, Vec<crate::motion::PendingMotion>>,
}

/// Snapshot-dirty state shared between a library handle and its open
/// drive handles. Mutators are `pub(crate)` so the parent
/// `handle::mod` and the child `handle::tape_io` modules can flip
/// dirty state through [`DriveShared`]; external crates can only read
/// through [`LibraryHandle::is_dirty`] / [`LibraryHandle::dirty_cause`].
#[derive(Debug, Default)]
pub(crate) struct DirtyState {
    /// True when the snapshot is no longer guaranteed to reflect the
    /// physical library — set on partial-failure composed ops, on
    /// `refresh()` shape-mismatch outcomes, and on direct
    /// `DriveHandle::*` transport errors (Layer 3a + the
    /// completion-unknown path of Layer 2b's direct
    /// `DriveHandle::{load, unload}`). Cleared by a successful
    /// `refresh()` or `rescan()`.
    is_dirty: bool,
    /// Categorises *why* the snapshot is dirty so an operator-facing
    /// surface (the CLI's recovery hint, the daemon's audit replay)
    /// can pick the right wording without inferring from the error
    /// summary text. `Some(...)` iff `is_dirty` is `true`; the two
    /// are flipped together via [`Self::mark`] / [`Self::clear`].
    cause: Option<DirtyCause>,
}

impl DirtyState {
    /// Flip to dirty with a categorised cause. Pairs `is_dirty` and
    /// `cause` so they can't drift apart.
    pub(crate) fn mark(&mut self, cause: DirtyCause) {
        self.is_dirty = true;
        self.cause = Some(cause);
    }

    /// Clear the dirty state. Used by `refresh()` / `rescan()` on
    /// a successful reconcile.
    pub(crate) fn clear(&mut self) {
        self.is_dirty = false;
        self.cause = None;
    }

    /// Snapshot dirty flag.
    pub(crate) fn is_dirty(&self) -> bool {
        self.is_dirty
    }

    /// Categorised cause; `Some(_)` iff [`Self::is_dirty`] is true.
    pub(crate) fn cause(&self) -> Option<DirtyCause> {
        self.cause
    }
}

/// Mutable state shared between a library handle and every drive
/// handle opened from it. Locks are taken briefly for one audit-fire
/// or dirty-state update and must never be held across CDB execution.
#[derive(Default)]
pub(crate) struct DriveShared {
    pub(crate) audit_hook: Option<AuditHook>,
    motion_authority: Option<Arc<dyn crate::motion::MotionAuthority>>,
    pub(crate) dirty: DirtyState,
    inventory: Option<Library>,
    changer_transport: Option<Arc<Mutex<Box<dyn SgTransport>>>>,
}

pub(crate) fn lock_drive_shared(shared: &Arc<Mutex<DriveShared>>) -> MutexGuard<'_, DriveShared> {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Why a [`LibraryHandle`]'s snapshot is dirty. Returned by
/// [`LibraryHandle::dirty_cause`] so callers can pick a hint /
/// recovery message that matches what actually went wrong.
///
/// The three causes are operationally distinct:
/// - [`Self::PartialFailure`] — a *composed* operation had an
///   earlier CDB succeed and a later CDB fail (e.g. `load`'s MOVE
///   ok, drive LOAD fail). The cartridge moved; the snapshot patch
///   was applied; the next phase didn't run.
/// - [`Self::VendorSemantics`] — a single CDB *succeeded*, but the
///   post-state depends on vendor flavor (the IE-port case: HPE
///   parks visibly, Quadstor vaults). The snapshot's IE-full /
///   slot-full bits can't be trusted without re-reading.
/// - [`Self::CompletionUnknown`] — a state-changing CDB *failed*
///   with a completion-ambiguous transport error (driver timeout,
///   bus reset, host reset). The robot or drive may have actually
///   executed the operation even though we didn't get a clean
///   status back. Also covers `rescan`'s post-INIT failures and
///   `refresh`'s shape-mismatch outcomes: the snapshot is known
///   stale, just from a different mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyCause {
    /// Composed op: earlier CDB succeeded, later CDB failed.
    PartialFailure,
    /// Op succeeded but post-state diverges from the snapshot
    /// model (IE-port flavor; possibly other vendor-specific
    /// surfaces in the future).
    VendorSemantics,
    /// State-changing CDB failed with completion ambiguous, or a
    /// rescan/refresh observed structural divergence from the
    /// cached snapshot. Snapshot must be re-derived.
    CompletionUnknown,
}

impl std::fmt::Debug for ChangerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shared = lock_drive_shared(&self.shared);
        f.debug_struct("ChangerHandle")
            .field("library", &self.library)
            .field("transport", &"<dyn SgTransport>")
            .field(
                "audit_hook",
                &if shared.audit_hook.is_some() {
                    "Some(<FnMut>)"
                } else {
                    "None"
                },
            )
            .field("dirty", &shared.dirty)
            .finish()
    }
}

impl ChangerHandle {
    /// Install the shared runtime before admitting production motion.
    pub fn set_motion_authority(&mut self, authority: Arc<dyn crate::motion::MotionAuthority>) {
        lock_drive_shared(&self.shared).motion_authority = Some(authority);
    }
    /// Scope immutable context to this handle and restore it after the call.
    /// Other handles sharing the changer cannot change this dispatch's parent.
    pub fn with_motion_context<T>(
        &mut self,
        context: crate::motion::MotionContext,
        run: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = std::mem::replace(&mut self.motion_context, context);
        let result = run(self);
        self.motion_context = previous;
        result
    }
    /// Transfer this handle's successful commands to their confirmation owner.
    pub fn take_pending_motion(&mut self) -> Vec<crate::motion::PendingMotion> {
        std::mem::take(&mut self.pending_motion)
    }

    /// Adopt element observations made by a drive handle sharing this changer.
    fn adopt_observed_inventory(&mut self) {
        if let Some(library) = &lock_drive_shared(&self.shared).inventory {
            self.library = library.clone();
        }
    }

    /// Check drive identities, occupancy and volume tags before motion.
    pub fn check_elements(&mut self, addresses: &[u16]) -> Result<(), MoveError> {
        self.observe_elements(addresses, true, None)
    }

    fn observe_elements(
        &mut self,
        addresses: &[u16],
        check_identity: bool,
        unload: Option<AuditOp>,
    ) -> Result<(), MoveError> {
        let result = check_shared_elements(
            &self.shared,
            &self.baseline,
            addresses,
            check_identity,
            unload,
        );
        self.adopt_observed_inventory();
        result
    }

    /// Read-only access to the snapshot the handle was opened against.
    pub fn library(&self) -> &Library {
        &self.library
    }

    /// Install an audit hook. Replaces any previous hook. The hook
    /// fires per state-changing CDB — see [`AuditEvent`] for the
    /// contract.
    pub fn set_audit_hook<F>(&mut self, hook: F)
    where
        F: FnMut(&AuditEvent<'_>) + Send + 'static,
    {
        lock_drive_shared(&self.shared).audit_hook = Some(Box::new(hook));
    }

    /// True iff the cached snapshot is no longer guaranteed to
    /// reflect the physical library. Set by composed-op partial
    /// failures (Layer 2b §5.1) and by `refresh()` shape-mismatch
    /// outcomes (§5.3). Cleared by a successful [`Self::refresh`].
    /// Callers that need a guaranteed-fresh view should `refresh()`
    /// before reading [`Self::library`].
    pub fn is_dirty(&self) -> bool {
        lock_drive_shared(&self.shared).dirty.is_dirty()
    }

    /// Why the snapshot is currently dirty, if it is. `Some(_)`
    /// exactly when [`Self::is_dirty`] is `true`. Lets a CLI / audit
    /// consumer pick the right operator-facing wording (partial
    /// failure vs vendor-semantic divergence vs completion unknown)
    /// instead of inferring from error summary strings.
    pub fn dirty_cause(&self) -> Option<DirtyCause> {
        lock_drive_shared(&self.shared).dirty.cause()
    }

    /// Internal: flip the snapshot to dirty with a categorised
    /// cause. Delegates to [`DirtyState::mark`].
    fn mark_dirty(&mut self, cause: DirtyCause) {
        lock_drive_shared(&self.shared).dirty.mark(cause);
    }

    /// Internal: clear the snapshot-dirty state. Used by
    /// [`Self::refresh`] / [`Self::rescan`] on a successful
    /// reconcile.
    fn clear_dirty(&mut self) {
        lock_drive_shared(&self.shared).dirty.clear();
    }

    /// Re-read the library's element state by reissuing RES against
    /// the open transport, then reconcile against the prior snapshot.
    ///
    /// On normal completion the handle's `library` is replaced with
    /// the reconciled value and `is_dirty()` is cleared. On a
    /// **shape mismatch** (drive_count / slot_count / ie_count
    /// differs from the prior snapshot) `refresh` follows the §5.3
    /// contract: the snapshot is *not* replaced, `is_dirty` is set
    /// to `true`, and `Ok(())` is returned. The daemon polls
    /// `is_dirty()` to decide whether to escalate (run a full
    /// `discover()`). Use `rescan()` instead when a shape mismatch
    /// should be a hard error.
    ///
    /// Read-only at the CDB level: refresh does **not** fire
    /// `Started` / `Finished` events for its RES (only state-changing
    /// CDBs do, per §6 property 7). It *does* fire
    /// [`AuditEvent::Warning`] events for reconciliation observations
    /// — drive replaced / appeared / vanished, and (on the §5.3 soft
    /// shape-mismatch path)
    /// [`crate::error::RescanWarning::ShapeMismatch`]. So the audit
    /// hook is still the channel through which an operator learns
    /// "something about this library changed" — whether the change
    /// was surfaced by a state-changing op or by a routine refresh.
    ///
    /// Bubbles `ScsiError` if the RES CDB itself fails.
    pub fn refresh(&mut self) -> Result<(), ScsiError> {
        let new_es = crate::discovery::issue_res(
            self.transport
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut(),
            /* element_type */ 0,
            /* dvcid */ true,
            /* curdata */ true,
        )?;
        self.refresh_transport_full = new_es
            .by_type(remanence_scsi::ElementType::MediumTransport)
            .any(|element| element.full);
        match ops::reconcile(&self.library, new_es.clone()) {
            Ok((mut new_lib, warnings)) => {
                self.baseline.observe(&new_es);
                let prior = lock_drive_shared(&self.shared)
                    .inventory
                    .clone()
                    .unwrap_or_else(|| self.library.clone());
                self.baseline.retain_missing(&prior, &mut new_lib);
                self.library = new_lib;
                lock_drive_shared(&self.shared).inventory = Some(self.library.clone());
                self.clear_dirty();
                // Per §5.2: reconciliation warnings flow to the audit
                // log. Even though refresh() itself is read-only and
                // doesn't fire Started/Finished, per-bay changes
                // (drive replaced/appeared/vanished) are
                // operator-visible events.
                fire_warnings(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &self.library.serial,
                    AuditOp::Rescan,
                    &warnings,
                );
                Ok(())
            }
            Err(mismatch) => {
                // §5.3: shape mismatch in refresh is NOT a hard
                // error. Mark the snapshot dirty AND fire an audit
                // Warning event so the operator can see the
                // structural change in the same log stream as bay-
                // level reconcile observations. The daemon decides
                // whether to escalate (re-discover) based on
                // is_dirty() + the audit-log event.
                self.mark_dirty(DirtyCause::CompletionUnknown);
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Warning {
                        subject: crate::AuditSubject::Library(&self.library.serial),
                        operation: AuditOp::Rescan,
                        warning: crate::error::RescanWarning::ShapeMismatch { summary: mismatch },
                        at: SystemTime::now(),
                    },
                );
                Ok(())
            }
        }
    }

    /// Re-read and resolve this library's unowned motion, refusing stale or moving inventory.
    /// Returns whether a changer read was performed; failed reads record no reconciliation.
    pub fn reconcile_unowned_motion(&mut self) -> Result<bool, String> {
        let authority = lock_drive_shared(&self.shared).motion_authority.clone();
        let Some(authority) = authority else {
            return Ok(false);
        };
        if !authority.unowned_motion_unresolved(&self.library.serial) {
            return Ok(false);
        }
        self.refresh().map_err(|error| error.to_string())?;
        if self.is_dirty() {
            return Err("motion reconciliation requires a fresh matching inventory".into());
        }
        if self.refresh_transport_full {
            return Err("motion reconciliation requires an empty robot hand".into());
        }
        authority
            .reconcile_inventory(&self.library)
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Issue INITIALIZE ELEMENT STATUS, then re-read the element
    /// state and reconcile it against the prior snapshot.
    ///
    /// Unlike [`Self::refresh`], `rescan` returns
    /// [`RescanError::SnapshotMismatch`] when the post-init element
    /// shape (counts or address sets) differs from the prior
    /// snapshot — the design treats a structural change observed via
    /// an *explicit* operator-requested rescan as a hard error
    /// rather than a soft "is_dirty" signal. The caller should
    /// re-run `discover()` from scratch.
    ///
    /// **Audit:** fires `Started` before the INIT CDB and `Finished`
    /// after. Outcome variants:
    /// - INIT succeeded + reconcile clean → `Success`.
    /// - INIT succeeded + shape mismatch → `Other { summary }` with
    ///   the mismatch description; the function returns
    ///   `SnapshotMismatch`.
    /// - INIT failed (or the post-init RES failed) → `ScsiError`.
    ///
    /// The post-init RES is read-only and is *not* separately
    /// audited; the `Finished` event covers the whole rescan
    /// operation.
    pub fn rescan(&mut self) -> Result<(), RescanError> {
        let op = AuditOp::Rescan;
        let cdb = init_cdb::build_cdb();

        fire_audit(
            &mut lock_drive_shared(&self.shared).audit_hook,
            &AuditEvent::Started {
                subject: crate::AuditSubject::Library(&self.library.serial),
                operation: op,
                cdb: &cdb,
                at: SystemTime::now(),
            },
        );

        let started = Instant::now();
        // INIT walks the whole library — minutes on big chassis.

        let result = {
            let mut transport = self.transport.lock().unwrap_or_else(|e| e.into_inner());
            transport.set_timeout_for(TimeoutClass::InitElementStatus);
            transport.execute_none(&cdb)
        };
        if let Err(e) = result {
            // INIT failure with ambiguous completion: the changer
            // may have partially re-derived its element-state cache
            // before we lost the connection. Mark dirty so callers
            // don't trust the snapshot until they've rescanned
            // successfully (or re-`discover()`d).
            let dirty = completion_unknown(&crate::outcome::CompletionEvidence::from_scsi(&e), &e);
            if dirty {
                self.mark_dirty(DirtyCause::CompletionUnknown);
            }
            let outcome = scsi_outcome(&e, dirty);
            fire_audit(
                &mut lock_drive_shared(&self.shared).audit_hook,
                &AuditEvent::Finished {
                    subject: crate::AuditSubject::Library(&self.library.serial),
                    operation: op,
                    outcome,
                    at: SystemTime::now(),
                },
            );
            return Err(RescanError::ScsiError(e));
        }

        // Post-init RES (read-only — not separately audited).
        // **The INIT has already re-derived the changer's element
        // state**, so the cached snapshot is definitively stale from
        // this point on. Any error path from here sets is_dirty=true.
        // (`issue_res` sets `TimeoutClass::ReadElementStatus` on the
        // transport for us — its window covers both the probe and
        // the full read.)
        let result = crate::discovery::issue_res(
            self.transport
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut(),
            /* element_type */ 0,
            /* dvcid */ true,
            /* curdata */ true,
        );
        let new_es = match result {
            Ok(es) => es,
            Err(e) => {
                self.mark_dirty(DirtyCause::CompletionUnknown);
                let outcome = scsi_outcome(&e, /* dirty */ true);
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Finished {
                        subject: crate::AuditSubject::Library(&self.library.serial),
                        operation: op,
                        outcome,
                        at: SystemTime::now(),
                    },
                );
                return Err(RescanError::ScsiError(e));
            }
        };

        match ops::reconcile(&self.library, new_es.clone()) {
            Ok((mut new_lib, warnings)) => {
                self.baseline.observe(&new_es);
                let prior = lock_drive_shared(&self.shared)
                    .inventory
                    .clone()
                    .unwrap_or_else(|| self.library.clone());
                self.baseline.retain_missing(&prior, &mut new_lib);
                let duration = started.elapsed();
                self.library = new_lib;
                lock_drive_shared(&self.shared).inventory = Some(self.library.clone());
                self.clear_dirty();
                // Fire one Warning event per reconciliation
                // observation, before the Finished event closes out
                // the operation. Per §5.2 these reach the audit log
                // so an operator can see a hot-swapped drive even
                // when the rescan itself succeeded.
                fire_warnings(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &self.library.serial,
                    op,
                    &warnings,
                );
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Finished {
                        subject: crate::AuditSubject::Library(&self.library.serial),
                        operation: op,
                        outcome: AuditOutcome::Success {
                            duration,
                            snapshot_patched: true,
                            dirty: false,
                        },
                        at: SystemTime::now(),
                    },
                );
                Ok(())
            }
            Err(mismatch) => {
                // The INIT succeeded but the post-init shape doesn't
                // match what we knew. The changer's element state has
                // already been re-derived, so the snapshot is stale —
                // set is_dirty=true alongside returning the hard
                // error. AuditOutcome::Other captures the semantic
                // outcome without conflating with a SCSI-level
                // failure.
                self.mark_dirty(DirtyCause::CompletionUnknown);
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Finished {
                        subject: crate::AuditSubject::Library(&self.library.serial),
                        operation: op,
                        outcome: AuditOutcome::Other {
                            summary: format!("shape mismatch: {mismatch}"),
                        },
                        at: SystemTime::now(),
                    },
                );
                Err(RescanError::SnapshotMismatch(mismatch))
            }
        }
    }

    /// Read element status with volume tags for both endpoints, then move.
    /// Occupancy or barcode changes update inventory and return a typed refusal
    /// before motion. Failed commands refresh inventory. A transient not-ready
    /// failure (an open magazine or door) is waited out and retried only when
    /// [`Self::set_ready_wait`] enables it, and only after the refreshed
    /// endpoints match the inventory from before the attempt; see
    /// [`changer_ready`]. Transport failures retain the completion-unknown
    /// dirty marker and are never retried.
    pub fn move_medium(
        &mut self,
        src: u16,
        dst: u16,
        policy: &dyn AccessPolicy,
    ) -> Result<(), MoveError> {
        self.move_medium_as(src, dst, policy, AuditOp::Move { src, dst })
    }

    /// Internal: same as [`Self::move_medium`] but lets callers tag
    /// the audit events with a composed-op context (e.g.
    /// `AuditOp::Load { slot, bay }`). The CDB itself is always
    /// MOVE MEDIUM; the `op` parameter only changes the
    /// `operation` field on `Started` / `Refused` / `Finished`
    /// events. Used by [`LibraryHandle::load`] /
    /// [`LibraryHandle::unload`] / [`Self::export`] / [`Self::import`]
    /// so the audit log can filter by operator-level intent rather
    /// than always seeing `Move` for every changer CDB.
    pub(crate) fn move_medium_as(
        &mut self,
        src: u16,
        dst: u16,
        policy: &dyn AccessPolicy,
        op: AuditOp,
    ) -> Result<(), MoveError> {
        self.move_medium_as_with_admission(src, dst, policy, op, &mut || Ok(()))
    }

    /// Admit MOVE after inventory, readiness, audit and transport-lock waits.
    /// The caller retains ownership through any composed LOAD or return MOVE.
    pub fn move_medium_with_admission(
        &mut self,
        src: u16,
        dst: u16,
        policy: &dyn AccessPolicy,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), MoveError> {
        self.move_medium_as_with_admission(src, dst, policy, AuditOp::Move { src, dst }, admit)
    }

    fn move_medium_as_with_admission(
        &mut self,
        src: u16,
        dst: u16,
        policy: &dyn AccessPolicy,
        op: AuditOp,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), MoveError> {
        // Snapshot-level preflight.
        let mut planned = ops::plan_move(&self.library, src, dst);
        let unresolved = matches!(
            &planned,
            Err(MoveError {
                kind: crate::MoveErrorKind::DriveBayUnresolved { .. },
                ..
            })
        );
        if unresolved {
            match self.check_elements(&[src, dst]) {
                Ok(()) => planned = ops::plan_move(&self.library, src, dst),
                Err(error) if matches!(error.kind, crate::MoveErrorKind::ScsiError(_)) => {}
                Err(error) => planned = Err(error),
            }
        }
        let plan = match planned {
            Ok(p) => p,
            Err(e) => {
                fire_refused(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &self.library.serial,
                    op,
                    &e,
                );
                return Err(e);
            }
        };

        // Derived-identity policy gate. Defense-in-depth on top of the
        // open-time check: refresh/rescan may have introduced a new
        // derived bay since open. `plan.derived_drive_bay` returns the
        // *bay's* element address, so the error correctly names the
        // bay regardless of whether it was the source or destination.
        if let Some((bay_addr, installed)) = plan.derived_drive_bay(&self.library) {
            if !policy.allows_derived_drive_identity(&self.library.serial) {
                let e = crate::MoveError::new(crate::MoveErrorKind::DerivedDriveBay {
                    addr: bay_addr,
                    serial: installed.serial.clone(),
                });
                fire_refused(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &self.library.serial,
                    op,
                    &e,
                );
                return Err(e);
            }
        }

        // The unresolved branch already observed and replanned before policy.
        let mut plan = if unresolved {
            plan
        } else {
            self.check_elements(&[src, dst]).inspect_err(|error| {
                fire_refused(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &self.library.serial,
                    op,
                    error,
                );
            })?;
            ops::plan_move(&self.library, src, dst)?
        };
        // A transient not-ready failure may be waited out and retried; see
        // `changer_ready`. The deadline runs from the first wait. A retry
        // requires both endpoints to match this pre-move observation, whatever
        // other handles sharing the inventory have seen meanwhile.
        let observed = [
            element_state(&self.library, src)?,
            element_state(&self.library, dst)?,
        ];
        // An unlabelled source cannot be told apart from another unlabelled
        // cartridge swapped in during the wait, so it is never retried.
        let source_known = observed[0].1.is_some();
        // Waits spent so far; it bounds the waits and, once non-zero, the
        // MOVE that follows counts as a retry.
        let mut retries = 0u32;
        let mut first_failure: Option<Instant> = None;
        // Set once a wait ends without readiness: no second wait follows.
        let mut wait_spent = false;
        if source_known && self.ready_wait.is_enabled() {
            if let Some(condition) = self.endpoint_unavailable(src, dst) {
                // Element status already shows the move bound to fail; wait
                // before issuing it rather than after.
                let first = *first_failure.get_or_insert_with(Instant::now);
                match self.wait_for_ready(src, dst, condition, first, retries) {
                    WaitOutcome::Ready => {
                        plan = self.recheck_after_wait(src, dst, op, &observed)?;
                        retries += 1;
                    }
                    // Nothing was waited; issue exactly as without the wait.
                    WaitOutcome::GaveUp(GaveUp::StoppedOnEntry) => wait_spent = true,
                    // Time has passed: the move would be bound to fail, so
                    // refresh and refuse without sending it.
                    WaitOutcome::GaveUp(GaveUp::Stopped | GaveUp::Deadline) => {
                        let refresh = self.check_elements(&[src, dst]);
                        let error = match refresh {
                            Err(error) => error,
                            Ok(()) => crate::MoveError::new(crate::MoveErrorKind::NotReady {
                                src,
                                dst,
                                detail: self
                                    .endpoint_unavailable(src, dst)
                                    .unwrap_or(condition)
                                    .to_string(),
                            }),
                        };
                        fire_refused(
                            &mut lock_drive_shared(&self.shared).audit_hook,
                            &self.library.serial,
                            op,
                            &error,
                        );
                        return Err(error);
                    }
                    // The changer answered with something waiting does not
                    // clear; re-read and compare before the one MOVE that
                    // follows, which fails or succeeds as without the wait.
                    WaitOutcome::GaveUp(GaveUp::Unavailable) => {
                        plan = self.recheck_after_wait(src, dst, op, &observed)?;
                        wait_spent = true;
                    }
                }
            }
        }
        loop {
            match self.issue_planned_move(src, dst, &plan, op, admit) {
                Ok(()) => return Ok(()),
                Err(e) if matches!(&e.kind, crate::MoveErrorKind::ScsiError(_)) => {
                    let transient = if wait_spent {
                        None
                    } else {
                        self.transient_move_failure(&e, retries)
                    };
                    if let Some(condition) = transient {
                        if !source_known {
                            tracing::warn!(
                                library_serial = %self.library.serial,
                                src = format_args!("0x{src:04x}"),
                                %condition,
                                "library not ready but the source volume tag is unknown; MOVE MEDIUM is not retried",
                            );
                        } else {
                            let first = *first_failure.get_or_insert_with(Instant::now);
                            if let WaitOutcome::Ready =
                                self.wait_for_ready(src, dst, condition, first, retries)
                            {
                                plan = self.recheck_after_wait(src, dst, op, &observed)?;
                                retries += 1;
                                // A stop signal set during the re-check still
                                // prevents the retry.
                                match self.ready_wait.stop_reason() {
                                    None => {
                                        tracing::warn!(
                                            library_serial = %self.library.serial,
                                            src = format_args!("0x{src:04x}"),
                                            dst = format_args!("0x{dst:04x}"),
                                            retry = retries,
                                            max_retries = self.ready_wait.max_retries,
                                            "library {} ready; source and destination unchanged; retrying MOVE MEDIUM 0x{src:04x} -> 0x{dst:04x}",
                                            self.library.serial,
                                        );
                                        continue;
                                    }
                                    Some(reason) => tracing::warn!(
                                        library_serial = %self.library.serial,
                                        "library {} ready but the wait is stopped ({reason}); MOVE MEDIUM 0x{src:04x} -> 0x{dst:04x} is not retried",
                                        self.library.serial,
                                    ),
                                }
                            }
                            // Otherwise falls through to the failure below.
                        }
                    }
                    // Refresh after every failed move, including destination-full and
                    // not-ready sense. No automatic retry uses the old inventory.
                    // This command already failed. Preserve its evidence and
                    // the existing occupancy and sense precedence.
                    let refresh = self.observe_elements(&[src, dst], false, None);
                    if let Some(sense) = e.completion_evidence().decoded.filter(|_| {
                        matches!(
                            &e.kind,
                            crate::MoveErrorKind::ScsiError(ScsiError::CheckCondition { .. })
                        )
                    }) {
                        if sense.key == 0x05 && sense.asc == 0x3b {
                            let kind = match sense.ascq {
                                0x0d => Some(crate::MoveErrorKind::DestinationFull { addr: dst }),
                                0x0e => Some(crate::MoveErrorKind::SourceEmpty { addr: src }),
                                _ => None,
                            };
                            if let Some(kind) = kind {
                                return Err(e.with_kind(kind));
                            }
                        }
                    }
                    refresh?;
                    return Err(e);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// After a readiness wait: the existing element check, then a comparison
    /// with the pre-move observation, then a fresh plan. Any difference
    /// refuses with an audited `Refused` event and no retry.
    fn recheck_after_wait(
        &mut self,
        src: u16,
        dst: u16,
        op: AuditOp,
        observed: &[(bool, Option<String>); 2],
    ) -> Result<ops::MovePlan, MoveError> {
        let refuse = |handle: &mut Self, error: MoveError| {
            tracing::warn!(
                library_serial = %handle.library.serial,
                src = format_args!("0x{src:04x}"),
                dst = format_args!("0x{dst:04x}"),
                %error,
                "library inventory changes while the changer is not ready; MOVE MEDIUM is not retried",
            );
            fire_refused(
                &mut lock_drive_shared(&handle.shared).audit_hook,
                &handle.library.serial,
                op,
                &error,
            );
            error
        };
        if let Err(error) = self.check_elements(&[src, dst]) {
            return Err(refuse(self, error));
        }
        for (addr, expected) in [src, dst].into_iter().zip(observed) {
            let found = element_state(&self.library, addr)?;
            if &found != expected {
                let error = crate::MoveError::new(crate::MoveErrorKind::InventoryChanged {
                    addr,
                    expected: format!("{expected:?}"),
                    found: format!("{found:?}"),
                });
                return Err(refuse(self, error));
            }
        }
        ops::plan_move(&self.library, src, dst).map_err(|error| refuse(self, error))
    }

    /// Issue one planned MOVE MEDIUM with its Started and Finished audit
    /// events. Success patches the snapshot; failure only marks it dirty when
    /// completion is unknown. The caller owns refresh and retry.
    fn issue_planned_move(
        &mut self,
        src: u16,
        dst: u16,
        plan: &ops::MovePlan,
        op: AuditOp,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), MoveError> {
        // Build CDB + Started event.
        let cdb = move_medium_cdb::build_cdb(
            self.library.layout.robot_address,
            src,
            dst,
            /* invert */ false,
        );
        fire_audit(
            &mut lock_drive_shared(&self.shared).audit_hook,
            &AuditEvent::Started {
                subject: crate::AuditSubject::Library(&self.library.serial),
                operation: op,
                cdb: &cdb,
                at: SystemTime::now(),
            },
        );

        // Execute. MOVE on a real chassis can take 8–20 s; allow
        // the long window so a healthy operation doesn't get torn
        // down by the SG_IO timeout (which would then look like an
        // unknown-completion transport failure to us).

        let command = crate::motion::MotionCommand::Move {
            library_serial: self.library.serial.clone(),
            source: src,
            destination: dst,
        };
        let authority = lock_drive_shared(&self.shared).motion_authority.clone();
        let context = self.motion_context.clone();
        let mut ticket = None;
        let started = Instant::now();
        let result = {
            let mut transport = self.transport.lock().unwrap_or_else(|e| e.into_inner());
            transport.set_timeout_for(TimeoutClass::Move);
            if let Err(message) = admit() {
                drop(transport);
                let error = MoveError::new(crate::MoveErrorKind::Admission(message));
                fire_refused(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &self.library.serial,
                    op,
                    &error,
                );
                return Err(error);
            }
            if let Some(authority) = &authority {
                authority.ensure_motion_allowed().map_err(|error| {
                    MoveError::new(crate::MoveErrorKind::MotionAuthority(error))
                })?;
                ticket = Some(authority.intent(&command, &context).map_err(|error| {
                    MoveError::new(crate::MoveErrorKind::MotionAuthority(error))
                })?);
            }
            transport.execute_none(&cdb)
        };
        let classified = crate::outcome::finish_control(
            crate::outcome::CommandClass::Move,
            crate::outcome::OperationContext {
                phase: crate::outcome::Phase::Motion,
                partition: crate::outcome::PartitionIdentity::Changer(
                    self.library.serial.as_bytes().to_vec(),
                ),
                ..Default::default()
            },
            cdb[0],
            result.as_ref().err(),
        );
        if let (Some(authority), Some(ticket)) = (&authority, ticket) {
            if result.is_err() {
                authority
                    .failed(ticket, &classified.evidence)
                    .map_err(|error| {
                        MoveError::new(crate::MoveErrorKind::MotionAuthority(error))
                    })?;
            } else {
                self.pending_motion.push(crate::motion::PendingMotion {
                    command,
                    context,
                    ticket,
                    evidence: classified.evidence.clone(),
                });
            }
        }
        match result {
            Ok(()) => {
                let duration = started.elapsed();
                ops::apply_planned_move(&mut self.library, plan);
                lock_drive_shared(&self.shared).inventory = Some(self.library.clone());
                // IE-port endpoints make the patch vendor-specific:
                // HPE physical libraries park the cartridge in the IE
                // port (snapshot is correct), Quadstor's VTL vaults
                // the cartridge immediately (IE port returns to
                // empty). The MOVE MEDIUM CDB succeeded either way,
                // but the snapshot patch may not reflect reality.
                // Mark the snapshot dirty so callers refresh before
                // trusting the IE/slot state on those sides.
                let touches_ie = self
                    .library
                    .ie_ports
                    .iter()
                    .any(|p| p.element_address == src || p.element_address == dst);
                if touches_ie {
                    self.mark_dirty(DirtyCause::VendorSemantics);
                }
                if let (Some(authority), Some(ticket)) = (&authority, ticket) {
                    // A patched cache is not confirmation. Read physical elements
                    // after the command, then persist observation before Done.
                    if let Err(observation_error) = self.refresh() {
                        let pending = self
                            .pending_motion
                            .iter()
                            .find(|pending| pending.ticket == ticket)
                            .expect("unconfirmed command retains its source");
                        let failure = match authority.unconfirmed(pending) {
                            Ok(()) => {
                                self.pending_motion
                                    .retain(|pending| pending.ticket != ticket);
                                crate::motion::MotionAuthorityError {
                                    message: format!("MOVE completed but physical confirmation failed: {observation_error}"),
                                    kind: crate::motion::MotionAuthorityFailure::EvidenceFailure,
                                }
                            }
                            Err(error) => error,
                        };
                        let mut error =
                            MoveError::pending(crate::MoveErrorKind::MotionAuthority(failure));
                        error.set_outcome(classified.clone());
                        return Err(error);
                    }
                    let pending = self
                        .pending_motion
                        .iter()
                        .find(|pending| pending.ticket == ticket)
                        .expect("successful motion retains its confirmation owner");
                    authority
                        .confirm_inventory(pending, &self.library)
                        .map_err(|error| {
                            MoveError::new(crate::MoveErrorKind::MotionAuthority(error))
                        })?;
                    self.pending_motion
                        .retain(|pending| pending.ticket != ticket);
                }
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Finished {
                        subject: crate::AuditSubject::Library(&self.library.serial),
                        operation: op,
                        outcome: AuditOutcome::Success {
                            duration,
                            snapshot_patched: true,
                            dirty: touches_ie,
                        },
                        at: SystemTime::now(),
                    },
                );
                Ok(())
            }
            Err(e) => {
                // Transport-level failure on a state-changing CDB
                // means we don't know whether the cartridge moved.
                // The kernel may have given up waiting (driver
                // timeout) while the robot is still in motion;
                // a bus reset would have the same shape. Mark the
                // snapshot dirty so the caller refreshes before
                // trusting any address near `src` or `dst`.
                let dirty = completion_unknown(&classified.evidence, &e);
                if dirty {
                    self.mark_dirty(DirtyCause::CompletionUnknown);
                }
                let outcome = scsi_outcome(&e, dirty);
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Finished {
                        subject: crate::AuditSubject::Library(&self.library.serial),
                        operation: op,
                        outcome,
                        at: SystemTime::now(),
                    },
                );
                let mut error = crate::MoveError::pending(crate::MoveErrorKind::ScsiError(e));
                error.set_outcome(classified);
                Err(error)
            }
        }
    }
}

impl std::fmt::Debug for LibraryHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibraryHandle")
            .field("changer", &self.changer)
            .field("transport_factory", &"<transport factory>")
            .finish()
    }
}

/// Abandon only readiness LOADs, preserving parked work when its outcome cannot be recorded.
fn abandon_readiness_motion(
    parked: &mut Vec<crate::motion::PendingMotion>,
    authority: &dyn crate::motion::MotionAuthority,
) -> Result<(), crate::motion::MotionAuthorityError> {
    let pending: Vec<_> = parked
        .iter()
        .filter(|pending| {
            pending.context.load_confirmation == crate::motion::LoadConfirmation::Readiness
                && matches!(pending.command, crate::motion::MotionCommand::Load(_))
        })
        .cloned()
        .collect();
    for pending in pending {
        match authority.unconfirmed(&pending) {
            Ok(()) => (),
            Err(error) if error.kind == crate::motion::MotionAuthorityFailure::SemanticRefusal => {}
            Err(error) => return Err(error),
        }
        parked.retain(|candidate| candidate.ticket != pending.ticket);
    }
    Ok(())
}

impl LibraryHandle {
    /// Pin discovery from this daemon start on a fresh handle opened from
    /// a possibly newer inventory. Call once before using the handle.
    pub fn with_drive_baseline(mut self, baseline: Arc<DriveBaseline>) -> Result<Self, String> {
        if *self.baseline_fixed.get_mut() {
            return Err("drive baseline already installed or handle in use".into());
        }
        let current = &self.changer.baseline;
        if baseline.library_serial != current.library_serial {
            return Err("drive baseline belongs to a different library".into());
        }
        let addresses = |snapshot: &DriveBaseline| {
            snapshot
                .bays
                .iter()
                .map(|(addr, ..)| *addr)
                .collect::<std::collections::BTreeSet<_>>()
        };
        if addresses(&baseline) != addresses(current) {
            return Err("drive baseline bay addresses differ from inventory".into());
        }
        self.changer.baseline = baseline;
        *self.baseline_fixed.get_mut() = true;
        Ok(self)
    }

    /// Observe the complete changer after restart before permitting new motion.
    /// Resolving this scope never dispatches MOVE/LOAD/UNLOAD or an old outcome.
    pub fn reconcile_startup_motion(&mut self) -> Result<(), String> {
        self.changer_mut().reconcile_unowned_motion().map(|_| ())
    }

    /// Record Unknown for readiness LOADs handed off by a dropped drive handle in this bay.
    /// A storage or evidence failure retains that LOAD and every remaining parked LOAD.
    pub fn abandon_handed_off_loads(
        &mut self,
        bay: u16,
    ) -> Result<(), crate::motion::MotionAuthorityError> {
        let Some(authority) = lock_drive_shared(&self.changer().shared)
            .motion_authority
            .clone()
        else {
            return Ok(());
        };
        if let Some(pending) = self.handed_off_motion.get_mut(&bay) {
            abandon_readiness_motion(pending, authority.as_ref())?;
            if pending.is_empty() {
                self.handed_off_motion.remove(&bay);
            }
        }
        Ok(())
    }
    /// Install shared typed authority on the changer and all opened drive peers.
    pub fn set_motion_authority(&mut self, authority: Arc<dyn crate::motion::MotionAuthority>) {
        self.changer_mut().set_motion_authority(authority);
    }
    /// Identify the runtime already installed by this process owner.
    pub fn motion_authority_identity(&self) -> Option<crate::motion::MotionAuthorityIdentity> {
        lock_drive_shared(&self.changer().shared)
            .motion_authority
            .as_ref()
            .and_then(|a| a.identity())
    }
    /// Whether the process owner has installed typed motion authority.
    pub fn has_motion_authority(&self) -> bool {
        lock_drive_shared(&self.changer().shared)
            .motion_authority
            .is_some()
    }

    /// Scope one composer's immutable motion context, including newly opened drives.
    pub fn with_motion_context<T>(
        &mut self,
        context: crate::motion::MotionContext,
        run: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = std::mem::replace(&mut self.changer_mut().motion_context, context);
        let result = run(self);
        self.changer.motion_context = previous;
        result
    }

    /// Borrow the pure-changer core behind this facade.
    pub fn changer(&self) -> &ChangerHandle {
        &self.changer
    }

    /// Mutably borrow the pure-changer core behind this facade.
    pub fn changer_mut(&mut self) -> &mut ChangerHandle {
        *self.baseline_fixed.get_mut() = true;
        &mut self.changer
    }

    /// Consume the facade and return the pure-changer core.
    pub fn into_changer(self) -> ChangerHandle {
        self.changer
    }

    /// Read-only access to the snapshot the handle was opened against.
    pub fn library(&self) -> &Library {
        self.changer().library()
    }

    /// Install an audit hook. Replaces any previous hook.
    pub fn set_audit_hook<F>(&mut self, hook: F)
    where
        F: FnMut(&AuditEvent<'_>) + Send + 'static,
    {
        self.changer_mut().set_audit_hook(hook);
    }

    /// True iff the cached snapshot is no longer guaranteed to
    /// reflect the physical library.
    pub fn is_dirty(&self) -> bool {
        self.changer().is_dirty()
    }

    /// Why the snapshot is currently dirty, if it is.
    pub fn dirty_cause(&self) -> Option<DirtyCause> {
        self.changer().dirty_cause()
    }

    /// Re-read the library's element state and reconcile the cached
    /// snapshot.
    pub fn refresh(&mut self) -> Result<(), ScsiError> {
        self.changer_mut().refresh()
    }

    /// Initialize element status, then re-read and reconcile the
    /// cached snapshot.
    pub fn rescan(&mut self) -> Result<(), RescanError> {
        self.changer_mut().rescan()
    }

    /// Issue a MOVE MEDIUM CDB to the changer.
    pub fn move_medium(
        &mut self,
        src: u16,
        dst: u16,
        policy: &dyn AccessPolicy,
    ) -> Result<(), MoveError> {
        self.changer_mut().move_medium(src, dst, policy)
    }

    /// Replace how every changer move of this handle, including the moves of
    /// composed load, unload, export and import, waits out a transient
    /// not-ready changer.
    pub fn set_changer_ready_wait(&mut self, wait: changer_ready::ChangerReadyWait) {
        self.changer_mut().set_ready_wait(wait);
    }

    /// Move from `slot` to the first available IE port.
    pub fn export(&mut self, slot: u16, policy: &dyn AccessPolicy) -> Result<(), MoveError> {
        self.changer_mut().export(slot, policy)
    }

    /// Move from the first occupied IE port to `slot`.
    pub fn import(&mut self, slot: u16, policy: &dyn AccessPolicy) -> Result<(), MoveError> {
        self.changer_mut().import(slot, policy)
    }

    /// Issue PREVENT MEDIUM REMOVAL and return a guard that releases it.
    pub fn lock_removal(&mut self) -> Result<RemovalLockGuard<'_>, ScsiError> {
        self.changer_mut().lock_removal()
    }

    /// Issue ALLOW MEDIUM REMOVAL.
    pub fn allow_removal(&mut self) -> Result<(), ScsiError> {
        self.changer_mut().allow_removal()
    }

    /// Open a drive handle for the bay at `bay_address`. Runs the
    /// same four-stage gate as [`Library::open`], adapted for drives:
    ///
    /// 1. **Library allowlist check.** Refuse with
    ///    [`OpenError::NotAllowed`] if `policy.allows(library_serial)`
    ///    is false. Defense-in-depth on top of `Library::open`'s
    ///    open-time check — the caller may pass a *stricter* policy
    ///    to a long-lived handle (or a policy reload may have removed
    ///    the library from the allowlist mid-session).
    /// 2. **Bay-resolution checks** against the snapshot
    ///    ([`OpenError::BayNotFound`] / [`OpenError::BayUnresolved`] /
    ///    [`OpenError::BayMissingDevice`]).
    /// 3. **Derived-identity policy gate** — if the bay's
    ///    `identity_source` is `Derived`, the policy must opt the
    ///    library in via `allows_derived_drive_identity`.
    /// 4. **Drive transport open + identity revalidation** — open the
    ///    bay's recorded `installed.sg_path` (read/write, via the
    ///    library's stored transport factory) and confirm standard
    ///    INQUIRY shows `SequentialAccess` AND VPD 0x80 matches the
    ///    recorded `installed.serial`. Anything else is
    ///    [`OpenError::IdentityChanged`] (the daemon should re-run
    ///    `discover()`).
    ///
    /// The returned [`DriveHandle`] owns its drive transport and a
    /// clone of the shared audit/dirty cell, so it does not keep a
    /// borrow of the library handle alive after this call returns.
    ///
    /// Layer 3a does not enforce process-local drive exclusivity: two
    /// direct callers can open the same bay if they bypass the Layer 5
    /// drive/session reservation machinery. Production callers must
    /// serialize drive ownership above this API; tests and composed
    /// load/unload flows intentionally reopen a bay after the previous
    /// handle has been dropped.
    pub fn open_drive(
        &mut self,
        bay_address: u16,
        policy: &dyn AccessPolicy,
    ) -> Result<DriveHandle, OpenError> {
        self.open_drive_with_tape_io(bay_address, policy, TapeIoRuntimeConfig::default())
    }

    /// Open a drive with explicit tape-I/O batching settings.
    pub fn open_drive_with_tape_io(
        &mut self,
        bay_address: u16,
        policy: &dyn AccessPolicy,
        tape_io: TapeIoRuntimeConfig,
    ) -> Result<DriveHandle, OpenError> {
        *self.baseline_fixed.get_mut() = true;
        // -- 1. Library allowlist ------------------------------------
        // Refuse early — before consuming a fixture transport in
        // tests, before any I/O in production. A caller passing a
        // stricter policy than the one used at `Library::open` time
        // (or a policy reload mid-session) must not be able to
        // dispatch CDBs against a now-disallowed library.
        if !policy.allows(&self.changer.library.serial) {
            return Err(OpenError::NotAllowed {
                serial: self.changer.library.serial.clone(),
            });
        }

        // -- 2. Bay-resolution checks --------------------------------
        let bay = self
            .changer
            .library
            .drive_bays
            .iter()
            .find(|b| b.element_address == bay_address)
            .ok_or(OpenError::BayNotFound { addr: bay_address })?;
        let installed = bay
            .installed
            .as_ref()
            .ok_or(OpenError::BayUnresolved { addr: bay_address })?;
        let sg_path = installed
            .sg_path
            .as_ref()
            .ok_or_else(|| OpenError::BayMissingDevice {
                addr: bay_address,
                serial: installed.serial.clone(),
            })?
            .clone();
        let expected_serial = installed.serial.clone();
        let identity_source = installed.identity_source;
        let installed_clone = installed.clone();

        // -- 3. Derived-identity policy gate -------------------------
        if matches!(identity_source, IdentitySource::Derived)
            && !policy.allows_derived_drive_identity(&self.changer.library.serial)
        {
            return Err(OpenError::DerivedIdentityNotOptedIn {
                serial: expected_serial,
            });
        }

        // -- 4. Open transport + revalidate identity -----------------
        let mut transport =
            (self.transport_factory)(&sg_path).map_err(|cause| OpenError::DeviceUnavailable {
                path: sg_path.clone(),
                cause,
            })?;
        // Standard INQUIRY: device behind this path must still be a
        // SequentialAccess (tape drive). A swapped device type at the
        // same path is just as bad as a swapped drive.
        let inq = revalidate_inquiry(transport.as_mut())?;
        if !matches!(inq.device_type, DeviceType::SequentialAccess) {
            return Err(OpenError::IdentityChanged {
                path: sg_path,
                expected: expected_serial,
                actual: None,
            });
        }
        let actual_serial = revalidate_serial(transport.as_mut())?;
        if actual_serial.as_deref() != Some(expected_serial.as_str()) {
            return Err(OpenError::IdentityChanged {
                path: sg_path,
                expected: expected_serial,
                actual: actual_serial,
            });
        }
        let requested_batch_blocks = tape_io
            .write_batch_blocks
            .max(tape_io.read_batch_blocks)
            .max(1);
        let requested_reserved_size_bytes =
            requested_batch_blocks.saturating_mul(DEFAULT_TAPE_IO_RECORD_BYTES_FOR_RESERVED_BUFFER);
        let sg_reserved_size_bytes =
            transport.configure_reserved_buffer(requested_reserved_size_bytes)?;
        let effective_write_batch_blocks = effective_batch_blocks_from_reserved(
            sg_reserved_size_bytes,
            DEFAULT_TAPE_IO_RECORD_BYTES_FOR_RESERVED_BUFFER,
            tape_io.write_batch_blocks,
        );
        let effective_read_batch_blocks = effective_batch_blocks_from_reserved(
            sg_reserved_size_bytes,
            DEFAULT_TAPE_IO_RECORD_BYTES_FOR_RESERVED_BUFFER,
            tape_io.read_batch_blocks,
        );

        let library_serial = self.changer.library.serial.clone();
        let transport = tape_io::media_gate::MediaFencedTransport::new(transport);
        #[cfg(feature = "field-kit")]
        let transport = {
            let mut transport = transport;
            transport.field_identity = serde_json::json!({"library_serial":library_serial,"bay":bay_address,"serial":installed_clone.serial,"firmware":installed_clone.revision});
            transport
        };
        Ok(DriveHandle {
            baseline: Some(self.changer.baseline.clone()),
            motion_context: self.changer.motion_context.clone(),
            pending_motion: self
                .handed_off_motion
                .remove(&bay_address)
                .unwrap_or_default(),
            endpoint: MountEndpoint::Durable(DriveKey::Bay {
                library_serial,
                bay: bay_address,
            }),
            drive: installed_clone,
            transport,
            max_write_block_size_bytes: None,
            append_admission: None,
            position_known: true,
            expected_position: None,
            position_generation: 0,
            removal_guard: None,
            removal_wait_exhausted: false,
            bytes_since_position_check: 0,
            position_check_bytes: tape_io.position_check_bytes,
            staging_ring_buffers: tape_io.staging_ring_buffers,
            requested_write_batch_blocks: tape_io.write_batch_blocks.max(1),
            requested_read_batch_blocks: tape_io.read_batch_blocks.max(1),
            effective_write_batch_blocks,
            effective_read_batch_blocks,
            sg_reserved_size_bytes,
            pipeline_diagnostics: PipelineDiagnostics::default(),
            pending_pipeline_audits: Vec::new(),
            validated_fixed_block_size: None,
            mode_reverification_required: None,
            shared: self.changer.shared.clone(),
        })
    }

    // =================================================================
    //  Composed operations — Layer 2b §7.7
    // =================================================================

    /// Composed: changer MOVE MEDIUM from `slot` to `bay`, then SSC
    /// `LOAD` on the drive at `bay`. Returns [`LoadError`] with
    /// phase-aware variants and per-variant snapshot semantics.
    ///
    /// Dirty-state breakdown — see [`LoadError`] variant docs:
    ///
    /// - [`LoadError::Move`] — changer MOVE phase failed. The
    ///   physical state matches what [`Self::move_medium`] would
    ///   leave it in:
    ///   - **CHECK CONDITION** (changer rejected MOVE): cartridge
    ///     still in `slot`, snapshot unchanged, `is_dirty()` stays
    ///     `false`.
    ///   - **Transport error / driver timeout** (cartridge may have
    ///     moved; we lost the final status): `is_dirty()` is `true`
    ///     with [`DirtyCause::CompletionUnknown`]. Refresh or rescan
    ///     before acting on either endpoint.
    /// - [`LoadError::OpenDrive`] — MOVE succeeded; opening the
    ///   target drive failed (identity mismatch, capability not
    ///   granted, etc.). Snapshot is *patched* (cartridge in `bay`),
    ///   `is_dirty()` is `true` with
    ///   [`DirtyCause::PartialFailure`]. Drive LOAD was never
    ///   attempted.
    /// - [`LoadError::DriveLoad`] — MOVE + drive open succeeded; SSC
    ///   LOAD on the drive failed. Snapshot is *patched* (cartridge
    ///   in `bay`):
    ///   - **CHECK CONDITION** (drive rejected LOAD): cartridge in
    ///     bay but unloaded; `is_dirty()` is `true` with
    ///     [`DirtyCause::PartialFailure`]. Caller can retry LOAD
    ///     directly via `open_drive(...).load()` after addressing
    ///     the sense-data condition.
    ///   - **Transport error / driver timeout** (drive may have
    ///     actually loaded; status was lost in transit): `is_dirty()`
    ///     is `true` with [`DirtyCause::CompletionUnknown`].
    ///     Refresh or rescan before re-running LOAD.
    ///
    /// On success, the cartridge is in `bay` and loaded; snapshot
    /// is patched accordingly and `is_dirty()` is `false`.
    ///
    /// All audit events from both phases carry
    /// `operation = AuditOp::Load { slot, bay }` so the audit log
    /// can correlate per-CDB events back to one operator-level
    /// request.
    pub fn load(
        &mut self,
        slot: u16,
        bay: u16,
        policy: &dyn AccessPolicy,
    ) -> Result<(), LoadError> {
        self.load_with_admission(slot, bay, policy, &mut || Ok(()))
    }

    /// Complete MOVE then LOAD under the caller's admission, checked at the
    /// first MOVE dispatch after all blocking preparation. Once admitted, LOAD
    /// completes even if the caller's shutdown signal changes between phases.
    pub fn load_with_admission(
        &mut self,
        slot: u16,
        bay: u16,
        policy: &dyn AccessPolicy,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), LoadError> {
        self.load_with_admissions(slot, bay, policy, admit, &mut || Ok(()))
    }

    /// Complete MOVE then LOAD, admitting each at its own dispatch boundary.
    /// The LOAD admission runs after the drive opens and before its motion intent,
    /// so a caller can begin readiness without stranding it on an earlier refusal.
    pub fn load_with_admissions(
        &mut self,
        slot: u16,
        bay: u16,
        policy: &dyn AccessPolicy,
        move_admit: &mut dyn FnMut() -> Result<(), String>,
        load_admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), LoadError> {
        let op = AuditOp::Load { slot, bay };
        // Phase 1: changer MOVE
        self.changer_mut()
            .move_medium_as_with_admission(slot, bay, policy, op, move_admit)
            .map_err(LoadError::Move)?;
        // MOVE succeeded — snapshot patched (cartridge in bay). If
        // anything below fails, mark the snapshot dirty. Two
        // distinct flavors:
        //  - Drive LOAD that fails with a completion-ambiguous
        //    transport error (timeout / bus reset): the cartridge
        //    moved AND the drive may have actually executed the
        //    LOAD even though we didn't get clean status back.
        //    That's `CompletionUnknown` — the stronger signal.
        //  - Everything else (open_drive failed, drive returned
        //    CHECK CONDITION, etc.): the MOVE succeeded but the
        //    LOAD didn't — classic post-MOVE partial failure.
        let mut compensated = false;
        let result = match self.open_drive(bay, policy) {
            Ok(mut drive) => {
                let result = drive.load_as(op, load_admit);
                if result.is_ok() {
                    let pending = drive.take_pending_motion();
                    if !pending.is_empty() {
                        self.handed_off_motion
                            .entry(bay)
                            .or_default()
                            .extend(pending);
                    }
                }
                let semantic_refusal=result.as_ref().err().is_some_and(|error|matches!(&error.kind,
                    crate::DriveOpErrorKind::MotionAuthority(error) if error.kind==crate::motion::MotionAuthorityFailure::SemanticRefusal));
                if semantic_refusal {
                    let authority = lock_drive_shared(&self.changer.shared)
                        .motion_authority
                        .clone();
                    if authority
                        .as_ref()
                        .is_some_and(|a| a.ensure_motion_allowed().is_ok())
                        && drive.unload().is_ok()
                    {
                        // Return the already admitted MOVE's cartridge. Every
                        // command still passes its own typed intent gate.
                        compensated = self
                            .changer
                            .move_medium_as_with_admission(bay, slot, policy, op, &mut || Ok(()))
                            .is_ok();
                    }
                }
                result.map_err(LoadError::DriveLoad)
            }
            Err(e) => Err(LoadError::OpenDrive(e)),
        };
        if let Err(ref err) = result {
            if compensated {
                return result;
            }
            let cause = match err {
                LoadError::DriveLoad(error) if drive_completion_unknown(error) => {
                    DirtyCause::CompletionUnknown
                }
                _ => DirtyCause::PartialFailure,
            };
            self.changer.mark_dirty(cause);
        }
        result
    }

    /// Composed: SSC `UNLOAD` on the drive at `bay`, then changer
    /// MOVE MEDIUM `bay → destination`. If `destination` is `None`,
    /// the bay's `source_slot` (recorded by Layer 2a from RES
    /// SVALID) is used — the cartridge goes back to its natural
    /// home. If both `destination` and `source_slot` are `None`,
    /// returns [`UnloadError::Move`]`(`[`crate::MoveErrorKind::SourceEmpty`]`)`
    /// (and fires a `Refused` audit event with `op = Unload { bay,
    /// dst: None }`).
    ///
    /// Reads the bay before UNLOAD and both endpoints before MOVE.
    /// Inventory refusal updates the cached view. A failed move refreshes that
    /// view; the error alone does not establish the cartridge's location.
    pub fn unload(
        &mut self,
        bay: u16,
        destination: Option<u16>,
        policy: &dyn AccessPolicy,
    ) -> Result<(), UnloadError> {
        self.unload_inner(bay, destination, policy, false, &mut || Ok(()))
    }

    /// Recover a stranded drive PREVENT after UNLOAD refused with 05/53/02.
    /// The caller must hold exclusive writer ownership throughout this call:
    /// a library handle alone provides neither process nor session exclusion.
    /// ALLOW is audited separately as [`AuditOp::AllowRemoval`]; failure stops
    /// the operation before UNLOAD or MOVE.
    pub fn unload_recovering_removal(
        &mut self,
        bay: u16,
        destination: Option<u16>,
        policy: &dyn AccessPolicy,
    ) -> Result<(), UnloadError> {
        self.unload_inner(bay, destination, policy, true, &mut || Ok(()))
    }

    /// As `unload`, with the owner's final admission check after inventory and
    /// drive-open checks, immediately before the physical UNLOAD is dispatched.
    pub fn unload_with_admission(
        &mut self,
        bay: u16,
        destination: Option<u16>,
        policy: &dyn AccessPolicy,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), UnloadError> {
        self.unload_inner(bay, destination, policy, false, admit)
    }

    /// Removal-lock recovery with the same physical-dispatch admission check.
    pub fn unload_recovering_removal_with_admission(
        &mut self,
        bay: u16,
        destination: Option<u16>,
        policy: &dyn AccessPolicy,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), UnloadError> {
        self.unload_inner(bay, destination, policy, true, admit)
    }

    fn unload_inner(
        &mut self,
        bay: u16,
        destination: Option<u16>,
        policy: &dyn AccessPolicy,
        recover_removal: bool,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), UnloadError> {
        *self.baseline_fixed.get_mut() = true;
        // Resolve destination: explicit override → caller-supplied;
        // otherwise the bay's source_slot. The lookup is *split* so
        // an unknown bay address (caller typo) surfaces distinctly
        // from a known bay whose source_slot is None — per §3.1,
        // unknown addresses are refused with AddressUnknown.
        let dst = match destination {
            Some(d) => d,
            None => {
                let op = AuditOp::Unload { bay, dst: None };
                let bay_entry = self
                    .changer
                    .library
                    .drive_bays
                    .iter()
                    .find(|b| b.element_address == bay);
                match bay_entry.and_then(|b| b.source_slot) {
                    Some(d) => d,
                    None => {
                        // Two failure shapes; pick the right MoveError
                        // variant so the audit log and the caller's
                        // error handling can tell them apart.
                        let e = if bay_entry.is_none() {
                            crate::MoveError::new(crate::MoveErrorKind::AddressUnknown {
                                library: self.changer.library.serial.clone(),
                                addr: bay,
                            })
                        } else {
                            crate::MoveError::new(crate::MoveErrorKind::SourceEmpty { addr: bay })
                        };
                        fire_refused(
                            &mut lock_drive_shared(&self.changer.shared).audit_hook,
                            &self.changer.library.serial,
                            op,
                            &e,
                        );
                        return Err(UnloadError::Move(e));
                    }
                }
            }
        };
        let op = AuditOp::Unload {
            bay,
            dst: Some(dst),
        };
        // Read the bay and the destination before SSC UNLOAD: a cartridge is never
        // unthreaded for a move that its destination would refuse.
        self.changer
            .observe_elements(&[bay, dst], true, Some(op))
            .map_err(UnloadError::Move)?;
        if element_state(self.changer.library(), dst)
            .map_err(UnloadError::Move)?
            .0
        {
            return Err(UnloadError::Move(crate::MoveError::new(
                crate::MoveErrorKind::DestinationFull { addr: dst },
            )));
        }

        // Phase 1: drive open + SSC UNLOAD. Scope the DriveHandle so
        // it drops before phase 2 needs &mut self.
        let drive_result = match self.open_drive(bay, policy) {
            Ok(mut drive) => {
                if recover_removal {
                    drive
                        .allow_medium_removal()
                        .map_err(UnloadError::DriveAllow)?;
                }
                drive.unload_as(op, admit).map_err(UnloadError::DriveUnload)
            }
            Err(e) => Err(UnloadError::OpenDrive(e)),
        };
        if let Err(UnloadError::DriveUnload(ref e)) = drive_result {
            // SSC UNLOAD ambiguous: the drive may have ejected the
            // cartridge mechanically even though we didn't get the
            // status back. Bay state ("loaded = true") can no
            // longer be trusted; mark snapshot dirty so the
            // operator refreshes before the next op.
            if drive_completion_unknown(e) {
                self.changer.mark_dirty(DirtyCause::CompletionUnknown);
            }
        }
        self.changer.adopt_observed_inventory();
        drive_result?;

        // Phase 2 reads source and destination again before the changer move.
        // A failure refreshes inventory; it does not imply a cartridge location.
        self.changer
            .move_medium_as(bay, dst, policy, op)
            .map_err(UnloadError::Move)
    }
}

impl ChangerHandle {
    /// Composed: changer MOVE MEDIUM from `slot` to the first
    /// available (`!full`) IE port. Returns
    /// [`crate::MoveErrorKind::DestinationFull`] if all IE ports already hold a
    /// cartridge or the library has none.
    ///
    /// All audit events carry `operation = AuditOp::Export { slot,
    /// ie }`. When no IE port is resolvable, fires a `Refused` event
    /// with `ie: None` before returning the error.
    pub fn export(&mut self, slot: u16, policy: &dyn AccessPolicy) -> Result<(), MoveError> {
        let ie_addr = self
            .library
            .ie_ports
            .iter()
            .find(|p| !p.full)
            .map(|p| p.element_address);
        match ie_addr {
            Some(ie) => {
                let op = AuditOp::Export { slot, ie: Some(ie) };
                self.move_medium_as(slot, ie, policy, op)
            }
            None => {
                let representative = self
                    .library
                    .ie_ports
                    .first()
                    .map(|p| p.element_address)
                    .unwrap_or(0);
                let e = crate::MoveError::new(crate::MoveErrorKind::DestinationFull {
                    addr: representative,
                });
                let op = AuditOp::Export { slot, ie: None };
                fire_refused(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &self.library.serial,
                    op,
                    &e,
                );
                Err(e)
            }
        }
    }

    /// Composed: changer MOVE MEDIUM from the first occupied
    /// (`full`) IE port to `slot`. Returns [`crate::MoveErrorKind::SourceEmpty`]
    /// if no IE port is occupied (or the library has none).
    ///
    /// All audit events carry `operation = AuditOp::Import { ie,
    /// slot }`. When no IE port is resolvable, fires a `Refused`
    /// event with `ie: None` before returning the error.
    pub fn import(&mut self, slot: u16, policy: &dyn AccessPolicy) -> Result<(), MoveError> {
        let ie_addr = self
            .library
            .ie_ports
            .iter()
            .find(|p| p.full)
            .map(|p| p.element_address);
        match ie_addr {
            Some(ie) => {
                let op = AuditOp::Import { ie: Some(ie), slot };
                self.move_medium_as(ie, slot, policy, op)
            }
            None => {
                let representative = self
                    .library
                    .ie_ports
                    .first()
                    .map(|p| p.element_address)
                    .unwrap_or(0);
                let e = crate::MoveError::new(crate::MoveErrorKind::SourceEmpty {
                    addr: representative,
                });
                let op = AuditOp::Import { ie: None, slot };
                fire_refused(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &self.library.serial,
                    op,
                    &e,
                );
                Err(e)
            }
        }
    }

    // =================================================================
    //  PREVENT / ALLOW MEDIUM REMOVAL — Layer 2b §7.8
    // =================================================================

    /// Issue PREVENT MEDIUM REMOVAL (SPC-5 `0x1E` with byte-4
    /// bit-0 set) to the changer. Locks the changer's
    /// front-panel eject and operator-initiated mailslot eject for
    /// the duration of an operator-defined critical section.
    /// Returns a [`RemovalLockGuard`] whose `Drop` does best-effort
    /// `allow_removal()` — see the guard's docs for the caveats.
    ///
    /// Audit: fires `Started{cdb=0x1E…01}` + `Finished` events
    /// tagged `AuditOp::LockRemoval`.
    pub fn lock_removal(&mut self) -> Result<RemovalLockGuard<'_>, ScsiError> {
        self.issue_prevent_allow(/* prevent */ true, AuditOp::LockRemoval)?;
        Ok(RemovalLockGuard { handle: Some(self) })
    }

    /// Issue ALLOW MEDIUM REMOVAL (SPC-5 `0x1E` with byte 4 = 0).
    /// Surfaces SCSI failure to the caller. Use this when the
    /// caller already explicitly tracks the lock via
    /// [`Self::lock_removal`] without holding its guard, or in the
    /// daemon's success-path cleanup alongside the guard's Drop
    /// (defense in depth).
    pub fn allow_removal(&mut self) -> Result<(), ScsiError> {
        self.issue_prevent_allow(/* prevent */ false, AuditOp::AllowRemoval)
    }

    /// Shared implementation of [`Self::lock_removal`] and
    /// [`Self::allow_removal`]. Builds the CDB, fires Started, runs
    /// the CDB, fires Finished with the right outcome shape.
    fn issue_prevent_allow(&mut self, prevent: bool, op: AuditOp) -> Result<(), ScsiError> {
        use remanence_scsi::prevent_allow as pa;
        let cdb = pa::build_cdb(prevent);

        fire_audit(
            &mut lock_drive_shared(&self.shared).audit_hook,
            &AuditEvent::Started {
                subject: crate::AuditSubject::Library(&self.library.serial),
                operation: op,
                cdb: &cdb,
                at: SystemTime::now(),
            },
        );

        // PREVENT/ALLOW is a config-only CDB the firmware applies
        // immediately; 5 s is generous. We don't mark the snapshot
        // dirty on transport failure because the snapshot doesn't
        // track lock state — operator can re-issue idempotently.
        let started = Instant::now();
        let result = {
            let mut transport = self.transport.lock().unwrap_or_else(|e| e.into_inner());
            transport.set_timeout_for(TimeoutClass::PreventAllow);
            transport.execute_none(&cdb)
        };
        match result {
            Ok(()) => {
                let duration = started.elapsed();
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Finished {
                        subject: crate::AuditSubject::Library(&self.library.serial),
                        operation: op,
                        outcome: AuditOutcome::Success {
                            duration,
                            snapshot_patched: false,
                            dirty: false,
                        },
                        at: SystemTime::now(),
                    },
                );
                Ok(())
            }
            Err(e) => {
                let outcome = scsi_outcome(&e, /* dirty */ false);
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Finished {
                        subject: crate::AuditSubject::Library(&self.library.serial),
                        operation: op,
                        outcome,
                        at: SystemTime::now(),
                    },
                );
                Err(e)
            }
        }
    }
}

// =====================================================================
//  RemovalLockGuard — Layer 2b §7.8
// =====================================================================

/// Scope guard returned by [`ChangerHandle::lock_removal`] or
/// [`LibraryHandle::lock_removal`]. While the
/// guard is alive, the changer is locked for operator-initiated
/// removal (front panel + mailslot eject buttons refused by the
/// firmware). Dropping the guard attempts a best-effort
/// `allow_removal()` to release the lock.
///
/// **Use the guard like the changer handle.** [`RemovalLockGuard`]
/// implements [`Deref`](std::ops::Deref)`<Target = ChangerHandle>`
/// and [`DerefMut`](std::ops::DerefMut), so every [`ChangerHandle`]
/// method is callable directly on the guard:
///
/// ```ignore
/// let mut guard = handle.lock_removal()?;
/// guard.move_medium(slot, bay, &policy)?;   // protected
/// guard.release()?;                         // consume guard, surface ALLOW errors
/// ```
///
/// This is the standard `MutexGuard` shape. The borrow checker keeps
/// the ChangerHandle exclusive to the guard for the duration of the
/// critical section, and auto-deref makes the guard ergonomic to use
/// directly.
///
/// **Caveats**:
/// - `Drop` is best-effort, **not** a guarantee — it doesn't run on
///   `SIGKILL`, on aborts, on host crashes, or on power loss. Daemon
///   normal paths should ALSO call [`Self::release`] so the ALLOW
///   result is surfaced and escalatable.
/// - `Drop` discards the result of the ALLOW CDB. Failure is logged
///   only via the audit hook's `Finished{ScsiError}` event for
///   `AuditOp::AllowRemoval`. Operators recover stranded locks via
///   `rem unlock <library>` or a power cycle.
///
/// `#[must_use]` is set so that an unbound guard (`let _ =
/// handle.lock_removal()?;` or just `handle.lock_removal()?;`)
/// produces a compiler warning. An unbound guard drops immediately,
/// firing ALLOW at the end of the statement and leaving any
/// subsequent operations unprotected — exactly the bug the lock is
/// meant to prevent.
#[must_use = "RemovalLockGuard releases the lock on Drop — an unbound \
              guard drops at the end of the statement, immediately \
              releasing the lock. Bind it to a named variable (or \
              call release() explicitly) to keep the critical \
              section alive."]
pub struct RemovalLockGuard<'a> {
    /// `None` after [`Self::release`] consumes the guard — Drop
    /// then has nothing to do, since release already issued the
    /// ALLOW.
    handle: Option<&'a mut ChangerHandle>,
}

impl<'a> std::ops::Deref for RemovalLockGuard<'a> {
    type Target = ChangerHandle;
    fn deref(&self) -> &ChangerHandle {
        // The Option is only `None` between `release()` taking the
        // handle and `Drop` running — neither of which permits an
        // outside caller to deref. So `expect` is unreachable in
        // practice; if it ever fires it indicates a bug here, not
        // in the caller.
        self.handle.as_ref().expect("guard already released")
    }
}

impl<'a> std::ops::DerefMut for RemovalLockGuard<'a> {
    fn deref_mut(&mut self) -> &mut ChangerHandle {
        self.handle.as_mut().expect("guard already released")
    }
}

impl<'a> RemovalLockGuard<'a> {
    /// Issue ALLOW MEDIUM REMOVAL explicitly, consuming the guard
    /// and returning the result. After this, the guard's `Drop` is
    /// a no-op.
    pub fn release(mut self) -> Result<(), ScsiError> {
        match self.handle.take() {
            Some(h) => h.allow_removal(),
            None => Ok(()),
        }
    }
}

impl<'a> std::fmt::Debug for RemovalLockGuard<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemovalLockGuard")
            .field("released", &self.handle.is_none())
            .finish()
    }
}

impl<'a> Drop for RemovalLockGuard<'a> {
    fn drop(&mut self) {
        // Best-effort: if the guard wasn't already released, attempt
        // an ALLOW. Result is discarded; failure surfaces via the
        // audit hook's Finished{ScsiError} event (see the type
        // docstring).
        if let Some(h) = self.handle.take() {
            let _ = h.allow_removal();
        }
    }
}

// =====================================================================
//  DriveHandle — Layer 2b §7.6
// =====================================================================

/// A policy-gated, identity-revalidated handle to one drive in one
/// library. Returned by [`LibraryHandle::open_drive`].
///
/// Dropping the `DriveHandle` closes the drive's `/dev/sgN`. Audit
/// and dirty state are shared with the parent library through a
/// short-held mutex.
///
/// State-changing primitives:
/// - [`Self::unload`] — SSC `LOAD/UNLOAD` with `load=0`.
/// - [`Self::load`] — SSC `LOAD/UNLOAD` with `load=1`.
///
/// Both fire audit `Started` / `Finished` pairs using the parent's
/// audit hook; the [`AuditOp`] is `DriveUnload { bay }` /
/// `DriveLoad { bay }` so the audit log distinguishes direct
/// drive-handle calls from composed `LibraryHandle::unload` /
/// `LibraryHandle::load` operations (which will tag their CDBs with
/// the composed op's variant once §7.7 lands).
pub struct DriveHandle {
    baseline: Option<Arc<DriveBaseline>>,
    motion_context: crate::motion::MotionContext,
    pending_motion: Vec<crate::motion::PendingMotion>,
    /// Persistent endpoint or explicitly permitted ephemeral read-only path.
    endpoint: MountEndpoint,
    /// Snapshot of device metadata at open.
    drive: InstalledDrive,
    /// Open transport to the drive's `/dev/sgN`, wrapped in the
    /// media-dispatch gate: write-direction CDBs are only reachable
    /// through [`tape_io::media_gate::MediaFencedTransport`]'s single
    /// gate function, which runs the pre-dispatch media-write fence. The raw
    /// [`SgTransport`] is private to that module by construction.
    transport: tape_io::media_gate::MediaFencedTransport,
    /// Drive-reported variable WRITE block limit, populated by
    /// `read_config()` from READ BLOCK LIMITS and reused when the
    /// drive later rejects a WRITE with INVALID FIELD IN CDB.
    max_write_block_size_bytes: Option<u32>,
    /// False after a completion-unknown drive transport failure until
    /// a positioning command or READ POSITION succeeds. Destructive
    /// writes are refused while false.
    position_known: bool,
    /// Arithmetic cursor seeded from READ POSITION and advanced by
    /// clean fixed-mode batched operations.
    expected_position: Option<tape_io::TapePosition>,
    /// Identity generation under which the cached cursor was established.
    position_generation: u64,
    append_admission: Option<(tape_io::AppendProof, u64, std::sync::Weak<()>)>,
    /// Owned release obligation, discharged before this handle closes.
    removal_guard: Option<MediumRemovalGuard>,
    /// An exhausted ALLOW wait is not repeated until an ALLOW succeeds.
    removal_wait_exhausted: bool,
    /// Bytes advanced since the last tripwire READ POSITION.
    bytes_since_position_check: u64,
    /// Tripwire cadence for arithmetic cursor checks. Zero disables
    /// mid-stream checks.
    position_check_bytes: u64,
    /// Fixed page-aligned write-buffer ring depth.
    staging_ring_buffers: u32,
    /// Configured write batch in fixed records before sg/HBA clamp.
    requested_write_batch_blocks: u32,
    /// Configured read batch in fixed records before sg/HBA clamp.
    requested_read_batch_blocks: u32,
    /// Effective write batch after sg reserved-buffer clamp.
    effective_write_batch_blocks: u32,
    /// Effective read batch after sg reserved-buffer clamp.
    effective_read_batch_blocks: u32,
    /// Actual sg reserved buffer size reported by the transport.
    sg_reserved_size_bytes: u32,
    /// Allocation-free hot-submitter counters and fixed histograms.
    pipeline_diagnostics: PipelineDiagnostics,
    /// Safety-relevant completion audit held until its fence is durable.
    pending_pipeline_audits: Vec<PendingPipelineAudit>,
    /// Fixed block size most recently applied or reverified for this open.
    validated_fixed_block_size: Option<u32>,
    /// Tape-sourced fixed block size that must be MODE SENSE reverified after UA.
    mode_reverification_required: Option<u32>,
    /// Shared audit hook + dirty-state cell cloned from the parent
    /// library handle.
    shared: Arc<Mutex<DriveShared>>,
}

/// Owned PREVENT obligation. DriveHandle releases it in Drop while its
/// transport and audit hook are alive; mounted release uses the same path.
struct MediumRemovalGuard;

/// Pause between ALLOW attempts while the drive is still busy.
#[cfg(not(test))]
const REMOVAL_RETRY_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(test)]
const REMOVAL_RETRY_INTERVAL: Duration = Duration::from_millis(1);

/// One release wait budget per handle until a successful ALLOW clears it.
#[cfg(not(test))]
const REMOVAL_WAIT_BUDGET: Duration = Duration::from_secs(900);
#[cfg(test)]
const REMOVAL_WAIT_BUDGET: Duration = Duration::from_millis(200);

impl Drop for DriveHandle {
    fn drop(&mut self) {
        // The command reports its outcome through the normal drive audit hook.
        let _ = self.release_medium_removal_guard();
    }
}

impl std::fmt::Debug for DriveHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shared = lock_drive_shared(&self.shared);
        f.debug_struct("DriveHandle")
            .field("endpoint", &self.endpoint)
            .field("drive", &self.drive)
            .field("transport", &self.transport)
            .field(
                "max_write_block_size_bytes",
                &self.max_write_block_size_bytes,
            )
            .field("position_known", &self.position_known)
            .field("expected_position", &self.expected_position)
            .field("staging_ring_buffers", &self.staging_ring_buffers)
            .field(
                "effective_write_batch_blocks",
                &self.effective_write_batch_blocks,
            )
            .field(
                "effective_read_batch_blocks",
                &self.effective_read_batch_blocks,
            )
            .field("sg_reserved_size_bytes", &self.sg_reserved_size_bytes)
            .field(
                "audit_hook",
                &if shared.audit_hook.is_some() {
                    "Some(<FnMut>)"
                } else {
                    "None"
                },
            )
            .finish()
    }
}

impl DriveHandle {
    /// Resolve this standalone endpoint's interrupted motion from two real
    /// observations. A failed or inconsistent probe leaves its intent unresolved.
    /// When the probes agree, returns `Ok` without resolving an intent this runtime instance still owns.
    pub fn reconcile_startup_motion(&mut self) -> Result<(), String> {
        let Some(key) = self.endpoint.durable_key().cloned() else {
            return Ok(());
        };
        if !matches!(key, DriveKey::Standalone { .. }) {
            return Ok(());
        }
        let authority = lock_drive_shared(&self.shared).motion_authority.clone();
        let Some(authority) = authority else {
            return Ok(());
        };
        if !authority.requires_reconciliation(&crate::motion::MotionCommand::Load(key.clone())) {
            return Ok(());
        }
        let ready = self.test_unit_ready();
        let position = self.position_report();
        match (&ready, &position) {
            (Ok(()), Ok(position)) if !position.logical_object_number_unknown => (),
            (Err(ready), Err(position))
                if matches!(ready.kind, crate::TapeIoErrorKind::NoMedium)
                    && matches!(position.kind, crate::TapeIoErrorKind::NoMedium) => {}
            // Startup establishes a coherent observed state for either intent direction.
            (Err(ready), Err(position))
                if matches!(
                    ready.completion_evidence().current_sense(),
                    Some(remanence_scsi::DecodedSense {
                        key: 0x02,
                        asc: 0x04,
                        ascq: 0x02,
                        ..
                    })
                ) && matches!(
                    position.completion_evidence().current_sense(),
                    Some(remanence_scsi::DecodedSense {
                        key: 0x02,
                        asc: 0x04,
                        ascq: 0x02,
                        ..
                    })
                ) => {}
            _ => {
                return Err(format!(
                "startup TUR/READ POSITION did not establish inventory: {ready:?}; {position:?}"
            ))
            }
        }
        authority
            .reconcile_standalone(&key)
            .map_err(|e| e.to_string())
    }
    /// Install the shared runtime before admitting production motion.
    pub fn set_motion_authority(&mut self, authority: Arc<dyn crate::motion::MotionAuthority>) {
        lock_drive_shared(&self.shared).motion_authority = Some(authority);
    }
    /// Scope immutable context to this handle and restore it after the call.
    /// Other handles sharing the changer cannot change this dispatch's parent.
    pub fn with_motion_context<T>(
        &mut self,
        context: crate::motion::MotionContext,
        run: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = std::mem::replace(&mut self.motion_context, context);
        let result = run(self);
        self.motion_context = previous;
        result
    }
    /// A LOAD sent inside this scope counts against `operation`'s budget and
    /// keeps this handle's confirmation owner.
    pub fn with_parent_operation<T>(
        &mut self,
        operation: [u8; 16],
        run: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let mut context = self.motion_context.clone();
        context.parent_operation = Some(operation);
        self.with_motion_context(context, run)
    }
    /// Use the same owner identity throughout this readiness wait. Other known
    /// tape and generation facts remain attached to this physical handle.
    pub fn with_readiness_operation<T>(
        &mut self,
        operation: [u8; 16],
        run: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let mut context = self.motion_context.clone();
        context.parent_operation = Some(operation);
        context.load_confirmation = crate::motion::LoadConfirmation::Readiness;
        self.with_motion_context(context, run)
    }
    /// Transfer this handle's successful commands to their confirmation owner.
    pub fn take_pending_motion(&mut self) -> Vec<crate::motion::PendingMotion> {
        std::mem::take(&mut self.pending_motion)
    }
    /// Open an explicitly allowed Linux SG tape drive without a changer handle.
    /// The policy must allow its VPD 0x80 serial or exact path. Missing serials
    /// require an additional unserialized allowance and yield a read-only
    /// ephemeral endpoint. Ownership classification belongs to discovery and
    /// the mount layer; opening a device does not prove changer non-ownership.
    #[cfg(target_os = "linux")]
    pub fn open_standalone(path: &Path, policy: &StaticAllowlist) -> Result<Self, OpenError> {
        use crate::transport::LinuxSgTransport;

        let transport = LinuxSgTransport::open_rw(path)
            .map(|transport| Box::new(transport) as Box<dyn SgTransport>)
            .map_err(|error| OpenError::DeviceUnavailable {
                path: path.to_path_buf(),
                cause: IoErrorKind::from(&error),
            })?;
        Self::open_standalone_with_transport(path, transport, policy)
    }

    /// Testable transport-injected form of [`Self::open_standalone`].
    pub fn open_standalone_with_transport(
        path: &Path,
        mut transport: Box<dyn SgTransport>,
        policy: &StaticAllowlist,
    ) -> Result<Self, OpenError> {
        let inquiry = revalidate_inquiry(transport.as_mut())?;
        if !matches!(inquiry.device_type, DeviceType::SequentialAccess) {
            return Err(OpenError::IdentityChanged {
                path: path.to_path_buf(),
                expected: "sequential-access tape device".to_string(),
                actual: None,
            });
        }
        // VPD failure never becomes a path-derived persistent identity.
        let serial = match revalidate_serial(transport.as_mut()) {
            Ok(serial) => serial.filter(|s| !s.trim().is_empty()),
            Err(_) if !policy.allows_unserialized_device(path) => {
                return Err(OpenError::MissingDriveSerial {
                    path: path.to_path_buf(),
                })
            }
            Err(_) => None,
        };
        if serial.is_none() && !policy.allows_unserialized_device(path) {
            return Err(OpenError::MissingDriveSerial {
                path: path.to_path_buf(),
            });
        }
        if !policy.allows_device(path, serial.as_deref()) {
            return Err(OpenError::DeviceNotAllowed {
                path: path.to_path_buf(),
                serial,
            });
        }
        let endpoint = match &serial {
            Some(serial) => MountEndpoint::Durable(DriveKey::Standalone {
                drive_serial: serial.clone(),
            }),
            None => MountEndpoint::Ephemeral {
                sg_path: path.to_path_buf(),
            },
        };
        let tape_io = TapeIoRuntimeConfig::default();
        let requested_batch_blocks = tape_io
            .write_batch_blocks
            .max(tape_io.read_batch_blocks)
            .max(1);
        let requested_reserved_size_bytes =
            requested_batch_blocks.saturating_mul(DEFAULT_TAPE_IO_RECORD_BYTES_FOR_RESERVED_BUFFER);
        let sg_reserved_size_bytes =
            transport.configure_reserved_buffer(requested_reserved_size_bytes)?;
        let effective_write_batch_blocks = effective_batch_blocks_from_reserved(
            sg_reserved_size_bytes,
            DEFAULT_TAPE_IO_RECORD_BYTES_FOR_RESERVED_BUFFER,
            tape_io.write_batch_blocks,
        );
        let effective_read_batch_blocks = effective_batch_blocks_from_reserved(
            sg_reserved_size_bytes,
            DEFAULT_TAPE_IO_RECORD_BYTES_FOR_RESERVED_BUFFER,
            tape_io.read_batch_blocks,
        );
        let mut transport = tape_io::media_gate::MediaFencedTransport::new(transport);
        transport.set_writable(matches!(endpoint, MountEndpoint::Durable(_)));
        #[cfg(feature = "field-kit")]
        {
            transport.field_identity = serde_json::json!({"serial":serial,"firmware":inquiry.revision_str(),"endpoint":format!("{endpoint:?}")});
        }
        Ok(Self {
            motion_context: Default::default(),
            pending_motion: Vec::new(),
            endpoint,
            drive: InstalledDrive {
                serial: serial.unwrap_or_default(),
                identity_source: IdentitySource::Standalone,
                vendor: Some(inquiry.vendor_str().to_string()),
                product: Some(inquiry.product_str().to_string()),
                revision: Some(inquiry.revision_str().to_string()),
                sg_path: Some(path.to_path_buf()),
                sysfs_path: None,
            },
            transport,
            max_write_block_size_bytes: None,
            append_admission: None,
            position_known: true,
            expected_position: None,
            position_generation: 0,
            removal_guard: None,
            removal_wait_exhausted: false,
            bytes_since_position_check: 0,
            position_check_bytes: tape_io.position_check_bytes,
            staging_ring_buffers: tape_io.staging_ring_buffers,
            requested_write_batch_blocks: tape_io.write_batch_blocks.max(1),
            requested_read_batch_blocks: tape_io.read_batch_blocks.max(1),
            effective_write_batch_blocks,
            effective_read_batch_blocks,
            sg_reserved_size_bytes,
            pipeline_diagnostics: PipelineDiagnostics::default(),
            pending_pipeline_audits: Vec::new(),
            validated_fixed_block_size: None,
            mode_reverification_required: None,
            baseline: None,
            shared: Arc::new(Mutex::new(DriveShared::default())),
        })
    }

    /// The bay address this drive sits in (the changer element
    /// address that addresses this drive).
    pub fn bay_address(&self) -> Option<u16> {
        self.endpoint.durable_key().and_then(DriveKey::bay)
    }

    /// Mount identity; ephemeral handles can never dispatch media writes.
    pub fn endpoint(&self) -> &MountEndpoint {
        &self.endpoint
    }

    /// Install the synchronous audit hook for this drive. Ephemeral handles
    /// never emit persistent audit subjects.
    pub fn set_audit_hook<F>(&mut self, hook: F)
    where
        F: for<'a> FnMut(&AuditEvent<'a>) + Send + 'static,
    {
        lock_drive_shared(&self.shared).audit_hook = Some(Box::new(hook));
    }

    fn audit_subject(&self) -> crate::AuditSubject<'_> {
        match &self.endpoint {
            MountEndpoint::Durable(DriveKey::Bay { library_serial, .. }) => {
                crate::AuditSubject::Library(library_serial)
            }
            MountEndpoint::Durable(DriveKey::Standalone { drive_serial }) => {
                crate::AuditSubject::Drive(drive_serial)
            }
            MountEndpoint::Ephemeral { .. } => crate::AuditSubject::Ephemeral,
        }
    }

    /// Prevent operator removal of the current cartridge for this invocation.
    pub fn prevent_medium_removal(&mut self) -> Result<(), DriveOpError> {
        // Arm before dispatch: an uncertain PREVENT also needs an ALLOW.
        self.removal_guard = Some(MediumRemovalGuard);
        self.issue_removal(true)
    }

    /// Allow operator removal, including recovery after a crashed invocation.
    pub fn allow_medium_removal(&mut self) -> Result<(), DriveOpError> {
        self.issue_removal(false)?;
        self.removal_guard = None;
        Ok(())
    }

    /// Release this handle's owned removal lock, if any. Repeated release is
    /// silent after success; failure retains the obligation for Drop to retry.
    pub fn release_medium_removal_guard(&mut self) -> Result<(), DriveOpError> {
        if self.removal_guard.is_some() {
            self.allow_medium_removal()?;
        }
        Ok(())
    }

    /// Consume an owner's removal obligation exactly once at explicit finish.
    /// A failed ALLOW is reported to that owner for operator recovery; Drop
    /// must not silently retry it after the owner has published its result.
    pub fn finish_medium_removal_guard(&mut self) -> Result<(), DriveOpError> {
        if self.removal_guard.take().is_some() {
            self.issue_removal(false)?;
        }
        Ok(())
    }

    /// Opt-in SCSI RESERVE(6); the invocation owns the matching RELEASE(6).
    pub fn reserve(&mut self) -> Result<(), DriveOpError> {
        self.issue_drive_control(
            &[0x16, 0, 0, 0, 0, 0],
            AuditOp::ReserveDrive,
            TimeoutClass::TapeStatus,
        )
    }
    /// Release an explicitly acquired SCSI reservation.
    pub fn release_reservation(&mut self) -> Result<(), DriveOpError> {
        self.issue_drive_control(
            &[0x17, 0, 0, 0, 0, 0],
            AuditOp::ReleaseDrive,
            TimeoutClass::TapeStatus,
        )
    }

    fn issue_removal(&mut self, prevent: bool) -> Result<(), DriveOpError> {
        if !prevent {
            self.transport.invalidate_identity();
        }
        let cdb = remanence_scsi::prevent_allow::build_cdb(prevent);
        let op = if prevent {
            AuditOp::LockRemoval
        } else {
            AuditOp::AllowRemoval
        };
        let started = Instant::now();
        loop {
            match self.issue_drive_control(&cdb, op, TimeoutClass::TapeStatus) {
                Ok(()) => {
                    if !prevent {
                        self.removal_wait_exhausted = false;
                    }
                    return Ok(());
                }
                Err(error) => {
                    if prevent || self.removal_wait_exhausted {
                        return Err(error);
                    }
                    let remaining = REMOVAL_WAIT_BUDGET.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        self.removal_wait_exhausted = true;
                        return Err(error);
                    }
                    if !(matches!(&error.kind, crate::DriveOpErrorKind::ScsiError(e) if e.is_host_timeout())
                        || error
                            .completion_evidence()
                            .current_sense()
                            .is_some_and(|s| {
                                matches!(
                                    (s.key, s.asc, s.ascq),
                                    (0x02, 0x04, _) | (0x0b, 0x4e, 0x00) | (0x0b, 0x4b, _)
                                )
                            }))
                    {
                        return Err(error);
                    }
                    std::thread::sleep(REMOVAL_RETRY_INTERVAL.min(remaining));
                    if started.elapsed() >= REMOVAL_WAIT_BUDGET {
                        self.removal_wait_exhausted = true;
                        return Err(error);
                    }
                }
            }
        }
    }

    /// Snapshot of the drive's metadata at the time of open.
    pub fn drive(&self) -> &InstalledDrive {
        &self.drive
    }

    /// Library serial this drive belongs to.
    pub fn library_serial(&self) -> Option<&str> {
        self.endpoint
            .durable_key()
            .and_then(DriveKey::library_serial)
    }

    /// Requested write batch size before sg/HBA clamping.
    pub fn requested_write_batch_blocks(&self) -> u32 {
        self.requested_write_batch_blocks
    }

    /// Requested read batch size before sg/HBA clamping.
    pub fn requested_read_batch_blocks(&self) -> u32 {
        self.requested_read_batch_blocks
    }

    /// Effective write batch size after sg reserved-buffer clamping.
    pub fn effective_write_batch_blocks(&self) -> u32 {
        self.effective_write_batch_blocks
    }

    /// Effective read batch size after sg reserved-buffer clamping.
    pub fn effective_read_batch_blocks(&self) -> u32 {
        self.effective_read_batch_blocks
    }

    /// Fixed staging-ring depth snapshotted at drive open.
    pub fn staging_ring_buffers(&self) -> u32 {
        self.staging_ring_buffers
    }

    /// Configured drift tripwire cadence in bytes.
    pub fn position_check_bytes(&self) -> u64 {
        self.position_check_bytes
    }

    /// Report the nonzero READ BLOCK LIMITS maximum learned by `read_config`.
    /// A zero maximum or an unread configuration supplies no known record bound.
    pub fn known_max_block_size_bytes(&self) -> Option<u32> {
        self.max_write_block_size_bytes.filter(|limit| *limit != 0)
    }

    /// Obtain the single identity READ bound through the same sg allocation as batches.
    /// Batch configuration and its cached sizing remain unchanged.
    pub fn configure_identity_read_buffer(
        &mut self,
        wanted: u32,
    ) -> Result<u32, tape_io::TapeIoError> {
        let wanted = wanted.min(remanence_scsi::read_write::MAX_TRANSFER_LEN);
        // Do not shrink a buffer already reserved for larger fixed-block batches.
        if self.sg_reserved_size_bytes >= wanted {
            return Ok(wanted);
        }
        self.transport
            .configure_reserved_buffer(wanted)
            .map(|granted| granted.min(wanted))
            .map_err(|error| {
                let mut error = tape_io::map_scsi(error);
                error.finish_synthetic();
                error
            })
    }

    /// Actual sg reserved buffer size reported for batch sizing at open.
    pub fn sg_reserved_size_bytes(&self) -> u32 {
        self.sg_reserved_size_bytes
    }

    /// Issue SSC `UNLOAD` (`0x1B` with byte 4 = 0) to the drive.
    /// Required before the changer can pluck the cartridge from the
    /// bay — modern LTO drives hold the cartridge mechanically until
    /// the host explicitly releases it.
    pub fn unload(&mut self) -> Result<(), DriveOpError> {
        self.unload_with_admission(&mut || Ok(()))
    }

    /// Check owner admission after inventory validation, just before UNLOAD.
    pub fn unload_with_admission(
        &mut self,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), DriveOpError> {
        self.issue_load_unload(
            /* load */ false,
            /* immed */ false,
            AuditOp::DriveUnload {
                bay: self.bay_address(),
            },
            admit,
        )
    }

    /// Retry a 05/53/02 refusal by clearing a crashed owner's PREVENT, then unload.
    /// The caller must exclude
    /// live writers (including other processes) until this call completes.
    /// ALLOW failure is audited and returned without attempting UNLOAD.
    pub fn unload_recovering_removal(&mut self) -> Result<(), UnloadError> {
        self.allow_medium_removal()
            .map_err(UnloadError::DriveAllow)?;
        self.unload().map_err(UnloadError::DriveUnload)
    }

    /// Issue SSC `LOAD` (`0x1B` with byte 4 = 1) to the drive. Modern
    /// LTO drives load automatically on insert; this is the polite
    /// explicit form Layer 2b uses after a changer MOVE places a
    /// cartridge in the bay.
    pub fn load(&mut self) -> Result<(), DriveOpError> {
        self.issue_load_unload(
            /* load */ true,
            /* immed */ false,
            AuditOp::DriveLoad {
                bay: self.bay_address(),
            },
            &mut || Ok(()),
        )
    }

    /// Issue SSC `LOAD` with `IMMED=1`. Readiness-aware workflows use this
    /// after a changer MOVE and then poll TEST UNIT READY, instead of blocking
    /// inside the drive LOAD while LTO-9 media calibrates.
    pub fn load_immediate(&mut self) -> Result<(), DriveOpError> {
        self.load_immediate_with_admission(&mut || Ok(()))
    }

    /// Admit a readiness LOAD after the drive audit callback has completed.
    pub fn load_immediate_with_admission(
        &mut self,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), DriveOpError> {
        self.issue_load_unload(
            /* load */ true,
            /* immed */ true,
            AuditOp::DriveLoad {
                bay: self.bay_address(),
            },
            admit,
        )
    }

    /// Internal: same as [`Self::unload`] but lets composed
    /// `LibraryHandle::unload` tag the audit events with the outer
    /// op context (`AuditOp::Unload { bay, dst }`).
    pub(crate) fn unload_as(
        &mut self,
        op: AuditOp,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), DriveOpError> {
        self.issue_load_unload(/* load */ false, /* immed */ false, op, admit)
    }

    /// Internal: same as [`Self::load`] but lets composed
    /// `LibraryHandle::load` tag the audit events with the outer op
    /// context (`AuditOp::Load { slot, bay }`).
    pub(crate) fn load_as(
        &mut self,
        op: AuditOp,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), DriveOpError> {
        self.issue_load_unload(/* load */ true, /* immed */ false, op, admit)
    }

    fn issue_load_unload(
        &mut self,
        load: bool,
        immed: bool,
        op: AuditOp,
        admit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), DriveOpError> {
        use remanence_scsi::load_unload as lu;
        // Ruling 3: an ephemeral read-only handle has no durable identity for a
        // motion intent. Refuse before callbacks, inventory or physical dispatch.
        if self.endpoint.durable_key().is_none() {
            let reason =
                "ephemeral endpoint is read-only; motion requires a VPD serial".to_string();
            return Err(crate::DriveOpError::new(if load {
                crate::DriveOpErrorKind::LoadAdmission(reason)
            } else {
                crate::DriveOpErrorKind::UnloadAdmission(reason)
            }));
        }
        if !load {
            if let MountEndpoint::Durable(DriveKey::Bay { bay, .. }) = &self.endpoint {
                check_shared_elements(
                    &self.shared,
                    self.baseline.as_deref().expect("library drive"),
                    &[*bay],
                    true,
                    Some(op),
                )
                .map_err(|value| {
                    crate::DriveOpError::new(crate::DriveOpErrorKind::Inventory(value))
                })?;
                if !element_state(
                    &lock_drive_shared(&self.shared)
                        .inventory
                        .clone()
                        .expect("bay inventory"),
                    *bay,
                )?
                .0
                {
                    return Err(crate::DriveOpError::new(
                        crate::DriveOpErrorKind::Inventory(crate::MoveError::new(
                            crate::MoveErrorKind::SourceEmpty { addr: *bay },
                        )),
                    ));
                }
            }
        }
        let cdb = lu::build_cdb_with_immed(load, immed);

        let command = if load {
            crate::motion::MotionCommand::Load(self.endpoint.durable_key().unwrap().clone())
        } else {
            crate::motion::MotionCommand::Unload(self.endpoint.durable_key().unwrap().clone())
        };
        let authority = lock_drive_shared(&self.shared).motion_authority.clone();
        let context = self.motion_context.clone();
        let admission_error = |error: String| {
            if load {
                crate::DriveOpErrorKind::LoadAdmission(error)
            } else {
                crate::DriveOpErrorKind::UnloadAdmission(error)
            }
        };
        // A ready-transition notice rejects the LOAD without executing it.
        // Keep caller admission once-only, but close and renew the intent per CDB.
        let mut admitted = false;
        let mut resends = 0;
        loop {
            let mut ticket = None;
            let result = self.issue_drive_control_with_admission(
                &cdb,
                op,
                TimeoutClass::LoadUnload,
                &mut || {
                    if !admitted {
                        admit().map_err(&admission_error)?;
                        admitted = true;
                    }
                    if let Some(authority) = &authority {
                        authority
                            .ensure_motion_allowed()
                            .map_err(crate::DriveOpErrorKind::MotionAuthority)?;
                        ticket = Some(
                            authority
                                .intent(&command, &context)
                                .map_err(crate::DriveOpErrorKind::MotionAuthority)?,
                        );
                    }
                    Ok(())
                },
            );
            if let (Some(authority), Some(ticket)) = (&authority, ticket) {
                if let Err(error) = &result {
                    authority
                        .failed(ticket, &error.completion_evidence())
                        .map_err(|error| {
                            DriveOpError::new(crate::DriveOpErrorKind::MotionAuthority(error))
                        })?;
                } else {
                    let readiness_owned = load
                        && context.load_confirmation == crate::motion::LoadConfirmation::Readiness;
                    self.pending_motion.push(crate::motion::PendingMotion {
                        command,
                        context,
                        ticket,
                        evidence: crate::outcome::CompletionEvidence::success(),
                    });
                    if !readiness_owned {
                        self.confirm_pending_motion(ticket)?;
                    }
                    return result;
                }
            }
            let retry = load
                && resends < 2
                && result.as_ref().err().is_some_and(|error| {
                    matches!(&error.kind, crate::DriveOpErrorKind::ScsiError(_))
                        && error
                            .completion_evidence()
                            .current_sense()
                            .is_some_and(|sense| {
                                changer_ready::ready_transition(sense.key, sense.asc, sense.ascq)
                            })
                });
            if !retry {
                return result;
            }
            resends += 1;
        }
    }

    /// Close this readiness owner's successful LOADs using the actual probe.
    /// The pending immutable context supplies the same operation as the intent.
    pub fn complete_readiness_loads(
        &mut self,
        observed: &crate::MediaReadiness,
        limit: std::time::Duration,
    ) -> Result<(), crate::motion::MotionAuthorityError> {
        if !observed.is_ready() {
            return Ok(());
        }
        let Some(authority) = lock_drive_shared(&self.shared).motion_authority.clone() else {
            return Ok(());
        };
        let pending: Vec<_> = self
            .pending_motion
            .iter()
            .filter(|pending| {
                pending.context.load_confirmation == crate::motion::LoadConfirmation::Readiness
                    && matches!(pending.command, crate::motion::MotionCommand::Load(_))
            })
            .cloned()
            .collect();
        for pending in pending {
            authority.confirm_readiness(&pending, observed, limit)?;
            self.pending_motion
                .retain(|candidate| candidate.ticket != pending.ticket);
        }
        Ok(())
    }

    /// Record Unknown for this handle's parked readiness LOADs before abandoning their wait.
    /// A storage or evidence failure retains that LOAD and every remaining parked LOAD.
    pub fn abandon_readiness_loads(&mut self) -> Result<(), crate::motion::MotionAuthorityError> {
        let Some(authority) = lock_drive_shared(&self.shared).motion_authority.clone() else {
            return Ok(());
        };
        abandon_readiness_motion(&mut self.pending_motion, authority.as_ref())
    }

    /// Read the actual endpoint after a successful LOAD/UNLOAD. Bay observations
    /// use the shared changer transport; standalone observations require both
    /// TUR and READ POSITION, including matching no-medium responses.
    fn confirm_pending_motion(
        &mut self,
        ticket: crate::motion::MotionTicket,
    ) -> Result<(), DriveOpError> {
        let authority = lock_drive_shared(&self.shared)
            .motion_authority
            .clone()
            .expect("pending motion has an authority owner");
        let pending = self
            .pending_motion
            .iter()
            .find(|pending| pending.ticket == ticket)
            .expect("pending command exists")
            .clone();
        let observation = match self.endpoint.durable_key().expect("durable motion") {
            DriveKey::Bay { bay, .. } => {
                let bay = *bay;
                check_shared_elements_inner(
                    &self.shared,
                    self.baseline.as_deref().expect("library drive"),
                    &[bay],
                    true,
                    None,
                    true,
                )
                .map_err(|error| error.to_string())
                .map(|()| lock_drive_shared(&self.shared).inventory.clone())
            }
            DriveKey::Standalone { .. } => {
                let mut ready = self.test_unit_ready();
                // Clear one current medium-change/reset attention, then decide on
                // the second TUR without retrying another attention.
                if ready.as_ref().is_err_and(|error| {
                    matches!(
                        error.completion_evidence().current_sense(),
                        Some(remanence_scsi::DecodedSense {
                            key: 0x06,
                            asc: 0x28,
                            ascq: 0x00,
                            ..
                        }) | Some(remanence_scsi::DecodedSense {
                            key: 0x06,
                            asc: 0x29,
                            ..
                        })
                    )
                }) {
                    ready = self.test_unit_ready();
                }
                let position = self.position_report();
                match (&ready, &position) {
                    (Ok(()), Ok(position)) if !position.logical_object_number_unknown => Ok(None),
                    (Err(ready), Err(position)) if matches!(ready.kind, crate::TapeIoErrorKind::NoMedium)
                        && matches!(position.kind, crate::TapeIoErrorKind::NoMedium) => Ok(None),
                    // A known UNLOAD may settle with the cartridge still present but unthreaded.
                    (Err(ready), Err(position))
                        if matches!(pending.command, crate::motion::MotionCommand::Unload(_))
                            && matches!(
                                ready.completion_evidence().current_sense(),
                                Some(remanence_scsi::DecodedSense { key: 0x02, asc: 0x04, ascq: 0x02, .. })
                            ) && matches!(
                                position.completion_evidence().current_sense(),
                                Some(remanence_scsi::DecodedSense { key: 0x02, asc: 0x04, ascq: 0x02, .. })
                            ) => Ok(None),
                    _ => Err(format!("standalone TUR/READ POSITION did not establish inventory: {ready:?}; {position:?}")),
                }
            }
        };
        match observation {
            Ok(inventory) => {
                let result = if let Some(inventory) = inventory {
                    authority.confirm_inventory(&pending, &inventory)
                } else {
                    authority.confirm_standalone(&pending)
                };
                result.map_err(|error| {
                    DriveOpError::new(crate::DriveOpErrorKind::MotionAuthority(error))
                })?;
                self.pending_motion
                    .retain(|pending| pending.ticket != ticket);
                Ok(())
            }
            Err(message) => {
                authority.unconfirmed(&pending).map_err(|error| {
                    DriveOpError::new(crate::DriveOpErrorKind::MotionAuthority(error))
                })?;
                self.pending_motion
                    .retain(|pending| pending.ticket != ticket);
                Err(DriveOpError::new(crate::DriveOpErrorKind::MotionAuthority(
                    crate::motion::MotionAuthorityError {
                        message,
                        kind: crate::motion::MotionAuthorityFailure::EvidenceFailure,
                    },
                )))
            }
        }
    }

    fn issue_drive_control(
        &mut self,
        cdb: &[u8],
        op: AuditOp,
        timeout: TimeoutClass,
    ) -> Result<(), DriveOpError> {
        self.issue_drive_control_with_admission(cdb, op, timeout, &mut || Ok(()))
    }

    fn issue_drive_control_with_admission(
        &mut self,
        cdb: &[u8],
        op: AuditOp,
        timeout: TimeoutClass,
        admit: &mut dyn FnMut() -> Result<(), crate::DriveOpErrorKind>,
    ) -> Result<(), DriveOpError> {
        let mut context = self.transport.outcomes.context();
        context.partition = match self.endpoint().durable_key() {
            Some(crate::DriveKey::Bay { library_serial, .. }) => {
                crate::outcome::PartitionIdentity::Changer(library_serial.as_bytes().to_vec())
            }
            Some(crate::DriveKey::Standalone { drive_serial }) => {
                crate::outcome::PartitionIdentity::Standalone(drive_serial.as_bytes().to_vec())
            }
            None => crate::outcome::PartitionIdentity::Unknown,
        };
        let _context = self.transport.outcomes.scope(context);
        fire_audit(
            &mut lock_drive_shared(&self.shared).audit_hook,
            &AuditEvent::Started {
                subject: self.audit_subject(),
                operation: op,
                cdb,
                at: SystemTime::now(),
            },
        );
        self.transport.set_timeout_for(timeout);
        let started = Instant::now();
        let boundary = self
            .transport
            .outcomes
            .begin(crate::outcome::CommandClass::from_cdb(cdb));
        let mut result = self
            .transport
            .execute_none_nonmedia_with_admission(cdb, admit)
            .map_err(crate::DriveOpError::pending);
        self.transport
            .outcomes
            .finish_control(boundary, result.as_mut().err());
        if let Err(error) = &result {
            if !matches!(&error.kind, crate::DriveOpErrorKind::ScsiError(_)) {
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Refused {
                        subject: self.audit_subject(),
                        operation: op,
                        reason: "MotionAdmission",
                        at: SystemTime::now(),
                    },
                );
                return result;
            }
        }
        match result {
            Ok(()) => {
                let duration = started.elapsed();
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Finished {
                        subject: self.audit_subject(),
                        operation: op,
                        outcome: AuditOutcome::Success {
                            duration,
                            snapshot_patched: false,
                            dirty: false,
                        },
                        at: SystemTime::now(),
                    },
                );
                Ok(())
            }
            Err(error) => {
                let crate::DriveOpErrorKind::ScsiError(e) = &error.kind else {
                    unreachable!("control error kind")
                };
                #[cfg(target_os = "linux")]
                if let Some(sense) = error.completion_evidence().current_sense() {
                    if sense.key == 6 && sense.asc == 0x29 && matches!(sense.ascq, 0..=4 | 7) {
                        self.invalidate_for_reset_unit_attention();
                    }
                }
                // `DriveHandle` shares the parent `LibraryHandle`'s dirty
                // state, so completion-
                // unknown transport errors flip the parent dirty bit
                // directly. The audit event still carries the
                // `dirty: …` field for callers that consume the
                // audit stream independently of the snapshot.
                let classified = error.outcome().clone();
                let dirty = completion_unknown(&classified.evidence, e);
                if dirty {
                    self.mark_position_unknown();
                    lock_drive_shared(&self.shared)
                        .dirty
                        .mark(DirtyCause::CompletionUnknown);
                }
                let outcome = scsi_outcome(e, dirty);
                fire_audit(
                    &mut lock_drive_shared(&self.shared).audit_hook,
                    &AuditEvent::Finished {
                        subject: self.audit_subject(),
                        operation: op,
                        outcome,
                        at: SystemTime::now(),
                    },
                );
                Err(error)
            }
        }
    }
}

/// Fire the installed audit hook (if any) with `event`. Free function
/// rather than a method on [`LibraryHandle`] / [`DriveHandle`] so the
/// borrow checker can split the shared audit cell apart from the
/// serial fields that `AuditEvent` borrows from.
fn fire_audit(hook: &mut Option<AuditHook>, event: &AuditEvent<'_>) {
    let subject = match event {
        AuditEvent::Started { subject, .. }
        | AuditEvent::Finished { subject, .. }
        | AuditEvent::Refused { subject, .. }
        | AuditEvent::Warning { subject, .. } => subject,
    };
    if matches!(subject, crate::AuditSubject::Ephemeral) {
        return;
    }
    if let Some(h) = hook.as_mut() {
        h(event);
    }
}

/// Fire one [`AuditEvent::Warning`] per `RescanWarning`, in order.
/// Used by element checks, `rescan` and `refresh` to route reconciliation
/// observations to the audit log.
fn fire_warnings(
    hook: &mut Option<AuditHook>,
    library_serial: &str,
    operation: AuditOp,
    warnings: &[crate::error::RescanWarning],
) {
    for w in warnings {
        fire_audit(
            hook,
            &AuditEvent::Warning {
                subject: crate::AuditSubject::Library(library_serial),
                operation,
                warning: w.clone(),
                at: SystemTime::now(),
            },
        );
    }
}

/// Build an [`AuditOutcome::ScsiError`] from a [`ScsiError`], pulling
/// sense bytes when the variant carries them. Used by both
/// `move_medium` and `rescan` to keep the Finished-event construction
/// consistent.
fn scsi_outcome(err: &ScsiError, dirty: bool) -> AuditOutcome {
    let sense = match err {
        ScsiError::CheckCondition { sense, .. } => Some(sense.clone()),
        ScsiError::TransportError { sense, .. } => Some(sense.clone()),
        _ => None,
    };
    AuditOutcome::ScsiError {
        sense,
        summary: err.to_string(),
        dirty,
    }
}

/// True when a failed [`SgTransport::execute_none`] of a
/// state-changing CDB leaves the operation's completion state
/// **ambiguous** — i.e. the CDB may have actually executed on the
/// device side even though we don't know for sure. Callers use
/// this to decide whether to mark the cached snapshot dirty.
///
/// - [`ScsiError::TransportError`] — driver timeout, host adapter
///   reset, bus reset. Completion unknown; treat as dirty.
/// - [`ScsiError::Io`] — the ioctl itself failed (very rare). The
///   request usually never reached the device, but we can't
///   prove it; safer default is dirty.
/// - [`ScsiError::CheckCondition`] — known only with usable sense. Missing
///   key/ASC/ASCQ is not evidence that the command did not run; without those
///   captured fields the completion is unknown and the snapshot is dirty.
/// - [`ScsiError::UnexpectedStatus`] — the device returned a target
///   status such as BUSY/RESERVATION CONFLICT without a host/driver
///   failure. Completion known: command was not accepted. Not dirty.
/// - [`ScsiError::InvalidInput`] / `Truncated` / `InvalidResponse`
///   — pre-flight or post-flight parse failures. Not dirty.
fn completion_unknown(evidence: &crate::outcome::CompletionEvidence, error: &ScsiError) -> bool {
    match error {
        ScsiError::TransportError { .. } | ScsiError::Io(_) => true,
        ScsiError::CheckCondition { .. } => evidence.decoded.is_none(),
        ScsiError::UnexpectedStatus { .. }
        | ScsiError::Cancelled
        | ScsiError::InvalidInput(_)
        | ScsiError::HostCapacityRefused(_)
        | ScsiError::Truncated { .. }
        | ScsiError::InvalidResponse { .. } => false,
    }
}

/// Preserve the composed-operation dirty rule while reading captured evidence only.
fn drive_completion_unknown(error: &DriveOpError) -> bool {
    match &error.kind {
        crate::DriveOpErrorKind::ScsiError(raw) => {
            completion_unknown(&error.outcome().evidence, raw)
        }
        _ => false,
    }
}

/// Fire an [`AuditEvent::Refused`] whose `reason` is the variant name
/// of the [`MoveError`] that caused the refusal.
fn fire_refused(hook: &mut Option<AuditHook>, library_serial: &str, op: AuditOp, err: &MoveError) {
    let reason: &'static str = match err {
        crate::MoveError {
            kind: crate::MoveErrorKind::Admission(_) | crate::MoveErrorKind::MotionAuthority(_),
            ..
        } => "Admission",
        crate::MoveError {
            kind: crate::MoveErrorKind::AddressUnknown { .. },
            ..
        } => "AddressUnknown",
        crate::MoveError {
            kind: crate::MoveErrorKind::SourceEmpty { .. },
            ..
        } => "SourceEmpty",
        crate::MoveError {
            kind: crate::MoveErrorKind::DestinationFull { .. },
            ..
        } => "DestinationFull",
        crate::MoveError {
            kind: crate::MoveErrorKind::SameElement { .. },
            ..
        } => "SameElement",
        crate::MoveError {
            kind: crate::MoveErrorKind::DriveBayUnresolved { .. },
            ..
        } => "DriveBayUnresolved",
        crate::MoveError {
            kind: crate::MoveErrorKind::DriveBayMissingDevice { .. },
            ..
        } => "DriveBayMissingDevice",
        crate::MoveError {
            kind: crate::MoveErrorKind::DerivedDriveBay { .. },
            ..
        } => "DerivedDriveBay",
        crate::MoveError {
            kind: crate::MoveErrorKind::ScsiError(_),
            ..
        } => "ScsiError",
        crate::MoveError {
            kind: crate::MoveErrorKind::InventoryChanged { .. },
            ..
        } => "InventoryChanged",
        crate::MoveError {
            kind: crate::MoveErrorKind::NotReady { .. },
            ..
        } => "NotReady",
    };
    fire_audit(
        hook,
        &AuditEvent::Refused {
            subject: crate::AuditSubject::Library(library_serial),
            operation: op,
            reason,
            at: SystemTime::now(),
        },
    );
}

impl Library {
    /// Open a [`LibraryHandle`] against this library's cached device.
    /// Linux-only convenience that uses [`LinuxSgTransport`] internally.
    ///
    /// See `Library::open_with` for the testable form (and for
    /// platforms that need a custom transport).
    ///
    /// [`LinuxSgTransport`]: crate::transport::LinuxSgTransport
    #[cfg(target_os = "linux")]
    pub fn open(&self, policy: &dyn AccessPolicy) -> Result<LibraryHandle, OpenError> {
        use crate::transport::LinuxSgTransport;
        // Read/write — this is the state-changing handle path. The
        // Layer 2b primitives (MOVE MEDIUM, INIT ELEMENT STATUS,
        // PREVENT/ALLOW, LOAD/UNLOAD) are all SG_DXFER_NONE, but the
        // Linux SG layer requires write access on the fd before it
        // will authorise several of them. open_rw refuses early
        // rather than letting the first state-changing CDB
        // surprise-fail with EACCES. Capability checks
        // (CAP_SYS_RAWIO) are a separate gate — see INSTALL.md
        // "Host privileges".
        self.open_with(policy, |path| {
            LinuxSgTransport::open_rw(path)
                .map(|t| Box::new(t) as Box<dyn SgTransport>)
                .map_err(|e| IoErrorKind::from(&e))
        })
    }

    /// Open a [`LibraryHandle`] using a caller-provided transport
    /// factory. This is the testable form: pass a closure that returns
    /// a [`FixtureTransport`] (or any other `SgTransport`) so the open
    /// flow can be exercised without touching `/dev/sg*`.
    ///
    /// [`FixtureTransport`]: crate::transport::FixtureTransport
    pub fn open_with<F>(
        &self,
        policy: &dyn AccessPolicy,
        mut transport_for: F,
    ) -> Result<LibraryHandle, OpenError>
    where
        F: FnMut(&Path) -> Result<Box<dyn SgTransport>, IoErrorKind> + 'static,
    {
        // -- 1. Policy: library on the allowlist? ---------------------
        if !policy.allows(&self.serial) {
            return Err(OpenError::NotAllowed {
                serial: self.serial.clone(),
            });
        }

        // -- 2. Derived-identity bays require explicit opt-in ---------
        // Refuse to even open the handle if any drive in this library
        // has a topology-derived identity AND the policy hasn't said
        // "yes, that's fine for this library." Drive-level state
        // changes are gated separately in Layer 2b, but the design
        // doc treats this as a library-acquisition concern too — the
        // operator should not be able to forget that a library has
        // unsafe drive mappings.
        if !policy.allows_derived_drive_identity(&self.serial) {
            for bay in &self.drive_bays {
                if let Some(installed) = &bay.installed {
                    if matches!(installed.identity_source, IdentitySource::Derived) {
                        return Err(OpenError::DerivedIdentityNotOptedIn {
                            serial: installed.serial.clone(),
                        });
                    }
                }
            }
        }

        // -- 3. Open transport ----------------------------------------
        let mut transport =
            transport_for(&self.changer_sg).map_err(|cause| OpenError::DeviceUnavailable {
                path: self.changer_sg.clone(),
                cause,
            })?;

        // -- 4. Identity revalidation: standard INQUIRY + VPD 0x80 ----
        // Standard INQUIRY first: the device behind the cached
        // /dev/sgN must still be a medium changer. A different SCSI
        // device type sitting at the same path (a tape drive after
        // hot-plug, or a disk after pass-through reordering) is just
        // as bad as a different changer — refuse with IdentityChanged.
        let inq = revalidate_inquiry(transport.as_mut())?;
        if !matches!(inq.device_type, DeviceType::MediumChanger) {
            return Err(OpenError::IdentityChanged {
                path: self.changer_sg.clone(),
                expected: self.serial.clone(),
                // Stand-in payload — the new device isn't a changer at
                // all, so there's no meaningful serial to surface.
                actual: None,
            });
        }
        let actual_serial = revalidate_serial(transport.as_mut())?;
        if actual_serial.as_deref() != Some(self.serial.as_str()) {
            return Err(OpenError::IdentityChanged {
                path: self.changer_sg.clone(),
                expected: self.serial.clone(),
                actual: actual_serial,
            });
        }

        let transport = Arc::new(Mutex::new(transport));
        let shared = Arc::new(Mutex::new(DriveShared {
            inventory: Some(self.clone()),
            changer_transport: Some(transport.clone()),
            ..DriveShared::default()
        }));
        let changer = ChangerHandle {
            baseline: DriveBaseline::from_library(self),
            motion_context: Default::default(),
            pending_motion: Vec::new(),
            library: self.clone(),
            transport,
            shared,
            ready_wait: changer_ready::ChangerReadyWait::default(),
            refresh_transport_full: false,
        };

        Ok(LibraryHandle {
            baseline_fixed: AtomicBool::new(false),
            changer,
            transport_factory: Box::new(transport_for),
            handed_off_motion: std::collections::HashMap::new(),
        })
    }
}

/// Reissue standard INQUIRY against the open transport. Hard-errors
/// bubble as `OpenError::ScsiError`; the caller is expected to inspect
/// `device_type` and refuse if it's no longer a medium changer.
fn revalidate_inquiry(transport: &mut dyn SgTransport) -> Result<Inquiry, ScsiError> {
    let cdb = inquiry::build_cdb(inquiry::ALLOC_LEN);
    let mut buf = vec![0u8; inquiry::ALLOC_LEN as usize];
    let n = transport.execute_in(&cdb, &mut buf)?.bytes_transferred as usize;
    Inquiry::parse(&buf[..n])
}

/// Reissue INQUIRY VPD 0x80 against the open transport. SCSI-layer
/// errors bubble as `OpenError::ScsiError`; a malformed VPD response
/// is treated as "we can't confirm identity" — the caller turns that
/// into `IdentityChanged { actual: None }`.
fn revalidate_serial(transport: &mut dyn SgTransport) -> Result<Option<String>, ScsiError> {
    let cdb = inquiry::build_cdb_vpd(vpd::PAGE_UNIT_SERIAL, vpd::ALLOC_LEN);
    let mut buf = vec![0u8; vpd::ALLOC_LEN as usize];
    let n = transport.execute_in(&cdb, &mut buf)?.bytes_transferred as usize;
    Ok(UnitSerial::parse(&buf[..n])
        .ok()
        .map(|us| us.as_str().to_string()))
}

// =====================================================================
//  Tests — drive each gate independently
// =====================================================================

#[cfg(test)]
mod changer_evidence_tests;
#[cfg(test)]
mod tests;

impl DriveHandle {
    /// Latest changer inventory, including observations from a refused unload.
    pub fn observed_library(&self) -> Option<Library> {
        lock_drive_shared(&self.shared).inventory.clone()
    }

    /// Passive verification context shared by every raw adapter on this drive.
    pub fn verification_context(&self) -> crate::verification_io::VerificationContext {
        self.transport.verification.clone()
    }
    /// Collect all verification dispatches until the returned session ends.
    pub fn begin_verification_io(&self) -> crate::verification_io::VerificationIoSession {
        self.verification_context().begin()
    }
}

/// Compare identities before occupancy and tags. Adopt observations even on refusal.
fn check_shared_elements(
    shared: &Arc<Mutex<DriveShared>>,
    baseline: &DriveBaseline,
    addresses: &[u16],
    check_identity: bool,
    unload: Option<AuditOp>,
) -> Result<(), MoveError> {
    check_shared_elements_inner(shared, baseline, addresses, check_identity, unload, false)
}

/// Confirmation permits a missing serial; pre-command checks require it.
fn check_shared_elements_inner(
    shared: &Arc<Mutex<DriveShared>>,
    baseline: &DriveBaseline,
    addresses: &[u16],
    check_identity: bool,
    unload: Option<AuditOp>,
    allow_missing: bool,
) -> Result<(), MoveError> {
    if addresses.is_empty() {
        return Ok(());
    }
    let (transport, expected) = {
        let state = lock_drive_shared(shared);
        match (state.changer_transport.clone(), state.inventory.clone()) {
            (Some(transport), Some(inventory)) => (transport, inventory),
            _ => {
                return Err(crate::MoveError::new(
                    crate::MoveErrorKind::InventoryChanged {
                        addr: addresses[0],
                        expected: "a changer inventory for this handle".into(),
                        found: "no changer transport shared with this handle".into(),
                    },
                ))
            }
        }
    };
    let data = changer_ready::finish_element_status(
        transport.lock().unwrap_or_else(|e| e.into_inner()).as_mut(),
    )
    .inspect_err(|_| {
        lock_drive_shared(shared)
            .dirty
            .mark(DirtyCause::CompletionUnknown)
    })?;
    let (mut found, warnings) = ops::reconcile(&expected, data.clone()).map_err(|err| {
        lock_drive_shared(shared)
            .dirty
            .mark(DirtyCause::CompletionUnknown);
        crate::MoveError::new(crate::MoveErrorKind::InventoryChanged {
            addr: addresses[0],
            expected: "known element layout".into(),
            found: err.to_string(),
        })
    })?;
    baseline.observe(&data);
    let mut refusal = if check_identity {
        baseline.check(&found, addresses, allow_missing).err()
    } else {
        None
    };
    let prior = lock_drive_shared(shared)
        .inventory
        .clone()
        .unwrap_or_else(|| expected.clone());
    baseline.retain_missing(&prior, &mut found);
    lock_drive_shared(shared).inventory = Some(found.clone());
    if !warnings.is_empty() {
        fire_warnings(
            &mut lock_drive_shared(shared).audit_hook,
            &expected.serial,
            AuditOp::Rescan,
            &warnings,
        );
    }
    if let (Some(op), Some(error)) = (unload, &refusal) {
        fire_refused(
            &mut lock_drive_shared(shared).audit_hook,
            &expected.serial,
            op,
            error,
        );
    }
    for &addr in addresses {
        let old = element_state(&expected, addr)?;
        let new = element_state(&found, addr)?;
        if old != new {
            tracing::warn!(element = addr, expected = ?old, found = ?new, "element inventory changes; command refused");
            if refusal.is_none() {
                refusal = Some(crate::MoveError::new(
                    crate::MoveErrorKind::InventoryChanged {
                        addr,
                        expected: format!("{old:?}"),
                        found: format!("{new:?}"),
                    },
                ));
            }
        }
    }
    refusal.map_or(Ok(()), Err)
}

/// Read occupancy separately from a possibly unreadable barcode.
fn element_state(library: &Library, addr: u16) -> Result<(bool, Option<String>), MoveError> {
    if let Some(bay) = library
        .drive_bays
        .iter()
        .find(|bay| bay.element_address == addr)
    {
        return Ok((bay.loaded, bay.loaded_tape.clone()));
    }
    if let Some(slot) = library
        .slots
        .iter()
        .find(|slot| slot.element_address == addr)
    {
        return Ok((slot.full, slot.cartridge.clone()));
    }
    if let Some(port) = library
        .ie_ports
        .iter()
        .find(|port| port.element_address == addr)
    {
        return Ok((port.full, port.cartridge.clone()));
    }
    Err(crate::MoveError::new(
        crate::MoveErrorKind::AddressUnknown {
            library: library.serial.clone(),
            addr,
        },
    ))
}
