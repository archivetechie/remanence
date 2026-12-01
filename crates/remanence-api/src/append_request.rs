//! Write-session append validation, path resolution, and spool task adapters.

use std::io;
use std::path::{Path, PathBuf};

use tonic::Status;
use uuid::Uuid;

use crate::catalog_conversion::decode_uuid_bytes;
use crate::pb;

pub(crate) fn ensure_same_session(value: &[u8], expected: Uuid) -> Result<(), Status> {
    let actual = decode_uuid_bytes(value, "session_id")?;
    if Uuid::from_bytes(actual) == expected {
        Ok(())
    } else {
        Err(Status::invalid_argument(
            "append stream contains more than one session_id",
        ))
    }
}

pub(crate) fn expected_content_digest(
    legacy_sha256: Option<&[u8]>,
    digest: Option<&pb::Digest>,
) -> Result<Option<[u8; 32]>, Status> {
    // Supplied-and-empty is not "no digest": it is a caller that meant to bind
    // this append to a hash and sent nothing to bind it to.
    let legacy = legacy_sha256
        .map(|value| {
            value.try_into().map_err(|_| {
                Status::invalid_argument("expected_content_sha256 must be 32 bytes when supplied")
            })
        })
        .transpose()?;
    let paired = digest
        .map(|digest| {
            if digest.algorithm != remanence_state::DIGEST_ALGORITHM_SHA256 {
                return Err(Status::invalid_argument(
                    "expected_content_digest.algorithm must be sha256",
                ));
            }
            digest.value.as_slice().try_into().map_err(|_| {
                Status::invalid_argument("expected_content_digest.value must be 32 bytes")
            })
        })
        .transpose()?;
    if legacy.is_some() && paired.is_some() && legacy != paired {
        return Err(Status::invalid_argument(
            "expected_content_sha256 and expected_content_digest disagree",
        ));
    }
    Ok(paired.or(legacy))
}

pub(crate) fn overlap_append_eligible(
    mode: remanence_state::AppendStagingMode,
    start: &pb::AppendObjectStart,
    start_digest: Option<&[u8; 32]>,
    overlap_min_bytes: u64,
) -> bool {
    append_staging_reason(mode, Some(start), start_digest, overlap_min_bytes)
        == "configured_overlap"
}

/// Explain the per-stream staging choice, including canonical spool admission.
pub(crate) fn append_staging_reason(
    mode: remanence_state::AppendStagingMode,
    start: Option<&pb::AppendObjectStart>,
    start_digest: Option<&[u8; 32]>,
    overlap_min_bytes: u64,
) -> &'static str {
    if mode == remanence_state::AppendStagingMode::Serial {
        return "configured_serial";
    }
    let Some(start) = start else {
        return "canonical_start";
    };
    if start.body_format_manifest.is_some() {
        return "manifest";
    }
    if start.caller_object_id.trim().is_empty() {
        return "no_caller_object_id";
    }
    match start.declared_size_bytes {
        None => return "no_declared_size",
        Some(0) => return "empty_object",
        _ => {}
    }
    if start_digest.is_none() {
        return "no_start_digest";
    }
    if start.source_replay_capability != pb::SourceReplayCapability::ReplayFromStart as i32 {
        return "no_replay_capability";
    }
    if start
        .declared_size_bytes
        .is_some_and(|size| size < overlap_min_bytes)
    {
        return "below_overlap_min";
    }
    "configured_overlap"
}

/// Request-shape validation for a pinned-tape write target.
///
/// The pool guard is mandatory: pinning replaces pool *selection*, never
/// *admission*, and pools carry copy-class segregation — so the caller must
/// state which pool it believes the tape belongs to. Whether the guard is
/// *true* is checked later against the catalog (mount admission); this layer
/// only refuses requests that decline to state an intent at all.
pub(crate) fn validate_tape_target_shape(
    target: &pb::TapeTarget,
) -> Result<([u8; 16], String), Status> {
    let tape_uuid = decode_uuid_bytes(&target.tape_uuid, "tape_uuid")?;
    let required_pool_id = target.required_pool_id.trim().to_string();
    if target.allow_unpooled {
        if !required_pool_id.is_empty() {
            return Err(Status::invalid_argument(
                "allow_unpooled and required_pool_id are mutually exclusive",
            ));
        }
        return Err(Status::unimplemented(
            "unpooled tape targets are not wired in this slice; assign the \
             tape to a pool first",
        ));
    }
    if required_pool_id.is_empty() {
        return Err(Status::invalid_argument(
            "tape-target write sessions require required_pool_id naming the \
             tape's pool (pools carry copy-class segregation; the guard makes \
             the caller's intent checkable)",
        ));
    }
    if !target.mount_if_needed {
        return Err(Status::invalid_argument(
            "tape-target write sessions require mount_if_needed=true in this slice",
        ));
    }
    Ok((tape_uuid, required_pool_id))
}

pub(crate) fn archive_path_from_start(start: &pb::AppendObjectStart) -> PathBuf {
    start
        .caller_metadata
        .get("path")
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if start.caller_object_id.trim().is_empty() {
                PathBuf::from("payload.bin")
            } else {
                PathBuf::from(start.caller_object_id.clone())
            }
        })
}

/// Absent means the caller does not know the size, so the spool gets the full
/// cap. A declared size is a ceiling the caller has asked to be held to --
/// including a declared zero, which used to be indistinguishable from "unknown"
/// and silently bought the largest spool we allow.
pub(crate) fn append_spool_cap(declared_size_bytes: Option<u64>) -> u64 {
    declared_size_bytes.map_or(crate::write_owner::SPOOL_MAX_BYTES, |declared| {
        declared.min(crate::write_owner::SPOOL_MAX_BYTES)
    })
}

/// The cap of one spool file on a disk spool: the declared size, with no fixed limit.
/// A stream that declares no size keeps the fixed cap, since its size cannot be
/// checked at admission.
pub(crate) fn disk_append_spool_cap(declared_size_bytes: Option<u64>) -> u64 {
    declared_size_bytes.unwrap_or(crate::write_owner::SPOOL_MAX_BYTES)
}

/// The admission rule of a disk spool: the declared size plus the reserve must not
/// exceed the free space less the bytes of appends admitted and still arriving.
/// Arithmetic that overflows either way is a refusal.
pub(crate) fn disk_spool_admits(
    declared_bytes: u64,
    reserve_bytes: u64,
    free_bytes: u64,
    arriving_bytes: u64,
) -> bool {
    match (
        declared_bytes.checked_add(reserve_bytes),
        free_bytes.checked_sub(arriving_bytes),
    ) {
        (Some(required), Some(room)) => required <= room,
        _ => false,
    }
}

/// Lock the daemon-wide count of bytes admitted to a disk spool and still arriving.
/// The count is a plain number, so a poisoned lock still holds a usable value.
pub(crate) fn lock_spool_arriving(
    arriving: &std::sync::Mutex<u64>,
) -> std::sync::MutexGuard<'_, u64> {
    arriving
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What one admitted append still holds in the daemon-wide count of arriving bytes.
///
/// The append releases bytes as its chunks land in the spool file, and whatever it
/// still holds when the handler ends in any way, a dropped stream included.
pub(crate) struct DiskSpoolHold {
    arriving: std::sync::Arc<std::sync::Mutex<u64>>,
    held: u64,
}

impl DiskSpoolHold {
    /// `held` must already have been added to `arriving`, under its lock.
    pub(crate) fn new(arriving: std::sync::Arc<std::sync::Mutex<u64>>, held: u64) -> Self {
        Self { arriving, held }
    }

    /// Release up to `bytes`, never more than this append still holds.
    pub(crate) fn release(&mut self, bytes: u64) {
        let released = bytes.min(self.held);
        if released == 0 {
            return;
        }
        let mut arriving = lock_spool_arriving(&self.arriving);
        *arriving = arriving.saturating_sub(released);
        self.held -= released;
    }
}

impl Drop for DiskSpoolHold {
    fn drop(&mut self) {
        self.release(self.held);
    }
}

pub(crate) async fn create_append_spool(
    dir: PathBuf,
    cap: u64,
) -> Result<crate::write_owner::Spool, Status> {
    let dir_for_status = dir.clone();
    tokio::task::spawn_blocking(move || crate::write_owner::Spool::create(&dir, cap))
        .await
        .map_err(|err| Status::internal(format!("create append spool task failed: {err}")))?
        .map_err(|err| {
            Status::internal(format!(
                "create append spool in {}: {err}",
                dir_for_status.display()
            ))
        })
}

pub(crate) async fn write_append_spool_chunk(
    spool: crate::write_owner::Spool,
    data: Vec<u8>,
) -> Result<crate::write_owner::Spool, Status> {
    tokio::task::spawn_blocking(move || {
        let mut spool = spool;
        spool.write_chunk(&data).map(|()| spool)
    })
    .await
    .map_err(|err| Status::internal(format!("write append spool task failed: {err}")))?
    .map_err(status_from_append_spool_write_error)
}

/// Write one chunk to the file of a disk spool.
///
/// A filesystem or a quota that is full is the disk spool's own refusal; every other
/// failure keeps the mapping of `write_append_spool_chunk`. `received_bytes` is what
/// this object had received before the chunk.
pub(crate) async fn write_disk_append_spool_chunk(
    spool: crate::write_owner::Spool,
    data: Vec<u8>,
    spool_dir: &Path,
    received_bytes: u64,
) -> Result<crate::write_owner::Spool, Status> {
    tokio::task::spawn_blocking(move || {
        let mut spool = spool;
        spool.write_chunk(&data).map(|()| spool)
    })
    .await
    .map_err(|err| Status::internal(format!("write append spool task failed: {err}")))?
    .map_err(|err| status_from_disk_append_spool_write_error(err, spool_dir, received_bytes))
}

pub(crate) async fn finish_append_spool(
    spool: crate::write_owner::Spool,
) -> Result<PathBuf, Status> {
    tokio::task::spawn_blocking(move || spool.finish())
        .await
        .map_err(|err| Status::internal(format!("finish append spool task failed: {err}")))?
        .map_err(|err| Status::internal(format!("finish append spool: {err}")))
}

pub(crate) fn status_from_append_spool_write_error(err: io::Error) -> Status {
    if err.kind() == io::ErrorKind::InvalidInput {
        Status::resource_exhausted(format!("object exceeds append spool size cap: {err}"))
    } else {
        Status::internal(format!("write append spool: {err}"))
    }
}

/// A full filesystem (`ENOSPC`) or a full quota (`EDQUOT`) is told by the error's
/// kind, which `Spool::write_chunk` keeps when it wraps the OS error.
pub(crate) fn status_from_disk_append_spool_write_error(
    err: io::Error,
    spool_dir: &Path,
    received_bytes: u64,
) -> Status {
    if matches!(
        err.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    ) {
        Status::resource_exhausted(format!(
            "append spool is full: {} ran out of space after {received_bytes} bytes of this object; no tape was written",
            spool_dir.display()
        ))
    } else {
        status_from_append_spool_write_error(err)
    }
}
