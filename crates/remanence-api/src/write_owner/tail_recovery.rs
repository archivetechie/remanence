//! Explicit tail recovery shared by the mounted and library drive actors.
use crate::pb;
use remanence_library::{DriveHandle, DriveHandleSource};
use remanence_state::authority::TapeAuthorityView;
use remanence_state::{
    library_log as lib, library_runtime::LibraryRuntime, AuditActor, SourceLayer,
};
use sha2::{Digest, Sha256};

/// Subtypes of an append refusal. Only the live typed cause can give detail this meaning.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RefusalKind {
    Repair,
    RepairFailure,
    DamagedFilemark,
    Other,
}

pub(super) fn refusal_kind(raise: &lib::FenceRaised) -> Option<RefusalKind> {
    if raise.cause != lib::FenceCause::AppendAdmissionRefused {
        return None;
    }
    raise
        .detail
        .0
        .iter()
        .find_map(|lib::DiagnosticEntry(key, value)| {
            let lib::DiagnosticValue::Text(text) = value else {
                return None;
            };
            if key.as_str() != "kind" {
                return None;
            }
            Some(match text.as_str() {
                "repair" => RefusalKind::Repair,
                "repair-failure" => RefusalKind::RepairFailure,
                "damaged-filemark" => RefusalKind::DamagedFilemark,
                _ => RefusalKind::Other,
            })
        })
}

/// The immutable P-6 evidence of a repair in progress, from the live fold.
struct Rerun {
    fence_seq: u64,
    session_id: lib::Id,
    boundary_partition: u64,
    boundary_lba: u64,
    stretch_first_position: u64,
    stretch_position_count: u64,
    stretch_digest: [u8; 32],
}

fn active_repair(library: &LibraryRuntime, tape: lib::Id) -> Result<Option<Rerun>, tonic::Status> {
    use lib::{DiagnosticEntry, DiagnosticValue as Value};
    let mut repairs = library
        .active_tape_fences(tape)
        .into_iter()
        .filter(|(_, raise)| {
            raise.kind == lib::FenceKind::Write && refusal_kind(raise) == Some(RefusalKind::Repair)
        })
        .collect::<Vec<_>>();
    if repairs.len() > 1 {
        let ids = repairs.iter().map(|(n, _)| *n).collect::<Vec<_>>();
        return Err(tonic::Status::failed_precondition(format!(
            "TornTailMultipleRepairFences: {} active repair fences stand on this tape ({ids:?}); supersede-tail cannot resume; the tape stays closed for writing and readable.", ids.len()
        )));
    }
    let Some((fence_seq, raise)) = repairs.pop() else {
        return Ok(None);
    };
    let invalid = |key: &str| {
        tonic::Status::failed_precondition(format!(
            "TornTailRepairFenceInvalid: active repair fence {fence_seq} has missing or invalid repair metadata ({key}); the tape stays closed for writing and readable."
        ))
    };
    // Fold validation already requires strictly increasing keys.
    let get = |key: &str| {
        raise
            .detail
            .0
            .iter()
            .find_map(|DiagnosticEntry(k, v)| (k.as_str() == key).then_some(v))
    };
    let unsigned = |key| match get(key) {
        Some(Value::Unsigned(n)) => Ok(*n),
        _ => Err(invalid(key)),
    };
    let bytes = |key| match get(key) {
        Some(Value::Bytes(b)) => Ok(b.0.as_slice()),
        _ => Err(invalid(key)),
    };
    Ok(Some(Rerun {
        fence_seq,
        session_id: bytes("session_id")?
            .try_into()
            .map_err(|_| invalid("session_id"))?,
        boundary_partition: unsigned("boundary_partition")?,
        boundary_lba: unsigned("boundary_lba")?,
        stretch_first_position: unsigned("stretch_first_position")?,
        stretch_position_count: unsigned("stretch_position_count")?,
        stretch_digest: bytes("stretch_digest")?
            .try_into()
            .map_err(|_| invalid("stretch_digest"))?,
    }))
}

/// Refuse ambiguous or malformed repairs before either actor starts readiness.
pub(super) fn refuse_incomplete(
    library: &LibraryRuntime,
    tape: lib::Id,
) -> Result<(), tonic::Status> {
    active_repair(library, tape).map(|_| ())
}

pub(super) fn refuse_damaged_filemark(
    library: &LibraryRuntime,
    tape: lib::Id,
) -> Result<(), tonic::Status> {
    for (n, raise) in library.active_tape_fences(tape) {
        if raise.kind == lib::FenceKind::Write
            && refusal_kind(&raise) == Some(RefusalKind::DamagedFilemark)
        {
            let lba = raise
                .detail
                .0
                .iter()
                .find_map(|lib::DiagnosticEntry(key, value)| match value {
                    lib::DiagnosticValue::Unsigned(c) if key.as_str() == "boundary_lba" => {
                        c.checked_sub(1)
                    }
                    _ => None,
                })
                .map_or_else(|| "unknown".into(), |lba| lba.to_string());
            return Err(tonic::Status::failed_precondition(format!(
                "TornTailDamagedFilemark: the filemark at LBA {lba} did not read when the tape was fenced (fence {n}); supersede-tail cannot repair it. Copy the tape's files elsewhere, then retire it with rem tape retire."
            )));
        }
    }
    Ok(())
}

/// Validate the entire entry set before publishing even the first release.
/// A repair's own raise, when supplied, follows the ordered entry set.
fn release_recovery_fences(
    library: &LibraryRuntime,
    tape: lib::Id,
    mut candidates: Vec<u64>,
    allow_suffix: bool,
    own: Option<u64>,
    actor: AuditActor,
    evidence: &str,
) -> Result<(), tonic::Status> {
    #[cfg(test)]
    run_before_release(library);
    let identity = library.tape_state(tape).map(|state| state.tape);
    for n in candidates.iter().copied().chain(own) {
        let refuse = |reason: &str| {
            let published = if own.is_some() && !allow_suffix {
                " The tape is repaired and its records are published."
            } else {
                ""
            };
            tonic::Status::failed_precondition(format!(
                "SupersedeReleaseRefused: fence {n} is {reason}; nothing was released.{published}"
            ))
        };
        let raise = library
            .fence_for_quarantine_id(&format!("library:{n}"))
            .ok_or_else(|| refuse("unreadable"))?;
        if raise.kind != lib::FenceKind::Write
            || identity.is_none_or(|tape| raise.scope != lib::FenceScope::Tape(tape))
        {
            return Err(refuse("out of scope"));
        }
        if !(raise.cause == lib::FenceCause::AppendAdmissionRefused
            || allow_suffix && raise.cause == lib::FenceCause::SessionSuffixContradiction)
        {
            return Err(refuse(&format!("of cause {:?}", raise.cause)));
        }
        if refusal_kind(&raise) == Some(RefusalKind::DamagedFilemark) {
            return Err(refuse("of kind damaged-filemark"));
        }
    }
    candidates.sort_unstable();
    for fence in candidates
        .into_iter()
        .filter(|n| Some(*n) != own)
        .chain(own)
    {
        library
            .append(|authority, view| {
                authority.fence_released(
                    lib::FenceReleased {
                        detail: lib::Bounded(vec![]),
                        fence,
                        evidence: evidence.into(),
                        forced: false,
                    },
                    actor.clone(),
                    SourceLayer::Layer5,
                    view,
                )
            })
            .map_err(|e| tonic::Status::failed_precondition(e.to_string()))?;
    }
    Ok(())
}

/// A structural component can be recognised even when the named identity is undecided.
fn refuse_structural_head(
    kind: Option<remanence_parity::TapeFileKind>,
    c: u64,
) -> Result<(), tonic::Status> {
    use remanence_parity::TapeFileKind;
    let name = match kind {
        Some(TapeFileKind::ParityMap) => "parity map",
        Some(TapeFileKind::TapeIndexReplica) => "tape-index replica",
        Some(TapeFileKind::IndexSeparationExtent) => "index separation extent",
        _ => return Ok(()),
    };
    Err(tonic::Status::failed_precondition(format!(
        "TornTailStructuralHead: the block at LBA {c} begins a {name}, a structural component; supersede-tail cannot repair it in this build. The tape stays closed for writing and readable. Copy the tape's files elsewhere, then retire it with rem tape retire."
    )))
}

/// Recovery either completed the acknowledged discard or only inspected a torn tail.
#[derive(Debug)]
// The inspection answer is returned once per supersede-tail call, so its size costs nothing; boxing it would change every route's interface.
#[allow(clippy::large_enum_variant)]
pub(crate) enum SupersedeResult {
    Superseded(Vec<String>),
    Repaired {
        inspection: pb::TornTailInspection,
        sequence: u64,
    },
    InspectionOnly {
        inspection: crate::pb::TornTailInspection,
        required_confirmation: String,
        sequence: u64,
    },
}

/// Bound operator-facing evidence without splitting UTF-8 or preserving controls.
fn inspection_line(value: &str) -> String {
    let mut line = String::new();
    for ch in value.chars() {
        let ch = if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            '?'
        } else {
            ch
        };
        if line.len() + ch.len_utf8() > 256 {
            break;
        }
        line.push(ch);
    }
    line
}

// The production stretch protects at least 64 MiB and 256 physical positions.
// Test support is enabled only by dev-dependencies under workspace resolver 2.
pub(crate) const PRODUCTION_STRETCH: (u64, u64) = (256, 64 * 1024 * 1024);
const STRETCH_POSITIONS: u64 = if cfg!(any(test, feature = "test-support")) {
    2
} else {
    PRODUCTION_STRETCH.0
};
const STRETCH_BYTES: u64 = if cfg!(any(test, feature = "test-support")) {
    0
} else {
    PRODUCTION_STRETCH.1
};

/// Retain placement for rule 0, even when a later copy query fails.
/// Tape evidence takes precedence over both deferred errors.
struct InspectionStretch {
    count: u64,
    first: Option<u64>,
    placement: Result<Vec<PlacedFile>, String>,
}

/// A committed file's data interval excludes its trailing filemark.
#[derive(PartialEq, Eq)]
struct PlacedFile {
    start: u64,
    mark: u64,
    number: u64,
    name: String,
    kind: String,
    object_id: Option<String>,
}

/// The displayed label is never the selected copy's identity. Keep both,
/// in protected file order, with the reasons this reading may be unsettled.
struct StretchSample {
    outcomes: Vec<(pb::TornTailStretchFile, Option<lib::Id>)>,
    stamp: Option<(u64, u64)>,
    projection_unsettled: bool,
    pending: Option<lib::Id>,
}

impl InspectionStretch {
    fn place(files: &[remanence_state::TapeFileRecord], c: u64) -> Result<Vec<PlacedFile>, String> {
        let mut placed = Vec::new();
        let mut next = Some(0u64);
        for (number, file) in files.iter().enumerate() {
            let start = next
                .filter(|_| file.tape_file_number == number as u64)
                .ok_or_else(|| {
                    format!(
                        "catalogue cannot place file {} before LBA {c}",
                        file.tape_file_number
                    )
                })?;
            if start >= c {
                return Err(format!(
                    "catalogue records file {} at or after the committed boundary LBA {c}",
                    file.tape_file_number
                ));
            }
            let mark = start
                .checked_add(file.block_count)
                .ok_or_else(|| format!("catalogue file placement overflows before LBA {c}"))?;
            // Defer a missing successor until the next row or the final C check.
            next = mark.checked_add(1);
            let name = match &file.object_id {
                Some(id) => format!("object {id}"),
                None => format!("{} file {}", file.kind, file.tape_file_number),
            };
            placed.push(PlacedFile {
                start,
                mark,
                number: file.tape_file_number,
                name,
                kind: file.kind.clone(),
                object_id: file.object_id.clone(),
            });
        }
        if placed.is_empty() || next != Some(c) {
            return Err(format!(
                "catalogue's last file does not end at committed boundary LBA {c}"
            ));
        }
        Ok(placed)
    }

    /// Apply the identical intersection to the display and the retained object ids.
    fn protected_files(
        first: Option<u64>,
        files: &[PlacedFile],
    ) -> impl Iterator<Item = &PlacedFile> {
        files
            .iter()
            .filter(move |f| f.start < f.mark && f.mark > first.unwrap_or(0))
    }

    /// Take one whole-stretch reading before rule 0. The selector only does
    /// placement arithmetic. It carries the original ids into a diagnostic
    /// reading even if the current projection no longer names those files.
    fn sample(
        index: &remanence_state::CatalogIndex,
        library: &LibraryRuntime,
        tape: lib::Id,
        c: u64,
        size: u32,
        retained: Option<&[PlacedFile]>,
    ) -> (Self, Result<StretchSample, remanence_state::StateError>) {
        let (positions, bytes) = (STRETCH_POSITIONS, STRETCH_BYTES);
        #[cfg(test)]
        let (positions, bytes) = if super::tests::PLR2I_PRODUCTION_STRETCH.get() {
            PRODUCTION_STRETCH
        } else {
            (positions, bytes)
        };
        let count = positions.max(bytes.div_ceil(u64::from(size)));
        #[cfg(feature = "test-support")]
        let count = crate::engine::drive_adapter::repair_fixture::positions(&tape)
            .map_or(count, |n| n.max(count));
        let first = (c > count + 1).then(|| c - count);
        let mut placement = None;
        let snapshot = index.stretch_snapshot(&tape, |rows| {
            let placed = Self::place(rows, c);
            let ids = Self::protected_files(first, placed.as_deref().unwrap_or_default())
                .chain(Self::protected_files(first, retained.unwrap_or_default()))
                .filter(|file| file.base_condition() == pb::TornTailCondition::StatementNeeded)
                .filter_map(|file| file.object_id.clone())
                .collect();
            placement = Some(placed);
            ids
        });
        let placement = placement.unwrap_or_else(|| {
            let error = snapshot
                .as_ref()
                .expect_err("selector runs after reading tape files");
            Err(format!(
                "catalogue file lookup failed before LBA {c}: {error}"
            ))
        });
        let stretch = Self {
            count,
            first,
            placement,
        };
        let sample = snapshot.map(|snapshot| {
            // The read transaction and core have both been released. No
            // authority guard survives copy_standing, including on an empty stretch.
            let tapes = std::iter::once(tape)
                .chain(snapshot.tapes.keys().copied())
                .collect::<Vec<_>>();
            let standing = library.copy_standing(&tapes);
            #[cfg(test)]
            super::tests::plr2bw_record_copy(
                library.manifest().library_uuid(),
                &snapshot,
                &standing,
            );
            let projection_unsettled = standing
                .values()
                .any(|s| s.projection_dirty || s.lagging || s.dirty_tape);
            let files =
                retained.unwrap_or_else(|| stretch.placement.as_deref().unwrap_or_default());
            let outcomes = Self::protected_files(first, files)
                .map(|file| file.copy_condition(tape, &snapshot, &standing))
                .collect::<Vec<_>>();
            let pending = std::iter::once(tape)
                .chain(outcomes.iter().filter_map(|(_, selected)| *selected))
                .find(|id| standing[id].pending);
            StretchSample {
                outcomes,
                stamp: snapshot.stamp,
                projection_unsettled,
                pending,
            }
        });
        (stretch, sample)
    }

    /// Inspection reports a single reading without claiming coherence.
    fn wire(&self, sample: StretchSample) -> pb::TornTailStretch {
        if sample.stamp.is_none() || sample.projection_unsettled || sample.pending.is_some() {
            tracing::debug!(stamp = ?sample.stamp, projection_unsettled = sample.projection_unsettled, pending = ?sample.pending, "unsettled torn-tail inspection");
        }
        pb::TornTailStretch {
            first_position: self.first,
            position_count: Some(self.count),
            files: sample
                .outcomes
                .into_iter()
                .map(|(shown, _)| shown)
                .collect(),
        }
    }
}

impl PlacedFile {
    fn base_condition(&self) -> pb::TornTailCondition {
        use pb::TornTailCondition as Condition;
        match self.kind.as_str() {
            "parity_sidecar" | "parity_map" => Condition::Parity,
            "object" => Condition::StatementNeeded,
            _ => Condition::NotCovered,
        }
    }

    /// Choose in native catalogue order. Either fence source can rule out
    /// an instance, independently of whether it has ever been verified.
    fn copy_condition(
        &self,
        tape: lib::Id,
        snapshot: &remanence_state::index::StretchSnapshot,
        standing: &std::collections::BTreeMap<
            lib::Id,
            remanence_state::library_runtime::CopyStanding,
        >,
    ) -> (pb::TornTailStretchFile, Option<lib::Id>) {
        use pb::{TapeIndexVerificationState as Verification, TornTailCondition as Condition};
        let condition = self.base_condition();
        let mut file = pb::TornTailStretchFile {
            name: self.name.clone(),
            condition: condition as i32,
            copy_tape: None,
            copy_verified_at: None,
        };
        let (Condition::StatementNeeded, Some(id)) = (condition, &self.object_id) else {
            return (file, None);
        };
        for instance in &snapshot.instances[id] {
            let Ok(uuid) = lib::Id::try_from(instance.tape_uuid.as_slice()) else {
                continue;
            };
            if uuid == tape || instance.status != "committed" {
                continue;
            }
            let facts = &standing[&uuid];
            if !facts.live
                || facts.fenced
                || !snapshot.fences[&uuid].is_empty()
                || facts.contradicted
                || facts.lagging
            {
                continue;
            }
            let row = snapshot.tapes[&uuid].as_ref();
            let verdict = row.and_then(|t| t.last_verification_state);
            if verdict == Some(Verification::RecoveryRequired as i32) {
                continue;
            }
            file.condition = Condition::CopyElsewhere as i32;
            file.copy_tape = Some(
                row.and_then(|t| t.voltag.clone())
                    .unwrap_or_else(|| uuid::Uuid::from_bytes(uuid).to_string()),
            );
            if verdict == Some(Verification::VerifiedComplete as i32) {
                file.copy_verified_at = row.and_then(|t| t.last_verified_at_utc.clone());
            }
            return (file, Some(uuid));
        }
        (file, None)
    }
}

fn condition_changed(reason: impl std::fmt::Display) -> tonic::Status {
    tonic::Status::failed_precondition(format!("TornTailConditionChanged: {reason}. Nothing was written. The tape stays closed for writing and readable. Run supersede-tail again to resume or inspect the repair."))
}

/// Keep the winning category so decision stages preserve their existing order.
#[derive(Debug, PartialEq, Eq)]
enum ProtectedDifference {
    Mapping(String, String),
    Outcome(String, String, String),
}

impl ProtectedDifference {
    fn refusal(self) -> tonic::Status {
        condition_changed(match self {
            Self::Mapping(before, after) => {
                format!("protected placement changed from {before} to {after}")
            }
            Self::Outcome(name, before, after) => {
                format!("{name} changed from {before} to {after}")
            }
        })
    }
}

impl InspectionStretch {
    /// Walk protected files in physical order; placement wins only within its index.
    fn first_difference(
        &self,
        current: &Self,
        outcomes: Option<(&StretchSample, &StretchSample)>,
    ) -> Result<Option<ProtectedDifference>, tonic::Status> {
        let placed = self.placement.as_deref().expect("confirmed placement");
        let actual = current.placement.as_deref().map_err(condition_changed)?;
        let mut before = Self::protected_files(self.first, placed);
        let mut after = Self::protected_files(current.first, actual);
        let describe = |file: Option<&PlacedFile>| {
            file.map_or_else(
                || "no file".into(),
                |f| {
                    format!(
                        "file {} {} ({}) at {} through mark {}",
                        f.number,
                        inspection_line(&f.name),
                        inspection_line(&f.kind),
                        f.start,
                        f.mark
                    )
                },
            )
        };
        let mut index = 0;
        loop {
            let pair = (before.next(), after.next());
            if pair == (None, None) {
                return Ok(None);
            }
            if pair.0 != pair.1 {
                return Ok(Some(ProtectedDifference::Mapping(
                    describe(pair.0),
                    describe(pair.1),
                )));
            }
            if let Some((prior, sample)) = outcomes {
                let (a, old) = &prior.outcomes[index];
                let (b, new) = &sample.outcomes[index];
                if a.condition != b.condition || old != new {
                    let fact = |file: &pb::TornTailStretchFile, uuid: &Option<lib::Id>| {
                        let name = file.condition().as_str_name();
                        uuid.map_or_else(
                            || name.to_owned(),
                            |id| format!("{name} on {}", uuid::Uuid::from_bytes(id)),
                        )
                    };
                    return Ok(Some(ProtectedDifference::Outcome(
                        inspection_line(&a.name),
                        fact(a, old),
                        fact(b, new),
                    )));
                }
            }
            index += 1;
        }
    }

    /// The two catalogue readings bracket the first runtime reading. Each
    /// retry slides the pair by one. Neither guard survives a sample.
    fn decide(
        &self,
        index: &remanence_state::CatalogIndex,
        library: &LibraryRuntime,
        tape: lib::Id,
        c: u64,
        size: u32,
        repair: &pb::SupersedeRepairConfirmation,
    ) -> Result<(), tonic::Status> {
        let mut previous: Option<StretchSample> = None;
        for number in 1..=5 {
            #[cfg(test)]
            super::tests::plr2bw_stage(library, index, super::tests::RepairStage::Before(number));
            if previous.as_ref().is_some_and(|p| p.projection_unsettled) {
                library
                    .catch_up()
                    .map_err(|e| condition_changed(format!("catalogue catch-up failed ({e})")))?;
                #[cfg(test)]
                super::tests::plr2bw_stage(library, index, super::tests::RepairStage::CatchUp);
            }
            let (reading, sample) = Self::sample(index, library, tape, c, size, None);
            let difference =
                self.first_difference(&reading, previous.as_ref().zip(sample.as_ref().ok()))?;
            if matches!(difference, Some(ProtectedDifference::Mapping(..))) {
                return Err(difference.unwrap().refusal());
            }
            let sample =
                sample.map_err(|e| condition_changed(format!("catalogue reading failed ({e})")))?;
            #[cfg(test)]
            super::tests::plr2bw_stage(
                library,
                index,
                super::tests::RepairStage::Sample {
                    stamp: sample.stamp,
                    pending: sample.pending,
                    unsettled: sample.projection_unsettled,
                    outcomes: sample.outcomes.clone(),
                },
            );
            if let Some(difference) = difference {
                return Err(difference.refusal());
            }
            if let Some(prior) = previous {
                if prior.settled() && sample.settled() && prior.stamp == sample.stamp {
                    // Statements bound at H18 still stand if a copy appeared.
                    return check_repair_conditions(repair, self, &self.wire(sample), false);
                }
            }
            if number == 5 {
                return Err(condition_changed(match sample.pending {
                    Some(id) => format!(
                        "a pending library record names tape {}",
                        uuid::Uuid::from_bytes(id)
                    ),
                    None => "the catalogue changed under every reading".into(),
                }));
            }
            previous = Some(sample);
        }
        unreachable!("the fifth sample decides or refuses")
    }
}

impl StretchSample {
    fn settled(&self) -> bool {
        self.stamp.is_some() && self.pending.is_none() && !self.projection_unsettled
    }
}

/// A single-use capability for this drive's final approach.
struct RepairProof {
    tape: lib::Id,
    partition: u32,
    lba: u64,
    generation: u64,
}

// SAFETY: Only final_approach constructs this value, after a newly bound
// reload, exact LOCATE and generation check. The same exclusive drive is
// retained without commands across the decision and consumes it once.
unsafe impl remanence_library::RecoveryWriteProof for RepairProof {
    fn into_recovery_boundary(self) -> (lib::Id, u32, u64, u64) {
        (self.tape, self.partition, self.lba, self.generation)
    }
}

/// Step 6. The preparation left the proved volume at BOT.
fn final_approach(
    drive: &mut DriveHandle,
    tape: lib::Id,
    cursor: remanence_library::TapePosition,
) -> Result<RepairProof, tonic::Status> {
    let generation = drive.identity_generation();
    let target = cursor
        .lba
        .checked_sub(1)
        .ok_or_else(|| tonic::Status::failed_precondition("missing committed filemark position"))?;
    let pos = drive
        .locate(target)
        .map_err(|e| tonic::Status::failed_precondition(format!("repair LOCATE: {e}")))?;
    if pos.partition != cursor.partition
        || pos.lba != target
        || drive.identity_generation() != generation
    {
        return Err(tonic::Status::failed_precondition(format!(
            "repair LOCATE did not prove {}:{target} on the reloaded tape",
            cursor.partition
        )));
    }
    Ok(RepairProof {
        tape,
        partition: pos.partition,
        lba: pos.lba,
        generation,
    })
}

/// A failed comparison carries the first command evidence and every
/// differing position that could be read without losing the cursor.
struct RepairFailure {
    failure: &'static str,
    answer: String,
    evidence: Option<lib::CompletionEvidence>,
    differences: Vec<(u64, String)>,
}

impl RepairFailure {
    fn new(
        failure: &'static str,
        answer: String,
        evidence: Option<&remanence_library::outcome::CompletionEvidence>,
    ) -> Self {
        Self {
            failure,
            answer,
            evidence: evidence.map(Into::into),
            differences: vec![],
        }
    }

    fn io(failure: &'static str, command: &str, error: &remanence_library::TapeIoError) -> Self {
        let evidence = error.completion_evidence();
        let reason =
            if evidence.fact == remanence_library::outcome::CompletionFact::PostTransferFailure {
                format!("auxiliary READ POSITION failed ({error})")
            } else if evidence.host_status == Some(remanence_scsi::error::SG_ERR_DID_TIME_OUT) {
                "host timeout".into()
            } else {
                inspection_answer(error)
            };
        Self::new(
            failure,
            format!("{command} answered {reason}"),
            Some(&evidence),
        )
    }
}

/// Step 8, rule 4. A GOOD or informational filemark result is not proof
/// of the end. Rewind to invalidate the drive's read-after-write view.
fn prove_rewrite(
    drive: &mut DriveHandle,
    cursor: remanence_library::TapePosition,
    first: u64,
    saved: &SavedStretch,
    size: u32,
) -> Result<(), RepairFailure> {
    use remanence_library::{SpaceKind, TapeIoErrorKind};
    let c = cursor.lba;
    let approach = |drive: &mut DriveHandle, lba: u64| {
        drive
            .rewind()
            .map_err(|e| RepairFailure::io("end-not-proven", "REWIND", &e))?;
        let pos = drive
            .locate(lba)
            .map_err(|e| RepairFailure::io("end-not-proven", "LOCATE", &e))?;
        if pos.partition != cursor.partition || pos.lba != lba {
            return Err(RepairFailure::new(
                "end-not-proven",
                format!(
                    "LOCATE to {}:{lba} returned {}:{}",
                    cursor.partition, pos.partition, pos.lba
                ),
                drive.last_command_outcome().map(|o| &o.evidence),
            ));
        }
        Ok(())
    };
    approach(drive, first)?;
    let mut buffer = vec![0; size as usize];
    let mut mismatch: Option<RepairFailure> = None;
    for (lba, expected) in (first..c).zip(&saved.positions) {
        let (answer, lost) = match drive.read_block(&mut buffer) {
            Ok(n)
                if n == buffer.len()
                    && lba != c - 1
                    && position_digest(Some(&buffer[..n])) == *expected =>
            {
                continue
            }
            Ok(n) => (format!("a different block of {n} bytes"), false),
            Err(e) if matches!(e.kind, TapeIoErrorKind::FilemarkEncountered) => {
                if position_digest(None) == *expected {
                    continue;
                }
                ("an unexpected filemark".into(), false)
            }
            Err(e) => (inspection_answer(&e), true),
        };
        let failure = mismatch.get_or_insert_with(|| {
            RepairFailure::new(
                "stretch-differs",
                format!("READ at LBA {lba} answered {answer}"),
                drive.last_command_outcome().map(|o| &o.evidence),
            )
        });
        failure.differences.push((lba, answer));
        if lost {
            break;
        }
    }
    if let Some(failure) = mismatch {
        return Err(failure);
    }
    approach(drive, c - 1)?;
    match drive.read_block(&mut buffer) {
        Err(e) if matches!(e.kind, TapeIoErrorKind::FilemarkEncountered) => (),
        other => {
            let answer = other.map_or_else(
                |e| inspection_answer(&e),
                |n| format!("a block of {n} bytes"),
            );
            let mut failure = RepairFailure::new(
                "stretch-differs",
                format!("filemark at LBA {} answered {answer}", c - 1),
                drive.last_command_outcome().map(|o| &o.evidence),
            );
            failure.differences.push((c - 1, answer));
            return Err(failure);
        }
    }
    match drive.read_block(&mut buffer) {
        Err(e) if e.is_physical_eod() => (),
        Err(e) => {
            return Err(RepairFailure::io(
                "end-not-proven",
                &format!("READ at LBA {c}"),
                &e,
            ))
        }
        Ok(n) => {
            return Err(RepairFailure::new(
                "end-not-proven",
                format!("READ at LBA {c} answered {n} bytes"),
                drive.last_command_outcome().map(|o| &o.evidence),
            ))
        }
    }
    let space = drive
        .space(0, SpaceKind::EndOfData)
        .map_err(|e| RepairFailure::io("end-not-proven", "SPACE to end of data", &e))?;
    // The inline READ POSITION is mandatory even on a boundary stop.
    let pos = space.position_after;
    if pos.partition != cursor.partition || pos.lba != c {
        return Err(RepairFailure::new(
            "end-not-proven",
            format!(
                "SPACE returned {}:{}, expected {}:{c}",
                pos.partition, pos.lba, cursor.partition
            ),
            drive.last_command_outcome().map(|o| &o.evidence),
        ));
    }
    Ok(())
}

/// P-6 list limits apply to encoded UTF-8 bytes, including separators and
/// the count of omitted entries. Never split a name.
fn failure_list(values: &[String]) -> String {
    let mut n = values.len().min(64);
    loop {
        let mut text = values[..n].join(", ");
        if n < values.len() {
            if n > 0 {
                text.push_str(", ");
            }
            text.push_str(&format!("+{}", values.len() - n));
        }
        if text.len() <= 4096 {
            return text;
        }
        n -= 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn record_repair_failure(
    index: &remanence_state::CatalogIndex,
    library: &LibraryRuntime,
    actor: AuditActor,
    at: lib::TapeAt,
    barcode: Option<&str>,
    session: lib::Id,
    cursor: remanence_library::TapePosition,
    size: u32,
    stretch: &InspectionStretch,
    repair: &pb::SupersedeRepairConfirmation,
    failure: RepairFailure,
) -> tonic::Status {
    use lib::{DiagnosticEntry as Entry, DiagnosticValue as Value};
    let tape = at.tape.uuid;
    let files = stretch.placement.as_deref().expect("confirmed placement");
    let file_at = |lba: u64| files.iter().find(|f| f.start <= lba && lba <= f.mark);
    // Render retained position evidence identically for confirmed and unconfirmed raises.
    let sentences = |assessment: &Result<
        std::collections::BTreeMap<u64, pb::TornTailStretchFile>,
        String,
    >| {
        let mut text = String::new();
        for &(lba, ref answer) in &failure.differences {
            let file = file_at(lba);
            let name = file.map_or_else(|| "filemark".into(), |f| inspection_line(&f.name));
            let condition = match file.filter(|f| {
                lba < f.mark && f.base_condition() == pb::TornTailCondition::StatementNeeded
            }) {
                None => "no data file".into(),
                Some(f) => match assessment {
                    Err(reason) => format!("condition unknown ({reason})"),
                    Ok(rows) => match rows.get(&f.number).and_then(|row| row.copy_tape.as_ref()) {
                        Some(copy) => format!("copy recorded on {}", inspection_line(copy)),
                        None if f
                            .object_id
                            .as_ref()
                            .is_some_and(|id| repair.originals_held.contains(id)) =>
                        {
                            "original held (statement)".into()
                        }
                        None => "no copy stands now".into(),
                    },
                },
            };
            text.push_str(&format!(" LBA {lba}, {name}, {answer}, {condition}."));
        }
        text
    };
    let mut detail = crate::append_admission::tape_fence_detail(barcode, None);
    detail.0.extend([
        Entry(
            "answer".into(),
            Value::Text(inspection_line(&failure.answer).as_str().into()),
        ),
        Entry("boundary_lba".into(), Value::Unsigned(cursor.lba)),
        Entry(
            "boundary_partition".into(),
            Value::Unsigned(cursor.partition.into()),
        ),
        Entry("failure".into(), Value::Text(failure.failure.into())),
        Entry("kind".into(), Value::Text("repair-failure".into())),
        Entry(
            "session_id".into(),
            Value::Bytes(lib::Blob(session.to_vec())),
        ),
    ]);
    if !failure.differences.is_empty() {
        let positions = failure
            .differences
            .iter()
            .map(|(lba, _)| lba.to_string())
            .collect::<Vec<_>>();
        let mut names = failure
            .differences
            .iter()
            .filter_map(|(lba, _)| file_at(*lba))
            .map(|f| f.name.clone())
            .collect::<Vec<_>>();
        names.dedup();
        detail.0.push(Entry(
            "positions".into(),
            Value::Text(failure_list(&positions).as_str().into()),
        ));
        detail.0.push(Entry(
            "files".into(),
            Value::Text(failure_list(&names).as_str().into()),
        ));
    }
    detail.0.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    if let Err(e) = crate::append_admission::raise_append_fence(
        library,
        at.tape,
        actor,
        failure.evidence,
        Some(at),
        detail,
    ) {
        let differences = sentences(&Err("repair-failure fence not confirmed".into()));
        return tonic::Status::unavailable(format!("TornTailRepairFailed: {}. Cannot confirm durable repair-failure fence ({e}).{differences} The tape stays closed for writing and readable. run supersede-tail again to resume or inspect the repair.",failure.answer));
    }
    #[cfg(test)]
    super::tests::plr2bw_stage(library, index, super::tests::RepairStage::Fenced);
    let mut text = format!(
        "TornTailRepairFailed: {}. {}.",
        failure.failure, failure.answer
    );
    if !failure.differences.is_empty() {
        // Only after the fence is durable. Retain the originally protected
        // files even if the damaged tape's projection has since changed.
        #[cfg(test)]
        super::tests::plr2bw_stage(library, index, super::tests::RepairStage::Diagnostic);
        let (reading, sample) =
            InspectionStretch::sample(index, library, tape, cursor.lba, size, Some(files));
        let assessment = sample
            .map_err(|e| inspection_line(&e.to_string()))
            .and_then(|sample| {
                reading.placement.as_ref().map_err(|e| inspection_line(e))?;
                if !sample.settled() {
                    return Err("unsettled catalogue or pending library record".into());
                }
                Ok(InspectionStretch::protected_files(stretch.first, files)
                    .zip(sample.outcomes)
                    .map(|(file, (shown, _))| (file.number, shown))
                    .collect::<std::collections::BTreeMap<_, _>>())
            });
        text.push_str(&sentences(&assessment));
    }
    tonic::Status::failed_precondition(format!("{text} The tape stays closed for writing and readable. run supersede-tail again to resume or inspect the repair."))
}

/// Format evidence for a refusal without parsing or classifying sense text.
fn inspection_answer(error: &remanence_library::TapeIoError) -> String {
    let evidence = error.completion_evidence();
    if crate::append_admission::timed_out_read(&evidence) {
        "no answer within its time limit".into()
    } else if let Some(s) = evidence.current_sense() {
        format!("{:02x}/{:02x}/{:02x}", s.key, s.asc, s.ascq)
    } else {
        error.to_string()
    }
}

/// A command that says too little about the saved stretch or torn end fails closed.
fn unclassified(command: &str, lba: u64, answer: impl std::fmt::Display) -> tonic::Status {
    tonic::Status::failed_precondition(format!(
        "TornTailUnclassified: {command} at LBA {lba} answered {answer}; nothing was written."
    ))
}

/// Every inspection LOCATE must return the exact partition and position requested.
fn inspection_locate(
    drive: &mut DriveHandle,
    partition: u32,
    lba: u64,
) -> Result<(), tonic::Status> {
    match drive.locate(lba) {
        Ok(p) if p.partition == partition && p.lba == lba => Ok(()),
        Ok(p) => Err(unclassified(
            "LOCATE",
            lba,
            format!("position {}:{}", p.partition, p.lba),
        )),
        Err(e) => Err(unclassified("LOCATE", lba, inspection_answer(&e))),
    }
}

/// Domain separation keeps a filemark distinct even from a zero-length block.
fn position_digest(block: Option<&[u8]>) -> [u8; 32] {
    match block {
        Some(bytes) => Sha256::new()
            .chain_update([0])
            .chain_update(bytes)
            .finalize()
            .into(),
        None => Sha256::digest([1]).into(),
    }
}

struct SavedStretch {
    positions: Vec<[u8; 32]>,
    digest: [u8; 32],
}

/// Rule 0 reads each saved physical position once. The fence binds their
/// ordered digests, while a later proof needs the individual values too.
fn inspect_saved_stretch(
    drive: &mut DriveHandle,
    partition: u32,
    c: u64,
    size: u32,
    stretch: &InspectionStretch,
) -> Result<SavedStretch, tonic::Status> {
    use remanence_library::TapeIoErrorKind;
    let Some(first) = stretch.first else {
        return Ok(SavedStretch {
            positions: vec![],
            digest: Sha256::digest([]).into(),
        });
    };
    inspection_locate(drive, partition, first)?;
    let mut buffer = vec![0; size as usize];
    let mut positions = Vec::new();
    for lba in first..c {
        match drive.read_block(&mut buffer) {
            Ok(n) if n == size as usize && lba != c - 1 => positions.push(position_digest(Some(&buffer[..n]))),
            Ok(n) => return Err(tonic::Status::failed_precondition(format!(
                "TornTailIneligible: saved position at LBA {lba} answered a block of {n} bytes; expected {}",
                if lba == c - 1 { "the committed filemark" } else { "a whole block or filemark" }
            ))),
            Err(e) if matches!(e.kind, TapeIoErrorKind::FilemarkEncountered) => positions.push(position_digest(None)),
            Err(e) if matches!(e.kind, TapeIoErrorKind::ReadBufferTooSmall { .. }) => {
                return Err(tonic::Status::failed_precondition(format!("TornTailIneligible: saved block at LBA {lba} has another length: {e}")));
            }
            Err(e) => {
                let evidence = e.completion_evidence();
                if evidence.current_medium_damage() || e.is_physical_eod() || crate::append_admission::timed_out_read(&evidence) {
                    let kind = match &stretch.placement {
                        Err(_) => "block or filemark",
                        Ok(files) if lba == c - 1 || files.iter().any(|f| f.mark == lba) => "filemark",
                        Ok(_) => "block",
                    };
                    return Err(tonic::Status::failed_precondition(format!(
                        "TornTailDamagedStretch: the saved {kind} at LBA {lba} did not read ({}); nothing was written. Copy the tape's files elsewhere, then retire it with rem tape retire (which refuses while parity closeout is due). If supersede-tail already ran on this cartridge since it was loaded, reload it and run supersede-tail again.", inspection_answer(&e)
                    )));
                }
                return Err(unclassified("READ", lba, inspection_answer(&e)));
            }
        }
    }
    let digest = Sha256::digest(positions.as_flattened()).into();
    Ok(SavedStretch { positions, digest })
}

/// Only a physical end of data requires checking consumption of a crash acknowledgement.
enum BoundaryRead {
    EndOfData(Box<crate::append_admission::TornTailEvidence>, SavedStretch),
    CrossedFilemark,
    Inspected(
        Box<crate::append_admission::TornTailEvidence>,
        crate::pb::TornTailShape,
        SavedStretch,
    ),
}

/// Rule 1 keeps one READ and at most one SPACE, leaving complete files to admission.
fn inspect_torn_end(
    drive: &mut DriveHandle,
    uuid: &[u8; 16],
    size: u32,
    cursor: remanence_library::TapePosition,
    snapshot: &remanence_state::tape_log::authority::AuthoritySnapshot,
    stretch: &InspectionStretch,
    rerun: Option<&Rerun>,
) -> Result<BoundaryRead, tonic::Status> {
    use crate::append_admission::{TornTailEvidence, TornTailIdentity, TornTailSite};
    use crate::pb::TornTailShape;
    use remanence_library::{SpaceKind, TapeIoErrorKind};
    use remanence_parity::TapeFileKind;
    let c = cursor.lba;
    let saved = inspect_saved_stretch(drive, cursor.partition, c, size, stretch)?;
    if let Some(r) = rerun {
        if stretch.first != Some(r.stretch_first_position)
            || saved.positions.len() as u64 != r.stretch_position_count
            || saved.digest != r.stretch_digest
        {
            return Err(tonic::Status::failed_precondition(format!(
                "TornTailStretchChanged: the stretch differs from the copy taken before the write (fence {}); the tape stays closed for writing and readable.", r.fence_seq
            )));
        }
    }
    if stretch.first.is_none() {
        inspection_locate(drive, cursor.partition, c)?;
    }
    let mut bytes = vec![0; size as usize];
    let summary = snapshot.tape_summary();
    let interrupted_closeout = summary.open_session.is_none()
        && summary.last_session_end.as_ref().is_some_and(|end| {
            end.cursor.partition == cursor.partition
                && end.cursor.lba == c
                && end.tail_file_count == 0
        })
        && summary.closeout_due();
    let (moved, whole, read) = match drive.read_block(&mut bytes) {
        Err(e) if e.is_physical_eod() => {
            let mut record =
                TornTailEvidence::partial(c, 0, true, vec![], vec![], e.completion_evidence());
            record.cursor = Some(cursor);
            record.site = Some(if summary.open_session.is_some() {
                TornTailSite::OpenFirstRead
            } else {
                TornTailSite::EndedEod
            });
            return Ok(BoundaryRead::EndOfData(Box::new(record), saved));
        }
        Err(e) if rerun.is_some() && matches!(e.kind, TapeIoErrorKind::FilemarkEncountered) => {
            return Ok(BoundaryRead::CrossedFilemark)
        }
        _ if interrupted_closeout => {
            return Err(tonic::Status::failed_precondition(format!(
                "TornTailInterruptedCloseout: the session ended at LBA {c} and its closeout sidecar was cut; this build cannot repair it. Copy the tape's files elsewhere with rem tape restore --scan (on a drive outside a library), or wait for a build that can repair it."
            )));
        }
        Ok(n) if n == size as usize => {
            let read = drive
                .last_command_outcome()
                .ok_or_else(|| unclassified("READ", c, "no completion evidence"))?
                .evidence
                .clone();
            (n, true, read)
        }
        Ok(n) => return Err(unclassified("READ", c, format!("a block of {n} bytes"))),
        Err(e) if matches!(e.kind, TapeIoErrorKind::FilemarkEncountered) => {
            return Ok(BoundaryRead::CrossedFilemark)
        }
        Err(e) => {
            let read = e.completion_evidence();
            if !matches!(e.kind, TapeIoErrorKind::ReadBufferTooSmall { .. })
                && read.current_medium_damage()
                && read.transferred_bytes.is_some_and(|n| n <= u64::from(size))
            {
                (
                    read.transferred_bytes.expect("known byte count") as usize,
                    false,
                    read,
                )
            } else {
                return Err(unclassified("READ", c, inspection_answer(&e)));
            }
        }
    };
    bytes.truncate(moved);
    let mut record = TornTailEvidence::partial(
        c,
        u64::from(whole),
        true,
        vec![],
        if moved == 0 { vec![] } else { vec![bytes] },
        read,
    );
    record.cursor = Some(cursor);
    record.failing_lba = c;
    let named = summary.open_session.is_none()
        && summary
            .last_session_end
            .as_ref()
            .is_some_and(|e| e.tail_file_count > 0);
    record.site = Some(if summary.open_session.is_some() {
        TornTailSite::OpenFirstRead
    } else {
        TornTailSite::EndedEod
    });
    if moved == 0 {
        return Ok(BoundaryRead::Inspected(
            Box::new(record),
            TornTailShape::NothingReadable,
            saved,
        ));
    }
    record.head.observe_open(uuid, size);
    let sidecar = record.head.kind == Some(TapeFileKind::ParitySidecar);
    if sidecar && !(summary.open_session.is_some() && summary.closeout_due()) {
        return Err(tonic::Status::failed_precondition(
            "TornTailForeignHead: parity sidecar at the committed boundary",
        ));
    }
    if named {
        let mut first = true;
        snapshot
            .visit_session_tail(&mut |file| {
                if first {
                    record.head.observe_named(uuid, size, &file.identity);
                    first = false;
                }
                Ok(())
            })
            .map_err(crate::status_from_state_error)?;
        record.site = Some(TornTailSite::NamedFile { index: 0 });
        if let TornTailIdentity::Differs { reason } = &record.head.identity {
            return Err(tonic::Status::failed_precondition(format!(
                "TornTailForeignHead: {}",
                inspection_line(reason)
            )));
        }
    } else if record.head.bootstrap_magic == Some(true) {
        return Err(tonic::Status::failed_precondition(
            "TornTailForeignHead: bootstrap header at the committed boundary",
        ));
    }
    refuse_structural_head(record.head.kind, c)?;
    if !whole {
        inspection_locate(drive, cursor.partition, c)?;
    }
    let shape = if sidecar {
        TornTailShape::CloseoutSidecar
    } else {
        TornTailShape::TornFile
    };
    match drive.space(1, SpaceKind::Filemarks) {
        Ok(s) if s.units_traversed == 1 => Ok(BoundaryRead::CrossedFilemark),
        Ok(s)
            if s.stopped_at_boundary
                && s.units_traversed == 0
                && drive.last_command_outcome().is_some_and(|o| {
                    o.evidence.opcode == Some(0x11)
                        && o.evidence
                            .current_sense()
                            .is_some_and(|s| (s.key, s.asc, s.ascq) == (8, 0, 5))
                }) =>
        {
            Ok(BoundaryRead::Inspected(Box::new(record), shape, saved))
        }
        Err(e) if e.is_end_of_data_not_found(0x11) => {
            Ok(BoundaryRead::Inspected(Box::new(record), shape, saved))
        }
        Ok(s) => {
            let answer = drive
                .last_command_outcome()
                .and_then(|o| o.evidence.current_sense())
                .map_or_else(
                    || format!("{s:?}"),
                    |sense| format!("{:02x}/{:02x}/{:02x}", sense.key, sense.asc, sense.ascq),
                );
            Err(unclassified("SPACE", c, answer))
        }
        Err(e) => Err(unclassified("SPACE", c, inspection_answer(&e))),
    }
}

/// Actor-owned inputs kept outside normal write-session configuration.
pub(crate) struct RepairInput<'a> {
    pub(super) confirmation: Option<&'a pb::SupersedeRepairConfirmation>,
    // Reload uses the actual actor store, which can differ from the state store.
    pub(super) _calibration_store: &'a remanence_state::CalibrationControlStore,
    pub(super) phases: Option<crate::standalone_write::SupersedePhase>,
}

fn path_changed(preview: i32, current: pb::SupersedePath) -> tonic::Status {
    let name = |path: pb::SupersedePath| path.as_str_name().trim_start_matches("SUPERSEDE_PATH_");
    let previous = pb::SupersedePath::try_from(preview)
        .map_or_else(|_| format!("unknown ({preview})"), |p| name(p).to_owned());
    tonic::Status::failed_precondition(format!("TailPreviewPathChanged: the preview's path was {previous}, this call's is {}. Preview supersede-tail again.",name(current)))
}

/// The native digest covers a single frame. Independently require the actual
/// session and both coordinates, retaining presence even when a value is zero.
fn check_preview_reference(
    preview: Option<&pb::SupersedeNativeReference>,
    current: &pb::SupersedeNativeReference,
) -> Result<(), tonic::Status> {
    let stale = |field: &str| {
        tonic::Status::failed_precondition(format!(
        "TailPreviewStale: missing, malformed or changed {field}. Preview supersede-tail again."
    ))
    };
    let echoed = preview.ok_or_else(|| stale("native reference"))?;
    if echoed.sequence != current.sequence {
        return Err(stale("tape-log sequence"));
    }
    if echoed.record_digest != current.record_digest {
        return Err(stale("record digest"));
    }
    let bound = echoed
        .binding
        .as_ref()
        .ok_or_else(|| stale("preview binding"))?;
    let actual = current.binding.as_ref().expect("fresh repair binding");
    if bound.session_id != actual.session_id {
        return Err(stale("session id"));
    }
    if bound.cursor_partition != actual.cursor_partition {
        return Err(stale("cursor partition"));
    }
    if bound.cursor_lba != actual.cursor_lba {
        return Err(stale("cursor LBA"));
    }
    Ok(())
}

/// Resolve statements against retained placement, never against rendered names.
fn check_repair_conditions(
    repair: &pb::SupersedeRepairConfirmation,
    stretch: &InspectionStretch,
    wire: &pb::TornTailStretch,
    reject_extra: bool,
) -> Result<(), tonic::Status> {
    use pb::TornTailCondition as Condition;
    let refuse = |message: String| tonic::Status::failed_precondition(message);
    match pb::RestoredStateAnswer::try_from(repair.restored_state) {
        Ok(pb::RestoredStateAnswer::NotRestored) => {}
        Ok(pb::RestoredStateAnswer::Restored) => return Err(refuse("TornTailRestoredState: this state was restored from an older copy. The tape stays readable and closed for writing. Keep it so, withdraw it with rem tape retire, or start the service from a newer copy of the state directory.".into())),
        _ => return Err(refuse("SupersedeRestoredStateRequired: say whether this state was restored from an older copy with --restored-state no or yes.".into())),
    }
    let placed = stretch.placement.as_ref().expect("validated placement");
    let mut required = std::collections::BTreeSet::new();
    let mut missing = Vec::new();
    for (file, shown) in InspectionStretch::protected_files(stretch.first, placed).zip(&wire.files)
    {
        match shown.condition() {
            Condition::NotCovered | Condition::Unspecified => return Err(refuse(format!(
                "TornTailNotCovered: {} ({}) lies in the stretch and no condition covers that kind; the tape stays closed for writing and readable. Copy the tape's files elsewhere, then retire it.",
                inspection_line(&file.name), inspection_line(&file.kind)
            ))),
            Condition::StatementNeeded => {
                if let Some(id) = &file.object_id {
                    required.insert(id);
                    if !repair.originals_held.contains(id) {
                        missing.push(inspection_line(id));
                    }
                } else {
                    missing.push(inspection_line(&file.name));
                }
            },
            Condition::Parity | Condition::CopyElsewhere => {}
        }
    }
    if !missing.is_empty() {
        return Err(refuse(format!("TornTailOriginalNeeded: {} requires a retained object id and a statement that you hold the original. The tape stays closed for writing and readable. Copy the tape's files elsewhere, then retire it.",missing.join(", "))));
    }
    if let Some(extra) = repair
        .originals_held
        .iter()
        .find(|id| reject_extra && !required.contains(id))
    {
        return Err(refuse(format!("SupersedeStatementMismatch: {} is not a requested object id. Preview supersede-tail again.",inspection_line(extra))));
    }
    Ok(())
}

/// Step 1 permits only append refusals. The ordinary whole-end path also
/// admits a session suffix contradiction and retains its separate release rule.
fn check_repair_fences(library: &LibraryRuntime, tape: lib::Id) -> Result<(), tonic::Status> {
    for (n, raise) in library.active_tape_fences(tape) {
        if raise.cause != lib::FenceCause::AppendAdmissionRefused {
            return Err(tonic::Status::failed_precondition(format!(
                "TornTailFenced: fence {n} has cause {:?}; the repair runs only while every fence on the tape refuses appends; nothing was written.",raise.cause
            )));
        }
    }
    Ok(())
}

/// Step 5. Confirm both motions under one new parent, then prove the
/// reloaded volume from BOT. The caller retains the tape lease and fence.
fn prepare_reloaded_tape(
    drive: &mut DriveHandle,
    standalone: bool,
    tape_uuid: lib::Id,
    size: u32,
    session_id: lib::Id,
) -> Result<(), tonic::Status> {
    use super::write_session::{
        prepare_drive_for_write, validate_write_media_policy, WriteMediaPolicy,
    };
    use remanence_library::{MediaFamily, MediaReadinessWaitOptions};
    use tonic::Status;
    let parent = *uuid::Uuid::new_v4().as_bytes();
    if standalone {
        drive
            .allow_medium_removal()
            .map_err(|e| Status::failed_precondition(format!("repair ALLOW: {e}")))?;
    }
    drive
        .with_parent_operation(parent, DriveHandle::unload)
        .map_err(|e| Status::failed_precondition(format!("repair UNLOAD: {e}")))?;
    drive
        .with_parent_operation(parent, DriveHandle::load)
        .map_err(|e| Status::failed_precondition(format!("repair LOAD: {e}")))?;

    // The blocking LOAD owns any resends. This wait only polls TUR.
    let poll = drive
        .wait_for_media_readiness(
            MediaFamily::Unknown,
            None,
            MediaReadinessWaitOptions {
                wait: true,
                timeout: super::LOAD_READY_TIMEOUT,
                poll_interval: super::LOAD_READY_POLL_INTERVAL,
            },
            || None,
            |_| Ok(()),
        )
        .map_err(Status::failed_precondition)?;
    if !poll.readiness.is_ready() {
        return Err(Status::failed_precondition(format!(
            "repair readiness after LOAD: {}",
            poll.readiness
        )));
    }
    if standalone {
        drive
            .prevent_medium_removal()
            .map_err(|e| Status::failed_precondition(format!("repair PREVENT: {e}")))?;
    }

    // A reset on a retried LOAD can leave variable mode and a pending
    // fixed-size check. Restore and verify it before preparation's recheck.
    let policy = WriteMediaPolicy::RewritableObject;
    let current = drive
        .read_config_resolving_worm()
        .map_err(|e| Status::failed_precondition(format!("read configuration after LOAD: {e}")))?;
    validate_write_media_policy(current, policy)?;
    crate::drive_mode::configure_fixed_uncompressed_write(drive, current, size)
        .map_err(|e| Status::failed_precondition(format!("verify fixed mode after LOAD: {e}")))?;
    prepare_drive_for_write(
        drive,
        &tape_uuid,
        size,
        uuid::Uuid::from_bytes(session_id),
        policy,
    )
}

/// Explicit recovery shared by standalone ownership and the library drive actor.
/// Confirmation, rescan, source publication, and mutation all retain the same exclusive lease.
#[allow(clippy::too_many_arguments)]
pub(crate) fn supersede_mounted_tail(
    index: &mut remanence_state::CatalogIndex,
    cfg: &crate::write_owner::TerminalWriteConfig,
    drive: &mut DriveHandle,
    tape_uuid: [u8; 16],
    identity_generation: u64,
    acknowledge: &str,
    actor: AuditActor,
    confirmation_supplied: bool,
    mut input: Option<RepairInput<'_>>,
    confirm: impl FnOnce(&str, &[String], u64) -> Result<(), String>,
) -> Result<SupersedeResult, tonic::Status> {
    use crate::append_admission::{admit_append_boundary, context, AppendAuthority};
    use tonic::Status;
    let failure = |e: String| Status::failed_precondition(e);
    let library = cfg
        .authority
        .runtime()
        .ok_or_else(|| failure("shared library authority is required for tail recovery".into()))?;
    library
        .ensure_motion_allowed()
        .map_err(|e| failure(e.to_string()))?;
    library.catch_up().map_err(|e| failure(e.to_string()))?;
    if let Some(lag) = library.projection_lag(tape_uuid) {
        return Err(failure(format!(
            "the tape's catalog is behind its native log; retry after it catches up: {lag}"
        )));
    }
    let tape = index
        .get_tape(&tape_uuid)
        .map_err(crate::status_from_state_error)?
        .ok_or_else(|| failure("adopt the tape before superseding its tail".into()))?;
    if tape.cartridge_generation.is_none() {
        return Err(failure("tape generation is required".into()));
    }
    if tape.terminal_finalization.is_some() {
        return Err(failure("terminal finalization prevents tail discard; retry FinalizeTape with its original idempotency key. If rolled-back state cannot resume that intent, restore a newer copy of the state directory; supersede-tail cannot clear a stale terminal intent".into()));
    }
    if tape.kind != "data"
        || !matches!(tape.state.as_str(), "ready" | "recovery_required")
        || tape.terminal_finalization.is_some()
    {
        return Err(failure(
            "tape is sealed, retired, or requires terminal recovery".into(),
        ));
    }
    library
        .tape_state(tape_uuid)
        .ok_or_else(|| failure("tail recovery requires Reprovision authority".into()))?;
    let conflicts = index
        .tape_io_matching_fences(Some(&tape_uuid), tape.voltag.as_deref(), None)
        .map_err(crate::status_from_state_error)?;
    if !conflicts.is_empty()
        && !library.tape_io_fences_pass(
            &conflicts,
            Some(&tape_uuid),
            remanence_state::library_runtime::TapeIoPass::Motion,
        )
    {
        return Err(failure(
            "release the unrelated tape I/O fence before superseding".into(),
        ));
    }
    refuse_incomplete(library, tape_uuid)?;
    refuse_damaged_filemark(library, tape_uuid)?;
    // The shared predicate validated each locator's live typed source before release.
    let suffix_fences: Vec<u64> = conflicts
        .iter()
        .filter_map(|fence| {
            fence
                .quarantine_id
                .strip_prefix("library:")
                .and_then(|n| n.parse::<u64>().ok())
        })
        .collect();
    let uuid = uuid::Uuid::from_bytes(tape_uuid).to_string();
    let label = tape.voltag.as_deref().unwrap_or(&uuid);
    if acknowledge != uuid && acknowledge != label {
        return Err(failure(
            "acknowledgment does not identify the loaded tape".into(),
        ));
    }
    let (size, parity) = crate::pool_write::selected_tape_geometry(
        &tape,
        tape.pool_id.as_deref().unwrap_or("(unpooled)"),
    )
    .map_err(|e| failure(e.to_string()))?;
    let journal =
        remanence_state::TapeAuthority::open(&cfg.checkpoint_journal_dir, tape_uuid, index.path())
            .map_err(crate::status_from_state_error)?;
    let terminal_guidance = "retry FinalizeTape with its original idempotency key. If rolled-back state cannot resume that intent, restore a newer copy of the state directory; supersede-tail cannot clear a stale terminal intent";
    if journal
        .pending_finalization()
        .map_err(|e| {
            failure(format!(
                "cannot establish terminal authority: {e}; {terminal_guidance}"
            ))
        })?
        .is_some()
    {
        return Err(failure(format!(
            "terminal finalization intent prevents tail discard; {terminal_guidance}"
        )));
    }
    // The log's own seal refuses too: SQLite may not have projected it yet,
    // and pending_finalization reports nothing for a sealed log.
    let sealed = "tape log is sealed; supersede-tail cannot make a sealed tape writable";
    if journal
        .authority_summary()
        .map_err(crate::status_from_state_error)?
        .sealed
    {
        return Err(failure(sealed.into()));
    }
    let mut lease = journal
        .acquire_for_tail_reconciliation()
        .map_err(crate::status_from_state_error)?;
    lease
        .set_projection_floor(
            index
                .projected_through_sequence(tape_uuid)
                .map_err(crate::status_from_state_error)?,
        )
        .map_err(crate::status_from_state_error)?;
    // Both branches validate the same retained structure. Discarding the
    // suffix here checks the next file and publishes no tape-log record.
    let discard_suffix = |lease: &mut remanence_state::TapeAuthorityLease| {
        if let remanence_parity::ParityConfig::Scheme(scheme) = &parity {
            let journal = lease
                .open_structural(size, scheme.clone())
                .map_err(|e| e.to_string())?;
            lease
                .retain_structural_publisher(journal)
                .map_err(|error| error.to_string())?;
            lease
                .with_structural(|lease, rows| {
                    lease.finish_structural_scope();
                    crate::append_admission::discard_reconciled_parity_suffix(
                        rows.ok_or_else(|| "missing retained structural capability".to_string())?,
                        lease,
                    )
                })
                .map_err(|error| error.to_string())??;
            #[cfg(test)]
            super::tests::plr2bw_stage(library, index, super::tests::RepairStage::Discard);
        }
        Ok::<_, String>(())
    };
    let repaired_tail = lease
        .repair_pending()
        .map_err(crate::status_from_state_error)?;
    if lease
        .pending_finalization()
        .map_err(crate::status_from_state_error)?
        .is_some()
    {
        return Err(failure(
            "terminal finalization intent prevents tail discard; retry FinalizeTape with its original idempotency key. If rolled-back state cannot resume that intent, restore a newer copy of the state directory; supersede-tail cannot clear a stale terminal intent".into(),
        ));
    }
    if lease
        .authority_summary()
        .map_err(crate::status_from_state_error)?
        .sealed
    {
        return Err(failure(sealed.into()));
    }
    let last = lease
        .latest_commit()
        .map_err(crate::status_from_state_error)?;
    let snapshot = lease.freeze().map_err(crate::status_from_state_error)?;
    let rerun = active_repair(library, tape_uuid)?;
    let summary = snapshot.tape_summary();
    let session_at_boundary = last.as_ref().and_then(|last| {
        summary
            .open_session
            .as_ref()
            .map(|s| s.session_id)
            .or_else(|| {
                summary
                    .last_session_end
                    .as_ref()
                    .filter(|end| {
                        end.cursor.partition == last.cursor.partition
                            && end.cursor.lba == last.cursor.lba
                    })
                    .map(|end| end.session_id)
            })
            .map(|session| (session, u64::from(last.cursor.partition), last.cursor.lba))
    });
    if let Some(r) = &rerun {
        if session_at_boundary != Some((r.session_id, r.boundary_partition, r.boundary_lba)) {
            return Err(failure(format!(
                "TornTailRepairMismatch: active repair fence {} stands for another session or boundary (the tape's records moved after the repair began); the tape stays closed for writing and readable.",r.fence_seq
            )));
        }
    }
    let sequence = snapshot.log_reference().0;
    let make_context = || {
        let mut ctx = context(
            tape_uuid,
            size,
            last.as_ref().map_or(0, |r| r.cursor.partition),
            last.as_ref().map_or(0, |r| r.cursor.lba),
        );
        ctx.inspect_all = true;
        ctx
    };
    let authority = || {
        last.as_ref()
            .map_or(AppendAuthority::Fresh, |_| AppendAuthority::Session {
                snapshot: &snapshot,
                closeout: None,
            })
    };
    drive
        .bind_identity_generation(identity_generation)
        .map_err(|e| failure(e.to_string()))?;
    drive.rewind().map_err(|e| failure(e.to_string()))?;
    crate::verify_tape_identity(&mut DriveHandleSource(drive), &tape_uuid)
        .map_err(|e| failure(e.to_string()))?;
    let config = drive
        .read_config_resolving_worm()
        .map_err(|e| failure(e.to_string()))?;
    crate::pool_write::require_rewritable_object_media(config)
        .map_err(|e| failure(e.to_string()))?;
    crate::drive_mode::configure_fixed_uncompressed_write(drive, config, size)
        .map_err(|e| failure(e.to_string()))?;
    let prior_empty_recovery = library
        .empty_prefix_supersede(&snapshot)
        .map_err(|e| failure(e.to_string()))?
        .is_some_and(|ack| {
            ack.session_id.is_none() && ack.preview_digest.is_none() && ack.tail_file_count == 0
        });
    let (stretch, sample) = last
        .as_ref()
        .filter(|_| session_at_boundary.is_some())
        .map(|last| {
            InspectionStretch::sample(index, library, tape_uuid, last.cursor.lba, size, None)
        })
        .unzip();
    let mut phases = input.as_mut().and_then(|input| input.phases.take());
    let mut announce = |line: &str| {
        if let Some(phase) = &mut phases {
            phase(line);
        }
    };
    announce("Looking after the committed boundary. A READ and a SPACE there can each take up to 3,600 s.");
    let repair = input.as_ref().and_then(|input| input.confirmation);
    use pb::SupersedePath;
    let mut path = SupersedePath::Repair;
    let inspected = if let Some(stretch) = &stretch {
        let answer = inspect_torn_end(
            drive,
            &tape_uuid,
            size,
            remanence_library::TapePosition {
                lba: last.as_ref().expect("committed file").cursor.lba,
                partition: last.as_ref().expect("committed file").cursor.partition,
                beginning_of_partition: false,
                end_of_partition: false,
                block_position_end_of_warning: false,
            },
            &snapshot,
            stretch,
            rerun.as_ref(),
        )?;
        match answer {
            BoundaryRead::Inspected(record, shape, saved) => Some((*record, shape, saved)),
            BoundaryRead::CrossedFilemark => {
                if let Some(r) = &rerun {
                    return Err(failure(format!(
                        "TornTailRepairMismatch: observed a filemark crossing at or after LBA {} under active repair fence {}; the tape stays closed for writing and readable.",r.boundary_lba,r.fence_seq
                    )));
                }
                None
            }
            BoundaryRead::EndOfData(record, saved) => {
                // Replay validates a citation against the unique acknowledgement for this key.
                let (session_id, consumed) = if let Some(open) = &summary.open_session {
                    (open.session_id, false)
                } else {
                    let end = summary
                        .last_session_end
                        .as_ref()
                        .expect("session at committed boundary");
                    (
                        end.session_id,
                        end.crash_ack_audit_sequence.is_some()
                            || end.proved_eod == Some(end.cursor.lba),
                    )
                };
                let ack = library
                    .supersede_for_session(
                        lib::TapeRef {
                            uuid: tape_uuid,
                            incarnation: snapshot.log_reference().1,
                        },
                        session_id,
                    )
                    .map_err(|error| failure(error.to_string()))?;
                if rerun.is_some() {
                    path = if ack.is_some() {
                        SupersedePath::Completion
                    } else {
                        SupersedePath::WholeEnd
                    };
                    Some((*record, pb::TornTailShape::Unspecified, saved))
                } else {
                    if let Some(ack) = ack.filter(|_| !consumed) {
                        return Err(failure(format!(
                            "TornTailAcknowledged: session acknowledged at tape-log sequence {}",
                            ack.at.sequence
                        )));
                    }
                    None
                }
            }
        }
    } else {
        None
    };
    if path == SupersedePath::WholeEnd && repaired_tail {
        return Err(failure("TornTailIneligible: repair pending".into()));
    }
    let admission = if inspected.is_none() || path == SupersedePath::WholeEnd {
        let proof = admit_append_boundary(drive, authority(), make_context());
        if path == SupersedePath::WholeEnd {
            // A V2 preview establishes eligibility only. Never convert a changed
            // suffix to a discard or retain write admission from the preview.
            drive.clear_append_admission();
            if let Err(e) = proof {
                return Err(failure(e.to_string()));
            }
        }
        Some(proof)
    } else {
        None
    };
    let record = inspected.as_ref().map(|(record, _, _)| record).or_else(|| {
        admission
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .and_then(|e| e.torn_tail())
    });
    // A confirmed V2 continues at the shared admission proof and release.
    let whole_binding = 'inspection: {
        let Some(record) = record else {
            break 'inspection None;
        };
        use crate::append_admission::{Recognised, TornTailIdentity, TornTailSite};
        use remanence_parity::TapeFileKind;
        use remanence_state::tape_log::TailIdentity;
        match record.recognised {
            Recognised::TornEnd => {}
            Recognised::Timeout => {
                return Err(failure(
                    "TornTailIneligible: not a torn end: timeout".into(),
                ));
            }
            Recognised::DamagedFilemark => {
                return Err(failure(
                    "TornTailIneligible: not a torn end: damaged filemark".into(),
                ));
            }
        }
        if !record.delimiters.is_empty() {
            return Err(failure(
                    "CompleteFileAfterCommit: complete file after the committed boundary; this build cannot discard complete files. Copy the tape's files elsewhere with rem tape restore --scan (on a drive outside a library), or retire the tape with rem tape retire (which refuses while parity closeout is due), or wait for a build that can discard them.".into(),
                ));
        }
        if stretch.is_some() && inspected.is_none() {
            return Err(unclassified(
                "admission",
                record.failing_lba,
                "a torn record after rule 1 handed off",
            ));
        }
        if !record.aligned {
            return Err(failure(
                "TornTailGeometry: retained prefix is not block aligned".into(),
            ));
        }
        let named = matches!(record.site, Some(TornTailSite::NamedFile { .. }));
        if named {
            if let TornTailIdentity::Differs { reason } = &record.head.identity {
                return Err(failure(format!(
                    "TornTailForeignHead: {}",
                    inspection_line(reason)
                )));
            }
        } else if record.head.bootstrap_magic == Some(true) {
            return Err(failure(
                "TornTailForeignHead: bootstrap header at the committed boundary".into(),
            ));
        }
        refuse_structural_head(record.head.kind, summary.cursor.lba)?;
        let ineligible = |reason: &str| failure(format!("TornTailIneligible: {reason}"));
        let cursor = record
            .cursor
            .ok_or_else(|| ineligible("missing committed cursor"))?;
        let site = match record.site {
            Some(TornTailSite::OwnCloseout) => "own-closeout",
            Some(TornTailSite::OpenFirstRead) => "open-first-read",
            Some(TornTailSite::OpenScan) => "open-scan",
            Some(TornTailSite::NamedFile { .. }) => "named-file",
            Some(TornTailSite::EndedEod) => "ended-eod",
            Some(TornTailSite::EndedScan) => "ended-scan",
            Some(TornTailSite::CursorProof) => "cursor-proof",
            None => return Err(ineligible("missing inspection site")),
        };
        if last.is_none() {
            return Err(ineligible("fresh or bootstrap authority"));
        }
        let inspection_stretch = if let Some(stretch) = &stretch {
            let summary = snapshot.tape_summary();
            if path == SupersedePath::Repair
                && summary.open_session.is_none()
                && summary
                    .last_session_end
                    .as_ref()
                    .is_some_and(|e| e.tail_file_count == 0)
                && !summary.closeout_due()
            {
                return Err(failure(format!("TornTailIneligible: the session ended at LBA {} naming no files after it, as happens after a restore from an older copy of the state; supersede-tail cannot repair it. The tape stays readable and closed for writing. Keep it so, withdraw it with rem tape retire, or start the service from a newer copy of the state directory.", cursor.lba)));
            }
            let files = stretch.placement.as_ref().map_err(|e| ineligible(e))?;
            if stretch.first.is_none() {
                let names = files
                    .iter()
                    .filter(|f| f.number != 0 && f.start < f.mark)
                    .map(|f| inspection_line(&f.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(failure(format!("TornTailNearBootstrap: the committed boundary at LBA {} is within the tape's first {} positions, where a repair would rewrite the tape's label; files there: {names}. Copy them elsewhere and retire the tape.", cursor.lba, stretch.count)));
            }
            Some(
                stretch.wire(
                    sample
                        .expect("sampled placement")
                        .map_err(crate::status_from_state_error)?,
                ),
            )
        } else {
            None
        };
        if path != SupersedePath::WholeEnd && repaired_tail {
            return Err(ineligible("repair pending"));
        }
        let summary = snapshot.tape_summary();
        let mut named_files = Vec::new();
        let session_id = if matches!(
            record.site,
            Some(TornTailSite::NamedFile { .. } | TornTailSite::EndedEod | TornTailSite::EndedScan)
        ) {
            if summary.open_session.is_some() {
                return Err(ineligible("named file with an open session"));
            }
            let ending = summary
                .last_session_end
                .as_ref()
                .ok_or_else(|| ineligible("named file without an ended session"))?;
            if ending.cursor.partition != cursor.partition || ending.cursor.lba != cursor.lba {
                return Err(ineligible(
                    "ended session cursor differs from the committed boundary",
                ));
            }
            let mut first_torn_prefix = false;
            snapshot
                .visit_session_tail(&mut |file| {
                    if named_files.is_empty() {
                        first_torn_prefix = matches!(file.identity, TailIdentity::TornPrefix(_));
                    }
                    let name = match &file.identity {
                        TailIdentity::Object(id) => format!("object {id}"),
                        TailIdentity::Sidecar(hash) => format!(
                            "sidecar {}",
                            hash[..8]
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect::<String>()
                        ),
                        TailIdentity::TornPrefix(_) => {
                            format!("torn-prefix {} blocks", file.known_blocks)
                        }
                    };
                    named_files.push(inspection_line(&name));
                    Ok(())
                })
                .map_err(|error| failure(error.to_string()))?;
            if path == SupersedePath::Repair {
                if first_torn_prefix {
                    return Err(ineligible("first tail file is TornPrefix"));
                }
                if ending.synchronized_tail_blocks > 0 {
                    return Err(ineligible("synchronized tail blocks exceed zero"));
                }
                if ending
                    .proved_eod
                    .is_some_and(|eod_lba| eod_lba != cursor.lba)
                {
                    return Err(ineligible("proved EOD differs from the committed boundary"));
                }
                // The preceding check returns for every other Some value, leaving only C's LBA.
                if ending.proved_eod.is_some()
                    && (record.blocks_read > 0
                        || (inspected.is_some() && !record.head.blocks.is_empty()))
                {
                    return Err(ineligible(
                        "proved EOD at the committed boundary contradicts readable blocks",
                    ));
                }
            }
            ending.session_id
        } else {
            summary
                .open_session
                .as_ref()
                .ok_or_else(|| ineligible("open site without an open session"))?
                .session_id
        };
        if library.contradicted(tape_uuid) {
            let message = format!(
                "TornTailContradicted: {}",
                crate::tape_admission::contradiction_text(tape_uuid, "supersede-tail")
            );
            tracing::warn!(%message, "torn-tail inspection refused");
            return Err(failure(message));
        }
        if path == SupersedePath::Repair {
            if let Some(ack) = library
                .supersede_for_session(
                    lib::TapeRef {
                        uuid: tape_uuid,
                        incarnation: snapshot.log_reference().1,
                    },
                    session_id,
                )
                .map_err(|error| failure(error.to_string()))?
                .filter(|_| rerun.is_none())
            {
                return Err(failure(format!(
                    "TornTailAcknowledged: session acknowledged at tape-log sequence {}",
                    ack.at.sequence
                )));
            }
        }
        let mut required_confirmation = String::new();
        let mut native_reference = None;
        let mut completed = false;
        if let Some((_, _, saved)) = &inspected {
            required_confirmation = format!("SUPERSEDE {label}");
            let at = library
                .native_reference(&snapshot)
                .map_err(|e| failure(e.to_string()))?;
            let current = pb::SupersedeNativeReference {
                sequence: Some(at.sequence),
                record_digest: Some(at.record_digest.to_vec()),
                binding: Some(pb::supersede_native_reference::SupersedePreviewBinding {
                    session_id: Some(session_id.to_vec()),
                    cursor_partition: Some(cursor.partition),
                    cursor_lba: Some(cursor.lba),
                }),
            };
            if confirmation_supplied {
                // Step 1. Complete every check before any durable repair action.
                let repair = repair.ok_or_else(|| {
                    failure("SupersedeInspectionOnly: torn-tail inspection cannot confirm a repair without its binding".into())
                })?;
                if path == SupersedePath::WholeEnd {
                    break 'inspection Some((repair, current));
                }
                confirm(&required_confirmation, &[], sequence).map_err(failure)?;
                check_preview_reference(repair.preview_reference.as_ref(), &current)?;
                if repair.path != path as i32 {
                    return Err(path_changed(repair.path, path));
                }
                if path == SupersedePath::Repair
                    && !matches!(
                        pb::TornTailShape::try_from(repair.shape),
                        Ok(pb::TornTailShape::TornFile
                            | pb::TornTailShape::CloseoutSidecar
                            | pb::TornTailShape::NothingReadable)
                    )
                {
                    return Err(failure(format!(
                        "TailPreviewStale: invalid repair shape {}. Preview supersede-tail again.",
                        repair.shape
                    )));
                }
                check_repair_conditions(
                    repair,
                    stretch.as_ref().expect("rule 1 stretch"),
                    inspection_stretch.as_ref().expect("rule 1 files"),
                    true,
                )?;
                check_repair_fences(library, tape_uuid)?;

                let (own, durable) = if let Some(r) = &rerun {
                    (r.fence_seq, None)
                } else {
                    // Step 2. Freeze under the exclusive lease before reading the
                    // runtime's cached reference for the immutable repair fence.
                    let durable = lease.freeze().map_err(crate::status_from_state_error)?;
                    library
                        .refresh_native(&durable)
                        .map_err(|e| failure(e.to_string()))?;
                    let fence_at = library.current_native_reference(tape_uuid).unwrap_or_else(|error|{
                        tracing::warn!(?tape_uuid, %error, "cannot read native reference for admission fence");
                        None
                    });
                    let mut detail =
                        crate::append_admission::tape_fence_detail(tape.voltag.as_deref(), None);
                    use lib::{DiagnosticEntry as Entry, DiagnosticValue as Value};
                    detail.0.extend([
                        Entry("boundary_lba".into(), Value::Unsigned(cursor.lba)),
                        Entry(
                            "boundary_partition".into(),
                            Value::Unsigned(cursor.partition.into()),
                        ),
                        Entry("kind".into(), Value::Text("repair".into())),
                        Entry(
                            "session_id".into(),
                            Value::Bytes(lib::Blob(session_id.to_vec())),
                        ),
                        Entry(
                            "stretch_digest".into(),
                            Value::Bytes(lib::Blob(saved.digest.to_vec())),
                        ),
                        Entry(
                            "stretch_first_position".into(),
                            Value::Unsigned(
                                stretch
                                    .as_ref()
                                    .and_then(|s| s.first)
                                    .expect("checked stretch start"),
                            ),
                        ),
                        Entry(
                            "stretch_position_count".into(),
                            Value::Unsigned(saved.positions.len() as u64),
                        ),
                    ]);
                    let receipt = crate::append_admission::raise_append_fence(
                        library,
                        at.tape,
                        actor.clone(),
                        None,
                        fence_at,
                        detail,
                    )
                    .map_err(|e| failure(format!("durable repair fence failed: {e}")))?;
                    (receipt.sequence, Some(durable))
                };

                #[cfg(test)]
                repair_cut(library, RepairCut::Fence)?;

                // Step 3. Check only the publication this repair would need.
                let crash_time = summary
                    .open_session
                    .as_ref()
                    .map(|_| super::restore::now_rfc3339())
                    .transpose()
                    .map_err(|e| Status::internal(e.to_string()))?;
                let empty_tail = (0, Sha256::digest([]).into());
                let structural = match &parity {
                    remanence_parity::ParityConfig::None => None,
                    remanence_parity::ParityConfig::Scheme(scheme) => Some((
                        size,
                        scheme,
                        last.as_ref().expect("committed file").next_file,
                    )),
                };
                #[cfg(test)]
                let restore = take_preflight_fault(library);
                let preflight = lease.preflight_repair(
                    session_id,
                    crash_time.clone(),
                    cursor.lba,
                    &at,
                    empty_tail,
                    structural,
                );
                #[cfg(test)]
                if let Some((from, to)) = restore {
                    std::fs::rename(from, to).unwrap();
                }
                preflight.map_err(|e| failure(format!("repair publication preflight: {e}")))?;

                // Step 4. Resolve historical references against this lease before
                // proposing the exact original body to recover its receipt.
                let durable = match durable {
                    Some(durable) => durable,
                    None => {
                        let durable = lease.freeze().map_err(crate::status_from_state_error)?;
                        library
                            .refresh_native(&durable)
                            .map_err(|e| failure(e.to_string()))?;
                        durable
                    }
                };
                let at = library
                    .native_reference(&durable)
                    .map_err(|e| failure(e.to_string()))?;
                let existing = library
                    .supersede_for_session(at.tape, session_id)
                    .map_err(|e| failure(e.to_string()))?;
                if let Some(ack) = existing.as_ref().filter(|_| rerun.is_none()) {
                    return Err(failure(format!(
                        "TornTailAcknowledged: session acknowledged at tape-log sequence {}",
                        ack.at.sequence
                    )));
                }
                let proposed = existing.unwrap_or_else(|| lib::SupersedeTail {
                    at: at.clone(),
                    operation: None,
                    session_id: Some(session_id),
                    preview_digest: Some(empty_tail.1),
                    tail_file_count: empty_tail.0,
                });
                let mut citation = None;
                let receipt = library
                    .append(|authority, view| {
                        let appended = authority.supersede_tail(
                            proposed.clone(),
                            actor.clone(),
                            SourceLayer::Layer5,
                            view,
                        )?;
                        citation = authority
                            .with_fold(|fold| fold.supersede(appended.receipt.sequence).cloned());
                        Ok(appended)
                    })
                    .map_err(|e| failure(e.to_string()))?;
                if receipt.sequence == 0 {
                    return Err(failure("invalid repair acknowledgement receipt".into()));
                }
                let protected = stretch.as_ref().expect("confirmed stretch");
                let write_result = if path == SupersedePath::Completion {
                    Ok(())
                } else {
                    // Step 5. Keep the mounted generation unchanged. Only the daemon
                    // can be carrying another cartridge's calibration hook.
                    announce("Reloading and checking the tape.");
                    let standalone = cfg.mounted_endpoint.is_some();
                    #[cfg(test)]
                    let before = drive.media_write_dispatch_count();
                    let prepared =
                        prepare_reloaded_tape(drive, standalone, tape_uuid, size, session_id);
                    #[cfg(test)]
                    assert_eq!(drive.media_write_dispatch_count(), before);
                    prepared?;
                    if !standalone {
                        use crate::calibration::install_volume_fence;
                        #[cfg(test)]
                        let install_volume_fence = super::tests::plr2bw_trace_install(
                            library.manifest().library_uuid(),
                            install_volume_fence,
                        );
                        let store = input
                            .as_ref()
                            .expect("confirmed repair input")
                            ._calibration_store;
                        install_volume_fence(drive, store, tape_uuid);
                    }

                    #[cfg(test)]
                    super::tests::plr2bw_stage(library, index, super::tests::RepairStage::Prepared);
                    // Step 6. Only the bound generation and the LOCATE's own
                    // position report can authorize the final approach.
                    announce("Locating the committed filemark.");
                    let proof = final_approach(drive, tape_uuid, cursor)?;

                    #[cfg(test)]
                    repair_cut(library, RepairCut::BeforeWrite)?;

                    // Step 7. The decision runs without issuing commands. Arm only
                    // when the final two whole readings agree.
                    announce("Checking the stretch conditions and writing one filemark.");
                    let before = drive.media_write_dispatch_count();
                    protected.decide(index, library, tape_uuid, cursor.lba, size, repair)?;
                    #[cfg(test)]
                    super::tests::plr2bw_before_permit(library, index, drive);
                    drive
                        .install_recovery_permit(proof)
                        .map_err(|e| failure(format!("repair permit: {e}")))?;
                    let written = drive.write_filemarks(1);
                    let delta = drive.media_write_dispatch_count() - before;
                    let evidence = drive.last_command_outcome().map(|o| &o.evidence);
                    #[cfg(test)]
                    super::tests::plr2bw_stage(
                        library,
                        index,
                        super::tests::RepairStage::Write(
                            delta,
                            written
                                .as_ref()
                                .err()
                                .map(|e| e.completion_evidence())
                                .or_else(|| evidence.cloned())
                                .unwrap(),
                        ),
                    );
                    match written {
                        Err(e)
                            if delta == 0
                                && e.completion_evidence().dispatch
                                    == remanence_library::outcome::Dispatch::NotIssued =>
                        {
                            return Err(failure(format!("repair WRITE FILEMARKS not issued: {e}")));
                        }
                        Err(e) => Err(RepairFailure::io("write-filemarks", "WRITE FILEMARKS", &e)),
                        Ok(_)
                            if delta != 1
                                || !evidence.is_some_and(|e| {
                                    e.opcode == Some(0x10)
                                        && e.dispatch
                                            == remanence_library::outcome::Dispatch::Issued
                                        && !e.failed
                                }) =>
                        {
                            Err(RepairFailure::new(
                                "write-filemarks",
                                "missing single WRITE FILEMARKS completion".into(),
                                evidence,
                            ))
                        }
                        Ok(_) => Ok(()),
                    }
                };
                #[cfg(test)]
                if path != SupersedePath::Completion && write_result.is_ok() {
                    repair_cut(library, RepairCut::AfterWrite)?;
                }
                // Step 8. This proof also decides informational EW/EOM success.
                let result = write_result.and_then(|()| {
                    announce(concat!(
                        "Reading back the stretch and proving the end of data. ",
                        "SPACE can take up to 3,600 s."
                    ));
                    prove_rewrite(
                        drive,
                        cursor,
                        protected.first.expect("checked stretch"),
                        saved,
                        size,
                    )
                });
                if let Err(error) = result {
                    return Err(record_repair_failure(
                        index,
                        library,
                        actor,
                        at,
                        tape.voltag.as_deref(),
                        session_id,
                        cursor,
                        size,
                        protected,
                        repair,
                        error,
                    ));
                }

                #[cfg(test)]
                repair_cut(library, RepairCut::RuleFour)?;

                // Step 9. Verify the record selected by the actual receipt
                // before publishing a citation, while retaining this lease.
                #[cfg(test)]
                let mut records_cut = Ok(());
                #[cfg(test)]
                let mut appended = false;
                let publication = (|| {
                    if let Some(time) = crash_time {
                        if !receipt.synced
                            || !citation.is_some_and(|got| {
                                got.at == proposed.at
                                    && got.at.sequence <= sequence
                                    && got.session_id == Some(session_id)
                                    && got.tail_file_count == 0
                                    && got.preview_digest == Some(empty_tail.1)
                            })
                        {
                            return Err("invalid crash acknowledgement receipt".to_string());
                        }
                        lease
                            .end_session(
                                session_id,
                                time,
                                remanence_state::tape_log::SessionEndReason::CrashRecovered,
                                Some(receipt.sequence),
                                std::iter::empty(),
                            )
                            .map_err(|e| e.to_string())?;
                        #[cfg(test)]
                        {
                            appended = true;
                        }
                    } else if !summary.last_session_end.as_ref().is_some_and(|end| {
                        end.session_id == session_id
                            && end.cursor.partition == cursor.partition
                            && end.cursor.lba == cursor.lba
                            && (end.tail_file_count == 0 || end.proved_eod == Some(cursor.lba))
                    }) {
                        lease
                            .record_session_tail_eod(cursor.lba)
                            .map_err(|e| e.to_string())?;
                        #[cfg(test)]
                        {
                            appended = true;
                        }
                    }
                    // Only a new record can split publication. Propagate a process
                    // cut separately from errors requiring abandonment checks.
                    #[cfg(test)]
                    if appended {
                        records_cut = repair_cut(library, RepairCut::Records);
                        if records_cut.is_err() {
                            return Ok(());
                        }
                    }
                    discard_suffix(&mut lease)?;
                    Ok::<_, String>(())
                })();
                #[cfg(test)]
                records_cut?;
                if let Err(error) = publication {
                    if lease.ensure_abandonment_allowed().is_err() {
                        crate::write_owner::raise_tape_io_fence(
                            index,
                            cfg,
                            remanence_state::TapeIoFenceInput {
                                tape_uuid,
                                barcode: tape.voltag,
                                reason: "AuthorityAmbiguous".into(),
                                evidence_json: Some(serde_json::json!({"error":error}).to_string()),
                            },
                            drive.endpoint().durable_key().filter(|key| {
                                matches!(key, remanence_library::DriveKey::Standalone { .. })
                            }),
                            None,
                        )
                        .map_err(crate::status_from_state_error)?;
                    }
                    return Err(Status::unavailable(error));
                }
                index
                    .project_tape_log(&lease.freeze().map_err(crate::status_from_state_error)?)
                    .map_err(crate::status_from_state_error)?;
                #[cfg(test)]
                repair_cut(library, RepairCut::BeforeRelease)?;
                // Step 10. Resolve the whole entry set before releasing any
                // candidate. The repair's own fence is always last.
                release_recovery_fences(
                    library,
                    tape_uuid,
                    suffix_fences,
                    false,
                    Some(own),
                    actor,
                    "operator acknowledgment and successful physical tail recovery",
                )?;
                completed = true;
            }
            native_reference = Some(current);
        } else if confirmation_supplied {
            if let Some(repair) = repair {
                return Err(path_changed(repair.path, pb::SupersedePath::Unspecified));
            }
            return Err(failure(
                "SupersedeInspectionOnly: torn-tail inspection cannot confirm a discard".into(),
            ));
        }
        let head = if named {
            match (&record.head.identity, named_files.first()) {
                (TornTailIdentity::Matches, Some(first)) => format!("matches {first}"),
                _ => "unknown".into(),
            }
        } else if record.head.blocks.is_empty() {
            "unknown".into()
        } else {
            match record.head.kind {
                Some(TapeFileKind::ParitySidecar) => "parity-sidecar".into(),
                Some(TapeFileKind::ParityMap) => "parity-map".into(),
                Some(TapeFileKind::Bootstrap) => "bootstrap".into(),
                Some(TapeFileKind::TapeIndexReplica) => "tape-index-replica".into(),
                Some(TapeFileKind::IndexSeparationExtent) => "index-separation-extent".into(),
                Some(TapeFileKind::Object) | None => match &record.head.identity {
                    TornTailIdentity::Object { object_id, .. } => format!("object {object_id}"),
                    TornTailIdentity::Unrecognised => "unrecognised".into(),
                    TornTailIdentity::Invalid { reason } => format!("invalid: {reason}"),
                    _ => "unknown".into(),
                },
            }
        };
        let inspection = crate::pb::TornTailInspection {
            rerun: inspected.as_ref().map(|_| rerun.is_some()),
            native_reference,
            site: if inspected.is_some() {
                "inspection"
            } else {
                site
            }
            .into(),
            cursor_partition: cursor.partition,
            cursor_lba: cursor.lba,
            file_start_lba: record.file_start_lba,
            failing_lba: record.failing_lba,
            blocks_read: record.blocks_read,
            read_sense: record
                .read
                .current_sense()
                .map_or_else(String::new, |sense| {
                    format!("{:02x}/{:02x}/{:02x}", sense.key, sense.asc, sense.ascq)
                }),
            accounted_bytes: record.read.transferred_bytes,
            host_bytes: record.read.host_transferred_bytes,
            head: inspection_line(&head),
            named_files,
            shape: inspected.as_ref().map_or(0, |(_, shape, _)| *shape as i32),
            stretch: inspection_stretch,
            path: if inspected.is_some() { path as i32 } else { 0 },
        };
        return Ok(if completed {
            SupersedeResult::Repaired {
                inspection,
                sequence,
            }
        } else {
            SupersedeResult::InspectionOnly {
                inspection,
                required_confirmation,
                sequence,
            }
        });
    };
    let whole_end = match admission.expect("hand-off to admission") {
        Err(crate::append_admission::AdmissionError {
            kind: crate::append_admission::AdmissionErrorKind::TailBeyondKnownState { .. },
            ..
        }) if last.is_some() && snapshot.tape_summary().open_session.is_none() => {
            return Err(failure(format!(
                    "tape {label} holds data this state does not record, and this state shows no open session on the tape (its last session closed, or none opened since it was initialized here), as happens after a restore from an older copy of the state; supersede-tail cannot discard it in this release. The tape stays readable and closed for writing. Keep it so, withdraw it with rem tape retire, or start the service from a newer copy of the state directory."
                )));
        }
        Err(crate::append_admission::AdmissionError {
            kind: crate::append_admission::AdmissionErrorKind::TailBeyondKnownState { found, .. },
            ..
        }) => Some((found, false, false)),
        Err(crate::append_admission::AdmissionError {
            kind: crate::append_admission::AdmissionErrorKind::MissingBootstrapFilemark,
            ..
        }) => Some((Vec::new(), true, false)),
        Err(e) => return Err(failure(e.to_string())),
        Ok(_) if whole_binding.is_some() => Some((Vec::new(), false, true)),
        Ok(_) if repaired_tail => Some((Vec::new(), false, false)),
        Ok(_) if !suffix_fences.is_empty() || prior_empty_recovery => {
            Some((Vec::new(), false, true))
        }
        Ok(_) => None,
    };
    // Only the V2 handoff can use a bound confirmation here.
    if let Some(repair) = repair.filter(|_| confirmation_supplied && whole_binding.is_none()) {
        return Err(path_changed(repair.path, pb::SupersedePath::WholeEnd));
    }
    let (found, missing_filemark, already_recovered) =
        whole_end.ok_or_else(|| failure("no foreign tail requires superseding".into()))?;
    confirm(&format!("SUPERSEDE {label}"), &found, sequence).map_err(failure)?;
    if let Some((repair, current)) = whole_binding {
        check_preview_reference(repair.preview_reference.as_ref(), &current)?;
        if repair.path != SupersedePath::WholeEnd as i32 {
            return Err(path_changed(repair.path, SupersedePath::WholeEnd));
        }
    }
    let mut ctx = make_context();
    ctx.confirmed_discard = Some(found.clone());
    ctx.allow_missing_bootstrap_filemark = missing_filemark;
    let mut admission =
        admit_append_boundary(drive, authority(), ctx).map_err(|e| failure(e.to_string()))?;
    drive
        .bind_identity_generation(identity_generation)
        .map_err(|e| failure(e.to_string()))?;
    if already_recovered {
        // Crash after a successful physical repair but before release: the
        // operator repeats acknowledgement and the physical proof above. No
        // second discard/SessionEnded is issued; only the still-active raises
        // are released through their original source identities.
        drive.clear_append_admission();
        if last.is_none() {
            // Admission restored BOT. Re-read the exact healthy Bootstrap and
            // delimiter, then publish their observed cursor before release.
            // This completes a post-effect crash without repeating any write.
            drive.rewind().map_err(|e| failure(e.to_string()))?;
            let mut block = vec![0; size as usize];
            let read = drive
                .read_block(&mut block)
                .map_err(|e| failure(e.to_string()))?;
            let bootstrap = remanence_parity::bootstrap::parse_bootstrap_block(&block[..read])
                .map_err(|e| failure(e.to_string()))?;
            let parity_matches = match (&parity, &bootstrap.scheme) {
                (remanence_parity::ParityConfig::None, None) => bootstrap.no_parity_flag,
                (remanence_parity::ParityConfig::Scheme(expected), Some(actual)) => {
                    !bootstrap.no_parity_flag
                        && !actual.no_parity_flag
                        && actual.id == expected.id.as_str()
                        && actual.data_blocks_per_stripe == expected.data_blocks_per_stripe
                        && actual.parity_blocks_per_stripe == expected.parity_blocks_per_stripe
                        && actual.stripes_per_neighborhood == expected.stripes_per_neighborhood
                }
                _ => false,
            };
            if bootstrap.tape_uuid != tape_uuid
                || bootstrap.block_size_bytes != size
                || bootstrap.drive_compression
                || !parity_matches
            {
                return Err(failure(
                    "recovered Bootstrap geometry differs from retained identity".into(),
                ));
            }
            match drive.read_block(&mut block) {
                Err(error)
                    if matches!(
                        error.kind,
                        remanence_library::TapeIoErrorKind::FilemarkEncountered
                    ) => {}
                other => {
                    return Err(failure(format!(
                        "recovered Bootstrap delimiter was not proved: {other:?}"
                    )))
                }
            }
            let position = drive.position().map_err(|e| failure(e.to_string()))?;
            if position.partition != 0 {
                return Err(failure(
                    "recovered Bootstrap is not in partition zero".into(),
                ));
            }
            lease
                .publish_initialized(
                    size,
                    match &parity {
                        remanence_parity::ParityConfig::None => None,
                        remanence_parity::ParityConfig::Scheme(scheme) => Some(scheme.clone()),
                    },
                    remanence_parity::CommitCursor {
                        partition: position.partition,
                        lba: position.lba,
                    },
                )
                .map_err(crate::status_from_state_error)?;
            index
                .project_tape_log(&lease.freeze().map_err(crate::status_from_state_error)?)
                .map_err(crate::status_from_state_error)?;
        }
        release_recovery_fences(
            library,
            tape_uuid,
            suffix_fences,
            true,
            rerun.as_ref().map(|r| r.fence_seq),
            actor,
            "operator acknowledgment and repeated physical boundary proof",
        )?;
        return Ok(SupersedeResult::Superseded(found));
    }
    if sequence == 0 {
        lease
            .publish_empty_prefix(
                size,
                match &parity {
                    remanence_parity::ParityConfig::None => None,
                    remanence_parity::ParityConfig::Scheme(scheme) => Some(scheme.clone()),
                },
            )
            .map_err(crate::status_from_state_error)?;
    }
    let durable_snapshot = lease.freeze().map_err(crate::status_from_state_error)?;
    library
        .refresh_native(&durable_snapshot)
        .map_err(|e| failure(e.to_string()))?;
    let at = library
        .native_reference(&durable_snapshot)
        .map_err(|e| failure(e.to_string()))?;
    let preview_digest = admission
        .recovered_tail
        .as_ref()
        .map(|tail| tail.digest())
        .transpose()
        .map_err(|e| Status::internal(e.to_string()))?;
    let tail_file_count = admission
        .recovered_tail
        .as_ref()
        .map(|tail| tail.file_count())
        .transpose()
        .map_err(|e| Status::internal(e.to_string()))?
        .unwrap_or(0);
    let acknowledgment = library
        .append(|authority, view| {
            authority.supersede_tail(
                lib::SupersedeTail {
                    at,
                    operation: None,
                    session_id: snapshot
                        .tape_summary()
                        .open_session
                        .as_ref()
                        .map(|s| s.session_id),
                    preview_digest,
                    tail_file_count,
                },
                actor.clone(),
                SourceLayer::Layer5,
                view,
            )
        })
        .map_err(|e| failure(e.to_string()))?;
    #[cfg(test)]
    if take_ack_cut(library.manifest().library_uuid()) {
        drive.clear_append_admission();
        return Err(Status::unavailable(
            "injected cut after typed supersede acknowledgment",
        ));
    }
    let result = (|| {
        if let Some(open) = &snapshot.tape_summary().open_session {
            let tail = admission
                .recovered_tail
                .take()
                .ok_or_else(|| "missing crash tail proof".to_string())?;
            lease
                .end_session(
                    open.session_id,
                    super::restore::now_rfc3339().map_err(|e| e.to_string())?,
                    remanence_state::tape_log::SessionEndReason::CrashRecovered,
                    Some(acknowledgment.sequence),
                    tail.files().map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
        }
        // READ POSITION proves the retained boundary before the synchronous
        // recovery filemark advances it. Do not LOCATE merely to compare its
        // requested argument with itself.
        if repaired_tail {
            let expected = last
                .as_ref()
                .ok_or_else(|| "repaired tail has no retained commit".to_string())?
                .cursor;
            let observed = drive.position().map_err(|e| e.to_string())?;
            if observed.partition != expected.partition || observed.lba != expected.lba {
                return Err("physical repair cursor differs from retained authority".into());
            }
        }
        if last.is_none() {
            let bootstrap = crate::tape_init::build_tape_bootstrap(
                tape_uuid,
                size,
                parity.clone(),
                remanence_state::audit::writer_identity(env!("CARGO_PKG_VERSION"))
                    .written_at()
                    .map_err(|e| e.to_string())?,
                env!("CARGO_PKG_VERSION"),
            );
            crate::tape_init::write_tape_bootstrap(
                &mut remanence_library::DriveHandleSink(drive),
                &bootstrap,
            )
            .map_err(|e| e.to_string())?;
            // This recovery was authorized before dispatch by its exact
            // SupersedeTail. Publish initialization only after the synchronous
            // delimiter and real READ POSITION prove the new physical prefix.
            #[cfg(test)]
            if take_effect_cut(library.manifest().library_uuid()) {
                return Err("injected cut after physical recovery before Initialized".into());
            }
            let position = drive.position().map_err(|e| e.to_string())?;
            lease
                .publish_initialized(
                    size,
                    match &parity {
                        remanence_parity::ParityConfig::None => None,
                        remanence_parity::ParityConfig::Scheme(scheme) => Some(scheme.clone()),
                    },
                    remanence_parity::CommitCursor {
                        partition: position.partition,
                        lba: position.lba,
                    },
                )
                .map_err(|e| e.to_string())?;
        }
        discard_suffix(&mut lease)?;
        if repaired_tail {
            let expected = last
                .as_ref()
                .ok_or_else(|| "repaired tail has no retained commit".to_string())?
                .cursor;
            lease
                .reconcile_repaired_tail(expected)
                .map_err(|e| e.to_string())?;
        }
        Ok::<_, String>(())
    })();
    drive.clear_append_admission();
    if let Err(error) = result {
        #[cfg(test)]
        if error == "injected cut after physical recovery before Initialized" {
            let mut status = Status::unavailable(error);
            status
                .metadata_mut()
                .insert("remanence-test-crash-cut", "true".parse().unwrap());
            return Err(status);
        }
        crate::write_owner::raise_tape_io_fence(
            index,
            cfg,
            remanence_state::TapeIoFenceInput {
                tape_uuid,
                barcode: tape.voltag,
                reason: if lease.ensure_abandonment_allowed().is_err() {
                    "AuthorityAmbiguous"
                } else {
                    "supersede_tail_failed"
                }
                .into(),
                evidence_json: Some(serde_json::json!({"error":error}).to_string()),
            },
            drive
                .endpoint()
                .durable_key()
                .filter(|key| matches!(key, remanence_library::DriveKey::Standalone { .. })),
            None,
        )
        .map_err(crate::status_from_state_error)?;
        return Err(Status::unavailable(error));
    }
    // Projection consumes the exact held owner; reopening this tape path here
    // would contend with its lease and could borrow a stale recovery prefix.
    index
        .project_tape_log(&lease.freeze().map_err(crate::status_from_state_error)?)
        .map_err(crate::status_from_state_error)?;
    release_recovery_fences(
        library,
        tape_uuid,
        suffix_fences,
        true,
        None,
        actor,
        "operator acknowledgment and successful physical tail recovery",
    )?;
    Ok(SupersedeResult::Superseded(found))
}

/// Hide a fixture's active log only for the metadata trial under its lease.
#[cfg(test)]
static PREFLIGHT_FAULTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<lib::Id, std::path::PathBuf>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(test)]
pub(crate) fn fault_before_preflight(id: lib::Id, active: std::path::PathBuf) {
    assert!(PREFLIGHT_FAULTS
        .lock()
        .unwrap()
        .insert(id, active)
        .is_none());
}

#[cfg(test)]
fn take_preflight_fault(
    library: &LibraryRuntime,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let active = PREFLIGHT_FAULTS
        .lock()
        .unwrap()
        .remove(&library.manifest().library_uuid())?;
    let hidden = active.with_extension("preflight-test");
    std::fs::rename(&active, &hidden).unwrap();
    Some((hidden, active))
}

/// Simulate another owner resolving a candidate between entry and release.
#[cfg(test)]
type ReleaseHook = Box<dyn FnOnce() + Send>;
#[cfg(test)]
static BEFORE_RELEASE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<lib::Id, ReleaseHook>>,
> = std::sync::LazyLock::new(Default::default);
#[cfg(test)]
pub(crate) fn before_release(id: lib::Id, action: ReleaseHook) {
    assert!(BEFORE_RELEASE.lock().unwrap().insert(id, action).is_none());
}
#[cfg(test)]
fn run_before_release(library: &LibraryRuntime) {
    let hook = BEFORE_RELEASE
        .lock()
        .unwrap()
        .remove(&library.manifest().library_uuid());
    if let Some(action) = hook {
        action();
    }
}

/// Section 6 cuts are one-shot and scoped to the library under test.
/// Only the post-write cut may also interrupt the model's deferred EOD.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RepairCut {
    Fence,
    BeforeWrite,
    AfterWrite,
    RuleFour,
    Records,
    BeforeRelease,
}

#[cfg(test)]
type RepairCuts = std::collections::HashMap<(lib::Id, RepairCut), Option<ReleaseHook>>;

#[cfg(test)]
static REPAIR_CUTS: std::sync::LazyLock<std::sync::Mutex<RepairCuts>> =
    std::sync::LazyLock::new(Default::default);

#[cfg(test)]
fn arm_repair_cut(id: lib::Id, at: RepairCut, action: Option<ReleaseHook>) {
    assert!(REPAIR_CUTS
        .lock()
        .unwrap()
        .insert((id, at), action)
        .is_none());
}

#[cfg(test)]
pub(crate) fn cut_after_repair_fence(id: lib::Id) {
    arm_repair_cut(id, RepairCut::Fence, None);
}
#[cfg(test)]
pub(crate) fn cut_before_repair_write(id: lib::Id) {
    arm_repair_cut(id, RepairCut::BeforeWrite, None);
}
#[cfg(test)]
pub(crate) fn cut_after_repair_write(id: lib::Id, action: Option<ReleaseHook>) {
    arm_repair_cut(id, RepairCut::AfterWrite, action);
}
#[cfg(test)]
pub(crate) fn cut_after_rule_four(id: lib::Id) {
    arm_repair_cut(id, RepairCut::RuleFour, None);
}
#[cfg(test)]
pub(crate) fn cut_inside_records(id: lib::Id) {
    arm_repair_cut(id, RepairCut::Records, None);
}
#[cfg(test)]
pub(crate) fn cut_before_release(id: lib::Id) {
    arm_repair_cut(id, RepairCut::BeforeRelease, None);
}

#[cfg(test)]
fn repair_cut(library: &LibraryRuntime, at: RepairCut) -> Result<(), tonic::Status> {
    let action = REPAIR_CUTS
        .lock()
        .unwrap()
        .remove(&(library.manifest().library_uuid(), at));
    let Some(action) = action else { return Ok(()) };
    if let Some(action) = action {
        action();
    }
    let mut status = tonic::Status::unavailable(format!("injected repair cut at {at:?}"));
    status
        .metadata_mut()
        .insert("remanence-test-crash-cut", "true".parse().unwrap());
    Err(status)
}

/// Per-library test cut: parallel fixtures cannot consume another runtime's cut.
#[cfg(test)]
fn ack_cuts() -> &'static std::sync::Mutex<std::collections::HashSet<[u8; 16]>> {
    static CUTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<[u8; 16]>>> =
        std::sync::OnceLock::new();
    CUTS.get_or_init(Default::default)
}
#[cfg(test)]
pub(crate) fn cut_after_ack(library: [u8; 16]) {
    ack_cuts().lock().unwrap().insert(library);
}
#[cfg(test)]
fn take_ack_cut(library: [u8; 16]) -> bool {
    ack_cuts().lock().unwrap().remove(&library)
}

/// Test cut after the actual Bootstrap delimiter but before native publication.
#[cfg(test)]
fn effect_cuts() -> &'static std::sync::Mutex<std::collections::HashSet<[u8; 16]>> {
    static CUTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<[u8; 16]>>> =
        std::sync::OnceLock::new();
    CUTS.get_or_init(Default::default)
}
#[cfg(test)]
pub(crate) fn cut_after_recovery_effect(library: [u8; 16]) {
    effect_cuts().lock().unwrap().insert(library);
}
#[cfg(test)]
fn take_effect_cut(library: [u8; 16]) -> bool {
    effect_cuts().lock().unwrap().remove(&library)
}

#[cfg(test)]
pub(super) fn check_linear_placement() {
    // Independent oracle from the original per-file restore derivation.
    fn original(
        files: &[remanence_state::TapeFileRecord],
        c: u64,
    ) -> Result<Vec<PlacedFile>, String> {
        let mut placed = Vec::new();
        for file in files {
            let start =
                super::restore::derive_physical_file_start_lba(files, file.tape_file_number)
                    .ok_or_else(|| {
                        format!(
                            "catalogue cannot place file {} before LBA {c}",
                            file.tape_file_number
                        )
                    })?;
            if start >= c {
                return Err(format!(
                    "catalogue records file {} at or after the committed boundary LBA {c}",
                    file.tape_file_number
                ));
            }
            let mark = start
                .checked_add(file.block_count)
                .ok_or_else(|| format!("catalogue file placement overflows before LBA {c}"))?;
            let name = match &file.object_id {
                Some(id) => format!("object {id}"),
                None => format!("{} file {}", file.kind, file.tape_file_number),
            };
            placed.push(PlacedFile {
                start,
                mark,
                number: file.tape_file_number,
                name,
                kind: file.kind.clone(),
                object_id: file.object_id.clone(),
            });
        }
        if placed.last().and_then(|f| f.mark.checked_add(1)) != Some(c) {
            return Err(format!(
                "catalogue's last file does not end at committed boundary LBA {c}"
            ));
        }
        Ok(placed)
    }

    use remanence_state::TapeFileRecord;
    for (counts, boundary) in [
        (&[(0, 1), (1, 4), (2, 0)][..], 8),
        (&[(0, 1), (2, 1)], 4),
        (&[(1, 1)], 2),
        (&[(0, 1), (1, 1)], 2),
        (&[(0, 4), (1, 1)], 2),
        (&[(0, 1), (1, u64::MAX)], 4),
        (&[(0, u64::MAX), (1, 1)], u64::MAX),
        (&[(0, u64::MAX)], u64::MAX),
        (&[(0, 1), (1, 2)], 9),
        (&[], 1),
    ] {
        let rows = counts
            .iter()
            .map(|&(n, blocks)| TapeFileRecord {
                tape_uuid: vec![0; 16],
                tape_file_number: n,
                block_count: blocks,
                kind: if n == 0 { "bootstrap" } else { "object" }.into(),
                object_id: (n != 0).then(|| n.to_string()),
                canonical_metadata_hash: None,
                canonical_metadata_hash_algorithm: None,
            })
            .collect::<Vec<_>>();
        let facts = |files: Vec<PlacedFile>| {
            files
                .into_iter()
                .map(|p| (p.start, p.mark, p.number, p.name, p.kind, p.object_id))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            InspectionStretch::place(&rows, boundary).map(facts),
            original(&rows, boundary).map(facts),
            "{counts:?}, C={boundary}"
        );
    }
}

#[cfg(test)]
pub(super) fn check_failure_lists() {
    let name = "表".repeat(680);
    let list = failure_list(&vec![name.clone(); 70]);
    assert_eq!(list, format!("{name}, {name}, +68"));
    assert!(list.len() <= 4096);
    assert_eq!(failure_list(&["表".repeat(1366)]), "+1");
    assert_eq!(
        failure_list(&vec!["x".into(); 65]),
        format!("{}, +1", ["x"; 64].join(", "))
    );
}

/// Exercise mixed differences without relying on the route fixture's single data file.
#[cfg(test)]
pub(super) fn check_first_difference() {
    let placement = |rename: Option<usize>, count: usize| InspectionStretch {
        count: 2,
        first: Some(1),
        placement: Ok((0..count)
            .map(|i| PlacedFile {
                start: 1 + i as u64 * 3,
                mark: 3 + i as u64 * 3,
                number: i as u64 + 1,
                name: if rename == Some(i) {
                    "changed".into()
                } else {
                    format!("object {}", i + 1)
                },
                kind: "data".into(),
                object_id: Some(format!("{}", i + 1)),
            })
            .collect()),
    };
    let sample = |changed: Option<usize>| StretchSample {
        outcomes: (0..2)
            .map(|i| {
                (
                    pb::TornTailStretchFile {
                        name: format!("object {}", i + 1),
                        condition: if changed == Some(i) {
                            pb::TornTailCondition::CopyElsewhere as i32
                        } else {
                            pb::TornTailCondition::StatementNeeded as i32
                        },
                        ..Default::default()
                    },
                    None,
                )
            })
            .collect(),
        stamp: None,
        pending: None,
        projection_unsettled: false,
    };
    let confirmed = placement(None, 2);
    let prior = sample(None);
    let outcome = |i| {
        ProtectedDifference::Outcome(
            format!("object {}", i + 1),
            "TORN_TAIL_CONDITION_STATEMENT_NEEDED".into(),
            "TORN_TAIL_CONDITION_COPY_ELSEWHERE".into(),
        )
    };
    let mapping = |i, after: &str| {
        ProtectedDifference::Mapping(
            format!(
                "file {} object {} (data) at {} through mark {}",
                i + 1,
                i + 1,
                1 + i * 3,
                3 + i * 3
            ),
            after.into(),
        )
    };
    assert_eq!(
        confirmed
            .first_difference(&placement(Some(1), 2), Some((&prior, &sample(Some(0)))))
            .unwrap(),
        Some(outcome(0))
    );
    assert_eq!(
        confirmed
            .first_difference(&placement(Some(0), 2), Some((&prior, &sample(Some(1)))))
            .unwrap(),
        Some(mapping(0, "file 1 changed (data) at 1 through mark 3"))
    );
    assert_eq!(
        confirmed
            .first_difference(&placement(Some(0), 2), Some((&prior, &sample(Some(0)))))
            .unwrap(),
        Some(mapping(0, "file 1 changed (data) at 1 through mark 3"))
    );
    assert_eq!(
        confirmed
            .first_difference(&placement(None, 1), Some((&prior, &sample(None))))
            .unwrap(),
        Some(mapping(1, "no file"))
    );
    assert_eq!(
        confirmed
            .first_difference(&placement(None, 2), Some((&prior, &sample(None))))
            .unwrap(),
        None
    );
}

#[cfg(test)]
mod tests {
    /// Sanitize before truncating, and never retain part of a UTF-8 character.
    #[test]
    fn inspection_line_preserves_character_boundaries_and_replaces_separators() {
        let ascii = "a".repeat(255);
        assert_eq!(super::inspection_line(&format!("{ascii}界")), ascii);
        assert_eq!(super::inspection_line("a\u{2028}b\u{2029}c\n"), "a?b?c?");
    }
}
