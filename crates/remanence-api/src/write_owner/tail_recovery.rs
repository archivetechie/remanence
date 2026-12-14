//! Explicit tail recovery shared by the mounted and library drive actors.
use remanence_library::{DriveHandle, DriveHandleSource};
use remanence_state::authority::TapeAuthorityView;
use remanence_state::{AuditActor, SourceLayer};

/// Recovery either completed the acknowledged discard or only inspected a torn tail.
#[derive(Debug)]
// The inspection answer is returned once per supersede-tail call, so its size costs nothing; boxing it would change every route's interface.
#[allow(clippy::large_enum_variant)]
pub(crate) enum SupersedeResult {
    Superseded(Vec<String>),
    InspectionOnly {
        inspection: crate::pb::TornTailInspection,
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

/// One catalogue placement, retained even when its failure must defer to tape evidence.
struct InspectionStretch {
    count: u64,
    first: Option<u64>,
    placement: Result<Vec<PlacedFile>, String>,
}

/// A committed file's data interval excludes its trailing filemark.
struct PlacedFile {
    start: u64,
    mark: u64,
    number: u64,
    name: String,
    kind: String,
    object_id: Option<String>,
}

impl InspectionStretch {
    /// Compute the stretch and catalogue-only placement once, before either rule.
    fn new(index: &remanence_state::CatalogIndex, uuid: &[u8; 16], c: u64, size: u32) -> Self {
        let (positions, bytes) = (STRETCH_POSITIONS, STRETCH_BYTES);
        #[cfg(test)]
        let (positions, bytes) = if super::tests::PLR2I_PRODUCTION_STRETCH.get() {
            PRODUCTION_STRETCH
        } else {
            (positions, bytes)
        };
        let count = positions.max(bytes.div_ceil(u64::from(size)));
        let first = (c > count + 1).then(|| c - count);
        let placement = (|| {
            let files = index
                .list_tape_files(uuid)
                .map_err(|e| format!("catalogue file lookup failed before LBA {c}: {e}"))?;
            let mut placed = Vec::new();
            for file in &files {
                let start =
                    super::restore::derive_physical_file_start_lba(&files, file.tape_file_number)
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
        })();
        Self {
            count,
            first,
            placement,
        }
    }

    /// Only data blocks intersecting the stretch name a file, never its mark alone.
    fn wire(
        &self,
        files: &[PlacedFile],
        index: &remanence_state::CatalogIndex,
        library: &remanence_state::library_runtime::LibraryRuntime,
        tape_uuid: [u8; 16],
    ) -> Result<crate::pb::TornTailStretch, tonic::Status> {
        Ok(crate::pb::TornTailStretch {
            first_position: self.first,
            position_count: Some(self.count),
            files: files
                .iter()
                .filter(|f| f.start < f.mark && f.mark > self.first.unwrap_or(0))
                .map(|f| f.stretch_file(index, library, tape_uuid))
                .collect::<Result<_, _>>()
                .map_err(crate::status_from_state_error)?,
        })
    }
}

impl PlacedFile {
    /// A copy must be independently readable. Keep catalogue order when several qualify.
    fn stretch_file(
        &self,
        index: &remanence_state::CatalogIndex,
        library: &remanence_state::library_runtime::LibraryRuntime,
        tape_uuid: [u8; 16],
    ) -> Result<crate::pb::TornTailStretchFile, remanence_state::StateError> {
        use crate::pb::{
            TapeIndexVerificationState as Verification, TornTailCondition as Condition,
        };
        let condition = match self.kind.as_str() {
            "parity_sidecar" | "parity_map" => Condition::Parity,
            "object" => Condition::StatementNeeded,
            _ => Condition::NotCovered,
        };
        let mut file = crate::pb::TornTailStretchFile {
            name: self.name.clone(),
            condition: condition as i32,
            copy_tape: None,
            copy_verified_at: None,
        };
        let (Condition::StatementNeeded, Some(id)) = (condition, &self.object_id) else {
            return Ok(file);
        };
        for instance in index.find_native_object_instances(id)? {
            let Ok(uuid) = <[u8; 16]>::try_from(instance.tape_uuid) else {
                continue;
            };
            if uuid == tape_uuid
                || instance.status != "committed"
                || library.tape_state(uuid).is_none_or(|s| s.retired)
                || !index
                    .tape_io_matching_fences(Some(&uuid), None, None)?
                    .is_empty()
                || library.contradicted(uuid)
                || library.projection_lag(uuid).is_some()
            {
                continue;
            }
            let tape = index.get_tape(&uuid)?;
            let verdict = tape.as_ref().and_then(|t| t.last_verification_state);
            if verdict == Some(Verification::RecoveryRequired as i32) {
                continue;
            }
            file.condition = Condition::CopyElsewhere as i32;
            file.copy_tape = Some(
                tape.as_ref()
                    .and_then(|t| t.voltag.clone())
                    .unwrap_or_else(|| uuid::Uuid::from_bytes(uuid).to_string()),
            );
            if verdict == Some(Verification::VerifiedComplete as i32) {
                file.copy_verified_at = tape.and_then(|t| t.last_verified_at_utc);
            }
            break;
        }
        Ok(file)
    }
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

/// Rule 0 reads each saved physical position once; future repair adds digests here.
fn inspect_saved_stretch(
    drive: &mut DriveHandle,
    partition: u32,
    c: u64,
    size: u32,
    stretch: &InspectionStretch,
) -> Result<(), tonic::Status> {
    use remanence_library::TapeIoErrorKind;
    let Some(first) = stretch.first else {
        return Ok(());
    };
    inspection_locate(drive, partition, first)?;
    let mut buffer = vec![0; size as usize];
    for lba in first..c {
        match drive.read_block(&mut buffer) {
            Ok(n) if n == size as usize && lba != c - 1 => {}
            Ok(n) => return Err(tonic::Status::failed_precondition(format!(
                "TornTailIneligible: saved position at LBA {lba} answered a block of {n} bytes; expected {}",
                if lba == c - 1 { "the committed filemark" } else { "a whole block or filemark" }
            ))),
            Err(e) if matches!(e.kind, TapeIoErrorKind::FilemarkEncountered) => {}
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
    Ok(())
}

/// Only a physical end of data requires checking consumption of a crash acknowledgement.
enum BoundaryRead {
    EndOfData,
    CrossedFilemark,
    Inspected(
        Box<crate::append_admission::TornTailEvidence>,
        crate::pb::TornTailShape,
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
) -> Result<BoundaryRead, tonic::Status> {
    use crate::append_admission::{TornTailEvidence, TornTailIdentity, TornTailSite};
    use crate::pb::TornTailShape;
    use remanence_library::{SpaceKind, TapeIoErrorKind};
    use remanence_parity::TapeFileKind;
    let c = cursor.lba;
    inspect_saved_stretch(drive, cursor.partition, c, size, stretch)?;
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
        Err(e) if e.is_physical_eod() => return Ok(BoundaryRead::EndOfData),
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
            Ok(BoundaryRead::Inspected(Box::new(record), shape))
        }
        Err(e) if e.is_end_of_data_not_found(0x11) => {
            Ok(BoundaryRead::Inspected(Box::new(record), shape))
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
    use remanence_state::library_log as lib;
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
    let summary = snapshot.tape_summary();
    let stretch = last
        .as_ref()
        .filter(|last| {
            summary.open_session.is_some()
                || summary.last_session_end.as_ref().is_some_and(|end| {
                    end.cursor.partition == last.cursor.partition
                        && end.cursor.lba == last.cursor.lba
                })
        })
        .map(|last| InspectionStretch::new(index, &tape_uuid, last.cursor.lba, size));
    let inspected = if let Some(stretch) = &stretch {
        match inspect_torn_end(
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
        )? {
            BoundaryRead::Inspected(record, shape) => Some((*record, shape)),
            BoundaryRead::CrossedFilemark => None,
            BoundaryRead::EndOfData => {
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
                if let Some(ack) = ack.filter(|_| !consumed) {
                    return Err(failure(format!(
                        "TornTailAcknowledged: session acknowledged at tape-log sequence {}",
                        ack.at.sequence
                    )));
                }
                None
            }
        }
    } else {
        None
    };
    let admission = if inspected.is_none() {
        Some(admit_append_boundary(drive, authority(), make_context()))
    } else {
        None
    };
    let record = inspected.as_ref().map(|(record, _)| record).or_else(|| {
        admission
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .and_then(|e| e.torn_tail())
    });
    if let Some(record) = record {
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
            if summary.open_session.is_none()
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
            Some(stretch.wire(files, index, library, tape_uuid)?)
        } else {
            None
        };
        if repaired_tail {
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
        if let Some(ack) = library
            .supersede_for_session(
                lib::TapeRef {
                    uuid: tape_uuid,
                    incarnation: snapshot.log_reference().1,
                },
                session_id,
            )
            .map_err(|error| failure(error.to_string()))?
        {
            return Err(failure(format!(
                "TornTailAcknowledged: session acknowledged at tape-log sequence {}",
                ack.at.sequence
            )));
        }
        if confirmation_supplied {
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
        return Ok(SupersedeResult::InspectionOnly {
            inspection: crate::pb::TornTailInspection {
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
                shape: inspected.as_ref().map_or(0, |(_, shape)| *shape as i32),
                stretch: inspection_stretch,
                path: if inspected.is_some() {
                    crate::pb::SupersedePath::Repair as i32
                } else {
                    0
                },
            },
            sequence,
        });
    }
    let (found, missing_filemark, already_recovered) = match admission
        .expect("hand-off to admission")
    {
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
        }) => (found, false, false),
        Err(crate::append_admission::AdmissionError {
            kind: crate::append_admission::AdmissionErrorKind::MissingBootstrapFilemark,
            ..
        }) => (Vec::new(), true, false),
        Err(e) => return Err(failure(e.to_string())),
        Ok(_) if repaired_tail => (Vec::new(), false, false),
        Ok(_) if !suffix_fences.is_empty() || prior_empty_recovery => (Vec::new(), false, true),
        Ok(_) => return Err(failure("no foreign tail requires superseding".into())),
    };
    confirm(&format!("SUPERSEDE {label}"), &found, sequence).map_err(failure)?;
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
        for fence in suffix_fences {
            library
                .append(|authority, view| {
                    authority.fence_released(
                        lib::FenceReleased {
                            detail: lib::Bounded(vec![]),
                            fence,
                            evidence:
                                "operator acknowledgment and repeated physical boundary proof"
                                    .into(),
                            forced: false,
                        },
                        actor.clone(),
                        SourceLayer::Layer5,
                        view,
                    )
                })
                .map_err(|e| failure(e.to_string()))?;
        }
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
        }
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
    for fence in suffix_fences {
        library
            .append(|authority, view| {
                authority.fence_released(
                    lib::FenceReleased {
                        detail: lib::Bounded(vec![]),
                        fence,
                        evidence: "operator acknowledgment and successful physical tail recovery"
                            .into(),
                        forced: false,
                    },
                    actor.clone(),
                    SourceLayer::Layer5,
                    view,
                )
            })
            .map_err(|e| failure(e.to_string()))?;
    }
    Ok(SupersedeResult::Superseded(found))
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
mod tests {
    /// Sanitize before truncating, and never retain part of a UTF-8 character.
    #[test]
    fn inspection_line_preserves_character_boundaries_and_replaces_separators() {
        let ascii = "a".repeat(255);
        assert_eq!(super::inspection_line(&format!("{ascii}界")), ascii);
        assert_eq!(super::inspection_line("a\u{2028}b\u{2029}c\n"), "a?b?c?");
    }
}
