//! Standalone version policy and receipt projection around the mounted actor.
use crate::{
    mount_support::{refusal, MountError},
    TapeUuid, WriteObjectToPoolRequest,
};
use remanence_state::CatalogIndex;
use std::path::PathBuf;

/// The actor's retained native receipt; no physical writer report is invented.
#[derive(Debug)]
pub struct MountedWriteResult {
    pub object: crate::PoolWriteObjectRecord,
    replay: bool,
}
impl MountedWriteResult {
    /// Build from the append's retained native receipt, without a postcommit catalog read.
    pub(crate) fn committed(object: crate::PoolWriteObjectRecord, replay: bool) -> Self {
        Self { object, replay }
    }
    pub(crate) fn replayed(object: crate::PoolWriteObjectRecord) -> Self {
        Self {
            object,
            replay: true,
        }
    }
    pub fn is_replay(&self) -> bool {
        self.replay
    }
}
pub(crate) fn prepare_version(
    index: &CatalogIndex,
    mut request: WriteObjectToPoolRequest,
    allow_plaintext_copy: bool,
    before_prepare: impl FnOnce(),
) -> Result<Result<(WriteObjectToPoolRequest, &'static str), remanence_state::VersionRow>, MountError>
{
    let path = remanence_stream::normalize_archive_path(&request.archive_path).map_err(refusal)?;
    request.archive_path = PathBuf::from(&path);
    if !allow_plaintext_copy
        && matches!(
            request.representation,
            crate::PoolWriteRepresentation::Plaintext
        )
    {
        if let Some(version) = index
            .list_committed_versions_by_path_any_pool(&path)
            .map_err(refusal)?
            .first()
        {
            let record = index
                .get_native_object(&version.object_id)
                .map_err(refusal)?
                .ok_or_else(|| refusal("version object disappeared"))?;
            if record
                .instances
                .iter()
                .any(|copy| copy.status == "committed" && copy.representation == "encrypted")
            {
                return Err(MountError::PlaintextCopy {
                    newest_version: version.object_id.clone(),
                });
            }
        }
    }
    let newest = index
        .list_committed_versions_by_path(&request.pool_id, &path)
        .map_err(refusal)?
        .into_iter()
        .next();
    let representation_matches = if let Some(version) = &newest {
        let record = index
            .get_native_object(&version.object_id)
            .map_err(refusal)?
            .ok_or_else(|| refusal("version object disappeared"))?;
        record.instances.iter().any(|copy| {
            copy.status == "committed"
                && copy.pool_id.as_deref() == Some(request.pool_id.as_str())
                && match &request.representation {
                    crate::PoolWriteRepresentation::Plaintext => copy.representation == "plaintext",
                    crate::PoolWriteRepresentation::Encrypted { recipients } => {
                        let requested: std::collections::BTreeSet<_> = recipients
                            .iter()
                            .map(|r| {
                                r.recipient_epoch_id
                                    .iter()
                                    .map(|b| format!("{b:02x}"))
                                    .collect::<String>()
                            })
                            .collect();
                        copy.representation == "encrypted"
                            && copy.recipient_epoch_ids.as_ref().is_some_and(|ids| {
                                ids.iter()
                                    .cloned()
                                    .collect::<std::collections::BTreeSet<_>>()
                                    == requested
                            })
                    }
                }
        })
    } else {
        false
    };
    let reason = if newest.is_none() {
        "new"
    } else if !representation_matches {
        "representation_changed"
    } else {
        "content_changed"
    };
    if let Some(version) = &newest {
        if representation_matches
            && request.source.size_bytes().map_err(refusal)? == version.size_bytes
            && request.source.content_sha256().map_err(refusal)?.as_slice() == version.file_sha256
        {
            return Ok(Err(version.clone()));
        }
    }
    let crate::WriteObjectSource::Path(source) = &request.source else {
        return Err(refusal("standalone put requires a regular file path"));
    };
    before_prepare();
    let prepared = remanence_stream::prepare_regular_file(
        source,
        &request.archive_path,
        uuid::Uuid::new_v4().to_string(),
    )
    .map_err(refusal)?;
    if let Some(version) = newest {
        if representation_matches
            && prepared.spec.size_bytes == version.size_bytes
            && prepared.spec.file_sha256.as_ref().map(|d| d.as_slice())
                == Some(version.file_sha256.as_slice())
        {
            return Ok(Err(version));
        }
    }
    request.source =
        crate::WriteObjectSource::PreparedPath(crate::pool_write::PreparedPathSource(prepared));
    Ok(Ok((request, reason)))
}

pub(crate) fn legacy_status(error: crate::engine::drive_adapter::ActorFailure) -> MountError {
    refusal(crate::write_owner::ActorFailure::without_local_cause(
        error.status,
    ))
}
/// The standalone tail preview either permits superseding or reports an inspection only.
#[derive(Debug)]
// The inspection answer is returned once per supersede-tail call, so its size costs nothing; boxing it would change every route's interface.
#[allow(clippy::large_enum_variant)]
pub enum SupersedeTailOutcome {
    Superseded(Vec<String>),
    Repaired {
        inspection: crate::pb::TornTailInspection,
        tape_log_sequence: u64,
    },
    InspectionOnly {
        inspection: crate::pb::TornTailInspection,
        tape_log_sequence: u64,
    },
}

pub(crate) fn supersede(
    client: &crate::engine::drive_adapter::MountedCommands,
    state: &mut remanence_state::StateHandle,
    acknowledge: &str,
    confirm: impl FnOnce(&str, &[String]) -> Result<(), String>,
) -> Result<SupersedeTailOutcome, MountError> {
    supersede_repair(
        client,
        state,
        acknowledge,
        |expected, found, inspection| {
            if inspection.is_none() {
                confirm(expected, found)?;
            }
            Ok(None)
        },
        None,
    )
}

/// Forward each slow phase to the standalone operator from the drive actor.
pub(crate) type SupersedePhase = Box<dyn FnMut(&str) + Send>;

// Observe the exact request on the caller's thread without sharing test state.
#[cfg(test)]
thread_local! {
    pub(crate) static PLR2BW_FR1_LAST_REQUEST: std::cell::RefCell<Option<crate::pb::SupersedeTailRequest>> = const { std::cell::RefCell::new(None) };
}

/// Both public entry points share this exchange. Only a repair-aware caller
/// can provide the additional binding, and only for a repair preview.
pub(crate) fn supersede_repair(
    client: &crate::engine::drive_adapter::MountedCommands,
    state: &mut remanence_state::StateHandle,
    acknowledge: &str,
    confirm: impl FnOnce(
        &str,
        &[String],
        Option<&crate::pb::TornTailInspection>,
    ) -> Result<Option<crate::pb::SupersedeRepairConfirmation>, String>,
    phases: Option<SupersedePhase>,
) -> Result<SupersedeTailOutcome, MountError> {
    let uuid = client.tape_uuid();
    let row = state
        .catalog()
        .get_tape(&uuid)
        .map_err(refusal)?
        .ok_or_else(|| refusal("adopt the tape before superseding its tail"))?;
    if acknowledge != uuid::Uuid::from_bytes(uuid).to_string()
        && row.voltag.as_deref() != Some(acknowledge)
    {
        return Err(refusal("acknowledgment does not identify the loaded tape"));
    }
    let mut request = crate::pb::SupersedeTailRequest {
        repair: None,
        observed_tape_log_sequence: None,
        tape_uuid: uuid.to_vec(),
        ack_tape_uuid: uuid.to_vec(),
        confirm_supersede: None,
        expected_found: vec![],
    };
    // The actor owns each message. Both calls forward to the same phase sink.
    let phases = phases.map(|sink| std::sync::Arc::new(std::sync::Mutex::new(sink)));
    let forward = || {
        phases.clone().map(|sink| {
            Box::new(move |line: &str| sink.lock().unwrap_or_else(|e| e.into_inner())(line))
                as SupersedePhase
        })
    };
    #[cfg(test)]
    PLR2BW_FR1_LAST_REQUEST.with(|last| *last.borrow_mut() = Some(request.clone()));
    let preview = client
        .supersede_with_phases(request.clone(), forward())
        .map_err(legacy_status)?;
    if let Some(inspection) = preview.inspection {
        use crate::pb::SupersedePath;
        if matches!(
            inspection.path(),
            SupersedePath::Repair | SupersedePath::Completion | SupersedePath::WholeEnd
        ) {
            request.repair = confirm(
                &preview.required_confirmation,
                &preview.found,
                Some(&inspection),
            )
            .ok()
            .flatten();
        }
        if request.repair.is_none() {
            return Ok(SupersedeTailOutcome::InspectionOnly {
                inspection,
                tape_log_sequence: preview.tape_log_sequence,
            });
        }
    } else {
        match confirm(&preview.required_confirmation, &preview.found, None).map_err(refusal)? {
            None => {}
            Some(_) => return Err(refusal("supersede-tail received a repair binding for a whole-end preview; nothing was sent after the preview")),
        }
    }
    request.confirm_supersede = Some(preview.required_confirmation);
    request.observed_tape_log_sequence = Some(preview.tape_log_sequence);
    request.expected_found = preview.found;
    #[cfg(test)]
    PLR2BW_FR1_LAST_REQUEST.with(|last| *last.borrow_mut() = Some(request.clone()));
    let repairing = request
        .repair
        .as_ref()
        .is_some_and(|r| r.path() != crate::pb::SupersedePath::WholeEnd);
    let reply = client
        .supersede_with_phases(request, forward())
        .map_err(legacy_status)?;
    if repairing {
        let Some(inspection) = reply
            .inspection
            .filter(|_| reply.completed && reply.found.is_empty())
        else {
            return Err(refusal("missing completed repair inspection"));
        };
        return Ok(SupersedeTailOutcome::Repaired {
            inspection,
            tape_log_sequence: reply.tape_log_sequence,
        });
    }
    Ok(SupersedeTailOutcome::Superseded(reply.found))
}

/// Operator acknowledgements are checked before the shared finalization admission.
pub struct StandaloneFinalizeRequest {
    pub tape_uuid: TapeUuid,
    pub acknowledge_tape: TapeUuid,
    pub expected_pool_id: Option<String>,
    pub reason: String,
    pub idempotency_key: uuid::Uuid,
}
