//! Physical placement capabilities: a managed library or one operator-mounted cartridge.

use remanence_library::handle::DriveBaseline;
use remanence_library::{
    DriveHandle, DriveKey, Library, LibraryHandle, MediaFamily, OpenError, StaticAllowlist,
};
use remanence_state::{AuditActor, CatalogIndex};
use std::sync::{Arc, Mutex, RwLock};
use tonic::Status;
use uuid::Uuid;

type LibraryFactory =
    dyn FnMut(&Library, &StaticAllowlist) -> Result<LibraryHandle, OpenError> + Send;

/// The transport factory is shared across libraries. Each configured library
/// keeps its own discovery identities and warning history across actor opens.
#[derive(Clone)]
pub(crate) struct LibraryOpener {
    factory: Arc<Mutex<Box<LibraryFactory>>>,
    baseline: Option<Arc<DriveBaseline>>,
}

impl LibraryOpener {
    pub(crate) fn open_startup(
        &self,
        discovered: &Library,
        policy: &StaticAllowlist,
    ) -> Result<(Self, LibraryHandle), String> {
        let baseline = DriveBaseline::from_library(discovered);
        let handle = self
            .open(discovered, policy)
            .map_err(|error| error.to_string())?;
        let handle = handle.with_drive_baseline(baseline.clone())?;
        Ok((
            Self {
                factory: self.factory.clone(),
                baseline: Some(baseline),
            },
            handle,
        ))
    }

    // Drop the factory guard before attaching discovery or doing any work.
    pub(super) fn open(
        &self,
        inventory: &Library,
        policy: &StaticAllowlist,
    ) -> Result<LibraryHandle, OpenError> {
        self.factory.lock().unwrap_or_else(|e| e.into_inner())(inventory, policy)
    }

    pub(super) fn attach(
        &self,
        handle: LibraryHandle,
        discovered: &Library,
    ) -> Result<LibraryHandle, String> {
        let baseline = match &self.baseline {
            Some(baseline) => baseline.clone(),
            // Unit fixtures can assemble an actor directly without pool startup.
            #[cfg(test)]
            None => DriveBaseline::from_library(discovered),
            #[cfg(not(test))]
            None => {
                return Err(format!(
                    "missing startup drive baseline for library {}",
                    discovered.serial
                ))
            }
        };
        handle.with_drive_baseline(baseline)
    }
}

#[derive(Clone)]
pub(crate) struct LibraryActorContext {
    pub serial: String,
    pub snapshot: Arc<RwLock<Arc<crate::LibrarySnapshot>>>,
    pub opener: LibraryOpener,
}

impl LibraryActorContext {
    /// Retain the same opener for startup and every robotics operation.
    pub(crate) fn shared_opener(
        open: impl FnMut(&Library, &StaticAllowlist) -> Result<LibraryHandle, OpenError>
            + Send
            + 'static,
    ) -> LibraryOpener {
        LibraryOpener {
            factory: Arc::new(Mutex::new(Box::new(open))),
            baseline: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct MountedDriveContext {
    pub endpoint: DriveKey,
    pub tape_uuid: crate::TapeUuid,
    pub barcode: Option<String>,
    /// Cartridge generation established by the mount, independently of catalog admission.
    pub cartridge_generation: Option<crate::LtoGen>,
    pub identity_generation: u64,
    pub actor: AuditActor,
    pub audit_error: Arc<Mutex<Option<String>>>,
    pub audit_session: Arc<Mutex<Option<Uuid>>>,
    pub direct_replay_fault: Option<super::direct_replay_fault::DirectReplayFaultPlan>,
}

#[derive(Clone)]
pub(crate) enum ActorPlacement {
    Library(LibraryActorContext),
    Mounted(MountedDriveContext),
}

impl super::WriteOwnerConfig {
    /// Library-only operations must never be dispatched by a mounted owner.
    pub(crate) fn library(&self) -> &LibraryActorContext {
        match &self.placement {
            ActorPlacement::Library(library) => library,
            ActorPlacement::Mounted(_) => panic!("library operation on mounted actor"),
        }
    }
    pub(crate) fn mounted(&self) -> Option<&MountedDriveContext> {
        match &self.placement {
            ActorPlacement::Mounted(mounted) => Some(mounted),
            ActorPlacement::Library(_) => None,
        }
    }
    pub(crate) fn endpoint(&self, bay: u16) -> DriveKey {
        match &self.placement {
            ActorPlacement::Library(library) => DriveKey::new(&library.serial, bay),
            ActorPlacement::Mounted(mounted) => mounted.endpoint.clone(),
        }
    }
    pub(crate) fn wire_bay(&self, bay: u16) -> Option<u16> {
        match self.endpoint(bay) {
            DriveKey::Bay { bay, .. } => Some(bay),
            DriveKey::Standalone { .. } => None,
        }
    }
    pub(super) fn mounted_audit_ready(&self) -> Result<(), Status> {
        if let Some(library) = self.authority.runtime() {
            library
                .ensure_motion_allowed()
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        if let Some(mounted) = self.mounted() {
            if let Some(error) = mounted
                .audit_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                return Err(Status::internal(format!("drive audit failed: {error}")));
            }
        }
        Ok(())
    }
    pub(super) fn mounted_admission(
        &self,
        index: &CatalogIndex,
        drive: &DriveHandle,
    ) -> Result<(), Status> {
        self.mounted_admission_inner(index, drive, false)
    }
    fn mounted_admission_inner(
        &self,
        index: &CatalogIndex,
        drive: &DriveHandle,
        recovering_tail: bool,
    ) -> Result<(), Status> {
        if let Some(library) = self.authority.runtime() {
            library
                .ensure_motion_allowed()
                .map_err(|e| Status::failed_precondition(e.to_string()))?;
            let mounted = self.mounted().expect("mounted readiness capability");
            library
                .admit_drive_data(
                    &mounted.endpoint,
                    remanence_state::library_runtime::RefusalSubject::Tape(Some(mounted.tape_uuid)),
                    mounted.actor.clone(),
                )
                .map_err(|refusal| Status::failed_precondition(refusal.to_string()))?;
        }
        self.mounted_audit_ready()?;
        let mounted = self.mounted().expect("mounted readiness capability");
        if drive.endpoint().durable_key() != Some(&mounted.endpoint)
            || (!recovering_tail && drive.identity_generation() != mounted.identity_generation)
        {
            return Err(Status::failed_precondition(
                "mounted media identity invalidated",
            ));
        }
        let fences = index
            .tape_io_matching_fences(
                Some(&mounted.tape_uuid),
                mounted.barcode.as_deref(),
                Some(&mounted.endpoint),
            )
            .map_err(crate::status_from_state_error)?;
        if !fences.is_empty() {
            use remanence_state::library_log as lib;
            let allowed = recovering_tail
                && self.authority.runtime().is_some_and(|runtime| {
                    runtime.tape_io_fences_pass(
                        &fences,
                        Some(&mounted.tape_uuid),
                        remanence_state::library_runtime::TapeIoPass::Motion,
                    )
                });
            if !allowed {
                let mut conflicts = index
                    .tape_io_admission_conflicts(&mounted.tape_uuid, mounted.barcode.as_deref())
                    .map_err(crate::status_from_state_error)?;
                crate::tape_admission::order_conflicts(index, &mut conflicts);
                let mut message = "session blocked by active tape-I/O fence".to_owned();
                let message = if let Some(first) = conflicts.first() {
                    if let Some(advice) = crate::tape_admission::append_refusal_advice(index, first)
                    {
                        message.push_str(&advice);
                    }
                    crate::tape_admission::fence_payload(
                        index,
                        mounted.tape_uuid,
                        first,
                        message,
                        true,
                        lib::AuditActor::System,
                    )
                } else {
                    message
                };
                return Err(Status::failed_precondition(message));
            }
        }
        if !recovering_tail {
            if let Some(message) = crate::tape_admission::contradicted_payload(
                index,
                mounted.tape_uuid,
                "mounted write",
                remanence_state::library_log::AuditActor::System,
            ) {
                return Err(Status::failed_precondition(message));
            }
        }
        if !index
            .media_readiness_admission_conflicts(
                &mounted.endpoint,
                None,
                mounted.barcode.as_deref(),
                false,
            )
            .map_err(crate::status_from_state_error)?
            .is_empty()
        {
            return Err(Status::failed_precondition(
                "mounted endpoint blocked by active media-readiness operation",
            ));
        }
        // The endpoint's own open or Unknown LOAD/UNLOAD refuses a write on it. The production
        // authority is always typed; only the unit-test fixture has none.
        crate::startup_media_readiness::ensure_endpoint_motion_resolved(
            self.authority.runtime(),
            "mounted write",
            &mounted.endpoint,
        )
    }
    pub(super) fn mounted_ready(
        &self,
        index: &CatalogIndex,
        drive: &mut DriveHandle,
    ) -> Result<(), Status> {
        self.mounted_ready_inner(index, drive, false)
    }
    /// Recovery preserves every admission gate except its exact recoverable write fences.
    pub(super) fn mounted_recovery_ready(
        &self,
        index: &CatalogIndex,
        drive: &mut DriveHandle,
    ) -> Result<(), Status> {
        self.mounted_ready_inner(index, drive, true)
    }
    fn mounted_ready_inner(
        &self,
        index: &CatalogIndex,
        drive: &mut DriveHandle,
        recovering_tail: bool,
    ) -> Result<(), Status> {
        self.mounted_admission_inner(index, drive, recovering_tail)?;
        let mounted = self.mounted().expect("mounted readiness capability");
        // A failed READ may have invalidated this mount. Only tail recovery can
        // establish a fresh generation, after the ordinary endpoint and motion gates.
        let generation = if recovering_tail {
            drive.rewind().map_err(|error| {
                Status::failed_precondition(format!("rewind before tail recovery: {error}"))
            })?;
            let generation = drive.identity_generation();
            crate::verify_tape_identity(
                &mut remanence_library::DriveHandleSource(drive),
                &mounted.tape_uuid,
            )
            .map_err(|error| Status::failed_precondition(format!("tape identity: {error}")))?;
            generation
        } else {
            mounted.identity_generation
        };
        // An operator placement cannot authorize LOAD or a library readiness projection.
        let first = drive.probe_media_readiness(MediaFamily::Unknown);
        if first.is_ready() && drive.identity_generation() == generation {
            return Ok(());
        }
        Err(Status::unavailable(format!(
            "operator-mounted drive is not ready: {:?}",
            first
        )))
    }
}

#[cfg(test)]
mod admission_tests {
    use crate::tape_admission::test_support::{assert_code, drive, Fixture, T};
    use remanence_state::library_log as lib;

    #[test]
    fn plr_p_mounted_fence_advice() {
        use crate::tape_admission::test_support::{assert_plr_p_text, plr_p_timeout};
        for torn in [true, false] {
            let f = Fixture::new();
            if torn {
                plr_p_timeout(&f);
            } else {
                f.raise(T, lib::FenceCause::TransferError);
            }
            let drive = drive();
            let status = f
                .config(&drive)
                .mounted_admission_inner(&f.index(), &drive, false)
                .unwrap_err();
            assert_eq!(status.code(), tonic::Code::FailedPrecondition);
            let prefix = "session blocked by active tape-I/O fence";
            if torn {
                assert_plr_p_text(status.message(), prefix);
            } else {
                assert_eq!(status.message(), prefix);
            }
        }
    }

    /// Mounted admission preserves tail-recovery's independent gate and codes
    /// only the first ordinary admission refusal, after typed cause ordering.
    #[test]
    fn l1b_mounted_admission_payload_precedence_and_count() {
        for case in ["native", "ordinary", "suffix", "contradicted", "recovery"] {
            let mut f = Fixture::new();
            let expected = match case {
                "native" => {
                    f.raise(T, lib::FenceCause::NativeLogBehindProjection);
                    f.raise(T, lib::FenceCause::TransferError);
                    Some(1)
                }
                "ordinary" => {
                    f.raise(T, lib::FenceCause::TransferError);
                    None
                }
                "suffix" => {
                    f.raise(T, lib::FenceCause::SessionSuffixContradiction);
                    f.raise(T, lib::FenceCause::NativeLogBehindProjection);
                    None
                }
                _ => {
                    f.contradict(T);
                    if case == "recovery" {
                        None
                    } else {
                        Some(2)
                    }
                }
            };
            let drive = drive();
            let cfg = f.config(&drive);
            let index = f.index();
            let result = cfg.mounted_admission_inner(&index, &drive, case == "recovery");
            if case == "recovery" {
                result.unwrap();
            } else {
                let error = result.unwrap_err();
                match expected {
                    Some(1) => assert_eq!(
                        error.message(),
                        "TapeLogBehindProjection: session blocked by active tape-I/O fence"
                    ),
                    Some(2) => assert!(error
                        .message()
                        .starts_with("ContradictedTapeAdmission: mounted write refused:")),
                    _ => assert_eq!(error.message(), "session blocked by active tape-I/O fence"),
                }
            }
            drop(index);
            drop(cfg);
            drop(drive);
            let records = f.refusals();
            assert_eq!(records.len(), usize::from(expected.is_some()));
            if let Some(code) = expected {
                assert_code(&records[0], T, code);
            }
        }
    }
}
