//! Shared production ownership of typed library authority and its projection.
//! Producers call LibraryAuthority methods with a frozen native view. Durable
//! applications are delivered in fold order after all append/view locks drop;
//! a refused candidate still forwards AppliedBeforeRefusal. Storage failures
//! latch motion for this process, independently of later native session endings.
use crate::{
    authority_manifest::AuthorityManifest,
    library_log::{
        self as lib,
        native_view::NativeTapeView,
        store::{Clock, Origin, StoreError, UuidSource},
        AuthorityError, AuthorityReceipt, LibraryAuthority, TapeView,
    },
    projector::{
        apply::{ApplyError, ApplyPath, AuthorityRecord},
        thread::{ProjectionClient, ProjectionResult},
    },
    StateError, StateLockGuard, StatePaths,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

/// Error text of the 32-L1 refusal of a tape-log tail repair. The text starts with the code.
pub const TAIL_REPAIR_DEFERRED: &str =
    "TailRepairDeferred: repairing a tape-log tail is deferred; nothing was repaired or changed";

/// Select the earliest active Write fence on this tape without acquiring locks.
fn first_pool_rule_write_fence(fold: &lib::LibraryFold, uuid: lib::Id) -> Option<u64> {
    fold.active_tape_fences(&uuid)
        .find(|(_, raise)| raise.kind == lib::FenceKind::Write)
        .map(|(sequence, _)| sequence)
}

/// Live authority facts for one tape in a whole-stretch copy sample.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyStanding {
    /// The fold knows the tape and it has not been retired.
    pub live: bool,
    /// An active fence of any kind targets this tape incarnation.
    pub fenced: bool,
    /// A native reference contradicts the library history.
    pub contradicted: bool,
    /// Projection of this tape's native log lags.
    pub lagging: bool,
    /// A catalogue writer marked this tape for catch-up.
    pub dirty_tape: bool,
    /// The shared library projection needs catch-up.
    pub projection_dirty: bool,
    /// A pending record names this tape, its live label or the changer.
    pub pending: bool,
}

/// Share the exact tape-incarnation selector with recovery admission.
fn current_tape_fences<'a>(
    fold: &'a lib::LibraryFold,
    tape: &'a lib::Id,
) -> impl Iterator<Item = (u64, &'a lib::FenceRaised)> + 'a {
    let identity = fold.tapes.get(tape).map(|state| state.tape);
    fold.active_tape_fences(tape).filter(move |(_, raise)| {
        identity.is_some_and(|id| raise.scope == lib::FenceScope::Tape(id))
    })
}

fn tape_contradicted(fold: &lib::LibraryFold, uuid: lib::Id) -> bool {
    fold.contradicted(lib::TapeRef {
        uuid,
        incarnation: 1,
    })
}

/// Capture potential matches now. Only the repaired tape and the selected
/// copies count once the catalogue and authority facts have been combined.
fn pending_for_tape(fold: &lib::LibraryFold, tape: lib::Id) -> bool {
    use lib::fold::Scope;
    let label = fold
        .tapes
        .get(&tape)
        .filter(|state| !state.retired)
        .and_then(|state| state.label.as_ref());
    fold.pending.iter().any(|record| {
        record.key.as_ref().is_some_and(|at| at.tape.uuid == tape)
            || record.scope.iter().any(|scope| match scope {
                Scope::Tape(id) => *id == tape,
                Scope::Label(name) => Some(name) == label,
                Scope::Library(_) => true,
                Scope::Drive(_)
                | Scope::Endpoint(_)
                | Scope::Operation(_)
                | Scope::Alarm(_)
                | Scope::Config
                | Scope::CleaningRun(_) => false,
            })
    })
}

/// The operation a set of active tape-I/O fences may permit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapeIoPass {
    /// Motion may pass append-refusal and suffix-contradiction write fences.
    Motion,
    /// Reads may pass only append-refusal write fences.
    Read,
}

/// Typed errors retain the distinction between semantic refusal and authority
/// storage failure needed by continuation-LOAD compensation.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// Library append refused or failed; inspect this cause before compensating.
    #[error(transparent)]
    Authority(#[from] AuthorityError),
    /// Durable authority exists but SQL catch-up failed.
    #[error(transparent)]
    Projection(#[from] ApplyError),
    /// Namespace, lease, worker or native evidence failure.
    #[error(transparent)]
    State(#[from] StateError),
    /// A prior storage failure forbids all subsequent motion in this process.
    #[error("library authority failed; motion is fenced until startup reconciliation")]
    MotionFenced,
    /// Both results matter: never hide an authority storage failure behind SQL.
    #[error("{authority}; projecting its applied prefix also failed: {projection}")]
    AuthorityAndProjection {
        /// Original typed append failure.
        authority: AuthorityError,
        /// Failure forwarding the durable applied prefix.
        projection: Box<RuntimeError>,
    },
}
/// Ruling 34's verification modes, one bit per check. A bit records that the check ran,
/// not what it found; the mask is nonzero and bits 7 to 31 are zero.
pub mod verification_modes {
    /// The five terminal components (replicas A, B and C, separations AB and BC) were validated.
    pub const TERMINAL_INDEX: u32 = 1 << 0;
    /// Every physical prefix row was read, and `verified_prefix_record_count` is present.
    pub const PHYSICAL_PREFIX: u32 = 1 << 1;
    /// The REM-PARITY 2.2 protected-content walk ran.
    pub const PROTECTED_CONTENT: u32 = 1 << 2;
    /// `replica_health` was evaluated: no replica entry is a placeholder.
    pub const REPLICAS: u32 = 1 << 3;
    /// `separation_health` was evaluated.
    pub const SEPARATIONS: u32 = 1 << 4;
    /// `measured_eod_lba` came from the drive.
    pub const EOD_MEASURED: u32 = 1 << 5;
    /// `verification_basis` is `bot_structural_recovery` and `recovery_inventory` is attached.
    pub const BOT_RECOVERY: u32 = 1 << 6;
}

/// What a verification's producer decides about its verdict. The runtime adds
/// the operation and the tape identity under its dispatch lease
/// (`LibraryRuntime::record_verification_verdict`); it records the native
/// reference it is given and never reads one itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerdictFacts {
    /// The tape's native reference as it stood when the verification ran, captured while
    /// the verification still held the tape (D-2b-3). `None` means the tape had no native
    /// reference then; a write after the capture does not change it (D-W-7).
    pub native_reference: Option<lib::TapeAt>,
    /// Terminal outcome, one of proto states 2, 3 and 4.
    pub outcome: lib::VerificationOutcome,
    /// The unprotected tail (`w < t`), when the verification's own result gives one.
    pub unprotected: Option<lib::Unprotected>,
    /// Checks that ran: the nonzero seven-bit mask of ruling 34.
    pub modes: u32,
    /// Digest of the verified terminal edition, absent for `RecoveryRequired`.
    pub edition_digest: Option<lib::Hash>,
}
/// What a recorded refusal (`LibraryRuntime::record_refusal`) is about, as the `Diagnostic`
/// record names it. `subject_kind` is the variant's lower-case name, and `subject_id` is the
/// hyphenated UUID of the thing named, when the request names one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalSubject {
    /// A tape, when the request names one (`tape`).
    Tape(Option<lib::Id>),
    /// A drive (`drive`).
    Drive(lib::Id),
    /// An operation (`operation`).
    Operation(lib::Id),
    /// The library as a whole, with no identifier: `library` and no `subject_id`.
    Library,
}
impl RefusalSubject {
    fn fields(self) -> (&'static str, Option<lib::Id>) {
        match self {
            Self::Tape(id) => ("tape", id),
            Self::Drive(id) => ("drive", Some(id)),
            Self::Operation(id) => ("operation", Some(id)),
            Self::Library => ("library", None),
        }
    }
}
struct WallClock;
impl Clock for WallClock {
    fn now(&self) -> u64 {
        u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos()).unwrap_or(0)
    }
}
struct FreshUuids;
impl UuidSource for FreshUuids {
    fn next(&self, _: u64) -> lib::Id {
        *uuid::Uuid::new_v4().as_bytes()
    }
}

struct NativeIdentityView(NativeTapeView);
impl lib::authority::FinalizationView for NativeIdentityView {
    fn committed_instance_count(&self, tape: lib::TapeRef) -> u64 {
        self.0
            .snapshots()
            .find(|s| s.header().tape_uuid == tape.uuid)
            .map_or(0, |s| s.summary().object_count)
    }
    fn finalization_blocks_change(&self, tape: lib::TapeRef) -> bool {
        self.0
            .snapshots()
            .find(|s| s.header().tape_uuid == tape.uuid)
            .is_some_and(|s| {
                let summary = s.summary();
                summary.seal_due.is_some() || summary.finalization.is_some() && !summary.sealed
            })
    }
}

/// Cloneable process-lifetime authority capability. All peers share one writer,
/// native view and sticky motion fence; it does not open an audit writer.
#[derive(Clone)]
pub struct LibraryRuntime(Arc<Inner>);
/// A failed tape apply, retained until projection reaches its frozen prefix.
struct ProjectionLag {
    error: String,
    last_closed_sequence: u64,
}
type MotionReconcileNotifier = Arc<dyn Fn(&str) + Send + Sync>;

/// The contiguous library projection and the native prefixes copied to SQL.
#[derive(Default)]
struct Stamp {
    library: u64,
    tapes: BTreeMap<lib::Id, Part>,
    view: u64,
    fenced: BTreeSet<lib::Id>,
}

impl Stamp {
    /// A missing identity result is always a difference, including two errors.
    fn matches(&self, tape: lib::Id, native: &crate::tape_log::snapshot::Snapshot) -> bool {
        Part::of(native).is_some_and(|part| self.tapes.get(&tape) == Some(&part))
    }
}

/// Identity is captured with the snapshot, so comparing parts performs no I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Part {
    identity: Option<(u64, u64)>,
    last_closed_sequence: u64,
    closed_end: u64,
}
impl Part {
    fn of(snapshot: &crate::tape_log::snapshot::Snapshot) -> Option<Self> {
        Some(Self {
            identity: snapshot.file_identity().ok()?,
            last_closed_sequence: snapshot.summary().last_closed_sequence,
            closed_end: snapshot.summary().closed_end,
        })
    }
}

struct Inner {
    authority: LibraryAuthority,
    view: Mutex<NativeTapeView>,
    // This dispatch lock orders append receipts and projection submissions; it
    // is not a tape lock or LibraryAuthority's append lock.
    dispatch: Mutex<()>,
    // A leaf lock under dispatch: only take, install or update; never project under it.
    stamp: Mutex<Option<Stamp>>,
    // Leaf under the core or dispatch: never take another lock or do I/O while held.
    dirty_tapes: Mutex<BTreeSet<lib::Id>>,
    // Process-local intent ownership. Lock only under dispatch; transport comes first.
    owned_motion: Mutex<std::collections::BTreeMap<u64, Vec<lib::fold::Scope>>>,
    motion_reconcile_notifier: Mutex<Option<MotionReconcileNotifier>>,
    projector: ProjectionClient,
    manifest: AuthorityManifest,
    motion_fenced: AtomicBool,
    projection_dirty: AtomicBool,
    projection_lag: Mutex<std::collections::BTreeMap<lib::Id, ProjectionLag>>,
    #[cfg(any(test, feature = "fixtures"))]
    source_projection_lag: Mutex<Vec<std::time::Duration>>,
    #[cfg(test)]
    native_projection_waiters: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    native_projection_high_water: std::sync::atomic::AtomicUsize,
    ack_progress: Mutex<std::collections::BTreeMap<lib::Id, (u64, u64)>>,
    #[cfg(test)]
    ack_frames_checked: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    library_passes: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    refold_scans: std::sync::atomic::AtomicUsize,
}
impl std::fmt::Debug for LibraryRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibraryRuntime")
            .field("manifest", &self.0.manifest)
            .field("motion_fenced", &self.motion_fenced())
            .finish_non_exhaustive()
    }
}
fn store_failure(error: &AuthorityError) -> bool {
    match error {
        AuthorityError::AppliedBeforeRefusal { error, .. } => store_failure(error),
        AuthorityError::Store(
            StoreError::Fold(_)
            | StoreError::FinalizationInProgress(_)
            | StoreError::TapeHoldsCommittedInstances { .. },
        ) => false,
        AuthorityError::Store(_) => true,
        _ => false,
    }
}
/// Per owed tape, the reconciliation disposition and its existing skip reason.
pub(crate) type ReconciliationSummary = Vec<(lib::Id, &'static str)>;

/// Respond to every completed evidence replacement before releasing dispatch,
/// including an owners-loop error, an append refusal, or unwinding from write.
struct IdentityReplacement<'a> {
    runtime: &'a LibraryRuntime,
    changes: Vec<(lib::Id, lib::native_view::AuthoritativeChange)>,
}
impl Drop for IdentityReplacement<'_> {
    fn drop(&mut self) {
        use lib::native_view::AuthoritativeChange;
        let refold = self.changes.iter().any(|(_, change)| {
            matches!(
                change,
                AuthoritativeChange::Removed
                    | AuthoritativeChange::ShorterPrefix
                    | AuthoritativeChange::ChangedPrefix
            )
        });
        if refold {
            // Establish recovery obligations before a refusal check or any scan.
            self.runtime
                .0
                .projection_dirty
                .store(true, Ordering::Release);
        }
        {
            let mut progress = self
                .runtime
                .0
                .ack_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (tape, change) in &self.changes {
                if !matches!(change, AuthoritativeChange::Unchanged) {
                    progress.remove(tape);
                }
            }
        }
        {
            let mut stamp = self
                .runtime
                .0
                .stamp
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(stamp) = stamp.as_mut() {
                for (tape, change) in &self.changes {
                    if !matches!(change, AuthoritativeChange::Unchanged) {
                        stamp.tapes.remove(tape);
                    }
                }
            }
        }
        if refold {
            let view = self
                .runtime
                .0
                .view
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let (scanned, refusal) = self.runtime.0.authority.refold_replaced_view(&view);
            #[cfg(test)]
            if scanned {
                self.runtime.0.refold_scans.fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(not(test))]
            let _ = scanned;
            if let Some(refusal) = refusal {
                self.runtime.0.motion_fenced.store(true, Ordering::Release);
                tracing::error!(?refusal, "replacement evidence fenced library motion");
            }
        }
    }
}

impl LibraryRuntime {
    /// Admit the bound namespaces under an existing state lease, probe every
    /// native log before library replay, then start the projector. No SQL or
    /// AuditEvent is used to manufacture library identities.
    pub fn open(
        paths: &StatePaths,
        fsync_diagnostics: bool,
        lease: Arc<StateLockGuard>,
    ) -> Result<Self, RuntimeError> {
        Self::open_reporting(paths, fsync_diagnostics, lease).map(|(runtime, _)| runtime)
    }

    /// Open once and retain the lost-fence dispositions for an operator recovery record.
    pub(crate) fn open_reporting(
        paths: &StatePaths,
        fsync_diagnostics: bool,
        lease: Arc<StateLockGuard>,
    ) -> Result<(Self, ReconciliationSummary), RuntimeError> {
        let manifest = AuthorityManifest::admit(paths, &lease)?;
        Self::open_bound_reporting(paths, fsync_diagnostics, lease, manifest)
    }

    /// The reset owner supplies its receipt-pinned manifest while the startup
    /// fence is still held. This cannot be called by external producers.
    pub(crate) fn open_bound_manifest(
        paths: &StatePaths,
        fsync_diagnostics: bool,
        lease: Arc<StateLockGuard>,
        manifest: AuthorityManifest,
    ) -> Result<Self, RuntimeError> {
        Self::open_bound_reporting(paths, fsync_diagnostics, lease, manifest)
            .map(|(runtime, _)| runtime)
    }

    fn open_bound_reporting(
        paths: &StatePaths,
        fsync_diagnostics: bool,
        lease: Arc<StateLockGuard>,
        manifest: AuthorityManifest,
    ) -> Result<(Self, ReconciliationSummary), RuntimeError> {
        let view = NativeTapeView::probe(manifest.tape_root(), &paths.sqlite_path)
            .map_err(|e| StateError::JournalReplayFailed(e.to_string()))?;
        let host = std::fs::read_to_string("/etc/machine-id")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unknown-host".into());
        let origin = Origin {
            host: host.trim().into(),
            pid: std::process::id(),
            build: env!("CARGO_PKG_VERSION").into(),
        };
        let authority = LibraryAuthority::open_bound(
            manifest.library_root(),
            manifest.library_uuid(),
            origin,
            Box::new(WallClock),
            Box::new(FreshUuids),
            fsync_diagnostics,
            &view,
            lease,
        )?;
        let snapshot = authority.snapshot()?;
        lib::session_ack::validate(&view, |applied| snapshot.replay(&view, applied))?;
        let projector = ProjectionClient::open(&paths.sqlite_path)?;
        let catalog_end = projector.reader()?.library_catalog_end()?;
        let log_end = authority.with_fold(|fold| fold.received_through);
        if catalog_end > log_end {
            let path = crate::ambiguity_recovery::shell_path(&paths.config_path);
            return Err(StateError::JournalReplayFailed(format!(
                "CatalogAheadOfLibraryLog: the catalog holds library records the library log does not (library log ends at record {log_end}, catalog at record {catalog_end}). Stop the service and run rem rebuild-catalog-from-journals --config {path}; it rebuilds the catalog, or lists what the catalog holds beyond the log and the way on."
            )).into());
        }
        let reconciliation = if lib::store::fence_reconcile_path(manifest.library_root())
            .try_exists()
            .map_err(|e| StateError::JournalReplayFailed(e.to_string()))?
        {
            native_fences::reconcile(&authority, &view)?
        } else {
            Vec::new()
        };
        let snapshot = authority.snapshot()?;
        let marks = projector.reader()?.tape_projection_marks()?;
        let raises = authority.with_fold(|fold| {
            native_floor::detect(
                fold,
                &marks,
                &view,
                &lib::native_view::NativePrefixDigests {
                    view: &view,
                    root: manifest.tape_root(),
                },
            )
        });
        let snapshot = if raises.is_empty() {
            snapshot
        } else {
            for raise in raises {
                authority.fence_raised(
                    raise,
                    lib::AuditActor::System,
                    lib::SourceLayer::Layer4,
                    &view,
                )?;
            }
            authority.snapshot()?
        };
        let report =
            projector.project_library(snapshot, Box::new(view.clone()), ApplyPath::Startup)?;
        // Library identities/assignments precede native sessions and terminal
        // state. Every native prefix was validated before either replay starts.
        let fenced = authority.with_fold(native_floor::fenced_tapes);
        let mut projection_lag = std::collections::BTreeMap::new();
        let mut stamp = Stamp {
            library: report.decided,
            tapes: BTreeMap::new(),
            view: view.mutations(),
            fenced: BTreeSet::new(),
        };
        for native in view.snapshots() {
            if fenced.contains(&native.header().tape_uuid) {
                stamp.fenced.insert(native.header().tape_uuid);
                continue;
            }
            let tape = native.header().tape_uuid;
            let last_closed_sequence = native.summary().last_closed_sequence;
            let part = Part::of(&native);
            let snapshot = crate::tape_log::authority::AuthoritySnapshot::new(native)?;
            match projector.project(
                AuthorityRecord::Tape(Box::new(snapshot)),
                ApplyPath::Startup,
            )? {
                ProjectionResult::Failed {
                    error: ApplyError::Catalog(error),
                    ..
                } if error.is_deferrable_projection_failure() => {
                    projection_lag.insert(
                        tape,
                        ProjectionLag {
                            error: error.to_string(),
                            last_closed_sequence,
                        },
                    );
                }
                ProjectionResult::Failed { error, .. } => {
                    projection_lag.remove(&tape);
                    return Err(error.into());
                }
                ProjectionResult::Applied(_) => {
                    projection_lag.remove(&tape);
                    if let Some(part) = part {
                        stamp.tapes.insert(tape, part);
                    }
                }
                ProjectionResult::Pending(_) => {
                    projection_lag.remove(&tape);
                }
            }
        }
        let ack_progress = view
            .snapshots()
            .map(|s| {
                (
                    s.header().tape_uuid,
                    (s.summary().last_closed_sequence, s.summary().closed_end),
                )
            })
            .collect();
        Ok((
            Self(Arc::new(Inner {
                #[cfg(test)]
                native_projection_waiters: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                native_projection_high_water: std::sync::atomic::AtomicUsize::new(0),
                ack_progress: Mutex::new(ack_progress),
                #[cfg(test)]
                ack_frames_checked: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                library_passes: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                refold_scans: std::sync::atomic::AtomicUsize::new(0),
                authority,
                view: Mutex::new(view),
                dispatch: Mutex::new(()),
                stamp: Mutex::new(Some(stamp)),
                dirty_tapes: Mutex::new(BTreeSet::new()),
                owned_motion: Mutex::new(std::collections::BTreeMap::new()),
                motion_reconcile_notifier: Mutex::new(None),
                projector,
                manifest,
                motion_fenced: AtomicBool::new(false),
                projection_dirty: AtomicBool::new(false),
                projection_lag: Mutex::new(projection_lag),
                #[cfg(any(test, feature = "fixtures"))]
                source_projection_lag: Mutex::new(Vec::new()),
            })),
            reconciliation,
        ))
    }

    /// Execute one typed writer call and forward its applications even when its
    /// candidate is refused. Never hold the native view or append lock while
    /// waiting for SQL. The dispatch lock preserves concurrent producer order.
    pub fn append(
        &self,
        write: impl FnOnce(&LibraryAuthority, &dyn TapeView) -> Result<AuthorityReceipt, AuthorityError>,
    ) -> Result<lib::Receipt, RuntimeError> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        self.append_locked(write)
    }

    /// Offline identity producers already own the exclusive state lease. Their
    /// finalization guard freezes native evidence under the same retained tape
    /// admission leases as the identity append. Dispatch alone is insufficient.
    pub(crate) fn append_identity(
        &self,
        owners: &[&crate::TapeAuthorityLease],
        write: impl FnOnce(
            &LibraryAuthority,
            &dyn TapeView,
            &dyn lib::authority::FinalizationView,
        ) -> Result<AuthorityReceipt, AuthorityError>,
    ) -> Result<lib::Receipt, RuntimeError> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        // Declared after dispatch so every exit responds before dispatch drops.
        let mut response = IdentityReplacement {
            runtime: self,
            changes: Vec::new(),
        };
        use crate::authority::TapeAuthorityView;
        let view = {
            let mut view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
            for owner in owners {
                let snapshot = owner.freeze()?.raw;
                let tape = snapshot.header().tape_uuid;
                let change = view
                    .replace_authoritative(snapshot)
                    .map_err(|e| StateError::JournalReplayFailed(e.to_string()))?;
                response.changes.push((tape, change));
            }
            view.clone()
        };
        // Drop marks before a dirty append's nested catch-up can use the replacement.
        {
            let mut progress = self
                .0
                .ack_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (tape, change) in &response.changes {
                if !matches!(change, lib::native_view::AuthoritativeChange::Unchanged) {
                    progress.remove(tape);
                }
            }
        }
        {
            let mut stamp = self.0.stamp.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(stamp) = stamp.as_mut() {
                for (tape, change) in &response.changes {
                    if !matches!(change, lib::native_view::AuthoritativeChange::Unchanged) {
                        stamp.tapes.remove(tape);
                    }
                }
            }
        }
        self.append_locked(|a, v| write(a, v, &NativeIdentityView(view)))
    }

    fn append_locked(
        &self,
        write: impl FnOnce(&LibraryAuthority, &dyn TapeView) -> Result<AuthorityReceipt, AuthorityError>,
    ) -> Result<lib::Receipt, RuntimeError> {
        if self.0.projection_dirty.load(Ordering::Acquire) {
            self.catch_up_locked()?;
        }
        let before = self.0.authority.with_fold(|fold| {
            (
                fold.received_through,
                fold.non_applications,
                fold.pending.len(),
            )
        });
        let result = {
            let view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
            write(&self.0.authority, &*view)
        };
        let after = self.0.authority.with_fold(|fold| {
            (
                fold.received_through,
                fold.non_applications,
                fold.pending.len(),
            )
        });
        #[cfg(any(test, feature = "fixtures"))]
        let durable_return = std::time::Instant::now();
        if result.as_ref().err().is_some_and(store_failure) {
            self.0.motion_fenced.store(true, Ordering::Release);
        }
        let applied = match &result {
            Ok(receipt) => receipt.applied.as_slice(),
            Err(AuthorityError::AppliedBeforeRefusal { applied, .. }) => applied.as_slice(),
            Err(_) => &[],
        };
        if applied.is_empty() && before == after {
            if let Ok(receipt) = &result {
                return Ok(receipt.receipt.clone());
            }
        }
        // Dirty before channel submission: any failed or lost response requires
        // replay of the durable prefix before the next producer can append.
        self.0.projection_dirty.store(true, Ordering::Release);
        let projection = (|| -> Result<(), RuntimeError> {
            let mut all_applied = true;
            let mut through = before.0;
            let mut contiguous = true;
            for record in applied {
                contiguous &= through.checked_add(1) == Some(record.sequence());
                through = record.sequence();
                match self.0.projector.project(
                    AuthorityRecord::Library(Box::new(record.clone())),
                    ApplyPath::Live,
                )? {
                    ProjectionResult::Applied(_) => (),
                    ProjectionResult::Pending(_) => all_applied = false,
                    ProjectionResult::Failed { error, .. } => return Err(error.into()),
                }
            }
            if all_applied && contiguous && through == after.0 {
                let mut stamp = self.0.stamp.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(stamp) = stamp.as_mut() {
                    if stamp.library == before.0 {
                        stamp.library = after.0;
                    }
                }
            }
            // No application may mean exclusion/contradiction, or resolution
            // without a new application. Publish the fold's status as well.
            if applied.is_empty() && result.is_ok() {
                self.catch_up_locked()?;
            }
            Ok(())
        })();
        #[cfg(any(test, feature = "fixtures"))]
        if result.is_ok() && !applied.is_empty() && projection.is_ok() {
            self.0
                .source_projection_lag
                .lock()
                .unwrap()
                .push(durable_return.elapsed());
        }
        match (result, projection) {
            (Ok(receipt), Ok(())) => {
                self.0.projection_dirty.store(false, Ordering::Release);
                Ok(receipt.receipt)
            }
            (Err(error), Ok(())) => {
                self.0
                    .projection_dirty
                    .store(before.0 != after.0, Ordering::Release);
                Err(error.into())
            }
            (Ok(_), Err(error)) => Err(error),
            (Err(authority), Err(projection)) => Err(RuntimeError::AuthorityAndProjection {
                authority,
                projection: Box::new(projection),
            }),
        }
    }

    /// Compare copied prefixes under dispatch, leaving no stamp on a failed catch-up.
    fn catch_up_locked(&self) -> Result<(), RuntimeError> {
        let snapshot = self.0.authority.snapshot()?;
        let prior = self
            .0
            .stamp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let empty = prior.is_none();
        let mut merged = prior.unwrap_or_default();
        let dirty = self.0.projection_dirty.load(Ordering::Acquire);
        let (received, pending) = self
            .0
            .authority
            .with_fold(|fold| (fold.received_through, !fold.pending.is_empty()));
        let library_needed = dirty || empty || merged.library != received || pending;
        let lagging: BTreeSet<_> = self
            .0
            .projection_lag
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect();
        let dirty_tapes_empty = self
            .0
            .dirty_tapes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        if !library_needed && lagging.is_empty() && dirty_tapes_empty {
            let unchanged = {
                let view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
                view.changed_since(merged.view)
                    .into_iter()
                    .chain(merged.fenced.iter().copied())
                    .all(|tape| {
                        view.snapshot(tape).is_none_or(|native| {
                            self.0
                                .authority
                                .with_fold(|fold| native_floor::fenced(fold, &tape))
                                || merged.matches(tape, native)
                        })
                    })
            };
            if unchanged {
                *self.0.stamp.lock().unwrap_or_else(|e| e.into_inner()) = Some(merged);
                return Ok(());
            }
        }
        let drained = {
            let mut tapes = self.0.dirty_tapes.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *tapes)
        };
        let to_project = {
            let view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
            let mut candidates: BTreeSet<_> = view
                .changed_since(merged.view)
                .into_iter()
                .chain(merged.fenced.iter().copied())
                .collect();
            if dirty || empty {
                candidates = view
                    .snapshots()
                    .map(|native| native.header().tape_uuid)
                    .collect();
            } else {
                candidates.extend(lagging.iter().copied());
            }
            candidates.extend(drained.iter().copied());
            merged.view = view.mutations();
            merged.fenced.clear();
            let mut to_project = Vec::new();
            for tape in candidates {
                let Some(native) = view.snapshot(tape) else {
                    merged.tapes.remove(&tape);
                    continue;
                };
                if self
                    .0
                    .authority
                    .with_fold(|fold| native_floor::fenced(fold, &tape))
                {
                    merged.fenced.insert(tape);
                    if drained.contains(&tape) {
                        merged.tapes.remove(&tape);
                    }
                } else if dirty
                    || drained.contains(&tape)
                    || lagging.contains(&tape)
                    || !merged.matches(tape, native)
                {
                    to_project.push(tape);
                }
            }
            to_project
        };
        let natives: Vec<_> = {
            let view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
            to_project
                .iter()
                .filter_map(|&tape| view.snapshot(tape).cloned())
                .collect()
        };
        let prefixes: Vec<_> = {
            let progress = self
                .0
                .ack_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            natives
                .into_iter()
                .filter_map(|native| {
                    let prior = progress.get(&native.header().tape_uuid).copied();
                    if prior.is_some_and(|(through, _)| {
                        through >= native.summary().last_closed_sequence
                    }) {
                        None
                    } else {
                        Some((native, prior))
                    }
                })
                .collect()
        };
        let checked = lib::session_ack::validate_new(prefixes.iter().cloned(), |applied| {
            let view = self
                .0
                .view
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            snapshot.replay(&view, applied)
        })?;
        {
            let mut progress = self
                .0
                .ack_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (native, _) in prefixes {
                progress.insert(
                    native.header().tape_uuid,
                    (
                        native.summary().last_closed_sequence,
                        native.summary().closed_end,
                    ),
                );
            }
        }
        #[cfg(test)]
        self.0
            .ack_frames_checked
            .fetch_add(checked, Ordering::Relaxed);
        #[cfg(not(test))]
        let _ = checked;
        if library_needed {
            let view = self
                .0
                .view
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            #[cfg(test)]
            self.0.library_passes.fetch_add(1, Ordering::Relaxed);
            merged.library = self
                .0
                .projector
                .project_library(snapshot, Box::new(view), ApplyPath::Live)?
                .decided;
        }
        for tape in to_project {
            let native = {
                let view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
                view.snapshot(tape).cloned()
            };
            let Some(native) = native else {
                merged.tapes.remove(&tape);
                continue;
            };
            let last_closed_sequence = native.summary().last_closed_sequence;
            let part = Part::of(&native);
            let snapshot = crate::tape_log::authority::AuthoritySnapshot::new(native)?;
            match self
                .0
                .projector
                .project(AuthorityRecord::Tape(Box::new(snapshot)), ApplyPath::Live)?
            {
                ProjectionResult::Applied(_) => {
                    self.0
                        .projection_lag
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&tape);
                    if let Some(part) = part {
                        merged.tapes.insert(tape, part);
                    } else {
                        merged.tapes.remove(&tape);
                    }
                }
                ProjectionResult::Failed {
                    error: ApplyError::Catalog(error),
                    ..
                } if error.is_deferrable_projection_failure() => {
                    self.0
                        .projection_lag
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(
                            tape,
                            ProjectionLag {
                                error: error.to_string(),
                                last_closed_sequence,
                            },
                        );
                    merged.tapes.remove(&tape);
                }
                ProjectionResult::Failed { error, .. } => {
                    self.0
                        .projection_lag
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&tape);
                    return Err(error.into());
                }
                ProjectionResult::Pending(_) => {
                    self.0
                        .projection_lag
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&tape);
                    merged.tapes.remove(&tape);
                }
            }
        }
        *self.0.stamp.lock().unwrap_or_else(|e| e.into_inner()) = Some(merged);
        self.0.projection_dirty.store(false, Ordering::Release);
        Ok(())
    }

    /// Full baseline catch-up retained for differential projection checks.
    #[cfg(test)]
    fn catch_up_oracle_locked(&self) -> Result<(), RuntimeError> {
        let snapshot = self.0.authority.snapshot()?;
        let view = self
            .0
            .view
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        lib::session_ack::validate(&view, |applied| snapshot.replay(&view, applied))?;
        *self
            .0
            .ack_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = view
            .snapshots()
            .map(|s| {
                (
                    s.header().tape_uuid,
                    (s.summary().last_closed_sequence, s.summary().closed_end),
                )
            })
            .collect();
        self.0
            .projector
            .project_library(snapshot, Box::new(view.clone()), ApplyPath::Live)?;
        let fenced = self.0.authority.with_fold(native_floor::fenced_tapes);
        for native in view.snapshots() {
            if fenced.contains(&native.header().tape_uuid) {
                continue;
            }
            let tape = native.header().tape_uuid;
            let last_closed_sequence = native.summary().last_closed_sequence;
            let snapshot = crate::tape_log::authority::AuthoritySnapshot::new(native)?;
            match self
                .0
                .projector
                .project(AuthorityRecord::Tape(Box::new(snapshot)), ApplyPath::Live)?
            {
                ProjectionResult::Failed {
                    error: ApplyError::Catalog(error),
                    ..
                } if error.is_deferrable_projection_failure() => {
                    self.0
                        .projection_lag
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(
                            tape,
                            ProjectionLag {
                                error: error.to_string(),
                                last_closed_sequence,
                            },
                        );
                }
                ProjectionResult::Failed { error, .. } => {
                    self.0
                        .projection_lag
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&tape);
                    return Err(error.into());
                }
                _ => {
                    self.0
                        .projection_lag
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&tape);
                }
            }
        }
        self.0.projection_dirty.store(false, Ordering::Release);
        Ok(())
    }

    /// Mark a direct catalogue write for the next catch-up; only insert under the leaf lock.
    pub(crate) fn mark_tape_dirty(&self, tape: lib::Id) {
        self.0
            .dirty_tapes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tape);
    }

    /// Fixture hook: models a lost or failed projection.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fixture_mark_projection_dirty(&self) {
        self.0.projection_dirty.store(true, Ordering::Release);
    }

    /// Replay actual records while deferring one native proof. The live
    /// queue then lasts until ordinary resolution or another refold.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fixture_hold_pending(&self, deferred: lib::TapeAt) -> Vec<lib::fold::PendingRecord> {
        struct Waiting(NativeTapeView, lib::TapeAt);
        impl lib::TapeView for Waiting {
            fn lookup(&self, at: &lib::TapeAt) -> Result<lib::TapeLookup, lib::FoldError> {
                if at == &self.1 {
                    Ok(lib::TapeLookup::NotYet)
                } else {
                    self.0.lookup(at)
                }
            }
        }
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        let view = self
            .0
            .view
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (scanned, refusal) = self
            .0
            .authority
            .refold_replaced_view(&Waiting(view, deferred));
        assert!(scanned && refusal.is_none(), "{refusal:?}");
        self.0.authority.with_fold(|fold| fold.pending.to_vec())
    }

    /// Recover a failed projection response from authority before admission.
    pub fn catch_up(&self) -> Result<(), RuntimeError> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        self.catch_up_locked()
    }

    /// Last deferrable catalog failure for this tape, if projection still lags.
    pub fn projection_lag(&self, tape: lib::Id) -> Option<String> {
        self.0
            .projection_lag
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&tape)
            .map(|lag| lag.error.clone())
    }

    /// Rebuild from the shared writer's immutable prefixes under dispatch
    /// ownership. No native path is reopened while its owner may hold a lease.
    pub(crate) fn rebuild_projection(
        &self,
        index: &mut crate::CatalogIndex,
    ) -> Result<crate::RebuildReport, RuntimeError> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        *self.0.stamp.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let snapshot = self.0.authority.snapshot()?;
        let view = {
            let mut view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
            view.discover_missing(self.0.manifest.tape_root(), index.path())
                .map_err(|e| StateError::JournalReplayFailed(e.to_string()))?;
            view.clone()
        };
        lib::session_ack::validate(&view, |applied| snapshot.replay(&view, applied))?;
        let mut received = std::collections::BTreeMap::new();
        let replay = snapshot
            .inspect(&view, &mut |_| Ok(()), &mut |record, receipt| {
                crate::rebuild_sources::observe_received(&mut received, record, receipt)
            })
            .map_err(AuthorityError::Store)?;
        let snapshot = if replay.refusal.is_none() {
            crate::rebuild_sources::rebuild_sources_complete(
                index,
                &received,
                replay.last_sequence,
                &[],
                None,
            )?;
            let marks = index.tape_projection_marks()?;
            for raise in native_floor::detect(
                &replay.fold,
                &marks,
                &view,
                &lib::native_view::NativePrefixDigests {
                    view: &view,
                    root: self.0.manifest.tape_root(),
                },
            ) {
                self.append_locked(|authority, view| {
                    authority.fence_raised(
                        raise,
                        lib::AuditActor::System,
                        lib::SourceLayer::Layer4,
                        view,
                    )
                })?;
            }
            self.0.authority.snapshot()?
        } else {
            snapshot
        };
        *self
            .0
            .ack_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = view
            .snapshots()
            .map(|s| {
                (
                    s.header().tape_uuid,
                    (s.summary().last_closed_sequence, s.summary().closed_end),
                )
            })
            .collect();
        let natives = view
            .snapshots()
            .map(crate::tape_log::authority::AuthoritySnapshot::new)
            .collect::<Result<Vec<_>, _>>()?;
        self.0.projection_dirty.store(true, Ordering::Release);
        let report =
            index.rebuild_typed_sources(|applied| snapshot.replay(&view, applied), &natives)?;
        self.0.projection_dirty.store(false, Ordering::Release);
        Ok(report)
    }

    /// Ruling 32-L1: the library log does not yet record a tail repair, so native
    /// repair refuses before it reads, replays, archives or writes anything. The
    /// CLI refuses earlier, before it opens state; this is the second line of
    /// defence and is unreachable from any production caller.
    pub(crate) fn repair_native(
        &self,
        _index: &mut crate::CatalogIndex,
        _tape: lib::TapeRef,
        _through: u64,
        _rebuild: bool,
    ) -> Result<crate::tape_log::store::RepairEvidence, RuntimeError> {
        Err(
            StateError::from(crate::tape_log::store::StoreError::Refused(
                TAIL_REPAIR_DEFERRED,
            ))
            .into(),
        )
    }

    /// Motion admission must check this before any CDB, including compensation.
    pub fn ensure_motion_allowed(&self) -> Result<(), RuntimeError> {
        if self.motion_fenced() {
            return Err(RuntimeError::MotionFenced);
        }
        if self.0.projection_dirty.load(Ordering::Acquire) {
            self.catch_up()?;
        }
        Ok(())
    }
    /// Process health/status can expose a storage failure even when no further
    /// alarm can be appended to the fenced log.
    pub fn motion_fenced(&self) -> bool {
        self.0.motion_fenced.load(Ordering::Acquire)
    }
    /// Stop this process after observed write uncertainty cannot be represented
    /// by the available durable source schema. This is health state, not a
    /// substitute for the missing durable quarantine evidence.
    pub fn fence_motion_after_evidence_failure(&self) {
        self.0.motion_fenced.store(true, Ordering::Release);
    }

    /// Release an operator-addressed tape fence through its source identity.
    /// Append refusals and suffix contradictions require physical tail recovery.
    pub fn release_tape_fence(
        &self,
        id: &str,
        acknowledgment: &str,
        force: bool,
        actor: lib::AuditActor,
    ) -> Result<Option<crate::TapeIoFenceRecord>, RuntimeError> {
        if acknowledgment.trim().is_empty() {
            return Err(
                StateError::ConfigInvalid("acknowledgment must not be empty".into()).into(),
            );
        }
        let sequence = id
            .strip_prefix("library:")
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| {
                StateError::ConfigInvalid("fence has no typed library source identity".into())
            })?;
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(fence) = self.0.authority.active_fence(sequence) {
            if let lib::FenceScope::Drive(lib::DriveKey::Standalone(drive)) = &fence.scope {
                let serial = drive.drive_serial.as_str();
                return Err(StateError::ConfigInvalid(format!(
                    "fence library:{sequence} holds standalone drive {serial}; stop the daemon and run `rem tape quarantine release library:{sequence} --device PATH --allow-device {serial} --ack TEXT` as a standalone command"
                )).into());
            }
            if !matches!(fence.scope, lib::FenceScope::Tape(_)) {
                return Err(StateError::ConfigInvalid("fence is not tape-scoped".into()).into());
            }
            match fence.cause {
                lib::FenceCause::SessionSuffixContradiction => {
                    return Err(StateError::ConfigInvalid(
                        "release refused: a session_suffix_contradiction fence stays until rem tape supersede-tail recovers the tape's tail (it refuses when the tape contradicts its recorded session ending); otherwise withdraw the tape with rem tape retire or start from a newer copy of the state directory".into(),
                    )
                    .into());
                }
                lib::FenceCause::AppendAdmissionRefused => {
                    return Err(StateError::ConfigInvalid(
                        "release refused: an append_admission_refused fence keeps the tape closed for writing, and readable, until rem tape supersede-tail recovers its tail, which it refuses when this state shows no open session on the tape (its last session closed, or none opened since it was initialized here); otherwise withdraw the tape with rem tape retire or start from a newer copy of the state directory".into(),
                    )
                    .into());
                }
                _ => {}
            }
            let forced = fence.cause == lib::FenceCause::NativeLogBehindProjection;
            let detail = if forced {
                if !force {
                    native_floor::refuse_unforced_release(&fence)?;
                }
                let lib::FenceScope::Tape(tape) = fence.scope else {
                    unreachable!()
                };
                let marks = self.0.projector.reader()?.tape_projection_marks()?;
                let view = self
                    .0
                    .view
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let digests = lib::native_view::NativePrefixDigests {
                    view: &view,
                    root: self.0.manifest.tape_root(),
                };
                match self.0.authority.with_fold(|fold| {
                    native_floor::force_release_decision(
                        fold,
                        tape,
                        native_floor::extent(&view, tape.uuid),
                        marks.get(&tape.uuid),
                        &view,
                        &digests,
                    )
                }) {
                    Ok(detail) => detail,
                    Err(reason) => {
                        let code = if reason == native_floor::ForceRefusal::Contradicted {
                            lib::RefusalCode::ContradictedTapeAdmission
                        } else {
                            lib::RefusalCode::TapeLogBehindProjection
                        };
                        self.record_refusal_locked(
                            code,
                            RefusalSubject::Tape(Some(tape.uuid)),
                            actor,
                        );
                        return Err(StateError::ConfigInvalid(reason.message()).into());
                    }
                }
            } else {
                lib::Bounded(vec![])
            };
            self.append_locked(|a, v| {
                a.fence_released(
                    lib::FenceReleased {
                        detail,
                        fence: sequence,
                        evidence: acknowledgment.into(),
                        forced,
                    },
                    actor,
                    lib::SourceLayer::Layer4,
                    v,
                )
            })?;
        } else {
            self.catch_up_locked()?;
        }
        Ok(self
            .0
            .projector
            .reader()?
            .tape_io_fence_by_quarantine_id(id)?)
    }
    /// Refresh from the caller's already-held native lease after durable close.
    /// This does not reopen the tape path or acquire a second native lock.
    pub fn refresh_native(
        &self,
        snapshot: &crate::tape_log::authority::AuthoritySnapshot,
    ) -> Result<(), RuntimeError> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        self.0
            .view
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refresh(snapshot.raw.clone())
            .map_err(StateError::from)?;
        Ok(())
    }
    /// Serialize durable native evidence and its projection with a concurrent
    /// rebuild. The same dispatch lease prevents a stale-view rebuild between
    /// SQL completion and publication of the new frozen prefix.
    pub(crate) fn project_native(
        &self,
        index: &mut crate::CatalogIndex,
        snapshot: &crate::tape_log::authority::AuthoritySnapshot,
        path: ApplyPath,
    ) -> Result<crate::projector::apply::Watermarks, ApplyError> {
        self.project_native_before_apply(index, snapshot, path, || ())
    }

    /// Test boundary after freezing evidence while dispatch still excludes a
    /// rebuild; production passes a no-op observer.
    pub(crate) fn project_native_before_apply(
        &self,
        index: &mut crate::CatalogIndex,
        snapshot: &crate::tape_log::authority::AuthoritySnapshot,
        path: ApplyPath,
        before_apply: impl FnOnce(),
    ) -> Result<crate::projector::apply::Watermarks, ApplyError> {
        // Fixture measurement of requests waiting for native dispatch; the
        // current projection is excluded once its lock has been acquired.
        #[cfg(test)]
        {
            let waiting = self
                .0
                .native_projection_waiters
                .fetch_add(1, Ordering::SeqCst)
                + 1;
            self.0
                .native_projection_high_water
                .fetch_max(waiting, Ordering::SeqCst);
        }
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        self.0
            .native_projection_waiters
            .fetch_sub(1, Ordering::SeqCst);
        let tape = snapshot.raw.header().tape_uuid;
        // Pre-apply errors must discard any earlier deferrable classification,
        // including errors from the nested catch-up. Keep snapshot selection
        // based on the same prior progress as before.
        let current = (|| {
            {
                let mut view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
                if !view
                    .accepts_snapshot(&snapshot.raw)
                    .map_err(|e| ApplyError::Catalog(StateError::from(e)))?
                {
                    return Err(ApplyError::Catalog(StateError::JournalReplayFailed(
                        "native snapshot belongs to a replaced repair source".into(),
                    )));
                }
                view.refresh(snapshot.raw.clone())
                    .map_err(|e| ApplyError::Catalog(StateError::from(e)))?;
            }
            before_apply();
            let source =
                self.0.authority.snapshot().map_err(|e| {
                    ApplyError::Catalog(StateError::JournalReplayFailed(e.to_string()))
                })?;
            let prior = self
                .0
                .ack_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&snapshot.raw.header().tape_uuid)
                .copied();
            let already_validated = prior
                .is_some_and(|(through, _)| through >= snapshot.raw.summary().last_closed_sequence);
            let checked = if already_validated {
                0
            } else {
                match lib::session_ack::validate_new([(snapshot.raw.clone(), prior)], |applied| {
                    let view = self
                        .0
                        .view
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    source.replay(&view, applied)
                }) {
                    Ok(checked) => checked,
                    Err(error) => {
                        self.0.motion_fenced.store(true, Ordering::Release);
                        return Err(ApplyError::Catalog(error));
                    }
                }
            };
            #[cfg(test)]
            self.0
                .ack_frames_checked
                .fetch_add(checked, Ordering::Relaxed);
            #[cfg(not(test))]
            let _ = checked;
            if !already_validated {
                self.0
                    .ack_progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        snapshot.raw.header().tape_uuid,
                        (
                            snapshot.raw.summary().last_closed_sequence,
                            snapshot.raw.summary().closed_end,
                        ),
                    );
            }
            if self.0.projection_dirty.load(Ordering::Acquire) {
                self.catch_up_locked().map_err(|e| {
                    ApplyError::Catalog(StateError::JournalReplayFailed(e.to_string()))
                })?;
            }
            self.0.projection_dirty.store(true, Ordering::Release);
            let current = if prior
                .is_some_and(|(through, _)| through > snapshot.raw.summary().last_closed_sequence)
            {
                let native = {
                    let view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
                    view.snapshot(tape).cloned()
                };
                native
                    .map(crate::tape_log::authority::AuthoritySnapshot::new)
                    .transpose()
                    .map_err(ApplyError::Catalog)?
                    .unwrap_or_else(|| snapshot.clone())
            } else {
                snapshot.clone()
            };
            Ok(current)
        })();
        let current = match current {
            Ok(current) => current,
            Err(error) => {
                let removed = self
                    .0
                    .projection_lag
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&tape)
                    .is_some();
                if removed {
                    *self.0.stamp.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                return Err(error);
            }
        };
        let last_closed_sequence = current.raw.summary().last_closed_sequence;
        let part = Part::of(&current.raw);
        let result = index.apply_frozen(&AuthorityRecord::Tape(Box::new(current)), path);
        let validated = result.is_ok()
            && self
                .0
                .ack_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&tape)
                .is_some_and(|(through, _)| *through >= last_closed_sequence);
        {
            let mut lags = self
                .0
                .projection_lag
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match &result {
                Ok(_) => {
                    // Catch-up may have failed on a newer view while this call
                    // still selects the older requested snapshot (D-N2-2).
                    if lags
                        .get(&tape)
                        .is_some_and(|lag| last_closed_sequence >= lag.last_closed_sequence)
                    {
                        lags.remove(&tape);
                    }
                }
                Err(ApplyError::Catalog(error)) if error.is_deferrable_projection_failure() => {
                    lags.insert(
                        tape,
                        ProjectionLag {
                            error: error.to_string(),
                            last_closed_sequence,
                        },
                    );
                }
                Err(_) => {
                    lags.remove(&tape);
                }
            }
        }
        {
            let mut stamp = self.0.stamp.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(stamp) = stamp.as_mut() {
                if let Some(part) = part.filter(|_| validated) {
                    stamp.tapes.insert(tape, part);
                } else {
                    stamp.tapes.remove(&tape);
                }
            }
        }
        let result = result?;
        self.0.projection_dirty.store(false, Ordering::Release);
        Ok(result)
    }
    /// Exact dependency reference to a durable closing native record, or the
    /// published immutable header for the SupersedeTail-only empty prefix.
    pub fn native_reference(
        &self,
        snapshot: &crate::tape_log::authority::AuthoritySnapshot,
    ) -> Result<lib::TapeAt, RuntimeError> {
        let (sequence, incarnation) = snapshot.log_reference();
        let digest = if sequence == 0 {
            snapshot
                .raw
                .header_digest()
                .map_err(|e| StateError::JournalReplayFailed(e.to_string()))?
        } else {
            snapshot
                .raw
                .record_evidence(sequence)
                .map_err(|e| StateError::JournalReplayFailed(e.to_string()))?
                .map(|e| e.digest)
        }
        .ok_or_else(|| {
            StateError::JournalReplayFailed(
                "native dependency is not a durable closing prefix".into(),
            )
        })?;
        Ok(lib::TapeAt {
            tape: lib::TapeRef {
                uuid: snapshot.raw.header().tape_uuid,
                incarnation,
            },
            sequence,
            record_digest: digest,
        })
    }
    /// Latest frozen native dependency, refreshed by the native owner while its
    /// tape lease remains held. Empty headers cannot support a write-fence at.
    pub fn current_native_reference(
        &self,
        tape: lib::Id,
    ) -> Result<Option<lib::TapeAt>, RuntimeError> {
        let snapshot = self
            .0
            .view
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshots()
            .find(|snapshot| snapshot.header().tape_uuid == tape);
        let Some(snapshot) = snapshot else {
            return Ok(None);
        };
        if snapshot.summary().last_closed_sequence == 0 {
            return Ok(None);
        }
        let snapshot = crate::tape_log::authority::AuthoritySnapshot::new(snapshot)?;
        self.native_reference(&snapshot).map(Some)
    }

    /// Last accepted source configuration for idempotent reset publication.
    pub(crate) fn configuration(&self) -> Option<lib::ConfigurationAccepted> {
        self.0.authority.configuration()
    }
    #[cfg(test)]
    pub(crate) fn test_source_records(&self) -> Vec<lib::Record> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        let view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
        let mut records = Vec::new();
        self.0
            .authority
            .snapshot()
            .unwrap()
            .replay(&*view, &mut |record| {
                records.push(record.record().clone());
                Ok(())
            })
            .unwrap();
        records
    }
    /// Recover an interrupted header-only repair from its existing applied
    /// acknowledgment. An unpublished native factory is never such evidence.
    pub fn empty_prefix_supersede(
        &self,
        snapshot: &crate::tape_log::authority::AuthoritySnapshot,
    ) -> Result<Option<lib::SupersedeTail>, RuntimeError> {
        if snapshot.log_reference().0 != 0 {
            return Ok(None);
        }
        let Some(record_digest) = snapshot
            .raw
            .header_digest()
            .map_err(|e| StateError::JournalReplayFailed(e.to_string()))?
        else {
            return Ok(None);
        };
        self.supersede_at(lib::TapeAt {
            tape: lib::TapeRef {
                uuid: snapshot.raw.header().tape_uuid,
                incarnation: 1,
            },
            sequence: 0,
            record_digest,
        })
    }
    /// Inspect the applied acknowledgement for an exact native recovery prefix.
    /// This never admits a different suffix or an ordinary write session.
    pub fn supersede_at(
        &self,
        at: lib::TapeAt,
    ) -> Result<Option<lib::SupersedeTail>, RuntimeError> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        let view = self
            .0
            .view
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.find_applied_supersede(&view, |value| value.at == at)
    }
    /// Find the applied acknowledgement for the fold's tape-incarnation/session key.
    /// Pending source references are not applied acknowledgements.
    pub fn supersede_for_session(
        &self,
        tape: lib::TapeRef,
        session_id: lib::Id,
    ) -> Result<Option<lib::SupersedeTail>, RuntimeError> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        let view = self
            .0
            .view
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.find_applied_supersede(&view, |value| {
            value.at.tape == tape && value.session_id == Some(session_id)
        })
    }
    /// Replay the locked query's view, preserving the exact-prefix refusal rule.
    fn find_applied_supersede(
        &self,
        view: &dyn lib::TapeView,
        accepts: impl Fn(&lib::SupersedeTail) -> bool,
    ) -> Result<Option<lib::SupersedeTail>, RuntimeError> {
        let mut found = None;
        let replay = self
            .0
            .authority
            .snapshot()?
            .replay(view, &mut |applied| {
                if let lib::BodyView::SupersedeTail(value) = applied.record().body_view() {
                    if accepts(value) {
                        found = Some(value.clone());
                    }
                }
                Ok(())
            })
            .map_err(AuthorityError::Store)?;
        if replay.refusal.is_some() {
            return Err(StateError::JournalReplayFailed(
                "recovery acknowledgement source is unresolved".into(),
            )
            .into());
        }
        Ok(found)
    }
    /// Authority identity used by provisioning and exact fence targeting.
    pub fn tape_state(&self, uuid: lib::Id) -> Option<lib::fold::TapeState> {
        self.0.authority.tape_state(uuid)
    }
    /// Snapshot live data-tape identities and their probed evidence in UUID order.
    pub(crate) fn pool_rule_tapes(
        &self,
    ) -> Vec<(
        lib::fold::TapeState,
        Option<crate::tape_log::fold::TapeSummary>,
        bool,
        Option<u64>,
    )> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        let view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
        let mut summaries = view
            .snapshots()
            .map(|snapshot| (snapshot.header().tape_uuid, snapshot.summary().clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let dropped = view
            .dropped_logs()
            .iter()
            .map(|entry| entry.tape)
            .collect::<std::collections::BTreeSet<_>>();
        self.0.authority.with_fold(|fold| {
            fold.tapes
                .iter()
                .filter(|(uuid, tape)| {
                    !tape.retired && !fold.cleaning_cartridges.contains_key(*uuid)
                })
                .map(|(uuid, tape)| {
                    (
                        tape.clone(),
                        summaries.remove(uuid),
                        dropped.contains(uuid),
                        first_pool_rule_write_fence(fold, *uuid),
                    )
                })
                .collect()
        })
    }
    /// Re-check one move's Write fence under its retained native owner lease.
    pub(crate) fn pool_rule_write_fence(&self, uuid: lib::Id) -> Option<u64> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        let _view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
        self.0
            .authority
            .with_fold(|fold| first_pool_rule_write_fence(fold, uuid))
    }
    /// Resolve a shell label from current authenticated fold state, never SQL.
    pub fn tape_for_label(&self, label: &str) -> Result<Option<lib::Id>, RuntimeError> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        let view = self.0.view.lock().unwrap_or_else(|e| e.into_inner());
        let replay = self
            .0
            .authority
            .snapshot()?
            .replay(&*view, &mut |_| Ok(()))
            .map_err(AuthorityError::Store)?;
        if replay.refusal.is_some() || !replay.fold.pending.is_empty() {
            return Err(StateError::JournalReplayFailed(
                "initialization requires resolved source".into(),
            )
            .into());
        }
        Ok(replay
            .fold
            .tapes
            .values()
            .find(|v| !v.retired && v.label.as_ref().is_some_and(|v| v.as_str() == label))
            .map(|v| v.tape.uuid))
    }
    /// Resolve a projected quarantine identity to its active typed source.
    pub fn fence_for_quarantine_id(&self, id: &str) -> Option<lib::FenceRaised> {
        let sequence = id.strip_prefix("library:")?.parse::<u64>().ok()?;
        self.0.authority.active_fence(sequence)
    }
    /// Serialize admission against authority updates; callers hold no dispatch lease.
    pub fn contradicted(&self, tape: lib::Id) -> bool {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        self.0
            .authority
            .with_fold(|fold| tape_contradicted(fold, tape))
    }

    /// Permit a nonempty set only when every row names a live write fence for
    /// its own current tape identity and its cause permits the requested pass.
    /// When supplied, `tape` also restricts every row to the recovering tape.
    /// This reads authority state without taking the dispatch lock.
    pub fn tape_io_fences_pass(
        &self,
        fences: &[crate::TapeIoFenceRecord],
        tape: Option<&lib::Id>,
        pass: TapeIoPass,
    ) -> bool {
        !fences.is_empty()
            && fences.iter().all(|row| {
                let Some(raise) = self.fence_for_quarantine_id(&row.quarantine_id) else {
                    return false;
                };
                let Ok(row_tape) = <lib::Id>::try_from(row.tape_uuid.as_slice()) else {
                    return false;
                };
                let Some(identity) = self.tape_state(row_tape) else {
                    return false;
                };
                raise.kind == lib::FenceKind::Write
                    && raise.scope == lib::FenceScope::Tape(identity.tape)
                    && tape.is_none_or(|tape| *tape == row_tape)
                    && match pass {
                        TapeIoPass::Motion => matches!(
                            raise.cause,
                            lib::FenceCause::AppendAdmissionRefused
                                | lib::FenceCause::SessionSuffixContradiction
                        ),
                        TapeIoPass::Read => raise.cause == lib::FenceCause::AppendAdmissionRefused,
                    }
            })
    }

    /// Snapshot active raises for the current tape incarnation under the live log lock.
    /// The catalogue can lag a committed raise. Include all causes and fence kinds.
    pub fn active_tape_fences(&self, tape: lib::Id) -> Vec<(u64, lib::FenceRaised)> {
        self.0.authority.with_fold(|fold| {
            current_tape_fences(fold, &tape)
                .map(|(sequence, raise)| (sequence, raise.clone()))
                .collect()
        })
    }

    /// Sample the repaired tape and every candidate under one dispatch
    /// acquisition. Call only after releasing the catalogue core. Neither
    /// projection leaf overlaps the fold lock or the other leaf.
    pub fn copy_standing(&self, tapes: &[lib::Id]) -> BTreeMap<lib::Id, CopyStanding> {
        let _dispatch = self.0.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        let mut standing = self.0.authority.with_fold(|fold| {
            tapes
                .iter()
                .map(|&tape| {
                    let facts = CopyStanding {
                        live: fold.tapes.get(&tape).is_some_and(|state| !state.retired),
                        fenced: current_tape_fences(fold, &tape).next().is_some(),
                        contradicted: tape_contradicted(fold, tape),
                        pending: pending_for_tape(fold, tape),
                        lagging: false,
                        dirty_tape: false,
                        projection_dirty: false,
                    };
                    (tape, facts)
                })
                .collect::<BTreeMap<_, _>>()
        });
        {
            let lag = self
                .0
                .projection_lag
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (tape, facts) in &mut standing {
                facts.lagging = lag.contains_key(tape);
            }
        }
        {
            let dirty = self.0.dirty_tapes.lock().unwrap_or_else(|e| e.into_inner());
            for (tape, facts) in &mut standing {
                facts.dirty_tape = dirty.contains(tape);
            }
        }
        let projection_dirty = self.0.projection_dirty.load(Ordering::Acquire);
        for facts in standing.values_mut() {
            facts.projection_dirty = projection_dirty;
        }
        standing
    }

    /// Exact source identity and cause of active tape raises.
    pub fn active_fence(&self, sequence: u64) -> Option<lib::FenceRaised> {
        self.0.authority.active_fence(sequence)
    }
    /// Fixture-only live source-to-projection acknowledgement timings and
    /// queued Apply request high-water mark. Caller provides a quiescent cut.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn take_projection_measurement(&self) -> (usize, Vec<std::time::Duration>) {
        self.0.projector.take_measurement()
    }
    /// Fixture-only wall time from a successful durable library writer return
    /// through acknowledgement of all its applied records. Excludes fsync time.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn take_source_projection_lag(&self) -> Vec<std::time::Duration> {
        std::mem::take(&mut *self.0.source_projection_lag.lock().unwrap())
    }
    /// Open an independent read-only connection to the derived catalog.
    pub fn reader(&self) -> Result<crate::CatalogReader, StateError> {
        self.0.projector.reader()
    }
    /// Bound manifest, useful for reset receipts and runtime identity.
    pub fn manifest(&self) -> &AuthorityManifest {
        &self.0.manifest
    }
}

mod history;
pub use lib::{HistoryEnd, HistoryEntry, HistoryHead};
mod drive_fence;
pub use drive_fence::{DriveDataRefusal, DriveFenced, StandaloneDriveHold};
mod motion;
mod native_fences;
pub(crate) mod native_floor;
#[cfg(test)]
mod native_floor_tests;

mod adoption;
mod cleaning;
mod drive_observation;
mod peer_observations;
pub(crate) mod readiness;
#[cfg(test)]
pub(crate) mod refusal_tests;
pub(crate) mod restart;
#[cfg(test)]
mod session_ack_tests;
pub mod terminal;
#[cfg(test)]
mod verdict_tests;

#[cfg(test)]
mod measurements;

#[cfg(test)]
mod prefix_hash_tests;
#[cfg(test)]
mod projection_lag_tests;
#[cfg(test)]
mod stamp_tests;

#[cfg(test)]
mod identity_refold_tests {
    use super::*;
    use crate::authority::TapeAuthorityView;
    use crate::tape_log::{snapshot::Snapshot, CommitCursor};
    use std::{cell::Cell, fs, path::PathBuf};
    const TAPE: lib::Id = [0xd3; 16];

    /// Runtime plus an independently held old tape snapshot; no device or service.
    struct Fixture {
        runtime: LibraryRuntime,
        _root: tempfile::TempDir,
    }
    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let paths = StatePaths {
                config_path: root.path().join("config"),
                state_dir: root.path().join("state"),
                audit_dir: root.path().join("library"),
                journal_dir: root.path().join("native"),
                sqlite_path: root.path().join("catalog.sqlite"),
                tape_cache_dir: root.path().join("cache"),
                calibration_dir: root.path().join("calibration"),
            };
            let runtime = LibraryRuntime::open(
                &paths,
                true,
                Arc::new(StateLockGuard::acquire(&paths.state_dir).unwrap()),
            )
            .unwrap();
            runtime.append(diagnostic).unwrap();
            Self {
                runtime,
                _root: root,
            }
        }
        fn seed(&self, snapshot: Snapshot) {
            let _dispatch = self
                .runtime
                .0
                .dispatch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let progress = (
                snapshot.summary().last_closed_sequence,
                snapshot.summary().closed_end,
            );
            self.runtime
                .0
                .view
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .refresh(snapshot)
                .unwrap();
            self.runtime
                .0
                .ack_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(TAPE, progress);
        }
        fn scans(&self) -> usize {
            self.runtime.0.refold_scans.load(Ordering::Relaxed)
        }
        fn assert_refolded(&self) {
            assert_eq!(self.scans(), 1, "replacement must re-fold exactly once");
            assert!(self.runtime.0.projection_dirty.load(Ordering::Acquire));
            assert!(!self
                .runtime
                .0
                .ack_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&TAPE));
        }
        fn segment(&self) -> PathBuf {
            fs::read_dir(self.runtime.manifest().library_root())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.extension().is_some_and(|ext| ext == "remlib"))
                .unwrap()
        }
    }

    /// A native lease can supply an absent, header-only or initialized prefix.
    fn owner(
        id: lib::Id,
        initialized: bool,
        block_size: u32,
    ) -> (tempfile::TempDir, crate::TapeAuthorityLease) {
        let root = tempfile::tempdir().unwrap();
        let authority = crate::TapeAuthority::open_fixture(root.path(), id).unwrap();
        let mut owner = authority.acquire_exclusive().unwrap();
        if initialized {
            owner
                .publish_initialized(
                    block_size,
                    None,
                    CommitCursor {
                        partition: 0,
                        lba: 2,
                    },
                )
                .unwrap();
        } else {
            owner.publish_empty_prefix(block_size, None).unwrap();
        }
        (root, owner)
    }

    /// A real writer call with no native dependencies, also used after a latch.
    fn diagnostic(
        a: &LibraryAuthority,
        v: &dyn TapeView,
    ) -> Result<AuthorityReceipt, AuthorityError> {
        a.diagnostic(
            lib::Diagnostic {
                event: lib::DiagnosticEvent::RequestReceived,
                subject_kind: "identity-refold".into(),
                subject_id: None,
                detail: lib::Bounded(vec![]),
            },
            lib::AuditActor::System,
            lib::SourceLayer::Layer4,
            v,
        )
    }

    /// Check append refusal first, then the health bit; return its exact boundary.
    fn latched(runtime: &LibraryRuntime) -> lib::store::Refusal {
        let error = runtime.append(diagnostic).unwrap_err();
        let RuntimeError::Authority(AuthorityError::Store(StoreError::RecoveryRequired(refusal))) =
            error
        else {
            panic!("next append must refuse RecoveryRequired: {error:?}");
        };
        assert!(runtime.motion_fenced(), "re-fold refusal must fence motion");
        assert!(
            !runtime
                .manifest()
                .library_root()
                .join("library-log.ambiguous")
                .exists(),
            "re-fold refusal is in-memory only"
        );
        refusal
    }

    /// Newly available native evidence must replace the live fold's unresolved flag.
    #[test]
    fn identity_refold_clean_scan_installs_fold() {
        let f = Fixture::new();
        let (_new_root, new) = owner(TAPE, true, 262144);
        let snapshot = new.freeze().unwrap().raw;
        let at = lib::TapeAt {
            tape: lib::TapeRef {
                uuid: TAPE,
                incarnation: 1,
            },
            sequence: 1,
            record_digest: snapshot.record_evidence(1).unwrap().unwrap().digest,
        };
        let change = {
            let mut view = f
                .runtime
                .0
                .view
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            assert!(view.snapshot(TAPE).is_none());
            view.replace_authoritative(snapshot).unwrap()
        };
        assert_eq!(change, lib::native_view::AuthoritativeChange::ChangedPrefix);
        // Provision the library identity while its native log remains absent.
        f.runtime
            .append(|a, v| {
                a.reprovision(
                    lib::Reprovision {
                        tape: at.tape,
                        predecessor: None,
                        mode: lib::ProvisionMode::Initialize,
                        label: None,
                        label_provenance: None,
                        parity_scheme: None,
                        medium: lib::MediumSpec {
                            family: lib::MediumFamily::Lto(lib::LtoGen::Lto9),
                            usable_logical_bytes: 18_000_000_000_000,
                            record_size: 262144,
                            rerecord: true,
                            lifecycle_ops: true,
                            source: lib::GenerationSource::Operator,
                        },
                        pool: None,
                        endpoint: None,
                        adoption: None,
                        pool_source: None,
                        operation: None,
                        replaced_bot: None,
                    },
                    lib::AuditActor::System,
                    lib::SourceLayer::Layer4,
                    v,
                )
            })
            .unwrap();
        let key = crate::DriveKey::Standalone {
            drive_serial: "LLR2-FR1".into(),
        };
        let fence = f
            .runtime
            .append(|a, v| {
                a.fence_raised(
                    lib::FenceRaised {
                        detail: lib::Bounded(vec![]),
                        kind: lib::FenceKind::DriveFault,
                        scope: lib::FenceScope::Drive(motion::endpoint(&key)),
                        cause: lib::FenceCause::Cleaning,
                        evidence: None,
                        at: Some(at),
                        operation: None,
                    },
                    lib::AuditActor::System,
                    lib::SourceLayer::Layer4,
                    v,
                )
            })
            .unwrap()
            .sequence;
        let before = f
            .runtime
            .0
            .authority
            .with_fold(|fold| fold.unresolved_fence_evidence.contains(&fence));
        assert!(before, "absent native evidence must be unresolved");
        f.runtime
            .append_identity(&[&new], |a, v, _| {
                let result = diagnostic(a, v)?;
                assert!(
                    a.with_fold(|fold| fold.unresolved_fence_evidence.contains(&fence)),
                    "the append alone must leave the old fold outcome"
                );
                Ok(result)
            })
            .unwrap();
        f.assert_refolded();
        assert!(!f.runtime.motion_fenced());
        drop(
            f.runtime
                .0
                .authority
                .snapshot()
                .expect("no refusal latched after a clean re-fold"),
        );
        let after = f
            .runtime
            .0
            .authority
            .with_fold(|fold| fold.unresolved_fence_evidence.contains(&fence));
        println!(
            "report={change:?} refold_scans={} refusal=none unresolved_before={before} unresolved_after={after}",
            f.scans()
        );
        assert!(
            !after,
            "clean re-fold must install newly resolved fence evidence"
        );
    }

    /// A shortened native prefix invalidates both the fold and acknowledgement mark.
    #[test]
    fn identity_refold_shorter_prefix() {
        let f = Fixture::new();
        let (_old_root, old) = owner(TAPE, true, 262144);
        f.seed(old.freeze().unwrap().raw);
        let (_new_root, new) = owner(TAPE, false, 262144);
        f.runtime
            .append_identity(&[&new], |a, v, _| diagnostic(a, v))
            .unwrap();
        f.assert_refolded();
        assert!(!f.runtime.motion_fenced());
    }

    /// Replacement marks are dropped before the nested dirty catch-up reads them.
    #[test]
    fn identity_replacement_dirty_catch_up_checks_new_source() {
        let f = Fixture::new();
        let (_old_root, old) = owner(TAPE, true, 262144);
        f.seed(old.freeze().unwrap().raw);
        let (_new_root, new) = owner(TAPE, true, 262144);
        let before = f.runtime.0.ack_frames_checked.load(Ordering::Relaxed);
        f.runtime.fixture_mark_projection_dirty();
        f.runtime
            .append_identity(&[&new], |a, v, _| diagnostic(a, v))
            .unwrap();
        assert!(
            f.runtime.0.ack_frames_checked.load(Ordering::Relaxed) > before,
            "replacement acknowledgement count grows"
        );
        assert!(
            f.runtime.projection_lag(TAPE).is_none(),
            "the nested catch-up projected TAPE without a deferred failure"
        );
    }

    /// Same identity preserves the mark; identical bytes in a new inode drop it
    /// without scanning or dirtying an otherwise successful append.
    #[test]
    fn identity_refold_identity_only_and_unchanged() {
        for identity_only in [false, true] {
            let f = Fixture::new();
            let (_old_root, old) = owner(TAPE, true, 262144);
            f.seed(old.freeze().unwrap().raw);
            let (_new_root, new) = owner(TAPE, true, 262144);
            let chosen = if identity_only { &new } else { &old };
            f.runtime
                .append_identity(&[chosen], |a, v, _| diagnostic(a, v))
                .unwrap();
            assert_eq!(f.scans(), 0);
            assert!(!f.runtime.0.projection_dirty.load(Ordering::Acquire));
            assert_eq!(
                f.runtime
                    .0
                    .ack_progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(&TAPE),
                !identity_only
            );
        }
    }

    /// A later owner's freeze error must still respond to the earlier replacement.
    #[test]
    fn identity_refold_owners_loop_error() {
        let f = Fixture::new();
        let (_old_root, old) = owner(TAPE, true, 262144);
        f.seed(old.freeze().unwrap().raw);
        let (_new_root, new) = owner(TAPE, false, 262144);
        let (bad_root, bad) = owner([0xd4; 16], false, 262144);
        fs::write(
            bad_root.path().join(format!(
                "{}.remtape",
                uuid::Uuid::from_bytes([0xd4; 16]).simple()
            )),
            b"bad header",
        )
        .unwrap();
        let called = Cell::new(false);
        assert!(f
            .runtime
            .append_identity(&[&new, &bad], |a, v, _| {
                called.set(true);
                diagnostic(a, v)
            })
            .is_err());
        assert!(!called.get());
        f.assert_refolded();
    }

    /// A real typed append refusal does not suppress the replacement response.
    #[test]
    fn identity_refold_append_error() {
        let f = Fixture::new();
        let (_old_root, old) = owner(TAPE, true, 262144);
        f.seed(old.freeze().unwrap().raw);
        let (_new_root, new) = owner(TAPE, false, 262144);
        let error = f
            .runtime
            .append_identity(&[&new], |a, v, _| {
                a.fence_released(
                    lib::FenceReleased {
                        fence: u64::MAX,
                        evidence: "invalid forward cause".into(),
                        forced: true,
                        detail: lib::Bounded(vec![]),
                    },
                    lib::AuditActor::System,
                    lib::SourceLayer::Layer4,
                    v,
                )
            })
            .unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::Authority(AuthorityError::Store(StoreError::Fold(
                lib::FoldError::ForwardReference
            )))
        ));
        f.assert_refolded();
    }

    /// Unwinding poisons the held view mutex; the response recovers it and scans.
    #[test]
    fn identity_refold_write_panic() {
        let f = Fixture::new();
        let (_old_root, old) = owner(TAPE, true, 262144);
        f.seed(old.freeze().unwrap().raw);
        let (_new_root, new) = owner(TAPE, false, 262144);
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = f.runtime.append_identity(&[&new], |a, v, _| {
                diagnostic(a, v).unwrap();
                panic!("write panic after append");
            });
        }));
        assert!(panic.is_err());
        assert!(f.runtime.0.view.is_poisoned());
        f.assert_refolded();
        assert!(f
            .runtime
            .0
            .view
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot(TAPE)
            .is_some());
    }

    /// Raise the same source-backed drive fence as the runtime motion tests.
    fn raise(runtime: &LibraryRuntime, key: &crate::DriveKey) -> u64 {
        runtime
            .append(|a, v| {
                a.fence_raised(
                    lib::FenceRaised {
                        detail: lib::Bounded(vec![]),
                        kind: lib::FenceKind::DriveFault,
                        scope: lib::FenceScope::Drive(motion::endpoint(key)),
                        cause: lib::FenceCause::Cleaning,
                        evidence: None,
                        at: None,
                        operation: None,
                    },
                    lib::AuditActor::System,
                    lib::SourceLayer::Layer4,
                    v,
                )
            })
            .unwrap()
            .sequence
    }

    /// Locate a real frame without relying on record sizes or guessed offsets.
    fn frame_offset(path: &std::path::Path, uuid: lib::Id, sequence: u64) -> u64 {
        let bytes = fs::read(path).unwrap();
        let mut input = bytes.as_slice();
        let header = lib::codec::Header::decode(&mut input, uuid).unwrap();
        let mut decoder =
            lib::codec::Decoder::at(input, header.first_sequence, lib::codec::HEADER_LEN);
        while let Some(frame) = decoder.next_frame().unwrap() {
            if frame.sequence == sequence {
                return frame.offset;
            }
        }
        panic!("fixture frame missing");
    }

    /// A refusing scan may not erase a drive fence from the live fold.
    #[test]
    fn identity_refold_scan_refusal_keeps_drive_fence() {
        let f = Fixture::new();
        let key = crate::DriveKey::Standalone {
            drive_serial: "LLR2".into(),
        };
        let fence = raise(&f.runtime, &key);
        assert_eq!(f.runtime.drive_fenced(&key).unwrap().fence, fence);
        let (_old_root, old) = owner(TAPE, true, 262144);
        f.seed(old.freeze().unwrap().raw);
        let (_new_root, new) = owner(TAPE, false, 262144);
        let path = f.segment();
        let offset = frame_offset(&path, f.runtime.manifest().library_uuid(), fence);
        let receipt = f
            .runtime
            .append_identity(&[&new], |a, v, _| {
                let result = diagnostic(a, v)?;
                let mut bytes = fs::read(&path).unwrap();
                bytes[offset as usize + crate::log_frame::PREFIX_LEN] ^= 1;
                fs::write(&path, bytes).unwrap();
                Ok(result)
            })
            .unwrap();
        let refusal = latched(&f.runtime);
        assert_eq!(
            f.runtime.drive_fenced(&key).map(|fence| fence.fence),
            Some(fence),
            "refusing scan must retain drive fence"
        );
        assert_eq!(refusal.sequence, Some(fence));
        assert_eq!(refusal.offset, offset);
        assert!(matches!(refusal.fault, lib::store::RefusalKind::Bytes(_)));
        assert_eq!(
            f.runtime
                .0
                .authority
                .with_fold(|fold| fold.received_through),
            receipt.sequence
        );
        f.assert_refolded();
    }

    /// A scan I/O error latches the live end; a later changed prefix cannot retry.
    #[test]
    fn identity_refold_scan_error_latches_live_end() {
        let f = Fixture::new();
        let key = crate::DriveKey::Standalone {
            drive_serial: "LLR2".into(),
        };
        let fence = raise(&f.runtime, &key);
        let (_old_root, old) = owner(TAPE, true, 262144);
        f.seed(old.freeze().unwrap().raw);
        let (_new_root, new) = owner(TAPE, false, 262144);
        let path = f.segment();
        let mut live_end = 0;
        let receipt = f
            .runtime
            .append_identity(&[&new], |a, v, _| {
                let result = diagnostic(a, v)?;
                live_end = fs::metadata(&path).unwrap().len();
                fs::remove_file(&path).unwrap();
                Ok(result)
            })
            .unwrap();
        let refusal = latched(&f.runtime);
        assert_eq!(refusal.sequence, Some(receipt.sequence + 1));
        assert_eq!(refusal.offset, live_end);
        assert_eq!(refusal.segment, path.file_name().unwrap().to_str().unwrap());
        assert_eq!(
            refusal.fault,
            lib::store::RefusalKind::Fold(lib::FoldError::HistoryUnavailable)
        );
        assert_eq!(
            f.runtime
                .0
                .authority
                .with_fold(|fold| fold.received_through),
            receipt.sequence
        );
        assert_eq!(
            f.runtime.drive_fenced(&key).map(|fence| fence.fence),
            Some(fence)
        );
        f.assert_refolded();
        let (_changed_root, changed) = owner(TAPE, true, 524288);
        f.runtime
            .0
            .ack_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(TAPE, (1, 1));
        assert!(f
            .runtime
            .append_identity(&[&changed], |_, _, _| panic!(
                "latched refusal must precede write"
            ))
            .is_err());
        assert_eq!(latched(&f.runtime), refusal);
        f.assert_refolded();
    }

    /// A complete shorter library prefix is a refusal, not a replacement fold;
    /// its boundary is the scanned through, one sequence before the live end.
    #[test]
    fn identity_refold_clean_short_scan_keeps_fold() {
        let f = Fixture::new();
        let (_old_root, old) = owner(TAPE, true, 262144);
        f.seed(old.freeze().unwrap().raw);
        let (_new_root, new) = owner(TAPE, false, 262144);
        let path = f.segment();
        let prior_through = fs::metadata(&path).unwrap().len();
        let receipt = f
            .runtime
            .append_identity(&[&new], |a, v, _| {
                let result = diagnostic(a, v)?;
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(prior_through)
                    .unwrap();
                Ok(result)
            })
            .unwrap();
        let refusal = latched(&f.runtime);
        assert_eq!(
            f.runtime
                .0
                .authority
                .with_fold(|fold| fold.received_through),
            receipt.sequence,
            "clean-short scan must retain live fold"
        );
        assert_eq!(refusal.sequence, Some(receipt.sequence));
        assert_eq!(refusal.offset, prior_through);
        assert_eq!(refusal.segment, path.file_name().unwrap().to_str().unwrap());
        assert_eq!(
            refusal.fault,
            lib::store::RefusalKind::Fold(lib::FoldError::HistoryUnavailable)
        );
        f.assert_refolded();
    }
}
